//! CPUID, MSR, Control Register, and MMIO instruction emulation helpers.

use std::collections::HashMap;

use amulator_devices::Bus;
use amulator_hv::{Reg, Vcpu};
use tracing::debug;

use crate::error::{Result, VmmError};
use crate::memory::GuestMemory;

/// Emulates `CPUID` with a safe, filtered x86_64 feature set (hypervisor bit cleared).
pub fn handle_cpuid<V: Vcpu>(vcpu: &mut V, leaf: u32, _subleaf: u32) -> Result<()> {
    let (eax, ebx, ecx, edx): (u32, u32, u32, u32) = match leaf {
        0x0000_0000 => (0x0000_000d, 0x756e_6547, 0x6c65_746e, 0x4965_6e69), // GenuineIntel
        0x0000_0001 => {
            // Family 6, Model 85, Stepping 4; 1 logical CPU, APIC ID 0
            let eax = 0x0005_0654;
            let ebx = 0x0001_0800;
            // ECX: SSE3(0) | SSSE3(9) | SSE4.1(19) | SSE4.2(20) | POPCNT(23) | AES(25)
            // Explicitly omit VMX(5), X2APIC(21), HYPERVISOR(31).
            let ecx = (1 << 0) | (1 << 9) | (1 << 19) | (1 << 20) | (1 << 23) | (1 << 25);
            // EDX: FPU(0) | TSC(4) | MSR(5) | PAE(6) | CX8(8) | APIC(9) | SEP(11) |
            //      PGE(13) | CMOV(15) | PAT(16) | CLFSH(19) | MMX(23) | FXSR(24) | SSE(25) | SSE2(26)
            let edx = (1 << 0)
                | (1 << 4)
                | (1 << 5)
                | (1 << 6)
                | (1 << 8)
                | (1 << 9)
                | (1 << 11)
                | (1 << 13)
                | (1 << 15)
                | (1 << 16)
                | (1 << 19)
                | (1 << 23)
                | (1 << 24)
                | (1 << 25)
                | (1 << 26);
            (eax, ebx, ecx, edx)
        }
        0x8000_0000 => (0x8000_0008, 0, 0, 0),
        0x8000_0001 => {
            // EDX: SYSCALL(11) | NX(20) | RDTSCP(27) | LM(29)
            let edx = (1 << 11) | (1 << 20) | (1 << 27) | (1 << 29);
            (0, 0, 0, edx)
        }
        0x8000_0002 => (0x6c75_6d41, 0x726f_7461, 0x3638_7820, 0x3436_5f20), // "Amulator x86_64 "
        0x8000_0003 => (0x0055_5043, 0, 0, 0),                               // "CPU\0"
        0x8000_0008 => (0x0000_3027, 0, 0, 0), // 39-bit phys, 48-bit virt
        _ => (0, 0, 0, 0),
    };

    vcpu.write_reg(Reg::Rax, u64::from(eax))?;
    vcpu.write_reg(Reg::Rbx, u64::from(ebx))?;
    vcpu.write_reg(Reg::Rcx, u64::from(ecx))?;
    vcpu.write_reg(Reg::Rdx, u64::from(edx))?;
    Ok(())
}

/// Guest MSR state table for `RDMSR` / `WRMSR` emulation.
pub struct MsrState {
    msrs: HashMap<u32, u64>,
}

impl Default for MsrState {
    fn default() -> Self {
        let mut msrs = HashMap::new();
        msrs.insert(0x0000_001b, 0xfee0_0900); // IA32_APIC_BASE (BSP | Enable)
        msrs.insert(0x0000_00fe, 0x0000_0508); // IA32_MTRRCAP
        msrs.insert(0x0000_01a0, 0x0000_0001); // IA32_MISC_ENABLE
        msrs.insert(0x0000_0277, 0x0007_0406_0007_0406); // IA32_PAT
        msrs.insert(0x0000_02ff, 0x0000_0c06); // IA32_MTRR_DEF_TYPE (WB)
        for id in [
            0x0000_0010, // TSC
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
        ] {
            msrs.insert(id, 0);
        }
        Self { msrs }
    }
}

impl MsrState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn read<V: Vcpu>(&self, vcpu: &V, msr: u32) -> Result<u64> {
        if msr == 0xc000_0080 {
            return Ok(vcpu.read_efer()?);
        }
        if let Some(&val) = self.msrs.get(&msr) {
            return Ok(val);
        }
        debug!(msr = format_args!("{msr:#x}"), "RDMSR unknown MSR -> 0");
        Ok(0)
    }

    pub fn write<V: Vcpu>(&mut self, vcpu: &mut V, msr: u32, val: u64) -> Result<()> {
        if msr == 0xc000_0080 {
            vcpu.write_efer(val)?;
            return Ok(());
        }
        if let Some(slot) = self.msrs.get_mut(&msr) {
            *slot = val;
        } else {
            debug!(
                msr = format_args!("{msr:#x}"),
                val = format_args!("{val:#x}"),
                "WRMSR unknown MSR (ignored)"
            );
        }
        Ok(())
    }
}

pub fn handle_cr_access<V: Vcpu>(vcpu: &mut V, cr: u8, is_write: bool, gpr: u8) -> Result<()> {
    let reg = gpr_from_index(gpr);
    let cr_reg = match cr {
        0 => Reg::Cr0,
        3 => Reg::Cr3,
        4 => Reg::Cr4,
        8 => {
            if !is_write {
                vcpu.write_reg(reg, 0)?;
            }
            return Ok(());
        }
        _ => {
            debug!(cr, is_write, "unhandled CR access");
            return Ok(());
        }
    };

    if is_write {
        let val = vcpu.read_reg(reg)?;
        vcpu.write_reg(cr_reg, val)?;
    } else {
        let val = vcpu.read_reg(cr_reg)?;
        vcpu.write_reg(reg, val)?;
    }
    Ok(())
}

/// Decodes and emulates a simple x86 `MOV` MMIO access at `RIP` against `bus`.
pub fn emulate_mmio<V: Vcpu>(
    vcpu: &mut V,
    mem: &GuestMemory,
    bus: &Bus,
    gpa: u64,
    is_write: bool,
) -> Result<()> {
    let rip = vcpu.read_reg(Reg::Rip)?;
    let mut insn = [0u8; 15];
    // Read up to 15 bytes from guest RAM at RIP (identity-mapped or low-mem kernel).
    let read_len = insn.len().min(mem.size().saturating_sub(rip as usize));
    if read_len == 0 {
        return Err(VmmError::UnmappedGpa(gpa));
    }
    mem.read_bytes(rip, &mut insn[..read_len])?;

    let mut idx = 0usize;
    let mut rex_r = 0u8;
    let mut rex_b = 0u8;
    let mut op_size = 4u8;

    while idx < read_len {
        let b = insn[idx];
        if b == 0x66 {
            op_size = 2;
            idx += 1;
        } else if (0x40..=0x4f).contains(&b) {
            rex_r = (b >> 2) & 1;
            rex_b = b & 1;
            idx += 1;
        } else {
            break;
        }
    }

    if idx + 2 > read_len {
        return Err(VmmError::UnmappedGpa(gpa));
    }
    let opcode = insn[idx];
    idx += 1;
    let modrm = insn[idx];
    idx += 1;

    let mod_bits = (modrm >> 6) & 3;
    let reg_field = ((modrm >> 3) & 7) | (rex_r << 3);
    let rm_field = (modrm & 7) | (rex_b << 3);

    // Account for SIB + displacement to determine instruction length
    if mod_bits != 3 && (rm_field & 7) == 4 {
        idx += 1; // SIB byte
    }
    match mod_bits {
        0 if (rm_field & 7) == 5 => idx += 4, // disp32 / RIP-rel
        1 => idx += 1,                        // disp8
        2 => idx += 4,                        // disp32
        _ => {}
    }

    match opcode {
        // MOV r/m8, r8 (0x88) | MOV r/m32, r32 (0x89)
        0x88 | 0x89 if is_write => {
            let size = if opcode == 0x88 { 1 } else { op_size };
            let val = vcpu.read_reg(gpr_from_index(reg_field))? as u32;
            if !bus.mmio_write(gpa, size, val) {
                return Err(VmmError::UnmappedGpa(gpa));
            }
        }
        // MOV r8, r/m8 (0x8a) | MOV r32, r/m32 (0x8b)
        0x8a | 0x8b if !is_write => {
            let size = if opcode == 0x8a { 1 } else { op_size };
            let val = bus.mmio_read(gpa, size).ok_or(VmmError::UnmappedGpa(gpa))?;
            vcpu.write_reg(gpr_from_index(reg_field), u64::from(val))?;
        }
        // MOV r/m32, imm32 (0xc7)
        0xc7 if is_write && idx + 4 <= read_len => {
            let imm = u32::from_le_bytes(insn[idx..idx + 4].try_into().unwrap());
            idx += 4;
            if !bus.mmio_write(gpa, op_size, imm) {
                return Err(VmmError::UnmappedGpa(gpa));
            }
        }
        _ => {
            debug!(
                opcode = format_args!("{opcode:#x}"),
                gpa = format_args!("{gpa:#x}"),
                "unsupported MMIO instruction"
            );
            return Err(VmmError::UnmappedGpa(gpa));
        }
    }

    vcpu.advance_rip(idx as u64)?;
    Ok(())
}

const fn gpr_from_index(idx: u8) -> Reg {
    match idx & 0xf {
        0 => Reg::Rax,
        1 => Reg::Rcx,
        2 => Reg::Rdx,
        3 => Reg::Rbx,
        4 => Reg::Rsp,
        5 => Reg::Rbp,
        6 => Reg::Rsi,
        7 => Reg::Rdi,
        8 => Reg::R8,
        9 => Reg::R9,
        10 => Reg::R10,
        11 => Reg::R11,
        12 => Reg::R12,
        13 => Reg::R13,
        14 => Reg::R14,
        _ => Reg::R15,
    }
}
