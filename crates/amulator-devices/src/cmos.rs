use std::time::{SystemTime, UNIX_EPOCH};

use crate::bus::Device;
use crate::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};

/// Minimal MC146818 CMOS/RTC (ports `0x70..=0x71`) returning host UTC wall-clock time.
pub struct CmosRtc {
    index: u8,
    reg_b: u8,
}

impl Default for CmosRtc {
    fn default() -> Self {
        Self::new()
    }
}

impl CmosRtc {
    pub fn new() -> Self {
        Self {
            index: 0,
            reg_b: 0x02, // 24-hour mode, BCD
        }
    }

    fn read_register(&self, index: u8, unix_secs: u64) -> u8 {
        let binary = (self.reg_b & 0x04) != 0;
        let (year, month, day, dow, hour, min, sec) = utc_from_unix_secs(unix_secs);
        let encode = |v: u8| -> u8 {
            if binary {
                v
            } else {
                ((v / 10) << 4) | (v % 10)
            }
        };
        match index {
            0x00 => encode(sec),
            0x02 => encode(min),
            0x04 => encode(hour),
            0x06 => encode(dow),
            0x07 => encode(day),
            0x08 => encode(month),
            0x09 => encode((year % 100) as u8),
            0x32 => encode((year / 100) as u8),
            0x0a => 0x26, // Reg A: UIP=0, 32.768 kHz, 1024 Hz
            0x0b => self.reg_b,
            0x0d => 0x80, // Reg D: VRT=1 (valid)
            _ => 0,
        }
    }
}

/// Converts Unix seconds (UTC) into `(year, month 1..=12, day 1..=31, dow 1..=7 Sun=1, h, m, s)`.
fn utc_from_unix_secs(unix_secs: u64) -> (i64, u8, u8, u8, u8, u8, u8) {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = (rem / 3600) as u8;
    let min = ((rem % 3600) / 60) as u8;
    let sec = (rem % 60) as u8;
    // 1970-01-01 was Thursday (dow=5 when Sun=1..Sat=7).
    let dow = (((days + 4).rem_euclid(7)) + 1) as u8;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
    let year = y + i64::from(m <= 2);
    (year, m, d, dow, hour, min, sec)
}

impl Snapshot for CmosRtc {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u8(self.index);
        w.write_u8(self.reg_b);
        Ok(())
    }

    fn restore_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> SnapResult<()> {
        if version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: version,
            });
        }
        self.index = r.read_u8()?;
        self.reg_b = r.read_u8()?;
        r.finish()
    }
}

impl Device for CmosRtc {
    fn pio_read(&mut self, offset: u16, size: u8) -> u32 {
        if offset != 1 || size != 1 {
            return 0;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        u32::from(self.read_register(self.index, now))
    }

    fn pio_write(&mut self, offset: u16, _size: u8, val: u32) {
        if offset == 0 {
            self.index = (val as u8) & 0x7f;
        } else if offset == 1 && self.index == 0x0b {
            self.reg_b = val as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmos_rtc_formats_utc_in_bcd_and_binary() {
        let mut rtc = CmosRtc::new();
        // 2026-12-01 13:05:09 UTC (Tuesday, dow=3)
        let ts = 1_796_130_309u64;

        // BCD mode (default reg_b = 0x02)
        assert_eq!(rtc.read_register(0x32, ts), 0x20);
        assert_eq!(rtc.read_register(0x09, ts), 0x26);
        assert_eq!(rtc.read_register(0x08, ts), 0x12);
        assert_eq!(rtc.read_register(0x07, ts), 0x01);
        assert_eq!(rtc.read_register(0x06, ts), 0x03);
        assert_eq!(rtc.read_register(0x04, ts), 0x13);
        assert_eq!(rtc.read_register(0x02, ts), 0x05);
        assert_eq!(rtc.read_register(0x00, ts), 0x09);

        // Binary mode (reg_b bit 2 set)
        rtc.pio_write(0, 1, 0x0b);
        rtc.pio_write(1, 1, 0x06);
        assert_eq!(rtc.read_register(0x32, ts), 20);
        assert_eq!(rtc.read_register(0x09, ts), 26);
        assert_eq!(rtc.read_register(0x08, ts), 12);
        assert_eq!(rtc.read_register(0x04, ts), 13);
        assert_eq!(rtc.read_register(0x00, ts), 9);

        // Live host wall-clock read sanity check (century 20, year >= 25)
        rtc.pio_write(0, 1, 0x32);
        assert_eq!(rtc.pio_read(1, 1), 20);
        rtc.pio_write(0, 1, 0x09);
        assert!(rtc.pio_read(1, 1) >= 25);
    }
}
