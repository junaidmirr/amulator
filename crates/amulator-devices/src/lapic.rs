use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bus::Device;
use crate::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};

pub const LAPIC_BASE: u64 = 0xfee0_0000;
pub const LAPIC_SIZE: u64 = 0x1000;
pub const IA32_TSC_DEADLINE_MSR: u32 = 0x6e0;

/// APIC bus / core crystal clock frequency (25 MHz, matching CPUID leaf 0x15 ECX).
const APIC_BUS_HZ: u128 = 25_000_000;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimerMode {
    OneShot = 0,
    Periodic = 1,
    TscDeadline = 2,
}

pub type VcpuWaker = Arc<dyn Fn(u8) + Send + Sync>;
pub type TimerArmer = Arc<dyn Fn(u8, Option<u64>) + Send + Sync>;

/// Per-vCPU Local APIC state (`0xfee0_0000..0xfee0_1000`).
pub struct Lapic {
    apic_id: u8,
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
    timer_deadline: Option<Instant>,
    timer_period: Duration,
    tsc_deadline: u64,
    tsc_hz: u64,
    pending_ipis: VecDeque<u8>,
    pending_sipi: Option<u8>,
    isr: [u32; 8],
}

impl Snapshot for Lapic {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        let now = Instant::now();
        w.write_u8(self.apic_id);
        w.write_u32(self.id);
        w.write_u32(self.ldr);
        w.write_u32(self.dfr);
        w.write_u32(self.tpr);
        w.write_u32(self.svr);
        w.write_u32(self.lvt_timer);
        w.write_u32(self.lvt_lint0);
        w.write_u32(self.lvt_lint1);
        w.write_u32(self.lvt_error);
        w.write_u32(self.timer_init);
        w.write_u32(self.timer_div);
        w.write_u32(self.icr_lo);
        w.write_u32(self.icr_hi);
        let start_elapsed_ns = now.saturating_duration_since(self.timer_start).as_nanos() as u64;
        w.write_u64(start_elapsed_ns);
        w.write_bool(self.timer_deadline.is_some());
        let rem_ns = self
            .timer_deadline
            .map_or(0, |d| d.saturating_duration_since(now).as_nanos() as u64);
        w.write_u64(rem_ns);
        w.write_u64(self.timer_period.as_nanos() as u64);
        w.write_u64(self.tsc_deadline);
        w.write_u64(self.tsc_hz);
        let ipis: Vec<u8> = self.pending_ipis.iter().copied().collect();
        w.write_bytes(&ipis)?;
        w.write_bool(self.pending_sipi.is_some());
        w.write_u8(self.pending_sipi.unwrap_or(0));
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
        self.apic_id = r.read_u8()?;
        self.id = r.read_u32()?;
        self.ldr = r.read_u32()?;
        self.dfr = r.read_u32()?;
        self.tpr = r.read_u32()?;
        self.svr = r.read_u32()?;
        self.lvt_timer = r.read_u32()?;
        self.lvt_lint0 = r.read_u32()?;
        self.lvt_lint1 = r.read_u32()?;
        self.lvt_error = r.read_u32()?;
        self.timer_init = r.read_u32()?;
        self.timer_div = r.read_u32()?;
        self.icr_lo = r.read_u32()?;
        self.icr_hi = r.read_u32()?;
        let start_elapsed_ns = r.read_u64()?;
        self.timer_start = now
            .checked_sub(Duration::from_nanos(start_elapsed_ns))
            .unwrap_or(now);
        let has_deadline = r.read_bool()?;
        let rem_ns = r.read_u64()?;
        self.timer_deadline = if has_deadline {
            Some(now + Duration::from_nanos(rem_ns))
        } else {
            None
        };
        self.timer_period = Duration::from_nanos(r.read_u64()?);
        self.tsc_deadline = r.read_u64()?;
        self.tsc_hz = r.read_u64()?;
        let ipis = r.read_bytes(1024)?;
        self.pending_ipis = ipis.into();
        let has_sipi = r.read_bool()?;
        let sipi = r.read_u8()?;
        self.pending_sipi = if has_sipi { Some(sipi) } else { None };
        Ok(())
    }
}

impl Snapshot for LapicCluster {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u32(self.lapics.len() as u32);
        for l in &self.lapics {
            l.save_state(w)?;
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
        let count = r.read_u32()? as usize;
        if count != self.lapics.len() {
            return Err(SnapshotError::InvalidData(format!(
                "LAPIC count mismatch: snapshot has {count}, VM has {}",
                self.lapics.len()
            )));
        }
        let now = Instant::now();
        for (idx, l) in self.lapics.iter_mut().enumerate() {
            l.restore_state(r, version)?;
            if let (Some(armer), Some(dl)) = (&self.timer_armer, l.timer_deadline) {
                let ns = dl.saturating_duration_since(now).as_nanos() as u64;
                armer(idx as u8, Some(ns.max(1)));
            }
        }
        r.finish()
    }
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
        Self {
            apic_id,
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
            timer_start: Instant::now(),
            timer_deadline: None,
            timer_period: Duration::ZERO,
            tsc_deadline: 0,
            tsc_hz: 2_000_000_000,
            pending_ipis: VecDeque::new(),
            pending_sipi: None,
            isr: [0; 8],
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

    fn timer_mode(&self) -> TimerMode {
        match (self.lvt_timer >> 17) & 0x3 {
            1 => TimerMode::Periodic,
            2 => TimerMode::TscDeadline,
            _ => TimerMode::OneShot,
        }
    }

    fn timer_masked(&self) -> bool {
        (self.lvt_timer & (1 << 16)) != 0
    }

    fn ticks_to_duration(&self, ticks: u32) -> Duration {
        let ns = (u128::from(ticks) * u128::from(self.divider()) * 1_000_000_000) / APIC_BUS_HZ;
        Duration::from_nanos(ns.min(u128::from(u64::MAX)) as u64)
    }

    fn elapsed_ticks(&self) -> u64 {
        let elapsed_ns = self.timer_start.elapsed().as_nanos();
        let denom = u128::from(self.divider()) * 1_000_000_000;
        ((elapsed_ns * APIC_BUS_HZ) / denom) as u64
    }

    fn arm_lvt_timer(&mut self) -> Option<u64> {
        let mode = self.timer_mode();
        if mode == TimerMode::TscDeadline {
            if self.tsc_deadline == 0 {
                self.timer_deadline = None;
                return None;
            }
            return self
                .timer_deadline
                .map(|d| d.saturating_duration_since(Instant::now()).as_nanos() as u64);
        }
        if self.timer_init == 0 {
            self.timer_deadline = None;
            self.timer_period = Duration::ZERO;
            return None;
        }
        let period = self.ticks_to_duration(self.timer_init);
        self.timer_period = period;
        let now = Instant::now();
        self.timer_start = now;
        self.timer_deadline = Some(now + period);
        Some(period.as_nanos().min(u128::from(u64::MAX)) as u64)
    }

    /// Arms or disarms TSC-deadline timer (`IA32_TSC_DEADLINE`, MSR `0x6e0`).
    pub fn write_tsc_deadline(&mut self, deadline: u64, now_tsc: u64) -> Option<u64> {
        if self.timer_mode() != TimerMode::TscDeadline || deadline == 0 {
            self.tsc_deadline = 0;
            self.timer_deadline = None;
            return None;
        }
        self.tsc_deadline = deadline;
        let delta_tsc = deadline.saturating_sub(now_tsc);
        let delay_ns = (u128::from(delta_tsc) * 1_000_000_000) / u128::from(self.tsc_hz.max(1));
        let delay_ns = delay_ns.min(u128::from(u64::MAX)) as u64;
        self.timer_deadline = Some(Instant::now() + Duration::from_nanos(delay_ns));
        Some(delay_ns)
    }

    pub fn read_tsc_deadline(&self) -> u64 {
        if self.timer_mode() == TimerMode::TscDeadline {
            self.tsc_deadline
        } else {
            0
        }
    }

    /// Non-destructive check whether this LAPIC has a pending IPI or expired timer IRQ.
    pub fn has_pending_timer(&self) -> bool {
        if !self.pending_ipis.is_empty() {
            return true;
        }
        if self.timer_masked() {
            return false;
        }
        self.timer_deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// Returns a pending IPI or expired timer vector if ready, plus `Some(next_ns)` to re-arm periodic.
    pub fn poll_timer(&mut self) -> (Option<u8>, Option<u64>) {
        let (vec, rearm) = if let Some(vec) = self.pending_ipis.pop_front() {
            (Some(vec), None)
        } else if self.timer_masked() {
            (None, None)
        } else if let Some(deadline) = self.timer_deadline {
            let now = Instant::now();
            if now < deadline {
                (None, None)
            } else {
                let vec = (self.lvt_timer & 0xff) as u8;
                match self.timer_mode() {
                    TimerMode::Periodic if !self.timer_period.is_zero() => {
                        let mut next = deadline + self.timer_period;
                        if next <= now {
                            next = now + self.timer_period;
                        }
                        self.timer_deadline = Some(next);
                        self.timer_start = now;
                        let next_ns = next.saturating_duration_since(now).as_nanos() as u64;
                        (Some(vec), Some(next_ns))
                    }
                    TimerMode::TscDeadline => {
                        self.tsc_deadline = 0;
                        self.timer_deadline = None;
                        (Some(vec), None)
                    }
                    _ => {
                        self.timer_init = 0;
                        self.timer_deadline = None;
                        (Some(vec), None)
                    }
                }
            }
        } else {
            (None, None)
        };
        if let Some(v) = vec {
            self.isr[usize::from(v >> 5)] |= 1 << (v & 31);
        }
        (vec, rearm)
    }

    fn eoi(&mut self) -> Option<u8> {
        for word_idx in (0..8).rev() {
            let word = self.isr[word_idx];
            if word != 0 {
                let bit = 31 - word.leading_zeros() as usize;
                self.isr[word_idx] &= !(1 << bit);
                return Some(((word_idx << 5) | bit) as u8);
            }
        }
        None
    }

    fn mmio_read_local(&self, offset: u64) -> u32 {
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
            0x390 => match self.timer_mode() {
                TimerMode::TscDeadline => 0,
                TimerMode::Periodic => {
                    if self.timer_init == 0 {
                        0
                    } else {
                        let period = u64::from(self.timer_init);
                        (period - (self.elapsed_ticks() % period)) as u32
                    }
                }
                TimerMode::OneShot => self
                    .timer_init
                    .saturating_sub(self.elapsed_ticks().min(u64::from(u32::MAX)) as u32),
            },
            0x3e0 => self.timer_div,
            _ => 0,
        }
    }

    /// Writes a LAPIC register; returns `Some(opt_delay_ns)` if the host timer schedule changed.
    fn mmio_write_local(&mut self, offset: u64, val: u32) -> Option<Option<u64>> {
        match offset {
            0x020 => self.id = val,
            0x080 => self.tpr = val,
            0x0b0 => {} // EOI
            0x0d0 => self.ldr = val,
            0x0e0 => self.dfr = val,
            0x0f0 => self.svr = val,
            0x300 => self.icr_lo = val,
            0x310 => self.icr_hi = val,
            0x320 => {
                let prev_mode = self.timer_mode();
                self.lvt_timer = val;
                if self.timer_mode() != prev_mode {
                    self.tsc_deadline = 0;
                    self.timer_deadline = None;
                }
                if self.timer_mode() != TimerMode::TscDeadline && self.timer_init > 0 {
                    return Some(self.arm_lvt_timer());
                }
            }
            0x350 => self.lvt_lint0 = val,
            0x360 => self.lvt_lint1 = val,
            0x370 => self.lvt_error = val,
            0x380 => {
                self.timer_init = val;
                return Some(self.arm_lvt_timer());
            }
            0x3e0 => self.timer_div = val,
            _ => {}
        }
        None
    }
}

impl Device for Lapic {
    fn mmio_read(&mut self, addr: u64, _size: u8) -> u32 {
        self.mmio_read_local(addr.saturating_sub(LAPIC_BASE))
    }

    fn mmio_write(&mut self, addr: u64, _size: u8, val: u32) {
        let _ = self.mmio_write_local(addr.saturating_sub(LAPIC_BASE), val);
    }
}

/// Multi-vCPU Local APIC cluster routing MMIO/MSR accesses by the calling thread's vCPU ID
/// and delivering INIT/SIPI/Fixed IPIs and per-vCPU timer deadlines.
pub struct LapicCluster {
    lapics: Vec<Lapic>,
    waker: Option<VcpuWaker>,
    timer_armer: Option<TimerArmer>,
    pending_eois: Vec<u8>,
}

impl LapicCluster {
    pub fn new(num_cpus: u8) -> Self {
        let count = num_cpus.max(1);
        let lapics = (0..count).map(Lapic::new_with_id).collect();
        Self {
            lapics,
            waker: None,
            timer_armer: None,
            pending_eois: Vec::new(),
        }
    }

    pub fn drain_eois(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_eois)
    }

    pub fn set_tsc_hz(&mut self, tsc_hz: u64) {
        for l in &mut self.lapics {
            l.tsc_hz = tsc_hz.max(1);
        }
    }

    pub fn set_vcpu_waker(&mut self, waker: VcpuWaker) {
        self.waker = Some(waker);
    }

    pub fn set_timer_armer(&mut self, armer: TimerArmer) {
        self.timer_armer = Some(armer);
    }

    pub fn has_pending(&self, vcpu_id: u8) -> bool {
        self.lapics
            .get(usize::from(vcpu_id))
            .is_some_and(Lapic::has_pending_timer)
    }

    pub fn poll_vector(&mut self, vcpu_id: u8) -> Option<u8> {
        let (vec, rearm_ns) = self
            .lapics
            .get_mut(usize::from(vcpu_id))
            .map_or((None, None), Lapic::poll_timer);
        if let Some(ns) = rearm_ns {
            if let Some(ref armer) = self.timer_armer {
                armer(vcpu_id, Some(ns));
            }
        }
        vec
    }

    pub fn read_tsc_deadline(&self, vcpu_id: u8) -> u64 {
        self.lapics
            .get(usize::from(vcpu_id))
            .map_or(0, Lapic::read_tsc_deadline)
    }

    pub fn write_tsc_deadline(&mut self, vcpu_id: u8, deadline: u64, now_tsc: u64) {
        let Some(l) = self.lapics.get_mut(usize::from(vcpu_id)) else {
            return;
        };
        let arm = l.write_tsc_deadline(deadline, now_tsc);
        if let Some(ref armer) = self.timer_armer {
            armer(vcpu_id, arm);
        }
    }

    pub fn take_sipi(&mut self, vcpu_id: u8) -> Option<u8> {
        self.lapics
            .get_mut(usize::from(vcpu_id))
            .and_then(|l| l.pending_sipi.take())
    }

    /// Injects an x86 MSI/MSI-X message (`0xFEE0_0000` range) into the target vCPU's LAPIC.
    pub fn inject_msi(&mut self, addr: u64, data: u32) {
        if ((addr >> 20) & 0xfff) != 0xfee {
            return;
        }
        let vector = (data & 0xff) as u8;
        if vector < 0x10 {
            return;
        }
        let delivery_mode = (data >> 8) & 0x7;
        if delivery_mode > 1 {
            return;
        }
        let dest_logical = (addr & (1 << 2)) != 0;
        let dest = ((addr >> 12) & 0xff) as usize;

        let mut targets: Vec<usize> = if dest_logical {
            (0..self.lapics.len())
                .filter(|&i| {
                    let ldr_bits = (self.lapics[i].ldr >> 24) as usize;
                    ldr_bits != 0 && (ldr_bits & dest) != 0
                })
                .collect()
        } else if dest == 0xff {
            (0..self.lapics.len()).collect()
        } else if dest < self.lapics.len() {
            vec![dest]
        } else {
            Vec::new()
        };

        if delivery_mode == 1 && targets.len() > 1 {
            targets.truncate(1);
        }

        for idx in targets {
            let lapic = &mut self.lapics[idx];
            if !lapic.pending_ipis.contains(&vector) {
                lapic.pending_ipis.push_back(vector);
            }
            if let Some(ref waker) = self.waker {
                waker(idx as u8);
            }
        }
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

        for idx in targets {
            let Some(lapic) = self.lapics.get_mut(idx) else {
                continue;
            };
            let target_id = lapic.apic_id;
            let woke = match delivery_mode {
                5 => {
                    lapic.pending_sipi = None;
                    false
                }
                6 => {
                    lapic.pending_sipi = Some(vector);
                    true
                }
                0 | 1 => {
                    lapic.pending_ipis.push_back(vector);
                    true
                }
                _ => false,
            };
            if woke {
                if let Some(ref w) = self.waker {
                    w(target_id);
                }
            }
        }
    }
}

impl Device for LapicCluster {
    fn mmio_read(&mut self, addr: u64, _size: u8) -> u32 {
        let offset = addr.saturating_sub(LAPIC_BASE);
        let id = usize::from(current_vcpu_id());
        self.lapics.get(id).map_or(0, |l| l.mmio_read_local(offset))
    }

    fn mmio_write(&mut self, addr: u64, _size: u8, val: u32) {
        let offset = addr.saturating_sub(LAPIC_BASE);
        let sender = current_vcpu_id();
        let id = usize::from(sender);
        let (icr_hi, arm_change, eoi_vec) = if let Some(l) = self.lapics.get_mut(id) {
            let arm = l.mmio_write_local(offset, val);
            let eoi = if offset == 0x0b0 { l.eoi() } else { None };
            (l.icr_hi, arm, eoi)
        } else {
            return;
        };
        if let Some(vec) = eoi_vec {
            self.pending_eois.push(vec);
        }
        if let Some(arm) = arm_change {
            if let Some(ref armer) = self.timer_armer {
                armer(sender, arm);
            }
        }
        if offset == 0x300 {
            self.deliver_icr(sender, val, icr_hi);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lapic_timer_oneshot_periodic_and_tsc_deadline() {
        let mut lapic = Lapic::new_with_id(0);
        lapic.tsc_hz = 2_000_000_000;

        // 1. One-shot mode (vector 0xef, divide by 1)
        let _ = lapic.mmio_write_local(0x3e0, 0x0b); // div = 1
        let _ = lapic.mmio_write_local(0x320, 0xef); // unmasked, oneshot
        let _ = lapic.mmio_write_local(0x380, 25_000); // 1 ms at 25 MHz
        std::thread::sleep(Duration::from_millis(5));
        assert!(lapic.has_pending_timer());
        assert_eq!(lapic.poll_timer(), (Some(0xef), None));
        assert!(!lapic.has_pending_timer());
        assert_eq!(lapic.mmio_read_local(0x390), 0);

        // 2. Periodic mode (bit 17 set, vector 0xec)
        let _ = lapic.mmio_write_local(0x320, (1 << 17) | 0xec);
        let _ = lapic.mmio_write_local(0x380, 25_000); // 1 ms
        std::thread::sleep(Duration::from_millis(5));
        let (vec1, rearm1) = lapic.poll_timer();
        assert_eq!(vec1, Some(0xec));
        assert!(rearm1.is_some());
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(lapic.poll_timer().0, Some(0xec));

        // 3. TSC-deadline mode (bits 18:17 = 10b, vector 0xed)
        let _ = lapic.mmio_write_local(0x320, (2 << 17) | 0xed);
        let arm = lapic.write_tsc_deadline(1_002_000_000, 1_000_000_000); // +1 ms at 2 GHz
        assert_eq!(arm, Some(1_000_000));
        assert_eq!(lapic.read_tsc_deadline(), 1_002_000_000);
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(lapic.poll_timer(), (Some(0xed), None));
        assert_eq!(lapic.read_tsc_deadline(), 0);
    }
}
