# Amulator

Fast, lightweight Android emulator in Rust.

**Current target:** macOS on Intel (`x86_64`) via Apple's `Hypervisor.framework` (HVF). Linux (KVM) and Windows (WHPX) backends will be added behind the `amulator-hv` traits in later phases.

## Build & Run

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

# Boot an x86_64 Linux bzImage kernel to serial console
./target/debug/amulator boot --kernel target/alpine/vmlinuz-virt --initrd target/alpine/initramfs-virt --cmdline "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr"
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
│   └── build-test-kernel.sh       # tiny Linux bzImage + busybox initrd builder
├── docs/architecture.md           # crate & trait architecture
└── crates/
    ├── amulator-hv/               # Hypervisor, Vm, Vcpu traits + HVF FFI backend
    ├── amulator-devices/          # Device trait, Bus, 8250 UART, 8259 PIC, 8254 PIT, LAPIC
    ├── amulator-vmm/              # GuestMemory (mmap), bzImage loader, CPUID/MSR/MMIO, run loop
    └── amulator-cli/              # `doctor`, `run-test`, and `boot`
```

## Phase Plan

- **Phase 1 (done):** Workspace setup, `amulator-hv` HVF backend, `mmap` guest memory, real-mode `"hello from guest"`, CLI `doctor`/`run-test`, unit/integration tests, and microbenchmark.
- **Phase 2 (done):** 64-bit long-mode trampoline, `CPUID`/`MSR`/`CR`/EPT-lookup exit handling, `amulator-devices` (8250 UART, 8259 PIC, 8254 PIT, LAPIC, Bus), Linux `x86_64` `bzImage` loader (`boot_params`, E820, initrd, cmdline), and `amulator boot`.
- **Phase 3:** Virtio devices (`virtio-blk`, `virtio-net`, `virtio-rng`) and Android goldfish/ramdisk boot.
- **Phase 4:** Linux (`KVM`) and Windows (`WHPX`) backends in `amulator-hv`, plus Android graphics/ADB integration.
