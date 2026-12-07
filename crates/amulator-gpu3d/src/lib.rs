//! Safe `virglrenderer` FFI wrapper and dedicated render-thread service for macOS CGL.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

pub const MAX_RESOURCES: usize = 8192;
pub const MAX_CONTEXTS: usize = 256;
pub const MAX_RESOURCE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_SUBMIT_BYTES: usize = 1024 * 1024;
pub const MAX_DIM: u32 = 16_384;

#[repr(C)]
struct VirglGlCtxParam {
    version: c_int,
    shared: bool,
    major_ver: c_int,
    minor_ver: c_int,
    compat_ctx: c_int,
}

#[repr(C)]
struct VirglRendererCallbacks {
    version: c_int,
    write_fence: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    create_gl_context: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> *mut c_void>,
    destroy_gl_context: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    make_current: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> c_int>,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ResourceCreateArgs {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VirglBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Transfer3dArgs {
    pub res_id: u32,
    pub ctx_id: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
    pub box_: VirglBox,
    pub offset: u64,
}

#[cfg(unix)]
pub type IoVec = libc::iovec;

#[cfg(not(unix))]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct IoVec {
    pub iov_base: *mut c_void,
    pub iov_len: usize,
}

/// Wrapper for `Vec<IoVec>` sent to the dedicated render thread.
/// # Safety
/// The backing guest memory pointers inside `IoVec` must remain valid until
/// `resource_detach_iov` or `resource_unref` completes.
#[derive(Debug)]
pub struct SendIovecs(pub Vec<IoVec>);

// SAFETY: `IoVec` points into VM `GuestMemoryMmap` which is thread-safe and outlives resources.
unsafe impl Send for SendIovecs {}

#[cfg(target_os = "macos")]
#[link(name = "virglrenderer")]
extern "C" {
    fn virgl_renderer_init(
        cookie: *mut c_void,
        flags: c_int,
        cb: *mut VirglRendererCallbacks,
    ) -> c_int;
    fn virgl_renderer_cleanup(cookie: *mut c_void);
    fn virgl_renderer_poll();
    fn virgl_renderer_get_cap_set(set: u32, max_ver: *mut u32, max_size: *mut u32);
    fn virgl_renderer_fill_caps(set: u32, version: u32, caps: *mut c_void);
    fn virgl_renderer_context_create(handle: u32, nlen: u32, name: *const c_char) -> c_int;
    fn virgl_renderer_context_destroy(handle: u32);
    fn virgl_renderer_ctx_attach_resource(ctx_id: c_int, res_handle: c_int);
    fn virgl_renderer_ctx_detach_resource(ctx_id: c_int, res_handle: c_int);
    fn virgl_renderer_resource_create(
        args: *mut ResourceCreateArgs,
        iov: *mut IoVec,
        num_iovs: u32,
    ) -> c_int;
    fn virgl_renderer_resource_unref(res_handle: u32);
    fn virgl_renderer_resource_attach_iov(
        res_handle: c_int,
        iov: *mut IoVec,
        num_iovs: c_int,
    ) -> c_int;
    fn virgl_renderer_resource_detach_iov(
        res_handle: c_int,
        iov: *mut *mut IoVec,
        num_iovs: *mut c_int,
    );
    fn virgl_renderer_submit_cmd(buffer: *mut c_void, ctx_id: c_int, ndw: c_int) -> c_int;
    fn virgl_renderer_transfer_read_iov(
        handle: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        box_: *mut VirglBox,
        offset: u64,
        iov: *mut IoVec,
        iovec_cnt: c_int,
    ) -> c_int;
    fn virgl_renderer_transfer_write_iov(
        handle: u32,
        ctx_id: u32,
        level: c_int,
        stride: u32,
        layer_stride: u32,
        box_: *mut VirglBox,
        offset: u64,
        iov: *mut IoVec,
        iovec_cnt: u32,
    ) -> c_int;
    fn virgl_renderer_create_fence(client_fence_id: c_int, ctx_id: u32) -> c_int;
    fn virgl_renderer_resource_get_info(res_handle: c_int, info: *mut VirglResourceInfo) -> c_int;
    fn virgl_renderer_reset();
    fn virgl_set_log_callback(
        cb: Option<unsafe extern "C" fn(c_int, *const c_char, *mut c_void)>,
        user_data: *mut c_void,
        free_cb: Option<unsafe extern "C" fn(*mut c_void)>,
    );
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
mod virgl_stub {
    use super::*;
    pub unsafe fn virgl_renderer_init(
        _: *mut c_void,
        _: c_int,
        _: *mut VirglRendererCallbacks,
    ) -> c_int {
        -1
    }
    pub unsafe fn virgl_renderer_cleanup(_: *mut c_void) {}
    pub unsafe fn virgl_renderer_poll() {}
    pub unsafe fn virgl_renderer_get_cap_set(_: u32, _: *mut u32, _: *mut u32) {}
    pub unsafe fn virgl_renderer_fill_caps(_: u32, _: u32, _: *mut c_void) {}
    pub unsafe fn virgl_renderer_context_create(_: u32, _: u32, _: *const c_char) -> c_int {
        -1
    }
    pub unsafe fn virgl_renderer_context_destroy(_: u32) {}
    pub unsafe fn virgl_renderer_ctx_attach_resource(_: c_int, _: c_int) {}
    pub unsafe fn virgl_renderer_ctx_detach_resource(_: c_int, _: c_int) {}
    pub unsafe fn virgl_renderer_resource_create(
        _: *mut ResourceCreateArgs,
        _: *mut IoVec,
        _: u32,
    ) -> c_int {
        -1
    }
    pub unsafe fn virgl_renderer_resource_unref(_: u32) {}
    pub unsafe fn virgl_renderer_resource_attach_iov(_: c_int, _: *mut IoVec, _: c_int) -> c_int {
        -1
    }
    pub unsafe fn virgl_renderer_resource_detach_iov(_: c_int, _: *mut *mut IoVec, _: *mut c_int) {}
    pub unsafe fn virgl_renderer_submit_cmd(_: *mut c_void, _: c_int, _: c_int) -> c_int {
        -1
    }
    pub unsafe fn virgl_renderer_transfer_read_iov(
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: *mut VirglBox,
        _: u64,
        _: *mut IoVec,
        _: c_int,
    ) -> c_int {
        -1
    }
    pub unsafe fn virgl_renderer_transfer_write_iov(
        _: u32,
        _: u32,
        _: c_int,
        _: u32,
        _: u32,
        _: *mut VirglBox,
        _: u64,
        _: *mut IoVec,
        _: u32,
    ) -> c_int {
        -1
    }
    pub unsafe fn virgl_renderer_create_fence(_: c_int, _: u32) -> c_int {
        -1
    }
    pub unsafe fn virgl_renderer_resource_get_info(_: c_int, _: *mut VirglResourceInfo) -> c_int {
        -1
    }
    pub unsafe fn virgl_renderer_reset() {}
    pub unsafe fn virgl_set_log_callback(
        _: Option<unsafe extern "C" fn(c_int, *const c_char, *mut c_void)>,
        _: *mut c_void,
        _: Option<unsafe extern "C" fn(*mut c_void)>,
    ) {
    }
}

#[cfg(not(target_os = "macos"))]
use virgl_stub::*;

#[repr(C)]
#[derive(Default)]
struct VirglResourceInfo {
    handle: u32,
    virgl_format: u32,
    width: u32,
    height: u32,
    depth: u32,
    flags: u32,
    tex_id: u32,
    stride: u32,
    drm_fourcc: c_int,
    fd: c_int,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VirglBackendKind {
    #[default]
    AngleMetal,
    Cgl,
}

#[cfg(target_os = "macos")]
trait GlContextBackend: Send + Sync {
    fn virgl_flags(&self) -> c_int;
    /// # Safety
    /// Must only be called on the dedicated virgl render thread.
    unsafe fn create_context(&self, param: *mut c_void) -> *mut c_void;
    /// # Safety
    /// `ctx` must have been created by `create_context` on this backend.
    unsafe fn destroy_context(&self, ctx: *mut c_void);
    /// # Safety
    /// `ctx` must be null or created by `create_context` on this backend.
    unsafe fn make_current(&self, ctx: *mut c_void) -> c_int;
    /// Zero-copy blit of `tex_id` into a cached `IOSurface` (ANGLE Metal only).
    fn present_iosurface(&self, _tex_id: u32, _w: u32, _h: u32) -> Result<u32, Gpu3dError> {
        Err(Gpu3dError::Virgl(-1))
    }
}

#[cfg(target_os = "macos")]
mod angle_egl {
    use std::ffi::{c_int, c_uint, c_void};
    use std::sync::atomic::{AtomicPtr, Ordering};
    use std::sync::Mutex;

    const EGL_PLATFORM_ANGLE_ANGLE: c_uint = 0x3202;
    const EGL_PLATFORM_ANGLE_TYPE_ANGLE: c_int = 0x3203;
    const EGL_PLATFORM_ANGLE_TYPE_METAL_ANGLE: c_int = 0x3489;
    const EGL_NONE: c_int = 0x3038;
    const EGL_WIDTH: c_int = 0x3057;
    const EGL_HEIGHT: c_int = 0x3056;
    const EGL_TEXTURE_FORMAT: c_int = 0x3080;
    const EGL_TEXTURE_TARGET: c_int = 0x3081;
    const EGL_TEXTURE_RGBA: c_int = 0x305E;
    const EGL_TEXTURE_2D: c_int = 0x305F;
    const EGL_RED_SIZE: c_int = 0x3024;
    const EGL_GREEN_SIZE: c_int = 0x3023;
    const EGL_BLUE_SIZE: c_int = 0x3022;
    const EGL_ALPHA_SIZE: c_int = 0x3021;
    const EGL_SURFACE_TYPE: c_int = 0x3033;
    const EGL_PBUFFER_BIT: c_int = 0x0001;
    const EGL_BIND_TO_TEXTURE_RGBA: c_int = 0x303A;
    const EGL_TRUE: c_int = 1;
    const EGL_RENDERABLE_TYPE: c_int = 0x3040;
    const EGL_OPENGL_ES3_BIT: c_int = 0x0040;
    const EGL_OPENGL_ES_API: c_uint = 0x30A0;
    const EGL_CONTEXT_CLIENT_VERSION: c_int = 0x3098;
    const EGL_IOSURFACE_ANGLE: c_uint = 0x3454;
    const EGL_IOSURFACE_PLANE_ANGLE: c_int = 0x345A;
    const EGL_TEXTURE_TYPE_ANGLE: c_int = 0x345C;
    const EGL_TEXTURE_INTERNAL_FORMAT_ANGLE: c_int = 0x345D;
    const GL_BGRA_EXT: c_int = 0x80E1;
    const GL_UNSIGNED_BYTE: c_int = 0x1401;
    const GL_TEXTURE_2D: c_uint = 0x0DE1;
    const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
    const GL_READ_FRAMEBUFFER: c_uint = 0x8CA8;
    const GL_DRAW_FRAMEBUFFER: c_uint = 0x8CA9;
    const GL_COLOR_BUFFER_BIT: c_uint = 0x00004000;
    const GL_NEAREST: c_uint = 0x2600;
    const VIRGL_RENDERER_USE_GLES: c_int = 1 << 4;

    const EGL_EXTENSIONS: c_int = 0x3055;

    type EGLDisplay = *mut c_void;
    type EGLConfig = *mut c_void;
    type EGLContext = *mut c_void;
    type EGLSurface = *mut c_void;

    #[link(name = "EGL")]
    extern "C" {
        fn eglGetPlatformDisplay(
            platform: c_uint,
            native_display: *mut c_void,
            attrib_list: *const isize,
        ) -> EGLDisplay;
        fn eglInitialize(dpy: EGLDisplay, major: *mut c_int, minor: *mut c_int) -> c_uint;
        fn eglTerminate(dpy: EGLDisplay) -> c_uint;
        fn eglBindAPI(api: c_uint) -> c_uint;
        fn eglChooseConfig(
            dpy: EGLDisplay,
            attrib_list: *const c_int,
            configs: *mut EGLConfig,
            config_size: c_int,
            num_config: *mut c_int,
        ) -> c_uint;
        fn eglCreateContext(
            dpy: EGLDisplay,
            config: EGLConfig,
            share_context: EGLContext,
            attrib_list: *const c_int,
        ) -> EGLContext;
        fn eglDestroyContext(dpy: EGLDisplay, ctx: EGLContext) -> c_uint;
        fn eglMakeCurrent(
            dpy: EGLDisplay,
            draw: EGLSurface,
            read: EGLSurface,
            ctx: EGLContext,
        ) -> c_uint;
        pub(super) fn eglGetCurrentContext() -> EGLContext;
        fn eglGetCurrentSurface(readdraw: c_int) -> EGLSurface;
        fn eglCreatePbufferFromClientBuffer(
            dpy: EGLDisplay,
            buftype: c_uint,
            buffer: *mut c_void,
            config: EGLConfig,
            attrib_list: *const c_int,
        ) -> EGLSurface;
        fn eglDestroySurface(dpy: EGLDisplay, surface: EGLSurface) -> c_uint;
        fn eglQueryString(dpy: EGLDisplay, name: c_int) -> *const std::ffi::c_char;
        fn eglGetProcAddress(procname: *const std::ffi::c_char) -> *mut c_void;
    }

    type SetBlobFn = extern "C" fn(*const c_void, isize, *const c_void, isize);
    type GetBlobFn = extern "C" fn(*const c_void, isize, *mut c_void, isize) -> isize;
    type SetBlobCacheFuncsFn = extern "C" fn(EGLDisplay, SetBlobFn, GetBlobFn);

    fn blob_cache_dir() -> &'static std::path::PathBuf {
        static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            // v2: bumped after disabling dual-source blending & MSAA in VirglRenderer::caps.
            let base = std::env::var_os("HOME")
                .map(|h| std::path::PathBuf::from(h).join("Library/Caches/amulator/shaders/v2"))
                .unwrap_or_else(|| std::env::temp_dir().join("amulator-shaders-v2"));
            let _ = std::fs::create_dir_all(&base);
            base
        })
    }

    fn blob_cache_path(key: &[u8]) -> std::path::PathBuf {
        let mut h1: u64 = 0xcbf29ce484222325;
        let mut h2: u64 = 0x9e3779b97f4a7c15;
        for &b in key {
            h1 = (h1 ^ u64::from(b)).wrapping_mul(0x100000001b3);
            h2 = (h2 ^ u64::from(b)).wrapping_mul(0xbf58476d1ce4e5b9);
        }
        blob_cache_dir().join(format!("{h1:016x}{h2:016x}.bin"))
    }

    extern "C" fn blob_set(
        key: *const c_void,
        key_size: isize,
        value: *const c_void,
        value_size: isize,
    ) {
        if key.is_null()
            || value.is_null()
            || !(1..=4096).contains(&key_size)
            || !(0..=8 * 1024 * 1024).contains(&value_size)
        {
            return;
        }
        // SAFETY: pointers are non-null and lengths were bounds-checked above.
        let (k, v) = unsafe {
            (
                std::slice::from_raw_parts(key.cast::<u8>(), key_size as usize),
                std::slice::from_raw_parts(value.cast::<u8>(), value_size as usize),
            )
        };
        let path = blob_cache_path(k);
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        let mut out = Vec::with_capacity(4 + k.len() + v.len());
        out.extend_from_slice(&(k.len() as u32).to_le_bytes());
        out.extend_from_slice(k);
        out.extend_from_slice(v);
        if std::fs::write(&tmp, &out).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    extern "C" fn blob_get(
        key: *const c_void,
        key_size: isize,
        value: *mut c_void,
        value_size: isize,
    ) -> isize {
        if key.is_null() || key_size <= 0 || key_size > 4096 {
            return 0;
        }
        // SAFETY: `key` is non-null and `key_size` is in `1..=4096`.
        let k = unsafe { std::slice::from_raw_parts(key.cast::<u8>(), key_size as usize) };
        let Ok(data) = std::fs::read(blob_cache_path(k)) else {
            return 0;
        };
        if data.len() < 4 {
            return 0;
        }
        let stored_klen = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
        if data.len() < 4 + stored_klen || &data[4..4 + stored_klen] != k {
            return 0;
        }
        let val = &data[4 + stored_klen..];
        if !value.is_null() && value_size >= val.len() as isize {
            // SAFETY: `value` is non-null and caller provided `value_size >= val.len()` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(val.as_ptr(), value.cast::<u8>(), val.len());
            }
        }
        val.len() as isize
    }

    fn install_blob_cache(dpy: EGLDisplay) {
        // SAFETY: `dpy` is an initialized `EGLDisplay`.
        let ext_ptr = unsafe { eglQueryString(dpy, EGL_EXTENSIONS) };
        if ext_ptr.is_null() {
            return;
        }
        // SAFETY: `eglQueryString` returns a NUL-terminated static C string.
        let exts = unsafe { std::ffi::CStr::from_ptr(ext_ptr) }.to_string_lossy();
        if !exts
            .split_whitespace()
            .any(|e| e == "EGL_ANDROID_blob_cache")
        {
            return;
        }
        // SAFETY: static NUL-terminated proc name.
        let sym = unsafe { eglGetProcAddress(c"eglSetBlobCacheFuncsANDROID".as_ptr()) };
        if sym.is_null() {
            return;
        }
        // SAFETY: `EGL_ANDROID_blob_cache` is advertised and `sym` matches its C signature.
        let set_funcs: SetBlobCacheFuncsFn = unsafe { std::mem::transmute(sym) };
        set_funcs(dpy, blob_set, blob_get);
    }

    #[link(name = "GLESv2")]
    extern "C" {
        fn glGenFramebuffers(n: c_int, framebuffers: *mut c_uint);
        fn glDeleteFramebuffers(n: c_int, framebuffers: *const c_uint);
        fn glBindFramebuffer(target: c_uint, framebuffer: c_uint);
        fn glFramebufferTexture2D(
            target: c_uint,
            attachment: c_uint,
            textarget: c_uint,
            texture: c_uint,
            level: c_int,
        );
        fn glBlitFramebuffer(
            src_x0: c_int,
            src_y0: c_int,
            src_x1: c_int,
            src_y1: c_int,
            dst_x0: c_int,
            dst_y0: c_int,
            dst_x1: c_int,
            dst_y1: c_int,
            mask: c_uint,
            filter: c_uint,
        );
        fn glCheckFramebufferStatus(target: c_uint) -> c_uint;
        fn glClearColor(red: f32, green: f32, blue: f32, alpha: f32);
        fn glClear(mask: c_uint);
        fn glFinish();
        pub(super) fn glFlush();
    }

    #[link(name = "IOSurface", kind = "framework")]
    extern "C" {
        static kIOSurfaceWidth: *const c_void;
        static kIOSurfaceHeight: *const c_void;
        static kIOSurfaceBytesPerElement: *const c_void;
        static kIOSurfacePixelFormat: *const c_void;
        fn IOSurfaceCreate(properties: *const c_void) -> *mut c_void;
        fn IOSurfaceGetID(buffer: *mut c_void) -> u32;
        fn IOSurfaceIsInUse(buffer: *mut c_void) -> u8;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFNumberCreate(
            allocator: *const c_void,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    struct IosurfaceTarget {
        iosurface: *mut c_void,
        iosurface_id: u32,
        egl_surface: EGLSurface,
        src_fbo: c_uint,
        w: u32,
        h: u32,
    }

    pub struct AngleMetalBackend {
        dpy: EGLDisplay,
        config: EGLConfig,
        root_ctx: AtomicPtr<c_void>,
        present_ctx: AtomicPtr<c_void>,
        scanouts: Mutex<([Option<IosurfaceTarget>; 3], usize)>,
    }

    // SAFETY: `AngleMetalBackend` is only used on the dedicated `"amulator-virgl"` render thread.
    unsafe impl Send for AngleMetalBackend {}
    // SAFETY: `AngleMetalBackend` is only used on the dedicated `"amulator-virgl"` render thread.
    unsafe impl Sync for AngleMetalBackend {}

    impl AngleMetalBackend {
        pub fn new() -> Result<Self, super::Gpu3dError> {
            let dpy_attribs = [
                EGL_PLATFORM_ANGLE_TYPE_ANGLE as isize,
                EGL_PLATFORM_ANGLE_TYPE_METAL_ANGLE as isize,
                EGL_NONE as isize,
            ];
            // SAFETY: `dpy_attribs` is `EGL_NONE`-terminated.
            let dpy = unsafe {
                eglGetPlatformDisplay(
                    EGL_PLATFORM_ANGLE_ANGLE,
                    std::ptr::null_mut(),
                    dpy_attribs.as_ptr(),
                )
            };
            if dpy.is_null() {
                return Err(super::Gpu3dError::Init(-100));
            }
            let mut major = 0;
            let mut minor = 0;
            // SAFETY: `dpy` is valid; `major`/`minor` are stack out-pointers.
            if unsafe { eglInitialize(dpy, &raw mut major, &raw mut minor) } == 0 {
                return Err(super::Gpu3dError::Init(-101));
            }
            install_blob_cache(dpy);
            // SAFETY: `EGL_OPENGL_ES_API` is a standard EGL API enum.
            if unsafe { eglBindAPI(EGL_OPENGL_ES_API) } == 0 {
                unsafe { eglTerminate(dpy) };
                return Err(super::Gpu3dError::Init(-102));
            }
            let cfg_attribs = [
                EGL_SURFACE_TYPE,
                EGL_PBUFFER_BIT,
                EGL_RENDERABLE_TYPE,
                EGL_OPENGL_ES3_BIT,
                EGL_BIND_TO_TEXTURE_RGBA,
                EGL_TRUE,
                EGL_RED_SIZE,
                8,
                EGL_GREEN_SIZE,
                8,
                EGL_BLUE_SIZE,
                8,
                EGL_ALPHA_SIZE,
                8,
                EGL_NONE,
            ];
            let mut config: EGLConfig = std::ptr::null_mut();
            let mut num_cfg = 0;
            // SAFETY: `cfg_attribs` is `EGL_NONE`-terminated.
            let ok = unsafe {
                eglChooseConfig(
                    dpy,
                    cfg_attribs.as_ptr(),
                    &raw mut config,
                    1,
                    &raw mut num_cfg,
                )
            };
            if ok == 0 || num_cfg == 0 || config.is_null() {
                unsafe { eglTerminate(dpy) };
                return Err(super::Gpu3dError::Init(-103));
            }
            Ok(Self {
                dpy,
                config,
                root_ctx: AtomicPtr::new(std::ptr::null_mut()),
                present_ctx: AtomicPtr::new(std::ptr::null_mut()),
                scanouts: Mutex::new(([None, None, None], 0)),
            })
        }

        fn ensure_present_ctx(&self, root: EGLContext) -> EGLContext {
            let cur = self.present_ctx.load(Ordering::Acquire);
            if !cur.is_null() {
                return cur;
            }
            let attribs = [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE];
            // SAFETY: `self.dpy`, `self.config`, and `root` are valid; `attribs` is `EGL_NONE`-terminated.
            let ctx = unsafe { eglCreateContext(self.dpy, self.config, root, attribs.as_ptr()) };
            if !ctx.is_null() {
                self.present_ctx.store(ctx, Ordering::Release);
            }
            ctx
        }
    }

    impl Drop for AngleMetalBackend {
        fn drop(&mut self) {
            // SAFETY: `self.dpy` was initialized in `AngleMetalBackend::new`.
            unsafe {
                if let Ok(mut guard) = self.scanouts.lock() {
                    for slot in &mut guard.0 {
                        if let Some(t) = slot.take() {
                            if t.src_fbo != 0 {
                                glDeleteFramebuffers(1, &t.src_fbo);
                            }
                            eglDestroySurface(self.dpy, t.egl_surface);
                            CFRelease(t.iosurface);
                        }
                    }
                }
                let pctx = self
                    .present_ctx
                    .swap(std::ptr::null_mut(), Ordering::AcqRel);
                if !pctx.is_null() {
                    eglDestroyContext(self.dpy, pctx);
                }
                eglMakeCurrent(
                    self.dpy,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                eglTerminate(self.dpy);
            }
        }
    }

    impl super::GlContextBackend for AngleMetalBackend {
        fn virgl_flags(&self) -> c_int {
            VIRGL_RENDERER_USE_GLES
        }

        unsafe fn create_context(&self, param: *mut c_void) -> *mut c_void {
            let shared = if param.is_null() {
                false
            } else {
                // SAFETY: `param` points to `VirglGlCtxParam` from virglrenderer.
                unsafe { (*(param as *const super::VirglGlCtxParam)).shared }
            };
            let share = if shared {
                self.root_ctx.load(Ordering::Acquire)
            } else {
                std::ptr::null_mut()
            };
            let ctx_attribs = [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE];
            // SAFETY: `self.dpy` and `self.config` are valid; `ctx_attribs` is `EGL_NONE`-terminated.
            let ctx =
                unsafe { eglCreateContext(self.dpy, self.config, share, ctx_attribs.as_ptr()) };
            if ctx.is_null() {
                return std::ptr::null_mut();
            }
            if !shared {
                let _ = self.root_ctx.compare_exchange(
                    std::ptr::null_mut(),
                    ctx,
                    Ordering::Release,
                    Ordering::Relaxed,
                );
            }
            ctx
        }

        unsafe fn destroy_context(&self, ctx: *mut c_void) {
            if !ctx.is_null() {
                let _ = self.root_ctx.compare_exchange(
                    ctx,
                    std::ptr::null_mut(),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
                // SAFETY: `ctx` was created by `eglCreateContext` on `self.dpy`.
                unsafe { eglDestroyContext(self.dpy, ctx) };
            }
        }

        unsafe fn make_current(&self, ctx: *mut c_void) -> c_int {
            // SAFETY: ANGLE Metal supports `EGL_KHR_surfaceless_context` (`EGL_NO_SURFACE`).
            if unsafe { eglMakeCurrent(self.dpy, std::ptr::null_mut(), std::ptr::null_mut(), ctx) }
                != 0
            {
                0
            } else {
                -1
            }
        }

        fn present_iosurface(&self, tex_id: u32, w: u32, h: u32) -> Result<u32, super::Gpu3dError> {
            const EGL_DRAW: c_int = 0x3059;
            const EGL_READ: c_int = 0x305a;
            const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8cd5;
            let root = self.root_ctx.load(Ordering::Acquire);
            if root.is_null() || tex_id == 0 || w == 0 || h == 0 {
                return Err(super::Gpu3dError::Virgl(-1));
            }
            let present_ctx = self.ensure_present_ctx(root);
            if present_ctx.is_null() {
                return Err(super::Gpu3dError::Virgl(-1));
            }
            let mut guard = self.scanouts.lock().unwrap();
            let start = guard.1;
            let mut idx = start;
            for step in 0..3 {
                let cand = (start + step) % 3;
                let in_use = guard.0[cand]
                    .as_ref()
                    // SAFETY: `t.iosurface` is a retained `IOSurfaceRef`.
                    .is_some_and(|t| unsafe { IOSurfaceIsInUse(t.iosurface) != 0 });
                if !in_use {
                    idx = cand;
                    break;
                }
            }
            guard.1 = (idx + 1) % 3;
            let slot = &mut guard.0[idx];
            let need_new = slot.as_ref().is_none_or(|t| t.w != w || t.h != h);
            if need_new {
                if let Some(old) = slot.take() {
                    // SAFETY: `old` is owned by `self.scanouts` and replaced on resize.
                    unsafe {
                        if old.src_fbo != 0 {
                            glDeleteFramebuffers(1, &old.src_fbo);
                        }
                        eglDestroySurface(self.dpy, old.egl_surface);
                        CFRelease(old.iosurface);
                    }
                }
                let wi = w as i32;
                let hi = h as i32;
                let bpe: i32 = 4;
                let fmt: i32 = 0x4247_5241; // 'BGRA'
                const KCF_NUMBER_SINT32: isize = 3;
                // SAFETY: CoreFoundation dictionary keys/values are valid until `CFRelease`.
                let iosurface = unsafe {
                    let nw =
                        CFNumberCreate(std::ptr::null(), KCF_NUMBER_SINT32, (&raw const wi).cast());
                    let nh =
                        CFNumberCreate(std::ptr::null(), KCF_NUMBER_SINT32, (&raw const hi).cast());
                    let nb = CFNumberCreate(
                        std::ptr::null(),
                        KCF_NUMBER_SINT32,
                        (&raw const bpe).cast(),
                    );
                    let nf = CFNumberCreate(
                        std::ptr::null(),
                        KCF_NUMBER_SINT32,
                        (&raw const fmt).cast(),
                    );
                    let keys = [
                        kIOSurfaceWidth,
                        kIOSurfaceHeight,
                        kIOSurfaceBytesPerElement,
                        kIOSurfacePixelFormat,
                    ];
                    let vals = [nw, nh, nb, nf];
                    let dict = CFDictionaryCreate(
                        std::ptr::null(),
                        keys.as_ptr(),
                        vals.as_ptr(),
                        4,
                        &raw const kCFTypeDictionaryKeyCallBacks,
                        &raw const kCFTypeDictionaryValueCallBacks,
                    );
                    let surf = IOSurfaceCreate(dict);
                    CFRelease(dict);
                    CFRelease(nw);
                    CFRelease(nh);
                    CFRelease(nb);
                    CFRelease(nf);
                    surf
                };
                if iosurface.is_null() {
                    return Err(super::Gpu3dError::Virgl(-2));
                }
                // SAFETY: `iosurface` is valid and `EGL_NONE`-terminated attribs match ANGLE spec.
                let egl_surface = unsafe {
                    let attribs = [
                        EGL_WIDTH,
                        wi,
                        EGL_HEIGHT,
                        hi,
                        EGL_IOSURFACE_PLANE_ANGLE,
                        0,
                        EGL_TEXTURE_TARGET,
                        EGL_TEXTURE_2D,
                        EGL_TEXTURE_INTERNAL_FORMAT_ANGLE,
                        GL_BGRA_EXT,
                        EGL_TEXTURE_FORMAT,
                        EGL_TEXTURE_RGBA,
                        EGL_TEXTURE_TYPE_ANGLE,
                        GL_UNSIGNED_BYTE,
                        EGL_NONE,
                    ];
                    eglCreatePbufferFromClientBuffer(
                        self.dpy,
                        EGL_IOSURFACE_ANGLE,
                        iosurface,
                        self.config,
                        attribs.as_ptr(),
                    )
                };
                if egl_surface.is_null() {
                    // SAFETY: `iosurface` was created above and pbuffer creation failed.
                    unsafe { CFRelease(iosurface) };
                    return Err(super::Gpu3dError::Virgl(-3));
                }
                // SAFETY: `iosurface` is valid.
                let iosurface_id = unsafe { IOSurfaceGetID(iosurface) };
                *slot = Some(IosurfaceTarget {
                    iosurface,
                    iosurface_id,
                    egl_surface,
                    src_fbo: 0,
                    w,
                    h,
                });
            }

            let target = slot.as_mut().unwrap();
            // SAFETY: running on the render thread with valid `dpy`, `egl_surface`, `present_ctx`, and `tex_id`.
            unsafe {
                let prev_ctx = eglGetCurrentContext();
                let prev_draw = eglGetCurrentSurface(EGL_DRAW);
                let prev_read = eglGetCurrentSurface(EGL_READ);
                if !prev_ctx.is_null() {
                    glFlush();
                }
                if eglMakeCurrent(
                    self.dpy,
                    target.egl_surface,
                    target.egl_surface,
                    present_ctx,
                ) == 0
                {
                    return Err(super::Gpu3dError::Virgl(-4));
                }
                if target.src_fbo == 0 {
                    glGenFramebuffers(1, &raw mut target.src_fbo);
                    glBindFramebuffer(GL_DRAW_FRAMEBUFFER, 0);
                    glClearColor(0.0, 0.0, 0.0, 1.0);
                    glClear(GL_COLOR_BUFFER_BIT);
                }
                glBindFramebuffer(GL_READ_FRAMEBUFFER, target.src_fbo);
                glFramebufferTexture2D(
                    GL_READ_FRAMEBUFFER,
                    GL_COLOR_ATTACHMENT0,
                    GL_TEXTURE_2D,
                    tex_id,
                    0,
                );
                let fb_ok =
                    glCheckFramebufferStatus(GL_READ_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
                if fb_ok {
                    glBindFramebuffer(GL_DRAW_FRAMEBUFFER, 0);
                    glBlitFramebuffer(
                        0,
                        0,
                        w as c_int,
                        h as c_int,
                        0,
                        0,
                        w as c_int,
                        h as c_int,
                        GL_COLOR_BUFFER_BIT,
                        GL_NEAREST,
                    );
                }
                glBindFramebuffer(GL_READ_FRAMEBUFFER, 0);
                glFinish();
                let restore_draw = if prev_ctx.is_null() {
                    std::ptr::null_mut()
                } else {
                    prev_draw
                };
                let restore_read = if prev_ctx.is_null() {
                    std::ptr::null_mut()
                } else {
                    prev_read
                };
                eglMakeCurrent(self.dpy, restore_draw, restore_read, prev_ctx);
                if !fb_ok {
                    return Err(super::Gpu3dError::Virgl(-5));
                }
            }
            Ok(target.iosurface_id)
        }
    }
}

#[cfg(target_os = "macos")]
mod cgl {
    use std::ffi::{c_int, c_void};
    use std::sync::atomic::{AtomicPtr, Ordering};

    pub type CGLPixelFormatObj = *mut c_void;
    pub type CGLContextObj = *mut c_void;

    const KCGLPFA_OPENGL_PROFILE: u32 = 99;
    const KCGLOGLP_VERSION_3_2_CORE: u32 = 0x3200;
    const KCGLOGLP_VERSION_4_1_CORE: u32 = 0x4100;
    const KCGLPFA_ACCELERATED: u32 = 73;

    #[link(name = "OpenGL", kind = "framework")]
    extern "C" {
        fn CGLChoosePixelFormat(
            attribs: *const u32,
            pix: *mut CGLPixelFormatObj,
            npix: *mut c_int,
        ) -> c_int;
        fn CGLDestroyPixelFormat(pix: CGLPixelFormatObj) -> c_int;
        fn CGLCreateContext(
            pix: CGLPixelFormatObj,
            share: CGLContextObj,
            ctx: *mut CGLContextObj,
        ) -> c_int;
        fn CGLDestroyContext(ctx: CGLContextObj) -> c_int;
        fn CGLSetCurrentContext(ctx: CGLContextObj) -> c_int;
    }

    pub struct CglBackend {
        root_gl_ctx: AtomicPtr<c_void>,
    }

    impl CglBackend {
        pub fn new() -> Self {
            Self {
                root_gl_ctx: AtomicPtr::new(std::ptr::null_mut()),
            }
        }
    }

    // SAFETY: `CglBackend` is only used on the dedicated `"amulator-virgl"` render thread.
    unsafe impl Send for CglBackend {}
    // SAFETY: `CglBackend` is only used on the dedicated `"amulator-virgl"` render thread.
    unsafe impl Sync for CglBackend {}

    impl super::GlContextBackend for CglBackend {
        fn virgl_flags(&self) -> c_int {
            0
        }

        unsafe fn create_context(&self, param: *mut c_void) -> *mut c_void {
            // SAFETY: `param` is either null or points to a valid `VirglGlCtxParam` from virglrenderer.
            let (shared, major_ver) = if param.is_null() {
                (false, 3)
            } else {
                let p = unsafe { &*(param as *const super::VirglGlCtxParam) };
                (p.shared, p.major_ver)
            };
            let profile = if major_ver >= 4 {
                KCGLOGLP_VERSION_4_1_CORE
            } else {
                KCGLOGLP_VERSION_3_2_CORE
            };
            let attribs = [KCGLPFA_OPENGL_PROFILE, profile, KCGLPFA_ACCELERATED, 0];
            let mut pix: CGLPixelFormatObj = std::ptr::null_mut();
            let mut npix: c_int = 0;
            // SAFETY: `attribs` is 0-terminated and `pix`/`npix` point to stack storage.
            let rc = unsafe { CGLChoosePixelFormat(attribs.as_ptr(), &raw mut pix, &raw mut npix) };
            if rc != 0 || pix.is_null() {
                return std::ptr::null_mut();
            }
            let share = if shared {
                self.root_gl_ctx.load(Ordering::Acquire)
            } else {
                std::ptr::null_mut()
            };
            let mut ctx: CGLContextObj = std::ptr::null_mut();
            // SAFETY: `pix` is a valid pixel format object; `share` is null or the root CGL context.
            let rc = unsafe { CGLCreateContext(pix, share, &raw mut ctx) };
            // SAFETY: `pix` is owned locally and no longer needed.
            unsafe { CGLDestroyPixelFormat(pix) };
            if rc != 0 {
                return std::ptr::null_mut();
            }
            if !shared {
                let _ = self.root_gl_ctx.compare_exchange(
                    std::ptr::null_mut(),
                    ctx,
                    Ordering::Release,
                    Ordering::Relaxed,
                );
            }
            ctx
        }

        unsafe fn destroy_context(&self, ctx: *mut c_void) {
            if !ctx.is_null() {
                let _ = self.root_gl_ctx.compare_exchange(
                    ctx,
                    std::ptr::null_mut(),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
                // SAFETY: `ctx` was created by `CGLCreateContext`.
                unsafe { CGLDestroyContext(ctx) };
            }
        }

        unsafe fn make_current(&self, ctx: *mut c_void) -> c_int {
            // SAFETY: `ctx` is either null (unbind) or a valid `CGLContextObj`.
            if unsafe { CGLSetCurrentContext(ctx) } == 0 {
                0
            } else {
                -1
            }
        }
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn backend_create_gl_context(
    cookie: *mut c_void,
    _scanout_idx: c_int,
    param: *mut c_void,
) -> *mut c_void {
    if cookie.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `cookie` is a `Box<CookieState>` alive for the `VirglRenderer` lifetime.
    let state = unsafe { &*(cookie as *const CookieState) };
    // SAFETY: called on the dedicated render thread.
    unsafe { state.backend.create_context(param) }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn backend_destroy_gl_context(cookie: *mut c_void, ctx: *mut c_void) {
    if cookie.is_null() {
        return;
    }
    // SAFETY: `cookie` is a `Box<CookieState>` alive for the `VirglRenderer` lifetime.
    let state = unsafe { &*(cookie as *const CookieState) };
    // SAFETY: called on the dedicated render thread.
    unsafe { state.backend.destroy_context(ctx) };
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn backend_make_current(
    cookie: *mut c_void,
    _scanout_idx: c_int,
    ctx: *mut c_void,
) -> c_int {
    if cookie.is_null() {
        return -1;
    }
    // SAFETY: `cookie` is a `Box<CookieState>` alive for the `VirglRenderer` lifetime.
    let state = unsafe { &*(cookie as *const CookieState) };
    // SAFETY: called on the dedicated render thread.
    unsafe { state.backend.make_current(ctx) }
}

struct CookieState {
    fence_cb: Arc<dyn Fn(u32) + Send + Sync>,
    last_created_fence: std::sync::atomic::AtomicU32,
    last_signaled_fence: std::sync::atomic::AtomicU32,
    #[cfg(target_os = "macos")]
    backend: Box<dyn GlContextBackend>,
}

unsafe extern "C" fn write_fence(cookie: *mut c_void, fence: u32) {
    if cookie.is_null() {
        return;
    }
    // SAFETY: `cookie` is a `Box<CookieState>` owned by `VirglRenderer` until `cleanup`.
    let state = unsafe { &*(cookie as *const CookieState) };
    state
        .last_signaled_fence
        .store(fence, std::sync::atomic::Ordering::Release);
    (state.fence_cb)(fence);
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Gpu3dError {
    #[error("virgl_renderer_init failed with code {0}")]
    Init(i32),
    #[error("virglrenderer call failed with code {0}")]
    Virgl(i32),
    #[error("invalid context id {0}")]
    InvalidContext(u32),
    #[error("invalid resource id {0}")]
    InvalidResource(u32),
    #[error("resource limit exceeded")]
    ResourceLimit,
    #[error("invalid command buffer")]
    InvalidCommandBuffer,
    #[error("render thread disconnected")]
    Disconnected,
}

/// Capabilities reported by `virglrenderer` for a capset ID (`1` = VIRGL, `2` = VIRGL2).
#[derive(Debug, Clone)]
pub struct VirglCaps {
    pub capset_id: u32,
    pub max_ver: u32,
    pub max_size: u32,
    pub raw: Vec<u8>,
}

pub type VirglLogCallback = Arc<dyn Fn(i32, &str) + Send + Sync>;

unsafe extern "C" fn virgl_log_trampoline(
    log_level: c_int,
    message: *const c_char,
    user_data: *mut c_void,
) {
    if user_data.is_null() || message.is_null() {
        return;
    }
    // SAFETY: `user_data` is a `Box<VirglLogCallback>` freed by `free_log_trampoline`.
    let cb = unsafe { &*(user_data as *const VirglLogCallback) };
    // SAFETY: `message` is a valid NUL-terminated C string from virglrenderer.
    let msg = unsafe { std::ffi::CStr::from_ptr(message) }.to_string_lossy();
    cb(log_level, msg.trim_end());
}

unsafe extern "C" fn free_log_trampoline(user_data: *mut c_void) {
    if !user_data.is_null() {
        // SAFETY: `user_data` was allocated with `Box::into_raw` in `VirglRenderer`.
        unsafe { drop(Box::from_raw(user_data as *mut VirglLogCallback)) };
    }
}

/// Safe RAII handle to `virglrenderer` (must be used only on the thread that created it).
pub struct VirglRenderer {
    cookie: *mut CookieState,
    callbacks: *mut VirglRendererCallbacks,
}

impl VirglRenderer {
    pub fn init_with_fence(fence_cb: Arc<dyn Fn(u32) + Send + Sync>) -> Result<Self, Gpu3dError> {
        Self::init_with_callbacks(fence_cb, None, VirglBackendKind::default())
    }

    pub fn init_with_callbacks(
        fence_cb: Arc<dyn Fn(u32) + Send + Sync>,
        log_cb: Option<VirglLogCallback>,
        backend_kind: VirglBackendKind,
    ) -> Result<Self, Gpu3dError> {
        if let Some(cb) = log_cb {
            let raw = Box::into_raw(Box::new(cb));
            // SAFETY: `raw` is freed via `free_log_trampoline` when replaced or at process exit.
            unsafe {
                virgl_set_log_callback(
                    Some(virgl_log_trampoline),
                    raw.cast(),
                    Some(free_log_trampoline),
                );
            }
        }
        #[cfg(target_os = "macos")]
        let backend: Box<dyn GlContextBackend> = match backend_kind {
            VirglBackendKind::AngleMetal => Box::new(angle_egl::AngleMetalBackend::new()?),
            VirglBackendKind::Cgl => Box::new(cgl::CglBackend::new()),
        };
        #[cfg(target_os = "macos")]
        let virgl_flags = backend.virgl_flags();
        #[cfg(not(target_os = "macos"))]
        let virgl_flags = {
            let _ = backend_kind;
            0
        };
        #[cfg(target_os = "macos")]
        let cb = VirglRendererCallbacks {
            version: 1,
            write_fence: Some(write_fence),
            create_gl_context: Some(backend_create_gl_context),
            destroy_gl_context: Some(backend_destroy_gl_context),
            make_current: Some(backend_make_current),
        };
        #[cfg(not(target_os = "macos"))]
        let cb = VirglRendererCallbacks {
            version: 1,
            write_fence: Some(write_fence),
            create_gl_context: None,
            destroy_gl_context: None,
            make_current: None,
        };

        let cookie = Box::into_raw(Box::new(CookieState {
            fence_cb,
            last_created_fence: std::sync::atomic::AtomicU32::new(0),
            last_signaled_fence: std::sync::atomic::AtomicU32::new(0),
            #[cfg(target_os = "macos")]
            backend,
        }));
        let callbacks = Box::into_raw(Box::new(cb));
        // SAFETY: `cookie` and `callbacks` remain valid on the heap until `Drop` after `cleanup`.
        let rc = unsafe { virgl_renderer_init(cookie.cast(), virgl_flags, callbacks) };
        if rc != 0 {
            // SAFETY: `cookie` and `callbacks` were allocated above and `init` failed.
            unsafe {
                drop(Box::from_raw(cookie));
                drop(Box::from_raw(callbacks));
            }
            return Err(Gpu3dError::Init(rc));
        }
        Ok(Self { cookie, callbacks })
    }

    pub fn init() -> Result<Self, Gpu3dError> {
        Self::init_with_fence(Arc::new(|_| {}))
    }

    pub fn caps(&self, capset_id: u32) -> VirglCaps {
        let mut max_ver = 0u32;
        let mut max_size = 0u32;
        // SAFETY: `max_ver` and `max_size` are valid stack out-pointers.
        unsafe { virgl_renderer_get_cap_set(capset_id, &raw mut max_ver, &raw mut max_size) };
        let mut raw = vec![0u8; max_size as usize];
        if max_size > 0 {
            // SAFETY: `raw` has `max_size` bytes allocated.
            unsafe { virgl_renderer_fill_caps(capset_id, max_ver, raw.as_mut_ptr().cast()) };
        }
        #[cfg(target_os = "macos")]
        if (capset_id == 1 || capset_id == 2) && raw.len() >= 288 {
            // ANGLE Metal rejects virgl dual-source blend shaders (index 1 missing) and MSAA stipples AA.
            let mut bset = u32::from_le_bytes(raw[260..264].try_into().unwrap());
            bset &= !(1 << 14); // texture_multisample = 0
            raw[260..264].copy_from_slice(&bset.to_le_bytes());
            raw[276..280].copy_from_slice(&0u32.to_le_bytes()); // max_dual_source_render_targets = 0
            raw[284..288].copy_from_slice(&0u32.to_le_bytes()); // max_samples = 0
        }
        VirglCaps {
            capset_id,
            max_ver,
            max_size,
            raw,
        }
    }

    fn has_pending_fences(&self) -> bool {
        // SAFETY: `self.cookie` is valid until `Drop`.
        unsafe {
            let s = &*self.cookie;
            let created = s
                .last_created_fence
                .load(std::sync::atomic::Ordering::Acquire);
            let signaled = s
                .last_signaled_fence
                .load(std::sync::atomic::Ordering::Acquire);
            created != signaled
        }
    }
}

impl Drop for VirglRenderer {
    fn drop(&mut self) {
        // SAFETY: `virgl_renderer_init` succeeded; `callbacks` and `cookie` are freed after `cleanup`.
        unsafe {
            virgl_renderer_cleanup(self.cookie.cast());
            drop(Box::from_raw(self.cookie));
            drop(Box::from_raw(self.callbacks));
        }
    }
}

struct ResourceState {
    bytes: u64,
    format: u32,
    width: u32,
    height: u32,
    iovecs: Option<Box<[IoVec]>>,
}

struct RenderState {
    renderer: VirglRenderer,
    contexts: HashSet<u32>,
    resources: HashMap<u32, ResourceState>,
    total_resource_bytes: u64,
}

impl RenderState {
    fn new(renderer: VirglRenderer) -> Self {
        Self {
            renderer,
            contexts: HashSet::new(),
            resources: HashMap::new(),
            total_resource_bytes: 0,
        }
    }

    fn reset(&mut self) {
        self.contexts.clear();
        self.resources.clear();
        self.total_resource_bytes = 0;
        // SAFETY: called on the dedicated render thread with initialized virglrenderer.
        unsafe { virgl_renderer_reset() };
    }

    fn ctx_create(&mut self, ctx_id: u32, name: &[u8]) -> Result<(), Gpu3dError> {
        if ctx_id == 0 || self.contexts.contains(&ctx_id) || self.contexts.len() >= MAX_CONTEXTS {
            return Err(Gpu3dError::InvalidContext(ctx_id));
        }
        let nlen = name.len().min(64) as u32;
        let ptr = if nlen == 0 {
            c"amulator".as_ptr()
        } else {
            name.as_ptr().cast()
        };
        // SAFETY: `ptr` points to valid bytes of at least `nlen` length.
        let rc = unsafe { virgl_renderer_context_create(ctx_id, nlen, ptr) };
        if rc != 0 {
            return Err(Gpu3dError::Virgl(rc));
        }
        self.contexts.insert(ctx_id);
        Ok(())
    }

    fn ctx_destroy(&mut self, ctx_id: u32) -> Result<(), Gpu3dError> {
        if !self.contexts.remove(&ctx_id) {
            return Err(Gpu3dError::InvalidContext(ctx_id));
        }
        // SAFETY: `ctx_id` was validated in `self.contexts`.
        unsafe { virgl_renderer_context_destroy(ctx_id) };
        Ok(())
    }

    fn ctx_attach(&self, ctx_id: u32, res_id: u32) -> Result<(), Gpu3dError> {
        if !self.contexts.contains(&ctx_id) {
            return Err(Gpu3dError::InvalidContext(ctx_id));
        }
        if !self.resources.contains_key(&res_id) {
            return Err(Gpu3dError::InvalidResource(res_id));
        }
        // SAFETY: both `ctx_id` and `res_id` exist in `RenderState`.
        unsafe { virgl_renderer_ctx_attach_resource(ctx_id as c_int, res_id as c_int) };
        Ok(())
    }

    fn ctx_detach(&self, ctx_id: u32, res_id: u32) -> Result<(), Gpu3dError> {
        if !self.contexts.contains(&ctx_id) {
            return Err(Gpu3dError::InvalidContext(ctx_id));
        }
        if !self.resources.contains_key(&res_id) {
            return Err(Gpu3dError::InvalidResource(res_id));
        }
        // SAFETY: both `ctx_id` and `res_id` exist in `RenderState`.
        unsafe { virgl_renderer_ctx_detach_resource(ctx_id as c_int, res_id as c_int) };
        Ok(())
    }

    fn resource_create(&mut self, mut args: ResourceCreateArgs) -> Result<(), Gpu3dError> {
        if args.handle == 0 || self.resources.contains_key(&args.handle) {
            return Err(Gpu3dError::InvalidResource(args.handle));
        }
        let is_buffer = args.target == 0;
        if self.resources.len() >= MAX_RESOURCES
            || args.width == 0
            || args.height == 0
            || (!is_buffer && (args.width > MAX_DIM || args.height > MAX_DIM))
            || args.depth > 2048
            || args.array_size > 2048
        {
            return Err(Gpu3dError::ResourceLimit);
        }
        let est_bytes = if is_buffer {
            u64::from(args.width)
        } else {
            u64::from(args.width)
                .saturating_mul(u64::from(args.height))
                .saturating_mul(u64::from(args.depth.max(1)))
                .saturating_mul(u64::from(args.array_size.max(1)))
                .saturating_mul(4)
        };
        if self.total_resource_bytes.saturating_add(est_bytes) > MAX_RESOURCE_BYTES {
            return Err(Gpu3dError::ResourceLimit);
        }
        // SAFETY: `args` is a valid stack `ResourceCreateArgs`.
        let rc = unsafe { virgl_renderer_resource_create(&raw mut args, std::ptr::null_mut(), 0) };
        if rc != 0 {
            return Err(Gpu3dError::Virgl(rc));
        }
        self.total_resource_bytes += est_bytes;
        self.resources.insert(
            args.handle,
            ResourceState {
                bytes: est_bytes,
                format: args.format,
                width: args.width,
                height: args.height,
                iovecs: None,
            },
        );
        Ok(())
    }

    fn resource_unref(&mut self, res_id: u32) -> Result<(), Gpu3dError> {
        let Some(res) = self.resources.remove(&res_id) else {
            return Err(Gpu3dError::InvalidResource(res_id));
        };
        self.total_resource_bytes = self.total_resource_bytes.saturating_sub(res.bytes);
        // SAFETY: `res_id` existed in `self.resources`; `res.iovecs` stays alive until after unref.
        unsafe { virgl_renderer_resource_unref(res_id) };
        Ok(())
    }

    fn attach_iov(&mut self, res_id: u32, iovs: Vec<IoVec>) -> Result<(), Gpu3dError> {
        let Some(res) = self.resources.get_mut(&res_id) else {
            return Err(Gpu3dError::InvalidResource(res_id));
        };
        let mut boxed = iovs.into_boxed_slice();
        // SAFETY: `boxed` stays pinned inside `res.iovecs` until detach/unref.
        let rc = unsafe {
            virgl_renderer_resource_attach_iov(
                res_id as c_int,
                boxed.as_mut_ptr(),
                boxed.len() as c_int,
            )
        };
        if rc != 0 {
            return Err(Gpu3dError::Virgl(rc));
        }
        res.iovecs = Some(boxed);
        Ok(())
    }

    fn detach_iov(&mut self, res_id: u32) -> Result<(), Gpu3dError> {
        let Some(res) = self.resources.get_mut(&res_id) else {
            return Err(Gpu3dError::InvalidResource(res_id));
        };
        let mut ptr = std::ptr::null_mut();
        let mut count = 0;
        // SAFETY: `res_id` is valid; detaches any previously attached iovecs.
        unsafe {
            virgl_renderer_resource_detach_iov(res_id as c_int, &raw mut ptr, &raw mut count);
        }
        res.iovecs = None;
        Ok(())
    }

    fn transfer_write(&self, mut args: Transfer3dArgs) -> Result<(), Gpu3dError> {
        if !self.resources.contains_key(&args.res_id) {
            return Err(Gpu3dError::InvalidResource(args.res_id));
        }
        // SAFETY: `res_id` is valid and `args.box_` is a stack struct.
        let rc = unsafe {
            virgl_renderer_transfer_write_iov(
                args.res_id,
                args.ctx_id,
                args.level as c_int,
                args.stride,
                args.layer_stride,
                &raw mut args.box_,
                args.offset,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(Gpu3dError::Virgl(rc));
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: if a virgl context is current on the render thread, flush its command buffer
            // so cross-context IOSurface blits see completed draws on ANGLE Metal.
            unsafe {
                if !angle_egl::eglGetCurrentContext().is_null() {
                    angle_egl::glFlush();
                }
            }
        }
        Ok(())
    }

    fn transfer_read(&self, mut args: Transfer3dArgs) -> Result<(), Gpu3dError> {
        if !self.resources.contains_key(&args.res_id) {
            return Err(Gpu3dError::InvalidResource(args.res_id));
        }
        // SAFETY: `res_id` is valid and `args.box_` is a stack struct.
        let rc = unsafe {
            virgl_renderer_transfer_read_iov(
                args.res_id,
                args.ctx_id,
                args.level,
                args.stride,
                args.layer_stride,
                &raw mut args.box_,
                args.offset,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(Gpu3dError::Virgl(rc));
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: if a virgl context is current on the render thread, flush its command buffer
            // so cross-context IOSurface blits see completed draws on ANGLE Metal.
            unsafe {
                if !angle_egl::eglGetCurrentContext().is_null() {
                    angle_egl::glFlush();
                }
            }
        }
        Ok(())
    }

    fn submit_3d(&self, ctx_id: u32, bytes: &[u8]) -> Result<(), Gpu3dError> {
        if !self.contexts.contains(&ctx_id) {
            return Err(Gpu3dError::InvalidContext(ctx_id));
        }
        if bytes.is_empty() || bytes.len() > MAX_SUBMIT_BYTES || !bytes.len().is_multiple_of(4) {
            return Err(Gpu3dError::InvalidCommandBuffer);
        }
        // Copy into `Vec<u32>` so buffer is guaranteed 4-byte aligned.
        let mut dwords: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        // SAFETY: `dwords` is 4-byte aligned and `ctx_id` exists in `self.contexts`.
        let rc = unsafe {
            virgl_renderer_submit_cmd(
                dwords.as_mut_ptr().cast(),
                ctx_id as c_int,
                dwords.len() as c_int,
            )
        };
        if rc != 0 {
            return Err(Gpu3dError::Virgl(rc));
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: if a virgl context is current on the render thread, flush its command buffer
            // so cross-context IOSurface blits see completed draws on ANGLE Metal.
            unsafe {
                if !angle_egl::eglGetCurrentContext().is_null() {
                    angle_egl::glFlush();
                }
            }
        }
        Ok(())
    }

    fn create_fence(&self, fence_id: u32, ctx_id: u32) -> Result<(), Gpu3dError> {
        // SAFETY: `self.renderer.cookie` is valid on the render thread.
        unsafe {
            (*self.renderer.cookie)
                .last_created_fence
                .store(fence_id, std::sync::atomic::Ordering::Release);
        }
        // SAFETY: `virgl_renderer_init` succeeded; `fence_id` is passed as `client_fence_id`.
        let rc = unsafe { virgl_renderer_create_fence(fence_id as c_int, ctx_id) };
        if rc != 0 {
            return Err(Gpu3dError::Virgl(rc));
        }
        // SAFETY: poll immediately in case fence already completed synchronously.
        unsafe { virgl_renderer_poll() };
        Ok(())
    }

    /// Slow-path scanout readback to CPU `0x00RRGGBB` buffer for `softbuffer` display.
    fn readback_scanout_xrgb(
        &self,
        res_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(u32, u32, Vec<u32>), Gpu3dError> {
        let Some(res) = self.resources.get(&res_id) else {
            return Err(Gpu3dError::InvalidResource(res_id));
        };
        let w = width.min(res.width).max(1);
        let h = height.min(res.height).max(1);
        let byte_len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(Gpu3dError::ResourceLimit)?;
        let mut buf = vec![0u8; byte_len];
        let mut iov = IoVec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: byte_len,
        };
        let mut bx = VirglBox {
            x: 0,
            y: 0,
            z: 0,
            w,
            h,
            d: 1,
        };
        // SAFETY: `iov` points to `buf` of `byte_len` bytes and `res_id` exists.
        let rc = unsafe {
            virgl_renderer_transfer_read_iov(
                res_id,
                0,
                0,
                w * 4,
                0,
                &raw mut bx,
                0,
                &raw mut iov,
                1,
            )
        };
        if rc != 0 {
            return Err(Gpu3dError::Virgl(rc));
        }
        let is_bgra = res.format <= 4;
        let pixels = buf
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| {
                if is_bgra {
                    (u32::from(px[2]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[0])
                } else {
                    (u32::from(px[0]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[2])
                }
            })
            .collect();
        Ok((w, h, pixels))
    }

    fn render_scanout_iosurface(
        &self,
        res_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(u32, u32, u32), Gpu3dError> {
        let Some(res) = self.resources.get(&res_id) else {
            return Err(Gpu3dError::InvalidResource(res_id));
        };
        let mut info = VirglResourceInfo::default();
        // SAFETY: `res_id` is valid and `info` is a stack struct.
        let rc = unsafe { virgl_renderer_resource_get_info(res_id as c_int, &raw mut info) };
        if rc != 0 || info.tex_id == 0 {
            return Err(Gpu3dError::Virgl(rc));
        }
        let _w = width.min(res.width).max(1);
        let _h = height.min(res.height).max(1);
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `self.renderer.cookie` is valid on the render thread.
            let state = unsafe { &*(self.renderer.cookie as *const CookieState) };
            let id = state.backend.present_iosurface(info.tex_id, _w, _h)?;
            Ok((_w, _h, id))
        }
        #[cfg(not(target_os = "macos"))]
        Err(Gpu3dError::Virgl(-1))
    }
}

type ScanoutReply = mpsc::SyncSender<Result<(u32, u32, Vec<u32>), Gpu3dError>>;
type IosurfaceReply = mpsc::SyncSender<Result<(u32, u32, u32), Gpu3dError>>;

enum RenderMsg {
    Caps(u32, mpsc::SyncSender<VirglCaps>),
    CtxCreate(u32, Vec<u8>, mpsc::SyncSender<Result<(), Gpu3dError>>),
    CtxDestroy(u32, mpsc::SyncSender<Result<(), Gpu3dError>>),
    CtxAttach(u32, u32, mpsc::SyncSender<Result<(), Gpu3dError>>),
    CtxDetach(u32, u32, mpsc::SyncSender<Result<(), Gpu3dError>>),
    ResourceCreate(ResourceCreateArgs, mpsc::SyncSender<Result<(), Gpu3dError>>),
    ResourceUnref(u32, mpsc::SyncSender<Result<(), Gpu3dError>>),
    AttachIov(u32, SendIovecs, mpsc::SyncSender<Result<(), Gpu3dError>>),
    DetachIov(u32, mpsc::SyncSender<Result<(), Gpu3dError>>),
    TransferWrite(Transfer3dArgs, mpsc::SyncSender<Result<(), Gpu3dError>>),
    TransferRead(Transfer3dArgs, mpsc::SyncSender<Result<(), Gpu3dError>>),
    Submit3d(u32, Vec<u8>, mpsc::SyncSender<Result<(), Gpu3dError>>),
    CreateFence(u32, u32, mpsc::SyncSender<Result<(), Gpu3dError>>),
    ReadbackScanout(u32, u32, u32, ScanoutReply),
    PresentIosurface(u32, u32, u32, IosurfaceReply),
    Reset(mpsc::SyncSender<()>),
    Poll,
    Shutdown,
}

/// Owns the dedicated CGL/virglrenderer OS thread and forwards all 3D operations over a channel.
pub struct VirglService {
    tx: mpsc::Sender<RenderMsg>,
    thread: Option<thread::JoinHandle<()>>,
}

impl VirglService {
    pub fn start(fence_cb: Arc<dyn Fn(u32) + Send + Sync>) -> Result<Self, Gpu3dError> {
        Self::start_with_log(fence_cb, None)
    }

    pub fn start_with_log(
        fence_cb: Arc<dyn Fn(u32) + Send + Sync>,
        log_cb: Option<VirglLogCallback>,
    ) -> Result<Self, Gpu3dError> {
        Self::start_with_backend(fence_cb, log_cb, VirglBackendKind::default())
    }

    pub fn start_with_backend(
        fence_cb: Arc<dyn Fn(u32) + Send + Sync>,
        log_cb: Option<VirglLogCallback>,
        backend: VirglBackendKind,
    ) -> Result<Self, Gpu3dError> {
        let (tx, rx) = mpsc::channel::<RenderMsg>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), Gpu3dError>>(1);
        let thread = thread::Builder::new()
            .name("amulator-virgl".to_string())
            .spawn(move || {
                let renderer = match VirglRenderer::init_with_callbacks(fence_cb, log_cb, backend) {
                    Ok(r) => {
                        let _ = init_tx.send(Ok(()));
                        r
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                let mut state = RenderState::new(renderer);
                loop {
                    let msg = if state.renderer.has_pending_fences() {
                        match rx.recv_timeout(Duration::from_micros(500)) {
                            Ok(m) => m,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                // SAFETY: on dedicated render thread.
                                unsafe { virgl_renderer_poll() };
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match rx.recv() {
                            Ok(m) => m,
                            Err(_) => break,
                        }
                    };
                    match msg {
                        RenderMsg::Caps(set, reply) => {
                            let _ = reply.send(state.renderer.caps(set));
                        }
                        RenderMsg::CtxCreate(id, name, reply) => {
                            let _ = reply.send(state.ctx_create(id, &name));
                        }
                        RenderMsg::CtxDestroy(id, reply) => {
                            let _ = reply.send(state.ctx_destroy(id));
                        }
                        RenderMsg::CtxAttach(ctx, res, reply) => {
                            let _ = reply.send(state.ctx_attach(ctx, res));
                        }
                        RenderMsg::CtxDetach(ctx, res, reply) => {
                            let _ = reply.send(state.ctx_detach(ctx, res));
                        }
                        RenderMsg::ResourceCreate(args, reply) => {
                            let _ = reply.send(state.resource_create(args));
                        }
                        RenderMsg::ResourceUnref(id, reply) => {
                            let _ = reply.send(state.resource_unref(id));
                        }
                        RenderMsg::AttachIov(id, iovs, reply) => {
                            let _ = reply.send(state.attach_iov(id, iovs.0));
                        }
                        RenderMsg::DetachIov(id, reply) => {
                            let _ = reply.send(state.detach_iov(id));
                        }
                        RenderMsg::TransferWrite(args, reply) => {
                            let _ = reply.send(state.transfer_write(args));
                        }
                        RenderMsg::TransferRead(args, reply) => {
                            let _ = reply.send(state.transfer_read(args));
                        }
                        RenderMsg::Submit3d(ctx, bytes, reply) => {
                            let _ = reply.send(state.submit_3d(ctx, &bytes));
                        }
                        RenderMsg::CreateFence(fence_id, ctx_id, reply) => {
                            let _ = reply.send(state.create_fence(fence_id, ctx_id));
                        }
                        RenderMsg::ReadbackScanout(res_id, w, h, reply) => {
                            let _ = reply.send(state.readback_scanout_xrgb(res_id, w, h));
                        }
                        RenderMsg::PresentIosurface(res_id, w, h, reply) => {
                            let _ = reply.send(state.render_scanout_iosurface(res_id, w, h));
                        }
                        RenderMsg::Reset(reply) => {
                            state.reset();
                            let _ = reply.send(());
                        }
                        RenderMsg::Poll => {
                            // SAFETY: on dedicated render thread.
                            unsafe { virgl_renderer_poll() };
                        }
                        RenderMsg::Shutdown => break,
                    }
                }
            })
            .map_err(|_| Gpu3dError::Init(-1))?;

        init_rx.recv().map_err(|_| Gpu3dError::Disconnected)??;
        Ok(Self {
            tx,
            thread: Some(thread),
        })
    }

    fn call<T>(&self, f: impl FnOnce(mpsc::SyncSender<T>) -> RenderMsg) -> Result<T, Gpu3dError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(f(reply_tx))
            .map_err(|_| Gpu3dError::Disconnected)?;
        reply_rx.recv().map_err(|_| Gpu3dError::Disconnected)
    }

    pub fn caps(&self, capset_id: u32) -> Result<VirglCaps, Gpu3dError> {
        self.call(|r| RenderMsg::Caps(capset_id, r))
    }

    pub fn ctx_create(&self, ctx_id: u32, name: &[u8]) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::CtxCreate(ctx_id, name.to_vec(), r))?
    }

    pub fn ctx_destroy(&self, ctx_id: u32) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::CtxDestroy(ctx_id, r))?
    }

    pub fn ctx_attach_resource(&self, ctx_id: u32, res_id: u32) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::CtxAttach(ctx_id, res_id, r))?
    }

    pub fn ctx_detach_resource(&self, ctx_id: u32, res_id: u32) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::CtxDetach(ctx_id, res_id, r))?
    }

    pub fn resource_create(&self, args: ResourceCreateArgs) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::ResourceCreate(args, r))?
    }

    pub fn resource_unref(&self, res_id: u32) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::ResourceUnref(res_id, r))?
    }

    pub fn attach_iov(&self, res_id: u32, iovs: SendIovecs) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::AttachIov(res_id, iovs, r))?
    }

    pub fn detach_iov(&self, res_id: u32) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::DetachIov(res_id, r))?
    }

    pub fn transfer_to_host_3d(&self, args: Transfer3dArgs) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::TransferWrite(args, r))?
    }

    pub fn transfer_from_host_3d(&self, args: Transfer3dArgs) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::TransferRead(args, r))?
    }

    pub fn submit_3d(&self, ctx_id: u32, cmd_bytes: Vec<u8>) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::Submit3d(ctx_id, cmd_bytes, r))?
    }

    pub fn create_fence(&self, fence_id: u32, ctx_id: u32) -> Result<(), Gpu3dError> {
        self.call(|r| RenderMsg::CreateFence(fence_id, ctx_id, r))?
    }

    pub fn poll(&self) {
        let _ = self.tx.send(RenderMsg::Poll);
    }

    pub fn readback_scanout_xrgb(
        &self,
        res_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(u32, u32, Vec<u32>), Gpu3dError> {
        self.call(|r| RenderMsg::ReadbackScanout(res_id, width, height, r))?
    }

    pub fn render_scanout_iosurface(
        &self,
        res_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(u32, u32, u32), Gpu3dError> {
        self.call(|r| RenderMsg::PresentIosurface(res_id, width, height, r))?
    }

    /// Resets all VirGL contexts and resources so a restored VM starts with a clean 3D slate.
    pub fn reset(&self) -> Result<(), Gpu3dError> {
        self.call(RenderMsg::Reset)
    }
}

impl Drop for VirglService {
    fn drop(&mut self) {
        let _ = self.tx.send(RenderMsg::Shutdown);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static VIRGL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn virgl_renderer_initializes_and_reports_caps() {
        let _guard = VIRGL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let renderer = VirglRenderer::init().expect("virgl_renderer_init");
        let caps1 = renderer.caps(1);
        let caps2 = renderer.caps(2);
        assert!(caps1.max_size > 0);
        assert!(caps2.max_size > 0);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                u32::from_le_bytes(caps1.raw[276..280].try_into().unwrap()),
                0
            );
            assert_eq!(
                u32::from_le_bytes(caps1.raw[284..288].try_into().unwrap()),
                0
            );
        }
    }

    #[test]
    fn virgl_service_rejects_bad_guest_inputs_and_double_destroy() {
        let _guard = VIRGL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let svc = VirglService::start(Arc::new(|_| {})).expect("start VirglService");
        assert!(svc.caps(1).unwrap().max_size > 0);

        // Missing context
        assert_eq!(
            svc.submit_3d(99, vec![0; 16]),
            Err(Gpu3dError::InvalidContext(99))
        );
        assert_eq!(svc.ctx_destroy(99), Err(Gpu3dError::InvalidContext(99)));

        // Create context, then double-destroy
        svc.ctx_create(1, b"test-ctx").unwrap();
        assert_eq!(
            svc.ctx_create(1, b"dup"),
            Err(Gpu3dError::InvalidContext(1))
        );

        // Bad submit_3d sizes (empty, unaligned, oversized)
        assert_eq!(
            svc.submit_3d(1, vec![]),
            Err(Gpu3dError::InvalidCommandBuffer)
        );
        assert_eq!(
            svc.submit_3d(1, vec![0; 5]),
            Err(Gpu3dError::InvalidCommandBuffer)
        );
        assert_eq!(
            svc.submit_3d(1, vec![0; MAX_SUBMIT_BYTES + 4]),
            Err(Gpu3dError::InvalidCommandBuffer)
        );

        // Huge resource dimensions
        let huge = ResourceCreateArgs {
            handle: 1,
            target: 2, // PIPE_TEXTURE_2D
            format: 1,
            bind: 0x0a, // RENDER_TARGET | SAMPLER_VIEW
            width: MAX_DIM + 1,
            height: 64,
            depth: 1,
            array_size: 1,
            last_level: 0,
            nr_samples: 0,
            flags: 0,
        };
        assert_eq!(svc.resource_create(huge), Err(Gpu3dError::ResourceLimit));

        // Bad resource id & double destroy
        assert_eq!(svc.resource_unref(42), Err(Gpu3dError::InvalidResource(42)));
        let valid = ResourceCreateArgs { width: 64, ..huge };
        svc.resource_create(valid).unwrap();
        #[cfg(target_os = "macos")]
        {
            let (w, h, iosurface_id) = svc.render_scanout_iosurface(1, 64, 64).unwrap();
            assert_eq!((w, h), (64, 64));
            assert_ne!(iosurface_id, 0);
        }
        svc.resource_unref(1).unwrap();
        assert_eq!(svc.resource_unref(1), Err(Gpu3dError::InvalidResource(1)));

        svc.ctx_destroy(1).unwrap();
        assert_eq!(svc.ctx_destroy(1), Err(Gpu3dError::InvalidContext(1)));
    }
}
