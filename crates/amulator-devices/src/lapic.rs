use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use crate::bus::Device;

pub const LAPIC_BASE: u64 = 0xfee0_0000;
pub const LAPIC_SIZE: u64 = 0x1000;

thread_local! {
    static CURRENT_VCPU_ID: Cell<u8> = const { Cell::new(0) };
}

/// Sets the active vCPU ID on the calling OS thread for per-vCPU LAPIC MMIO routing.
pub fn set_current_vcpu_id(id: u8) {
    CURRENT_VCPU_ID.with(|c| c.set(id));
}

pub fn current_vcpu_id() -> u8 {
    CURRENT_VCPU_ID.with(Cell::get)
}

/// Per-vCPU Local APIC state (`0xfee0_0000..0xfee0_1000`).
pub struct Lapic {
    id: u32,
    ldr: u32,
    dfr: u32,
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
    pending_ipis: VecDeque<u8>,
    pending_sipi: Option<u8>,
}

impl Default for Lapic {
    fn default() -> Self {
        Self::new_with_id(0)
    }
}

impl Lapic {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn new_with_id(apic_id: u8) -> Self {
        let now = Instant::now();
        Self {
            id: u32::from(apic_id) << 24,
            ldr: 0,
            dfr: 0xffff_ffff,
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
            pending_ipis: VecDeque::new(),
            pending_sipi: None,
        }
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

    /// Non-destructive check whether this LAPIC has a pending IPI or timer IRQ.
    pub fn has_pending_timer(&self) -> bool {
        if !self.pending_ipis.is_empty() {
            return true;
        }
        if self.timer_init == 0 || (self.lvt_timer & (1 << 16)) != 0 {
            return false;
        }
        let freq_hz = 1_000_000_000u128 / u128::from(self.divider());
        let period_ns = (u128::from(self.timer_init) * 1_000_000_000) / freq_hz.max(1);
        self.last_fire.elapsed().as_nanos() >= period_ns.max(1_000_000)
    }

    /// Returns a pending IPI or timer vector if ready.
    pub fn poll_timer(&mut self) -> Option<u8> {
        if let Some(vec) = self.pending_ipis.pop_front() {
            return Some(vec);
        }
        if self.timer_init == 0 || (self.lvt_timer & (1 << 16)) != 0 {
            return None;
        }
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

    fn mmio_read_local(&mut self, offset: u64) -> u32 {
        match offset {
            0x020 => self.id,
            0x030 => 0x0005_0014, // Version: 6 LVT entries, v1.4
            0x080 => self.tpr,
            0x0d0 => self.ldr,
            0x0e0 => self.dfr,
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

    fn mmio_write_local(&mut self, offset: u64, val: u32) {
        match offset {
            0x020 => self.id = val,
            0x080 => self.tpr = val,
            0x0b0 => {} // EOI
            0x0d0 => self.ldr = val,
            0x0e0 => self.dfr = val,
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

impl Device for Lapic {
    fn mmio_read(&mut self, addr: u64, _size: u8) -> u32 {
        self.mmio_read_local(addr.saturating_sub(LAPIC_BASE))
    }

    fn mmio_write(&mut self, addr: u64, _size: u8, val: u32) {
        self.mmio_write_local(addr.saturating_sub(LAPIC_BASE), val);
    }
}

/// Multi-vCPU Local APIC cluster routing MMIO accesses by the calling thread's vCPU ID
/// and delivering INIT/SIPI/Fixed IPIs across vCPUs.
pub struct LapicCluster {
    lapics: Vec<Lapic>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl LapicCluster {
    pub fn new(num_cpus: u8) -> Self {
        let count = num_cpus.max(1);
        let lapics = (0..count).map(Lapic::new_with_id).collect();
        Self {
            lapics,
            waker: None,
        }
    }

    pub fn set_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.waker = Some(waker);
    }

    pub fn has_pending(&self, vcpu_id: u8) -> bool {
        self.lapics
            .get(usize::from(vcpu_id))
            .is_some_and(Lapic::has_pending_timer)
    }

    pub fn poll_vector(&mut self, vcpu_id: u8) -> Option<u8> {
        self.lapics
            .get_mut(usize::from(vcpu_id))
            .and_then(Lapic::poll_timer)
    }

    pub fn take_sipi(&mut self, vcpu_id: u8) -> Option<u8> {
        self.lapics
            .get_mut(usize::from(vcpu_id))
            .and_then(|l| l.pending_sipi.take())
    }

    fn deliver_icr(&mut self, sender_id: u8, icr_lo: u32, icr_hi: u32) {
        let vector = (icr_lo & 0xff) as u8;
        let delivery_mode = (icr_lo >> 8) & 0x7;
        let dest_logical = (icr_lo & (1 << 11)) != 0;
        let shorthand = (icr_lo >> 18) & 0x3;
        let dest = ((icr_hi >> 24) & 0xff) as usize;
        let sender = usize::from(sender_id);

        let targets: Vec<usize> = match shorthand {
            0 if dest_logical => (0..self.lapics.len())
                .filter(|&i| {
                    let ldr_bits = (self.lapics[i].ldr >> 24) as usize;
                    if ldr_bits != 0 {
                        (ldr_bits & dest) != 0
                    } else {
                        (dest & (1 << i)) != 0
                    }
                })
                .collect(),
            0 => (0..self.lapics.len()).filter(|&i| i == dest).collect(),
            1 => vec![sender],
            2 => (0..self.lapics.len()).collect(),
            3 => (0..self.lapics.len()).filter(|&i| i != sender).collect(),
            _ => Vec::new(),
        };

        let mut woke = false;
        for idx in targets {
            let Some(lapic) = self.lapics.get_mut(idx) else {
                continue;
            };
            match delivery_mode {
                5 => {
                    // INIT
                    lapic.pending_sipi = None;
                }
                6 => {
                    // SIPI
                    lapic.pending_sipi = Some(vector);
                    woke = true;
                }
                0 | 1 => {
                    // Fixed / Lowest Priority IPI
                    lapic.pending_ipis.push_back(vector);
                    woke = true;
                }
                _ => {}
            }
        }
        if woke {
            if let Some(ref w) = self.waker {
                w();
            }
        }
    }
}

impl Device for LapicCluster {
    fn mmio_read(&mut self, addr: u64, _size: u8) -> u32 {
        let offset = addr.saturating_sub(LAPIC_BASE);
        let id = usize::from(current_vcpu_id());
        self.lapics
            .get_mut(id)
            .map_or(0, |l| l.mmio_read_local(offset))
    }

    fn mmio_write(&mut self, addr: u64, _size: u8, val: u32) {
        let offset = addr.saturating_sub(LAPIC_BASE);
        let sender = current_vcpu_id();
        let id = usize::from(sender);
        let icr_hi = if let Some(l) = self.lapics.get_mut(id) {
            l.mmio_write_local(offset, val);
            l.icr_hi
        } else {
            return;
        };
        if offset == 0x300 {
            self.deliver_icr(sender, val, icr_hi);
        }
    }
}
