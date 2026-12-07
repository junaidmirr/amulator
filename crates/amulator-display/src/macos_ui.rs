//! macOS AppKit attached vibrancy toolbar (Lucide SVG template icons) + Settings panel.

use std::ffi::{c_char, c_void, CStr};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use winit::event_loop::EventLoopProxy;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::svg_icons::{make_template_icon, IconId};
use crate::{EmulatorSettings, UserEvent};

const TOOLBAR_W: f64 = 48.0;
const BTN_SIZE: f64 = 30.0;
const BTN_GAP: f64 = 4.0;
const GROUP_GAP: f64 = 10.0;
const PAD_X: f64 = 9.0;
const PAD_Y: f64 = 8.0;
const DIV_H: f64 = 1.0;

const NS_WINDOW_STYLE_NONACTIVATING_PANEL: usize = 1 << 7;
const NS_WINDOW_STYLE_TITLED: usize = 1 << 0;
const NS_WINDOW_STYLE_CLOSABLE: usize = 1 << 1;
const NS_WINDOW_ABOVE: isize = 1;
const NS_BUTTON_SWITCH: usize = 3;
const NS_NORMAL_WINDOW_LEVEL: isize = 0;
const NS_STATUS_WINDOW_LEVEL: isize = 25;
const NS_COLLECTION_JOIN_ALL_SPACES: usize = 1 << 0;
const NS_COLLECTION_FULLSCREEN_AUXILIARY: usize = 1 << 8;
const EDGE_TRIGGER_PT: f64 = 8.0;
const EDGE_HYSTERESIS_PT: f64 = 16.0;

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

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayPixelsHigh(display: u32) -> usize;
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *mut c_void);
}

#[link(name = "objc", kind = "dylib")]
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
    power_long_fired: bool,
    power_seq: u64,
    settings_win: usize,
    more_btn: usize,
    gpu_popup: usize,
    res_popup: usize,
    scale_popup: usize,
    cpu_popup: usize,
    ram_popup: usize,
    mic_check: usize,
    bat_popup: usize,
    bat_ac_check: usize,
    loc_popup: usize,
    apply_btn: usize,
    restart_btn: usize,
    orig_settings: EmulatorSettings,
}

static UI_STATE: OnceLock<Mutex<Option<UiShared>>> = OnceLock::new();

fn ui_state() -> &'static Mutex<Option<UiShared>> {
    UI_STATE.get_or_init(|| Mutex::new(None))
}

extern "C" fn on_toolbar_action(_this: *mut c_void, _sel: *mut c_void, sender: *mut c_void) {
    if sender.is_null() {
        return;
    }
    // SAFETY: `sender` is a valid `NSButton` or `NSMenuItem` whose `tag` returns `NSInteger`.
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
            // NSEventType: 1 = LeftMouseDown, 2 = LeftMouseUp
            let ev_type = unsafe { current_event_type() };
            if ev_type == 1 {
                st.power_long_fired = false;
                st.power_seq = st.power_seq.wrapping_add(1);
                let seq = st.power_seq;
                let proxy = st.proxy.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(550));
                    let mut g = ui_state().lock().unwrap();
                    if let Some(ref mut st) = *g {
                        if st.power_seq == seq && !st.power_long_fired {
                            st.power_long_fired = true;
                            let _ = proxy.send_event(UserEvent::PowerLongPress);
                        }
                    }
                });
            } else {
                st.power_seq = st.power_seq.wrapping_add(1);
                if !st.power_long_fired {
                    let _ = st.proxy.send_event(UserEvent::Power);
                }
                st.power_long_fired = false;
            }
        }
        2 => {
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
            // Open More NSMenu anchored at the More button
            let btn = st.more_btn as *mut c_void;
            let dock_side = st.orig_settings.toolbar_side.clone();
            drop(guard);
            if !btn.is_null() {
                unsafe { show_more_menu(btn, &dock_side) };
            }
        }
        30 => {
            // Settings... from More menu
            sync_settings_buttons(st);
            let win = st.settings_win as *mut c_void;
            if !win.is_null() {
                unsafe {
                    let call_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                        std::mem::transmute(objc_msgSend as *const ());
                    call_ptr(
                        win,
                        sel_registerName(c"makeKeyAndOrderFront:".as_ptr()),
                        std::ptr::null_mut(),
                    );
                }
            }
        }
        31 => {
            let _ = st.proxy.send_event(UserEvent::ToggleToolbar);
        }
        12 | 14 => {
            let new_settings = read_settings_from_controls(st);
            let swin = st.settings_win as *mut c_void;
            if !swin.is_null() {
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
            st.orig_settings.toolbar_side = if st.orig_settings.toolbar_side == "left" {
                "right".into()
            } else {
                "left".into()
            };
            let _ = st.proxy.send_event(UserEvent::DockToolbar);
        }
        20 => {
            let _ = st.proxy.send_event(UserEvent::SaveSnapshot);
        }
        21 => {
            let _ = st.proxy.send_event(UserEvent::CopyDiagnostics);
        }
        23 => {
            // SAFETY: `bat_popup` and `bat_ac_check` are live AppKit controls on the main thread.
            let (level, ac) = unsafe {
                let lvl = match popup_index(st.bat_popup as *mut c_void) {
                    1 => 80,
                    2 => 50,
                    3 => 20,
                    4 => 10,
                    _ => 100,
                };
                (lvl, checkbox_state(st.bat_ac_check as *mut c_void) != 0)
            };
            let _ = st.proxy.send_event(UserEvent::Battery { level, ac });
        }
        24 => {
            // SAFETY: `loc_popup` is a live `NSPopUpButton*` on the main thread.
            let (lat, lon) = unsafe {
                match popup_index(st.loc_popup as *mut c_void) {
                    1 => (40.7128, -74.0060),
                    2 => (51.5074, -0.1278),
                    3 => (35.6762, 139.6503),
                    4 => (-33.8688, 151.2093),
                    _ => (37.7749, -122.4194),
                }
            };
            let _ = st.proxy.send_event(UserEvent::Location { lat, lon });
        }
        22 => {
            let proxy = st.proxy.clone();
            drop(guard);
            if let Some(path) = unsafe { pick_apk_file() } {
                let _ = proxy.send_event(UserEvent::DropFile(path));
            }
        }
        _ => {}
    }
}

extern "C" fn on_hover_enter(this: *mut c_void, _sel: *mut c_void, _ev: *mut c_void) {
    // SAFETY: `this` is a live `AmulatorToolbarButton*` on the main thread.
    unsafe {
        let is_enabled: extern "C" fn(*mut c_void, *mut c_void) -> i8 =
            std::mem::transmute(objc_msgSend as *const ());
        if is_enabled(this, sel_registerName(c"isEnabled".as_ptr())) == 0 {
            return;
        }
        set_button_hover_bg(this, true);
    }
}

extern "C" fn on_hover_exit(this: *mut c_void, _sel: *mut c_void, _ev: *mut c_void) {
    // SAFETY: `this` is a live `AmulatorToolbarButton*` on the main thread.
    unsafe {
        set_button_hover_bg(this, false);
    }
}

unsafe fn set_button_hover_bg(btn: *mut c_void, hovered: bool) {
    let get_ptr: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_f64: extern "C" fn(*mut c_void, *mut c_void, f64) =
        std::mem::transmute(objc_msgSend as *const ());
    let layer = get_ptr(btn, sel_registerName(c"layer".as_ptr()));
    if layer.is_null() {
        return;
    }
    set_f64(layer, sel_registerName(c"setCornerRadius:".as_ptr()), 8.0);
    if hovered {
        let nscolor = objc_getClass(c"NSColor".as_ptr());
        let col = get_ptr(nscolor, sel_registerName(c"quaternaryLabelColor".as_ptr()));
        let cg = get_ptr(col, sel_registerName(c"CGColor".as_ptr()));
        set_ptr(layer, sel_registerName(c"setBackgroundColor:".as_ptr()), cg);
    } else {
        set_ptr(
            layer,
            sel_registerName(c"setBackgroundColor:".as_ptr()),
            std::ptr::null_mut(),
        );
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
        set_hidden(
            st.apply_btn as *mut c_void,
            !scale_changed || restart_changed,
        );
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

struct StripItem {
    view: *mut c_void,
    kind: StripItemKind,
    guest_only: bool,
}

#[derive(Clone, Copy)]
enum StripItemKind {
    TopButton,
    TopDivider,
    BottomButton,
    BottomDivider,
}

pub(crate) struct MacToolbar {
    toolbar_win: *mut c_void,
    settings_win: *mut c_void,
    items: Vec<StripItem>,
    visible: bool,
    desired_visible: bool,
    fs_revealed: bool,
    side: String,
    guest_ready: bool,
}

pub(crate) fn fullscreen_edge_reveal_should_show(
    mouse_x: f64,
    win_x: f64,
    win_w: f64,
    side: &str,
    currently_shown: bool,
) -> bool {
    let margin = if currently_shown {
        TOOLBAR_W + EDGE_HYSTERESIS_PT
    } else {
        EDGE_TRIGGER_PT
    };
    if side == "left" {
        mouse_x <= win_x + margin
    } else {
        mouse_x >= win_x + win_w - margin
    }
}

fn current_mouse_x() -> Option<f64> {
    // SAFETY: `CGEventCreate(NULL)` returns a fresh `CGEventRef` or null; released immediately.
    unsafe {
        let ev = CGEventCreate(std::ptr::null());
        if ev.is_null() {
            return None;
        }
        let pt = CGEventGetLocation(ev);
        CFRelease(ev);
        Some(pt.x)
    }
}

impl MacToolbar {
    pub(crate) fn set_visible(&mut self, v: bool) {
        self.desired_visible = v;
    }

    pub(crate) fn set_side(&mut self, side: &str) {
        self.side = side.to_string();
    }

    pub(crate) fn is_fullscreen_revealed(&self) -> bool {
        self.fs_revealed
    }

    pub(crate) fn sync_fullscreen_hover(&mut self, win: &Window) {
        if win.fullscreen().is_some()
            || ns_window_from_winit(win).is_some_and(is_nswindow_fullscreen)
        {
            self.sync_to_window(win);
        }
    }

    pub(crate) fn set_guest_ready(&mut self, ready: bool) {
        if self.guest_ready == ready {
            return;
        }
        self.guest_ready = ready;
        // SAFETY: button pointers are live `NSButton*`s on the main thread.
        unsafe {
            let set_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
                std::mem::transmute(objc_msgSend as *const ());
            for item in &self.items {
                if item.guest_only && !item.view.is_null() {
                    set_bool(
                        item.view,
                        sel_registerName(c"setEnabled:".as_ptr()),
                        i8::from(ready),
                    );
                }
            }
        }
    }

    pub(crate) fn new(
        win: &Window,
        proxy: EventLoopProxy<UserEvent>,
        settings: &EmulatorSettings,
    ) -> Option<Self> {
        let parent_win = ns_window_from_winit(win)?;

        // SAFETY: All AppKit calls execute on the main thread; selectors and classes are standard Cocoa APIs.
        unsafe {
            set_instance_dock_icon();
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
                        height: 600.0,
                    },
                },
                NS_WINDOW_STYLE_NONACTIVATING_PANEL,
            );
            if tb_win.is_null() {
                return None;
            }
            let set_usize: extern "C" fn(*mut c_void, *mut c_void, usize) =
                std::mem::transmute(objc_msgSend as *const ());
            set_usize(
                tb_win,
                sel_registerName(c"setCollectionBehavior:".as_ptr()),
                NS_COLLECTION_JOIN_ALL_SPACES | NS_COLLECTION_FULLSCREEN_AUXILIARY,
            );
            let effect_view = make_vibrancy_view(CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: TOOLBAR_W,
                    height: 600.0,
                },
            });
            let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
                std::mem::transmute(objc_msgSend as *const ());
            let nscolor = objc_getClass(c"NSColor".as_ptr());
            let get_ptr: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let clear = get_ptr(nscolor, sel_registerName(c"clearColor".as_ptr()));
            set_bool(tb_win, sel_registerName(c"setOpaque:".as_ptr()), 0);
            set_ptr(
                tb_win,
                sel_registerName(c"setBackgroundColor:".as_ptr()),
                clear,
            );
            set_bool(tb_win, sel_registerName(c"setHasShadow:".as_ptr()), 1);
            if !effect_view.is_null() {
                set_ptr(
                    tb_win,
                    sel_registerName(c"setContentView:".as_ptr()),
                    effect_view,
                );
            }
            let content = content_view(tb_win);
            let mut items = Vec::new();
            let mut more_btn_ptr = std::ptr::null_mut();

            type ToolbarGroup<'a> = &'a [(IconId, &'a str, &'a str, isize, bool)];
            let top_groups: &[ToolbarGroup<'_>] = &[
                &[(
                    IconId::Power,
                    "Power",
                    "Power — Click: Sleep/Wake, Hold: Power Menu (Cmd+P)",
                    1,
                    true,
                )],
                &[
                    (IconId::VolumeUp, "Volume Up", "Volume Up (Cmd+Up)", 3, true),
                    (
                        IconId::VolumeDown,
                        "Volume Down",
                        "Volume Down (Cmd+Down)",
                        4,
                        true,
                    ),
                ],
                &[
                    (
                        IconId::RotateLeft,
                        "Rotate Left",
                        "Rotate Left (Cmd+Left)",
                        5,
                        true,
                    ),
                    (
                        IconId::RotateRight,
                        "Rotate Right",
                        "Rotate Right (Cmd+Right)",
                        6,
                        true,
                    ),
                ],
                &[(
                    IconId::Screenshot,
                    "Screenshot",
                    "Screenshot (Cmd+S)",
                    16,
                    true,
                )],
                &[
                    (
                        IconId::Paste,
                        "Paste Clipboard",
                        "Paste Clipboard (Cmd+V)",
                        10,
                        true,
                    ),
                    (
                        IconId::InstallApk,
                        "Install APK",
                        "Install APK...",
                        22,
                        true,
                    ),
                    (
                        IconId::Zoom,
                        "Zoom",
                        "Cycle Zoom (50% / 75% / 100%)",
                        18,
                        false,
                    ),
                    (
                        IconId::Fullscreen,
                        "Fullscreen",
                        "Toggle Full Screen (Cmd+F)",
                        13,
                        false,
                    ),
                ],
            ];

            for (g_idx, grp) in top_groups.iter().enumerate() {
                if g_idx > 0 {
                    let div = make_separator();
                    if !div.is_null() {
                        add_subview(content, div);
                        items.push(StripItem {
                            view: div,
                            kind: StripItemKind::TopDivider,
                            guest_only: false,
                        });
                    }
                }
                for &(icon, a11y, tip, tag, guest_only) in *grp {
                    let btn = make_icon_button(icon, a11y, tip, tag, target, action_sel);
                    if !btn.is_null() {
                        if tag == 1 {
                            let send_on: extern "C" fn(*mut c_void, *mut c_void, usize) =
                                std::mem::transmute(objc_msgSend as *const ());
                            send_on(
                                btn,
                                sel_registerName(c"sendActionOn:".as_ptr()),
                                (1 << 1) | (1 << 2),
                            );
                        }
                        if guest_only {
                            set_bool(btn, sel_registerName(c"setEnabled:".as_ptr()), 0);
                        }
                        add_subview(content, btn);
                        items.push(StripItem {
                            view: btn,
                            kind: StripItemKind::TopButton,
                            guest_only,
                        });
                    }
                }
            }

            let bottom_nav: &[(IconId, &str, &str, isize, bool)] = &[
                (IconId::Back, "Back", "Back (Cmd+B)", 7, true),
                (IconId::Home, "Home", "Home (Cmd+H)", 8, true),
                (IconId::Recents, "Recents", "Recents (Cmd+O)", 9, true),
            ];
            for &(icon, a11y, tip, tag, guest_only) in bottom_nav {
                let btn = make_icon_button(icon, a11y, tip, tag, target, action_sel);
                if !btn.is_null() {
                    if guest_only {
                        set_bool(btn, sel_registerName(c"setEnabled:".as_ptr()), 0);
                    }
                    add_subview(content, btn);
                    items.push(StripItem {
                        view: btn,
                        kind: StripItemKind::BottomButton,
                        guest_only,
                    });
                }
            }
            let b_div = make_separator();
            if !b_div.is_null() {
                add_subview(content, b_div);
                items.push(StripItem {
                    view: b_div,
                    kind: StripItemKind::BottomDivider,
                    guest_only: false,
                });
            }
            let more_btn = make_icon_button(
                IconId::More,
                "More",
                "More (Settings, Snapshots, Dock, Shortcuts)",
                11,
                target,
                action_sel,
            );
            if !more_btn.is_null() {
                more_btn_ptr = more_btn;
                add_subview(content, more_btn);
                items.push(StripItem {
                    view: more_btn,
                    kind: StripItemKind::BottomButton,
                    guest_only: false,
                });
            }

            let sc = build_settings_panel(settings, target, action_sel);

            *ui_state().lock().unwrap() = Some(UiShared {
                proxy,
                power_long_fired: false,
                power_seq: 0,
                settings_win: sc.panel as usize,
                more_btn: more_btn_ptr as usize,
                gpu_popup: sc.gpu_popup as usize,
                res_popup: sc.res_popup as usize,
                scale_popup: sc.scale_popup as usize,
                cpu_popup: sc.cpu_popup as usize,
                ram_popup: sc.ram_popup as usize,
                mic_check: sc.mic_check as usize,
                bat_popup: sc.bat_popup as usize,
                bat_ac_check: sc.bat_ac_check as usize,
                loc_popup: sc.loc_popup as usize,
                apply_btn: sc.apply_btn as usize,
                restart_btn: sc.restart_btn as usize,
                orig_settings: settings.clone(),
            });

            let mut tb = Self {
                toolbar_win: tb_win,
                settings_win: sc.panel,
                items,
                visible: false,
                desired_visible: settings.toolbar_visible,
                fs_revealed: false,
                side: settings.toolbar_side.clone(),
                guest_ready: false,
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
            let set_level: extern "C" fn(*mut c_void, *mut c_void, isize) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_frame: extern "C" fn(*mut c_void, *mut c_void, CGRect, i8) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_view_frame: extern "C" fn(*mut c_void, *mut c_void, CGRect) =
                std::mem::transmute(objc_msgSend as *const ());

            let hide_toolbar = |this: &mut MacToolbar| {
                if this.visible {
                    call_ptr(
                        parent_win,
                        sel_registerName(c"removeChildWindow:".as_ptr()),
                        this.toolbar_win,
                    );
                    call_ptr(
                        this.toolbar_win,
                        sel_registerName(c"orderOut:".as_ptr()),
                        std::ptr::null_mut(),
                    );
                    this.visible = false;
                }
            };

            if !self.desired_visible {
                self.fs_revealed = false;
                hide_toolbar(self);
                return;
            }

            if !is_fs {
                self.fs_revealed = false;
                set_level(
                    self.toolbar_win,
                    sel_registerName(c"setLevel:".as_ptr()),
                    NS_NORMAL_WINDOW_LEVEL,
                );
            } else if !self.settings_win.is_null() {
                call_ptr(
                    self.settings_win,
                    sel_registerName(c"orderOut:".as_ptr()),
                    std::ptr::null_mut(),
                );
            }

            let scale = win.scale_factor();
            if let Ok(pos) = win.outer_position() {
                let size = win.outer_size();
                let lpos = pos.to_logical::<f64>(scale);
                let lsize = size.to_logical::<f64>(scale);

                if is_fs {
                    let show = current_mouse_x().is_some_and(|mx| {
                        fullscreen_edge_reveal_should_show(
                            mx,
                            lpos.x,
                            lsize.width,
                            &self.side,
                            self.fs_revealed,
                        )
                    });
                    self.fs_revealed = show;
                    if !show {
                        hide_toolbar(self);
                        return;
                    }
                    set_level(
                        self.toolbar_win,
                        sel_registerName(c"setLevel:".as_ptr()),
                        NS_STATUS_WINDOW_LEVEL,
                    );
                }

                let tb_h = lsize.height.max(540.0);
                let screen_h = CGDisplayPixelsHigh(CGMainDisplayID()) as f64;
                let tb_x = if is_fs {
                    if self.side == "left" {
                        lpos.x
                    } else {
                        lpos.x + lsize.width - TOOLBAR_W
                    }
                } else if self.side == "left" {
                    (lpos.x - TOOLBAR_W - 2.0).max(2.0)
                } else {
                    lpos.x + lsize.width + 2.0
                };
                let tb_y = if is_fs {
                    (screen_h - lpos.y - tb_h).max(0.0)
                } else {
                    (screen_h - lpos.y - tb_h).max(24.0)
                };
                set_frame(
                    self.toolbar_win,
                    sel_registerName(c"setFrame:display:".as_ptr()),
                    CGRect {
                        origin: CGPoint { x: tb_x, y: tb_y },
                        size: CGSize {
                            width: TOOLBAR_W,
                            height: tb_h,
                        },
                    },
                    1,
                );

                // Lay out top groups downward and bottom nav+more upward
                let mut top_y = tb_h - PAD_Y;
                for item in &self.items {
                    match item.kind {
                        StripItemKind::TopButton => {
                            top_y -= BTN_SIZE;
                            set_view_frame(
                                item.view,
                                sel_registerName(c"setFrame:".as_ptr()),
                                CGRect {
                                    origin: CGPoint { x: PAD_X, y: top_y },
                                    size: CGSize {
                                        width: BTN_SIZE,
                                        height: BTN_SIZE,
                                    },
                                },
                            );
                            top_y -= BTN_GAP;
                        }
                        StripItemKind::TopDivider => {
                            top_y -= (GROUP_GAP - BTN_GAP) * 0.5;
                            set_view_frame(
                                item.view,
                                sel_registerName(c"setFrame:".as_ptr()),
                                CGRect {
                                    origin: CGPoint { x: 10.0, y: top_y },
                                    size: CGSize {
                                        width: TOOLBAR_W - 20.0,
                                        height: DIV_H,
                                    },
                                },
                            );
                            top_y -= (GROUP_GAP - BTN_GAP) * 0.5;
                        }
                        _ => {}
                    }
                }

                let mut bot_y = PAD_Y;
                for item in self.items.iter().rev() {
                    match item.kind {
                        StripItemKind::BottomButton => {
                            set_view_frame(
                                item.view,
                                sel_registerName(c"setFrame:".as_ptr()),
                                CGRect {
                                    origin: CGPoint { x: PAD_X, y: bot_y },
                                    size: CGSize {
                                        width: BTN_SIZE,
                                        height: BTN_SIZE,
                                    },
                                },
                            );
                            bot_y += BTN_SIZE + BTN_GAP;
                        }
                        StripItemKind::BottomDivider => {
                            bot_y += (GROUP_GAP - BTN_GAP) * 0.5;
                            set_view_frame(
                                item.view,
                                sel_registerName(c"setFrame:".as_ptr()),
                                CGRect {
                                    origin: CGPoint { x: 10.0, y: bot_y },
                                    size: CGSize {
                                        width: TOOLBAR_W - 20.0,
                                        height: DIV_H,
                                    },
                                },
                            );
                            bot_y += (GROUP_GAP - BTN_GAP) * 0.5;
                        }
                        _ => {}
                    }
                }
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

unsafe fn show_more_menu(anchor_btn: *mut c_void, dock_side: &str) {
    let menu_cls = objc_getClass(c"NSMenu".as_ptr());
    let item_cls = objc_getClass(c"NSMenuItem".as_ptr());
    let alloc_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let init_title: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let init_item: extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
    ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
    let set_isize: extern "C" fn(*mut c_void, *mut c_void, isize) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    let add_item: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    let popup_menu: extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        CGPoint,
        *mut c_void,
    ) -> i8 = std::mem::transmute(objc_msgSend as *const ());

    let menu = init_title(
        alloc_fn(menu_cls, sel_registerName(c"alloc".as_ptr())),
        sel_registerName(c"initWithTitle:".as_ptr()),
        ns_string("More"),
    );
    if menu.is_null() {
        return;
    }

    let target = create_target_instance();
    let action_sel = sel_registerName(c"onToolbarAction:".as_ptr());
    let dock_label = if dock_side == "left" {
        "Dock Toolbar Right"
    } else {
        "Dock Toolbar Left"
    };

    let entries: &[(&str, isize)] = &[
        ("Settings...", 30),
        ("Save Snapshot", 20),
        ("Mute / Unmute Audio", 2),
        (dock_label, 19),
        ("Hide Toolbar (Cmd+T)", 31),
        ("Copy Diagnostics", 21),
    ];
    for &(title, tag) in entries {
        let mi = init_item(
            alloc_fn(item_cls, sel_registerName(c"alloc".as_ptr())),
            sel_registerName(c"initWithTitle:action:keyEquivalent:".as_ptr()),
            ns_string(title),
            action_sel,
            ns_string(""),
        );
        if !mi.is_null() {
            set_isize(mi, sel_registerName(c"setTag:".as_ptr()), tag);
            set_ptr(mi, sel_registerName(c"setTarget:".as_ptr()), target);
            add_item(menu, sel_registerName(c"addItem:".as_ptr()), mi);
        }
    }

    popup_menu(
        menu,
        sel_registerName(c"popUpMenuPositioningItem:atLocation:inView:".as_ptr()),
        std::ptr::null_mut(),
        CGPoint { x: 0.0, y: 0.0 },
        anchor_btn,
    );
}

unsafe fn pick_apk_file() -> Option<PathBuf> {
    let cls = objc_getClass(c"NSOpenPanel".as_ptr());
    let call_void: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let call_isize: extern "C" fn(*mut c_void, *mut c_void) -> isize =
        std::mem::transmute(objc_msgSend as *const ());
    let panel = call_void(cls, sel_registerName(c"openPanel".as_ptr()));
    if panel.is_null() {
        return None;
    }
    if call_isize(panel, sel_registerName(c"runModal".as_ptr())) != 1 {
        return None;
    }
    let url = call_void(panel, sel_registerName(c"URL".as_ptr()));
    if url.is_null() {
        return None;
    }
    let ns_path = call_void(url, sel_registerName(c"path".as_ptr()));
    if ns_path.is_null() {
        return None;
    }
    let utf8: extern "C" fn(*mut c_void, *mut c_void) -> *const c_char =
        std::mem::transmute(objc_msgSend as *const ());
    let cstr = utf8(ns_path, sel_registerName(c"UTF8String".as_ptr()));
    if cstr.is_null() {
        None
    } else {
        Some(PathBuf::from(
            CStr::from_ptr(cstr).to_string_lossy().into_owned(),
        ))
    }
}

fn ns_window_from_winit(win: &Window) -> Option<*mut c_void> {
    let handle = win.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::AppKit(appkit) => {
            let ns_view = appkit.ns_view.as_ptr();
            // SAFETY: `ns_view` is a live AppKit `NSView*`.
            let ns_win = unsafe {
                let get_win: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                    std::mem::transmute(objc_msgSend as *const ());
                get_win(ns_view, sel_registerName(c"window".as_ptr()))
            };
            if ns_win.is_null() {
                None
            } else {
                Some(ns_win)
            }
        }
        _ => None,
    }
}

fn is_nswindow_fullscreen(ns_win: *mut c_void) -> bool {
    if ns_win.is_null() {
        return false;
    }
    // SAFETY: `ns_win` is a live `NSWindow*`.
    let mask: usize = unsafe {
        let get_mask: extern "C" fn(*mut c_void, *mut c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const ());
        get_mask(ns_win, sel_registerName(c"styleMask".as_ptr()))
    };
    (mask & (1 << 14)) != 0
}

unsafe fn ns_string(s: &str) -> *mut c_void {
    let cls = objc_getClass(c"NSString".as_ptr());
    let fn_ptr: extern "C" fn(*mut c_void, *mut c_void, *const c_char, usize) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    fn_ptr(
        cls,
        sel_registerName(c"stringWithUTF8String:".as_ptr()),
        std::ffi::CString::new(s).unwrap_or_default().as_ptr(),
        s.len(),
    )
}

unsafe fn create_target_instance() -> *mut c_void {
    static TARGET_PTR: OnceLock<usize> = OnceLock::new();
    let ptr = *TARGET_PTR.get_or_init(|| {
        let ns_obj = objc_getClass(c"NSObject".as_ptr());
        let cls = objc_allocateClassPair(ns_obj, c"AmulatorUiTarget".as_ptr(), 0);
        if !cls.is_null() {
            class_addMethod(
                cls,
                sel_registerName(c"onToolbarAction:".as_ptr()),
                on_toolbar_action as *const c_void,
                c"v@:@".as_ptr(),
            );
            objc_registerClassPair(cls);
        }
        let target_cls = objc_getClass(c"AmulatorUiTarget".as_ptr());
        let alloc_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let init_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        init_fn(
            alloc_fn(target_cls, sel_registerName(c"alloc".as_ptr())),
            sel_registerName(c"init".as_ptr()),
        ) as usize
    });
    ptr as *mut c_void
}

unsafe fn toolbar_button_class() -> *mut c_void {
    static BTN_CLS: OnceLock<usize> = OnceLock::new();
    let ptr = *BTN_CLS.get_or_init(|| {
        let ns_btn = objc_getClass(c"NSButton".as_ptr());
        let cls = objc_allocateClassPair(ns_btn, c"AmulatorToolbarButton".as_ptr(), 0);
        if !cls.is_null() {
            class_addMethod(
                cls,
                sel_registerName(c"mouseEntered:".as_ptr()),
                on_hover_enter as *const c_void,
                c"v@:@".as_ptr(),
            );
            class_addMethod(
                cls,
                sel_registerName(c"mouseExited:".as_ptr()),
                on_hover_exit as *const c_void,
                c"v@:@".as_ptr(),
            );
            objc_registerClassPair(cls);
        }
        objc_getClass(c"AmulatorToolbarButton".as_ptr()) as usize
    });
    ptr as *mut c_void
}

unsafe fn create_panel(frame: CGRect, style: usize) -> *mut c_void {
    let cls = objc_getClass(c"NSPanel".as_ptr());
    let alloc_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let init_fn: extern "C" fn(*mut c_void, *mut c_void, CGRect, usize, usize, i8) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    init_fn(
        alloc_fn(cls, sel_registerName(c"alloc".as_ptr())),
        sel_registerName(c"initWithContentRect:styleMask:backing:defer:".as_ptr()),
        frame,
        style,
        2, // NSBackingStoreBuffered
        0,
    )
}

unsafe fn content_view(win: *mut c_void) -> *mut c_void {
    let get_ptr: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    get_ptr(win, sel_registerName(c"contentView".as_ptr()))
}

unsafe fn make_vibrancy_view(frame: CGRect) -> *mut c_void {
    let cls = objc_getClass(c"NSVisualEffectView".as_ptr());
    let alloc_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let init_fn: extern "C" fn(*mut c_void, *mut c_void, CGRect) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_isize: extern "C" fn(*mut c_void, *mut c_void, isize) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_usize: extern "C" fn(*mut c_void, *mut c_void, usize) =
        std::mem::transmute(objc_msgSend as *const ());
    let set_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
        std::mem::transmute(objc_msgSend as *const ());
    let get_ptr: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_f64: extern "C" fn(*mut c_void, *mut c_void, f64) =
        std::mem::transmute(objc_msgSend as *const ());

    let v = init_fn(
        alloc_fn(cls, sel_registerName(c"alloc".as_ptr())),
        sel_registerName(c"initWithFrame:".as_ptr()),
        frame,
    );
    if v.is_null() {
        return v;
    }
    set_isize(v, sel_registerName(c"setMaterial:".as_ptr()), 7); // NSVisualEffectMaterialSidebar
    set_isize(v, sel_registerName(c"setBlendingMode:".as_ptr()), 0); // BehindWindow
    set_isize(v, sel_registerName(c"setState:".as_ptr()), 0); // FollowsWindowActiveState
    set_usize(v, sel_registerName(c"setAutoresizingMask:".as_ptr()), 18);
    set_bool(v, sel_registerName(c"setWantsLayer:".as_ptr()), 1);
    let layer = get_ptr(v, sel_registerName(c"layer".as_ptr()));
    if !layer.is_null() {
        set_f64(layer, sel_registerName(c"setCornerRadius:".as_ptr()), 10.0);
        set_bool(layer, sel_registerName(c"setMasksToBounds:".as_ptr()), 1);
    }
    v
}

unsafe fn make_separator() -> *mut c_void {
    let cls = objc_getClass(c"NSBox".as_ptr());
    let alloc_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let init_fn: extern "C" fn(*mut c_void, *mut c_void, CGRect) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_usize: extern "C" fn(*mut c_void, *mut c_void, usize) =
        std::mem::transmute(objc_msgSend as *const ());
    let b = init_fn(
        alloc_fn(cls, sel_registerName(c"alloc".as_ptr())),
        sel_registerName(c"initWithFrame:".as_ptr()),
        CGRect {
            origin: CGPoint { x: 10.0, y: 0.0 },
            size: CGSize {
                width: TOOLBAR_W - 20.0,
                height: DIV_H,
            },
        },
    );
    if !b.is_null() {
        set_usize(b, sel_registerName(c"setBoxType:".as_ptr()), 2); // NSBoxSeparator
    }
    b
}

unsafe fn add_subview(parent: *mut c_void, child: *mut c_void) {
    let call_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    call_ptr(parent, sel_registerName(c"addSubview:".as_ptr()), child);
}

unsafe fn make_icon_button(
    icon: IconId,
    a11y_label: &str,
    tooltip: &str,
    tag: isize,
    target: *mut c_void,
    action: *mut c_void,
) -> *mut c_void {
    let cls = toolbar_button_class();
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
    let set_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
        std::mem::transmute(objc_msgSend as *const ());

    let rect = CGRect {
        origin: CGPoint { x: PAD_X, y: 0.0 },
        size: CGSize {
            width: BTN_SIZE,
            height: BTN_SIZE,
        },
    };
    let btn = init_fn(
        alloc_fn(cls, sel_registerName(c"alloc".as_ptr())),
        sel_registerName(c"initWithFrame:".as_ptr()),
        rect,
    );
    if btn.is_null() {
        return btn;
    }
    let img = make_template_icon(icon);
    if !img.is_null() {
        set_ptr(btn, sel_registerName(c"setImage:".as_ptr()), img);
        set_usize(btn, sel_registerName(c"setImagePosition:".as_ptr()), 1); // NSImageOnly
    }
    set_bool(btn, sel_registerName(c"setBordered:".as_ptr()), 0);
    set_bool(
        btn,
        sel_registerName(c"setRefusesFirstResponder:".as_ptr()),
        1,
    );
    set_bool(btn, sel_registerName(c"setWantsLayer:".as_ptr()), 1);
    set_ptr(
        btn,
        sel_registerName(c"setToolTip:".as_ptr()),
        ns_string(tooltip),
    );
    set_ptr(
        btn,
        sel_registerName(c"setAccessibilityLabel:".as_ptr()),
        ns_string(a11y_label),
    );
    set_isize(btn, sel_registerName(c"setTag:".as_ptr()), tag);
    set_ptr(btn, sel_registerName(c"setTarget:".as_ptr()), target);
    set_ptr(btn, sel_registerName(c"setAction:".as_ptr()), action);

    // Attach NSTrackingArea for hover highlight
    let ta_cls = objc_getClass(c"NSTrackingArea".as_ptr());
    let init_ta: extern "C" fn(
        *mut c_void,
        *mut c_void,
        CGRect,
        usize,
        *mut c_void,
        *mut c_void,
    ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
    let ta = init_ta(
        alloc_fn(ta_cls, sel_registerName(c"alloc".as_ptr())),
        sel_registerName(c"initWithRect:options:owner:userInfo:".as_ptr()),
        CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize {
                width: BTN_SIZE,
                height: BTN_SIZE,
            },
        },
        0x01 | 0x80 | 0x200, // MouseEnteredAndExited | ActiveAlways | InVisibleRect
        btn,
        std::ptr::null_mut(),
    );
    if !ta.is_null() {
        set_ptr(btn, sel_registerName(c"addTrackingArea:".as_ptr()), ta);
    }
    btn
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
    set_ptr(
        btn,
        sel_registerName(c"setTitle:".as_ptr()),
        ns_string(title),
    );
    set_ptr(
        btn,
        sel_registerName(c"setToolTip:".as_ptr()),
        ns_string(tooltip),
    );
    set_usize(btn, sel_registerName(c"setBezelStyle:".as_ptr()), 1);
    set_isize(btn, sel_registerName(c"setTag:".as_ptr()), tag);
    set_ptr(btn, sel_registerName(c"setTarget:".as_ptr()), target);
    set_ptr(btn, sel_registerName(c"setAction:".as_ptr()), action);
    btn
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

unsafe fn set_instance_dock_icon() {
    const PNG: &[u8] = include_bytes!("../assets/instance_icon.png");
    let msg_ptr: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    let nsdata_cls = objc_getClass(c"NSData".as_ptr());
    let data_with_bytes: extern "C" fn(*mut c_void, *mut c_void, *const u8, usize) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let data = data_with_bytes(
        nsdata_cls,
        sel_registerName(c"dataWithBytes:length:".as_ptr()),
        PNG.as_ptr(),
        PNG.len(),
    );
    if data.is_null() {
        return;
    }
    let nsimage_cls = objc_getClass(c"NSImage".as_ptr());
    let alloc = msg_ptr(nsimage_cls, sel_registerName(c"alloc".as_ptr()));
    if alloc.is_null() {
        return;
    }
    let init_with_data: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let img = init_with_data(alloc, sel_registerName(c"initWithData:".as_ptr()), data);
    if img.is_null() {
        return;
    }
    let nsapp_cls = objc_getClass(c"NSApplication".as_ptr());
    let app = msg_ptr(nsapp_cls, sel_registerName(c"sharedApplication".as_ptr()));
    if !app.is_null() {
        set_ptr(
            app,
            sel_registerName(c"setApplicationIconImage:".as_ptr()),
            img,
        );
    }
    let release: extern "C" fn(*mut c_void, *mut c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    release(img, sel_registerName(c"release".as_ptr()));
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
    set_bool(
        view,
        sel_registerName(c"setHidden:".as_ptr()),
        i8::from(hidden),
    );
}

unsafe fn wire_control_action(
    ctrl: *mut c_void,
    target: *mut c_void,
    action: *mut c_void,
    tag: isize,
) {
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

struct SettingsControls {
    panel: *mut c_void,
    gpu_popup: *mut c_void,
    res_popup: *mut c_void,
    scale_popup: *mut c_void,
    cpu_popup: *mut c_void,
    ram_popup: *mut c_void,
    mic_check: *mut c_void,
    bat_popup: *mut c_void,
    bat_ac_check: *mut c_void,
    loc_popup: *mut c_void,
    apply_btn: *mut c_void,
    restart_btn: *mut c_void,
}

unsafe fn build_settings_panel(
    settings: &EmulatorSettings,
    target: *mut c_void,
    action_sel: *mut c_void,
) -> SettingsControls {
    let panel = create_panel(
        CGRect {
            origin: CGPoint { x: 240.0, y: 240.0 },
            size: CGSize {
                width: 360.0,
                height: 428.0,
            },
        },
        NS_WINDOW_STYLE_TITLED | NS_WINDOW_STYLE_CLOSABLE,
    );
    if panel.is_null() {
        return SettingsControls {
            panel: std::ptr::null_mut(),
            gpu_popup: std::ptr::null_mut(),
            res_popup: std::ptr::null_mut(),
            scale_popup: std::ptr::null_mut(),
            cpu_popup: std::ptr::null_mut(),
            ram_popup: std::ptr::null_mut(),
            mic_check: std::ptr::null_mut(),
            bat_popup: std::ptr::null_mut(),
            bat_ac_check: std::ptr::null_mut(),
            loc_popup: std::ptr::null_mut(),
            apply_btn: std::ptr::null_mut(),
            restart_btn: std::ptr::null_mut(),
        };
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

    let sc_lbl = make_label(
        CGRect {
            origin: CGPoint { x: 18.0, y: 378.0 },
            size: CGSize { width: 324.0, height: 36.0 },
        },
        "Shortcuts: Cmd+P Power | Cmd+Up/Dn Vol | Cmd+L/R Rotate\nCmd+S Shot | Cmd+H Home | Cmd+B Back | Cmd+O Recents | Cmd+F/T",
    );
    if !sc_lbl.is_null() {
        add_subview(view, sc_lbl);
    }
    let unavail = make_label(
        CGRect {
            origin: CGPoint { x: 18.0, y: 356.0 },
            size: CGSize {
                width: 324.0,
                height: 18.0,
            },
        },
        "Sensors, camera: not available yet.",
    );
    if !unavail.is_null() {
        add_subview(view, unavail);
    }

    let rows: &[(&str, f64)] = &[
        ("Graphics *:", 324.0),
        ("Resolution *:", 290.0),
        ("Window Scale:", 256.0),
        ("vCPUs *:", 222.0),
        ("RAM *:", 188.0),
        ("Battery:", 118.0),
        ("Location:", 84.0),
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
            origin: CGPoint { x: 136.0, y: 320.0 },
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
            origin: CGPoint { x: 136.0, y: 286.0 },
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
            origin: CGPoint { x: 136.0, y: 252.0 },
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
            origin: CGPoint { x: 136.0, y: 218.0 },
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
            origin: CGPoint { x: 136.0, y: 184.0 },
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
            origin: CGPoint { x: 136.0, y: 152.0 },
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

    for ctrl in [
        gpu_popup,
        res_popup,
        scale_popup,
        cpu_popup,
        ram_popup,
        mic_check,
    ] {
        wire_control_action(ctrl, target, action_sel, 15);
    }

    let bat_popup = make_popup(
        CGRect {
            origin: CGPoint { x: 136.0, y: 114.0 },
            size: CGSize {
                width: 112.0,
                height: 26.0,
            },
        },
        &["100%", "80%", "50%", "20%", "10%"],
        0,
    );
    add_subview(view, bat_popup);
    wire_control_action(bat_popup, target, action_sel, 23);

    let bat_ac_check = make_button(
        CGRect {
            origin: CGPoint { x: 256.0, y: 116.0 },
            size: CGSize {
                width: 84.0,
                height: 22.0,
            },
        },
        "AC",
        "Toggle AC charger connected",
        23,
        target,
        action_sel,
    );
    if !bat_ac_check.is_null() {
        set_usize(
            bat_ac_check,
            sel_registerName(c"setButtonType:".as_ptr()),
            NS_BUTTON_SWITCH,
        );
        set_isize(bat_ac_check, sel_registerName(c"setState:".as_ptr()), 1);
        add_subview(view, bat_ac_check);
    }

    let loc_popup = make_popup(
        CGRect {
            origin: CGPoint { x: 136.0, y: 80.0 },
            size: CGSize {
                width: 204.0,
                height: 26.0,
            },
        },
        &[
            "San Francisco (37.77, -122.42)",
            "New York (40.71, -74.01)",
            "London (51.51, -0.13)",
            "Tokyo (35.68, 139.65)",
            "Sydney (-33.87, 151.21)",
        ],
        0,
    );
    add_subview(view, loc_popup);
    wire_control_action(loc_popup, target, action_sel, 24);

    SettingsControls {
        panel,
        gpu_popup,
        res_popup,
        scale_popup,
        cpu_popup,
        ram_popup,
        mic_check,
        bat_popup,
        bat_ac_check,
        loc_popup,
        apply_btn,
        restart_btn,
    }
}

#[cfg(test)]
mod tests {
    use super::fullscreen_edge_reveal_should_show;

    #[test]
    fn fullscreen_edge_reveal_hysteresis() {
        // Right edge on a 1920pt wide display starting at x=0:
        assert!(!fullscreen_edge_reveal_should_show(
            1800.0, 0.0, 1920.0, "right", false
        ));
        assert!(fullscreen_edge_reveal_should_show(
            1915.0, 0.0, 1920.0, "right", false
        ));
        // Once revealed, moving onto the 48pt toolbar stays visible, then hides past 64pt:
        assert!(fullscreen_edge_reveal_should_show(
            1870.0, 0.0, 1920.0, "right", true
        ));
        assert!(!fullscreen_edge_reveal_should_show(
            1840.0, 0.0, 1920.0, "right", true
        ));
        // Left edge on a secondary display at x=1920:
        assert!(!fullscreen_edge_reveal_should_show(
            1935.0, 1920.0, 1440.0, "left", false
        ));
        assert!(fullscreen_edge_reveal_should_show(
            1924.0, 1920.0, 1440.0, "left", false
        ));
        assert!(fullscreen_edge_reveal_should_show(
            1975.0, 1920.0, 1440.0, "left", true
        ));
        assert!(!fullscreen_edge_reveal_should_show(
            2000.0, 1920.0, 1440.0, "left", true
        ));
    }
}
