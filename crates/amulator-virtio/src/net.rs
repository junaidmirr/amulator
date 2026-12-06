use std::sync::Arc;

use amulator_devices::snapshot::{
    Result as SnapResult, SnapshotError, SnapshotReader, SnapshotWriter,
};
use amulator_net::{LoopbackBackend, NetBackend};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::device::VirtioDevice;
use crate::queue::{VirtQueue, VIRTIO_RING_F_EVENT_IDX};

const VIRTIO_ID_NET: u32 = 1;
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
const VIRTIO_NET_S_LINK_UP: u16 = 1;
const VIRTIO_NET_HDR_SIZE: usize = 12;

const QUEUE_MAX_SIZES: &[u16] = &[128, 128]; // 0 = RX, 1 = TX

/// VirtIO network device (`virtio-net`, device ID 1) backed by a pluggable `NetBackend`.
pub struct VirtioNet {
    mem: Arc<GuestMemoryMmap>,
    mac: [u8; 6],
    backend: Box<dyn NetBackend>,
}

impl VirtioNet {
    pub fn new(mem: Arc<GuestMemoryMmap>, backend: Box<dyn NetBackend>) -> Self {
        Self {
            mem,
            mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            backend,
        }
    }

    pub fn new_loopback(mem: Arc<GuestMemoryMmap>) -> Self {
        Self::new(mem, Box::new(LoopbackBackend::new()))
    }

    fn drain_rx(&mut self, rx_queue: &mut VirtQueue) -> bool {
        if !rx_queue.ready {
            return false;
        }
        let old_used = rx_queue.next_used();
        while rx_queue.has_avail(self.mem.as_ref()) {
            let Some(frame) = self.backend.recv_frame() else {
                break;
            };
            let Ok(Some(chain)) = rx_queue.pop_avail(self.mem.as_ref()) else {
                break;
            };
            let hdr = [0u8; VIRTIO_NET_HDR_SIZE];
            let total_len = hdr.len() + frame.len();
            let mut offset = 0usize;
            for d in chain.descs {
                if !d.is_write || offset >= total_len {
                    continue;
                }
                let cap = d.len as usize;
                let mut written_desc = 0usize;
                if offset < hdr.len() {
                    let take = (hdr.len() - offset).min(cap);
                    if self
                        .mem
                        .write_slice(&hdr[offset..offset + take], GuestAddress(d.addr))
                        .is_err()
                    {
                        break;
                    }
                    offset += take;
                    written_desc += take;
                }
                if offset >= hdr.len() && written_desc < cap && offset < total_len {
                    let f_off = offset - hdr.len();
                    let take = (frame.len() - f_off).min(cap - written_desc);
                    if self
                        .mem
                        .write_slice(
                            &frame[f_off..f_off + take],
                            GuestAddress(d.addr + written_desc as u64),
                        )
                        .is_err()
                    {
                        break;
                    }
                    offset += take;
                }
            }
            let _ = rx_queue.push_used(self.mem.as_ref(), chain.head_idx, offset as u32);
        }
        rx_queue.should_notify(self.mem.as_ref(), old_used)
    }
}

impl VirtioDevice for VirtioNet {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_NET
    }

    fn features(&self) -> u64 {
        VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | VIRTIO_RING_F_EVENT_IDX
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
                    let old_used = tx.next_used();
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
                        if pkt.len() > VIRTIO_NET_HDR_SIZE {
                            let _ = self.backend.send_frame(&pkt[VIRTIO_NET_HDR_SIZE..]);
                        }
                        let _ = tx.push_used(self.mem.as_ref(), chain.head_idx, 0);
                    }
                    raised |= tx.should_notify(self.mem.as_ref(), old_used);
                }
                if let Some(rx) = queues.get_mut(0) {
                    raised |= self.drain_rx(rx);
                }
            }
            _ => {}
        }
        raised
    }

    fn poll(&mut self, queues: &mut [VirtQueue]) -> bool {
        if let Some(rx) = queues.get_mut(0) {
            self.drain_rx(rx)
        } else {
            false
        }
    }

    fn save_device_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_raw(&self.mac);
        Ok(())
    }

    fn restore_device_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> SnapResult<()> {
        if version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: version,
            });
        }
        let mac = r.read_raw(6)?;
        self.mac.copy_from_slice(mac);
        Ok(())
    }

    fn on_post_restore(&mut self) {
        self.backend.reset_connections();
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
        let mut net = VirtioNet::new_loopback(mem.clone());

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
