# Amulator Architecture (Phase 1)

## Crate Boundaries

1. **`amulator-hv` (Hypervisor Abstraction Layer)**
   - Exposes backend-agnostic traits: `Hypervisor`, `Vm`, and `Vcpu`, along with `Reg`, `Segment`, `SegmentReg`, `MemPerm`, `VmExit`, and `HvError`.
   - No `Hypervisor.framework` types or VMCS constants leak outside `amulator-hv::hvf`.
   - All `unsafe` FFI calls to `Hypervisor.framework` are isolated in `src/hvf/ffi.rs` behind small safe wrappers with `SAFETY` comments.
   - Future backends (`kvm`, `whpx`) will live alongside `src/hvf/` and implement the same traits.

2. **`amulator-vmm` (Virtual Machine Monitor Core)**
   - `GuestMemory` allocates page-aligned RAM via anonymous `libc::mmap`, tracks guest physical addresses using `vm_memory::GuestAddress`, and provides bounds-checked `read_bytes` / `write_bytes` helpers.
   - `run_vcpu_loop` drives `Vcpu::run()`, dispatches `VmExit::IoOut` on `0x3f8` (COM1) to a `Write` sink, advances `RIP`, and stops on `VmExit::Hlt` or unknown exits.

3. **`amulator-cli` (CLI)**
   - `amulator doctor`: checks macOS version, CPU model, `kern.hv_support`, and `com.apple.security.hypervisor` entitlement.
   - `amulator run-test`: boots the tiny hand-assembled x86 guest and prints its serial output.

## HVF Notes

- `hv_vm_map` is called after `hv_vcpu_create` with page-aligned host and guest addresses.
- On Intel HVF, first-touch EPT faults (`VMX_REASON_EPT_VIOLATION`) and host preemption interrupts (`VMX_REASON_IRQ`) can surface from `hv_vcpu_run`; `HvfVcpu::run` re-enters on `IRQ` and retries transient first-touch EPT faults (bounded to avoid infinite loops on unmapped MMIO).
- VMCS control fields are masked against `hv_vmx_read_capability` (`cap2ctrl`) to preserve host-required bits.
