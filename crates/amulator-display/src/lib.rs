//! Display sink abstraction and `winit` + `softbuffer` CPU window backend.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowAttributes, WindowId};

/// Receives 32-bit `0x00RRGGBB` frames or zero-copy `IOSurface` IDs from `virtio-gpu`.
pub trait DisplaySink: Send + Sync {
    fn present_xrgb(&self, width: u32, height: u32, pixels: &[u32]);
    fn present_iosurface(&self, width: u32, height: u32, iosurface_id: u32) {
        let _ = (width, height, iosurface_id);
    }
    fn frame_count(&self) -> u64;
}

/// Input event forwarded from the display window to `virtio-input`.
#[derive(Debug, Clone, Copy)]
pub enum DisplayInputEvent {
    Key { keycode: u16, pressed: bool },
    PointerMove { x_norm: u16, y_norm: u16 },
    PointerButton { button: u16, pressed: bool },
}

/// Headless sink used by `--headless` and integration tests.
#[derive(Default)]
pub struct HeadlessDisplay {
    frames: AtomicU64,
    last_size: Mutex<(u32, u32)>,
}

impl HeadlessDisplay {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_size(&self) -> (u32, u32) {
        *self.last_size.lock().unwrap()
    }
}

impl DisplaySink for HeadlessDisplay {
    fn present_xrgb(&self, width: u32, height: u32, _pixels: &[u32]) {
        *self.last_size.lock().unwrap() = (width, height);
        self.frames.fetch_add(1, Ordering::Relaxed);
    }

    fn present_iosurface(&self, width: u32, height: u32, _iosurface_id: u32) {
        *self.last_size.lock().unwrap() = (width, height);
        self.frames.fetch_add(1, Ordering::Relaxed);
    }

    fn frame_count(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }
}

struct Framebuffer {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
    iosurface_id: Option<u32>,
}

/// Shared framebuffer + `winit` wakeup proxy.
pub struct WindowDisplaySink {
    fb: Arc<Mutex<Framebuffer>>,
    frames: AtomicU64,
    iosurface_frames: AtomicU64,
    xrgb_frames: AtomicU64,
    debug_overlay: AtomicBool,
    proxy: Mutex<Option<EventLoopProxy<UserEvent>>>,
}

#[derive(Debug, Clone, Copy)]
enum UserEvent {
    Redraw,
    Quit,
}

impl WindowDisplaySink {
    pub fn new(width: u32, height: u32) -> Arc<Self> {
        let len = (width as usize).saturating_mul(height as usize);
        Arc::new(Self {
            fb: Arc::new(Mutex::new(Framebuffer {
                width,
                height,
                pixels: vec![0; len],
                iosurface_id: None,
            })),
            frames: AtomicU64::new(0),
            iosurface_frames: AtomicU64::new(0),
            xrgb_frames: AtomicU64::new(0),
            debug_overlay: AtomicBool::new(false),
            proxy: Mutex::new(None),
        })
    }

    pub fn set_debug_overlay(&self, enabled: bool) {
        self.debug_overlay.store(enabled, Ordering::Relaxed);
    }

    pub fn iosurface_frame_count(&self) -> u64 {
        self.iosurface_frames.load(Ordering::Relaxed)
    }

    pub fn xrgb_frame_count(&self) -> u64 {
        self.xrgb_frames.load(Ordering::Relaxed)
    }

    pub fn request_quit(&self) {
        if let Some(ref p) = *self.proxy.lock().unwrap() {
            let _ = p.send_event(UserEvent::Quit);
        }
    }
}

impl DisplaySink for WindowDisplaySink {
    fn present_xrgb(&self, width: u32, height: u32, pixels: &[u32]) {
        {
            let mut fb = self.fb.lock().unwrap();
            fb.width = width;
            fb.height = height;
            fb.iosurface_id = None;
            fb.pixels.clear();
            fb.pixels.extend_from_slice(pixels);
        }
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.xrgb_frames.fetch_add(1, Ordering::Relaxed);
        if let Some(ref p) = *self.proxy.lock().unwrap() {
            let _ = p.send_event(UserEvent::Redraw);
        }
    }

    fn present_iosurface(&self, width: u32, height: u32, iosurface_id: u32) {
        {
            let mut fb = self.fb.lock().unwrap();
            fb.width = width;
            fb.height = height;
            fb.iosurface_id = Some(iosurface_id);
        }
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.iosurface_frames.fetch_add(1, Ordering::Relaxed);
        if let Some(ref p) = *self.proxy.lock().unwrap() {
            let _ = p.send_event(UserEvent::Redraw);
        }
    }

    fn frame_count(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }
}

/// Runs the `winit` + `softbuffer` window on the calling (main) thread until closed or `Quit`.
pub fn run_window_loop<F>(
    title: &str,
    width: u32,
    height: u32,
    sink: Arc<WindowDisplaySink>,
    on_input: F,
) -> Result<(), String>
where
    F: Fn(DisplayInputEvent) + Send + 'static,
{
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| e.to_string())?;
    *sink.proxy.lock().unwrap() = Some(event_loop.create_proxy());

    let mut app = App {
        title: title.to_string(),
        init_w: width,
        init_h: height,
        sink,
        on_input: Box::new(on_input),
        window: None,
        surface: None,
        win_w: width.max(1),
        win_h: height.max(1),
        fps_t0: Instant::now(),
        fps_last_frames: 0,
    };
    event_loop.run_app(&mut app).map_err(|e| e.to_string())
}

struct App {
    title: String,
    init_w: u32,
    init_h: u32,
    sink: Arc<WindowDisplaySink>,
    on_input: Box<dyn Fn(DisplayInputEvent) + Send>,
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    win_w: u32,
    win_h: u32,
    fps_t0: Instant,
    fps_last_frames: u64,
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // Scale down initial window if portrait 1080x1920 exceeds typical laptop screen.
        let scale = if self.init_h > 960 { 2 } else { 1 };
        let attrs = WindowAttributes::default()
            .with_title(self.title.clone())
            .with_inner_size(winit::dpi::LogicalSize::new(
                self.init_w / scale,
                self.init_h / scale,
            ));
        let Ok(win) = event_loop.create_window(attrs) else {
            event_loop.exit();
            return;
        };
        let win = Arc::new(win);
        let size = win.inner_size();
        self.win_w = size.width.max(1);
        self.win_h = size.height.max(1);
        self.window = Some(win);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Redraw => {
                if let Some(ref win) = self.window {
                    win.request_redraw();
                }
            }
            UserEvent::Quit => event_loop.exit(),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                self.win_w = size.width.max(1);
                self.win_h = size.height.max(1);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    if let Some(evdev) = map_keycode(code) {
                        (self.on_input)(DisplayInputEvent::Key {
                            keycode: evdev,
                            pressed: event.state == ElementState::Pressed,
                        });
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let x = ((position.x / f64::from(self.win_w)).clamp(0.0, 1.0) * 32767.0) as u16;
                let y = ((position.y / f64::from(self.win_h)).clamp(0.0, 1.0) * 32767.0) as u16;
                (self.on_input)(DisplayInputEvent::PointerMove {
                    x_norm: x,
                    y_norm: y,
                });
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let code = match button {
                    MouseButton::Left => 0x110,   // BTN_LEFT
                    MouseButton::Right => 0x111,  // BTN_RIGHT
                    MouseButton::Middle => 0x112, // BTN_MIDDLE
                    _ => return,
                };
                (self.on_input)(DisplayInputEvent::PointerButton {
                    button: code,
                    pressed: state == ElementState::Pressed,
                });
            }
            WindowEvent::RedrawRequested => {
                self.draw_frame();
            }
            _ => {}
        }
    }
}

impl App {
    fn draw_frame(&mut self) {
        if self.sink.debug_overlay.load(Ordering::Relaxed) {
            let elapsed = self.fps_t0.elapsed().as_secs_f64();
            if elapsed >= 0.5 {
                let total = self.sink.frame_count();
                let delta = total.saturating_sub(self.fps_last_frames);
                let fps = delta as f64 / elapsed;
                let io = self.sink.iosurface_frame_count();
                let xr = self.sink.xrgb_frame_count();
                if let Some(ref win) = self.window {
                    win.set_title(&format!(
                        "{} — {fps:.1} fps | {total} frames (iosurface={io}, xrgb={xr})",
                        self.title
                    ));
                }
                self.fps_last_frames = total;
                self.fps_t0 = Instant::now();
            }
        }
        #[cfg(target_os = "macos")]
        {
            let iosurface_id = self.sink.fb.lock().unwrap().iosurface_id;
            if let Some(id) = iosurface_id {
                let clear_sublayers = self.surface.take().is_some();
                if let Some(ref win) = self.window {
                    present_nsview_iosurface(win, id, clear_sublayers);
                }
                return;
            }
        }
        let fb = self.sink.fb.lock().unwrap();
        if fb.width == 0 || fb.height == 0 || fb.pixels.is_empty() {
            return;
        }
        if self.surface.is_none() {
            if let Some(ref win) = self.window {
                if let Ok(ctx) = softbuffer::Context::new(win.clone()) {
                    if let Ok(surface) = softbuffer::Surface::new(&ctx, win.clone()) {
                        self.surface = Some(surface);
                    }
                }
            }
        }
        let Some(ref mut surface) = self.surface else {
            return;
        };
        let (Some(w), Some(h)) = (NonZeroU32::new(self.win_w), NonZeroU32::new(self.win_h)) else {
            return;
        };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buf) = surface.buffer_mut() else {
            return;
        };
        // Nearest-neighbor blit from guest framebuffer to window surface.
        let dst_w = self.win_w as usize;
        let dst_h = self.win_h as usize;
        let src_w = fb.width as usize;
        let src_h = fb.height as usize;
        for dy in 0..dst_h {
            let sy = (dy * src_h) / dst_h;
            let src_row = &fb.pixels[sy * src_w..(sy + 1) * src_w];
            let dst_row = &mut buf[dy * dst_w..(dy + 1) * dst_w];
            for (dx, px) in dst_row.iter_mut().enumerate() {
                let sx = (dx * src_w) / dst_w;
                *px = src_row[sx];
            }
        }
        let _ = buf.present();
    }
}

#[cfg(target_os = "macos")]
fn present_nsview_iosurface(win: &Window, iosurface_id: u32, clear_sublayers: bool) {
    use std::ffi::{c_char, c_void};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    #[link(name = "IOSurface", kind = "framework")]
    extern "C" {
        fn IOSurfaceLookup(csid: u32) -> *mut c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *mut c_void);
    }
    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    let Ok(handle) = win.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return;
    };
    let ns_view = appkit.ns_view.as_ptr();
    // SAFETY: `IOSurfaceLookup` returns a retained `IOSurfaceRef` or null; released below.
    let surface = unsafe { IOSurfaceLookup(iosurface_id) };
    if surface.is_null() {
        return;
    }
    // SAFETY: `ns_view` is a valid AppKit `NSView*` on the main thread; selectors are standard Cocoa/QuartzCore methods.
    unsafe {
        let set_wants_layer: extern "C" fn(*mut c_void, *mut c_void, i8) =
            std::mem::transmute(objc_msgSend as *const ());
        let get_layer: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let set_contents: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        let call_void: extern "C" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        let call_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
            std::mem::transmute(objc_msgSend as *const ());

        let ca_tx = objc_getClass(c"CATransaction".as_ptr());
        if !ca_tx.is_null() {
            call_void(ca_tx, sel_registerName(c"begin".as_ptr()));
            call_bool(ca_tx, sel_registerName(c"setDisableActions:".as_ptr()), 1);
        }
        let sel_wants = sel_registerName(c"setWantsLayer:".as_ptr());
        set_wants_layer(ns_view, sel_wants, 1);
        let sel_layer = sel_registerName(c"layer".as_ptr());
        let layer = get_layer(ns_view, sel_layer);
        if !layer.is_null() {
            if clear_sublayers {
                let sel_sub = sel_registerName(c"setSublayers:".as_ptr());
                set_contents(layer, sel_sub, std::ptr::null_mut());
            }
            let sel_contents = sel_registerName(c"setContents:".as_ptr());
            set_contents(layer, sel_contents, surface);
        }
        if !ca_tx.is_null() {
            call_void(ca_tx, sel_registerName(c"commit".as_ptr()));
        }
        CFRelease(surface);
    }
}

/// Maps `winit` physical key codes to Linux `input-event-codes.h` key codes.
const fn map_keycode(code: KeyCode) -> Option<u16> {
    Some(match code {
        KeyCode::Escape => 1,
        KeyCode::Digit1 => 2,
        KeyCode::Digit2 => 3,
        KeyCode::Digit3 => 4,
        KeyCode::Digit4 => 5,
        KeyCode::Digit5 => 6,
        KeyCode::Digit6 => 7,
        KeyCode::Digit7 => 8,
        KeyCode::Digit8 => 9,
        KeyCode::Digit9 => 10,
        KeyCode::Digit0 => 11,
        KeyCode::Minus => 12,
        KeyCode::Equal => 13,
        KeyCode::Backspace => 14,
        KeyCode::Tab => 15,
        KeyCode::KeyQ => 16,
        KeyCode::KeyW => 17,
        KeyCode::KeyE => 18,
        KeyCode::KeyR => 19,
        KeyCode::KeyT => 20,
        KeyCode::KeyY => 21,
        KeyCode::KeyU => 22,
        KeyCode::KeyI => 23,
        KeyCode::KeyO => 24,
        KeyCode::KeyP => 25,
        KeyCode::Enter => 28,
        KeyCode::ControlLeft => 29,
        KeyCode::KeyA => 30,
        KeyCode::KeyS => 31,
        KeyCode::KeyD => 32,
        KeyCode::KeyF => 33,
        KeyCode::KeyG => 34,
        KeyCode::KeyH => 35,
        KeyCode::KeyJ => 36,
        KeyCode::KeyK => 37,
        KeyCode::KeyL => 38,
        KeyCode::ShiftLeft => 42,
        KeyCode::KeyZ => 44,
        KeyCode::KeyX => 45,
        KeyCode::KeyC => 46,
        KeyCode::KeyV => 47,
        KeyCode::KeyB => 48,
        KeyCode::KeyN => 49,
        KeyCode::KeyM => 50,
        KeyCode::Comma => 51,
        KeyCode::Period => 52,
        KeyCode::Slash => 53,
        KeyCode::Space => 57,
        KeyCode::Home => 102,
        KeyCode::ArrowUp => 103,
        KeyCode::ArrowLeft => 105,
        KeyCode::ArrowRight => 106,
        KeyCode::ArrowDown => 108,
        _ => return None,
    })
}
