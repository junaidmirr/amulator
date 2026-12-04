//! Native macOS AppKit floating emulator toolbar & settings panel (windowed mode only).

use std::ffi::{c_char, c_void, CString};
use std::sync::{Mutex, OnceLock};

use winit::event_loop::EventLoopProxy;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::{EmulatorSettings, UserEvent};

const NS_WINDOW_STYLE_TITLED: usize = 1 << 0;
const NS_WINDOW_STYLE_CLOSABLE: usize = 1 << 1;
const NS_WINDOW_STYLE_BORDERLESS: usize = 0;
const NS_WINDOW_STYLE_FULLSCREEN: usize = 1 << 14;
const NS_BACKING_STORE_BUFFERED: usize = 2;
const NS_WINDOW_ABOVE: isize = 1;
const NS_BUTTON_SWITCH: usize = 3; // NSButtonTypeSwitch (checkbox)

const TOOLBAR_W: f64 = 46.0;
const BTN_SIZE: f64 = 34.0;
const BTN_GAP: f64 = 4.0;
const PAD: f64 = 6.0;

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

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayPixelsHigh(display: u32) -> usize;
    fn CGColorCreateGenericRGB(r: f64, g: f64, b: f64, a: f64) -> *mut c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *mut c_void);
}

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn objc_allocateClassPair(
        superclass: *mut c_void,
        name: *const c_char,
        extra_bytes: usize,
    ) -> *mut c_void;
    fn objc_registerClassPair(cls: *mut c_void);
    fn class_addMethod(
        cls: *mut c_void,
        name: *mut c_void,
        imp: *const c_void,
        types: *const c_char,
    ) -> i8;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_msgSend();
}

struct UiShared {
    proxy: EventLoopProxy<UserEvent>,
    muted: bool,
    power_long_fired: bool,
    mute_btn: usize,
    settings_win: usize,
    gpu_popup: usize,
    res_popup: usize,
    scale_popup: usize,
    cpu_popup: usize,
    ram_popup: usize,
    mic_check: usize,
    apply_btn: usize,
    restart_btn: usize,
    orig_settings: EmulatorSettings,
}

static UI_STATE: OnceLock<Mutex<Option<UiShared>>> = OnceLock::new();

fn ui_state() -> &'static Mutex<Option<UiShared>> {
    UI_STATE.get_or_init(|| Mutex::new(None))
}

/// Objective-C target action handler (`onToolbarAction:`) invoked on the main thread.
extern "C" fn on_toolbar_action(_this: *mut c_void, _sel: *mut c_void, sender: *mut c_void) {
    if sender.is_null() {
        return;
    }
    // SAFETY: `sender` is a valid `NSButton` whose `tag` returns `NSInteger`.
    let tag: isize = unsafe {
        let get_tag: extern "C" fn(*mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const ());
        get_tag(sender, sel_registerName(c"tag".as_ptr()))
    };

    let mut guard = ui_state().lock().unwrap();
    let Some(ref mut st) = *guard else {
        return;
    };
    match tag {
        1 => {
            // NSEventType: 1 = LeftMouseDown, 2 = LeftMouseUp, 16 = Periodic (held >= 0.55s)
            let ev_type = unsafe { current_event_type() };
            match ev_type {
                1 => {
                    st.power_long_fired = false;
                }
                16 => {
                    if !st.power_long_fired {
                        st.power_long_fired = true;
                        let _ = st.proxy.send_event(UserEvent::PowerLongPress);
                    }
                }
                _ => {
                    if !st.power_long_fired {
                        let _ = st.proxy.send_event(UserEvent::Power);
                    }
                    st.power_long_fired = false;
                }
            }
        }
        2 => {
            st.muted = !st.muted;
            let label = if st.muted { "🔇" } else { "🔊" };
            // SAFETY: `mute_btn` is a live `NSButton*` on the main thread.
            unsafe { set_button_title(st.mute_btn as *mut c_void, label) };
            let _ = st.proxy.send_event(UserEvent::ToggleMute);
        }
        3 => {
            let _ = st.proxy.send_event(UserEvent::KeyTap(115)); // KEY_VOLUMEUP
        }
        4 => {
            let _ = st.proxy.send_event(UserEvent::KeyTap(114)); // KEY_VOLUMEDOWN
        }
        5 => {
            let _ = st.proxy.send_event(UserEvent::Rotate(false));
        }
        6 => {
            let _ = st.proxy.send_event(UserEvent::Rotate(true));
        }
        7 => {
            let _ = st.proxy.send_event(UserEvent::KeyTap(158)); // KEY_BACK
        }
        8 => {
            let _ = st.proxy.send_event(UserEvent::KeyTap(172)); // KEY_HOMEPAGE
        }
        9 => {
            let _ = st.proxy.send_event(UserEvent::Recents);
        }
        10 => {
            let _ = st.proxy.send_event(UserEvent::PasteClipboard);
        }
        11 => {
            // Toggle settings panel visibility.
            sync_settings_buttons(st);
            let win = st.settings_win as *mut c_void;
            if !win.is_null() {
                // SAFETY: `settings_win` is a valid `NSPanel*` on the main thread.
                unsafe {
                    let is_vis: extern "C" fn(*mut c_void, *mut c_void) -> i8 =
                        std::mem::transmute(objc_msgSend as *const ());
                    let call_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                        std::mem::transmute(objc_msgSend as *const ());
                    if is_vis(win, sel_registerName(c"isVisible".as_ptr())) != 0 {
                        call_ptr(
                            win,
                            sel_registerName(c"orderOut:".as_ptr()),
                            std::ptr::null_mut(),
                        );
                    } else {
                        call_ptr(
                            win,
                            sel_registerName(c"makeKeyAndOrderFront:".as_ptr()),
                            std::ptr::null_mut(),
                        );
                    }
                }
            }
        }
        12 | 14 => {
            let new_settings = read_settings_from_controls(st);
            let swin = st.settings_win as *mut c_void;
            if !swin.is_null() {
                // SAFETY: `swin` is a valid `NSPanel*`.
                unsafe {
                    let call_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                        std::mem::transmute(objc_msgSend as *const ());
                    call_ptr(
                        swin,
                        sel_registerName(c"orderOut:".as_ptr()),
                        std::ptr::null_mut(),
                    );
                }
            }
            if tag != 14 {
                st.orig_settings = new_settings.clone();
                sync_settings_buttons(st);
            }
            let ev = if tag == 14 {
                UserEvent::SaveAndRestart(new_settings)
            } else {
                UserEvent::ApplySettings(new_settings)
            };
            let _ = st.proxy.send_event(ev);
        }
        13 => {
            let _ = st.proxy.send_event(UserEvent::ToggleFullscreen);
        }
        15 => {
            sync_settings_buttons(st);
        }
        16 => {
            let _ = st.proxy.send_event(UserEvent::Screenshot);
        }
        17 => {
            let _ = st.proxy.send_event(UserEvent::KeyTap(139)); // KEY_MENU
        }
        18 => {
            let cur = st.orig_settings.scale;
            let next = if cur < 0.65 {
                0.75
            } else if cur < 0.9 {
                1.0
            } else {
                0.5
            };
            st.orig_settings.scale = next;
            let _ = st.proxy.send_event(UserEvent::Zoom(next));
        }
        19 => {
            let _ = st.proxy.send_event(UserEvent::DockToolbar);
        }
        20 => {
            let _ = st.proxy.send_event(UserEvent::SaveSnapshot);
        }
        21 => {
            let _ = st.proxy.send_event(UserEvent::CopyDiagnostics);
        }
        _ => {}
    }
}

fn sync_settings_buttons(st: &UiShared) {
    let cur = read_settings_from_controls(st);
    let orig = &st.orig_settings;
    let scale_changed = (cur.scale - orig.scale).abs() > 0.01;
    let restart_changed = cur.gpu != orig.gpu
        || cur.display != orig.display
        || cur.cpus != orig.cpus
        || cur.ram != orig.ram
        || cur.mic != orig.mic;
    // SAFETY: `apply_btn` and `restart_btn` are live `NSButton*` views on the main thread.
    unsafe {
        set_hidden(st.apply_btn as *mut c_void, !scale_changed || restart_changed);
        set_hidden(st.restart_btn as *mut c_void, !restart_changed);
    }
}

fn read_settings_from_controls(st: &UiShared) -> EmulatorSettings {
    // SAFETY: popup/checkbox pointers are live AppKit controls on the main thread.
    unsafe {
        let gpu_idx = popup_index(st.gpu_popup as *mut c_void);
        let res_idx = popup_index(st.res_popup as *mut c_void);
        let scale_idx = popup_index(st.scale_popup as *mut c_void);
        let cpu_idx = popup_index(st.cpu_popup as *mut c_void);
        let ram_idx = popup_index(st.ram_popup as *mut c_void);
        let mic_on = checkbox_state(st.mic_check as *mut c_void) != 0;

        let gpu = if gpu_idx == 1 { "software" } else { "virgl" };
        let display = match res_idx {
            0 => "1080x1920",
            1 => "720x1280",
            2 => "1920x1080",
            3 => "1280x768",
            4 => "1280x720",
            _ => st.orig_settings.display.as_str(),
        };
        let scale = match scale_idx {
            1 => 0.75,
            2 => 1.0,
            _ => 0.5,
        };
        let cpus = match cpu_idx {
            0 => 2,
            2 => 6,
            3 => 8,
            _ => 4,
        };
        let ram = match ram_idx {
            0 => "2G",
            2 => "6G",
            3 => "8G",
            _ => "4G",
        };
        EmulatorSettings {
            gpu: gpu.to_string(),
            display: display.to_string(),
            scale,
            cpus,
            ram: ram.to_string(),
            mic: mic_on,
            ..st.orig_settings.clone()
        }
    }
}

pub(crate) struct MacToolbar {
    toolbar_win: *mut c_void,
    settings_win: *mut c_void,
    height: f64,
    visible: bool,
    desired_visible: bool,
    side: String,
}

impl MacToolbar {
    pub(crate) fn set_visible(&mut self, v: bool) {
        self.desired_visible = v;
    }

    pub(crate) fn set_side(&mut self, side: &str) {
        self.side = side.to_string();
    }

    pub(crate) fn new(
        win: &Window,
        proxy: EventLoopProxy<UserEvent>,
        settings: &EmulatorSettings,
    ) -> Option<Self> {
        let parent_win = ns_window_from_winit(win)?;
        let items: &[(&str, &str, isize)] = &[
            ("⏻", "Power (click: sleep/wake, hold: power menu)", 1),
            ("🔊", "Mute / Unmute Audio", 2),
            ("＋", "Volume Up (Cmd+Up)", 3),
            ("－", "Volume Down (Cmd+Down)", 4),
            ("↺", "Rotate Left (Cmd+Left)", 5),
            ("↻", "Rotate Right (Cmd+Right)", 6),
            ("📷", "Screenshot (Cmd+S)", 16),
            ("◁", "Back (Cmd+B)", 7),
            ("○", "Home (Cmd+H)", 8),
            ("□", "Recents (Cmd+O)", 9),
            ("☰", "Menu", 17),
            ("📋", "Paste Clipboard (Cmd+V)", 10),
            ("🔍", "Cycle Zoom (50% / 75% / 100%)", 18),
            ("⛶", "Toggle Full Screen (Cmd+F)", 13),
            ("⇄", "Dock Toolbar Left / Right", 19),
            ("⚙", "More / Settings", 11),
        ];
        let tb_h =
            PAD * 2.0 + (items.len() as f64) * BTN_SIZE + ((items.len() - 1) as f64) * BTN_GAP;

        // SAFETY: All AppKit calls execute on the main thread; selectors and classes are standard macOS Cocoa APIs.
        unsafe {
            let target = create_target_instance();
            if target.is_null() {
                return None;
            }
            let action_sel = sel_registerName(c"onToolbarAction:".as_ptr());

            let tb_win = create_panel(
                CGRect {
                    origin: CGPoint { x: 100.0, y: 100.0 },
                    size: CGSize {
                        width: TOOLBAR_W,
                        height: tb_h,
                    },
                },
                NS_WINDOW_STYLE_BORDERLESS,
            );
            if tb_win.is_null() {
                return None;
            }
            style_dark_rounded_window(tb_win);
            let content = content_view(tb_win);
            let mut mute_btn_ptr = std::ptr::null_mut();

            for (idx, &(title, tip, tag)) in items.iter().enumerate() {
                let y = tb_h - PAD - BTN_SIZE - (idx as f64) * (BTN_SIZE + BTN_GAP);
                let btn = make_button(
                    CGRect {
                        origin: CGPoint { x: PAD, y },
                        size: CGSize {
                            width: BTN_SIZE,
                            height: BTN_SIZE,
                        },
                    },
                    title,
                    tip,
                    tag,
                    target,
                    action_sel,
                );
                if !btn.is_null() {
                    add_subview(content, btn);
                    if tag == 1 {
                        // Fire LeftMouseDown (1<<1), LeftMouseUp (1<<2), and Periodic (1<<16) after 0.55s hold.
                        let set_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
                            std::mem::transmute(objc_msgSend as *const ());
                        let set_delay: extern "C" fn(*mut c_void, *mut c_void, f32, f32) =
                            std::mem::transmute(objc_msgSend as *const ());
                        let send_on: extern "C" fn(*mut c_void, *mut c_void, usize) =
                            std::mem::transmute(objc_msgSend as *const ());
                        set_bool(btn, sel_registerName(c"setContinuous:".as_ptr()), 1);
                        set_delay(
                            btn,
                            sel_registerName(c"setPeriodicDelay:interval:".as_ptr()),
                            0.55,
                            60.0,
                        );
                        send_on(
                            btn,
                            sel_registerName(c"sendActionOn:".as_ptr()),
                            (1 << 1) | (1 << 2) | (1 << 16),
                        );
                    }
                    if tag == 2 {
                        mute_btn_ptr = btn;
                    }
                }
            }

            let (
                settings_win,
                gpu_popup,
                res_popup,
                scale_popup,
                cpu_popup,
                ram_popup,
                mic_check,
                apply_btn,
                restart_btn,
            ) = build_settings_panel(settings, target, action_sel);

            *ui_state().lock().unwrap() = Some(UiShared {
                proxy,
                muted: false,
                power_long_fired: false,
                mute_btn: mute_btn_ptr as usize,
                settings_win: settings_win as usize,
                gpu_popup: gpu_popup as usize,
                res_popup: res_popup as usize,
                scale_popup: scale_popup as usize,
                cpu_popup: cpu_popup as usize,
                ram_popup: ram_popup as usize,
                mic_check: mic_check as usize,
                apply_btn: apply_btn as usize,
                restart_btn: restart_btn as usize,
                orig_settings: settings.clone(),
            });

            let mut tb = Self {
                toolbar_win: tb_win,
                settings_win,
                height: tb_h,
                visible: false,
                desired_visible: settings.toolbar_visible,
                side: settings.toolbar_side.clone(),
            };
            let _ = parent_win;
            tb.sync_to_window(win);
            Some(tb)
        }
    }

    pub(crate) fn sync_to_window(&mut self, win: &Window) {
        let Some(parent_win) = ns_window_from_winit(win) else {
            return;
        };
        let is_fs = win.fullscreen().is_some() || is_nswindow_fullscreen(parent_win);
        // SAFETY: `toolbar_win`, `settings_win`, and `parent_win` are valid `NSWindow*` on the main thread.
        unsafe {
            let call_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            let add_child: extern "C" fn(*mut c_void, *mut c_void, *mut c_void, isize) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_frame: extern "C" fn(*mut c_void, *mut c_void, CGRect, i8) =
                std::mem::transmute(objc_msgSend as *const ());

            if is_fs || !self.desired_visible {
                if self.visible {
                    call_ptr(
                        parent_win,
                        sel_registerName(c"removeChildWindow:".as_ptr()),
                        self.toolbar_win,
                    );
                    call_ptr(
                        self.toolbar_win,
                        sel_registerName(c"orderOut:".as_ptr()),
                        std::ptr::null_mut(),
                    );
                    if !self.settings_win.is_null() && is_fs {
                        call_ptr(
                            self.settings_win,
                            sel_registerName(c"orderOut:".as_ptr()),
                            std::ptr::null_mut(),
                        );
                    }
                    self.visible = false;
                }
                return;
            }

            let scale = win.scale_factor();
            if let Ok(pos) = win.outer_position() {
                let size = win.outer_size();
                let lpos = pos.to_logical::<f64>(scale);
                let lsize = size.to_logical::<f64>(scale);
                let screen_h = CGDisplayPixelsHigh(CGMainDisplayID()) as f64;
                let tb_x = if self.side == "left" {
                    (lpos.x - TOOLBAR_W - 6.0).max(4.0)
                } else {
                    lpos.x + lsize.width + 6.0
                };
                let tb_y = (screen_h - lpos.y - self.height).max(40.0);
                set_frame(
                    self.toolbar_win,
                    sel_registerName(c"setFrame:display:".as_ptr()),
                    CGRect {
                        origin: CGPoint { x: tb_x, y: tb_y },
                        size: CGSize {
                            width: TOOLBAR_W,
                            height: self.height,
                        },
                    },
                    1,
                );
            }
            if !self.visible {
                add_child(
                    parent_win,
                    sel_registerName(c"addChildWindow:ordered:".as_ptr()),
                    self.toolbar_win,
                    NS_WINDOW_ABOVE,
                );
                self.visible = true;
            }
        }
    }
}

impl Drop for MacToolbar {
    fn drop(&mut self) {
        if let Ok(mut guard) = ui_state().lock() {
            *guard = None;
        }
        // SAFETY: `toolbar_win` and `settings_win` are `NSWindow*` owned by `MacToolbar`.
        unsafe {
            let call_void: extern "C" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            if !self.toolbar_win.is_null() {
                call_void(self.toolbar_win, sel_registerName(c"close".as_ptr()));
            }
            if !self.settings_win.is_null() {
                call_void(self.settings_win, sel_registerName(c"close".as_ptr()));
            }
        }
    }
}

fn ns_window_from_winit(win: &Window) -> Option<*mut c_void> {
    let handle = win.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    let ns_view = appkit.ns_view.as_ptr();
    // SAFETY: `ns_view` is a valid AppKit `NSView*`; `window` returns its parent `NSWindow*`.
    let ns_win = unsafe {
        let get_ptr: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        get_ptr(ns_view, sel_registerName(c"window".as_ptr()))
    };
    (!ns_win.is_null()).then_some(ns_win)
}

fn is_nswindow_fullscreen(ns_win: *mut c_void) -> bool {
    // SAFETY: `ns_win` is a valid `NSWindow*`.
    let mask: usize = unsafe {
        let get_usize: extern "C" fn(*mut c_void, *mut c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const ());
        get_usize(ns_win, sel_registerName(c"styleMask".as_ptr()))
    };
    (mask & NS_WINDOW_STYLE_FULLSCREEN) != 0
}

unsafe fn ns_string(s: &str) -> *mut c_void {
    let cls = objc_getClass(c"NSString".as_ptr());
    let Ok(cstr) = CString::new(s) else {
        return std::ptr::null_mut();
    };
    let fn_ptr: extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    fn_ptr(
        cls,
        sel_registerName(c"stringWithUTF8String:".as_ptr()),
        cstr.as_ptr(),
    )
}

unsafe fn create_target_instance() -> *mut c_void {
    let mut cls = objc_getClass(c"AmulatorToolbarTarget".as_ptr());
    if cls.is_null() {
        let ns_obj = objc_getClass(c"NSObject".as_ptr());
        cls = objc_allocateClassPair(ns_obj, c"AmulatorToolbarTarget".as_ptr(), 0);
        if !cls.is_null() {
            class_addMethod(
                cls,
                sel_registerName(c"onToolbarAction:".as_ptr()),
                on_toolbar_action as *const c_void,
                c"v@:@".as_ptr(),
            );
            objc_registerClassPair(cls);
        }
    }
    if cls.is_null() {
        return std::ptr::null_mut();
    }
    let call: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let alloc = call(cls, sel_registerName(c"alloc".as_ptr()));
    call(alloc, sel_registerName(c"init".as_ptr()))
}

unsafe fn create_panel(rect: CGRect, style: usize) -> *mut c_void {
    let cls = objc_getClass(c"NSPanel".as_ptr());
    let alloc_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let init_fn: extern "C" fn(*mut c_void, *mut c_void, CGRect, usize, usize, i8) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let obj = alloc_fn(cls, sel_registerName(c"alloc".as_ptr()));
    init_fn(
        obj,
        sel_registerName(c"initWithContentRect:styleMask:backing:defer:".as_ptr()),
        rect,
        style,
        NS_BACKING_STORE_BUFFERED,
        0,
    )
}

unsafe fn content_view(win: *mut c_void) -> *mut c_void {
    let get_ptr: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    get_ptr(win, sel_registerName(c"contentView".as_ptr()))
}

unsafe fn add_subview(parent: *mut c_void, child: *mut c_void) {
    let call_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    call_ptr(parent, sel_registerName(c"addSubview:".as_ptr()), child);
}

unsafe fn style_dark_rounded_window(win: *mut c_void) {
    let set_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    let get_ptr: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_f64: extern "C" fn(*mut c_void, *mut c_void, f64) =
        std::mem::transmute(objc_msgSend as *const ());

    set_bool(win, sel_registerName(c"setOpaque:".as_ptr()), 0);
    set_bool(win, sel_registerName(c"setReleasedWhenClosed:".as_ptr()), 0);
    let ns_color = objc_getClass(c"NSColor".as_ptr());
    let clear = get_ptr(ns_color, sel_registerName(c"clearColor".as_ptr()));
    set_ptr(
        win,
        sel_registerName(c"setBackgroundColor:".as_ptr()),
        clear,
    );

    let view = content_view(win);
    set_bool(view, sel_registerName(c"setWantsLayer:".as_ptr()), 1);
    let layer = get_ptr(view, sel_registerName(c"layer".as_ptr()));
    if !layer.is_null() {
        set_f64(layer, sel_registerName(c"setCornerRadius:".as_ptr()), 10.0);
        set_bool(layer, sel_registerName(c"setMasksToBounds:".as_ptr()), 1);
        let bg = CGColorCreateGenericRGB(0.12, 0.12, 0.14, 0.94);
        if !bg.is_null() {
            set_ptr(layer, sel_registerName(c"setBackgroundColor:".as_ptr()), bg);
            CFRelease(bg);
        }
    }
}

unsafe fn make_button(
    rect: CGRect,
    title: &str,
    tooltip: &str,
    tag: isize,
    target: *mut c_void,
    action: *mut c_void,
) -> *mut c_void {
    let cls = objc_getClass(c"NSButton".as_ptr());
    let alloc_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let init_fn: extern "C" fn(*mut c_void, *mut c_void, CGRect) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_isize: extern "C" fn(*mut c_void, *mut c_void, isize) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_usize: extern "C" fn(*mut c_void, *mut c_void, usize) =
        std::mem::transmute(objc_msgSend as *const ());

    let btn = init_fn(
        alloc_fn(cls, sel_registerName(c"alloc".as_ptr())),
        sel_registerName(c"initWithFrame:".as_ptr()),
        rect,
    );
    if btn.is_null() {
        return btn;
    }
    set_button_title(btn, title);
    set_ptr(
        btn,
        sel_registerName(c"setToolTip:".as_ptr()),
        ns_string(tooltip),
    );
    set_usize(btn, sel_registerName(c"setBezelStyle:".as_ptr()), 1); // NSRoundedBezelStyle
    set_isize(btn, sel_registerName(c"setTag:".as_ptr()), tag);
    set_ptr(btn, sel_registerName(c"setTarget:".as_ptr()), target);
    set_ptr(btn, sel_registerName(c"setAction:".as_ptr()), action);
    btn
}

unsafe fn set_button_title(btn: *mut c_void, title: &str) {
    let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    set_ptr(
        btn,
        sel_registerName(c"setTitle:".as_ptr()),
        ns_string(title),
    );
}

unsafe fn make_label(rect: CGRect, text: &str) -> *mut c_void {
    let cls = objc_getClass(c"NSTextField".as_ptr());
    let fn_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_rect: extern "C" fn(*mut c_void, *mut c_void, CGRect) =
        std::mem::transmute(objc_msgSend as *const ());
    let lbl = fn_ptr(
        cls,
        sel_registerName(c"labelWithString:".as_ptr()),
        ns_string(text),
    );
    if !lbl.is_null() {
        set_rect(lbl, sel_registerName(c"setFrame:".as_ptr()), rect);
    }
    lbl
}

unsafe fn make_popup(rect: CGRect, items: &[&str], selected: usize) -> *mut c_void {
    let cls = objc_getClass(c"NSPopUpButton".as_ptr());
    let alloc_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let init_fn: extern "C" fn(*mut c_void, *mut c_void, CGRect, i8) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_isize: extern "C" fn(*mut c_void, *mut c_void, isize) =
        std::mem::transmute(objc_msgSend as *const ());

    let pop = init_fn(
        alloc_fn(cls, sel_registerName(c"alloc".as_ptr())),
        sel_registerName(c"initWithFrame:pullsDown:".as_ptr()),
        rect,
        0,
    );
    if pop.is_null() {
        return pop;
    }
    for &item in items {
        set_ptr(
            pop,
            sel_registerName(c"addItemWithTitle:".as_ptr()),
            ns_string(item),
        );
    }
    set_isize(
        pop,
        sel_registerName(c"selectItemAtIndex:".as_ptr()),
        selected.min(items.len().saturating_sub(1)) as isize,
    );
    pop
}

unsafe fn popup_index(pop: *mut c_void) -> isize {
    let get_isize: extern "C" fn(*mut c_void, *mut c_void) -> isize =
        std::mem::transmute(objc_msgSend as *const ());
    get_isize(pop, sel_registerName(c"indexOfSelectedItem".as_ptr()))
}

unsafe fn checkbox_state(chk: *mut c_void) -> isize {
    let get_isize: extern "C" fn(*mut c_void, *mut c_void) -> isize =
        std::mem::transmute(objc_msgSend as *const ());
    get_isize(chk, sel_registerName(c"state".as_ptr()))
}

unsafe fn current_event_type() -> usize {
    let nsapp_cls = objc_getClass(c"NSApplication".as_ptr());
    let get_ptr: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let app = get_ptr(nsapp_cls, sel_registerName(c"sharedApplication".as_ptr()));
    if app.is_null() {
        return 0;
    }
    let ev = get_ptr(app, sel_registerName(c"currentEvent".as_ptr()));
    if ev.is_null() {
        return 0;
    }
    let get_usize: extern "C" fn(*mut c_void, *mut c_void) -> usize =
        std::mem::transmute(objc_msgSend as *const ());
    get_usize(ev, sel_registerName(c"type".as_ptr()))
}

unsafe fn set_hidden(view: *mut c_void, hidden: bool) {
    if view.is_null() {
        return;
    }
    let set_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
        std::mem::transmute(objc_msgSend as *const ());
    set_bool(view, sel_registerName(c"setHidden:".as_ptr()), i8::from(hidden));
}

unsafe fn wire_control_action(ctrl: *mut c_void, target: *mut c_void, action: *mut c_void, tag: isize) {
    if ctrl.is_null() {
        return;
    }
    let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_isize: extern "C" fn(*mut c_void, *mut c_void, isize) =
        std::mem::transmute(objc_msgSend as *const ());
    set_isize(ctrl, sel_registerName(c"setTag:".as_ptr()), tag);
    set_ptr(ctrl, sel_registerName(c"setTarget:".as_ptr()), target);
    set_ptr(ctrl, sel_registerName(c"setAction:".as_ptr()), action);
}

unsafe fn build_settings_panel(
    settings: &EmulatorSettings,
    target: *mut c_void,
    action_sel: *mut c_void,
) -> (
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
) {
    let panel = create_panel(
        CGRect {
            origin: CGPoint { x: 240.0, y: 240.0 },
            size: CGSize {
                width: 360.0,
                height: 410.0,
            },
        },
        NS_WINDOW_STYLE_TITLED | NS_WINDOW_STYLE_CLOSABLE,
    );
    if panel.is_null() {
        return (
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
    }
    let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_usize: extern "C" fn(*mut c_void, *mut c_void, usize) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_isize: extern "C" fn(*mut c_void, *mut c_void, isize) =
        std::mem::transmute(objc_msgSend as *const ());

    set_ptr(
        panel,
        sel_registerName(c"setTitle:".as_ptr()),
        ns_string("Amulator Settings"),
    );
    set_bool(
        panel,
        sel_registerName(c"setReleasedWhenClosed:".as_ptr()),
        0,
    );
    let view = content_view(panel);

    let rows: &[(&str, f64)] = &[
        ("Graphics *:", 256.0),
        ("Resolution *:", 222.0),
        ("Window Scale:", 188.0),
        ("vCPUs *:", 154.0),
        ("RAM *:", 120.0),
    ];
    for &(lbl, y) in rows {
        let l = make_label(
            CGRect {
                origin: CGPoint { x: 18.0, y },
                size: CGSize {
                    width: 112.0,
                    height: 20.0,
                },
            },
            lbl,
        );
        if !l.is_null() {
            add_subview(view, l);
        }
    }

    let gpu_sel = usize::from(settings.gpu == "software");
    let gpu_popup = make_popup(
        CGRect {
            origin: CGPoint { x: 136.0, y: 252.0 },
            size: CGSize {
                width: 204.0,
                height: 26.0,
            },
        },
        &["VirGL 3D (ANGLE Metal)", "Software 2D"],
        gpu_sel,
    );
    add_subview(view, gpu_popup);

    let mut res_items: Vec<&str> = vec![
        "1080x1920 (Phone Portrait)",
        "720x1280 (Compact Portrait)",
        "1920x1080 (Tablet Landscape)",
        "1280x768 (Compact Landscape)",
        "1280x720 (HD Landscape)",
    ];
    let res_sel = match settings.display.as_str() {
        "1080x1920" => 0,
        "720x1280" => 1,
        "1920x1080" => 2,
        "1280x768" => 3,
        "1280x720" => 4,
        custom => {
            res_items.push(custom);
            5
        }
    };
    let res_popup = make_popup(
        CGRect {
            origin: CGPoint { x: 136.0, y: 218.0 },
            size: CGSize {
                width: 204.0,
                height: 26.0,
            },
        },
        &res_items,
        res_sel,
    );
    add_subview(view, res_popup);

    let scale_sel = if (settings.scale - 0.75).abs() < 0.05 {
        1
    } else if settings.scale >= 0.95 {
        2
    } else {
        0
    };
    let scale_popup = make_popup(
        CGRect {
            origin: CGPoint { x: 136.0, y: 184.0 },
            size: CGSize {
                width: 204.0,
                height: 26.0,
            },
        },
        &["0.5x", "0.75x", "1.0x"],
        scale_sel,
    );
    add_subview(view, scale_popup);

    let cpu_sel = match settings.cpus {
        2 => 0,
        6 => 2,
        8 => 3,
        _ => 1,
    };
    let cpu_popup = make_popup(
        CGRect {
            origin: CGPoint { x: 136.0, y: 150.0 },
            size: CGSize {
                width: 204.0,
                height: 26.0,
            },
        },
        &["2 vCPUs", "4 vCPUs", "6 vCPUs", "8 vCPUs"],
        cpu_sel,
    );
    add_subview(view, cpu_popup);

    let ram_sel = match settings.ram.as_str() {
        "2G" => 0,
        "6G" => 2,
        "8G" => 3,
        _ => 1,
    };
    let ram_popup = make_popup(
        CGRect {
            origin: CGPoint { x: 136.0, y: 116.0 },
            size: CGSize {
                width: 204.0,
                height: 26.0,
            },
        },
        &["2G", "4G", "6G", "8G"],
        ram_sel,
    );
    add_subview(view, ram_popup);

    let mic_check = make_button(
        CGRect {
            origin: CGPoint { x: 136.0, y: 84.0 },
            size: CGSize {
                width: 204.0,
                height: 22.0,
            },
        },
        "Enable Host Mic * (--mic)",
        "Capture host microphone into guest AC97 mic-in",
        0,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    );
    if !mic_check.is_null() {
        set_usize(
            mic_check,
            sel_registerName(c"setButtonType:".as_ptr()),
            NS_BUTTON_SWITCH,
        );
        set_isize(
            mic_check,
            sel_registerName(c"setState:".as_ptr()),
            isize::from(settings.mic),
        );
        add_subview(view, mic_check);
    }

    let snap_btn = make_button(
        CGRect {
            origin: CGPoint { x: 18.0, y: 366.0 },
            size: CGSize {
                width: 156.0,
                height: 28.0,
            },
        },
        "Save Snapshot",
        "Save a quick snapshot of the running VM",
        20,
        target,
        action_sel,
    );
    if !snap_btn.is_null() {
        add_subview(view, snap_btn);
    }

    let diag_btn = make_button(
        CGRect {
            origin: CGPoint { x: 184.0, y: 366.0 },
            size: CGSize {
                width: 156.0,
                height: 28.0,
            },
        },
        "Copy Diagnostics",
        "Copy host, GPU, and settings report to clipboard",
        21,
        target,
        action_sel,
    );
    if !diag_btn.is_null() {
        add_subview(view, diag_btn);
    }

    let sc_lbl = make_label(
        CGRect {
            origin: CGPoint { x: 18.0, y: 318.0 },
            size: CGSize {
                width: 324.0,
                height: 40.0,
            },
        },
        "Shortcuts: Cmd+P Power | Cmd+Up/Dn Vol | Cmd+L/R Rotate\nCmd+S Shot | Cmd+H Home | Cmd+B Back | Cmd+O Recents | Cmd+F/T",
    );
    if !sc_lbl.is_null() {
        add_subview(view, sc_lbl);
    }

    let unavail_lbl = make_label(
        CGRect {
            origin: CGPoint { x: 18.0, y: 292.0 },
            size: CGSize {
                width: 324.0,
                height: 18.0,
            },
        },
        "GPS, sensors, battery, camera: not available yet.",
    );
    if !unavail_lbl.is_null() {
        add_subview(view, unavail_lbl);
    }

    let note = make_label(
        CGRect {
            origin: CGPoint { x: 18.0, y: 54.0 },
            size: CGSize {
                width: 324.0,
                height: 18.0,
            },
        },
        "* Options marked with * require restarting the emulator.",
    );
    if !note.is_null() {
        add_subview(view, note);
    }

    let apply_btn = make_button(
        CGRect {
            origin: CGPoint { x: 110.0, y: 14.0 },
            size: CGSize {
                width: 140.0,
                height: 30.0,
            },
        },
        "Apply & Save",
        "Apply scale immediately and save settings",
        12,
        target,
        action_sel,
    );
    if !apply_btn.is_null() {
        set_hidden(apply_btn, true);
        add_subview(view, apply_btn);
    }

    let restart_btn = make_button(
        CGRect {
            origin: CGPoint { x: 110.0, y: 14.0 },
            size: CGSize {
                width: 140.0,
                height: 30.0,
            },
        },
        "Save & Restart",
        "Save settings and restart the emulator now",
        14,
        target,
        action_sel,
    );
    if !restart_btn.is_null() {
        set_hidden(restart_btn, true);
        add_subview(view, restart_btn);
    }

    for ctrl in [gpu_popup, res_popup, scale_popup, cpu_popup, ram_popup, mic_check] {
        wire_control_action(ctrl, target, action_sel, 15);
    }

    (
        panel,
        gpu_popup,
        res_popup,
        scale_popup,
        cpu_popup,
        ram_popup,
        mic_check,
        apply_btn,
        restart_btn,
    )
}
