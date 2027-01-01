//! Vendor-neutral DXGI adapter discovery and PDH GPU memory readers.
//!
//! Adapter inventory always comes from DXGI. Missing PDH counters degrade only
//! the usage readings; they never invalidate a successfully discovered adapter.

use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;
use std::sync::OnceLock;

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTERTYPE, D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO,
    D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo, KMTQAITYPE_ADAPTERTYPE,
};
use windows::Win32::Foundation::{FreeLibrary, HMODULE, LUID};
use windows::Win32::Graphics::DXCore::{
    DXCoreAdapterProperty, IDXCoreAdapter, IDXCoreAdapterFactory, IsDetachable, IsHardware,
    IsIntegrated,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIFactory1,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_LARGE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW,
};
use windows::core::{HRESULT, PCSTR, PCWSTR, PWSTR, w};

use crate::error::{Backend, Diagnostic, DiagnosticCategory, DiagnosticId, ErrorCode};
use crate::model::{
    AdapterDescriptor, AdapterIds, AdapterLuid, AdapterMemoryReading, AdapterTotals, AdapterTraits,
    DiscoveryResult, MemoryModel, MemoryReadings, PrimarySelectionPolicy, Reading,
    StableAdapterKey, UnavailableReason, parse_adapter_instance, parse_process_instance,
    select_primary_index,
};

const ADAPTERTYPE_RENDER_SUPPORTED: u32 = 1 << 0;
const ADAPTERTYPE_DISPLAY_SUPPORTED: u32 = 1 << 1;
const ADAPTERTYPE_SOFTWARE_DEVICE: u32 = 1 << 2;
const ADAPTERTYPE_HYBRID_DISCRETE: u32 = 1 << 4;
const ADAPTERTYPE_HYBRID_INTEGRATED: u32 = 1 << 5;
const ADAPTERTYPE_INDIRECT_DISPLAY_DEVICE: u32 = 1 << 6;
const ADAPTERTYPE_PARAVIRTUALIZED: u32 = 1 << 7;
const ADAPTERTYPE_DETACHABLE: u32 = 1 << 10;
const ADAPTERTYPE_COMPUTE_ONLY: u32 = 1 << 11;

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
const GPU_PROCESS_MEMORY_DEDICATED_PATH: PCWSTR = w!("\\GPU Process Memory(*)\\Dedicated Usage");
const GPU_PROCESS_MEMORY_SHARED_PATH: PCWSTR = w!("\\GPU Process Memory(*)\\Shared Usage");
const GPU_ADAPTER_DEDICATED_PATH: PCWSTR = w!("\\GPU Adapter Memory(*)\\Dedicated Usage");
const GPU_ADAPTER_SHARED_PATH: PCWSTR = w!("\\GPU Adapter Memory(*)\\Shared Usage");
const DXCORE_DLL_NAME: PCWSTR = w!("dxcore.dll");
const DXCORE_CREATE_ADAPTER_FACTORY_SYMBOL: PCSTR =
    PCSTR(c"DXCoreCreateAdapterFactory".as_ptr() as *const u8);

/// `DXCoreCreateAdapterFactory` is resolved dynamically instead of through a
/// static `dxcore.dll` import so the executable still starts on Windows
/// versions where DXCore is unavailable. DXGI/D3DKMT discovery remains the
/// fallback.
type DxCoreCreateAdapterFactoryFn =
    unsafe extern "system" fn(*const windows::core::GUID, *mut *mut core::ffi::c_void) -> HRESULT;

struct DxCoreApi {
    // Kept loaded for the lifetime of the process because the cached function
    // pointer must remain valid across polling rediscovery passes.
    _module: HMODULE,
    create_factory: DxCoreCreateAdapterFactoryFn,
}

// SAFETY: `DxCoreApi` only carries a process-wide module handle and an
// immutable function pointer resolved from system32; both are safe to share.
unsafe impl Send for DxCoreApi {}
unsafe impl Sync for DxCoreApi {}

impl DxCoreApi {
    fn create_factory(&self) -> Option<IDXCoreAdapterFactory> {
        let mut raw_factory: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr = unsafe {
            (self.create_factory)(
                &<IDXCoreAdapterFactory as windows::core::Interface>::IID,
                &mut raw_factory,
            )
        };
        hr.ok().ok()?;
        // SAFETY: A successful HRESULT guarantees `raw_factory` is a valid
        // interface pointer for the requested IID and transfers ownership.
        unsafe { windows::core::imp::from_abi(raw_factory) }.ok()
    }
}

fn resolve_dxcore_api_with(
    load: impl FnOnce() -> Option<HMODULE>,
    lookup: impl FnOnce(HMODULE) -> Option<DxCoreCreateAdapterFactoryFn>,
    unload: impl FnOnce(HMODULE),
) -> Option<DxCoreApi> {
    let module = load()?;
    let Some(create_factory) = lookup(module) else {
        unload(module);
        return None;
    };
    Some(DxCoreApi {
        _module: module,
        create_factory,
    })
}

fn load_dxcore_library() -> Option<HMODULE> {
    unsafe { LoadLibraryExW(DXCORE_DLL_NAME, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()
}

fn lookup_dxcore_create_factory(module: HMODULE) -> Option<DxCoreCreateAdapterFactoryFn> {
    let proc = unsafe { GetProcAddress(module, DXCORE_CREATE_ADAPTER_FACTORY_SYMBOL) }?;
    // SAFETY: The resolved export has the documented DXCore C ABI, and the
    // module stays loaded for the process lifetime once cached.
    Some(unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, DxCoreCreateAdapterFactoryFn>(
            proc,
        )
    })
}

fn unload_dxcore_library(module: HMODULE) {
    unsafe {
        let _ = FreeLibrary(module);
    }
}

fn load_dxcore_api() -> Option<DxCoreApi> {
    resolve_dxcore_api_with(
        load_dxcore_library,
        lookup_dxcore_create_factory,
        unload_dxcore_library,
    )
}

fn cached_dxcore_api(
    slot: &OnceLock<Option<DxCoreApi>>,
    resolve: impl FnOnce() -> Option<DxCoreApi>,
) -> Option<&DxCoreApi> {
    slot.get_or_init(resolve).as_ref()
}

static DXCORE_API: OnceLock<Option<DxCoreApi>> = OnceLock::new();

fn dxcore_api() -> Option<&'static DxCoreApi> {
    cached_dxcore_api(&DXCORE_API, load_dxcore_api)
}

/// Raw adapter data captured from native Windows adapter APIs, kept plain so
/// discovery and selection logic is testable without hardware.
///
/// Remote-session state is intentionally absent: `DXGI_ADAPTER_FLAG_REMOTE` is
/// reserved and always zero, and no documented per-adapter API reliably marks
/// an adapter as "remote". Software and indirect-display adapters are detected
/// through separate documented traits, and RDP session state never excludes an
/// otherwise usable rendering adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawAdapterDesc {
    pub luid: AdapterLuid,
    pub description: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
    pub revision: u32,
    pub dedicated_video_memory: Reading<u64>,
    pub shared_system_memory: Reading<u64>,
    pub is_software: bool,
    pub traits: AdapterTraits,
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

/// Pure adapter construction from raw descriptor data: filters software,
/// indirect-display, and non-render adapters while retaining paravirtualized
/// render adapters, classifies vendors and memory models from explicit
/// characteristics, assigns deterministic stable keys, retains every supported
/// adapter in the inventory, and selects one primary using
/// [`PrimarySelectionPolicy`].
pub fn build_discovery(
    raw_adapters: Vec<RawAdapterDesc>,
    mut diagnostics: Vec<Diagnostic>,
) -> DiscoveryResult {
    let mut result = DiscoveryResult {
        selection_policy: PrimarySelectionPolicy::default(),
        ..DiscoveryResult::default()
    };
    let mut hardware = Vec::new();
    for raw in raw_adapters {
        if raw.is_software || raw.traits.is_excluded_from_discovery() {
            result.ignored_luids.push(raw.luid);
            continue;
        }
        hardware.push(raw);
    }
    result.ignored_luids.sort();
    result.ignored_luids.dedup();

    let prepared: Vec<(RawAdapterDesc, String)> = hardware
        .into_iter()
        .map(|raw| {
            let name = if raw.description.trim().is_empty() {
                fallback_adapter_name(raw.vendor_id, raw.device_id)
            } else {
                raw.description.trim().to_string()
            };
            (raw, name)
        })
        .collect();

    // Occurrence indexes for identical adapters are assigned by LUID order,
    // not enumeration order, so rediscovery stays deterministic.
    let mut occurrence_tables: BTreeMap<(u32, u32, u32, String), BTreeMap<AdapterLuid, u32>> =
        BTreeMap::new();
    for (raw, name) in &prepared {
        occurrence_tables
            .entry((raw.vendor_id, raw.device_id, raw.subsys_id, name.clone()))
            .or_default()
            .insert(raw.luid, 0);
    }
    for by_luid in occurrence_tables.values_mut() {
        for (index, (_, slot)) in by_luid.iter_mut().enumerate() {
            *slot = index as u32;
        }
    }

    for (raw, name) in prepared {
        let key = (raw.vendor_id, raw.device_id, raw.subsys_id, name.clone());
        let occurrence_index = occurrence_tables
            .get(&key)
            .and_then(|by_luid| by_luid.get(&raw.luid))
            .copied()
            .unwrap_or(0);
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
            raw.traits,
            false,
            AdapterTotals::new(raw.dedicated_video_memory, raw.shared_system_memory),
        );
        result.adapters.push(descriptor);
    }
    result
        .adapters
        .sort_by(|a, b| a.stable_key.cmp(&b.stable_key));
    if let Some(index) = select_primary_index(&result.adapters) {
        result.adapters[index].is_primary = true;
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

fn dxcore_bool(adapter: &IDXCoreAdapter, property: DXCoreAdapterProperty) -> Option<bool> {
    unsafe {
        if !adapter.IsPropertySupported(property) {
            return None;
        }
        if adapter.GetPropertySize(property).ok()? != 1 {
            return None;
        }
        let mut value = 0u8;
        adapter
            .GetProperty(
                property,
                1,
                (&mut value as *mut u8).cast::<core::ffi::c_void>(),
            )
            .ok()?;
        Some(value != 0)
    }
}

fn query_dxcore_traits(
    factory: Option<&IDXCoreAdapterFactory>,
    luid: AdapterLuid,
) -> AdapterTraits {
    let mut traits = AdapterTraits::default();
    let Some(factory) = factory else {
        return traits;
    };
    let native_luid = LUID {
        LowPart: luid.low,
        HighPart: luid.high as i32,
    };
    let adapter: IDXCoreAdapter = match unsafe { factory.GetAdapterByLuid(&native_luid) } {
        Ok(adapter) => adapter,
        Err(_) => return traits,
    };
    traits.is_hardware = dxcore_bool(&adapter, IsHardware);
    traits.is_integrated = dxcore_bool(&adapter, IsIntegrated);
    traits.is_detachable = dxcore_bool(&adapter, IsDetachable);
    traits
}

fn query_kmt_adapter_type(luid: AdapterLuid) -> Option<u32> {
    unsafe {
        let mut open = D3DKMT_OPENADAPTERFROMLUID {
            AdapterLuid: LUID {
                LowPart: luid.low,
                HighPart: luid.high as i32,
            },
            hAdapter: 0,
        };
        if D3DKMTOpenAdapterFromLuid(&mut open).0 != 0 {
            return None;
        }
        let mut adapter_type = D3DKMT_ADAPTERTYPE::default();
        let mut query = D3DKMT_QUERYADAPTERINFO {
            hAdapter: open.hAdapter,
            Type: KMTQAITYPE_ADAPTERTYPE,
            pPrivateDriverData: (&mut adapter_type as *mut D3DKMT_ADAPTERTYPE)
                .cast::<core::ffi::c_void>(),
            PrivateDriverDataSize: size_of::<D3DKMT_ADAPTERTYPE>() as u32,
        };
        let status = D3DKMTQueryAdapterInfo(&mut query);
        let close = D3DKMT_CLOSEADAPTER {
            hAdapter: open.hAdapter,
        };
        let _ = D3DKMTCloseAdapter(&close);
        (status.0 == 0).then_some(adapter_type.Anonymous.Value)
    }
}

fn merge_kmt_traits(traits: &mut AdapterTraits, adapter_type: u32) {
    let has = |mask: u32| (adapter_type & mask) != 0;
    traits.is_render_supported = Some(has(ADAPTERTYPE_RENDER_SUPPORTED));
    traits.is_display_supported = Some(has(ADAPTERTYPE_DISPLAY_SUPPORTED));
    traits.is_software_device = Some(has(ADAPTERTYPE_SOFTWARE_DEVICE));
    traits.is_hybrid_discrete = Some(has(ADAPTERTYPE_HYBRID_DISCRETE));
    traits.is_hybrid_integrated = Some(has(ADAPTERTYPE_HYBRID_INTEGRATED));
    traits.is_indirect_display_device = Some(has(ADAPTERTYPE_INDIRECT_DISPLAY_DEVICE));
    traits.is_paravirtualized = Some(has(ADAPTERTYPE_PARAVIRTUALIZED));
    traits.is_compute_only = Some(has(ADAPTERTYPE_COMPUTE_ONLY));
    traits.is_detachable =
        Some(traits.is_detachable.unwrap_or(false) || has(ADAPTERTYPE_DETACHABLE));
}

fn query_has_display_output(
    adapter: &windows::Win32::Graphics::Dxgi::IDXGIAdapter1,
) -> Option<bool> {
    match unsafe { adapter.EnumOutputs(0) } {
        Ok(_) => Some(true),
        Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => Some(false),
        Err(_) => None,
    }
}

/// Enumerates display adapters through a fresh DXGI factory on every pass and
/// enriches each adapter with native Windows identity/type characteristics.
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
                selection_policy: PrimarySelectionPolicy::default(),
            };
        }
    };
    let dxcore_factory: Option<IDXCoreAdapterFactory> =
        dxcore_api().and_then(|api| api.create_factory());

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
        let luid = AdapterLuid::new(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart);
        let mut traits = query_dxcore_traits(dxcore_factory.as_ref(), luid);
        if let Some(adapter_type) = query_kmt_adapter_type(luid) {
            merge_kmt_traits(&mut traits, adapter_type);
        }
        traits.has_display_output = query_has_display_output(&adapter);
        raw_adapters.push(RawAdapterDesc {
            luid,
            description: decode_description(&desc.Description),
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            subsys_id: desc.SubSysId,
            revision: desc.Revision,
            dedicated_video_memory: Reading::Value(desc.DedicatedVideoMemory as u64),
            shared_system_memory: Reading::Value(desc.SharedSystemMemory as u64),
            is_software: (desc.Flags & software_flag) != 0,
            traits,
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

/// Which PDH `GPU Process Memory` counter matches an adapter's memory model.
/// Discrete adapters use dedicated usage, unified adapters use shared usage,
/// and unknown models keep dedicated usage with an explicit label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessMemoryCounter {
    Dedicated,
    Shared,
}

impl ProcessMemoryCounter {
    pub const fn for_memory_model(model: MemoryModel) -> Self {
        match model {
            MemoryModel::Unified => Self::Shared,
            MemoryModel::Discrete | MemoryModel::Unknown => Self::Dedicated,
        }
    }

    const fn path(self) -> PCWSTR {
        match self {
            Self::Dedicated => GPU_PROCESS_MEMORY_DEDICATED_PATH,
            Self::Shared => GPU_PROCESS_MEMORY_SHARED_PATH,
        }
    }

    #[allow(dead_code)]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dedicated => "Dedicated Usage",
            Self::Shared => "Shared Usage",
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
    /// Compatibility constructor for the existing NVIDIA dedicated-memory path.
    pub fn new(adapter_luid: AdapterLuid) -> Result<Self, String> {
        Self::new_with_counter(adapter_luid, ProcessMemoryCounter::Dedicated)
    }

    /// Selects dedicated or shared usage according to the adapter memory model.
    pub fn new_for_model(
        adapter_luid: AdapterLuid,
        memory_model: MemoryModel,
    ) -> Result<Self, String> {
        Self::new_with_counter(
            adapter_luid,
            ProcessMemoryCounter::for_memory_model(memory_model),
        )
    }

    fn new_with_counter(
        adapter_luid: AdapterLuid,
        counter_kind: ProcessMemoryCounter,
    ) -> Result<Self, String> {
        let mut query = PDH_HQUERY::default();
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if status != PDH_ERROR_SUCCESS {
            return Err(pdh_error("PdhOpenQueryW", status));
        }
        let mut counter = PDH_HCOUNTER::default();
        let status = unsafe { PdhAddEnglishCounterW(query, counter_kind.path(), 0, &mut counter) };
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
                let value = unsafe { item.FmtValue.Anonymous.largeValue };
                let name = pwstr_to_string(item.szName);
                accumulate_process_counter_item(
                    &mut by_pid,
                    self.adapter_luid,
                    item.FmtValue.CStatus,
                    value,
                    name.as_deref(),
                );
            }
            return Ok(by_pid);
        }

        Err("PDH counter instance list kept changing".to_string())
    }
}

fn accumulate_process_counter_item(
    by_pid: &mut HashMap<u32, u64>,
    adapter_luid: AdapterLuid,
    status: u32,
    value: i64,
    name: Option<&str>,
) {
    if status != PDH_STATUS_VALID_DATA && status != PDH_STATUS_NEW_DATA {
        return;
    }
    if value <= 0 {
        return;
    }
    let Some(name) = name else {
        return;
    };
    let Some(instance) = parse_process_instance(name) else {
        return;
    };
    if instance.luid != adapter_luid {
        return;
    }
    let entry = by_pid.entry(instance.pid).or_insert(0);
    *entry = entry.saturating_add(value as u64);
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
    use std::cell::Cell;

    const GIB: u64 = 1024 * 1024 * 1024;

    unsafe extern "system" fn fake_dxcore_create_factory(
        _riid: *const windows::core::GUID,
        ppv_factory: *mut *mut core::ffi::c_void,
    ) -> HRESULT {
        if !ppv_factory.is_null() {
            unsafe {
                *ppv_factory = std::ptr::null_mut();
            }
        }
        HRESULT(0)
    }

    fn fake_module_handle() -> HMODULE {
        HMODULE(std::ptr::NonNull::<u8>::dangling().as_ptr().cast())
    }

    fn hardware_traits(is_integrated: bool, has_output: Option<bool>) -> AdapterTraits {
        AdapterTraits {
            is_hardware: Some(true),
            is_integrated: Some(is_integrated),
            has_display_output: has_output,
            ..Default::default()
        }
    }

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
            dedicated_video_memory: Reading::Value(dedicated),
            shared_system_memory: Reading::Value(shared),
            is_software,
            traits: AdapterTraits {
                is_hardware: Some(!is_software),
                is_integrated: Some(false),
                has_display_output: Some(true),
                ..Default::default()
            },
        }
    }

    fn raw_integrated(
        luid_low: u32,
        name: &str,
        vendor_id: u32,
        device_id: u32,
        dedicated: u64,
        shared: u64,
        has_output: Option<bool>,
    ) -> RawAdapterDesc {
        let mut raw = raw(
            luid_low, name, vendor_id, device_id, dedicated, shared, false,
        );
        raw.traits = hardware_traits(true, has_output);
        raw
    }

    fn raw_with_traits(
        luid_low: u32,
        name: &str,
        vendor_id: u32,
        device_id: u32,
        dedicated: u64,
        shared: u64,
        traits: AdapterTraits,
    ) -> RawAdapterDesc {
        let mut raw = raw(
            luid_low, name, vendor_id, device_id, dedicated, shared, false,
        );
        raw.traits = traits;
        raw
    }

    fn primary_name(result: &DiscoveryResult) -> &str {
        result
            .adapters
            .iter()
            .find(|adapter| adapter.is_primary)
            .map(|adapter| adapter.name.as_str())
            .expect("a primary adapter")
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
                    12 * GIB,
                    16 * GIB,
                    false,
                ),
                raw_integrated(
                    0x0001_6010,
                    "Intel(R) UHD Graphics 770",
                    0x8086,
                    0x4680,
                    128 * 1024 * 1024,
                    16 * GIB,
                    Some(true),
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
        assert_eq!(amd.dedicated_total, Reading::Value(12 * GIB));
        assert_eq!(amd.shared_total, Reading::Value(16 * GIB));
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
        assert_eq!(
            result.selection_policy,
            PrimarySelectionPolicy::PhysicalThenDiscreteThenDisplayAttachedThenStableKey
        );
    }

    #[test]
    fn discovery_primary_prefers_discrete_over_earlier_integrated_vendor_pairs() {
        let intel_then_nvidia = build_discovery(
            vec![
                raw_integrated(
                    0x16010,
                    "Intel(R) UHD Graphics 770",
                    0x8086,
                    0x4680,
                    128 * 1024 * 1024,
                    16 * GIB,
                    Some(true),
                ),
                raw_with_traits(
                    0x14C41,
                    "NVIDIA GeForce RTX 4060 Ti",
                    0x10DE,
                    0x2803,
                    8 * GIB,
                    32 * GIB,
                    hardware_traits(false, Some(false)),
                ),
            ],
            Vec::new(),
        );
        assert_eq!(
            primary_name(&intel_then_nvidia),
            "NVIDIA GeForce RTX 4060 Ti"
        );
        assert_eq!(intel_then_nvidia.adapters.len(), 2);

        let nvidia_then_intel = build_discovery(
            vec![
                raw_with_traits(
                    0x14C41,
                    "NVIDIA GeForce RTX 4060 Ti",
                    0x10DE,
                    0x2803,
                    8 * GIB,
                    32 * GIB,
                    hardware_traits(false, Some(false)),
                ),
                raw_integrated(
                    0x16010,
                    "Intel(R) UHD Graphics 770",
                    0x8086,
                    0x4680,
                    128 * 1024 * 1024,
                    16 * GIB,
                    Some(true),
                ),
            ],
            Vec::new(),
        );
        assert_eq!(
            primary_name(&nvidia_then_intel),
            "NVIDIA GeForce RTX 4060 Ti"
        );

        let amd_igpu_then_dgpu = build_discovery(
            vec![
                raw_integrated(
                    0x1001,
                    "AMD Radeon(TM) Graphics",
                    0x1002,
                    0x164E,
                    512 * 1024 * 1024,
                    16 * GIB,
                    Some(true),
                ),
                raw(
                    0x1002,
                    "AMD Radeon RX 7700 XT",
                    0x1002,
                    0x7480,
                    12 * GIB,
                    32 * GIB,
                    false,
                ),
            ],
            Vec::new(),
        );
        assert_eq!(primary_name(&amd_igpu_then_dgpu), "AMD Radeon RX 7700 XT");
    }

    #[test]
    fn discovery_multiple_discrete_adapters_are_deterministic_not_largest() {
        // Prefer display-attached over headless even when the headless card is larger.
        let result = build_discovery(
            vec![
                raw_with_traits(
                    1,
                    "Large Headless Compute GPU",
                    0x10DE,
                    0x3000,
                    24 * GIB,
                    32 * GIB,
                    hardware_traits(false, Some(false)),
                ),
                raw_with_traits(
                    2,
                    "Display Discrete GPU",
                    0x1002,
                    0x7480,
                    8 * GIB,
                    32 * GIB,
                    hardware_traits(false, Some(true)),
                ),
            ],
            Vec::new(),
        );
        assert_eq!(primary_name(&result), "Display Discrete GPU");
        assert_eq!(result.adapters.len(), 2);

        // With equal characteristics, selection is independent of enumeration
        // order and does not use capacity: the smaller card sorts first by
        // stable identity (vendor/device/subsystem/name/occurrence).
        let first_order = build_discovery(
            vec![
                raw(1, "Zeta GPU", 0x10DE, 1, 4 * GIB, 16 * GIB, false),
                raw(2, "Alpha GPU", 0x10DE, 2, 24 * GIB, 16 * GIB, false),
            ],
            Vec::new(),
        );
        let reversed_order = build_discovery(
            vec![
                raw(2, "Alpha GPU", 0x10DE, 2, 24 * GIB, 16 * GIB, false),
                raw(1, "Zeta GPU", 0x10DE, 1, 4 * GIB, 16 * GIB, false),
            ],
            Vec::new(),
        );
        assert_eq!(primary_name(&first_order), "Zeta GPU");
        assert_eq!(primary_name(&first_order), primary_name(&reversed_order));
        assert_eq!(first_order.adapters, reversed_order.adapters);
    }

    #[test]
    fn discovery_keeps_paravirtualized_render_adapter_but_filters_excluded_adapters() {
        let mut indirect = raw(11, "Indirect Display Adapter", 0x1414, 1, 0, 8 * GIB, false);
        indirect.traits.is_indirect_display_device = Some(true);
        let mut non_render = raw(12, "Display-Only Adapter", 0x1234, 3, 0, 8 * GIB, false);
        non_render.traits.is_render_supported = Some(false);
        let mut compute_only = raw(
            13,
            "Compute-Only Adapter",
            0x1234,
            4,
            16 * GIB,
            16 * GIB,
            false,
        );
        compute_only.traits.is_render_supported = Some(true);
        compute_only.traits.is_compute_only = Some(true);
        let paravirtualized = raw_with_traits(
            14,
            "Virtual Render GPU",
            0x10DE,
            0x2803,
            8 * GIB,
            16 * GIB,
            AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(false),
                is_paravirtualized: Some(true),
                is_render_supported: Some(true),
                has_display_output: Some(true),
                ..Default::default()
            },
        );
        let non_hardware = raw_with_traits(
            15,
            "Software Device",
            0x1414,
            2,
            0,
            8 * GIB,
            AdapterTraits {
                is_hardware: Some(false),
                ..Default::default()
            },
        );
        let real = raw(
            1,
            "NVIDIA GeForce RTX 4060 Ti",
            0x10DE,
            0x2803,
            8 * GIB,
            32 * GIB,
            false,
        );
        let unknown_traits = raw_with_traits(
            2,
            "Unknown Hardware",
            0x1234,
            0x5678,
            4 * GIB,
            16 * GIB,
            AdapterTraits::default(),
        );

        let result = build_discovery(
            vec![
                indirect,
                non_render,
                compute_only,
                paravirtualized,
                non_hardware,
                real,
                unknown_traits,
            ],
            Vec::new(),
        );
        assert_eq!(result.ignored_luids.len(), 4);
        for luid in [11, 12, 13, 15] {
            assert!(result.ignored_luids.contains(&AdapterLuid::new(0, luid)));
        }
        assert_eq!(result.adapters.len(), 3);
        assert_eq!(primary_name(&result), "NVIDIA GeForce RTX 4060 Ti");
        assert!(
            result
                .adapters
                .iter()
                .any(|adapter| adapter.name == "Unknown Hardware")
        );
        let virtual_render = result
            .adapters
            .iter()
            .find(|adapter| adapter.name == "Virtual Render GPU")
            .expect("paravirtualized render adapter must stay in inventory");
        assert!(!virtual_render.is_primary);
    }

    #[test]
    fn discovery_selects_paravirtualized_render_adapter_when_it_is_the_only_gpu() {
        let gpu_p = raw_with_traits(
            21,
            "NVIDIA GPU-P Render Adapter",
            0x10DE,
            0x2803,
            8 * GIB,
            16 * GIB,
            AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(false),
                is_paravirtualized: Some(true),
                is_render_supported: Some(true),
                has_display_output: Some(true),
                ..Default::default()
            },
        );
        let result = build_discovery(vec![gpu_p], Vec::new());
        assert!(result.ignored_luids.is_empty());
        assert_eq!(result.adapters.len(), 1);
        assert_eq!(primary_name(&result), "NVIDIA GPU-P Render Adapter");
    }

    #[test]
    fn discovery_deprioritizes_paravirtualized_render_adapter_behind_physical_hardware() {
        let physical = raw_with_traits(
            30,
            "Physical Integrated GPU",
            0x8086,
            0x4680,
            0,
            16 * GIB,
            AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(true),
                is_paravirtualized: Some(false),
                is_render_supported: Some(true),
                has_display_output: Some(false),
                ..Default::default()
            },
        );
        let virtualized = raw_with_traits(
            31,
            "Paravirtualized Discrete GPU",
            0x10DE,
            0x2803,
            8 * GIB,
            32 * GIB,
            AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(false),
                is_paravirtualized: Some(true),
                is_render_supported: Some(true),
                has_display_output: Some(true),
                ..Default::default()
            },
        );
        let both = build_discovery(vec![virtualized.clone(), physical], Vec::new());
        assert_eq!(both.adapters.len(), 2);
        assert_eq!(primary_name(&both), "Physical Integrated GPU");

        let only_virtualized = build_discovery(vec![virtualized], Vec::new());
        assert_eq!(only_virtualized.adapters.len(), 1);
        assert_eq!(
            primary_name(&only_virtualized),
            "Paravirtualized Discrete GPU"
        );
    }

    #[test]
    fn discovery_is_stable_across_rediscovery_and_duplicate_occurrences() {
        let adapters = vec![
            raw(2, "Same GPU", 0x1002, 0x7480, 12 * GIB, 16 * GIB, false),
            raw(1, "Same GPU", 0x1002, 0x7480, 12 * GIB, 16 * GIB, false),
            raw_integrated(
                3,
                "Intel(R) UHD Graphics 770",
                0x8086,
                0x4680,
                128 * 1024 * 1024,
                32 * GIB,
                Some(true),
            ),
        ];
        let first = build_discovery(adapters.clone(), Vec::new());
        let mut reversed = adapters;
        reversed.reverse();
        let second = build_discovery(reversed, Vec::new());

        assert_eq!(primary_name(&first), "Same GPU");
        assert_eq!(primary_name(&first), primary_name(&second));
        assert_eq!(first.adapters, second.adapters);
        let primary = first
            .adapters
            .iter()
            .find(|adapter| adapter.is_primary)
            .unwrap();
        assert_eq!(primary.luid, AdapterLuid::new(0, 1));
        assert_eq!(primary.stable_key.occurrence_index, 0);
        let other = first
            .adapters
            .iter()
            .find(|adapter| adapter.luid == AdapterLuid::new(0, 2))
            .unwrap();
        assert_eq!(other.stable_key.occurrence_index, 1);
        assert_ne!(primary.stable_key, other.stable_key);
    }

    #[test]
    fn discovery_tracks_fallback_names_and_preserves_unknown_models() {
        let result = build_discovery(
            vec![
                raw(3, "  ", 0x8086, 0x4680, 0, 4096, false),
                raw_with_traits(
                    4,
                    "Unknown Adapter",
                    0x1234,
                    0x5678,
                    8 * GIB,
                    32 * GIB,
                    AdapterTraits::default(),
                ),
            ],
            Vec::new(),
        );
        assert_eq!(result.adapters.len(), 2);
        assert!(
            result
                .adapters
                .iter()
                .any(|adapter| adapter.name == "Display adapter 0x8086:0x4680")
        );
        let unknown = result
            .adapters
            .iter()
            .find(|adapter| adapter.name == "Unknown Adapter")
            .unwrap();
        assert_eq!(unknown.memory_model, MemoryModel::Unknown);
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
    fn kmt_adapter_type_bits_distinguish_excluded_and_paravirtualized_render_adapters() {
        let mut traits = AdapterTraits::default();
        merge_kmt_traits(
            &mut traits,
            ADAPTERTYPE_RENDER_SUPPORTED | ADAPTERTYPE_DISPLAY_SUPPORTED,
        );
        assert_eq!(traits.is_render_supported, Some(true));
        assert_eq!(traits.is_display_supported, Some(true));
        assert_eq!(traits.is_software_device, Some(false));
        assert_eq!(traits.is_indirect_display_device, Some(false));
        assert_eq!(traits.is_paravirtualized, Some(false));
        assert!(!traits.is_excluded_from_discovery());

        for mask in [
            ADAPTERTYPE_SOFTWARE_DEVICE,
            ADAPTERTYPE_INDIRECT_DISPLAY_DEVICE,
            ADAPTERTYPE_DISPLAY_SUPPORTED,
            ADAPTERTYPE_COMPUTE_ONLY | ADAPTERTYPE_RENDER_SUPPORTED,
        ] {
            let mut traits = AdapterTraits::default();
            merge_kmt_traits(&mut traits, mask);
            assert!(traits.is_excluded_from_discovery());
        }

        let mut paravirtualized = AdapterTraits::default();
        merge_kmt_traits(
            &mut paravirtualized,
            ADAPTERTYPE_PARAVIRTUALIZED | ADAPTERTYPE_RENDER_SUPPORTED,
        );
        assert_eq!(paravirtualized.is_paravirtualized, Some(true));
        assert_eq!(paravirtualized.is_render_supported, Some(true));
        assert!(!paravirtualized.is_excluded_from_discovery());

        let mut hybrid = AdapterTraits::default();
        merge_kmt_traits(&mut hybrid, ADAPTERTYPE_HYBRID_INTEGRATED);
        assert_eq!(hybrid.is_hybrid_integrated, Some(true));
        assert_eq!(
            MemoryModel::classify(&hybrid, Reading::Value(128 * 1024 * 1024)),
            MemoryModel::Unified
        );
    }

    #[test]
    fn dxcore_loader_handles_missing_library() {
        let looked_up = Cell::new(false);
        let resolved = resolve_dxcore_api_with(
            || None,
            |_| {
                looked_up.set(true);
                Some(fake_dxcore_create_factory)
            },
            |_| panic!("module must not be unloaded when it never loaded"),
        );
        assert!(resolved.is_none());
        assert!(!looked_up.get());
    }

    #[test]
    fn dxcore_loader_unloads_library_when_symbol_is_missing() {
        let module = fake_module_handle();
        let unloaded = Cell::new(false);
        let resolved = resolve_dxcore_api_with(
            || Some(module),
            |_| None,
            |unloaded_module| {
                assert!(std::ptr::eq(unloaded_module.0, module.0));
                unloaded.set(true);
            },
        );
        assert!(resolved.is_none());
        assert!(unloaded.get());
    }

    #[test]
    fn dxcore_loader_resolves_symbol_and_keeps_library_loaded() {
        let module = fake_module_handle();
        let unloaded = Cell::new(false);
        let resolved = resolve_dxcore_api_with(
            || Some(module),
            |_| Some(fake_dxcore_create_factory),
            |_| unloaded.set(true),
        )
        .expect("symbol should resolve");
        assert!(!unloaded.get());
        assert!(std::ptr::eq(resolved._module.0, module.0));
        assert!(std::ptr::fn_addr_eq(
            resolved.create_factory,
            fake_dxcore_create_factory as DxCoreCreateAdapterFactoryFn
        ));
        // S_OK with a null interface pointer still fails closed instead of
        // fabricating DXCore traits.
        assert!(resolved.create_factory().is_none());
    }

    #[test]
    fn dxcore_loader_caches_resolution_across_polls() {
        let slot = OnceLock::new();
        let loads = Cell::new(0u32);
        let first = cached_dxcore_api(&slot, || {
            loads.set(loads.get() + 1);
            Some(DxCoreApi {
                _module: fake_module_handle(),
                create_factory: fake_dxcore_create_factory,
            })
        });
        let second = cached_dxcore_api(&slot, || {
            loads.set(loads.get() + 1);
            Some(DxCoreApi {
                _module: fake_module_handle(),
                create_factory: fake_dxcore_create_factory,
            })
        });
        assert_eq!(loads.get(), 1);
        let first = first.expect("cached API");
        let second = second.expect("cached API");
        assert!(std::ptr::eq(first, second));
    }

    #[test]
    fn missing_dxcore_factory_yields_default_traits_without_fabrication() {
        let traits = query_dxcore_traits(None, AdapterLuid::new(0, 1));
        assert_eq!(traits, AdapterTraits::default());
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
    fn selects_process_memory_counter_for_memory_model() {
        assert_eq!(
            ProcessMemoryCounter::for_memory_model(MemoryModel::Discrete),
            ProcessMemoryCounter::Dedicated
        );
        assert_eq!(
            ProcessMemoryCounter::for_memory_model(MemoryModel::Unified),
            ProcessMemoryCounter::Shared
        );
        assert_eq!(
            ProcessMemoryCounter::for_memory_model(MemoryModel::Unknown),
            ProcessMemoryCounter::Dedicated
        );
        assert_eq!(ProcessMemoryCounter::Dedicated.label(), "Dedicated Usage");
        assert_eq!(ProcessMemoryCounter::Shared.label(), "Shared Usage");
    }

    #[test]
    fn process_counter_filters_by_adapter_luid_and_skips_invalid_values() {
        let adapter_luid = AdapterLuid::new(0, 0x14C41);
        let mut by_pid = HashMap::new();
        accumulate_process_counter_item(
            &mut by_pid,
            adapter_luid,
            PDH_STATUS_VALID_DATA,
            1024,
            Some("pid_100_luid_0x00000000_0x00014C41_phys_0"),
        );
        accumulate_process_counter_item(
            &mut by_pid,
            adapter_luid,
            PDH_STATUS_NEW_DATA,
            512,
            Some("pid_100_luid_0x00000000_0x00014C41_phys_1"),
        );
        accumulate_process_counter_item(
            &mut by_pid,
            adapter_luid,
            PDH_STATUS_VALID_DATA,
            4096,
            Some("pid_200_luid_0x00000000_0x00016010_phys_0"),
        );
        accumulate_process_counter_item(
            &mut by_pid,
            adapter_luid,
            PDH_STATUS_VALID_DATA,
            0,
            Some("pid_300_luid_0x00000000_0x00014C41_phys_0"),
        );
        accumulate_process_counter_item(
            &mut by_pid,
            adapter_luid,
            PDH_STATUS_VALID_DATA,
            -1,
            Some("pid_400_luid_0x00000000_0x00014C41_phys_0"),
        );
        accumulate_process_counter_item(
            &mut by_pid,
            adapter_luid,
            PDH_CSTATUS_NO_COUNTER,
            2048,
            Some("pid_500_luid_0x00000000_0x00014C41_phys_0"),
        );
        accumulate_process_counter_item(
            &mut by_pid,
            adapter_luid,
            PDH_STATUS_VALID_DATA,
            2048,
            Some("not-a-process-instance"),
        );
        assert_eq!(by_pid.get(&100), Some(&1536));
        assert_eq!(by_pid.len(), 1);
    }

    #[test]
    fn process_counter_without_matching_data_is_empty_not_zero() {
        let adapter_luid = AdapterLuid::new(0, 0x14C41);
        let mut by_pid = HashMap::new();
        accumulate_process_counter_item(
            &mut by_pid,
            adapter_luid,
            PDH_STATUS_VALID_DATA,
            4096,
            Some("pid_200_luid_0x00000000_0x00016010_phys_0"),
        );
        accumulate_process_counter_item(
            &mut by_pid,
            adapter_luid,
            PDH_STATUS_VALID_DATA,
            0,
            Some("pid_300_luid_0x00000000_0x00014C41_phys_0"),
        );
        assert!(by_pid.is_empty());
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
                        values.sort_unstable_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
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
