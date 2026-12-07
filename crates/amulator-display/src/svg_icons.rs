#![allow(dead_code)]
#[cfg(target_os = "macos")]
use std::ffi::c_void;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconId {
    Power,
    VolumeUp,
    VolumeDown,
    RotateLeft,
    RotateRight,
    Screenshot,
    Paste,
    InstallApk,
    Zoom,
    Fullscreen,
    Back,
    Home,
    Recents,
    More,
}

impl IconId {
    pub fn svg_source(self) -> (&'static str, bool) {
        match self {
            IconId::Power => (include_str!("../assets/icons/power.svg"), false),
            IconId::VolumeUp => (include_str!("../assets/icons/volume-2.svg"), false),
            IconId::VolumeDown => (include_str!("../assets/icons/volume-1.svg"), false),
            IconId::RotateLeft => (include_str!("../assets/icons/rotate-ccw.svg"), false),
            IconId::RotateRight => (include_str!("../assets/icons/rotate-cw.svg"), false),
            IconId::Screenshot => (include_str!("../assets/icons/camera.svg"), false),
            IconId::Paste => (include_str!("../assets/icons/clipboard-paste.svg"), false),
            IconId::InstallApk => (include_str!("../assets/icons/package-plus.svg"), false),
            IconId::Zoom => (include_str!("../assets/icons/zoom-in.svg"), false),
            IconId::Fullscreen => (include_str!("../assets/icons/maximize-2.svg"), false),
            IconId::Back => (include_str!("../assets/icons/play.svg"), true),
            IconId::Home => (include_str!("../assets/icons/circle.svg"), false),
            IconId::Recents => (include_str!("../assets/icons/square.svg"), false),
            IconId::More => (include_str!("../assets/icons/ellipsis-vertical.svg"), false),
        }
    }
}

#[derive(Debug, Clone)]
enum Seg {
    Move(f64, f64),
    Line(f64, f64),
    Cubic(f64, f64, f64, f64, f64, f64),
    Close,
}

fn parse_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let pat = format!("{name}=\"");
    let idx = tag.find(&pat)?;
    let rest = &tag[idx + pat.len()..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn parse_f64_attr(tag: &str, name: &str) -> Option<f64> {
    parse_attr(tag, name)?.trim().parse::<f64>().ok()
}

fn tokenize_path(d: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = d.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b',' {
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() {
            out.push((b as char).to_string());
            i += 1;
            continue;
        }
        let start = i;
        if b == b'-' || b == b'+' {
            i += 1;
        }
        let mut seen_dot = false;
        while i < bytes.len() {
            let c = bytes[i];
            if c.is_ascii_digit() {
                i += 1;
            } else if c == b'.' && !seen_dot {
                seen_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        if i > start {
            out.push(d[start..i].to_string());
        } else {
            i += 1;
        }
    }
    out
}

/// Converts an SVG elliptical arc `(x1,y1) -> (x2,y2)` into cubic Bezier segments.
#[allow(clippy::too_many_arguments)]
fn arc_to_cubics(
    x1: f64,
    y1: f64,
    rx_in: f64,
    ry_in: f64,
    phi_deg: f64,
    large_arc: bool,
    sweep: bool,
    x2: f64,
    y2: f64,
    out: &mut Vec<Seg>,
) {
    if (x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6 {
        return;
    }
    let mut rx = rx_in.abs();
    let mut ry = ry_in.abs();
    if rx < 1e-6 || ry < 1e-6 {
        out.push(Seg::Line(x2, y2));
        return;
    }
    let phi = phi_deg.to_radians();
    let (sin_p, cos_p) = phi.sin_cos();
    let dx2 = (x1 - x2) * 0.5;
    let dy2 = (y1 - y2) * 0.5;
    let x1p = cos_p * dx2 + sin_p * dy2;
    let y1p = -sin_p * dx2 + cos_p * dy2;

    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }

    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = rx2 * y1p2 + ry2 * x1p2;
    let factor = if den > 1e-12 { (num / den).sqrt() } else { 0.0 };
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let cxp = sign * factor * (rx * y1p / ry);
    let cyp = sign * factor * (-ry * x1p / rx);

    let cx = cos_p * cxp - sin_p * cyp + (x1 + x2) * 0.5;
    let cy = sin_p * cxp + cos_p * cyp + (y1 + y2) * 0.5;

    let vec_angle = |ux: f64, uy: f64, vx: f64, vy: f64| -> f64 {
        let dot = ux * vx + uy * vy;
        let len = ((ux * ux + uy * uy) * (vx * vx + vy * vy))
            .sqrt()
            .max(1e-12);
        let ang = (dot / len).clamp(-1.0, 1.0).acos();
        if ux * vy - uy * vx < 0.0 {
            -ang
        } else {
            ang
        }
    };

    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;

    let theta1 = vec_angle(1.0, 0.0, ux, uy);
    let mut dtheta = vec_angle(ux, uy, vx, vy);
    if !sweep && dtheta > 0.0 {
        dtheta -= std::f64::consts::TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += std::f64::consts::TAU;
    }

    let segs = (dtheta.abs() / (std::f64::consts::FRAC_PI_2))
        .ceil()
        .max(1.0) as usize;
    let delta = dtheta / segs as f64;
    let alpha = (4.0 / 3.0) * (delta * 0.25).tan();

    for i in 0..segs {
        let t1 = theta1 + (i as f64) * delta;
        let t2 = t1 + delta;
        let (s1, c1) = t1.sin_cos();
        let (s2, c2) = t2.sin_cos();
        let p1x = c1 - alpha * s1;
        let p1y = s1 + alpha * c1;
        let p2x = c2 + alpha * s2;
        let p2y = s2 - alpha * c2;
        let map_pt = |px: f64, py: f64| -> (f64, f64) {
            let ex = rx * px;
            let ey = ry * py;
            (cos_p * ex - sin_p * ey + cx, sin_p * ex + cos_p * ey + cy)
        };
        let (q1x, q1y) = map_pt(p1x, p1y);
        let (q2x, q2y) = map_pt(p2x, p2y);
        let (ex, ey) = map_pt(c2, s2);
        out.push(Seg::Cubic(q1x, q1y, q2x, q2y, ex, ey));
    }
}

fn parse_path_d(d: &str, out: &mut Vec<Seg>) {
    let toks = tokenize_path(d);
    let mut idx = 0usize;
    let mut cmd = b'M';
    let mut cx = 0.0f64;
    let mut cy = 0.0f64;
    let mut sx = 0.0f64;
    let mut sy = 0.0f64;

    let next_f = |i: &mut usize| -> Option<f64> {
        let v = toks.get(*i)?.parse::<f64>().ok()?;
        *i += 1;
        Some(v)
    };

    while idx < toks.len() {
        let tok = &toks[idx];
        if tok.len() == 1 && tok.as_bytes()[0].is_ascii_alphabetic() {
            cmd = tok.as_bytes()[0];
            idx += 1;
            if cmd == b'Z' || cmd == b'z' {
                out.push(Seg::Close);
                cx = sx;
                cy = sy;
                continue;
            }
        }
        match cmd {
            b'M' | b'm' => {
                let (Some(x), Some(y)) = (next_f(&mut idx), next_f(&mut idx)) else {
                    break;
                };
                if cmd == b'm' {
                    cx += x;
                    cy += y;
                    cmd = b'l';
                } else {
                    cx = x;
                    cy = y;
                    cmd = b'L';
                }
                sx = cx;
                sy = cy;
                out.push(Seg::Move(cx, cy));
            }
            b'L' | b'l' => {
                let (Some(x), Some(y)) = (next_f(&mut idx), next_f(&mut idx)) else {
                    break;
                };
                if cmd == b'l' {
                    cx += x;
                    cy += y;
                } else {
                    cx = x;
                    cy = y;
                }
                out.push(Seg::Line(cx, cy));
            }
            b'H' | b'h' => {
                let Some(x) = next_f(&mut idx) else { break };
                cx = if cmd == b'h' { cx + x } else { x };
                out.push(Seg::Line(cx, cy));
            }
            b'V' | b'v' => {
                let Some(y) = next_f(&mut idx) else { break };
                cy = if cmd == b'v' { cy + y } else { y };
                out.push(Seg::Line(cx, cy));
            }
            b'A' | b'a' => {
                let (Some(rx), Some(ry), Some(rot), Some(large), Some(sweep), Some(x), Some(y)) = (
                    next_f(&mut idx),
                    next_f(&mut idx),
                    next_f(&mut idx),
                    next_f(&mut idx),
                    next_f(&mut idx),
                    next_f(&mut idx),
                    next_f(&mut idx),
                ) else {
                    break;
                };
                let (nx, ny) = if cmd == b'a' {
                    (cx + x, cy + y)
                } else {
                    (x, y)
                };
                arc_to_cubics(cx, cy, rx, ry, rot, large != 0.0, sweep != 0.0, nx, ny, out);
                cx = nx;
                cy = ny;
            }
            _ => idx += 1,
        }
    }
}

fn parse_svg_segments(svg: &str, flip_x: bool) -> Vec<Seg> {
    let mut segs = Vec::new();
    let mut rest = svg;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('>') else { break };
        let tag = &after[..end];
        rest = &after[end + 1..];

        if tag.starts_with("path ") {
            if let Some(d) = parse_attr(tag, "d") {
                parse_path_d(d, &mut segs);
            }
        } else if tag.starts_with("circle ") {
            if let (Some(cx), Some(cy), Some(r)) = (
                parse_f64_attr(tag, "cx"),
                parse_f64_attr(tag, "cy"),
                parse_f64_attr(tag, "r"),
            ) {
                segs.push(Seg::Move(cx + r, cy));
                arc_to_cubics(cx + r, cy, r, r, 0.0, false, true, cx - r, cy, &mut segs);
                arc_to_cubics(cx - r, cy, r, r, 0.0, false, true, cx + r, cy, &mut segs);
                segs.push(Seg::Close);
            }
        } else if tag.starts_with("rect ") {
            if let (Some(x), Some(y), Some(w), Some(h)) = (
                parse_f64_attr(tag, "x"),
                parse_f64_attr(tag, "y"),
                parse_f64_attr(tag, "width"),
                parse_f64_attr(tag, "height"),
            ) {
                let rx = parse_f64_attr(tag, "rx")
                    .unwrap_or(0.0)
                    .min(w * 0.5)
                    .min(h * 0.5);
                if rx <= 0.01 {
                    segs.push(Seg::Move(x, y));
                    segs.push(Seg::Line(x + w, y));
                    segs.push(Seg::Line(x + w, y + h));
                    segs.push(Seg::Line(x, y + h));
                    segs.push(Seg::Close);
                } else {
                    segs.push(Seg::Move(x + rx, y));
                    segs.push(Seg::Line(x + w - rx, y));
                    arc_to_cubics(
                        x + w - rx,
                        y,
                        rx,
                        rx,
                        0.0,
                        false,
                        true,
                        x + w,
                        y + rx,
                        &mut segs,
                    );
                    segs.push(Seg::Line(x + w, y + h - rx));
                    arc_to_cubics(
                        x + w,
                        y + h - rx,
                        rx,
                        rx,
                        0.0,
                        false,
                        true,
                        x + w - rx,
                        y + h,
                        &mut segs,
                    );
                    segs.push(Seg::Line(x + rx, y + h));
                    arc_to_cubics(
                        x + rx,
                        y + h,
                        rx,
                        rx,
                        0.0,
                        false,
                        true,
                        x,
                        y + h - rx,
                        &mut segs,
                    );
                    segs.push(Seg::Line(x, y + rx));
                    arc_to_cubics(x, y + rx, rx, rx, 0.0, false, true, x + rx, y, &mut segs);
                    segs.push(Seg::Close);
                }
            }
        } else if tag.starts_with("line ") {
            if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                parse_f64_attr(tag, "x1"),
                parse_f64_attr(tag, "y1"),
                parse_f64_attr(tag, "x2"),
                parse_f64_attr(tag, "y2"),
            ) {
                segs.push(Seg::Move(x1, y1));
                segs.push(Seg::Line(x2, y2));
            }
        } else if tag.starts_with("polyline ") || tag.starts_with("polygon ") {
            let is_poly = tag.starts_with("polygon ");
            if let Some(pts_s) = parse_attr(tag, "points") {
                let nums: Vec<f64> = pts_s
                    .split(|c: char| c.is_whitespace() || c == ',')
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| s.parse::<f64>().ok())
                    .collect();
                for (i, pair) in nums.as_chunks::<2>().0.iter().enumerate() {
                    if i == 0 {
                        segs.push(Seg::Move(pair[0], pair[1]));
                    } else {
                        segs.push(Seg::Line(pair[0], pair[1]));
                    }
                }
                if is_poly && nums.len() >= 4 {
                    segs.push(Seg::Close);
                }
            }
        }
    }
    if flip_x {
        for s in &mut segs {
            match s {
                Seg::Move(x, _) | Seg::Line(x, _) => *x = 24.0 - *x,
                Seg::Cubic(x1, _, x2, _, x3, _) => {
                    *x1 = 24.0 - *x1;
                    *x2 = 24.0 - *x2;
                    *x3 = 24.0 - *x3;
                }
                Seg::Close => {}
            }
        }
    }
    segs
}

/// Renders a bundled 24x24 Lucide SVG into a 2x Retina macOS template `NSImage*` (`20x20` pt).
#[cfg(target_os = "macos")]
pub(crate) unsafe fn make_template_icon(id: IconId) -> *mut c_void {
    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGBitmapContextCreateImage(ctx: *mut c_void) -> *mut c_void;
        fn CGContextRelease(ctx: *mut c_void);
        fn CGImageRelease(img: *mut c_void);
        fn CGContextSetRGBStrokeColor(ctx: *mut c_void, r: f64, g: f64, b: f64, a: f64);
        fn CGContextSetLineWidth(ctx: *mut c_void, width: f64);
        fn CGContextSetLineCap(ctx: *mut c_void, cap: i32);
        fn CGContextSetLineJoin(ctx: *mut c_void, join: i32);
        fn CGContextBeginPath(ctx: *mut c_void);
        fn CGContextMoveToPoint(ctx: *mut c_void, x: f64, y: f64);
        fn CGContextAddLineToPoint(ctx: *mut c_void, x: f64, y: f64);
        fn CGContextAddCurveToPoint(
            ctx: *mut c_void,
            cp1x: f64,
            cp1y: f64,
            cp2x: f64,
            cp2y: f64,
            x: f64,
            y: f64,
        );
        fn CGContextClosePath(ctx: *mut c_void);
        fn CGContextStrokePath(ctx: *mut c_void);
    }
    extern "C" {
        fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
        fn sel_registerName(name: *const std::ffi::c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    let (svg, flip_x) = id.svg_source();
    let segs = parse_svg_segments(svg, flip_x);

    const PX: usize = 40; // 2x Retina for 20pt icon
    const SCALE: f64 = (PX as f64) / 24.0;
    let cs = CGColorSpaceCreateDeviceRGB();
    if cs.is_null() {
        return std::ptr::null_mut();
    }
    let ctx = CGBitmapContextCreate(
        std::ptr::null_mut(),
        PX,
        PX,
        8,
        PX * 4,
        cs,
        1, /* kCGImageAlphaPremultipliedLast */
    );
    CGColorSpaceRelease(cs);
    if ctx.is_null() {
        return std::ptr::null_mut();
    }

    CGContextSetRGBStrokeColor(ctx, 0.0, 0.0, 0.0, 1.0);
    CGContextSetLineWidth(ctx, 2.0 * SCALE);
    CGContextSetLineCap(ctx, 1); // kCGLineCapRound
    CGContextSetLineJoin(ctx, 1); // kCGLineJoinRound
    CGContextBeginPath(ctx);

    let map_y = |y: f64| -> f64 { (24.0 - y) * SCALE };
    for s in segs {
        match s {
            Seg::Move(x, y) => CGContextMoveToPoint(ctx, x * SCALE, map_y(y)),
            Seg::Line(x, y) => CGContextAddLineToPoint(ctx, x * SCALE, map_y(y)),
            Seg::Cubic(x1, y1, x2, y2, x, y) => CGContextAddCurveToPoint(
                ctx,
                x1 * SCALE,
                map_y(y1),
                x2 * SCALE,
                map_y(y2),
                x * SCALE,
                map_y(y),
            ),
            Seg::Close => CGContextClosePath(ctx),
        }
    }
    CGContextStrokePath(ctx);

    let cg_img = CGBitmapContextCreateImage(ctx);
    CGContextRelease(ctx);
    if cg_img.is_null() {
        return std::ptr::null_mut();
    }

    let ns_img_cls = objc_getClass(c"NSImage".as_ptr());
    let alloc_fn: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let init_cg: extern "C" fn(*mut c_void, *mut c_void, *mut c_void, CGSize) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let set_bool: extern "C" fn(*mut c_void, *mut c_void, i8) =
        std::mem::transmute(objc_msgSend as *const ());

    let ns_img = init_cg(
        alloc_fn(ns_img_cls, sel_registerName(c"alloc".as_ptr())),
        sel_registerName(c"initWithCGImage:size:".as_ptr()),
        cg_img,
        CGSize {
            width: 20.0,
            height: 20.0,
        },
    );
    CGImageRelease(cg_img);
    if !ns_img.is_null() {
        set_bool(ns_img, sel_registerName(c"setTemplate:".as_ptr()), 1);
    }
    ns_img
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn rasterize_icon_alpha(id: IconId, size: usize) -> Vec<u8> {
    let (svg, flip_x) = id.svg_source();
    let segs = parse_svg_segments(svg, flip_x);
    let mut alpha = vec![0u8; size * size];
    let scale = size as f64 / 24.0;
    let stroke_r = (0.9 * scale).max(0.8);
    let mut plot_seg = |x0: f64, y0: f64, x1: f64, y1: f64| {
        let steps = ((x1 - x0).hypot(y1 - y0) * scale * 2.0).ceil().max(1.0) as usize;
        for s in 0..=steps {
            let t = s as f64 / steps as f64;
            let px = (x0 + (x1 - x0) * t) * scale;
            let py = (y0 + (y1 - y0) * t) * scale;
            let ix0 = (px - stroke_r).floor().max(0.0) as isize;
            let ix1 = (px + stroke_r).ceil().min((size - 1) as f64) as isize;
            let iy0 = (py - stroke_r).floor().max(0.0) as isize;
            let iy1 = (py + stroke_r).ceil().min((size - 1) as f64) as isize;
            for iy in iy0..=iy1 {
                for ix in ix0..=ix1 {
                    let dist = ((ix as f64 + 0.5) - px).hypot((iy as f64 + 0.5) - py);
                    if dist <= stroke_r {
                        let a = (((stroke_r - dist + 0.5).clamp(0.0, 1.0)) * 255.0) as u8;
                        let idx = (iy as usize) * size + (ix as usize);
                        alpha[idx] = alpha[idx].max(a);
                    }
                }
            }
        }
    };

    let (mut cx, mut cy, mut sx, mut sy) = (0.0, 0.0, 0.0, 0.0);
    for seg in segs {
        match seg {
            Seg::Move(x, y) => {
                cx = x;
                cy = y;
                sx = x;
                sy = y;
            }
            Seg::Line(x, y) => {
                plot_seg(cx, cy, x, y);
                cx = x;
                cy = y;
            }
            Seg::Cubic(x1, y1, x2, y2, x3, y3) => {
                let (mut px, mut py) = (cx, cy);
                for i in 1..=12 {
                    let t = i as f64 / 12.0;
                    let mt = 1.0 - t;
                    let nx = mt * mt * mt * cx
                        + 3.0 * mt * mt * t * x1
                        + 3.0 * mt * t * t * x2
                        + t * t * t * x3;
                    let ny = mt * mt * mt * cy
                        + 3.0 * mt * mt * t * y1
                        + 3.0 * mt * t * t * y2
                        + t * t * t * y3;
                    plot_seg(px, py, nx, ny);
                    px = nx;
                    py = ny;
                }
                cx = x3;
                cy = y3;
            }
            Seg::Close => {
                plot_seg(cx, cy, sx, sy);
                cx = sx;
                cy = sy;
            }
        }
    }
    alpha
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_bundled_lucide_icons_parse_non_empty() {
        for id in [
            IconId::Power,
            IconId::VolumeUp,
            IconId::VolumeDown,
            IconId::RotateLeft,
            IconId::RotateRight,
            IconId::Screenshot,
            IconId::Paste,
            IconId::InstallApk,
            IconId::Zoom,
            IconId::Fullscreen,
            IconId::Back,
            IconId::Home,
            IconId::Recents,
            IconId::More,
        ] {
            let (svg, flip) = id.svg_source();
            let segs = parse_svg_segments(svg, flip);
            assert!(!segs.is_empty(), "icon {id:?} produced no segments");
        }
    }
}
