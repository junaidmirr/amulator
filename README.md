# Amulator

Fast, lightweight Android emulator in Rust.

**Current target:** macOS on Intel (`x86_64`) via Apple's `Hypervisor.framework` (HVF). Linux (KVM) and Windows (WHPX) backends will be added behind the `amulator-hv` traits in later phases.

## Build & Run

```bash
# Build release binary and sign with com.apple.security.hypervisor
cargo build --release -p amulator-cli
./scripts/codesign.sh target/release/amulator

# Check host virtualization support, entitlement, ANGLE/virgl libs, images, and snapshots
./target/release/amulator doctor

# One-command Android runner (downloads Android-x86 9.0-r2 ISO, creates data.img, boots with VirGL)
./target/release/amulator run

# Quick boot mode (~1.1 s resume using software GPU + 'default' snapshot)
./target/release/amulator run --quick

# Force cold boot or reset snapshot + data disk
./target/release/amulator run --cold
./target/release/amulator run --reset --quick
```

### Manual / Alpine Test Commands

```bash
# Build all crates
cargo build --workspace

# Sign the CLI binary with com.apple.security.hypervisor
./scripts/codesign.sh target/debug/amulator

# Check host virtualization support and entitlement
./target/debug/amulator doctor

# Run the real-mode and 64-bit long-mode hello guests
./target/debug/amulator run-test --mode both

# Download Alpine Linux test kernel + initramfs (x86_64)
./scripts/fetch-test-kernel.sh

# Build an ext4 Alpine root disk image + ext4-enabled initramfs (requires brew install e2fsprogs squashfs)
./scripts/make-test-disk.sh

# Boot Alpine Linux with a real ext4 root disk, networking, port-forward, and 2 vCPUs
./target/debug/amulator boot \
  --kernel target/alpine/vmlinuz-virt \
  --initrd target/alpine/initramfs-ext4 \
  --disk target/alpine/disk.img \
  --ram 512M \
  --cpus 2 \
  --transport pci \
  --forward tcp:5555-:5555 \
  --cmdline "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr root=/dev/vda rootfstype=ext4 rw modules=ext4"
```

### Tests & Benchmark

```bash
# Run unit & integration tests (HVF tests skip if HVF or entitlement is missing)
cargo test --workspace

# Build a tiny Linux test kernel + busybox initrd (requires Docker)
./scripts/build-test-kernel.sh

# Run the VM create, VM-exit, and boot-to-first-serial benchmark
cargo build -p amulator-vmm --example bench --release
./scripts/codesign.sh target/release/examples/bench
./target/release/examples/bench
```

## Folder Layout

```text
amulator/
├── .github/workflows/ci.yml       # macOS fmt, clippy, build, test
├── entitlements.plist             # com.apple.security.hypervisor
├── scripts/
│   ├── codesign.sh                # ad-hoc codesign helper
│   ├── fetch-test-kernel.sh       # Alpine Linux kernel + initramfs fetcher
│   ├── make-test-disk.sh          # Alpine ext4 root disk builder (no Docker/root)
│   └── build-test-kernel.sh       # tiny Linux bzImage + busybox initrd builder
├── docs/architecture.md           # crate & trait architecture
└── crates/
    ├── amulator-hv/               # Hypervisor, Vm, Vcpu traits + HVF FFI backend
    ├── amulator-devices/          # Device trait, Bus, 8250 UART, 8259 PIC, 8254 PIT, LAPIC
    ├── amulator-virtio/           # Split virtqueue, VirtioMmio v2, rng, blk, net
    ├── amulator-vmm/              # GuestMemory, bzImage loader, CPUID/MSR/MMIO, run loop
    └── amulator-cli/              # `doctor`, `run-test`, and `boot`
```

## Phase Plan

- **Phase 1 (done):** Workspace setup, `amulator-hv` HVF backend, `mmap` guest memory, real-mode `"hello from guest"`, CLI `doctor`/`run-test`, unit/integration tests, and microbenchmark.
- **Phase 2 (done):** 64-bit long-mode trampoline, `CPUID`/`MSR`/`CR`/EPT-lookup exit handling, `amulator-devices` (8250 UART, 8259 PIC, 8254 PIT, LAPIC, Bus), Linux `x86_64` `bzImage` loader (`boot_params`, E820, initrd, cmdline), and `amulator boot`.
- **Phase 3 (done):** `amulator-virtio` (split virtqueue, `virtio-mmio` v2, `virtio-rng`, `virtio-blk` with worker-thread `pread`/`pwrite`, `virtio-net` loopback), PIT ch2 / port `0x61` TSC calibration, raw TTY mode, `scripts/make-test-disk.sh`, and Alpine ext4 root disk boot (`root=/dev/vda`).
- **Phase 3b (done):** `amulator-net` (`NetBackend` + `libslirp` NAT/DHCP/DNS + `--forward`), `kqueue` event loop + `hv_vcpu_interrupt` wakeup, `PciHostBridge` + `VirtioPci` (`--transport pci|mmio`), ACPI tables (`RSDP`/`XSDT`/`FADT`/`MADT`), per-vCPU `LapicCluster`, and SMP (`--cpus N`).
- **Phase 4:** Android goldfish/ramdisk boot, ADB over `--forward tcp:5555-:5555`, graphics/display (`virtio-gpu`), and Linux (`KVM`) / Windows (`WHPX`) backends in `amulator-hv`.
