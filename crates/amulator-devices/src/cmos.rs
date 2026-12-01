use crate::bus::Device;

/// Minimal MC146818 CMOS/RTC (ports `0x70..=0x71`) so Linux can read time and see `UIP=0`.
#[derive(Default)]
pub struct CmosRtc {
    index: u8,
}

impl CmosRtc {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Device for CmosRtc {
    fn pio_read(&mut self, offset: u16, size: u8) -> u32 {
        if offset != 1 || size != 1 {
            return 0;
        }
        match self.index {
            0x07 | 0x08 => 0x01, // day / month = 1
            0x09 => 0x26,        // year = 26 (2026)
            0x32 => 0x20,        // century = 20
            0x0a => 0x26,        // Reg A: UIP=0, 32.768 kHz, 1024 Hz
            0x0b => 0x02,        // Reg B: 24-hour, BCD
            0x0d => 0x80,        // Reg D: VRT=1 (valid)
            _ => 0,
        }
    }

    fn pio_write(&mut self, offset: u16, _size: u8, val: u32) {
        if offset == 0 {
            self.index = (val as u8) & 0x7f;
        }
    }
}
