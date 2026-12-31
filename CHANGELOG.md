# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- GitHub Actions CI workflow (`.github/workflows/ci.yml`) running format, Clippy, unit tests, release build, and static CRT verification on Windows runners.
- GitHub Actions release workflow (`.github/workflows/release.yml`) for `v*` tags, configured to produce `vram-monitor.exe`, `vram-monitor.exe.sha256`, the license files, and build provenance attestation.
- Manual, non-publishing dry-run mode for the release workflow with artifact handoff and checksum verification, plus an opt-in attestation-only test.
- Dual licensing under `MIT OR Apache-2.0` (`LICENSE-MIT`, `LICENSE-APACHE`).
- Dependabot configuration for Cargo dependencies and GitHub Actions.
- Issue templates, pull request template, `CONTRIBUTING.md`, `SECURITY.md`, and `CHANGELOG.md`.

### Changed

- Rewrote `README.md` to clarify positioning, privacy/network behavior, NVML/WDDM fallback details, limitations, and troubleshooting.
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
