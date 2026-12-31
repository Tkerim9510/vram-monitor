//! Vendor-neutral adapter model, explicit metric availability, and pure merge logic.
//!
//! Hardware readers produce plain discovery and memory readings; the functions
//! in this module combine them into immutable snapshots without performing I/O.

use std::collections::BTreeMap;
use std::fmt;

use crate::error::{Diagnostic, DiagnosticId};

pub const NVIDIA_VENDOR_ID: u32 = 0x10DE;
pub const AMD_VENDOR_ID: u32 = 0x1002;
pub const INTEL_VENDOR_ID: u32 = 0x8086;
pub const MICROSOFT_VENDOR_ID: u32 = 0x1414;

/// Session-scoped adapter identifier matching DXGI and PDH LUID encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AdapterLuid {
    /// High 32 bits of the 64-bit locally unique identifier.
    pub high: u32,
    /// Low 32 bits of the 64-bit locally unique identifier.
    pub low: u32,
}

impl AdapterLuid {
    pub const fn new(high: u32, low: u32) -> Self {
        Self { high, low }
    }

    #[allow(dead_code)]
    pub const fn to_u64(self) -> u64 {
        ((self.high as u64) << 32) | self.low as u64
    }
}

impl fmt::Display for AdapterLuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:08X}:0x{:08X}", self.high, self.low)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
    Microsoft,
    Other(u32),
}

impl Vendor {
    pub const fn from_id(vendor_id: u32) -> Self {
        match vendor_id {
            NVIDIA_VENDOR_ID => Self::Nvidia,
            AMD_VENDOR_ID => Self::Amd,
            INTEL_VENDOR_ID => Self::Intel,
            MICROSOFT_VENDOR_ID => Self::Microsoft,
            other => Self::Other(other),
        }
    }

    #[allow(dead_code)]
    pub const fn id(self) -> u32 {
        match self {
            Self::Nvidia => NVIDIA_VENDOR_ID,
            Self::Amd => AMD_VENDOR_ID,
            Self::Intel => INTEL_VENDOR_ID,
            Self::Microsoft => MICROSOFT_VENDOR_ID,
            Self::Other(id) => id,
        }
    }
}

impl fmt::Display for Vendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nvidia => write!(f, "NVIDIA"),
            Self::Amd => write!(f, "AMD"),
            Self::Intel => write!(f, "Intel"),
            Self::Microsoft => write!(f, "Microsoft"),
            Self::Other(id) => write!(f, "Other (0x{id:04X})"),
        }
    }
}

/// Vendor classification entry point kept as a pure free function for callers
/// that build descriptors from plain hardware data.
pub const fn classify_vendor(vendor_id: u32) -> Vendor {
    Vendor::from_id(vendor_id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AdapterIds {
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
    pub revision: u32,
}

/// Stable identity used to resolve a persisted adapter preference across reboots.
/// LUIDs are session-scoped and are not part of this key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StableAdapterKey {
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
    pub name: String,
    pub occurrence_index: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryPool {
    Dedicated,
    Shared,
}

impl MemoryPool {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dedicated => "Dedicated GPU memory",
            Self::Shared => "Shared GPU memory",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Dedicated => "Dedicated",
            Self::Shared => "Shared",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryModel {
    Discrete,
    Unified,
}

impl MemoryModel {
    /// Integrated or unified-memory adapters report little or no dedicated
    /// video memory and a much larger shared system-memory pool.
    pub const fn classify(dedicated_total: u64, shared_total: u64) -> Self {
        if dedicated_total == 0
            || (shared_total > 0 && shared_total >= dedicated_total.saturating_mul(2))
        {
            Self::Unified
        } else {
            Self::Discrete
        }
    }

    pub const fn primary_pool(self) -> MemoryPool {
        match self {
            Self::Discrete => MemoryPool::Dedicated,
            Self::Unified => MemoryPool::Shared,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Discrete => "Discrete",
            Self::Unified => "Unified",
        }
    }
}

/// Vendor-neutral adapter description captured from DXGI during discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterDescriptor {
    /// Session-scoped identifier; never persisted as an adapter preference.
    pub luid: AdapterLuid,
    /// Reboot-stable identity tuple for future preference persistence.
    pub stable_key: StableAdapterKey,
    pub name: String,
    pub vendor: Vendor,
    pub ids: AdapterIds,
    pub is_primary: bool,
    pub dedicated_total: u64,
    pub shared_total: u64,
    pub memory_model: MemoryModel,
}

impl AdapterDescriptor {
    pub fn new(
        luid: AdapterLuid,
        stable_key: StableAdapterKey,
        name: impl Into<String>,
        ids: AdapterIds,
        is_primary: bool,
        dedicated_total: u64,
        shared_total: u64,
    ) -> Self {
        let name = name.into();
        let stable_key = StableAdapterKey {
            name: if stable_key.name.is_empty() {
                name.clone()
            } else {
                stable_key.name
            },
            ..stable_key
        };
        Self {
            luid,
            stable_key,
            name,
            vendor: classify_vendor(ids.vendor_id),
            ids,
            is_primary,
            dedicated_total,
            shared_total,
            memory_model: MemoryModel::classify(dedicated_total, shared_total),
        }
    }
}

/// Explicit metric availability. `Unavailable` is never equivalent to zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading<T> {
    Value(T),
    Unavailable(UnavailableReason),
}

impl<T> Reading<T> {
    pub const fn value(&self) -> Option<&T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Unavailable(_) => None,
        }
    }

    pub const fn is_available(&self) -> bool {
        matches!(self, Self::Value(_))
    }

    pub const fn reason(&self) -> Option<UnavailableReason> {
        match self {
            Self::Value(_) => None,
            Self::Unavailable(reason) => Some(*reason),
        }
    }
}

/// Explicit reasons a metric or capability is unavailable. Some variants are
/// reserved for backend/UI states that land in later PRs.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnavailableReason {
    Unsupported,
    CounterMissing,
    AccessDenied,
    /// The owning snapshot's diagnostics list contains the details at this index.
    InitFailed(DiagnosticId),
    DeviceRemoved,
    NotApplicable,
    NoData,
    /// Backend for this metric is intentionally not wired in this build yet.
    NotImplemented,
}

impl UnavailableReason {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::CounterMissing => "GPU counter missing",
            Self::AccessDenied => "access denied",
            Self::InitFailed(_) => "backend initialization failed",
            Self::DeviceRemoved => "device removed",
            Self::NotApplicable => "not applicable",
            Self::NoData => "no data reported",
            Self::NotImplemented => "not available yet",
        }
    }
}

impl fmt::Display for UnavailableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Metric {
    AdapterCapacity,
    DedicatedUsage,
    SharedUsage,
    PerProcessMemory,
}

impl Metric {
    #[allow(dead_code)]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AdapterCapacity => "Adapter capacity",
            Self::DedicatedUsage => "Dedicated usage",
            Self::SharedUsage => "Shared usage",
            Self::PerProcessMemory => "Per-process memory",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Dxgi,
    PdhAdapterMemory,
    PdhProcessMemory,
    Nvml,
}

impl Source {
    #[allow(dead_code)]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dxgi => "DXGI",
            Self::PdhAdapterMemory => "PDH GPU Adapter Memory",
            Self::PdhProcessMemory => "PDH GPU Process Memory",
            Self::Nvml => "NVML",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityState {
    Available,
    Unavailable(UnavailableReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub metric: Metric,
    pub source: Source,
    pub state: CapabilityState,
}

impl Capability {
    pub const fn available(metric: Metric, source: Source) -> Self {
        Self {
            metric,
            source,
            state: CapabilityState::Available,
        }
    }

    pub const fn unavailable(metric: Metric, source: Source, reason: UnavailableReason) -> Self {
        Self {
            metric,
            source,
            state: CapabilityState::Unavailable(reason),
        }
    }

    pub fn from_reading<T>(metric: Metric, source: Source, reading: &Reading<T>) -> Self {
        match reading {
            Reading::Value(_) => Self::available(metric, source),
            Reading::Unavailable(reason) => Self::unavailable(metric, source, *reason),
        }
    }

    #[allow(dead_code)]
    pub const fn is_available(self) -> bool {
        matches!(self.state, CapabilityState::Available)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PerProcessSource {
    Nvml,
    WindowsCounters,
    Mixed,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRow {
    pub pid: u32,
    pub name: Option<String>,
    pub start_time: Option<u64>,
    pub memory: Reading<u64>,
    pub source: Option<Source>,
}

impl ProcessRow {
    /// Termination requires both a process name and creation time so the
    /// existing PID + start-time identity check can be enforced.
    pub const fn can_terminate(&self) -> bool {
        self.name.is_some() && self.start_time.is_some()
    }

    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or("unknown")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessData {
    Available(Vec<ProcessRow>),
    Unavailable(UnavailableReason),
}

impl ProcessData {
    pub const fn is_available(&self) -> bool {
        matches!(self, Self::Available(_))
    }

    pub fn rows(&self) -> Option<&[ProcessRow]> {
        match self {
            Self::Available(rows) => Some(rows),
            Self::Unavailable(_) => None,
        }
    }

    pub const fn reason(&self) -> Option<UnavailableReason> {
        match self {
            Self::Available(_) => None,
            Self::Unavailable(reason) => Some(*reason),
        }
    }
}

pub fn per_process_source(processes: &ProcessData) -> PerProcessSource {
    let ProcessData::Available(rows) = processes else {
        return PerProcessSource::Unavailable;
    };
    let mut nvml = false;
    let mut counters = false;
    for row in rows {
        match row.source {
            Some(Source::Nvml) => nvml = true,
            Some(Source::PdhProcessMemory) => counters = true,
            _ => {}
        }
    }
    match (nvml, counters) {
        (true, true) => PerProcessSource::Mixed,
        (true, false) => PerProcessSource::Nvml,
        (false, true) => PerProcessSource::WindowsCounters,
        (false, false) => PerProcessSource::Unavailable,
    }
}

/// Per-adapter adapter-memory values read from the PDH GPU Adapter Memory set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdapterMemoryReading {
    pub dedicated_used: Reading<u64>,
    pub shared_used: Reading<u64>,
}

/// Result of one PDH GPU Adapter Memory poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryReadings {
    /// Whether the dedicated-usage counter was readable during this poll.
    pub dedicated_state: Reading<()>,
    /// Whether the shared-usage counter was readable during this poll.
    pub shared_state: Reading<()>,
    /// Per-LUID values; absent LUIDs are reported as unavailable, never zero.
    pub adapters: BTreeMap<AdapterLuid, AdapterMemoryReading>,
    pub diagnostics: Vec<Diagnostic>,
}

impl MemoryReadings {
    /// Builds a result where both adapter-memory counters are unavailable.
    pub fn unavailable(reason: UnavailableReason, diagnostic: Option<Diagnostic>) -> Self {
        let mut diagnostics = Vec::new();
        let state = match diagnostic {
            Some(diagnostic) => {
                diagnostics.push(diagnostic);
                Reading::Unavailable(UnavailableReason::InitFailed(DiagnosticId(0)))
            }
            None => Reading::Unavailable(reason),
        };
        Self {
            dedicated_state: state,
            shared_state: state,
            adapters: BTreeMap::new(),
            diagnostics,
        }
    }
}

/// Plain result of one DXGI adapter discovery pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryResult {
    pub adapters: Vec<AdapterDescriptor>,
    /// Adapter LUIDs deliberately skipped (for example software adapters) so
    /// PDH instance tracking does not mistake them for hot-plugged hardware.
    pub ignored_luids: Vec<AdapterLuid>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Per-adapter immutable snapshot consumed by the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterSnapshot {
    pub descriptor: AdapterDescriptor,
    pub dedicated_used: Reading<u64>,
    pub shared_used: Reading<u64>,
    pub processes: ProcessData,
    pub capabilities: Vec<Capability>,
    pub diagnostics: Vec<Diagnostic>,
}

impl AdapterSnapshot {
    #[allow(dead_code)]
    pub fn luid(&self) -> AdapterLuid {
        self.descriptor.luid
    }

    pub fn name(&self) -> &str {
        &self.descriptor.name
    }

    #[allow(dead_code)]
    pub fn vendor(&self) -> Vendor {
        self.descriptor.vendor
    }

    pub fn is_primary(&self) -> bool {
        self.descriptor.is_primary
    }

    pub fn memory_model(&self) -> MemoryModel {
        self.descriptor.memory_model
    }

    pub fn primary_pool(&self) -> MemoryPool {
        self.descriptor.memory_model.primary_pool()
    }

    pub fn primary_used(&self) -> Reading<u64> {
        match self.primary_pool() {
            MemoryPool::Dedicated => self.dedicated_used,
            MemoryPool::Shared => self.shared_used,
        }
    }

    pub fn primary_total(&self) -> u64 {
        match self.primary_pool() {
            MemoryPool::Dedicated => self.descriptor.dedicated_total,
            MemoryPool::Shared => self.descriptor.shared_total,
        }
    }

    #[allow(dead_code)]
    pub fn capability(&self, metric: Metric, source: Source) -> Option<Capability> {
        self.capabilities
            .iter()
            .copied()
            .find(|capability| capability.metric == metric && capability.source == source)
    }

    #[allow(dead_code)]
    pub fn diagnostic(&self, id: DiagnosticId) -> Option<&Diagnostic> {
        self.diagnostics.get(id.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppState {
    Detecting,
    Ready,
    NoAdapters(Diagnostic),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppSnapshot {
    pub adapters: Vec<AdapterSnapshot>,
    pub state: AppState,
}

impl AppSnapshot {
    pub fn detecting() -> Self {
        Self {
            adapters: Vec::new(),
            state: AppState::Detecting,
        }
    }

    pub fn ready(adapters: Vec<AdapterSnapshot>) -> Self {
        Self {
            adapters,
            state: AppState::Ready,
        }
    }

    pub fn no_adapters(diagnostic: Diagnostic) -> Self {
        Self {
            adapters: Vec::new(),
            state: AppState::NoAdapters(diagnostic),
        }
    }

    /// Chooses the DXGI primary adapter; never silently picks the largest GPU.
    pub fn primary_adapter(&self) -> Option<&AdapterSnapshot> {
        self.adapters
            .iter()
            .find(|adapter| adapter.is_primary())
            .or_else(|| self.adapters.first())
    }

    pub fn process_data(&self) -> Option<&ProcessData> {
        self.primary_adapter().map(|adapter| &adapter.processes)
    }
}

fn resolve_metric(
    luid: AdapterLuid,
    counter_state: Reading<()>,
    adapters: &BTreeMap<AdapterLuid, AdapterMemoryReading>,
    select: impl FnOnce(&AdapterMemoryReading) -> Reading<u64>,
) -> Reading<u64> {
    match counter_state {
        Reading::Value(()) => match adapters.get(&luid) {
            Some(reading) => select(reading),
            None => Reading::Unavailable(UnavailableReason::NoData),
        },
        Reading::Unavailable(reason) => Reading::Unavailable(reason),
    }
}

fn process_capabilities(processes: &ProcessData) -> Vec<Capability> {
    match processes {
        ProcessData::Unavailable(reason) => vec![Capability::unavailable(
            Metric::PerProcessMemory,
            Source::PdhProcessMemory,
            *reason,
        )],
        ProcessData::Available(rows) => {
            let mut capabilities = Vec::new();
            if rows.iter().any(|row| row.source == Some(Source::Nvml)) {
                capabilities.push(Capability::available(
                    Metric::PerProcessMemory,
                    Source::Nvml,
                ));
            }
            if rows
                .iter()
                .any(|row| row.source == Some(Source::PdhProcessMemory))
                || capabilities.is_empty()
            {
                capabilities.push(Capability::available(
                    Metric::PerProcessMemory,
                    Source::PdhProcessMemory,
                ));
            }
            capabilities
        }
    }
}

/// Pure merge of one discovered adapter with PDH adapter-memory readings and
/// process data. Missing readings stay explicitly unavailable.
pub fn merge_adapter_snapshot(
    descriptor: AdapterDescriptor,
    memory: &MemoryReadings,
    processes: ProcessData,
    extra_diagnostics: Vec<Diagnostic>,
) -> AdapterSnapshot {
    let luid = descriptor.luid;
    let dedicated_used =
        resolve_metric(luid, memory.dedicated_state, &memory.adapters, |reading| {
            reading.dedicated_used
        });
    let shared_used = resolve_metric(luid, memory.shared_state, &memory.adapters, |reading| {
        reading.shared_used
    });

    let mut capabilities = vec![
        Capability::available(Metric::AdapterCapacity, Source::Dxgi),
        Capability::from_reading(
            Metric::DedicatedUsage,
            Source::PdhAdapterMemory,
            &dedicated_used,
        ),
        Capability::from_reading(Metric::SharedUsage, Source::PdhAdapterMemory, &shared_used),
    ];
    capabilities.extend(process_capabilities(&processes));

    let mut diagnostics = memory.diagnostics.clone();
    diagnostics.extend(
        extra_diagnostics
            .into_iter()
            .filter(|diagnostic| diagnostic.applies_to(luid)),
    );

    AdapterSnapshot {
        descriptor,
        dedicated_used,
        shared_used,
        processes,
        capabilities,
        diagnostics,
    }
}

/// Pure application merge for a discovery result and backend polls. Process
/// data is supplied per adapter by the caller; all other adapters stay
/// explicitly unavailable.
pub fn build_app_snapshot(
    discovery: &DiscoveryResult,
    memory: &MemoryReadings,
    mut processes_for: impl FnMut(&AdapterDescriptor) -> (ProcessData, Vec<Diagnostic>),
) -> AppSnapshot {
    if discovery.adapters.is_empty() {
        let diagnostic = discovery.diagnostics.first().cloned().unwrap_or_else(|| {
            Diagnostic::new(
                crate::error::DiagnosticCategory::Discovery,
                "EnumAdapters1",
                crate::error::Backend::Dxgi,
                "No supported display adapters found",
            )
        });
        return AppSnapshot::no_adapters(diagnostic);
    }

    let adapters = discovery
        .adapters
        .iter()
        .map(|descriptor| {
            let (processes, extra_diagnostics) = processes_for(descriptor);
            let mut extra_diagnostics = extra_diagnostics;
            extra_diagnostics.extend(
                discovery
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.applies_to(descriptor.luid))
                    .cloned(),
            );
            merge_adapter_snapshot(descriptor.clone(), memory, processes, extra_diagnostics)
        })
        .collect();
    AppSnapshot::ready(adapters)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdhAdapterInstance {
    pub luid: AdapterLuid,
    pub phys: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdhProcessInstance {
    pub pid: u32,
    pub luid: AdapterLuid,
    pub phys: u32,
}

fn parse_hex_u32(text: &str) -> Option<u32> {
    let hex = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))?;
    if hex.is_empty() || hex.len() > 8 {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

/// Parses `luid_0x<high>_0x<low>_phys_<n>` adapter instance names.
pub fn parse_adapter_instance(name: &str) -> Option<PdhAdapterInstance> {
    let mut parts = name.split('_');
    if !parts.next()?.eq_ignore_ascii_case("luid") {
        return None;
    }
    let high = parse_hex_u32(parts.next()?)?;
    let low = parse_hex_u32(parts.next()?)?;
    if !parts.next()?.eq_ignore_ascii_case("phys") {
        return None;
    }
    let phys = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(PdhAdapterInstance {
        luid: AdapterLuid { high, low },
        phys,
    })
}

/// Parses `pid_<pid>_luid_0x<high>_0x<low>_phys_<n>` process instance names.
pub fn parse_process_instance(name: &str) -> Option<PdhProcessInstance> {
    let mut parts = name.split('_');
    if !parts.next()?.eq_ignore_ascii_case("pid") {
        return None;
    }
    let pid = parts.next()?.parse::<u32>().ok()?;
    if !parts.next()?.eq_ignore_ascii_case("luid") {
        return None;
    }
    let high = parse_hex_u32(parts.next()?)?;
    let low = parse_hex_u32(parts.next()?)?;
    if !parts.next()?.eq_ignore_ascii_case("phys") {
        return None;
    }
    let phys = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(PdhProcessInstance {
        pid,
        luid: AdapterLuid { high, low },
        phys,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{Backend, DiagnosticCategory, ErrorCode};

    fn ids(vendor_id: u32, device_id: u32) -> AdapterIds {
        AdapterIds {
            vendor_id,
            device_id,
            subsys_id: 0x40FA_1458,
            revision: 0xA1,
        }
    }

    fn descriptor(
        luid: AdapterLuid,
        name: &str,
        ids: AdapterIds,
        primary: bool,
        dedicated_total: u64,
        shared_total: u64,
    ) -> AdapterDescriptor {
        AdapterDescriptor::new(
            luid,
            StableAdapterKey {
                vendor_id: ids.vendor_id,
                device_id: ids.device_id,
                subsys_id: ids.subsys_id,
                name: String::new(),
                occurrence_index: 0,
            },
            name,
            ids,
            primary,
            dedicated_total,
            shared_total,
        )
    }

    fn empty_memory() -> MemoryReadings {
        MemoryReadings {
            dedicated_state: Reading::Value(()),
            shared_state: Reading::Value(()),
            adapters: BTreeMap::new(),
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn classifies_vendors() {
        assert_eq!(classify_vendor(0x10DE), Vendor::Nvidia);
        assert_eq!(classify_vendor(0x1002), Vendor::Amd);
        assert_eq!(classify_vendor(0x8086), Vendor::Intel);
        assert_eq!(classify_vendor(0x1414), Vendor::Microsoft);
        assert_eq!(classify_vendor(0x1234), Vendor::Other(0x1234));
        assert_eq!(Vendor::Amd.id(), 0x1002);
        assert_eq!(Vendor::Other(0x1234).id(), 0x1234);
        assert_eq!(Vendor::Amd.to_string(), "AMD");
    }

    #[test]
    fn classifies_memory_models() {
        // AMD RX 7700 XT class discrete adapter.
        assert_eq!(
            MemoryModel::classify(12 * 1024 * 1024 * 1024, 16 * 1024 * 1024 * 1024),
            MemoryModel::Discrete
        );
        // Integrated GPU with no dedicated pool.
        assert_eq!(
            MemoryModel::classify(0, 16 * 1024 * 1024 * 1024),
            MemoryModel::Unified
        );
        // Integrated GPU with a small dedicated carve-out and large shared pool.
        assert_eq!(
            MemoryModel::classify(128 * 1024 * 1024, 16 * 1024 * 1024 * 1024),
            MemoryModel::Unified
        );
        assert_eq!(MemoryModel::classify(0, 0), MemoryModel::Unified);
        assert_eq!(
            MemoryModel::classify(8 * 1024 * 1024 * 1024, 0),
            MemoryModel::Discrete
        );
        assert_eq!(MemoryModel::Discrete.primary_pool(), MemoryPool::Dedicated);
        assert_eq!(MemoryModel::Unified.primary_pool(), MemoryPool::Shared);
    }

    #[test]
    fn descriptor_derives_vendor_memory_model_and_stable_key_name() {
        let descriptor = descriptor(
            AdapterLuid::new(0, 0x14C41),
            "AMD Radeon RX 7700 XT",
            ids(AMD_VENDOR_ID, 0x7480),
            true,
            12 * 1024 * 1024 * 1024,
            16 * 1024 * 1024 * 1024,
        );
        assert_eq!(descriptor.vendor, Vendor::Amd);
        assert_eq!(descriptor.memory_model, MemoryModel::Discrete);
        assert_eq!(descriptor.stable_key.name, "AMD Radeon RX 7700 XT");
        assert_eq!(descriptor.luid.to_u64(), 0x14C41);
    }

    #[test]
    fn parses_adapter_and_process_luid_instance_names() {
        assert_eq!(
            parse_adapter_instance("luid_0x00000000_0x00014c41_phys_0"),
            Some(PdhAdapterInstance {
                luid: AdapterLuid::new(0, 0x0001_4C41),
                phys: 0,
            })
        );
        assert_eq!(
            parse_adapter_instance("luid_0x80000001_0xABCDEF01_phys_2"),
            Some(PdhAdapterInstance {
                luid: AdapterLuid::new(0x8000_0001, 0xABCD_EF01),
                phys: 2,
            })
        );
        assert_eq!(
            parse_process_instance("pid_44968_luid_0x00000000_0x00016A7B_phys_0"),
            Some(PdhProcessInstance {
                pid: 44968,
                luid: AdapterLuid::new(0, 0x0001_6A7B),
                phys: 0,
            })
        );
        assert_eq!(
            parse_process_instance("pid_7_luid_0x80000001_0xABCDEF01_phys_2"),
            Some(PdhProcessInstance {
                pid: 7,
                luid: AdapterLuid::new(0x8000_0001, 0xABCD_EF01),
                phys: 2,
            })
        );
    }

    #[test]
    fn rejects_malformed_instance_names() {
        assert_eq!(parse_adapter_instance("luid_0x0_0x1_phys_0_extra"), None);
        assert_eq!(parse_adapter_instance("luid_0x0_123_phys_0"), None);
        assert_eq!(parse_adapter_instance("luid_0x0_0x123456789_phys_0"), None);
        assert_eq!(parse_adapter_instance("luid_0x0_0x1_gpu_0"), None);
        assert_eq!(parse_adapter_instance(""), None);
        assert_eq!(
            parse_process_instance("luid_0x00000000_0x00016A7B_phys_0"),
            None
        );
        assert_eq!(parse_process_instance("pid__luid_0x0_0x1_phys_0"), None);
        assert_eq!(
            parse_process_instance("pid_5_luid_0x0_0x1_phys_0_extra"),
            None
        );
        assert_eq!(parse_process_instance("pid_5_luid_123_0x1_phys_0"), None);
        assert_eq!(
            parse_process_instance("pid_5_luid_0x123456789_0x1_phys_0"),
            None
        );
        assert_eq!(parse_process_instance("pid_5_luid_0x0_0x1_gpu_0"), None);
    }

    #[test]
    fn reading_distinguishes_unavailable_from_zero() {
        let zero = Reading::Value(0u64);
        let unavailable = Reading::<u64>::Unavailable(UnavailableReason::CounterMissing);
        assert_eq!(zero.value(), Some(&0));
        assert!(zero.is_available());
        assert_eq!(zero.reason(), None);
        assert_eq!(unavailable.value(), None);
        assert!(!unavailable.is_available());
        assert_eq!(
            unavailable.reason(),
            Some(UnavailableReason::CounterMissing)
        );
    }

    #[test]
    fn merge_never_turns_missing_counter_data_into_zero() {
        let luid = AdapterLuid::new(0, 0x14C41);
        let descriptor = descriptor(
            luid,
            "AMD Radeon RX 7700 XT",
            ids(AMD_VENDOR_ID, 0x7480),
            true,
            12 * 1024 * 1024 * 1024,
            16 * 1024 * 1024 * 1024,
        );
        let snapshot = merge_adapter_snapshot(
            descriptor,
            &empty_memory(),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
        );
        assert_eq!(
            snapshot.dedicated_used,
            Reading::Unavailable(UnavailableReason::NoData)
        );
        assert_eq!(
            snapshot.shared_used,
            Reading::Unavailable(UnavailableReason::NoData)
        );
        assert_eq!(snapshot.descriptor.dedicated_total, 12 * 1024 * 1024 * 1024);
        assert!(
            snapshot
                .capability(Metric::AdapterCapacity, Source::Dxgi)
                .unwrap()
                .is_available()
        );
        assert!(
            !snapshot
                .capability(Metric::DedicatedUsage, Source::PdhAdapterMemory)
                .unwrap()
                .is_available()
        );
        assert!(
            !snapshot
                .capability(Metric::SharedUsage, Source::PdhAdapterMemory)
                .unwrap()
                .is_available()
        );
    }

    #[test]
    fn merge_preserves_real_zero_and_matches_only_own_luid() {
        let luid = AdapterLuid::new(0, 0x14C41);
        let other = AdapterLuid::new(0, 0x16010);
        let descriptor = descriptor(
            luid,
            "AMD Radeon RX 7700 XT",
            ids(AMD_VENDOR_ID, 0x7480),
            true,
            12 * 1024 * 1024 * 1024,
            0,
        );
        let mut memory = empty_memory();
        memory.adapters.insert(
            luid,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(0),
                shared_used: Reading::Unavailable(UnavailableReason::NoData),
            },
        );
        memory.adapters.insert(
            other,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(900),
                shared_used: Reading::Value(100),
            },
        );
        let snapshot = merge_adapter_snapshot(
            descriptor,
            &memory,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
        );
        assert_eq!(snapshot.dedicated_used, Reading::Value(0));
        assert_eq!(
            snapshot.shared_used,
            Reading::Unavailable(UnavailableReason::NoData)
        );
        assert!(
            snapshot
                .capability(Metric::DedicatedUsage, Source::PdhAdapterMemory)
                .unwrap()
                .is_available()
        );
        assert!(
            !snapshot
                .capability(Metric::SharedUsage, Source::PdhAdapterMemory)
                .unwrap()
                .is_available()
        );
    }

    #[test]
    fn missing_counter_object_keeps_adapter_capacity_and_marks_only_usage_unavailable() {
        let luid = AdapterLuid::new(0, 0x14C41);
        let descriptor = descriptor(
            luid,
            "AMD Radeon RX 7700 XT",
            ids(AMD_VENDOR_ID, 0x7480),
            true,
            12 * 1024 * 1024 * 1024,
            16 * 1024 * 1024 * 1024,
        );
        let mut memory = MemoryReadings {
            dedicated_state: Reading::Unavailable(UnavailableReason::CounterMissing),
            shared_state: Reading::Unavailable(UnavailableReason::CounterMissing),
            adapters: BTreeMap::new(),
            diagnostics: vec![
                Diagnostic::new(
                    DiagnosticCategory::BackendInit,
                    "PdhAddEnglishCounterW",
                    Backend::Pdh,
                    "GPU Adapter Memory counters unavailable",
                )
                .with_code(ErrorCode::pdh(0xC000_0BB9)),
            ],
        };
        memory.adapters.insert(
            luid,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(2048),
                shared_used: Reading::Value(128),
            },
        );
        let snapshot = merge_adapter_snapshot(
            descriptor,
            &memory,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
        );
        assert_eq!(snapshot.descriptor.dedicated_total, 12 * 1024 * 1024 * 1024);
        assert_eq!(
            snapshot.dedicated_used,
            Reading::Unavailable(UnavailableReason::CounterMissing)
        );
        assert_eq!(
            snapshot.shared_used,
            Reading::Unavailable(UnavailableReason::CounterMissing)
        );
        assert!(
            snapshot
                .capability(Metric::AdapterCapacity, Source::Dxgi)
                .unwrap()
                .is_available()
        );
        assert_eq!(snapshot.diagnostics.len(), 1);
    }

    #[test]
    fn merge_attaches_extra_diagnostics_only_to_matching_adapter() {
        let luid = AdapterLuid::new(0, 0x14C41);
        let other = AdapterLuid::new(0, 0x16010);
        let descriptor = descriptor(
            luid,
            "AMD Radeon RX 7700 XT",
            ids(AMD_VENDOR_ID, 0x7480),
            true,
            12 * 1024 * 1024 * 1024,
            0,
        );
        let extra = vec![
            Diagnostic::new(
                DiagnosticCategory::ProcessEnumeration,
                "process list",
                Backend::Process,
                "for this adapter",
            )
            .with_adapter(luid),
            Diagnostic::new(
                DiagnosticCategory::ProcessEnumeration,
                "process list",
                Backend::Process,
                "for other adapter",
            )
            .with_adapter(other),
        ];
        let snapshot = merge_adapter_snapshot(
            descriptor,
            &empty_memory(),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            extra,
        );
        assert_eq!(snapshot.diagnostics.len(), 1);
        assert_eq!(snapshot.diagnostics[0].message, "for this adapter");
    }

    #[test]
    fn primary_selection_uses_discovery_flag_not_largest_memory() {
        let primary = descriptor(
            AdapterLuid::new(0, 0x16010),
            "Intel(R) UHD Graphics 770",
            ids(INTEL_VENDOR_ID, 0x4680),
            true,
            0,
            16 * 1024 * 1024 * 1024,
        );
        let larger = descriptor(
            AdapterLuid::new(0, 0x14C41),
            "NVIDIA GeForce RTX 4060 Ti",
            ids(NVIDIA_VENDOR_ID, 0x2803),
            false,
            8 * 1024 * 1024 * 1024,
            16 * 1024 * 1024 * 1024,
        );
        let snapshot = build_app_snapshot(
            &DiscoveryResult {
                adapters: vec![larger, primary],
                ignored_luids: Vec::new(),
                diagnostics: Vec::new(),
            },
            &empty_memory(),
            |_| {
                (
                    ProcessData::Unavailable(UnavailableReason::NotImplemented),
                    Vec::new(),
                )
            },
        );
        assert_eq!(
            snapshot.primary_adapter().unwrap().name(),
            "Intel(R) UHD Graphics 770"
        );
        assert!(snapshot.primary_adapter().unwrap().is_primary());
    }

    #[test]
    fn primary_falls_back_to_first_adapter_without_any_primary_flag() {
        let first = descriptor(
            AdapterLuid::new(0, 1),
            "First",
            ids(AMD_VENDOR_ID, 1),
            false,
            1024,
            0,
        );
        let second = descriptor(
            AdapterLuid::new(0, 2),
            "Larger",
            ids(AMD_VENDOR_ID, 2),
            false,
            999_999,
            0,
        );
        let snapshot = AppSnapshot::ready(vec![
            merge_adapter_snapshot(
                first,
                &empty_memory(),
                ProcessData::Unavailable(UnavailableReason::NotImplemented),
                Vec::new(),
            ),
            merge_adapter_snapshot(
                second,
                &empty_memory(),
                ProcessData::Unavailable(UnavailableReason::NotImplemented),
                Vec::new(),
            ),
        ]);
        assert_eq!(snapshot.primary_adapter().unwrap().name(), "First");
    }

    #[test]
    fn no_adapters_exposes_diagnostic_and_no_process_list() {
        let diagnostic = Diagnostic::new(
            DiagnosticCategory::Discovery,
            "CreateDXGIFactory1",
            Backend::Dxgi,
            "DXGI unavailable",
        )
        .with_code(ErrorCode::hresult(0x887A0001u32 as i32));
        let snapshot = build_app_snapshot(
            &DiscoveryResult {
                adapters: Vec::new(),
                ignored_luids: Vec::new(),
                diagnostics: vec![diagnostic.clone()],
            },
            &empty_memory(),
            |_| (ProcessData::Available(Vec::new()), Vec::new()),
        );
        assert_eq!(snapshot.state, AppState::NoAdapters(diagnostic));
        assert!(snapshot.primary_adapter().is_none());
        assert!(snapshot.process_data().is_none());
    }

    #[test]
    fn unified_adapter_uses_shared_pool_as_primary_metric() {
        let luid = AdapterLuid::new(0, 0x16010);
        let descriptor = descriptor(
            luid,
            "Intel(R) UHD Graphics 770",
            ids(INTEL_VENDOR_ID, 0x4680),
            true,
            128 * 1024 * 1024,
            16 * 1024 * 1024 * 1024,
        );
        let mut memory = empty_memory();
        memory.adapters.insert(
            luid,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(64 * 1024 * 1024),
                shared_used: Reading::Value(2 * 1024 * 1024 * 1024),
            },
        );
        let snapshot = merge_adapter_snapshot(
            descriptor,
            &memory,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
        );
        assert_eq!(snapshot.memory_model(), MemoryModel::Unified);
        assert_eq!(snapshot.primary_pool(), MemoryPool::Shared);
        assert_eq!(
            snapshot.primary_used(),
            Reading::Value(2 * 1024 * 1024 * 1024)
        );
        assert_eq!(snapshot.primary_total(), 16 * 1024 * 1024 * 1024);
    }

    #[test]
    fn process_data_unavailable_is_not_an_empty_list() {
        let processes = ProcessData::Unavailable(UnavailableReason::NotImplemented);
        assert!(!processes.is_available());
        assert_eq!(processes.rows(), None);
        assert_eq!(processes.reason(), Some(UnavailableReason::NotImplemented));
        assert_eq!(
            per_process_source(&processes),
            PerProcessSource::Unavailable
        );

        let available_empty = ProcessData::Available(Vec::new());
        assert!(available_empty.is_available());
        assert_eq!(available_empty.rows(), Some(&[][..]));
        assert_eq!(
            per_process_source(&available_empty),
            PerProcessSource::Unavailable
        );

        let row = ProcessRow {
            pid: 42,
            name: Some("game.exe".to_string()),
            start_time: Some(123),
            memory: Reading::Value(0),
            source: Some(Source::PdhProcessMemory),
        };
        assert!(row.can_terminate());
        let missing_identity = ProcessRow {
            pid: 43,
            name: None,
            start_time: None,
            memory: Reading::Unavailable(UnavailableReason::NoData),
            source: None,
        };
        assert!(!missing_identity.can_terminate());
        assert_eq!(missing_identity.display_name(), "unknown");
        assert_eq!(
            per_process_source(&ProcessData::Available(vec![row])),
            PerProcessSource::WindowsCounters
        );
    }
}
