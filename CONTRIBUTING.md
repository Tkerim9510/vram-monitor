# Contributing

Thanks for your interest in contributing to **VRAM Monitor**.

## Design principles

Every change should respect the project's core goals:

- **100% native Rust** application code using Windows APIs directly where appropriate.
- **Single portable executable** with static MSVC CRT linkage.
- **Minimal CPU, RAM, and binary-size overhead.**
- **No** Electron, WebView, Python, .NET, external runtime, or `nvidia-smi.exe` subprocess.
- **No** telemetry, analytics, background services, or unnecessary network activity.
- **No unnecessary dependencies.** Prefer `std`, existing crates, and the `windows` crate features already present. If a change needs a new crate, open an issue first to discuss its size and maintenance cost.

## Prerequisites

- Windows 10/11 x64.
- Rust stable with the MSVC toolchain (MSRV `1.95`, edition `2024`).
- Visual Studio Build Tools with the "Desktop development with C++" workload (provides the MSVC linker, Windows SDK, and `rc.exe`).
- For hardware-dependent testing: an NVIDIA GPU with a recent driver.

## Local checks

Run these before opening a pull request:

```powershell
cargo fmt --check
cargo clippy --locked -- -D warnings
cargo test --locked
cargo build --release --locked
```

Unit tests do not require an NVIDIA GPU. The termination test launches and kills a disposable `ping.exe` process. The Windows Run-key test writes and removes an isolated value name (`VramMonitor__unit_test_<pid>`).

To run the ignored hardware counter probe on a machine with an NVIDIA GPU:

```powershell
cargo test probe_hardware_counters -- --ignored --nocapture
```

## Making a change

1. Fork the repository and create a branch from `main`.
2. Keep diffs small and focused on one change. Avoid unrelated refactors.
3. Add or update unit tests for logic changes.
4. Update `README.md` or `CHANGELOG.md` when behavior changes.
5. Open a pull request and complete the PR checklist.

## Release process

Releases are built and published by `.github/workflows/release.yml` from `vX.Y.Z` tags whose version exactly matches `[package].version` in `Cargo.toml` and whose commit is reachable from `main`. The workflow validates the tag as strict SemVer, checks the version against `Cargo.toml`, requires a non-empty `CHANGELOG.md` release section, and runs formatting, Clippy, unit tests, a locked release build, static CRT verification, and Windows version-resource verification. It publishes `vram-monitor.exe`, a separate `vram-monitor.exe.sha256` checksum file, `LICENSE-MIT`, and `LICENSE-APACHE`. Build provenance attestation for `vram-monitor.exe` is stored in GitHub's attestation store rather than as a release asset; verify a downloaded executable with:

```powershell
gh attestation verify .\vram-monitor.exe --repo Tkerim9510/vram-monitor
```

The `v0.1.0` release predates this workflow and publishes its checksum in its release notes rather than as separate assets.

Before tagging a release:

1. Update `version` in `Cargo.toml` and refresh `Cargo.lock` so `cargo build --release --locked` succeeds.
2. Move the relevant `CHANGELOG.md` entries into a dated `## [X.Y.Z] - YYYY-MM-DD` section; the section must not be empty.
3. Update version and release references in `README.md` and other documentation without hardcoding a binary hash that can only be known after the release build.
4. Run the local checks listed above.
5. Run the **Release** workflow manually from `main` with `tag` set to the exact version tag (for example `v0.1.1`) and optionally enable `test_attestation`. A manual run builds and verifies temporary workflow artifacts; the release job is hard-gated to tag pushes.
6. Push the tag; the workflow publishes the GitHub Release.

Checking `test_attestation` creates a real build provenance attestation for the dry-run binary using OIDC, still without publishing a release or tag.

## Licensing of contributions

By submitting a contribution to this project, you agree that your contribution is made available under the project's **MIT OR Apache-2.0** licensing terms, at the recipient's option, without additional terms or conditions.
