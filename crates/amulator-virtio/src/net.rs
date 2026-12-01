use std::collections::VecDeque;
use std::sync::Arc;

use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::device::VirtioDevice;
use crate::queue::VirtQueue;

const VIRTIO_ID_NET: u32 = 1;
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
const VIRTIO_NET_S_LINK_UP: u16 = 1;

const QUEUE_MAX_SIZES: &[u16] = &[128, 128]; // 0 = RX, 1 = TX
const MAX_LOOPBACK_PACKETS: usize = 64;

/// VirtIO network device (`virtio-net`, device ID 1) with a loopback backend.
/// Real host networking comes in Phase 3b.
pub struct VirtioNet {
    mem: Arc<GuestMemoryMmap>,
    mac: [u8; 6],
    loopback: VecDeque<Vec<u8>>,
}

impl VirtioNet {
    pub fn new(mem: Arc<GuestMemoryMmap>) -> Self {
        Self {
            mem,
            mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            loopback: VecDeque::new(),
        }
    }

    fn drain_rx(&mut self, rx_queue: &mut VirtQueue) -> bool {
        let mut raised = false;
        while let Some(pkt) = self.loopback.front() {
            let Ok(Some(chain)) = rx_queue.pop_avail(self.mem.as_ref()) else {
                break;
            };
            let mut offset = 0usize;
            for d in chain.descs {
                if !d.is_write || offset >= pkt.len() {
                    continue;
                }
                let take = (d.len as usize).min(pkt.len() - offset);
                if self
                    .mem
                    .write_slice(&pkt[offset..offset + take], GuestAddress(d.addr))
                    .is_err()
                {
                    break;
                }
                offset += take;
            }
            if rx_queue
                .push_used(self.mem.as_ref(), chain.head_idx, offset as u32)
                .is_ok()
            {
                raised = true;
            }
            self.loopback.pop_front();
        }
        raised
    }
}

impl VirtioDevice for VirtioNet {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_NET
    }

    fn features(&self) -> u64 {
        VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_MAX_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 8];
        cfg[0..6].copy_from_slice(&self.mac);
        cfg[6..8].copy_from_slice(&VIRTIO_NET_S_LINK_UP.to_le_bytes());
        for (i, byte) in data.iter_mut().enumerate() {
            let idx = offset.saturating_add(i as u64) as usize;
            *byte = cfg.get(idx).copied().unwrap_or(0);
        }
    }

    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue]) -> bool {
        let mut raised = false;
        match queue_idx {
            0 => {
                if let Some(rx) = queues.get_mut(0) {
                    raised |= self.drain_rx(rx);
                }
            }
            1 => {
                if let Some(tx) = queues.get_mut(1) {
                    while let Ok(Some(chain)) = tx.pop_avail(self.mem.as_ref()) {
                        let mut pkt = Vec::new();
                        for d in chain.descs {
                            if d.is_write || d.len == 0 {
                                continue;
                            }
                            let mut buf = vec![0u8; d.len as usize];
                            if self.mem.read_slice(&mut buf, GuestAddress(d.addr)).is_ok() {
                                pkt.extend_from_slice(&buf);
                            }
                        }
                        if !pkt.is_empty() && self.loopback.len() < MAX_LOOPBACK_PACKETS {
                            self.loopback.push_back(pkt);
                        }
                        if tx.push_used(self.mem.as_ref(), chain.head_idx, 0).is_ok() {
                            raised = true;
                        }
                    }
                }
                if let Some(rx) = queues.get_mut(0) {
                    raised |= self.drain_rx(rx);
                }
            }
            _ => {}
        }
        raised
    }

    fn reset(&mut self) {
        self.loopback.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::VRING_DESC_F_WRITE;

    fn write_desc(mem: &GuestMemoryMmap, base: u64, idx: u16, addr: u64, len: u32, flags: u16) {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        mem.write_slice(&raw, GuestAddress(base + u64::from(idx) * 16))
            .unwrap();
    }

    #[test]
    fn net_loopback_tx_to_rx() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x2_0000)]).unwrap());
        let mut net = VirtioNet::new(mem.clone());

        let mut rx = VirtQueue::new(128);
        rx.size = 8;
        rx.desc_addr = 0x1000;
        rx.avail_addr = 0x2000;
        rx.used_addr = 0x3000;
        rx.ready = true;

        let mut tx = VirtQueue::new(128);
        tx.size = 8;
        tx.desc_addr = 0x4000;
        tx.avail_addr = 0x5000;
        tx.used_addr = 0x6000;
        tx.ready = true;

        // Post an RX buffer at 0x8000
        write_desc(&mem, 0x1000, 0, 0x8000, 64, VRING_DESC_F_WRITE);
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();

        // Post a TX packet at 0x9000
        let payload = b"\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00hello-net";
        mem.write_slice(payload, GuestAddress(0x9000)).unwrap();
        write_desc(&mem, 0x4000, 0, 0x9000, payload.len() as u32, 0);
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x5004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x5002))
            .unwrap();

        let mut queues = [rx, tx];
        assert!(net.queue_notify(1, &mut queues));

        let mut out = vec![0u8; payload.len()];
        mem.read_slice(&mut out, GuestAddress(0x8000)).unwrap();
        assert_eq!(&out, payload);
    }
}
