use std::time::Instant;

use crate::bus::Device;

pub const PIT_IRQ: u8 = 0;
const PIT_HZ: u64 = 1_193_182;

/// Minimal 8254 Programmable Interval Timer (ports `0x40..=0x43`, channel 0).
pub struct Pit8254 {
    reload: u16,
    latch: Option<u16>,
    read_hi: bool,
    write_hi: bool,
    access_mode: u8,
    started_at: Instant,
    last_tick: Instant,
}

impl Default for Pit8254 {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            reload: 0xffff,
            latch: None,
            read_hi: false,
            write_hi: false,
            access_mode: 3, // lobyte/hibyte
            started_at: now,
            last_tick: now,
        }
    }
}

impl Pit8254 {
    pub fn new() -> Self {
        Self::default()
    }

    fn current_count(&self) -> u16 {
        let ticks = (self.started_at.elapsed().as_nanos() * u128::from(PIT_HZ)) / 1_000_000_000;
        let period = if self.reload == 0 {
            65536u128
        } else {
            u128::from(self.reload)
        };
        let rem = period - (ticks % period);
        (rem & 0xffff) as u16
    }

    /// Returns `true` if a timer period has elapsed since the last `tick()`.
    pub fn tick(&mut self) -> bool {
        let period_ns = if self.reload == 0 {
            (65536u128 * 1_000_000_000) / u128::from(PIT_HZ)
        } else {
            (u128::from(self.reload) * 1_000_000_000) / u128::from(PIT_HZ)
        };
        if self.last_tick.elapsed().as_nanos() >= period_ns {
            self.last_tick = Instant::now();
            true
        } else {
            false
        }
    }
}

impl Device for Pit8254 {
    fn pio_read(&mut self, port: u16, _size: u8) -> u32 {
        if port != 0x40 {
            return 0xff;
        }
        let val = self.latch.unwrap_or_else(|| self.current_count());
        let byte = match self.access_mode {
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
        };
        u32::from(byte)
    }

    fn pio_write(&mut self, port: u16, _size: u8, val: u32) {
        let b = (val & 0xff) as u8;
        match port {
            0x43 => {
                let channel = (b >> 6) & 0x3;
                if channel != 0 {
                    return;
                }
                let mode = (b >> 4) & 0x3;
                if mode == 0 {
                    self.latch = Some(self.current_count());
                    self.read_hi = false;
                } else {
                    self.access_mode = mode;
                    self.read_hi = false;
                    self.write_hi = false;
                }
            }
            0x40 => match self.access_mode {
                1 => {
                    self.reload = (self.reload & 0xff00) | u16::from(b);
                    self.started_at = Instant::now();
                }
                2 => {
                    self.reload = (self.reload & 0x00ff) | (u16::from(b) << 8);
                    self.started_at = Instant::now();
                }
                _ => {
                    if !self.write_hi {
                        self.reload = (self.reload & 0xff00) | u16::from(b);
                        self.write_hi = true;
                    } else {
                        self.reload = (self.reload & 0x00ff) | (u16::from(b) << 8);
                        self.write_hi = false;
                        self.started_at = Instant::now();
                    }
                }
            },
            _ => {}
        }
    }
}
