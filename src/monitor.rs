//! Background GPU polling and data model shared with the UI.
//!
//! A single dedicated thread owns DXGI discovery, PDH GPU counters, the
//! optional NVIDIA compatibility path, and the `sysinfo` process lookup. It
//! publishes the latest snapshot through a mutex slot and wakes the UI with
//! `Context::request_repaint`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui;
use nvml_wrapper::enums::device::UsedGpuMemory;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

use crate::error::{Backend, Diagnostic, DiagnosticCategory, ErrorCode};
use crate::gpu::{self, AdapterMemoryCounters, ProcessMemoryCounter, ProcessMemoryCounters};
use crate::model::{
    AdapterDescriptor, AdapterLuid, AdapterPoll, AppSnapshot, DiscoveryResult, MemoryReadings,
    MetadataFreshness, NvmlAdapterIdentity, NvmlDeviceMetadata, ProcessData, ProcessRow, Reading,
    Source, UnavailableReason, Vendor, build_app_snapshot, normalize_exe_name,
};
use crate::nvml_backend::{self, NvmlState};

pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
pub const HOG_EXECUTABLES: [&str; 5] = [
    "chrome.exe",
    "msedge.exe",
    "discord.exe",
    "steamwebhelper.exe",
    "spotify.exe",
];

const KIB: u64 = 1024;
const MIB: u64 = KIB * 1024;
const GIB: u64 = MIB * 1024;
const REDISCOVER_INTERVAL: Duration = Duration::from_secs(30);
const DXGI_ERROR_DEVICE_REMOVED: u32 = 0x887A_0005;
const DXGI_ERROR_DEVICE_RESET: u32 = 0x887A_0007;

/// Handle to the background polling thread.
pub struct Monitor {
    latest: Arc<Mutex<Option<AppSnapshot>>>,
    commands: Sender<WorkerCommand>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    pub fn spawn(ctx: egui::Context) -> Self {
        let latest = Arc::new(Mutex::new(Some(AppSnapshot::detecting())));
        let worker_latest = Arc::clone(&latest);
        let (commands, command_rx) = mpsc::channel();

        let thread = thread::Builder::new()
            .name("vram-monitor-poller".to_string())
            .spawn(move || worker_main(ctx, worker_latest, command_rx))
            .expect("failed to spawn VRAM monitor thread");

        Self {
            latest,
            commands,
            thread: Some(thread),
        }
    }

    /// Takes the newest snapshot, if one was published since the last call.
    pub fn take_latest(&self) -> Option<AppSnapshot> {
        self.latest.lock().ok().and_then(|mut slot| slot.take())
    }

    /// Asks the worker to poll immediately (used after terminating a process).
    pub fn request_refresh(&self) {
        let _ = self.commands.send(WorkerCommand::Refresh);
    }

    /// Stops the worker thread and waits for it to exit.
    pub fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = self.commands.send(WorkerCommand::Stop);
            let _ = thread.join();
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Copy, Debug)]
enum WorkerCommand {
    Refresh,
    Stop,
}

#[derive(Clone, Copy, Debug)]
enum Wake {
    Poll,
    Refresh,
    Stop,
}

fn worker_main(
    ctx: egui::Context,
    latest: Arc<Mutex<Option<AppSnapshot>>>,
    commands: Receiver<WorkerCommand>,
) {
    let mut worker = Worker::new();

    loop {
        let snapshot = worker.poll();
        if let Ok(mut slot) = latest.lock() {
            *slot = Some(snapshot);
        }
        ctx.request_repaint();

        match wait_for_next(&commands) {
            Wake::Stop => return,
            Wake::Poll | Wake::Refresh => {}
        }
    }
}

fn wait_for_next(commands: &Receiver<WorkerCommand>) -> Wake {
    if let Some(wake) = process_pending(commands) {
        return wake;
    }
    match commands.recv_timeout(POLL_INTERVAL) {
        Ok(WorkerCommand::Refresh) => process_pending(commands).unwrap_or(Wake::Refresh),
        Ok(WorkerCommand::Stop) | Err(RecvTimeoutError::Disconnected) => Wake::Stop,
        Err(RecvTimeoutError::Timeout) => Wake::Poll,
    }
}

fn process_pending(commands: &Receiver<WorkerCommand>) -> Option<Wake> {
    let mut refresh = false;
    loop {
        match commands.try_recv() {
            Ok(WorkerCommand::Refresh) => refresh = true,
            Ok(WorkerCommand::Stop) | Err(TryRecvError::Disconnected) => return Some(Wake::Stop),
            Err(TryRecvError::Empty) => break,
        }
    }
    refresh.then_some(Wake::Refresh)
}

struct Worker {
    discovery: Option<DiscoveryResult>,
    last_discovery: Option<Instant>,
    counters: Option<AdapterMemoryCounters>,
    nvidia: Option<NvidiaCompat>,
    windows_processes: Option<WindowsProcessCompat>,
    force_rediscovery: bool,
    last_unknown_pdh_luids: BTreeSet<AdapterLuid>,
}

impl Worker {
    fn new() -> Self {
        Self {
            discovery: None,
            last_discovery: None,
            counters: None,
            nvidia: None,
            windows_processes: None,
            force_rediscovery: false,
            last_unknown_pdh_luids: BTreeSet::new(),
        }
    }

    fn rediscovery_due(&self, now: Instant) -> bool {
        let discovery_empty = self
            .discovery
            .as_ref()
            .is_none_or(|discovery| discovery.adapters.is_empty());
        self.discovery.is_none()
            || discovery_empty
            || self.force_rediscovery
            || self
                .last_discovery
                .is_none_or(|last| now.saturating_duration_since(last) >= REDISCOVER_INTERVAL)
    }

    fn maybe_rediscover(&mut self) {
        let now = Instant::now();
        if !self.rediscovery_due(now) {
            return;
        }

        let old_primary = self.discovery.as_ref().and_then(primary_identity);
        let new_discovery = gpu::discover_adapters();
        let new_primary = primary_identity(&new_discovery);
        if old_primary != new_primary {
            self.nvidia = None;
            self.windows_processes = None;
        } else if let Some(descriptor) = new_discovery
            .adapters
            .iter()
            .find(|adapter| adapter.is_primary)
        {
            if let Some(compat) = self.nvidia.as_mut() {
                compat.on_rediscovery(descriptor.clone());
            }
            if let Some(compat) = self.windows_processes.as_mut() {
                compat.on_rediscovery(descriptor.clone());
            }
        }
        self.force_rediscovery = has_device_removed(&new_discovery);
        self.counters = if new_discovery.adapters.is_empty() {
            None
        } else {
            Some(AdapterMemoryCounters::new())
        };
        self.discovery = Some(new_discovery);
        self.last_discovery = Some(now);
    }

    /// Tracks PDH adapter LUIDs absent from the current discovery. A changed
    /// unknown set may request one forced rediscovery, but never more often
    /// than `REDISCOVER_INTERVAL`; a persistent unknown LUID never refreshes
    /// discovery or NVML metadata on every poll tick.
    fn record_unknown_pdh_luids(&mut self, memory: &MemoryReadings, now: Instant) {
        let unknown = {
            let Some(discovery) = self.discovery.as_ref() else {
                return;
            };
            let known_luids: BTreeSet<AdapterLuid> = discovery
                .adapters
                .iter()
                .map(|adapter| adapter.luid)
                .chain(discovery.ignored_luids.iter().copied())
                .collect();
            memory
                .adapters
                .keys()
                .copied()
                .filter(|luid| !known_luids.contains(luid))
                .collect::<BTreeSet<_>>()
        };
        if unknown == self.last_unknown_pdh_luids {
            return;
        }
        let cooldown_elapsed = self
            .last_discovery
            .is_none_or(|last| now.saturating_duration_since(last) >= REDISCOVER_INTERVAL);
        self.last_unknown_pdh_luids = unknown;
        if !self.last_unknown_pdh_luids.is_empty() && cooldown_elapsed {
            self.force_rediscovery = true;
        }
    }

    fn poll(&mut self) -> AppSnapshot {
        self.maybe_rediscover();

        let Some(discovery) = self.discovery.as_ref() else {
            let diagnostic = Diagnostic::new(
                DiagnosticCategory::Discovery,
                "EnumAdapters1",
                Backend::Dxgi,
                "No supported hardware display adapters found",
            );
            return AppSnapshot::no_adapters(diagnostic);
        };

        if discovery.adapters.is_empty() {
            let memory = MemoryReadings::unavailable(UnavailableReason::NoData, None);
            return build_app_snapshot(discovery, &memory, |_| {
                AdapterPoll::processes_unavailable(UnavailableReason::NotImplemented)
            });
        }

        if self.counters.is_none() {
            self.counters = Some(AdapterMemoryCounters::new());
        }
        let memory = self
            .counters
            .as_ref()
            .map(AdapterMemoryCounters::read)
            .unwrap_or_else(|| {
                MemoryReadings::unavailable(
                    UnavailableReason::CounterMissing,
                    Some(Diagnostic::new(
                        DiagnosticCategory::BackendInit,
                        "AdapterMemoryCounters",
                        Backend::Pdh,
                        "GPU Adapter Memory counter reader is unavailable",
                    )),
                )
            });

        self.record_unknown_pdh_luids(&memory, Instant::now());

        let discovery = self
            .discovery
            .as_ref()
            .expect("discovery populated before snapshot build");
        let nvidia = &mut self.nvidia;
        let windows_processes = &mut self.windows_processes;
        build_app_snapshot(discovery, &memory, |descriptor| {
            if adapter_uses_nvml(descriptor) {
                let compat = nvidia.get_or_insert_with(|| NvidiaCompat::new(descriptor.clone()));
                compat.poll()
            } else if adapter_uses_windows_processes(descriptor) {
                let compat = windows_processes
                    .get_or_insert_with(|| WindowsProcessCompat::new(descriptor.clone()));
                compat.poll()
            } else {
                AdapterPoll::processes_unavailable(UnavailableReason::NotImplemented)
            }
        })
    }
}

/// Only the primary NVIDIA adapter uses NVML; AMD and Intel paths stay fully
/// independent of NVML.
fn adapter_uses_nvml(descriptor: &AdapterDescriptor) -> bool {
    descriptor.is_primary && descriptor.vendor == Vendor::Nvidia
}

/// AMD and Intel primary adapters read per-process memory from the matching
/// PDH `GPU Process Memory` counter selected by their memory model.
fn adapter_uses_windows_processes(descriptor: &AdapterDescriptor) -> bool {
    descriptor.is_primary && matches!(descriptor.vendor, Vendor::Amd | Vendor::Intel)
}

fn primary_identity(discovery: &DiscoveryResult) -> Option<NvmlAdapterIdentity> {
    discovery
        .adapters
        .iter()
        .find(|adapter| adapter.is_primary)
        .map(NvmlAdapterIdentity::from_descriptor)
}

fn has_device_removed(discovery: &DiscoveryResult) -> bool {
    discovery.diagnostics.iter().any(|diagnostic| {
        matches!(
            diagnostic.code,
            Some(ErrorCode::Hresult(code))
                if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET
        )
    })
}

/// Cache of secondary NVML device metadata tied to an exact adapter identity.
///
/// Values are refreshed only at rediscovery boundaries. A failed refresh keeps
/// the last successful value explicitly marked stale; an identity change
/// discards the cached value before any refresh result is recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NvmlMetadataCache {
    identity: Option<NvmlAdapterIdentity>,
    last_total: Option<u64>,
    freshness: MetadataFreshness,
    diagnostic: Option<Diagnostic>,
}

impl NvmlMetadataCache {
    fn new() -> Self {
        Self {
            identity: None,
            last_total: None,
            freshness: MetadataFreshness::Unavailable,
            diagnostic: None,
        }
    }

    fn rebind(&mut self, identity: NvmlAdapterIdentity) {
        if self.identity != Some(identity) {
            self.identity = Some(identity);
            self.last_total = None;
            self.freshness = MetadataFreshness::Unavailable;
            self.diagnostic = None;
        }
    }

    fn invalidate(&mut self, identity: NvmlAdapterIdentity, diagnostic: Diagnostic) {
        self.identity = Some(identity);
        self.last_total = None;
        self.freshness = MetadataFreshness::Unavailable;
        self.diagnostic = Some(diagnostic);
    }

    fn record_refresh(&mut self, identity: NvmlAdapterIdentity, result: Result<u64, Diagnostic>) {
        self.rebind(identity);
        match result {
            Ok(total) => {
                self.last_total = Some(total);
                self.freshness = MetadataFreshness::Current;
                self.diagnostic = None;
            }
            Err(diagnostic) => {
                self.freshness = if self.last_total.is_some() {
                    MetadataFreshness::Stale
                } else {
                    MetadataFreshness::Unavailable
                };
                self.diagnostic = Some(diagnostic);
            }
        }
    }

    fn metadata(&self) -> Option<NvmlDeviceMetadata> {
        self.identity?;
        match (self.freshness, self.last_total) {
            (MetadataFreshness::Current, Some(total)) => Some(NvmlDeviceMetadata::current(total)),
            (MetadataFreshness::Stale, Some(total)) => Some(NvmlDeviceMetadata::stale(total)),
            _ => Some(NvmlDeviceMetadata::unavailable()),
        }
    }

    fn diagnostic(&self) -> Option<&Diagnostic> {
        self.diagnostic.as_ref()
    }
}

/// Compatibility path that keeps verified NVIDIA per-process data available via
/// the existing PDH LUID reader and safely loaded NVML until PR 3 replaces it.
struct NvidiaCompat {
    adapter: AdapterDescriptor,
    nvml: Option<NvmlState>,
    nvml_attempted: bool,
    nvml_metadata: NvmlMetadataCache,
    process_counters: Option<ProcessMemoryCounters>,
    counters_attempted: bool,
    counters_diagnostic: Option<Diagnostic>,
}

impl NvidiaCompat {
    fn new(adapter: AdapterDescriptor) -> Self {
        Self {
            adapter,
            nvml: None,
            nvml_attempted: false,
            nvml_metadata: NvmlMetadataCache::new(),
            process_counters: None,
            counters_attempted: false,
            counters_diagnostic: None,
        }
    }

    /// Called only at low-frequency adapter rediscovery boundaries. Updates the
    /// cached descriptor, re-validates the cached NVML device index against the
    /// current adapter identity, refreshes secondary NVML device metadata once,
    /// and retries failed backends if needed.
    fn on_rediscovery(&mut self, adapter: AdapterDescriptor) {
        let nvml_validation = self.nvml.as_ref().map(|state| {
            nvml_backend::validate_nvml_device_index(&state.nvml, &adapter, state.device_index)
        });
        self.apply_rediscovery(adapter, nvml_validation);
    }

    fn apply_rediscovery(
        &mut self,
        adapter: AdapterDescriptor,
        nvml_validation: Option<Result<(), Diagnostic>>,
    ) {
        self.adapter = adapter;
        let identity = NvmlAdapterIdentity::from_descriptor(&self.adapter);
        self.nvml_metadata.rebind(identity);
        match nvml_validation {
            Some(Ok(())) => self.refresh_nvml_device_total(),
            Some(Err(diagnostic)) => {
                self.nvml = None;
                // Avoid re-initializing on the next poll tick; retry only at
                // the next rediscovery boundary.
                self.nvml_attempted = true;
                self.nvml_metadata
                    .invalidate(identity, diagnostic.with_adapter(self.adapter.luid));
            }
            None => {
                self.nvml_attempted = false;
                self.ensure_nvml();
            }
        }
        if self.process_counters.is_none() {
            self.counters_attempted = false;
            self.counters_diagnostic = None;
        }
    }

    fn ensure_nvml(&mut self) {
        if self.nvml_attempted {
            return;
        }
        self.nvml_attempted = true;
        match nvml_backend::init_nvml_for_adapter(&self.adapter) {
            Ok(state) => {
                self.nvml = Some(state);
                self.refresh_nvml_device_total();
            }
            Err(diagnostic) => {
                let identity = NvmlAdapterIdentity::from_descriptor(&self.adapter);
                self.nvml_metadata
                    .record_refresh(identity, Err(diagnostic.with_adapter(self.adapter.luid)));
            }
        }
    }

    fn refresh_nvml_device_total(&mut self) {
        let Some(state) = self.nvml.as_ref() else {
            return;
        };
        let identity = NvmlAdapterIdentity::from_descriptor(&self.adapter);
        let result = query_nvml_device_total(state)
            .map_err(|diagnostic| diagnostic.with_adapter(self.adapter.luid));
        self.nvml_metadata.record_refresh(identity, result);
    }

    fn nvml_device_metadata(&self) -> Option<NvmlDeviceMetadata> {
        self.nvml_metadata.metadata()
    }

    fn ensure_counters(&mut self) {
        if self.counters_attempted {
            return;
        }
        self.counters_attempted = true;
        match ProcessMemoryCounters::new(self.adapter.luid) {
            Ok(counters) => self.process_counters = Some(counters),
            Err(error) => {
                self.counters_diagnostic = Some(
                    Diagnostic::new(
                        DiagnosticCategory::Driver,
                        "ProcessMemoryCounters::new",
                        Backend::Pdh,
                        format!("Windows GPU process counters unavailable: {error}"),
                    )
                    .with_adapter(self.adapter.luid)
                    .with_retryable(true),
                );
            }
        }
    }

    fn poll(&mut self) -> AdapterPoll {
        self.ensure_nvml();
        self.ensure_counters();

        let mut diagnostics = Vec::new();
        if let Some(diagnostic) = self.nvml_metadata.diagnostic() {
            diagnostics.push(diagnostic.clone());
        }

        let mut nvml_resolved_pids = BTreeSet::new();
        let mut merged: BTreeMap<u32, Option<u64>> = BTreeMap::new();
        let mut nvml_ok = false;
        if let Some(state) = self.nvml.as_ref() {
            let result = query_nvml_processes(state, self.adapter.luid);
            nvml_ok = result.any_ok;
            diagnostics.extend(result.diagnostics);
            for (pid, vram) in result.rows {
                if vram.is_some() {
                    nvml_resolved_pids.insert(pid);
                }
                merged.insert(pid, vram);
            }
        }

        let mut counter_resolved_pids = BTreeSet::new();
        let mut counters_ok = false;
        let need_counter = merged.is_empty() || merged.values().any(Option::is_none);
        if let Some(counters) = self.process_counters.as_ref() {
            if need_counter {
                match counters.read() {
                    Ok(by_pid) => {
                        counters_ok = true;
                        for (pid, vram) in merged.iter_mut() {
                            if vram.is_none()
                                && let Some(&bytes) = by_pid.get(pid)
                            {
                                *vram = Some(bytes);
                                counter_resolved_pids.insert(*pid);
                            }
                        }
                        for (&pid, &bytes) in &by_pid {
                            if bytes > 0 && !merged.contains_key(&pid) {
                                merged.insert(pid, Some(bytes));
                                counter_resolved_pids.insert(pid);
                            }
                        }
                    }
                    Err(error) => diagnostics.push(
                        Diagnostic::new(
                            DiagnosticCategory::Driver,
                            "ProcessMemoryCounters::read",
                            Backend::Pdh,
                            format!("Windows GPU process counters unavailable: {error}"),
                        )
                        .with_adapter(self.adapter.luid)
                        .with_retryable(true),
                    ),
                }
            } else {
                counters_ok = true;
            }
        } else if let Some(diagnostic) = &self.counters_diagnostic {
            diagnostics.push(diagnostic.clone());
        }

        if !nvml_ok && !counters_ok {
            return AdapterPoll {
                processes: ProcessData::Unavailable(UnavailableReason::CounterMissing),
                diagnostics,
                nvml_device_metadata: self.nvml_device_metadata(),
            };
        }

        let current_pid = std::process::id();
        let pids: Vec<u32> = merged
            .keys()
            .copied()
            .filter(|&pid| pid != 0 && pid != 4 && pid != current_pid)
            .collect();

        let mut rows = Vec::with_capacity(pids.len());
        if !pids.is_empty() {
            match System::new_with_specifics(
                RefreshKind::nothing().with_processes(
                    ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
                ),
            ) {
                Ok(mut system) => {
                    let sys_pids: Vec<Pid> = pids.iter().copied().map(Pid::from_u32).collect();
                    system.refresh_processes_specifics(
                        ProcessesToUpdate::Some(&sys_pids),
                        true,
                        ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
                    );

                    for pid in pids {
                        let Some(process) = system.process(Pid::from_u32(pid)) else {
                            continue;
                        };
                        let name = process.name().to_string_lossy().into_owned();
                        let name = if name.is_empty() {
                            "unknown".to_string()
                        } else {
                            name
                        };
                        let Some(vram) = merged.get(&pid) else {
                            continue;
                        };
                        let source = if nvml_resolved_pids.contains(&pid) {
                            Some(Source::Nvml)
                        } else if counter_resolved_pids.contains(&pid) {
                            Some(Source::PdhProcessMemory)
                        } else {
                            None
                        };
                        rows.push(ProcessRow {
                            pid,
                            name: Some(name),
                            path: process_exe_path(process.exe()),
                            start_time: Some(process.start_time()),
                            memory: match vram {
                                Some(bytes) => Reading::Value(*bytes),
                                None => Reading::Unavailable(UnavailableReason::NoData),
                            },
                            source,
                        });
                    }
                }
                Err(error) => {
                    diagnostics.push(
                        Diagnostic::new(
                            DiagnosticCategory::ProcessEnumeration,
                            "sysinfo refresh",
                            Backend::Process,
                            format!("Process lookup failed: {error}"),
                        )
                        .with_adapter(self.adapter.luid)
                        .with_retryable(true),
                    );
                    return AdapterPoll {
                        processes: ProcessData::Unavailable(UnavailableReason::NoData),
                        diagnostics,
                        nvml_device_metadata: self.nvml_device_metadata(),
                    };
                }
            }
        }

        sort_rows(&mut rows);
        AdapterPoll {
            processes: ProcessData::Available(rows),
            diagnostics,
            nvml_device_metadata: self.nvml_device_metadata(),
        }
    }
}

/// AMD/Intel per-process reader using the PDH `GPU Process Memory` counter
/// selected by the primary adapter's memory model. It never mixes dedicated and
/// shared usage and reports unavailable/no-data states instead of zero.
struct WindowsProcessCompat {
    adapter: AdapterDescriptor,
    counters: Option<ProcessMemoryCounters>,
    counters_attempted: bool,
    counters_diagnostic: Option<Diagnostic>,
}

impl WindowsProcessCompat {
    fn new(adapter: AdapterDescriptor) -> Self {
        Self {
            adapter,
            counters: None,
            counters_attempted: false,
            counters_diagnostic: None,
        }
    }

    fn on_rediscovery(&mut self, adapter: AdapterDescriptor) {
        let counter_changed = ProcessMemoryCounter::for_memory_model(self.adapter.memory_model)
            != ProcessMemoryCounter::for_memory_model(adapter.memory_model);
        self.adapter = adapter;
        if counter_changed || self.counters.is_none() {
            self.counters = None;
            self.counters_attempted = false;
            self.counters_diagnostic = None;
        }
    }

    fn ensure_counters(&mut self) {
        if self.counters_attempted {
            return;
        }
        self.counters_attempted = true;
        match ProcessMemoryCounters::new_for_model(self.adapter.luid, self.adapter.memory_model) {
            Ok(counters) => self.counters = Some(counters),
            Err(error) => {
                self.counters_diagnostic = Some(
                    Diagnostic::new(
                        DiagnosticCategory::Driver,
                        "ProcessMemoryCounters::new",
                        Backend::Pdh,
                        format!("Windows GPU process counters unavailable: {error}"),
                    )
                    .with_adapter(self.adapter.luid)
                    .with_retryable(true),
                );
            }
        }
    }

    fn poll(&mut self) -> AdapterPoll {
        self.ensure_counters();
        let mut diagnostics = Vec::new();
        let Some(counters) = self.counters.as_ref() else {
            if let Some(diagnostic) = &self.counters_diagnostic {
                diagnostics.push(diagnostic.clone());
            }
            return AdapterPoll {
                processes: ProcessData::Unavailable(UnavailableReason::CounterMissing),
                diagnostics,
                nvml_device_metadata: None,
            };
        };

        let by_pid = match counters.read() {
            Ok(by_pid) => by_pid,
            Err(error) => {
                diagnostics.push(
                    Diagnostic::new(
                        DiagnosticCategory::Driver,
                        "ProcessMemoryCounters::read",
                        Backend::Pdh,
                        format!("Windows GPU process counters unavailable: {error}"),
                    )
                    .with_adapter(self.adapter.luid)
                    .with_retryable(true),
                );
                return AdapterPoll {
                    processes: ProcessData::Unavailable(UnavailableReason::CounterMissing),
                    diagnostics,
                    nvml_device_metadata: None,
                };
            }
        };

        let current_pid = std::process::id();
        let mut entries: Vec<(u32, u64)> = by_pid
            .into_iter()
            .filter(|(pid, _)| *pid != 0 && *pid != 4 && *pid != current_pid)
            .collect();
        entries.sort_unstable_by_key(|(pid, _)| *pid);

        let mut rows = Vec::with_capacity(entries.len());
        if !entries.is_empty() {
            match System::new_with_specifics(
                RefreshKind::nothing().with_processes(
                    ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
                ),
            ) {
                Ok(mut system) => {
                    let sys_pids: Vec<Pid> =
                        entries.iter().map(|(pid, _)| Pid::from_u32(*pid)).collect();
                    system.refresh_processes_specifics(
                        ProcessesToUpdate::Some(&sys_pids),
                        true,
                        ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
                    );
                    for (pid, bytes) in entries {
                        let Some(process) = system.process(Pid::from_u32(pid)) else {
                            continue;
                        };
                        let name = process.name().to_string_lossy().into_owned();
                        let name = if name.is_empty() {
                            "unknown".to_string()
                        } else {
                            name
                        };
                        rows.push(ProcessRow {
                            pid,
                            name: Some(name),
                            path: process_exe_path(process.exe()),
                            start_time: Some(process.start_time()),
                            memory: Reading::Value(bytes),
                            source: Some(Source::PdhProcessMemory),
                        });
                    }
                }
                Err(error) => {
                    diagnostics.push(
                        Diagnostic::new(
                            DiagnosticCategory::ProcessEnumeration,
                            "sysinfo refresh",
                            Backend::Process,
                            format!("Process lookup failed: {error}"),
                        )
                        .with_adapter(self.adapter.luid)
                        .with_retryable(true),
                    );
                    return AdapterPoll {
                        processes: ProcessData::Unavailable(UnavailableReason::NoData),
                        diagnostics,
                        nvml_device_metadata: None,
                    };
                }
            }
        }

        sort_rows(&mut rows);
        AdapterPoll {
            processes: windows_process_data(rows),
            diagnostics,
            nvml_device_metadata: None,
        }
    }
}

fn windows_process_data(rows: Vec<ProcessRow>) -> ProcessData {
    if rows.is_empty() {
        return ProcessData::Unavailable(UnavailableReason::NoData);
    }
    ProcessData::Available(rows)
}

fn query_nvml_device_total(state: &NvmlState) -> Result<u64, Diagnostic> {
    let device = state
        .nvml
        .device_by_index(state.device_index)
        .map_err(|error| {
            Diagnostic::new(
                DiagnosticCategory::BackendInit,
                "nvmlDeviceGetHandleByIndex",
                Backend::Nvml,
                "NVML device handle unavailable while refreshing device total",
            )
            .with_code(ErrorCode::nvml(error.to_string()))
            .with_retryable(true)
        })?;
    let memory = device.memory_info().map_err(|error| {
        Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetMemoryInfo",
            Backend::Nvml,
            "NVML device total refresh failed",
        )
        .with_code(ErrorCode::nvml(error.to_string()))
        .with_retryable(true)
    })?;
    Ok(memory.total)
}

struct NvmlProcessQuery {
    rows: BTreeMap<u32, Option<u64>>,
    any_ok: bool,
    diagnostics: Vec<Diagnostic>,
}

fn query_nvml_processes(state: &NvmlState, adapter: AdapterLuid) -> NvmlProcessQuery {
    let device = match state.nvml.device_by_index(state.device_index) {
        Ok(device) => device,
        Err(error) => {
            return NvmlProcessQuery {
                rows: BTreeMap::new(),
                any_ok: false,
                diagnostics: vec![
                    Diagnostic::new(
                        DiagnosticCategory::ProcessEnumeration,
                        "nvmlDeviceGetHandleByIndex",
                        Backend::Nvml,
                        "NVML device handle unavailable",
                    )
                    .with_code(ErrorCode::nvml(error.to_string()))
                    .with_adapter(adapter)
                    .with_retryable(true),
                ],
            };
        }
    };

    let graphics = device.running_graphics_processes();
    let compute = device.running_compute_processes();

    let mut merged = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut any_ok = false;

    for result in [graphics, compute] {
        match result {
            Ok(processes) => {
                any_ok = true;
                for process in processes {
                    let bytes = match process.used_gpu_memory {
                        UsedGpuMemory::Used(bytes) => Some(bytes),
                        UsedGpuMemory::Unavailable => None,
                    };
                    merge_memory(&mut merged, process.pid, bytes);
                }
            }
            Err(error) => diagnostics.push(
                Diagnostic::new(
                    DiagnosticCategory::ProcessEnumeration,
                    "NVML process list",
                    Backend::Nvml,
                    "NVML process list query failed",
                )
                .with_code(ErrorCode::nvml(error.to_string()))
                .with_adapter(adapter)
                .with_retryable(true),
            ),
        }
    }

    NvmlProcessQuery {
        rows: merged,
        any_ok,
        diagnostics,
    }
}

fn merge_memory(rows: &mut BTreeMap<u32, Option<u64>>, pid: u32, bytes: Option<u64>) {
    rows.entry(pid)
        .and_modify(|existing| {
            *existing = match (*existing, bytes) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        })
        .or_insert(bytes);
}

fn process_exe_path(path: Option<&std::path::Path>) -> Option<String> {
    path.map(|path| path.to_string_lossy().into_owned())
        .filter(|path| !path.is_empty())
}

fn sort_rows(rows: &mut [ProcessRow]) {
    rows.sort_by(|a, b| {
        let a_value = a.memory.value().copied();
        let b_value = b.memory.value().copied();
        match (a_value, b_value) {
            (Some(a), Some(b)) => b.cmp(&a),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| {
            a.display_name()
                .to_ascii_lowercase()
                .cmp(&b.display_name().to_ascii_lowercase())
        })
        .then_with(|| a.pid.cmp(&b.pid))
    });
}

pub fn is_hog(name: &str) -> bool {
    let base = normalize_exe_name(name);
    HOG_EXECUTABLES.contains(&base.as_str())
}

/// GPU usage as a raw fraction of capacity. The result is not clamped and may
/// exceed `1.0` when Windows usage exceeds the reported capacity; `None` means
/// capacity is zero/unknown rather than zero usage.
pub fn usage_ratio(used_bytes: u64, total_bytes: u64) -> Option<f32> {
    (total_bytes > 0).then_some((used_bytes as f64 / total_bytes as f64) as f32)
}

/// Geometry and overflow state for the header progress bar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UsageBar {
    /// Clamped only for bar width so the overflow state is drawn separately.
    pub fill_fraction: f32,
    pub over_capacity: bool,
}

/// Progress-bar state for used/capacity. Over-capacity readings are explicit
/// instead of being silently clamped away.
pub fn usage_bar(used_bytes: u64, total_bytes: u64) -> Option<UsageBar> {
    if total_bytes == 0 {
        return (used_bytes > 0).then_some(UsageBar {
            fill_fraction: 1.0,
            over_capacity: true,
        });
    }
    let ratio = used_bytes as f64 / total_bytes as f64;
    Some(UsageBar {
        fill_fraction: ratio.clamp(0.0, 1.0) as f32,
        over_capacity: used_bytes > total_bytes,
    })
}

/// Formats used and total VRAM for the header, e.g. `3.1 / 8.0 GiB`.
/// A reading above capacity is labeled explicitly instead of clamped.
pub fn format_usage(used_bytes: u64, total_bytes: u64) -> String {
    let used_gib = used_bytes as f64 / GIB as f64;
    let total_gib = total_bytes as f64 / GIB as f64;
    if used_bytes > total_bytes {
        format!("{used_gib:.1} / {total_gib:.1} GiB (over)")
    } else {
        format!("{used_gib:.1} / {total_gib:.1} GiB")
    }
}

/// Formats a per-process VRAM amount: `N/A`, MiB below 1 GiB, GiB above.
pub fn format_vram_short(bytes: Option<u64>) -> String {
    let Some(bytes) = bytes else {
        return "N/A".to_string();
    };
    if bytes == 0 {
        "0 MiB".to_string()
    } else if bytes < MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes < GIB {
        format!("{:.0} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    }
}

pub fn format_reading_short(reading: Reading<u64>) -> String {
    format_vram_short(reading.value().copied())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::is_protected_process_name;

    fn row(pid: u32, name: &str, vram: Option<u64>, start_time: u64) -> ProcessRow {
        ProcessRow {
            pid,
            name: Some(name.to_string()),
            path: None,
            start_time: Some(start_time),
            memory: match vram {
                Some(bytes) => Reading::Value(bytes),
                None => Reading::Unavailable(UnavailableReason::NoData),
            },
            source: None,
        }
    }

    #[test]
    fn merges_graphics_and_compute_entries_by_pid() {
        let mut rows = BTreeMap::new();
        merge_memory(&mut rows, 10, None);
        merge_memory(&mut rows, 20, Some(100));
        merge_memory(&mut rows, 10, Some(50));
        merge_memory(&mut rows, 20, Some(250));
        merge_memory(&mut rows, 30, Some(64));
        merge_memory(&mut rows, 30, None);
        merge_memory(&mut rows, 40, None);
        merge_memory(&mut rows, 40, None);

        assert_eq!(rows.get(&10), Some(&Some(50)));
        assert_eq!(rows.get(&20), Some(&Some(250)));
        assert_eq!(rows.get(&30), Some(&Some(64)));
        assert_eq!(rows.get(&40), Some(&None));
        assert_eq!(rows.len(), 4);
    }

    #[test]
    fn zero_is_not_unavailable() {
        let mut rows = BTreeMap::new();
        merge_memory(&mut rows, 1, Some(0));
        merge_memory(&mut rows, 2, None);
        assert_eq!(rows.get(&1), Some(&Some(0)));
        assert_eq!(rows.get(&2), Some(&None));
    }

    #[test]
    fn sorts_by_vram_descending_with_unavailable_last() {
        let mut rows = vec![
            row(5, "zeta.exe", None, 0),
            row(2, "chrome.exe", Some(400), 0),
            row(9, "Discord.exe", Some(900), 0),
            row(1, "alpha.exe", Some(400), 0),
            row(3, "beta.exe", Some(0), 0),
        ];
        sort_rows(&mut rows);
        let order: Vec<u32> = rows.iter().map(|row| row.pid).collect();
        assert_eq!(order, vec![9, 1, 2, 3, 5]);
    }

    #[test]
    fn classifies_hogs_and_protected_processes() {
        assert!(is_hog("chrome.exe"));
        assert!(is_hog(
            "C:\\Program Files\\Google\\Chrome\\Application\\CHROME.EXE"
        ));
        assert!(is_hog("SteamWebHelper.exe"));
        assert!(!is_hog("notchrome.exe"));
        assert!(!is_hog("firefox.exe"));

        assert!(is_protected_process_name("dwm.exe"));
        assert!(is_protected_process_name(
            "C:\\Windows\\System32\\LSASS.EXE"
        ));
        assert!(!is_protected_process_name("explorer.exe"));
    }

    #[test]
    fn formats_usage_and_process_vram() {
        assert_eq!(format_usage(3 * GIB, 8 * GIB), "3.0 / 8.0 GiB");
        assert_eq!(format_usage(8 * GIB, 8 * GIB), "8.0 / 8.0 GiB");
        assert_eq!(
            format_usage(8 * GIB + GIB / 5, 8 * GIB),
            "8.2 / 8.0 GiB (over)"
        );
        assert_eq!(format_usage(0, 0), "0.0 / 0.0 GiB");
        assert_eq!(format_vram_short(None), "N/A");
        assert_eq!(
            format_reading_short(Reading::Unavailable(UnavailableReason::NoData)),
            "N/A"
        );
        assert_eq!(format_reading_short(Reading::Value(0)), "0 MiB");
        assert_eq!(format_vram_short(Some(512 * KIB)), "0.5 MiB");
        assert_eq!(format_vram_short(Some(412 * MIB)), "412 MiB");
        assert_eq!(format_vram_short(Some(GIB)), "1.00 GiB");
        assert_eq!(format_vram_short(Some(GIB + GIB / 2)), "1.50 GiB");
    }

    #[test]
    fn usage_ratio_and_bar_handle_below_equal_over_missing_capacity() {
        assert_eq!(usage_ratio(10, 0), None);
        assert_eq!(usage_ratio(1, 2), Some(0.5));
        assert_eq!(usage_ratio(20, 10), Some(2.0));

        let below = usage_bar(3 * GIB, 8 * GIB).unwrap();
        assert!(!below.over_capacity);
        assert!((below.fill_fraction - 0.375).abs() < f32::EPSILON);

        let equal = usage_bar(8 * GIB, 8 * GIB).unwrap();
        assert!(!equal.over_capacity);
        assert_eq!(equal.fill_fraction, 1.0);

        let over = usage_bar(8 * GIB + GIB / 5, 8 * GIB).unwrap();
        assert!(over.over_capacity);
        assert_eq!(over.fill_fraction, 1.0);

        let zero_total_over = usage_bar(1024, 0).unwrap();
        assert!(zero_total_over.over_capacity);
        assert_eq!(zero_total_over.fill_fraction, 1.0);
        assert_eq!(usage_bar(0, 0), None);
    }

    fn nvml_identity(
        luid_low: u32,
        vendor_id: u32,
        device_id: u32,
        subsys_id: u32,
    ) -> NvmlAdapterIdentity {
        NvmlAdapterIdentity {
            luid: AdapterLuid::new(0, luid_low),
            vendor_id,
            device_id,
            subsys_id,
        }
    }

    fn nvml_refresh_error(message: &str) -> Diagnostic {
        Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetMemoryInfo",
            Backend::Nvml,
            message.to_string(),
        )
        .with_retryable(true)
    }

    fn nvidia_descriptor(
        luid_low: u32,
        vendor_id: u32,
        device_id: u32,
        subsys_id: u32,
    ) -> AdapterDescriptor {
        use crate::model::{AdapterIds, AdapterTotals, AdapterTraits, StableAdapterKey};

        AdapterDescriptor::new(
            AdapterLuid::new(0, luid_low),
            StableAdapterKey {
                vendor_id,
                device_id,
                subsys_id,
                name: String::new(),
                occurrence_index: 0,
            },
            "NVIDIA GeForce RTX 4060 Ti",
            AdapterIds {
                vendor_id,
                device_id,
                subsys_id,
                revision: 0xA1,
            },
            AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(false),
                has_display_output: Some(true),
                ..Default::default()
            },
            true,
            AdapterTotals::known(8 * GIB, 16 * GIB),
        )
    }

    #[test]
    fn nvml_device_index_drift_at_rediscovery_invalidates_cached_metadata() {
        let adapter = nvidia_descriptor(0x14C41, 0x10DE, 0x2803, 0x40FA_1458);
        let identity = NvmlAdapterIdentity::from_descriptor(&adapter);
        let mut compat = NvidiaCompat::new(adapter.clone());
        compat.nvml_metadata.record_refresh(identity, Ok(8 * GIB));
        assert_eq!(
            compat.nvml_device_metadata(),
            Some(NvmlDeviceMetadata::current(8 * GIB))
        );

        let mismatch = Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetPciInfo",
            Backend::Nvml,
            "Cached NVML device index 0 no longer matches the adapter by PCI IDs",
        )
        .with_retryable(true);
        compat.apply_rediscovery(adapter.clone(), Some(Err(mismatch.clone())));

        assert!(compat.nvml.is_none());
        assert!(compat.nvml_attempted);
        assert_eq!(
            compat.nvml_device_metadata(),
            Some(NvmlDeviceMetadata::unavailable())
        );
        assert_eq!(
            compat.nvml_metadata.diagnostic(),
            Some(&mismatch.with_adapter(adapter.luid))
        );

        // Also cover an identity change alongside a failed revalidation: the
        // new identity must be recorded as unavailable, never with old data.
        let changed_adapter = nvidia_descriptor(0x14C41, 0x10DE, 0x2904, 0x40FA_1458);
        let mut changed_compat = NvidiaCompat::new(adapter.clone());
        changed_compat
            .nvml_metadata
            .record_refresh(identity, Ok(8 * GIB));
        let identity_mismatch = Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetPciInfo",
            Backend::Nvml,
            "Cached NVML device index 0 no longer matches the adapter by PCI IDs",
        )
        .with_retryable(true);
        changed_compat.apply_rediscovery(changed_adapter.clone(), Some(Err(identity_mismatch)));
        assert_eq!(
            changed_compat.nvml_metadata.identity,
            Some(NvmlAdapterIdentity::from_descriptor(&changed_adapter))
        );
        assert_eq!(
            changed_compat.nvml_device_metadata(),
            Some(NvmlDeviceMetadata::unavailable())
        );
    }

    #[test]
    fn persistent_unknown_pdh_luid_does_not_refresh_nvml_metadata_every_tick() {
        use crate::model::AdapterMemoryReading;

        let adapter = nvidia_descriptor(0x14C41, 0x10DE, 0x2803, 0x40FA_1458);
        let identity = NvmlAdapterIdentity::from_descriptor(&adapter);
        let base = Instant::now();
        let mut worker = Worker::new();
        worker.discovery = Some(DiscoveryResult {
            adapters: vec![adapter.clone()],
            ..Default::default()
        });
        worker.last_discovery = Some(base);
        let mut compat = NvidiaCompat::new(adapter);
        compat.nvml_metadata.record_refresh(identity, Ok(8 * GIB));
        worker.nvidia = Some(compat);

        let mut memory = MemoryReadings::unavailable(UnavailableReason::NoData, None);
        memory.adapters.insert(
            AdapterLuid::new(0, 0xBEEF),
            AdapterMemoryReading {
                dedicated_used: Reading::Value(0),
                shared_used: Reading::Value(0),
            },
        );

        for tick in 0..REDISCOVER_INTERVAL.as_secs() {
            let now = base + Duration::from_secs(tick);
            worker.record_unknown_pdh_luids(&memory, now);
            assert!(!worker.force_rediscovery);
            assert!(!worker.rediscovery_due(now));
            assert_eq!(
                worker.nvidia.as_ref().unwrap().nvml_metadata.metadata(),
                Some(NvmlDeviceMetadata::current(8 * GIB))
            );
        }

        let boundary = base + REDISCOVER_INTERVAL;
        worker.record_unknown_pdh_luids(&memory, boundary);
        assert!(!worker.force_rediscovery);
        assert!(worker.rediscovery_due(boundary));

        let mut changed_memory = memory.clone();
        changed_memory.adapters.insert(
            AdapterLuid::new(0, 0xCAFE),
            AdapterMemoryReading {
                dedicated_used: Reading::Value(0),
                shared_used: Reading::Value(0),
            },
        );
        worker.record_unknown_pdh_luids(&changed_memory, boundary + Duration::from_secs(1));
        assert!(worker.force_rediscovery);
    }

    #[test]
    fn nvml_metadata_cache_refreshes_capacity_at_rediscovery() {
        let mut cache = NvmlMetadataCache::new();
        let id = nvml_identity(0x14C41, 0x10DE, 0x2803, 0x40FA_1458);
        assert_eq!(cache.metadata(), None);

        cache.record_refresh(id, Ok(8 * GIB));
        assert_eq!(cache.metadata(), Some(NvmlDeviceMetadata::current(8 * GIB)));
        assert!(cache.diagnostic().is_none());

        cache.record_refresh(id, Ok(12 * GIB));
        assert_eq!(
            cache.metadata(),
            Some(NvmlDeviceMetadata::current(12 * GIB))
        );
        assert!(cache.diagnostic().is_none());
    }

    #[test]
    fn nvml_metadata_cache_marks_failed_refresh_stale_and_recovers() {
        let mut cache = NvmlMetadataCache::new();
        let id = nvml_identity(0x14C41, 0x10DE, 0x2803, 0x40FA_1458);
        cache.record_refresh(id, Ok(8 * GIB));
        let error = nvml_refresh_error("device busy");
        cache.record_refresh(id, Err(error.clone()));

        assert_eq!(cache.metadata(), Some(NvmlDeviceMetadata::stale(8 * GIB)));
        assert_eq!(cache.diagnostic(), Some(&error));

        cache.record_refresh(id, Ok(12 * GIB));
        assert_eq!(
            cache.metadata(),
            Some(NvmlDeviceMetadata::current(12 * GIB))
        );
        assert!(cache.diagnostic().is_none());
    }

    #[test]
    fn nvml_metadata_cache_reports_unavailable_when_no_value_was_ever_read() {
        let mut cache = NvmlMetadataCache::new();
        let id = nvml_identity(0x14C41, 0x10DE, 0x2803, 0x40FA_1458);
        let error = nvml_refresh_error("library missing");
        cache.record_refresh(id, Err(error.clone()));

        assert_eq!(cache.metadata(), Some(NvmlDeviceMetadata::unavailable()));
        assert_eq!(cache.diagnostic(), Some(&error));
    }

    #[test]
    fn nvml_metadata_cache_drops_values_on_any_adapter_identity_change() {
        let base = nvml_identity(0x14C41, 0x10DE, 0x2803, 0x40FA_1458);
        let mut cache = NvmlMetadataCache::new();
        cache.record_refresh(base, Ok(8 * GIB));

        let changed_identities = [
            nvml_identity(0x14C42, 0x10DE, 0x2803, 0x40FA_1458),
            nvml_identity(0x14C41, 0x1002, 0x2803, 0x40FA_1458),
            nvml_identity(0x14C41, 0x10DE, 0x2904, 0x40FA_1458),
            nvml_identity(0x14C41, 0x10DE, 0x2803, 0x1234_5678),
        ];
        for changed in changed_identities {
            let immediate_error = nvml_refresh_error("first refresh failed after identity change");
            cache.record_refresh(changed, Err(immediate_error.clone()));
            assert_eq!(cache.metadata(), Some(NvmlDeviceMetadata::unavailable()));
            assert_eq!(cache.diagnostic(), Some(&immediate_error));
            assert_eq!(cache.last_total, None);

            cache.record_refresh(changed, Ok(16 * GIB));
            assert_eq!(
                cache.metadata(),
                Some(NvmlDeviceMetadata::current(16 * GIB))
            );
            assert_eq!(cache.identity, Some(changed));

            let stale_error = nvml_refresh_error("refresh failed after identity change");
            cache.record_refresh(changed, Err(stale_error.clone()));
            assert_eq!(cache.metadata(), Some(NvmlDeviceMetadata::stale(16 * GIB)));
            assert_eq!(cache.diagnostic(), Some(&stale_error));

            cache.record_refresh(base, Ok(8 * GIB));
            assert_eq!(cache.metadata(), Some(NvmlDeviceMetadata::current(8 * GIB)));
        }
    }

    #[test]
    fn nvml_identity_from_descriptor_includes_luid_vendor_and_device_ids() {
        use crate::model::{AdapterIds, AdapterTotals, AdapterTraits, StableAdapterKey};

        let descriptor = AdapterDescriptor::new(
            AdapterLuid::new(7, 0x14C41),
            StableAdapterKey {
                vendor_id: 0x10DE,
                device_id: 0x2803,
                subsys_id: 0x40FA_1458,
                name: String::new(),
                occurrence_index: 0,
            },
            "NVIDIA GeForce RTX 4060 Ti",
            AdapterIds {
                vendor_id: 0x10DE,
                device_id: 0x2803,
                subsys_id: 0x40FA_1458,
                revision: 0xA1,
            },
            AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(false),
                ..Default::default()
            },
            true,
            AdapterTotals::known(8 * GIB, 16 * GIB),
        );
        assert_eq!(
            NvmlAdapterIdentity::from_descriptor(&descriptor),
            NvmlAdapterIdentity {
                luid: AdapterLuid::new(7, 0x14C41),
                vendor_id: 0x10DE,
                device_id: 0x2803,
                subsys_id: 0x40FA_1458,
            }
        );
    }

    #[test]
    fn nvml_compat_is_enabled_only_for_primary_nvidia_adapter() {
        use crate::model::{AdapterIds, AdapterTotals, AdapterTraits, StableAdapterKey};

        let make = |vendor_id: u32, primary: bool| {
            AdapterDescriptor::new(
                AdapterLuid::new(0, 1),
                StableAdapterKey {
                    vendor_id,
                    device_id: 1,
                    subsys_id: 1,
                    name: String::new(),
                    occurrence_index: 0,
                },
                "Adapter",
                AdapterIds {
                    vendor_id,
                    device_id: 1,
                    subsys_id: 1,
                    revision: 0,
                },
                AdapterTraits {
                    is_hardware: Some(true),
                    is_integrated: Some(false),
                    ..Default::default()
                },
                primary,
                AdapterTotals::known(8 * GIB, 16 * GIB),
            )
        };
        assert!(adapter_uses_nvml(&make(0x10DE, true)));
        assert!(!adapter_uses_nvml(&make(0x10DE, false)));
        assert!(!adapter_uses_nvml(&make(0x1002, true)));
        assert!(!adapter_uses_nvml(&make(0x8086, true)));

        assert!(!adapter_uses_windows_processes(&make(0x10DE, true)));
        assert!(adapter_uses_windows_processes(&make(0x1002, true)));
        assert!(!adapter_uses_windows_processes(&make(0x1002, false)));
        assert!(adapter_uses_windows_processes(&make(0x8086, true)));
    }

    #[test]
    fn windows_process_data_reports_unavailable_when_no_rows_exist() {
        let empty = windows_process_data(Vec::new());
        assert_eq!(empty, ProcessData::Unavailable(UnavailableReason::NoData));
        assert!(!empty.is_available());

        let rows = vec![ProcessRow {
            pid: 123,
            name: Some("app.exe".to_string()),
            path: Some(r"C:\Apps\app.exe".to_string()),
            start_time: Some(42),
            memory: Reading::Value(1536),
            source: Some(Source::PdhProcessMemory),
        }];
        let available = windows_process_data(rows.clone());
        assert!(available.is_available());
        assert_eq!(available.rows(), Some(rows.as_slice()));
    }
}
