use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use amulator_devices::snapshot::{
    Result as SnapResult, SnapshotError, SnapshotReader, SnapshotWriter,
};
use amulator_display::DisplayInputEvent;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::device::VirtioDevice;
use crate::queue::VirtQueue;

const VIRTIO_ID_INPUT: u32 = 18;
const QUEUE_MAX_SIZES: &[u16] = &[64, 16]; // 0 = eventq, 1 = statusq

// Linux input event types & codes
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const BTN_TOUCH: u16 = 0x14a;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const ABS_MT_PRESSURE: u16 = 0x3a;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Keyboard,
    Tablet,
    MultiTouch,
}

/// VirtIO input device (`virtio-input`, device ID 18) for keyboard or absolute pointer (tablet).
pub struct VirtioInput {
    mem: Arc<GuestMemoryMmap>,
    kind: InputKind,
    pending: Arc<Mutex<VecDeque<[u8; 8]>>>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    config_select: u8,
    config_subsel: u8,
}

impl VirtioInput {
    pub fn new(mem: Arc<GuestMemoryMmap>, kind: InputKind) -> Self {
        Self {
            mem,
            kind,
            pending: Arc::new(Mutex::new(VecDeque::new())),
            waker: None,
            config_select: 0,
            config_subsel: 0,
        }
    }

    pub fn set_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.waker = Some(waker);
    }

    /// Returns a thread-safe handle to push `DisplayInputEvent`s from the window thread.
    pub fn event_handle(&self, waker: Arc<dyn Fn() + Send + Sync>) -> InputEventHandle {
        InputEventHandle {
            kind: self.kind,
            pending: self.pending.clone(),
            waker,
            mt_active: Arc::new(Mutex::new([false; 2])),
        }
    }

    fn drain_events(&mut self, eventq: &mut VirtQueue) -> bool {
        if !eventq.ready {
            return false;
        }
        let mut raised = false;
        while eventq.has_avail(self.mem.as_ref()) {
            let Some(ev) = self.pending.lock().unwrap().pop_front() else {
                break;
            };
            let Ok(Some(chain)) = eventq.pop_avail(self.mem.as_ref()) else {
                break;
            };
            let mut written = 0u32;
            if let Some(d) = chain.descs.iter().find(|d| d.is_write && d.len >= 8) {
                if self.mem.write_slice(&ev, GuestAddress(d.addr)).is_ok() {
                    written = 8;
                }
            }
            if eventq
                .push_used(self.mem.as_ref(), chain.head_idx, written)
                .is_ok()
            {
                raised = true;
            }
        }
        raised
    }
}

/// Thread-safe handle for pushing window input events to a `VirtioInput` device.
#[derive(Clone)]
pub struct InputEventHandle {
    kind: InputKind,
    pending: Arc<Mutex<VecDeque<[u8; 8]>>>,
    waker: Arc<dyn Fn() + Send + Sync>,
    mt_active: Arc<Mutex<[bool; 2]>>,
}

impl InputEventHandle {
    pub fn push(&self, ev: DisplayInputEvent) {
        let mut q = self.pending.lock().unwrap();
        match (self.kind, ev) {
            (InputKind::Keyboard, DisplayInputEvent::Key { keycode, pressed }) => {
                q.push_back(encode_ev(EV_KEY, keycode, i32::from(pressed)));
                q.push_back(encode_ev(EV_SYN, 0, 0));
                drop(q);
                (self.waker)();
            }
            (InputKind::Tablet, DisplayInputEvent::PointerMove { x_norm, y_norm }) => {
                q.push_back(encode_ev(EV_ABS, 0 /* ABS_X */, i32::from(x_norm)));
                q.push_back(encode_ev(EV_ABS, 1 /* ABS_Y */, i32::from(y_norm)));
                q.push_back(encode_ev(EV_SYN, 0, 0));
                drop(q);
                (self.waker)();
            }
            (InputKind::Tablet, DisplayInputEvent::PointerButton { button, pressed }) => {
                let code = if button == 0x110 { BTN_TOUCH } else { button };
                q.push_back(encode_ev(EV_KEY, code, i32::from(pressed)));
                q.push_back(encode_ev(EV_SYN, 0, 0));
                drop(q);
                (self.waker)();
            }
            (
                InputKind::MultiTouch,
                DisplayInputEvent::Touch {
                    slot,
                    tracking_id,
                    x_norm,
                    y_norm,
                    pressure,
                    sync,
                },
            ) => {
                let slot_idx = usize::from(slot.min(1));
                let mut active = self.mt_active.lock().unwrap();
                let was_any = active[0] || active[1];
                let is_down = tracking_id >= 0;
                active[slot_idx] = is_down;
                let now_any = active[0] || active[1];

                q.push_back(encode_ev(EV_ABS, ABS_MT_SLOT, i32::from(slot_idx as u16)));
                q.push_back(encode_ev(EV_ABS, ABS_MT_TRACKING_ID, tracking_id));
                if is_down {
                    q.push_back(encode_ev(EV_ABS, ABS_MT_POSITION_X, i32::from(x_norm)));
                    q.push_back(encode_ev(EV_ABS, ABS_MT_POSITION_Y, i32::from(y_norm)));
                    q.push_back(encode_ev(EV_ABS, ABS_MT_PRESSURE, i32::from(pressure)));
                }
                if !was_any && now_any {
                    q.push_back(encode_ev(EV_KEY, BTN_TOUCH, 1));
                } else if was_any && !now_any {
                    q.push_back(encode_ev(EV_KEY, BTN_TOUCH, 0));
                }
                if sync {
                    q.push_back(encode_ev(EV_SYN, 0, 0));
                }
                drop(active);
                drop(q);
                if sync {
                    (self.waker)();
                }
            }
            _ => {}
        }
    }
}

fn encode_ev(ev_type: u16, code: u16, value: i32) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[0..2].copy_from_slice(&ev_type.to_le_bytes());
    b[2..4].copy_from_slice(&code.to_le_bytes());
    b[4..8].copy_from_slice(&value.to_le_bytes());
    b
}

impl VirtioDevice for VirtioInput {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_INPUT
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_MAX_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 136];
        cfg[0] = self.config_select;
        cfg[1] = self.config_subsel;

        // virtio_input_config: select=1 (ID_NAME), 2 (ID_SERIAL), 0x11 (EV_BITS), 0x12 (ABS_INFO)
        match (self.config_select, self.config_subsel, self.kind) {
            (0x01, 0, InputKind::Keyboard) => {
                let name = b"Amulator Keyboard";
                cfg[2] = name.len() as u8;
                cfg[8..8 + name.len()].copy_from_slice(name);
            }
            (0x01, 0, InputKind::Tablet) => {
                let name = b"Amulator Tablet";
                cfg[2] = name.len() as u8;
                cfg[8..8 + name.len()].copy_from_slice(name);
            }
            (0x01, 0, InputKind::MultiTouch) => {
                let name = b"Amulator MultiTouch";
                cfg[2] = name.len() as u8;
                cfg[8..8 + name.len()].copy_from_slice(name);
            }
            (0x11, 1, InputKind::Keyboard) => {
                // EV_KEY bitmap: keys 0..=127 plus Android hardware keys (MENU=139, BACK=158, HOMEPAGE=172, APPSELECT=580)
                cfg[2] = 73;
                cfg[8..24].fill(0xff);
                for code in [139usize, 158, 172, 580] {
                    cfg[8 + (code / 8)] |= 1 << (code % 8);
                }
            }
            (0x10, 0, InputKind::Tablet | InputKind::MultiTouch) => {
                // VIRTIO_INPUT_CFG_PROP_BITS: INPUT_PROP_DIRECT (bit 1 = 0x02)
                cfg[2] = 1;
                cfg[8] = 0x02;
            }
            (0x11, 1, InputKind::Tablet | InputKind::MultiTouch) => {
                // EV_KEY bitmap: BTN_TOUCH (0x14a = 330 => byte 41, bit 2 = 0x04)
                cfg[2] = 42;
                cfg[8 + 41] = 0x04;
            }
            (0x11, 3, InputKind::Tablet) => {
                // EV_ABS bitmap: ABS_X (0), ABS_Y (1)
                cfg[2] = 1;
                cfg[8] = 0x03;
            }
            (0x11, 3, InputKind::MultiTouch) => {
                // EV_ABS bitmap: ABS_MT_SLOT(0x2f), ABS_MT_POSITION_X(0x35),
                // ABS_MT_POSITION_Y(0x36), ABS_MT_TRACKING_ID(0x39), ABS_MT_PRESSURE(0x3a)
                cfg[2] = 8;
                cfg[8 + (ABS_MT_SLOT as usize / 8)] |= 1 << (ABS_MT_SLOT % 8);
                cfg[8 + (ABS_MT_POSITION_X as usize / 8)] |= 1 << (ABS_MT_POSITION_X % 8);
                cfg[8 + (ABS_MT_POSITION_Y as usize / 8)] |= 1 << (ABS_MT_POSITION_Y % 8);
                cfg[8 + (ABS_MT_TRACKING_ID as usize / 8)] |= 1 << (ABS_MT_TRACKING_ID % 8);
                cfg[8 + (ABS_MT_PRESSURE as usize / 8)] |= 1 << (ABS_MT_PRESSURE % 8);
            }
            (0x12, 0 | 1, InputKind::Tablet) => {
                // virtio_input_absinfo: min=0, max=32767
                cfg[2] = 20;
                cfg[12..16].copy_from_slice(&32767i32.to_le_bytes());
            }
            (0x12, 0x2f, InputKind::MultiTouch) => {
                // ABS_MT_SLOT: min=0, max=1
                cfg[2] = 20;
                cfg[12..16].copy_from_slice(&1i32.to_le_bytes());
            }
            (0x12, 0x35 | 0x36, InputKind::MultiTouch) => {
                // ABS_MT_POSITION_X / Y: min=0, max=32767
                cfg[2] = 20;
                cfg[12..16].copy_from_slice(&32767i32.to_le_bytes());
            }
            (0x12, 0x39, InputKind::MultiTouch) => {
                // ABS_MT_TRACKING_ID: min=0, max=65535
                cfg[2] = 20;
                cfg[12..16].copy_from_slice(&65535i32.to_le_bytes());
            }
            (0x12, 0x3a, InputKind::MultiTouch) => {
                // ABS_MT_PRESSURE: min=0, max=255
                cfg[2] = 20;
                cfg[12..16].copy_from_slice(&255i32.to_le_bytes());
            }
            _ => {}
        }

        for (i, byte) in data.iter_mut().enumerate() {
            let idx = offset.saturating_add(i as u64) as usize;
            *byte = cfg.get(idx).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            match offset + i as u64 {
                0 => self.config_select = b,
                1 => self.config_subsel = b,
                _ => {}
            }
        }
    }

    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue]) -> bool {
        match queue_idx {
            0 => self.drain_events(&mut queues[0]),
            1 => {
                while let Ok(Some(c)) = queues[1].pop_avail(self.mem.as_ref()) {
                    let _ = queues[1].push_used(self.mem.as_ref(), c.head_idx, 0);
                }
                false
            }
            _ => false,
        }
    }

    fn poll(&mut self, queues: &mut [VirtQueue]) -> bool {
        if let Some(q) = queues.get_mut(0) {
            self.drain_events(q)
        } else {
            false
        }
    }

    fn save_device_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u8(self.config_select);
        w.write_u8(self.config_subsel);
        let q = self.pending.lock().unwrap();
        w.write_u32(q.len() as u32);
        for ev in q.iter() {
            w.write_raw(ev);
        }
        Ok(())
    }

    fn restore_device_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> SnapResult<()> {
        if version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: version,
            });
        }
        self.config_select = r.read_u8()?;
        self.config_subsel = r.read_u8()?;
        let count = r.read_u32()? as usize;
        if count > 4096 {
            return Err(SnapshotError::InvalidBounds(
                "virtio-input pending overflow",
            ));
        }
        let mut q = self.pending.lock().unwrap();
        q.clear();
        for _ in 0..count {
            let ev: [u8; 8] = r.read_raw(8)?.try_into().unwrap();
            q.push_back(ev);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::VRING_DESC_F_WRITE;
    use vm_memory::{Bytes, GuestAddress};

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

    #[test]
    fn multitouch_rejects_bad_guest_descriptors_and_roundtrips_snapshot() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x2_0000)]).unwrap());
        let mut mt = VirtioInput::new(mem.clone(), InputKind::MultiTouch);
        let handle = mt.event_handle(Arc::new(|| {}));

        // Unready queue should not panic or raise IRQ.
        let mut q = VirtQueue::new(16);
        assert!(!mt.poll(std::slice::from_mut(&mut q)));

        q.size = 16;
        q.desc_addr = 0x1000;
        q.avail_addr = 0x2000;
        q.used_addr = 0x3000;
        q.ready = true;

        // Descriptor pointing OOB with huge len + descriptor with len < 8.
        write_desc(
            &mem,
            0x1000,
            0,
            0x9999_0000,
            u32::MAX,
            VRING_DESC_F_WRITE,
            0,
        );
        write_desc(&mem, 0x1000, 1, 0x5000, 4, VRING_DESC_F_WRITE, 0);
        write_desc(&mem, 0x1000, 2, 0x5100, 8, VRING_DESC_F_WRITE, 0);
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(0x2004))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(0x2006))
            .unwrap();
        mem.write_slice(&2u16.to_le_bytes(), GuestAddress(0x2008))
            .unwrap();
        mem.write_slice(&3u16.to_le_bytes(), GuestAddress(0x2002))
            .unwrap();

        handle.push(DisplayInputEvent::Touch {
            slot: 0,
            tracking_id: 1,
            x_norm: 1000,
            y_norm: 2000,
            pressure: 128,
            sync: true,
        });

        // Poll drains safely without panicking on bad descriptors.
        let _ = mt.poll(std::slice::from_mut(&mut q));

        // Snapshot roundtrip preserves config_select/subsel and pending queue.
        mt.write_config(0, &[0x12, 0x35]);
        handle.push(DisplayInputEvent::Touch {
            slot: 1,
            tracking_id: 2,
            x_norm: 3000,
            y_norm: 4000,
            pressure: 64,
            sync: true,
        });
        let mut w = SnapshotWriter::new();
        mt.save_device_state(&mut w).unwrap();
        let bytes = w.into_vec();

        let mut mt2 = VirtioInput::new(mem, InputKind::MultiTouch);
        let mut r = SnapshotReader::new(&bytes);
        mt2.restore_device_state(&mut r, 1).unwrap();
        let mut cfg = [0u8; 16];
        mt2.read_config(0, &mut cfg);
        assert_eq!(cfg[0], 0x12);
        assert_eq!(cfg[1], 0x35);
        assert_eq!(cfg[2], 20);
        assert!(!mt2.pending.lock().unwrap().is_empty());

        // Unsupported snapshot version must error cleanly.
        let mut r_bad = SnapshotReader::new(&bytes);
        assert!(mt2.restore_device_state(&mut r_bad, 99).is_err());
    }
}
