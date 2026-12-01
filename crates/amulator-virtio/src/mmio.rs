use amulator_devices::Device;
use tracing::warn;

use crate::device::VirtioDevice;
use crate::queue::VirtQueue;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_VENDOR_ID: u32 = 0x554d_4156; // "AMUV"
const VIRTIO_F_VERSION_1: u64 = 1 << 32;

const IRQ_USED_BUFFER: u32 = 1 << 0;

/// Transport abstraction so virtio-pci can be added later without changing devices.
pub trait VirtioTransport: Send {
    fn reset(&mut self);
    fn poll_irq(&mut self) -> bool;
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
