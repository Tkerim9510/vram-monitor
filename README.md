# VRAM Monitor

**A lightweight, native Windows VRAM monitor built entirely in Rust.**

<img width="382" height="452" alt="VRAM Monitor" src="https://github.com/user-attachments/assets/00a55f18-efed-4575-95c3-b293920ac99e" />

*Small footprint. Full visibility.*

[![Latest Release](https://img.shields.io/github/v/release/Tkerim9510/vram-monitor)](https://github.com/Tkerim9510/vram-monitor/releases/latest)

VRAM Monitor shows total and per-process GPU memory across Windows GPUs (NVIDIA, AMD, and Intel) with a vendor-neutral adapter model and guarded process-termination controls. It compiles to a single portable Windows executable (~5.2 MiB) with no installer, no console window, no Electron/WebView/.NET/Python runtime, no `nvidia-smi.exe` subprocess, and no telemetry or network activity.

## Download

Download the latest `vram-monitor.exe` from [Releases](https://github.com/Tkerim9510/vram-monitor/releases/latest) and run it directly.

Releases built by the release workflow publish these assets:

- `vram-monitor.exe` — Windows 10/11 x64, single-file portable executable.
- `vram-monitor.exe.sha256` — separate SHA-256 checksum file for the executable.
- `LICENSE-MIT` and `LICENSE-APACHE` — license texts.

Verify the downloaded executable against the separate checksum asset:

```powershell
Get-FileHash .\vram-monitor.exe -Algorithm SHA256
Get-Content .\vram-monitor.exe.sha256
```

The SHA-256 printed by `Get-FileHash` must match the first value in the checksum file; the file uses the standard `<sha256>  vram-monitor.exe` format. The application version is shown in the window title and embedded in the executable's Windows version metadata.

> **SmartScreen notice:** Release binaries are unsigned, so Windows SmartScreen may show an unknown-publisher warning (**More info → Run anyway**). Build provenance attestation verifies that the executable was built by this repository's GitHub Actions workflow, not publisher identity.

Provenance attestations are stored in GitHub's attestation store, not published as a downloadable release asset, and they cover only `vram-monitor.exe`. Verify a downloaded executable with the GitHub CLI:

```powershell
gh attestation verify .\vram-monitor.exe --repo Tkerim9510/vram-monitor
```

The older `v0.1.0` release predates the checksum, license assets, and release-workflow attestation; its SHA-256 is documented in its release notes.

## Key features

- Vendor-neutral GPU discovery (NVIDIA, AMD, Intel) via DXGI with optional dynamic DXCore loading (`dxcore.dll` is **not** a mandatory PE import).
- Explicit memory-model classification: `Discrete`, `Unified`, or `Unknown`, with honest `unavailable` reporting instead of fabricated numbers.
- Procedural monochrome bar-gauge icon generated directly in Rust (`src/icon.rs`) for the window, taskbar, and executable resources—no external image files.
- Application version shown in the window title and embedded with product name and copyright in the executable's Windows version metadata.
- Header showing GPU name, memory model badge, `used / total GiB`, percentage, and a color-coded usage bar (green `< 60%`, amber `60–85%`, red `> 85%`).
- Clear over-capacity formatting (e.g., `125% (+25% over)`, or `100% of cap (over)` for tiny overages that round to 100%).
- Per-process GPU memory list sorted descending, with `N/A` entries placed last.
- Hover a truncated row for the full executable name and PID; hover the footer for backend source, warnings, or error details (active status messages never hide M4 diagnostics).
- **Kill** button per row with a confirmation dialog (`Shift+Click` skips confirmation for ordinary processes only).
- **Hogs only** filter and **Kill Background Hogs (N)** batch action targeting `chrome.exe`, `msedge.exe`, `discord.exe`, `steamwebhelper.exe`, and `spotify.exe`.
- **Always on top** session toggle (not persisted).
- **Start with Windows** toggle backed by `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (value `VramMonitor`, quoted executable path).

## System requirements

- Windows 10 or Windows 11 (x64) with an active desktop session.
- A DXGI-capable GPU driver (NVIDIA, AMD, or Intel). NVML (`nvml.dll`) is optional and used only when an NVIDIA GPU is present.
- An OpenGL 3.3-capable graphics driver (the UI uses `eframe` with the `glow` renderer).
- No Visual C++ Redistributable required (the MSVC C runtime is statically linked).

## Installation and usage

1. Download `vram-monitor.exe` (or build it from source) and place it anywhere you like.
2. Double-click to run—no installer or console window is opened.
3. Review total GPU memory at the top and per-process VRAM below (updates every second).
4. Click **Kill** on a row and confirm. Hold **Shift** while clicking to skip confirmation for ordinary processes.
5. Toggle **Hogs only** to show only the five tracked background-hog executables, or click **Kill Background Hogs (N)** to review and terminate them together.
6. Toggle **Always on top** (current session only) or **Start with Windows** (persisted in your per-user `Run` key).
7. Close the window to exit cleanly and stop the polling thread.

## Privacy and transparency

- **What it reads:** GPU name, adapter identity/LUID, total/used GPU memory, running GPU process PIDs and memory usage, process executable names and start times (only for PIDs returned by GPU queries), and its own `HKCU\...\Run\VramMonitor` value.
- **What it does not collect:** No telemetry, no analytics, no crash reports, no logging to disk, and no configuration files.
- **Network connections:** None. The application does not make any network requests or check for updates automatically.
- **Privileges:** Runs as the current user with no elevation prompt and no background service.

## Safety and process termination behavior

Termination is forceful (`TerminateProcess`), not a graceful close—unsaved work in the terminated application is lost.

Before terminating, `terminate_verified` checks that the PID still refers to the same process observed in the snapshot:

1. PID `0`, PID `4`, and VRAM Monitor's own PID are always refused.
2. `OpenProcess` requests only `PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE`.
3. `GetProcessTimes` reads the live process creation time and compares it against the snapshot's `sysinfo` start time (Unix seconds).
4. Only if they match is `TerminateProcess` called, followed by up to a `1.5 s` wait for exit.

Failures distinguish already-exited processes, PID reuse / start-time mismatch, access denied, and wait timeout. A failed row kill leaves the process untouched; a batch kill continues through the remaining targets and reports partial results.

**Critical Windows processes** (always require confirmation, even with `Shift+Click`, and show a red warning):
`dwm.exe`, `csrss.exe`, `wininit.exe`, `services.exe`, `lsass.exe`, `winlogon.exe`, `smss.exe`. Terminating critical system processes can freeze or destabilize Windows.

Some processes (elevated services, protected system processes, or games with anti-cheat) cannot be terminated from a non-elevated instance. The footer reports Windows error `5` (access denied) and suggests running VRAM Monitor as administrator.

## VRAM measurement methodology

A single background worker thread polls once per second, publishes the newest snapshot, and requests a UI repaint.

| Data | Source |
| --- | --- |
| Adapter discovery & capacity | DXGI (`CreateDXGIFactory1` → `EnumAdapters1`) + optional dynamic DXCore traits (`LoadLibraryExW`) |
| GPU memory usage & per-process VRAM | Windows PDH (`\GPU Adapter Memory(*)` / `\GPU Process Memory(*)`) filtered by adapter LUID |
| Optional NVIDIA metadata | NVML (`nvml-wrapper`), only when matched by PCI identity on the active primary adapter |
| Executable names & start times | `sysinfo`, refreshing only the PIDs returned by GPU queries |
| Per-user autostart setting | Windows Registry (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`) |
| Verified termination | Win32 `OpenProcess`, `GetProcessTimes`, `TerminateProcess` |

### Memory-model contract

VRAM Monitor selects the primary gauge pool explicitly based on the adapter's memory model:

- **`MemoryModel::Discrete`:** primary gauge uses PDH **dedicated** usage + DXGI `DedicatedVideoMemory`.
- **`MemoryModel::Unified`:** primary gauge uses PDH **shared** usage + DXGI `SharedSystemMemory`.
- **`MemoryModel::Unknown`:** preserves valid dedicated readings without silently substituting shared or NVML capacity.

The `AdapterCapacity` capability flag reports availability strictly for the pool selected by the primary gauge.

### Rediscovery and NVML safety

- Forced rediscovery triggered by unknown PDH LUIDs is gated: it runs only when the set of unknown LUIDs changes and respects `REDISCOVER_INTERVAL`.
- On every rediscovery boundary, the cached NVML `device_index` is re-validated against the current primary adapter's PCI IDs. On mismatch or unavailability, cached NVML metadata is invalidated to `Unavailable` rather than attributing another GPU's data.
- Paravirtualized render adapters are preserved when physical hardware is absent.

Values closely match Task Manager's GPU memory columns, though minor differences are expected because each tool samples counters at slightly different moments.

If a backend cannot provide a value, the UI reports it as unavailable (`N/A` per row or diagnostic footer details on hover) rather than showing fabricated or mismatched data.

## Known limitations & validation status

- **Windows 10/11 x64** only; requires an OpenGL 3.3-capable driver.
- **Hardware validation status:** Verified live on Windows with **NVIDIA GeForce RTX 4060 Ti** + **Intel UHD 770**. **Not yet validated on real AMD hardware** (e.g., RX 7700 XT), **RDP / GPU-P** sessions, **driver reset / hotplug**, or **Windows environments missing `dxcore.dll`**.
- The `PROCESSES (N)` count in the header always reflects the total number of rows, regardless of the **Hogs only** filter.
- The release executable is **unsigned** (see SmartScreen notice above).
- No system tray mode, auto-updater, or multi-GPU selector.

## Troubleshooting

- **"VRAM Monitor could not start" on launch:** Ensure your GPU driver supports OpenGL 3.3 (try updating your graphics driver).
- **"GPU data unavailable":** Confirm a compatible GPU and current driver are installed. Hover the footer for the underlying backend error message.
- **Per-process VRAM shows `N/A` or "Per-process data limited":** Windows GPU performance counters may be unavailable or disabled for your driver session. Hover the footer for the exact PDH or DXGI error.
- **"Access denied (Windows error 5)" when killing a process:** The target process is elevated or protected. Close it directly or run VRAM Monitor as administrator if appropriate.
- **Old pinned taskbar icon:** If you previously pinned an older build, unpin and re-pin the executable so Windows refreshes its cached icon.

## Measured footprint

Measured on Windows with an NVIDIA GeForce RTX 4060 Ti (WDDM), 24 logical CPUs, release build (`vram-monitor.exe`, 5.1 MiB, pre-Phase 2.5 baseline), window open and polling every second:

| Metric | Result |
| --- | --- |
| Idle CPU (66 s sample after 10 s warm-up) | **0.055 % of the whole machine** (≈ 1.3 % of one core; 0.875 s CPU over 66.2 s) |
| Working Set – Private at normal idle | **65–66 MiB** |
| Total Working Set at normal idle | **100–101 MiB** |
| Private Bytes / commit charge at idle | **~96.5 MiB** |
| Working Set after manual `EmptyWorkingSet` trim | **10–11 MiB total**, 5.5–6.5 MiB private |
| Loaded NVIDIA modules (mapped images, largely shareable) | `nvgpucomp64.dll` 105.7 MiB, `nvoglv64.dll` 46.6 MiB, `nvml.dll` 22.3 MiB |
| Threads / handles at idle | 10–15 / ~363 |
| Poll interval | 1000 ms |

These figures reflect the single measured system above and are not comparative claims against other tools. The app does not call `EmptyWorkingSet` on itself, so the normal-idle figures are what to expect after launch.

## Building from source

Prerequisites:

- Rust stable with the MSVC toolchain (MSRV `1.95`, edition `2024`; each release's generated notes record the compiler version used).
- Visual Studio 2022 Build Tools with the "Desktop development with C++" workload (MSVC linker, Windows SDK, and `rc.exe`).

```powershell
cargo build --release --locked
```

The binary is written to `target\release\vram-monitor.exe`. Release builds use `opt-level = "z"`, `lto = true`, `codegen-units = 1`, and `strip = true`. `.cargo/config.toml` passes `+crt-static` for `x86_64-pc-windows-msvc` so no VC++ Redistributable is needed.

Run checks:

```powershell
cargo fmt --check
cargo clippy --locked -- -D warnings
cargo test --locked
```

Two ignored hardware probes are available on machines with compatible GPUs:

```powershell
cargo test probe_hardware_counters -- --ignored --nocapture
```

### Project layout

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | Windows-subsystem entry point, versioned window title, fixed-size window options, icon setup, fatal error dialog |
| `src/icon.rs` | Procedural monochrome icon generator (RGBA pixels for window and `.ico` resource) |
| `src/app.rs` | `egui` UI, styling, over-capacity formatting, confirmation modal, kill/toggle actions, footer status & diagnostics |
| `src/model.rs` | Vendor-neutral adapter model, `Discrete`/`Unified`/`Unknown` memory-model semantics, capacity capability logic |
| `src/gpu.rs` | DXGI adapter discovery, dynamic DXCore loading (`LoadLibraryExW`), and PDH GPU memory counters |
| `src/nvml_backend.rs` | Optional NVML backend with PCI-based `device_index` validation on rediscovery |
| `src/monitor.rs` | Background polling thread, gated rediscovery, snapshot merging, `sysinfo` lookup, classification |
| `src/platform.rs` | PID + creation-time verified termination and `HKCU\...\Run` autostart helper |
| `build.rs` | Renders the procedural `.ico`, generates Windows `VERSIONINFO` from Cargo metadata, and compiles both with `rc.exe` |
| `.cargo/config.toml` | Static MSVC C runtime linkage |
| `Cargo.toml` | Dependencies and size-oriented release profile |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for design principles, local checks, and PR guidelines. To report a security issue, see [SECURITY.md](SECURITY.md).

## License

VRAM Monitor is dual-licensed under your choice of either the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE) (SPDX: `MIT OR Apache-2.0`).
