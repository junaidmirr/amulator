use amulator_devices::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};
use amulator_devices::Device;
use tracing::warn;

use crate::device::VirtioDevice;
use crate::queue::{VirtQueue, VIRTIO_RING_F_EVENT_IDX};

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_VENDOR_ID: u32 = 0x554d_4156; // "AMUV"
const VIRTIO_F_VERSION_1: u64 = 1 << 32;

const IRQ_USED_BUFFER: u32 = 1 << 0;

/// Transport abstraction so virtio-pci can be added later without changing devices.
pub trait VirtioTransport: Send {
    fn reset(&mut self);
    fn poll_irq(&mut self) -> bool;
    /// Polls for MSI-X `(addr, data)` messages when MSI-X is enabled; `None` uses legacy INTx.
    fn poll_msix(&mut self) -> Option<Vec<(u64, u32)>> {
        None
    }
    fn prepare_snapshot(&mut self) -> SnapResult<()>;
    fn save_transport_state(&self, w: &mut SnapshotWriter) -> SnapResult<()>;
    fn restore_transport_state(
        &mut self,
        r: &mut SnapshotReader<'_>,
        version: u32,
    ) -> SnapResult<()>;
    fn on_post_restore(&mut self);
}

/// VirtIO MMIO v2 (modern) transport implementing `amulator_devices::Device`.
pub struct VirtioMmio {
    device: Box<dyn VirtioDevice>,
    queues: Vec<VirtQueue>,
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    queue_sel: u32,
    status: u32,
    interrupt_status: u32,
}

impl VirtioMmio {
    pub fn new(device: Box<dyn VirtioDevice>) -> Self {
        let queues = device
            .queue_max_sizes()
            .iter()
            .map(|&max| VirtQueue::new(max))
            .collect();
        Self {
            device,
            queues,
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            queue_sel: 0,
            status: 0,
            interrupt_status: 0,
        }
    }

    fn selected_queue(&self) -> Option<&VirtQueue> {
        self.queues.get(self.queue_sel as usize)
    }

    fn selected_queue_mut(&mut self) -> Option<&mut VirtQueue> {
        self.queues.get_mut(self.queue_sel as usize)
    }
}

impl VirtioTransport for VirtioMmio {
    fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features = 0;
        self.driver_features_sel = 0;
        self.queue_sel = 0;
        self.status = 0;
        self.interrupt_status = 0;
        for q in &mut self.queues {
            q.reset();
        }
        self.device.reset();
    }

    fn poll_irq(&mut self) -> bool {
        if self.device.poll(&mut self.queues) {
            self.interrupt_status |= IRQ_USED_BUFFER;
        }
        self.interrupt_status != 0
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

impl Snapshot for VirtioMmio {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u32(self.device.device_type());
        w.write_u32(self.device_features_sel);
        w.write_u64(self.driver_features);
        w.write_u32(self.driver_features_sel);
        w.write_u32(self.queue_sel);
        w.write_u32(self.status);
        w.write_u32(self.interrupt_status);
        w.write_u32(self.queues.len() as u32);
        for q in &self.queues {
            q.save_state(w)?;
        }
        self.device.save_device_state(w)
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
                "virtio-mmio device type mismatch: snapshot {dev_type}, host {}",
                self.device.device_type()
            )));
        }
        self.device_features_sel = r.read_u32()?;
        self.driver_features = r.read_u64()?;
        self.driver_features_sel = r.read_u32()?;
        self.queue_sel = r.read_u32()?;
        self.status = r.read_u32()?;
        self.interrupt_status = r.read_u32()?;
        let qlen = r.read_u32()? as usize;
        if qlen != self.queues.len() {
            return Err(SnapshotError::InvalidBounds("virtio queue count mismatch"));
        }
        for q in &mut self.queues {
            q.restore_state(r, 1)?;
            q.event_idx = (self.driver_features & VIRTIO_RING_F_EVENT_IDX) != 0;
        }
        self.device.ack_features(self.driver_features);
        self.device.restore_device_state(r, 1)
    }
}

impl Device for VirtioMmio {
    fn mmio_read(&mut self, addr: u64, size: u8) -> u32 {
        let addr = addr & 0xfff;
        if addr >= 0x100 {
            let mut buf = [0u8; 4];
            let len = usize::from(size).min(4);
            self.device.read_config(addr - 0x100, &mut buf[..len]);
            return u32::from_le_bytes(buf);
        }

        match addr {
            0x000 => VIRTIO_MMIO_MAGIC,
            0x004 => VIRTIO_MMIO_VERSION,
            0x008 => self.device.device_type(),
            0x00c => VIRTIO_VENDOR_ID,
            0x010 => {
                let features = self.device.features() | VIRTIO_F_VERSION_1;
                match self.device_features_sel {
                    0 => features as u32,
                    1 => (features >> 32) as u32,
                    _ => 0,
                }
            }
            0x034 => self.selected_queue().map_or(0, |q| u32::from(q.max_size)),
            0x044 => self.selected_queue().map_or(0, |q| u32::from(q.ready)),
            0x060 => {
                if self.device.poll(&mut self.queues) {
                    self.interrupt_status |= IRQ_USED_BUFFER;
                }
                self.interrupt_status
            }
            0x070 => self.status,
            0x0fc => 0, // ConfigGeneration
            _ => 0,
        }
    }

    fn mmio_write(&mut self, addr: u64, size: u8, val: u32) {
        let addr = addr & 0xfff;
        if addr >= 0x100 {
            let bytes = val.to_le_bytes();
            let len = usize::from(size).min(4);
            self.device.write_config(addr - 0x100, &bytes[..len]);
            return;
        }

        match addr {
            0x014 => self.device_features_sel = val,
            0x020 => {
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
            0x024 => self.driver_features_sel = val,
            0x030 => self.queue_sel = val,
            0x038 => {
                if let Some(q) = self.selected_queue_mut() {
                    let req = val as u16;
                    q.size = req.min(q.max_size);
                }
            }
            0x044 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.ready = val == 1;
                }
            }
            0x050 => {
                let idx = val as usize;
                if idx < self.queues.len() && self.device.queue_notify(idx, &mut self.queues) {
                    self.interrupt_status |= IRQ_USED_BUFFER;
                }
            }
            0x064 => {
                self.interrupt_status &= !val;
            }
            0x070 => {
                if val == 0 {
                    VirtioTransport::reset(self);
                } else {
                    self.status = val;
                }
            }
            0x080 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.desc_addr = (q.desc_addr & !0xffff_ffff) | u64::from(val);
                }
            }
            0x084 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.desc_addr = (q.desc_addr & 0xffff_ffff) | (u64::from(val) << 32);
                }
            }
            0x090 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.avail_addr = (q.avail_addr & !0xffff_ffff) | u64::from(val);
                }
            }
            0x094 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.avail_addr = (q.avail_addr & 0xffff_ffff) | (u64::from(val) << 32);
                }
            }
            0x0a0 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.used_addr = (q.used_addr & !0xffff_ffff) | u64::from(val);
                }
            }
            0x0a4 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.used_addr = (q.used_addr & 0xffff_ffff) | (u64::from(val) << 32);
                }
            }
            _ => {
                warn!(
                    addr = format_args!("0x{addr:x}"),
                    val, "unhandled virtio-mmio write"
                );
            }
        }
    }
}
