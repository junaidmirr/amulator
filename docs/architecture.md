# Amulator Architecture (Phase 3)

## Crate Boundaries

1. **`amulator-hv` (Hypervisor Abstraction Layer)**
   - Backend-agnostic traits: `Hypervisor`, `Vm`, `Vcpu`, `Reg`, `Segment`, `SegmentReg`, `MemPerm`, `VmExit`, `HvError`.
   - `HvfVcpu` mirrors QEMU's `macvm_set_cr0` / `enter_long_mode` / `sync_mode_after_exit` so 32-bit -> 64-bit mode transitions and `VMENTRY_GUEST_IA32E` stay consistent across exits.
   - `HvfVcpu::run` decodes `HLT`, `IO`, `CPUID`, `RDMSR`, `WRMSR`, `MOV CRn`, `EPT_VIOLATION`, `IRQ_WINDOW`, and `TRIPLE_FAULT`.

2. **`amulator-devices` (Platform Devices & Bus)**
   - `Device` trait and `Bus` routing PIO and MMIO ranges.
   - `Uart8250`: COM1 (`0x3f8..=0x3ff`, IRQ 4) TX/RX FIFO + IER/IIR.
   - `Pic8259`: Dual 8259A PIC (`0x20..=0x21`, `0xa0..=0xa1`) for ISA IRQ delivery and EOI.
   - `Pit8254`: Channel 0 (`0x40`, IRQ 0), Channel 2 (`0x42`), and Port `0x61` speaker/gate2 for TSC calibration.
   - `Lapic`: Minimal Local APIC MMIO (`0xfee0_0000..0xfee0_1000`) with version, TPR, SVR, EOI, and timer.

3. **`amulator-virtio` (VirtIO Core & Devices)**
   - `VirtQueue`: Split virtqueue (descriptor table, avail ring, used ring) on `vm_memory::GuestMemory` with guest bounds checks, descriptor loop detection, and chain-length limits.
   - `VirtioDevice` trait decoupled from `VirtioTransport` (`VirtioMmio` v2 modern).
   - `VirtioRng` (`0xd000_0000`, IRQ 5): `/dev/urandom` entropy source.
   - `VirtioBlk` (`0xd000_1000`, IRQ 6): raw disk image with `pread`/`pwrite` (`FileExt::read_exact_at`/`write_all_at`) on a dedicated worker thread, supporting read, write, flush, get_id, and `--ro`.
   - `VirtioNet` (`0xd000_2000`, IRQ 7): TX/RX virtqueues with a loopback backend (real host networking planned for Phase 3b).

4. **`amulator-vmm` (VMM Core)**
   - `GuestMemory`: `vm_memory::GuestMemoryMmap` backed RAM with bounds-checked helpers.
   - `boot`: Linux `x86_64` 32-bit boot protocol (`bzImage` parser, `boot_params`, E820, GDT, initrd, cmdline with `virtio_mmio.device=...`).
   - `cpu_emul`: Filtered `CPUID`, MSR table (`MsrState`), `CR` access, and MMIO decoder (`MOV`, `MOVZX`, `STOS`, `XCHG`, `TEST`, `OR`, `AND`).
   - `vmm`: `run_vcpu_loop` with memory-region EPT lookup, virtio IRQ polling, and external IRQ injection.

5. **`amulator-cli` (CLI)**
   - `amulator doctor`, `amulator run-test`, and `amulator boot --kernel <bzImage> [--initrd <file>] [--disk <img.raw>] [--ro] [--ram 512M] [--cmdline "..."]` with raw terminal mode restored on exit and `SIGINT`.
