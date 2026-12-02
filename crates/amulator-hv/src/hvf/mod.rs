mod ffi;

use std::ffi::CStr;

use tracing::warn;

use crate::error::Result;
use crate::traits::{
    Hypervisor, MemPerm, Reg, Segment, SegmentReg, Vcpu, VcpuInterruptHandle, Vm, VmExit,
};

/// macOS Intel Hypervisor.framework backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct HvfHypervisor;

impl HvfHypervisor {
    pub fn new() -> Self {
        Self
    }
}

impl Hypervisor for HvfHypervisor {
    type Vm = HvfVm;

    fn is_supported(&self) -> bool {
        let mut val: i32 = 0;
        let mut size = std::mem::size_of::<i32>();
        let name = c"kern.hv_support";
        // SAFETY: `name` is a static NUL-terminated C string, `val` and `size` are valid pointers.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&mut val as *mut i32).cast::<libc::c_void>(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        rc == 0 && val == 1
    }

    fn create_vm(&self) -> Result<Self::Vm> {
        ffi::vm_create(ffi::HV_VM_DEFAULT)?;
        Ok(HvfVm { _private: () })
    }
}

/// An HVF virtual machine. Only one active VM per process is supported by HVF.
pub struct HvfVm {
    _private: (),
}

impl Vm for HvfVm {
    type Vcpu = HvfVcpu;

    unsafe fn map_memory(
        &mut self,
        host_addr: *const u8,
        guest_addr: u64,
        size: usize,
        perm: MemPerm,
    ) -> Result<()> {
        let mut flags = 0u64;
        if perm.contains(MemPerm::READ) {
            flags |= ffi::HV_MEMORY_READ;
        }
        if perm.contains(MemPerm::WRITE) {
            flags |= ffi::HV_MEMORY_WRITE;
        }
        if perm.contains(MemPerm::EXEC) {
            flags |= ffi::HV_MEMORY_EXEC;
        }
        tracing::trace!(
            host_addr = format_args!("{host_addr:p}"),
            guest_addr = format_args!("{guest_addr:#x}"),
            size = format_args!("{size:#x}"),
            flags,
            "hv_vm_map"
        );
        // SAFETY: Caller upholds the `Vm::map_memory` invariants for `host_addr` and `size`.
        unsafe { ffi::vm_map(host_addr, guest_addr, size, flags) }
    }

    fn unmap_memory(&mut self, guest_addr: u64, size: usize) -> Result<()> {
        ffi::vm_unmap(guest_addr, size)
    }

    fn create_vcpu(&mut self) -> Result<Self::Vcpu> {
        let id = ffi::vcpu_create(ffi::HV_VCPU_DEFAULT)?;
        let mut vcpu = HvfVcpu { id };
        vcpu.init_vmcs()?;
        Ok(vcpu)
    }
}

impl Drop for HvfVm {
    fn drop(&mut self) {
        if let Err(e) = ffi::vm_destroy() {
            warn!("hv_vm_destroy failed: {e}");
        }
    }
}

/// An HVF virtual CPU bound to the thread that created it.
pub struct HvfVcpu {
    id: ffi::HvVcpuId,
}

const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_NW: u64 = 1 << 29;
const CR0_CD: u64 = 1 << 30;
const CR0_PG: u64 = 1 << 31;
const CR0_MASK: u64 = CR0_PG | CR0_CD | CR0_NW | CR0_NE | CR0_ET;

const CR4_PAE: u64 = 1 << 5;
const CR4_VMXE: u64 = 1 << 13;

const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

impl HvfVcpu {
    fn enter_long_mode(&mut self, efer: u64) -> Result<()> {
        let new_efer = efer | EFER_LMA;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER, new_efer)?;
        let entry_ctls = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_CONTROLS)?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_VMENTRY_CONTROLS,
            entry_ctls | ffi::VMENTRY_GUEST_IA32E,
        )?;
        let tr_ar = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_TR_AR)?;
        if (tr_ar & 0x0f) != 11 {
            ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_TR_AR, (tr_ar & !0x0f) | 11)?;
        }
        Ok(())
    }

    fn exit_long_mode(&mut self, efer: u64) -> Result<()> {
        let new_efer = efer & !EFER_LMA;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER, new_efer)?;
        let entry_ctls = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_CONTROLS)?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_VMENTRY_CONTROLS,
            entry_ctls & !ffi::VMENTRY_GUEST_IA32E,
        )?;
        Ok(())
    }

    fn set_cr0(&mut self, mut cr0: u64) -> Result<()> {
        let efer = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER)?;
        let old_cr0 = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CR0)?;
        let changed = old_cr0 ^ cr0;

        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_CR0_MASK, CR0_MASK)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_CR0_SHADOW, cr0)?;

        if (efer & EFER_LME) != 0 {
            if (changed & CR0_PG) != 0 {
                if (cr0 & CR0_PG) != 0 {
                    self.enter_long_mode(efer)?;
                } else {
                    self.exit_long_mode(efer)?;
                }
            }
        } else {
            let entry_ctls = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_CONTROLS)?;
            ffi::vmx_write_vmcs(
                self.id,
                ffi::VMCS_CTRL_VMENTRY_CONTROLS,
                entry_ctls & !ffi::VMENTRY_GUEST_IA32E,
            )?;
        }

        cr0 &= !(CR0_MASK & !CR0_PG);
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_CR0, cr0 | CR0_NE | CR0_ET)?;
        ffi::vcpu_invalidate_tlb(self.id)?;
        Ok(())
    }

    fn set_cr4(&mut self, cr4: u64) -> Result<()> {
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_CR4, cr4 | CR4_VMXE)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_CR4_SHADOW, cr4)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_CR4_MASK, CR4_VMXE)?;
        ffi::vcpu_invalidate_tlb(self.id)?;
        Ok(())
    }

    fn sync_mode_after_exit(&mut self) -> Result<()> {
        let cr0 = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CR0)?;
        let cr4 = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CR4)?;
        let efer = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER)?;
        let entry_ctls = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_CONTROLS)?;

        let in_long_mode = (cr0 & CR0_PG) != 0 && (cr4 & CR4_PAE) != 0 && (efer & EFER_LME) != 0;
        if in_long_mode {
            if (efer & EFER_LMA) == 0 {
                ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER, efer | EFER_LMA)?;
            }
            if (entry_ctls & ffi::VMENTRY_GUEST_IA32E) == 0 {
                ffi::vmx_write_vmcs(
                    self.id,
                    ffi::VMCS_CTRL_VMENTRY_CONTROLS,
                    entry_ctls | ffi::VMENTRY_GUEST_IA32E,
                )?;
            }
        } else {
            if (efer & EFER_LMA) != 0 {
                ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER, efer & !EFER_LMA)?;
            }
            if (entry_ctls & ffi::VMENTRY_GUEST_IA32E) != 0 {
                ffi::vmx_write_vmcs(
                    self.id,
                    ffi::VMCS_CTRL_VMENTRY_CONTROLS,
                    entry_ctls & !ffi::VMENTRY_GUEST_IA32E,
                )?;
            }
        }
        Ok(())
    }

    fn init_vmcs(&mut self) -> Result<()> {
        let cap_pin = ffi::vmx_read_capability(ffi::HV_VMX_CAP_PINBASED)?;
        let cap_proc = ffi::vmx_read_capability(ffi::HV_VMX_CAP_PROCBASED)?;
        let cap_proc2 = ffi::vmx_read_capability(ffi::HV_VMX_CAP_PROCBASED2)?;
        let cap_entry = ffi::vmx_read_capability(ffi::HV_VMX_CAP_ENTRY)?;
        let cap_exit = ffi::vmx_read_capability(ffi::HV_VMX_CAP_EXIT)?;

        let cur_pin = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_PIN_BASED)?;
        let cur_proc = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_CPU_BASED)?;
        let cur_proc2 = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_CPU_BASED2)?;
        let cur_entry = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_CONTROLS)?;
        let cur_exit = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMEXIT_CONTROLS)?;

        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_PIN_BASED,
            cap2ctrl(cap_pin, cur_pin),
        )?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_CPU_BASED,
            cap2ctrl(
                cap_proc,
                cur_proc | ffi::CPU_BASED_HLT | ffi::CPU_BASED_SECONDARY_CTLS,
            ),
        )?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_CPU_BASED2,
            cap2ctrl(cap_proc2, cur_proc2 | ffi::CPU_BASED2_UNRESTRICTED),
        )?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_VMENTRY_CONTROLS,
            cap2ctrl(cap_entry, cur_entry),
        )?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_VMEXIT_CONTROLS,
            cap2ctrl(cap_exit, cur_exit),
        )?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_EXC_BITMAP, 0)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_CR0_MASK, CR0_MASK)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_CR0_SHADOW, CR0_NE | CR0_ET)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_CR4_MASK, CR4_VMXE)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_CR4_SHADOW, 0)?;

        // Initialize TR (usable 16/32-bit busy TSS) and LDTR (unusable) for valid VMX guest state.
        ffi::vcpu_write_register(self.id, ffi::HV_X86_TR, 0)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_TR_BASE, 0)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_TR_LIMIT, 0xffff)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_TR_AR, 0x8b)?;

        ffi::vcpu_write_register(self.id, ffi::HV_X86_LDTR, 0)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_LDTR_BASE, 0)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_LDTR_LIMIT, 0)?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_LDTR_AR, 0x10000)?;

        // Enable native MSRs for fast 64-bit syscall/TLS/TSC execution (matches QEMU HVF).
        for msr in [
            0x0000_0010, // IA32_TSC
            0x0000_0174, // SYSENTER_CS
            0x0000_0175, // SYSENTER_ESP
            0x0000_0176, // SYSENTER_EIP
            0xc000_0081, // STAR
            0xc000_0082, // LSTAR
            0xc000_0083, // CSTAR
            0xc000_0084, // SFMASK
            0xc000_0100, // FS_BASE
            0xc000_0101, // GS_BASE
            0xc000_0102, // KERNEL_GS_BASE
            0xc000_0103, // TSC_AUX
        ] {
            let _ = ffi::vcpu_enable_native_msr(self.id, msr, true);
        }
        Ok(())
    }
}

impl Vcpu for HvfVcpu {
    fn run(&mut self) -> Result<VmExit> {
        if let Err(e) = ffi::vcpu_run(self.id) {
            let instr_err = ffi::vmx_read_vmcs(self.id, 0x0000_4400).unwrap_or(0);
            let reason = ffi::vmx_read_vmcs(self.id, ffi::VMCS_RO_EXIT_REASON).unwrap_or(0);
            tracing::debug!(
                error = %e,
                instr_err,
                reason = format_args!("{reason:#x}"),
                "hv_vcpu_run failed"
            );
            return Err(e);
        }
        let reason = ffi::vmx_read_vmcs(self.id, ffi::VMCS_RO_EXIT_REASON)? & 0xffff;
        let idt_vec = ffi::vmx_read_vmcs(self.id, ffi::VMCS_RO_IDT_VECTOR_INFO)?;
        if (idt_vec & (1 << 31)) != 0 {
            ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_IRQ_INFO, idt_vec)?;
            if (idt_vec & (1 << 11)) != 0 {
                let ec = ffi::vmx_read_vmcs(self.id, ffi::VMCS_RO_IDT_VECTOR_ERROR)?;
                ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_EXC_ERROR, ec)?;
            }
        }
        self.sync_mode_after_exit()?;
        if reason == ffi::VMX_REASON_IRQ {
            return Ok(VmExit::IrqWindow);
        }
        let qualification = ffi::vmx_read_vmcs(self.id, ffi::VMCS_RO_EXIT_QUALIFIC)?;
        let insn_len = ffi::vmx_read_vmcs(self.id, ffi::VMCS_RO_VMEXIT_INSTR_LEN)?;

        match reason {
            ffi::VMX_REASON_TRIPLE_FAULT => Ok(VmExit::TripleFault),
            ffi::VMX_REASON_IRQ_WND => Ok(VmExit::IrqWindow),
            ffi::VMX_REASON_CPUID => {
                let rax = ffi::vcpu_read_register(self.id, ffi::HV_X86_RAX)? as u32;
                let rcx = ffi::vcpu_read_register(self.id, ffi::HV_X86_RCX)? as u32;
                Ok(VmExit::Cpuid { rax, rcx, insn_len })
            }
            ffi::VMX_REASON_HLT => Ok(VmExit::Hlt { insn_len }),
            ffi::VMX_REASON_MOV_CR => {
                let cr = (qualification & 0xf) as u8;
                let access_type = (qualification >> 4) & 0x3;
                let gpr = ((qualification >> 8) & 0xf) as u8;
                Ok(VmExit::CrAccess {
                    cr,
                    is_write: access_type == 0,
                    gpr,
                    insn_len,
                })
            }
            ffi::VMX_REASON_IO => {
                let size = ((qualification & 0x7) as u8) + 1;
                let is_in = (qualification & (1 << 3)) != 0;
                let port = ((qualification >> 16) & 0xffff) as u16;
                if is_in {
                    Ok(VmExit::IoIn {
                        port,
                        size,
                        insn_len,
                    })
                } else {
                    let rax = ffi::vcpu_read_register(self.id, ffi::HV_X86_RAX)?;
                    Ok(VmExit::IoOut {
                        port,
                        size,
                        data: rax as u32,
                        insn_len,
                    })
                }
            }
            ffi::VMX_REASON_RDMSR => {
                let msr = ffi::vcpu_read_register(self.id, ffi::HV_X86_RCX)? as u32;
                Ok(VmExit::Rdmsr { msr, insn_len })
            }
            ffi::VMX_REASON_WRMSR => {
                let msr = ffi::vcpu_read_register(self.id, ffi::HV_X86_RCX)? as u32;
                let rax = ffi::vcpu_read_register(self.id, ffi::HV_X86_RAX)? & 0xffff_ffff;
                let rdx = ffi::vcpu_read_register(self.id, ffi::HV_X86_RDX)? & 0xffff_ffff;
                Ok(VmExit::Wrmsr {
                    msr,
                    val: rax | (rdx << 32),
                    insn_len,
                })
            }
            ffi::VMX_REASON_EPT_VIOLATION => {
                let gpa = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_PHYSICAL_ADDRESS)?;
                Ok(VmExit::EptViolation {
                    gpa,
                    is_read: (qualification & 0x1) != 0,
                    is_write: (qualification & 0x2) != 0,
                    is_exec: (qualification & 0x4) != 0,
                })
            }
            _ => {
                let rip = self.read_reg(Reg::Rip).unwrap_or(0);
                let gpa =
                    ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_PHYSICAL_ADDRESS).unwrap_or(0);
                let cr0 = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CR0).unwrap_or(0);
                let cr4 = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CR4).unwrap_or(0);
                let efer = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER).unwrap_or(0);
                let ent = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_CONTROLS).unwrap_or(0);
                let cs_ar = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CS_AR).unwrap_or(0);
                let tr_ar = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_TR_AR).unwrap_or(0);
                let irq_info =
                    ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_IRQ_INFO).unwrap_or(0);
                tracing::warn!(
                    reason,
                    qualification = format_args!("{qualification:#x}"),
                    rip = format_args!("{rip:#x}"),
                    gpa = format_args!("{gpa:#x}"),
                    cr0 = format_args!("{cr0:#x}"),
                    cr4 = format_args!("{cr4:#x}"),
                    efer = format_args!("{efer:#x}"),
                    ent = format_args!("{ent:#x}"),
                    cs_ar = format_args!("{cs_ar:#x}"),
                    tr_ar = format_args!("{tr_ar:#x}"),
                    irq_info = format_args!("{irq_info:#x}"),
                    "unhandled VM exit"
                );
                Ok(VmExit::Unknown {
                    reason,
                    qualification,
                })
            }
        }
    }

    fn read_reg(&self, reg: Reg) -> Result<u64> {
        match reg {
            Reg::Cr0 => ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CR0),
            Reg::Cr4 => ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CR4),
            _ => ffi::vcpu_read_register(self.id, map_reg(reg)),
        }
    }

    fn write_reg(&mut self, reg: Reg, val: u64) -> Result<()> {
        match reg {
            Reg::Cr0 => self.set_cr0(val),
            Reg::Cr4 => self.set_cr4(val),
            Reg::Cr3 => {
                ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_CR3, val)?;
                ffi::vcpu_invalidate_tlb(self.id)
            }
            _ => ffi::vcpu_write_register(self.id, map_reg(reg), val),
        }
    }

    fn set_segment(&mut self, seg: Segment, val: SegmentReg) -> Result<()> {
        let (sel_reg, base_field, limit_field, ar_field) = seg_fields(seg);
        ffi::vcpu_write_register(self.id, sel_reg, u64::from(val.selector))?;
        ffi::vmx_write_vmcs(self.id, base_field, val.base)?;
        ffi::vmx_write_vmcs(self.id, limit_field, u64::from(val.limit))?;
        ffi::vmx_write_vmcs(self.id, ar_field, u64::from(val.access_rights))?;
        Ok(())
    }

    fn configure_real_mode(&mut self) -> Result<()> {
        let cap_entry = ffi::vmx_read_capability(ffi::HV_VMX_CAP_ENTRY)?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_VMENTRY_CONTROLS,
            cap2ctrl(cap_entry, 0),
        )?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER, 0)?;

        // Real-mode CR0: NE (0x20) + ET (0x10), PE=0, PG=0 (allowed by unrestricted guest)
        self.write_reg(Reg::Cr0, 0x30)?;
        self.write_reg(Reg::Cr4, 0x2000)?; // VMXE bit required in VMX non-root on some hosts
        self.write_reg(Reg::Rflags, 0x2)?;

        let code = SegmentReg {
            selector: 0,
            base: 0,
            limit: 0xffff,
            access_rights: 0x9b,
        };
        let data = SegmentReg {
            selector: 0,
            base: 0,
            limit: 0xffff,
            access_rights: 0x93,
        };
        self.set_segment(Segment::Cs, code)?;
        for seg in [
            Segment::Ss,
            Segment::Ds,
            Segment::Es,
            Segment::Fs,
            Segment::Gs,
        ] {
            self.set_segment(seg, data)?;
        }
        tracing::trace!(
            cr0 = format_args!("{:#x}", self.read_reg(Reg::Cr0)?),
            cr4 = format_args!("{:#x}", self.read_reg(Reg::Cr4)?),
            proc2 = format_args!(
                "{:#x}",
                ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_CPU_BASED2)?
            ),
            "configure_real_mode done"
        );
        Ok(())
    }

    fn configure_protected_mode(&mut self, gdt_base: u64, gdt_limit: u16) -> Result<()> {
        let cap_entry = ffi::vmx_read_capability(ffi::HV_VMX_CAP_ENTRY)?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_VMENTRY_CONTROLS,
            cap2ctrl(cap_entry, 0),
        )?;
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER, 0)?;

        self.write_reg(Reg::GdtBase, gdt_base)?;
        self.write_reg(Reg::GdtLimit, u64::from(gdt_limit))?;
        self.write_reg(Reg::Cr4, 0x2000)?; // VMXE
        self.write_reg(Reg::Cr0, 0x31)?; // PE | ET | NE
        self.write_reg(Reg::Rflags, 0x2)?;

        let code32 = SegmentReg {
            selector: 0x10,
            base: 0,
            limit: 0xffff_ffff,
            access_rights: 0xc09b,
        };
        let data32 = SegmentReg {
            selector: 0x18,
            base: 0,
            limit: 0xffff_ffff,
            access_rights: 0xc093,
        };
        self.set_segment(Segment::Cs, code32)?;
        for seg in [
            Segment::Ss,
            Segment::Ds,
            Segment::Es,
            Segment::Fs,
            Segment::Gs,
        ] {
            self.set_segment(seg, data32)?;
        }
        Ok(())
    }

    fn read_efer(&self) -> Result<u64> {
        ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_IA32_EFER)
    }

    fn write_efer(&mut self, val: u64) -> Result<()> {
        let cr0 = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CR0)?;
        let cr4 = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_CR4)?;
        if (cr0 & CR0_PG) != 0 && (cr4 & CR4_PAE) != 0 && (val & EFER_LME) != 0 {
            self.enter_long_mode(val)
        } else {
            self.exit_long_mode(val)
        }
    }

    fn inject_irq(&mut self, vector: u8) -> Result<()> {
        let info = (1u64 << 31) | u64::from(vector);
        ffi::vmx_write_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_IRQ_INFO, info)
    }

    fn set_irq_window_exit(&mut self, enable: bool) -> Result<()> {
        let cap_proc = ffi::vmx_read_capability(ffi::HV_VMX_CAP_PROCBASED)?;
        let cur_proc = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_CPU_BASED)?;
        let desired = if enable {
            cur_proc | ffi::CPU_BASED_VIRTUAL_INTR_WINDOW
        } else {
            cur_proc & !ffi::CPU_BASED_VIRTUAL_INTR_WINDOW
        };
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_CPU_BASED,
            cap2ctrl(cap_proc, desired),
        )
    }

    fn is_interrupt_window_open(&self) -> Result<bool> {
        let pending = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_IRQ_INFO)?;
        if (pending & (1 << 31)) != 0 {
            return Ok(false);
        }
        let rflags = self.read_reg(Reg::Rflags)?;
        if (rflags & (1 << 9)) == 0 {
            return Ok(false);
        }
        let irq_state = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_INTERRUPTIBILITY)?;
        Ok((irq_state & 0x3) == 0)
    }

    fn interrupt_handle(&self) -> std::sync::Arc<dyn VcpuInterruptHandle> {
        std::sync::Arc::new(HvfVcpuHandle { id: self.id })
    }

    fn save_state(&self) -> Result<crate::traits::VcpuSnapshot> {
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
        const MSR_IDS: [u32; 12] = [
            0x0000_0174, // IA32_SYSENTER_CS
            0x0000_0175, // IA32_SYSENTER_ESP
            0x0000_0176, // IA32_SYSENTER_EIP
            0x0000_0277, // IA32_PAT
            0xc000_0081, // IA32_STAR
            0xc000_0082, // IA32_LSTAR
            0xc000_0083, // IA32_CSTAR
            0xc000_0084, // IA32_SFMASK
            0xc000_0100, // IA32_FS_BASE
            0xc000_0101, // IA32_GS_BASE
            0xc000_0102, // IA32_KERNEL_GS_BASE
            0xc000_0103, // IA32_TSC_AUX
        ];

        let mut gprs = [0u64; 18];
        for (dst, reg) in gprs.iter_mut().zip(GPR_ORDER) {
            *dst = self.read_reg(reg)?;
        }
        let cr0 = self.read_reg(Reg::Cr0)?;
        let cr2 = self.read_reg(Reg::Cr2)?;
        let cr3 = self.read_reg(Reg::Cr3)?;
        let cr4 = self.read_reg(Reg::Cr4)?;
        let cr8 = self.read_reg(Reg::Cr8)?;
        let xcr0 = self.read_reg(Reg::Xcr0).unwrap_or(1);
        let efer = self.read_efer()?;
        let vmentry_controls = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_CONTROLS)? as u32;
        let idt_base = self.read_reg(Reg::IdtBase)?;
        let idt_limit = self.read_reg(Reg::IdtLimit)? as u32;
        let gdt_base = self.read_reg(Reg::GdtBase)?;
        let gdt_limit = self.read_reg(Reg::GdtLimit)? as u32;

        let mut segments = [SegmentReg {
            selector: 0,
            base: 0,
            limit: 0,
            access_rights: 0,
        }; 8];
        for (dst, seg) in segments.iter_mut().zip(SEG_ORDER) {
            *dst = self.read_segment(seg)?;
        }

        let mut msrs = Vec::with_capacity(MSR_IDS.len());
        for msr in MSR_IDS {
            if let Ok(val) = ffi::vcpu_read_msr(self.id, msr) {
                msrs.push((msr, val));
            }
        }

        let mut fpstate = vec![0u8; 4096];
        ffi::vcpu_read_fpstate(self.id, &mut fpstate)?;

        let interruptibility =
            ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_INTERRUPTIBILITY)? as u32;
        let activity_state = ffi::vmx_read_vmcs(self.id, ffi::VMCS_GUEST_ACTIVITY_STATE)? as u32;
        let vmentry_irq_info = ffi::vmx_read_vmcs(self.id, ffi::VMCS_CTRL_VMENTRY_IRQ_INFO)? as u32;
        let guest_tsc =
            ffi::vcpu_read_msr(self.id, 0x0000_0010).unwrap_or_else(|_| ffi::tsc_clock());

        Ok(crate::traits::VcpuSnapshot {
            gprs,
            cr0,
            cr2,
            cr3,
            cr4,
            cr8,
            xcr0,
            efer,
            vmentry_controls,
            idt_base,
            idt_limit,
            gdt_base,
            gdt_limit,
            segments,
            msrs,
            fpstate,
            interruptibility,
            activity_state,
            vmentry_irq_info,
            guest_tsc,
        })
    }

    fn restore_state(&mut self, state: &crate::traits::VcpuSnapshot) -> Result<()> {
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

        self.write_reg(Reg::Cr4, state.cr4)?;
        self.write_reg(Reg::Cr0, state.cr0)?;
        self.write_reg(Reg::Cr2, state.cr2)?;
        self.write_reg(Reg::Cr3, state.cr3)?;
        self.write_reg(Reg::Cr8, state.cr8)?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_VMENTRY_CONTROLS,
            u64::from(state.vmentry_controls),
        )?;
        self.write_efer(state.efer)?;
        if (state.cr4 & (1 << 18)) != 0 {
            let _ = self.write_reg(Reg::Xcr0, state.xcr0);
        }
        self.write_reg(Reg::IdtBase, state.idt_base)?;
        self.write_reg(Reg::IdtLimit, u64::from(state.idt_limit))?;
        self.write_reg(Reg::GdtBase, state.gdt_base)?;
        self.write_reg(Reg::GdtLimit, u64::from(state.gdt_limit))?;

        for (seg, &val) in SEG_ORDER.iter().zip(state.segments.iter()) {
            self.set_segment(*seg, val)?;
        }
        for (reg, &val) in GPR_ORDER.iter().zip(state.gprs.iter()) {
            self.write_reg(*reg, val)?;
        }
        for &(msr, val) in &state.msrs {
            let _ = ffi::vcpu_write_msr(self.id, msr, val);
        }
        if !state.fpstate.is_empty() {
            ffi::vcpu_write_fpstate(self.id, &state.fpstate)?;
        }
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_GUEST_INTERRUPTIBILITY,
            u64::from(state.interruptibility),
        )?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_GUEST_ACTIVITY_STATE,
            u64::from(state.activity_state),
        )?;
        ffi::vmx_write_vmcs(
            self.id,
            ffi::VMCS_CTRL_VMENTRY_IRQ_INFO,
            u64::from(state.vmentry_irq_info),
        )?;
        let offset = state.guest_tsc.wrapping_sub(ffi::tsc_clock()) as i64;
        ffi::vcpu_set_tsc_relative(self.id, offset)?;
        Ok(())
    }

    fn read_guest_tsc(&self) -> Result<u64> {
        ffi::vcpu_read_msr(self.id, 0x0000_0010)
    }
}

impl HvfVcpu {
    fn read_segment(&self, seg: Segment) -> Result<SegmentReg> {
        let (sel_reg, base_field, limit_field, ar_field) = seg_fields(seg);
        let selector = ffi::vcpu_read_register(self.id, sel_reg)? as u16;
        let base = ffi::vmx_read_vmcs(self.id, base_field)?;
        let limit = ffi::vmx_read_vmcs(self.id, limit_field)? as u32;
        let access_rights = ffi::vmx_read_vmcs(self.id, ar_field)? as u32;
        Ok(SegmentReg {
            selector,
            base,
            limit,
            access_rights,
        })
    }
}

const fn seg_fields(seg: Segment) -> (u32, u32, u32, u32) {
    match seg {
        Segment::Cs => (
            ffi::HV_X86_CS,
            ffi::VMCS_GUEST_CS_BASE,
            ffi::VMCS_GUEST_CS_LIMIT,
            ffi::VMCS_GUEST_CS_AR,
        ),
        Segment::Ss => (
            ffi::HV_X86_SS,
            ffi::VMCS_GUEST_SS_BASE,
            ffi::VMCS_GUEST_SS_LIMIT,
            ffi::VMCS_GUEST_SS_AR,
        ),
        Segment::Ds => (
            ffi::HV_X86_DS,
            ffi::VMCS_GUEST_DS_BASE,
            ffi::VMCS_GUEST_DS_LIMIT,
            ffi::VMCS_GUEST_DS_AR,
        ),
        Segment::Es => (
            ffi::HV_X86_ES,
            ffi::VMCS_GUEST_ES_BASE,
            ffi::VMCS_GUEST_ES_LIMIT,
            ffi::VMCS_GUEST_ES_AR,
        ),
        Segment::Fs => (
            ffi::HV_X86_FS,
            ffi::VMCS_GUEST_FS_BASE,
            ffi::VMCS_GUEST_FS_LIMIT,
            ffi::VMCS_GUEST_FS_AR,
        ),
        Segment::Gs => (
            ffi::HV_X86_GS,
            ffi::VMCS_GUEST_GS_BASE,
            ffi::VMCS_GUEST_GS_LIMIT,
            ffi::VMCS_GUEST_GS_AR,
        ),
        Segment::Tr => (
            ffi::HV_X86_TR,
            ffi::VMCS_GUEST_TR_BASE,
            ffi::VMCS_GUEST_TR_LIMIT,
            ffi::VMCS_GUEST_TR_AR,
        ),
        Segment::Ldtr => (
            ffi::HV_X86_LDTR,
            ffi::VMCS_GUEST_LDTR_BASE,
            ffi::VMCS_GUEST_LDTR_LIMIT,
            ffi::VMCS_GUEST_LDTR_AR,
        ),
    }
}

struct HvfVcpuHandle {
    id: ffi::HvVcpuId,
}

impl VcpuInterruptHandle for HvfVcpuHandle {
    fn interrupt(&self) {
        let _ = ffi::vcpu_interrupt(self.id);
    }
}

impl Drop for HvfVcpu {
    fn drop(&mut self) {
        if let Err(e) = ffi::vcpu_destroy(self.id) {
            warn!("hv_vcpu_destroy({}) failed: {e}", self.id);
        }
    }
}

/// Applies VMX capability allowed-0 / allowed-1 masks to a desired control value.
const fn cap2ctrl(cap: u64, ctrl: u64) -> u64 {
    (ctrl | (cap & 0xffff_ffff)) & (cap >> 32)
}

const fn map_reg(reg: Reg) -> u32 {
    match reg {
        Reg::Rip => ffi::HV_X86_RIP,
        Reg::Rflags => ffi::HV_X86_RFLAGS,
        Reg::Rax => ffi::HV_X86_RAX,
        Reg::Rcx => ffi::HV_X86_RCX,
        Reg::Rdx => ffi::HV_X86_RDX,
        Reg::Rbx => ffi::HV_X86_RBX,
        Reg::Rsi => ffi::HV_X86_RSI,
        Reg::Rdi => ffi::HV_X86_RDI,
        Reg::Rsp => ffi::HV_X86_RSP,
        Reg::Rbp => ffi::HV_X86_RBP,
        Reg::R8 => ffi::HV_X86_R8,
        Reg::R9 => ffi::HV_X86_R9,
        Reg::R10 => ffi::HV_X86_R10,
        Reg::R11 => ffi::HV_X86_R11,
        Reg::R12 => ffi::HV_X86_R12,
        Reg::R13 => ffi::HV_X86_R13,
        Reg::R14 => ffi::HV_X86_R14,
        Reg::R15 => ffi::HV_X86_R15,
        Reg::Cr0 => ffi::HV_X86_CR0,
        Reg::Cr2 => ffi::HV_X86_CR2,
        Reg::Cr3 => ffi::HV_X86_CR3,
        Reg::Cr4 => ffi::HV_X86_CR4,
        Reg::Cr8 => ffi::HV_X86_TPR,
        Reg::Xcr0 => ffi::HV_X86_XCR0,
        Reg::IdtBase => ffi::HV_X86_IDT_BASE,
        Reg::IdtLimit => ffi::HV_X86_IDT_LIMIT,
        Reg::GdtBase => ffi::HV_X86_GDT_BASE,
        Reg::GdtLimit => ffi::HV_X86_GDT_LIMIT,
    }
}

/// Helper to query a sysctl string on macOS (used by diagnostics).
pub fn sysctl_string(name: &CStr) -> Option<String> {
    let mut size: usize = 0;
    // SAFETY: `name` is a valid C string and `size` is a valid stack pointer.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: `buf` has `size` bytes allocated and `size` is a valid pointer.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    CStr::from_bytes_until_nul(&buf)
        .ok()
        .map(|s| s.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap2ctrl_respects_allowed_masks() {
        // Low 32 bits = must-be-1 (0x01), High 32 bits = allowed-1 (0x0f)
        let cap = (0x0f_u64 << 32) | 0x01_u64;
        assert_eq!(cap2ctrl(cap, 0x02), 0x03);
        assert_eq!(cap2ctrl(cap, 0xff), 0x0f);
    }

    #[test]
    fn register_mapping_matches_hvf_ids() {
        assert_eq!(map_reg(Reg::Rip), ffi::HV_X86_RIP);
        assert_eq!(map_reg(Reg::Rax), ffi::HV_X86_RAX);
        assert_eq!(map_reg(Reg::Cr0), ffi::HV_X86_CR0);
        assert_eq!(map_reg(Reg::Cr3), ffi::HV_X86_CR3);
    }
}
