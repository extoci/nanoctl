//! 1:1 Sony DualSense (CFI-ZCT1W) live-animated vector renderer built natively
//! with GPUI `canvas` + `PathBuilder`, using exact traced paths from
//! `dualsense_paths` (MPL-2.0) tinted dynamically by the controller's detected
//! serial colorway.

use crate::controller_hub::ControllerState;
use crate::dualsense::{DualSenseColorway, LightbarBrightness, MuteLedMode};
use crate::dualsense_paths as p;
use gpui::{
    AnyElement, Bounds, Hsla, PathBuilder, Pixels, Point, Rgba, Window, canvas, point, prelude::*,
    px,
};

#[derive(Clone, Copy)]
struct CanvasXform {
    ox: f32,
    oy: f32,
    s: f32,
}

impl CanvasXform {
    fn from_bounds(bounds: Bounds<Pixels>, shake: (f32, f32)) -> Self {
        let bw = f32::from(bounds.size.width).max(1.0);
        let bh = f32::from(bounds.size.height).max(1.0);
        // Leave breathing room around the 1000x792 viewBox so controller edges never clip
        let s = (bw / p::VIEWBOX_W).min(bh / p::VIEWBOX_H) * 0.88;
        let ox = f32::from(bounds.origin.x) + (bw - p::VIEWBOX_W * s) * 0.5 + shake.0 * s;
        let oy = f32::from(bounds.origin.y) + (bh - p::VIEWBOX_H * s) * 0.5 + shake.1 * s;
        Self { ox, oy, s }
    }

    #[inline]
    fn pt(&self, x: f32, y: f32) -> Point<Pixels> {
        point(px(self.ox + x * self.s), px(self.oy + y * self.s))
    }

    #[inline]
    fn w(&self, v: f32) -> Pixels {
        px((v * self.s).max(0.75))
    }
}

#[inline]
fn hex(c: u32, a: f32) -> Hsla {
    Rgba {
        r: ((c >> 16) & 0xff) as f32 / 255.0,
        g: ((c >> 8) & 0xff) as f32 / 255.0,
        b: (c & 0xff) as f32 / 255.0,
        a: a.clamp(0.0, 1.0),
    }
    .into()
}

#[inline]
fn rgb_a(r: u8, g: u8, b: u8, a: f32) -> Hsla {
    Rgba {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: a.clamp(0.0, 1.0),
    }
    .into()
}

#[inline]
fn lerp_rgb(c0: u32, c1: u32, t: f32, a: f32) -> Hsla {
    let t = t.clamp(0.0, 1.0);
    let r0 = ((c0 >> 16) & 0xff) as f32;
    let g0 = ((c0 >> 8) & 0xff) as f32;
    let b0 = (c0 & 0xff) as f32;
    let r1 = ((c1 >> 16) & 0xff) as f32;
    let g1 = ((c1 >> 8) & 0xff) as f32;
    let b1 = (c1 & 0xff) as f32;
    Rgba {
        r: (r0 + (r1 - r0) * t) / 255.0,
        g: (g0 + (g1 - g0) * t) / 255.0,
        b: (b0 + (b1 - b0) * t) / 255.0,
        a: a.clamp(0.0, 1.0),
    }
    .into()
}

/// Parse a pre-flattened absolute SVG path (`M`, `L`, `C`, `Z`) into a GPUI `PathBuilder`.
fn build_svg_path(xf: &CanvasXform, d: &str, dy: f32, stroke_w: Option<f32>) -> PathBuilder {
    let mut b = match stroke_w {
        Some(w) => PathBuilder::stroke(xf.w(w)),
        None => PathBuilder::fill(),
    };
    let mut it = d.split_ascii_whitespace();
    let next_f = |iter: &mut std::str::SplitAsciiWhitespace<'_>| -> f32 {
        iter.next()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(0.0)
    };
    while let Some(tok) = it.next() {
        match tok {
            "M" => {
                let x = next_f(&mut it);
                let y = next_f(&mut it) + dy;
                b.move_to(xf.pt(x, y));
            }
            "L" => {
                let x = next_f(&mut it);
                let y = next_f(&mut it) + dy;
                b.line_to(xf.pt(x, y));
            }
            "C" => {
                let x1 = next_f(&mut it);
                let y1 = next_f(&mut it) + dy;
                let x2 = next_f(&mut it);
                let y2 = next_f(&mut it) + dy;
                let x = next_f(&mut it);
                let y = next_f(&mut it) + dy;
                b.cubic_bezier_to(xf.pt(x, y), xf.pt(x1, y1), xf.pt(x2, y2));
            }
            "Z" => b.close(),
            _ => {}
        }
    }
    b
}

fn fill_svg(w: &mut Window, xf: &CanvasXform, d: &str, dy: f32, color: Hsla) {
    if let Ok(path) = build_svg_path(xf, d, dy, None).build() {
        w.paint_path(path, color);
    }
}

fn stroke_svg(w: &mut Window, xf: &CanvasXform, d: &str, dy: f32, width: f32, color: Hsla) {
    if let Ok(path) = build_svg_path(xf, d, dy, Some(width)).build() {
        w.paint_path(path, color);
    }
}

fn fill_circle(w: &mut Window, xf: &CanvasXform, cx: f32, cy: f32, r: f32, color: Hsla) {
    let k = r * 0.552_284_8;
    let mut b = PathBuilder::fill();
    b.move_to(xf.pt(cx, cy - r));
    b.cubic_bezier_to(
        xf.pt(cx + r, cy),
        xf.pt(cx + k, cy - r),
        xf.pt(cx + r, cy - k),
    );
    b.cubic_bezier_to(
        xf.pt(cx, cy + r),
        xf.pt(cx + r, cy + k),
        xf.pt(cx + k, cy + r),
    );
    b.cubic_bezier_to(
        xf.pt(cx - r, cy),
        xf.pt(cx - k, cy + r),
        xf.pt(cx - r, cy + k),
    );
    b.cubic_bezier_to(
        xf.pt(cx, cy - r),
        xf.pt(cx - r, cy - k),
        xf.pt(cx - k, cy - r),
    );
    b.close();
    if let Ok(path) = b.build() {
        w.paint_path(path, color);
    }
}

fn stroke_circle(
    w: &mut Window,
    xf: &CanvasXform,
    cx: f32,
    cy: f32,
    r: f32,
    width: f32,
    color: Hsla,
) {
    let k = r * 0.552_284_8;
    let mut b = PathBuilder::stroke(xf.w(width));
    b.move_to(xf.pt(cx, cy - r));
    b.cubic_bezier_to(
        xf.pt(cx + r, cy),
        xf.pt(cx + k, cy - r),
        xf.pt(cx + r, cy - k),
    );
    b.cubic_bezier_to(
        xf.pt(cx, cy + r),
        xf.pt(cx + r, cy + k),
        xf.pt(cx + k, cy + r),
    );
    b.cubic_bezier_to(
        xf.pt(cx - r, cy),
        xf.pt(cx - k, cy + r),
        xf.pt(cx - r, cy + k),
    );
    b.cubic_bezier_to(
        xf.pt(cx, cy - r),
        xf.pt(cx - r, cy - k),
        xf.pt(cx - k, cy - r),
    );
    b.close();
    if let Ok(path) = b.build() {
        w.paint_path(path, color);
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_line(
    w: &mut Window,
    xf: &CanvasXform,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    width: f32,
    color: Hsla,
) {
    let mut b = PathBuilder::stroke(xf.w(width));
    b.move_to(xf.pt(x0, y0));
    b.line_to(xf.pt(x1, y1));
    if let Ok(path) = b.build() {
        w.paint_path(path, color);
    }
}

fn paint_shoulders(w: &mut Window, xf: &CanvasXform, ctrl: &ControllerState) {
    let l2 = ctrl.l2_analog as f32 / 255.0;
    let r2 = ctrl.r2_analog as f32 / 255.0;

    // L2 & R2 triggers depress smoothly into the body as pulled
    let l2_dy = l2 * 26.0;
    let r2_dy = r2 * 26.0;
    fill_svg(
        w,
        xf,
        p::BUTTONS_L2_TOP,
        l2_dy,
        lerp_rgb(0x2c303a, 0x3b82f6, l2, 1.0),
    );
    fill_svg(
        w,
        xf,
        p::BUTTONS_L2_BOTTOM,
        l2_dy,
        lerp_rgb(0x181b21, 0x2563eb, l2, 1.0),
    );
    stroke_svg(
        w,
        xf,
        p::BUTTONS_L2_TOP,
        l2_dy,
        1.4,
        if l2 > 0.04 {
            hex(0x93c5fd, 0.75)
        } else {
            hex(0xffffff, 0.14)
        },
    );

    fill_svg(
        w,
        xf,
        p::BUTTONS_R2_TOP,
        r2_dy,
        lerp_rgb(0x2c303a, 0x3b82f6, r2, 1.0),
    );
    fill_svg(
        w,
        xf,
        p::BUTTONS_R2_BOTTOM,
        r2_dy,
        lerp_rgb(0x181b21, 0x2563eb, r2, 1.0),
    );
    stroke_svg(
        w,
        xf,
        p::BUTTONS_R2_TOP,
        r2_dy,
        1.4,
        if r2 > 0.04 {
            hex(0x93c5fd, 0.75)
        } else {
            hex(0xffffff, 0.14)
        },
    );

    // L1 & R1 bumpers
    let l1_dy = if ctrl.buttons.l1 { 8.0 } else { 0.0 };
    let r1_dy = if ctrl.buttons.r1 { 8.0 } else { 0.0 };
    fill_svg(
        w,
        xf,
        p::BUTTONS_L1_TOP,
        l1_dy,
        hex(if ctrl.buttons.l1 { 0x3b82f6 } else { 0x1a1d24 }, 1.0),
    );
    fill_svg(
        w,
        xf,
        p::BUTTONS_L1_BOTTOM,
        l1_dy,
        hex(if ctrl.buttons.l1 { 0x60a5fa } else { 0x2d313b }, 1.0),
    );
    fill_svg(
        w,
        xf,
        p::BUTTONS_R1_TOP,
        r1_dy,
        hex(if ctrl.buttons.r1 { 0x3b82f6 } else { 0x1a1d24 }, 1.0),
    );
    fill_svg(
        w,
        xf,
        p::BUTTONS_R1_BOTTOM,
        r1_dy,
        hex(if ctrl.buttons.r1 { 0x60a5fa } else { 0x2d313b }, 1.0),
    );
}

fn paint_shell_and_lightbar(
    w: &mut Window,
    xf: &CanvasXform,
    ctrl: &ControllerState,
    cw: DualSenseColorway,
) {
    // 1. Back grip edges
    fill_svg(w, xf, p::BACK_PLATE_LEFT_BACK, 0.0, hex(cw.shell_lo, 1.0));
    fill_svg(w, xf, p::BACK_PLATE_RIGHT_BACK, 0.0, hex(cw.shell_lo, 1.0));

    // 2. Iconic DualSense matte black lower middle plate sweeping down both inner handles
    fill_svg(w, xf, p::MIDDLE_PLATE_BLACK_PLATE, 0.0, hex(cw.trim, 1.0));
    stroke_svg(
        w,
        xf,
        p::MIDDLE_PLATE_BLACK_PLATE,
        0.0,
        1.4,
        hex(0xffffff, 0.08),
    );

    // 3. Outer face-plate left & right shells colored to detected DualSense colorway
    let shell_edge = hex(
        if cw.light_shell { 0x000000 } else { 0xffffff },
        if cw.light_shell { 0.22 } else { 0.14 },
    );
    fill_svg(w, xf, p::FACE_PLATE_LEFT_HANDLE, 0.0, hex(cw.shell, 1.0));
    stroke_svg(w, xf, p::FACE_PLATE_LEFT_HANDLE, 0.0, 1.5, shell_edge);
    fill_svg(w, xf, p::FACE_PLATE_RIGHT_HANDLE, 0.0, hex(cw.shell, 1.0));
    stroke_svg(w, xf, p::FACE_PLATE_RIGHT_HANDLE, 0.0, 1.5, shell_edge);

    // 4. Exact 1:1 U-shaped lightbar hugging the sides & bottom of the touchpad
    let [r, g, b] = ctrl.output.lightbar_rgb;
    let br = match ctrl.output.lightbar_brightness {
        LightbarBrightness::High => 1.0,
        LightbarBrightness::Medium => 0.56,
        LightbarBrightness::Low => 0.24,
    };
    let lr = (r as f32 * br).round() as u8;
    let lg = (g as f32 * br).round() as u8;
    let lb = (b as f32 * br).round() as u8;
    // Clean luminous lightbar core + subtle halo (avoid wide miter spikes at the sharp top tips)
    stroke_svg(w, xf, p::LIGHTBAR, 0.0, 4.5, rgb_a(lr, lg, lb, 0.34 * br));
    fill_svg(w, xf, p::LIGHTBAR, 0.0, rgb_a(lr, lg, lb, 0.96));

    // 5. Exact 1:1 curved-top trapezoidal touchpad
    let pad_dy = if ctrl.buttons.touchpad { 2.5 } else { 0.0 };
    fill_svg(w, xf, p::TOUCHPAD, pad_dy, hex(cw.touchpad, 1.0));
    if ctrl.buttons.touchpad {
        fill_svg(w, xf, p::TOUCHPAD, pad_dy, rgb_a(lr, lg, lb, 0.22));
    }
    stroke_svg(w, xf, p::TOUCHPAD, pad_dy, 1.5, shell_edge);

    // Subtle touchpad crosshair guides
    let grid_c = hex(if cw.light_shell { 0x000000 } else { 0xffffff }, 0.06);
    stroke_line(w, xf, 500.0, 152.0, 500.0, 344.0, 1.0, grid_c);
    stroke_line(w, xf, 326.0, 248.0, 674.0, 248.0, 1.0, grid_c);

    // Live 2-finger touch contacts mapped to the exact touchpad interior
    let touch_colors = [0x3b82f6_u32, 0xa855f7_u32];
    for (idx, tp) in ctrl.touches.iter().enumerate() {
        if !tp.active {
            continue;
        }
        let tx = 326.0 + tp.norm_x() * (674.0 - 326.0);
        let ty = 156.0 + tp.norm_y() * (338.0 - 156.0);
        let c = touch_colors[idx % 2];
        stroke_line(w, xf, 324.0, ty, 676.0, ty, 1.0, hex(c, 0.30));
        stroke_line(w, xf, tx, 154.0, tx, 342.0, 1.0, hex(c, 0.30));
        fill_circle(w, xf, tx, ty, 20.0, hex(c, 0.22));
        stroke_circle(w, xf, tx, ty, 13.0, 2.2, hex(c, 0.95));
        fill_circle(w, xf, tx, ty, 5.5, hex(0xffffff, 0.96));
    }

    // 5 Player Indicator LEDs along the dark lower lightbar channel directly beneath the touchpad
    for i in 0..5u8 {
        let on = (ctrl.output.player_leds & (1 << i)) != 0;
        let lx = 456.0 + i as f32 * 22.0;
        let ly = 359.5;
        if on {
            fill_circle(w, xf, lx, ly, 7.5, hex(0x93c5fd, 0.42));
            fill_circle(w, xf, lx, ly, 3.2, hex(0xffffff, 0.98));
        } else {
            fill_circle(w, xf, lx, ly, 2.4, hex(0xffffff, 0.16));
        }
    }
}

fn paint_center_console(
    w: &mut Window,
    xf: &CanvasXform,
    ctrl: &ControllerState,
    cw: DualSenseColorway,
    elapsed_secs: f32,
) {
    // 1. Exact 9-dot speaker pinhole grille right under the touchpad
    let holes = [
        p::MIDDLE_PLATE_AUDIO_HOLES_HOLE_TOP_1,
        p::MIDDLE_PLATE_AUDIO_HOLES_HOLE_TOP_2,
        p::MIDDLE_PLATE_AUDIO_HOLES_HOLE_TOP_3,
        p::MIDDLE_PLATE_AUDIO_HOLES_HOLE_TOP_4,
        p::MIDDLE_PLATE_AUDIO_HOLES_HOLE_TOP_5,
        p::MIDDLE_PLATE_AUDIO_HOLES_HOLE_BOTTOM_1,
        p::MIDDLE_PLATE_AUDIO_HOLES_HOLE_BOTTOM_2,
        p::MIDDLE_PLATE_AUDIO_HOLES_HOLE_BOTTOM_3,
        p::MIDDLE_PLATE_AUDIO_HOLES_HOLE_BOTTOM_4,
    ];
    for (cx, cy, r, _) in holes {
        fill_circle(w, xf, cx, cy, r, hex(0x050608, 0.96));
    }

    // 2. Exact 1:1 PlayStation logo button
    let ps_fill = if ctrl.buttons.ps {
        hex(0x3b82f6, 1.0)
    } else {
        hex(0x3a3f4a, 1.0)
    };
    let ps_edge = if ctrl.buttons.ps {
        hex(0xbfdbfe, 0.95)
    } else {
        hex(0x08090c, 0.9)
    };
    if ctrl.buttons.ps {
        stroke_svg(
            w,
            xf,
            p::BUTTONS_PS_BTN_PS_LOGO_FRONT,
            0.0,
            10.0,
            hex(0x3b82f6, 0.35),
        );
    }
    fill_svg(w, xf, p::BUTTONS_PS_BTN_PS_LOGO_BACK, 0.0, ps_fill);
    stroke_svg(w, xf, p::BUTTONS_PS_BTN_PS_LOGO_BACK, 0.0, 1.4, ps_edge);
    fill_svg(w, xf, p::BUTTONS_PS_BTN_PS_LOGO_FRONT, 0.0, ps_fill);
    stroke_svg(w, xf, p::BUTTONS_PS_BTN_PS_LOGO_FRONT, 0.0, 1.4, ps_edge);

    // 3. Exact 1:1 Mute button & amber LED glow
    let mute_glow = match ctrl.output.mute_led {
        MuteLedMode::Off => 0.0,
        MuteLedMode::Solid => 1.0,
        MuteLedMode::Pulse => (elapsed_secs * 3.8).sin() * 0.45 + 0.55,
    };
    if mute_glow > 0.02 || ctrl.buttons.mute {
        let a = if ctrl.buttons.mute {
            0.45
        } else {
            0.38 * mute_glow
        };
        stroke_svg(w, xf, p::BUTTONS_MUTE_BTN, 0.0, 10.0, hex(0xf59e0b, a));
    }
    let mute_fill = if mute_glow > 0.02 {
        hex(0xfbbf24, 0.35 + 0.65 * mute_glow)
    } else if ctrl.buttons.mute {
        hex(0xf59e0b, 1.0)
    } else {
        hex(0x2f333d, 1.0)
    };
    fill_svg(w, xf, p::BUTTONS_MUTE_BTN, 0.0, mute_fill);
    stroke_svg(w, xf, p::BUTTONS_MUTE_BTN, 0.0, 1.3, hex(0x090a0d, 0.9));

    // 4. Create & Options buttons + authentic radiating lines & 3-bar glyphs
    let sym_c = hex(cw.glyph, 0.85);
    for d in [
        p::FACE_PLATE_SHARE_SYMBOL_SHARE_LEFT,
        p::FACE_PLATE_SHARE_SYMBOL_SHARE_CENTER,
        p::FACE_PLATE_SHARE_SYMBOL_SHARE_RIGHT,
        p::FACE_PLATE_START_SYM_START_TOP,
        p::FACE_PLATE_START_SYM_START_MIDDLE,
        p::FACE_PLATE_START_SYM_START_BOTTOM,
    ] {
        stroke_svg(w, xf, d, 0.0, 2.0, sym_c);
    }

    let btn_border = hex(
        if cw.light_shell { 0x4b5563 } else { 0xffffff },
        if cw.light_shell { 0.65 } else { 0.25 },
    );
    fill_svg(
        w,
        xf,
        p::BUTTONS_SHARE_BTN,
        if ctrl.buttons.create { 2.0 } else { 0.0 },
        hex(
            if ctrl.buttons.create {
                0x3b82f6
            } else {
                cw.buttons
            },
            1.0,
        ),
    );
    stroke_svg(
        w,
        xf,
        p::BUTTONS_SHARE_BTN,
        if ctrl.buttons.create { 2.0 } else { 0.0 },
        2.0,
        if ctrl.buttons.create {
            hex(0x93c5fd, 0.95)
        } else {
            btn_border
        },
    );
    fill_svg(
        w,
        xf,
        p::BUTTONS_START_BTN,
        if ctrl.buttons.options { 2.0 } else { 0.0 },
        hex(
            if ctrl.buttons.options {
                0x3b82f6
            } else {
                cw.buttons
            },
            1.0,
        ),
    );
    stroke_svg(
        w,
        xf,
        p::BUTTONS_START_BTN,
        if ctrl.buttons.options { 2.0 } else { 0.0 },
        2.0,
        if ctrl.buttons.options {
            hex(0x93c5fd, 0.95)
        } else {
            btn_border
        },
    );
}

fn paint_dpad(w: &mut Window, xf: &CanvasXform, ctrl: &ControllerState, cw: DualSenseColorway) {
    let border = hex(
        if cw.light_shell { 0x525866 } else { 0xffffff },
        if cw.light_shell { 0.62 } else { 0.24 },
    );
    let items = [
        (
            ctrl.buttons.dpad_up,
            p::BUTTONS_DPAD_DPAD_UP_DPAD_BG,
            p::BUTTONS_DPAD_DPAD_UP_DPAD_ARROW,
        ),
        (
            ctrl.buttons.dpad_down,
            p::BUTTONS_DPAD_DPAD_DOWN_DPAD_BG,
            p::BUTTONS_DPAD_DPAD_DOWN_DPAD_ARROW,
        ),
        (
            ctrl.buttons.dpad_left,
            p::BUTTONS_DPAD_DPAD_LEFT_DPAD_BG,
            p::BUTTONS_DPAD_DPAD_LEFT_DPAD_ARROW,
        ),
        (
            ctrl.buttons.dpad_right,
            p::BUTTONS_DPAD_DPAD_RIGHT_DPAD_BG,
            p::BUTTONS_DPAD_DPAD_RIGHT_DPAD_ARROW,
        ),
    ];
    for (pressed, bg_path, arrow_path) in items {
        let dy = if pressed { 2.2 } else { 0.0 };
        if pressed {
            stroke_svg(w, xf, bg_path, dy, 9.0, hex(0x3b82f6, 0.30));
        }
        fill_svg(
            w,
            xf,
            bg_path,
            dy,
            hex(if pressed { 0x3b82f6 } else { cw.buttons }, 1.0),
        );
        stroke_svg(
            w,
            xf,
            bg_path,
            dy,
            2.4,
            if pressed { hex(0xbfdbfe, 0.95) } else { border },
        );
        fill_svg(
            w,
            xf,
            arrow_path,
            dy,
            if pressed {
                hex(0xffffff, 1.0)
            } else {
                hex(cw.glyph, 0.9)
            },
        );
    }
}

fn paint_face_buttons(
    w: &mut Window,
    xf: &CanvasXform,
    ctrl: &ControllerState,
    cw: DualSenseColorway,
) {
    let border = hex(
        if cw.light_shell { 0x525866 } else { 0xffffff },
        if cw.light_shell { 0.62 } else { 0.24 },
    );

    // Triangle
    {
        let (cx, cy, r, _) = p::BUTTONS_FACE_BUTTONS_TRIAG_BTN_TRIAG_BG;
        let pressed = ctrl.buttons.triangle;
        let dy = if pressed { 2.5 } else { 0.0 };
        if pressed {
            fill_circle(w, xf, cx, cy + dy, r + 9.0, hex(0x34d399, 0.28));
        }
        fill_circle(
            w,
            xf,
            cx,
            cy + dy,
            r,
            hex(if pressed { 0x10b981 } else { cw.buttons }, 1.0),
        );
        stroke_circle(
            w,
            xf,
            cx,
            cy + dy,
            r,
            2.6,
            if pressed { hex(0xa7f3d0, 0.95) } else { border },
        );
        stroke_svg(
            w,
            xf,
            p::BUTTONS_FACE_BUTTONS_TRIAG_BTN_TRIAG_SYM,
            dy,
            3.0,
            if pressed {
                hex(0xffffff, 1.0)
            } else {
                hex(cw.glyph, 0.92)
            },
        );
    }

    // Circle
    {
        let (cx, cy, r, _) = p::BUTTONS_FACE_BUTTONS_CIRCLE_BTN_CIRCLE_BG;
        let (sx, sy, sr, _) = p::BUTTONS_FACE_BUTTONS_CIRCLE_BTN_CIRCLE_SYM;
        let pressed = ctrl.buttons.circle;
        let dy = if pressed { 2.5 } else { 0.0 };
        if pressed {
            fill_circle(w, xf, cx, cy + dy, r + 9.0, hex(0xf87171, 0.28));
        }
        fill_circle(
            w,
            xf,
            cx,
            cy + dy,
            r,
            hex(if pressed { 0xef4444 } else { cw.buttons }, 1.0),
        );
        stroke_circle(
            w,
            xf,
            cx,
            cy + dy,
            r,
            2.6,
            if pressed { hex(0xfecaca, 0.95) } else { border },
        );
        stroke_circle(
            w,
            xf,
            sx,
            sy + dy,
            sr,
            3.0,
            if pressed {
                hex(0xffffff, 1.0)
            } else {
                hex(cw.glyph, 0.92)
            },
        );
    }

    // Cross
    {
        let (cx, cy, r, _) = p::BUTTONS_FACE_BUTTONS_X_BTN_X_BG;
        let pressed = ctrl.buttons.cross;
        let dy = if pressed { 2.5 } else { 0.0 };
        if pressed {
            fill_circle(w, xf, cx, cy + dy, r + 9.0, hex(0x60a5fa, 0.28));
        }
        fill_circle(
            w,
            xf,
            cx,
            cy + dy,
            r,
            hex(if pressed { 0x3b82f6 } else { cw.buttons }, 1.0),
        );
        stroke_circle(
            w,
            xf,
            cx,
            cy + dy,
            r,
            2.6,
            if pressed { hex(0xbfdbfe, 0.95) } else { border },
        );
        let sym_c = if pressed {
            hex(0xffffff, 1.0)
        } else {
            hex(cw.glyph, 0.92)
        };
        for d in [
            p::BUTTONS_FACE_BUTTONS_X_BTN_X_SYM_X_TOP_LEFT,
            p::BUTTONS_FACE_BUTTONS_X_BTN_X_SYM_X_TOP_RIGHT,
            p::BUTTONS_FACE_BUTTONS_X_BTN_X_SYM_X_BOTTOM_LEFT,
            p::BUTTONS_FACE_BUTTONS_X_BTN_X_SYM_X_BOTTOM_RIGHT,
        ] {
            stroke_svg(w, xf, d, dy, 3.0, sym_c);
        }
    }

    // Square
    {
        let (cx, cy, r, _) = p::BUTTONS_FACE_BUTTONS_QUAD_BTN_QUAD_BG;
        let (rx, ry, rw, rh) = p::BUTTONS_FACE_BUTTONS_QUAD_BTN_QUAD_SYM;
        let pressed = ctrl.buttons.square;
        let dy = if pressed { 2.5 } else { 0.0 };
        if pressed {
            fill_circle(w, xf, cx, cy + dy, r + 9.0, hex(0xd946ef, 0.28));
        }
        fill_circle(
            w,
            xf,
            cx,
            cy + dy,
            r,
            hex(if pressed { 0xc026d3 } else { cw.buttons }, 1.0),
        );
        stroke_circle(
            w,
            xf,
            cx,
            cy + dy,
            r,
            2.6,
            if pressed { hex(0xf5d0fe, 0.95) } else { border },
        );
        let mut sq = PathBuilder::stroke(xf.w(3.0));
        sq.move_to(xf.pt(rx, ry + dy));
        sq.line_to(xf.pt(rx + rw, ry + dy));
        sq.line_to(xf.pt(rx + rw, ry + rh + dy));
        sq.line_to(xf.pt(rx, ry + rh + dy));
        sq.close();
        if let Ok(path) = sq.build() {
            w.paint_path(
                path,
                if pressed {
                    hex(0xffffff, 1.0)
                } else {
                    hex(cw.glyph, 0.92)
                },
            );
        }
    }
}

fn paint_thumbstick(
    w: &mut Window,
    xf: &CanvasXform,
    hole: (f32, f32, f32, f32),
    stick: [f32; 2],
    clicked: bool,
) {
    let (cx, cy, well_r, _) = hole;
    let cap_r = well_r * 0.78;
    let travel = well_r * 0.44;

    // Deep recessed socket
    fill_circle(w, xf, cx, cy, well_r, hex(0x06070a, 1.0));
    stroke_circle(
        w,
        xf,
        cx,
        cy,
        well_r,
        2.0,
        if clicked {
            hex(0x60a5fa, 0.92)
        } else {
            hex(0xffffff, 0.12)
        },
    );
    // Faint socket crosshairs
    stroke_line(
        w,
        xf,
        cx - well_r + 8.0,
        cy,
        cx + well_r - 8.0,
        cy,
        1.0,
        hex(0xffffff, 0.06),
    );
    stroke_line(
        w,
        xf,
        cx,
        cy - well_r + 8.0,
        cx,
        cy + well_r - 8.0,
        1.0,
        hex(0xffffff, 0.06),
    );

    let sx = cx + stick[0].clamp(-1.0, 1.0) * travel;
    let sy = cy + stick[1].clamp(-1.0, 1.0) * travel;
    let mag = (stick[0] * stick[0] + stick[1] * stick[1]).sqrt();

    if mag > 0.04 {
        stroke_line(w, xf, cx, cy, sx, sy, 2.8, hex(0x60a5fa, 0.72));
    }
    if clicked {
        fill_circle(w, xf, sx, sy, cap_r + 9.0, hex(0x3b82f6, 0.34));
    }

    // Layered thumbstick dome (shadow -> outer rubber ring -> concave inner cap)
    fill_circle(w, xf, sx + 2.0, sy + 4.0, cap_r, hex(0x000000, 0.48));
    fill_circle(
        w,
        xf,
        sx,
        sy,
        cap_r,
        if clicked {
            hex(0x2563eb, 1.0)
        } else {
            hex(0x343844, 1.0)
        },
    );
    stroke_circle(
        w,
        xf,
        sx,
        sy,
        cap_r - 1.5,
        2.0,
        if clicked {
            hex(0x93c5fd, 0.95)
        } else {
            hex(0xffffff, 0.16)
        },
    );
    fill_circle(
        w,
        xf,
        sx,
        sy,
        cap_r * 0.64,
        if clicked {
            hex(0x1d4ed8, 1.0)
        } else {
            hex(0x23262f, 1.0)
        },
    );
    stroke_circle(w, xf, sx, sy, cap_r * 0.64, 1.4, hex(0xffffff, 0.10));
    fill_circle(
        w,
        xf,
        sx,
        sy,
        4.0,
        if mag > 0.08 || clicked {
            hex(0x93c5fd, 0.95)
        } else {
            hex(0xffffff, 0.22)
        },
    );
}

/// Render the full 1:1 live-animated, colorway-matched Sony DualSense canvas.
pub fn render_dualsense_canvas(ctrl: &ControllerState, elapsed_secs: f32) -> AnyElement {
    let ctrl = ctrl.clone();
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let rumble = (ctrl.output.rumble_left.max(ctrl.output.rumble_right) as f32) / 255.0;
            let shake = if rumble > 0.02 {
                let amp = rumble * 3.0;
                (
                    (elapsed_secs * 95.0).sin() * amp,
                    (elapsed_secs * 127.0).cos() * amp,
                )
            } else {
                (0.0, 0.0)
            };
            let xf = CanvasXform::from_bounds(bounds, shake);
            let cw = ctrl.colorway;

            paint_shoulders(window, &xf, &ctrl);
            paint_shell_and_lightbar(window, &xf, &ctrl, cw);
            paint_center_console(window, &xf, &ctrl, cw, elapsed_secs);
            paint_dpad(window, &xf, &ctrl, cw);
            paint_face_buttons(window, &xf, &ctrl, cw);
            paint_thumbstick(
                window,
                &xf,
                p::MIDDLE_PLATE_LEFT_HOLE,
                ctrl.left_stick,
                ctrl.buttons.l3,
            );
            paint_thumbstick(
                window,
                &xf,
                p::MIDDLE_PLATE_RIGHT_HOLE,
                ctrl.right_stick,
                ctrl.buttons.r3,
            );
        },
    )
    .size_full()
    .into_any_element()
}
