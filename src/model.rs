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
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StableAdapterKey {
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
    pub name: String,
    pub occurrence_index: u32,
}

/// Adapter characteristics queried from native Windows sources.
///
/// `None` means the corresponding property was not available on this OS or
/// could not be queried; it is deliberately distinct from a negative answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdapterTraits {
    /// DXCore `IsHardware`; `Some(false)` identifies a software adapter.
    pub is_hardware: Option<bool>,
    /// DXCore `IsIntegrated`; authoritative integrated-GPU classification.
    pub is_integrated: Option<bool>,
    /// DXCore `IsDetachable`.
    pub is_detachable: Option<bool>,
    /// Whether `IDXGIAdapter::EnumOutputs(0)` returned a display output.
    pub has_display_output: Option<bool>,
    /// D3DKMT `ADAPTERTYPE_SOFTWARE_DEVICE`.
    pub is_software_device: Option<bool>,
    /// D3DKMT `ADAPTERTYPE_INDIRECT_DISPLAY_DEVICE`.
    pub is_indirect_display_device: Option<bool>,
    /// D3DKMT `ADAPTERTYPE_PARAVIRTUALIZED`.
    pub is_paravirtualized: Option<bool>,
    /// D3DKMT `ADAPTERTYPE_COMPUTE_ONLY`.
    pub is_compute_only: Option<bool>,
    /// D3DKMT `ADAPTERTYPE_DISPLAY_SUPPORTED`.
    pub is_display_supported: Option<bool>,
    /// D3DKMT `ADAPTERTYPE_RENDER_SUPPORTED`.
    pub is_render_supported: Option<bool>,
    /// D3DKMT `ADAPTERTYPE_HYBRID_DISCRETE`.
    pub is_hybrid_discrete: Option<bool>,
    /// D3DKMT `ADAPTERTYPE_HYBRID_INTEGRATED`.
    pub is_hybrid_integrated: Option<bool>,
}

impl AdapterTraits {
    /// True when native Windows information identifies a software adapter
    /// rather than a hardware-backed device.
    pub const fn is_software(&self) -> bool {
        matches!(self.is_hardware, Some(false)) || matches!(self.is_software_device, Some(true))
    }

    /// True when native Windows information explicitly identifies an adapter
    /// that cannot render. Missing traits remain unknown rather than false.
    pub const fn is_non_render_device(&self) -> bool {
        matches!(self.is_render_supported, Some(false))
            || matches!(self.is_compute_only, Some(true))
    }

    /// True when the adapter is positively identified as physical hardware
    /// that is not paravirtualized. Used only to rank primary selection; it is
    /// never used to discard adapters.
    pub const fn is_confirmed_physical_hardware(&self) -> bool {
        if matches!(self.is_paravirtualized, Some(true)) || matches!(self.is_hardware, Some(false))
        {
            return false;
        }
        matches!(self.is_hardware, Some(true)) || matches!(self.is_paravirtualized, Some(false))
    }

    /// True when discovery should skip the adapter entirely: software,
    /// indirect-display, or explicitly non-render adapters.
    ///
    /// Paravirtualized adapters are intentionally not excluded here. GPU-P
    /// environments expose a paravirtualized render adapter as the only usable
    /// GPU, so it must remain in the inventory and is merely deprioritized by
    /// primary selection. Uncertainty remains for adapters that report
    /// `IsHardware == true` together with `ADAPTERTYPE_PARAVIRTUALIZED`, or
    /// whose render-support bits are unavailable; keeping them avoids hiding a
    /// usable virtualized GPU.
    pub const fn is_excluded_from_discovery(&self) -> bool {
        self.is_software()
            || matches!(self.is_indirect_display_device, Some(true))
            || self.is_non_render_device()
    }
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
    /// Native adapter characteristics did not establish a memory model.
    Unknown,
}

impl MemoryModel {
    /// Classifies an adapter from explicit native characteristics instead of
    /// comparing shared and dedicated capacity.
    ///
    /// DXCore `IsIntegrated` (and the D3DKMT hybrid bits) are authoritative
    /// adapter properties. Shared-system-memory capacity is never used as a
    /// proxy for integration because Windows reports roughly half of system
    /// RAM as shared memory even on discrete GPUs with large system memory.
    ///
    /// When those properties are unavailable, the only capacity-derived case
    /// accepted is an explicitly reported zero dedicated pool: a hardware
    /// adapter with no dedicated memory has no discrete pool to use. Every
    /// other unknown case stays [`MemoryModel::Unknown`], including missing
    /// capacity data and small dedicated carve-outs.
    pub const fn classify(traits: &AdapterTraits, dedicated_total: Reading<u64>) -> Self {
        if let Some(is_integrated) = traits.is_integrated {
            return if is_integrated {
                Self::Unified
            } else {
                Self::Discrete
            };
        }
        if matches!(traits.is_hybrid_integrated, Some(true)) {
            return Self::Unified;
        }
        if matches!(traits.is_hybrid_discrete, Some(true)) {
            return Self::Discrete;
        }
        match dedicated_total {
            Reading::Value(0) => Self::Unified,
            Reading::Value(_) | Reading::Unavailable(_) => Self::Unknown,
        }
    }

    pub const fn primary_pool(self) -> Option<MemoryPool> {
        match self {
            Self::Discrete => Some(MemoryPool::Dedicated),
            Self::Unified => Some(MemoryPool::Shared),
            Self::Unknown => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Discrete => "Discrete",
            Self::Unified => "Unified",
            Self::Unknown => "Unknown",
        }
    }
}

/// Capacity provenance for the value shown in the header. Numbers from
/// different sources are not interchangeable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapacityBasis {
    /// DXGI `DedicatedVideoMemory`: usable dedicated capacity of the WDDM
    /// dedicated segments. It excludes memory reserved by the driver/firmware
    /// outside those segments.
    DxgiDedicatedSegment,
    /// DXGI `SharedSystemMemory`: maximum system memory the GPU may consume;
    /// this is a limit, not a reservation.
    DxgiSharedSystemMemory,
}

impl CapacityBasis {
    pub const fn label(self) -> &'static str {
        match self {
            Self::DxgiDedicatedSegment => "DXGI dedicated segment",
            Self::DxgiSharedSystemMemory => "DXGI shared limit",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::DxgiDedicatedSegment => {
                "DXGI dedicated video memory: usable WDDM dedicated capacity; excludes driver/firmware-reserved memory"
            }
            Self::DxgiSharedSystemMemory => {
                "DXGI shared system memory: maximum shared system RAM the GPU may consume (limit, not reserved)"
            }
        }
    }
}

/// A capacity reading together with the semantics of its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capacity {
    pub total: Reading<u64>,
    pub basis: CapacityBasis,
}

impl Capacity {
    pub const fn dxgi_dedicated(total: Reading<u64>) -> Self {
        Self {
            total,
            basis: CapacityBasis::DxgiDedicatedSegment,
        }
    }

    pub const fn dxgi_shared(total: Reading<u64>) -> Self {
        Self {
            total,
            basis: CapacityBasis::DxgiSharedSystemMemory,
        }
    }
}

/// Freshness of secondary metadata cached across polling ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataFreshness {
    /// Refreshed successfully at the most recent adapter rediscovery boundary.
    Current,
    /// The most recent refresh failed; the retained value is the last
    /// successful reading and is not freshly verified.
    Stale,
    /// No successful value is available.
    Unavailable,
}

impl MetadataFreshness {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Stale => "stale",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Secondary NVIDIA device metadata (`memory_info().total`) kept separate from
/// the primary gauge capacity. NVML reports total device memory including
/// driver/firmware-reserved memory, whereas the gauge uses the usable DXGI
/// WDDM dedicated segment; the two values are never mixed in usage math.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvmlDeviceMetadata {
    pub total: Reading<u64>,
    pub freshness: MetadataFreshness,
}

impl NvmlDeviceMetadata {
    pub const fn current(total: u64) -> Self {
        Self {
            total: Reading::Value(total),
            freshness: MetadataFreshness::Current,
        }
    }

    pub const fn stale(total: u64) -> Self {
        Self {
            total: Reading::Value(total),
            freshness: MetadataFreshness::Stale,
        }
    }

    pub const fn unavailable() -> Self {
        Self {
            total: Reading::Unavailable(UnavailableReason::NoData),
            freshness: MetadataFreshness::Unavailable,
        }
    }
}

/// Exact adapter identity guarding NVML metadata cached between rediscoveries.
/// A change in any component invalidates the cached value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvmlAdapterIdentity {
    pub luid: AdapterLuid,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
}

impl NvmlAdapterIdentity {
    pub const fn from_descriptor(descriptor: &AdapterDescriptor) -> Self {
        Self {
            luid: descriptor.luid,
            vendor_id: descriptor.ids.vendor_id,
            device_id: descriptor.ids.device_id,
            subsys_id: descriptor.ids.subsys_id,
        }
    }
}

/// Explicit, documented policy for choosing the adapter shown by default.
///
/// Enumeration order is not preference information. The policy prefers
/// confirmed physical hardware over paravirtualized or unknown adapters, then
/// prefers discrete over unknown over integrated memory models, then adapters
/// with a display output, then a stable identity tie-break. It never chooses by
/// capacity alone and does not discard other adapters from the discovered
/// inventory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrimarySelectionPolicy {
    #[default]
    PhysicalThenDiscreteThenDisplayAttachedThenStableKey,
}

impl PrimarySelectionPolicy {
    #[allow(dead_code)]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PhysicalThenDiscreteThenDisplayAttachedThenStableKey => {
                "Prefer physical hardware, then discrete, display-attached, and stable identity"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdapterTotals {
    pub dedicated: Reading<u64>,
    pub shared: Reading<u64>,
}

impl AdapterTotals {
    #[allow(dead_code)]
    pub const fn known(dedicated: u64, shared: u64) -> Self {
        Self {
            dedicated: Reading::Value(dedicated),
            shared: Reading::Value(shared),
        }
    }

    pub const fn new(dedicated: Reading<u64>, shared: Reading<u64>) -> Self {
        Self { dedicated, shared }
    }
}

/// Vendor-neutral adapter description captured from DXGI/DXCore/D3DKMT during
/// discovery. Capacities remain explicit readings so missing data is never
/// represented as zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterDescriptor {
    /// Session-scoped identifier; never persisted as an adapter preference.
    pub luid: AdapterLuid,
    /// Reboot-stable identity tuple for future preference persistence.
    pub stable_key: StableAdapterKey,
    pub name: String,
    pub vendor: Vendor,
    pub ids: AdapterIds,
    pub traits: AdapterTraits,
    pub is_primary: bool,
    pub dedicated_total: Reading<u64>,
    pub shared_total: Reading<u64>,
    pub memory_model: MemoryModel,
}

impl AdapterDescriptor {
    pub fn new(
        luid: AdapterLuid,
        stable_key: StableAdapterKey,
        name: impl Into<String>,
        ids: AdapterIds,
        traits: AdapterTraits,
        is_primary: bool,
        totals: AdapterTotals,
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
            traits,
            is_primary,
            dedicated_total: totals.dedicated,
            shared_total: totals.shared,
            memory_model: MemoryModel::classify(&traits, totals.dedicated),
        }
    }
}

fn memory_model_preference_rank(model: MemoryModel) -> u8 {
    match model {
        MemoryModel::Discrete => 0,
        MemoryModel::Unknown => 1,
        MemoryModel::Unified => 2,
    }
}

fn display_output_preference_rank(has_output: Option<bool>) -> u8 {
    match has_output {
        Some(true) => 0,
        None => 1,
        Some(false) => 2,
    }
}

fn physical_hardware_preference_rank(traits: &AdapterTraits) -> u8 {
    if matches!(traits.is_paravirtualized, Some(true)) {
        2
    } else if traits.is_confirmed_physical_hardware() {
        0
    } else {
        1
    }
}

/// Total deterministic ordering used only as the final tie-break of the
/// primary selection policy. Enumeration order and LUIDs are excluded.
pub fn compare_adapter_preference(
    a: &AdapterDescriptor,
    b: &AdapterDescriptor,
) -> std::cmp::Ordering {
    physical_hardware_preference_rank(&a.traits)
        .cmp(&physical_hardware_preference_rank(&b.traits))
        .then_with(|| {
            memory_model_preference_rank(a.memory_model)
                .cmp(&memory_model_preference_rank(b.memory_model))
        })
        .then_with(|| {
            display_output_preference_rank(a.traits.has_display_output)
                .cmp(&display_output_preference_rank(b.traits.has_display_output))
        })
        .then_with(|| a.stable_key.cmp(&b.stable_key))
}

/// Returns the index of the adapter selected by the default policy, or `None`
/// when the inventory is empty.
pub fn select_primary_index(adapters: &[AdapterDescriptor]) -> Option<usize> {
    adapters
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| compare_adapter_preference(a, b))
        .map(|(index, _)| index)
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
    DeviceTotalMetadata,
    DedicatedUsage,
    SharedUsage,
    PerProcessMemory,
}

impl Metric {
    #[allow(dead_code)]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AdapterCapacity => "Adapter capacity",
            Self::DeviceTotalMetadata => "Device total metadata",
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

/// Process names that are always protected from termination, regardless of
/// their executable path. Matched by base file name, case-insensitively.
pub const PROTECTED_WINDOWS_EXECUTABLES: [&str; 7] = [
    "dwm.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "winlogon.exe",
    "smss.exe",
];

/// Returns the base executable name in lowercase.
pub fn normalize_exe_name(name: &str) -> String {
    name.rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

pub fn is_protected_process_name(name: &str) -> bool {
    let base = normalize_exe_name(name);
    PROTECTED_WINDOWS_EXECUTABLES.contains(&base.as_str())
}

/// Where a process executable lives relative to the Windows directory.
/// Classification is purely lexical and never touches the filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessLocation {
    /// Path normalized successfully and lies inside the Windows directory.
    WindowsDirectory,
    /// Path normalized successfully and lies outside the Windows directory.
    OutsideWindowsDirectory,
    /// The executable path is unavailable or cannot be normalized.
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NormalizedWindowsPath {
    root: String,
    segments: Vec<String>,
}

fn normalize_segments<'a>(parts: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut segments = Vec::new();
    for part in parts {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(part.to_ascii_lowercase()),
        }
    }
    segments
}

fn normalize_windows_path(raw: &str) -> Option<NormalizedWindowsPath> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let mut path = raw.replace('/', "\\");
    if let Some(rest) = path.strip_prefix(r"\??\") {
        path = rest.to_string();
    }
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        path = if rest
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC\\"))
        {
            format!(r"\\{}", &rest[4..])
        } else {
            rest.to_string()
        };
    }

    let bytes = path.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        let root = format!("{}:", (bytes[0] as char).to_ascii_lowercase());
        let segments = normalize_segments(path[2..].split('\\'));
        return Some(NormalizedWindowsPath { root, segments });
    }

    if let Some(rest) = path.strip_prefix(r"\\") {
        let parts: Vec<&str> = rest.split('\\').filter(|part| !part.is_empty()).collect();
        if parts.len() < 2 {
            return None;
        }
        let server = parts[0];
        let share = parts[1];
        if matches!(server, "." | "..") || matches!(share, "." | "..") {
            return None;
        }
        let root = format!(
            r"\\{}\{}",
            server.to_ascii_lowercase(),
            share.to_ascii_lowercase()
        );
        let segments = normalize_segments(parts[2..].iter().copied());
        return Some(NormalizedWindowsPath { root, segments });
    }

    None
}

fn is_inside_windows_directory(
    path: &NormalizedWindowsPath,
    windows_directory: &NormalizedWindowsPath,
) -> bool {
    path.root == windows_directory.root
        && path.segments.len() >= windows_directory.segments.len()
        && path.segments[..windows_directory.segments.len()] == windows_directory.segments
}

pub fn classify_process_path(path: Option<&str>, windows_directory: &str) -> ProcessLocation {
    let Some(windows_directory) = normalize_windows_path(windows_directory) else {
        return ProcessLocation::Unavailable;
    };
    let Some(path) = path.and_then(normalize_windows_path) else {
        return ProcessLocation::Unavailable;
    };
    if is_inside_windows_directory(&path, &windows_directory) {
        ProcessLocation::WindowsDirectory
    } else {
        ProcessLocation::OutsideWindowsDirectory
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRow {
    pub pid: u32,
    pub name: Option<String>,
    pub path: Option<String>,
    pub start_time: Option<u64>,
    pub memory: Reading<u64>,
    pub source: Option<Source>,
}

impl ProcessRow {
    pub fn is_protected(&self) -> bool {
        self.name.as_deref().is_some_and(is_protected_process_name)
    }

    pub fn location(&self, windows_directory: &str) -> ProcessLocation {
        classify_process_path(self.path.as_deref(), windows_directory)
    }

    /// Processes in the "Windows" aggregate: executable path inside the
    /// Windows directory, or a protected process name whose path is unavailable.
    pub fn in_windows_group(&self, windows_directory: &str) -> bool {
        match self.location(windows_directory) {
            ProcessLocation::WindowsDirectory => true,
            ProcessLocation::Unavailable => self.is_protected(),
            ProcessLocation::OutsideWindowsDirectory => false,
        }
    }

    /// System processes and protected names always require confirmation.
    pub fn requires_kill_confirmation(&self, windows_directory: &str) -> bool {
        self.is_protected() || self.in_windows_group(windows_directory)
    }

    /// Termination requires a process name, creation time, and a name that is
    /// not one of the protected Windows executables.
    pub fn can_terminate(&self) -> bool {
        self.name.is_some() && self.start_time.is_some() && !self.is_protected()
    }

    /// Batch actions (Kill Background Hogs) exclude every process that is
    /// protected or belongs to the Windows group.
    pub fn can_mass_terminate(&self, windows_directory: &str) -> bool {
        self.can_terminate() && !self.in_windows_group(windows_directory)
    }

    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or("unknown")
    }
}

/// Aggregate per-process GPU memory for a process group. Unavailable readings
/// are counted separately and are never added as zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessMemoryAggregate {
    Complete(u64),
    Partial { known: u64, missing: usize },
    Unavailable { missing: usize },
}

/// Sums process memory readings, preserving incomplete and fully unavailable
/// states. No filesystem or UI state is involved.
pub fn sum_process_memory<'a>(
    rows: impl IntoIterator<Item = &'a ProcessRow>,
) -> ProcessMemoryAggregate {
    let mut known = 0u64;
    let mut known_count = 0usize;
    let mut missing = 0usize;
    for row in rows {
        match row.memory {
            Reading::Value(bytes) => {
                known = known.saturating_add(bytes);
                known_count += 1;
            }
            Reading::Unavailable(_) => missing += 1,
        }
    }
    if missing == 0 {
        ProcessMemoryAggregate::Complete(known)
    } else if known_count == 0 {
        ProcessMemoryAggregate::Unavailable { missing }
    } else {
        ProcessMemoryAggregate::Partial { known, missing }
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
    /// Adapter LUIDs deliberately skipped (software, indirect-display, or
    /// non-render adapters) so PDH instance tracking does not mistake them for
    /// hot-plugged hardware.
    pub ignored_luids: Vec<AdapterLuid>,
    pub diagnostics: Vec<Diagnostic>,
    pub selection_policy: PrimarySelectionPolicy,
}

/// Per-adapter immutable snapshot consumed by the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterSnapshot {
    pub descriptor: AdapterDescriptor,
    pub dedicated_capacity: Capacity,
    pub shared_capacity: Capacity,
    /// Secondary NVIDIA device total metadata; never used as gauge capacity.
    pub nvml_device_metadata: Option<NvmlDeviceMetadata>,
    pub dedicated_used: Reading<u64>,
    pub shared_used: Reading<u64>,
    pub processes: ProcessData,
    pub capabilities: Vec<Capability>,
    pub diagnostics: Vec<Diagnostic>,
}

fn select_display_pool(
    primary_pool: Option<MemoryPool>,
    dedicated_capacity: Reading<u64>,
    shared_capacity: Reading<u64>,
    dedicated_used: Reading<u64>,
    shared_used: Reading<u64>,
) -> MemoryPool {
    if let Some(pool) = primary_pool {
        return pool;
    }
    if dedicated_capacity.is_available() || dedicated_used.is_available() {
        MemoryPool::Dedicated
    } else if shared_capacity.is_available() || shared_used.is_available() {
        MemoryPool::Shared
    } else {
        MemoryPool::Dedicated
    }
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

    /// Model-established primary pool. `None` for an unknown memory model.
    pub fn primary_pool(&self) -> Option<MemoryPool> {
        self.descriptor.memory_model.primary_pool()
    }

    /// Pool shown in the compact header gauge.
    ///
    /// Discrete models use dedicated memory and unified/integrated models use
    /// shared memory. Unknown models never silently fall back to shared memory
    /// when valid dedicated data exists; dedicated is preferred so valid
    /// dedicated information is not hidden. Both pools remain available in the
    /// tooltip.
    pub fn display_pool(&self) -> MemoryPool {
        select_display_pool(
            self.primary_pool(),
            self.dedicated_capacity.total,
            self.shared_capacity.total,
            self.dedicated_used,
            self.shared_used,
        )
    }

    pub fn primary_capacity(&self) -> Capacity {
        match self.display_pool() {
            MemoryPool::Dedicated => self.dedicated_capacity,
            MemoryPool::Shared => self.shared_capacity,
        }
    }

    pub fn primary_used(&self) -> Reading<u64> {
        match self.display_pool() {
            MemoryPool::Dedicated => self.dedicated_used,
            MemoryPool::Shared => self.shared_used,
        }
    }

    #[allow(dead_code)]
    pub fn primary_total(&self) -> Reading<u64> {
        self.primary_capacity().total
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

    /// Chooses the explicit primary flag, or applies the documented selection
    /// policy when a snapshot was constructed without one. Never picks by
    /// enumeration order or largest capacity.
    pub fn primary_adapter(&self) -> Option<&AdapterSnapshot> {
        self.adapters
            .iter()
            .find(|adapter| adapter.is_primary())
            .or_else(|| {
                self.adapters
                    .iter()
                    .min_by(|a, b| compare_adapter_preference(&a.descriptor, &b.descriptor))
            })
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

/// Per-adapter data supplied by a monitoring backend for one poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterPoll {
    pub processes: ProcessData,
    pub diagnostics: Vec<Diagnostic>,
    /// Secondary NVIDIA device total metadata kept separate from the primary
    /// gauge capacity.
    pub nvml_device_metadata: Option<NvmlDeviceMetadata>,
}

impl AdapterPoll {
    pub fn processes_unavailable(reason: UnavailableReason) -> Self {
        Self {
            processes: ProcessData::Unavailable(reason),
            diagnostics: Vec::new(),
            nvml_device_metadata: None,
        }
    }
}

/// Pure merge of one discovered adapter with PDH adapter-memory readings and
/// process data. Missing readings stay explicitly unavailable.
#[allow(dead_code)]
pub fn merge_adapter_snapshot(
    descriptor: AdapterDescriptor,
    memory: &MemoryReadings,
    processes: ProcessData,
    extra_diagnostics: Vec<Diagnostic>,
) -> AdapterSnapshot {
    merge_adapter_snapshot_with_metadata(descriptor, memory, processes, extra_diagnostics, None)
}

/// Merges one adapter snapshot. Primary capacity always comes from DXGI; NVML
/// device total is retained only as secondary metadata and never substituted
/// into the gauge, percentage, or overflow calculations.
pub fn merge_adapter_snapshot_with_metadata(
    descriptor: AdapterDescriptor,
    memory: &MemoryReadings,
    processes: ProcessData,
    extra_diagnostics: Vec<Diagnostic>,
    nvml_device_metadata: Option<NvmlDeviceMetadata>,
) -> AdapterSnapshot {
    let luid = descriptor.luid;
    let dedicated_used =
        resolve_metric(luid, memory.dedicated_state, &memory.adapters, |reading| {
            reading.dedicated_used
        });
    let shared_used = resolve_metric(luid, memory.shared_state, &memory.adapters, |reading| {
        reading.shared_used
    });
    let dedicated_capacity = Capacity::dxgi_dedicated(descriptor.dedicated_total);
    let shared_capacity = Capacity::dxgi_shared(descriptor.shared_total);
    let display_pool = select_display_pool(
        descriptor.memory_model.primary_pool(),
        descriptor.dedicated_total,
        descriptor.shared_total,
        dedicated_used,
        shared_used,
    );

    let dxgi_capacity_available = match display_pool {
        MemoryPool::Dedicated => descriptor.dedicated_total.is_available(),
        MemoryPool::Shared => descriptor.shared_total.is_available(),
    };
    let dxgi_capacity_capability = if dxgi_capacity_available {
        Capability::available(Metric::AdapterCapacity, Source::Dxgi)
    } else {
        Capability::unavailable(
            Metric::AdapterCapacity,
            Source::Dxgi,
            UnavailableReason::NoData,
        )
    };
    let mut capabilities = vec![
        dxgi_capacity_capability,
        Capability::from_reading(
            Metric::DedicatedUsage,
            Source::PdhAdapterMemory,
            &dedicated_used,
        ),
        Capability::from_reading(Metric::SharedUsage, Source::PdhAdapterMemory, &shared_used),
    ];
    if let Some(metadata) = nvml_device_metadata {
        capabilities.push(Capability::from_reading(
            Metric::DeviceTotalMetadata,
            Source::Nvml,
            &metadata.total,
        ));
    }
    capabilities.extend(process_capabilities(&processes));

    let mut diagnostics = memory.diagnostics.clone();
    diagnostics.extend(
        extra_diagnostics
            .into_iter()
            .filter(|diagnostic| diagnostic.applies_to(luid)),
    );

    AdapterSnapshot {
        descriptor,
        dedicated_capacity,
        shared_capacity,
        nvml_device_metadata,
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
    mut poll_for: impl FnMut(&AdapterDescriptor) -> AdapterPoll,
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
            let poll = poll_for(descriptor);
            let AdapterPoll {
                processes,
                diagnostics: mut extra_diagnostics,
                nvml_device_metadata,
            } = poll;
            extra_diagnostics.extend(
                discovery
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.applies_to(descriptor.luid))
                    .cloned(),
            );
            merge_adapter_snapshot_with_metadata(
                descriptor.clone(),
                memory,
                processes,
                extra_diagnostics,
                nvml_device_metadata,
            )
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

    fn hardware_traits(is_integrated: bool) -> AdapterTraits {
        AdapterTraits {
            is_hardware: Some(true),
            is_integrated: Some(is_integrated),
            has_display_output: Some(true),
            ..Default::default()
        }
    }

    fn descriptor_traits(
        luid: AdapterLuid,
        name: &str,
        ids: AdapterIds,
        traits: AdapterTraits,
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
            traits,
            primary,
            AdapterTotals::known(dedicated_total, shared_total),
        )
    }

    fn descriptor(
        luid: AdapterLuid,
        name: &str,
        ids: AdapterIds,
        primary: bool,
        dedicated_total: u64,
        shared_total: u64,
    ) -> AdapterDescriptor {
        descriptor_traits(
            luid,
            name,
            ids,
            hardware_traits(false),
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
    fn classifies_memory_models_from_native_traits_not_capacity_ratio() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let discrete = hardware_traits(false);
        let integrated = hardware_traits(true);

        // Discrete GPUs stay discrete with 16, 32, or 64 GiB class system RAM.
        for (dedicated, shared) in [
            (8 * GIB, 16 * GIB),
            (8 * GIB, 32 * GIB),
            (12 * GIB, 32 * GIB),
        ] {
            let d = descriptor_traits(
                AdapterLuid::new(0, 1),
                "Discrete GPU",
                ids(AMD_VENDOR_ID, 1),
                discrete,
                false,
                dedicated,
                shared,
            );
            assert_eq!(d.memory_model, MemoryModel::Discrete);
        }

        // Intel UHD 770-class integrated adapter with a 128 MiB carve-out.
        let intel = descriptor_traits(
            AdapterLuid::new(0, 2),
            "Intel(R) UHD Graphics 770",
            ids(INTEL_VENDOR_ID, 0x4680),
            integrated,
            false,
            128 * 1024 * 1024,
            16 * GIB,
        );
        assert_eq!(intel.memory_model, MemoryModel::Unified);

        // The same capacities without an explicit integrated property are
        // uncertain, not guessed from the shared/dedicated ratio.
        let unknown = descriptor_traits(
            AdapterLuid::new(0, 3),
            "Unknown Adapter",
            ids(0x1234, 0x5678),
            AdapterTraits::default(),
            false,
            128 * 1024 * 1024,
            16 * GIB,
        );
        assert_eq!(unknown.memory_model, MemoryModel::Unknown);

        // Explicit zero dedicated capacity is a memory characteristic, not a
        // ratio heuristic: a hardware adapter with no dedicated pool is unified.
        let zero_dedicated = MemoryModel::classify(&AdapterTraits::default(), Reading::Value(0));
        assert_eq!(zero_dedicated, MemoryModel::Unified);
        assert_eq!(
            MemoryModel::Discrete.primary_pool(),
            Some(MemoryPool::Dedicated)
        );
        assert_eq!(
            MemoryModel::Unified.primary_pool(),
            Some(MemoryPool::Shared)
        );
        assert_eq!(MemoryModel::Unknown.primary_pool(), None);
    }

    #[test]
    fn memory_model_preserves_unavailable_and_unknown_inputs() {
        let mut integrated = hardware_traits(true);
        integrated.has_display_output = None;
        let missing_dedicated = Reading::Unavailable(UnavailableReason::NoData);
        // Known integrated trait still establishes the model without capacity.
        assert_eq!(
            MemoryModel::classify(&integrated, missing_dedicated),
            MemoryModel::Unified
        );
        assert_eq!(
            MemoryModel::classify(&AdapterTraits::default(), missing_dedicated),
            MemoryModel::Unknown
        );
        assert_eq!(
            MemoryModel::classify(
                &AdapterTraits::default(),
                Reading::Value(8 * 1024 * 1024 * 1024)
            ),
            MemoryModel::Unknown
        );
        assert_eq!(MemoryModel::Unknown.label(), "Unknown");
    }

    #[test]
    fn adapter_traits_distinguish_excluded_devices_from_paravirtualized_render_adapters() {
        let software = AdapterTraits {
            is_hardware: Some(false),
            ..Default::default()
        };
        assert!(software.is_excluded_from_discovery());

        let software_device = AdapterTraits {
            is_software_device: Some(true),
            ..Default::default()
        };
        assert!(software_device.is_excluded_from_discovery());

        let indirect = AdapterTraits {
            is_indirect_display_device: Some(true),
            ..Default::default()
        };
        assert!(indirect.is_excluded_from_discovery());

        let non_render = AdapterTraits {
            is_render_supported: Some(false),
            ..Default::default()
        };
        assert!(non_render.is_excluded_from_discovery());

        let compute_only = AdapterTraits {
            is_render_supported: Some(true),
            is_compute_only: Some(true),
            ..Default::default()
        };
        assert!(compute_only.is_excluded_from_discovery());

        let paravirtualized_render = AdapterTraits {
            is_hardware: Some(true),
            is_paravirtualized: Some(true),
            is_render_supported: Some(true),
            ..Default::default()
        };
        assert!(!paravirtualized_render.is_excluded_from_discovery());
        assert!(!paravirtualized_render.is_confirmed_physical_hardware());

        let unknown = AdapterTraits::default();
        assert!(!unknown.is_excluded_from_discovery());
        assert!(!unknown.is_confirmed_physical_hardware());

        let physical = hardware_traits(false);
        assert!(physical.is_confirmed_physical_hardware());
        assert!(!physical.is_excluded_from_discovery());
    }

    #[test]
    fn primary_selection_deprioritizes_paravirtualized_render_adapter_behind_physical_hardware() {
        let physical = descriptor_traits(
            AdapterLuid::new(0, 1),
            "Physical Integrated GPU",
            ids(INTEL_VENDOR_ID, 1),
            AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(true),
                is_paravirtualized: Some(false),
                is_render_supported: Some(true),
                has_display_output: Some(false),
                ..Default::default()
            },
            false,
            0,
            16 * 1024 * 1024 * 1024,
        );
        let virtualized = descriptor_traits(
            AdapterLuid::new(0, 2),
            "Paravirtualized Discrete GPU",
            ids(NVIDIA_VENDOR_ID, 2),
            AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(false),
                is_paravirtualized: Some(true),
                is_render_supported: Some(true),
                has_display_output: Some(true),
                ..Default::default()
            },
            false,
            8 * 1024 * 1024 * 1024,
            32 * 1024 * 1024 * 1024,
        );
        let adapters = vec![virtualized.clone(), physical.clone()];
        let index = select_primary_index(&adapters).expect("a primary adapter");
        assert_eq!(adapters[index].name, "Physical Integrated GPU");
        assert_eq!(
            compare_adapter_preference(&physical, &virtualized),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            select_primary_index(std::slice::from_ref(&virtualized)),
            Some(0)
        );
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
        assert_eq!(
            snapshot.descriptor.dedicated_total,
            Reading::Value(12 * 1024 * 1024 * 1024)
        );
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
        assert_eq!(
            snapshot.descriptor.dedicated_total,
            Reading::Value(12 * 1024 * 1024 * 1024)
        );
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
        let primary = descriptor_traits(
            AdapterLuid::new(0, 0x16010),
            "Intel(R) UHD Graphics 770",
            ids(INTEL_VENDOR_ID, 0x4680),
            hardware_traits(true),
            true,
            128 * 1024 * 1024,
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
                selection_policy: PrimarySelectionPolicy::default(),
            },
            &empty_memory(),
            |_| AdapterPoll::processes_unavailable(UnavailableReason::NotImplemented),
        );
        assert_eq!(
            snapshot.primary_adapter().unwrap().name(),
            "Intel(R) UHD Graphics 770"
        );
        assert!(snapshot.primary_adapter().unwrap().is_primary());
    }

    #[test]
    fn primary_falls_back_to_policy_not_enumeration_order() {
        let integrated = descriptor_traits(
            AdapterLuid::new(0, 1),
            "Integrated",
            ids(INTEL_VENDOR_ID, 1),
            hardware_traits(true),
            false,
            128 * 1024 * 1024,
            16 * 1024 * 1024 * 1024,
        );
        let discrete = descriptor(
            AdapterLuid::new(0, 2),
            "Discrete",
            ids(NVIDIA_VENDOR_ID, 2),
            false,
            8 * 1024 * 1024 * 1024,
            16 * 1024 * 1024 * 1024,
        );
        let snapshot = AppSnapshot::ready(vec![
            merge_adapter_snapshot(
                integrated,
                &empty_memory(),
                ProcessData::Unavailable(UnavailableReason::NotImplemented),
                Vec::new(),
            ),
            merge_adapter_snapshot(
                discrete,
                &empty_memory(),
                ProcessData::Unavailable(UnavailableReason::NotImplemented),
                Vec::new(),
            ),
        ]);
        assert_eq!(snapshot.primary_adapter().unwrap().name(), "Discrete");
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
                selection_policy: PrimarySelectionPolicy::default(),
            },
            &empty_memory(),
            |_| AdapterPoll {
                processes: ProcessData::Available(Vec::new()),
                diagnostics: Vec::new(),
                nvml_device_metadata: None,
            },
        );
        assert_eq!(snapshot.state, AppState::NoAdapters(diagnostic));
        assert!(snapshot.primary_adapter().is_none());
        assert!(snapshot.process_data().is_none());
    }

    #[test]
    fn unified_adapter_uses_shared_pool_as_primary_metric() {
        let luid = AdapterLuid::new(0, 0x16010);
        let descriptor = descriptor_traits(
            luid,
            "Intel(R) UHD Graphics 770",
            ids(INTEL_VENDOR_ID, 0x4680),
            hardware_traits(true),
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
        assert_eq!(snapshot.primary_pool(), Some(MemoryPool::Shared));
        assert_eq!(
            snapshot.primary_used(),
            Reading::Value(2 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            snapshot.primary_total(),
            Reading::Value(16 * 1024 * 1024 * 1024)
        );
        // The valid dedicated carve-out remains available independently.
        assert_eq!(snapshot.dedicated_used, Reading::Value(64 * 1024 * 1024));
        assert_eq!(
            snapshot.dedicated_capacity.total,
            Reading::Value(128 * 1024 * 1024)
        );
    }

    #[test]
    fn capacity_semantics_never_mix_nvml_total_with_pdh_usage() {
        const GIB: u64 = 1024 * 1024 * 1024;
        const MIB: u64 = 1024 * 1024;
        let luid = AdapterLuid::new(0, 0x14C41);
        let dxgi_total = 8 * GIB - 239 * MIB;
        let nvml_total = 8 * GIB - 4 * MIB;
        let usage = dxgi_total + 100 * MIB;
        let descriptor = descriptor(
            luid,
            "NVIDIA GeForce RTX 4060 Ti",
            ids(NVIDIA_VENDOR_ID, 0x2803),
            true,
            dxgi_total,
            16 * GIB,
        );
        let mut memory = empty_memory();
        memory.adapters.insert(
            luid,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(usage),
                shared_used: Reading::Value(512 * MIB),
            },
        );
        let metadata = NvmlDeviceMetadata::current(nvml_total);
        let snapshot = merge_adapter_snapshot_with_metadata(
            descriptor,
            &memory,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
            Some(metadata),
        );
        assert_eq!(
            snapshot.dedicated_capacity,
            Capacity::dxgi_dedicated(Reading::Value(dxgi_total))
        );
        assert_eq!(snapshot.primary_total(), Reading::Value(dxgi_total));
        assert_eq!(snapshot.primary_used(), Reading::Value(usage));
        assert!(usage > dxgi_total && usage < nvml_total);
        assert_eq!(snapshot.nvml_device_metadata, Some(metadata));
        assert_eq!(
            snapshot.shared_capacity,
            Capacity::dxgi_shared(Reading::Value(16 * GIB))
        );
        assert!(
            snapshot
                .capability(Metric::AdapterCapacity, Source::Dxgi)
                .unwrap()
                .is_available()
        );
        assert!(
            snapshot
                .capability(Metric::AdapterCapacity, Source::Nvml)
                .is_none()
        );
        assert!(
            snapshot
                .capability(Metric::DeviceTotalMetadata, Source::Nvml)
                .unwrap()
                .is_available()
        );
    }

    #[test]
    fn usage_above_both_dxgi_and_nvml_total_uses_dxgi_capacity() {
        const GIB: u64 = 1024 * 1024 * 1024;
        const MIB: u64 = 1024 * 1024;
        let luid = AdapterLuid::new(0, 0x14C41);
        let dxgi_total = 8 * GIB - 239 * MIB;
        let nvml_total = 8 * GIB - 4 * MIB;
        let usage = nvml_total + 512 * MIB;
        let descriptor = descriptor(
            luid,
            "NVIDIA GeForce RTX 4060 Ti",
            ids(NVIDIA_VENDOR_ID, 0x2803),
            true,
            dxgi_total,
            16 * GIB,
        );
        let mut memory = empty_memory();
        memory.adapters.insert(
            luid,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(usage),
                shared_used: Reading::Value(0),
            },
        );
        let snapshot = merge_adapter_snapshot_with_metadata(
            descriptor,
            &memory,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
            Some(NvmlDeviceMetadata::current(nvml_total)),
        );
        assert_eq!(snapshot.primary_total(), Reading::Value(dxgi_total));
        assert_eq!(snapshot.primary_used(), Reading::Value(usage));
        assert!(usage > nvml_total);
    }

    #[test]
    fn missing_dxgi_dedicated_capacity_does_not_substitute_nvml_total() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let luid = AdapterLuid::new(0, 0x14C41);
        let nvml_total = 8 * GIB - 4 * 1024 * 1024;
        let descriptor = AdapterDescriptor::new(
            luid,
            StableAdapterKey {
                vendor_id: NVIDIA_VENDOR_ID,
                device_id: 0x2803,
                subsys_id: 0x40FA_1458,
                name: String::new(),
                occurrence_index: 0,
            },
            "NVIDIA GeForce RTX 4060 Ti",
            ids(NVIDIA_VENDOR_ID, 0x2803),
            hardware_traits(false),
            true,
            AdapterTotals::new(
                Reading::Unavailable(UnavailableReason::NoData),
                Reading::Value(16 * GIB),
            ),
        );
        let mut memory = empty_memory();
        memory.adapters.insert(
            luid,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(3 * GIB),
                shared_used: Reading::Value(0),
            },
        );
        let metadata = NvmlDeviceMetadata::current(nvml_total);
        let snapshot = merge_adapter_snapshot_with_metadata(
            descriptor,
            &memory,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
            Some(metadata),
        );
        assert_eq!(snapshot.display_pool(), MemoryPool::Dedicated);
        assert_eq!(
            snapshot.primary_total(),
            Reading::Unavailable(UnavailableReason::NoData)
        );
        assert_eq!(snapshot.primary_used(), Reading::Value(3 * GIB));
        assert_eq!(snapshot.nvml_device_metadata, Some(metadata));
        assert!(
            !snapshot
                .capability(Metric::AdapterCapacity, Source::Dxgi)
                .unwrap()
                .is_available()
        );
        assert!(
            snapshot
                .capability(Metric::DeviceTotalMetadata, Source::Nvml)
                .unwrap()
                .is_available()
        );
    }

    #[test]
    fn nvml_unavailable_keeps_dxgi_gauge_and_marks_metadata_unavailable() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let luid = AdapterLuid::new(0, 0x14C41);
        let descriptor = descriptor(
            luid,
            "NVIDIA GeForce RTX 4060 Ti",
            ids(NVIDIA_VENDOR_ID, 0x2803),
            true,
            8 * GIB,
            16 * GIB,
        );
        let mut memory = empty_memory();
        memory.adapters.insert(
            luid,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(3 * GIB),
                shared_used: Reading::Value(0),
            },
        );
        let metadata = NvmlDeviceMetadata::unavailable();
        let snapshot = merge_adapter_snapshot_with_metadata(
            descriptor,
            &memory,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
            Some(metadata),
        );
        assert_eq!(snapshot.primary_total(), Reading::Value(8 * GIB));
        assert_eq!(snapshot.primary_used(), Reading::Value(3 * GIB));
        assert_eq!(
            snapshot.nvml_device_metadata.unwrap().freshness,
            MetadataFreshness::Unavailable
        );
        assert!(
            !snapshot
                .capability(Metric::DeviceTotalMetadata, Source::Nvml)
                .unwrap()
                .is_available()
        );
    }

    #[test]
    fn zero_usage_remains_a_valid_reading() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let luid = AdapterLuid::new(0, 0x14C41);
        let descriptor = descriptor(
            luid,
            "NVIDIA GeForce RTX 4060 Ti",
            ids(NVIDIA_VENDOR_ID, 0x2803),
            true,
            8 * GIB,
            16 * GIB,
        );
        let mut memory = empty_memory();
        memory.adapters.insert(
            luid,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(0),
                shared_used: Reading::Value(0),
            },
        );
        let snapshot = merge_adapter_snapshot(
            descriptor,
            &memory,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
        );
        assert_eq!(snapshot.primary_used(), Reading::Value(0));
        assert!(snapshot.primary_used().is_available());
        assert!(
            snapshot
                .capability(Metric::DedicatedUsage, Source::PdhAdapterMemory)
                .unwrap()
                .is_available()
        );
    }

    #[test]
    fn missing_capacity_is_unknown_and_not_zero_or_discrete() {
        let missing = Reading::Unavailable(UnavailableReason::NoData);
        let descriptor = AdapterDescriptor::new(
            AdapterLuid::new(0, 1),
            StableAdapterKey {
                vendor_id: AMD_VENDOR_ID,
                device_id: 1,
                subsys_id: 1,
                name: String::new(),
                occurrence_index: 0,
            },
            "Unknown GPU",
            ids(AMD_VENDOR_ID, 1),
            AdapterTraits::default(),
            false,
            AdapterTotals::new(missing, missing),
        );
        assert_eq!(descriptor.memory_model, MemoryModel::Unknown);
        let snapshot = merge_adapter_snapshot(
            descriptor,
            &empty_memory(),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
        );
        assert_eq!(snapshot.memory_model(), MemoryModel::Unknown);
        assert_eq!(snapshot.display_pool(), MemoryPool::Dedicated);
        assert_eq!(
            snapshot.primary_total(),
            Reading::Unavailable(UnavailableReason::NoData)
        );
        assert!(
            !snapshot
                .capability(Metric::AdapterCapacity, Source::Dxgi)
                .unwrap()
                .is_available()
        );
    }

    #[test]
    fn unknown_model_with_dedicated_data_does_not_hide_dedicated_pool() {
        let luid = AdapterLuid::new(0, 1);
        let descriptor = descriptor_traits(
            luid,
            "Unknown GPU",
            ids(0x1234, 0x5678),
            AdapterTraits::default(),
            true,
            8 * 1024 * 1024 * 1024,
            32 * 1024 * 1024 * 1024,
        );
        let mut memory = empty_memory();
        memory.adapters.insert(
            luid,
            AdapterMemoryReading {
                dedicated_used: Reading::Value(1024 * 1024 * 1024),
                shared_used: Reading::Value(3 * 1024 * 1024 * 1024),
            },
        );
        let snapshot = merge_adapter_snapshot(
            descriptor,
            &memory,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
            Vec::new(),
        );
        assert_eq!(snapshot.memory_model(), MemoryModel::Unknown);
        assert_eq!(snapshot.primary_pool(), None);
        assert_eq!(snapshot.display_pool(), MemoryPool::Dedicated);
        assert_eq!(snapshot.primary_used(), Reading::Value(1024 * 1024 * 1024));
        assert_eq!(
            snapshot.primary_total(),
            Reading::Value(8 * 1024 * 1024 * 1024)
        );
        // Shared remains a separate independent reading.
        assert_eq!(snapshot.shared_used, Reading::Value(3 * 1024 * 1024 * 1024));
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
            path: Some(r"C:\Games\game.exe".to_string()),
            start_time: Some(123),
            memory: Reading::Value(0),
            source: Some(Source::PdhProcessMemory),
        };
        assert!(row.can_terminate());
        let missing_identity = ProcessRow {
            pid: 43,
            name: None,
            path: None,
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

    fn process_row(pid: u32, name: &str, path: Option<&str>, memory: Reading<u64>) -> ProcessRow {
        ProcessRow {
            pid,
            name: Some(name.to_string()),
            path: path.map(str::to_string),
            start_time: Some(100),
            memory,
            source: None,
        }
    }

    #[test]
    fn normalizes_paths_and_checks_windows_directory_component_boundary() {
        const WINDOWS: &str = r"C:\Windows";
        assert_eq!(
            classify_process_path(Some(r"C:\Windows\System32\svchost.exe"), WINDOWS),
            ProcessLocation::WindowsDirectory
        );
        assert_eq!(
            classify_process_path(Some(r"c:/WINDOWS/System32/./svchost.exe"), WINDOWS),
            ProcessLocation::WindowsDirectory
        );
        assert_eq!(
            classify_process_path(Some(r"\\?\C:\Windows\System32\svchost.exe"), WINDOWS),
            ProcessLocation::WindowsDirectory
        );
        assert_eq!(
            classify_process_path(Some(r"C:\Windows\System32\..\explorer.exe"), WINDOWS),
            ProcessLocation::WindowsDirectory
        );
        assert_eq!(
            classify_process_path(Some(r"C:\Windows\System32\..\..\Temp\app.exe"), WINDOWS),
            ProcessLocation::OutsideWindowsDirectory
        );
        assert_eq!(
            classify_process_path(Some(r"C:\Windows.old\explorer.exe"), WINDOWS),
            ProcessLocation::OutsideWindowsDirectory
        );
        assert_eq!(
            classify_process_path(Some(r"C:\Windows2\explorer.exe"), WINDOWS),
            ProcessLocation::OutsideWindowsDirectory
        );
        assert_eq!(
            classify_process_path(Some(r"D:\Windows\System32\svchost.exe"), WINDOWS),
            ProcessLocation::OutsideWindowsDirectory
        );
        assert_eq!(
            classify_process_path(
                Some(r"\\?\UNC\server\share\Windows\System32\svchost.exe"),
                r"\\server\share\Windows"
            ),
            ProcessLocation::WindowsDirectory
        );
        assert_eq!(
            classify_process_path(None, WINDOWS),
            ProcessLocation::Unavailable
        );
        assert_eq!(
            classify_process_path(Some(""), WINDOWS),
            ProcessLocation::Unavailable
        );
        assert_eq!(
            classify_process_path(Some(r"relative\app.exe"), WINDOWS),
            ProcessLocation::Unavailable
        );
        assert_eq!(
            classify_process_path(Some(r"C:\Windows\System32\app.exe"), ""),
            ProcessLocation::Unavailable
        );
    }

    #[test]
    fn protected_names_are_never_terminable_and_only_join_windows_group_when_inside_or_unknown() {
        const WINDOWS: &str = r"C:\Windows";
        for name in PROTECTED_WINDOWS_EXECUTABLES {
            let unavailable = process_row(
                10,
                &name.to_ascii_uppercase(),
                None,
                Reading::Unavailable(UnavailableReason::NoData),
            );
            assert!(unavailable.is_protected());
            assert_eq!(unavailable.location(WINDOWS), ProcessLocation::Unavailable);
            assert!(unavailable.in_windows_group(WINDOWS));
            assert!(unavailable.requires_kill_confirmation(WINDOWS));
            assert!(!unavailable.can_terminate());
            assert!(!unavailable.can_mass_terminate(WINDOWS));

            let in_windows = process_row(
                11,
                name,
                Some(r"C:\Windows\System32\driver.exe"),
                Reading::Value(1),
            );
            assert!(in_windows.is_protected());
            assert!(in_windows.in_windows_group(WINDOWS));
            assert!(!in_windows.can_terminate());
            assert!(!in_windows.can_mass_terminate(WINDOWS));

            // A protected name outside Windows is not part of the "Windows"
            // aggregate, but it is still protected from every termination.
            let outside = process_row(12, name, Some(r"C:\Temp\driver.exe"), Reading::Value(1));
            assert!(outside.is_protected());
            assert_eq!(
                outside.location(WINDOWS),
                ProcessLocation::OutsideWindowsDirectory
            );
            assert!(!outside.in_windows_group(WINDOWS));
            assert!(outside.requires_kill_confirmation(WINDOWS));
            assert!(!outside.can_terminate());
            assert!(!outside.can_mass_terminate(WINDOWS));
        }
    }

    #[test]
    fn explorer_is_classified_by_path_not_by_name() {
        const WINDOWS: &str = r"C:\Windows";
        let unknown_path = process_row(
            1,
            "explorer.exe",
            None,
            Reading::Unavailable(UnavailableReason::NoData),
        );
        assert!(!unknown_path.is_protected());
        assert_eq!(unknown_path.location(WINDOWS), ProcessLocation::Unavailable);
        assert!(!unknown_path.in_windows_group(WINDOWS));
        assert!(!unknown_path.requires_kill_confirmation(WINDOWS));
        assert!(unknown_path.can_terminate());
        assert!(unknown_path.can_mass_terminate(WINDOWS));

        let windows_path = process_row(
            2,
            "explorer.exe",
            Some(r"C:\Windows\explorer.exe"),
            Reading::Value(1),
        );
        assert!(windows_path.in_windows_group(WINDOWS));
        assert!(windows_path.requires_kill_confirmation(WINDOWS));
        assert!(windows_path.can_terminate());
        assert!(!windows_path.can_mass_terminate(WINDOWS));

        let outside = process_row(
            3,
            "explorer.exe",
            Some(r"C:\Apps\explorer.exe"),
            Reading::Value(1),
        );
        assert_eq!(
            outside.location(WINDOWS),
            ProcessLocation::OutsideWindowsDirectory
        );
        assert!(!outside.in_windows_group(WINDOWS));
        assert!(!outside.requires_kill_confirmation(WINDOWS));
        assert!(outside.can_mass_terminate(WINDOWS));

        let mut missing_identity =
            process_row(4, "app.exe", Some(r"C:\Apps\app.exe"), Reading::Value(1));
        missing_identity.start_time = None;
        assert!(!missing_identity.can_terminate());
        assert!(!missing_identity.can_mass_terminate(WINDOWS));
    }

    #[test]
    fn process_memory_aggregate_does_not_count_unavailable_as_zero() {
        let complete = [
            process_row(1, "a.exe", None, Reading::Value(100)),
            process_row(2, "b.exe", None, Reading::Value(200)),
        ];
        assert_eq!(
            sum_process_memory(complete.iter()),
            ProcessMemoryAggregate::Complete(300)
        );
        assert_eq!(sum_process_memory([]), ProcessMemoryAggregate::Complete(0));

        let partial = [
            process_row(1, "a.exe", None, Reading::Value(100)),
            process_row(
                2,
                "b.exe",
                None,
                Reading::Unavailable(UnavailableReason::NoData),
            ),
        ];
        assert_eq!(
            sum_process_memory(partial.iter()),
            ProcessMemoryAggregate::Partial {
                known: 100,
                missing: 1
            }
        );

        let zero_plus_missing = [
            process_row(1, "a.exe", None, Reading::Value(0)),
            process_row(
                2,
                "b.exe",
                None,
                Reading::Unavailable(UnavailableReason::NoData),
            ),
        ];
        assert_eq!(
            sum_process_memory(zero_plus_missing.iter()),
            ProcessMemoryAggregate::Partial {
                known: 0,
                missing: 1
            }
        );

        let unavailable = [
            process_row(
                1,
                "a.exe",
                None,
                Reading::Unavailable(UnavailableReason::NoData),
            ),
            process_row(
                2,
                "b.exe",
                None,
                Reading::Unavailable(UnavailableReason::NoData),
            ),
        ];
        assert_eq!(
            sum_process_memory(unavailable.iter()),
            ProcessMemoryAggregate::Unavailable { missing: 2 }
        );
    }
}
