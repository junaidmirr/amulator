use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use amulator_devices::snapshot::{
    Result as SnapResult, SnapshotError, SnapshotReader, SnapshotWriter,
};
use amulator_display::DisplaySink;
use amulator_gpu3d::{
    Gpu3dError, IoVec, ResourceCreateArgs, SendIovecs, Transfer3dArgs, VirglBackendKind, VirglBox,
    VirglLogCallback, VirglService, MAX_SUBMIT_BYTES,
};
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap};

use crate::device::VirtioDevice;
use crate::queue::{AvailChain, ChainDesc, VirtQueue};

const VIRTIO_ID_GPU: u32 = 16;
const QUEUE_MAX_SIZES: &[u16] = &[64, 16]; // 0 = controlq, 1 = cursorq

const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;
const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
const VIRTIO_GPU_EVENT_DISPLAY: u32 = 1 << 0;

const MAX_DIM: u32 = 4096;
const MAX_RESOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_BACKING_ENTRIES: usize = 65536;

// VirtIO GPU commands
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_GET_CAPSET_INFO: u32 = 0x0108;
const CMD_GET_CAPSET: u32 = 0x0109;
const CMD_CTX_CREATE: u32 = 0x0200;
const CMD_CTX_DESTROY: u32 = 0x0201;
const CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
const CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
const CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
const CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
const CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const CMD_SUBMIT_3D: u32 = 0x0207;
const CMD_UPDATE_CURSOR: u32 = 0x0300;
const CMD_MOVE_CURSOR: u32 = 0x0301;

// VirtIO GPU responses
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_OK_CAPSET_INFO: u32 = 0x1102;
const RESP_OK_CAPSET: u32 = 0x1103;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
const RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuMode {
    #[default]
    Software,
    Virgl,
    VirglCgl,
}

impl GpuMode {
    fn is_virgl(self) -> bool {
        matches!(self, Self::Virgl | Self::VirglCgl)
    }
}

struct Resource2D {
    width: u32,
    height: u32,
    format: u32,
    pixels: Vec<u8>,
    backing: Vec<(u64, u32)>,
}

struct PendingFence {
    fence_id: u32,
    head_idx: u16,
    written: u32,
}

/// Handle for triggering a host-initiated display rotation.
#[derive(Clone)]
pub struct GpuRotateHandle {
    pending: Arc<AtomicBool>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl GpuRotateHandle {
    /// Swaps guest display dimensions on the next device poll and raises `VIRTIO_GPU_EVENT_DISPLAY`.
    pub fn trigger(&self) {
        self.pending.store(true, Ordering::Release);
        if let Some(ref waker) = self.waker {
            waker();
        }
    }
}

/// VirtIO GPU device (`virtio-gpu`, device ID 16) supporting 2D software mode and 3D VirGL mode.
pub struct VirtioGpu {
    mem: Arc<GuestMemoryMmap>,
    width: u32,
    height: u32,
    sink: Arc<dyn DisplaySink>,
    mode: GpuMode,
    virgl: Option<VirglService>,
    resources: HashMap<u32, Resource2D>,
    virgl_res_dims: HashMap<u32, (u32, u32)>,
    scanout_resource: Option<u32>,
    scanout_rect: (u32, u32),
    xrgb_scratch: Vec<u32>,
    completed_fences: Arc<Mutex<VecDeque<u32>>>,
    pending_fences: VecDeque<PendingFence>,
    events_read: u32,
    pending_rotate: Arc<AtomicBool>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    trace: Option<Arc<Mutex<std::fs::File>>>,
    trace_t0: Instant,
}

impl VirtioGpu {
    pub fn new(
        mem: Arc<GuestMemoryMmap>,
        width: u32,
        height: u32,
        sink: Arc<dyn DisplaySink>,
    ) -> Self {
        Self::new_with_mode(mem, width, height, sink, GpuMode::Software, None)
    }

    pub fn new_with_mode(
        mem: Arc<GuestMemoryMmap>,
        width: u32,
        height: u32,
        sink: Arc<dyn DisplaySink>,
        mode: GpuMode,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self::new_with_options(mem, width, height, sink, mode, waker, None)
    }

    pub fn new_with_options(
        mem: Arc<GuestMemoryMmap>,
        width: u32,
        height: u32,
        sink: Arc<dyn DisplaySink>,
        mode: GpuMode,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
        trace_path: Option<&Path>,
    ) -> Self {
        let trace_t0 = Instant::now();
        let trace = trace_path.and_then(|p| match std::fs::File::create(p) {
            Ok(f) => Some(Arc::new(Mutex::new(f))),
            Err(e) => {
                tracing::warn!(?e, path = %p.display(), "failed to create --gpu-trace file");
                None
            }
        });
        let completed_fences = Arc::new(Mutex::new(VecDeque::new()));
        let (actual_mode, virgl) = if mode.is_virgl() {
            let cf = completed_fences.clone();
            let w = waker.clone();
            let tf = trace.clone();
            let cb: Arc<dyn Fn(u32) + Send + Sync> = Arc::new(move |fence_id| {
                if let Some(ref f) = tf {
                    if let Ok(mut guard) = f.lock() {
                        let _ = writeln!(
                            guard,
                            "[{:.3}ms] FENCE_CB fence_id={fence_id}",
                            trace_t0.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                }
                cf.lock().unwrap().push_back(fence_id);
                if let Some(ref wake) = w {
                    wake();
                }
            });
            let log_cb: Option<VirglLogCallback> = trace.clone().map(|tf| {
                let cb: VirglLogCallback = Arc::new(move |level, msg| {
                    if let Ok(mut guard) = tf.lock() {
                        let _ = writeln!(
                            guard,
                            "[{:.3}ms] VIRGL_LOG level={level} {msg}",
                            trace_t0.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                });
                cb
            });
            let backend = match mode {
                GpuMode::VirglCgl => VirglBackendKind::Cgl,
                _ => VirglBackendKind::AngleMetal,
            };
            match VirglService::start_with_backend(cb, log_cb, backend) {
                Ok(svc) => (mode, Some(svc)),
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        "virglrenderer init failed; falling back to software 2D"
                    );
                    (GpuMode::Software, None)
                }
            }
        } else {
            (GpuMode::Software, None)
        };
        let active_label = match actual_mode {
            GpuMode::Virgl => "virgl (ANGLE Metal)",
            GpuMode::VirglCgl => "virgl-cgl",
            GpuMode::Software => "software (2D)",
        };
        eprintln!("[gpu] active mode: {active_label}");

        Self {
            mem,
            width,
            height,
            sink,
            mode: actual_mode,
            virgl,
            resources: HashMap::new(),
            virgl_res_dims: HashMap::new(),
            scanout_resource: None,
            scanout_rect: (width, height),
            xrgb_scratch: Vec::new(),
            completed_fences,
            pending_fences: VecDeque::new(),
            events_read: 0,
            pending_rotate: Arc::new(AtomicBool::new(false)),
            waker,
            trace,
            trace_t0,
        }
    }

    /// Returns a handle to trigger host-initiated display rotation.
    pub fn rotate_handle(&self) -> GpuRotateHandle {
        GpuRotateHandle {
            pending: self.pending_rotate.clone(),
            waker: self.waker.clone(),
        }
    }

    fn handle_control_chain(&mut self, chain: &AvailChain) -> (u32, Option<(u32, u32)>) {
        let Some((req, resp_desc)) = read_req_and_resp_desc(self.mem.as_ref(), chain) else {
            return (0, None);
        };
        if req.len() < 24 {
            let w = write_resp(
                self.mem.as_ref(),
                resp_desc,
                RESP_ERR_INVALID_PARAMETER,
                0,
                0,
                &[],
            );
            return (w, None);
        }

        let cmd_type = u32::from_le_bytes(req[0..4].try_into().unwrap());
        let flags = u32::from_le_bytes(req[4..8].try_into().unwrap());
        let fence_id = u64::from_le_bytes(req[8..16].try_into().unwrap());
        let ctx_id = u32::from_le_bytes(req[16..20].try_into().unwrap());

        let (resp_type, payload): (u32, Vec<u8>) = if self.mode.is_virgl() {
            self.handle_virgl_cmd(cmd_type, ctx_id, &req)
        } else {
            self.handle_2d_cmd(cmd_type, &req)
        };
        if resp_type >= 0x1200 {
            tracing::warn!(
                cmd = format_args!("0x{cmd_type:x}"),
                ctx_id,
                resp = format_args!("0x{resp_type:x}"),
                "virtio-gpu command error"
            );
        }
        self.trace_cmd(cmd_type, flags, fence_id, ctx_id, &req, resp_type);

        let written = write_resp(
            self.mem.as_ref(),
            resp_desc,
            resp_type,
            flags,
            fence_id,
            &payload,
        );
        let fence_req =
            if self.virgl.is_some() && resp_type < 0x1200 && (flags & VIRTIO_GPU_FLAG_FENCE) != 0 {
                Some((fence_id as u32, ctx_id))
            } else {
                None
            };
        (written, fence_req)
    }

    fn handle_virgl_cmd(&mut self, cmd_type: u32, ctx_id: u32, req: &[u8]) -> (u32, Vec<u8>) {
        let Some(ref svc) = self.virgl else {
            return (RESP_ERR_UNSPEC, Vec::new());
        };
        match cmd_type {
            CMD_GET_DISPLAY_INFO => (RESP_OK_DISPLAY_INFO, self.display_info_payload()),
            CMD_GET_CAPSET_INFO => {
                if req.len() < 28 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let index = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let capset_id = match index {
                    0 => 1, // VIRTIO_GPU_CAPSET_VIRGL
                    1 => 2, // VIRTIO_GPU_CAPSET_VIRGL2
                    _ => return (RESP_ERR_INVALID_PARAMETER, Vec::new()),
                };
                match svc.caps(capset_id) {
                    Ok(caps) => {
                        let mut p = [0u8; 16];
                        p[0..4].copy_from_slice(&caps.capset_id.to_le_bytes());
                        p[4..8].copy_from_slice(&caps.max_ver.to_le_bytes());
                        p[8..12].copy_from_slice(&caps.max_size.to_le_bytes());
                        (RESP_OK_CAPSET_INFO, p.to_vec())
                    }
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_GET_CAPSET => {
                if req.len() < 32 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let capset_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                match svc.caps(capset_id) {
                    Ok(caps) => (RESP_OK_CAPSET, caps.raw),
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_CTX_CREATE => {
                if req.len() < 32 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let nlen = u32::from_le_bytes(req[24..28].try_into().unwrap()) as usize;
                let name = if req.len() >= 32 + nlen.min(64) {
                    &req[32..32 + nlen.min(64)]
                } else {
                    b"guest"
                };
                match svc.ctx_create(ctx_id, name) {
                    Ok(()) => (RESP_OK_NODATA, Vec::new()),
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_CTX_DESTROY => match svc.ctx_destroy(ctx_id) {
                Ok(()) => (RESP_OK_NODATA, Vec::new()),
                Err(e) => (map_gpu3d_err(e), Vec::new()),
            },
            CMD_CTX_ATTACH_RESOURCE => {
                if req.len() < 28 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                match svc.ctx_attach_resource(ctx_id, res_id) {
                    Ok(()) => (RESP_OK_NODATA, Vec::new()),
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_CTX_DETACH_RESOURCE => {
                if req.len() < 28 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                match svc.ctx_detach_resource(ctx_id, res_id) {
                    Ok(()) => (RESP_OK_NODATA, Vec::new()),
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_RESOURCE_CREATE_2D => {
                if req.len() < 40 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let format = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let w = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let h = u32::from_le_bytes(req[36..40].try_into().unwrap());
                let args = ResourceCreateArgs {
                    handle: res_id,
                    target: 2, // PIPE_TEXTURE_2D
                    format,
                    bind: 0x0a, // RENDER_TARGET | SAMPLER_VIEW
                    width: w,
                    height: h,
                    depth: 1,
                    array_size: 1,
                    last_level: 0,
                    nr_samples: 0,
                    flags: 0,
                };
                match svc.resource_create(args) {
                    Ok(()) => {
                        self.virgl_res_dims.insert(res_id, (w, h));
                        (RESP_OK_NODATA, Vec::new())
                    }
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_RESOURCE_CREATE_3D => {
                if req.len() < 68 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let args = ResourceCreateArgs {
                    handle: res_id,
                    target: u32::from_le_bytes(req[28..32].try_into().unwrap()),
                    format: u32::from_le_bytes(req[32..36].try_into().unwrap()),
                    bind: u32::from_le_bytes(req[36..40].try_into().unwrap()),
                    width: u32::from_le_bytes(req[40..44].try_into().unwrap()),
                    height: u32::from_le_bytes(req[44..48].try_into().unwrap()),
                    depth: u32::from_le_bytes(req[48..52].try_into().unwrap()),
                    array_size: u32::from_le_bytes(req[52..56].try_into().unwrap()),
                    last_level: u32::from_le_bytes(req[56..60].try_into().unwrap()),
                    nr_samples: u32::from_le_bytes(req[60..64].try_into().unwrap()),
                    flags: u32::from_le_bytes(req[64..68].try_into().unwrap()),
                };
                match svc.resource_create(args) {
                    Ok(()) => {
                        self.virgl_res_dims
                            .insert(res_id, (args.width, args.height));
                        (RESP_OK_NODATA, Vec::new())
                    }
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_RESOURCE_UNREF => {
                if req.len() < 28 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                match svc.resource_unref(res_id) {
                    Ok(()) => {
                        self.virgl_res_dims.remove(&res_id);
                        if self.scanout_resource == Some(res_id) {
                            self.scanout_resource = None;
                        }
                        (RESP_OK_NODATA, Vec::new())
                    }
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_RESOURCE_ATTACH_BACKING => {
                let Some((res_id, entries)) = parse_attach_backing(self.mem.as_ref(), req) else {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                };
                let mut iovs = Vec::with_capacity(entries.len());
                for (gpa, len) in entries {
                    let Ok(slice) = self.mem.get_slice(GuestAddress(gpa), len as usize) else {
                        return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                    };
                    iovs.push(IoVec {
                        iov_base: slice.ptr_guard_mut().as_ptr().cast(),
                        iov_len: len as usize,
                    });
                }
                match svc.attach_iov(res_id, SendIovecs(iovs)) {
                    Ok(()) => (RESP_OK_NODATA, Vec::new()),
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_RESOURCE_DETACH_BACKING => {
                if req.len() < 28 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                match svc.detach_iov(res_id) {
                    Ok(()) => (RESP_OK_NODATA, Vec::new()),
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_TRANSFER_TO_HOST_2D => {
                if req.len() < 56 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let x = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let y = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let w = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let h = u32::from_le_bytes(req[36..40].try_into().unwrap());
                let offset = u64::from_le_bytes(req[40..48].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[48..52].try_into().unwrap());
                let args = Transfer3dArgs {
                    res_id,
                    ctx_id: 0,
                    level: 0,
                    stride: 0,
                    layer_stride: 0,
                    box_: VirglBox {
                        x,
                        y,
                        z: 0,
                        w,
                        h,
                        d: 1,
                    },
                    offset,
                };
                match svc.transfer_to_host_3d(args) {
                    Ok(()) => (RESP_OK_NODATA, Vec::new()),
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_TRANSFER_TO_HOST_3D | CMD_TRANSFER_FROM_HOST_3D => {
                if req.len() < 72 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let args = Transfer3dArgs {
                    box_: VirglBox {
                        x: u32::from_le_bytes(req[24..28].try_into().unwrap()),
                        y: u32::from_le_bytes(req[28..32].try_into().unwrap()),
                        z: u32::from_le_bytes(req[32..36].try_into().unwrap()),
                        w: u32::from_le_bytes(req[36..40].try_into().unwrap()),
                        h: u32::from_le_bytes(req[40..44].try_into().unwrap()),
                        d: u32::from_le_bytes(req[44..48].try_into().unwrap()),
                    },
                    offset: u64::from_le_bytes(req[48..56].try_into().unwrap()),
                    res_id: u32::from_le_bytes(req[56..60].try_into().unwrap()),
                    level: u32::from_le_bytes(req[60..64].try_into().unwrap()),
                    stride: u32::from_le_bytes(req[64..68].try_into().unwrap()),
                    layer_stride: u32::from_le_bytes(req[68..72].try_into().unwrap()),
                    ctx_id,
                };
                let res = if cmd_type == CMD_TRANSFER_TO_HOST_3D {
                    svc.transfer_to_host_3d(args)
                } else {
                    svc.transfer_from_host_3d(args)
                };
                match res {
                    Ok(()) => (RESP_OK_NODATA, Vec::new()),
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_SUBMIT_3D => {
                if req.len() < 32 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let size = u32::from_le_bytes(req[24..28].try_into().unwrap()) as usize;
                if size == 0 || size > MAX_SUBMIT_BYTES || req.len() < 32 + size {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                match svc.submit_3d(ctx_id, req[32..32 + size].to_vec()) {
                    Ok(()) => (RESP_OK_NODATA, Vec::new()),
                    Err(e) => (map_gpu3d_err(e), Vec::new()),
                }
            }
            CMD_SET_SCANOUT => {
                if req.len() < 48 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let w = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let h = u32::from_le_bytes(req[36..40].try_into().unwrap());
                let scanout_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[44..48].try_into().unwrap());
                if scanout_id != 0 {
                    return (RESP_ERR_INVALID_SCANOUT_ID, Vec::new());
                }
                if res_id == 0 {
                    self.scanout_resource = None;
                    return (RESP_OK_NODATA, Vec::new());
                }
                if !self.virgl_res_dims.contains_key(&res_id) {
                    return (RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                }
                self.scanout_resource = Some(res_id);
                self.scanout_rect = (w, h);
                (RESP_OK_NODATA, Vec::new())
            }
            CMD_RESOURCE_FLUSH => {
                if req.len() < 44 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                let Some(&(rw, rh)) = self.virgl_res_dims.get(&res_id) else {
                    return (RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                };
                if self.scanout_resource == Some(res_id) {
                    let (sw, sh) = self.scanout_rect;
                    let w = if sw > 0 { sw.min(rw) } else { rw };
                    let h = if sh > 0 { sh.min(rh) } else { rh };
                    // Zero-copy IOSurface path on ANGLE Metal; falls back to CPU readback on CGL.
                    if let Ok((pw, ph, iosurface_id)) = svc.render_scanout_iosurface(res_id, w, h) {
                        self.sink.present_iosurface(pw, ph, iosurface_id);
                    } else if let Ok((pw, ph, pixels)) = svc.readback_scanout_xrgb(res_id, w, h) {
                        self.sink.present_xrgb(pw, ph, &pixels);
                    }
                }
                (RESP_OK_NODATA, Vec::new())
            }
            CMD_UPDATE_CURSOR | CMD_MOVE_CURSOR => (RESP_OK_NODATA, Vec::new()),
            _ => (RESP_ERR_UNSPEC, Vec::new()),
        }
    }

    fn handle_2d_cmd(&mut self, cmd_type: u32, req: &[u8]) -> (u32, Vec<u8>) {
        match cmd_type {
            CMD_GET_DISPLAY_INFO => (RESP_OK_DISPLAY_INFO, self.display_info_payload()),
            CMD_RESOURCE_CREATE_2D => {
                if req.len() < 40 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let format = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let w = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let h = u32::from_le_bytes(req[36..40].try_into().unwrap());
                if res_id == 0 || w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let Some(bytes) = (w as usize)
                    .checked_mul(h as usize)
                    .and_then(|px| px.checked_mul(4))
                else {
                    return (RESP_ERR_OUT_OF_MEMORY, Vec::new());
                };
                if bytes > MAX_RESOURCE_BYTES {
                    return (RESP_ERR_OUT_OF_MEMORY, Vec::new());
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
                (RESP_OK_NODATA, Vec::new())
            }
            CMD_RESOURCE_UNREF => {
                if req.len() < 28 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                if self.resources.remove(&res_id).is_none() {
                    return (RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                }
                if self.scanout_resource == Some(res_id) {
                    self.scanout_resource = None;
                }
                (RESP_OK_NODATA, Vec::new())
            }
            CMD_SET_SCANOUT => {
                if req.len() < 48 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let scanout_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[44..48].try_into().unwrap());
                if scanout_id != 0 {
                    return (RESP_ERR_INVALID_SCANOUT_ID, Vec::new());
                }
                if res_id == 0 {
                    self.scanout_resource = None;
                    let bw = self.width.max(1);
                    let bh = self.height.max(1);
                    self.sink
                        .present_xrgb(bw, bh, &vec![0u32; (bw * bh) as usize]);
                    return (RESP_OK_NODATA, Vec::new());
                }
                if !self.resources.contains_key(&res_id) {
                    return (RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                }
                self.scanout_resource = Some(res_id);
                (RESP_OK_NODATA, Vec::new())
            }
            CMD_RESOURCE_ATTACH_BACKING => {
                let Some((res_id, entries)) = parse_attach_backing(self.mem.as_ref(), req) else {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                };
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return (RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                };
                res.backing = entries;
                (RESP_OK_NODATA, Vec::new())
            }
            CMD_RESOURCE_DETACH_BACKING => {
                if req.len() < 28 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return (RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                };
                res.backing.clear();
                (RESP_OK_NODATA, Vec::new())
            }
            CMD_TRANSFER_TO_HOST_2D => {
                if req.len() < 56 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let x = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let y = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let w = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let h = u32::from_le_bytes(req[36..40].try_into().unwrap());
                let offset = u64::from_le_bytes(req[40..48].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[48..52].try_into().unwrap());
                let Some(res) = self.resources.get_mut(&res_id) else {
                    return (RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                };
                if x.saturating_add(w) > res.width || y.saturating_add(h) > res.height {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let stride = res.width as usize * 4;
                let row_bytes = w as usize * 4;
                for row in 0..h as usize {
                    let src_off = offset + ((y as usize + row) * stride + x as usize * 4) as u64;
                    let dst_off = (y as usize + row) * stride + x as usize * 4;
                    if !read_backing(
                        self.mem.as_ref(),
                        &res.backing,
                        src_off,
                        &mut res.pixels[dst_off..dst_off + row_bytes],
                    ) {
                        return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                    }
                }
                (RESP_OK_NODATA, Vec::new())
            }
            CMD_RESOURCE_FLUSH => {
                if req.len() < 44 {
                    return (RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                let Some(res) = self.resources.get(&res_id) else {
                    return (RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                };
                if self.scanout_resource == Some(res_id) {
                    let is_bgra = res.format <= 4;
                    self.xrgb_scratch.clear();
                    self.xrgb_scratch.reserve(res.pixels.len() / 4);
                    for px in res.pixels.as_chunks::<4>().0 {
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
                (RESP_OK_NODATA, Vec::new())
            }
            CMD_UPDATE_CURSOR | CMD_MOVE_CURSOR => (RESP_OK_NODATA, Vec::new()),
            _ => (RESP_ERR_UNSPEC, Vec::new()),
        }
    }

    fn display_info_payload(&self) -> Vec<u8> {
        let mut payload = vec![0u8; 16 * 24];
        payload[8..12].copy_from_slice(&self.width.to_le_bytes());
        payload[12..16].copy_from_slice(&self.height.to_le_bytes());
        payload[16..20].copy_from_slice(&1u32.to_le_bytes());
        payload
    }
}

impl VirtioDevice for VirtioGpu {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_GPU
    }

    fn features(&self) -> u64 {
        if self.mode.is_virgl() {
            VIRTIO_GPU_F_VIRGL
        } else {
            0
        }
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_MAX_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[0..4].copy_from_slice(&self.events_read.to_le_bytes());
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes()); // num_scanouts = 1
        if self.mode.is_virgl() {
            cfg[12..16].copy_from_slice(&2u32.to_le_bytes()); // num_capsets = 2
        }
        for (i, byte) in data.iter_mut().enumerate() {
            let idx = offset.saturating_add(i as u64) as usize;
            *byte = cfg.get(idx).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        let mut clear_bytes = [0u8; 4];
        for (i, &byte) in data.iter().enumerate() {
            let idx = offset.saturating_add(i as u64);
            if (4..8).contains(&idx) {
                clear_bytes[(idx - 4) as usize] = byte;
            }
        }
        let clear_mask = u32::from_le_bytes(clear_bytes);
        self.events_read &= !clear_mask;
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
            let (written, fence_req) = if queue_idx == 0 {
                self.handle_control_chain(&chain)
            } else {
                (0, None)
            };
            if let Some((fence_id, ctx_id)) = fence_req {
                if let Some(ref svc) = self.virgl {
                    self.pending_fences.push_back(PendingFence {
                        fence_id,
                        head_idx: chain.head_idx,
                        written,
                    });
                    if svc.create_fence(fence_id, ctx_id).is_err() {
                        if let Some(pf) = self.pending_fences.pop_back() {
                            if queues[0]
                                .push_used(self.mem.as_ref(), pf.head_idx, pf.written)
                                .is_ok()
                            {
                                raised = true;
                            }
                        }
                    } else {
                        self.trace_msg(format_args!(
                            "FENCE_CREATE fence_id={fence_id} ctx_id={ctx_id} pending={}",
                            self.pending_fences.len()
                        ));
                    }
                    continue;
                }
            }
            if queues[queue_idx]
                .push_used(self.mem.as_ref(), chain.head_idx, written)
                .is_ok()
            {
                raised = true;
            }
        }
        if self.poll(queues) {
            raised = true;
        }
        raised
    }

    fn poll(&mut self, queues: &mut [VirtQueue]) -> bool {
        let mut raised = false;
        let mut done = Vec::new();
        {
            let mut cf = self.completed_fences.lock().unwrap();
            while let Some(fid) = cf.pop_front() {
                done.push(fid);
            }
        }
        for fid in done {
            // virglrenderer's write_fence(fid) signals all fences up to and including `fid`.
            let mut idx = 0;
            while idx < self.pending_fences.len() {
                if self.pending_fences[idx].fence_id <= fid {
                    let pf = self.pending_fences.remove(idx).unwrap();
                    self.trace_msg(format_args!(
                        "FENCE_SIGNAL fence_id={} (via {fid}) head={} remaining={}",
                        pf.fence_id,
                        pf.head_idx,
                        self.pending_fences.len()
                    ));
                    if queues[0]
                        .push_used(self.mem.as_ref(), pf.head_idx, pf.written)
                        .is_ok()
                    {
                        raised = true;
                    }
                } else {
                    idx += 1;
                }
            }
        }
        raised
    }

    fn poll_config_irq(&mut self) -> bool {
        if self.pending_rotate.swap(false, Ordering::AcqRel) {
            std::mem::swap(&mut self.width, &mut self.height);
            self.scanout_rect = (self.width, self.height);
            self.events_read |= VIRTIO_GPU_EVENT_DISPLAY;
            return true;
        }
        false
    }

    fn reset(&mut self) {
        self.resources.clear();
        self.virgl_res_dims.clear();
        self.scanout_resource = None;
        self.pending_fences.clear();
        self.completed_fences.lock().unwrap().clear();
        self.events_read = 0;
        self.pending_rotate.store(false, Ordering::Release);
    }

    fn prepare_snapshot(&mut self, queues: &mut [VirtQueue]) -> SnapResult<()> {
        if self.mode.is_virgl() && self.virgl.is_some() {
            let deadline = Instant::now() + std::time::Duration::from_millis(100);
            while !self.pending_fences.is_empty() && Instant::now() < deadline {
                if let Some(ref virgl) = self.virgl {
                    virgl.poll();
                }
                let _ = self.poll(queues);
                if !self.pending_fences.is_empty() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
        Ok(())
    }

    fn save_device_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u32(self.width);
        w.write_u32(self.height);
        w.write_bool(self.scanout_resource.is_some());
        w.write_u32(self.scanout_resource.unwrap_or(0));
        w.write_u32(self.scanout_rect.0);
        w.write_u32(self.scanout_rect.1);
        if self.mode.is_virgl() {
            if let (Some(ref virgl), Some(res_id)) = (&self.virgl, self.scanout_resource) {
                let sw = if self.scanout_rect.0 > 0 {
                    self.scanout_rect.0
                } else {
                    self.width
                };
                let sh = if self.scanout_rect.1 > 0 {
                    self.scanout_rect.1
                } else {
                    self.height
                };
                if let Ok((rw, rh, xrgb)) = virgl.readback_scanout_xrgb(res_id, sw, sh) {
                    if rw > 0 && rh > 0 && !xrgb.is_empty() {
                        let mut pixels = Vec::with_capacity(xrgb.len() * 4);
                        for px in xrgb {
                            pixels.push((px & 0xff) as u8);
                            pixels.push(((px >> 8) & 0xff) as u8);
                            pixels.push(((px >> 16) & 0xff) as u8);
                            pixels.push(0xff);
                        }
                        w.write_u32(1);
                        w.write_u32(res_id);
                        w.write_u32(rw);
                        w.write_u32(rh);
                        w.write_u32(1); // BGRA
                        w.write_bytes(&pixels)?;
                        w.write_u32(0); // no backing iovecs
                        return Ok(());
                    }
                }
            }
            w.write_u32(0);
            return Ok(());
        }
        w.write_u32(self.resources.len() as u32);
        for (&res_id, res) in &self.resources {
            w.write_u32(res_id);
            w.write_u32(res.width);
            w.write_u32(res.height);
            w.write_u32(res.format);
            w.write_bytes(&res.pixels)?;
            w.write_u32(res.backing.len() as u32);
            for &(addr, len) in &res.backing {
                w.write_u64(addr);
                w.write_u32(len);
            }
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
        self.width = r.read_u32()?;
        self.height = r.read_u32()?;
        let has_scanout = r.read_bool()?;
        let scanout_id = r.read_u32()?;
        self.scanout_resource = if has_scanout { Some(scanout_id) } else { None };
        let sw = r.read_u32()?;
        let sh = r.read_u32()?;
        self.scanout_rect = (sw, sh);
        let res_count = r.read_u32()? as usize;
        if res_count > 256 {
            return Err(SnapshotError::InvalidBounds(
                "virtio-gpu resource count > 256",
            ));
        }
        self.resources.clear();
        for _ in 0..res_count {
            let res_id = r.read_u32()?;
            let rw = r.read_u32()?;
            let rh = r.read_u32()?;
            let format = r.read_u32()?;
            let pixels = r.read_bytes(64 * 1024 * 1024)?;
            let back_len = r.read_u32()? as usize;
            if back_len > 4096 {
                return Err(SnapshotError::InvalidBounds(
                    "virtio-gpu backing count > 4096",
                ));
            }
            let mut backing = Vec::with_capacity(back_len);
            for _ in 0..back_len {
                backing.push((r.read_u64()?, r.read_u32()?));
            }
            self.resources.insert(
                res_id,
                Resource2D {
                    width: rw,
                    height: rh,
                    format,
                    pixels,
                    backing,
                },
            );
        }
        if self.mode.is_virgl() {
            self.virgl_res_dims.clear();
            self.pending_fences.clear();
            self.completed_fences.lock().unwrap().clear();
            if let Some(ref virgl) = self.virgl {
                virgl.reset().map_err(|e| {
                    SnapshotError::InvalidData(format!("virgl reset failed on restore: {e}"))
                })?;
            }
        }
        Ok(())
    }

    fn on_post_restore(&mut self) {
        if let Some(res_id) = self.scanout_resource {
            if let Some(res) = self.resources.get(&res_id) {
                let is_bgra = res.format <= 4;
                self.xrgb_scratch.clear();
                self.xrgb_scratch.reserve(res.pixels.len() / 4);
                for px in res.pixels.as_chunks::<4>().0 {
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
        }
    }
}

impl VirtioGpu {
    fn trace_msg(&self, args: std::fmt::Arguments<'_>) {
        if let Some(ref tf) = self.trace {
            if let Ok(mut guard) = tf.lock() {
                let _ = writeln!(
                    guard,
                    "[{:.3}ms] {args}",
                    self.trace_t0.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
    }

    fn trace_cmd(
        &self,
        cmd_type: u32,
        flags: u32,
        fence_id: u64,
        ctx_id: u32,
        req: &[u8],
        resp_type: u32,
    ) {
        if self.trace.is_none() {
            return;
        }
        let u32_at = |off: usize| -> u32 {
            req.get(off..off + 4)
                .and_then(|s| s.try_into().ok())
                .map(u32::from_le_bytes)
                .unwrap_or(0)
        };
        let name = match cmd_type {
            CMD_GET_DISPLAY_INFO => "GET_DISPLAY_INFO",
            CMD_RESOURCE_CREATE_2D => "RESOURCE_CREATE_2D",
            CMD_RESOURCE_UNREF => "RESOURCE_UNREF",
            CMD_SET_SCANOUT => "SET_SCANOUT",
            CMD_RESOURCE_FLUSH => "RESOURCE_FLUSH",
            CMD_TRANSFER_TO_HOST_2D => "TRANSFER_TO_HOST_2D",
            CMD_RESOURCE_ATTACH_BACKING => "ATTACH_BACKING",
            CMD_RESOURCE_DETACH_BACKING => "DETACH_BACKING",
            CMD_GET_CAPSET_INFO => "GET_CAPSET_INFO",
            CMD_GET_CAPSET => "GET_CAPSET",
            CMD_CTX_CREATE => "CTX_CREATE",
            CMD_CTX_DESTROY => "CTX_DESTROY",
            CMD_CTX_ATTACH_RESOURCE => "CTX_ATTACH_RESOURCE",
            CMD_CTX_DETACH_RESOURCE => "CTX_DETACH_RESOURCE",
            CMD_RESOURCE_CREATE_3D => "RESOURCE_CREATE_3D",
            CMD_TRANSFER_TO_HOST_3D => "TRANSFER_TO_HOST_3D",
            CMD_TRANSFER_FROM_HOST_3D => "TRANSFER_FROM_HOST_3D",
            CMD_SUBMIT_3D => "SUBMIT_3D",
            CMD_UPDATE_CURSOR => "UPDATE_CURSOR",
            CMD_MOVE_CURSOR => "MOVE_CURSOR",
            _ => "UNKNOWN",
        };
        match cmd_type {
            CMD_RESOURCE_CREATE_3D => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} res={} target={} fmt={} bind=0x{:x} size={}x{}x{} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}",
                u32_at(24), u32_at(28), u32_at(32), u32_at(36), u32_at(40), u32_at(44), u32_at(48)
            )),
            CMD_RESOURCE_CREATE_2D => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} res={} fmt={} size={}x{} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}",
                u32_at(24), u32_at(28), u32_at(32), u32_at(36)
            )),
            CMD_RESOURCE_UNREF | CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE
            | CMD_RESOURCE_DETACH_BACKING => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} res={} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}",
                u32_at(24)
            )),
            CMD_RESOURCE_ATTACH_BACKING => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} res={} nr_entries={} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}",
                u32_at(24), u32_at(28)
            )),
            CMD_SET_SCANOUT => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} scanout={} res={} size={}x{} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}",
                u32_at(40), u32_at(44), u32_at(32), u32_at(36)
            )),
            CMD_RESOURCE_FLUSH => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} res={} size={}x{} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}",
                u32_at(40), u32_at(32), u32_at(36)
            )),
            CMD_TRANSFER_TO_HOST_2D => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} res={} size={}x{} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}",
                u32_at(48), u32_at(32), u32_at(36)
            )),
            CMD_TRANSFER_TO_HOST_3D | CMD_TRANSFER_FROM_HOST_3D => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} res={} size={}x{}x{} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}",
                u32_at(56), u32_at(36), u32_at(40), u32_at(44)
            )),
            CMD_SUBMIT_3D => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} size={} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}",
                u32_at(24)
            )),
            _ => self.trace_msg(format_args!(
                "CMD {name}(0x{cmd_type:x}) ctx={ctx_id} flags=0x{flags:x} fence={fence_id} resp=0x{resp_type:x}"
            )),
        }
    }
}

fn map_gpu3d_err(err: Gpu3dError) -> u32 {
    match err {
        Gpu3dError::InvalidContext(_) => RESP_ERR_INVALID_CONTEXT_ID,
        Gpu3dError::InvalidResource(_) => RESP_ERR_INVALID_RESOURCE_ID,
        Gpu3dError::ResourceLimit => RESP_ERR_OUT_OF_MEMORY,
        Gpu3dError::InvalidCommandBuffer => RESP_ERR_INVALID_PARAMETER,
        _ => RESP_ERR_UNSPEC,
    }
}

fn parse_attach_backing(mem: &GuestMemoryMmap, req: &[u8]) -> Option<(u32, Vec<(u64, u32)>)> {
    if req.len() < 32 {
        return None;
    }
    let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
    let nr = u32::from_le_bytes(req[28..32].try_into().unwrap()) as usize;
    if nr == 0 || nr > MAX_BACKING_ENTRIES || req.len() < 32 + nr * 16 {
        return None;
    }
    let mut entries = Vec::with_capacity(nr);
    for i in 0..nr {
        let off = 32 + i * 16;
        let gpa = u64::from_le_bytes(req[off..off + 8].try_into().unwrap());
        let len = u32::from_le_bytes(req[off + 8..off + 12].try_into().unwrap());
        if len == 0 || !mem.check_range(GuestAddress(gpa), len as usize) {
            return None;
        }
        entries.push((gpa, len));
    }
    Some((res_id, entries))
}

fn read_req_and_resp_desc(
    mem: &GuestMemoryMmap,
    chain: &AvailChain,
) -> Option<(Vec<u8>, Option<ChainDesc>)> {
    let mut req = Vec::new();
    let mut resp_desc = None;
    let max_req = MAX_SUBMIT_BYTES + 4096;
    for d in &chain.descs {
        if d.is_write {
            if resp_desc.is_none() {
                resp_desc = Some(*d);
            }
        } else if d.len > 0
            && (d.len as usize) <= max_req
            && req.len() + (d.len as usize) <= max_req
        {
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
    resp_desc: Option<ChainDesc>,
    resp_type: u32,
    flags: u32,
    fence_id: u64,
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
    if (flags & VIRTIO_GPU_FLAG_FENCE) != 0 {
        buf[4..8].copy_from_slice(&VIRTIO_GPU_FLAG_FENCE.to_le_bytes());
        buf[8..16].copy_from_slice(&fence_id.to_le_bytes());
    }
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

    #[test]
    fn gpu_virgl_capsets_and_bad_3d_cmds() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x4_0000)]).unwrap());
        let sink = Arc::new(HeadlessDisplay::new());
        let mut gpu = VirtioGpu::new_with_mode(mem.clone(), 1080, 1920, sink, GpuMode::Virgl, None);
        assert_eq!(gpu.features() & VIRTIO_GPU_F_VIRGL, VIRTIO_GPU_F_VIRGL);

        let mut q = VirtQueue::new(64);
        q.size = 16;
        q.desc_addr = 0x1000;
        q.avail_addr = 0x2000;
        q.used_addr = 0x3000;
        q.ready = true;
        let mut queues = [q, VirtQueue::new(16)];

        // Capset info
        let mut cap_info = [0u8; 28];
        cap_info[0..4].copy_from_slice(&CMD_GET_CAPSET_INFO.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 0, &cap_info, 40),
            RESP_OK_CAPSET_INFO
        );

        // Bad SUBMIT_3D on missing context
        let mut bad_sub = [0u8; 36];
        bad_sub[0..4].copy_from_slice(&CMD_SUBMIT_3D.to_le_bytes());
        bad_sub[16..20].copy_from_slice(&77u32.to_le_bytes()); // ctx 77 missing
        bad_sub[24..28].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 1, &bad_sub, 24),
            RESP_ERR_INVALID_CONTEXT_ID
        );

        // Bad CTX_DESTROY on missing context
        let mut bad_destroy = [0u8; 24];
        bad_destroy[0..4].copy_from_slice(&CMD_CTX_DESTROY.to_le_bytes());
        bad_destroy[16..20].copy_from_slice(&77u32.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 2, &bad_destroy, 24),
            RESP_ERR_INVALID_CONTEXT_ID
        );
    }

    #[test]
    fn gpu_rotate_swaps_dimensions_and_raises_display_event() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x4_0000)]).unwrap());
        let sink = Arc::new(HeadlessDisplay::new());
        let mut gpu = VirtioGpu::new(mem.clone(), 1080, 1920, sink);
        let rotate = gpu.rotate_handle();

        assert!(!gpu.poll_config_irq());
        rotate.trigger();
        assert!(gpu.poll_config_irq());
        assert!(!gpu.poll_config_irq());

        let mut cfg = [0u8; 4];
        gpu.read_config(0, &mut cfg);
        assert_eq!(u32::from_le_bytes(cfg), VIRTIO_GPU_EVENT_DISPLAY);

        let mut q = VirtQueue::new(64);
        q.size = 16;
        q.desc_addr = 0x1000;
        q.avail_addr = 0x2000;
        q.used_addr = 0x3000;
        q.ready = true;
        let mut queues = [q, VirtQueue::new(16)];

        let mut info = [0u8; 24];
        info[0..4].copy_from_slice(&CMD_GET_DISPLAY_INFO.to_le_bytes());
        assert_eq!(
            send_cmd(&mut gpu, &mut queues, &mem, 0, &info, 24 + 16 * 24),
            RESP_OK_DISPLAY_INFO
        );
        let mut payload = [0u8; 16];
        mem.read_slice(&mut payload, GuestAddress(0x7000 + 24))
            .unwrap();
        let w = u32::from_le_bytes(payload[8..12].try_into().unwrap());
        let h = u32::from_le_bytes(payload[12..16].try_into().unwrap());
        assert_eq!((w, h), (1920, 1080));

        // Clear events_read via events_clear at offset 4
        gpu.write_config(4, &VIRTIO_GPU_EVENT_DISPLAY.to_le_bytes());
        gpu.read_config(0, &mut cfg);
        assert_eq!(u32::from_le_bytes(cfg), 0);
    }

    #[test]
    fn gpu_virgl_snapshot_roundtrip_and_bounds_check() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x4_0000)]).unwrap());
        let sink = Arc::new(HeadlessDisplay::new());
        let mut gpu = VirtioGpu::new_with_mode(mem.clone(), 1080, 1920, sink, GpuMode::Virgl, None);
        gpu.scanout_resource = Some(7);
        gpu.scanout_rect = (1080, 1920);
        gpu.virgl_res_dims.insert(7, (1080, 1920));

        let mut w = SnapshotWriter::new();
        gpu.save_device_state(&mut w).unwrap();
        let bytes = w.into_vec();

        // Restore onto the same Virgl-mode device after mutating state (VirglService is process-wide).
        gpu.width = 800;
        gpu.height = 600;
        gpu.scanout_resource = None;
        gpu.virgl_res_dims.insert(99, (800, 600));
        let mut r = SnapshotReader::new(&bytes);
        gpu.restore_device_state(&mut r, 1).unwrap();
        assert_eq!((gpu.width, gpu.height), (1080, 1920));
        assert_eq!(gpu.scanout_resource, Some(7));
        if gpu.mode.is_virgl() {
            assert!(gpu.virgl_res_dims.is_empty());
        }

        // Corrupt res_count > 256 must be rejected.
        let mut bad = SnapshotWriter::new();
        bad.write_u32(1080);
        bad.write_u32(1920);
        bad.write_bool(false);
        bad.write_u32(0);
        bad.write_u32(0);
        bad.write_u32(0);
        bad.write_u32(999);
        let bad_bytes = bad.into_vec();
        let mut r_bad = SnapshotReader::new(&bad_bytes);
        assert!(gpu.restore_device_state(&mut r_bad, 1).is_err());
    }
}
