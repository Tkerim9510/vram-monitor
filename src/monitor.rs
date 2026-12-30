//! Background GPU polling and data model shared with the UI.
//!
//! A single dedicated thread owns NVML, the Windows GPU counters, and the
//! `sysinfo` process lookup. It publishes the latest snapshot through a mutex
//! slot and wakes the UI with `Context::request_repaint`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eframe::egui;
use nvml_wrapper::Device;
use nvml_wrapper::Nvml;
use nvml_wrapper::enums::device::UsedGpuMemory;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

use crate::win_gpu::GpuCounters;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRow {
    pub pid: u32,
    pub name: String,
    /// Effective per-process VRAM in bytes, or `None` when neither NVML nor
    /// the Windows counters could provide a value.
    pub vram_bytes: Option<u64>,
    /// Process creation time as Unix seconds, used to detect PID reuse.
    pub start_time: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerProcessSource {
    Nvml,
    WindowsCounters,
    Mixed,
    Unavailable,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub gpu_name: Option<String>,
    pub total_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub rows: Vec<ProcessRow>,
    pub source: PerProcessSource,
    /// Fatal error for the current poll (NVML unavailable, etc.).
    pub error: Option<String>,
    /// Non-fatal warning (partial NVML process list, counter fallback failure).
    pub warning: Option<String>,
}

impl Snapshot {
    fn error(gpu_name: Option<String>, error: String) -> Self {
        Self {
            gpu_name,
            total_bytes: None,
            used_bytes: None,
            rows: Vec::new(),
            source: PerProcessSource::Unavailable,
            error: Some(error),
            warning: None,
        }
    }
}

/// Handle to the background polling thread.
pub struct Monitor {
    latest: Arc<Mutex<Option<Snapshot>>>,
    commands: Sender<WorkerCommand>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    pub fn spawn(ctx: egui::Context) -> Self {
        let latest = Arc::new(Mutex::new(None));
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
    pub fn take_latest(&self) -> Option<Snapshot> {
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
    latest: Arc<Mutex<Option<Snapshot>>>,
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

struct NvmlState {
    nvml: Nvml,
    gpu_name: String,
}

struct Worker {
    nvml: Option<NvmlState>,
    counters: Option<GpuCounters>,
    counters_failed: bool,
}

impl Worker {
    fn new() -> Self {
        Self {
            nvml: None,
            counters: None,
            counters_failed: false,
        }
    }

    fn poll(&mut self) -> Snapshot {
        if self.nvml.is_none() {
            match init_nvml() {
                Ok(state) => self.nvml = Some(state),
                Err(error) => return Snapshot::error(None, error),
            }
        }

        let Some(state) = self.nvml.as_ref() else {
            return Snapshot::error(None, "NVML state unavailable".to_string());
        };
        let gpu_name = state.gpu_name.clone();

        let device = match state.nvml.device_by_index(0) {
            Ok(device) => device,
            Err(error) => return Snapshot::error(Some(gpu_name), format!("NVML device: {error}")),
        };
        let memory = match device.memory_info() {
            Ok(memory) => memory,
            Err(error) => {
                return Snapshot::error(Some(gpu_name), format!("NVML memory: {error}"));
            }
        };

        let mut warning = None;
        let (nvml_rows, nvml_warning) = query_nvml_processes(&device);
        if let Some(nvml_warning) = nvml_warning {
            push_warning(&mut warning, nvml_warning);
        }

        let mut nvml_resolved_pids = BTreeSet::new();
        let mut merged: BTreeMap<u32, Option<u64>> = BTreeMap::new();
        for (pid, vram) in nvml_rows {
            if vram.is_some() {
                nvml_resolved_pids.insert(pid);
            }
            merged.insert(pid, vram);
        }

        // Under WDDM every NVML per-process value is unavailable, so the
        // Windows counter fallback is used. It also runs when NVML reports no
        // processes, so counter-only processes can still be discovered.
        let use_counter_fallback = merged.is_empty() || merged.values().any(Option::is_none);
        let mut counter_resolved_pids = BTreeSet::new();

        if use_counter_fallback {
            if self.counters.is_none() && !self.counters_failed {
                match GpuCounters::new() {
                    Ok(counters) => self.counters = Some(counters),
                    Err(error) => {
                        self.counters_failed = true;
                        push_warning(
                            &mut warning,
                            format!("Windows GPU counters unavailable: {error}"),
                        );
                    }
                }
            }

            if let Some(counters) = self.counters.as_ref() {
                match counters.read() {
                    Ok(by_pid) => {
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
                    Err(error) => push_warning(
                        &mut warning,
                        format!("Windows GPU counters unavailable: {error}"),
                    ),
                }
            }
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
                        // A lookup miss means the process exited after the GPU
                        // lists were read; omit the stale row.
                        let Some(process) = system.process(Pid::from_u32(pid)) else {
                            continue;
                        };
                        let name = process.name().to_string_lossy().into_owned();
                        let name = if name.is_empty() {
                            "unknown".to_string()
                        } else {
                            name
                        };
                        let Some(&vram_bytes) = merged.get(&pid) else {
                            continue;
                        };
                        rows.push(ProcessRow {
                            pid,
                            name,
                            vram_bytes,
                            start_time: process.start_time(),
                        });
                    }
                }
                Err(error) => push_warning(&mut warning, format!("Process lookup failed: {error}")),
            }
        }

        sort_rows(&mut rows);

        let nvml_used = rows.iter().any(|row| nvml_resolved_pids.contains(&row.pid));
        let counters_used = rows
            .iter()
            .any(|row| counter_resolved_pids.contains(&row.pid));
        let source = source_from_flags(nvml_used, counters_used);

        Snapshot {
            gpu_name: Some(gpu_name),
            total_bytes: Some(memory.total),
            used_bytes: Some(memory.used),
            rows,
            source,
            error: None,
            warning,
        }
    }
}

fn init_nvml() -> Result<NvmlState, String> {
    let nvml = Nvml::init().map_err(|error| format!("NVML initialization failed: {error}"))?;
    let device = nvml
        .device_by_index(0)
        .map_err(|error| format!("NVML device 0 unavailable: {error}"))?;
    let gpu_name = device
        .name()
        .map_err(|error| format!("NVML GPU name query failed: {error}"))?;
    // Validate that memory queries work before reporting NVML as ready.
    device
        .memory_info()
        .map_err(|error| format!("NVML memory query failed: {error}"))?;
    Ok(NvmlState { nvml, gpu_name })
}

fn query_nvml_processes(device: &Device<'_>) -> (BTreeMap<u32, Option<u64>>, Option<String>) {
    let graphics = device.running_graphics_processes();
    let compute = device.running_compute_processes();

    let mut merged = BTreeMap::new();
    let mut errors = Vec::new();

    for result in [graphics, compute] {
        match result {
            Ok(processes) => {
                for process in processes {
                    let bytes = match process.used_gpu_memory {
                        UsedGpuMemory::Used(bytes) => Some(bytes),
                        UsedGpuMemory::Unavailable => None,
                    };
                    merge_memory(&mut merged, process.pid, bytes);
                }
            }
            Err(error) => errors.push(error.to_string()),
        }
    }

    let warning = if errors.is_empty() {
        None
    } else {
        Some(format!("NVML process list: {}", errors.join("; ")))
    };
    (merged, warning)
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

fn source_from_flags(nvml_used: bool, counters_used: bool) -> PerProcessSource {
    match (nvml_used, counters_used) {
        (true, true) => PerProcessSource::Mixed,
        (true, false) => PerProcessSource::Nvml,
        (false, true) => PerProcessSource::WindowsCounters,
        (false, false) => PerProcessSource::Unavailable,
    }
}

fn push_warning(slot: &mut Option<String>, message: String) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&message);
        }
        None => *slot = Some(message),
    }
}

fn sort_rows(rows: &mut [ProcessRow]) {
    rows.sort_by(|a, b| {
        // Option ordering puts Some before None in reverse (descending) order.
        b.vram_bytes
            .cmp(&a.vram_bytes)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, name: &str, vram: Option<u64>, start_time: u64) -> ProcessRow {
        ProcessRow {
            pid,
            name: name.to_string(),
            vram_bytes: vram,
            start_time,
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
            row(3, "beta.exe", None, 0),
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
        assert_eq!(format_vram_short(Some(0)), "0 MiB");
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

    #[test]
    fn labels_per_process_source() {
        assert_eq!(source_from_flags(true, false), PerProcessSource::Nvml);
        assert_eq!(
            source_from_flags(false, true),
            PerProcessSource::WindowsCounters
        );
        assert_eq!(source_from_flags(true, true), PerProcessSource::Mixed);
        assert_eq!(
            source_from_flags(false, false),
            PerProcessSource::Unavailable
        );
    }
}
