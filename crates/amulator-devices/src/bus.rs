use std::sync::{Arc, Mutex};

/// A virtual device attached to PIO and/or MMIO address ranges.
pub trait Device: Send {
    fn pio_read(&mut self, _port: u16, _size: u8) -> u32 {
        0xffff_ffff
    }

    fn pio_write(&mut self, _port: u16, _size: u8, _val: u32) {}

    fn mmio_read(&mut self, _addr: u64, _size: u8) -> u32 {
        0xffff_ffff
    }

    fn mmio_write(&mut self, _addr: u64, _size: u8, _val: u32) {}
}

struct PioEntry {
    base: u16,
    end: u16, // inclusive
    dev: Arc<Mutex<dyn Device>>,
}

struct MmioEntry {
    base: u64,
    end: u64, // inclusive
    dev: Arc<Mutex<dyn Device>>,
}

/// Simple PIO and MMIO device bus.
#[derive(Default)]
pub struct Bus {
    pio: Vec<PioEntry>,
    mmio: Vec<MmioEntry>,
}

impl Bus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a device for `[base, base + len)`.
    pub fn register_pio(&mut self, base: u16, len: u16, dev: Arc<Mutex<dyn Device>>) {
        if len == 0 {
            return;
        }
        let end = base.saturating_add(len - 1);
        self.pio.push(PioEntry { base, end, dev });
    }

    /// Registers a device for `[base, base + len)`.
    pub fn register_mmio(&mut self, base: u64, len: u64, dev: Arc<Mutex<dyn Device>>) {
        if len == 0 {
            return;
        }
        let end = base.saturating_add(len - 1);
        self.mmio.push(MmioEntry { base, end, dev });
    }

    pub fn pio_read(&self, port: u16, size: u8) -> Option<u32> {
        let entry = self.pio.iter().find(|e| port >= e.base && port <= e.end)?;
        let val = entry.dev.lock().unwrap().pio_read(port, size);
        Some(val)
    }

    pub fn pio_write(&self, port: u16, size: u8, val: u32) -> bool {
        let Some(entry) = self.pio.iter().find(|e| port >= e.base && port <= e.end) else {
            return false;
        };
        entry.dev.lock().unwrap().pio_write(port, size, val);
        true
    }

    pub fn mmio_read(&self, addr: u64, size: u8) -> Option<u32> {
        let entry = self.mmio.iter().find(|e| addr >= e.base && addr <= e.end)?;
        let val = entry.dev.lock().unwrap().mmio_read(addr, size);
        Some(val)
    }

    pub fn mmio_write(&self, addr: u64, size: u8, val: u32) -> bool {
        let Some(entry) = self.mmio.iter().find(|e| addr >= e.base && addr <= e.end) else {
            return false;
        };
        entry.dev.lock().unwrap().mmio_write(addr, size, val);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyDev(u32);
    impl Device for DummyDev {
        fn pio_read(&mut self, _port: u16, _size: u8) -> u32 {
            self.0
        }
        fn pio_write(&mut self, _port: u16, _size: u8, val: u32) {
            self.0 = val;
        }
        fn mmio_read(&mut self, _addr: u64, _size: u8) -> u32 {
            self.0 + 1
        }
        fn mmio_write(&mut self, _addr: u64, _size: u8, val: u32) {
            self.0 = val;
        }
    }

    #[test]
    fn bus_routes_pio_and_mmio() {
        let mut bus = Bus::new();
        let dev = Arc::new(Mutex::new(DummyDev(10)));
        bus.register_pio(0x3f8, 8, dev.clone());
        bus.register_mmio(0xfee0_0000, 0x1000, dev);

        assert_eq!(bus.pio_read(0x3f8, 1), Some(10));
        assert!(bus.pio_write(0x3ff, 1, 42));
        assert_eq!(bus.pio_read(0x3f8, 1), Some(42));
        assert_eq!(bus.pio_read(0x2f8, 1), None);

        assert_eq!(bus.mmio_read(0xfee0_0020, 4), Some(43));
        assert!(bus.mmio_write(0xfee0_00b0, 4, 99));
        assert_eq!(bus.mmio_read(0xfee0_0020, 4), Some(100));
        assert_eq!(bus.mmio_read(0xfee0_1000, 4), None);
    }
}
