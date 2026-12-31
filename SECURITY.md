# Security Policy

## Supported versions

Security fixes are applied to the latest release on `main`.

| Version | Supported |
| --- | --- |
| `0.1.x` | Yes |

## Reporting a vulnerability

Please **do not** open a public GitHub issue that includes vulnerability details.

Use GitHub's **Private Vulnerability Reporting** feature when it is available on this repository (**Security → Report a vulnerability**). If that button is not shown, GitHub Private Vulnerability Reporting is not enabled yet; open a minimal public issue asking for a private contact channel without posting exploit details.

When reporting, include:

- A description of the issue and its impact.
- Steps to reproduce (Windows version, GPU/driver version if relevant, and VRAM Monitor version).
- Any suggested fix or mitigation, if you have one.

## Security model notes

- VRAM Monitor runs with the caller's normal user privileges; it does not request elevation or install a service.
- Process termination uses Win32 `OpenProcess`, `GetProcessTimes` (to verify the PID has not been reused since the snapshot), and `TerminateProcess`.
- The app makes no network connections and collects no telemetry.
- Release binaries are currently **unsigned**. Verify downloaded files against the published SHA-256 checksum. The `v0.1.0` release publishes its checksum in the release notes and has no separate checksum asset or build provenance attestation. Future releases from the release workflow are configured to attach both; provenance attestation confirms the artifact was built by this repository's workflow, not the publisher's identity.
