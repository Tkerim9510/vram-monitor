# VRAM Monitor

A small, native Windows desktop app (Rust + `eframe`/`egui` + `nvml-wrapper`) that shows total and per-process NVIDIA GPU memory, with guarded process-termination controls.

It never spawns `nvidia-smi.exe`, has no console window, and uses no Electron/webview runtime. The release executable is about **5.1 MiB** and statically links the C runtime, so the single `.exe` is plug-and-play.

## Download

Grab the latest `vram-monitor.exe` from [Releases](https://github.com/Tkerim9510/vram-monitor/releases/latest) and run it. No installer, console, or separate runtime is required (Windows 10/11 x64, an NVIDIA GPU with a recent driver, and OpenGL 3.3 support).

## Features

- Compact dark window, fixed at **380 × 420** logical pixels (non-resizable), centered at launch.
- Custom monochrome procedural app icon (rounded tile with a white bar-gauge motif, generated in Rust with no image assets) in the title bar, taskbar, and executable.
- Header with GPU name, `used / total GiB`, percentage, and a usage bar:
  - green below 60 %
  - amber from 60 % to 85 %
  - red above 85 %
- Per-process VRAM list, sorted by VRAM descending. Rows with no readable value come last.
- Hover a truncated name for the full name and PID; hover the footer for data-source/status details.
- **Always on top** toggle (native topmost window level).
- **Start with Windows** toggle backed by `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (value `VramMonitor`, quoted executable path). The checkbox state is read back from the registry at startup, so it reflects the real system state.
- **Kill** button on every row:
  - Opens a confirmation dialog by default.
  - **Shift+Click** skips the dialog for ordinary processes only.
  - Critical Windows processes always require confirmation and show an additional red warning.
- **Kill Background Hogs (N)** button with a confirmation dialog listing every target, its PID, and its VRAM (plus total VRAM). Targets are processes whose executable name is one of:
  `chrome.exe`, `msedge.exe`, `discord.exe`, `steamwebhelper.exe`, `spotify.exe`.
- **Hogs only** filter shows just those background-hog processes. Hog rows are highlighted in amber with a `•` marker.
- Footer status line reports successes, failures, partial batch failures, and access-denied hints. Hover for details.

## Safety and termination behavior

Termination is forceful (`TerminateProcess`), not a graceful close, so unsaved work in the target is lost.

Before terminating, the app verifies that the PID still belongs to the process that was observed in the snapshot:

1. PIDs `0`, `4`, and the monitor's own PID are always refused.
2. `OpenProcess` requests only `PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE`.
3. The live creation time is read with `GetProcessTimes` and compared with the snapshot's `sysinfo` start time (converted from Windows FILETIME seconds to Unix seconds).
4. Only if they match is `TerminateProcess` called; the app then waits up to 1.5 s for exit.

Failures distinguish already-exited processes, PID reuse/start-time mismatch, access denied, and timeout. A failed row kill leaves the process untouched. A batch kill continues through remaining targets and reports how many succeeded and which targets failed. After any successful kill the worker is asked to refresh immediately.

Critical process names (always confirmation): `dwm.exe`, `csrss.exe`, `wininit.exe`, `services.exe`, `lsass.exe`, `winlogon.exe`, `smss.exe`.

Processes running elevated or protected (for example some system services or games with anti-cheat) cannot be terminated by a non-elevated app; the footer will show "access denied" (Windows error 5) with a hint to run VRAM Monitor as administrator. Terminating critical system processes can freeze or crash Windows even after confirmation.

## How the data is collected

One background worker thread polls once per second and publishes the latest snapshot; it wakes the UI with a repaint request. The UI itself requests a repaint after 1 s as a fallback.

| Data | Source |
| --- | --- |
| GPU name, total VRAM, used VRAM | NVML (`nvml-wrapper`, device 0) |
| Process PIDs | NVML `running_graphics_processes()` and `running_compute_processes()` (deduplicated by PID) |
| Per-process VRAM | NVML `usedGpuMemory` when available; otherwise the Windows PDH fallback |
| Process executable names and start times | `sysinfo`, refreshing only the PIDs that need metadata |
| Per-user startup state | Windows registry (`HKCU\...\Run`) |
| Termination identity check / kill | Win32 `OpenProcess`, `GetProcessTimes`, `TerminateProcess` |

### WDDM fallback

Under Windows Display Driver Model (WDDM) drivers — which includes consumer GeForce cards such as the RTX 4060 Ti — NVML reports per-process memory as `NVML_VALUE_NOT_AVAILABLE`. The app detects that (or an empty NVML process list) and falls back to Windows' own GPU performance counters:

- The NVIDIA adapter's LUID is found with DXGI (`CreateDXGIFactory1` → `EnumAdapters1`, vendor `0x10DE`, non-software, largest dedicated memory).
- PDH query `\GPU Process Memory(*)\Dedicated Usage` is read as raw large values.
- Instance names are parsed as `pid_<pid>_luid_0x<high>_0x<low>_phys_<n>`; only entries whose LUID matches the NVIDIA adapter are used, and multiple entries for the same PID are summed.

NVML is still used for the GPU name, total/used VRAM, and the initial PID list. If both sources fail to provide a process's memory, the row shows `N/A`; if neither source can enumerate any process, the footer says so. Values are dedicated GPU memory and should closely match Task Manager's per-process "Dedicated GPU memory" column; small differences can occur because the two tools sample counters at slightly different moments.

Limitations:

- NVIDIA GPUs only, single GPU (NVML device index 0).
- Windows 10/11 with a desktop session; the UI requires an OpenGL 3.3-capable driver.
- The per-process process count in the header is the total number of rows, regardless of the "Hogs only" filter.

## Build

Prerequisites:

- Rust stable with the MSVC toolchain (built with Rust 1.101, edition 2024).
- Visual Studio 2022 Build Tools with the "Desktop development with C++" workload (MSVC linker and Windows SDK).
- A recent NVIDIA display driver (NVML).

```powershell
cargo build --release
```

The executable is `target\release\vram-monitor.exe` (about 5.1 MiB). The release profile uses `opt-level = "z"`, `lto = true`, `codegen-units = 1`, and `strip = true`. `.cargo/config.toml` builds the MSVC target with `+crt-static`, so the executable does not need the Visual C++ redistributable. `src/icon.rs` generates the 128×128 window icon as an RGBA buffer at startup and passes it to `ViewportBuilder::with_icon`; `build.rs` renders the same procedural design into a multi-resolution `.ico` in `OUT_DIR` and compiles it into the executable's resources with `rc.exe`, so Explorer and pinned taskbar shortcuts show the same icon. No image files are stored in the repository. The binary uses `#![windows_subsystem = "windows"]` outside test builds, so no console opens; fatal startup errors are shown in a native message box.

Run tests and lints:

```powershell
cargo test
cargo clippy --release -- -D warnings
cargo fmt --check
```

Unit tests cover PID merge/dedup logic, sorting, formatting, hog/critical classification, confirmation policy, PDH instance parsing, quoted Run values, verified termination, and a Run-key round trip under an isolated test value name. The termination test launches and kills a disposable `ping.exe`; no real user application is touched. One ignored hardware probe is available:

```powershell
cargo test probe_hardware_counters -- --ignored --nocapture
```

## Usage

1. Run the downloaded `vram-monitor.exe` or `target\release\vram-monitor.exe` (or enable **Start with Windows** and sign out/in).
2. Watch total usage at the top; the process list updates every second and is sorted by VRAM descending.
3. Click **Kill** on a row and confirm. Hold **Shift** while clicking to skip the dialog for ordinary processes.
4. Use **Hogs only** to focus on known background hogs, or **Kill Background Hogs (N)** to review and terminate all of them at once.
5. **Always on top** keeps the window above other windows for the current session; the setting is not persisted.
6. Closing the window exits the worker thread cleanly.

## Measured footprint

Measured on Windows with an NVIDIA GeForce RTX 4060 Ti (WDDM), 24 logical CPUs, release build (`vram-monitor.exe`, 5.1 MiB), window open and polling every second:

| Metric | Result |
| --- | --- |
| Idle CPU, 66 s sample after 10 s warm-up | **0.055 % of the whole machine** (≈ 1.3 % of one core; 0.875 s CPU over 66.2 s) |
| Working Set – Private (Task Manager "Memory" style) at normal idle | **65–66 MiB** |
| Total Working Set at normal idle | **100–101 MiB** |
| Private Bytes / commit charge at idle | about **96.5 MiB** |
| Working Set right after a manual working-set trim (`EmptyWorkingSet`, e.g. Task Manager → "Trim working set") | **10–11 MiB total**, 5.5–6.5 MiB private; stays low while idle and pages back in on demand |
| Loaded NVIDIA modules attributed to the process | `nvgpucomp64.dll` 105.7 MiB, `nvoglv64.dll` 46.6 MiB, `nvml.dll` 22.3 MiB (mapped images, largely shareable) |
| Threads / handles at idle | 10–15 / ~363 |
| Poll interval | 1000 ms |

The 1 s polling cadence (NVML queries, a PDH sample, a filtered `sysinfo` refresh, and one redraw) accounts for roughly 1.3 % of a single core, or about 0.055 % of this 24-thread machine. Resident memory depends on the working-set state: at normal idle the process holds 100–101 MiB total working set (65–66 MiB private), with the rest being shareable NVIDIA driver pages. A manual working-set trim drops it to about 10–11 MiB total (5.5–6.5 MiB private), where it remains while idle and faults pages back in as needed. Private commit stays around 96.5 MiB; the app does not call `EmptyWorkingSet` on itself, so the normal-idle figures are the ones to expect after launch.

## Project layout

| File | Responsibility |
| --- | --- |
| `src/main.rs` | Windows-subsystem entry point, fixed-size native window options, window icon setup, fatal error message box |
| `src/icon.rs` | Dependency-free procedural monochrome icon generator (RGBA pixels for the window and the executable resource) |
| `src/app.rs` | egui UI, styling, confirmation modal, action handling, footer/status messages |
| `src/monitor.rs` | Polling worker, snapshot model, NVML/PDH merge, `sysinfo` lookup, formatting, hog/critical classification |
| `src/win_gpu.rs` | DXGI NVIDIA adapter LUID lookup and PDH `GPU Process Memory` reader |
| `src/platform.rs` | Verified process termination and Windows Run-key autostart read/write/delete |
| `build.rs` | Renders the procedural `.ico` and embeds it into the executable resources with `rc.exe` |
| `.cargo/config.toml` | Static MSVC C runtime for a self-contained executable |
| `Cargo.toml` | Dependencies and size-oriented release profile |
