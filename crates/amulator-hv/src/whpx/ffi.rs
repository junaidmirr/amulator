//! Raw dynamic-loading FFI bindings for Windows Hypervisor Platform (`WinHvPlatform.dll`).

use std::ffi::{c_char, c_void};
use std::sync::OnceLock;

use crate::error::{HvError, Result};

pub type HResult = i32;
pub type WhvPartitionHandle = *mut c_void;

pub const S_OK: HResult = 0;

pub const WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT: u32 = 0x0000_0000;

pub const WHV_PARTITION_PROPERTY_CODE_EXTENDED_VM_EXITS: u32 = 0x0000_0001;
pub const WHV_PARTITION_PROPERTY_CODE_LOCAL_APIC_EMULATION_MODE: u32 = 0x0000_1005;
pub const WHV_PARTITION_PROPERTY_CODE_PROCESSOR_COUNT: u32 = 0x0000_1fff;

pub const WHV_EXTENDED_VM_EXIT_X64_CPUID: u64 = 1 << 0;
pub const WHV_EXTENDED_VM_EXIT_X64_MSR: u64 = 1 << 1;

pub const WHV_X64_LOCAL_APIC_EMULATION_MODE_NONE: u32 = 0;

pub const WHV_MAP_GPA_RANGE_FLAG_READ: u32 = 1 << 0;
pub const WHV_MAP_GPA_RANGE_FLAG_WRITE: u32 = 1 << 1;
pub const WHV_MAP_GPA_RANGE_FLAG_EXECUTE: u32 = 1 << 2;

pub const WHV_RUN_VP_EXIT_REASON_NONE: u32 = 0x0000_0000;
pub const WHV_RUN_VP_EXIT_REASON_MEMORY_ACCESS: u32 = 0x0000_0001;
pub const WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS: u32 = 0x0000_0002;
pub const WHV_RUN_VP_EXIT_REASON_UNRECOVERABLE_EXCEPTION: u32 = 0x0000_0004;
pub const WHV_RUN_VP_EXIT_REASON_X64_INTERRUPT_WINDOW: u32 = 0x0000_0007;
pub const WHV_RUN_VP_EXIT_REASON_X64_HALT: u32 = 0x0000_0008;
pub const WHV_RUN_VP_EXIT_REASON_X64_MSR_ACCESS: u32 = 0x0000_1000;
pub const WHV_RUN_VP_EXIT_REASON_X64_CPUID: u32 = 0x0000_1001;
pub const WHV_RUN_VP_EXIT_REASON_CANCELED: u32 = 0x0000_2001;

// WHV_REGISTER_NAME values (WinHvPlatformDefs.h)
pub const WHV_X64_REG_RAX: u32 = 0x0000_0000;
pub const WHV_X64_REG_RCX: u32 = 0x0000_0001;
pub const WHV_X64_REG_RDX: u32 = 0x0000_0002;
pub const WHV_X64_REG_RBX: u32 = 0x0000_0003;
pub const WHV_X64_REG_RSP: u32 = 0x0000_0004;
pub const WHV_X64_REG_RBP: u32 = 0x0000_0005;
pub const WHV_X64_REG_RSI: u32 = 0x0000_0006;
pub const WHV_X64_REG_RDI: u32 = 0x0000_0007;
pub const WHV_X64_REG_R8: u32 = 0x0000_0008;
pub const WHV_X64_REG_R9: u32 = 0x0000_0009;
pub const WHV_X64_REG_R10: u32 = 0x0000_000A;
pub const WHV_X64_REG_R11: u32 = 0x0000_000B;
pub const WHV_X64_REG_R12: u32 = 0x0000_000C;
pub const WHV_X64_REG_R13: u32 = 0x0000_000D;
pub const WHV_X64_REG_R14: u32 = 0x0000_000E;
pub const WHV_X64_REG_R15: u32 = 0x0000_000F;
pub const WHV_X64_REG_RIP: u32 = 0x0000_0010;
pub const WHV_X64_REG_RFLAGS: u32 = 0x0000_0011;

pub const WHV_X64_REG_ES: u32 = 0x0000_0012;
pub const WHV_X64_REG_CS: u32 = 0x0000_0013;
pub const WHV_X64_REG_SS: u32 = 0x0000_0014;
pub const WHV_X64_REG_DS: u32 = 0x0000_0015;
pub const WHV_X64_REG_FS: u32 = 0x0000_0016;
pub const WHV_X64_REG_GS: u32 = 0x0000_0017;
pub const WHV_X64_REG_LDTR: u32 = 0x0000_0018;
pub const WHV_X64_REG_TR: u32 = 0x0000_0019;
pub const WHV_X64_REG_IDTR: u32 = 0x0000_001A;
pub const WHV_X64_REG_GDTR: u32 = 0x0000_001B;

pub const WHV_X64_REG_CR0: u32 = 0x0000_001C;
pub const WHV_X64_REG_CR2: u32 = 0x0000_001D;
pub const WHV_X64_REG_CR3: u32 = 0x0000_001E;
pub const WHV_X64_REG_CR4: u32 = 0x0000_001F;
pub const WHV_X64_REG_CR8: u32 = 0x0000_0020;
pub const WHV_X64_REG_XCR0: u32 = 0x0000_0027;

pub const WHV_X64_REG_TSC: u32 = 0x0000_2000;
pub const WHV_X64_REG_EFER: u32 = 0x0000_2001;
pub const WHV_X64_REG_KERNEL_GS_BASE: u32 = 0x0000_2002;
pub const WHV_X64_REG_PAT: u32 = 0x0000_2004;
pub const WHV_X64_REG_SYSENTER_CS: u32 = 0x0000_2005;
pub const WHV_X64_REG_SYSENTER_EIP: u32 = 0x0000_2006;
pub const WHV_X64_REG_SYSENTER_ESP: u32 = 0x0000_2007;
pub const WHV_X64_REG_STAR: u32 = 0x0000_2008;
pub const WHV_X64_REG_LSTAR: u32 = 0x0000_2009;
pub const WHV_X64_REG_CSTAR: u32 = 0x0000_200A;
pub const WHV_X64_REG_SFMASK: u32 = 0x0000_200B;
pub const WHV_X64_REG_TSC_AUX: u32 = 0x0000_207B;

pub const WHV_X64_REG_PENDING_INTERRUPTION: u32 = 0x8000_0000;
pub const WHV_X64_REG_INTERRUPT_STATE: u32 = 0x8000_0001;
pub const WHV_REG_DELIVERABILITY_NOTIFICATIONS: u32 = 0x8000_0004;
pub const WHV_REG_INTERNAL_ACTIVITY_STATE: u32 = 0x8000_0005;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WhvX64SegmentRegister {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub attributes: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WhvX64TableRegister {
    pub pad: [u16; 3],
    pub limit: u16,
    pub base: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union WhvRegisterValue {
    pub reg64: u64,
    pub segment: WhvX64SegmentRegister,
    pub table: WhvX64TableRegister,
    pub raw: [u64; 2],
}

impl Default for WhvRegisterValue {
    fn default() -> Self {
        Self { raw: [0; 2] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WhvVpExitContext {
    pub execution_state: u16,
    pub insn_len_cr8: u8,
    pub reserved: u8,
    pub reserved2: u32,
    pub cs: WhvX64SegmentRegister,
    pub rip: u64,
    pub rflags: u64,
}

impl WhvVpExitContext {
    pub fn instruction_length(&self) -> u64 {
        u64::from(self.insn_len_cr8 & 0x0f)
    }

    pub fn interrupt_shadow(&self) -> bool {
        (self.execution_state & (1 << 12)) != 0
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WhvMemoryAccessContext {
    pub instruction_byte_count: u8,
    pub reserved: [u8; 3],
    pub instruction_bytes: [u8; 16],
    pub access_info: u32,
    pub gpa: u64,
    pub gva: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WhvIoPortAccessContext {
    pub instruction_byte_count: u8,
    pub reserved: [u8; 3],
    pub instruction_bytes: [u8; 16],
    pub access_info: u32,
    pub port_number: u16,
    pub reserved2: [u16; 3],
    pub rax: u64,
    pub rcx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub ds: WhvX64SegmentRegister,
    pub es: WhvX64SegmentRegister,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WhvMsrAccessContext {
    pub access_info: u32,
    pub msr_number: u32,
    pub rax: u64,
    pub rdx: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WhvCpuidAccessContext {
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rbx: u64,
    pub default_result_rax: u64,
    pub default_result_rcx: u64,
    pub default_result_rdx: u64,
    pub default_result_rbx: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union WhvRunVpExitPayload {
    pub memory_access: WhvMemoryAccessContext,
    pub io_port: WhvIoPortAccessContext,
    pub msr_access: WhvMsrAccessContext,
    pub cpuid: WhvCpuidAccessContext,
    pub padding: [u8; 208],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WhvRunVpExitContext {
    pub exit_reason: u32,
    pub reserved: u32,
    pub vp_context: WhvVpExitContext,
    pub payload: WhvRunVpExitPayload,
}

impl Default for WhvRunVpExitContext {
    fn default() -> Self {
        // SAFETY: all-zero `WhvRunVpExitContext` is valid.
        unsafe { std::mem::zeroed() }
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
}

type FnWHvGetCapability = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> HResult;
type FnWHvCreatePartition = unsafe extern "system" fn(*mut WhvPartitionHandle) -> HResult;
type FnWHvSetupPartition = unsafe extern "system" fn(WhvPartitionHandle) -> HResult;
type FnWHvDeletePartition = unsafe extern "system" fn(WhvPartitionHandle) -> HResult;
type FnWHvSetPartitionProperty =
    unsafe extern "system" fn(WhvPartitionHandle, u32, *const c_void, u32) -> HResult;
type FnWHvMapGpaRange =
    unsafe extern "system" fn(WhvPartitionHandle, *const c_void, u64, u64, u32) -> HResult;
type FnWHvUnmapGpaRange = unsafe extern "system" fn(WhvPartitionHandle, u64, u64) -> HResult;
type FnWHvCreateVirtualProcessor =
    unsafe extern "system" fn(WhvPartitionHandle, u32, u32) -> HResult;
type FnWHvDeleteVirtualProcessor = unsafe extern "system" fn(WhvPartitionHandle, u32) -> HResult;
type FnWHvRunVirtualProcessor =
    unsafe extern "system" fn(WhvPartitionHandle, u32, *mut WhvRunVpExitContext, u32) -> HResult;
type FnWHvCancelRunVirtualProcessor =
    unsafe extern "system" fn(WhvPartitionHandle, u32, u32) -> HResult;
type FnWHvGetVirtualProcessorRegisters = unsafe extern "system" fn(
    WhvPartitionHandle,
    u32,
    *const u32,
    u32,
    *mut WhvRegisterValue,
) -> HResult;
type FnWHvSetVirtualProcessorRegisters = unsafe extern "system" fn(
    WhvPartitionHandle,
    u32,
    *const u32,
    u32,
    *const WhvRegisterValue,
) -> HResult;
type FnWHvGetVirtualProcessorXsaveState =
    unsafe extern "system" fn(WhvPartitionHandle, u32, *mut c_void, u32, *mut u32) -> HResult;
type FnWHvSetVirtualProcessorXsaveState =
    unsafe extern "system" fn(WhvPartitionHandle, u32, *const c_void, u32) -> HResult;

pub struct WhpxApi {
    pub get_capability: FnWHvGetCapability,
    pub create_partition: FnWHvCreatePartition,
    pub setup_partition: FnWHvSetupPartition,
    pub delete_partition: FnWHvDeletePartition,
    pub set_partition_property: FnWHvSetPartitionProperty,
    pub map_gpa_range: FnWHvMapGpaRange,
    pub unmap_gpa_range: FnWHvUnmapGpaRange,
    pub create_virtual_processor: FnWHvCreateVirtualProcessor,
    pub delete_virtual_processor: FnWHvDeleteVirtualProcessor,
    pub run_virtual_processor: FnWHvRunVirtualProcessor,
    pub cancel_run_virtual_processor: FnWHvCancelRunVirtualProcessor,
    pub get_virtual_processor_registers: FnWHvGetVirtualProcessorRegisters,
    pub set_virtual_processor_registers: FnWHvSetVirtualProcessorRegisters,
    pub get_virtual_processor_xsave_state: Option<FnWHvGetVirtualProcessorXsaveState>,
    pub set_virtual_processor_xsave_state: Option<FnWHvSetVirtualProcessorXsaveState>,
}

unsafe fn load_sym<T: Copy>(module: *mut c_void, name: &std::ffi::CStr) -> Option<T> {
    let ptr = unsafe { GetProcAddress(module, name.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
}

/// Returns the dynamically loaded `WinHvPlatform.dll` dispatch table, if present.
pub fn api() -> Option<&'static WhpxApi> {
    static API: OnceLock<Option<WhpxApi>> = OnceLock::new();
    API.get_or_init(|| {
        let wide: Vec<u16> = "WinHvPlatform.dll\0".encode_utf16().collect();
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() {
            return None;
        }
        // SAFETY: `module` is a valid `WinHvPlatform.dll` handle kept loaded for process lifetime.
        unsafe {
            Some(WhpxApi {
                get_capability: load_sym(module, c"WHvGetCapability")?,
                create_partition: load_sym(module, c"WHvCreatePartition")?,
                setup_partition: load_sym(module, c"WHvSetupPartition")?,
                delete_partition: load_sym(module, c"WHvDeletePartition")?,
                set_partition_property: load_sym(module, c"WHvSetPartitionProperty")?,
                map_gpa_range: load_sym(module, c"WHvMapGpaRange")?,
                unmap_gpa_range: load_sym(module, c"WHvUnmapGpaRange")?,
                create_virtual_processor: load_sym(module, c"WHvCreateVirtualProcessor")?,
                delete_virtual_processor: load_sym(module, c"WHvDeleteVirtualProcessor")?,
                run_virtual_processor: load_sym(module, c"WHvRunVirtualProcessor")?,
                cancel_run_virtual_processor: load_sym(module, c"WHvCancelRunVirtualProcessor")?,
                get_virtual_processor_registers: load_sym(
                    module,
                    c"WHvGetVirtualProcessorRegisters",
                )?,
                set_virtual_processor_registers: load_sym(
                    module,
                    c"WHvSetVirtualProcessorRegisters",
                )?,
                get_virtual_processor_xsave_state: load_sym(
                    module,
                    c"WHvGetVirtualProcessorXsaveState",
                ),
                set_virtual_processor_xsave_state: load_sym(
                    module,
                    c"WHvSetVirtualProcessorXsaveState",
                ),
            })
        }
    })
    .as_ref()
}

pub fn check_hr(hr: HResult) -> Result<()> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(HvError::Unknown(hr))
    }
}

const _: () = {
    assert!(std::mem::size_of::<WhvX64SegmentRegister>() == 16);
    assert!(std::mem::size_of::<WhvX64TableRegister>() == 16);
    assert!(std::mem::size_of::<WhvRegisterValue>() == 16);
    assert!(std::mem::size_of::<WhvVpExitContext>() == 40);
    assert!(std::mem::size_of::<WhvRunVpExitContext>() == 256);
    assert!(std::mem::offset_of!(WhvRunVpExitContext, vp_context) == 8);
    assert!(std::mem::offset_of!(WhvRunVpExitContext, payload) == 48);
    assert!(std::mem::offset_of!(WhvIoPortAccessContext, access_info) == 20);
    assert!(std::mem::offset_of!(WhvIoPortAccessContext, port_number) == 24);
    assert!(std::mem::offset_of!(WhvIoPortAccessContext, rax) == 32);
    assert!(std::mem::offset_of!(WhvMemoryAccessContext, access_info) == 20);
    assert!(std::mem::offset_of!(WhvMemoryAccessContext, gpa) == 24);
    assert!(std::mem::offset_of!(WhvMemoryAccessContext, gva) == 32);
    assert!(std::mem::offset_of!(WhvMsrAccessContext, msr_number) == 4);
    assert!(std::mem::offset_of!(WhvMsrAccessContext, rax) == 8);
    assert!(std::mem::offset_of!(WhvMsrAccessContext, rdx) == 16);
};
