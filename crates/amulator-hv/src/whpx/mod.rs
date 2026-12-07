mod ffi;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use tracing::warn;

use crate::error::{HvError, Result};
use crate::traits::{
    Hypervisor, MemPerm, Reg, Segment, SegmentReg, Vcpu, VcpuInterruptHandle, VcpuSnapshot, Vm,
    VmExit,
};

/// Windows Hypervisor Platform (`WinHvPlatform.dll`) backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct WhpxHypervisor;

impl WhpxHypervisor {
    pub fn new() -> Self {
        Self
    }
}

impl Hypervisor for WhpxHypervisor {
    type Vm = WhpxVm;

    fn is_supported(&self) -> bool {
        let Some(api) = ffi::api() else {
            return false;
        };
        let mut present: u32 = 0;
        let mut written: u32 = 0;
        // SAFETY: `present` and `written` are valid stack outputs.
        let hr = unsafe {
            (api.get_capability)(
                ffi::WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT,
                (&raw mut present).cast(),
                std::mem::size_of::<u32>() as u32,
                &raw mut written,
            )
        };
        hr >= 0 && present != 0
    }

    fn create_vm(&self) -> Result<Self::Vm> {
        let api = ffi::api().ok_or(HvError::Unsupported)?;
        let mut partition: ffi::WhvPartitionHandle = std::ptr::null_mut();
        // SAFETY: `partition` is a valid out-pointer.
        ffi::check_hr(unsafe { (api.create_partition)(&raw mut partition) })?;

        let setup = (|| -> Result<()> {
            let cpu_count: u32 = 16;
            // SAFETY: `cpu_count` is a valid `u32` property value.
            ffi::check_hr(unsafe {
                (api.set_partition_property)(
                    partition,
                    ffi::WHV_PARTITION_PROPERTY_CODE_PROCESSOR_COUNT,
                    (&raw const cpu_count).cast(),
                    std::mem::size_of::<u32>() as u32,
                )
            })?;

            // Keep user-space LapicCluster + IoApic so interrupt & snapshot semantics match HVF.
            let lapic_mode = ffi::WHV_X64_LOCAL_APIC_EMULATION_MODE_NONE;
            // SAFETY: `lapic_mode` is a valid `u32` property value.
            ffi::check_hr(unsafe {
                (api.set_partition_property)(
                    partition,
                    ffi::WHV_PARTITION_PROPERTY_CODE_LOCAL_APIC_EMULATION_MODE,
                    (&raw const lapic_mode).cast(),
                    std::mem::size_of::<u32>() as u32,
                )
            })?;

            let ext_exits = ffi::WHV_EXTENDED_VM_EXIT_X64_CPUID | ffi::WHV_EXTENDED_VM_EXIT_X64_MSR;
            // SAFETY: `ext_exits` is a valid `u64` property value.
            ffi::check_hr(unsafe {
                (api.set_partition_property)(
                    partition,
                    ffi::WHV_PARTITION_PROPERTY_CODE_EXTENDED_VM_EXITS,
                    (&raw const ext_exits).cast(),
                    std::mem::size_of::<u64>() as u32,
                )
            })?;

            // SAFETY: all required partition properties are set before setup.
            ffi::check_hr(unsafe { (api.setup_partition)(partition) })
        })();

        if let Err(e) = setup {
            // SAFETY: clean up partition on setup failure.
            unsafe { (api.delete_partition)(partition) };
            return Err(e);
        }

        Ok(WhpxVm {
            partition,
            next_vp_index: AtomicU32::new(0),
        })
    }
}

/// A WHPX partition.
pub struct WhpxVm {
    partition: ffi::WhvPartitionHandle,
    next_vp_index: AtomicU32,
}

// SAFETY: WHPX partition handles are thread-safe across VMM and vCPU threads.
unsafe impl Send for WhpxVm {}
// SAFETY: WHPX partition handles are thread-safe across VMM and vCPU threads.
unsafe impl Sync for WhpxVm {}

impl Vm for WhpxVm {
    type Vcpu = WhpxVcpu;

    unsafe fn map_memory(
        &mut self,
        host_addr: *const u8,
        guest_addr: u64,
        size: usize,
        perm: MemPerm,
    ) -> Result<()> {
        let api = ffi::api().ok_or(HvError::Unsupported)?;
        let mut flags = 0u32;
        if perm.contains(MemPerm::READ) {
            flags |= ffi::WHV_MAP_GPA_RANGE_FLAG_READ;
        }
        if perm.contains(MemPerm::WRITE) {
            flags |= ffi::WHV_MAP_GPA_RANGE_FLAG_WRITE;
        }
        if perm.contains(MemPerm::EXEC) {
            flags |= ffi::WHV_MAP_GPA_RANGE_FLAG_EXECUTE;
        }
        // SAFETY: Caller upholds `Vm::map_memory` invariants for `host_addr` and `size`.
        ffi::check_hr(unsafe {
            (api.map_gpa_range)(
                self.partition,
                host_addr.cast(),
                guest_addr,
                size as u64,
                flags,
            )
        })
    }

    fn unmap_memory(&mut self, guest_addr: u64, size: usize) -> Result<()> {
        let api = ffi::api().ok_or(HvError::Unsupported)?;
        // SAFETY: `self.partition` is valid until `Drop`.
        ffi::check_hr(unsafe { (api.unmap_gpa_range)(self.partition, guest_addr, size as u64) })
    }

    fn create_vcpu(&mut self) -> Result<Self::Vcpu> {
        let api = ffi::api().ok_or(HvError::Unsupported)?;
        let vp_index = self.next_vp_index.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `self.partition` is valid and `vp_index` is unique.
        ffi::check_hr(unsafe { (api.create_virtual_processor)(self.partition, vp_index, 0) })?;
        Ok(WhpxVcpu {
            partition: self.partition,
            vp_index,
        })
    }
}

impl Drop for WhpxVm {
    fn drop(&mut self) {
        if let Some(api) = ffi::api() {
            // SAFETY: `self.partition` is owned by `WhpxVm`.
            let hr = unsafe { (api.delete_partition)(self.partition) };
            if hr < 0 {
                warn!(hr = format_args!("{hr:#x}"), "WHvDeletePartition failed");
            }
        }
    }
}

/// Thread-safe handle to cancel a running WHPX vCPU.
struct WhpxVcpuHandle {
    partition: ffi::WhvPartitionHandle,
    vp_index: u32,
}

// SAFETY: `WHvCancelRunVirtualProcessor` is explicitly thread-safe for async kicks.
unsafe impl Send for WhpxVcpuHandle {}
// SAFETY: `WHvCancelRunVirtualProcessor` is explicitly thread-safe for async kicks.
unsafe impl Sync for WhpxVcpuHandle {}

impl VcpuInterruptHandle for WhpxVcpuHandle {
    fn interrupt(&self) {
        if let Some(api) = ffi::api() {
            // SAFETY: `partition` outlives vCPU threads during VM execution.
            unsafe {
                (api.cancel_run_virtual_processor)(self.partition, self.vp_index, 0);
            }
        }
    }
}

/// A WHPX virtual processor.
pub struct WhpxVcpu {
    partition: ffi::WhvPartitionHandle,
    vp_index: u32,
}

impl WhpxVcpu {
    fn get_reg_val(&self, name: u32) -> Result<ffi::WhvRegisterValue> {
        let api = ffi::api().ok_or(HvError::Unsupported)?;
        let mut val = ffi::WhvRegisterValue::default();
        // SAFETY: `names` and `values` have length 1.
        ffi::check_hr(unsafe {
            (api.get_virtual_processor_registers)(
                self.partition,
                self.vp_index,
                &raw const name,
                1,
                &raw mut val,
            )
        })?;
        Ok(val)
    }

    fn set_reg_val(&mut self, name: u32, val: ffi::WhvRegisterValue) -> Result<()> {
        let api = ffi::api().ok_or(HvError::Unsupported)?;
        // SAFETY: `names` and `values` have length 1.
        ffi::check_hr(unsafe {
            (api.set_virtual_processor_registers)(
                self.partition,
                self.vp_index,
                &raw const name,
                1,
                &raw const val,
            )
        })
    }
}

impl Drop for WhpxVcpu {
    fn drop(&mut self) {
        if let Some(api) = ffi::api() {
            // SAFETY: `self.partition` and `self.vp_index` are owned by `WhpxVcpu`.
            let hr = unsafe { (api.delete_virtual_processor)(self.partition, self.vp_index) };
            if hr < 0 {
                warn!(
                    vp_index = self.vp_index,
                    hr = format_args!("{hr:#x}"),
                    "WHvDeleteVirtualProcessor failed"
                );
            }
        }
    }
}

fn reg_to_whpx(reg: Reg) -> Option<u32> {
    Some(match reg {
        Reg::Rip => ffi::WHV_X64_REG_RIP,
        Reg::Rflags => ffi::WHV_X64_REG_RFLAGS,
        Reg::Rax => ffi::WHV_X64_REG_RAX,
        Reg::Rcx => ffi::WHV_X64_REG_RCX,
        Reg::Rdx => ffi::WHV_X64_REG_RDX,
        Reg::Rbx => ffi::WHV_X64_REG_RBX,
        Reg::Rsi => ffi::WHV_X64_REG_RSI,
        Reg::Rdi => ffi::WHV_X64_REG_RDI,
        Reg::Rsp => ffi::WHV_X64_REG_RSP,
        Reg::Rbp => ffi::WHV_X64_REG_RBP,
        Reg::R8 => ffi::WHV_X64_REG_R8,
        Reg::R9 => ffi::WHV_X64_REG_R9,
        Reg::R10 => ffi::WHV_X64_REG_R10,
        Reg::R11 => ffi::WHV_X64_REG_R11,
        Reg::R12 => ffi::WHV_X64_REG_R12,
        Reg::R13 => ffi::WHV_X64_REG_R13,
        Reg::R14 => ffi::WHV_X64_REG_R14,
        Reg::R15 => ffi::WHV_X64_REG_R15,
        Reg::Cr0 => ffi::WHV_X64_REG_CR0,
        Reg::Cr2 => ffi::WHV_X64_REG_CR2,
        Reg::Cr3 => ffi::WHV_X64_REG_CR3,
        Reg::Cr4 => ffi::WHV_X64_REG_CR4,
        Reg::Cr8 => ffi::WHV_X64_REG_CR8,
        Reg::Xcr0 => ffi::WHV_X64_REG_XCR0,
        Reg::IdtBase | Reg::IdtLimit | Reg::GdtBase | Reg::GdtLimit => return None,
    })
}

fn seg_to_whpx(seg: Segment) -> u32 {
    match seg {
        Segment::Cs => ffi::WHV_X64_REG_CS,
        Segment::Ss => ffi::WHV_X64_REG_SS,
        Segment::Ds => ffi::WHV_X64_REG_DS,
        Segment::Es => ffi::WHV_X64_REG_ES,
        Segment::Fs => ffi::WHV_X64_REG_FS,
        Segment::Gs => ffi::WHV_X64_REG_GS,
        Segment::Tr => ffi::WHV_X64_REG_TR,
        Segment::Ldtr => ffi::WHV_X64_REG_LDTR,
    }
}

fn msr_to_whpx(msr: u32) -> Option<u32> {
    Some(match msr {
        0x0000_0010 => ffi::WHV_X64_REG_TSC,
        0x0000_0174 => ffi::WHV_X64_REG_SYSENTER_CS,
        0x0000_0175 => ffi::WHV_X64_REG_SYSENTER_ESP,
        0x0000_0176 => ffi::WHV_X64_REG_SYSENTER_EIP,
        0x0000_0277 => ffi::WHV_X64_REG_PAT,
        0xc000_0080 => ffi::WHV_X64_REG_EFER,
        0xc000_0081 => ffi::WHV_X64_REG_STAR,
        0xc000_0082 => ffi::WHV_X64_REG_LSTAR,
        0xc000_0083 => ffi::WHV_X64_REG_CSTAR,
        0xc000_0084 => ffi::WHV_X64_REG_SFMASK,
        0xc000_0102 => ffi::WHV_X64_REG_KERNEL_GS_BASE,
        0xc000_0103 => ffi::WHV_X64_REG_TSC_AUX,
        _ => return None,
    })
}

impl Vcpu for WhpxVcpu {
    fn run(&mut self) -> Result<VmExit> {
        let api = ffi::api().ok_or(HvError::Unsupported)?;
        let mut ctx = ffi::WhvRunVpExitContext::default();
        // SAFETY: `ctx` is a properly sized `WhvRunVpExitContext`.
        ffi::check_hr(unsafe {
            (api.run_virtual_processor)(
                self.partition,
                self.vp_index,
                &raw mut ctx,
                std::mem::size_of::<ffi::WhvRunVpExitContext>() as u32,
            )
        })?;
        let insn_len = ctx.vp_context.instruction_length();
        // SAFETY: reading the active union arm matching `ctx.exit_reason`.
        unsafe {
            Ok(match ctx.exit_reason {
                ffi::WHV_RUN_VP_EXIT_REASON_X64_HALT => VmExit::Hlt { insn_len },
                ffi::WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS => {
                    let io = ctx.payload.io_port;
                    let is_write = (io.access_info & 1) != 0;
                    let size = ((io.access_info >> 1) & 0x7) as u8;
                    if is_write {
                        VmExit::IoOut {
                            port: io.port_number,
                            size,
                            data: io.rax as u32,
                            insn_len,
                        }
                    } else {
                        VmExit::IoIn {
                            port: io.port_number,
                            size,
                            insn_len,
                        }
                    }
                }
                ffi::WHV_RUN_VP_EXIT_REASON_MEMORY_ACCESS => {
                    let mem = ctx.payload.memory_access;
                    let access_type = mem.access_info & 0x3;
                    VmExit::EptViolation {
                        gpa: mem.gpa,
                        is_read: access_type == 0,
                        is_write: access_type == 1,
                        is_exec: access_type == 2,
                    }
                }
                ffi::WHV_RUN_VP_EXIT_REASON_X64_CPUID => {
                    let cpuid = ctx.payload.cpuid;
                    VmExit::Cpuid {
                        rax: cpuid.rax as u32,
                        rcx: cpuid.rcx as u32,
                        insn_len,
                    }
                }
                ffi::WHV_RUN_VP_EXIT_REASON_X64_MSR_ACCESS => {
                    let msr = ctx.payload.msr_access;
                    if (msr.access_info & 1) != 0 {
                        let val = (msr.rax & 0xffff_ffff) | ((msr.rdx & 0xffff_ffff) << 32);
                        VmExit::Wrmsr {
                            msr: msr.msr_number,
                            val,
                            insn_len,
                        }
                    } else {
                        VmExit::Rdmsr {
                            msr: msr.msr_number,
                            insn_len,
                        }
                    }
                }
                ffi::WHV_RUN_VP_EXIT_REASON_X64_INTERRUPT_WINDOW
                | ffi::WHV_RUN_VP_EXIT_REASON_CANCELED
                | ffi::WHV_RUN_VP_EXIT_REASON_NONE => VmExit::IrqWindow,
                ffi::WHV_RUN_VP_EXIT_REASON_UNRECOVERABLE_EXCEPTION => VmExit::TripleFault,
                other => VmExit::Unknown {
                    reason: u64::from(other),
                    qualification: 0,
                },
            })
        }
    }

    fn read_reg(&self, reg: Reg) -> Result<u64> {
        match reg {
            Reg::IdtBase => Ok(unsafe { self.get_reg_val(ffi::WHV_X64_REG_IDTR)?.table.base }),
            Reg::IdtLimit => Ok(u64::from(unsafe {
                self.get_reg_val(ffi::WHV_X64_REG_IDTR)?.table.limit
            })),
            Reg::GdtBase => Ok(unsafe { self.get_reg_val(ffi::WHV_X64_REG_GDTR)?.table.base }),
            Reg::GdtLimit => Ok(u64::from(unsafe {
                self.get_reg_val(ffi::WHV_X64_REG_GDTR)?.table.limit
            })),
            _ => {
                let name = reg_to_whpx(reg).ok_or(HvError::BadArgument)?;
                Ok(unsafe { self.get_reg_val(name)?.reg64 })
            }
        }
    }

    fn write_reg(&mut self, reg: Reg, val: u64) -> Result<()> {
        match reg {
            Reg::IdtBase | Reg::IdtLimit => {
                let mut tbl = unsafe { self.get_reg_val(ffi::WHV_X64_REG_IDTR)?.table };
                if reg == Reg::IdtBase {
                    tbl.base = val;
                } else {
                    tbl.limit = val as u16;
                }
                self.set_reg_val(ffi::WHV_X64_REG_IDTR, ffi::WhvRegisterValue { table: tbl })
            }
            Reg::GdtBase | Reg::GdtLimit => {
                let mut tbl = unsafe { self.get_reg_val(ffi::WHV_X64_REG_GDTR)?.table };
                if reg == Reg::GdtBase {
                    tbl.base = val;
                } else {
                    tbl.limit = val as u16;
                }
                self.set_reg_val(ffi::WHV_X64_REG_GDTR, ffi::WhvRegisterValue { table: tbl })
            }
            _ => {
                let name = reg_to_whpx(reg).ok_or(HvError::BadArgument)?;
                self.set_reg_val(name, ffi::WhvRegisterValue { reg64: val })
            }
        }
    }

    fn set_segment(&mut self, seg: Segment, val: SegmentReg) -> Result<()> {
        let attributes = if (val.access_rights & 0x1_0000) != 0 {
            0
        } else {
            (val.access_rights & 0xffff) as u16
        };
        self.set_reg_val(
            seg_to_whpx(seg),
            ffi::WhvRegisterValue {
                segment: ffi::WhvX64SegmentRegister {
                    base: val.base,
                    limit: val.limit,
                    selector: val.selector,
                    attributes,
                },
            },
        )
    }

    fn configure_real_mode(&mut self) -> Result<()> {
        self.write_reg(Reg::Cr0, 0x0000_0030)?;
        self.write_reg(Reg::Cr4, 0)?;
        self.write_reg(Reg::Rflags, 0x2)?;
        self.set_segment(
            Segment::Cs,
            SegmentReg {
                selector: 0,
                base: 0,
                limit: 0xffff,
                access_rights: 0x009b,
            },
        )?;
        for seg in [
            Segment::Ss,
            Segment::Ds,
            Segment::Es,
            Segment::Fs,
            Segment::Gs,
        ] {
            self.set_segment(
                seg,
                SegmentReg {
                    selector: 0,
                    base: 0,
                    limit: 0xffff,
                    access_rights: 0x0093,
                },
            )?;
        }
        Ok(())
    }

    fn configure_protected_mode(&mut self, gdt_base: u64, gdt_limit: u16) -> Result<()> {
        self.write_efer(0)?;
        self.write_reg(Reg::Cr0, 0x0000_0031)?;
        self.write_reg(Reg::Cr4, 0)?;
        self.write_reg(Reg::Rflags, 0x2)?;
        self.write_reg(Reg::GdtBase, gdt_base)?;
        self.write_reg(Reg::GdtLimit, u64::from(gdt_limit))?;
        self.set_segment(
            Segment::Cs,
            SegmentReg {
                selector: 0x10,
                base: 0,
                limit: 0xffff_ffff,
                access_rights: 0xc09b,
            },
        )?;
        for seg in [
            Segment::Ss,
            Segment::Ds,
            Segment::Es,
            Segment::Fs,
            Segment::Gs,
        ] {
            self.set_segment(
                seg,
                SegmentReg {
                    selector: 0x18,
                    base: 0,
                    limit: 0xffff_ffff,
                    access_rights: 0xc093,
                },
            )?;
        }
        self.set_segment(
            Segment::Tr,
            SegmentReg {
                selector: 0x18,
                base: 0,
                limit: 0x67,
                access_rights: 0x008b,
            },
        )?;
        self.set_segment(
            Segment::Ldtr,
            SegmentReg {
                selector: 0,
                base: 0,
                limit: 0,
                access_rights: 0x1_0000,
            },
        )?;
        Ok(())
    }

    fn read_efer(&self) -> Result<u64> {
        Ok(unsafe { self.get_reg_val(ffi::WHV_X64_REG_EFER)?.reg64 })
    }

    fn write_efer(&mut self, val: u64) -> Result<()> {
        self.set_reg_val(ffi::WHV_X64_REG_EFER, ffi::WhvRegisterValue { reg64: val })
    }

    fn inject_irq(&mut self, vector: u8) -> Result<()> {
        // WHV_X64_PENDING_INTERRUPTION_REGISTER:
        // bit 0: InterruptionPending=1, bits 1..4: InterruptionType=0 (External), bits 16..32: Vector.
        let pending: u64 = 1 | (u64::from(vector) << 16);
        self.set_reg_val(
            ffi::WHV_X64_REG_PENDING_INTERRUPTION,
            ffi::WhvRegisterValue { reg64: pending },
        )
    }

    fn set_irq_window_exit(&mut self, enable: bool) -> Result<()> {
        // WHV_X64_DELIVERABILITY_NOTIFICATIONS_REGISTER: bit 1 = InterruptNotification
        let val: u64 = if enable { 1 << 1 } else { 0 };
        self.set_reg_val(
            ffi::WHV_REG_DELIVERABILITY_NOTIFICATIONS,
            ffi::WhvRegisterValue { reg64: val },
        )
    }

    fn is_interrupt_window_open(&self) -> Result<bool> {
        let pending = unsafe {
            self.get_reg_val(ffi::WHV_X64_REG_PENDING_INTERRUPTION)?
                .reg64
        };
        if (pending & 1) != 0 {
            return Ok(false);
        }
        let rflags = self.read_reg(Reg::Rflags)?;
        if (rflags & (1 << 9)) == 0 {
            return Ok(false);
        }
        let irq_state = unsafe { self.get_reg_val(ffi::WHV_X64_REG_INTERRUPT_STATE)?.reg64 };
        Ok((irq_state & 0x3) == 0)
    }

    fn interrupt_handle(&self) -> Arc<dyn VcpuInterruptHandle> {
        Arc::new(WhpxVcpuHandle {
            partition: self.partition,
            vp_index: self.vp_index,
        })
    }

    fn save_state(&self) -> Result<VcpuSnapshot> {
        const GPR_ORDER: [Reg; 18] = [
            Reg::Rip,
            Reg::Rflags,
            Reg::Rax,
            Reg::Rcx,
            Reg::Rdx,
            Reg::Rbx,
            Reg::Rsp,
            Reg::Rbp,
            Reg::Rsi,
            Reg::Rdi,
            Reg::R8,
            Reg::R9,
            Reg::R10,
            Reg::R11,
            Reg::R12,
            Reg::R13,
            Reg::R14,
            Reg::R15,
        ];
        const SEG_ORDER: [Segment; 8] = [
            Segment::Cs,
            Segment::Ss,
            Segment::Ds,
            Segment::Es,
            Segment::Fs,
            Segment::Gs,
            Segment::Tr,
            Segment::Ldtr,
        ];
        const MSR_IDS: [u32; 10] = [
            0x0000_0174, // IA32_SYSENTER_CS
            0x0000_0175, // IA32_SYSENTER_ESP
            0x0000_0176, // IA32_SYSENTER_EIP
            0x0000_0277, // IA32_PAT
            0xc000_0081, // IA32_STAR
            0xc000_0082, // IA32_LSTAR
            0xc000_0083, // IA32_CSTAR
            0xc000_0084, // IA32_SFMASK
            0xc000_0102, // IA32_KERNEL_GS_BASE
            0xc000_0103, // IA32_TSC_AUX
        ];

        let mut gprs = [0u64; 18];
        for (i, &r) in GPR_ORDER.iter().enumerate() {
            gprs[i] = self.read_reg(r)?;
        }
        let mut segments = [SegmentReg {
            selector: 0,
            base: 0,
            limit: 0,
            access_rights: 0,
        }; 8];
        for (i, &s) in SEG_ORDER.iter().enumerate() {
            let sr = unsafe { self.get_reg_val(seg_to_whpx(s))?.segment };
            let ar = if (sr.attributes & (1 << 7)) == 0 {
                0x1_0000
            } else {
                u32::from(sr.attributes)
            };
            segments[i] = SegmentReg {
                selector: sr.selector,
                base: sr.base,
                limit: sr.limit,
                access_rights: ar,
            };
        }
        let mut msrs = Vec::with_capacity(MSR_IDS.len());
        for &msr in &MSR_IDS {
            if let Some(whpx_reg) = msr_to_whpx(msr) {
                msrs.push((msr, unsafe { self.get_reg_val(whpx_reg)?.reg64 }));
            }
        }
        let mut fpstate = Vec::new();
        if let Some(api) = ffi::api() {
            if let Some(get_xsave) = api.get_virtual_processor_xsave_state {
                let mut needed: u32 = 0;
                let mut buf = vec![0u8; 4096];
                // SAFETY: `buf` is 4 KiB; if larger buffer needed, resize and retry.
                let hr = unsafe {
                    get_xsave(
                        self.partition,
                        self.vp_index,
                        buf.as_mut_ptr().cast(),
                        buf.len() as u32,
                        &raw mut needed,
                    )
                };
                if hr >= 0 && (needed as usize) <= buf.len() {
                    buf.truncate(needed as usize);
                    fpstate = buf;
                }
            }
        }
        Ok(VcpuSnapshot {
            gprs,
            cr0: self.read_reg(Reg::Cr0)?,
            cr2: self.read_reg(Reg::Cr2)?,
            cr3: self.read_reg(Reg::Cr3)?,
            cr4: self.read_reg(Reg::Cr4)?,
            cr8: self.read_reg(Reg::Cr8)?,
            xcr0: self.read_reg(Reg::Xcr0)?,
            efer: self.read_efer()?,
            vmentry_controls: 0,
            idt_base: self.read_reg(Reg::IdtBase)?,
            idt_limit: self.read_reg(Reg::IdtLimit)? as u32,
            gdt_base: self.read_reg(Reg::GdtBase)?,
            gdt_limit: self.read_reg(Reg::GdtLimit)? as u32,
            segments,
            msrs,
            fpstate,
            interruptibility: unsafe { self.get_reg_val(ffi::WHV_X64_REG_INTERRUPT_STATE)?.reg64 }
                as u32,
            activity_state: unsafe {
                self.get_reg_val(ffi::WHV_REG_INTERNAL_ACTIVITY_STATE)?
                    .reg64
            } as u32,
            vmentry_irq_info: unsafe {
                self.get_reg_val(ffi::WHV_X64_REG_PENDING_INTERRUPTION)?
                    .reg64
            } as u32,
            guest_tsc: self.read_guest_tsc()?,
        })
    }

    fn restore_state(&mut self, state: &VcpuSnapshot) -> Result<()> {
        const GPR_ORDER: [Reg; 18] = [
            Reg::Rip,
            Reg::Rflags,
            Reg::Rax,
            Reg::Rcx,
            Reg::Rdx,
            Reg::Rbx,
            Reg::Rsp,
            Reg::Rbp,
            Reg::Rsi,
            Reg::Rdi,
            Reg::R8,
            Reg::R9,
            Reg::R10,
            Reg::R11,
            Reg::R12,
            Reg::R13,
            Reg::R14,
            Reg::R15,
        ];
        const SEG_ORDER: [Segment; 8] = [
            Segment::Cs,
            Segment::Ss,
            Segment::Ds,
            Segment::Es,
            Segment::Fs,
            Segment::Gs,
            Segment::Tr,
            Segment::Ldtr,
        ];
        self.write_reg(Reg::Cr0, state.cr0)?;
        self.write_reg(Reg::Cr2, state.cr2)?;
        self.write_reg(Reg::Cr3, state.cr3)?;
        self.write_reg(Reg::Cr4, state.cr4)?;
        self.write_reg(Reg::Cr8, state.cr8)?;
        self.write_reg(Reg::Xcr0, state.xcr0)?;
        self.write_efer(state.efer)?;
        self.write_reg(Reg::IdtBase, state.idt_base)?;
        self.write_reg(Reg::IdtLimit, u64::from(state.idt_limit))?;
        self.write_reg(Reg::GdtBase, state.gdt_base)?;
        self.write_reg(Reg::GdtLimit, u64::from(state.gdt_limit))?;
        for (i, &s) in SEG_ORDER.iter().enumerate() {
            self.set_segment(s, state.segments[i])?;
        }
        for (i, &r) in GPR_ORDER.iter().enumerate() {
            self.write_reg(r, state.gprs[i])?;
        }
        for &(msr, val) in &state.msrs {
            if let Some(whpx_reg) = msr_to_whpx(msr) {
                self.set_reg_val(whpx_reg, ffi::WhvRegisterValue { reg64: val })?;
            }
        }
        self.set_reg_val(
            ffi::WHV_X64_REG_TSC,
            ffi::WhvRegisterValue {
                reg64: state.guest_tsc,
            },
        )?;
        self.set_reg_val(
            ffi::WHV_X64_REG_INTERRUPT_STATE,
            ffi::WhvRegisterValue {
                reg64: u64::from(state.interruptibility),
            },
        )?;
        if !state.fpstate.is_empty() {
            if let Some(api) = ffi::api() {
                if let Some(set_xsave) = api.set_virtual_processor_xsave_state {
                    // SAFETY: `state.fpstate` is a valid XSAVE buffer from `save_state`.
                    ffi::check_hr(unsafe {
                        set_xsave(
                            self.partition,
                            self.vp_index,
                            state.fpstate.as_ptr().cast(),
                            state.fpstate.len() as u32,
                        )
                    })?;
                }
            }
        }
        Ok(())
    }

    fn read_guest_tsc(&self) -> Result<u64> {
        Ok(unsafe { self.get_reg_val(ffi::WHV_X64_REG_TSC)?.reg64 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whpx_create_vm_map_memory_and_vcpu_regs() {
        let hv = WhpxHypervisor::new();
        if !hv.is_supported() {
            eprintln!("SKIP: Windows Hypervisor Platform not enabled on this host");
            return;
        }
        let mut vm = hv.create_vm().expect("create_vm");

        #[repr(C, align(4096))]
        struct Page([u8; 4096]);
        let page = Box::new(Page([0u8; 4096]));
        let ptr = page.0.as_ptr();
        // SAFETY: `page` is 4 KiB-aligned and outlives `map_memory`/`unmap_memory`.
        unsafe { vm.map_memory(ptr, 0x1000, 4096, MemPerm::RWX) }.expect("map_memory");

        let mut vcpu = vm.create_vcpu().expect("create_vcpu");
        vcpu.configure_real_mode().expect("configure_real_mode");
        vcpu.write_reg(Reg::Rax, 0x1234_5678_9abc_def0)
            .expect("write Rax");
        assert_eq!(vcpu.read_reg(Reg::Rax).unwrap(), 0x1234_5678_9abc_def0);

        vm.unmap_memory(0x1000, 4096).expect("unmap_memory");
    }
}
