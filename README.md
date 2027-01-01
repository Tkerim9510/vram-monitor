# VRAM Monitor

**A lightweight, native Windows VRAM monitor built entirely in Rust.**

<img width="382" height="452" alt="VRAM Monitor" src="https://github.com/user-attachments/assets/00a55f18-efed-4575-95c3-b293920ac99e" />

*Small footprint. Full visibility.*

[![Latest Release](https://img.shields.io/github/v/release/Tkerim9510/vram-monitor)](https://github.com/Tkerim9510/vram-monitor/releases/latest)

VRAM Monitor shows adapter-wide GPU memory usage across Windows GPUs (NVIDIA, AMD, and Intel) with a vendor-neutral adapter model, per-process GPU memory for the primary adapter (NVML plus PDH fallback on NVIDIA; PDH counters for AMD and Intel), and guarded process-termination controls. It compiles to a single portable Windows executable (~5.2 MiB) with no installer, no console window, no Electron/WebView/.NET/Python runtime, no `nvidia-smi.exe` subprocess, and no telemetry or network activity.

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
- Per-process GPU memory list for the primary adapter (NVIDIA via NVML + PDH fallback; AMD/Intel via PDH `GPU Process Memory`), sorted descending, with `N/A` entries placed last.
- Hover a truncated row for the full executable name, PID, and path; hover the footer for backend source, warnings, or error details (active status messages never hide M4 diagnostics).
- **Kill** button per row with a confirmation dialog (`Shift+Click` skips confirmation for ordinary processes only; Windows system processes always ask, and the seven protected Windows executables have no Kill button).
- **Hogs only** filter and **Kill Background Hogs (N)** batch action targeting `chrome.exe`, `msedge.exe`, `discord.exe`, `steamwebhelper.exe`, and `spotify.exe`, excluding all Windows system and protected processes.
- Collapsible **Windows (N)** process group (collapsed by default) with no group Kill action; its VRAM total marks incomplete sums when any member reports `N/A` and never counts `N/A` as zero.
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
3. Review total GPU memory at the top and per-process VRAM below for the primary adapter (updates every second).
4. Click **Kill** on a row and confirm. Hold **Shift** while clicking to skip confirmation for ordinary processes; Windows system processes always require confirmation, and protected Windows executables cannot be killed from the UI.
5. Toggle **Hogs only** to show only the five tracked background-hog executables, or click **Kill Background Hogs (N)** to review and terminate them together. System and protected processes are excluded from this batch action.
6. Expand **Windows (N)** to inspect system processes whose executable path is inside the Windows directory (plus protected names whose path is unavailable). The group has no group Kill action, and its total is marked incomplete when some rows report `N/A`.
7. Toggle **Always on top** (current session only) or **Start with Windows** (persisted in your per-user `Run` key).
8. Close the window to exit cleanly and stop the polling thread.

## Privacy and transparency

- **What it reads:** GPU name, adapter identity/LUID, total/used GPU memory, running GPU process PIDs, memory usage, executable names and full executable paths, process start times (only for PIDs returned by GPU queries), the Windows directory path (`GetWindowsDirectoryW`), and its own `HKCU\...\Run\VramMonitor` value.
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

**Process classification:** each process's full executable path is normalized lexically (case-insensitive, `/` and `\` treated alike, `.`/`..` collapsed, `\\?\` and `\??\` prefixes handled, component boundaries checked against the Windows directory from `GetWindowsDirectoryW`). A known normalized path inside the Windows directory is a **Windows system process** and belongs to the **Windows** group. A known path outside it is non-system regardless of the executable name. If the path is unavailable or cannot be normalized, only the protected names below are recognized (and join the **Windows** group); other rows remain unclassified/unknown.

**Protected Windows processes** (no Kill button, rejected by termination logic, excluded from all batch actions, and always require confirmation if a kill path is reached):
`dwm.exe`, `csrss.exe`, `wininit.exe`, `services.exe`, `lsass.exe`, `winlogon.exe`, `smss.exe`. Protection applies even if the path is known and lies outside the Windows directory. The **Windows** group has no group Kill action.

Other Windows system processes (for example `explorer.exe` inside the Windows directory) keep an individual Kill button, but always show the confirmation dialog with a warning—even with `Shift+Click`. They are excluded from **Kill Background Hogs**.

The **Windows** group total sums known member readings. If some members report `N/A`, the total is marked incomplete (for example `1.50 GiB+ (2 N/A)`); if all members report `N/A`, it shows `N/A`. Unavailable readings are never counted as zero.

Some processes (elevated services, protected system processes, or games with anti-cheat) cannot be terminated from a non-elevated instance. The footer reports Windows error `5` (access denied) and suggests running VRAM Monitor as administrator.

## VRAM measurement methodology

A single background worker thread polls once per second, publishes the newest snapshot, and requests a UI repaint. DXGI adapter discovery runs at startup and is rediscovered periodically (every 30 seconds or when a device change is detected); adapter metadata is cached between rediscoveries.

| Data | Source |
| --- | --- |
| Adapter inventory, LUIDs, names, PCI IDs | DXGI (`CreateDXGIFactory1` → `EnumAdapters1` → `GetDesc1`) |
| Hardware/integrated/indirect/virtual traits | DXCore (`IsHardware`, `IsIntegrated`, `IsDetachable`, loaded dynamically when available) and D3DKMT `KMTQAITYPE_ADAPTERTYPE` when supported |
| Display-output presence | DXGI `IDXGIAdapter::EnumOutputs(0)` |
| Dedicated/shared adapter usage | Windows PDH `\GPU Adapter Memory(*)\Dedicated Usage` and `Shared Usage`, matched by LUID |
| Dedicated/shared capacity | DXGI `DedicatedVideoMemory` / `SharedSystemMemory` for every vendor; the gauge, percentages, and overflow math use only this DXGI capacity |
| Secondary NVIDIA device metadata | NVML `memory_info().total`, refreshed only at rediscovery boundaries and labeled `current`, `stale`, or `unavailable`; shown separately and never used as gauge capacity |
| Per-process VRAM (primary NVIDIA adapter) | NVML `usedGpuMemory` when available; otherwise Windows PDH `\GPU Process Memory(*)\Dedicated Usage` |
| Per-process VRAM (primary AMD/Intel adapter) | Windows PDH `\GPU Process Memory(*)` filtered by primary-adapter LUID: `Dedicated Usage` for `Discrete`, `Shared Usage` for `Unified`, and `Dedicated Usage` with an explicit Unknown-model label for `Unknown` |
| Executable names, full executable paths & start times | `sysinfo`, refreshing only the PIDs returned by GPU queries (only on the primary adapter's process path) |
| Windows directory | `GetWindowsDirectoryW`, queried once per process lifetime |
| Per-user autostart setting | Windows Registry (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`) |
| Verified termination | Win32 `OpenProcess`, `GetProcessTimes`, `TerminateProcess` |

### Adapter selection policy

The default adapter is chosen by an explicit, deterministic policy, not by DXGI enumeration order or largest memory: confirmed physical hardware is preferred over paravirtualized or unknown adapters, then discrete adapters over unknown and integrated memory models; ties prefer an adapter with a display output, then a stable identity key.

Software, indirect-display, and explicitly non-render adapters identified by documented native signals are skipped and recorded rather than treated as primary hardware: DXGI `DXGI_ADAPTER_FLAG_SOFTWARE` plus DXCore `IsHardware == false` for software adapters; D3DKMT `ADAPTERTYPE_SOFTWARE_DEVICE` and `ADAPTERTYPE_INDIRECT_DISPLAY_DEVICE` for the respective device types; and D3DKMT render-support/compute-only bits for non-render devices. Legitimate paravirtualized render adapters (such as GPU-P) remain in the inventory and are deprioritized behind physical hardware rather than hidden. All discovered supported adapters remain in the internal inventory; the compact window shows only the selected primary adapter and does not provide a selector yet.

Remote-session detection, indirect-display detection, and software-adapter detection are separate concepts. `DXGI_ADAPTER_FLAG_REMOTE` is reserved and always zero, so it is not used. Windows does not expose a documented, reliable per-adapter "remote" property; session-level signals such as `SM_REMOTESESSION` only say the process is in an RDP session and do not identify a particular adapter as remote. Such session state is not used to exclude adapters, so a usable rendering adapter exposed in an RDP session remains available. Only the documented software, indirect-display, and non-render traits above filter the inventory.

Memory models are classified from explicit adapter characteristics (DXCore `IsIntegrated`/D3DKMT hybrid bits, with an explicit zero-dedicated-pool fallback when those are unavailable). They are never inferred from the ratio of shared to dedicated capacity. If the model cannot be established reliably, the UI labels it **Unknown** and still shows valid dedicated/shared readings; capacity and usage are never fabricated.

### Capacity and usage semantics

The header shows `used / capacity` for the pool selected by the adapter's memory model, with the source documented in hover text:

- **Discrete (`MemoryModel::Discrete`):** the primary gauge uses PDH `Dedicated Usage` with DXGI `DedicatedVideoMemory`, the usable dedicated capacity of the WDDM dedicated segments. It excludes driver/firmware-reserved memory; shared capacity is DXGI `SharedSystemMemory`, a maximum sharing limit rather than reserved memory.
- **Unified (`MemoryModel::Unified`, integrated GPUs):** the primary gauge uses PDH `Shared Usage` with DXGI `SharedSystemMemory`. Dedicated usage/capacity remain visible in the hover text when available.
- **Unknown (`MemoryModel::Unknown`):** valid dedicated readings are preserved and shown; if DXGI dedicated capacity is unavailable, the primary gauge shows capacity as unavailable (`—`) rather than silently substituting shared memory, NVML, or another source.
- **Secondary NVIDIA device metadata:** NVML `memory_info().total` is the total device memory reported by NVIDIA, including memory reserved by the driver/firmware for system use. It is shown separately in the header hover text with its source and freshness, and is never used for the gauge, percentages, or overflow math. It is refreshed only at the low-frequency rediscovery boundaries (every 30 seconds or on device changes), keyed to the exact adapter identity (LUID plus vendor/device/subsystem IDs), and discarded on any primary-adapter identity change. A failed refresh marks the retained value `stale` with a diagnostic; with no prior value it is `unavailable`.
- **Usage:** PDH `Dedicated Usage` / `Shared Usage` are adapter-wide Windows accounting counters across all processes. They come from a different source than the capacity values and can transiently exceed the displayed capacity. Used-greater-than-capacity readings are shown explicitly as `(over)`, with an unambiguous percentage such as `125% (+25% over)` or `100% of cap (over)` for tiny overages, with a full red hatched bar, and in the footer instead of being clamped. Unavailable readings are shown as `—` and remain distinct from `0`. The footer can show an over-capacity warning and active backend diagnostics at the same time.

### NVML and WDDM fallback

On Windows Display Driver Model (WDDM) drivers—including consumer GeForce cards—NVML reports per-process memory as `NVML_VALUE_NOT_AVAILABLE`. When any process value is unavailable (or NVML returns an empty list), VRAM Monitor falls back to Windows' own GPU performance counters:

1. DXGI discovery selects the primary adapter using the policy above and records its LUID; all hardware adapters stay in the inventory.
2. PDH queries `\GPU Process Memory(*)\Dedicated Usage` as raw large values.
3. Instance names (`pid_<pid>_luid_0x<high>_0x<low>_phys_<n>`) are filtered to the matching LUID, and multiple entries for the same PID are summed.

The `AdapterCapacity` capability flag reports availability strictly for the pool selected by the primary gauge.

If NVML fails to initialize for the primary NVIDIA adapter, the worker retries at rediscovery boundaries and the UI displays **GPU memory usage unavailable · showing capacity only** where applicable. NVML device-total metadata remains explicitly `unavailable` or `stale` (with a diagnostic) rather than pretending an old reading was just verified. If both NVML and PDH fail to provide a process's VRAM, its row shows `N/A`. If the PDH fallback cannot be opened, the footer shows **Per-process VRAM via Windows GPU counters** or **Per-process VRAM unavailable** with details on hover.

- Forced rediscovery triggered by unknown PDH LUIDs is gated: it runs only when the set of unknown LUIDs changes and respects `REDISCOVER_INTERVAL`.
- On every rediscovery boundary, the cached NVML `device_index` is re-validated against the current primary adapter's PCI IDs. On mismatch or unavailability, cached NVML metadata is invalidated to `Unavailable` rather than attributing another GPU's data.
- Paravirtualized render adapters are preserved when physical hardware is absent.

Values represent **dedicated** GPU memory. They closely match Task Manager's per-process "Dedicated GPU memory" column, though minor differences are expected because each tool samples counters at slightly different moments.

For the primary AMD or Intel adapter, VRAM Monitor uses Windows PDH `\GPU Process Memory(*)` with the same primary-adapter LUID filter and chooses exactly one counter from the adapter's memory model:

- **Discrete:** `Dedicated Usage`, shown as dedicated GPU memory.
- **Unified:** `Shared Usage`, shown as shared GPU memory.
- **Unknown:** `Dedicated Usage`, explicitly labeled as dedicated with an Unknown memory model; shared usage is never substituted.

Dedicated and shared counters are never mixed in the same list. If the selected counter is unavailable, returns no data, or cannot be opened, the UI reports the per-process list as unavailable (or `N/A` where a row exists) instead of substituting `0`. NVIDIA behavior is unchanged: the primary NVIDIA adapter continues to use NVML when available and falls back to PDH `Dedicated Usage`.

If a backend cannot provide a value, the UI reports it as unavailable (`N/A` per row or diagnostic footer details on hover) rather than showing fabricated or mismatched data.

## Known limitations & validation status

- **Per-process monitoring applies only to the selected primary adapter.** NVIDIA uses NVML plus PDH fallback; AMD and Intel use PDH `GPU Process Memory` only (no NVML), with `Dedicated Usage` for Discrete, `Shared Usage` for Unified, and `Dedicated Usage` with an explicit label for Unknown. Other discovered adapters remain in the internal inventory but do not get process lists in this build.
- **Windows 10/11 x64** only; requires an OpenGL 3.3-capable driver.
- **Hardware validation status:** Verified live on Windows with **NVIDIA GeForce RTX 4060 Ti** + **Intel UHD 770** for adapter discovery and adapter-wide memory. The per-process GPU memory list was also verified live on **Intel UHD 770**. **Real AMD hardware** (e.g., RX 7700 XT) has not yet been validated live and remains covered by unit tests only; **RDP / GPU-P** sessions, **driver reset / hotplug**, and **Windows environments missing `dxcore.dll`** are not yet validated.
- The `PROCESSES (N)` count in the header always reflects the total number of rows, regardless of the **Hogs only** filter.
- The compact UI shows only the selected primary adapter; there is no adapter selector yet. Other discovered hardware adapters remain in the internal model.
- The primary gauge follows the memory model: discrete adapters use PDH dedicated usage with the DXGI WDDM dedicated segment, unified/integrated adapters use PDH shared usage with the DXGI shared system memory limit, and unknown models preserve valid dedicated readings without silently substituting shared memory. NVML device total (which includes reserved memory) is shown only as secondary NVIDIA metadata with current/stale/unavailable freshness. These sources are not interchangeable. PDH usage can still exceed the displayed capacity due to different accounting/instantaneous sampling; it is shown explicitly rather than clamped.
- Reliable documented per-adapter remote/RDP detection is not available (`DXGI_ADAPTER_FLAG_REMOTE` is reserved and always zero), so adapters are not excluded based on remote-session state; software, indirect-display, and non-render signals are separate documented checks.
- Unknown adapter characteristics are labeled **Unknown** instead of guessing; integrated/discrete classification depends on DXCore/D3DKMT properties being available. DXCore is loaded dynamically and optional, so startup falls back to DXGI/D3DKMT when it is unavailable.
- If NVML initializes but a later device-total refresh fails (for example during a driver reset), the previous value is retained and clearly marked `stale` with a diagnostic until the next rediscovery refresh succeeds; failed NVML initialization is marked `unavailable` and retried at rediscovery boundaries.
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
| `src/gpu.rs` | DXGI adapter discovery, dynamic DXCore loading (`LoadLibraryExW`), PDH GPU adapter counters, and PDH process-memory counter selection |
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
