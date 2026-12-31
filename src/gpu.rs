//! Vendor-neutral DXGI adapter discovery and PDH GPU memory readers.
//!
//! Adapter inventory always comes from DXGI. Missing PDH counters degrade only
//! the usage readings; they never invalidate a successfully discovered adapter.

use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;

use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIFactory1,
};
use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_LARGE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW,
};
use windows::core::{PCWSTR, PWSTR, w};

use crate::error::{Backend, Diagnostic, DiagnosticCategory, DiagnosticId, ErrorCode};
use crate::model::{
    AdapterDescriptor, AdapterIds, AdapterLuid, AdapterMemoryReading, DiscoveryResult,
    MemoryReadings, StableAdapterKey, UnavailableReason, parse_adapter_instance,
    parse_process_instance,
};

const MAX_ADAPTERS: u32 = 64;
const MAX_PDH_BUFFER_BYTES: u32 = 16 * 1024 * 1024;
const PDH_ERROR_SUCCESS: u32 = 0;
const PDH_STATUS_VALID_DATA: u32 = 0;
const PDH_STATUS_NEW_DATA: u32 = 1;
const PDH_ACCESS_DENIED: u32 = 0xC000_0BDB;
const PDH_CSTATUS_NO_OBJECT: u32 = 0xC000_0BB8;
const PDH_CSTATUS_NO_COUNTER: u32 = 0xC000_0BB9;
const PDH_CSTATUS_NO_COUNTERNAME: u32 = 0xC000_0BBF;
const PDH_INVALID_PATH: u32 = 0xC000_0BC4;
const GPU_PROCESS_MEMORY_PATH: PCWSTR = w!("\\GPU Process Memory(*)\\Dedicated Usage");
const GPU_ADAPTER_DEDICATED_PATH: PCWSTR = w!("\\GPU Adapter Memory(*)\\Dedicated Usage");
const GPU_ADAPTER_SHARED_PATH: PCWSTR = w!("\\GPU Adapter Memory(*)\\Shared Usage");

/// Raw adapter data captured from DXGI, kept plain so discovery logic is testable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawAdapterDesc {
    pub luid: AdapterLuid,
    pub description: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
    pub revision: u32,
    pub dedicated_video_memory: u64,
    pub shared_system_memory: u64,
    pub is_software: bool,
}

fn decode_description(description: &[u16]) -> String {
    let len = description
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(description.len());
    String::from_utf16_lossy(&description[..len])
        .trim()
        .to_string()
}

fn fallback_adapter_name(vendor_id: u32, device_id: u32) -> String {
    format!("Display adapter 0x{vendor_id:04X}:0x{device_id:04X}")
}

/// Pure adapter construction from raw descriptor data: filters software
/// adapters, classifies vendors, derives memory model and stable keys, and
/// marks only the first hardware adapter in enumeration order as primary.
pub fn build_discovery(
    raw_adapters: Vec<RawAdapterDesc>,
    mut diagnostics: Vec<Diagnostic>,
) -> DiscoveryResult {
    let mut result = DiscoveryResult::default();
    let mut occurrences: BTreeMap<(u32, u32, u32, String), u32> = BTreeMap::new();

    for raw in raw_adapters {
        if raw.is_software {
            result.ignored_luids.push(raw.luid);
            continue;
        }
        let name = if raw.description.trim().is_empty() {
            fallback_adapter_name(raw.vendor_id, raw.device_id)
        } else {
            raw.description.trim().to_string()
        };
        let key = (raw.vendor_id, raw.device_id, raw.subsys_id, name.clone());
        let occurrence_index = *occurrences.get(&key).unwrap_or(&0);
        occurrences.insert(key, occurrence_index + 1);

        let ids = AdapterIds {
            vendor_id: raw.vendor_id,
            device_id: raw.device_id,
            subsys_id: raw.subsys_id,
            revision: raw.revision,
        };
        let stable_key = StableAdapterKey {
            vendor_id: raw.vendor_id,
            device_id: raw.device_id,
            subsys_id: raw.subsys_id,
            name: name.clone(),
            occurrence_index,
        };
        let descriptor = AdapterDescriptor::new(
            raw.luid,
            stable_key,
            name,
            ids,
            result.adapters.is_empty(),
            raw.dedicated_video_memory,
            raw.shared_system_memory,
        );
        result.adapters.push(descriptor);
    }

    if result.adapters.is_empty() && diagnostics.is_empty() {
        diagnostics.push(Diagnostic::new(
            DiagnosticCategory::Discovery,
            "EnumAdapters1",
            Backend::Dxgi,
            "No supported hardware display adapters found",
        ));
    }
    result.diagnostics = diagnostics;
    result
}

fn dxgi_diagnostic(operation: &str, error: &windows::core::Error, message: String) -> Diagnostic {
    Diagnostic::new(
        DiagnosticCategory::Discovery,
        operation,
        Backend::Dxgi,
        message,
    )
    .with_code(ErrorCode::hresult(error.code().0))
    .with_os_message(error.to_string())
    .with_retryable(true)
}

/// Enumerates display adapters through a fresh DXGI factory on every pass.
pub fn discover_adapters() -> DiscoveryResult {
    let mut raw_adapters = Vec::new();
    let mut diagnostics = Vec::new();
    let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(factory) => factory,
        Err(error) => {
            diagnostics.push(dxgi_diagnostic(
                "CreateDXGIFactory1",
                &error,
                "DXGI factory could not be created".to_string(),
            ));
            return DiscoveryResult {
                adapters: Vec::new(),
                ignored_luids: Vec::new(),
                diagnostics,
            };
        }
    };

    let software_flag = DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32;
    for index in 0..MAX_ADAPTERS {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => {
                diagnostics.push(dxgi_diagnostic(
                    "EnumAdapters1",
                    &error,
                    format!("DXGI adapter enumeration stopped at index {index}"),
                ));
                break;
            }
        };
        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(desc) => desc,
            Err(error) => {
                diagnostics.push(dxgi_diagnostic(
                    "GetDesc1",
                    &error,
                    format!("DXGI adapter description failed at index {index}"),
                ));
                continue;
            }
        };
        raw_adapters.push(RawAdapterDesc {
            luid: AdapterLuid::new(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart),
            description: decode_description(&desc.Description),
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            subsys_id: desc.SubSysId,
            revision: desc.Revision,
            dedicated_video_memory: desc.DedicatedVideoMemory as u64,
            shared_system_memory: desc.SharedSystemMemory as u64,
            is_software: (desc.Flags & software_flag) != 0,
        });
    }

    build_discovery(raw_adapters, diagnostics)
}

#[derive(Debug)]
struct PdhReadError {
    status: u32,
    diagnostic: Diagnostic,
}

fn pdh_failure(operation: &str, status: u32, message: impl Into<String>) -> PdhReadError {
    PdhReadError {
        status,
        diagnostic: Diagnostic::new(DiagnosticCategory::Driver, operation, Backend::Pdh, message)
            .with_code(ErrorCode::pdh(status))
            .with_retryable(true),
    }
}

fn pdh_unavailable_reason(status: u32, diagnostic_id: DiagnosticId) -> UnavailableReason {
    match status {
        PDH_ACCESS_DENIED => UnavailableReason::AccessDenied,
        PDH_CSTATUS_NO_OBJECT
        | PDH_CSTATUS_NO_COUNTER
        | PDH_CSTATUS_NO_COUNTERNAME
        | PDH_INVALID_PATH => UnavailableReason::CounterMissing,
        _ => UnavailableReason::InitFailed(diagnostic_id),
    }
}

fn add_counter(query: PDH_HQUERY, path: PCWSTR) -> Result<PDH_HCOUNTER, PdhReadError> {
    let mut counter = PDH_HCOUNTER::default();
    let status = unsafe { PdhAddEnglishCounterW(query, path, 0, &mut counter) };
    if status == PDH_ERROR_SUCCESS {
        Ok(counter)
    } else {
        Err(pdh_failure(
            "PdhAddEnglishCounterW",
            status,
            "GPU memory counter could not be added",
        ))
    }
}

fn read_counter_luids(counter: PDH_HCOUNTER) -> Result<BTreeMap<AdapterLuid, u64>, PdhReadError> {
    let mut buffer_size = 0u32;
    let mut item_count = 0u32;
    let status = unsafe {
        PdhGetFormattedCounterArrayW(
            counter,
            PDH_FMT_LARGE,
            &mut buffer_size,
            &mut item_count,
            None,
        )
    };
    if status == PDH_ERROR_SUCCESS {
        return Ok(BTreeMap::new());
    }
    if status != PDH_MORE_DATA {
        return Err(pdh_failure(
            "PdhGetFormattedCounterArrayW",
            status,
            "GPU adapter memory counter could not be read",
        ));
    }
    if buffer_size == 0 || item_count == 0 {
        return Ok(BTreeMap::new());
    }
    if buffer_size > MAX_PDH_BUFFER_BYTES {
        return Err(pdh_failure(
            "PdhGetFormattedCounterArrayW",
            PDH_MORE_DATA,
            format!("PDH counter buffer exceeded safety limit ({buffer_size} bytes)"),
        ));
    }

    let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    for _ in 0..4 {
        let capacity = (buffer_size as usize).div_ceil(item_size).max(1);
        let buffer_bytes = capacity.saturating_mul(item_size);
        if buffer_bytes > MAX_PDH_BUFFER_BYTES as usize {
            return Err(pdh_failure(
                "PdhGetFormattedCounterArrayW",
                PDH_MORE_DATA,
                "PDH counter buffer exceeded safety limit",
            ));
        }
        let mut items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); capacity];
        let mut bytes = buffer_bytes as u32;
        let mut count = item_count;
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_LARGE,
                &mut bytes,
                &mut count,
                Some(items.as_mut_ptr()),
            )
        };
        if status == PDH_MORE_DATA {
            buffer_size = bytes
                .max(buffer_size.saturating_mul(2))
                .max(item_size as u32);
            if buffer_size > MAX_PDH_BUFFER_BYTES {
                return Err(pdh_failure(
                    "PdhGetFormattedCounterArrayW",
                    PDH_MORE_DATA,
                    "PDH counter buffer exceeded safety limit",
                ));
            }
            item_count = count;
            continue;
        }
        if status != PDH_ERROR_SUCCESS {
            return Err(pdh_failure(
                "PdhGetFormattedCounterArrayW",
                status,
                "GPU adapter memory counter could not be read",
            ));
        }

        let mut values: BTreeMap<AdapterLuid, u64> = BTreeMap::new();
        for item in items.iter().take((count as usize).min(items.len())) {
            if item.FmtValue.CStatus != PDH_STATUS_VALID_DATA
                && item.FmtValue.CStatus != PDH_STATUS_NEW_DATA
            {
                continue;
            }
            let value = unsafe { item.FmtValue.Anonymous.largeValue };
            if value < 0 {
                continue;
            }
            let Some(name) = pwstr_to_string(item.szName) else {
                continue;
            };
            let Some(instance) = parse_adapter_instance(&name) else {
                continue;
            };
            let entry = values.entry(instance.luid).or_insert(0);
            *entry = entry.saturating_add(value as u64);
        }
        return Ok(values);
    }

    Err(pdh_failure(
        "PdhGetFormattedCounterArrayW",
        PDH_MORE_DATA,
        "PDH counter instance list kept changing",
    ))
}

/// Multi-adapter PDH reader for `GPU Adapter Memory` dedicated and shared usage.
pub struct AdapterMemoryCounters {
    query: Option<PDH_HQUERY>,
    dedicated: Option<PDH_HCOUNTER>,
    shared: Option<PDH_HCOUNTER>,
    setup_diagnostics: Vec<Diagnostic>,
    dedicated_state: ReadingState,
    shared_state: ReadingState,
}

#[derive(Clone, Copy)]
enum ReadingState {
    Available,
    Unavailable(UnavailableReason),
}

impl ReadingState {
    fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }

    fn as_reading(self) -> crate::model::Reading<()> {
        match self {
            Self::Available => crate::model::Reading::Value(()),
            Self::Unavailable(reason) => crate::model::Reading::Unavailable(reason),
        }
    }
}

impl AdapterMemoryCounters {
    pub fn new() -> Self {
        let mut query = PDH_HQUERY::default();
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if status != PDH_ERROR_SUCCESS {
            let failure = pdh_failure(
                "PdhOpenQueryW",
                status,
                "PDH query for GPU adapter memory could not be opened",
            );
            let reason = pdh_unavailable_reason(status, DiagnosticId(0));
            return Self {
                query: None,
                dedicated: None,
                shared: None,
                setup_diagnostics: vec![failure.diagnostic],
                dedicated_state: ReadingState::Unavailable(reason),
                shared_state: ReadingState::Unavailable(reason),
            };
        }

        let mut setup_diagnostics = Vec::new();
        let mut counter_state = |result: Result<PDH_HCOUNTER, PdhReadError>| match result {
            Ok(counter) => (Some(counter), ReadingState::Available),
            Err(failure) => {
                let id = DiagnosticId(setup_diagnostics.len());
                let reason = pdh_unavailable_reason(failure.status, id);
                setup_diagnostics.push(failure.diagnostic);
                (None, ReadingState::Unavailable(reason))
            }
        };
        let (dedicated, dedicated_state) =
            counter_state(add_counter(query, GPU_ADAPTER_DEDICATED_PATH));
        let (shared, shared_state) = counter_state(add_counter(query, GPU_ADAPTER_SHARED_PATH));

        Self {
            query: Some(query),
            dedicated,
            shared,
            setup_diagnostics,
            dedicated_state,
            shared_state,
        }
    }

    /// Reads both adapter-memory counters with one `PdhCollectQueryData` call.
    pub fn read(&self) -> MemoryReadings {
        let mut diagnostics = self.setup_diagnostics.clone();
        let mut dedicated_state = self.dedicated_state;
        let mut shared_state = self.shared_state;
        let Some(query) = self.query else {
            return MemoryReadings {
                dedicated_state: dedicated_state.as_reading(),
                shared_state: shared_state.as_reading(),
                adapters: BTreeMap::new(),
                diagnostics,
            };
        };

        let status = unsafe { PdhCollectQueryData(query) };
        if status != PDH_ERROR_SUCCESS {
            let id = DiagnosticId(diagnostics.len());
            let reason = pdh_unavailable_reason(status, id);
            diagnostics.push(
                Diagnostic::new(
                    DiagnosticCategory::Driver,
                    "PdhCollectQueryData",
                    Backend::Pdh,
                    "GPU adapter memory counters could not be collected",
                )
                .with_code(ErrorCode::pdh(status))
                .with_retryable(true),
            );
            if dedicated_state.is_available() {
                dedicated_state = ReadingState::Unavailable(reason);
            }
            if shared_state.is_available() {
                shared_state = ReadingState::Unavailable(reason);
            }
            return MemoryReadings {
                dedicated_state: dedicated_state.as_reading(),
                shared_state: shared_state.as_reading(),
                adapters: BTreeMap::new(),
                diagnostics,
            };
        }

        let mut dedicated_values = BTreeMap::new();
        if let Some(counter) = self.dedicated {
            match read_counter_luids(counter) {
                Ok(values) => dedicated_values = values,
                Err(failure) => {
                    let id = DiagnosticId(diagnostics.len());
                    let reason = pdh_unavailable_reason(failure.status, id);
                    diagnostics.push(failure.diagnostic);
                    dedicated_state = ReadingState::Unavailable(reason);
                }
            }
        }
        let mut shared_values = BTreeMap::new();
        if let Some(counter) = self.shared {
            match read_counter_luids(counter) {
                Ok(values) => shared_values = values,
                Err(failure) => {
                    let id = DiagnosticId(diagnostics.len());
                    let reason = pdh_unavailable_reason(failure.status, id);
                    diagnostics.push(failure.diagnostic);
                    shared_state = ReadingState::Unavailable(reason);
                }
            }
        }

        let mut luids = std::collections::BTreeSet::new();
        luids.extend(dedicated_values.keys().copied());
        luids.extend(shared_values.keys().copied());
        let mut adapters = BTreeMap::new();
        for luid in luids {
            let dedicated_used = if dedicated_state.is_available() {
                match dedicated_values.get(&luid) {
                    Some(&bytes) => crate::model::Reading::Value(bytes),
                    None => crate::model::Reading::Unavailable(UnavailableReason::NoData),
                }
            } else {
                crate::model::Reading::Unavailable(match dedicated_state {
                    ReadingState::Available => unreachable!(),
                    ReadingState::Unavailable(reason) => reason,
                })
            };
            let shared_used = if shared_state.is_available() {
                match shared_values.get(&luid) {
                    Some(&bytes) => crate::model::Reading::Value(bytes),
                    None => crate::model::Reading::Unavailable(UnavailableReason::NoData),
                }
            } else {
                crate::model::Reading::Unavailable(match shared_state {
                    ReadingState::Available => unreachable!(),
                    ReadingState::Unavailable(reason) => reason,
                })
            };
            adapters.insert(
                luid,
                AdapterMemoryReading {
                    dedicated_used,
                    shared_used,
                },
            );
        }

        MemoryReadings {
            dedicated_state: dedicated_state.as_reading(),
            shared_state: shared_state.as_reading(),
            adapters,
            diagnostics,
        }
    }
}

impl Default for AdapterMemoryCounters {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AdapterMemoryCounters {
    fn drop(&mut self) {
        if let Some(query) = self.query.take() {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
        }
    }
}

/// Legacy NVIDIA per-process dedicated-memory reader used as a compatibility
/// path until the vendor-neutral process backend lands.
pub struct ProcessMemoryCounters {
    adapter_luid: AdapterLuid,
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl ProcessMemoryCounters {
    pub fn new(adapter_luid: AdapterLuid) -> Result<Self, String> {
        let mut query = PDH_HQUERY::default();
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if status != PDH_ERROR_SUCCESS {
            return Err(pdh_error("PdhOpenQueryW", status));
        }
        let mut counter = PDH_HCOUNTER::default();
        let status =
            unsafe { PdhAddEnglishCounterW(query, GPU_PROCESS_MEMORY_PATH, 0, &mut counter) };
        if status != PDH_ERROR_SUCCESS {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            return Err(pdh_error("PdhAddEnglishCounterW", status));
        }
        Ok(Self {
            adapter_luid,
            query,
            counter,
        })
    }

    /// Returns dedicated memory in bytes for every process using this adapter.
    pub fn read(&self) -> Result<HashMap<u32, u64>, String> {
        let status = unsafe { PdhCollectQueryData(self.query) };
        if status != PDH_ERROR_SUCCESS {
            return Err(pdh_error("PdhCollectQueryData", status));
        }

        let mut buffer_size = 0u32;
        let mut item_count = 0u32;
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_LARGE,
                &mut buffer_size,
                &mut item_count,
                None,
            )
        };
        if status == PDH_ERROR_SUCCESS {
            return Ok(HashMap::new());
        }
        if status != PDH_MORE_DATA {
            return Err(pdh_error("PdhGetFormattedCounterArrayW", status));
        }
        if buffer_size == 0 || item_count == 0 {
            return Ok(HashMap::new());
        }
        if buffer_size > MAX_PDH_BUFFER_BYTES {
            return Err("PDH process counter buffer exceeded safety limit".to_string());
        }

        let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        for _ in 0..4 {
            let capacity = (buffer_size as usize).div_ceil(item_size).max(1);
            if capacity.saturating_mul(item_size) > MAX_PDH_BUFFER_BYTES as usize {
                return Err("PDH process counter buffer exceeded safety limit".to_string());
            }
            let mut items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); capacity];
            let mut bytes = (items.len() * item_size) as u32;
            let mut count = item_count;

            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_LARGE,
                    &mut bytes,
                    &mut count,
                    Some(items.as_mut_ptr()),
                )
            };
            if status == PDH_MORE_DATA {
                buffer_size = bytes
                    .max(buffer_size.saturating_mul(2))
                    .max(item_size as u32);
                if buffer_size > MAX_PDH_BUFFER_BYTES {
                    return Err("PDH process counter buffer exceeded safety limit".to_string());
                }
                item_count = count;
                continue;
            }
            if status != PDH_ERROR_SUCCESS {
                return Err(pdh_error("PdhGetFormattedCounterArrayW", status));
            }

            let mut by_pid: HashMap<u32, u64> = HashMap::new();
            for item in items.iter().take((count as usize).min(items.len())) {
                if item.FmtValue.CStatus != PDH_STATUS_VALID_DATA
                    && item.FmtValue.CStatus != PDH_STATUS_NEW_DATA
                {
                    continue;
                }
                let value = unsafe { item.FmtValue.Anonymous.largeValue };
                if value <= 0 {
                    continue;
                }
                let Some(name) = pwstr_to_string(item.szName) else {
                    continue;
                };
                let Some(instance) = parse_process_instance(&name) else {
                    continue;
                };
                if instance.luid != self.adapter_luid {
                    continue;
                }
                let entry = by_pid.entry(instance.pid).or_insert(0);
                *entry = entry.saturating_add(value as u64);
            }
            return Ok(by_pid);
        }

        Err("PDH counter instance list kept changing".to_string())
    }
}

impl Drop for ProcessMemoryCounters {
    fn drop(&mut self) {
        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

fn pwstr_to_string(ptr: PWSTR) -> Option<String> {
    if ptr.0.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < 1024 {
        let unit = unsafe { *ptr.0.add(len) };
        if unit == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 || len >= 1024 {
        return None;
    }
    let units = unsafe { std::slice::from_raw_parts(ptr.0, len) };
    Some(String::from_utf16_lossy(units))
}

fn pdh_error(operation: &str, status: u32) -> String {
    format!("{operation} failed (0x{status:08X})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MemoryModel, Vendor};

    fn raw(
        luid_low: u32,
        name: &str,
        vendor_id: u32,
        device_id: u32,
        dedicated: u64,
        shared: u64,
        is_software: bool,
    ) -> RawAdapterDesc {
        RawAdapterDesc {
            luid: AdapterLuid::new(0, luid_low),
            description: name.to_string(),
            vendor_id,
            device_id,
            subsys_id: 0x40FA_1458,
            revision: 0xA1,
            dedicated_video_memory: dedicated,
            shared_system_memory: shared,
            is_software,
        }
    }

    #[test]
    fn discovery_builds_real_adapter_data_and_skips_software() {
        let result = build_discovery(
            vec![
                raw(
                    0x0000_0001,
                    "Microsoft Basic Render Driver",
                    0x1414,
                    0x008C,
                    0,
                    0,
                    true,
                ),
                raw(
                    0x0001_4C41,
                    "AMD Radeon RX 7700 XT",
                    0x1002,
                    0x7480,
                    12 * 1024 * 1024 * 1024,
                    16 * 1024 * 1024 * 1024,
                    false,
                ),
                raw(
                    0x0001_6010,
                    "Intel(R) UHD Graphics 770",
                    0x8086,
                    0x4680,
                    128 * 1024 * 1024,
                    16 * 1024 * 1024 * 1024,
                    false,
                ),
            ],
            Vec::new(),
        );

        assert_eq!(result.ignored_luids, vec![AdapterLuid::new(0, 1)]);
        assert_eq!(result.adapters.len(), 2);
        let amd = &result.adapters[0];
        assert_eq!(amd.name, "AMD Radeon RX 7700 XT");
        assert_eq!(amd.vendor, Vendor::Amd);
        assert_eq!(amd.ids.vendor_id, 0x1002);
        assert_eq!(amd.ids.device_id, 0x7480);
        assert_eq!(amd.ids.subsys_id, 0x40FA_1458);
        assert_eq!(amd.ids.revision, 0xA1);
        assert_eq!(amd.luid, AdapterLuid::new(0, 0x14C41));
        assert_eq!(amd.dedicated_total, 12 * 1024 * 1024 * 1024);
        assert_eq!(amd.shared_total, 16 * 1024 * 1024 * 1024);
        assert_eq!(amd.memory_model, MemoryModel::Discrete);
        assert!(amd.is_primary);
        assert_eq!(amd.stable_key.occurrence_index, 0);

        let intel = &result.adapters[1];
        assert_eq!(intel.name, "Intel(R) UHD Graphics 770");
        assert_eq!(intel.vendor, Vendor::Intel);
        assert_eq!(intel.luid, AdapterLuid::new(0, 0x16010));
        assert_eq!(intel.memory_model, MemoryModel::Unified);
        assert!(!intel.is_primary);
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn discovery_primary_is_first_hardware_adapter_not_largest() {
        let result = build_discovery(
            vec![
                raw(
                    0x16010,
                    "Intel(R) UHD Graphics 770",
                    0x8086,
                    0x4680,
                    0,
                    16 * 1024 * 1024 * 1024,
                    false,
                ),
                raw(
                    0x14C41,
                    "NVIDIA GeForce RTX 4060 Ti",
                    0x10DE,
                    0x2803,
                    8 * 1024 * 1024 * 1024,
                    16 * 1024 * 1024 * 1024,
                    false,
                ),
            ],
            Vec::new(),
        );
        assert_eq!(result.adapters[0].name, "Intel(R) UHD Graphics 770");
        assert!(result.adapters[0].is_primary);
        assert!(!result.adapters[1].is_primary);
    }

    #[test]
    fn discovery_tracks_duplicate_adapter_occurrences_and_fallback_names() {
        let result = build_discovery(
            vec![
                raw(1, "Same Name", 0x1002, 0x7480, 1024, 0, false),
                raw(2, "Same Name", 0x1002, 0x7480, 1024, 0, false),
                raw(3, "  ", 0x8086, 0x4680, 0, 4096, false),
            ],
            Vec::new(),
        );
        assert_eq!(result.adapters[0].stable_key.occurrence_index, 0);
        assert_eq!(result.adapters[1].stable_key.occurrence_index, 1);
        assert_ne!(result.adapters[0].stable_key, result.adapters[1].stable_key);
        assert_eq!(result.adapters[2].name, "Display adapter 0x8086:0x4680");
    }

    #[test]
    fn discovery_without_hardware_reports_no_adapters_diagnostic() {
        let result = build_discovery(
            vec![raw(
                1,
                "Microsoft Basic Render Driver",
                0x1414,
                0x008C,
                0,
                0,
                true,
            )],
            Vec::new(),
        );
        assert!(result.adapters.is_empty());
        assert_eq!(result.ignored_luids.len(), 1);
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(
            result.diagnostics[0].category,
            DiagnosticCategory::Discovery
        );
    }

    #[test]
    fn decodes_null_terminated_dxgi_description() {
        let mut raw: Vec<u16> = "  AMD Radeon RX 7700 XT  ".encode_utf16().collect();
        raw.push(0);
        raw.extend("ignored".encode_utf16());
        assert_eq!(decode_description(&raw), "AMD Radeon RX 7700 XT");
        assert_eq!(decode_description(&[0]), "");
    }

    #[test]
    fn maps_pdh_failures_to_explicit_unavailable_reasons() {
        let missing = pdh_unavailable_reason(PDH_CSTATUS_NO_COUNTER, DiagnosticId(3));
        assert_eq!(missing, UnavailableReason::CounterMissing);
        let missing_object = pdh_unavailable_reason(PDH_CSTATUS_NO_OBJECT, DiagnosticId(3));
        assert_eq!(missing_object, UnavailableReason::CounterMissing);
        let denied = pdh_unavailable_reason(PDH_ACCESS_DENIED, DiagnosticId(3));
        assert_eq!(denied, UnavailableReason::AccessDenied);
        let other = pdh_unavailable_reason(0x8000_07D2, DiagnosticId(3));
        assert_eq!(other, UnavailableReason::InitFailed(DiagnosticId(3)));
    }

    #[test]
    #[ignore = "requires a Windows GPU with DXGI and PDH GPU counters"]
    fn probe_hardware_counters() {
        let discovery = discover_adapters();
        println!("diagnostics: {:?}", discovery.diagnostics);
        println!("ignored_luids: {:?}", discovery.ignored_luids);
        for adapter in &discovery.adapters {
            println!("adapter: {:?}", adapter);
        }
        let counters = AdapterMemoryCounters::new();
        let readings = counters.read();
        println!("dedicated state: {:?}", readings.dedicated_state);
        println!("shared state: {:?}", readings.shared_state);
        println!("diagnostics: {:?}", readings.diagnostics);
        for (luid, reading) in &readings.adapters {
            println!("{luid}: {reading:?}");
        }
        if let Some(primary) = discovery.adapters.iter().find(|adapter| adapter.is_primary) {
            match ProcessMemoryCounters::new(primary.luid) {
                Ok(counter) => match counter.read() {
                    Ok(mut entries) => {
                        let mut values: Vec<_> = entries.drain().collect();
                        values.sort_unstable_by(|a, b| b.1.cmp(&a.1));
                        println!(
                            "process counters for primary {} ({:?}): {} rows",
                            primary.name,
                            primary.luid,
                            values.len()
                        );
                        for (pid, bytes) in values.into_iter().take(10) {
                            println!("  pid {pid}: {bytes} bytes");
                        }
                    }
                    Err(error) => println!("process counter read failed: {error}"),
                },
                Err(error) => println!("process counter open failed: {error}"),
            }
        }
    }
}
