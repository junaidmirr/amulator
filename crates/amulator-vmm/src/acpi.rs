use crate::error::Result;
use crate::memory::GuestMemory;

const RSDP_ADDR: u64 = 0x000e_0000;
const XSDT_ADDR: u64 = 0x000e_1000;
const FADT_ADDR: u64 = 0x000e_2000;
const MADT_ADDR: u64 = 0x000e_3000;
const DSDT_ADDR: u64 = 0x000e_4000;
const FACS_ADDR: u64 = 0x000e_5000;

fn acpi_checksum(data: &[u8]) -> u8 {
    let sum: u8 = data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

fn write_sdt_header(buf: &mut [u8], sig: &[u8; 4], revision: u8) {
    let len = buf.len() as u32;
    buf[0..4].copy_from_slice(sig);
    buf[4..8].copy_from_slice(&len.to_le_bytes());
    buf[8] = revision;
    buf[9] = 0; // checksum placeholder
    buf[10..16].copy_from_slice(b"AMULAT");
    buf[16..24].copy_from_slice(b"AMULATOR");
    buf[24..28].copy_from_slice(&1u32.to_le_bytes());
    buf[28..32].copy_from_slice(b"AMUL");
    buf[32..36].copy_from_slice(&1u32.to_le_bytes());
    buf[9] = acpi_checksum(buf);
}

/// Writes minimal ACPI 2.0 tables (`RSDP`, `XSDT`, `FADT`, `MADT`) into BIOS reserved RAM
/// (`0xE0000..0xFFFFF`) so Linux discovers all `num_cpus` Local APICs.
pub fn write_acpi_tables(mem: &mut GuestMemory, num_cpus: u8) -> Result<()> {
    // 1. RSDP (36 bytes at 0xE0000)
    let mut rsdp = [0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"AMULAT");
    rsdp[15] = 2; // Revision 2 (ACPI 2.0+)
    rsdp[16..20].copy_from_slice(&(XSDT_ADDR as u32).to_le_bytes());
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&XSDT_ADDR.to_le_bytes());
    rsdp[8] = acpi_checksum(&rsdp[0..20]);
    rsdp[32] = acpi_checksum(&rsdp[0..36]);
    mem.write_bytes(RSDP_ADDR, &rsdp)?;

    // 2. XSDT (36 + 2 * 8 = 52 bytes)
    let mut xsdt = [0u8; 52];
    xsdt[36..44].copy_from_slice(&FADT_ADDR.to_le_bytes());
    xsdt[44..52].copy_from_slice(&MADT_ADDR.to_le_bytes());
    write_sdt_header(&mut xsdt, b"XSDT", 1);
    mem.write_bytes(XSDT_ADDR, &xsdt)?;

    // 3. Minimal DSDT (36-byte header + AML `_S5_` + `_SB_.PCI0` for ACPI poweroff & PCI root)
    const AML: &[u8] = &[
        // Name (_S5_, Package (0x04) { 0x05, 0x05, 0x00, 0x00 })
        0x08, b'_', b'S', b'5', b'_', 0x12, 0x08, 0x04, 0x0a, 0x05, 0x0a, 0x05, 0x00, 0x00,
        // Scope (_SB_) { Device (PCI0) { Name (_HID, EisaId ("PNP0A03")) Name (_BBN, Zero) } }
        0x10, 0x1c, b'_', b'S', b'B', b'_', 0x5b, 0x82, 0x15, b'P', b'C', b'I', b'0', 0x08, b'_',
        b'H', b'I', b'D', 0x0c, 0x41, 0xd0, 0x0a, 0x03, 0x08, b'_', b'B', b'B', b'N', 0x00,
    ];
    let mut dsdt = vec![0u8; 36 + AML.len()];
    dsdt[36..].copy_from_slice(AML);
    write_sdt_header(&mut dsdt, b"DSDT", 2);
    mem.write_bytes(DSDT_ADDR, &dsdt)?;

    let mut facs = [0u8; 64];
    facs[0..4].copy_from_slice(b"FACS");
    facs[4..8].copy_from_slice(&64u32.to_le_bytes());
    mem.write_bytes(FACS_ADDR, &facs)?;

    // 4. FADT (244 bytes, rev 3)
    let mut fadt = [0u8; 244];
    fadt[36..40].copy_from_slice(&(FACS_ADDR as u32).to_le_bytes());
    fadt[40..44].copy_from_slice(&(DSDT_ADDR as u32).to_le_bytes());
    fadt[46..48].copy_from_slice(&9u16.to_le_bytes()); // SCI_INT = 9
    fadt[56..60].copy_from_slice(&0x600u32.to_le_bytes()); // PM1a_EVT_BLK
    fadt[64..68].copy_from_slice(&0x604u32.to_le_bytes()); // PM1a_CNT_BLK
    fadt[88] = 4; // PM1_EVT_LEN
    fadt[89] = 2; // PM1_CNT_LEN
    fadt[109..111].copy_from_slice(&0x0001u16.to_le_bytes()); // IAPC_BOOT_ARCH: legacy devices
    fadt[132..140].copy_from_slice(&FACS_ADDR.to_le_bytes()); // X_FIRMWARE_CTRL
    fadt[140..148].copy_from_slice(&DSDT_ADDR.to_le_bytes()); // X_DSDT
    write_sdt_header(&mut fadt, b"FACP", 3);
    mem.write_bytes(FADT_ADDR, &fadt)?;

    // 4. MADT ("APIC", 44-byte header + 8 bytes per CPU)
    let count = usize::from(num_cpus.max(1));
    let mut madt = vec![0u8; 44 + count * 8];
    madt[36..40].copy_from_slice(&0xfee0_0000u32.to_le_bytes()); // LAPIC address
    madt[40..44].copy_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT (dual 8259 PICs)
    for cpu in 0..count {
        let off = 44 + cpu * 8;
        madt[off] = 0; // Type 0: Processor Local APIC
        madt[off + 1] = 8; // Length
        madt[off + 2] = cpu as u8; // ACPI Processor UID
        madt[off + 3] = cpu as u8; // APIC ID
        madt[off + 4..off + 8].copy_from_slice(&1u32.to_le_bytes()); // Enabled
    }
    write_sdt_header(&mut madt, b"APIC", 1);
    mem.write_bytes(MADT_ADDR, &madt)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acpi_tables_have_valid_checksums_and_madt_entries() {
        let mut mem = GuestMemory::new(2 * 1024 * 1024).unwrap();
        write_acpi_tables(&mut mem, 2).unwrap();

        let mut rsdp = [0u8; 36];
        mem.read_bytes(RSDP_ADDR, &mut rsdp).unwrap();
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(rsdp[0..20].iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(rsdp.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);

        let mut madt = [0u8; 44 + 16];
        mem.read_bytes(MADT_ADDR, &mut madt).unwrap();
        assert_eq!(&madt[0..4], b"APIC");
        assert_eq!(madt.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(madt[44 + 3], 0);
        assert_eq!(madt[44 + 8 + 3], 1);
    }
}
