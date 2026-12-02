use amulator_devices::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};
use amulator_devices::{Device, PciDevice};

use crate::device::VirtioDevice;
use crate::mmio::VirtioTransport;
use crate::queue::VirtQueue;

const VIRTIO_PCI_VENDOR: u16 = 0x1af4;
const VIRTIO_F_VERSION_1: u64 = 1 << 32;
const BAR0_SIZE: u32 = 0x1000;

/// VirtIO PCI modern (1.x) transport using BAR0 MMIO + legacy INTx.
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
}

impl VirtioPci {
    pub fn new(device: Box<dyn VirtioDevice>, bar0_addr: u32, irq_line: u8) -> Self {
        let queues = device
            .queue_max_sizes()
            .iter()
            .map(|&max| VirtQueue::new(max))
            .collect();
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
            0x74 => 0x0410_0009, // cap_id=9, next=0x00, len=16, cfg_type=4
            0x78 => 0x0000_0000, // bar=0
            0x7c => 0x0000_0300, // offset=0x300
            0x80 => 0x0000_0100, // length=0x100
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
        }
        self.device.ack_features(self.driver_features);
        self.device.restore_device_state(r, 1)
    }
}

impl PciDevice for VirtioPci {
    fn config_read(&self, offset: u16, _size: u8) -> u32 {
        let dword = self.config_dword(offset & !3);
        let shift = (offset & 3) * 8;
        dword >> shift
    }

    fn config_write(&mut self, offset: u16, _size: u8, val: u32) {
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
            0x10 => 0xffffu32 | (u32::from(self.queues.len() as u16) << 16), // msix_config | num_queues
            0x14 => u32::from(self.status) | (u32::from(self.queue_sel) << 16), // status | gen=0 | queue_select
            0x18 => {
                let qsize = self.selected_queue().map_or(0, |q| q.size);
                u32::from(qsize) | (0xffffu32 << 16) // queue_size | queue_msix_vector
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
        if off == 0x100 {
            let idx = val as usize;
            if idx < self.queues.len() && self.device.queue_notify(idx, &mut self.queues) {
                self.isr_status |= 1;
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
