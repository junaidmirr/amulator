//! Raw FFI bindings and thin safe wrappers for macOS Hypervisor.framework (x86_64).

use std::ffi::c_void;

use crate::error::{HvError, Result};

pub type HvReturn = i32;
pub type HvVcpuId = u32;
pub type HvVmOptions = u64;
pub type HvVcpuOptions = u64;
pub type HvMemoryFlags = u64;

pub const HV_VM_DEFAULT: HvVmOptions = 0;
pub const HV_VCPU_DEFAULT: HvVcpuOptions = 0;

pub const HV_MEMORY_READ: HvMemoryFlags = 1 << 0;
pub const HV_MEMORY_WRITE: HvMemoryFlags = 1 << 1;
pub const HV_MEMORY_EXEC: HvMemoryFlags = 1 << 2;

// hv_x86_reg_t values from <Hypervisor/hv_arch_x86.h>
pub const HV_X86_RIP: u32 = 0;
pub const HV_X86_RFLAGS: u32 = 1;
pub const HV_X86_RAX: u32 = 2;
pub const HV_X86_RCX: u32 = 3;
pub const HV_X86_RDX: u32 = 4;
pub const HV_X86_RBX: u32 = 5;
pub const HV_X86_RSI: u32 = 6;
pub const HV_X86_RDI: u32 = 7;
pub const HV_X86_RSP: u32 = 8;
pub const HV_X86_RBP: u32 = 9;
pub const HV_X86_R8: u32 = 10;
pub const HV_X86_R9: u32 = 11;
pub const HV_X86_R10: u32 = 12;
pub const HV_X86_R11: u32 = 13;
pub const HV_X86_R12: u32 = 14;
pub const HV_X86_R13: u32 = 15;
pub const HV_X86_R14: u32 = 16;
pub const HV_X86_R15: u32 = 17;
pub const HV_X86_CS: u32 = 18;
pub const HV_X86_SS: u32 = 19;
pub const HV_X86_DS: u32 = 20;
pub const HV_X86_ES: u32 = 21;
pub const HV_X86_FS: u32 = 22;
pub const HV_X86_GS: u32 = 23;
pub const HV_X86_IDT_BASE: u32 = 24;
pub const HV_X86_IDT_LIMIT: u32 = 25;
pub const HV_X86_GDT_BASE: u32 = 26;
pub const HV_X86_GDT_LIMIT: u32 = 27;
pub const HV_X86_LDTR: u32 = 28;
pub const HV_X86_TR: u32 = 32;
pub const HV_X86_CR0: u32 = 36;
pub const HV_X86_CR2: u32 = 38;
pub const HV_X86_CR3: u32 = 39;
pub const HV_X86_CR4: u32 = 40;
pub const HV_X86_TPR: u32 = 49;
pub const HV_X86_XCR0: u32 = 50;

// hv_vmx_capability_t values from <Hypervisor/hv_vmx.h>
pub const HV_VMX_CAP_PINBASED: u32 = 0;
pub const HV_VMX_CAP_PROCBASED: u32 = 1;
pub const HV_VMX_CAP_PROCBASED2: u32 = 2;
pub const HV_VMX_CAP_ENTRY: u32 = 3;
pub const HV_VMX_CAP_EXIT: u32 = 4;

// VMCS field IDs from <Hypervisor/hv_arch_vmx.h>
pub const VMCS_GUEST_PHYSICAL_ADDRESS: u32 = 0x0000_2400;
pub const VMCS_GUEST_IA32_EFER: u32 = 0x0000_2806;
pub const VMCS_GUEST_CR0: u32 = 0x0000_6800;
pub const VMCS_GUEST_CR3: u32 = 0x0000_6802;
pub const VMCS_GUEST_CR4: u32 = 0x0000_6804;
pub const VMCS_CTRL_PIN_BASED: u32 = 0x0000_4000;
pub const VMCS_CTRL_CPU_BASED: u32 = 0x0000_4002;
pub const VMCS_CTRL_EXC_BITMAP: u32 = 0x0000_4004;
pub const VMCS_CTRL_VMEXIT_CONTROLS: u32 = 0x0000_400c;
pub const VMCS_CTRL_VMENTRY_CONTROLS: u32 = 0x0000_4012;
pub const VMCS_CTRL_VMENTRY_IRQ_INFO: u32 = 0x0000_4016;
pub const VMCS_CTRL_VMENTRY_EXC_ERROR: u32 = 0x0000_4018;
pub const VMCS_CTRL_CPU_BASED2: u32 = 0x0000_401e;
pub const VMCS_RO_EXIT_REASON: u32 = 0x0000_4402;
pub const VMCS_RO_IDT_VECTOR_INFO: u32 = 0x0000_4408;
pub const VMCS_RO_IDT_VECTOR_ERROR: u32 = 0x0000_440a;
pub const VMCS_RO_VMEXIT_INSTR_LEN: u32 = 0x0000_440c;
pub const VMCS_RO_EXIT_QUALIFIC: u32 = 0x0000_6400;
pub const VMCS_GUEST_INTERRUPTIBILITY: u32 = 0x0000_4824;
pub const VMCS_GUEST_ACTIVITY_STATE: u32 = 0x0000_4826;

pub const VMCS_GUEST_ES_LIMIT: u32 = 0x0000_4800;
pub const VMCS_GUEST_CS_LIMIT: u32 = 0x0000_4802;
pub const VMCS_GUEST_SS_LIMIT: u32 = 0x0000_4804;
pub const VMCS_GUEST_DS_LIMIT: u32 = 0x0000_4806;
pub const VMCS_GUEST_FS_LIMIT: u32 = 0x0000_4808;
pub const VMCS_GUEST_GS_LIMIT: u32 = 0x0000_480a;

pub const VMCS_GUEST_ES_AR: u32 = 0x0000_4814;
pub const VMCS_GUEST_CS_AR: u32 = 0x0000_4816;
pub const VMCS_GUEST_SS_AR: u32 = 0x0000_4818;
pub const VMCS_GUEST_DS_AR: u32 = 0x0000_481a;
pub const VMCS_GUEST_FS_AR: u32 = 0x0000_481c;
pub const VMCS_GUEST_GS_AR: u32 = 0x0000_481e;
pub const VMCS_GUEST_LDTR_AR: u32 = 0x0000_4820;
pub const VMCS_GUEST_TR_AR: u32 = 0x0000_4822;

pub const VMCS_GUEST_LDTR_LIMIT: u32 = 0x0000_480c;
pub const VMCS_GUEST_TR_LIMIT: u32 = 0x0000_480e;

pub const VMCS_GUEST_ES_BASE: u32 = 0x0000_6806;
pub const VMCS_GUEST_CS_BASE: u32 = 0x0000_6808;
pub const VMCS_GUEST_SS_BASE: u32 = 0x0000_680a;
pub const VMCS_GUEST_DS_BASE: u32 = 0x0000_680c;
pub const VMCS_GUEST_FS_BASE: u32 = 0x0000_680e;
pub const VMCS_GUEST_GS_BASE: u32 = 0x0000_6810;
pub const VMCS_GUEST_LDTR_BASE: u32 = 0x0000_6812;
pub const VMCS_GUEST_TR_BASE: u32 = 0x0000_6814;

pub const VMCS_CTRL_CR0_MASK: u32 = 0x0000_6000;
pub const VMCS_CTRL_CR4_MASK: u32 = 0x0000_6002;
pub const VMCS_CTRL_CR0_SHADOW: u32 = 0x0000_6004;
pub const VMCS_CTRL_CR4_SHADOW: u32 = 0x0000_6006;

// VMCS control bits and exit reasons
pub const CPU_BASED_VIRTUAL_INTR_WINDOW: u64 = 1 << 2;
pub const CPU_BASED_HLT: u64 = 1 << 7;
pub const CPU_BASED_SECONDARY_CTLS: u64 = 1 << 31;
pub const CPU_BASED2_UNRESTRICTED: u64 = 1 << 7;
pub const VMENTRY_GUEST_IA32E: u64 = 1 << 9;

pub const VMX_REASON_IRQ: u64 = 1;
pub const VMX_REASON_TRIPLE_FAULT: u64 = 2;
pub const VMX_REASON_IRQ_WND: u64 = 7;
pub const VMX_REASON_CPUID: u64 = 10;
pub const VMX_REASON_HLT: u64 = 12;
pub const VMX_REASON_MOV_CR: u64 = 28;
pub const VMX_REASON_IO: u64 = 30;
pub const VMX_REASON_RDMSR: u64 = 31;
pub const VMX_REASON_WRMSR: u64 = 32;
pub const VMX_REASON_EPT_VIOLATION: u64 = 48;

#[link(name = "Hypervisor", kind = "framework")]
extern "C" {
    fn hv_vm_create(flags: HvVmOptions) -> HvReturn;
    fn hv_vm_destroy() -> HvReturn;
    fn hv_vm_map(uva: *const c_void, gpa: u64, size: usize, flags: HvMemoryFlags) -> HvReturn;
    fn hv_vm_unmap(gpa: u64, size: usize) -> HvReturn;
    fn hv_vcpu_create(vcpu: *mut HvVcpuId, flags: HvVcpuOptions) -> HvReturn;
    fn hv_vcpu_destroy(vcpu: HvVcpuId) -> HvReturn;
    fn hv_vcpu_run(vcpu: HvVcpuId) -> HvReturn;
    fn hv_vcpu_interrupt(vcpus: *const HvVcpuId, vcpu_count: u32) -> HvReturn;
    fn hv_vcpu_read_register(vcpu: HvVcpuId, reg: u32, value: *mut u64) -> HvReturn;
    fn hv_vcpu_write_register(vcpu: HvVcpuId, reg: u32, value: u64) -> HvReturn;
    fn hv_vcpu_invalidate_tlb(vcpu: HvVcpuId) -> HvReturn;
    fn hv_vcpu_enable_native_msr(vcpu: HvVcpuId, msr: u32, enable: bool) -> HvReturn;
    fn hv_vmx_vcpu_read_vmcs(vcpu: HvVcpuId, field: u32, value: *mut u64) -> HvReturn;
    fn hv_vmx_vcpu_write_vmcs(vcpu: HvVcpuId, field: u32, value: u64) -> HvReturn;
    fn hv_vmx_read_capability(field: u32, value: *mut u64) -> HvReturn;
    fn hv_vcpu_read_fpstate(vcpu: HvVcpuId, buffer: *mut c_void, size: usize) -> HvReturn;
    fn hv_vcpu_write_fpstate(vcpu: HvVcpuId, buffer: *const c_void, size: usize) -> HvReturn;
    fn hv_vcpu_read_msr(vcpu: HvVcpuId, msr: u32, value: *mut u64) -> HvReturn;
    fn hv_vcpu_write_msr(vcpu: HvVcpuId, msr: u32, value: u64) -> HvReturn;
    fn hv_tsc_clock() -> u64;
    fn hv_vcpu_set_tsc_relative(vcpu: HvVcpuId, offset: i64) -> HvReturn;
}

pub fn vm_create(flags: HvVmOptions) -> Result<()> {
    // SAFETY: `hv_vm_create` takes only a bitmask of options and initializes process-wide VM state.
    let rc = unsafe { hv_vm_create(flags) };
    HvError::check_hvf(rc)
}

pub fn vm_destroy() -> Result<()> {
    // SAFETY: `hv_vm_destroy` tears down the process's active HVF VM instance.
    let rc = unsafe { hv_vm_destroy() };
    HvError::check_hvf(rc)
}

/// # Safety
/// `uva` must point to a valid, page-aligned region of at least `size` bytes that outlives the mapping.
pub unsafe fn vm_map(uva: *const u8, gpa: u64, size: usize, flags: HvMemoryFlags) -> Result<()> {
    // SAFETY: Caller guarantees `uva` is valid and page-aligned for `size` bytes.
    let rc = unsafe { hv_vm_map(uva.cast::<c_void>(), gpa, size, flags) };
    HvError::check_hvf(rc)
}

pub fn vm_unmap(gpa: u64, size: usize) -> Result<()> {
    // SAFETY: `hv_vm_unmap` unmaps the specified guest physical range from the active VM.
    let rc = unsafe { hv_vm_unmap(gpa, size) };
    HvError::check_hvf(rc)
}

pub fn vcpu_create(flags: HvVcpuOptions) -> Result<HvVcpuId> {
    let mut id: HvVcpuId = 0;
    // SAFETY: `id` is a valid, aligned stack local pointer for `hv_vcpu_create` to initialize.
    let rc = unsafe { hv_vcpu_create(&mut id, flags) };
    HvError::check_hvf(rc)?;
    Ok(id)
}

pub fn vcpu_destroy(vcpu: HvVcpuId) -> Result<()> {
    // SAFETY: `vcpu` is a valid vCPU handle owned by the calling thread.
    let rc = unsafe { hv_vcpu_destroy(vcpu) };
    HvError::check_hvf(rc)
}

pub fn vcpu_run(vcpu: HvVcpuId) -> Result<()> {
    // SAFETY: `vcpu` is a valid vCPU handle owned by the calling thread.
    let rc = unsafe { hv_vcpu_run(vcpu) };
    HvError::check_hvf(rc)
}

pub fn vcpu_interrupt(vcpu: HvVcpuId) -> Result<()> {
    // SAFETY: `vcpu` points to a valid 1-element `HvVcpuId` array on the stack.
    let rc = unsafe { hv_vcpu_interrupt(&vcpu, 1) };
    HvError::check_hvf(rc)
}

pub fn vcpu_read_register(vcpu: HvVcpuId, reg: u32) -> Result<u64> {
    let mut val: u64 = 0;
    // SAFETY: `val` is a valid stack pointer and `vcpu` is a valid vCPU handle.
    let rc = unsafe { hv_vcpu_read_register(vcpu, reg, &mut val) };
    HvError::check_hvf(rc)?;
    Ok(val)
}

pub fn vcpu_write_register(vcpu: HvVcpuId, reg: u32, val: u64) -> Result<()> {
    // SAFETY: `vcpu` is a valid vCPU handle owned by the calling thread.
    let rc = unsafe { hv_vcpu_write_register(vcpu, reg, val) };
    HvError::check_hvf(rc)
}

pub fn vcpu_invalidate_tlb(vcpu: HvVcpuId) -> Result<()> {
    // SAFETY: `vcpu` is a valid vCPU handle owned by the calling thread.
    let rc = unsafe { hv_vcpu_invalidate_tlb(vcpu) };
    HvError::check_hvf(rc)
}

pub fn vcpu_enable_native_msr(vcpu: HvVcpuId, msr: u32, enable: bool) -> Result<()> {
    // SAFETY: `vcpu` is a valid vCPU handle owned by the calling thread.
    let rc = unsafe { hv_vcpu_enable_native_msr(vcpu, msr, enable) };
    HvError::check_hvf(rc)
}

pub fn vmx_read_vmcs(vcpu: HvVcpuId, field: u32) -> Result<u64> {
    let mut val: u64 = 0;
    // SAFETY: `val` is a valid stack pointer and `vcpu` is a valid vCPU handle.
    let rc = unsafe { hv_vmx_vcpu_read_vmcs(vcpu, field, &mut val) };
    HvError::check_hvf(rc)?;
    Ok(val)
}

pub fn vmx_write_vmcs(vcpu: HvVcpuId, field: u32, val: u64) -> Result<()> {
    // SAFETY: `vcpu` is a valid vCPU handle owned by the calling thread.
    let rc = unsafe { hv_vmx_vcpu_write_vmcs(vcpu, field, val) };
    HvError::check_hvf(rc)
}

pub fn vmx_read_capability(field: u32) -> Result<u64> {
    let mut val: u64 = 0;
    // SAFETY: `val` is a valid stack pointer for `hv_vmx_read_capability`.
    let rc = unsafe { hv_vmx_read_capability(field, &mut val) };
    HvError::check_hvf(rc)?;
    Ok(val)
}

pub fn vcpu_read_fpstate(vcpu: HvVcpuId, buf: &mut [u8]) -> Result<()> {
    // SAFETY: `buf` is a valid writable byte slice of `buf.len()` bytes.
    let rc = unsafe { hv_vcpu_read_fpstate(vcpu, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
    HvError::check_hvf(rc)
}

pub fn vcpu_write_fpstate(vcpu: HvVcpuId, buf: &[u8]) -> Result<()> {
    // SAFETY: `buf` is a valid readable byte slice of `buf.len()` bytes.
    let rc = unsafe { hv_vcpu_write_fpstate(vcpu, buf.as_ptr().cast::<c_void>(), buf.len()) };
    HvError::check_hvf(rc)
}

pub fn vcpu_read_msr(vcpu: HvVcpuId, msr: u32) -> Result<u64> {
    let mut val: u64 = 0;
    // SAFETY: `val` is a valid stack pointer and `vcpu` is a valid vCPU handle.
    let rc = unsafe { hv_vcpu_read_msr(vcpu, msr, &mut val) };
    HvError::check_hvf(rc)?;
    Ok(val)
}

pub fn vcpu_write_msr(vcpu: HvVcpuId, msr: u32, val: u64) -> Result<()> {
    // SAFETY: `vcpu` is a valid vCPU handle owned by the calling thread.
    let rc = unsafe { hv_vcpu_write_msr(vcpu, msr, val) };
    HvError::check_hvf(rc)
}

pub fn tsc_clock() -> u64 {
    // SAFETY: `hv_tsc_clock` takes no arguments and reads the host TSC clock.
    unsafe { hv_tsc_clock() }
}

pub fn vcpu_set_tsc_relative(vcpu: HvVcpuId, offset: i64) -> Result<()> {
    // SAFETY: `vcpu` is a valid vCPU handle owned by the calling thread.
    let rc = unsafe { hv_vcpu_set_tsc_relative(vcpu, offset) };
    HvError::check_hvf(rc)
}
