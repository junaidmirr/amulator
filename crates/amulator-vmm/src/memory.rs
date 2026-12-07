use std::sync::Arc;

use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend as _, GuestMemoryMmap};

use crate::error::{Result, VmmError};

const PAGE_SIZE: usize = 4096;
pub const MMIO_HOLE_START: usize = 0xc000_0000;
pub const MMIO_HOLE_END: u64 = 0x1_0000_0000;

/// Page-aligned guest RAM backed by `vm_memory::GuestMemoryMmap`.
pub struct GuestMemory {
    inner: Arc<GuestMemoryMmap>,
    size: usize,
    base: GuestAddress,
}

impl GuestMemory {
    /// Allocates `size` bytes of zeroed, page-aligned RAM via `mmap`.
    /// `size` must be non-zero and a multiple of the 4 KiB page size.
    /// RAM above 3 GiB (`0xc000_0000`) is placed above 4 GiB (`0x1_0000_0000`)
    /// so the 32-bit PCI/IOAPIC/LAPIC MMIO hole remains unmapped.
    pub fn new(size: usize) -> Result<Self> {
        if size == 0 || !size.is_multiple_of(PAGE_SIZE) {
            return Err(VmmError::InvalidSize(size));
        }

        let ranges: Vec<(GuestAddress, usize)> = if size <= MMIO_HOLE_START {
            vec![(GuestAddress(0), size)]
        } else {
            vec![
                (GuestAddress(0), MMIO_HOLE_START),
                (GuestAddress(MMIO_HOLE_END), size - MMIO_HOLE_START),
            ]
        };
        let inner = GuestMemoryMmap::from_ranges(&ranges)
            .map_err(|e| VmmError::Alloc(std::io::Error::other(e.to_string())))?;

        Ok(Self {
            inner: Arc::new(inner),
            size,
            base: GuestAddress(0),
        })
    }

    /// Returns `(host_ptr, guest_addr, len)` for each contiguous RAM region.
    pub fn regions(&self) -> Vec<(*const u8, u64, usize)> {
        if self.size <= MMIO_HOLE_START {
            vec![(self.host_ptr(), 0, self.size)]
        } else {
            let low_ptr = self
                .inner
                .get_host_address(GuestAddress(0))
                .expect("low RAM is mapped");
            let high_ptr = self
                .inner
                .get_host_address(GuestAddress(MMIO_HOLE_END))
                .expect("high RAM is mapped");
            vec![
                (low_ptr, 0, MMIO_HOLE_START),
                (high_ptr, MMIO_HOLE_END, self.size - MMIO_HOLE_START),
            ]
        }
    }

    /// Returns `true` if `gpa` falls inside guest RAM (and not the 32-bit MMIO hole).
    pub fn is_ram_gpa(&self, gpa: u64) -> bool {
        if self.size <= MMIO_HOLE_START {
            gpa < self.size as u64
        } else {
            gpa < MMIO_HOLE_START as u64
                || (gpa >= MMIO_HOLE_END
                    && gpa < MMIO_HOLE_END + (self.size - MMIO_HOLE_START) as u64)
        }
    }

    pub fn mmap(&self) -> Arc<GuestMemoryMmap> {
        self.inner.clone()
    }

    pub fn host_ptr(&self) -> *const u8 {
        self.inner
            .get_host_address(self.base)
            .expect("base address is mapped")
    }

    pub fn base_addr(&self) -> u64 {
        self.base.0
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// Reads `buf.len()` bytes starting at guest physical address `guest_addr`.
    pub fn read_bytes(&self, guest_addr: u64, buf: &mut [u8]) -> Result<()> {
        self.check_range(guest_addr, buf.len())?;
        self.inner
            .read_slice(buf, GuestAddress(guest_addr))
            .map_err(|_| VmmError::OutOfBounds {
                addr: guest_addr,
                len: buf.len(),
                ram_size: self.size,
            })
    }

    /// Writes `data` starting at guest physical address `guest_addr`.
    pub fn write_bytes(&mut self, guest_addr: u64, data: &[u8]) -> Result<()> {
        self.check_range(guest_addr, data.len())?;
        self.inner
            .write_slice(data, GuestAddress(guest_addr))
            .map_err(|_| VmmError::OutOfBounds {
                addr: guest_addr,
                len: data.len(),
                ram_size: self.size,
            })
    }

    pub fn write_u64(&mut self, guest_addr: u64, val: u64) -> Result<()> {
        self.write_bytes(guest_addr, &val.to_le_bytes())
    }

    pub fn read_u64(&self, guest_addr: u64) -> Result<u64> {
        let mut buf = [0u8; 8];
        self.read_bytes(guest_addr, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    fn check_range(&self, guest_addr: u64, len: usize) -> Result<()> {
        let end = guest_addr
            .checked_add(len as u64)
            .ok_or(VmmError::OutOfBounds {
                addr: guest_addr,
                len,
                ram_size: self.size,
            })?;
        let in_low = end <= self.size.min(MMIO_HOLE_START) as u64;
        let in_high = self.size > MMIO_HOLE_START
            && guest_addr >= MMIO_HOLE_END
            && end <= MMIO_HOLE_END + (self.size - MMIO_HOLE_START) as u64;
        if !in_low && !in_high {
            return Err(VmmError::OutOfBounds {
                addr: guest_addr,
                len,
                ram_size: self.size,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_sizes() {
        assert!(matches!(GuestMemory::new(0), Err(VmmError::InvalidSize(0))));
        assert!(matches!(
            GuestMemory::new(1024),
            Err(VmmError::InvalidSize(1024))
        ));
    }

    #[test]
    fn read_write_and_bounds_checks() {
        let mut mem = GuestMemory::new(PAGE_SIZE).unwrap();
        assert_eq!(mem.size(), PAGE_SIZE);
        assert_eq!(mem.host_ptr() as usize % PAGE_SIZE, 0);

        mem.write_bytes(0x100, b"hello").unwrap();
        let mut out = [0u8; 5];
        mem.read_bytes(0x100, &mut out).unwrap();
        assert_eq!(&out, b"hello");

        mem.write_u64(0x200, 0xdead_beef_cafe_babe).unwrap();
        assert_eq!(mem.read_u64(0x200).unwrap(), 0xdead_beef_cafe_babe);

        // Exact boundary succeeds
        mem.write_bytes((PAGE_SIZE - 4) as u64, &[1, 2, 3, 4])
            .unwrap();

        // Past end fails
        assert!(matches!(
            mem.write_bytes((PAGE_SIZE - 2) as u64, &[1, 2, 3, 4]),
            Err(VmmError::OutOfBounds { .. })
        ));
        assert!(matches!(
            mem.read_bytes(u64::MAX, &mut out),
            Err(VmmError::OutOfBounds { .. })
        ));
    }
}
