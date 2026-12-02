use std::sync::{Arc, Mutex};

use crate::bus::Device;
use crate::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};

pub const PCI_CONFIG_ADDR_PORT: u16 = 0x0cf8;
pub const PCI_CONFIG_DATA_PORT: u16 = 0x0cfc;

/// A single PCI function's configuration space.
pub trait PciDevice: Send {
    fn config_read(&self, offset: u16, size: u8) -> u32;
    fn config_write(&mut self, offset: u16, size: u8, val: u32);
}

/// Minimal x86 PCI Type-1 Host Bridge (`0xCF8` / `0xCFC`) with a built-in host bridge at 00:00.0.
pub struct PciHostBridge {
    config_addr: u32,
    devices: Vec<(u8, Arc<Mutex<dyn PciDevice>>)>,
}

impl Default for PciHostBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl PciHostBridge {
    pub fn new() -> Self {
        Self {
            config_addr: 0,
            devices: Vec::new(),
        }
    }

    pub fn add_device(&mut self, dev_num: u8, dev: Arc<Mutex<dyn PciDevice>>) {
        self.devices.push((dev_num, dev));
    }

    fn read_host_bridge(offset: u16) -> u32 {
        match offset & !3 {
            0x00 => 0x1237_8086, // Intel 440FX
            0x04 => 0x0000_0000,
            0x08 => 0x0600_0002, // Host bridge
            0x0c => 0x0000_0000,
            _ => 0,
        }
    }
}

impl Snapshot for PciHostBridge {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u32(self.config_addr);
        Ok(())
    }

    fn restore_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> SnapResult<()> {
        if version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: version,
            });
        }
        self.config_addr = r.read_u32()?;
        r.finish()
    }
}

impl Device for PciHostBridge {
    fn pio_read(&mut self, port: u16, size: u8) -> u32 {
        match port {
            0x0cf8..=0x0cfb => {
                let shift = (port - 0x0cf8) * 8;
                (self.config_addr >> shift) & size_mask(size)
            }
            0x0cfc..=0x0cff => {
                if (self.config_addr & 0x8000_0000) == 0 {
                    return 0xffff_ffff;
                }
                let bus = ((self.config_addr >> 16) & 0xff) as u8;
                let dev = ((self.config_addr >> 11) & 0x1f) as u8;
                let func = ((self.config_addr >> 8) & 0x07) as u8;
                let reg = (self.config_addr & 0xfc) as u16 + (port - 0x0cfc);

                if bus != 0 || func != 0 {
                    return 0xffff_ffff;
                }
                if dev == 0 {
                    let word = Self::read_host_bridge(reg);
                    let shift = (port - 0x0cfc) * 8;
                    return (word >> shift) & size_mask(size);
                }
                if let Some((_, d)) = self.devices.iter().find(|(n, _)| *n == dev) {
                    return d.lock().unwrap().config_read(reg, size) & size_mask(size);
                }
                0xffff_ffff
            }
            _ => 0xffff_ffff,
        }
    }

    fn pio_write(&mut self, port: u16, size: u8, val: u32) {
        match port {
            0x0cf8..=0x0cfb if port == 0x0cf8 && size == 4 => {
                self.config_addr = val;
            }
            0x0cfc..=0x0cff => {
                if (self.config_addr & 0x8000_0000) == 0 {
                    return;
                }
                let bus = ((self.config_addr >> 16) & 0xff) as u8;
                let dev = ((self.config_addr >> 11) & 0x1f) as u8;
                let func = ((self.config_addr >> 8) & 0x07) as u8;
                let reg = (self.config_addr & 0xfc) as u16 + (port - 0x0cfc);
                if bus == 0 && func == 0 && dev > 0 {
                    if let Some((_, d)) = self.devices.iter().find(|(n, _)| *n == dev) {
                        d.lock().unwrap().config_write(reg, size, val);
                    }
                }
            }
            _ => {}
        }
    }
}

const fn size_mask(size: u8) -> u32 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        _ => 0xffff_ffff,
    }
}
