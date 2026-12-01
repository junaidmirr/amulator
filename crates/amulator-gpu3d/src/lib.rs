//! Spike FFI wrapper for `virglrenderer` on macOS (CGL / ANGLE-ready callbacks).

use std::ffi::{c_int, c_void};

#[repr(C)]
struct VirglRendererCallbacks {
    version: c_int,
    write_fence: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    create_gl_context: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> *mut c_void>,
    destroy_gl_context: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    make_current: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> c_int>,
}

#[link(name = "virglrenderer")]
extern "C" {
    fn virgl_renderer_init(
        cookie: *mut c_void,
        flags: c_int,
        cb: *mut VirglRendererCallbacks,
    ) -> c_int;
    fn virgl_renderer_cleanup(cookie: *mut c_void);
    fn virgl_renderer_get_cap_set(set: u32, max_ver: *mut u32, max_size: *mut u32);
    fn virgl_renderer_fill_caps(set: u32, version: u32, caps: *mut c_void);
}

#[cfg(target_os = "macos")]
mod cgl {
    use std::ffi::{c_int, c_void};

    pub type CGLPixelFormatObj = *mut c_void;
    pub type CGLContextObj = *mut c_void;

    const KCGLPFA_OPENGL_PROFILE: u32 = 99;
    const KCGLOGLP_VERSION_3_2_CORE: u32 = 0x3200;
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

    pub unsafe extern "C" fn create_gl_context(
        _cookie: *mut c_void,
        _scanout_idx: c_int,
        _param: *mut c_void,
    ) -> *mut c_void {
        let attribs = [
            KCGLPFA_OPENGL_PROFILE,
            KCGLOGLP_VERSION_3_2_CORE,
            KCGLPFA_ACCELERATED,
            0,
        ];
        let mut pix: CGLPixelFormatObj = std::ptr::null_mut();
        let mut npix: c_int = 0;
        // SAFETY: `attribs` is 0-terminated and `pix`/`npix` point to stack storage.
        let rc = unsafe { CGLChoosePixelFormat(attribs.as_ptr(), &raw mut pix, &raw mut npix) };
        if rc != 0 || pix.is_null() {
            return std::ptr::null_mut();
        }
        let mut ctx: CGLContextObj = std::ptr::null_mut();
        // SAFETY: `pix` is a valid pixel format object; destroyed immediately after context creation.
        let rc = unsafe { CGLCreateContext(pix, std::ptr::null_mut(), &raw mut ctx) };
        // SAFETY: `pix` is owned locally and no longer needed.
        unsafe { CGLDestroyPixelFormat(pix) };
        if rc != 0 {
            return std::ptr::null_mut();
        }
        ctx
    }

    pub unsafe extern "C" fn destroy_gl_context(_cookie: *mut c_void, ctx: *mut c_void) {
        if !ctx.is_null() {
            // SAFETY: `ctx` was created by `create_gl_context`.
            unsafe { CGLDestroyContext(ctx) };
        }
    }

    pub unsafe extern "C" fn make_current(
        _cookie: *mut c_void,
        _scanout_idx: c_int,
        ctx: *mut c_void,
    ) -> c_int {
        // SAFETY: `ctx` is either null (unbind) or a valid `CGLContextObj`.
        if unsafe { CGLSetCurrentContext(ctx) } == 0 {
            0
        } else {
            -1
        }
    }
}

unsafe extern "C" fn write_fence(_cookie: *mut c_void, _fence: u32) {}

#[derive(Debug, thiserror::Error)]
pub enum Gpu3dError {
    #[error("virgl_renderer_init failed with code {0}")]
    Init(i32),
}

/// Capabilities reported by `virglrenderer` for a capset ID (`1` = VIRGL, `2` = VIRGL2).
#[derive(Debug, Clone)]
pub struct VirglCaps {
    pub capset_id: u32,
    pub max_ver: u32,
    pub max_size: u32,
    pub raw: Vec<u8>,
}

/// Safe RAII handle to an initialized `virglrenderer` instance.
pub struct VirglRenderer {
    cookie: *mut u8,
    callbacks: *mut VirglRendererCallbacks,
}

impl VirglRenderer {
    pub fn init() -> Result<Self, Gpu3dError> {
        #[cfg(target_os = "macos")]
        let cb = VirglRendererCallbacks {
            version: 1,
            write_fence: Some(write_fence),
            create_gl_context: Some(cgl::create_gl_context),
            destroy_gl_context: Some(cgl::destroy_gl_context),
            make_current: Some(cgl::make_current),
        };
        #[cfg(not(target_os = "macos"))]
        let cb = VirglRendererCallbacks {
            version: 1,
            write_fence: Some(write_fence),
            create_gl_context: None,
            destroy_gl_context: None,
            make_current: None,
        };

        let cookie = Box::into_raw(Box::new(0u8));
        let callbacks = Box::into_raw(Box::new(cb));
        // SAFETY: `cookie` and `callbacks` remain valid on the heap until `Drop` after `cleanup`.
        let rc = unsafe { virgl_renderer_init(cookie.cast(), 0, callbacks) };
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
        VirglCaps {
            capset_id,
            max_ver,
            max_size,
            raw,
        }
    }
}

impl Drop for VirglRenderer {
    fn drop(&mut self) {
        // SAFETY: `virgl_renderer_init` succeeded; `callbacks` is freed only after `cleanup`.
        unsafe {
            virgl_renderer_cleanup(self.cookie.cast());
            drop(Box::from_raw(self.cookie));
            drop(Box::from_raw(self.callbacks));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virgl_renderer_initializes_and_reports_caps() {
        let renderer = VirglRenderer::init().expect("virgl_renderer_init");
        let caps1 = renderer.caps(1);
        let caps2 = renderer.caps(2);
        eprintln!(
            "virgl capset 1: max_ver={}, max_size={}; capset 2: max_ver={}, max_size={}",
            caps1.max_ver, caps1.max_size, caps2.max_ver, caps2.max_size
        );
        assert!(caps1.max_size > 0);
        assert!(caps2.max_size > 0);
    }
}
