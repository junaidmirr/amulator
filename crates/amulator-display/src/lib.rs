//! Display sink abstraction and `winit` + `softbuffer` CPU window backend.

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[cfg(target_os = "macos")]
mod macos_ui;
mod svg_icons;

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
    fn iosurface_frame_count(&self) -> u64 {
        0
    }
    fn xrgb_frame_count(&self) -> u64 {
        0
    }
    fn snapshot_rgba(&self) -> Option<(u32, u32, Vec<u8>)> {
        None
    }
    fn set_status_banner(&self, _msg: &str) {}
}

/// Writes an RGBA8 buffer to a PNG file.
pub fn write_png_rgba(
    path: &std::path::Path,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(std::io::Error::other)?;
    writer.write_image_data(rgba).map_err(std::io::Error::other)
}

/// Input event forwarded from the display window to `virtio-input` or host handlers.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum DisplayInputEvent {
    Key {
        keycode: u16,
        pressed: bool,
    },
    PointerMove {
        x_norm: u16,
        y_norm: u16,
    },
    PointerButton {
        button: u16,
        pressed: bool,
    },
    Touch {
        slot: u16,
        tracking_id: i32,
        x_norm: u16,
        y_norm: u16,
        pressure: u16,
        sync: bool,
    },
    Rotate {
        clockwise: bool,
    },
    Power,
    PowerLongPress,
    ToggleMute,
    Recents,
    PasteClipboard,
    Screenshot,
    SaveSnapshot,
    CopyDiagnostics,
    DropFile(PathBuf),
    Battery {
        level: u8,
        ac: bool,
    },
    Location {
        lat: f64,
        lon: f64,
    },
    SaveSettings(EmulatorSettings),
    RestartEmulator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutConfig {
    pub power: String,
    pub vol_up: String,
    pub vol_down: String,
    pub rotate_left: String,
    pub rotate_right: String,
    pub screenshot: String,
    pub home: String,
    pub back: String,
    pub recents: String,
    pub paste: String,
    pub fullscreen: String,
    pub toggle_toolbar: String,
}

impl Default for ShortcutConfig {
    fn default() -> Self {
        Self {
            power: "P".into(),
            vol_up: "Up".into(),
            vol_down: "Down".into(),
            rotate_left: "Left".into(),
            rotate_right: "Right".into(),
            screenshot: "S".into(),
            home: "H".into(),
            back: "B".into(),
            recents: "O".into(),
            paste: "V".into(),
            fullscreen: "F".into(),
            toggle_toolbar: "T".into(),
        }
    }
}

/// Persisted emulator settings (`~/.amulator/settings.conf`).
#[derive(Debug, Clone, PartialEq)]
pub struct EmulatorSettings {
    pub gpu: String,
    pub display: String,
    pub scale: f32,
    pub cpus: u8,
    pub ram: String,
    pub mic: bool,
    pub toolbar_side: String,
    pub toolbar_visible: bool,
    pub screenshot_dir: String,
    pub device_frame: bool,
    pub win_x: Option<i32>,
    pub win_y: Option<i32>,
    pub win_w: Option<u32>,
    pub win_h: Option<u32>,
    pub shortcuts: ShortcutConfig,
}

impl Default for EmulatorSettings {
    fn default() -> Self {
        let shot_dir = std::env::var_os("HOME")
            .map(|h| {
                PathBuf::from(h)
                    .join("Pictures/Amulator")
                    .display()
                    .to_string()
            })
            .unwrap_or_else(|| "/tmp/amulator-screenshots".to_string());
        Self {
            gpu: "virgl".to_string(),
            display: "1080x1920".to_string(),
            scale: 0.5,
            cpus: 4,
            ram: "2G".to_string(),
            mic: false,
            toolbar_side: "right".to_string(),
            toolbar_visible: true,
            screenshot_dir: shot_dir,
            device_frame: false,
            win_x: None,
            win_y: None,
            win_w: None,
            win_h: None,
            shortcuts: ShortcutConfig::default(),
        }
    }
}

impl EmulatorSettings {
    pub fn path() -> Option<PathBuf> {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".amulator/settings.conf"))
    }

    pub fn load_or_default() -> Self {
        let Some(p) = Self::path() else {
            return Self::default();
        };
        let Ok(raw) = std::fs::read_to_string(p) else {
            return Self::default();
        };
        Self::parse(&raw)
    }

    pub fn parse(raw: &str) -> Self {
        let mut s = Self::default();
        for line in raw.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "gpu" if matches!(v, "virgl" | "software") => s.gpu = v.to_string(),
                "display"
                    if v.split_once('x').is_some_and(|(w, h)| {
                        w.parse::<u32>().is_ok_and(|n| (1..=4096).contains(&n))
                            && h.parse::<u32>().is_ok_and(|n| (1..=4096).contains(&n))
                    }) =>
                {
                    s.display = v.to_string()
                }
                "scale" => {
                    if let Ok(f) = v.parse::<f32>() {
                        if (0.25..=4.0).contains(&f) {
                            s.scale = f;
                        }
                    }
                }
                "cpus" => {
                    if let Ok(c) = v.parse::<u8>() {
                        if (1..=16).contains(&c) {
                            s.cpus = c;
                        }
                    }
                }
                "ram" if !v.is_empty() => s.ram = v.to_string(),
                "mic" => s.mic = matches!(v, "true" | "1"),
                "toolbar_side" if matches!(v, "left" | "right") => s.toolbar_side = v.to_string(),
                "toolbar_visible" => s.toolbar_visible = matches!(v, "true" | "1"),
                "screenshot_dir" if !v.is_empty() && !v.contains('\0') => {
                    s.screenshot_dir = v.to_string()
                }
                "device_frame" => s.device_frame = matches!(v, "true" | "1"),
                "win_x" => s.win_x = v.parse().ok(),
                "win_y" => s.win_y = v.parse().ok(),
                "win_w" => s.win_w = v.parse().ok(),
                "win_h" => s.win_h = v.parse().ok(),
                "sc_power" if !v.is_empty() => s.shortcuts.power = v.to_string(),
                "sc_vol_up" if !v.is_empty() => s.shortcuts.vol_up = v.to_string(),
                "sc_vol_down" if !v.is_empty() => s.shortcuts.vol_down = v.to_string(),
                "sc_rotate_left" if !v.is_empty() => s.shortcuts.rotate_left = v.to_string(),
                "sc_rotate_right" if !v.is_empty() => s.shortcuts.rotate_right = v.to_string(),
                "sc_screenshot" if !v.is_empty() => s.shortcuts.screenshot = v.to_string(),
                "sc_home" if !v.is_empty() => s.shortcuts.home = v.to_string(),
                "sc_back" if !v.is_empty() => s.shortcuts.back = v.to_string(),
                "sc_recents" if !v.is_empty() => s.shortcuts.recents = v.to_string(),
                "sc_paste" if !v.is_empty() => s.shortcuts.paste = v.to_string(),
                "sc_fullscreen" if !v.is_empty() => s.shortcuts.fullscreen = v.to_string(),
                "sc_toggle_toolbar" if !v.is_empty() => s.shortcuts.toggle_toolbar = v.to_string(),
                _ => {}
            }
        }
        s
    }

    pub fn serialize(&self) -> String {
        let mut out = format!(
            "gpu={}\ndisplay={}\nscale={:.2}\ncpus={}\nram={}\nmic={}\ntoolbar_side={}\ntoolbar_visible={}\nscreenshot_dir={}\ndevice_frame={}\n",
            self.gpu,
            self.display,
            self.scale,
            self.cpus,
            self.ram,
            self.mic,
            self.toolbar_side,
            self.toolbar_visible,
            self.screenshot_dir,
            self.device_frame
        );
        if let Some(x) = self.win_x {
            out.push_str(&format!("win_x={x}\n"));
        }
        if let Some(y) = self.win_y {
            out.push_str(&format!("win_y={y}\n"));
        }
        if let Some(w) = self.win_w {
            out.push_str(&format!("win_w={w}\n"));
        }
        if let Some(h) = self.win_h {
            out.push_str(&format!("win_h={h}\n"));
        }
        out.push_str(&format!(
            "sc_power={}\nsc_vol_up={}\nsc_vol_down={}\nsc_rotate_left={}\nsc_rotate_right={}\nsc_screenshot={}\nsc_home={}\nsc_back={}\nsc_recents={}\nsc_paste={}\nsc_fullscreen={}\nsc_toggle_toolbar={}\n",
            self.shortcuts.power,
            self.shortcuts.vol_up,
            self.shortcuts.vol_down,
            self.shortcuts.rotate_left,
            self.shortcuts.rotate_right,
            self.shortcuts.screenshot,
            self.shortcuts.home,
            self.shortcuts.back,
            self.shortcuts.recents,
            self.shortcuts.paste,
            self.shortcuts.fullscreen,
            self.shortcuts.toggle_toolbar,
        ));
        out
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(p) = Self::path() else {
            return Ok(());
        };
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, self.serialize())
    }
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

enum InstallState {
    Installing { label: String, started: Instant },
    Success { label: String, finished: Instant },
    Error { label: String, finished: Instant },
}

#[derive(Debug, Clone)]
enum InstallOverlay {
    Installing { label: String, phase: f64 },
    Success { label: String },
    Error { label: String },
}

/// Shared framebuffer + `winit` wakeup proxy.
pub struct WindowDisplaySink {
    fb: Arc<Mutex<Framebuffer>>,
    frames: AtomicU64,
    iosurface_frames: AtomicU64,
    xrgb_frames: AtomicU64,
    debug_overlay: AtomicBool,
    guest_ready: AtomicBool,
    quit_requested: AtomicBool,
    status_banner: Mutex<Option<(String, Instant)>>,
    install_state: Mutex<Option<InstallState>>,
    proxy: Mutex<Option<EventLoopProxy<UserEvent>>>,
}

#[derive(Debug, Clone)]
pub(crate) enum UserEvent {
    Redraw,
    Quit,
    Rotate(bool),
    KeyTap(u16),
    KeyRelease(u16),
    Power,
    PowerLongPress,
    ToggleMute,
    Recents,
    PasteClipboard,
    Screenshot,
    SaveSnapshot,
    CopyDiagnostics,
    ToggleToolbar,
    DockToolbar,
    Zoom(f32),
    ToggleFullscreen,
    DropFile(PathBuf),
    Battery { level: u8, ac: bool },
    Location { lat: f64, lon: f64 },
    ApplySettings(EmulatorSettings),
    SaveAndRestart(EmulatorSettings),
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
            guest_ready: AtomicBool::new(false),
            quit_requested: AtomicBool::new(false),
            status_banner: Mutex::new(None),
            install_state: Mutex::new(None),
            proxy: Mutex::new(None),
        })
    }

    pub fn set_guest_ready(&self, ready: bool) {
        if self.guest_ready.swap(ready, Ordering::Release) != ready {
            if let Some(ref p) = *self.proxy.lock().unwrap() {
                let _ = p.send_event(UserEvent::Redraw);
            }
        }
    }

    pub fn is_guest_ready(&self) -> bool {
        self.guest_ready.load(Ordering::Acquire)
    }

    pub fn set_status_banner(&self, msg: impl Into<String>) {
        let s = msg.into();
        *self.status_banner.lock().unwrap() = Some((s.clone(), Instant::now()));
        {
            let mut inst = self.install_state.lock().unwrap();
            if inst.is_none() {
                *inst = Some(InstallState::Success {
                    label: s,
                    finished: Instant::now(),
                });
            }
        }
        if let Some(ref p) = *self.proxy.lock().unwrap() {
            let _ = p.send_event(UserEvent::Redraw);
        }
    }

    pub fn set_install_installing(&self, name: &str) {
        *self.install_state.lock().unwrap() = Some(InstallState::Installing {
            label: format!("Installing {name}..."),
            started: Instant::now(),
        });
        self.set_status_banner(format!("Installing {name}..."));
    }

    pub fn set_install_success(&self, name: &str) {
        *self.install_state.lock().unwrap() = Some(InstallState::Success {
            label: format!("Installed {name}"),
            finished: Instant::now(),
        });
        self.set_status_banner(format!("Installed {name}"));
    }

    pub fn set_install_error(&self, msg: &str) {
        *self.install_state.lock().unwrap() = Some(InstallState::Error {
            label: msg.to_string(),
            finished: Instant::now(),
        });
        self.set_status_banner(msg);
    }

    fn is_installing(&self) -> bool {
        matches!(
            *self.install_state.lock().unwrap(),
            Some(InstallState::Installing { .. })
        )
    }

    fn active_install_overlay(&self) -> Option<InstallOverlay> {
        let mut guard = self.install_state.lock().unwrap();
        match guard.as_ref()? {
            InstallState::Installing { label, started } => Some(InstallOverlay::Installing {
                label: label.clone(),
                phase: (started.elapsed().as_secs_f64() * 0.9) % 1.0,
            }),
            InstallState::Success { label, finished } if finished.elapsed().as_secs_f64() < 2.5 => {
                Some(InstallOverlay::Success {
                    label: label.clone(),
                })
            }
            InstallState::Error { label, finished } if finished.elapsed().as_secs_f64() < 3.0 => {
                Some(InstallOverlay::Error {
                    label: label.clone(),
                })
            }
            _ => {
                *guard = None;
                None
            }
        }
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
        self.quit_requested.store(true, Ordering::Release);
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

    fn iosurface_frame_count(&self) -> u64 {
        self.iosurface_frames.load(Ordering::Relaxed)
    }

    fn xrgb_frame_count(&self) -> u64 {
        self.xrgb_frames.load(Ordering::Relaxed)
    }

    fn snapshot_rgba(&self) -> Option<(u32, u32, Vec<u8>)> {
        let fb = self.fb.lock().unwrap();
        #[cfg(target_os = "macos")]
        if let Some(id) = fb.iosurface_id {
            if let Some(out) = read_iosurface_rgba(id) {
                return Some(out);
            }
        }
        if fb.width == 0 || fb.height == 0 || fb.pixels.is_empty() {
            return None;
        }
        let mut rgba = Vec::with_capacity(fb.pixels.len() * 4);
        for &px in &fb.pixels {
            rgba.push(((px >> 16) & 0xff) as u8);
            rgba.push(((px >> 8) & 0xff) as u8);
            rgba.push((px & 0xff) as u8);
            rgba.push(0xff);
        }
        Some((fb.width, fb.height, rgba))
    }

    fn set_status_banner(&self, msg: &str) {
        WindowDisplaySink::set_status_banner(self, msg);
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
    run_window_loop_with_scale(title, width, height, None, sink, on_input)
}

/// Runs the display window event loop with an optional initial window scale factor.
pub fn run_window_loop_with_scale<F>(
    title: &str,
    width: u32,
    height: u32,
    scale: Option<f32>,
    sink: Arc<WindowDisplaySink>,
    on_input: F,
) -> Result<(), String>
where
    F: Fn(DisplayInputEvent) + Send + 'static,
{
    let mut settings = EmulatorSettings::load_or_default();
    if let Some(s) = scale {
        settings.scale = s;
    }
    run_window_loop_with_settings(title, width, height, scale, settings, sink, on_input)
}

/// Runs the display window event loop with initial scale and persisted emulator settings.
pub fn run_window_loop_with_settings<F>(
    title: &str,
    width: u32,
    height: u32,
    scale: Option<f32>,
    settings: EmulatorSettings,
    sink: Arc<WindowDisplaySink>,
    on_input: F,
) -> Result<(), String>
where
    F: Fn(DisplayInputEvent) + Send + 'static,
{
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| e.to_string())?;
    let proxy = event_loop.create_proxy();
    *sink.proxy.lock().unwrap() = Some(proxy.clone());
    if sink.quit_requested.load(Ordering::Acquire) {
        let _ = proxy.send_event(UserEvent::Quit);
    }

    let mut app = App {
        title: title.to_string(),
        init_w: width,
        init_h: height,
        scale,
        settings,
        proxy: proxy.clone(),
        sink,
        on_input: Box::new(on_input),
        window: None,
        surface: None,
        #[cfg(target_os = "macos")]
        toolbar: None,
        win_w: width.max(1),
        win_h: height.max(1),
        guest_w: width.max(1),
        guest_h: height.max(1),
        fps_t0: Instant::now(),
        fps_last_frames: 0,
        #[cfg(not(target_os = "macos"))]
        win_toolbar: WinToolbar::new(proxy.clone()),
        win_cursor: (0.0, 0.0),
        alt_held: false,
        super_held: false,
        left_pressed: false,
        pinch_active: false,
        cursor_x: 16383,
        cursor_y: 16383,
    };
    event_loop.run_app(&mut app).map_err(|e| e.to_string())
}

struct App {
    title: String,
    init_w: u32,
    init_h: u32,
    scale: Option<f32>,
    settings: EmulatorSettings,
    proxy: EventLoopProxy<UserEvent>,
    sink: Arc<WindowDisplaySink>,
    on_input: Box<dyn Fn(DisplayInputEvent) + Send>,
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    #[cfg(target_os = "macos")]
    toolbar: Option<macos_ui::MacToolbar>,
    #[cfg(not(target_os = "macos"))]
    win_toolbar: WinToolbar,
    win_cursor: (f64, f64),
    win_w: u32,
    win_h: u32,
    guest_w: u32,
    guest_h: u32,
    fps_t0: Instant,
    fps_last_frames: u64,
    alt_held: bool,
    super_held: bool,
    left_pressed: bool,
    pinch_active: bool,
    cursor_x: u16,
    cursor_y: u16,
}

/// Computes `(ox, oy, rw, rh)` to fit `guest_w x guest_h` inside `win_w x win_h` preserving aspect ratio.
pub fn aspect_rect(win_w: u32, win_h: u32, guest_w: u32, guest_h: u32) -> (u32, u32, u32, u32) {
    let ww = win_w.max(1) as u64;
    let wh = win_h.max(1) as u64;
    let gw = guest_w.max(1) as u64;
    let gh = guest_h.max(1) as u64;
    let (rw, rh) = if ww * gh <= wh * gw {
        (ww, ((ww * gh) / gw).max(1))
    } else {
        (((wh * gw) / gh).max(1), wh)
    };
    let ox = (ww.saturating_sub(rw)) / 2;
    let oy = (wh.saturating_sub(rh)) / 2;
    (ox as u32, oy as u32, rw as u32, rh as u32)
}

fn map_cursor_to_guest(
    px: f64,
    py: f64,
    win_w: u32,
    win_h: u32,
    guest_w: u32,
    guest_h: u32,
) -> (u16, u16) {
    let (ox, oy, rw, rh) = aspect_rect(win_w, win_h, guest_w, guest_h);
    let nx = ((px - f64::from(ox)) / f64::from(rw.max(1))).clamp(0.0, 1.0);
    let ny = ((py - f64::from(oy)) / f64::from(rh.max(1))).clamp(0.0, 1.0);
    ((nx * 32767.0) as u16, (ny * 32767.0) as u16)
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let (logical_w, logical_h) = if let Some(s) = self.scale {
            let s = s.clamp(0.25, 4.0);
            (
                ((self.init_w as f32) * s).round().max(160.0) as u32,
                ((self.init_h as f32) * s).round().max(160.0) as u32,
            )
        } else {
            // Scale down initial window if portrait 1080x1920 exceeds typical laptop screen.
            let div = if self.init_h > 960 { 2 } else { 1 };
            (self.init_w / div, self.init_h / div)
        };
        let attrs = WindowAttributes::default()
            .with_title(self.title.clone())
            .with_inner_size(winit::dpi::LogicalSize::new(logical_w, logical_h));
        let Ok(win) = event_loop.create_window(attrs) else {
            event_loop.exit();
            return;
        };
        let win = Arc::new(win);
        let size = win.inner_size();
        self.win_w = size.width.max(1);
        self.win_h = size.height.max(1);
        #[cfg(target_os = "macos")]
        {
            self.toolbar = macos_ui::MacToolbar::new(&win, self.proxy.clone(), &self.settings);
        }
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
            UserEvent::Rotate(clockwise) => {
                std::mem::swap(&mut self.guest_w, &mut self.guest_h);
                if let Some(ref win) = self.window {
                    if win.fullscreen().is_none() {
                        let logical = win.inner_size().to_logical::<f64>(win.scale_factor());
                        let _ = win.request_inner_size(winit::dpi::LogicalSize::new(
                            logical.height,
                            logical.width,
                        ));
                    }
                }
                (self.on_input)(DisplayInputEvent::Rotate { clockwise });
            }
            UserEvent::KeyTap(keycode) => {
                (self.on_input)(DisplayInputEvent::Key {
                    keycode,
                    pressed: true,
                });
                if let Some(proxy) = self.sink.proxy.lock().unwrap().clone() {
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(40));
                        let _ = proxy.send_event(UserEvent::KeyRelease(keycode));
                    });
                } else {
                    (self.on_input)(DisplayInputEvent::Key {
                        keycode,
                        pressed: false,
                    });
                }
            }
            UserEvent::KeyRelease(keycode) => {
                (self.on_input)(DisplayInputEvent::Key {
                    keycode,
                    pressed: false,
                });
            }
            UserEvent::Power => {
                (self.on_input)(DisplayInputEvent::Power);
            }
            UserEvent::PowerLongPress => {
                (self.on_input)(DisplayInputEvent::PowerLongPress);
            }
            UserEvent::ToggleMute => {
                (self.on_input)(DisplayInputEvent::ToggleMute);
            }
            UserEvent::Recents => {
                (self.on_input)(DisplayInputEvent::Recents);
            }
            UserEvent::PasteClipboard => {
                (self.on_input)(DisplayInputEvent::PasteClipboard);
            }
            UserEvent::Screenshot => {
                (self.on_input)(DisplayInputEvent::Screenshot);
            }
            UserEvent::SaveSnapshot => {
                (self.on_input)(DisplayInputEvent::SaveSnapshot);
            }
            UserEvent::CopyDiagnostics => {
                (self.on_input)(DisplayInputEvent::CopyDiagnostics);
            }
            UserEvent::ToggleToolbar => {
                self.settings.toolbar_visible = !self.settings.toolbar_visible;
                let _ = self.settings.save();
                #[cfg(target_os = "macos")]
                if let (Some(ref win), Some(ref mut tb)) = (&self.window, &mut self.toolbar) {
                    tb.set_visible(self.settings.toolbar_visible);
                    tb.sync_to_window(win);
                }
                #[cfg(not(target_os = "macos"))]
                if let Some(ref win) = self.window {
                    win.request_redraw();
                }
            }
            UserEvent::DockToolbar => {
                self.settings.toolbar_side = if self.settings.toolbar_side == "left" {
                    "right".to_string()
                } else {
                    "left".to_string()
                };
                let _ = self.settings.save();
                #[cfg(target_os = "macos")]
                if let (Some(ref win), Some(ref mut tb)) = (&self.window, &mut self.toolbar) {
                    tb.set_side(&self.settings.toolbar_side);
                    tb.sync_to_window(win);
                }
                self.sink
                    .set_status_banner(format!("Toolbar docked {}", self.settings.toolbar_side));
            }
            UserEvent::Zoom(scale) => {
                let s = scale.clamp(0.25, 4.0);
                self.settings.scale = s;
                let _ = self.settings.save();
                if let Some(ref win) = self.window {
                    if win.fullscreen().is_none() {
                        let lw = ((self.guest_w as f32) * s).round().max(160.0) as u32;
                        let lh = ((self.guest_h as f32) * s).round().max(160.0) as u32;
                        let _ = win.request_inner_size(winit::dpi::LogicalSize::new(lw, lh));
                    }
                }
                self.sink
                    .set_status_banner(format!("Zoom: {}%", (s * 100.0).round() as u32));
            }
            UserEvent::ToggleFullscreen => {
                if let Some(ref win) = self.window {
                    let next = if win.fullscreen().is_some() {
                        None
                    } else {
                        Some(winit::window::Fullscreen::Borderless(None))
                    };
                    win.set_fullscreen(next);
                    #[cfg(target_os = "macos")]
                    if let Some(ref mut tb) = self.toolbar {
                        tb.sync_to_window(win);
                    }
                }
            }
            UserEvent::DropFile(path) => {
                (self.on_input)(DisplayInputEvent::DropFile(path));
            }
            UserEvent::Battery { level, ac } => {
                (self.on_input)(DisplayInputEvent::Battery { level, ac });
            }
            UserEvent::Location { lat, lon } => {
                (self.on_input)(DisplayInputEvent::Location { lat, lon });
            }
            UserEvent::ApplySettings(new_settings) => {
                let needs_restart = new_settings.gpu != self.settings.gpu
                    || new_settings.display != self.settings.display
                    || new_settings.cpus != self.settings.cpus
                    || new_settings.ram != self.settings.ram
                    || new_settings.mic != self.settings.mic;
                let s = new_settings.scale.clamp(0.25, 4.0);
                self.settings = new_settings.clone();
                let _ = new_settings.save();
                if let Some(ref win) = self.window {
                    if win.fullscreen().is_none() {
                        let lw = ((self.guest_w as f32) * s).round().max(160.0) as u32;
                        let lh = ((self.guest_h as f32) * s).round().max(160.0) as u32;
                        let _ = win.request_inner_size(winit::dpi::LogicalSize::new(lw, lh));
                    }
                }
                if needs_restart {
                    self.sink
                        .set_status_banner("Saved — restart emulator to apply changes");
                } else {
                    self.sink.set_status_banner("Window scale updated");
                }
                (self.on_input)(DisplayInputEvent::SaveSettings(new_settings));
            }
            UserEvent::SaveAndRestart(new_settings) => {
                self.settings = new_settings.clone();
                let _ = new_settings.save();
                self.sink.set_status_banner("Restarting emulator...");
                (self.on_input)(DisplayInputEvent::RestartEmulator);
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                let _ = self.settings.save();
                event_loop.exit();
            }
            WindowEvent::DroppedFile(path) => {
                (self.on_input)(DisplayInputEvent::DropFile(path));
            }
            WindowEvent::Resized(size) => {
                self.win_w = size.width.max(1);
                self.win_h = size.height.max(1);
                #[cfg(target_os = "macos")]
                if let (Some(ref win), Some(ref mut tb)) = (&self.window, &mut self.toolbar) {
                    tb.sync_to_window(win);
                }
                if let Some(ref win) = self.window {
                    win.request_redraw();
                }
            }
            WindowEvent::Moved(_) => {
                #[cfg(target_os = "macos")]
                if let (Some(ref win), Some(ref mut tb)) = (&self.window, &mut self.toolbar) {
                    tb.sync_to_window(win);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    if event.state == ElementState::Pressed && !event.repeat && self.super_held {
                        let sc = &self.settings.shortcuts;
                        if matches_shortcut(code, &sc.rotate_left) {
                            std::mem::swap(&mut self.guest_w, &mut self.guest_h);
                            if let Some(ref win) = self.window {
                                let logical =
                                    win.inner_size().to_logical::<f64>(win.scale_factor());
                                let _ = win.request_inner_size(winit::dpi::LogicalSize::new(
                                    logical.height,
                                    logical.width,
                                ));
                            }
                            (self.on_input)(DisplayInputEvent::Rotate { clockwise: false });
                            return;
                        }
                        if matches_shortcut(code, &sc.rotate_right) {
                            std::mem::swap(&mut self.guest_w, &mut self.guest_h);
                            if let Some(ref win) = self.window {
                                let logical =
                                    win.inner_size().to_logical::<f64>(win.scale_factor());
                                let _ = win.request_inner_size(winit::dpi::LogicalSize::new(
                                    logical.height,
                                    logical.width,
                                ));
                            }
                            (self.on_input)(DisplayInputEvent::Rotate { clockwise: true });
                            return;
                        }
                        if matches_shortcut(code, &sc.power) {
                            (self.on_input)(DisplayInputEvent::Power);
                            return;
                        }
                        if matches_shortcut(code, &sc.vol_up) {
                            (self.on_input)(DisplayInputEvent::Key {
                                keycode: 115,
                                pressed: true,
                            });
                            (self.on_input)(DisplayInputEvent::Key {
                                keycode: 115,
                                pressed: false,
                            });
                            return;
                        }
                        if matches_shortcut(code, &sc.vol_down) {
                            (self.on_input)(DisplayInputEvent::Key {
                                keycode: 114,
                                pressed: true,
                            });
                            (self.on_input)(DisplayInputEvent::Key {
                                keycode: 114,
                                pressed: false,
                            });
                            return;
                        }
                        if matches_shortcut(code, &sc.screenshot) {
                            (self.on_input)(DisplayInputEvent::Screenshot);
                            return;
                        }
                        if matches_shortcut(code, &sc.home) {
                            (self.on_input)(DisplayInputEvent::Key {
                                keycode: 172,
                                pressed: true,
                            });
                            (self.on_input)(DisplayInputEvent::Key {
                                keycode: 172,
                                pressed: false,
                            });
                            return;
                        }
                        if matches_shortcut(code, &sc.back) {
                            (self.on_input)(DisplayInputEvent::Key {
                                keycode: 158,
                                pressed: true,
                            });
                            (self.on_input)(DisplayInputEvent::Key {
                                keycode: 158,
                                pressed: false,
                            });
                            return;
                        }
                        if matches_shortcut(code, &sc.recents) {
                            (self.on_input)(DisplayInputEvent::Recents);
                            return;
                        }
                        if matches_shortcut(code, &sc.paste) {
                            (self.on_input)(DisplayInputEvent::PasteClipboard);
                            return;
                        }
                        if matches_shortcut(code, &sc.fullscreen) {
                            let _ = self.proxy.send_event(UserEvent::ToggleFullscreen);
                            return;
                        }
                        if matches_shortcut(code, &sc.toggle_toolbar) {
                            let _ = self.proxy.send_event(UserEvent::ToggleToolbar);
                            return;
                        }
                    }
                    if let Some(evdev) = map_keycode(code) {
                        (self.on_input)(DisplayInputEvent::Key {
                            keycode: evdev,
                            pressed: event.state == ElementState::Pressed,
                        });
                    }
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.alt_held = mods.state().alt_key();
                self.super_held = mods.state().super_key();
                if !self.alt_held && self.pinch_active {
                    self.pinch_active = false;
                    (self.on_input)(DisplayInputEvent::Touch {
                        slot: 1,
                        tracking_id: -1,
                        x_norm: 32767 - self.cursor_x,
                        y_norm: 32767 - self.cursor_y,
                        pressure: 0,
                        sync: true,
                    });
                    if let Some(ref win) = self.window {
                        win.request_redraw();
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.win_cursor = (position.x, position.y);
                #[cfg(not(target_os = "macos"))]
                if self.settings.toolbar_visible
                    && !self.left_pressed
                    && self
                        .win_toolbar
                        .on_cursor_move(position.x, position.y, self.win_w)
                {
                    if let Some(ref win) = self.window {
                        win.request_redraw();
                    }
                    return;
                }
                let (x, y) = map_cursor_to_guest(
                    position.x,
                    position.y,
                    self.win_w,
                    self.win_h,
                    self.guest_w,
                    self.guest_h,
                );
                self.cursor_x = x;
                self.cursor_y = y;
                (self.on_input)(DisplayInputEvent::PointerMove {
                    x_norm: x,
                    y_norm: y,
                });
                #[cfg(target_os = "macos")]
                if let (Some(ref win), Some(ref mut tb)) = (&self.window, &mut self.toolbar) {
                    tb.sync_fullscreen_hover(win);
                }
                if self.left_pressed {
                    if self.alt_held {
                        self.pinch_active = true;
                        (self.on_input)(DisplayInputEvent::Touch {
                            slot: 0,
                            tracking_id: 1,
                            x_norm: x,
                            y_norm: y,
                            pressure: 128,
                            sync: false,
                        });
                        (self.on_input)(DisplayInputEvent::Touch {
                            slot: 1,
                            tracking_id: 2,
                            x_norm: 32767 - x,
                            y_norm: 32767 - y,
                            pressure: 128,
                            sync: true,
                        });
                        if let Some(ref win) = self.window {
                            win.request_redraw();
                        }
                    } else {
                        (self.on_input)(DisplayInputEvent::Touch {
                            slot: 0,
                            tracking_id: 1,
                            x_norm: x,
                            y_norm: y,
                            pressure: 128,
                            sync: true,
                        });
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                #[cfg(not(target_os = "macos"))]
                if button == MouseButton::Left
                    && self.settings.toolbar_visible
                    && self.win_toolbar.on_mouse(
                        self.win_cursor.0,
                        self.win_cursor.1,
                        self.win_w,
                        pressed,
                    )
                {
                    if let Some(ref win) = self.window {
                        win.request_redraw();
                    }
                    return;
                }
                let code = match button {
                    MouseButton::Left => {
                        self.left_pressed = pressed;
                        if pressed {
                            let pinch = self.alt_held;
                            self.pinch_active = pinch;
                            (self.on_input)(DisplayInputEvent::Touch {
                                slot: 0,
                                tracking_id: 1,
                                x_norm: self.cursor_x,
                                y_norm: self.cursor_y,
                                pressure: 128,
                                sync: !pinch,
                            });
                            if pinch {
                                (self.on_input)(DisplayInputEvent::Touch {
                                    slot: 1,
                                    tracking_id: 2,
                                    x_norm: 32767 - self.cursor_x,
                                    y_norm: 32767 - self.cursor_y,
                                    pressure: 128,
                                    sync: true,
                                });
                                if let Some(ref win) = self.window {
                                    win.request_redraw();
                                }
                            }
                        } else {
                            let was_pinch = self.pinch_active;
                            self.pinch_active = false;
                            (self.on_input)(DisplayInputEvent::Touch {
                                slot: 0,
                                tracking_id: -1,
                                x_norm: self.cursor_x,
                                y_norm: self.cursor_y,
                                pressure: 0,
                                sync: !was_pinch,
                            });
                            if was_pinch {
                                (self.on_input)(DisplayInputEvent::Touch {
                                    slot: 1,
                                    tracking_id: -1,
                                    x_norm: 32767 - self.cursor_x,
                                    y_norm: 32767 - self.cursor_y,
                                    pressure: 0,
                                    sync: true,
                                });
                                if let Some(ref win) = self.window {
                                    win.request_redraw();
                                }
                            }
                        }
                        0x110 // BTN_LEFT
                    }
                    MouseButton::Right => 0x111,  // BTN_RIGHT
                    MouseButton::Middle => 0x112, // BTN_MIDDLE
                    _ => return,
                };
                (self.on_input)(DisplayInputEvent::PointerButton {
                    button: code,
                    pressed,
                });
            }
            WindowEvent::RedrawRequested => {
                self.draw_frame();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "macos")]
        let fs_revealed =
            if let (Some(ref win), Some(ref mut tb)) = (&self.window, &mut self.toolbar) {
                if tb.is_fullscreen_revealed() {
                    tb.sync_fullscreen_hover(win);
                    tb.is_fullscreen_revealed()
                } else {
                    false
                }
            } else {
                false
            };
        #[cfg(not(target_os = "macos"))]
        let fs_revealed = false;

        if self.sink.is_installing() {
            event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(
                Instant::now() + std::time::Duration::from_millis(33),
            ));
            if let Some(ref win) = self.window {
                win.request_redraw();
            }
        } else if fs_revealed {
            event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(
                Instant::now() + std::time::Duration::from_millis(80),
            ));
        } else {
            event_loop.set_control_flow(winit::event_loop::ControlFlow::Wait);
        }
    }
}

impl App {
    fn draw_frame(&mut self) {
        let ready = self.sink.is_guest_ready();
        #[cfg(target_os = "macos")]
        if let Some(ref mut tb) = self.toolbar {
            tb.set_guest_ready(ready);
        }
        let status_dot = if ready {
            "● Running"
        } else {
            "● Booting..."
        };

        let active_banner = {
            let mut b = self.sink.status_banner.lock().unwrap();
            match b.as_ref() {
                Some((msg, t0)) if t0.elapsed().as_secs_f64() < 4.0 => Some(msg.clone()),
                Some(_) => {
                    *b = None;
                    if let Some(ref win) = self.window {
                        win.set_title(&format!("{} {status_dot}", self.title));
                    }
                    None
                }
                None => None,
            }
        };
        if let Some(ref msg) = active_banner {
            if let Some(ref win) = self.window {
                win.set_title(&format!("{} {status_dot} — {msg}", self.title));
            }
        } else if !self.sink.debug_overlay.load(Ordering::Relaxed) {
            if let Some(ref win) = self.window {
                win.set_title(&format!("{} {status_dot}", self.title));
            }
        } else if self.sink.debug_overlay.load(Ordering::Relaxed) {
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
            let (fb_w, fb_h, iosurface_id) = {
                let fb = self.sink.fb.lock().unwrap();
                (fb.width, fb.height, fb.iosurface_id)
            };
            if fb_w > 0 && fb_h > 0 {
                self.guest_w = fb_w;
                self.guest_h = fb_h;
            }
            if let Some(id) = iosurface_id {
                let clear_sublayers = self.surface.take().is_some();
                let marker = if self.pinch_active {
                    Some((
                        f64::from(32767 - self.cursor_x) / 32767.0,
                        f64::from(32767 - self.cursor_y) / 32767.0,
                    ))
                } else {
                    None
                };
                let install_overlay = self.sink.active_install_overlay();
                if let Some(ref win) = self.window {
                    present_nsview_iosurface(
                        win,
                        id,
                        clear_sublayers,
                        marker,
                        install_overlay.as_ref(),
                        self.guest_w,
                        self.guest_h,
                    );
                }
                return;
            }
        }
        let fb = self.sink.fb.lock().unwrap();
        if fb.width == 0 || fb.height == 0 || fb.pixels.is_empty() {
            return;
        }
        self.guest_w = fb.width;
        self.guest_h = fb.height;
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
        // Nearest-neighbor aspect-fit blit from guest framebuffer to window surface (black letterbox bars).
        buf.fill(0);
        let dst_w = self.win_w as usize;
        let dst_h = self.win_h as usize;
        let src_w = fb.width as usize;
        let src_h = fb.height as usize;
        let (ox, oy, rw, rh) = aspect_rect(self.win_w, self.win_h, fb.width, fb.height);
        let (ox, oy, rw, rh) = (ox as usize, oy as usize, rw as usize, rh as usize);
        for dy in 0..rh {
            let sy = (dy * src_h) / rh;
            let src_row = &fb.pixels[sy * src_w..(sy + 1) * src_w];
            let dst_row = &mut buf[(oy + dy) * dst_w + ox..(oy + dy) * dst_w + ox + rw];
            for (dx, px) in dst_row.iter_mut().enumerate() {
                let sx = (dx * src_w) / rw;
                *px = src_row[sx];
            }
        }
        if self.pinch_active {
            let mx = ox + (usize::from(32767 - self.cursor_x) * rw) / 32768;
            let my = oy + (usize::from(32767 - self.cursor_y) * rh) / 32768;
            draw_ring(&mut buf, dst_w, dst_h, mx as isize, my as isize);
        }
        if let Some(ref ov) = self.sink.active_install_overlay() {
            draw_install_overlay_xrgb(&mut buf, dst_w, dst_h, ov);
        }
        #[cfg(not(target_os = "macos"))]
        if self.settings.toolbar_visible {
            self.win_toolbar.draw(&mut buf, dst_w, dst_h);
        }
        let _ = buf.present();
    }
}

fn draw_ring(buf: &mut [u32], w: usize, h: usize, cx: isize, cy: isize) {
    let r_out = 11isize;
    let r_in = 8isize;
    for dy in -r_out..=r_out {
        let py = cy + dy;
        if py < 0 || py >= h as isize {
            continue;
        }
        for dx in -r_out..=r_out {
            let px = cx + dx;
            if px < 0 || px >= w as isize {
                continue;
            }
            let d2 = dx * dx + dy * dy;
            if d2 <= r_out * r_out && d2 >= r_in * r_in {
                buf[(py as usize) * w + (px as usize)] = 0x0000_e5ff;
            }
        }
    }
}

fn draw_install_overlay_xrgb(buf: &mut [u32], w: usize, h: usize, ov: &InstallOverlay) {
    let pw = 280usize.min(w.saturating_sub(24));
    let ph = 38usize.min(h.saturating_sub(24));
    if pw < 40 || ph < 20 {
        return;
    }
    let ox = (w - pw) / 2;
    let oy = h.saturating_sub(ph + 24);
    for y in oy..oy + ph {
        buf[y * w + ox..y * w + ox + pw].fill(0x0016_181d);
    }
    let track_w = pw.saturating_sub(24);
    let tx = ox + 12;
    let ty = oy + ph - 14;
    for y in ty..ty + 6 {
        buf[y * w + tx..y * w + tx + track_w].fill(0x0033_3842);
    }
    let (fx, fw, col) = match ov {
        InstallOverlay::Installing { phase, .. } => {
            let bw = (track_w / 3).max(24);
            let t = if *phase < 0.5 {
                *phase * 2.0
            } else {
                (1.0 - *phase) * 2.0
            };
            let off = (t * (track_w.saturating_sub(bw)) as f64) as usize;
            (tx + off, bw, 0x0000_e5ff)
        }
        InstallOverlay::Success { .. } => (tx, track_w, 0x0022_c55e),
        InstallOverlay::Error { .. } => (tx, track_w, 0x00ef_4444),
    };
    for y in ty..ty + 6 {
        buf[y * w + fx..y * w + fx + fw].fill(col);
    }
}

#[cfg(target_os = "macos")]
fn read_iosurface_rgba(iosurface_id: u32) -> Option<(u32, u32, Vec<u8>)> {
    use std::ffi::c_void;
    #[link(name = "IOSurface", kind = "framework")]
    extern "C" {
        fn IOSurfaceLookup(csid: u32) -> *mut c_void;
        fn IOSurfaceLock(buffer: *mut c_void, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceUnlock(buffer: *mut c_void, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceGetWidth(buffer: *mut c_void) -> usize;
        fn IOSurfaceGetHeight(buffer: *mut c_void) -> usize;
        fn IOSurfaceGetBytesPerRow(buffer: *mut c_void) -> usize;
        fn IOSurfaceGetBaseAddress(buffer: *mut c_void) -> *const u8;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *mut c_void);
    }
    const K_IOSURFACE_LOCK_READ_ONLY: u32 = 1;
    // SAFETY: `IOSurfaceLookup` returns a retained `IOSurfaceRef` or null; locked read-only and released before returning.
    unsafe {
        let surf = IOSurfaceLookup(iosurface_id);
        if surf.is_null() {
            return None;
        }
        if IOSurfaceLock(surf, K_IOSURFACE_LOCK_READ_ONLY, std::ptr::null_mut()) != 0 {
            CFRelease(surf);
            return None;
        }
        let w = IOSurfaceGetWidth(surf);
        let h = IOSurfaceGetHeight(surf);
        let bpr = IOSurfaceGetBytesPerRow(surf);
        let base = IOSurfaceGetBaseAddress(surf);
        let mut rgba = Vec::new();
        if !base.is_null() && w > 0 && h > 0 && bpr >= w * 4 {
            rgba.resize(w * h * 4, 0);
            for y in 0..h {
                let row = std::slice::from_raw_parts(base.add(y * bpr), w * 4);
                let dst = &mut rgba[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    // IOSurface BGRA -> RGBA
                    dst[x * 4] = row[x * 4 + 2];
                    dst[x * 4 + 1] = row[x * 4 + 1];
                    dst[x * 4 + 2] = row[x * 4];
                    dst[x * 4 + 3] = row[x * 4 + 3];
                }
            }
        }
        IOSurfaceUnlock(surf, K_IOSURFACE_LOCK_READ_ONLY, std::ptr::null_mut());
        CFRelease(surf);
        if rgba.is_empty() {
            None
        } else {
            Some((w as u32, h as u32, rgba))
        }
    }
}

#[cfg(target_os = "macos")]
fn present_nsview_iosurface(
    win: &Window,
    iosurface_id: u32,
    clear_sublayers: bool,
    pinch_marker: Option<(f64, f64)>,
    install_overlay: Option<&InstallOverlay>,
    guest_w: u32,
    guest_h: u32,
) {
    use std::ffi::{c_char, c_void};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[link(name = "IOSurface", kind = "framework")]
    extern "C" {
        fn IOSurfaceLookup(csid: u32) -> *mut c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *mut c_void);
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGColorCreateGenericRGB(r: f64, g: f64, b: f64, a: f64) -> *mut c_void;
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
    let logical = win.inner_size().to_logical::<f64>(win.scale_factor());
    let view_w = logical.width.max(1.0);
    let view_h = logical.height.max(1.0);
    let (ox, oy, rw, rh) = aspect_rect(
        view_w.round() as u32,
        view_h.round() as u32,
        guest_w,
        guest_h,
    );
    let (ox, oy, rw, rh) = (f64::from(ox), f64::from(oy), f64::from(rw), f64::from(rh));
    // SAFETY: `ns_view` is a valid AppKit `NSView*` on the main thread; selectors are standard Cocoa/QuartzCore methods.
    // Note: never call `objc_msgSend` with a >16-byte struct return (e.g. CGRect) on x86_64; pass `view_w`/`view_h` from winit instead.
    unsafe {
        let set_wants_layer: extern "C" fn(*mut c_void, *mut c_void, i8) =
            std::mem::transmute(objc_msgSend as *const ());
        let get_layer: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        let ns_str: extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let call_void: extern "C" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        let call_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
            std::mem::transmute(objc_msgSend as *const ());
        let set_rect: extern "C" fn(*mut c_void, *mut c_void, CGRect) =
            std::mem::transmute(objc_msgSend as *const ());
        let set_f64: extern "C" fn(*mut c_void, *mut c_void, f64) =
            std::mem::transmute(objc_msgSend as *const ());
        let count_fn: extern "C" fn(*mut c_void, *mut c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const ());
        let obj_at: extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());

        let ca_tx = objc_getClass(c"CATransaction".as_ptr());
        if !ca_tx.is_null() {
            call_void(ca_tx, sel_registerName(c"begin".as_ptr()));
            call_bool(ca_tx, sel_registerName(c"setDisableActions:".as_ptr()), 1);
        }
        let sel_wants = sel_registerName(c"setWantsLayer:".as_ptr());
        set_wants_layer(ns_view, sel_wants, 1);
        let set_isize: extern "C" fn(*mut c_void, *mut c_void, isize) =
            std::mem::transmute(objc_msgSend as *const ());
        set_isize(
            ns_view,
            sel_registerName(c"setLayerContentsRedrawPolicy:".as_ptr()),
            0, // NSViewLayerContentsRedrawNever: keep IOSurface layer.contents across resizes
        );
        let sel_layer = sel_registerName(c"layer".as_ptr());
        let layer = get_layer(ns_view, sel_layer);
        if !layer.is_null() {
            if clear_sublayers {
                let sel_sub = sel_registerName(c"setSublayers:".as_ptr());
                set_ptr(layer, sel_sub, std::ptr::null_mut());
            }
            let ns_string_cls = objc_getClass(c"NSString".as_ptr());
            if !ns_string_cls.is_null() {
                let sel_utf8 = sel_registerName(c"stringWithUTF8String:".as_ptr());
                let gravity = ns_str(ns_string_cls, sel_utf8, c"resizeAspect".as_ptr());
                if !gravity.is_null() {
                    set_ptr(
                        layer,
                        sel_registerName(c"setContentsGravity:".as_ptr()),
                        gravity,
                    );
                }
            }
            let black_col = CGColorCreateGenericRGB(0.0, 0.0, 0.0, 1.0);
            if !black_col.is_null() {
                set_ptr(
                    layer,
                    sel_registerName(c"setBackgroundColor:".as_ptr()),
                    black_col,
                );
                CFRelease(black_col);
            }
            let sel_contents = sel_registerName(c"setContents:".as_ptr());
            set_ptr(layer, sel_contents, surface);

            // Ensure sublayers[0] = pinch marker, sublayers[1] = APK install overlay.
            let sublayers = get_layer(layer, sel_registerName(c"sublayers".as_ptr()));
            let mut sub_count = if sublayers.is_null() {
                0
            } else {
                count_fn(sublayers, sel_registerName(c"count".as_ptr()))
            };
            if sub_count < 2 && (pinch_marker.is_some() || install_overlay.is_some()) {
                if sub_count > 0 {
                    set_ptr(
                        layer,
                        sel_registerName(c"setSublayers:".as_ptr()),
                        std::ptr::null_mut(),
                    );
                }
                let ca_layer_cls = objc_getClass(c"CALayer".as_ptr());
                let ca_text_cls = objc_getClass(c"CATextLayer".as_ptr());
                if !ca_layer_cls.is_null() && !ca_text_cls.is_null() {
                    let m = get_layer(ca_layer_cls, sel_registerName(c"layer".as_ptr()));
                    if !m.is_null() {
                        let r = 11.0;
                        set_f64(m, sel_registerName(c"setCornerRadius:".as_ptr()), r);
                        set_f64(m, sel_registerName(c"setBorderWidth:".as_ptr()), 2.5);
                        let border_col = CGColorCreateGenericRGB(0.0, 0.9, 1.0, 0.95);
                        if !border_col.is_null() {
                            set_ptr(m, sel_registerName(c"setBorderColor:".as_ptr()), border_col);
                            CFRelease(border_col);
                        }
                        let bg_col = CGColorCreateGenericRGB(0.0, 0.9, 1.0, 0.25);
                        if !bg_col.is_null() {
                            set_ptr(m, sel_registerName(c"setBackgroundColor:".as_ptr()), bg_col);
                            CFRelease(bg_col);
                        }
                        call_bool(m, sel_registerName(c"setHidden:".as_ptr()), 1);
                        set_ptr(layer, sel_registerName(c"addSublayer:".as_ptr()), m);
                    }
                    let ov = get_layer(ca_layer_cls, sel_registerName(c"layer".as_ptr()));
                    if !ov.is_null() {
                        set_f64(ov, sel_registerName(c"setCornerRadius:".as_ptr()), 12.0);
                        set_f64(ov, sel_registerName(c"setBorderWidth:".as_ptr()), 1.5);
                        let bg = CGColorCreateGenericRGB(0.08, 0.09, 0.12, 0.92);
                        if !bg.is_null() {
                            set_ptr(ov, sel_registerName(c"setBackgroundColor:".as_ptr()), bg);
                            CFRelease(bg);
                        }
                        let txt = get_layer(ca_text_cls, sel_registerName(c"layer".as_ptr()));
                        if !txt.is_null() {
                            set_f64(txt, sel_registerName(c"setFontSize:".as_ptr()), 13.0);
                            set_f64(
                                txt,
                                sel_registerName(c"setContentsScale:".as_ptr()),
                                win.scale_factor(),
                            );
                            if !ns_string_cls.is_null() {
                                let align = ns_str(
                                    ns_string_cls,
                                    sel_registerName(c"stringWithUTF8String:".as_ptr()),
                                    c"center".as_ptr(),
                                );
                                if !align.is_null() {
                                    set_ptr(
                                        txt,
                                        sel_registerName(c"setAlignmentMode:".as_ptr()),
                                        align,
                                    );
                                }
                            }
                            set_ptr(ov, sel_registerName(c"addSublayer:".as_ptr()), txt);
                        }
                        let track = get_layer(ca_layer_cls, sel_registerName(c"layer".as_ptr()));
                        if !track.is_null() {
                            set_f64(track, sel_registerName(c"setCornerRadius:".as_ptr()), 3.0);
                            let tc = CGColorCreateGenericRGB(1.0, 1.0, 1.0, 0.16);
                            if !tc.is_null() {
                                set_ptr(
                                    track,
                                    sel_registerName(c"setBackgroundColor:".as_ptr()),
                                    tc,
                                );
                                CFRelease(tc);
                            }
                            set_ptr(ov, sel_registerName(c"addSublayer:".as_ptr()), track);
                        }
                        let fill = get_layer(ca_layer_cls, sel_registerName(c"layer".as_ptr()));
                        if !fill.is_null() {
                            set_f64(fill, sel_registerName(c"setCornerRadius:".as_ptr()), 3.0);
                            set_ptr(ov, sel_registerName(c"addSublayer:".as_ptr()), fill);
                        }
                        call_bool(ov, sel_registerName(c"setHidden:".as_ptr()), 1);
                        set_ptr(layer, sel_registerName(c"addSublayer:".as_ptr()), ov);
                    }
                    sub_count = 2;
                }
            }
            if sub_count >= 2 {
                let subs = get_layer(layer, sel_registerName(c"sublayers".as_ptr()));
                let marker_layer = obj_at(subs, sel_registerName(c"objectAtIndex:".as_ptr()), 0);
                if let Some((nx, ny)) = pinch_marker {
                    call_bool(marker_layer, sel_registerName(c"setHidden:".as_ptr()), 0);
                    let r = 11.0;
                    set_rect(
                        marker_layer,
                        sel_registerName(c"setFrame:".as_ptr()),
                        CGRect {
                            origin: CGPoint {
                                x: ox + nx * rw - r,
                                y: oy + ny * rh - r,
                            },
                            size: CGSize {
                                width: r * 2.0,
                                height: r * 2.0,
                            },
                        },
                    );
                } else {
                    call_bool(marker_layer, sel_registerName(c"setHidden:".as_ptr()), 1);
                }

                let ov_layer = obj_at(subs, sel_registerName(c"objectAtIndex:".as_ptr()), 1);
                if let Some(ov_state) = install_overlay {
                    call_bool(ov_layer, sel_registerName(c"setHidden:".as_ptr()), 0);
                    let pw = 290.0_f64.min((view_w - 24.0).max(160.0));
                    let ph = 54.0;
                    let px = (view_w - pw) * 0.5;
                    let py = 28.0;
                    set_rect(
                        ov_layer,
                        sel_registerName(c"setFrame:".as_ptr()),
                        CGRect {
                            origin: CGPoint { x: px, y: py },
                            size: CGSize {
                                width: pw,
                                height: ph,
                            },
                        },
                    );
                    let (label, (r, g, b), bar_x, bar_w) = match ov_state {
                        InstallOverlay::Installing { label, phase } => {
                            let track_w = pw - 32.0;
                            let bw = 84.0_f64.min(track_w * 0.4);
                            let t = if *phase < 0.5 {
                                *phase * 2.0
                            } else {
                                (1.0 - *phase) * 2.0
                            };
                            (
                                label.as_str(),
                                (0.0, 0.9, 1.0),
                                16.0 + t * (track_w - bw),
                                bw,
                            )
                        }
                        InstallOverlay::Success { label } => {
                            (label.as_str(), (0.13, 0.77, 0.37), 16.0, pw - 32.0)
                        }
                        InstallOverlay::Error { label } => {
                            (label.as_str(), (0.94, 0.27, 0.27), 16.0, pw - 32.0)
                        }
                    };
                    let bcol = CGColorCreateGenericRGB(r, g, b, 0.9);
                    if !bcol.is_null() {
                        set_ptr(
                            ov_layer,
                            sel_registerName(c"setBorderColor:".as_ptr()),
                            bcol,
                        );
                        CFRelease(bcol);
                    }
                    let ov_subs = get_layer(ov_layer, sel_registerName(c"sublayers".as_ptr()));
                    if !ov_subs.is_null()
                        && count_fn(ov_subs, sel_registerName(c"count".as_ptr())) >= 3
                    {
                        let txt = obj_at(ov_subs, sel_registerName(c"objectAtIndex:".as_ptr()), 0);
                        let track =
                            obj_at(ov_subs, sel_registerName(c"objectAtIndex:".as_ptr()), 1);
                        let fill = obj_at(ov_subs, sel_registerName(c"objectAtIndex:".as_ptr()), 2);
                        set_rect(
                            txt,
                            sel_registerName(c"setFrame:".as_ptr()),
                            CGRect {
                                origin: CGPoint { x: 12.0, y: 24.0 },
                                size: CGSize {
                                    width: pw - 24.0,
                                    height: 20.0,
                                },
                            },
                        );
                        if !ns_string_cls.is_null() {
                            if let Ok(c_lbl) = std::ffi::CString::new(label) {
                                let s_obj = ns_str(
                                    ns_string_cls,
                                    sel_registerName(c"stringWithUTF8String:".as_ptr()),
                                    c_lbl.as_ptr(),
                                );
                                if !s_obj.is_null() {
                                    set_ptr(txt, sel_registerName(c"setString:".as_ptr()), s_obj);
                                }
                            }
                        }
                        set_rect(
                            track,
                            sel_registerName(c"setFrame:".as_ptr()),
                            CGRect {
                                origin: CGPoint { x: 16.0, y: 12.0 },
                                size: CGSize {
                                    width: pw - 32.0,
                                    height: 6.0,
                                },
                            },
                        );
                        set_rect(
                            fill,
                            sel_registerName(c"setFrame:".as_ptr()),
                            CGRect {
                                origin: CGPoint { x: bar_x, y: 12.0 },
                                size: CGSize {
                                    width: bar_w,
                                    height: 6.0,
                                },
                            },
                        );
                        let fcol = CGColorCreateGenericRGB(r, g, b, 1.0);
                        if !fcol.is_null() {
                            set_ptr(
                                fill,
                                sel_registerName(c"setBackgroundColor:".as_ptr()),
                                fcol,
                            );
                            CFRelease(fcol);
                        }
                    }
                } else {
                    call_bool(ov_layer, sel_registerName(c"setHidden:".as_ptr()), 1);
                }
            }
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

pub fn matches_shortcut(code: KeyCode, name: &str) -> bool {
    match name.trim().to_ascii_uppercase().as_str() {
        "A" => code == KeyCode::KeyA,
        "B" => code == KeyCode::KeyB,
        "C" => code == KeyCode::KeyC,
        "D" => code == KeyCode::KeyD,
        "E" => code == KeyCode::KeyE,
        "F" => code == KeyCode::KeyF,
        "G" => code == KeyCode::KeyG,
        "H" => code == KeyCode::KeyH,
        "I" => code == KeyCode::KeyI,
        "J" => code == KeyCode::KeyJ,
        "K" => code == KeyCode::KeyK,
        "L" => code == KeyCode::KeyL,
        "M" => code == KeyCode::KeyM,
        "N" => code == KeyCode::KeyN,
        "O" => code == KeyCode::KeyO,
        "P" => code == KeyCode::KeyP,
        "Q" => code == KeyCode::KeyQ,
        "R" => code == KeyCode::KeyR,
        "S" => code == KeyCode::KeyS,
        "T" => code == KeyCode::KeyT,
        "U" => code == KeyCode::KeyU,
        "V" => code == KeyCode::KeyV,
        "W" => code == KeyCode::KeyW,
        "X" => code == KeyCode::KeyX,
        "Y" => code == KeyCode::KeyY,
        "Z" => code == KeyCode::KeyZ,
        "UP" => code == KeyCode::ArrowUp,
        "DOWN" => code == KeyCode::ArrowDown,
        "LEFT" => code == KeyCode::ArrowLeft,
        "RIGHT" => code == KeyCode::ArrowRight,
        _ => false,
    }
}

#[cfg(not(target_os = "macos"))]
struct WinToolbar {
    proxy: EventLoopProxy<UserEvent>,
    icons: Vec<(svg_icons::IconId, Vec<u8>)>,
    hovered: Option<usize>,
    pressed: Option<usize>,
    power_seq: Arc<std::sync::atomic::AtomicU64>,
    power_long_fired: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(not(target_os = "macos"))]
impl WinToolbar {
    const BTN_COUNT: usize = 8;
    const BTN_SIZE: usize = 30;
    const GAP: usize = 4;
    const PAD_X: usize = 8;
    const TOP_Y: usize = 8;
    const ICON_SZ: usize = 18;

    fn new(proxy: EventLoopProxy<UserEvent>) -> Self {
        let ids = [
            svg_icons::IconId::Power,
            svg_icons::IconId::VolumeUp,
            svg_icons::IconId::VolumeDown,
            svg_icons::IconId::RotateRight,
            svg_icons::IconId::Screenshot,
            svg_icons::IconId::Back,
            svg_icons::IconId::Home,
            svg_icons::IconId::Recents,
        ];
        let icons = ids
            .into_iter()
            .map(|id| (id, svg_icons::rasterize_icon_alpha(id, Self::ICON_SZ)))
            .collect();
        Self {
            proxy: proxy.clone(),
            icons,
            hovered: None,
            pressed: None,
            power_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            power_long_fired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn pill_rect(win_w: u32) -> (usize, usize, usize, usize) {
        let w =
            Self::PAD_X * 2 + Self::BTN_COUNT * Self::BTN_SIZE + (Self::BTN_COUNT - 1) * Self::GAP;
        let h = Self::BTN_SIZE + 6;
        let x = (win_w as usize).saturating_sub(w) / 2;
        (x, Self::TOP_Y, w, h)
    }

    fn hit_test(&self, px: f64, py: f64, win_w: u32) -> Option<usize> {
        let (rx, ry, rw, rh) = Self::pill_rect(win_w);
        if px < rx as f64 || py < ry as f64 || px >= (rx + rw) as f64 || py >= (ry + rh) as f64 {
            return None;
        }
        let rel_x = px as usize - rx;
        if rel_x < Self::PAD_X {
            return None;
        }
        let idx = (rel_x - Self::PAD_X) / (Self::BTN_SIZE + Self::GAP);
        let in_btn = (rel_x - Self::PAD_X) % (Self::BTN_SIZE + Self::GAP);
        if idx < Self::BTN_COUNT && in_btn < Self::BTN_SIZE {
            Some(idx)
        } else {
            None
        }
    }

    fn on_cursor_move(&mut self, px: f64, py: f64, win_w: u32) -> bool {
        let next = self.hit_test(px, py, win_w);
        let changed = next != self.hovered;
        self.hovered = next;
        changed || next.is_some()
    }

    fn on_mouse(&mut self, px: f64, py: f64, win_w: u32, is_down: bool) -> bool {
        let hit = self.hit_test(px, py, win_w);
        if is_down {
            let Some(idx) = hit else {
                return false;
            };
            self.pressed = Some(idx);
            if idx == 0 {
                let seq = self
                    .power_seq
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    + 1;
                self.power_long_fired
                    .store(false, std::sync::atomic::Ordering::Release);
                let seq_ref = self.power_seq.clone();
                let fired_ref = self.power_long_fired.clone();
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(550));
                    if seq_ref.load(std::sync::atomic::Ordering::Acquire) == seq {
                        fired_ref.store(true, std::sync::atomic::Ordering::Release);
                        let _ = proxy.send_event(UserEvent::PowerLongPress);
                    }
                });
            }
            return true;
        }

        let Some(was_pressed) = self.pressed.take() else {
            return false;
        };
        if was_pressed == 0 {
            self.power_seq
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            if !self
                .power_long_fired
                .swap(false, std::sync::atomic::Ordering::AcqRel)
                && hit == Some(0)
            {
                let _ = self.proxy.send_event(UserEvent::Power);
            }
            return true;
        }
        if hit == Some(was_pressed) {
            let ev = match was_pressed {
                1 => UserEvent::KeyTap(115),
                2 => UserEvent::KeyTap(114),
                3 => UserEvent::Rotate(true),
                4 => UserEvent::Screenshot,
                5 => UserEvent::KeyTap(158),
                6 => UserEvent::KeyTap(172),
                7 => UserEvent::Recents,
                _ => return true,
            };
            let _ = self.proxy.send_event(ev);
        }
        true
    }

    fn draw(&self, buf: &mut [u32], dst_w: usize, dst_h: usize) {
        let (rx, ry, rw, rh) = Self::pill_rect(dst_w as u32);
        if rx + rw > dst_w || ry + rh > dst_h {
            return;
        }
        // Semi-transparent dark pill background.
        for y in ry..ry + rh {
            let row = &mut buf[y * dst_w + rx..y * dst_w + rx + rw];
            for px in row.iter_mut() {
                let r = ((*px >> 16) & 0xff) / 4 + 22;
                let g = ((*px >> 8) & 0xff) / 4 + 24;
                let b = (*px & 0xff) / 4 + 28;
                *px = (r << 16) | (g << 8) | b;
            }
        }
        for (i, (_id, mask)) in self.icons.iter().enumerate() {
            let bx = rx + Self::PAD_X + i * (Self::BTN_SIZE + Self::GAP);
            let by = ry + 3;
            if self.pressed == Some(i) || self.hovered == Some(i) {
                let bg = if self.pressed == Some(i) {
                    0x004c_566a
                } else {
                    0x0034_3a46
                };
                for y in by..by + Self::BTN_SIZE {
                    buf[y * dst_w + bx..y * dst_w + bx + Self::BTN_SIZE].fill(bg);
                }
            }
            let ix = bx + (Self::BTN_SIZE - Self::ICON_SZ) / 2;
            let iy = by + (Self::BTN_SIZE - Self::ICON_SZ) / 2;
            for sy in 0..Self::ICON_SZ {
                for sx in 0..Self::ICON_SZ {
                    let a = u32::from(mask[sy * Self::ICON_SZ + sx]);
                    if a == 0 {
                        continue;
                    }
                    let dst = &mut buf[(iy + sy) * dst_w + (ix + sx)];
                    let dr = (*dst >> 16) & 0xff;
                    let dg = (*dst >> 8) & 0xff;
                    let db = *dst & 0xff;
                    let nr = (dr * (255 - a) + 235 * a) / 255;
                    let ng = (dg * (255 - a) + 240 * a) / 255;
                    let nb = (db * (255 - a) + 248 * a) / 255;
                    *dst = (nr << 16) | (ng << 8) | nb;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_rect_letterbox_and_pillarbox() {
        // Portrait 1080x1920 in 1000x1000 square -> pillarboxed (height=1000, width=562, ox=219)
        let (ox, oy, rw, rh) = aspect_rect(1000, 1000, 1080, 1920);
        assert_eq!((ox, oy, rw, rh), (219, 0, 562, 1000));

        // Landscape 1920x1080 in 1000x1000 square -> letterboxed (width=1000, height=562, oy=219)
        let (ox, oy, rw, rh) = aspect_rect(1000, 1000, 1920, 1080);
        assert_eq!((ox, oy, rw, rh), (0, 219, 1000, 562));

        // Exact fit
        assert_eq!(aspect_rect(540, 960, 1080, 1920), (0, 0, 540, 960));
    }

    #[test]
    fn cursor_mapping_clamps_inside_letterbox() {
        // 1000x1000 window, 1080x1920 guest -> active rect x=[219..781), y=[0..1000)
        assert_eq!(
            map_cursor_to_guest(100.0, 500.0, 1000, 1000, 1080, 1920),
            (0, 16383)
        );
        assert_eq!(
            map_cursor_to_guest(900.0, 500.0, 1000, 1000, 1080, 1920),
            (32767, 16383)
        );
    }

    #[test]
    fn emulator_settings_parse_and_serialize_roundtrip() {
        let s = EmulatorSettings {
            gpu: "software".to_string(),
            display: "720x1280".to_string(),
            scale: 0.75,
            cpus: 2,
            ram: "4G".to_string(),
            mic: true,
            toolbar_side: "left".to_string(),
            toolbar_visible: false,
            ..EmulatorSettings::default()
        };
        let parsed = EmulatorSettings::parse(&s.serialize());
        assert_eq!(parsed, s);

        let fallback = EmulatorSettings::parse("gpu=invalid\nscale=999\ncpus=0\n");
        assert_eq!(fallback, EmulatorSettings::default());
    }

    #[test]
    fn shortcut_and_key_mapping_table_covers_defaults() {
        assert_eq!(map_keycode(KeyCode::KeyA), Some(30));
        assert_eq!(map_keycode(KeyCode::Escape), Some(1));
        assert_eq!(map_keycode(KeyCode::Space), Some(57));
        let sc = ShortcutConfig::default();
        assert!(matches_shortcut(KeyCode::KeyP, &sc.power));
        assert!(matches_shortcut(KeyCode::ArrowUp, &sc.vol_up));
        assert!(matches_shortcut(KeyCode::ArrowDown, &sc.vol_down));
        assert!(matches_shortcut(KeyCode::ArrowLeft, &sc.rotate_left));
        assert!(matches_shortcut(KeyCode::ArrowRight, &sc.rotate_right));
        assert!(matches_shortcut(KeyCode::KeyS, &sc.screenshot));
        assert!(matches_shortcut(KeyCode::KeyH, &sc.home));
        assert!(matches_shortcut(KeyCode::KeyB, &sc.back));
        assert!(matches_shortcut(KeyCode::KeyO, &sc.recents));
        assert!(matches_shortcut(KeyCode::KeyV, &sc.paste));
        assert!(matches_shortcut(KeyCode::KeyF, &sc.fullscreen));
        assert!(matches_shortcut(KeyCode::KeyT, &sc.toggle_toolbar));
    }
}
