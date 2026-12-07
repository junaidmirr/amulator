use std::sync::atomic::{fence, Ordering};

use amulator_devices::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};
use thiserror::Error;
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend};

pub const VRING_DESC_F_NEXT: u16 = 1;
pub const VRING_DESC_F_WRITE: u16 = 2;
pub const VRING_DESC_F_INDIRECT: u16 = 4;
pub const VIRTIO_RING_F_EVENT_IDX: u64 = 1 << 29;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum QueueError {
    #[error("virtqueue is not ready")]
    NotReady,
    #[error("invalid queue size {0}")]
    InvalidSize(u16),
    #[error("descriptor index {0} out of bounds")]
    InvalidIndex(u16),
    #[error("descriptor chain contains a loop")]
    LoopDetected,
    #[error("descriptor chain exceeds queue size")]
    ChainTooLong,
    #[error("indirect descriptors are not supported")]
    UnsupportedIndirect,
    #[error("guest memory access out of bounds at 0x{0:x}")]
    MemoryOutOfBounds(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainDesc {
    pub addr: u64,
    pub len: u32,
    pub is_write: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailChain {
    pub head_idx: u16,
    pub descs: Vec<ChainDesc>,
}

/// Split virtqueue (VirtIO 1.x) backed by `vm_memory::GuestMemory`.
#[derive(Debug, Clone)]
pub struct VirtQueue {
    pub max_size: u16,
    pub size: u16,
    pub ready: bool,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    pub event_idx: bool,
    next_avail: u16,
    next_used: u16,
}

impl Snapshot for VirtQueue {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u16(self.max_size);
        w.write_u16(self.size);
        w.write_bool(self.ready);
        w.write_u64(self.desc_addr);
        w.write_u64(self.avail_addr);
        w.write_u64(self.used_addr);
        w.write_u16(self.next_avail);
        w.write_u16(self.next_used);
        Ok(())
    }

    fn restore_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> SnapResult<()> {
        if version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: version,
            });
        }
        let max_size = r.read_u16()?;
        let size = r.read_u16()?;
        let ready = r.read_bool()?;
        let desc_addr = r.read_u64()?;
        let avail_addr = r.read_u64()?;
        let used_addr = r.read_u64()?;
        let next_avail = r.read_u16()?;
        let next_used = r.read_u16()?;
        if max_size != self.max_size
            || size > self.max_size
            || (size != 0 && !size.is_power_of_two())
        {
            return Err(SnapshotError::InvalidBounds("invalid virtqueue size"));
        }
        self.size = size;
        self.ready = ready;
        self.desc_addr = desc_addr;
        self.avail_addr = avail_addr;
        self.used_addr = used_addr;
        self.next_avail = next_avail;
        self.next_used = next_used;
        Ok(())
    }
}

impl VirtQueue {
    pub fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            ready: false,
            desc_addr: 0,
            avail_addr: 0,
            used_addr: 0,
            event_idx: false,
            next_avail: 0,
            next_used: 0,
        }
    }

    pub fn next_used(&self) -> u16 {
        self.next_used
    }

    pub fn reset(&mut self) {
        self.size = self.max_size;
        self.ready = false;
        self.desc_addr = 0;
        self.avail_addr = 0;
        self.used_addr = 0;
        self.event_idx = false;
        self.next_avail = 0;
        self.next_used = 0;
    }

    /// Returns `true` if `avail.idx != next_avail` and the queue is ready.
    pub fn has_avail<M: GuestMemoryBackend>(&self, mem: &M) -> bool {
        if !self.ready || self.size == 0 || self.size > self.max_size {
            return false;
        }
        let Some(addr) = self.avail_addr.checked_add(2) else {
            return false;
        };
        read_u16(mem, addr).is_ok_and(|avail_idx| avail_idx != self.next_avail)
    }

    /// Pops the next available descriptor chain if `avail.idx != next_avail`.
    /// Validates every guest pointer, rejects descriptor loops, and rejects over-long chains.
    pub fn pop_avail<M: GuestMemoryBackend>(
        &mut self,
        mem: &M,
    ) -> Result<Option<AvailChain>, QueueError> {
        if !self.ready {
            return Err(QueueError::NotReady);
        }
        if self.size == 0 || self.size > self.max_size || !self.size.is_power_of_two() {
            return Err(QueueError::InvalidSize(self.size));
        }

        let avail_idx_addr = self
            .avail_addr
            .checked_add(2)
            .ok_or(QueueError::MemoryOutOfBounds(self.avail_addr))?;
        let avail_idx = read_u16(mem, avail_idx_addr)?;
        if avail_idx == self.next_avail {
            if self.event_idx {
                self.write_avail_event(mem);
                fence(Ordering::SeqCst);
                if read_u16(mem, avail_idx_addr)? == self.next_avail {
                    return Ok(None);
                }
            } else {
                return Ok(None);
            }
        }

        fence(Ordering::Acquire);

        let ring_slot = u64::from(self.next_avail & (self.size - 1));
        let head_entry_addr = self
            .avail_addr
            .checked_add(4 + ring_slot * 2)
            .ok_or(QueueError::MemoryOutOfBounds(self.avail_addr))?;
        let head_idx = read_u16(mem, head_entry_addr)?;
        if head_idx >= self.size {
            return Err(QueueError::InvalidIndex(head_idx));
        }

        let mut descs = Vec::new();
        let mut visited = vec![false; usize::from(self.size)];
        let mut idx = head_idx;

        loop {
            if descs.len() >= usize::from(self.size) {
                return Err(QueueError::ChainTooLong);
            }
            if visited[usize::from(idx)] {
                return Err(QueueError::LoopDetected);
            }
            visited[usize::from(idx)] = true;

            let desc_offset = u64::from(idx) * 16;
            let desc_entry_addr = self
                .desc_addr
                .checked_add(desc_offset)
                .ok_or(QueueError::MemoryOutOfBounds(self.desc_addr))?;
            let mut raw = [0u8; 16];
            mem.read_slice(&mut raw, GuestAddress(desc_entry_addr))
                .map_err(|_| QueueError::MemoryOutOfBounds(desc_entry_addr))?;

            let addr = u64::from_le_bytes(raw[0..8].try_into().unwrap());
            let len = u32::from_le_bytes(raw[8..12].try_into().unwrap());
            let flags = u16::from_le_bytes(raw[12..14].try_into().unwrap());
            let next = u16::from_le_bytes(raw[14..16].try_into().unwrap());

            if (flags & VRING_DESC_F_INDIRECT) != 0 {
                return Err(QueueError::UnsupportedIndirect);
            }

            if len > 0 {
                let end = addr
                    .checked_add(u64::from(len) - 1)
                    .ok_or(QueueError::MemoryOutOfBounds(addr))?;
                if mem.check_address(GuestAddress(addr)).is_none()
                    || mem.check_address(GuestAddress(end)).is_none()
                {
                    return Err(QueueError::MemoryOutOfBounds(addr));
                }
            }

            descs.push(ChainDesc {
                addr,
                len,
                is_write: (flags & VRING_DESC_F_WRITE) != 0,
            });

            if (flags & VRING_DESC_F_NEXT) == 0 {
                break;
            }
            if next >= self.size {
                return Err(QueueError::InvalidIndex(next));
            }
            idx = next;
        }

        self.next_avail = self.next_avail.wrapping_add(1);
        if self.event_idx {
            self.write_avail_event(mem);
        }
        Ok(Some(AvailChain { head_idx, descs }))
    }

    fn write_avail_event<M: GuestMemoryBackend>(&self, mem: &M) {
        if let Some(addr) = self.used_addr.checked_add(4 + u64::from(self.size) * 8) {
            let _ = mem.write_slice(&self.next_avail.to_le_bytes(), GuestAddress(addr));
        }
    }

    /// Writes a completed chain to the used ring and advances `used.idx`.
    pub fn push_used<M: GuestMemoryBackend>(
        &mut self,
        mem: &M,
        head_idx: u16,
        len: u32,
    ) -> Result<(), QueueError> {
        if !self.ready {
            return Err(QueueError::NotReady);
        }
        if self.size == 0 || self.size > self.max_size || !self.size.is_power_of_two() {
            return Err(QueueError::InvalidSize(self.size));
        }

        let ring_slot = u64::from(self.next_used & (self.size - 1));
        let elem_addr = self
            .used_addr
            .checked_add(4 + ring_slot * 8)
            .ok_or(QueueError::MemoryOutOfBounds(self.used_addr))?;

        let mut elem = [0u8; 8];
        elem[0..4].copy_from_slice(&u32::from(head_idx).to_le_bytes());
        elem[4..8].copy_from_slice(&len.to_le_bytes());
        mem.write_slice(&elem, GuestAddress(elem_addr))
            .map_err(|_| QueueError::MemoryOutOfBounds(elem_addr))?;

        fence(Ordering::Release);

        self.next_used = self.next_used.wrapping_add(1);
        let used_idx_addr = self
            .used_addr
            .checked_add(2)
            .ok_or(QueueError::MemoryOutOfBounds(self.used_addr))?;
        mem.write_slice(&self.next_used.to_le_bytes(), GuestAddress(used_idx_addr))
            .map_err(|_| QueueError::MemoryOutOfBounds(used_idx_addr))?;

        Ok(())
    }

    /// Returns `true` if the guest should be notified after advancing `used.idx` from `old_used`.
    pub fn should_notify<M: GuestMemoryBackend>(&self, mem: &M, old_used: u16) -> bool {
        if self.next_used == old_used || !self.ready || self.size == 0 {
            return false;
        }
        fence(Ordering::SeqCst);
        if self.event_idx {
            let used_event_addr = self.avail_addr.wrapping_add(4 + u64::from(self.size) * 2);
            if let Ok(used_event) = read_u16(mem, used_event_addr) {
                return self.next_used.wrapping_sub(used_event).wrapping_sub(1)
                    < self.next_used.wrapping_sub(old_used);
            }
        } else if let Ok(flags) = read_u16(mem, self.avail_addr) {
            return (flags & 1) == 0;
        }
        true
    }
}

fn read_u16<M: GuestMemoryBackend>(mem: &M, addr: u64) -> Result<u16, QueueError> {
    let mut buf = [0u8; 2];
    mem.read_slice(&mut buf, GuestAddress(addr))
        .map_err(|_| QueueError::MemoryOutOfBounds(addr))?;
    Ok(u16::from_le_bytes(buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_memory::GuestMemoryMmap;

    fn test_mem() -> GuestMemoryMmap {
        GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1_0000)]).unwrap()
    }

    fn write_desc(
        mem: &GuestMemoryMmap,
        desc_base: u64,
        idx: u16,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        mem.write_slice(&raw, GuestAddress(desc_base + u64::from(idx) * 16))
            .unwrap();
    }

    fn setup_queue(desc: u64, avail: u64, used: u64, size: u16) -> VirtQueue {
        let mut q = VirtQueue::new(64);
        q.size = size;
        q.desc_addr = desc;
        q.avail_addr = avail;
        q.used_addr = used;
        q.ready = true;
        q
    }

    #[test]
    fn pops_chain_and_pushes_used() {
        let mem = test_mem();
        let mut q = setup_queue(0x1000, 0x2000, 0x3000, 8);

        write_desc(&mem, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mem, 0x1000, 1, 0x5000, 32, VRING_DESC_F_WRITE, 0);
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();

        let chain = q.pop_avail(&mem).unwrap().unwrap();
        assert_eq!(chain.head_idx, 0);
        assert_eq!(chain.descs.len(), 2);
        assert!(!chain.descs[0].is_write);
        assert!(chain.descs[1].is_write);

        assert!(q.pop_avail(&mem).unwrap().is_none());

        q.push_used(&mem, chain.head_idx, 32).unwrap();
        let mut used_idx = [0u8; 2];
        mem.read_slice(&mut used_idx, GuestAddress(0x3002)).unwrap();
        assert_eq!(u16::from_le_bytes(used_idx), 1);
    }

    #[test]
    fn rejects_bad_guest_pointers() {
        let mem = test_mem();

        // Bad avail_addr
        let mut q = setup_queue(0x1000, 0xdead_0000, 0x3000, 8);
        assert!(matches!(
            q.pop_avail(&mem),
            Err(QueueError::MemoryOutOfBounds(_))
        ));

        // Bad desc_addr
        let mut q = setup_queue(0xdead_0000, 0x2000, 0x3000, 8);
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();
        assert!(matches!(
            q.pop_avail(&mem),
            Err(QueueError::MemoryOutOfBounds(_))
        ));

        // Descriptor buffer out of bounds / integer overflow
        let mut q = setup_queue(0x1000, 0x2000, 0x3000, 8);
        write_desc(&mem, 0x1000, 0, u64::MAX - 4, 16, 0, 0);
        assert!(matches!(
            q.pop_avail(&mem),
            Err(QueueError::MemoryOutOfBounds(_))
        ));

        // Head index >= queue size
        mem.write_slice(&8u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        assert_eq!(q.pop_avail(&mem), Err(QueueError::InvalidIndex(8)));
    }

    #[test]
    fn rejects_descriptor_loop() {
        let mem = test_mem();
        let mut q = setup_queue(0x1000, 0x2000, 0x3000, 8);
        write_desc(&mem, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mem, 0x1000, 1, 0x4100, 16, VRING_DESC_F_NEXT, 0);
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();

        assert_eq!(q.pop_avail(&mem), Err(QueueError::LoopDetected));
    }

    #[test]
    fn rejects_overlong_chain() {
        let mem = test_mem();
        let mut q = setup_queue(0x1000, 0x2000, 0x3000, 4);
        // Chain of 4 descriptors where the 4th still has NEXT pointing back or forward.
        write_desc(&mem, 0x1000, 0, 0x4000, 8, VRING_DESC_F_NEXT, 1);
        write_desc(&mem, 0x1000, 1, 0x4010, 8, VRING_DESC_F_NEXT, 2);
        write_desc(&mem, 0x1000, 2, 0x4020, 8, VRING_DESC_F_NEXT, 3);
        write_desc(&mem, 0x1000, 3, 0x4030, 8, VRING_DESC_F_NEXT, 3);
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();

        // Either LoopDetected or ChainTooLong stops it without hanging.
        assert!(matches!(
            q.pop_avail(&mem),
            Err(QueueError::LoopDetected | QueueError::ChainTooLong)
        ));
    }

    #[test]
    fn should_notify_wraps_across_u16_boundary() {
        let mem = test_mem();
        let mut q = setup_queue(0x1000, 0x2000, 0x3000, 16);
        q.event_idx = true;
        q.next_used = 0x0001;
        // used_event sits at avail_addr + 4 + 2 * size.
        let used_event_addr = 0x2000 + 4 + 2 * 16;
        mem.write_slice(&0xffffu16.to_le_bytes(), GuestAddress(used_event_addr))
            .unwrap();
        assert!(q.should_notify(&mem, 0xfffe));

        // If used_event is outside (old_used..new_used], no notification fires.
        mem.write_slice(&0x0001u16.to_le_bytes(), GuestAddress(used_event_addr))
            .unwrap();
        assert!(!q.should_notify(&mem, 0xfffe));
    }
}
