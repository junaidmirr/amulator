use std::collections::HashMap;
use std::sync::Arc;

use amulator_display::DisplaySink;
use vm_memory::{Bytes, GuestAddress, GuestMemory, GuestMemoryMmap};

use crate::device::VirtioDevice;
use crate::queue::{AvailChain, VirtQueue};

const VIRTIO_ID_GPU: u32 = 16;
const QUEUE_MAX_SIZES: &[u16] = &[64, 16]; // 0 = controlq, 1 = cursorq

const MAX_DIM: u32 = 4096;
const MAX_RESOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_BACKING_ENTRIES: usize = 4096;

// VirtIO GPU commands
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_UPDATE_CURSOR: u32 = 0x0300;
const CMD_MOVE_CURSOR: u32 = 0x0301;

// VirtIO GPU responses
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
const RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

struct Resource2D {
    width: u32,
    height: u32,
    format: u32,
    pixels: Vec<u8>,
    backing: Vec<(u64, u32)>,
}

/// VirtIO GPU 2D device (`virtio-gpu`, device ID 16) forwarding scanout 0 to a `DisplaySink`.
pub struct VirtioGpu {
    mem: Arc<GuestMemoryMmap>,
    width: u32,
    height: u32,
    sink: Arc<dyn DisplaySink>,
    resources: HashMap<u32, Resource2D>,
    scanout_resource: Option<u32>,
    xrgb_scratch: Vec<u32>,
}

impl VirtioGpu {
    pub fn new(
        mem: Arc<GuestMemoryMmap>,
        width: u32,
        height: u32,
        sink: Arc<dyn DisplaySink>,
    ) -> Self {
        Self {
            mem,
            width,
            height,
            sink,
            resources: HashMap::new(),
            scanout_resource: None,
            xrgb_scratch: Vec::new(),
        }
    }

    fn handle_control_chain(&mut self, chain: &AvailChain) -> u32 {
        let Some((req, resp_desc)) = read_req_and_resp_desc(self.mem.as_ref(), chain) else {
            return 0;
        };
        if req.len() < 24 {
            return write_resp(
                self.mem.as_ref(),
                resp_desc,
                RESP_ERR_INVALID_PARAMETER,
                &[],
            );
        }

        let cmd_type = u32::from_le_bytes(req[0..4].try_into().unwrap());
        match cmd_type {
            CMD_GET_DISPLAY_INFO => {
                // 24-byte header + 16 * 24-byte pmodes; pmode[0] = (0, 0, width, height, enabled=1)
                let mut payload = vec![0u8; 16 * 24];
                payload[8..12].copy_from_slice(&self.width.to_le_bytes());
                payload[12..16].copy_from_slice(&self.height.to_le_bytes());
                payload[16..20].copy_from_slice(&1u32.to_le_bytes());
                write_resp(self.mem.as_ref(), resp_desc, RESP_OK_DISPLAY_INFO, &payload)
            }
            CMD_RESOURCE_CREATE_2D => {
                if req.len() < 40 {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let format = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let w = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let h = u32::from_le_bytes(req[36..40].try_into().unwrap());
                if res_id == 0 || w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                let Some(bytes) = (w as usize)
                    .checked_mul(h as usize)
                    .and_then(|px| px.checked_mul(4))
                else {
                    return write_resp(self.mem.as_ref(), resp_desc, RESP_ERR_OUT_OF_MEMORY, &[]);
                };
                if bytes > MAX_RESOURCE_BYTES {
                    return write_resp(self.mem.as_ref(), resp_desc, RESP_ERR_OUT_OF_MEMORY, &[]);
                }
                self.resources.insert(
                    res_id,
                    Resource2D {
                        width: w,
                        height: h,
                        format,
                        pixels: vec![0u8; bytes],
                        backing: Vec::new(),
                    },
                );
                write_resp(self.mem.as_ref(), resp_desc, RESP_OK_NODATA, &[])
            }
            CMD_RESOURCE_UNREF => {
                if req.len() < 28 {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                if self.resources.remove(&res_id).is_none() {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_RESOURCE_ID,
                        &[],
                    );
                }
                if self.scanout_resource == Some(res_id) {
                    self.scanout_resource = None;
                }
                write_resp(self.mem.as_ref(), resp_desc, RESP_OK_NODATA, &[])
            }
            CMD_SET_SCANOUT => {
                if req.len() < 48 {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                let scanout_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[44..48].try_into().unwrap());
                if scanout_id != 0 {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_SCANOUT_ID,
                        &[],
                    );
                }
                if res_id == 0 {
                    self.scanout_resource = None;
                } else if self.resources.contains_key(&res_id) {
                    self.scanout_resource = Some(res_id);
                } else {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_RESOURCE_ID,
                        &[],
                    );
                }
                write_resp(self.mem.as_ref(), resp_desc, RESP_OK_NODATA, &[])
            }
            CMD_RESOURCE_ATTACH_BACKING => {
                if req.len() < 32 {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let nr_entries = u32::from_le_bytes(req[28..32].try_into().unwrap()) as usize;
                if nr_entries > MAX_BACKING_ENTRIES || req.len() < 32 + nr_entries * 16 {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                let mut entries = Vec::with_capacity(nr_entries);
                for i in 0..nr_entries {
                    let off = 32 + i * 16;
                    let addr = u64::from_le_bytes(req[off..off + 8].try_into().unwrap());
                    let len = u32::from_le_bytes(req[off + 8..off + 12].try_into().unwrap());
                    if len > 0 {
                        let Some(end) = addr.checked_add(u64::from(len) - 1) else {
                            return write_resp(
                                self.mem.as_ref(),
                                resp_desc,
                                RESP_ERR_INVALID_PARAMETER,
                                &[],
                            );
                        };
                        if self.mem.check_address(GuestAddress(addr)).is_none()
                            || self.mem.check_address(GuestAddress(end)).is_none()
                        {
                            return write_resp(
                                self.mem.as_ref(),
                                resp_desc,
                                RESP_ERR_INVALID_PARAMETER,
                                &[],
                            );
                        }
                    }
                    entries.push((addr, len));
                }
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_RESOURCE_ID,
                        &[],
                    );
                };
                res.backing = entries;
                write_resp(self.mem.as_ref(), resp_desc, RESP_OK_NODATA, &[])
            }
            CMD_RESOURCE_DETACH_BACKING => {
                if req.len() < 28 {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_RESOURCE_ID,
                        &[],
                    );
                };
                res.backing.clear();
                write_resp(self.mem.as_ref(), resp_desc, RESP_OK_NODATA, &[])
            }
            CMD_TRANSFER_TO_HOST_2D => {
                if req.len() < 56 {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                let rx = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let ry = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let rw = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let rh = u32::from_le_bytes(req[36..40].try_into().unwrap());
                let offset = u64::from_le_bytes(req[40..48].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[48..52].try_into().unwrap());
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_RESOURCE_ID,
                        &[],
                    );
                };
                if rx.checked_add(rw).is_none_or(|e| e > res.width)
                    || ry.checked_add(rh).is_none_or(|e| e > res.height)
                {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                // Copy rows from backing SG list into host resource buffer.
                let stride = (res.width as u64) * 4;
                let row_bytes = (rw as usize) * 4;
                let mut row_buf = vec![0u8; row_bytes];
                for row in 0..u64::from(rh) {
                    let src_off = offset.saturating_add(row * stride);
                    if read_backing(self.mem.as_ref(), &res.backing, src_off, &mut row_buf) {
                        let dst_off = ((u64::from(ry) + row) * stride + u64::from(rx) * 4) as usize;
                        if dst_off + row_bytes <= res.pixels.len() {
                            res.pixels[dst_off..dst_off + row_bytes].copy_from_slice(&row_buf);
                        }
                    }
                }
                write_resp(self.mem.as_ref(), resp_desc, RESP_OK_NODATA, &[])
            }
            CMD_RESOURCE_FLUSH => {
                if req.len() < 44 {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_PARAMETER,
                        &[],
                    );
                }
                let res_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                let Some(res) = self.resources.get(&res_id) else {
                    return write_resp(
                        self.mem.as_ref(),
                        resp_desc,
                        RESP_ERR_INVALID_RESOURCE_ID,
                        &[],
                    );
                };
                if self.scanout_resource == Some(res_id) {
                    let is_bgra = res.format <= 4; // 1..=4 are B8G8R8A8 / B8G8R8X8
                    self.xrgb_scratch.clear();
                    self.xrgb_scratch.reserve(res.pixels.len() / 4);
                    for px in res.pixels.chunks_exact(4) {
                        let xrgb = if is_bgra {
                            (u32::from(px[2]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[0])
                        } else {
                            (u32::from(px[0]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[2])
                        };
                        self.xrgb_scratch.push(xrgb);
                    }
                    self.sink
                        .present_xrgb(res.width, res.height, &self.xrgb_scratch);
                }
                write_resp(self.mem.as_ref(), resp_desc, RESP_OK_NODATA, &[])
            }
            CMD_UPDATE_CURSOR | CMD_MOVE_CURSOR => {
                write_resp(self.mem.as_ref(), resp_desc, RESP_OK_NODATA, &[])
            }
            _ => write_resp(self.mem.as_ref(), resp_desc, RESP_ERR_UNSPEC, &[]),
        }
    }
}

impl VirtioDevice for VirtioGpu {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_GPU
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_MAX_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes()); // num_scanouts = 1
        for (i, byte) in data.iter_mut().enumerate() {
            let idx = offset.saturating_add(i as u64) as usize;
            *byte = cfg.get(idx).copied().unwrap_or(0);
        }
    }

    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue]) -> bool {
        if queue_idx >= queues.len() {
            return false;
        }
        let mut chains = Vec::new();
        while let Ok(Some(chain)) = queues[queue_idx].pop_avail(self.mem.as_ref()) {
            chains.push(chain);
        }
        let mut raised = false;
        for chain in chains {
            let written = if queue_idx == 0 {
                self.handle_control_chain(&chain)
            } else {
                0
            };
            if queues[queue_idx]
                .push_used(self.mem.as_ref(), chain.head_idx, written)
                .is_ok()
            {
                raised = true;
            }
        }
        raised
    }

    fn reset(&mut self) {
        self.resources.clear();
        self.scanout_resource = None;
    }
}

fn read_req_and_resp_desc(
    mem: &GuestMemoryMmap,
    chain: &AvailChain,
) -> Option<(Vec<u8>, Option<crate::queue::ChainDesc>)> {
    let mut req = Vec::new();
    let mut resp_desc = None;
    for d in &chain.descs {
        if d.is_write {
            if resp_desc.is_none() {
                resp_desc = Some(*d);
            }
        } else if d.len > 0 && req.len() < 128 * 1024 {
            let mut buf = vec![0u8; d.len as usize];
            if mem.read_slice(&mut buf, GuestAddress(d.addr)).is_ok() {
                req.extend_from_slice(&buf);
            }
        }
    }
    Some((req, resp_desc))
}

fn write_resp(
    mem: &GuestMemoryMmap,
    resp_desc: Option<crate::queue::ChainDesc>,
    resp_type: u32,
    payload: &[u8],
) -> u32 {
    let Some(d) = resp_desc else {
        return 0;
    };
    let total = 24 + payload.len();
    if (d.len as usize) < total {
        return 0;
    }
    let mut buf = vec![0u8; total];
    buf[0..4].copy_from_slice(&resp_type.to_le_bytes());
    if !payload.is_empty() {
        buf[24..total].copy_from_slice(payload);
    }
    if mem.write_slice(&buf, GuestAddress(d.addr)).is_ok() {
        total as u32
    } else {
        0
    }
}

fn read_backing(
    mem: &GuestMemoryMmap,
    backing: &[(u64, u32)],
    mut offset: u64,
    dst: &mut [u8],
) -> bool {
    let mut dst_off = 0usize;
    for &(addr, len) in backing {
        let len64 = u64::from(len);
        if offset >= len64 {
            offset -= len64;
            continue;
        }
        let avail = (len64 - offset) as usize;
        let take = avail.min(dst.len() - dst_off);
        if mem
            .read_slice(
                &mut dst[dst_off..dst_off + take],
                GuestAddress(addr + offset),
            )
            .is_err()
        {
            return false;
        }
        offset = 0;
        dst_off += take;
        if dst_off == dst.len() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};
    use amulator_display::HeadlessDisplay;

    fn write_desc(
        mem: &GuestMemoryMmap,
        base: u64,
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
        mem.write_slice(&raw, GuestAddress(base + u64::from(idx) * 16))
            .unwrap();
    }

    fn send_cmd(
        gpu: &mut VirtioGpu,
        queues: &mut [VirtQueue],
        mem: &GuestMemoryMmap,
        slot: u16,
        req: &[u8],
        resp_len: u32,
    ) -> u32 {
        mem.write_slice(req, GuestAddress(0x5000)).unwrap();
        mem.write_slice(&vec![0u8; resp_len as usize], GuestAddress(0x7000))
            .unwrap();
        write_desc(
            mem,
            0x1000,
            0,
            0x5000,
            req.len() as u32,
            VRING_DESC_F_NEXT,
            1,
        );
        write_desc(mem, 0x1000, 1, 0x7000, resp_len, VRING_DESC_F_WRITE, 0);
        mem.write_slice(
            &0u16.to_le_bytes(),
            GuestAddress(0x2004 + u64::from(slot) * 2),
        )
        .unwrap();
        mem.write_slice(&(slot + 1).to_le_bytes(), GuestAddress(0x2002))
            .unwrap();
        gpu.queue_notify(0, queues);
        let mut r = [0u8; 4];
        mem.read_slice(&mut r, GuestAddress(0x7000)).unwrap();
        u32::from_le_bytes(r)
    }

    #[test]
    fn gpu_2d_pipeline_and_bad_guest_data() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x4_0000)]).unwrap());
        let sink = Arc::new(HeadlessDisplay::new());
        let mut gpu = VirtioGpu::new(mem.clone(), 1080, 1920, sink.clone());

        let mut q = VirtQueue::new(64);
        q.size = 16;
        q.desc_addr = 0x1000;
        q.avail_addr = 0x2000;
        q.used_addr = 0x3000;
        q.ready = true;
        let mut queues = [q, VirtQueue::new(16)];

        // 1. Valid GET_DISPLAY_INFO
        let mut req = [0u8; 24];
        req[0..4].copy_from_slice(&CMD_GET_DISPLAY_INFO.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 0, &req, 24 + 16 * 24),
            RESP_OK_DISPLAY_INFO
        );

        // 2. Bad RESOURCE_CREATE_2D with huge size (must not crash or OOM)
        let mut bad_create = [0u8; 40];
        bad_create[0..4].copy_from_slice(&CMD_RESOURCE_CREATE_2D.to_le_bytes());
        bad_create[24..28].copy_from_slice(&1u32.to_le_bytes());
        bad_create[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        bad_create[36..40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 1, &bad_create, 24),
            RESP_ERR_INVALID_PARAMETER
        );

        // 3. Bad RESOURCE_SET_SCANOUT with unknown resource ID
        let mut bad_scanout = [0u8; 48];
        bad_scanout[0..4].copy_from_slice(&CMD_SET_SCANOUT.to_le_bytes());
        bad_scanout[44..48].copy_from_slice(&999u32.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 2, &bad_scanout, 24),
            RESP_ERR_INVALID_RESOURCE_ID
        );

        // 4. Bad ATTACH_BACKING with huge nr_entries & out-of-bounds address
        let mut bad_attach = [0u8; 48];
        bad_attach[0..4].copy_from_slice(&CMD_RESOURCE_ATTACH_BACKING.to_le_bytes());
        bad_attach[24..28].copy_from_slice(&1u32.to_le_bytes());
        bad_attach[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 3, &bad_attach, 24),
            RESP_ERR_INVALID_PARAMETER
        );
        bad_attach[28..32].copy_from_slice(&1u32.to_le_bytes());
        bad_attach[32..40].copy_from_slice(&0xdead_0000u64.to_le_bytes());
        bad_attach[40..44].copy_from_slice(&64u32.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 4, &bad_attach, 24),
            RESP_ERR_INVALID_PARAMETER
        );

        // 5. Valid 4x4 resource -> attach -> transfer -> scanout -> flush
        let mut create = [0u8; 40];
        create[0..4].copy_from_slice(&CMD_RESOURCE_CREATE_2D.to_le_bytes());
        create[24..28].copy_from_slice(&1u32.to_le_bytes());
        create[28..32].copy_from_slice(&1u32.to_le_bytes()); // BGRA
        create[32..36].copy_from_slice(&4u32.to_le_bytes());
        create[36..40].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 5, &create, 24),
            RESP_OK_NODATA
        );

        let mut attach = [0u8; 48];
        attach[0..4].copy_from_slice(&CMD_RESOURCE_ATTACH_BACKING.to_le_bytes());
        attach[24..28].copy_from_slice(&1u32.to_le_bytes());
        attach[28..32].copy_from_slice(&1u32.to_le_bytes());
        attach[32..40].copy_from_slice(&0x1_0000u64.to_le_bytes());
        attach[40..44].copy_from_slice(&64u32.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 6, &attach, 24),
            RESP_OK_NODATA
        );

        let mut scanout = [0u8; 48];
        scanout[0..4].copy_from_slice(&CMD_SET_SCANOUT.to_le_bytes());
        scanout[44..48].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 7, &scanout, 24),
            RESP_OK_NODATA
        );

        let mut flush = [0u8; 44];
        flush[0..4].copy_from_slice(&CMD_RESOURCE_FLUSH.to_le_bytes());
        flush[40..44].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 8, &flush, 24),
            RESP_OK_NODATA
        );
        assert_eq!(sink.frame_count(), 1);
        assert_eq!(sink.last_size(), (4, 4));
    }
}
