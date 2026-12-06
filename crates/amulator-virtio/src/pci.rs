use amulator_devices::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};
use amulator_devices::{Device, PciDevice};

use crate::device::VirtioDevice;
use crate::mmio::VirtioTransport;
use crate::queue::{VirtQueue, VIRTIO_RING_F_EVENT_IDX};

const VIRTIO_PCI_VENDOR: u16 = 0x1af4;
const VIRTIO_F_VERSION_1: u64 = 1 << 32;
const BAR0_SIZE: u32 = 0x1000;
const MSIX_TABLE_OFF: u64 = 0x400;
const MSIX_PBA_OFF: u64 = 0x800;
const MSIX_MAX_VECTORS: usize = 8;
const VIRTIO_MSI_NO_VECTOR: u16 = 0xffff;

#[derive(Clone, Copy, Debug)]
struct MsixEntry {
    addr_lo: u32,
    addr_hi: u32,
    data: u32,
    ctrl: u32,
}

impl Default for MsixEntry {
    fn default() -> Self {
        Self {
            addr_lo: 0,
            addr_hi: 0,
            data: 0,
            ctrl: 1, // bit 0 = Masked
        }
    }
}

/// VirtIO PCI modern (1.x) transport using BAR0 MMIO + legacy INTx / MSI-X.
pub struct VirtioPci {
    device: Box<dyn VirtioDevice>,
    queues: Vec<VirtQueue>,
    bar0_addr: u32,
    bar0_sizing: bool,
    command: u16,
    irq_line: u8,
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    queue_sel: u16,
    status: u8,
    isr_status: u8,
    msix_enabled: bool,
    msix_function_mask: bool,
    msix_config_vec: u16,
    queue_msix_vecs: Vec<u16>,
    msix_entries: Vec<MsixEntry>,
    msix_pba: u64,
    pending_msix: Vec<u16>,
}

impl VirtioPci {
    pub fn new(device: Box<dyn VirtioDevice>, bar0_addr: u32, irq_line: u8) -> Self {
        let queues: Vec<VirtQueue> = device
            .queue_max_sizes()
            .iter()
            .map(|&max| VirtQueue::new(max))
            .collect();
        let n_vecs = (queues.len() + 1).clamp(1, MSIX_MAX_VECTORS);
        let q_len = queues.len();
        Self {
            device,
            queues,
            bar0_addr: bar0_addr & !(BAR0_SIZE - 1),
            bar0_sizing: false,
            command: 0x0002, // Memory Space Enable
            irq_line,
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            queue_sel: 0,
            status: 0,
            isr_status: 0,
            msix_enabled: false,
            msix_function_mask: false,
            msix_config_vec: VIRTIO_MSI_NO_VECTOR,
            queue_msix_vecs: vec![VIRTIO_MSI_NO_VECTOR; q_len],
            msix_entries: vec![MsixEntry::default(); n_vecs],
            msix_pba: 0,
            pending_msix: Vec::new(),
        }
    }

    fn queue_msix(&mut self, vec_idx: u16) {
        if vec_idx != VIRTIO_MSI_NO_VECTOR
            && usize::from(vec_idx) < self.msix_entries.len()
            && !self.pending_msix.contains(&vec_idx)
        {
            self.pending_msix.push(vec_idx);
        }
    }

    fn flush_pba_unmasked(&mut self) {
        if self.msix_function_mask || self.msix_pba == 0 {
            return;
        }
        for i in 0..self.msix_entries.len() {
            let bit = 1u64 << i;
            if (self.msix_pba & bit) != 0 && (self.msix_entries[i].ctrl & 1) == 0 {
                self.msix_pba &= !bit;
                self.queue_msix(i as u16);
            }
        }
    }

    fn selected_queue(&self) -> Option<&VirtQueue> {
        self.queues.get(self.queue_sel as usize)
    }

    fn selected_queue_mut(&mut self) -> Option<&mut VirtQueue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    fn config_dword(&self, reg: u16) -> u32 {
        let dev_id = 0x1040u16.wrapping_add(self.device.device_type() as u16);
        let class_rev = match self.device.device_type() {
            1 => 0x0200_0001,  // Network controller, rev 1
            2 => 0x0180_0001,  // Mass storage controller, rev 1
            16 => 0x0300_0001, // Display controller, rev 1
            18 => 0x0980_0001, // Input device controller, rev 1
            _ => 0x00ff_0001,  // Misc / RNG, rev 1
        };
        match reg {
            0x00 => u32::from(VIRTIO_PCI_VENDOR) | (u32::from(dev_id) << 16),
            0x04 => u32::from(self.command) | (0x0010 << 16), // Status: Capabilities List
            0x08 => class_rev,
            0x0c => 0x0000_0000, // Header type 0
            0x10 => {
                if self.bar0_sizing {
                    !(BAR0_SIZE - 1)
                } else {
                    self.bar0_addr
                }
            }
            0x2c => u32::from(VIRTIO_PCI_VENDOR) | (self.device.device_type() << 16),
            0x34 => 0x40,                                // Capabilities pointer
            0x3c => u32::from(self.irq_line) | (1 << 8), // Interrupt line + INTA#
            // Cap 1 @ 0x40: COMMON_CFG (type=1, bar=0, off=0x000, len=0x38)
            0x40 => 0x0110_5009, // cap_id=9, next=0x50, len=16, cfg_type=1
            0x44 => 0x0000_0000, // bar=0
            0x48 => 0x0000_0000, // offset=0x000
            0x4c => 0x0000_0038, // length=0x38
            // Cap 2 @ 0x50: NOTIFY_CFG (type=2, bar=0, off=0x100, len=0x4, mult=0)
            0x50 => 0x0214_6409, // cap_id=9, next=0x64, len=20, cfg_type=2
            0x54 => 0x0000_0000, // bar=0
            0x58 => 0x0000_0100, // offset=0x100
            0x5c => 0x0000_0004, // length=0x4
            0x60 => 0x0000_0000, // notify_off_multiplier=0
            // Cap 3 @ 0x64: ISR_CFG (type=3, bar=0, off=0x200, len=0x4)
            0x64 => 0x0310_7409, // cap_id=9, next=0x74, len=16, cfg_type=3
            0x68 => 0x0000_0000, // bar=0
            0x6c => 0x0000_0200, // offset=0x200
            0x70 => 0x0000_0004, // length=0x4
            // Cap 4 @ 0x74: DEVICE_CFG (type=4, bar=0, off=0x300, len=0x100)
            0x74 => 0x0410_8409, // cap_id=9, next=0x84, len=16, cfg_type=4
            0x78 => 0x0000_0000, // bar=0
            0x7c => 0x0000_0300, // offset=0x300
            0x80 => 0x0000_0100, // length=0x100
            // Cap 5 @ 0x84: MSI-X (cap_id=0x11, next=0x00, table_size=N-1, mask, enable)
            0x84 => {
                let table_sz = (self.msix_entries.len().saturating_sub(1) as u32) & 0x7ff;
                0x0011
                    | (table_sz << 16)
                    | (u32::from(self.msix_function_mask) << 30)
                    | (u32::from(self.msix_enabled) << 31)
            }
            0x88 => MSIX_TABLE_OFF as u32, // BIR=0, Table Offset=0x400
            0x8c => MSIX_PBA_OFF as u32,   // BIR=0, PBA Offset=0x800
            _ => 0,
        }
    }
}

impl VirtioTransport for VirtioPci {
    fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features = 0;
        self.driver_features_sel = 0;
        self.queue_sel = 0;
        self.status = 0;
        self.isr_status = 0;
        self.msix_enabled = false;
        self.msix_function_mask = false;
        self.msix_config_vec = VIRTIO_MSI_NO_VECTOR;
        self.queue_msix_vecs.fill(VIRTIO_MSI_NO_VECTOR);
        self.msix_entries.fill(MsixEntry::default());
        self.msix_pba = 0;
        self.pending_msix.clear();
        for q in &mut self.queues {
            q.reset();
        }
        self.device.reset();
    }

    fn poll_irq(&mut self) -> bool {
        if self.device.poll(&mut self.queues) {
            self.isr_status |= 1;
        }
        if self.device.poll_config_irq() {
            self.isr_status |= 2;
        }
        self.isr_status != 0
    }

    fn poll_msix(&mut self) -> Option<Vec<(u64, u32)>> {
        if !self.msix_enabled {
            return None;
        }
        let used_before: Vec<u16> = self.queues.iter().map(VirtQueue::next_used).collect();
        let q_irq = self.device.poll(&mut self.queues);
        let mut any_queue_changed = false;
        for (i, &before) in used_before.iter().enumerate() {
            if self.queues[i].next_used() != before {
                any_queue_changed = true;
                if let Some(&vec) = self.queue_msix_vecs.get(i) {
                    self.queue_msix(vec);
                }
            }
        }
        if q_irq && !any_queue_changed {
            let vecs = self.queue_msix_vecs.clone();
            for vec in vecs {
                self.queue_msix(vec);
            }
        }
        if self.device.poll_config_irq() {
            self.queue_msix(self.msix_config_vec);
        }

        let pending = std::mem::take(&mut self.pending_msix);
        let mut msgs = Vec::new();
        for vec_idx in pending {
            let idx = usize::from(vec_idx);
            let Some(entry) = self.msix_entries.get(idx) else {
                continue;
            };
            if self.msix_function_mask || (entry.ctrl & 1) != 0 {
                self.msix_pba |= 1u64 << idx;
            } else {
                self.msix_pba &= !(1u64 << idx);
                let addr = u64::from(entry.addr_lo) | (u64::from(entry.addr_hi) << 32);
                msgs.push((addr, entry.data));
            }
        }
        Some(msgs)
    }

    fn prepare_snapshot(&mut self) -> SnapResult<()> {
        self.device.prepare_snapshot(&mut self.queues)
    }

    fn save_transport_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        self.save_state(w)
    }

    fn restore_transport_state(
        &mut self,
        r: &mut SnapshotReader<'_>,
        version: u32,
    ) -> SnapResult<()> {
        self.restore_state(r, version)
    }

    fn on_post_restore(&mut self) {
        self.device.on_post_restore();
    }
}

impl Snapshot for VirtioPci {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u32(self.device.device_type());
        w.write_u32(self.bar0_addr);
        w.write_bool(self.bar0_sizing);
        w.write_u16(self.command);
        w.write_u8(self.irq_line);
        w.write_u32(self.device_features_sel);
        w.write_u64(self.driver_features);
        w.write_u32(self.driver_features_sel);
        w.write_u16(self.queue_sel);
        w.write_u8(self.status);
        w.write_u8(self.isr_status);
        w.write_u32(self.queues.len() as u32);
        for q in &self.queues {
            q.save_state(w)?;
        }
        self.device.save_device_state(w)?;
        w.write_bool(self.msix_enabled);
        w.write_bool(self.msix_function_mask);
        w.write_u16(self.msix_config_vec);
        w.write_u64(self.msix_pba);
        for &v in &self.queue_msix_vecs {
            w.write_u16(v);
        }
        w.write_u32(self.msix_entries.len() as u32);
        for e in &self.msix_entries {
            w.write_u32(e.addr_lo);
            w.write_u32(e.addr_hi);
            w.write_u32(e.data);
            w.write_u32(e.ctrl);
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
        let dev_type = r.read_u32()?;
        if dev_type != self.device.device_type() {
            return Err(SnapshotError::InvalidData(format!(
                "virtio-pci device type mismatch: snapshot {dev_type}, host {}",
                self.device.device_type()
            )));
        }
        self.bar0_addr = r.read_u32()?;
        self.bar0_sizing = r.read_bool()?;
        self.command = r.read_u16()?;
        self.irq_line = r.read_u8()?;
        self.device_features_sel = r.read_u32()?;
        self.driver_features = r.read_u64()?;
        self.driver_features_sel = r.read_u32()?;
        self.queue_sel = r.read_u16()?;
        self.status = r.read_u8()?;
        self.isr_status = r.read_u8()?;
        let qlen = r.read_u32()? as usize;
        if qlen != self.queues.len() {
            return Err(SnapshotError::InvalidBounds("virtio queue count mismatch"));
        }
        for q in &mut self.queues {
            q.restore_state(r, 1)?;
            q.event_idx = (self.driver_features & VIRTIO_RING_F_EVENT_IDX) != 0;
        }
        self.device.ack_features(self.driver_features);
        self.device.restore_device_state(r, 1)?;
        if r.remaining() > 0 {
            self.msix_enabled = r.read_bool()?;
            self.msix_function_mask = r.read_bool()?;
            self.msix_config_vec = r.read_u16()?;
            self.msix_pba = r.read_u64()?;
            for v in &mut self.queue_msix_vecs {
                *v = r.read_u16()?;
            }
            let n_entries = r.read_u32()? as usize;
            if n_entries != self.msix_entries.len() {
                return Err(SnapshotError::InvalidBounds("msix entry count mismatch"));
            }
            for e in &mut self.msix_entries {
                e.addr_lo = r.read_u32()?;
                e.addr_hi = r.read_u32()?;
                e.data = r.read_u32()?;
                e.ctrl = r.read_u32()?;
            }
            self.pending_msix.clear();
        }
        Ok(())
    }
}

impl PciDevice for VirtioPci {
    fn config_read(&self, offset: u16, _size: u8) -> u32 {
        let dword = self.config_dword(offset & !3);
        let shift = (offset & 3) * 8;
        dword >> shift
    }

    fn config_write(&mut self, offset: u16, size: u8, val: u32) {
        match offset & !3 {
            0x04 => self.command = val as u16,
            0x10 => {
                if val == 0xffff_ffff {
                    self.bar0_sizing = true;
                } else {
                    self.bar0_sizing = false;
                    if val != 0 {
                        self.bar0_addr = val & !(BAR0_SIZE - 1);
                    }
                }
            }
            0x3c => self.irq_line = val as u8,
            0x84 if offset == 0x86 || (offset == 0x84 && size == 4) => {
                let ctrl = if offset == 0x86 {
                    val as u16
                } else {
                    (val >> 16) as u16
                };
                let was_masked = self.msix_function_mask;
                self.msix_function_mask = (ctrl & (1 << 14)) != 0;
                self.msix_enabled = (ctrl & (1 << 15)) != 0;
                if was_masked && !self.msix_function_mask {
                    self.flush_pba_unmasked();
                }
            }
            _ => {}
        }
    }
}

impl Device for VirtioPci {
    fn mmio_read(&mut self, addr: u64, size: u8) -> u32 {
        let off = addr & 0xfff;
        if (0x300..0x400).contains(&off) {
            let mut buf = [0u8; 4];
            let len = usize::from(size).min(4);
            self.device.read_config(off - 0x300, &mut buf[..len]);
            return u32::from_le_bytes(buf);
        }
        if off == 0x200 {
            if self.device.poll(&mut self.queues) {
                self.isr_status |= 1;
            }
            let val = u32::from(self.isr_status);
            self.isr_status = 0;
            return val;
        }
        if (MSIX_TABLE_OFF..MSIX_TABLE_OFF + (self.msix_entries.len() as u64) * 16).contains(&off) {
            let rel = off - MSIX_TABLE_OFF;
            let entry_idx = (rel / 16) as usize;
            let e = self.msix_entries[entry_idx];
            let dword = match rel & 0xc {
                0x0 => e.addr_lo,
                0x4 => e.addr_hi,
                0x8 => e.data,
                _ => e.ctrl,
            };
            return dword >> ((rel & 3) * 8);
        }
        if (MSIX_PBA_OFF..MSIX_PBA_OFF + 8).contains(&off) {
            let shift = (off - MSIX_PBA_OFF) * 8;
            return (self.msix_pba >> shift) as u32;
        }
        // Common config (0x000..0x038)
        let dword = match off & !3 {
            0x00 => self.device_features_sel,
            0x04 => {
                let f = self.device.features() | VIRTIO_F_VERSION_1;
                match self.device_features_sel {
                    0 => f as u32,
                    1 => (f >> 32) as u32,
                    _ => 0,
                }
            }
            0x08 => self.driver_features_sel,
            0x10 => u32::from(self.msix_config_vec) | (u32::from(self.queues.len() as u16) << 16),
            0x14 => u32::from(self.status) | (u32::from(self.queue_sel) << 16), // status | gen=0 | queue_select
            0x18 => {
                let qsize = self.selected_queue().map_or(0, |q| q.size);
                let qvec = self
                    .queue_msix_vecs
                    .get(usize::from(self.queue_sel))
                    .copied()
                    .unwrap_or(VIRTIO_MSI_NO_VECTOR);
                u32::from(qsize) | (u32::from(qvec) << 16)
            }
            0x1c => {
                let enable = self.selected_queue().map_or(0u16, |q| u16::from(q.ready));
                u32::from(enable) // queue_enable | queue_notify_off=0
            }
            0x20 => self.selected_queue().map_or(0, |q| q.desc_addr as u32),
            0x24 => self
                .selected_queue()
                .map_or(0, |q| (q.desc_addr >> 32) as u32),
            0x28 => self.selected_queue().map_or(0, |q| q.avail_addr as u32),
            0x2c => self
                .selected_queue()
                .map_or(0, |q| (q.avail_addr >> 32) as u32),
            0x30 => self.selected_queue().map_or(0, |q| q.used_addr as u32),
            0x34 => self
                .selected_queue()
                .map_or(0, |q| (q.used_addr >> 32) as u32),
            _ => 0,
        };
        let shift = (off & 3) * 8;
        dword >> shift
    }

    fn mmio_write(&mut self, addr: u64, size: u8, val: u32) {
        let off = addr & 0xfff;
        if (0x300..0x400).contains(&off) {
            let bytes = val.to_le_bytes();
            let len = usize::from(size).min(4);
            self.device.write_config(off - 0x300, &bytes[..len]);
            return;
        }
        if (MSIX_TABLE_OFF..MSIX_TABLE_OFF + (self.msix_entries.len() as u64) * 16).contains(&off) {
            let rel = off - MSIX_TABLE_OFF;
            let entry_idx = (rel / 16) as usize;
            let e = &mut self.msix_entries[entry_idx];
            match rel & 0xc {
                0x0 => e.addr_lo = val,
                0x4 => e.addr_hi = val,
                0x8 => e.data = val,
                _ => {
                    let was_masked = (e.ctrl & 1) != 0;
                    e.ctrl = val;
                    if was_masked && (val & 1) == 0 {
                        self.flush_pba_unmasked();
                    }
                }
            }
            return;
        }
        if off == 0x100 {
            let idx = val as usize;
            let used_before = self.queues.get(idx).map_or(0, VirtQueue::next_used);
            if idx < self.queues.len() && self.device.queue_notify(idx, &mut self.queues) {
                if self.msix_enabled {
                    let _ = used_before;
                    if let Some(&vec) = self.queue_msix_vecs.get(idx) {
                        self.queue_msix(vec);
                    }
                } else {
                    self.isr_status |= 1;
                }
            }
            return;
        }
        // Common config writes (handle 1/2/4-byte fields)
        match off {
            0x00 => self.device_features_sel = val,
            0x08 => self.driver_features_sel = val,
            0x0c => {
                match self.driver_features_sel {
                    0 => {
                        self.driver_features =
                            (self.driver_features & !0xffff_ffff) | u64::from(val);
                    }
                    1 => {
                        self.driver_features =
                            (self.driver_features & 0xffff_ffff) | (u64::from(val) << 32);
                    }
                    _ => {}
                }
                self.device.ack_features(self.driver_features);
                let ev = (self.driver_features & VIRTIO_RING_F_EVENT_IDX) != 0;
                for q in &mut self.queues {
                    q.event_idx = ev;
                }
            }
            0x10 => {
                self.msix_config_vec = val as u16;
            }
            0x14 => {
                let new_status = val as u8;
                if new_status == 0 {
                    VirtioTransport::reset(self);
                } else {
                    self.status = new_status;
                }
                if size == 4 {
                    self.queue_sel = (val >> 16) as u16;
                }
            }
            0x16 => {
                self.queue_sel = val as u16;
            }
            0x18 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.size = (val as u16).min(q.max_size);
                }
                if size == 4 {
                    if let Some(v) = self.queue_msix_vecs.get_mut(usize::from(self.queue_sel)) {
                        *v = (val >> 16) as u16;
                    }
                }
            }
            0x1a => {
                if let Some(v) = self.queue_msix_vecs.get_mut(usize::from(self.queue_sel)) {
                    *v = val as u16;
                }
            }
            0x1c => {
                if let Some(q) = self.selected_queue_mut() {
                    q.ready = (val as u16) == 1;
                }
            }
            0x20 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.desc_addr = (q.desc_addr & !0xffff_ffff) | u64::from(val);
                }
            }
            0x24 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.desc_addr = (q.desc_addr & 0xffff_ffff) | (u64::from(val) << 32);
                }
            }
            0x28 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.avail_addr = (q.avail_addr & !0xffff_ffff) | u64::from(val);
                }
            }
            0x2c => {
                if let Some(q) = self.selected_queue_mut() {
                    q.avail_addr = (q.avail_addr & 0xffff_ffff) | (u64::from(val) << 32);
                }
            }
            0x30 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.used_addr = (q.used_addr & !0xffff_ffff) | u64::from(val);
                }
            }
            0x34 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.used_addr = (q.used_addr & 0xffff_ffff) | (u64::from(val) << 32);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    struct DummyDev {
        pending: Arc<AtomicBool>,
    }

    impl VirtioDevice for DummyDev {
        fn device_type(&self) -> u32 {
            4
        }
        fn features(&self) -> u64 {
            0
        }
        fn queue_max_sizes(&self) -> &[u16] {
            &[16]
        }
        fn read_config(&self, _offset: u64, _data: &mut [u8]) {}
        fn queue_notify(&mut self, _queue_idx: usize, _queues: &mut [VirtQueue]) -> bool {
            false
        }
        fn poll(&mut self, _queues: &mut [VirtQueue]) -> bool {
            self.pending.swap(false, Ordering::AcqRel)
        }
    }

    #[test]
    fn msix_mask_sets_pba_and_delivers_on_unmask() {
        let pending = Arc::new(AtomicBool::new(false));
        let mut pci = VirtioPci::new(
            Box::new(DummyDev {
                pending: pending.clone(),
            }),
            0xd000_0000,
            5,
        );
        let bar = 0xd000_0000u64;

        // Enable MSI-X in PCI config space (offset 0x86, bit 15).
        pci.config_write(0x86, 2, 0x8000);
        // Program queue 0 to use MSI-X vector index 0.
        pci.mmio_write(bar + 0x16, 2, 0);
        pci.mmio_write(bar + 0x1a, 2, 0);
        // Program MSI-X table entry 0 with addr/data while keeping mask bit (ctrl=1).
        pci.mmio_write(bar + MSIX_TABLE_OFF, 4, 0xfee0_0000);
        pci.mmio_write(bar + MSIX_TABLE_OFF + 4, 4, 0);
        pci.mmio_write(bar + MSIX_TABLE_OFF + 8, 4, 0x41);
        pci.mmio_write(bar + MSIX_TABLE_OFF + 12, 4, 1);

        // Trigger completion while masked: no delivery, PBA bit 0 becomes set.
        pending.store(true, Ordering::Release);
        assert_eq!(pci.poll_msix(), Some(Vec::new()));
        assert_eq!(pci.mmio_read(bar + MSIX_PBA_OFF, 4) & 1, 1);

        // Unmask entry 0: PBA bit clears and poll_msix delivers the pending vector.
        pci.mmio_write(bar + MSIX_TABLE_OFF + 12, 4, 0);
        assert_eq!(pci.mmio_read(bar + MSIX_PBA_OFF, 4) & 1, 0);
        assert_eq!(pci.poll_msix(), Some(vec![(0xfee0_0000, 0x41)]));
    }
}
