use std::time::{Duration, Instant};

use crate::bus::Device;
use crate::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};

pub const PIT_IRQ: u8 = 0;
const PIT_HZ: u64 = 1_193_182;

#[derive(Default)]
struct Channel {
    reload: u16,
    latch: Option<u16>,
    read_hi: bool,
    write_hi: bool,
    access_mode: u8,
    started_at: Option<Instant>,
}

impl Channel {
    fn new(reload: u16) -> Self {
        Self {
            reload,
            latch: None,
            read_hi: false,
            write_hi: false,
            access_mode: 3,
            started_at: Some(Instant::now()),
        }
    }

    fn current_count(&self) -> u16 {
        let Some(start) = self.started_at else {
            return 0;
        };
        let ticks = (start.elapsed().as_nanos() * u128::from(PIT_HZ)) / 1_000_000_000;
        let period = if self.reload == 0 {
            65536u128
        } else {
            u128::from(self.reload)
        };
        let rem = period - (ticks % period);
        (rem & 0xffff) as u16
    }

    fn read_byte(&mut self) -> u8 {
        let val = self.latch.unwrap_or_else(|| self.current_count());
        match self.access_mode {
            1 => {
                self.latch = None;
                (val & 0xff) as u8
            }
            2 => {
                self.latch = None;
                (val >> 8) as u8
            }
            _ => {
                if !self.read_hi {
                    self.read_hi = true;
                    (val & 0xff) as u8
                } else {
                    self.read_hi = false;
                    self.latch = None;
                    (val >> 8) as u8
                }
            }
        }
    }

    fn write_byte(&mut self, b: u8) {
        match self.access_mode {
            1 => {
                self.reload = (self.reload & 0xff00) | u16::from(b);
                self.started_at = Some(Instant::now());
            }
            2 => {
                self.reload = (self.reload & 0x00ff) | (u16::from(b) << 8);
                self.started_at = Some(Instant::now());
            }
            _ => {
                if !self.write_hi {
                    self.reload = (self.reload & 0xff00) | u16::from(b);
                    self.write_hi = true;
                } else {
                    self.reload = (self.reload & 0x00ff) | (u16::from(b) << 8);
                    self.write_hi = false;
                    self.started_at = Some(Instant::now());
                }
            }
        }
    }

    fn write_cmd(&mut self, cmd: u8) {
        let mode = (cmd >> 4) & 0x3;
        if mode == 0 {
            self.latch = Some(self.current_count());
            self.read_hi = false;
        } else {
            self.access_mode = mode;
            self.read_hi = false;
            self.write_hi = false;
        }
    }

    fn save_to(&self, w: &mut SnapshotWriter, now: Instant) {
        w.write_u16(self.reload);
        w.write_bool(self.latch.is_some());
        w.write_u16(self.latch.unwrap_or(0));
        w.write_bool(self.read_hi);
        w.write_bool(self.write_hi);
        w.write_u8(self.access_mode);
        w.write_bool(self.started_at.is_some());
        let elapsed_ns = self
            .started_at
            .map_or(0, |s| now.saturating_duration_since(s).as_nanos() as u64);
        w.write_u64(elapsed_ns);
    }

    fn restore_from(&mut self, r: &mut SnapshotReader<'_>, now: Instant) -> SnapResult<()> {
        self.reload = r.read_u16()?;
        let has_latch = r.read_bool()?;
        let latch_val = r.read_u16()?;
        self.latch = if has_latch { Some(latch_val) } else { None };
        self.read_hi = r.read_bool()?;
        self.write_hi = r.read_bool()?;
        self.access_mode = r.read_u8()?;
        let has_start = r.read_bool()?;
        let elapsed_ns = r.read_u64()?;
        self.started_at = if has_start {
            Some(
                now.checked_sub(Duration::from_nanos(elapsed_ns))
                    .unwrap_or(now),
            )
        } else {
            None
        };
        Ok(())
    }
}

impl Snapshot for Pit8254 {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        let now = Instant::now();
        self.ch0.save_to(w, now);
        self.ch2.save_to(w, now);
        w.write_u8(self.port61);
        let tick_elapsed_ns = now.saturating_duration_since(self.last_tick).as_nanos() as u64;
        w.write_u64(tick_elapsed_ns);
        Ok(())
    }

    fn restore_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> SnapResult<()> {
        if version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: version,
            });
        }
        let now = Instant::now();
        self.ch0.restore_from(r, now)?;
        self.ch2.restore_from(r, now)?;
        self.port61 = r.read_u8()?;
        let tick_elapsed_ns = r.read_u64()?;
        self.last_tick = now
            .checked_sub(Duration::from_nanos(tick_elapsed_ns))
            .unwrap_or(now);
        r.finish()
    }
}

/// 8254 Programmable Interval Timer (ports `0x40..=0x43`, channels 0 and 2) + port `0x61`.
pub struct Pit8254 {
    ch0: Channel,
    ch2: Channel,
    port61: u8,
    last_tick: Instant,
}

impl Default for Pit8254 {
    fn default() -> Self {
        Self {
            ch0: Channel::new(0xffff),
            ch2: Channel::new(0),
            port61: 0,
            last_tick: Instant::now(),
        }
    }
}

impl Pit8254 {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the configured channel 0 period in nanoseconds.
    pub fn period_ns(&self) -> u64 {
        let reload = if self.ch0.reload == 0 {
            65536u128
        } else {
            u128::from(self.ch0.reload)
        };
        ((reload * 1_000_000_000) / u128::from(PIT_HZ)) as u64
    }

    /// Returns `true` if a channel 0 timer period has elapsed since the last `tick()`.
    pub fn tick(&mut self) -> bool {
        let period_ns = if self.ch0.reload == 0 {
            (65536u128 * 1_000_000_000) / u128::from(PIT_HZ)
        } else {
            (u128::from(self.ch0.reload) * 1_000_000_000) / u128::from(PIT_HZ)
        };
        if self.last_tick.elapsed().as_nanos() >= period_ns {
            self.last_tick = Instant::now();
            true
        } else {
            false
        }
    }

    fn ch2_out(&self) -> bool {
        if (self.port61 & 0x01) == 0 {
            return false;
        }
        let Some(start) = self.ch2.started_at else {
            return false;
        };
        let period_ns = if self.ch2.reload == 0 {
            (65536u128 * 1_000_000_000) / u128::from(PIT_HZ)
        } else {
            (u128::from(self.ch2.reload) * 1_000_000_000) / u128::from(PIT_HZ)
        };
        start.elapsed().as_nanos() >= period_ns
    }
}

impl Device for Pit8254 {
    fn pio_read(&mut self, port: u16, _size: u8) -> u32 {
        let val = match port {
            0x40 => self.ch0.read_byte(),
            0x42 => self.ch2.read_byte(),
            0x61 => {
                // Toggle refresh bit 4 and reflect PIT channel 2 output in bit 5.
                self.port61 ^= 1 << 4;
                let mut v = self.port61 & !(1 << 5);
                if self.ch2_out() {
                    v |= 1 << 5;
                }
                v
            }
            _ => 0xff,
        };
        u32::from(val)
    }

    fn pio_write(&mut self, port: u16, _size: u8, val: u32) {
        let b = (val & 0xff) as u8;
        match port {
            0x40 => self.ch0.write_byte(b),
            0x42 => self.ch2.write_byte(b),
            0x43 => {
                let channel = (b >> 6) & 0x3;
                match channel {
                    0 => self.ch0.write_cmd(b),
                    2 => self.ch2.write_cmd(b),
                    _ => {}
                }
            }
            0x61 => {
                let prev_gate = (self.port61 & 0x01) != 0;
                self.port61 = (self.port61 & 0x30) | (b & 0x0f);
                let new_gate = (self.port61 & 0x01) != 0;
                if !prev_gate && new_gate {
                    self.ch2.started_at = Some(Instant::now());
                }
            }
            _ => {}
        }
    }
}
