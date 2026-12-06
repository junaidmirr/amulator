use crate::bus::Device;
use crate::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};

pub const IOAPIC_BASE: u64 = 0xfec0_0000;
pub const IOAPIC_SIZE: u64 = 0x1000;
const IOAPIC_PINS: usize = 24;
const REMOTE_IRR_BIT: u64 = 1 << 14;
const TRIGGER_MODE_LEVEL: u64 = 1 << 15;
const MASK_BIT: u64 = 1 << 16;

/// Minimal x86 I/O APIC (`0xFEC0_0000..0xFEC0_1000`, 24 redirection entries).
pub struct IoApic {
    ioregsel: u32,
    id: u32,
    redtbl: [u64; IOAPIC_PINS],
    irq_level: [bool; IOAPIC_PINS],
}

impl Default for IoApic {
    fn default() -> Self {
        Self::new()
    }
}

impl IoApic {
    pub fn new() -> Self {
        Self {
            ioregsel: 0,
            id: 0,
            redtbl: [MASK_BIT; IOAPIC_PINS],
            irq_level: [false; IOAPIC_PINS],
        }
    }

    pub fn is_masked(&self, gsi: u8) -> bool {
        self.redtbl
            .get(usize::from(gsi))
            .is_none_or(|&e| (e & MASK_BIT) != 0)
    }

    /// Updates `gsi` line level and returns `(msi_addr, msi_data)` when an interrupt should fire.
    pub fn set_irq(&mut self, gsi: u8, level: bool) -> Option<(u64, u32)> {
        let idx = usize::from(gsi);
        let prev = *self.irq_level.get(idx)?;
        self.irq_level[idx] = level;
        let entry = self.redtbl[idx];
        if (entry & MASK_BIT) != 0 {
            return None;
        }
        if (entry & TRIGGER_MODE_LEVEL) != 0 {
            if !level || (entry & REMOTE_IRR_BIT) != 0 {
                return None;
            }
            self.redtbl[idx] |= REMOTE_IRR_BIT;
            self.route_gsi(gsi)
        } else {
            if !level || prev {
                return None;
            }
            self.route_gsi(gsi)
        }
    }

    /// Clears Remote IRR for level-triggered pins matching `vector` and re-injects if still high.
    pub fn eoi(&mut self, vector: u8) -> Vec<(u64, u32)> {
        let mut msgs = Vec::new();
        for pin in 0..IOAPIC_PINS {
            let entry = self.redtbl[pin];
            if (entry & REMOTE_IRR_BIT) != 0 && (entry & 0xff) as u8 == vector {
                self.redtbl[pin] &= !REMOTE_IRR_BIT;
                if self.irq_level[pin] && (entry & MASK_BIT) == 0 {
                    if let Some(msg) = self.route_gsi(pin as u8) {
                        self.redtbl[pin] |= REMOTE_IRR_BIT;
                        msgs.push(msg);
                    }
                }
            }
        }
        msgs
    }

    /// Returns `(msi_addr, msi_data)` for `LapicCluster::inject_msi` if `gsi` is unmasked.
    pub fn route_gsi(&self, gsi: u8) -> Option<(u64, u32)> {
        let entry = *self.redtbl.get(usize::from(gsi))?;
        if (entry & MASK_BIT) != 0 {
            return None;
        }
        let vector = (entry & 0xff) as u32;
        let delivery_mode = ((entry >> 8) & 0x7) as u32;
        let dest_logical = (entry & (1 << 11)) != 0;
        let dest = (entry >> 56) & 0xff;
        let addr = 0xfee0_0000u64 | (dest << 12) | if dest_logical { 1 << 2 } else { 0 };
        let data = vector | (delivery_mode << 8);
        Some((addr, data))
    }

    fn read_reg(&self, reg: u32) -> u32 {
        match reg {
            0x00 => self.id,
            0x01 => (((IOAPIC_PINS - 1) as u32) << 16) | 0x11,
            0x02 => 0,
            0x10..=0x3f => {
                let pin = ((reg - 0x10) / 2) as usize;
                let entry = self.redtbl[pin];
                if (reg & 1) == 0 {
                    entry as u32
                } else {
                    (entry >> 32) as u32
                }
            }
            _ => 0,
        }
    }

    fn write_reg(&mut self, reg: u32, val: u32) {
        match reg {
            0x00 => self.id = val & 0x0f00_0000,
            0x10..=0x3f => {
                let pin = ((reg - 0x10) / 2) as usize;
                if (reg & 1) == 0 {
                    self.redtbl[pin] = (self.redtbl[pin] & !0xffff_ffff) | u64::from(val);
                } else {
                    self.redtbl[pin] = (self.redtbl[pin] & 0xffff_ffff) | (u64::from(val) << 32);
                }
            }
            _ => {}
        }
    }
}

impl Device for IoApic {
    fn mmio_read(&mut self, addr: u64, _size: u8) -> u32 {
        match addr.saturating_sub(IOAPIC_BASE) {
            0x00 => self.ioregsel,
            0x10 => self.read_reg(self.ioregsel),
            _ => 0,
        }
    }

    fn mmio_write(&mut self, addr: u64, _size: u8, val: u32) {
        match addr.saturating_sub(IOAPIC_BASE) {
            0x00 => self.ioregsel = val,
            0x10 => self.write_reg(self.ioregsel, val),
            _ => {}
        }
    }
}

impl Snapshot for IoApic {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u32(self.ioregsel);
        w.write_u32(self.id);
        for &e in &self.redtbl {
            w.write_u64(e);
        }
        Ok(())
    }

    fn restore_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> SnapResult<()> {
        if version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: version,
            });
        }
        self.ioregsel = r.read_u32()?;
        self.id = r.read_u32()?;
        for e in &mut self.redtbl {
            *e = r.read_u64()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioapic_level_triggered_eoi_redelivers_when_still_asserted() {
        let mut ioapic = IoApic::new();
        // Configure GSI 9 as unmasked level-triggered vector 0x45 targeting APIC ID 0.
        ioapic.mmio_write(IOAPIC_BASE, 4, 0x10 + 9 * 2);
        ioapic.mmio_write(IOAPIC_BASE + 0x10, 4, (1 << 15) | 0x45);
        ioapic.mmio_write(IOAPIC_BASE, 4, 0x10 + 9 * 2 + 1);
        ioapic.mmio_write(IOAPIC_BASE + 0x10, 4, 0);

        let first = ioapic.set_irq(9, true);
        assert_eq!(first, Some((0xfee0_0000, 0x45)));
        // While Remote IRR is set, polling again with level still true does not re-fire.
        assert_eq!(ioapic.set_irq(9, true), None);

        // EOI clears Remote IRR and immediately re-delivers because line is still true.
        assert_eq!(ioapic.eoi(0x45), vec![(0xfee0_0000, 0x45)]);

        // Deasserting before EOI stops further re-delivery.
        assert_eq!(ioapic.set_irq(9, false), None);
        assert!(ioapic.eoi(0x45).is_empty());
    }
}
