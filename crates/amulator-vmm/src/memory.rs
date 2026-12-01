use std::ptr::NonNull;

use vm_memory::GuestAddress;

use crate::error::{Result, VmmError};

const PAGE_SIZE: usize = 4096;

/// Page-aligned guest RAM backed by an anonymous `mmap` allocation.
pub struct GuestMemory {
    ptr: NonNull<u8>,
    size: usize,
    base: GuestAddress,
}

impl GuestMemory {
    /// Allocates `size` bytes of zeroed, page-aligned RAM via `mmap`.
    /// `size` must be non-zero and a multiple of the 4 KiB page size.
    pub fn new(size: usize) -> Result<Self> {
        if size == 0 || !size.is_multiple_of(PAGE_SIZE) {
            return Err(VmmError::InvalidSize(size));
        }

        // SAFETY: Anonymous private mmap with null hint lets the OS pick a page-aligned region.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(VmmError::Alloc(std::io::Error::last_os_error()));
        }

        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| VmmError::Alloc(std::io::Error::other("mmap returned null")))?;

        Ok(Self {
            ptr,
            size,
            base: GuestAddress(0),
        })
    }

    pub fn host_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    pub fn base_addr(&self) -> u64 {
        self.base.0
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// Reads `buf.len()` bytes starting at guest physical address `guest_addr`.
    pub fn read_bytes(&self, guest_addr: u64, buf: &mut [u8]) -> Result<()> {
        let offset = self.checked_offset(guest_addr, buf.len())?;
        // SAFETY: `checked_offset` verified `offset + buf.len() <= self.size` within the mmap region.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.ptr.as_ptr().add(offset),
                buf.as_mut_ptr(),
                buf.len(),
            );
        }
        Ok(())
    }

    /// Writes `data` starting at guest physical address `guest_addr`.
    pub fn write_bytes(&mut self, guest_addr: u64, data: &[u8]) -> Result<()> {
        let offset = self.checked_offset(guest_addr, data.len())?;
        // SAFETY: `checked_offset` verified `offset + data.len() <= self.size` within the mmap region.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.as_ptr().add(offset), data.len());
        }
        Ok(())
    }

    pub fn write_u64(&mut self, guest_addr: u64, val: u64) -> Result<()> {
        self.write_bytes(guest_addr, &val.to_le_bytes())
    }

    pub fn read_u64(&self, guest_addr: u64) -> Result<u64> {
        let mut buf = [0u8; 8];
        self.read_bytes(guest_addr, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    fn checked_offset(&self, guest_addr: u64, len: usize) -> Result<usize> {
        let offset = guest_addr
            .checked_sub(self.base.0)
            .and_then(|o| usize::try_from(o).ok())
            .ok_or(VmmError::OutOfBounds {
                addr: guest_addr,
                len,
                ram_size: self.size,
            })?;
        let end = offset.checked_add(len).ok_or(VmmError::OutOfBounds {
            addr: guest_addr,
            len,
            ram_size: self.size,
        })?;
        if end > self.size {
            return Err(VmmError::OutOfBounds {
                addr: guest_addr,
                len,
                ram_size: self.size,
            });
        }
        Ok(offset)
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.size` were returned by a successful `libc::mmap`.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast::<libc::c_void>(), self.size);
        }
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
