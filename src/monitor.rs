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
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

use crate::error::{Backend, Diagnostic, DiagnosticCategory, ErrorCode};
use crate::gpu::{self, AdapterMemoryCounters, ProcessMemoryCounters};
use crate::model::{
    AdapterDescriptor, AdapterLuid, AppSnapshot, DiscoveryResult, MemoryReadings, ProcessData,
    ProcessRow, Reading, Source, UnavailableReason, Vendor, build_app_snapshot,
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
pub const CRITICAL_EXECUTABLES: [&str; 7] = [
    "dwm.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "winlogon.exe",
    "smss.exe",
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
    force_rediscovery: bool,
}

impl Worker {
    fn new() -> Self {
        Self {
            discovery: None,
            last_discovery: None,
            counters: None,
            nvidia: None,
            force_rediscovery: false,
        }
    }

    fn maybe_rediscover(&mut self) {
        let now = Instant::now();
        let discovery_empty = self
            .discovery
            .as_ref()
            .is_none_or(|discovery| discovery.adapters.is_empty());
        let due = self.discovery.is_none()
            || discovery_empty
            || self.force_rediscovery
            || self
                .last_discovery
                .is_none_or(|last| now.duration_since(last) >= REDISCOVER_INTERVAL);
        if !due {
            return;
        }

        let old_primary = self.discovery.as_ref().and_then(primary_identity);
        let new_discovery = gpu::discover_adapters();
        let new_primary = primary_identity(&new_discovery);
        if old_primary != new_primary {
            self.nvidia = None;
        } else if let Some(compat) = self.nvidia.as_mut() {
            compat.retry_failed();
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
                (
                    ProcessData::Unavailable(UnavailableReason::NotImplemented),
                    Vec::new(),
                )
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

        let known_luids: BTreeSet<AdapterLuid> = discovery
            .adapters
            .iter()
            .map(|adapter| adapter.luid)
            .chain(discovery.ignored_luids.iter().copied())
            .collect();
        if memory
            .adapters
            .keys()
            .any(|luid| !known_luids.contains(luid))
        {
            self.force_rediscovery = true;
        }

        let discovery = self
            .discovery
            .as_ref()
            .expect("discovery populated before snapshot build");
        let nvidia = &mut self.nvidia;
        build_app_snapshot(discovery, &memory, |descriptor| {
            if descriptor.is_primary && descriptor.vendor == Vendor::Nvidia {
                let compat = nvidia.get_or_insert_with(|| NvidiaCompat::new(descriptor.clone()));
                compat.poll()
            } else {
                (
                    ProcessData::Unavailable(UnavailableReason::NotImplemented),
                    Vec::new(),
                )
            }
        })
    }
}

fn primary_identity(discovery: &DiscoveryResult) -> Option<(AdapterLuid, Vendor)> {
    discovery
        .adapters
        .iter()
        .find(|adapter| adapter.is_primary)
        .map(|adapter| (adapter.luid, adapter.vendor))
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

/// Compatibility path that keeps verified NVIDIA per-process data available via
/// the existing PDH LUID reader and safely loaded NVML until PR 3 replaces it.
struct NvidiaCompat {
    adapter: AdapterDescriptor,
    nvml: Option<NvmlState>,
    nvml_attempted: bool,
    nvml_diagnostic: Option<Diagnostic>,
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
            nvml_diagnostic: None,
            process_counters: None,
            counters_attempted: false,
            counters_diagnostic: None,
        }
    }

    fn retry_failed(&mut self) {
        if self.nvml.is_none() {
            self.nvml_attempted = false;
            self.nvml_diagnostic = None;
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
            Ok(state) => self.nvml = Some(state),
            Err(diagnostic) => {
                self.nvml_diagnostic = Some(diagnostic.with_adapter(self.adapter.luid))
            }
        }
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

    fn poll(&mut self) -> (ProcessData, Vec<Diagnostic>) {
        self.ensure_nvml();
        self.ensure_counters();

        let mut diagnostics = Vec::new();
        if let Some(diagnostic) = &self.nvml_diagnostic {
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
            return (
                ProcessData::Unavailable(UnavailableReason::CounterMissing),
                diagnostics,
            );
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
                RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
            ) {
                Ok(mut system) => {
                    let sys_pids: Vec<Pid> = pids.iter().copied().map(Pid::from_u32).collect();
                    system.refresh_processes_specifics(
                        ProcessesToUpdate::Some(&sys_pids),
                        true,
                        ProcessRefreshKind::nothing(),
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
                    return (
                        ProcessData::Unavailable(UnavailableReason::NoData),
                        diagnostics,
                    );
                }
            }
        }

        sort_rows(&mut rows);
        (ProcessData::Available(rows), diagnostics)
    }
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

/// Returns the base executable name in lowercase.
pub fn normalize_exe_name(name: &str) -> String {
    name.rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

pub fn is_hog(name: &str) -> bool {
    let base = normalize_exe_name(name);
    HOG_EXECUTABLES.contains(&base.as_str())
}

pub fn is_critical_process(name: &str) -> bool {
    let base = normalize_exe_name(name);
    CRITICAL_EXECUTABLES.contains(&base.as_str())
}

/// GPU usage as a fraction clamped to `0.0..=1.0`.
pub fn usage_ratio(used_bytes: u64, total_bytes: u64) -> f32 {
    if total_bytes == 0 {
        0.0
    } else {
        (used_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0) as f32
    }
}

/// Formats used and total VRAM for the header, e.g. `3.1 / 8.0 GiB`.
pub fn format_usage(used_bytes: u64, total_bytes: u64) -> String {
    format!(
        "{:.1} / {:.1} GiB",
        used_bytes as f64 / GIB as f64,
        total_bytes as f64 / GIB as f64
    )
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

    fn row(pid: u32, name: &str, vram: Option<u64>, start_time: u64) -> ProcessRow {
        ProcessRow {
            pid,
            name: Some(name.to_string()),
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
    fn classifies_hogs_and_critical_processes() {
        assert!(is_hog("chrome.exe"));
        assert!(is_hog(
            "C:\\Program Files\\Google\\Chrome\\Application\\CHROME.EXE"
        ));
        assert!(is_hog("SteamWebHelper.exe"));
        assert!(!is_hog("notchrome.exe"));
        assert!(!is_hog("firefox.exe"));

        assert!(is_critical_process("dwm.exe"));
        assert!(is_critical_process("C:\\Windows\\System32\\LSASS.EXE"));
        assert!(!is_critical_process("explorer.exe"));
    }

    #[test]
    fn formats_usage_and_process_vram() {
        assert_eq!(format_usage(3 * GIB, 8 * GIB), "3.0 / 8.0 GiB");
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
    fn clamps_usage_ratio() {
        assert_eq!(usage_ratio(10, 0), 0.0);
        assert_eq!(usage_ratio(1, 2), 0.5);
        assert_eq!(usage_ratio(20, 10), 1.0);
    }
}
