use crate::bus::Device;
use crate::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};

/// Dual 8259A Programmable Interrupt Controller (master `0x20..=0x21`, slave `0xa0..=0xa1`).
pub struct Pic8259 {
    master: SinglePic,
    slave: SinglePic,
}

struct SinglePic {
    irr: u8,
    isr: u8,
    imr: u8,
    vector_base: u8,
    icw_step: u8,
    expect_icw4: bool,
    read_isr: bool,
}

impl SinglePic {
    fn new(vector_base: u8) -> Self {
        Self {
            irr: 0,
            isr: 0,
            imr: 0xff,
            vector_base,
            icw_step: 0,
            expect_icw4: false,
            read_isr: false,
        }
    }

    fn write_cmd(&mut self, val: u8) {
        if (val & 0x10) != 0 {
            // ICW1
            self.imr = 0;
            self.isr = 0;
            self.irr = 0;
            self.expect_icw4 = (val & 0x01) != 0;
            self.icw_step = 2;
        } else if (val & 0x08) != 0 {
            // OCW3
            if (val & 0x02) != 0 {
                self.read_isr = (val & 0x01) != 0;
            }
        } else if (val & 0x20) != 0 {
            // OCW2: Non-specific or specific EOI
            if (val & 0x40) != 0 {
                let irq = val & 0x07;
                self.isr &= !(1 << irq);
            } else if self.isr != 0 {
                let highest = self.isr.trailing_zeros();
                self.isr &= !(1 << highest);
            }
        }
    }

    fn write_data(&mut self, val: u8) {
        match self.icw_step {
            2 => {
                self.vector_base = val & 0xf8;
                self.icw_step = 3;
            }
            3 => {
                self.icw_step = if self.expect_icw4 { 4 } else { 0 };
            }
            4 => {
                self.icw_step = 0;
            }
            _ => {
                // OCW1: IMR
                self.imr = val;
            }
        }
    }

    fn read_cmd(&self) -> u8 {
        if self.read_isr {
            self.isr
        } else {
            self.irr
        }
    }

    fn pending_irq(&self) -> Option<u8> {
        let unmasked = self.irr & !self.imr;
        if unmasked == 0 {
            return None;
        }
        let highest = unmasked.trailing_zeros() as u8;
        if self.isr != 0 && (self.isr.trailing_zeros() as u8) <= highest {
            return None;
        }
        Some(highest)
    }
    fn save_to(&self, w: &mut SnapshotWriter) {
        w.write_u8(self.irr);
        w.write_u8(self.isr);
        w.write_u8(self.imr);
        w.write_u8(self.vector_base);
        w.write_u8(self.icw_step);
        w.write_bool(self.expect_icw4);
        w.write_bool(self.read_isr);
    }

    fn restore_from(&mut self, r: &mut SnapshotReader<'_>) -> SnapResult<()> {
        self.irr = r.read_u8()?;
        self.isr = r.read_u8()?;
        self.imr = r.read_u8()?;
        self.vector_base = r.read_u8()?;
        self.icw_step = r.read_u8()?;
        self.expect_icw4 = r.read_bool()?;
        self.read_isr = r.read_bool()?;
        Ok(())
    }
}

impl Snapshot for Pic8259 {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        self.master.save_to(w);
        self.slave.save_to(w);
        Ok(())
    }

    fn restore_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> SnapResult<()> {
        if version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: version,
            });
        }
        self.master.restore_from(r)?;
        self.slave.restore_from(r)?;
        r.finish()
    }
}

impl Default for Pic8259 {
    fn default() -> Self {
        Self {
            master: SinglePic::new(0x08),
            slave: SinglePic::new(0x70),
        }
    }
}

impl Pic8259 {
    pub fn new() -> Self {
        Self::default()
    }

    /// Asserts an ISA IRQ line (`0..15`).
    pub fn raise_irq(&mut self, irq: u8) {
        if irq < 8 {
            self.master.irr |= 1 << irq;
        } else if irq < 16 {
            self.slave.irr |= 1 << (irq - 8);
            self.master.irr |= 1 << 2; // Cascade on IRQ2
        }
    }

    /// Returns `true` if `irq` (`0..15`) is masked in the IMR.
    pub fn is_masked(&self, irq: u8) -> bool {
        if irq < 8 {
            (self.master.imr & (1 << irq)) != 0
        } else if irq < 16 {
            (self.slave.imr & (1 << (irq - 8))) != 0
        } else {
            true
        }
    }

    /// Returns `true` if an unmasked interrupt is ready to be delivered.
    pub fn has_pending(&self) -> bool {
        let Some(irq) = self.master.pending_irq() else {
            return false;
        };
        if irq == 2 {
            return self.slave.pending_irq().is_some();
        }
        true
    }

    /// Acknowledges and returns the highest-priority pending interrupt vector, if any.
    pub fn next_vector(&mut self) -> Option<u8> {
        let irq = self.master.pending_irq()?;
        self.master.irr &= !(1 << irq);
        self.master.isr |= 1 << irq;

        if irq == 2 {
            if let Some(sirq) = self.slave.pending_irq() {
                self.slave.irr &= !(1 << sirq);
                self.slave.isr |= 1 << sirq;
                return Some(self.slave.vector_base + sirq);
            }
        }
        Some(self.master.vector_base + irq)
    }
}

impl Device for Pic8259 {
    fn pio_read(&mut self, port: u16, _size: u8) -> u32 {
        let val = match port {
            0x20 => self.master.read_cmd(),
            0x21 => self.master.imr,
            0xa0 => self.slave.read_cmd(),
            0xa1 => self.slave.imr,
            _ => 0xff,
        };
        u32::from(val)
    }

    fn pio_write(&mut self, port: u16, _size: u8, val: u32) {
        let b = (val & 0xff) as u8;
        match port {
            0x20 => self.master.write_cmd(b),
            0x21 => self.master.write_data(b),
            0xa0 => self.slave.write_cmd(b),
            0xa1 => self.slave.write_data(b),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pic_remap_and_deliver_irq() {
        let mut pic = Pic8259::new();
        // Standard Linux remap to 0x20 (master) and 0x28 (slave)
        pic.pio_write(0x20, 1, 0x11);
        pic.pio_write(0x21, 1, 0x20);
        pic.pio_write(0x21, 1, 0x04);
        pic.pio_write(0x21, 1, 0x01);
        pic.pio_write(0x21, 1, 0x00); // unmask all

        pic.raise_irq(4);
        assert_eq!(pic.next_vector(), Some(0x24));
        assert_eq!(pic.next_vector(), None);
        pic.pio_write(0x20, 1, 0x20); // EOI
        pic.raise_irq(4);
        assert_eq!(pic.next_vector(), Some(0x24));
    }
}
