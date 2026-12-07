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

    fn aml_pkg_len(len: usize) -> Vec<u8> {
        if len < 63 {
            vec![(len + 1) as u8]
        } else {
            let total = len + 2;
            vec![0x40 | ((total & 0x0f) as u8), (total >> 4) as u8]
        }
    }

    fn build_pci0_crs() -> Vec<u8> {
        let mut r = Vec::new();
        // WordBusNumber: Bus 0x0000..0x00ff
        r.extend_from_slice(&[
            0x88, 0x0d, 0x00, 0x02, 0x0c, 0x00, // WordBusNumber, Bus, Consumer
            0x00, 0x00, // Granularity
            0x00, 0x00, // Min
            0xff, 0x00, // Max
            0x00, 0x00, // Translation
            0x00, 0x01, // Length = 256
        ]);
        // WordIO: 0x0000..0xffff
        r.extend_from_slice(&[
            0x88, 0x0d, 0x00, 0x01, 0x0c, 0x03, // WordIO, IO, Consumer, EntireRange
            0x00, 0x00, // Granularity
            0x00, 0x00, // Min
            0xff, 0xff, // Max
            0x00, 0x00, // Translation
            0x00, 0x00, // Length (0x10000 wrapped? Use 0x0000..0xfffe len 0xffff)
        ]);
        // Fix WordIO max=0xfffe, len=0xffff so length != 0
        let io_off = r.len() - 6;
        r[io_off] = 0xfe;
        r[io_off + 1] = 0xff;
        r[io_off + 4] = 0xff;
        r[io_off + 5] = 0xff;
        // DWordMemory: 0xc000_0000..0xfebf_ffff (len = 0x3ec0_0000)
        r.extend_from_slice(&[
            0x87, 0x17, 0x00, 0x00, 0x0c, 0x01, // DWordMemory, Mem, Consumer, RW
        ]);
        r.extend_from_slice(&0x0000_0000u32.to_le_bytes()); // Granularity
        r.extend_from_slice(&0xc000_0000u32.to_le_bytes()); // Min
        r.extend_from_slice(&0xfebf_ffffu32.to_le_bytes()); // Max
        r.extend_from_slice(&0x0000_0000u32.to_le_bytes()); // Translation
        r.extend_from_slice(&0x3ec0_0000u32.to_le_bytes()); // Length
                                                            // EndTag
        r.extend_from_slice(&[0x79, 0x00]);

        let mut buf_inner = vec![0x0a, r.len() as u8]; // BytePrefix + len
        buf_inner.extend_from_slice(&r);
        let mut out = vec![0x08, b'_', b'C', b'R', b'S', 0x11]; // Name (_CRS, Buffer ...)
        out.extend_from_slice(&aml_pkg_len(buf_inner.len()));
        out.extend_from_slice(&buf_inner);
        out
    }

    fn build_dsdt_aml() -> Vec<u8> {
        let mut aml = vec![
            // Name (_S5_, Package (0x04) { 0x05, 0x05, 0x00, 0x00 })
            0x08, b'_', b'S', b'5', b'_', 0x12, 0x08, 0x04, 0x0a, 0x05, 0x0a, 0x05, 0x00, 0x00,
        ];
        let mut dev_body = vec![
            b'P', b'C', b'I', b'0', 0x08, b'_', b'H', b'I', b'D', 0x0c, 0x41, 0xd0, 0x0a, 0x03,
            0x08, b'_', b'B', b'B', b'N', 0x00,
        ];
        dev_body.extend_from_slice(&build_pci0_crs());

        let mut dev = vec![0x5b, 0x82]; // DeviceOp
        dev.extend_from_slice(&aml_pkg_len(dev_body.len()));
        dev.extend_from_slice(&dev_body);

        // Device (ACAD) { Name (_HID, "ACPI0003") Method (_PSR, 0) { Return (One) } }
        let mut psr_body = b"_PSR".to_vec();
        psr_body.extend_from_slice(&[0x00, 0xa4, 0x01]); // flags=0, Return(One)
        let mut acad_body = b"ACAD".to_vec();
        acad_body.extend_from_slice(&[0x08, b'_', b'H', b'I', b'D', 0x0d]);
        acad_body.extend_from_slice(b"ACPI0003\0");
        acad_body.push(0x14); // MethodOp
        acad_body.extend_from_slice(&aml_pkg_len(psr_body.len()));
        acad_body.extend_from_slice(&psr_body);

        let mut acad = vec![0x5b, 0x82]; // DeviceOp
        acad.extend_from_slice(&aml_pkg_len(acad_body.len()));
        acad.extend_from_slice(&acad_body);

        // Device (BAT0) { Name (_HID, EisaId("PNP0C0A")) Method (_STA) Method (_BIF) Method (_BST) }
        let mut sta_body = b"_STA".to_vec();
        sta_body.extend_from_slice(&[0x00, 0xa4, 0x0a, 0x1f]); // flags=0, Return(0x1f)

        let mut bif_pkg_body = vec![
            0x0d, // 13 elements
            0x00, // Power Unit: mWh
            0x0b, 0x10, 0x27, // Design Capacity: 10000
            0x0b, 0x10, 0x27, // Last Full Charge Capacity: 10000
            0x01, // Rechargeable
            0x0b, 0xe0, 0x2e, // Design Voltage: 12000 mV
            0x0b, 0xf4, 0x01, // Warning: 500
            0x0a, 0xc8, // Low: 200
            0x01, // Granularity 1
            0x01, // Granularity 2
        ];
        for s in [
            &b"BAT0\0"[..],
            &b"0001\0"[..],
            &b"Li-Ion\0"[..],
            &b"Amulator\0"[..],
        ] {
            bif_pkg_body.push(0x0d);
            bif_pkg_body.extend_from_slice(s);
        }
        let mut bif_body = b"_BIF".to_vec();
        bif_body.extend_from_slice(&[0x00, 0xa4, 0x12]); // flags=0, Return(Package)
        bif_body.extend_from_slice(&aml_pkg_len(bif_pkg_body.len()));
        bif_body.extend_from_slice(&bif_pkg_body);

        let bst_pkg_body = [
            0x04, // 4 elements
            0x00, // State: 0 (Full / idle on AC)
            0x00, // Present Rate: 0
            0x0b, 0x10, 0x27, // Remaining Capacity: 10000
            0x0b, 0xe0, 0x2e, // Present Voltage: 12000 mV
        ];
        let mut bst_body = b"_BST".to_vec();
        bst_body.extend_from_slice(&[0x00, 0xa4, 0x12]); // flags=0, Return(Package)
        bst_body.extend_from_slice(&aml_pkg_len(bst_pkg_body.len()));
        bst_body.extend_from_slice(&bst_pkg_body);

        let mut bat_body = b"BAT0".to_vec();
        bat_body.extend_from_slice(&[0x08, b'_', b'H', b'I', b'D', 0x0c, 0x41, 0xd0, 0x0c, 0x0a]);
        bat_body.extend_from_slice(&[0x08, b'_', b'U', b'I', b'D', 0x00]);
        for m in [&sta_body, &bif_body, &bst_body] {
            bat_body.push(0x14); // MethodOp
            bat_body.extend_from_slice(&aml_pkg_len(m.len()));
            bat_body.extend_from_slice(m);
        }
        let mut bat = vec![0x5b, 0x82]; // DeviceOp
        bat.extend_from_slice(&aml_pkg_len(bat_body.len()));
        bat.extend_from_slice(&bat_body);

        let mut scope_body = b"_SB_".to_vec();
        scope_body.extend_from_slice(&dev);
        scope_body.extend_from_slice(&acad);
        scope_body.extend_from_slice(&bat);

        aml.push(0x10); // ScopeOp
        aml.extend_from_slice(&aml_pkg_len(scope_body.len()));
        aml.extend_from_slice(&scope_body);
        aml
    }
    // 3. Minimal DSDT (36-byte header + AML `_S5_` + `_SB_.PCI0` with `_CRS`)
    let aml = build_dsdt_aml();
    let mut dsdt = vec![0u8; 36 + aml.len()];
    dsdt[36..].copy_from_slice(&aml);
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

    // 4. MADT ("APIC", 44-byte header + 8 bytes per CPU + 12-byte IOAPIC + 2x10-byte ISO)
    let count = usize::from(num_cpus.max(1));
    let mut madt = vec![0u8; 44 + count * 8 + 12 + 10 + 10];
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
    let mut off = 44 + count * 8;
    // Type 1: I/O APIC (id=0, addr=0xFEC0_0000, gsi_base=0)
    madt[off] = 1;
    madt[off + 1] = 12;
    madt[off + 2] = 0;
    madt[off + 4..off + 8].copy_from_slice(&0xfec0_0000u32.to_le_bytes());
    madt[off + 8..off + 12].copy_from_slice(&0u32.to_le_bytes());
    off += 12;
    // Type 2: Interrupt Source Override (IRQ 0 -> GSI 2)
    madt[off] = 2;
    madt[off + 1] = 10;
    madt[off + 2] = 0; // Bus: ISA
    madt[off + 3] = 0; // Source: IRQ 0
    madt[off + 4..off + 8].copy_from_slice(&2u32.to_le_bytes());
    madt[off + 8..off + 10].copy_from_slice(&0u16.to_le_bytes());
    off += 10;
    // Type 2: Interrupt Source Override (IRQ 9 -> GSI 9, active-low level)
    madt[off] = 2;
    madt[off + 1] = 10;
    madt[off + 2] = 0; // Bus: ISA
    madt[off + 3] = 9; // Source: IRQ 9
    madt[off + 4..off + 8].copy_from_slice(&9u32.to_le_bytes());
    madt[off + 8..off + 10].copy_from_slice(&0x000fu16.to_le_bytes());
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

        let mut madt_hdr = [0u8; 8];
        mem.read_bytes(MADT_ADDR, &mut madt_hdr).unwrap();
        assert_eq!(&madt_hdr[0..4], b"APIC");
        let madt_len = u32::from_le_bytes(madt_hdr[4..8].try_into().unwrap()) as usize;
        assert_eq!(madt_len, 44 + 2 * 8 + 12 + 2 * 10);
        let mut madt = vec![0u8; madt_len];
        mem.read_bytes(MADT_ADDR, &mut madt).unwrap();
        assert_eq!(madt.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(madt[44 + 3], 0);
        assert_eq!(madt[44 + 8 + 3], 1);
    }
}
