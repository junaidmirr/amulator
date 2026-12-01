//! Tiny hand-assembled x86 guest programs for Phase 1 bring-up.

use crate::error::Result;
use crate::memory::GuestMemory;

pub const GUEST_CODE_ADDR: u64 = 0x1000;
pub const SERIAL_PORT: u16 = 0x3f8;
pub const PML4_ADDR: u64 = 0x2000;
const PDPT_ADDR: u64 = 0x3000;
const PD_ADDR: u64 = 0x4000;

const MESSAGE: &[u8] = b"hello from guest\n\0";

/// Builds a 16-bit real-mode program that writes `"hello from guest\n"` to COM1 (`0x3f8`) and halts.
pub fn build_real_mode_hello() -> Vec<u8> {
    let msg_addr = (GUEST_CODE_ADDR as u16) + 15;
    let [lo, hi] = msg_addr.to_le_bytes();
    let mut code = vec![
        0xba, 0xf8, 0x03, // mov dx, 0x3f8
        0xbe, lo, hi,   // mov si, msg_addr
        0xac, // lodsb
        0x84, 0xc0, // test al, al
        0x74, 0x03, // jz +3 (hlt)
        0xee, // out dx, al
        0xeb, 0xf8, // jmp -8 (lodsb)
        0xf4, // hlt
    ];
    code.extend_from_slice(MESSAGE);
    code
}

/// Builds a 64-bit long-mode program that writes `"hello from guest\n"` to COM1 (`0x3f8`) and halts.
pub fn build_long_mode_hello() -> Vec<u8> {
    let msg_addr = (GUEST_CODE_ADDR as u32) + 18;
    let [b0, b1, b2, b3] = msg_addr.to_le_bytes();
    let mut code = vec![
        0x66, 0xba, 0xf8, 0x03, // mov dx, 0x3f8
        0xbe, b0, b1, b2, b3,   // mov esi, msg_addr
        0xac, // lodsb
        0x84, 0xc0, // test al, al
        0x74, 0x03, // jz +3 (hlt)
        0xee, // out dx, al
        0xeb, 0xf8, // jmp -8 (lodsb)
        0xf4, // hlt
    ];
    code.extend_from_slice(MESSAGE);
    code
}

/// Writes identity-mapped 2 MiB page tables at `PML4_ADDR` covering `[0, 2 MiB)`.
pub fn setup_identity_page_tables(mem: &mut GuestMemory) -> Result<()> {
    mem.write_u64(PML4_ADDR, PDPT_ADDR | 0x3)?;
    mem.write_u64(PDPT_ADDR, PD_ADDR | 0x3)?;
    // PS (bit 7) = 2 MiB huge page
    mem.write_u64(PD_ADDR, 0x83)?;
    Ok(())
}
