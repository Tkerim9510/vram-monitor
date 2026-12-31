## Summary

Describe what changed and why. Keep changes focused and minimal.

## Checklist

- [ ] Preserves core principles (100% Rust, single portable `.exe`, no `nvidia-smi.exe`, no telemetry, no unnecessary dependencies).
- [ ] `cargo fmt --check` passes.
- [ ] `cargo clippy --locked -- -D warnings` passes.
- [ ] `cargo test --locked` passes.
- [ ] `cargo build --release --locked` succeeds.
- [ ] Updated `README.md` or `CHANGELOG.md` if user-facing behavior changed.

## Testing notes

Note what was tested locally (including Windows/GPU details if relevant) and anything that could not be verified.
