use std::time::Instant;

use openh264::formats::YUVSource;

use super::X264Encoder;
use crate::codec::{VideoCodec, is_keyframe};
use crate::config::LatencyMode;
use crate::display::RgbaImage;
use crate::media::I420Frame;

// Compact 5x7 bitmap font (ASCII 32..=122) for sharp 1px-stroke UI/code rendering.
fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch {
        b'A' | b'a' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' | b'b' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' | b'c' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' | b'd' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' | b'e' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' | b'f' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' | b'g' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' | b'h' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' | b'i' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'J' | b'j' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        b'K' | b'k' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' | b'l' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' | b'm' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' | b'n' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' | b'o' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' | b'p' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'Q' | b'q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        b'R' | b'r' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' | b's' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' | b't' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' | b'u' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' | b'v' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' | b'w' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' | b'x' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' | b'y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' | b'z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        b'3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        b':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        b';' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x08],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        b',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        b'(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        b')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        b'{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        b'}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        b'[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        b']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        b'<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        b'>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        b'=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b'+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        b'_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        b'/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        b'"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        b'&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        b'*' => [0x00, 0x04, 0x15, 0x0E, 0x15, 0x04, 0x00],
        b'!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        _ => [0; 7],
    }
}

#[inline]
fn put_px(buf: &mut [u8], w: usize, h: usize, x: i32, y: i32, rgb: [u8; 3]) {
    if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
        let idx = ((y as usize) * w + (x as usize)) * 4;
        buf[idx] = rgb[0];
        buf[idx + 1] = rgb[1];
        buf[idx + 2] = rgb[2];
        buf[idx + 3] = 255;
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(buf: &mut [u8], w: usize, h: usize, x0: i32, y0: i32, rw: i32, rh: i32, rgb: [u8; 3]) {
    let sx = x0.max(0) as usize;
    let sy = y0.max(0) as usize;
    let ex = (x0 + rw).min(w as i32).max(0) as usize;
    let ey = (y0 + rh).min(h as i32).max(0) as usize;
    for y in sy..ey {
        let row = y * w * 4;
        for x in sx..ex {
            let idx = row + x * 4;
            buf[idx] = rgb[0];
            buf[idx + 1] = rgb[1];
            buf[idx + 2] = rgb[2];
            buf[idx + 3] = 255;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_rect_border(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: i32,
    y0: i32,
    rw: i32,
    rh: i32,
    rgb: [u8; 3],
) {
    fill_rect(buf, w, h, x0, y0, rw, 1, rgb);
    fill_rect(buf, w, h, x0, y0 + rh - 1, rw, 1, rgb);
    fill_rect(buf, w, h, x0, y0, 1, rh, rgb);
    fill_rect(buf, w, h, x0 + rw - 1, y0, 1, rh, rgb);
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x: i32,
    y: i32,
    scale: i32,
    text: &str,
    rgb: [u8; 3],
) {
    let mut cx = x;
    for b in text.bytes() {
        if b == b' ' {
            cx += 6 * scale;
            continue;
        }
        let g = glyph_5x7(b);
        for (row, &bits) in g.iter().enumerate() {
            for col in 0..5 {
                if (bits >> (4 - col)) & 1 != 0 {
                    if scale == 1 {
                        put_px(buf, w, h, cx + col, y + row as i32, rgb);
                    } else {
                        fill_rect(
                            buf,
                            w,
                            h,
                            cx + col * scale,
                            y + (row as i32) * scale,
                            scale,
                            scale,
                            rgb,
                        );
                    }
                }
            }
        }
        cx += 6 * scale;
    }
}

#[inline]
fn hash2d(x: i32, y: i32) -> f32 {
    let mut n = (x.wrapping_mul(374_761_393)).wrapping_add(y.wrapping_mul(668_265_263)) as u32;
    n = (n ^ (n >> 13)).wrapping_mul(1_274_126_177);
    ((n ^ (n >> 16)) & 0xFFFF) as f32 * (1.0 / 65535.0)
}

#[inline]
fn value_noise(x: f32, y: f32) -> f32 {
    let xi = x.floor() as i32;
    let yi = y.floor() as i32;
    let xf = x - xi as f32;
    let yf = y - yi as f32;
    let u = xf * xf * (3.0 - 2.0 * xf);
    let v = yf * yf * (3.0 - 2.0 * yf);
    let a = hash2d(xi, yi);
    let b = hash2d(xi + 1, yi);
    let c = hash2d(xi, yi + 1);
    let d = hash2d(xi + 1, yi + 1);
    let ab = a + (b - a) * u;
    let cd = c + (d - c) * u;
    ab + (cd - ab) * v
}

/// Precomputed tileable 256x256 procedural terrain texture (grass, stone, road markings,
/// multi-octave detail) so perspective-projected gaming renders fast and has realistic
/// spatial correlation + optical flow.
struct TerrainTex {
    rgb: Vec<[u8; 3]>,
}

impl TerrainTex {
    fn new() -> Self {
        let mut rgb = Vec::with_capacity(256 * 256);
        for y in 0..256i32 {
            for x in 0..256i32 {
                let fx = x as f32 * 0.0625;
                let fy = y as f32 * 0.0625;
                let n1 = value_noise(fx, fy);
                let n2 = value_noise(fx * 2.0 + 13.7, fy * 2.0 + 7.3);
                let n3 = value_noise(fx * 4.0 + 31.1, fy * 4.0 + 19.9);
                let fbm = n1 * 0.55 + n2 * 0.30 + n3 * 0.15;
                // Cobble/road stripes + grass patches
                let road = (x - 128).abs() < 34;
                let lane_dash = (x - 128).abs() < 3 && ((y / 16) % 2 == 0);
                let px = if lane_dash {
                    [235, 215, 110]
                } else if road {
                    let g = (75.0 + fbm * 48.0) as u8;
                    [g, g.saturating_add(2), g.saturating_add(6)]
                } else {
                    let r = (48.0 + fbm * 72.0) as u8;
                    let g = (78.0 + fbm * 95.0) as u8;
                    let b = (38.0 + fbm * 48.0) as u8;
                    [r, g, b]
                };
                rgb.push(px);
            }
        }
        Self { rgb }
    }

    #[inline]
    fn sample(&self, u: f32, v: f32) -> [u8; 3] {
        let ui = (u.rem_euclid(256.0)) as usize & 255;
        let vi = (v.rem_euclid(256.0)) as usize & 255;
        self.rgb[vi * 256 + ui]
    }
}

/// High-motion 3D-like gaming scene: perspective textured terrain with fast camera
/// movement, parallax sky/mountains, 14 moving shaded entities, 48 glowing particles,
/// crisp static HUD overlay, and a hard camera whip / scene cut at frame 90.
fn render_gaming_frame(buf: &mut [u8], w: usize, h: usize, frame: usize, tex: &TerrainTex) {
    let t = frame as f32 / 60.0;
    let scene_cut = frame >= 90;
    let cam_z = t * 95.0 + if scene_cut { 310.0 } else { 0.0 };
    let cam_x = (t * 1.9).sin() * 65.0 + if scene_cut { 140.0 } else { 0.0 };
    let yaw = (t * 1.3).sin() * 0.32 + if scene_cut { 1.1 } else { 0.0 };
    let cos_y = yaw.cos();
    let sin_y = yaw.sin();
    let horizon = ((h as f32) * (0.42 + (t * 2.3).sin() * 0.035)) as usize;
    let inv_w = 1.0 / w as f32;
    let inv_h = 1.0 / h as f32;

    // Sky + clouds + parallax mountain ridge
    for y in 0..horizon {
        let yf = y as f32 / horizon.max(1) as f32;
        let (sr, sg, sb) = if scene_cut {
            // Dusk/neon gaming biome after scene cut
            (
                (28.0 + yf * 95.0) as u8,
                (20.0 + yf * 55.0) as u8,
                (58.0 + yf * 70.0) as u8,
            )
        } else {
            (
                (36.0 + yf * 105.0) as u8,
                (82.0 + yf * 115.0) as u8,
                (165.0 + yf * 65.0) as u8,
            )
        };
        let row = y * w * 4;
        for x in 0..w {
            let xf = x as f32 * inv_w;
            // Mountain silhouette near horizon
            let mx = xf * 9.0 + yaw * 4.0;
            let m_h =
                0.72 + 0.14 * (mx * 1.7).sin() + 0.08 * (mx * 4.1).cos() + 0.04 * (mx * 9.3).sin();
            let idx = row + x * 4;
            if yf > m_h {
                let shade = ((yf - m_h) * 280.0).min(55.0) as u8;
                buf[idx] = if scene_cut {
                    35 + shade / 2
                } else {
                    42 + shade / 3
                };
                buf[idx + 1] = if scene_cut {
                    28 + shade / 3
                } else {
                    52 + shade / 2
                };
                buf[idx + 2] = if scene_cut {
                    52 + shade / 2
                } else {
                    72 + shade / 2
                };
            } else {
                // Soft moving cloud bands
                let cx = xf * 6.0 + t * 0.45 + yaw * 2.5;
                let cy = yf * 4.0;
                let cloud = ((cx * 2.1 + (cy * 3.0).sin()).sin() * (cy * 2.5).cos()).max(0.0);
                let c_add = (cloud * 45.0 * (1.0 - yf * 0.5)) as u8;
                buf[idx] = sr.saturating_add(c_add);
                buf[idx + 1] = sg.saturating_add(c_add);
                buf[idx + 2] = sb.saturating_add(c_add);
            }
            buf[idx + 3] = 255;
        }
    }

    // Perspective-projected textured ground plane
    let focal = h as f32 * 0.65;
    for y in horizon..h {
        let dy = (y - horizon).max(1) as f32;
        let depth = focal / dy;
        let fog = (depth * 0.032).min(0.75);
        let inv_fog = 1.0 - fog;
        let fog_rgb: [f32; 3] = if scene_cut {
            [95.0, 58.0, 110.0]
        } else {
            [135.0, 175.0, 210.0]
        };
        let row = y * w * 4;
        for x in 0..w {
            let sx = (x as f32 * inv_w - 0.5) * 2.0 * depth;
            let wx = cam_x + sx * cos_y - depth * sin_y;
            let wz = cam_z + sx * sin_y + depth * cos_y;
            let s = tex.sample(wx * 2.5, wz * 2.5);
            let idx = row + x * 4;
            buf[idx] = (s[0] as f32 * inv_fog + fog_rgb[0] * fog) as u8;
            buf[idx + 1] = (s[1] as f32 * inv_fog + fog_rgb[1] * fog) as u8;
            buf[idx + 2] = (s[2] as f32 * inv_fog + fog_rgb[2] * fog) as u8;
            buf[idx + 3] = 255;
        }
    }

    // 14 moving high-contrast foreground entities (shaded boxes with highlights & dark borders)
    for i in 0..14 {
        let fi = i as f32;
        let speed = 0.7 + (fi * 0.23) % 1.4;
        let phase = fi * 1.17 + t * speed * 2.2;
        let ex = ((0.5 + 0.42 * phase.sin()) * w as f32) as i32;
        let ey = ((0.44 + 0.36 * (phase * 0.73 + fi).cos().abs()) * h as f32) as i32;
        let scale = 0.6 + 0.7 * ((ey as f32 * inv_h) - 0.35).max(0.1);
        let rw = (w as f32 * 0.045 * scale) as i32;
        let rh = (h as f32 * 0.11 * scale) as i32;
        let base_rgb = match i % 4 {
            0 => [215, 65, 55],
            1 => [55, 175, 225],
            2 => [230, 175, 45],
            _ => [165, 75, 215],
        };
        fill_rect(buf, w, h, ex - rw / 2, ey - rh / 2, rw, rh, base_rgb);
        // Specular top strip + shadow bottom strip
        fill_rect(
            buf,
            w,
            h,
            ex - rw / 2 + 2,
            ey - rh / 2 + 2,
            (rw - 4).max(1),
            (rh / 4).max(2),
            [
                base_rgb[0].saturating_add(45),
                base_rgb[1].saturating_add(45),
                base_rgb[2].saturating_add(45),
            ],
        );
        draw_rect_border(buf, w, h, ex - rw / 2, ey - rh / 2, rw, rh, [18, 18, 22]);
    }

    // 48 fast-moving spark/particle trails
    for p in 0..48 {
        let fp = p as f32;
        let px = (((fp * 73.1 + t * (190.0 + (fp * 17.0) % 240.0)) % w as f32) as i32).max(0);
        let py = (((fp * 41.7 + (t * 3.5 + fp).sin() * 140.0 + h as f32 * 0.45)
            .rem_euclid(h as f32)) as i32)
            .max(0);
        let sz = 3 + (p % 4);
        fill_rect(buf, w, h, px, py, sz, sz, [255, 235, 140]);
    }

    // Crisp static HUD overlay (minimap, health/shield bars, crosshair, text counters)
    let hud_scale = if w >= 2560 { 3 } else { 2 };
    let pad = 20 * hud_scale / 2;
    let map_sz = 96 * hud_scale;
    fill_rect(buf, w, h, pad, pad, map_sz, map_sz, [18, 24, 30]);
    draw_rect_border(buf, w, h, pad, pad, map_sz, map_sz, [180, 210, 235]);
    // Moving radar dots on minimap
    for d in 0..5 {
        let dx = pad + 12 + (((frame * (2 + d) + d * 37) % (map_sz as usize - 24)) as i32);
        let dy = pad + 12 + (((frame * (1 + d) + d * 53) % (map_sz as usize - 24)) as i32);
        fill_rect(buf, w, h, dx, dy, 4, 4, [245, 75, 75]);
    }
    // Bottom-left health/shield bars
    let bar_w = 180 * hud_scale;
    let bar_h = 14 * hud_scale;
    let by = h as i32 - pad - bar_h * 3;
    fill_rect(buf, w, h, pad, by, bar_w, bar_h, [25, 28, 34]);
    fill_rect(
        buf,
        w,
        h,
        pad + 2,
        by + 2,
        (bar_w * 78) / 100,
        bar_h - 4,
        [60, 215, 110],
    );
    draw_rect_border(buf, w, h, pad, by, bar_w, bar_h, [220, 225, 230]);
    draw_text(
        buf,
        w,
        h,
        pad,
        by - 10 * hud_scale,
        hud_scale,
        "HP 78/100  SHIELD 64",
        [240, 244, 248],
    );
    // Top-right telemetry text
    let hud_msg = format!("FPS:60  FR:{frame:03}  PING:14MS");
    draw_text(
        buf,
        w,
        h,
        w as i32 - pad - (hud_msg.len() as i32) * 6 * hud_scale,
        pad,
        hud_scale,
        &hud_msg,
        [240, 248, 255],
    );
    // Center crosshair
    let cx = w as i32 / 2;
    let cy = h as i32 / 2;
    fill_rect(buf, w, h, cx - 10, cy, 8, 2, [240, 255, 240]);
    fill_rect(buf, w, h, cx + 3, cy, 8, 2, [240, 255, 240]);
    fill_rect(buf, w, h, cx, cy - 10, 2, 8, [240, 255, 240]);
    fill_rect(buf, w, h, cx, cy + 3, 2, 8, [240, 255, 240]);
}

/// Scrolling sharp IDE/documentation UI: static sidebar/top/status chrome + crisp 1px
/// syntax-highlighted bitmap code lines + embedded mini-charts scrolling smoothly and
/// with realistic velocity variations (smooth scroll, fast flick, pause, reverse).
struct ScrollCanvas {
    w: usize,
    h: usize,
    rgba: Vec<u8>,
}

impl ScrollCanvas {
    fn new(viewport_w: usize, total_h: usize, scale: i32) -> Self {
        let mut rgba = vec![0u8; viewport_w * total_h * 4];
        fill_rect(
            &mut rgba,
            viewport_w,
            total_h,
            0,
            0,
            viewport_w as i32,
            total_h as i32,
            [22, 25, 32],
        );

        let code_lines = [
            (
                "fn ",
                "encode_frame",
                "(ctx: &mut Encoder, frame: &RgbaFrame) -> Result<Packet> {",
            ),
            (
                "    let ",
                "vbv_budget",
                " = (ctx.bitrate_kbps * ctx.vbv_frames) / ctx.fps;",
            ),
            (
                "    if ",
                "frame.is_keyframe()",
                " || ctx.idr_pending { ctx.reset_dpb(); }",
            ),
            (
                "    let ",
                "aq_weight",
                " = compute_variance_aq(frame.luma(), ctx.aq_strength);",
            ),
            (
                "    // ",
                "Preserve sharp 1px UI text edges under 2-15 Mbps cellular caps",
                "",
            ),
            (
                "    for ",
                "mb_row",
                " in 0..ctx.mb_height { schedule_slice_thread(mb_row); }",
            ),
            (
                "    let ",
                "residual",
                " = motion_search_hex(frame, &ctx.ref_frames[..4], 16);",
            ),
            (
                "    let ",
                "psnr_db",
                " = 10.0 * (255.0 * 255.0 / mse.max(1e-9)).log10();",
            ),
            (
                "    trace!",
                "(\"frame={} bytes={} q={:.2} latency_ms={:.2}\", id, len, qp, ms);",
                "",
            ),
            (
                "    Ok(",
                "Packet::from_annex_b(nal_units, pts, is_idr)",
                ")",
            ),
        ];

        let line_h = 14 * scale;
        let mut y = 12 * scale;
        let mut line_no = 1usize;
        while (y as usize) + (line_h as usize) < total_h {
            // Alternating subtle diff/highlight bands
            if line_no.is_multiple_of(17) {
                fill_rect(
                    &mut rgba,
                    viewport_w,
                    total_h,
                    0,
                    y - 2,
                    viewport_w as i32,
                    line_h,
                    [28, 46, 36],
                );
            } else if line_no.is_multiple_of(23) {
                fill_rect(
                    &mut rgba,
                    viewport_w,
                    total_h,
                    0,
                    y - 2,
                    viewport_w as i32,
                    line_h,
                    [48, 30, 34],
                );
            }
            // Line number gutter
            let num = format!("{line_no:4}");
            draw_text(
                &mut rgba,
                viewport_w,
                total_h,
                8 * scale,
                y,
                scale,
                &num,
                [95, 108, 128],
            );
            // Syntax-highlighted code
            let (kw, ident, rest) = code_lines[line_no % code_lines.len()];
            let mut x = 44 * scale;
            let kw_color = if kw.starts_with("    //") {
                [105, 155, 105]
            } else {
                [198, 120, 221]
            };
            draw_text(&mut rgba, viewport_w, total_h, x, y, scale, kw, kw_color);
            x += (kw.len() as i32) * 6 * scale;
            draw_text(
                &mut rgba,
                viewport_w,
                total_h,
                x,
                y,
                scale,
                ident,
                [97, 175, 239],
            );
            x += (ident.len() as i32) * 6 * scale;
            draw_text(
                &mut rgba,
                viewport_w,
                total_h,
                x,
                y,
                scale,
                rest,
                [220, 224, 232],
            );

            // Every 24 lines, embed a crisp metric card + bar chart (tests mixed UI + graphics)
            if line_no % 24 == 12 && (y as usize) + (90 * scale as usize) < total_h {
                let cy = y + line_h + 4 * scale;
                let card_w = (viewport_w as i32 - 88 * scale).min(520 * scale);
                let card_h = 68 * scale;
                fill_rect(
                    &mut rgba,
                    viewport_w,
                    total_h,
                    44 * scale,
                    cy,
                    card_w,
                    card_h,
                    [30, 34, 44],
                );
                draw_rect_border(
                    &mut rgba,
                    viewport_w,
                    total_h,
                    44 * scale,
                    cy,
                    card_w,
                    card_h,
                    [72, 82, 102],
                );
                draw_text(
                    &mut rgba,
                    viewport_w,
                    total_h,
                    54 * scale,
                    cy + 8 * scale,
                    scale,
                    "BITRATE TELEMETRY  PSNR 41.8DB  SSIM 0.982  P99 6.4MS",
                    [235, 240, 248],
                );
                for b in 0..24 {
                    let bh = (12 + ((b * 17 + line_no * 7) % 36)) as i32 * scale;
                    let bx = 54 * scale + (b as i32) * 14 * scale;
                    let by = cy + card_h - 8 * scale - bh;
                    let color = if b % 6 == 0 {
                        [235, 105, 95]
                    } else {
                        [82, 196, 165]
                    };
                    fill_rect(
                        &mut rgba,
                        viewport_w,
                        total_h,
                        bx,
                        by,
                        10 * scale,
                        bh,
                        color,
                    );
                }
                y = cy + card_h + 8 * scale;
            } else {
                y += line_h;
            }
            line_no += 1;
        }
        Self {
            w: viewport_w,
            h: total_h,
            rgba,
        }
    }
}

fn scroll_offset_for_frame(frame: usize, scale: i32) -> usize {
    let mut off = 0i32;
    for f in 0..frame {
        let step = if f < 60 {
            6 * scale
        } else if f < 90 {
            16 * scale
        } else if f < 105 {
            0
        } else if f < 150 {
            8 * scale
        } else {
            -10 * scale
        };
        off = (off + step).max(0);
    }
    off as usize
}

#[allow(clippy::too_many_arguments)]
fn render_scroll_frame(
    buf: &mut [u8],
    w: usize,
    h: usize,
    frame: usize,
    canvas: &ScrollCanvas,
    sidebar_w: usize,
    top_h: usize,
    bot_h: usize,
    scale: i32,
) {
    // Static chrome: top bar, left sidebar, bottom status bar
    fill_rect(buf, w, h, 0, 0, w as i32, top_h as i32, [30, 34, 42]);
    fill_rect(
        buf,
        w,
        h,
        0,
        top_h as i32,
        sidebar_w as i32,
        (h - top_h - bot_h) as i32,
        [26, 29, 36],
    );
    fill_rect(
        buf,
        w,
        h,
        0,
        (h - bot_h) as i32,
        w as i32,
        bot_h as i32,
        [34, 96, 168],
    );
    // 1px dividers
    fill_rect(buf, w, h, 0, top_h as i32 - 1, w as i32, 1, [62, 68, 82]);
    fill_rect(
        buf,
        w,
        h,
        sidebar_w as i32 - 1,
        top_h as i32,
        1,
        (h - top_h - bot_h) as i32,
        [62, 68, 82],
    );

    draw_text(
        buf,
        w,
        h,
        12 * scale,
        10 * scale,
        scale,
        "NANOCTL-AGENT   X264_ENCODER.RS   NVENC.C   WINDOWS_ENCODER.RS",
        [225, 232, 240],
    );
    let files = [
        "CRATES/NANOCTL-AGENT",
        "  SRC/MEDIA.RS",
        "  SRC/X264_ENCODER.RS",
        "  SRC/X264_SHIM.C",
        "  SRC/NVENC.C",
        "  SRC/WINDOWS_ENCODER.RS",
        "  SRC/ADAPTIVE.RS",
        "  SRC/CODEC.RS",
    ];
    for (i, name) in files.iter().enumerate() {
        let color = if i == 2 {
            [248, 250, 252]
        } else {
            [152, 162, 178]
        };
        draw_text(
            buf,
            w,
            h,
            10 * scale,
            top_h as i32 + 12 * scale + (i as i32) * 16 * scale,
            scale,
            name,
            color,
        );
    }
    let status = format!(
        "UTF-8   RUST   LN {}   60FPS   FRAME {frame:03}",
        1 + frame * 2
    );
    draw_text(
        buf,
        w,
        h,
        12 * scale,
        (h - bot_h) as i32 + 6 * scale,
        scale,
        &status,
        [245, 248, 252],
    );

    // Blit scrolled document viewport
    let view_h = h - top_h - bot_h;
    let max_off = canvas.h.saturating_sub(view_h).max(1);
    let scroll_y = scroll_offset_for_frame(frame, scale) % max_off;
    let row_bytes = canvas.w * 4;
    for y in 0..view_h {
        let dst_off = ((top_h + y) * w + sidebar_w) * 4;
        let src_off = (scroll_y + y) * row_bytes;
        buf[dst_off..dst_off + row_bytes]
            .copy_from_slice(&canvas.rgba[src_off..src_off + row_bytes]);
    }
}

fn plane_mse(
    src: &[u8],
    src_stride: usize,
    dec: &[u8],
    dec_stride: usize,
    w: usize,
    h: usize,
) -> f64 {
    let mut sum = 0u64;
    for y in 0..h {
        let srow = &src[y * src_stride..y * src_stride + w];
        let drow = &dec[y * dec_stride..y * dec_stride + w];
        for x in 0..w {
            let d = i32::from(srow[x]) - i32::from(drow[x]);
            sum += (d * d) as u64;
        }
    }
    sum as f64
}

fn compute_psnr_and_ssim(
    w: usize,
    h: usize,
    reference: &I420Frame,
    decoded: &impl YUVSource,
) -> (f64, f64, f64) {
    let (sy, su, sv) = decoded.strides();
    let y_mse_sum = plane_mse(reference.y(), w, decoded.y(), sy, w, h);
    let u_mse_sum = plane_mse(reference.u(), w / 2, decoded.u(), su, w / 2, h / 2);
    let v_mse_sum = plane_mse(reference.v(), w / 2, decoded.v(), sv, w / 2, h / 2);
    let y_mse = y_mse_sum / (w * h) as f64;
    let yuv_mse = (y_mse_sum + u_mse_sum + v_mse_sum) / ((w * h) as f64 * 1.5);
    let to_psnr = |mse: f64| {
        if mse <= 1e-12 {
            99.0
        } else {
            10.0 * (255.0_f64 * 255.0 / mse).log10()
        }
    };

    // Standard 8x8 block Y-SSIM (Wang et al. 2004: C1=(0.01*255)^2, C2=(0.03*255)^2)
    const C1: f64 = 6.5025;
    const C2: f64 = 58.5225;
    let bx_count = w / 8;
    let by_count = h / 8;
    let src_y = reference.y();
    let dec_y = decoded.y();
    let mut ssim_sum = 0.0;
    for by in 0..by_count {
        let y0 = by * 8;
        for bx in 0..bx_count {
            let x0 = bx * 8;
            let mut sx_sum = 0.0;
            let mut dx_sum = 0.0;
            let mut sxx_sum = 0.0;
            let mut dxx_sum = 0.0;
            let mut sdx_sum = 0.0;
            for dy in 0..8 {
                let srow = &src_y[(y0 + dy) * w + x0..(y0 + dy) * w + x0 + 8];
                let drow = &dec_y[(y0 + dy) * sy + x0..(y0 + dy) * sy + x0 + 8];
                for dx in 0..8 {
                    let s = f64::from(srow[dx]);
                    let d = f64::from(drow[dx]);
                    sx_sum += s;
                    dx_sum += d;
                    sxx_sum += s * s;
                    dxx_sum += d * d;
                    sdx_sum += s * d;
                }
            }
            let n = 64.0;
            let mu_s = sx_sum / n;
            let mu_d = dx_sum / n;
            let var_s = (sxx_sum / n - mu_s * mu_s).max(0.0);
            let var_d = (dxx_sum / n - mu_d * mu_d).max(0.0);
            let cov = sdx_sum / n - mu_s * mu_d;
            let num = (2.0 * mu_s * mu_d + C1) * (2.0 * cov + C2);
            let den = (mu_s * mu_s + mu_d * mu_d + C1) * (var_s + var_d + C2);
            ssim_sum += num / den;
        }
    }
    let y_ssim = ssim_sum / (bx_count * by_count) as f64;
    (to_psnr(y_mse), to_psnr(yuv_mse), y_ssim)
}

#[derive(Debug)]
struct BenchResult {
    scene: &'static str,
    res_label: &'static str,
    target_kbps: u32,
    actual_kbps: f64,
    y_psnr: f64,
    yuv_psnr: f64,
    y_ssim: f64,
    enc_p50_ms: f64,
    enc_p99_ms: f64,
    init_idr_ratio: f64,
    repair_idr_ratio: f64,
    max_idr_ratio: f64,
    idr_count: usize,
    final_tier: u8,
    switches: u32,
}

#[allow(clippy::too_many_arguments)]
fn run_case(
    scene: &'static str,
    res_label: &'static str,
    w: usize,
    h: usize,
    target_kbps: u32,
    frames: usize,
    mode: LatencyMode,
    network_constrained: bool,
    tex: &TerrainTex,
    scroll_canvas: Option<&ScrollCanvas>,
) -> BenchResult {
    let fps = 60u16;
    let mut encoder = X264Encoder::new(target_kbps, fps, mode, (w as u32, h as u32)).unwrap();
    if network_constrained {
        encoder.set_network_constrained(true);
    }
    let mut decoder = openh264::decoder::Decoder::new().unwrap();
    let mut reference = I420Frame::new(w, h).unwrap();

    let scale = if w >= 2560 { 2 } else { 1 };
    let sidebar_w = 240 * scale;
    let top_h = 28 * scale;
    let bot_h = 22 * scale;

    let mut rgba_buf = vec![0u8; w * h * 4];
    let mut encode_ns = Vec::with_capacity(frames);
    let mut total_bytes = 0usize;
    let mut p_bytes_sum = 0usize;
    let mut p_count = 0usize;
    let mut idr_bytes = Vec::new();
    let mut init_idr_bytes = 0usize;
    let mut repair_idr_bytes = 0usize;

    let mut y_psnr_sum = 0.0;
    let mut yuv_psnr_sum = 0.0;
    let mut y_ssim_sum = 0.0;
    let mut metric_count = 0usize;

    let repair_frame = if frames > 120 { 120 } else { frames / 2 };

    for frame_idx in 0..frames {
        // Render outside the encode timer
        if scene == "gaming" {
            render_gaming_frame(&mut rgba_buf, w, h, frame_idx, tex);
        } else {
            render_scroll_frame(
                &mut rgba_buf,
                w,
                h,
                frame_idx,
                scroll_canvas.unwrap(),
                sidebar_w,
                top_h,
                bot_h,
                scale as i32,
            );
        }
        let image = RgbaImage::from_raw(w as u32, h as u32, rgba_buf).unwrap();

        if frame_idx == repair_frame {
            encoder.force_keyframe();
        }
        let t0 = Instant::now();
        let encoded = encoder.encode(&image).unwrap();
        let dt_ns = t0.elapsed().as_nanos() as u64;
        encode_ns.push(dt_ns);

        let len = encoded.bytes.len();
        total_bytes += len;
        let is_idr = is_keyframe(VideoCodec::H264, &encoded.bytes);
        if is_idr {
            idr_bytes.push(len);
            if frame_idx == 0 {
                init_idr_bytes = len;
            }
            if frame_idx == repair_frame {
                repair_idr_bytes = len;
            }
        } else {
            p_bytes_sum += len;
            p_count += 1;
        }

        // Decode and compute PSNR + SSIM (every frame for accuracy)
        if let Some(decoded) = decoder.decode(&encoded.bytes).unwrap() {
            reference.read_rgba(image.as_raw()).unwrap();
            let (yp, yuvp, ys) = compute_psnr_and_ssim(w, h, &reference, &decoded);
            y_psnr_sum += yp;
            yuv_psnr_sum += yuvp;
            y_ssim_sum += ys;
            metric_count += 1;
        }

        rgba_buf = image.into_raw();
    }

    encode_ns.sort_unstable();
    let pct = |f: f64| {
        encode_ns[((encode_ns.len() - 1) as f64 * f).round() as usize] as f64 / 1_000_000.0
    };
    let mean_p = (p_bytes_sum as f64 / p_count.max(1) as f64).max(1.0);
    let max_idr = idr_bytes.iter().copied().max().unwrap_or(0) as f64;
    let actual_kbps = (total_bytes as f64 * 8.0) / (frames as f64 / f64::from(fps)) / 1000.0;
    let (final_tier, switches) = encoder.adapt_state();

    BenchResult {
        scene,
        res_label,
        target_kbps,
        actual_kbps,
        y_psnr: y_psnr_sum / metric_count.max(1) as f64,
        yuv_psnr: yuv_psnr_sum / metric_count.max(1) as f64,
        y_ssim: y_ssim_sum / metric_count.max(1) as f64,
        enc_p50_ms: pct(0.50),
        enc_p99_ms: pct(0.99),
        init_idr_ratio: init_idr_bytes as f64 / mean_p,
        repair_idr_ratio: repair_idr_bytes as f64 / mean_p,
        max_idr_ratio: max_idr / mean_p,
        idr_count: idr_bytes.len(),
        final_tier,
        switches,
    }
}

#[test]
#[ignore = "benchmark"]
fn bench_x264_quality_per_bit() {
    let frames: usize = std::env::var("NANOCTL_BENCH_FRAMES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(180);
    let mode = match std::env::var("NANOCTL_BENCH_MODE").ok().as_deref() {
        Some("responsiveness") => LatencyMode::Responsiveness,
        Some("quality") => LatencyMode::Quality,
        _ => LatencyMode::Balanced,
    };
    let network_constrained = std::env::var("NANOCTL_BENCH_NETWORK_CONSTRAINED")
        .ok()
        .as_deref()
        == Some("1");
    let scenes_filter =
        std::env::var("NANOCTL_BENCH_SCENES").unwrap_or_else(|_| "gaming,scroll".into());
    let res_filter = std::env::var("NANOCTL_BENCH_RES").unwrap_or_else(|_| "1080p,1440p".into());
    let bitrates: Vec<u32> = std::env::var("NANOCTL_BENCH_BITRATES")
        .unwrap_or_else(|_| "2000,5000,10000,15000".into())
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();

    let tex = TerrainTex::new();

    println!(
        "| Scene | Res | Target (kbps) | Actual (kbps) | Y-PSNR (dB) | YUV-PSNR (dB) | Y-SSIM | Enc P50 (ms) | Enc P99 (ms) | Init IDR x | Repair IDR x | IDRs | Tier/Sw |"
    );
    println!(
        "|-------|-----|---------------|---------------|-------------|---------------|--------|--------------|--------------|------------|--------------|------|---------|"
    );

    let resolutions: [(&'static str, usize, usize); 2] =
        [("1080p", 1920, 1080), ("1440p", 2560, 1440)];

    let mut all = Vec::new();
    for &(res_label, w, h) in &resolutions {
        if !res_filter.contains(res_label) {
            continue;
        }
        let scale = if w >= 2560 { 2 } else { 1 };
        let scroll_canvas = if scenes_filter.contains("scroll") {
            Some(ScrollCanvas::new(w - 240 * scale, h * 3, scale as i32))
        } else {
            None
        };
        for &scene in &["gaming", "scroll"] {
            if !scenes_filter.contains(scene) {
                continue;
            }
            for &kbps in &bitrates {
                let r = run_case(
                    scene,
                    res_label,
                    w,
                    h,
                    kbps,
                    frames,
                    mode,
                    network_constrained,
                    &tex,
                    scroll_canvas.as_ref(),
                );
                println!(
                    "| {:6} | {:5} | {:13} | {:13.1} | {:11.3} | {:13.3} | {:6.4} | {:12.2} | {:12.2} | {:10.2} | {:12.2} | {:4} | {}/{:<5} |",
                    r.scene,
                    r.res_label,
                    r.target_kbps,
                    r.actual_kbps,
                    r.y_psnr,
                    r.yuv_psnr,
                    r.y_ssim,
                    r.enc_p50_ms,
                    r.enc_p99_ms,
                    r.init_idr_ratio,
                    r.repair_idr_ratio,
                    r.idr_count,
                    r.final_tier,
                    r.switches,
                );
                all.push(r);
            }
        }
    }

    if !all.is_empty() {
        let n = all.len() as f64;
        let avg_y_psnr = all.iter().map(|r| r.y_psnr).sum::<f64>() / n;
        let avg_yuv_psnr = all.iter().map(|r| r.yuv_psnr).sum::<f64>() / n;
        let avg_ssim = all.iter().map(|r| r.y_ssim).sum::<f64>() / n;
        let avg_p50 = all.iter().map(|r| r.enc_p50_ms).sum::<f64>() / n;
        let avg_p99 = all.iter().map(|r| r.enc_p99_ms).sum::<f64>() / n;
        let avg_init_idr = all.iter().map(|r| r.init_idr_ratio).sum::<f64>() / n;
        let avg_rep_idr = all.iter().map(|r| r.repair_idr_ratio).sum::<f64>() / n;
        let avg_kbps = all.iter().map(|r| r.actual_kbps).sum::<f64>() / n;
        let max_idr = all.iter().map(|r| r.max_idr_ratio).fold(0.0_f64, f64::max);
        println!(
            "\nSUMMARY ({} runs): avg_kbps={:.1} avg_Y_PSNR={:.3}dB avg_YUV_PSNR={:.3}dB avg_Y_SSIM={:.5} avg_P50={:.2}ms avg_P99={:.2}ms avg_init_IDR={:.2}x avg_repair_IDR={:.2}x max_IDR={:.2}x",
            all.len(),
            avg_kbps,
            avg_y_psnr,
            avg_yuv_psnr,
            avg_ssim,
            avg_p50,
            avg_p99,
            avg_init_idr,
            avg_rep_idr,
            max_idr,
        );
    }
}
