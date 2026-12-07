#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::Read;
use std::sync::Arc;

#[cfg(unix)]
use tracing::warn;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::device::VirtioDevice;
use crate::queue::VirtQueue;

const VIRTIO_ID_RNG: u32 = 4;
const QUEUE_MAX_SIZES: &[u16] = &[64];

#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    // SAFETY: `buf` is valid for `buf.len()` writable bytes.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    status >= 0
}

/// VirtIO entropy device (`virtio-rng`, device ID 4) backed by OS CSPRNG.
pub struct VirtioRng {
    mem: Arc<GuestMemoryMmap>,
    #[cfg(unix)]
    urandom: Option<File>,
}

impl VirtioRng {
    pub fn new(mem: Arc<GuestMemoryMmap>) -> Self {
        #[cfg(unix)]
        let urandom = File::open("/dev/urandom").ok();
        Self {
            mem,
            #[cfg(unix)]
            urandom,
        }
    }
}

impl VirtioDevice for VirtioRng {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_RNG
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_MAX_SIZES
    }

    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue]) -> bool {
        if queue_idx != 0 {
            return false;
        }
        let Some(queue) = queues.get_mut(0) else {
            return false;
        };

        let mut raised = false;
        while let Ok(Some(chain)) = queue.pop_avail(self.mem.as_ref()) {
            let mut written: u32 = 0;
            for desc in chain.descs {
                if !desc.is_write || desc.len == 0 {
                    continue;
                }
                let mut buf = vec![0u8; desc.len as usize];
                #[cfg(unix)]
                if let Some(ref mut f) = self.urandom {
                    if let Err(err) = f.read_exact(&mut buf) {
                        warn!(?err, "virtio-rng failed to read /dev/urandom");
                        break;
                    }
                }
                #[cfg(windows)]
                if !fill_os_random(&mut buf) {
                    break;
                }
                if self.mem.write_slice(&buf, GuestAddress(desc.addr)).is_err() {
                    break;
                }
                written = written.saturating_add(desc.len);
            }
            if queue
                .push_used(self.mem.as_ref(), chain.head_idx, written)
                .is_ok()
            {
                raised = true;
            }
        }
        raised
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::VRING_DESC_F_WRITE;

    #[test]
    fn rng_fills_writable_descriptor() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1_0000)]).unwrap());
        let mut rng = VirtioRng::new(mem.clone());
        let mut q = VirtQueue::new(64);
        q.size = 8;
        q.desc_addr = 0x1000;
        q.avail_addr = 0x2000;
        q.used_addr = 0x3000;
        q.ready = true;

        let mut desc = [0u8; 16];
        desc[0..8].copy_from_slice(&0x4000u64.to_le_bytes());
        desc[8..12].copy_from_slice(&32u32.to_le_bytes());
        desc[12..14].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        mem.write_slice(&desc, GuestAddress(0x1000)).unwrap();
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();

        let mut queues = [q];
        assert!(rng.queue_notify(0, &mut queues));

        let mut used_idx = [0u8; 2];
        mem.read_slice(&mut used_idx, GuestAddress(0x3002)).unwrap();
        assert_eq!(u16::from_le_bytes(used_idx), 1);

        let mut out = [0u8; 32];
        mem.read_slice(&mut out, GuestAddress(0x4000)).unwrap();
        assert!(out.iter().any(|&b| b != 0));
    }
}
