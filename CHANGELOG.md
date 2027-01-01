# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - 2027-01-01

### Added

- Per-process GPU memory for the primary AMD and Intel adapter via Windows PDH `\GPU Process Memory(*)`, filtered by the primary adapter LUID. `Discrete` adapters use `Dedicated Usage`, `Unified` adapters use `Shared Usage`, and `Unknown` adapters use `Dedicated Usage` with an explicit Unknown-model label.
- Tests for PDH process-counter selection by memory model, LUID filtering, skipping zero/invalid values, and reporting unavailable/no-data instead of zero.

### Changed

- The window can no longer be maximized: the maximize button is disabled, and neither title-bar double-click nor Win+Up maximizes the window.
- Package version bumped to `0.2.0` and package description updated to cover NVIDIA, AMD, and Intel.
- Documented live verification of the per-process GPU memory list on Intel UHD 770; real AMD hardware has not yet been validated live.
- Per-process memory now distinguishes dedicated and shared labels in the UI and footer, and reports unavailable/no-data states explicitly for AMD and Intel adapters. NVIDIA NVML plus PDH fallback behavior is unchanged.
- Updated `README.md` to document AMD/Intel per-process memory, counter selection by memory model, primary-adapter limits, and the current hardware validation status.

## [0.1.1] - 2026-12-31

### Added

- GitHub Actions CI workflow (`.github/workflows/ci.yml`) running format, Clippy, unit tests, release build, and static CRT verification on Windows runners.
- GitHub Actions release workflow (`.github/workflows/release.yml`) for `v*` tags, configured to produce `vram-monitor.exe`, a separate `vram-monitor.exe.sha256` checksum file, the license files, and build provenance attestation for the executable in GitHub's attestation store.
- Manual, non-publishing dry-run mode for the release workflow with artifact handoff and checksum verification, plus an opt-in attestation-only test.
- Windows `VERSIONINFO` resource generated from Cargo package metadata (file and product version, product name, company, and copyright), plus the application version in the window title.
- Release guards that enforce strict semantic-version tags, require the tag version to match `Cargo.toml`, reject missing or empty changelog release notes, run formatting and Clippy checks, validate executable version metadata, and record the Rust compiler version in release notes.
- Dual licensing under `MIT OR Apache-2.0` (`LICENSE-MIT`, `LICENSE-APACHE`).
- Dependabot configuration for Cargo dependencies and GitHub Actions.
- Issue templates, pull request template, `CONTRIBUTING.md`, `SECURITY.md`, and `CHANGELOG.md`.
- Release checklist and provenance-verification instructions in the contributor and security documentation.

### Changed

- Rewrote `README.md` to clarify positioning, privacy/network behavior, NVML/WDDM fallback details, limitations, troubleshooting, separate checksum assets, and attestation storage and scope.
- Removed build-specific binary size and SHA-256 values from `README.md`; release checksums are now documented as separate release assets.
- Hardened GitHub Actions workflows with full-commit SHA action pins, explicit Rust toolchain selection, least-privilege release jobs, release tag validation, and environment-variable handling for tag names.

## [0.1.0] - 2026-12-30

### Added

- Initial native Windows NVIDIA VRAM monitor built in Rust (`eframe`/`egui` + `nvml-wrapper` + `sysinfo` + `windows`).
- Fixed 380 × 420 dark UI showing GPU name, total/used VRAM, usage bar, and per-process VRAM sorted descending.
- Windows PDH `\GPU Process Memory(*)\Dedicated Usage` fallback for WDDM drivers, matched to the NVIDIA DXGI adapter LUID.
- Guarded process termination with PID + creation-time verification (`GetProcessTimes`), confirmation dialogs, Shift+Click bypass for ordinary processes, and always-confirmed critical Windows processes.
- **Hogs only** filter and **Kill Background Hogs** batch action (`chrome.exe`, `msedge.exe`, `discord.exe`, `steamwebhelper.exe`, `spotify.exe`).
- **Always on top** and **Start with Windows** (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`) toggles.
- Procedural monochrome bar-gauge icon generated in Rust (`src/icon.rs`) and embedded into executable resources via `build.rs` and `rc.exe`.
- Static MSVC CRT linkage (`.cargo/config.toml`) for a single portable executable (`vram-monitor.exe`, 5,332,480 bytes, SHA-256 `99A29D675CB7DEAC4752C105193C0E4176107EBBEEDC42B349583D089B6DF398`).
