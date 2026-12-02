# Amulator

A fast, lightweight Android and Linux emulator written in Rust, targeting macOS on Intel (`x86_64`) via Apple's `Hypervisor.framework` (HVF).

![Amulator running Android Settings after quick-boot snapshot restore](docs/img/restore.png)

## Status

| Feature | Status | Notes |
| --- | --- | --- |
| `x86_64` HVF hypervisor + SMP (`--cpus 1..N`) | **Works** | Defaults to 4 vCPUs on `>= 4`-core hosts |
| Linux `bzImage` + Alpine ext4 root boot | **Works** | Serial TTY, `virtio-blk`, `virtio-rng` |
| Android-x86 9.0-r2 boot & ADB (`amulator run`) | **Works** | Auto-downloads & verifies ISO, creates `data.img`, forwards `5555` |
| VirGL 3D GPU via ANGLE Metal + `IOSurface` | **Works** | Zero-copy `CALayer` scanout, `0.00%` median Settings scroll jank at 4 vCPUs |
| Quick-boot snapshots (`--quick`, `snapshot save/restore`) | **Works** | `~112 ms` first frame, `~0.35 s` ADB ready (20-cycle median) with software 2D GPU |
| Networking (`libslirp` NAT/DHCP/DNS + `--forward`) | **Works** | Outbound TCP/UDP/ICMP + host port forwarding |
| Keyboard, tablet & multi-touch (`virtio-input`) | **Works** | Windowed keyboard, multi-touch (`Option+drag` pinch), aspect scaling (`--scale`), `Cmd+Left/Right` rotate |
| Audio (Intel AC97 `8086:2415` + CoreAudio) | **Works** | Stereo PCM playback (`--mic` for host mic capture; macOS mic permission prompt) |
| Clipboard & APK drag-and-drop | **Works** | `Cmd+V` host-to-guest paste and `.apk` drag-and-drop install via ADB |
| VirGL 3D GPU snapshots | **Not yet** | Snapshots require `--gpu software`; `--quick` handles this automatically |
| Apple Silicon (`arm64`), Linux KVM, Windows WHPX | **Not yet** | Trait boundary exists in `amulator-hv`; HVF `x86_64` only today |

## Quick Start

From a release archive (`amulator-<version>-macos-x86_64.tar.gz`) or a local build (`cargo build --release -p amulator-cli && ./scripts/codesign.sh target/release/amulator`):

```bash
# 1. Verify host HVF support, entitlement, and bundled libraries
amulator doctor

# 2. Boot Android-x86 9.0-r2 with VirGL 3D (downloads & verifies ISO on first run)
amulator run

# 3. Or use quick-boot mode (software GPU + auto-saved 'default' snapshot for sub-second resume)
amulator run --quick
```

Connect ADB on the host:

```bash
adb connect 127.0.0.1:5555
```

## Benchmarks

Measured on macOS Intel (`x86_64`, Intel Core i5-1038NG7 @ 2.00 GHz, 4 cores) running Android-x86 9.0-r2 (`--ram 2G`, `--transport pci`).

### GPU Scroll Performance (5-run warm-boot median, `scripts/bench-settings.sh`, 4 swipes in Settings)

| Mode | `--cpus` | Jank % (median `[min..max]`) | 50th / 90th / 99th Frame Time | Host CPU % |
| --- | --- | --- | --- | --- |
| Software (`--gpu software`, `HWACCEL=0`) | `2` | `100.00%` (`105/105`) | `73 / 93 / 121 ms` | — |
| VirGL ANGLE Metal + IOSurface (`--gpu virgl`) | `2` | `0.00% [0.00% .. 13.91%]` | `5 / 9 / 12 ms` | `109.8%` |
| VirGL ANGLE Metal + IOSurface (`--gpu virgl`) | `4` | **`0.00% [0.00% .. 2.59%]`** | `6 / 7 / 11 ms` | `108.3%` |

See [`docs/gpu-results.md`](docs/gpu-results.md) for full per-thread CPU, vCPU scaling, and `--gpu-trace` latency breakdowns.

### Quick-Boot Snapshot Restore (`--cpus 4`, `--gpu software`, cached base-image SHA-256)

- **20-cycle Android restore (`hvf_android_20_restore_cycles`):**
  - Time to first frame (`total_pre_run`): **`112.4 ms` median** (`93.9 ms` min, `132.5 ms` max)
  - Time to ADB ready: **`0.352 s` median** (`0.307 s` min, `0.635 s` max)
- **`amulator run --quick` E2E (`hvf_android_run_quick_e2e`):**
  - Warm restore: `392.9 ms` first frame, `3.442 s` ADB ready

See [`docs/snapshots.md`](docs/snapshots.md) for the snapshot format, `drop_caches` / `MADV_WILLNEED` timings, and VirGL snapshot design options.

## Architecture

```text
crates/
├── amulator-hv/       # Hypervisor, Vm, Vcpu traits + macOS Hypervisor.framework backend
├── amulator-devices/  # Device trait, Bus, 8250 UART, 8259 PIC, 8254 PIT, CMOS/RTC, LAPIC, PCI
├── amulator-audio/    # Intel AC97 PCI (8086:2415) + lock-free ring + cpal CoreAudio backend
├── amulator-display/  # DisplaySink trait, winit/softbuffer & macOS IOSurface CALayer window
├── amulator-gpu3d/    # Dedicated VirGL render thread, ANGLE Metal EGL, IOSurface scanout
├── amulator-net/      # NetBackend trait + libslirp NAT/DHCP/DNS + TCP port forwarding
├── amulator-virtio/   # Split virtqueues, MMIO/PCI transports, rng, blk, net, gpu, input
├── amulator-vmm/      # GuestMemory, bzImage loader, ACPI, CPUID/MSR, snapshot engine, VMM loop
└── amulator-cli/      # CLI (`run`, `boot`, `snapshot`, `doctor`, `run-test`) + macOS window
```

See [`docs/architecture.md`](docs/architecture.md) for threading and device details.

## Known Limits

- **Host OS & CPU:** macOS on Intel (`x86_64`) only. Requires `kern.hv_support=1` and `com.apple.security.hypervisor` entitlement.
- **Guest OS:** Primarily tested with Android-x86 9.0-r2 (`x86_64`) and Alpine Linux 3.21 (`x86_64`).
- **VirGL vs. Snapshots:** Snapshots save/restore 2D framebuffer state (`--gpu software`); VirGL 3D GPU state serialization is not yet implemented, so `amulator run --quick` automatically selects `--gpu software` while cold `amulator run` defaults to `--gpu virgl`.

## Roadmap

- VirGL 3D state reset/replay or guest-initiated surface re-creation on snapshot restore
- Camera integration and `virtio-vsock` clipboard sync
- Linux (`KVM`) and Windows (`WHPX`) backends in `amulator-hv`
- Apple Silicon (`arm64`) HVF support

## License & Third-Party Notices

Licensed under `MIT OR Apache-2.0` (see [`LICENSE`](LICENSE), [`LICENSE-MIT`](LICENSE-MIT), [`LICENSE-APACHE`](LICENSE-APACHE)). Bundled native dependencies and LGPL replacement instructions are documented in [`THIRD_PARTY.md`](THIRD_PARTY.md).
