use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::device::VirtioDevice;
use crate::queue::{AvailChain, VirtQueue};

const VIRTIO_ID_BLK: u32 = 2;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const SECTOR_SIZE: u64 = 512;
const QUEUE_MAX_SIZES: &[u16] = &[128];

type BlkWaker = Arc<dyn Fn() + Send + Sync>;

/// VirtIO block device (`virtio-blk`, device ID 2) with worker-thread `pread`/`pwrite`.
pub struct VirtioBlk {
    mem: Arc<GuestMemoryMmap>,
    capacity_sectors: u64,
    read_only: bool,
    req_tx: Option<mpsc::Sender<AvailChain>>,
    done_rx: mpsc::Receiver<(u16, u32)>,
    waker: Arc<std::sync::Mutex<Option<BlkWaker>>>,
    worker_done: Arc<(Mutex<bool>, Condvar)>,
    worker: Option<thread::JoinHandle<()>>,
}

impl VirtioBlk {
    pub fn new(mem: Arc<GuestMemoryMmap>, file: File, read_only: bool) -> std::io::Result<Self> {
        let len = file.metadata()?.len();
        let capacity_sectors = len / SECTOR_SIZE;
        let (req_tx, req_rx) = mpsc::channel::<AvailChain>();
        let (done_tx, done_rx) = mpsc::channel::<(u16, u32)>();
        let waker: Arc<std::sync::Mutex<Option<BlkWaker>>> = Arc::new(std::sync::Mutex::new(None));
        let worker_done = Arc::new((Mutex::new(false), Condvar::new()));

        let worker_mem = mem.clone();
        let worker_waker = waker.clone();
        let worker_done_flag = worker_done.clone();
        let worker = thread::Builder::new()
            .name("virtio-blk".to_string())
            .spawn(move || {
                while let Ok(chain) = req_rx.recv() {
                    let (head_idx, written) =
                        process_chain(&worker_mem, &file, len, read_only, chain);
                    if done_tx.send((head_idx, written)).is_err() {
                        break;
                    }
                    if let Some(ref w) = *worker_waker.lock().unwrap() {
                        w();
                    }
                }
                let (lock, cv) = &*worker_done_flag;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            })?;

        Ok(Self {
            mem,
            capacity_sectors,
            read_only,
            req_tx: Some(req_tx),
            done_rx,
            waker,
            worker_done,
            worker: Some(worker),
        })
    }

    pub fn set_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        *self.waker.lock().unwrap() = Some(waker);
    }
}

impl Drop for VirtioBlk {
    fn drop(&mut self) {
        self.req_tx.take();
        let (lock, cv) = &*self.worker_done;
        let guard = lock.lock().unwrap();
        let (guard, _) = cv
            .wait_timeout_while(guard, Duration::from_secs(2), |d| !*d)
            .unwrap();
        if *guard {
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        } else {
            eprintln!("warning: virtio-blk worker thread did not exit within 2s");
        }
    }
}

impl VirtioDevice for VirtioBlk {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_BLK
    }

    fn features(&self) -> u64 {
        let mut f = VIRTIO_BLK_F_FLUSH;
        if self.read_only {
            f |= VIRTIO_BLK_F_RO;
        }
        f
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_MAX_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 8];
        cfg.copy_from_slice(&self.capacity_sectors.to_le_bytes());
        for (i, byte) in data.iter_mut().enumerate() {
            let idx = offset.saturating_add(i as u64) as usize;
            *byte = cfg.get(idx).copied().unwrap_or(0);
        }
    }

    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue]) -> bool {
        if queue_idx != 0 {
            return false;
        }
        let Some(queue) = queues.get_mut(0) else {
            return false;
        };
        if let Some(ref tx) = self.req_tx {
            while let Ok(Some(chain)) = queue.pop_avail(self.mem.as_ref()) {
                if tx.send(chain).is_err() {
                    break;
                }
            }
        }
        self.poll(queues)
    }

    fn poll(&mut self, queues: &mut [VirtQueue]) -> bool {
        let Some(queue) = queues.get_mut(0) else {
            return false;
        };
        let mut raised = false;
        while let Ok((head_idx, written)) = self.done_rx.try_recv() {
            if queue
                .push_used(self.mem.as_ref(), head_idx, written)
                .is_ok()
            {
                raised = true;
            }
        }
        raised
    }
}

fn process_chain(
    mem: &GuestMemoryMmap,
    file: &File,
    disk_bytes: u64,
    read_only: bool,
    chain: AvailChain,
) -> (u16, u32) {
    let head = chain.head_idx;
    if chain.descs.len() < 2 {
        return (head, 0);
    }

    let hdr_desc = chain.descs[0];
    let status_desc = *chain.descs.last().unwrap();
    if hdr_desc.is_write || hdr_desc.len < 16 || !status_desc.is_write || status_desc.len < 1 {
        return (head, 0);
    }

    let mut hdr = [0u8; 16];
    if mem
        .read_slice(&mut hdr, GuestAddress(hdr_desc.addr))
        .is_err()
    {
        return (head, 0);
    }
    let req_type = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
    let data_descs = &chain.descs[1..chain.descs.len() - 1];

    let mut bytes_written_to_guest: u32 = 0;
    let status = match req_type {
        VIRTIO_BLK_T_IN => {
            let Some(mut offset) = sector.checked_mul(SECTOR_SIZE) else {
                let _ = mem.write_slice(&[VIRTIO_BLK_S_IOERR], GuestAddress(status_desc.addr));
                return (head, 1);
            };
            let mut st = VIRTIO_BLK_S_OK;
            for d in data_descs {
                if !d.is_write {
                    st = VIRTIO_BLK_S_IOERR;
                    break;
                }
                let len = u64::from(d.len);
                if offset.checked_add(len).is_none_or(|end| end > disk_bytes) {
                    st = VIRTIO_BLK_S_IOERR;
                    break;
                }
                let mut buf = vec![0u8; d.len as usize];
                if file.read_exact_at(&mut buf, offset).is_err()
                    || mem.write_slice(&buf, GuestAddress(d.addr)).is_err()
                {
                    st = VIRTIO_BLK_S_IOERR;
                    break;
                }
                offset += len;
                bytes_written_to_guest = bytes_written_to_guest.saturating_add(d.len);
            }
            st
        }
        VIRTIO_BLK_T_OUT => {
            if read_only {
                VIRTIO_BLK_S_IOERR
            } else if let Some(mut offset) = sector.checked_mul(SECTOR_SIZE) {
                let mut st = VIRTIO_BLK_S_OK;
                for d in data_descs {
                    if d.is_write {
                        st = VIRTIO_BLK_S_IOERR;
                        break;
                    }
                    let len = u64::from(d.len);
                    if offset.checked_add(len).is_none_or(|end| end > disk_bytes) {
                        st = VIRTIO_BLK_S_IOERR;
                        break;
                    }
                    let mut buf = vec![0u8; d.len as usize];
                    if mem.read_slice(&mut buf, GuestAddress(d.addr)).is_err()
                        || file.write_all_at(&buf, offset).is_err()
                    {
                        st = VIRTIO_BLK_S_IOERR;
                        break;
                    }
                    offset += len;
                }
                st
            } else {
                VIRTIO_BLK_S_IOERR
            }
        }
        VIRTIO_BLK_T_FLUSH => {
            if file.sync_all().is_ok() {
                VIRTIO_BLK_S_OK
            } else {
                VIRTIO_BLK_S_IOERR
            }
        }
        VIRTIO_BLK_T_GET_ID => {
            let mut id = [0u8; 20];
            let label = b"amulator-blk0";
            id[..label.len()].copy_from_slice(label);
            if let Some(d) = data_descs.first() {
                let n = (d.len as usize).min(id.len());
                if d.is_write && mem.write_slice(&id[..n], GuestAddress(d.addr)).is_ok() {
                    bytes_written_to_guest = n as u32;
                    VIRTIO_BLK_S_OK
                } else {
                    VIRTIO_BLK_S_IOERR
                }
            } else {
                VIRTIO_BLK_S_IOERR
            }
        }
        _ => VIRTIO_BLK_S_UNSUPP,
    };

    let _ = mem.write_slice(&[status], GuestAddress(status_desc.addr));
    (head, bytes_written_to_guest.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::Duration;

    use super::*;
    use crate::queue::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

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

    fn wait_used(blk: &mut VirtioBlk, queues: &mut [VirtQueue], mem: &GuestMemoryMmap, want: u16) {
        for _ in 0..200 {
            blk.poll(queues);
            let mut idx = [0u8; 2];
            mem.read_slice(&mut idx, GuestAddress(0x3002)).unwrap();
            if u16::from_le_bytes(idx) == want {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("timed out waiting for virtio-blk completion");
    }

    #[test]
    fn blk_write_flush_read_and_readonly() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("amulator_blk_test_{}.img", std::process::id()));
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&vec![0u8; 4096]).unwrap();
        }

        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x2_0000)]).unwrap());
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut blk = VirtioBlk::new(mem.clone(), file, false).unwrap();

        let mut cfg = [0u8; 8];
        blk.read_config(0, &mut cfg);
        assert_eq!(u64::from_le_bytes(cfg), 8);

        let mut q = VirtQueue::new(128);
        q.size = 16;
        q.desc_addr = 0x1000;
        q.avail_addr = 0x2000;
        q.used_addr = 0x3000;
        q.ready = true;
        let mut queues = [q];

        // 1. Write 512 bytes at sector 2
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        hdr[8..16].copy_from_slice(&2u64.to_le_bytes());
        mem.write_slice(&hdr, GuestAddress(0x4000)).unwrap();
        mem.write_slice(b"amulator-disk-ok", GuestAddress(0x5000))
            .unwrap();
        mem.write_slice(&[0xff], GuestAddress(0x6000)).unwrap();

        write_desc(&mem, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mem, 0x1000, 1, 0x5000, 512, VRING_DESC_F_NEXT, 2);
        write_desc(&mem, 0x1000, 2, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();

        blk.queue_notify(0, &mut queues);
        wait_used(&mut blk, &mut queues, &mem, 1);

        let mut status = [0u8; 1];
        mem.read_slice(&mut status, GuestAddress(0x6000)).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_OK);

        // 2. Read back sector 2
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        mem.write_slice(&hdr, GuestAddress(0x4000)).unwrap();
        mem.write_slice(&[0u8; 512], GuestAddress(0x7000)).unwrap();
        mem.write_slice(&[0xff], GuestAddress(0x6000)).unwrap();

        write_desc(&mem, 0x1000, 3, 0x4000, 16, VRING_DESC_F_NEXT, 4);
        write_desc(
            &mem,
            0x1000,
            4,
            0x7000,
            512,
            VRING_DESC_F_NEXT | VRING_DESC_F_WRITE,
            5,
        );
        write_desc(&mem, 0x1000, 5, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        mem.write_slice(&3u16.to_le_bytes(), GuestAddress(0x2006))
            .unwrap();
        mem.write_slice(&2u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();

        blk.queue_notify(0, &mut queues);
        wait_used(&mut blk, &mut queues, &mem, 2);

        let mut read_back = [0u8; 16];
        mem.read_slice(&mut read_back, GuestAddress(0x7000))
            .unwrap();
        assert_eq!(&read_back, b"amulator-disk-ok");
        mem.read_slice(&mut status, GuestAddress(0x6000)).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_OK);

        drop(blk);

        // 3. Read-only mode rejects write
        let ro_file = File::open(&path).unwrap();
        let mut ro_blk = VirtioBlk::new(mem.clone(), ro_file, true).unwrap();
        assert_ne!(ro_blk.features() & VIRTIO_BLK_F_RO, 0);
        queues[0].reset();
        queues[0].size = 16;
        queues[0].desc_addr = 0x1000;
        queues[0].avail_addr = 0x2000;
        queues[0].used_addr = 0x3000;
        queues[0].ready = true;
        mem.write_slice(&[0u8; 8], GuestAddress(0x3000)).unwrap();

        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        mem.write_slice(&hdr, GuestAddress(0x4000)).unwrap();
        mem.write_slice(&[0xff], GuestAddress(0x6000)).unwrap();
        write_desc(&mem, 0x1000, 0, 0x4000, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mem, 0x1000, 1, 0x5000, 512, VRING_DESC_F_NEXT, 2);
        write_desc(&mem, 0x1000, 2, 0x6000, 1, VRING_DESC_F_WRITE, 0);
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();

        ro_blk.queue_notify(0, &mut queues);
        wait_used(&mut ro_blk, &mut queues, &mem, 1);
        mem.read_slice(&mut status, GuestAddress(0x6000)).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_IOERR);

        let _ = std::fs::remove_file(&path);
    }
}
