//! CPUID, MSR, Control Register, and MMIO instruction emulation helpers.

use std::collections::HashMap;

use amulator_devices::Bus;
use amulator_hv::{Reg, Vcpu};
use tracing::debug;

use crate::error::{Result, VmmError};
use crate::memory::GuestMemory;

pub fn host_tsc_hz() -> u64 {
    static HZ: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *HZ.get_or_init(|| {
        #[cfg(target_os = "macos")]
        {
            let mut freq: u64 = 0;
            let mut size = std::mem::size_of::<u64>();
            // SAFETY: `hw.cpufrequency` is a static C string and `freq`/`size` point to stack storage.
            let rc = unsafe {
                libc::sysctlbyname(
                    c"hw.cpufrequency".as_ptr(),
                    (&raw mut freq).cast(),
                    &raw mut size,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if rc == 0 && freq >= 100_000_000 {
                return freq;
            }
        }
        2_000_000_000
    })
}

fn host_tsc_mhz() -> u32 {
    (host_tsc_hz() / 1_000_000) as u32
}

/// Emulates `CPUID` with a safe, filtered x86_64 feature set (hypervisor bit cleared).
pub fn handle_cpuid<V: Vcpu>(
    vcpu: &mut V,
    leaf: u32,
    _subleaf: u32,
    vcpu_id: u8,
    num_cpus: u8,
) -> Result<()> {
    let (eax, ebx, ecx, edx): (u32, u32, u32, u32) = match leaf {
        0x0000_0000 => (0x0000_0016, 0x756e_6547, 0x6c65_746e, 0x4965_6e69), // GenuineIntel
        0x0000_0001 => {
            // Family 6, Model 85, Stepping 4; logical CPUs & initial APIC ID
            let eax = 0x0005_0654;
            let cpus = u32::from(num_cpus.max(1));
            let ebx = (u32::from(vcpu_id) << 24) | (cpus << 16) | 0x0800;
            // ECX: SSE3(0) | SSSE3(9) | SSE4.1(19) | SSE4.2(20) | POPCNT(23) | TSC-Deadline(24) | AES(25)
            // Explicitly omit VMX(5), X2APIC(21), HYPERVISOR(31).
            let ecx =
                (1 << 0) | (1 << 9) | (1 << 19) | (1 << 20) | (1 << 23) | (1 << 24) | (1 << 25);
            // EDX: FPU(0) | TSC(4) | MSR(5) | PAE(6) | CX8(8) | APIC(9) | SEP(11) |
            //      PGE(13) | CMOV(15) | PAT(16) | CLFSH(19) | MMX(23) | FXSR(24) | SSE(25) | SSE2(26)
            let mut edx = (1 << 0)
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
            if cpus > 1 {
                edx |= 1 << 28; // HTT
            }
            (eax, ebx, ecx, edx)
        }
        0x0000_0015 => {
            // TSC / Core Crystal Clock: 25 MHz * (2 * mhz / 25) / 2 = TSC Hz
            let mhz = host_tsc_mhz();
            (2, (mhz * 2) / 25, 25_000_000, 0)
        }
        0x0000_0016 => {
            let mhz = host_tsc_mhz();
            (mhz, mhz, 100, 0)
        }
        0x8000_0000 => (0x8000_0008, 0, 0, 0),
        0x8000_0001 => {
            // EDX: SYSCALL(11) | NX(20) | LM(29)
            let edx = (1 << 11) | (1 << 20) | (1 << 29);
            (0, 0, 0, edx)
        }
        0x8000_0002 => (0x6c75_6d41, 0x726f_7461, 0x3638_7820, 0x3436_5f20), // "Amulator x86_64 "
        0x8000_0003 => (0x0055_5043, 0, 0, 0),                               // "CPU\0"
        0x8000_0007 => (0, 0, 0, 1 << 8),                                    // Invariant TSC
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
        msrs.insert(0x0000_008b, 0x0200_005e << 32); // IA32_BIOS_SIGN_ID (microcode rev >= 0x2000014)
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
        if msr == 0x8b {
            return Ok(());
        }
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

/// Translates a guest virtual address (`gva`) to a guest physical address using `CR3`/`CR0`.
fn translate_gva(mem: &GuestMemory, cr3: u64, cr0: u64, gva: u64) -> Option<u64> {
    if (cr0 & (1 << 31)) == 0 {
        return Some(gva);
    }
    let addr_mask = 0x000f_ffff_ffff_f000u64;
    let pml4e = mem
        .read_u64((cr3 & addr_mask) + ((gva >> 39) & 0x1ff) * 8)
        .ok()?;
    if (pml4e & 1) == 0 {
        return None;
    }
    let pdpte = mem
        .read_u64((pml4e & addr_mask) + ((gva >> 30) & 0x1ff) * 8)
        .ok()?;
    if (pdpte & 1) == 0 {
        return None;
    }
    if (pdpte & 0x80) != 0 {
        // 1 GiB huge page
        return Some((pdpte & 0x000f_ffff_c000_0000) | (gva & 0x3fff_ffff));
    }
    let pde = mem
        .read_u64((pdpte & addr_mask) + ((gva >> 21) & 0x1ff) * 8)
        .ok()?;
    if (pde & 1) == 0 {
        return None;
    }
    if (pde & 0x80) != 0 {
        // 2 MiB huge page
        return Some((pde & 0x000f_ffff_ffe0_0000) | (gva & 0x1f_ffff));
    }
    let pte = mem
        .read_u64((pde & addr_mask) + ((gva >> 12) & 0x1ff) * 8)
        .ok()?;
    if (pte & 1) == 0 {
        return None;
    }
    Some((pte & addr_mask) | (gva & 0xfff))
}

/// Decodes and emulates x86 MMIO instructions (`MOV`, `MOVZX`, `STOS`, `XCHG`, `TEST`, `OR`, `AND`)
/// at `RIP` against `bus`.
pub fn emulate_mmio<V: Vcpu>(
    vcpu: &mut V,
    mem: &GuestMemory,
    bus: &Bus,
    gpa: u64,
    _is_write: bool,
) -> Result<()> {
    let rip_va = vcpu.read_reg(Reg::Rip)?;
    let cr3 = vcpu.read_reg(Reg::Cr3)?;
    let cr0 = vcpu.read_reg(Reg::Cr0)?;
    let rip = translate_gva(mem, cr3, cr0, rip_va).ok_or(VmmError::UnmappedGpa(gpa))?;
    let mut insn = [0u8; 15];
    let mut read_len = 0usize;
    if mem.read_bytes(rip, &mut insn).is_ok() {
        read_len = insn.len();
    } else {
        while read_len < insn.len()
            && mem
                .read_bytes(rip + read_len as u64, &mut insn[read_len..read_len + 1])
                .is_ok()
        {
            read_len += 1;
        }
    }
    if read_len == 0 {
        return Err(VmmError::UnmappedGpa(gpa));
    }

    let mut idx = 0usize;
    let mut rex_r = 0u8;
    let mut rex_b = 0u8;
    let mut op_size = 4u8;
    let mut rep = false;

    while idx < read_len {
        let b = insn[idx];
        if b == 0x66 {
            op_size = 2;
            idx += 1;
        } else if b == 0xf3 {
            rep = true;
            idx += 1;
        } else if (0x40..=0x4f).contains(&b) {
            rex_r = (b >> 2) & 1;
            rex_b = b & 1;
            idx += 1;
        } else {
            break;
        }
    }

    if idx >= read_len {
        return Err(VmmError::UnmappedGpa(gpa));
    }
    let opcode = insn[idx];
    idx += 1;

    // Handle string STOS (0xAA / 0xAB) before ModRM instructions.
    if opcode == 0xaa || opcode == 0xab {
        let size = if opcode == 0xaa { 1 } else { op_size };
        let val = vcpu.read_reg(Reg::Rax)? as u32;
        if !bus.mmio_write(gpa, size, val) {
            return Err(VmmError::UnmappedGpa(gpa));
        }
        let rdi = vcpu.read_reg(Reg::Rdi)?;
        let df = (vcpu.read_reg(Reg::Rflags)? & (1 << 10)) != 0;
        let step = u64::from(size);
        vcpu.write_reg(
            Reg::Rdi,
            if df {
                rdi.wrapping_sub(step)
            } else {
                rdi.wrapping_add(step)
            },
        )?;
        if rep {
            let rcx = vcpu.read_reg(Reg::Rcx)?;
            let next_rcx = rcx.saturating_sub(1);
            vcpu.write_reg(Reg::Rcx, next_rcx)?;
            if next_rcx > 0 {
                return Ok(());
            }
        }
        vcpu.advance_rip(idx as u64)?;
        return Ok(());
    }

    // Two-byte opcode prefix (0x0F): MOVZX (0xB6 / 0xB7)
    if opcode == 0x0f {
        if idx + 2 > read_len {
            return Err(VmmError::UnmappedGpa(gpa));
        }
        let op2 = insn[idx];
        idx += 1;
        let modrm = insn[idx];
        idx += 1;
        idx = skip_modrm_addr(&insn[..read_len], idx, modrm, rex_b)?;
        let reg_field = ((modrm >> 3) & 7) | (rex_r << 3);
        let src_size = match op2 {
            0xb6 => 1,
            0xb7 => 2,
            _ => return Err(VmmError::UnmappedGpa(gpa)),
        };
        let raw = bus
            .mmio_read(gpa, src_size)
            .ok_or(VmmError::UnmappedGpa(gpa))?;
        let masked = if src_size == 1 {
            raw & 0xff
        } else {
            raw & 0xffff
        };
        vcpu.write_reg(gpr_from_index(reg_field), u64::from(masked))?;
        vcpu.advance_rip(idx as u64)?;
        return Ok(());
    }

    if idx >= read_len {
        return Err(VmmError::UnmappedGpa(gpa));
    }
    let modrm = insn[idx];
    idx += 1;
    let reg_field = ((modrm >> 3) & 7) | (rex_r << 3);
    idx = skip_modrm_addr(&insn[..read_len], idx, modrm, rex_b)?;

    match opcode {
        // MOV r/m8, r8 (0x88) | MOV r/m32, r32 (0x89)
        0x88 | 0x89 => {
            let size = if opcode == 0x88 { 1 } else { op_size };
            let val = vcpu.read_reg(gpr_from_index(reg_field))? as u32;
            if !bus.mmio_write(gpa, size, val) {
                return Err(VmmError::UnmappedGpa(gpa));
            }
        }
        // MOV r8, r/m8 (0x8A) | MOV r32, r/m32 (0x8B)
        0x8a | 0x8b => {
            let size = if opcode == 0x8a { 1 } else { op_size };
            let val = bus.mmio_read(gpa, size).ok_or(VmmError::UnmappedGpa(gpa))?;
            vcpu.write_reg(gpr_from_index(reg_field), u64::from(val))?;
        }
        // MOV r/m8, imm8 (0xC6)
        0xc6 if idx < read_len => {
            let imm = u32::from(insn[idx]);
            idx += 1;
            if !bus.mmio_write(gpa, 1, imm) {
                return Err(VmmError::UnmappedGpa(gpa));
            }
        }
        // MOV r/m32, imm32 (0xC7)
        0xc7 if idx + 4 <= read_len => {
            let imm = u32::from_le_bytes(insn[idx..idx + 4].try_into().unwrap());
            idx += 4;
            if !bus.mmio_write(gpa, op_size, imm) {
                return Err(VmmError::UnmappedGpa(gpa));
            }
        }
        // XCHG r/m8, r8 (0x86) | XCHG r/m32, r32 (0x87)
        0x86 | 0x87 => {
            let size = if opcode == 0x86 { 1 } else { op_size };
            let old_mem = bus.mmio_read(gpa, size).ok_or(VmmError::UnmappedGpa(gpa))?;
            let reg_val = vcpu.read_reg(gpr_from_index(reg_field))? as u32;
            if !bus.mmio_write(gpa, size, reg_val) {
                return Err(VmmError::UnmappedGpa(gpa));
            }
            vcpu.write_reg(gpr_from_index(reg_field), u64::from(old_mem))?;
        }
        // TEST r/m, r (0x84 / 0x85)
        0x84 | 0x85 => {
            let size = if opcode == 0x84 { 1 } else { op_size };
            let mem_val = bus.mmio_read(gpa, size).ok_or(VmmError::UnmappedGpa(gpa))?;
            let reg_val = vcpu.read_reg(gpr_from_index(reg_field))? as u32;
            update_logic_flags(vcpu, mem_val & reg_val, size)?;
        }
        // OR r/m, r (0x08 / 0x09) | AND r/m, r (0x20 / 0x21)
        0x08 | 0x09 | 0x20 | 0x21 => {
            let size = if opcode == 0x08 || opcode == 0x20 {
                1
            } else {
                op_size
            };
            let mem_val = bus.mmio_read(gpa, size).ok_or(VmmError::UnmappedGpa(gpa))?;
            let reg_val = vcpu.read_reg(gpr_from_index(reg_field))? as u32;
            let res = if opcode == 0x08 || opcode == 0x09 {
                mem_val | reg_val
            } else {
                mem_val & reg_val
            };
            if !bus.mmio_write(gpa, size, res) {
                return Err(VmmError::UnmappedGpa(gpa));
            }
            update_logic_flags(vcpu, res, size)?;
        }
        // OR r, r/m (0x0A / 0x0B) | AND r, r/m (0x22 / 0x23)
        0x0a | 0x0b | 0x22 | 0x23 => {
            let size = if opcode == 0x0a || opcode == 0x22 {
                1
            } else {
                op_size
            };
            let mem_val = bus.mmio_read(gpa, size).ok_or(VmmError::UnmappedGpa(gpa))?;
            let reg_val = vcpu.read_reg(gpr_from_index(reg_field))? as u32;
            let res = if opcode == 0x0a || opcode == 0x0b {
                reg_val | mem_val
            } else {
                reg_val & mem_val
            };
            vcpu.write_reg(gpr_from_index(reg_field), u64::from(res))?;
            update_logic_flags(vcpu, res, size)?;
        }
        // Group 1/3 immediate: 0x80 / 0x81 / 0x83 / 0xF6 / 0xF7
        0x80 | 0x81 | 0x83 | 0xf6 | 0xf7 => {
            let subop = (modrm >> 3) & 7;
            let size = if opcode == 0x80 || opcode == 0xf6 {
                1
            } else {
                op_size
            };
            let imm: u32 = match opcode {
                0x80 | 0xf6 if idx < read_len => {
                    let v = u32::from(insn[idx]);
                    idx += 1;
                    v
                }
                0x83 if idx < read_len => {
                    let v = i32::from(insn[idx] as i8) as u32;
                    idx += 1;
                    v
                }
                0x81 | 0xf7 if idx + 4 <= read_len => {
                    let v = u32::from_le_bytes(insn[idx..idx + 4].try_into().unwrap());
                    idx += 4;
                    v
                }
                _ => return Err(VmmError::UnmappedGpa(gpa)),
            };
            let mem_val = bus.mmio_read(gpa, size).ok_or(VmmError::UnmappedGpa(gpa))?;
            match (opcode, subop) {
                (0xf6 | 0xf7, 0) => {
                    update_logic_flags(vcpu, mem_val & imm, size)?;
                }
                (0x80 | 0x81 | 0x83, 1) => {
                    let res = mem_val | imm;
                    if !bus.mmio_write(gpa, size, res) {
                        return Err(VmmError::UnmappedGpa(gpa));
                    }
                    update_logic_flags(vcpu, res, size)?;
                }
                (0x80 | 0x81 | 0x83, 4) => {
                    let res = mem_val & imm;
                    if !bus.mmio_write(gpa, size, res) {
                        return Err(VmmError::UnmappedGpa(gpa));
                    }
                    update_logic_flags(vcpu, res, size)?;
                }
                _ => return Err(VmmError::UnmappedGpa(gpa)),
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

fn skip_modrm_addr(insn: &[u8], mut idx: usize, modrm: u8, rex_b: u8) -> Result<usize> {
    let mod_bits = (modrm >> 6) & 3;
    let rm_field = (modrm & 7) | (rex_b << 3);
    let mut sib_base_disp32 = false;
    if mod_bits != 3 && (rm_field & 7) == 4 {
        if idx >= insn.len() {
            return Err(VmmError::InvalidKernel("truncated MMIO SIB byte"));
        }
        let sib = insn[idx];
        idx += 1;
        if mod_bits == 0 && (sib & 7) == 5 {
            sib_base_disp32 = true;
        }
    }
    match mod_bits {
        0 if (rm_field & 7) == 5 || sib_base_disp32 => idx += 4,
        1 => idx += 1,
        2 => idx += 4,
        _ => {}
    }
    if idx > insn.len() {
        return Err(VmmError::InvalidKernel("truncated MMIO instruction"));
    }
    Ok(idx)
}

fn update_logic_flags<V: Vcpu>(vcpu: &mut V, val: u32, size: u8) -> Result<()> {
    let mask = match size {
        1 => 0xffu32,
        2 => 0xffffu32,
        _ => 0xffff_ffffu32,
    };
    let sign_bit = match size {
        1 => 0x80u32,
        2 => 0x8000u32,
        _ => 0x8000_0000u32,
    };
    let v = val & mask;
    let mut rflags = vcpu.read_reg(Reg::Rflags)?;
    // Clear CF(0), PF(2), ZF(6), SF(7), OF(11)
    rflags &= !((1 << 0) | (1 << 2) | (1 << 6) | (1 << 7) | (1 << 11));
    if v == 0 {
        rflags |= 1 << 6; // ZF
    }
    if (v & sign_bit) != 0 {
        rflags |= 1 << 7; // SF
    }
    if (v as u8).count_ones().is_multiple_of(2) {
        rflags |= 1 << 2; // PF
    }
    vcpu.write_reg(Reg::Rflags, rflags)?;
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use amulator_devices::Device;
    use amulator_hv::{HvError, Segment, SegmentReg, VmExit};

    use super::*;

    struct MockVcpu {
        regs: [u64; 16],
        rip: u64,
        rflags: u64,
    }

    impl MockVcpu {
        fn new(rip: u64) -> Self {
            Self {
                regs: [0; 16],
                rip,
                rflags: 0x2,
            }
        }
    }

    impl Vcpu for MockVcpu {
        fn run(&mut self) -> amulator_hv::Result<VmExit> {
            Err(HvError::Unsupported)
        }
        fn read_reg(&self, reg: Reg) -> amulator_hv::Result<u64> {
            Ok(match reg {
                Reg::Rip => self.rip,
                Reg::Rflags => self.rflags,
                Reg::Rax => self.regs[0],
                Reg::Rcx => self.regs[1],
                Reg::Rdx => self.regs[2],
                Reg::Rbx => self.regs[3],
                Reg::Rsp => self.regs[4],
                Reg::Rbp => self.regs[5],
                Reg::Rsi => self.regs[6],
                Reg::Rdi => self.regs[7],
                _ => 0,
            })
        }
        fn write_reg(&mut self, reg: Reg, val: u64) -> amulator_hv::Result<()> {
            match reg {
                Reg::Rip => self.rip = val,
                Reg::Rflags => self.rflags = val,
                Reg::Rax => self.regs[0] = val,
                Reg::Rcx => self.regs[1] = val,
                Reg::Rdx => self.regs[2] = val,
                Reg::Rbx => self.regs[3] = val,
                Reg::Rsp => self.regs[4] = val,
                Reg::Rbp => self.regs[5] = val,
                Reg::Rsi => self.regs[6] = val,
                Reg::Rdi => self.regs[7] = val,
                _ => {}
            }
            Ok(())
        }
        fn set_segment(&mut self, _seg: Segment, _val: SegmentReg) -> amulator_hv::Result<()> {
            Ok(())
        }
        fn configure_real_mode(&mut self) -> amulator_hv::Result<()> {
            Ok(())
        }
        fn configure_protected_mode(&mut self, _: u64, _: u16) -> amulator_hv::Result<()> {
            Ok(())
        }
        fn read_efer(&self) -> amulator_hv::Result<u64> {
            Ok(0)
        }
        fn write_efer(&mut self, _: u64) -> amulator_hv::Result<()> {
            Ok(())
        }
        fn inject_irq(&mut self, _: u8) -> amulator_hv::Result<()> {
            Ok(())
        }
        fn set_irq_window_exit(&mut self, _: bool) -> amulator_hv::Result<()> {
            Ok(())
        }
        fn interrupt_handle(&self) -> std::sync::Arc<dyn amulator_hv::VcpuInterruptHandle> {
            struct Noop;
            impl amulator_hv::VcpuInterruptHandle for Noop {
                fn interrupt(&self) {}
            }
            std::sync::Arc::new(Noop)
        }
        fn is_interrupt_window_open(&self) -> amulator_hv::Result<bool> {
            Ok(false)
        }
        fn save_state(&self) -> amulator_hv::Result<amulator_hv::VcpuSnapshot> {
            unimplemented!()
        }
        fn restore_state(&mut self, _: &amulator_hv::VcpuSnapshot) -> amulator_hv::Result<()> {
            unimplemented!()
        }
        fn read_guest_tsc(&self) -> amulator_hv::Result<u64> {
            Ok(0)
        }
    }

    struct MockMmio(u32);
    impl Device for MockMmio {
        fn mmio_read(&mut self, _addr: u64, _size: u8) -> u32 {
            self.0
        }
        fn mmio_write(&mut self, _addr: u64, _size: u8, val: u32) {
            self.0 = val;
        }
    }

    #[test]
    fn mmio_decoder_handles_mov_movzx_xchg_test_or_and_stos() {
        let mut mem = GuestMemory::new(4096).unwrap();
        let dev = Arc::new(Mutex::new(MockMmio(0x1234_5678)));
        let mut bus = Bus::new();
        bus.register_mmio(0xfee0_0000, 0x1000, dev.clone());

        // 1. movzx eax, byte ptr [rbx] -> 0x0f 0xb6 0x03
        mem.write_bytes(0x100, &[0x0f, 0xb6, 0x03]).unwrap();
        let mut vcpu = MockVcpu::new(0x100);
        emulate_mmio(&mut vcpu, &mem, &bus, 0xfee0_0020, false).unwrap();
        assert_eq!(vcpu.read_reg(Reg::Rax).unwrap(), 0x78);
        assert_eq!(vcpu.read_reg(Reg::Rip).unwrap(), 0x103);

        // 2. xchg [rbx], eax -> 0x87 0x03
        mem.write_bytes(0x200, &[0x87, 0x03]).unwrap();
        vcpu.write_reg(Reg::Rip, 0x200).unwrap();
        vcpu.write_reg(Reg::Rax, 0x0000_00ff).unwrap();
        emulate_mmio(&mut vcpu, &mem, &bus, 0xfee0_0020, true).unwrap();
        assert_eq!(vcpu.read_reg(Reg::Rax).unwrap(), 0x1234_5678);
        assert_eq!(dev.lock().unwrap().0, 0xff);

        // 3. or dword ptr [rbx], 0x100 -> 0x81 0x0b 0x00 0x01 0x00 0x00
        mem.write_bytes(0x300, &[0x81, 0x0b, 0x00, 0x01, 0x00, 0x00])
            .unwrap();
        vcpu.write_reg(Reg::Rip, 0x300).unwrap();
        emulate_mmio(&mut vcpu, &mem, &bus, 0xfee0_0020, true).unwrap();
        assert_eq!(dev.lock().unwrap().0, 0x1ff);

        // 4. test dword ptr [rbx], 0x200 -> 0xf7 0x03 0x00 0x02 0x00 0x00 (sets ZF)
        mem.write_bytes(0x400, &[0xf7, 0x03, 0x00, 0x02, 0x00, 0x00])
            .unwrap();
        vcpu.write_reg(Reg::Rip, 0x400).unwrap();
        emulate_mmio(&mut vcpu, &mem, &bus, 0xfee0_0020, false).unwrap();
        assert_ne!(vcpu.read_reg(Reg::Rflags).unwrap() & (1 << 6), 0);

        // 5. stosd -> 0xab
        mem.write_bytes(0x500, &[0xab]).unwrap();
        vcpu.write_reg(Reg::Rip, 0x500).unwrap();
        vcpu.write_reg(Reg::Rax, 0xdead_beef).unwrap();
        vcpu.write_reg(Reg::Rdi, 0xfee0_00b0).unwrap();
        emulate_mmio(&mut vcpu, &mem, &bus, 0xfee0_00b0, true).unwrap();
        assert_eq!(dev.lock().unwrap().0, 0xdead_beef);
        assert_eq!(vcpu.read_reg(Reg::Rdi).unwrap(), 0xfee0_00b4);
    }
}
