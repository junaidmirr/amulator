# Amulator Architecture (Phase 2)

## Crate Boundaries

1. **`amulator-hv` (Hypervisor Abstraction Layer)**
   - Backend-agnostic traits: `Hypervisor`, `Vm`, `Vcpu`, `Reg`, `Segment`, `SegmentReg`, `MemPerm`, `VmExit`, `HvError`.
   - Exposes `configure_real_mode`, `configure_protected_mode`, `read_efer`/`write_efer`, `inject_irq`, `set_irq_window_exit`, and `is_interrupt_window_open`.
   - `HvfVcpu::run` decodes `HLT`, `IO`, `CPUID`, `RDMSR`, `WRMSR`, `MOV CRn`, `EPT_VIOLATION`, `IRQ_WINDOW`, and `TRIPLE_FAULT`, and loops internally only on host preemption (`VMX_REASON_IRQ`).

2. **`amulator-devices` (Platform Devices & Bus)**
   - `Device` trait and `Bus` routing PIO and MMIO ranges.
   - `Uart8250`: COM1 (`0x3f8..=0x3ff`, IRQ 4) TX/RX FIFO + IER/IIR.
   - `Pic8259`: Dual 8259A PIC (`0x20..=0x21`, `0xa0..=0xa1`) for ISA IRQ delivery and EOI.
   - `Pit8254`: Channel 0 timer (`0x40..=0x43`, IRQ 0) for kernel calibration/ticks.
   - `Lapic`: Minimal Local APIC MMIO (`0xfee0_0000..0xfee0_1000`) with version, TPR, SVR, EOI, and timer.

3. **`amulator-vmm` (VMM Core)**
   - `GuestMemory`: page-aligned `mmap` RAM with bounds-checked `read_bytes`/`write_bytes`.
   - `boot`: Linux `x86_64` `bzImage` parser, `boot_params` + E820 builder, 64-bit GDT, 4-level 2 MiB identity page tables (up to 1 GiB), and a 32-bit -> 64-bit trampoline.
   - `cpu_emul`: Filtered `CPUID`, MSR table (`MsrState`), `CR` access, and `MOV` MMIO decoder.
   - `vmm`: `run_vcpu_loop` with memory-region EPT lookup (RAM retry vs MMIO dispatch vs `UnmappedGpa` error) and external IRQ injection.

4. **`amulator-cli` (CLI)**
   - `amulator doctor`, `amulator run-test`, and `amulator boot --kernel <bzImage> [--initrd <file>] [--cmdline "..."]`.

## HVF Long-Mode Notes

On macOS 26.6.2 `Hypervisor.framework` (`hv.kext`), writing `EFER.LMA` (`1 << 10`) directly to `VMCS_GUEST_IA32_EFER` causes `hv_vcpu_run` to return `HV_ERROR` (`0xfae94001`), and `hv.kext` clears `VMENTRY_GUEST_IA32E` on subsequent entries when `EFER.LMA == 0`. `amulator-vmm` enters 32-bit protected mode and executes a small trampoline that pre-faults page tables/GDT/entry pages, sets `CR4.PAE`, `EFER.LME`, `CR0.PG`, and far-jumps into 64-bit long mode. Note that on this `hv.kext` build, relative jumps above `64 KiB` after a VM exit in 64-bit mode can hit `RIP` truncation if `hv.kext` clears `VMENTRY_GUEST_IA32E`.
