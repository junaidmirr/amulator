use std::time::Instant;

use crate::bus::Device;

pub const LAPIC_BASE: u64 = 0xfee0_0000;
pub const LAPIC_SIZE: u64 = 0x1000;

/// Minimal Local APIC MMIO stub (`0xfee0_0000..0xfee0_1000`).
pub struct Lapic {
    id: u32,
    tpr: u32,
    svr: u32,
    lvt_timer: u32,
    lvt_lint0: u32,
    lvt_lint1: u32,
    lvt_error: u32,
    timer_init: u32,
    timer_div: u32,
    icr_lo: u32,
    icr_hi: u32,
    timer_start: Instant,
    last_fire: Instant,
}

impl Default for Lapic {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            id: 0,
            tpr: 0,
            svr: 0x1ff,
            lvt_timer: 0x1_0000, // masked
            lvt_lint0: 0x1_0000,
            lvt_lint1: 0x1_0000,
            lvt_error: 0x1_0000,
            timer_init: 0,
            timer_div: 0,
            icr_lo: 0,
            icr_hi: 0,
            timer_start: now,
            last_fire: now,
        }
    }
}

impl Lapic {
    pub fn new() -> Self {
        Self::default()
    }

    fn divider(&self) -> u64 {
        let d = ((self.timer_div & 0x8) >> 1) | (self.timer_div & 0x3);
        match d {
            0 => 2,
            1 => 4,
            2 => 8,
            3 => 16,
            4 => 32,
            5 => 64,
            6 => 128,
            _ => 1,
        }
    }

    /// Non-destructive check whether the LAPIC timer is ready to fire.
    pub fn has_pending_timer(&self) -> bool {
        if self.timer_init == 0 || (self.lvt_timer & (1 << 16)) != 0 {
            return false;
        }
        let freq_hz = 1_000_000_000u128 / u128::from(self.divider());
        let period_ns = (u128::from(self.timer_init) * 1_000_000_000) / freq_hz.max(1);
        self.last_fire.elapsed().as_nanos() >= period_ns.max(1_000_000)
    }

    /// Returns a timer vector if the LAPIC timer is unmasked and has expired.
    pub fn poll_timer(&mut self) -> Option<u8> {
        if self.timer_init == 0 || (self.lvt_timer & (1 << 16)) != 0 {
            return None;
        }
        // Assume 1 GHz APIC bus clock divided by `divider()`
        let freq_hz = 1_000_000_000u128 / u128::from(self.divider());
        let period_ns = (u128::from(self.timer_init) * 1_000_000_000) / freq_hz.max(1);
        if self.last_fire.elapsed().as_nanos() >= period_ns.max(1_000_000) {
            self.last_fire = Instant::now();
            let periodic = (self.lvt_timer & (1 << 17)) != 0;
            if !periodic {
                self.timer_init = 0;
            }
            return Some((self.lvt_timer & 0xff) as u8);
        }
        None
    }
}

impl Device for Lapic {
    fn mmio_read(&mut self, addr: u64, _size: u8) -> u32 {
        let offset = addr.saturating_sub(LAPIC_BASE);
        match offset {
            0x020 => self.id,
            0x030 => 0x0005_0014, // Version: 6 LVT entries, v1.4
            0x080 => self.tpr,
            0x0f0 => self.svr,
            0x300 => self.icr_lo & !(1 << 12), // Delivery status = Idle
            0x310 => self.icr_hi,
            0x320 => self.lvt_timer,
            0x350 => self.lvt_lint0,
            0x360 => self.lvt_lint1,
            0x370 => self.lvt_error,
            0x380 => self.timer_init,
            0x390 => {
                if self.timer_init == 0 {
                    0
                } else {
                    let elapsed_ticks =
                        (self.timer_start.elapsed().as_nanos() / u128::from(self.divider())) as u32;
                    self.timer_init.saturating_sub(elapsed_ticks)
                }
            }
            0x3e0 => self.timer_div,
            _ => 0,
        }
    }

    fn mmio_write(&mut self, addr: u64, _size: u8, val: u32) {
        let offset = addr.saturating_sub(LAPIC_BASE);
        match offset {
            0x020 => self.id = val,
            0x080 => self.tpr = val,
            0x0b0 => {} // EOI
            0x0f0 => self.svr = val,
            0x300 => self.icr_lo = val,
            0x310 => self.icr_hi = val,
            0x320 => self.lvt_timer = val,
            0x350 => self.lvt_lint0 = val,
            0x360 => self.lvt_lint1 = val,
            0x370 => self.lvt_error = val,
            0x380 => {
                self.timer_init = val;
                self.timer_start = Instant::now();
                self.last_fire = Instant::now();
            }
            0x3e0 => self.timer_div = val,
            _ => {}
        }
    }
}
