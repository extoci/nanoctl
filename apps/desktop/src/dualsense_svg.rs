//! Detailed, colorway-aware, live-animated Sony DualSense vector renderer
//! built natively with GPUI `canvas` + `PathBuilder` cubic Bézier paths.

use crate::controller_hub::ControllerState;
use crate::dualsense::{DualSenseColorway, LightbarBrightness, MuteLedMode};
use gpui::{
    AnyElement, Bounds, Hsla, PathBuilder, Pixels, Point, Rgba, Window, canvas, point, prelude::*,
    px,
};

const VB_W: f32 = 800.0;
const VB_H: f32 = 560.0;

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
        let s = (bw / VB_W).min(bh / VB_H);
        let ox = f32::from(bounds.origin.x) + (bw - VB_W * s) * 0.5 + shake.0 * s;
        let oy = f32::from(bounds.origin.y) + (bh - VB_H * s) * 0.5 + shake.1 * s;
        Self { ox, oy, s }
    }

    #[inline]
    fn p(&self, x: f32, y: f32) -> Point<Pixels> {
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

fn fill_circle(w: &mut Window, xf: &CanvasXform, cx: f32, cy: f32, r: f32, color: Hsla) {
    let k = r * 0.552_284_8;
    let mut b = PathBuilder::fill();
    b.move_to(xf.p(cx, cy - r));
    b.cubic_bezier_to(xf.p(cx + r, cy), xf.p(cx + k, cy - r), xf.p(cx + r, cy - k));
    b.cubic_bezier_to(xf.p(cx, cy + r), xf.p(cx + r, cy + k), xf.p(cx + k, cy + r));
    b.cubic_bezier_to(xf.p(cx - r, cy), xf.p(cx - k, cy + r), xf.p(cx - r, cy + k));
    b.cubic_bezier_to(xf.p(cx, cy - r), xf.p(cx - r, cy - k), xf.p(cx - k, cy - r));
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
    stroke_w: f32,
    color: Hsla,
) {
    let k = r * 0.552_284_8;
    let mut b = PathBuilder::stroke(xf.w(stroke_w));
    b.move_to(xf.p(cx, cy - r));
    b.cubic_bezier_to(xf.p(cx + r, cy), xf.p(cx + k, cy - r), xf.p(cx + r, cy - k));
    b.cubic_bezier_to(xf.p(cx, cy + r), xf.p(cx + r, cy + k), xf.p(cx + k, cy + r));
    b.cubic_bezier_to(xf.p(cx - r, cy), xf.p(cx - k, cy + r), xf.p(cx - r, cy + k));
    b.cubic_bezier_to(xf.p(cx, cy - r), xf.p(cx - r, cy - k), xf.p(cx - k, cy - r));
    b.close();
    if let Ok(path) = b.build() {
        w.paint_path(path, color);
    }
}

fn fill_ellipse(w: &mut Window, xf: &CanvasXform, cx: f32, cy: f32, rx: f32, ry: f32, color: Hsla) {
    let kx = rx * 0.552_284_8;
    let ky = ry * 0.552_284_8;
    let mut b = PathBuilder::fill();
    b.move_to(xf.p(cx, cy - ry));
    b.cubic_bezier_to(
        xf.p(cx + rx, cy),
        xf.p(cx + kx, cy - ry),
        xf.p(cx + rx, cy - ky),
    );
    b.cubic_bezier_to(
        xf.p(cx, cy + ry),
        xf.p(cx + rx, cy + ky),
        xf.p(cx + kx, cy + ry),
    );
    b.cubic_bezier_to(
        xf.p(cx - rx, cy),
        xf.p(cx - kx, cy + ry),
        xf.p(cx - rx, cy + ky),
    );
    b.cubic_bezier_to(
        xf.p(cx, cy - ry),
        xf.p(cx - rx, cy - ky),
        xf.p(cx - kx, cy - ry),
    );
    b.close();
    if let Ok(path) = b.build() {
        w.paint_path(path, color);
    }
}

fn fill_rounded_rect(
    w: &mut Window,
    xf: &CanvasXform,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    r: f32,
    color: Hsla,
) {
    let r = r.min(width * 0.5).min(height * 0.5);
    let k = r * 0.552_284_8;
    let x0 = x;
    let y0 = y;
    let x1 = x + width;
    let y1 = y + height;
    let mut b = PathBuilder::fill();
    b.move_to(xf.p(x0 + r, y0));
    b.line_to(xf.p(x1 - r, y0));
    b.cubic_bezier_to(xf.p(x1, y0 + r), xf.p(x1 - r + k, y0), xf.p(x1, y0 + r - k));
    b.line_to(xf.p(x1, y1 - r));
    b.cubic_bezier_to(xf.p(x1 - r, y1), xf.p(x1, y1 - r + k), xf.p(x1 - r + k, y1));
    b.line_to(xf.p(x0 + r, y1));
    b.cubic_bezier_to(xf.p(x0, y1 - r), xf.p(x0 + r - k, y1), xf.p(x0, y1 - r + k));
    b.line_to(xf.p(x0, y0 + r));
    b.cubic_bezier_to(xf.p(x0 + r, y0), xf.p(x0, y0 + r - k), xf.p(x0 + r - k, y0));
    b.close();
    if let Ok(path) = b.build() {
        w.paint_path(path, color);
    }
}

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
    b.move_to(xf.p(x0, y0));
    b.line_to(xf.p(x1, y1));
    if let Ok(path) = b.build() {
        w.paint_path(path, color);
    }
}

/// Build the iconic DualSense outer shell silhouette path (symmetric around x=400).
fn build_shell_path(xf: &CanvasXform, fill: bool, stroke_w: f32, dy: f32) -> PathBuilder {
    let mut b = if fill {
        PathBuilder::fill()
    } else {
        PathBuilder::stroke(xf.w(stroke_w))
    };
    let y = |v: f32| v + dy;

    // Start at top-center above touchpad
    b.move_to(xf.p(400.0, y(104.0)));
    // Top-right bridge to right shoulder
    b.cubic_bezier_to(
        xf.p(592.0, y(104.0)),
        xf.p(496.0, y(104.0)),
        xf.p(552.0, y(96.0)),
    );
    // Right shoulder curve down outer face
    b.cubic_bezier_to(
        xf.p(702.0, y(218.0)),
        xf.p(654.0, y(116.0)),
        xf.p(690.0, y(158.0)),
    );
    // Right outer grip sweeping down to tapered tip
    b.cubic_bezier_to(
        xf.p(734.0, y(424.0)),
        xf.p(718.0, y(296.0)),
        xf.p(742.0, y(366.0)),
    );
    // Right grip bottom rounded tip
    b.cubic_bezier_to(
        xf.p(668.0, y(504.0)),
        xf.p(728.0, y(478.0)),
        xf.p(704.0, y(510.0)),
    );
    // Right inner grip curving up into palm arch
    b.cubic_bezier_to(
        xf.p(586.0, y(416.0)),
        xf.p(632.0, y(498.0)),
        xf.p(608.0, y(454.0)),
    );
    // Right inner arch to lower center bridge
    b.cubic_bezier_to(
        xf.p(400.0, y(384.0)),
        xf.p(558.0, y(376.0)),
        xf.p(486.0, y(384.0)),
    );
    // Mirror: lower center bridge to left inner arch
    b.cubic_bezier_to(
        xf.p(214.0, y(416.0)),
        xf.p(314.0, y(384.0)),
        xf.p(242.0, y(376.0)),
    );
    // Left inner grip sweeping down to rounded tip
    b.cubic_bezier_to(
        xf.p(132.0, y(504.0)),
        xf.p(192.0, y(454.0)),
        xf.p(168.0, y(498.0)),
    );
    // Left grip bottom rounded tip
    b.cubic_bezier_to(
        xf.p(66.0, y(424.0)),
        xf.p(96.0, y(510.0)),
        xf.p(72.0, y(478.0)),
    );
    // Left outer grip curving up to left shoulder
    b.cubic_bezier_to(
        xf.p(98.0, y(218.0)),
        xf.p(58.0, y(366.0)),
        xf.p(82.0, y(296.0)),
    );
    // Left shoulder up to top-left bridge
    b.cubic_bezier_to(
        xf.p(208.0, y(104.0)),
        xf.p(110.0, y(158.0)),
        xf.p(146.0, y(116.0)),
    );
    // Top-left bridge back to top-center
    b.cubic_bezier_to(
        xf.p(400.0, y(104.0)),
        xf.p(248.0, y(96.0)),
        xf.p(304.0, y(104.0)),
    );
    b.close();
    b
}

/// Iconic DualSense two-tone "M-shaped" lower center bezel wrapping both thumbsticks.
fn paint_center_trim(w: &mut Window, xf: &CanvasXform, cw: DualSenseColorway) {
    let mut b = PathBuilder::fill();
    // Start at bottom-left corner of touchpad bezel
    b.move_to(xf.p(268.0, 256.0));
    // Sweep out around left stick well
    b.cubic_bezier_to(xf.p(208.0, 326.0), xf.p(224.0, 266.0), xf.p(204.0, 294.0));
    // Curve down along left inner grip seam into arch
    b.cubic_bezier_to(xf.p(212.0, 412.0), xf.p(206.0, 366.0), xf.p(204.0, 398.0));
    // Follow bottom arch across center bridge
    b.cubic_bezier_to(xf.p(400.0, 384.0), xf.p(244.0, 378.0), xf.p(314.0, 384.0));
    b.cubic_bezier_to(xf.p(588.0, 412.0), xf.p(486.0, 384.0), xf.p(556.0, 378.0));
    // Curve up along right inner grip seam
    b.cubic_bezier_to(xf.p(592.0, 326.0), xf.p(596.0, 398.0), xf.p(594.0, 366.0));
    // Sweep back into bottom-right corner of touchpad bezel
    b.cubic_bezier_to(xf.p(532.0, 256.0), xf.p(596.0, 294.0), xf.p(576.0, 266.0));
    // Across bottom of touchpad
    b.line_to(xf.p(268.0, 256.0));
    b.close();
    if let Ok(path) = b.build() {
        w.paint_path(path, hex(cw.trim, 1.0));
    }

    // Subtle gloss highlight seam along the upper curve of the center trim
    let mut seam = PathBuilder::stroke(xf.w(1.4));
    seam.move_to(xf.p(266.0, 258.0));
    seam.cubic_bezier_to(xf.p(208.0, 326.0), xf.p(224.0, 268.0), xf.p(204.0, 296.0));
    if let Ok(path) = seam.build() {
        w.paint_path(
            path,
            hex(0xffffff, if cw.light_shell { 0.16 } else { 0.08 }),
        );
    }
    let mut seam_r = PathBuilder::stroke(xf.w(1.4));
    seam_r.move_to(xf.p(534.0, 258.0));
    seam_r.cubic_bezier_to(xf.p(592.0, 326.0), xf.p(576.0, 268.0), xf.p(596.0, 296.0));
    if let Ok(path) = seam_r.build() {
        w.paint_path(
            path,
            hex(0xffffff, if cw.light_shell { 0.16 } else { 0.08 }),
        );
    }
}

/// Rear L2/R2 analog triggers + L1/R1 bumpers peeking cleanly above the shoulders.
fn paint_shoulders(w: &mut Window, xf: &CanvasXform, ctrl: &ControllerState) {
    let l2_f = ctrl.l2_analog as f32 / 255.0;
    let r2_f = ctrl.r2_analog as f32 / 255.0;

    // L2 & R2 rear triggers (depress smoothly downward as pulled)
    for (is_right, analog, pressed) in [
        (false, l2_f, ctrl.buttons.l2 || ctrl.l2_analog > 8),
        (true, r2_f, ctrl.buttons.r2 || ctrl.r2_analog > 8),
    ] {
        let dy = analog * 14.0;
        let x0 = if is_right { 564.0 } else { 156.0 };
        let x1 = if is_right { 644.0 } else { 236.0 };
        let y_top = 46.0 + dy;
        let y_bot = 98.0;

        // Trigger body
        let mut tb = PathBuilder::fill();
        if !is_right {
            tb.move_to(xf.p(x0 + 14.0, y_top));
            tb.cubic_bezier_to(
                xf.p(x1 - 8.0, y_top + 4.0),
                xf.p(x0 + 44.0, y_top - 4.0),
                xf.p(x1 - 24.0, y_top - 2.0),
            );
            tb.line_to(xf.p(x1, y_bot));
            tb.line_to(xf.p(x0, y_bot));
            tb.cubic_bezier_to(
                xf.p(x0 + 14.0, y_top),
                xf.p(x0 + 2.0, y_top + 18.0),
                xf.p(x0 + 4.0, y_top + 4.0),
            );
        } else {
            tb.move_to(xf.p(x0 + 8.0, y_top + 4.0));
            tb.cubic_bezier_to(
                xf.p(x1 - 14.0, y_top),
                xf.p(x0 + 24.0, y_top - 2.0),
                xf.p(x1 - 44.0, y_top - 4.0),
            );
            tb.cubic_bezier_to(
                xf.p(x1, y_bot),
                xf.p(x1 - 4.0, y_top + 4.0),
                xf.p(x1 - 2.0, y_top + 18.0),
            );
            tb.line_to(xf.p(x0, y_bot));
            tb.line_to(xf.p(x0 + 8.0, y_top + 4.0));
        }
        tb.close();
        if let Ok(path) = tb.build() {
            w.paint_path(path, hex(if pressed { 0x26344d } else { 0x1c1f26 }, 1.0));
        }

        // Live analog fill glow along top rim of trigger
        if analog > 0.02 {
            let bar_w = (x1 - x0 - 16.0) * analog;
            let bx = if is_right { x0 + 8.0 } else { x1 - 8.0 - bar_w };
            fill_rounded_rect(w, xf, bx, y_top + 3.0, bar_w, 5.0, 2.5, hex(0x529dff, 0.95));
        }

        // Subtle trigger rim highlight
        let rim = if pressed {
            hex(0x64a8ff, 0.75)
        } else {
            hex(0xffffff, 0.14)
        };
        stroke_line(
            w,
            xf,
            x0 + 10.0,
            y_top + 2.0,
            x1 - 10.0,
            y_top + 2.0,
            1.4,
            rim,
        );
    }

    // L1 & R1 shoulder bumpers
    for (is_right, pressed) in [(false, ctrl.buttons.l1), (true, ctrl.buttons.r1)] {
        let dy = if pressed { 4.5 } else { 0.0 };
        let mut lb = PathBuilder::fill();
        if !is_right {
            lb.move_to(xf.p(136.0, 118.0 + dy));
            lb.cubic_bezier_to(
                xf.p(244.0, 96.0 + dy),
                xf.p(164.0, 86.0 + dy),
                xf.p(212.0, 84.0 + dy),
            );
            lb.line_to(xf.p(248.0, 114.0));
            lb.line_to(xf.p(132.0, 132.0));
            lb.close();
        } else {
            lb.move_to(xf.p(556.0, 96.0 + dy));
            lb.cubic_bezier_to(
                xf.p(664.0, 118.0 + dy),
                xf.p(588.0, 84.0 + dy),
                xf.p(636.0, 86.0 + dy),
            );
            lb.line_to(xf.p(668.0, 132.0));
            lb.line_to(xf.p(552.0, 114.0));
            lb.close();
        }
        if let Ok(path) = lb.build() {
            w.paint_path(path, hex(if pressed { 0x3b82f6 } else { 0x22262f }, 1.0));
        }
    }
}

/// Sculpted trapezoidal touchpad with glowing RGB lightbar slits, 5 player LEDs,
/// and live 2-finger touch tracking.
fn paint_touchpad_and_lightbar(
    w: &mut Window,
    xf: &CanvasXform,
    ctrl: &ControllerState,
    cw: DualSenseColorway,
) {
    let [r, g, b] = ctrl.output.lightbar_rgb;
    let br = match ctrl.output.lightbar_brightness {
        LightbarBrightness::High => 1.0,
        LightbarBrightness::Medium => 0.58,
        LightbarBrightness::Low => 0.25,
    };
    let lr = (r as f32 * br).round() as u8;
    let lg = (g as f32 * br).round() as u8;
    let lb = (b as f32 * br).round() as u8;

    // Outer recessed black channel around the touchpad
    let mut ch = PathBuilder::fill();
    ch.move_to(xf.p(256.0, 104.0));
    ch.line_to(xf.p(544.0, 104.0));
    ch.line_to(xf.p(530.0, 250.0));
    ch.cubic_bezier_to(xf.p(516.0, 264.0), xf.p(528.0, 260.0), xf.p(524.0, 264.0));
    ch.line_to(xf.p(284.0, 264.0));
    ch.cubic_bezier_to(xf.p(270.0, 250.0), xf.p(276.0, 264.0), xf.p(272.0, 260.0));
    ch.close();
    if let Ok(path) = ch.build() {
        w.paint_path(path, hex(0x0d0f13, 1.0));
    }

    // Glowing DualSense lightbar slits hugging the left & right flanks of the touchpad
    for (width, alpha) in [(11.0, 0.18), (6.0, 0.42), (2.8, 0.96)] {
        let c = rgb_a(lr, lg, lb, alpha * br.max(0.28));
        // Left slit
        let mut sl = PathBuilder::stroke(xf.w(width));
        sl.move_to(xf.p(262.0, 114.0));
        sl.line_to(xf.p(274.0, 246.0));
        if let Ok(path) = sl.build() {
            w.paint_path(path, c);
        }
        // Right slit
        let mut sr = PathBuilder::stroke(xf.w(width));
        sr.move_to(xf.p(538.0, 114.0));
        sr.line_to(xf.p(526.0, 246.0));
        if let Ok(path) = sr.build() {
            w.paint_path(path, c);
        }
    }

    // Inner sculpted trapezoidal touchpad surface
    let pressed = ctrl.buttons.touchpad;
    let pad_y_off = if pressed { 1.5 } else { 0.0 };
    let mut tp = PathBuilder::fill();
    tp.move_to(xf.p(268.0, 108.0 + pad_y_off));
    tp.line_to(xf.p(532.0, 108.0 + pad_y_off));
    tp.line_to(xf.p(520.0, 244.0 + pad_y_off));
    tp.cubic_bezier_to(
        xf.p(508.0, 256.0 + pad_y_off),
        xf.p(518.0, 252.0 + pad_y_off),
        xf.p(514.0, 256.0 + pad_y_off),
    );
    tp.line_to(xf.p(292.0, 256.0 + pad_y_off));
    tp.cubic_bezier_to(
        xf.p(280.0, 244.0 + pad_y_off),
        xf.p(286.0, 256.0 + pad_y_off),
        xf.p(282.0, 252.0 + pad_y_off),
    );
    tp.close();
    if let Ok(path) = tp.build() {
        w.paint_path(path, hex(cw.touchpad, 1.0));
    }

    // Subtle touchpad click tint
    if pressed {
        let mut ov = PathBuilder::fill();
        ov.move_to(xf.p(268.0, 108.0 + pad_y_off));
        ov.line_to(xf.p(532.0, 108.0 + pad_y_off));
        ov.line_to(xf.p(520.0, 244.0 + pad_y_off));
        ov.line_to(xf.p(280.0, 244.0 + pad_y_off));
        ov.close();
        if let Ok(path) = ov.build() {
            w.paint_path(path, rgb_a(lr, lg, lb, 0.22));
        }
    }

    // Subtle touchpad center guide hairlines
    let grid_c = hex(if cw.light_shell { 0x000000 } else { 0xffffff }, 0.06);
    stroke_line(w, xf, 400.0, 114.0, 400.0, 246.0, 1.0, grid_c);
    stroke_line(w, xf, 278.0, 180.0, 522.0, 180.0, 1.0, grid_c);

    // Live 2-finger touch contacts mapped from (0..1919, 0..1079)
    let touch_colors = [0x3b82f6_u32, 0xa855f7_u32];
    for (idx, tp_pt) in ctrl.touches.iter().enumerate() {
        if !tp_pt.active {
            continue;
        }
        let (nx, ny) = (tp_pt.norm_x(), tp_pt.norm_y());
        let tx = 282.0 + nx * (518.0 - 282.0);
        let ty = 116.0 + ny * (242.0 - 116.0);
        let c = touch_colors[idx % 2];
        // Subtle crosshair
        stroke_line(w, xf, 282.0, ty, 518.0, ty, 0.85, hex(c, 0.28));
        stroke_line(w, xf, tx, 116.0, tx, 244.0, 0.85, hex(c, 0.28));
        // Outer bloom + crisp ring + core dot
        fill_circle(w, xf, tx, ty, 15.0, hex(c, 0.22));
        stroke_circle(w, xf, tx, ty, 10.0, 1.6, hex(c, 0.92));
        fill_circle(w, xf, tx, ty, 4.5, hex(0xffffff, 0.96));
    }

    // 5 Player Indicator LEDs along the recessed dark lower lip of the touchpad
    for i in 0..5u8 {
        let on = (ctrl.output.player_leds & (1 << i)) != 0;
        let lx = 368.0 + i as f32 * 16.0;
        let ly = 259.5;
        if on {
            fill_circle(w, xf, lx, ly, 5.2, hex(0x93c5fd, 0.36));
            fill_circle(w, xf, lx, ly, 2.3, hex(0xffffff, 0.98));
        } else {
            fill_circle(w, xf, lx, ly, 1.7, hex(0xffffff, 0.14));
        }
    }
}

/// Tilted Create & Options pill buttons flanking the touchpad.
fn paint_create_options(
    w: &mut Window,
    xf: &CanvasXform,
    ctrl: &ControllerState,
    cw: DualSenseColorway,
) {
    let rim = hex(
        if cw.light_shell { 0x000000 } else { 0xffffff },
        if cw.light_shell { 0.24 } else { 0.20 },
    );
    // Create (left, tilted slightly clockwise)
    let c_fill = if ctrl.buttons.create {
        hex(0x3b82f6, 1.0)
    } else {
        hex(cw.buttons, 1.0)
    };
    let mut cb_rim = PathBuilder::stroke(xf.w(10.5));
    cb_rim.move_to(xf.p(236.0, 134.0));
    cb_rim.line_to(xf.p(241.0, 154.0));
    if let Ok(path) = cb_rim.build() {
        w.paint_path(path, rim);
    }
    let mut cb = PathBuilder::stroke(xf.w(8.0));
    cb.move_to(xf.p(236.0, 134.0));
    cb.line_to(xf.p(241.0, 154.0));
    if let Ok(path) = cb.build() {
        w.paint_path(path, c_fill);
    }

    // Options (right, tilted slightly counter-clockwise)
    let o_fill = if ctrl.buttons.options {
        hex(0x3b82f6, 1.0)
    } else {
        hex(cw.buttons, 1.0)
    };
    let mut ob_rim = PathBuilder::stroke(xf.w(10.5));
    ob_rim.move_to(xf.p(564.0, 134.0));
    ob_rim.line_to(xf.p(559.0, 154.0));
    if let Ok(path) = ob_rim.build() {
        w.paint_path(path, rim);
    }
    let mut ob = PathBuilder::stroke(xf.w(8.0));
    ob.move_to(xf.p(564.0, 134.0));
    ob.line_to(xf.p(559.0, 154.0));
    if let Ok(path) = ob.build() {
        w.paint_path(path, o_fill);
    }
}

/// Sculpted 4-petal PlayStation D-pad centered at (176, 224).
fn paint_dpad(w: &mut Window, xf: &CanvasXform, ctrl: &ControllerState, cw: DualSenseColorway) {
    let cx = 176.0;
    let cy = 224.0;

    // Subtle recessed circular well behind the D-pad
    fill_circle(
        w,
        xf,
        cx,
        cy,
        47.0,
        hex(if cw.light_shell { 0x000000 } else { 0xffffff }, 0.05),
    );

    let petals: [(bool, [(f32, f32); 5]); 4] = [
        // Up
        (
            ctrl.buttons.dpad_up,
            [
                (cx - 12.0, cy - 40.0),
                (cx + 12.0, cy - 40.0),
                (cx + 12.0, cy - 16.0),
                (cx, cy - 5.0),
                (cx - 12.0, cy - 16.0),
            ],
        ),
        // Down
        (
            ctrl.buttons.dpad_down,
            [
                (cx - 12.0, cy + 40.0),
                (cx + 12.0, cy + 40.0),
                (cx + 12.0, cy + 16.0),
                (cx, cy + 5.0),
                (cx - 12.0, cy + 16.0),
            ],
        ),
        // Left
        (
            ctrl.buttons.dpad_left,
            [
                (cx - 40.0, cy - 12.0),
                (cx - 40.0, cy + 12.0),
                (cx - 16.0, cy + 12.0),
                (cx - 5.0, cy),
                (cx - 16.0, cy - 12.0),
            ],
        ),
        // Right
        (
            ctrl.buttons.dpad_right,
            [
                (cx + 40.0, cy - 12.0),
                (cx + 40.0, cy + 12.0),
                (cx + 16.0, cy + 12.0),
                (cx + 5.0, cy),
                (cx + 16.0, cy - 12.0),
            ],
        ),
    ];

    for (pressed, pts) in petals {
        let mut b = PathBuilder::fill();
        let dy = if pressed { 1.5 } else { 0.0 };
        b.move_to(xf.p(pts[0].0, pts[0].1 + dy));
        for &(px_i, py_i) in &pts[1..] {
            b.line_to(xf.p(px_i, py_i + dy));
        }
        b.close();
        if let Ok(path) = b.build() {
            w.paint_path(
                path,
                if pressed {
                    hex(0x3b82f6, 1.0)
                } else {
                    hex(cw.buttons, 1.0)
                },
            );
        }

        let mut st = PathBuilder::stroke(xf.w(1.2));
        st.move_to(xf.p(pts[0].0, pts[0].1 + dy));
        for &(px_i, py_i) in &pts[1..] {
            st.line_to(xf.p(px_i, py_i + dy));
        }
        st.close();
        if let Ok(path) = st.build() {
            w.paint_path(
                path,
                if pressed {
                    hex(0x93c5fd, 0.9)
                } else {
                    hex(if cw.light_shell { 0x000000 } else { 0xffffff }, 0.16)
                },
            );
        }
    }

    // Center hub dot
    fill_circle(w, xf, cx, cy, 4.5, hex(cw.shell_lo, 0.85));
}

/// Sculpted PlayStation face buttons (Triangle, Circle, Cross, Square) centered at (624, 224).
fn paint_face_buttons(
    w: &mut Window,
    xf: &CanvasXform,
    ctrl: &ControllerState,
    cw: DualSenseColorway,
) {
    let cx = 624.0;
    let cy = 224.0;
    let d = 33.0;
    let r = 16.5;

    let buttons = [
        (cx, cy - d, ctrl.buttons.triangle, 0x34d399_u32, 0), // Triangle
        (cx + d, cy, ctrl.buttons.circle, 0xf87171_u32, 1),   // Circle
        (cx, cy + d, ctrl.buttons.cross, 0x60a5fa_u32, 2),    // Cross
        (cx - d, cy, ctrl.buttons.square, 0xd946ef_u32, 3),   // Square
    ];

    for (bx, by, pressed, glow_hex, kind) in buttons {
        let dy = if pressed { 1.8 } else { 0.0 };
        let by = by + dy;

        if pressed {
            fill_circle(w, xf, bx, by, r + 6.0, hex(glow_hex, 0.28));
        }
        // Subtle shadow rim
        fill_circle(w, xf, bx, by + 1.5, r + 0.8, hex(0x000000, 0.24));
        // Button cap
        fill_circle(
            w,
            xf,
            bx,
            by,
            r,
            if pressed {
                hex(glow_hex, 0.96)
            } else {
                hex(cw.buttons, 1.0)
            },
        );
        stroke_circle(
            w,
            xf,
            bx,
            by,
            r,
            1.2,
            if pressed {
                hex(0xffffff, 0.65)
            } else {
                hex(if cw.light_shell { 0x000000 } else { 0xffffff }, 0.16)
            },
        );

        let sym_c = if pressed {
            hex(0xffffff, 1.0)
        } else {
            hex(cw.glyph, 0.92)
        };
        match kind {
            0 => {
                // Triangle
                let mut t = PathBuilder::stroke(xf.w(2.1));
                t.move_to(xf.p(bx, by - 7.5));
                t.line_to(xf.p(bx + 7.2, by + 5.5));
                t.line_to(xf.p(bx - 7.2, by + 5.5));
                t.close();
                if let Ok(path) = t.build() {
                    w.paint_path(path, sym_c);
                }
            }
            1 => {
                // Circle
                stroke_circle(w, xf, bx, by, 6.8, 2.1, sym_c);
            }
            2 => {
                // Cross
                stroke_line(w, xf, bx - 6.0, by - 6.0, bx + 6.0, by + 6.0, 2.2, sym_c);
                stroke_line(w, xf, bx + 6.0, by - 6.0, bx - 6.0, by + 6.0, 2.2, sym_c);
            }
            _ => {
                // Square
                let mut sq = PathBuilder::stroke(xf.w(2.1));
                sq.move_to(xf.p(bx - 6.0, by - 6.0));
                sq.line_to(xf.p(bx + 6.0, by - 6.0));
                sq.line_to(xf.p(bx + 6.0, by + 6.0));
                sq.line_to(xf.p(bx - 6.0, by + 6.0));
                sq.close();
                if let Ok(path) = sq.build() {
                    w.paint_path(path, sym_c);
                }
            }
        }
    }
}

/// Recessed analog thumbstick well with live 2D-offset cap, deflection vector,
/// concave dome ring, and L3/R3 click halo.
fn paint_thumbstick(
    w: &mut Window,
    xf: &CanvasXform,
    cx: f32,
    cy: f32,
    stick: [f32; 2],
    clicked: bool,
) {
    let well_r = 46.0;
    let cap_r = 30.0;
    let travel = 21.0;

    // Deep recessed socket + rim
    fill_circle(w, xf, cx, cy, well_r, hex(0x0b0c10, 1.0));
    stroke_circle(
        w,
        xf,
        cx,
        cy,
        well_r,
        1.5,
        if clicked {
            hex(0x60a5fa, 0.9)
        } else {
            hex(0xffffff, 0.12)
        },
    );
    // Faint crosshair axes inside socket
    stroke_line(
        w,
        xf,
        cx - well_r + 6.0,
        cy,
        cx + well_r - 6.0,
        cy,
        0.8,
        hex(0xffffff, 0.06),
    );
    stroke_line(
        w,
        xf,
        cx,
        cy - well_r + 6.0,
        cx,
        cy + well_r - 6.0,
        0.8,
        hex(0xffffff, 0.06),
    );

    let dx = stick[0].clamp(-1.0, 1.0) * travel;
    let dy = stick[1].clamp(-1.0, 1.0) * travel;
    let sx = cx + dx;
    let sy = cy + dy;

    // Deflection vector line from center to live stick position
    let mag = (stick[0] * stick[0] + stick[1] * stick[1]).sqrt();
    if mag > 0.04 {
        stroke_line(w, xf, cx, cy, sx, sy, 2.2, hex(0x60a5fa, 0.72));
    }

    // L3/R3 click bloom
    if clicked {
        fill_circle(w, xf, sx, sy, cap_r + 7.0, hex(0x3b82f6, 0.32));
    }

    // Stick shadow
    fill_circle(w, xf, sx + 1.5, sy + 3.0, cap_r, hex(0x000000, 0.45));
    // Outer rubber grip ring
    fill_circle(
        w,
        xf,
        sx,
        sy,
        cap_r,
        if clicked {
            hex(0x2563eb, 1.0)
        } else {
            hex(0x282c36, 1.0)
        },
    );
    stroke_circle(
        w,
        xf,
        sx,
        sy,
        cap_r - 1.0,
        1.6,
        if clicked {
            hex(0x93c5fd, 0.95)
        } else {
            hex(0xffffff, 0.16)
        },
    );
    // Concave inner dome
    fill_circle(
        w,
        xf,
        sx,
        sy,
        cap_r * 0.64,
        if clicked {
            hex(0x1d4ed8, 1.0)
        } else {
            hex(0x1b1e25, 1.0)
        },
    );
    stroke_circle(w, xf, sx, sy, cap_r * 0.64, 1.2, hex(0xffffff, 0.10));
    // Live center indicator pip
    fill_circle(
        w,
        xf,
        sx,
        sy,
        3.2,
        if mag > 0.08 || clicked {
            hex(0x93c5fd, 0.95)
        } else {
            hex(0xffffff, 0.22)
        },
    );
}

/// Center console: PS button, speaker pinhole grille, and live glowing/pulsing Mute LED bar.
fn paint_center_cluster(
    w: &mut Window,
    xf: &CanvasXform,
    ctrl: &ControllerState,
    elapsed_secs: f32,
) {
    // PS Home button
    let ps_x = 400.0;
    let ps_y = 304.0;
    if ctrl.buttons.ps {
        fill_circle(w, xf, ps_x, ps_y, 20.0, hex(0x3b82f6, 0.34));
    }
    fill_circle(
        w,
        xf,
        ps_x,
        ps_y,
        14.0,
        if ctrl.buttons.ps {
            hex(0x3b82f6, 1.0)
        } else {
            hex(0x1d2028, 1.0)
        },
    );
    stroke_circle(
        w,
        xf,
        ps_x,
        ps_y,
        14.0,
        1.2,
        if ctrl.buttons.ps {
            hex(0xbfdbfe, 0.95)
        } else {
            hex(0xffffff, 0.16)
        },
    );
    // Minimal vector PS emblem mark
    let ps_col = if ctrl.buttons.ps {
        hex(0xffffff, 1.0)
    } else {
        hex(0x9ca3af, 0.85)
    };
    stroke_line(
        w,
        xf,
        ps_x - 1.5,
        ps_y - 6.0,
        ps_x - 1.5,
        ps_y + 6.0,
        2.0,
        ps_col,
    );
    let mut ps_arc = PathBuilder::stroke(xf.w(1.8));
    ps_arc.move_to(xf.p(ps_x - 1.5, ps_y - 5.5));
    ps_arc.cubic_bezier_to(
        xf.p(ps_x - 1.5, ps_y + 0.5),
        xf.p(ps_x + 6.5, ps_y - 5.0),
        xf.p(ps_x + 6.5, ps_y + 0.5),
    );
    if let Ok(path) = ps_arc.build() {
        w.paint_path(path, ps_col);
    }

    // Speaker micro-grille (3 rows of tiny pinholes)
    for row in 0..3 {
        let cols = if row == 1 { 5 } else { 3 };
        let gy = 334.0 + row as f32 * 5.2;
        for c in 0..cols {
            let gx = 400.0 + (c as f32 - (cols as f32 - 1.0) * 0.5) * 6.0;
            fill_circle(w, xf, gx, gy, 1.25, hex(0x060709, 0.95));
        }
    }

    // Mute button & amber LED bar
    let mute_y = 362.0;
    let mute_glow = match ctrl.output.mute_led {
        MuteLedMode::Off => 0.0,
        MuteLedMode::Solid => 1.0,
        MuteLedMode::Pulse => (elapsed_secs * 3.8).sin() * 0.45 + 0.55,
    };
    if mute_glow > 0.02 || ctrl.buttons.mute {
        let a = if ctrl.buttons.mute {
            0.45
        } else {
            0.35 * mute_glow
        };
        fill_rounded_rect(
            w,
            xf,
            381.0,
            mute_y - 4.0,
            38.0,
            12.0,
            6.0,
            hex(0xf59e0b, a),
        );
    }
    fill_rounded_rect(
        w,
        xf,
        385.0,
        mute_y,
        30.0,
        4.5,
        2.25,
        if mute_glow > 0.02 {
            hex(0xfbbf24, 0.3 + 0.7 * mute_glow)
        } else if ctrl.buttons.mute {
            hex(0xf59e0b, 1.0)
        } else {
            hex(0x2a2e38, 1.0)
        },
    );
}

/// Render the full, live-animated, colorway-matched DualSense vector canvas.
pub fn render_dualsense_canvas(ctrl: &ControllerState, elapsed_secs: f32) -> AnyElement {
    let ctrl = ctrl.clone();
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            // Subtle rumble vibration jitter proportional to live motor output
            let rumble = (ctrl.output.rumble_left.max(ctrl.output.rumble_right) as f32) / 255.0;
            let shake = if rumble > 0.02 {
                let amp = rumble * 2.2;
                (
                    (elapsed_secs * 95.0).sin() * amp,
                    (elapsed_secs * 127.0).cos() * amp,
                )
            } else {
                (0.0, 0.0)
            };
            let xf = CanvasXform::from_bounds(bounds, shake);
            let cw = ctrl.colorway;

            // 1. Ambient colored halo behind the upper touchpad matching live lightbar
            let [lr, lg, lb] = ctrl.output.lightbar_rgb;
            let br = match ctrl.output.lightbar_brightness {
                LightbarBrightness::High => 1.0,
                LightbarBrightness::Medium => 0.55,
                LightbarBrightness::Low => 0.24,
            };
            fill_ellipse(
                window,
                &xf,
                400.0,
                215.0,
                290.0,
                135.0,
                rgb_a(lr, lg, lb, 0.055 * br),
            );
            fill_ellipse(
                window,
                &xf,
                400.0,
                205.0,
                205.0,
                95.0,
                rgb_a(lr, lg, lb, 0.045 * br),
            );

            // 2. Soft drop shadow beneath the DualSense silhouette
            if let Ok(shadow) = build_shell_path(&xf, true, 0.0, 14.0).build() {
                window.paint_path(shadow, hex(0x000000, 0.42));
            }
            if let Ok(shadow2) = build_shell_path(&xf, true, 0.0, 7.0).build() {
                window.paint_path(shadow2, hex(0x000000, 0.28));
            }

            // 3. Rear L2/R2 triggers + L1/R1 bumpers
            paint_shoulders(window, &xf, &ctrl);

            // 4. Primary outer DualSense shell colored to the detected colorway
            if let Ok(shell) = build_shell_path(&xf, true, 0.0, 0.0).build() {
                window.paint_path(shell, hex(cw.shell, 1.0));
            }

            // 5. Subtle upper specular highlight & lower grip contour depth
            let mut hi = PathBuilder::stroke(xf.w(3.0));
            hi.move_to(xf.p(144.0, 152.0));
            hi.cubic_bezier_to(xf.p(256.0, 108.0), xf.p(174.0, 114.0), xf.p(214.0, 108.0));
            if let Ok(path) = hi.build() {
                window.paint_path(path, hex(cw.shell_hi, 0.55));
            }
            let mut hi_r = PathBuilder::stroke(xf.w(3.0));
            hi_r.move_to(xf.p(656.0, 152.0));
            hi_r.cubic_bezier_to(xf.p(544.0, 108.0), xf.p(626.0, 114.0), xf.p(586.0, 108.0));
            if let Ok(path) = hi_r.build() {
                window.paint_path(path, hex(cw.shell_hi, 0.55));
            }

            // Lower grip contour lines for ergonomic depth
            for (sx, ex, cx1, cy1, cx2, cy2) in [
                (92.0, 144.0, 76.0, 392.0, 96.0, 468.0),
                (708.0, 656.0, 724.0, 392.0, 704.0, 468.0),
            ] {
                let mut g = PathBuilder::stroke(xf.w(3.5));
                g.move_to(xf.p(sx, 332.0));
                g.cubic_bezier_to(xf.p(ex, 492.0), xf.p(cx1, cy1), xf.p(cx2, cy2));
                if let Ok(path) = g.build() {
                    window.paint_path(path, hex(cw.shell_lo, 0.55));
                }
            }

            // Crisp outer silhouette border
            if let Ok(outline) = build_shell_path(&xf, false, 1.6, 0.0).build() {
                window.paint_path(
                    outline,
                    hex(
                        if cw.light_shell { 0xffffff } else { 0xffffff },
                        if cw.light_shell { 0.35 } else { 0.14 },
                    ),
                );
            }

            // 6. Iconic DualSense two-tone M-shaped lower center trim
            paint_center_trim(window, &xf, cw);

            // 7. Touchpad, glowing RGB lightbar slits, 5 player LEDs, and 2-finger dots
            paint_touchpad_and_lightbar(window, &xf, &ctrl, cw);

            // 8. Create & Options buttons
            paint_create_options(window, &xf, &ctrl, cw);

            // 9. Sculpted D-pad & PlayStation Face Buttons
            paint_dpad(window, &xf, &ctrl, cw);
            paint_face_buttons(window, &xf, &ctrl, cw);

            // 10. Dual recessed analog thumbsticks
            paint_thumbstick(window, &xf, 292.0, 326.0, ctrl.left_stick, ctrl.buttons.l3);
            paint_thumbstick(window, &xf, 508.0, 326.0, ctrl.right_stick, ctrl.buttons.r3);

            // 11. Center PS button, speaker pinhole grille, and Mute LED
            paint_center_cluster(window, &xf, &ctrl, elapsed_secs);
        },
    )
    .size_full()
    .into_any_element()
}
