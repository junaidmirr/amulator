//! Intel 82801AA AC97 PCI audio controller (`0x8086:0x2415`) for `snd-intel8x0`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use amulator_devices::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};
use amulator_devices::{Device, PciDevice};
use vm_memory::{Bytes, GuestAddress, GuestMemory, GuestMemoryMmap};

use crate::host::HostAudio;

pub const AC97_PCI_VENDOR: u16 = 0x8086;
pub const AC97_PCI_DEVICE: u16 = 0x2415;
pub const AC97_NAM_BAR_SIZE: u16 = 0x100;
pub const AC97_NABM_BAR_SIZE: u16 = 0x40;
pub const AC97_DEFAULT_NAM_BASE: u16 = 0xc100;
pub const AC97_DEFAULT_NABM_BASE: u16 = 0xc200;

const MAX_BDL_ENTRIES: usize = 32;
/// Target playback ring fill (~20 ms of 48 kHz stereo `i16` = 960 * 2 = 1920 samples).
const TARGET_PLAYBACK_RING_SAMPLES: usize = 1920;
const DMA_TICK_MS: u64 = 4;
const FALLBACK_TICK_SAMPLES: usize = 384; // 4 ms @ 48 kHz stereo

const SR_DCH: u16 = 1 << 0;
const SR_CELV: u16 = 1 << 1;
const SR_LVBCI: u16 = 1 << 2;
const SR_BCIS: u16 = 1 << 3;
const SR_FIFOE: u16 = 1 << 4;
const SR_W1C_MASK: u16 = SR_LVBCI | SR_BCIS | SR_FIFOE;

const CR_RPBM: u8 = 1 << 0;
const CR_RR: u8 = 1 << 1;
const CR_LVBIE: u8 = 1 << 2;
const CR_FEIE: u8 = 1 << 3;
const CR_IOCE: u8 = 1 << 4;

const BDL_CTL_IOC: u32 = 1 << 31;
const BDL_CTL_BUP: u32 = 1 << 30;
const BDL_LEN_MASK: u32 = 0xffff;

const GLOB_STA_PCR: u32 = 1 << 8;
const GLOB_STA_PIINT: u32 = 1 << 5;
const GLOB_STA_POINT: u32 = 1 << 6;
const GLOB_STA_MCINT: u32 = 1 << 7;

#[derive(Debug, Clone)]
struct BmBox {
    bdbar: u32,
    civ: u8,
    lvi: u8,
    sr: u16,
    picb: u16,
    piv: u8,
    cr: u8,
    cur_addr: u32,
    cur_ctl: u32,
    cur_offset_bytes: u32,
    loaded: bool,
}

impl Default for BmBox {
    fn default() -> Self {
        Self {
            bdbar: 0,
            civ: 0,
            lvi: 0,
            sr: SR_DCH,
            picb: 0,
            piv: 1,
            cr: 0,
            cur_addr: 0,
            cur_ctl: 0,
            cur_offset_bytes: 0,
            loaded: false,
        }
    }
}

impl BmBox {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn irq_pending(&self) -> bool {
        let mut active = 0u16;
        if (self.cr & CR_LVBIE) != 0 {
            active |= SR_LVBCI;
        }
        if (self.cr & CR_IOCE) != 0 {
            active |= SR_BCIS;
        }
        if (self.cr & CR_FEIE) != 0 {
            active |= SR_FIFOE;
        }
        (self.sr & active) != 0
    }

    fn save_state(&self, w: &mut SnapshotWriter) {
        w.write_u32(self.bdbar);
        w.write_u8(self.civ);
        w.write_u8(self.lvi);
        w.write_u16(self.sr);
        w.write_u16(self.picb);
        w.write_u8(self.piv);
        w.write_u8(self.cr);
        w.write_u32(self.cur_addr);
        w.write_u32(self.cur_ctl);
        w.write_u32(self.cur_offset_bytes);
        w.write_u8(u8::from(self.loaded));
    }

    fn restore_state(&mut self, r: &mut SnapshotReader<'_>) -> SnapResult<()> {
        self.bdbar = r.read_u32()?;
        self.civ = r.read_u8()? & 0x1f;
        self.lvi = r.read_u8()? & 0x1f;
        self.sr = r.read_u16()?;
        self.picb = r.read_u16()?;
        self.piv = r.read_u8()? & 0x1f;
        self.cr = r.read_u8()?;
        self.cur_addr = r.read_u32()?;
        self.cur_ctl = r.read_u32()?;
        self.cur_offset_bytes = r.read_u32()?;
        self.loaded = r.read_u8()? != 0;
        Ok(())
    }
}

/// Shared inner state of Intel AC97 (`NAM` + `NABM` + PCI config).
pub struct Ac97State {
    mem: Arc<GuestMemoryMmap>,
    host: Arc<HostAudio>,
    nam_base: u16,
    nabm_base: u16,
    bar0_sizing: bool,
    bar1_sizing: bool,
    command: u16,
    irq_line: u8,
    nam_regs: [u16; 64],
    boxes: [BmBox; 3], // 0: PCM In, 1: PCM Out, 2: Mic In
    glob_cnt: u32,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Ac97State {
    fn new(
        mem: Arc<GuestMemoryMmap>,
        host: Arc<HostAudio>,
        nam_base: u16,
        nabm_base: u16,
        irq_line: u8,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let mut s = Self {
            mem,
            host,
            nam_base: nam_base & !(AC97_NAM_BAR_SIZE - 1),
            nabm_base: nabm_base & !(AC97_NABM_BAR_SIZE - 1),
            bar0_sizing: false,
            bar1_sizing: false,
            command: 0x0005, // IO Space + Bus Master
            irq_line,
            nam_regs: [0; 64],
            boxes: [BmBox::default(), BmBox::default(), BmBox::default()],
            glob_cnt: 0x0000_0002,
            waker,
        };
        s.reset_nam();
        s
    }

    fn reset_nam(&mut self) {
        self.nam_regs.fill(0);
        self.nam_regs[1] = 0x0000; // 0x02 Master Vol unmuted
        self.nam_regs[0x04 / 2] = 0x8000;
        self.nam_regs[0x06 / 2] = 0x8000;
        self.nam_regs[0x0e / 2] = 0x8008;
        self.nam_regs[0x10 / 2] = 0x8808;
        self.nam_regs[0x18 / 2] = 0x0808; // PCM Out Vol unmuted
        self.nam_regs[0x26 / 2] = 0x000f; // Powerdown ready (REF/ANL/DAC/ADC)
        self.nam_regs[0x28 / 2] = 0x0000; // Fixed 48 kHz (VRA off)
        self.nam_regs[0x2a / 2] = 0x0000;
        self.nam_regs[0x2c / 2] = 48_000;
        self.nam_regs[0x32 / 2] = 48_000;
        self.nam_regs[0x7c / 2] = 0x8384; // SigmaTel Vendor ID1
        self.nam_regs[0x7e / 2] = 0x7600; // Vendor ID2
    }

    pub fn irq_pending(&self) -> bool {
        self.boxes.iter().any(BmBox::irq_pending)
    }

    pub fn irq_line(&self) -> u8 {
        self.irq_line
    }

    fn sync_host_active(&self) {
        let out_running = (self.boxes[1].cr & CR_RPBM) != 0 && (self.boxes[1].sr & SR_DCH) == 0;
        let in_running = ((self.boxes[0].cr & CR_RPBM) != 0 && (self.boxes[0].sr & SR_DCH) == 0)
            || ((self.boxes[2].cr & CR_RPBM) != 0 && (self.boxes[2].sr & SR_DCH) == 0);
        self.host
            .playback_active
            .store(out_running, Ordering::Relaxed);
        self.host
            .capture_active
            .store(in_running, Ordering::Relaxed);
    }

    fn load_bdl_entry(&mut self, box_idx: usize) -> bool {
        let b = &mut self.boxes[box_idx];
        if b.bdbar == 0 {
            b.sr |= SR_FIFOE | SR_DCH;
            return false;
        }
        let entry_gpa = u64::from(b.bdbar) + u64::from(b.civ) * 8;
        let mut raw = [0u8; 8];
        if self
            .mem
            .read_slice(&mut raw, GuestAddress(entry_gpa))
            .is_err()
        {
            b.sr |= SR_FIFOE | SR_DCH;
            return false;
        }
        let addr = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let ctl = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let samples = (ctl & BDL_LEN_MASK) as u16;
        let byte_len = u64::from(samples) * 2;
        if samples > 0
            && self
                .mem
                .check_address(GuestAddress(u64::from(addr)))
                .is_none()
        {
            b.sr |= SR_FIFOE | SR_DCH;
            return false;
        }
        if byte_len > 0 {
            let end_gpa = u64::from(addr).saturating_add(byte_len - 1);
            if self.mem.check_address(GuestAddress(end_gpa)).is_none() {
                b.sr |= SR_FIFOE | SR_DCH;
                return false;
            }
        }
        b.cur_addr = addr;
        b.cur_ctl = ctl;
        b.cur_offset_bytes = 0;
        b.picb = samples;
        b.piv = (b.civ + 1) & 0x1f;
        b.loaded = true;
        true
    }

    fn finish_bdl_entry(&mut self, box_idx: usize) -> bool {
        let mut raise_irq = false;
        let b = &mut self.boxes[box_idx];
        if (b.cur_ctl & BDL_CTL_IOC) != 0 && (b.cr & CR_IOCE) != 0 {
            b.sr |= SR_BCIS;
            raise_irq = true;
        }
        if b.civ == b.lvi {
            if (b.cr & CR_LVBIE) != 0 {
                b.sr |= SR_LVBCI;
                raise_irq = true;
            }
            if (b.cur_ctl & BDL_CTL_BUP) != 0 {
                // BUP=1: repeat silence until new LVI or stop, stay halted on last valid.
                b.sr |= SR_DCH | SR_CELV;
            } else {
                b.sr |= SR_DCH | SR_CELV;
            }
            b.loaded = false;
            if raise_irq {
                if let Some(ref waker) = self.waker {
                    waker();
                }
            }
            return false;
        }
        b.civ = (b.civ + 1) & 0x1f;
        b.piv = (b.civ + 1) & 0x1f;
        b.loaded = false;
        if raise_irq {
            if let Some(ref waker) = self.waker {
                waker();
            }
        }
        true
    }

    /// Advances playback and capture DMA by up to one tick. Safe to call from tests or worker.
    pub fn step_dma(&mut self) {
        self.step_playback_box();
        self.step_capture_box(0);
        self.step_capture_box(2);
        self.sync_host_active();
    }

    fn step_playback_box(&mut self) {
        // If no CoreAudio output device is open, drain at 48 kHz wall rate so guest progresses.
        if !self.host.host_clock_paced.load(Ordering::Relaxed)
            && !self.host.playback_ring.is_empty()
        {
            let mut sink = [0i16; FALLBACK_TICK_SAMPLES];
            let avail = self.host.playback_ring.len().min(FALLBACK_TICK_SAMPLES);
            let popped = self.host.playback_ring.pop_slice(&mut sink[..avail]);
            if popped > 0 {
                self.host
                    .playback_samples
                    .fetch_add(popped as u64, Ordering::Relaxed);
                let peak = sink[..popped]
                    .iter()
                    .map(|s| s.unsigned_abs())
                    .max()
                    .unwrap_or(0);
                let _ = self
                    .host
                    .playback_peak_abs
                    .fetch_max(peak, Ordering::Relaxed);
            }
        }
        if (self.boxes[1].cr & CR_RPBM) == 0 || (self.boxes[1].sr & SR_DCH) != 0 {
            return;
        }

        let mut budget = TARGET_PLAYBACK_RING_SAMPLES.saturating_sub(self.host.playback_ring.len());
        if budget == 0 {
            return;
        }

        // Bound BDL entries processed per tick to prevent infinite loops on 0-length BDLs.
        for _ in 0..MAX_BDL_ENTRIES {
            if budget == 0 {
                break;
            }
            if !self.boxes[1].loaded && !self.load_bdl_entry(1) {
                break;
            }
            let avail_samples = usize::from(self.boxes[1].picb);
            if avail_samples == 0 {
                if !self.finish_bdl_entry(1) {
                    break;
                }
                continue;
            }
            let take = avail_samples.min(budget);
            let gpa = u64::from(self.boxes[1].cur_addr) + u64::from(self.boxes[1].cur_offset_bytes);
            let mut bytes = vec![0u8; take * 2];
            if self.mem.read_slice(&mut bytes, GuestAddress(gpa)).is_err() {
                self.boxes[1].sr |= SR_FIFOE | SR_DCH;
                break;
            }
            let mut samples = Vec::with_capacity(take);
            for chunk in bytes.chunks_exact(2) {
                samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
            }
            let pushed = self.host.playback_ring.push_slice(&samples);
            self.boxes[1].picb = self.boxes[1].picb.saturating_sub(pushed as u16);
            self.boxes[1].cur_offset_bytes = self.boxes[1]
                .cur_offset_bytes
                .saturating_add((pushed * 2) as u32);
            budget = budget.saturating_sub(pushed);

            if self.boxes[1].picb == 0 && !self.finish_bdl_entry(1) {
                break;
            }
        }
    }

    fn step_capture_box(&mut self, box_idx: usize) {
        if (self.boxes[box_idx].cr & CR_RPBM) == 0 || (self.boxes[box_idx].sr & SR_DCH) != 0 {
            return;
        }
        let mut budget = FALLBACK_TICK_SAMPLES;
        for _ in 0..MAX_BDL_ENTRIES {
            if budget == 0 {
                break;
            }
            if !self.boxes[box_idx].loaded && !self.load_bdl_entry(box_idx) {
                break;
            }
            let avail_samples = usize::from(self.boxes[box_idx].picb);
            if avail_samples == 0 {
                if !self.finish_bdl_entry(box_idx) {
                    break;
                }
                continue;
            }
            let take = avail_samples.min(budget);
            let mut samples = vec![0i16; take];
            let _ = self.host.capture_ring.pop_slice(&mut samples);
            let mut bytes = Vec::with_capacity(take * 2);
            for s in samples {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            let gpa = u64::from(self.boxes[box_idx].cur_addr)
                + u64::from(self.boxes[box_idx].cur_offset_bytes);
            if self.mem.write_slice(&bytes, GuestAddress(gpa)).is_err() {
                self.boxes[box_idx].sr |= SR_FIFOE | SR_DCH;
                break;
            }
            self.boxes[box_idx].picb = self.boxes[box_idx].picb.saturating_sub(take as u16);
            self.boxes[box_idx].cur_offset_bytes = self.boxes[box_idx]
                .cur_offset_bytes
                .saturating_add((take * 2) as u32);
            budget = budget.saturating_sub(take);

            if self.boxes[box_idx].picb == 0 && !self.finish_bdl_entry(box_idx) {
                break;
            }
        }
    }

    fn nam_read(&self, off: u16, size: u8) -> u32 {
        let reg = (off as usize) & !1;
        if reg >= 128 {
            return 0;
        }
        let val = u32::from(self.nam_regs[reg / 2]);
        match size {
            1 => {
                if (off & 1) == 0 {
                    val & 0xff
                } else {
                    (val >> 8) & 0xff
                }
            }
            2 => val,
            4 => {
                let hi = self.nam_regs.get(reg / 2 + 1).copied().map_or(0, u32::from);
                val | (hi << 16)
            }
            _ => val,
        }
    }

    fn nam_write(&mut self, off: u16, size: u8, val: u32) {
        let reg = (off as usize) & !1;
        if reg >= 128 {
            return;
        }
        if reg == 0x00 {
            self.reset_nam();
            return;
        }
        // Keep vendor IDs, fixed 48 kHz rate, and powerdown ready bits intact.
        match reg {
            0x26 => {
                self.nam_regs[reg / 2] = (val as u16 & !0x000f) | 0x000f;
            }
            0x28 | 0x2a | 0x7c | 0x7e => {}
            0x2c | 0x32 => {
                self.nam_regs[reg / 2] = 48_000;
            }
            _ => {
                if size == 4 && reg / 2 + 1 < self.nam_regs.len() {
                    self.nam_regs[reg / 2] = val as u16;
                    self.nam_regs[reg / 2 + 1] = (val >> 16) as u16;
                } else {
                    self.nam_regs[reg / 2] = val as u16;
                }
            }
        }
    }

    fn box_read(&self, box_idx: usize, reg: u16, size: u8) -> u32 {
        let b = &self.boxes[box_idx];
        let dword = match reg & !3 {
            0x00 => b.bdbar,
            0x04 => u32::from(b.civ) | (u32::from(b.lvi) << 8) | (u32::from(b.sr) << 16),
            0x08 => u32::from(b.picb) | (u32::from(b.piv) << 16) | (u32::from(b.cr) << 24),
            _ => 0,
        };
        let shift = (reg & 3) * 8;
        let mask = match size {
            1 => 0xff,
            2 => 0xffff,
            _ => u32::MAX,
        };
        (dword >> shift) & mask
    }

    fn box_write(&mut self, box_idx: usize, reg: u16, size: u8, val: u32) {
        if reg < 4 {
            let shift = (reg & 3) * 8;
            let mask = match size {
                1 => 0xffu32 << shift,
                2 => 0xffffu32 << shift,
                _ => u32::MAX,
            };
            let new_bdbar = (self.boxes[box_idx].bdbar & !mask) | ((val << shift) & mask);
            self.boxes[box_idx].bdbar = new_bdbar & !0x7;
            return;
        }
        // Dispatch byte-by-byte for 0x04..0x0b so 1/2/4-byte writes behave identically.
        let n = usize::from(size.clamp(1, 4));
        for i in 0..n {
            let r = reg + i as u16;
            let byte = ((val >> (i * 8)) & 0xff) as u8;
            match r {
                0x05 => {
                    let lvi = byte & 0x1f;
                    let b = &mut self.boxes[box_idx];
                    b.lvi = lvi;
                    if (b.cr & CR_RPBM) != 0 && (b.sr & SR_DCH) != 0 && b.civ != lvi {
                        b.sr &= !(SR_DCH | SR_CELV);
                        b.civ = (b.civ + 1) & 0x1f;
                        b.piv = (b.civ + 1) & 0x1f;
                        b.loaded = false;
                    }
                }
                0x06 => {
                    self.boxes[box_idx].sr &= !(u16::from(byte) & SR_W1C_MASK);
                }
                0x07 => {
                    self.boxes[box_idx].sr &= !((u16::from(byte) << 8) & SR_W1C_MASK);
                }
                0x0b => {
                    if (byte & CR_RR) != 0 {
                        self.boxes[box_idx].reset();
                        if box_idx == 1 {
                            self.host.playback_ring.clear();
                        } else {
                            self.host.capture_ring.clear();
                        }
                        self.sync_host_active();
                        return;
                    }
                    let b = &mut self.boxes[box_idx];
                    b.cr = byte & !CR_RR;
                    if (b.cr & CR_RPBM) != 0 {
                        b.sr &= !(SR_DCH | SR_CELV);
                    } else {
                        b.sr |= SR_DCH;
                    }
                    self.sync_host_active();
                }
                _ => {}
            }
        }
    }

    fn nabm_read(&self, off: u16, size: u8) -> u32 {
        if off < 0x2c {
            let box_idx = usize::from(off / 0x10);
            let reg = off % 0x10;
            return self.box_read(box_idx, reg, size);
        }
        match off {
            0x2c => self.glob_cnt,
            0x30 => {
                let mut sta = GLOB_STA_PCR;
                if self.boxes[0].irq_pending() {
                    sta |= GLOB_STA_PIINT;
                }
                if self.boxes[1].irq_pending() {
                    sta |= GLOB_STA_POINT;
                }
                if self.boxes[2].irq_pending() {
                    sta |= GLOB_STA_MCINT;
                }
                sta
            }
            0x34 => 0, // ACC_SEMA free
            _ => 0,
        }
    }

    fn nabm_write(&mut self, off: u16, size: u8, val: u32) {
        // 0x2c..0x2f is GLOB_CNT, not box 2's registers!
        if off == 0x2c {
            // Bit 2 (warm reset) is self-clearing.
            self.glob_cnt = val & !0x04;
            if (val & 0x02) == 0 {
                for b in &mut self.boxes {
                    b.reset();
                }
                self.reset_nam();
                self.sync_host_active();
            }
            return;
        }
        if off < 0x2c {
            let box_idx = usize::from(off / 0x10);
            let reg = off % 0x10;
            self.box_write(box_idx, reg, size, val);
            return;
        }
        if off == 0x30 {
            // Writing GLOB_STA clears latched W1C status if requested.
            if (val & GLOB_STA_PIINT) != 0 {
                self.boxes[0].sr &= !SR_W1C_MASK;
            }
            if (val & GLOB_STA_POINT) != 0 {
                self.boxes[1].sr &= !SR_W1C_MASK;
            }
            if (val & GLOB_STA_MCINT) != 0 {
                self.boxes[2].sr &= !SR_W1C_MASK;
            }
        }
    }
}

/// PCI + PIO wrapper for Intel AC97 (`8086:2415`) with a background DMA pump thread.
pub struct Ac97Pci {
    state: Arc<Mutex<Ac97State>>,
    wake_cv: Arc<Condvar>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Ac97Pci {
    pub fn new(
        mem: Arc<GuestMemoryMmap>,
        host: Arc<HostAudio>,
        nam_base: u16,
        nabm_base: u16,
        irq_line: u8,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let state = Arc::new(Mutex::new(Ac97State::new(
            mem,
            host.clone(),
            nam_base,
            nabm_base,
            irq_line,
            waker,
        )));
        let wake_cv = Arc::new(Condvar::new());
        let stop = Arc::new(AtomicBool::new(false));
        let st_c = state.clone();
        let cv_c = wake_cv.clone();
        let stop_c = stop.clone();
        let host_c = host;
        let worker = std::thread::Builder::new()
            .name("amulator-ac97".to_string())
            .spawn(move || {
                let mut stream_playing = false;
                let mut idle_since: Option<Instant> = None;
                let mut guard = st_c.lock().unwrap();
                while !stop_c.load(Ordering::Acquire) {
                    let any_running = guard
                        .boxes
                        .iter()
                        .any(|b| (b.cr & CR_RPBM) != 0 && (b.sr & SR_DCH) == 0);
                    let ring_nonempty = !host_c.playback_ring.is_empty();
                    if !any_running && !ring_nonempty {
                        if stream_playing {
                            let since = *idle_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= Duration::from_secs(1) {
                                host_c.set_output_playing(false);
                                stream_playing = false;
                                idle_since = None;
                            } else {
                                drop(guard);
                                std::thread::sleep(Duration::from_millis(50));
                                guard = st_c.lock().unwrap();
                                continue;
                            }
                        }
                        guard = cv_c.wait(guard).unwrap();
                        continue;
                    }
                    idle_since = None;
                    let out_running =
                        (guard.boxes[1].cr & CR_RPBM) != 0 && (guard.boxes[1].sr & SR_DCH) == 0;
                    if out_running && !stream_playing {
                        host_c.set_output_playing(true);
                        stream_playing = true;
                    }
                    guard.step_dma();
                    drop(guard);
                    std::thread::sleep(Duration::from_millis(DMA_TICK_MS));
                    guard = st_c.lock().unwrap();
                }
            })
            .ok();
        Self {
            state,
            wake_cv,
            stop,
            worker,
        }
    }

    pub fn poll_irq(&self) -> Option<u8> {
        let guard = self.state.lock().unwrap();
        if guard.irq_pending() {
            Some(guard.irq_line())
        } else {
            None
        }
    }
}

impl Drop for Ac97Pci {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake_cv.notify_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Device for Ac97Pci {
    fn pio_read(&mut self, port: u16, size: u8) -> u32 {
        let guard = self.state.lock().unwrap();
        if port >= guard.nam_base && port < guard.nam_base + AC97_NAM_BAR_SIZE {
            guard.nam_read(port - guard.nam_base, size)
        } else if port >= guard.nabm_base && port < guard.nabm_base + AC97_NABM_BAR_SIZE {
            guard.nabm_read(port - guard.nabm_base, size)
        } else {
            0
        }
    }

    fn pio_write(&mut self, port: u16, size: u8, val: u32) {
        let mut guard = self.state.lock().unwrap();
        if port >= guard.nam_base && port < guard.nam_base + AC97_NAM_BAR_SIZE {
            let off = port - guard.nam_base;
            guard.nam_write(off, size, val);
        } else if port >= guard.nabm_base && port < guard.nabm_base + AC97_NABM_BAR_SIZE {
            let off = port - guard.nabm_base;
            guard.nabm_write(off, size, val);
            let any_running = guard
                .boxes
                .iter()
                .any(|b| (b.cr & CR_RPBM) != 0 && (b.sr & SR_DCH) == 0);
            if any_running {
                self.wake_cv.notify_all();
            }
        }
    }
}

impl PciDevice for Ac97Pci {
    fn config_read(&self, offset: u16, size: u8) -> u32 {
        let guard = self.state.lock().unwrap();
        let dword = match offset & !3 {
            0x00 => (u32::from(AC97_PCI_DEVICE) << 16) | u32::from(AC97_PCI_VENDOR),
            0x04 => u32::from(guard.command),
            0x08 => 0x0401_0001, // Multimedia Audio Controller (AC97)
            0x0c => 0x0000_0000,
            0x10 => {
                if guard.bar0_sizing {
                    !(u32::from(AC97_NAM_BAR_SIZE) - 1) | 1
                } else {
                    u32::from(guard.nam_base) | 1
                }
            }
            0x14 => {
                if guard.bar1_sizing {
                    !(u32::from(AC97_NABM_BAR_SIZE) - 1) | 1
                } else {
                    u32::from(guard.nabm_base) | 1
                }
            }
            0x2c => (u32::from(AC97_PCI_DEVICE) << 16) | u32::from(AC97_PCI_VENDOR),
            0x3c => (0x01 << 8) | u32::from(guard.irq_line),
            _ => 0,
        };
        let shift = (offset & 3) * 8;
        let mask = match size {
            1 => 0xff,
            2 => 0xffff,
            _ => u32::MAX,
        };
        (dword >> shift) & mask
    }

    fn config_write(&mut self, offset: u16, _size: u8, val: u32) {
        let mut guard = self.state.lock().unwrap();
        match offset & !3 {
            0x04 => guard.command = val as u16,
            0x10 => {
                if val == 0xffff_ffff {
                    guard.bar0_sizing = true;
                } else {
                    guard.bar0_sizing = false;
                    guard.nam_base = (val as u16) & !(AC97_NAM_BAR_SIZE - 1);
                }
            }
            0x14 => {
                if val == 0xffff_ffff {
                    guard.bar1_sizing = true;
                } else {
                    guard.bar1_sizing = false;
                    guard.nabm_base = (val as u16) & !(AC97_NABM_BAR_SIZE - 1);
                }
            }
            0x3c => guard.irq_line = val as u8,
            _ => {}
        }
    }
}

impl Snapshot for Ac97Pci {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        let guard = self.state.lock().unwrap();
        w.write_u16(guard.nam_base);
        w.write_u16(guard.nabm_base);
        w.write_u16(guard.command);
        w.write_u8(guard.irq_line);
        w.write_u32(guard.glob_cnt);
        for &r in &guard.nam_regs {
            w.write_u16(r);
        }
        for b in &guard.boxes {
            b.save_state(w);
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
        let mut guard = self.state.lock().unwrap();
        guard.nam_base = r.read_u16()? & !(AC97_NAM_BAR_SIZE - 1);
        guard.nabm_base = r.read_u16()? & !(AC97_NABM_BAR_SIZE - 1);
        guard.command = r.read_u16()?;
        guard.irq_line = r.read_u8()?;
        guard.glob_cnt = r.read_u32()?;
        for slot in &mut guard.nam_regs {
            *slot = r.read_u16()?;
        }
        for b in &mut guard.boxes {
            b.restore_state(r)?;
        }
        guard.host.playback_ring.clear();
        guard.host.capture_ring.clear();
        guard.sync_host_active();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_mem() -> Arc<GuestMemoryMmap> {
        Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x4_0000)]).unwrap())
    }

    fn test_host_null() -> Arc<HostAudio> {
        HostAudio::open_null()
    }

    #[test]
    fn ac97_playback_bdl_advances_civ_picb_and_raises_ioc() {
        let mem = test_mem();
        let host = test_host_null();
        let mut st = Ac97State::new(
            mem.clone(),
            host.clone(),
            AC97_DEFAULT_NAM_BASE,
            AC97_DEFAULT_NABM_BASE,
            11,
            None,
        );

        // Write 2 BDL entries at 0x1000: 256 samples each, entry 0 has IOC.
        let buf0 = 0x1_0000u32;
        let buf1 = 0x1_2000u32;
        for i in 0..256u32 {
            mem.write_slice(
                &(1000i16).to_le_bytes(),
                GuestAddress(u64::from(buf0 + i * 2)),
            )
            .unwrap();
            mem.write_slice(
                &(-2000i16).to_le_bytes(),
                GuestAddress(u64::from(buf1 + i * 2)),
            )
            .unwrap();
        }
        // Entry 0
        mem.write_slice(&buf0.to_le_bytes(), GuestAddress(0x1000))
            .unwrap();
        mem.write_slice(&(256u32 | BDL_CTL_IOC).to_le_bytes(), GuestAddress(0x1004))
            .unwrap();
        // Entry 1
        mem.write_slice(&buf1.to_le_bytes(), GuestAddress(0x1008))
            .unwrap();
        mem.write_slice(&(256u32 | BDL_CTL_IOC).to_le_bytes(), GuestAddress(0x100c))
            .unwrap();

        st.nabm_write(0x10, 4, 0x1000); // PO_BDBAR
        st.nabm_write(0x15, 1, 1); // PO_LVI = 1
        st.nabm_write(0x1b, 1, u32::from(CR_RPBM | CR_IOCE | CR_LVBIE));

        // Step until both entries complete.
        for _ in 0..5 {
            st.step_dma();
        }
        assert!(st.irq_pending());
        assert_ne!(st.nabm_read(0x16, 2) as u16 & SR_BCIS, 0);
        assert_ne!(st.nabm_read(0x16, 2) as u16 & SR_LVBCI, 0);
        assert_ne!(st.nabm_read(0x16, 2) as u16 & SR_DCH, 0);
        assert_eq!(st.nabm_read(0x14, 1), 1); // CIV == LVI == 1
        assert_eq!(st.nabm_read(0x18, 2), 0); // PICB == 0
        assert_eq!(host.stats().playback_samples, 512);
        assert_eq!(host.stats().playback_peak_abs, 2000);
    }

    #[test]
    fn ac97_fuzz_bad_bdl_zero_len_oob_and_snapshot_roundtrip() {
        let mem = test_mem();
        let host = test_host_null();
        let mut ac97 = Ac97Pci::new(
            mem.clone(),
            host,
            AC97_DEFAULT_NAM_BASE,
            AC97_DEFAULT_NABM_BASE,
            11,
            None,
        );

        // 1) Out-of-bounds BDBAR -> FIFOE + DCH, never panics.
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x10, 4, 0xffff_f000);
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x1b, 1, u32::from(CR_RPBM));
        ac97.state.lock().unwrap().step_dma();
        let sr = ac97.pio_read(AC97_DEFAULT_NABM_BASE + 0x16, 2) as u16;
        assert_ne!(sr & SR_FIFOE, 0);
        assert_ne!(sr & SR_DCH, 0);

        // 2) Reset box and feed 32 zero-length BDL entries -> bounded, never hangs.
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x1b, 1, u32::from(CR_RR));
        for i in 0..32u64 {
            mem.write_slice(&0x20000u32.to_le_bytes(), GuestAddress(0x2000 + i * 8))
                .unwrap();
            mem.write_slice(&0u32.to_le_bytes(), GuestAddress(0x2004 + i * 8))
                .unwrap();
        }
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x10, 4, 0x2000);
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x15, 1, 31);
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x1b, 1, u32::from(CR_RPBM));
        ac97.state.lock().unwrap().step_dma();
        let sr2 = ac97.pio_read(AC97_DEFAULT_NABM_BASE + 0x16, 2) as u16;
        assert_ne!(sr2 & SR_DCH, 0);

        // 3) Out-of-bounds buffer pointer inside valid BDL -> FIFOE + DCH.
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x1b, 1, u32::from(CR_RR));
        mem.write_slice(&0x0fff_0000u32.to_le_bytes(), GuestAddress(0x2000))
            .unwrap();
        mem.write_slice(&128u32.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x10, 4, 0x2000);
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x15, 1, 0xff); // masked to 31
        assert_eq!(ac97.pio_read(AC97_DEFAULT_NABM_BASE + 0x15, 1), 31);
        ac97.pio_write(AC97_DEFAULT_NABM_BASE + 0x1b, 1, u32::from(CR_RPBM));
        ac97.state.lock().unwrap().step_dma();
        assert_ne!(
            ac97.pio_read(AC97_DEFAULT_NABM_BASE + 0x16, 2) as u16 & SR_FIFOE,
            0
        );

        // 4) Snapshot save/restore roundtrip.
        let mut w = SnapshotWriter::new();
        ac97.save_state(&mut w).unwrap();
        let bytes = w.into_vec();
        let mut r = SnapshotReader::new(&bytes);
        ac97.restore_state(&mut r, 1).unwrap();
        r.finish().unwrap();
        assert_eq!(ac97.pio_read(AC97_DEFAULT_NABM_BASE + 0x15, 1), 31);
    }
}
