# Security Policy

## Threat Model

**The guest VM and snapshot files are untrusted input.**

Amulator executes untrusted guest kernels, Android apps, and user-supplied snapshot files on the host via `Hypervisor.framework`:
- **VM-exit & MMIO/PIO handlers** (`amulator-vmm`, `amulator-devices`) must validate all guest-supplied addresses, counts, and MSR/CPUID requests without panicking or reading out-of-bounds host memory.
- **Virtio queues & 3D GPU command buffers** (`amulator-virtio`, `amulator-gpu3d`) must bounds-check descriptor chains, guest physical pointers, `SUBMIT_3D` buffer sizes, resource IDs, and resource memory caps.
- **Snapshot loader** (`amulator-vmm::snapshot`) must reject truncated, corrupted, out-of-bounds, or mismatched base-image snapshots before mapping RAM or restoring vCPU/device state.
- **Port forwarding** (`--forward`) binds on `127.0.0.1` by default and should never be exposed directly to untrusted networks.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately via GitHub Security Advisories (the **Report a vulnerability** button on the repository's **Security** tab) or by contacting the maintainers directly. Include:
- Affected commit/version and macOS version
- Minimal reproduction steps or proof-of-concept guest/snapshot input
- Expected vs. observed host behavior (crash, memory corruption, arbitrary file access, etc.)

We aim to acknowledge reports within 72 hours and coordinate a fix before public disclosure.
