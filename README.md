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

# Run the Phase 1 guest program ("hello from guest")
./target/debug/amulator run-test
```

### Tests & Benchmark

```bash
# Run unit & integration tests (integration test skips if HVF or entitlement is missing)
cargo test --workspace

# Run the VM create / VM-exit round-trip benchmark
cargo build -p amulator-vmm --example bench --release
./scripts/codesign.sh target/release/examples/bench
./target/release/examples/bench
```

## Folder Layout

```text
amulator/
├── .github/workflows/ci.yml   # macOS fmt, clippy, build, test
├── entitlements.plist         # com.apple.security.hypervisor
├── scripts/codesign.sh        # ad-hoc codesign helper
├── docs/architecture.md       # crate & trait architecture
└── crates/
    ├── amulator-hv/           # Hypervisor, Vm, Vcpu traits + HVF FFI backend
    ├── amulator-vmm/          # GuestMemory (mmap), guest programs, vCPU run loop
    └── amulator-cli/          # `amulator doctor` and `amulator run-test`
```

## Phase Plan

- **Phase 1 (current):** Workspace setup, `amulator-hv` HVF backend, `mmap` guest memory, tiny x86 guest printing `"hello from guest"` over fake COM1 (`0x3f8`) + `HLT`, CLI `doctor`/`run-test`, unit/integration tests, and basic microbenchmark.
- **Phase 2:** 64-bit Linux kernel boot (bzImage / ELF loader, E820 memory map, GDT/page tables, 8250 serial + minimal PIC/APIC/PIT or virtio-console).
- **Phase 3:** Virtio devices (`virtio-blk`, `virtio-net`, `virtio-rng`) and Android goldfish/ramdisk boot.
- **Phase 4:** Linux (`KVM`) and Windows (`WHPX`) backends in `amulator-hv`, plus Android graphics/ADB integration.
