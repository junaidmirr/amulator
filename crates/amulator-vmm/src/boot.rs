//! Linux x86_64 bzImage loader, `boot_params` builder, E820 map, and 64-bit trampoline.

use crate::error::{Result, VmmError};
use crate::memory::GuestMemory;

pub const PML4_ADDR: u64 = 0x2000;
const PDPT_ADDR: u64 = 0x3000;
const PD_ADDR: u64 = 0x4000;
pub const GDT_ADDR: u64 = 0x5000;
pub const GDT_LIMIT: u16 = 0x27;
pub const TRAMPOLINE_ADDR: u64 = 0x6000;
pub const BOOT_PARAMS_ADDR: u64 = 0x7000;
pub const CMDLINE_ADDR: u64 = 0x2_0000;
pub const DEFAULT_KERNEL_ADDR: u64 = 0x10_0000;
pub const KERNEL_64_OFFSET: u64 = 0x200;

const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;

const BOOT_FLAG_OFFSET: usize = 0x1fe;
const HDR_MAGIC_OFFSET: usize = 0x202;
const VERSION_OFFSET: usize = 0x206;
const TYPE_OF_LOADER_OFFSET: usize = 0x210;
const LOADFLAGS_OFFSET: usize = 0x211;
const CODE32_START_OFFSET: usize = 0x214;
const RAMDISK_IMAGE_OFFSET: usize = 0x218;
const RAMDISK_SIZE_OFFSET: usize = 0x21c;
const CMD_LINE_PTR_OFFSET: usize = 0x228;
const E820_ENTRIES_OFFSET: usize = 0x1e8;
const E820_TABLE_OFFSET: usize = 0x2d0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct E820Entry {
    pub addr: u64,
    pub size: u64,
    pub kind: u32,
}

/// Builds the standard PC E820 memory map for `ram_size` bytes of guest RAM.
pub fn build_e820(ram_size: u64) -> Vec<E820Entry> {
    let mut entries = Vec::new();
    let low_ram = ram_size.min(0x9_fc00);
    if low_ram > 0 {
        entries.push(E820Entry {
            addr: 0,
            size: low_ram,
            kind: E820_RAM,
        });
    }
    if ram_size > 0x9_fc00 {
        entries.push(E820Entry {
            addr: 0x9_fc00,
            size: 0x10_0000 - 0x9_fc00,
            kind: E820_RESERVED,
        });
    }
    if ram_size > 0x10_0000 {
        let hole_start = 0xc000_0000u64;
        let hole_end = 0x1_0000_0000u64;
        let low_high = ram_size.min(hole_start);
        entries.push(E820Entry {
            addr: 0x10_0000,
            size: low_high - 0x10_0000,
            kind: E820_RAM,
        });
        if ram_size > hole_start {
            entries.push(E820Entry {
                addr: hole_start,
                size: hole_end - hole_start,
                kind: E820_RESERVED,
            });
            entries.push(E820Entry {
                addr: hole_end,
                size: ram_size - hole_start,
                kind: E820_RAM,
            });
        }
    }
    entries
}

/// Writes a GDT at `GDT_ADDR` matching the Linux 32-bit boot protocol:
/// null (`0x00`), 64-bit code (`0x08` for test trampoline), `__BOOT_CS` (`0x10`),
/// `__BOOT_DS` (`0x18`), and TSS (`0x20`).
pub fn setup_gdt(mem: &mut GuestMemory) -> Result<()> {
    mem.write_u64(GDT_ADDR, 0)?;
    mem.write_u64(GDT_ADDR + 0x08, 0x00af_9a00_0000_ffff)?;
    mem.write_u64(GDT_ADDR + 0x10, 0x00cf_9a00_0000_ffff)?;
    mem.write_u64(GDT_ADDR + 0x18, 0x00cf_9200_0000_ffff)?;
    mem.write_u64(GDT_ADDR + 0x20, 0x0000_8900_0000_ffff)?;
    Ok(())
}

/// Writes 4-level identity-mapped 2 MiB page tables covering up to 1 GiB at `PML4_ADDR`.
pub fn setup_long_mode_page_tables(mem: &mut GuestMemory, ram_size: u64) -> Result<()> {
    mem.write_u64(PML4_ADDR, PDPT_ADDR | 0x3)?;
    mem.write_u64(PDPT_ADDR, PD_ADDR | 0x3)?;
    let num_2m_pages = ram_size.div_ceil(2 * 1024 * 1024).min(512);
    for i in 0..num_2m_pages {
        let phys = i * 2 * 1024 * 1024;
        mem.write_u64(PD_ADDR + i * 8, phys | 0x83)?;
    }
    Ok(())
}

/// Builds a 32-bit -> 64-bit trampoline at `TRAMPOLINE_ADDR` that enables PAE + EFER.LME + PG,
/// loads `RSI = rsi_val`, and jumps to `entry_64` in 64-bit long mode.
pub fn write_long_mode_trampoline(
    mem: &mut GuestMemory,
    entry_64: u64,
    rsi_val: u64,
) -> Result<()> {
    let mut code = vec![
        // Pre-fault EPT entries for PML4, PDPT, PD, GDT, and entry_64 before enabling PG
        0xa1, 0x00, 0x20, 0x00, 0x00, // mov eax, [0x2000]
        0xa1, 0x00, 0x30, 0x00, 0x00, // mov eax, [0x3000]
        0xa1, 0x00, 0x40, 0x00, 0x00, // mov eax, [0x4000]
        0xa1, 0x00, 0x50, 0x00, 0x00, // mov eax, [0x5000]
    ];
    code.push(0xa1); // mov eax, [entry_64 as u32]
    code.extend_from_slice(&(entry_64 as u32).to_le_bytes());
    if rsi_val != 0 {
        code.push(0xa1); // mov eax, [rsi_val as u32]
        code.extend_from_slice(&(rsi_val as u32).to_le_bytes());
    }
    code.extend_from_slice(&[
        0x0f, 0x20, 0xe0, // mov eax, cr4
        0x83, 0xc8, 0x20, // or eax, 0x20 (PAE)
        0x0f, 0x22, 0xe0, // mov cr4, eax
        0xb9, 0x80, 0x00, 0x00, 0xc0, // mov ecx, 0xc0000080 (IA32_EFER)
        0x0f, 0x32, // rdmsr
        0x0d, 0x00, 0x01, 0x00, 0x00, // or eax, 0x100 (LME)
        0x0f, 0x30, // wrmsr
        0x0f, 0x20, 0xc0, // mov eax, cr0
        0x0d, 0x00, 0x00, 0x00, 0x80, // or eax, 0x80000000 (PG)
        0x0f, 0x22, 0xc0, // mov cr0, eax
        0xea, // far jmp 0x08:<target32>
    ]);
    let target64_addr = (TRAMPOLINE_ADDR as u32) + (code.len() as u32) + 6;
    code.extend_from_slice(&target64_addr.to_le_bytes());
    code.extend_from_slice(&0x0008u16.to_le_bytes());

    // 64-bit landing pad:
    code.extend_from_slice(&[0x48, 0xbe]); // mov rsi, imm64
    code.extend_from_slice(&rsi_val.to_le_bytes());
    code.extend_from_slice(&[0x48, 0xb8]); // mov rax, imm64
    code.extend_from_slice(&entry_64.to_le_bytes());
    code.extend_from_slice(&[0xff, 0xe0]); // jmp rax

    mem.write_bytes(TRAMPOLINE_ADDR, &code)
}

/// Loads a Linux `x86_64` `bzImage`, optional `initrd`, and `cmdline` into `mem`,
/// returning the 64-bit entry point (`startup_64`).
pub fn load_bzimage(
    mem: &mut GuestMemory,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
) -> Result<u64> {
    if kernel.len() < 0x260 {
        return Err(VmmError::InvalidKernel("bzImage too small"));
    }
    let boot_flag = u16::from_le_bytes([kernel[BOOT_FLAG_OFFSET], kernel[BOOT_FLAG_OFFSET + 1]]);
    if boot_flag != 0xaa55 {
        return Err(VmmError::InvalidKernel("missing 0xaa55 boot signature"));
    }
    let magic = u32::from_le_bytes(
        kernel[HDR_MAGIC_OFFSET..HDR_MAGIC_OFFSET + 4]
            .try_into()
            .unwrap(),
    );
    if magic != 0x5372_6448 {
        return Err(VmmError::InvalidKernel("missing HdrS magic"));
    }
    let version = u16::from_le_bytes([kernel[VERSION_OFFSET], kernel[VERSION_OFFSET + 1]]);
    if version < 0x0206 {
        return Err(VmmError::InvalidKernel("boot protocol < 2.06 unsupported"));
    }

    let setup_sects = if kernel[0x1f1] == 0 {
        4usize
    } else {
        usize::from(kernel[0x1f1])
    };
    let payload_offset = (setup_sects + 1) * 512;
    if payload_offset >= kernel.len() {
        return Err(VmmError::InvalidKernel("invalid setup_sects"));
    }

    let mut code32_start = u64::from(u32::from_le_bytes(
        kernel[CODE32_START_OFFSET..CODE32_START_OFFSET + 4]
            .try_into()
            .unwrap(),
    ));
    if code32_start == 0 {
        code32_start = DEFAULT_KERNEL_ADDR;
    }

    let payload = &kernel[payload_offset..];
    mem.write_bytes(code32_start, payload)?;

    // Command line
    let mut cmd_bytes = cmdline.as_bytes().to_vec();
    cmd_bytes.push(0);
    mem.write_bytes(CMDLINE_ADDR, &cmd_bytes)?;

    // Build boot_params (4096 bytes)
    let mut bp = [0u8; 4096];
    let hdr_end = 0x290usize.min(kernel.len());
    bp[0x1f1..hdr_end].copy_from_slice(&kernel[0x1f1..hdr_end]);

    bp[TYPE_OF_LOADER_OFFSET] = 0xff;
    bp[LOADFLAGS_OFFSET] |= 0x01; // LOADED_HIGH
    bp[CMD_LINE_PTR_OFFSET..CMD_LINE_PTR_OFFSET + 4]
        .copy_from_slice(&(CMDLINE_ADDR as u32).to_le_bytes());

    if let Some(rd) = initrd {
        // Place initrd well above the decompressed kernel (init_size); 128 MiB when RAM >= 192 MiB.
        let rd_addr = if mem.size() >= 192 * 1024 * 1024 {
            0x0800_0000u64
        } else if mem.size() >= 96 * 1024 * 1024 {
            0x0400_0000u64
        } else {
            (code32_start + (payload.len() as u64)).next_multiple_of(4096)
        };
        mem.write_bytes(rd_addr, rd)?;
        bp[RAMDISK_IMAGE_OFFSET..RAMDISK_IMAGE_OFFSET + 4]
            .copy_from_slice(&(rd_addr as u32).to_le_bytes());
        bp[RAMDISK_SIZE_OFFSET..RAMDISK_SIZE_OFFSET + 4]
            .copy_from_slice(&(rd.len() as u32).to_le_bytes());
    }

    let e820 = build_e820(mem.size() as u64);
    bp[E820_ENTRIES_OFFSET] = e820.len() as u8;
    for (i, entry) in e820.iter().enumerate() {
        let off = E820_TABLE_OFFSET + i * 20;
        bp[off..off + 8].copy_from_slice(&entry.addr.to_le_bytes());
        bp[off + 8..off + 16].copy_from_slice(&entry.size.to_le_bytes());
        bp[off + 16..off + 20].copy_from_slice(&entry.kind.to_le_bytes());
    }

    mem.write_bytes(BOOT_PARAMS_ADDR, &bp)?;
    Ok(code32_start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e820_splits_low_bios_and_high_ram() {
        let map = build_e820(128 * 1024 * 1024);
        assert_eq!(map.len(), 3);
        assert_eq!(
            map[0],
            E820Entry {
                addr: 0,
                size: 0x9_fc00,
                kind: E820_RAM
            }
        );
        assert_eq!(
            map[1],
            E820Entry {
                addr: 0x9_fc00,
                size: 0x10_0000 - 0x9_fc00,
                kind: E820_RESERVED
            }
        );
        assert_eq!(
            map[2],
            E820Entry {
                addr: 0x10_0000,
                size: 128 * 1024 * 1024 - 0x10_0000,
                kind: E820_RAM
            }
        );
    }

    #[test]
    fn load_bzimage_populates_boot_params_and_initrd() {
        let mut mem = GuestMemory::new(4 * 1024 * 1024).unwrap();
        let mut img = vec![0u8; 512 * 5 + 64];
        img[0x1f1] = 4; // 4 setup sectors -> payload at 5 * 512 = 2560
        img[BOOT_FLAG_OFFSET..BOOT_FLAG_OFFSET + 2].copy_from_slice(&0xaa55u16.to_le_bytes());
        img[HDR_MAGIC_OFFSET..HDR_MAGIC_OFFSET + 4].copy_from_slice(&0x5372_6448u32.to_le_bytes());
        img[VERSION_OFFSET..VERSION_OFFSET + 2].copy_from_slice(&0x020fu16.to_le_bytes());
        img[CODE32_START_OFFSET..CODE32_START_OFFSET + 4]
            .copy_from_slice(&0x10_0000u32.to_le_bytes());
        img[2560] = 0xeb; // marker byte in payload

        let initrd = b"INITRD_DATA";
        let entry = load_bzimage(
            &mut mem,
            &img,
            Some(initrd),
            "console=ttyS0 earlyprintk=serial,ttyS0",
        )
        .unwrap();
        assert_eq!(entry, 0x10_0000);

        let mut bp = [0u8; 4096];
        mem.read_bytes(BOOT_PARAMS_ADDR, &mut bp).unwrap();
        assert_eq!(bp[TYPE_OF_LOADER_OFFSET], 0xff);
        assert_eq!(bp[LOADFLAGS_OFFSET] & 1, 1);
        assert_eq!(bp[E820_ENTRIES_OFFSET], 3);
        let rd_size = u32::from_le_bytes(
            bp[RAMDISK_SIZE_OFFSET..RAMDISK_SIZE_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(rd_size as usize, initrd.len());
    }

    #[test]
    fn gdt_matches_linux_32bit_boot_protocol() {
        let mut mem = GuestMemory::new(64 * 1024).unwrap();
        setup_gdt(&mut mem).unwrap();
        const { assert!(GDT_LIMIT >= 0x1f) };
        assert_eq!(
            mem.read_u64(GDT_ADDR + 0x10).unwrap(),
            0x00cf_9a00_0000_ffff
        );
        assert_eq!(
            mem.read_u64(GDT_ADDR + 0x18).unwrap(),
            0x00cf_9200_0000_ffff
        );
    }
}
