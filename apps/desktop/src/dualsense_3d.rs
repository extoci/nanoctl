//! Real-time hardware-accelerated 3D Sony DualSense & DualShock 4 PBR renderer
//! built on `wgpu` (Metal on macOS, DirectX 12 / Vulkan on Windows) with 4x MSAA,
//! Cook-Torrance GGX shading, procedural studio softbox IBL, ACES filmic tone
//! mapping, and per-pixel anti-aliased PlayStation button glyphs & touchpad rings.
//!
//! 3D meshes derived from CC BY 4.0 assets:
//!   - `assets/dualsense3d.bin`: "Sony PS5 DualSense Controller" by be the knight (jayhystic22) (CC BY 4.0)
//!     https://sketchfab.com/3d-models/b1d054ee67204ec1984d5fbebd707cde
//!     Interactive part separation by LaFAirs / driftlab (CC BY 4.0 / MIT).
//!   - `assets/dualshock4_3d.bin`: "DualShock 4 PlayStation Controller" by shaielwolf (CC BY 4.0)
//!     https://sketchfab.com/3d-models/e3c2f0dc16524fc19cdde45bad1de1a9
//!     Interactive part separation by LaFAirs / driftlab (CC BY 4.0 / MIT).

use crate::controller_hub::{ControllerKind, ControllerState};
use crate::dualsense::{LightbarBrightness, MuteLedMode};
use bytemuck::{Pod, Zeroable};
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smallvec::smallvec;
use std::sync::{Arc, Mutex, OnceLock};
use wgpu::util::DeviceExt;

const DUALSENSE_MESH_BYTES: &[u8] = include_bytes!("../assets/dualsense3d.bin");
const DS4_MESH_BYTES: &[u8] = include_bytes!("../assets/dualshock4_3d.bin");

pub const RENDER_W: u32 = 1152;
pub const RENDER_H: u32 = 864;
const MSAA_SAMPLES: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    pos: [f32; 3],
    nrm: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct FrameUniforms {
    view_proj: [[f32; 4]; 4],
    world_rot: [[f32; 4]; 4],
    cam_pos: [f32; 4],
    lightbar_rgb_br: [f32; 4],
    touch0: [f32; 4], // (lx, ly, lz, active)
    touch1: [f32; 4],
    glyph_color_leds: [f32; 4], // (r, g, b, player_leds_bitmask as f32)
    btn_pressed: [f32; 4],      // (triangle, circle, cross, square)
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PartUniforms {
    part_rot: [[f32; 4]; 4],
    pivot_part_id: [f32; 4],  // (px, py, pz, part_id)
    offset_flags: [f32; 4],   // (ox, oy, oz, receive_lightbar)
    albedo_rough: [f32; 4],   // (r, g, b, roughness)
    emissive_metal: [f32; 4], // (er, eg, eb, metallic)
}

struct GpuPart {
    id: u8,
    vbuf: wgpu::Buffer,
    ibuf: wgpu::Buffer,
    index_count: u32,
}

struct GpuRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    msaa_view: wgpu::TextureView,
    resolve_tex: wgpu::Texture,
    resolve_view: wgpu::TextureView,
    depth_view: wgpu::TextureView,
    readback_buf: wgpu::Buffer,
    bytes_per_row: u32,
    frame_ubuf: wgpu::Buffer,
    part_ubuf: wgpu::Buffer,
    part_stride: u32,
    bind_group: wgpu::BindGroup,
    dualsense_parts: Vec<GpuPart>,
    ds4_parts: Vec<GpuPart>,
}

const PBR_WGSL: &str = r#"
struct FrameUniforms {
    view_proj: mat4x4<f32>,
    world_rot: mat4x4<f32>,
    cam_pos: vec4<f32>,
    lightbar_rgb_br: vec4<f32>,
    touch0: vec4<f32>,
    touch1: vec4<f32>,
    glyph_color_leds: vec4<f32>,
    btn_pressed: vec4<f32>,
};

struct PartUniforms {
    part_rot: mat4x4<f32>,
    pivot_part_id: vec4<f32>,
    offset_flags: vec4<f32>,
    albedo_rough: vec4<f32>,
    emissive_metal: vec4<f32>,
};

@group(0) @binding(0) var<uniform> frame: FrameUniforms;
@group(0) @binding(1) var<uniform> part: PartUniforms;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) nrm: vec3<f32>,
};

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_nrm: vec3<f32>,
    @location(2) local_pos: vec3<f32>,
    @location(3) local_nrm: vec3<f32>,
};

@vertex
fn vs_main(v: VsIn) -> VsOut {
    let pivot = part.pivot_part_id.xyz;
    let offset = part.offset_flags.xyz;
    let lp = (part.part_rot * vec4<f32>(v.pos - pivot, 0.0)).xyz + pivot + offset;
    let ln = normalize((part.part_rot * vec4<f32>(v.nrm, 0.0)).xyz);

    let wp = (frame.world_rot * vec4<f32>(lp, 1.0)).xyz;
    let wn = normalize((frame.world_rot * vec4<f32>(ln, 0.0)).xyz);

    var out: VsOut;
    out.clip_pos = frame.view_proj * vec4<f32>(wp, 1.0);
    out.world_pos = wp;
    out.world_nrm = wn;
    out.local_pos = lp;
    out.local_nrm = ln;
    return out;
}

const PI: f32 = 3.14159265359;

fn d_ggx(ndh: f32, rough: f32) -> f32 {
    let a = rough * rough;
    let a2 = a * a;
    let d = ndh * ndh * (a2 - 1.0) + 1.0;
    return a2 / max(PI * d * d, 0.0001);
}

fn g_schlick(ndv: f32, rough: f32) -> f32 {
    let r = rough + 1.0;
    let k = (r * r) / 8.0;
    return ndv / max(ndv * (1.0 - k) + k, 0.0001);
}

fn g_smith(ndv: f32, ndl: f32, rough: f32) -> f32 {
    return g_schlick(ndv, rough) * g_schlick(ndl, rough);
}

fn f_schlick(cos_t: f32, f0: vec3<f32>) -> vec3<f32> {
    return f0 + (vec3<f32>(1.0) - f0) * pow(clamp(1.0 - cos_t, 0.0, 1.0), 5.0);
}

// Procedural studio softbox IBL environment map
fn sample_studio_env(dir: vec3<f32>, rough: f32) -> vec3<f32> {
    let d = normalize(dir);
    let up = d.y * 0.5 + 0.5;
    // Soft dark-to-cool-slate studio dome
    var env = mix(vec3<f32>(0.06, 0.07, 0.09), vec3<f32>(0.24, 0.27, 0.34), smoothstep(0.0, 1.0, up));

    let sharpness = mix(36.0, 3.0, rough * rough);
    // Overhead softbox strip
    let top_box = pow(max(dot(d, normalize(vec3<f32>(-0.15, 0.92, 0.36))), 0.0), sharpness);
    env += vec3<f32>(1.35, 1.38, 1.45) * top_box * mix(1.0, 0.35, rough);

    // Key warm-white studio card (front-left-top)
    let key_card = pow(max(dot(d, normalize(vec3<f32>(-0.62, 0.48, 0.62))), 0.0), sharpness * 0.7);
    env += vec3<f32>(1.15, 1.12, 1.08) * key_card * mix(0.9, 0.35, rough);

    // Cool rim strip (back-right-top)
    let rim_strip = pow(max(dot(d, normalize(vec3<f32>(0.76, 0.44, -0.48))), 0.0), sharpness * 0.9);
    env += vec3<f32>(0.65, 0.82, 1.15) * rim_strip * mix(0.85, 0.30, rough);

    // Subtle low horizon bounce
    let horizon = exp(-abs(d.y) * 5.0) * 0.14;
    env += vec3<f32>(0.20, 0.24, 0.32) * horizon;
    return env;
}

fn eval_light(
    n: vec3<f32>,
    v: vec3<f32>,
    l: vec3<f32>,
    radiance: vec3<f32>,
    albedo: vec3<f32>,
    metallic: f32,
    rough: f32,
    f0: vec3<f32>,
) -> vec3<f32> {
    let h = normalize(v + l);
    let ndl = max(dot(n, l), 0.0);
    let ndv = max(dot(n, v), 0.001);
    let ndh = max(dot(n, h), 0.0);
    let hdv = max(dot(h, v), 0.0);

    let d = d_ggx(ndh, rough);
    let g = g_smith(ndv, ndl, rough);
    let f = f_schlick(hdv, f0);

    let spec = (d * g * f) / max(4.0 * ndv * ndl, 0.001);
    let kd = (vec3<f32>(1.0) - f) * (1.0 - metallic);
    return (kd * albedo / PI + spec) * radiance * ndl;
}

fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / max(dot(ba, ba), 0.00001), 0.0, 1.0);
    return length(pa - ba * h);
}

fn aces_filmic(x: vec3<f32>) -> vec3<f32> {
    let a = 2.51;
    let b = 0.03;
    let c = 2.43;
    let d = 0.59;
    let e = 0.14;
    return clamp((x * (a * x + b)) / (x * (c * x + d) + e), vec3<f32>(0.0), vec3<f32>(1.0));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let n = normalize(in.world_nrm);
    let v = normalize(frame.cam_pos.xyz - in.world_pos);
    let part_id = i32(part.pivot_part_id.w + 0.5);

    var albedo = part.albedo_rough.rgb;
    var rough = clamp(part.albedo_rough.w, 0.05, 0.98);
    let metallic = clamp(part.emissive_metal.w, 0.0, 1.0);
    var emissive = part.emissive_metal.rgb;

    // Subtle micro-grain on back grip shell & thumbsticks
    if (part_id == 1 || part_id == 6 || part_id == 7) {
        let g = sin(in.local_pos.x * 160.0) * sin(in.local_pos.y * 160.0) * sin(in.local_pos.z * 160.0);
        rough = clamp(rough + g * 0.035, 0.06, 0.95);
    }

    // Per-pixel 5 individual Player Indicator LEDs along DualSense lower touchpad edge (part 3)
    let is_ds4 = frame.cam_pos.w > 0.5;
    if (!is_ds4 && part_id == 3 && in.local_pos.z > 0.45 && in.local_pos.y < 0.80 && abs(in.local_pos.x) < 0.46) {
        let mask = u32(frame.glyph_color_leds.w + 0.5);
        var led_on: f32 = 0.0;
        var led_dot: f32 = 0.0;
        for (var i: u32 = 0u; i < 5u; i = i + 1u) {
            let lx = -0.32 + f32(i) * 0.16;
            let dist = length(in.local_pos.xy - vec2<f32>(lx, 0.745));
            led_dot = max(led_dot, smoothstep(0.030, 0.018, dist));
            if ((mask & (1u << i)) != 0u) {
                led_on = max(led_on, smoothstep(0.032, 0.012, dist));
            }
        }
        albedo = mix(albedo, vec3<f32>(0.05, 0.06, 0.08), led_dot * 0.55);
        albedo = mix(albedo, vec3<f32>(0.96, 0.99, 1.0), led_on);
        emissive += vec3<f32>(1.15, 1.45, 2.1) * led_on;
    }

    // Per-pixel anti-aliased PlayStation face button SDF glyphs (parts 12..15)
    // Use local_nrm.z > 0.72 so glyphs stay cleanly on the top cap even when depressed
    // or tilted on the curved DualSense faceplate (avoids clipping Circle on press).
    if (part_id >= 12 && part_id <= 15 && normalize(in.local_nrm).z > 0.72) {
        var sd = 1.0;
        var pressed = 0.0;
        var ds4_col = frame.glyph_color_leds.rgb;
        if (part_id == 12) {
            // Triangle (optically centered inside the circular cap)
            let center = select(vec2<f32>(1.7235, 1.3311), vec2<f32>(1.8308, 1.1577), is_ds4);
            let p = in.local_pos.xy - center;
            let r = select(0.095, 0.098, is_ds4);
            let p0 = vec2<f32>(0.0, r * 0.84);
            let p1 = vec2<f32>(r * 0.84, -r * 0.62);
            let p2 = vec2<f32>(-r * 0.84, -r * 0.62);
            sd = min(min(sd_segment(p, p0, p1), sd_segment(p, p1, p2)), sd_segment(p, p2, p0));
            pressed = frame.btn_pressed.x;
            ds4_col = vec3<f32>(0.10, 0.76, 0.45);
        } else if (part_id == 13) {
            // Circle
            let center = select(vec2<f32>(2.1151, 0.8957), vec2<f32>(2.2492, 0.7393), is_ds4);
            let p = in.local_pos.xy - center;
            sd = abs(length(p) - select(0.088, 0.092, is_ds4));
            pressed = frame.btn_pressed.y;
            ds4_col = vec3<f32>(0.92, 0.24, 0.24);
        } else if (part_id == 14) {
            // Cross
            let center = select(vec2<f32>(1.7326, 0.5046), vec2<f32>(1.8308, 0.3208), is_ds4);
            let p = in.local_pos.xy - center;
            let r = select(0.078, 0.082, is_ds4);
            sd = min(
                sd_segment(p, vec2<f32>(-r, -r), vec2<f32>(r, r)),
                sd_segment(p, vec2<f32>(-r, r), vec2<f32>(r, -r)),
            );
            pressed = frame.btn_pressed.z;
            ds4_col = vec3<f32>(0.24, 0.54, 0.98);
        } else {
            // Square
            let center = select(vec2<f32>(1.3971, 0.9108), vec2<f32>(1.4124, 0.7393), is_ds4);
            let p = in.local_pos.xy - center;
            let r = select(0.076, 0.080, is_ds4);
            let a = vec2<f32>(-r, -r);
            let b = vec2<f32>(r, -r);
            let c = vec2<f32>(r, r);
            let d = vec2<f32>(-r, r);
            sd = min(min(sd_segment(p, a, b), sd_segment(p, b, c)), min(sd_segment(p, c, d), sd_segment(p, d, a)));
            pressed = frame.btn_pressed.w;
            ds4_col = vec3<f32>(0.92, 0.30, 0.66);
        }
        let aa = max(fwidth(sd) * 1.25, 0.003);
        let mask = 1.0 - smoothstep(0.012 - aa, 0.012 + aa, sd);
        let base_gcol = select(frame.glyph_color_leds.rgb, ds4_col, is_ds4);
        let pressed_gcol = select(vec3<f32>(0.05, 0.36, 0.95), vec3<f32>(1.0, 1.0, 1.0), is_ds4);
        let gcol = mix(base_gcol, pressed_gcol, pressed);
        albedo = mix(albedo, gcol, mask * 0.96);
        emissive = mix(emissive, gcol * select(0.9, 0.45 + pressed * 0.9, is_ds4), mask * select(pressed, 1.0, is_ds4));
    }

    // DualShock 4 v2 glowing RGB lightbar slit on top of touchpad + top-edge lightbar prism
    if (is_ds4 && frame.lightbar_rgb_br.w > 0.02) {
        let lb_rgb = frame.lightbar_rgb_br.rgb;
        if (part_id == 3 && in.local_pos.z > 0.76) {
            let slit_y = abs(in.local_pos.y - 1.54);
            let slit_x = max(abs(in.local_pos.x) - 0.80, 0.0);
            let d_slit = length(vec2<f32>(slit_x, slit_y));
            let slit_core = smoothstep(0.036, 0.012, d_slit);
            let slit_glow = exp(-d_slit * 8.5) * 0.45;
            albedo = mix(albedo, lb_rgb, slit_core);
            emissive += lb_rgb * (slit_core * 2.6 + slit_glow);
        }
        if (part_id == 1 && in.local_pos.y > 1.52 && abs(in.local_pos.x) < 0.85 && in.local_pos.z > -0.35 && in.local_pos.z < 0.55) {
            let bar_x = max(abs(in.local_pos.x) - 0.66, 0.0);
            let bar_z = max(abs(in.local_pos.z - 0.12) - 0.22, 0.0);
            let d_bar = length(vec2<f32>(bar_x, bar_z));
            let bar_mask = smoothstep(0.08, 0.015, d_bar);
            albedo = mix(albedo, lb_rgb, bar_mask);
            emissive += lb_rgb * bar_mask * 2.4;
        }
    }

    // Per-pixel high-contrast 2-finger touch markers on the 3D touchpad (part 3)
    // Dark backing ring ensures crisp readability even on White / light touchpads.
    let tp_z_min = select(0.45, 0.60, is_ds4);
    if (part_id == 3 && in.local_pos.z > tp_z_min) {
        if (frame.touch0.w > 0.5) {
            let d0 = length(in.local_pos.xy - frame.touch0.xy);
            let dark_bg0 = smoothstep(0.135, 0.075, d0);
            let ring0 = exp(-pow((d0 - 0.088) / 0.019, 2.0));
            let dot0 = smoothstep(0.040, 0.014, d0);
            let c0 = vec3<f32>(0.06, 0.46, 0.98);
            albedo = mix(albedo, vec3<f32>(0.03, 0.05, 0.09), dark_bg0 * 0.72);
            emissive += c0 * (ring0 * 1.35 + dot0 * 1.15) + vec3<f32>(0.85, 0.95, 1.0) * dot0 * 0.55;
        }
        if (frame.touch1.w > 0.5) {
            let d1 = length(in.local_pos.xy - frame.touch1.xy);
            let dark_bg1 = smoothstep(0.135, 0.075, d1);
            let ring1 = exp(-pow((d1 - 0.088) / 0.019, 2.0));
            let dot1 = smoothstep(0.040, 0.014, d1);
            let c1 = vec3<f32>(0.62, 0.16, 0.96);
            albedo = mix(albedo, vec3<f32>(0.06, 0.03, 0.10), dark_bg1 * 0.72);
            emissive += c1 * (ring1 * 1.35 + dot1 * 1.15) + vec3<f32>(0.96, 0.88, 1.0) * dot1 * 0.55;
        }
    }

    let f0 = mix(vec3<f32>(0.04), albedo, metallic);

    // Balanced 3-point studio lighting (keeps white shells sculpted, never blown out)
    let key_l = normalize(vec3<f32>(-0.52, 0.64, 0.58));
    let fill_l = normalize(vec3<f32>(0.62, 0.25, 0.74));
    let rim_l = normalize(vec3<f32>(0.64, 0.54, -0.55));

    var lo = vec3<f32>(0.0);
    lo += eval_light(n, v, key_l, vec3<f32>(1.42, 1.40, 1.38), albedo, metallic, rough, f0);
    lo += eval_light(n, v, fill_l, vec3<f32>(0.42, 0.47, 0.56), albedo, metallic, rough, f0);
    lo += eval_light(n, v, rim_l, vec3<f32>(0.88, 1.02, 1.28), albedo, metallic, rough, f0);

    // Studio IBL diffuse + specular reflection
    let ndv = max(dot(n, v), 0.001);
    let r_dir = reflect(-v, n);
    let env_spec = sample_studio_env(r_dir, rough);
    let env_diff = sample_studio_env(n, 0.92);
    let fres = f0 + (max(vec3<f32>(1.0 - rough), f0) - f0) * pow(clamp(1.0 - ndv, 0.0, 1.0), 5.0);
    let kd_env = (vec3<f32>(1.0) - fres) * (1.0 - metallic);
    var color = lo + kd_env * albedo * env_diff * 0.52 + fres * env_spec * 0.62;

    // Live RGB lightbar physical light spill onto touchpad & adjacent shell bevels
    if (!is_ds4 && part.offset_flags.w > 0.5 && frame.lightbar_rgb_br.w > 0.04) {
        let lb_rgb = frame.lightbar_rgb_br.rgb;
        let lb_br = frame.lightbar_rgb_br.w;
        // Distance to U-shaped lightbar sides (|x| ~ 1.04) and bottom (y ~ 0.56)
        let d_side = length(vec2<f32>(abs(in.local_pos.x) - 1.03, clamp(in.local_pos.y, 0.56, 1.58) - in.local_pos.y));
        let d_bot = length(vec2<f32>(clamp(in.local_pos.x, -1.03, 1.03) - in.local_pos.x, in.local_pos.y - 0.56));
        let d_lb = min(d_side, d_bot);
        let d_z = abs(in.local_pos.z - 0.68);
        let atten = 1.0 / (1.0 + (d_lb * d_lb * 22.0 + d_z * d_z * 14.0));
        color += lb_rgb * albedo * atten * 0.70 * lb_br;
    }

    color += emissive;
    color = aces_filmic(color * 0.86);
    color = pow(color, vec3<f32>(1.0 / 2.2));
    return vec4<f32>(color, 1.0);
}
"#;

fn mat4_mul(a: [[f32; 4]; 4], b: [[f32; 4]; 4]) -> [[f32; 4]; 4] {
    // Column-major 4x4 matrix multiplication (WGSL mat4x4 convention)
    let mut r = [[0.0f32; 4]; 4];
    for col in 0..4 {
        for row in 0..4 {
            r[col][row] = a[0][row] * b[col][0]
                + a[1][row] * b[col][1]
                + a[2][row] * b[col][2]
                + a[3][row] * b[col][3];
        }
    }
    r
}

fn mat4_identity() -> [[f32; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_rot_x(a: f32) -> [[f32; 4]; 4] {
    let (s, c) = a.sin_cos();
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, c, s, 0.0],
        [0.0, -s, c, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_rot_y(a: f32) -> [[f32; 4]; 4] {
    let (s, c) = a.sin_cos();
    [
        [c, 0.0, -s, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [s, 0.0, c, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_rot_z(a: f32) -> [[f32; 4]; 4] {
    let (s, c) = a.sin_cos();
    [
        [c, s, 0.0, 0.0],
        [-s, c, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_perspective(fov_y_rad: f32, aspect: f32, near: f32, far: f32) -> [[f32; 4]; 4] {
    let f = 1.0 / (fov_y_rad * 0.5).tan();
    let nf = 1.0 / (near - far);
    [
        [f / aspect, 0.0, 0.0, 0.0],
        [0.0, f, 0.0, 0.0],
        [0.0, 0.0, far * nf, -1.0],
        [0.0, 0.0, near * far * nf, 0.0],
    ]
}

fn mat4_translate(x: f32, y: f32, z: f32) -> [[f32; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [x, y, z, 1.0],
    ]
}

#[inline]
fn srgb_to_linear(c: f32) -> f32 {
    c.clamp(0.0, 1.0).powf(2.2)
}

#[inline]
fn hex_linear(c: u32) -> [f32; 3] {
    [
        srgb_to_linear(((c >> 16) & 0xff) as f32 / 255.0),
        srgb_to_linear(((c >> 8) & 0xff) as f32 / 255.0),
        srgb_to_linear((c & 0xff) as f32 / 255.0),
    ]
}

#[inline]
fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn load_packed_mesh(device: &wgpu::Device, b: &[u8]) -> Option<Vec<GpuPart>> {
    if b.len() < 10 || &b[0..4] != b"DS3D" {
        return None;
    }
    let num_parts = u16::from_le_bytes([b[4], b[5]]) as usize;
    let scale = f32::from_le_bytes([b[6], b[7], b[8], b[9]]);
    let mut off = 10usize;
    let mut parts = Vec::with_capacity(num_parts);
    for _ in 0..num_parts {
        let id = b[off];
        let nv = u16::from_le_bytes([b[off + 1], b[off + 2]]) as usize;
        let ni = u32::from_le_bytes([b[off + 3], b[off + 4], b[off + 5], b[off + 6]]) as usize;
        off += 7;
        let mut verts = Vec::with_capacity(nv);
        for _ in 0..nv {
            let px = i16::from_le_bytes([b[off], b[off + 1]]) as f32 / 32767.0 * scale;
            let py = i16::from_le_bytes([b[off + 2], b[off + 3]]) as f32 / 32767.0 * scale;
            let pz = i16::from_le_bytes([b[off + 4], b[off + 5]]) as f32 / 32767.0 * scale;
            let nx = (b[off + 6] as i8) as f32 / 127.0;
            let ny = (b[off + 7] as i8) as f32 / 127.0;
            let nz = (b[off + 8] as i8) as f32 / 127.0;
            off += 9;
            let nl = (nx * nx + ny * ny + nz * nz).sqrt().max(1e-5);
            verts.push(Vertex {
                pos: [px, py, pz],
                nrm: [nx / nl, ny / nl, nz / nl],
            });
        }
        let mut indices = Vec::with_capacity(ni);
        for _ in 0..ni {
            indices.push(u16::from_le_bytes([b[off], b[off + 1]]));
            off += 2;
        }
        let vbuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("ds3d-vbuf"),
            contents: bytemuck::cast_slice(&verts),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let ibuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("ds3d-ibuf"),
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        parts.push(GpuPart {
            id,
            vbuf,
            ibuf,
            index_count: ni as u32,
        });
    }
    Some(parts)
}

fn init_gpu_renderer() -> Option<GpuRenderer> {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..Default::default()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
    }))
    .ok()?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("nanoctl-dualsense-3d"),
        required_features: wgpu::Features::empty(),
        required_limits: wgpu::Limits::downlevel_defaults(),
        memory_hints: wgpu::MemoryHints::Performance,
        trace: wgpu::Trace::Off,
    }))
    .ok()?;

    // Decode packed DualSense + DualShock 4 meshes and upload to GPU once
    let dualsense_parts = load_packed_mesh(&device, DUALSENSE_MESH_BYTES)?;
    let ds4_parts = load_packed_mesh(&device, DS4_MESH_BYTES)?;
    let max_parts = dualsense_parts.len().max(ds4_parts.len()).max(1);

    let min_align = device.limits().min_uniform_buffer_offset_alignment.max(256);
    let part_size = std::mem::size_of::<PartUniforms>() as u32;
    let part_stride = part_size.div_ceil(min_align) * min_align;

    let frame_ubuf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ds3d-frame-ubuf"),
        size: std::mem::size_of::<FrameUniforms>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let part_ubuf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ds3d-part-ubuf"),
        size: (part_stride as u64) * (max_parts as u64),
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ds3d-bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(part_size as u64),
                },
                count: None,
            },
        ],
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("ds3d-bg"),
        layout: &bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: frame_ubuf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &part_ubuf,
                    offset: 0,
                    size: wgpu::BufferSize::new(part_size as u64),
                }),
            },
        ],
    });

    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("ds3d-pbr-shader"),
        source: wgpu::ShaderSource::Wgsl(PBR_WGSL.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("ds3d-pl"),
        bind_group_layouts: &[&bgl],
        push_constant_ranges: &[],
    });

    let color_fmt = wgpu::TextureFormat::Bgra8Unorm;
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("ds3d-pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<Vertex>() as u64,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &[
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x3,
                        offset: 0,
                        shader_location: 0,
                    },
                    wgpu::VertexAttribute {
                        format: wgpu::VertexFormat::Float32x3,
                        offset: 12,
                        shader_location: 1,
                    },
                ],
            }],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: color_fmt,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: Some(wgpu::Face::Back),
            front_face: wgpu::FrontFace::Ccw,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: true,
            depth_compare: wgpu::CompareFunction::Less,
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: MSAA_SAMPLES,
            mask: !0,
            alpha_to_coverage_enabled: false,
        },
        multiview: None,
        cache: None,
    });

    let size = wgpu::Extent3d {
        width: RENDER_W,
        height: RENDER_H,
        depth_or_array_layers: 1,
    };
    let msaa_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("ds3d-msaa"),
        size,
        mip_level_count: 1,
        sample_count: MSAA_SAMPLES,
        dimension: wgpu::TextureDimension::D2,
        format: color_fmt,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let resolve_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("ds3d-resolve"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: color_fmt,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let depth_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("ds3d-depth"),
        size,
        mip_level_count: 1,
        sample_count: MSAA_SAMPLES,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });

    let unpadded = RENDER_W * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let bytes_per_row = unpadded.div_ceil(align) * align;
    let readback_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ds3d-readback"),
        size: (bytes_per_row as u64) * (RENDER_H as u64),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let resolve_view = resolve_tex.create_view(&Default::default());
    Some(GpuRenderer {
        device,
        queue,
        pipeline,
        msaa_view: msaa_tex.create_view(&Default::default()),
        resolve_tex,
        resolve_view,
        depth_view: depth_tex.create_view(&Default::default()),
        readback_buf,
        bytes_per_row,
        frame_ubuf,
        part_ubuf,
        part_stride,
        bind_group,
        dualsense_parts,
        ds4_parts,
    })
}

fn build_part_uniform(
    part_id: u8,
    ctrl: &ControllerState,
    elapsed_secs: f32,
    lb_rgb: [f32; 3],
    lb_br: f32,
) -> PartUniforms {
    let cw = ctrl.colorway;
    let shell_front = hex_linear(cw.shell);
    let shell_back = hex_linear(cw.shell_lo);
    let trim = hex_linear(cw.trim);
    let touchpad = hex_linear(cw.touchpad);
    let btn_base = hex_linear(cw.buttons);
    let active_blue = [0.06, 0.28, 0.96];

    let mut rot = mat4_identity();
    let mut pivot = [0.0f32; 3];
    let mut offset = [0.0f32; 3];
    let mut receive_lb = 0.0f32;
    let mut albedo = trim;
    let mut rough = 0.32f32;
    let mut metallic = 0.04f32;
    let mut emissive = [0.0f32; 3];

    let set_btn = |pressed: bool,
                   glow: [f32; 3],
                   albedo: &mut [f32; 3],
                   emissive: &mut [f32; 3],
                   rough: &mut f32,
                   metallic: &mut f32| {
        if pressed {
            *albedo = glow;
            *emissive = [glow[0] * 1.4, glow[1] * 1.4, glow[2] * 1.4];
            *rough = 0.14;
            *metallic = 0.02;
        } else {
            *albedo = btn_base;
            *rough = 0.16;
            *metallic = 0.04;
        }
    };

    match part_id {
        0 => {
            albedo = shell_front;
            rough = 0.30;
            metallic = 0.06;
            receive_lb = 1.0;
        }
        1 => {
            albedo = shell_back;
            rough = 0.44;
            metallic = 0.04;
        }
        2 => {
            // Glossy / satin piano-black middle collar
            albedo = trim;
            rough = 0.17;
            metallic = 0.08;
            receive_lb = 1.0;
        }
        3 => {
            // Touchpad
            albedo = touchpad;
            rough = 0.34;
            metallic = 0.03;
            receive_lb = 1.0;
            if ctrl.buttons.touchpad {
                offset[2] = -0.012;
                emissive = [lb_rgb[0] * 0.18, lb_rgb[1] * 0.18, lb_rgb[2] * 0.18];
            }
        }
        4 => {
            // Emissive RGB lightbar
            albedo = lb_rgb;
            rough = 0.12;
            let gain = 0.30 + 2.5 * lb_br;
            emissive = [lb_rgb[0] * gain, lb_rgb[1] * gain, lb_rgb[2] * gain];
        }
        5 => {
            // Player LEDs (per-pixel in shader)
            albedo = [0.02, 0.02, 0.03];
            rough = 0.15;
        }
        6 => {
            // Left thumbstick
            pivot = if ctrl.kind == ControllerKind::DualShock4 {
                [-0.931, -0.068, 0.527]
            } else {
                [-0.905, -0.041, 0.633]
            };
            let rx = ctrl.left_stick[1].clamp(-1.0, 1.0) * 0.42;
            let ry = ctrl.left_stick[0].clamp(-1.0, 1.0) * 0.42;
            rot = mat4_mul(mat4_rot_y(ry), mat4_rot_x(rx));
            if ctrl.buttons.l3 {
                offset[2] = -0.06;
                albedo = active_blue;
                emissive = [0.08, 0.30, 0.95];
                rough = 0.28;
            } else {
                albedo = [0.035, 0.038, 0.045];
                rough = 0.48;
                metallic = 0.10;
            }
        }
        7 => {
            // Right thumbstick
            pivot = if ctrl.kind == ControllerKind::DualShock4 {
                [0.931, -0.068, 0.527]
            } else {
                [0.916, -0.041, 0.633]
            };
            let rx = ctrl.right_stick[1].clamp(-1.0, 1.0) * 0.42;
            let ry = ctrl.right_stick[0].clamp(-1.0, 1.0) * 0.42;
            rot = mat4_mul(mat4_rot_y(ry), mat4_rot_x(rx));
            if ctrl.buttons.r3 {
                offset[2] = -0.06;
                albedo = active_blue;
                emissive = [0.08, 0.30, 0.95];
                rough = 0.28;
            } else {
                albedo = [0.035, 0.038, 0.045];
                rough = 0.48;
                metallic = 0.10;
            }
        }
        8 => {
            // L2 analog trigger
            let t = ctrl.l2_analog as f32 / 255.0;
            pivot = if ctrl.kind == ControllerKind::DualShock4 {
                [-1.772, 1.366, 0.042]
            } else {
                [-1.814, 1.80, 0.14]
            };
            rot = mat4_rot_x(-t * 0.48);
            offset[1] = -t * 0.06;
            albedo = lerp3([0.03, 0.035, 0.042], active_blue, t);
            emissive = [
                active_blue[0] * t * 1.1,
                active_blue[1] * t * 1.1,
                active_blue[2] * t * 1.1,
            ];
            rough = 0.36;
        }
        9 => {
            // R2 analog trigger
            let t = ctrl.r2_analog as f32 / 255.0;
            pivot = if ctrl.kind == ControllerKind::DualShock4 {
                [1.772, 1.366, 0.042]
            } else {
                [1.828, 1.80, 0.14]
            };
            rot = mat4_rot_x(-t * 0.48);
            offset[1] = -t * 0.06;
            albedo = lerp3([0.03, 0.035, 0.042], active_blue, t);
            emissive = [
                active_blue[0] * t * 1.1,
                active_blue[1] * t * 1.1,
                active_blue[2] * t * 1.1,
            ];
            rough = 0.36;
        }
        10 => {
            if ctrl.buttons.l1 {
                offset[1] = -0.07;
            }
            set_btn(
                ctrl.buttons.l1,
                active_blue,
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
            if !ctrl.buttons.l1 {
                albedo = [0.03, 0.035, 0.042];
                rough = 0.34;
            }
        }
        11 => {
            if ctrl.buttons.r1 {
                offset[1] = -0.07;
            }
            set_btn(
                ctrl.buttons.r1,
                active_blue,
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
            if !ctrl.buttons.r1 {
                albedo = [0.03, 0.035, 0.042];
                rough = 0.34;
            }
        }
        12 => {
            if ctrl.buttons.triangle {
                offset[2] = -0.055;
            }
            set_btn(
                ctrl.buttons.triangle,
                [0.04, 0.72, 0.38],
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        13 => {
            if ctrl.buttons.circle {
                offset[2] = -0.055;
            }
            set_btn(
                ctrl.buttons.circle,
                [0.92, 0.12, 0.14],
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        14 => {
            if ctrl.buttons.cross {
                offset[2] = -0.055;
            }
            set_btn(
                ctrl.buttons.cross,
                [0.08, 0.36, 0.98],
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        15 => {
            if ctrl.buttons.square {
                offset[2] = -0.055;
            }
            set_btn(
                ctrl.buttons.square,
                [0.72, 0.14, 0.88],
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        16 => {
            if ctrl.buttons.dpad_up {
                offset[2] = -0.05;
            }
            set_btn(
                ctrl.buttons.dpad_up,
                active_blue,
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        17 => {
            if ctrl.buttons.dpad_down {
                offset[2] = -0.05;
            }
            set_btn(
                ctrl.buttons.dpad_down,
                active_blue,
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        18 => {
            if ctrl.buttons.dpad_left {
                offset[2] = -0.05;
            }
            set_btn(
                ctrl.buttons.dpad_left,
                active_blue,
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        19 => {
            if ctrl.buttons.dpad_right {
                offset[2] = -0.05;
            }
            set_btn(
                ctrl.buttons.dpad_right,
                active_blue,
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        20 => {
            if ctrl.buttons.ps {
                offset[2] = -0.04;
                albedo = active_blue;
                emissive = [0.12, 0.45, 1.4];
                rough = 0.10;
            } else {
                albedo = [0.05, 0.055, 0.07];
                rough = 0.10;
                metallic = 0.25;
            }
        }
        21 => {
            let glow = match ctrl.output.mute_led {
                MuteLedMode::Off => 0.0,
                MuteLedMode::Solid => 1.0,
                MuteLedMode::Pulse => (elapsed_secs * 3.8).sin() * 0.45 + 0.55,
            };
            let g = if ctrl.buttons.mute { 1.0 } else { glow };
            if ctrl.buttons.mute {
                offset[2] = -0.04;
            }
            if g > 0.02 {
                albedo = [0.95, 0.52, 0.04];
                emissive = [1.8 * g, 0.85 * g, 0.06 * g];
                rough = 0.18;
            } else {
                albedo = [0.05, 0.055, 0.065];
                rough = 0.22;
            }
        }
        22 => {
            if ctrl.buttons.create {
                offset[2] = -0.045;
            }
            set_btn(
                ctrl.buttons.create,
                active_blue,
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        23 => {
            if ctrl.buttons.options {
                offset[2] = -0.045;
            }
            set_btn(
                ctrl.buttons.options,
                active_blue,
                &mut albedo,
                &mut emissive,
                &mut rough,
                &mut metallic,
            );
        }
        _ => {}
    }

    PartUniforms {
        part_rot: rot,
        pivot_part_id: [pivot[0], pivot[1], pivot[2], part_id as f32],
        offset_flags: [offset[0], offset[1], offset[2], receive_lb],
        albedo_rough: [albedo[0], albedo[1], albedo[2], rough],
        emissive_metal: [emissive[0], emissive[1], emissive[2], metallic],
    }
}

/// Hardware-render the 3D DualSense with 4x MSAA PBR into a GPUI `RenderImage` (BGRA8).
/// Returns `None` if no GPU adapter is available (caller falls back to 2D SVG).
pub fn render_dualsense_3d_image(
    ctrl: &ControllerState,
    elapsed_secs: f32,
    orbit_yaw: f32,
    orbit_pitch: f32,
    use_imu: bool,
) -> Option<Arc<RenderImage>> {
    static GPU: OnceLock<Option<Mutex<GpuRenderer>>> = OnceLock::new();
    let lock = GPU
        .get_or_init(|| init_gpu_renderer().map(Mutex::new))
        .as_ref()?;
    let gpu = lock.lock().ok()?;

    // Live IMU orientation
    let (imu_pitch, imu_roll, imu_yaw) = if use_imu && ctrl.has_imu {
        let [ax, ay, az] = ctrl.imu.accel;
        let gmag = (ax * ax + ay * ay + az * az).sqrt();
        if gmag > 0.25 {
            let pitch = (az / gmag).clamp(-1.0, 1.0).asin() * 0.55;
            let roll = (-ax / gmag).clamp(-1.0, 1.0).asin() * 0.55;
            let yaw = (ctrl.imu.gyro[1] * 0.04).clamp(-0.25, 0.25);
            (pitch, roll, yaw)
        } else {
            (0.0, 0.0, 0.0)
        }
    } else {
        (0.0, 0.0, 0.0)
    };

    let rumble = (ctrl.output.rumble_left.max(ctrl.output.rumble_right) as f32) / 255.0;
    let shake_x = if rumble > 0.02 {
        (elapsed_secs * 95.0).sin() * rumble * 0.04
    } else {
        0.0
    };
    let shake_y = if rumble > 0.02 {
        (elapsed_secs * 127.0).cos() * rumble * 0.04
    } else {
        0.0
    };

    let world_rot = mat4_mul(
        mat4_rot_x(orbit_pitch + imu_pitch),
        mat4_mul(mat4_rot_y(orbit_yaw + imu_yaw), mat4_rot_z(imu_roll)),
    );
    let cam_dist = 7.1_f32;
    let proj = mat4_perspective(
        38.0_f32.to_radians(),
        RENDER_W as f32 / RENDER_H as f32,
        0.2,
        40.0,
    );
    let view = mat4_translate(shake_x, shake_y, -cam_dist);
    let view_proj = mat4_mul(proj, view);

    let lb_br = match ctrl.output.lightbar_brightness {
        LightbarBrightness::High => 1.0,
        LightbarBrightness::Medium => 0.55,
        LightbarBrightness::Low => 0.22,
    };
    let [r, g, b] = ctrl.output.lightbar_rgb;
    let lb_rgb = [
        srgb_to_linear(r as f32 / 255.0),
        srgb_to_linear(g as f32 / 255.0),
        srgb_to_linear(b as f32 / 255.0),
    ];

    let is_ds4 = ctrl.kind == ControllerKind::DualShock4;
    let active_parts = if is_ds4 {
        &gpu.ds4_parts
    } else {
        &gpu.dualsense_parts
    };

    let touch_vec = |idx: usize| -> [f32; 4] {
        let tp = ctrl.touches[idx];
        if tp.active {
            if is_ds4 {
                [
                    -0.90 + tp.norm_x() * 1.80,
                    1.44 - tp.norm_y() * 0.84,
                    0.86,
                    1.0,
                ]
            } else {
                [
                    -1.02 + tp.norm_x() * 2.06,
                    1.68 - tp.norm_y() * 0.84,
                    0.62,
                    1.0,
                ]
            }
        } else {
            [0.0, 0.0, 0.0, 0.0]
        }
    };
    let glyph_lin = hex_linear(ctrl.colorway.glyph);

    let frame_u = FrameUniforms {
        view_proj,
        world_rot,
        cam_pos: [-shake_x, -shake_y, cam_dist, if is_ds4 { 1.0 } else { 0.0 }],
        lightbar_rgb_br: [
            lb_rgb[0],
            lb_rgb[1],
            lb_rgb[2],
            if is_ds4 { 1.0 } else { lb_br },
        ],
        touch0: touch_vec(0),
        touch1: touch_vec(1),
        glyph_color_leds: [
            glyph_lin[0],
            glyph_lin[1],
            glyph_lin[2],
            ctrl.output.player_leds as f32,
        ],
        btn_pressed: [
            if ctrl.buttons.triangle { 1.0 } else { 0.0 },
            if ctrl.buttons.circle { 1.0 } else { 0.0 },
            if ctrl.buttons.cross { 1.0 } else { 0.0 },
            if ctrl.buttons.square { 1.0 } else { 0.0 },
        ],
    };
    gpu.queue
        .write_buffer(&gpu.frame_ubuf, 0, bytemuck::bytes_of(&frame_u));

    // Pack all part uniforms in one buffer write
    let mut part_bytes = vec![0u8; (gpu.part_stride as usize) * active_parts.len()];
    for (i, part) in active_parts.iter().enumerate() {
        let pu = build_part_uniform(part.id, ctrl, elapsed_secs, lb_rgb, lb_br);
        let start = i * (gpu.part_stride as usize);
        let raw = bytemuck::bytes_of(&pu);
        part_bytes[start..start + raw.len()].copy_from_slice(raw);
    }
    gpu.queue.write_buffer(&gpu.part_ubuf, 0, &part_bytes);

    let mut enc = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("ds3d-enc"),
        });
    {
        // Matches the Hex-inspired `#111214` elevated stage panel seamlessly
        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ds3d-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &gpu.msaa_view,
                resolve_target: Some(&gpu.resolve_view),
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 17.0 / 255.0,
                        g: 18.0 / 255.0,
                        b: 20.0 / 255.0,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Discard,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &gpu.depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        rp.set_pipeline(&gpu.pipeline);
        for (i, part) in active_parts.iter().enumerate() {
            rp.set_bind_group(0, &gpu.bind_group, &[(i as u32) * gpu.part_stride]);
            rp.set_vertex_buffer(0, part.vbuf.slice(..));
            rp.set_index_buffer(part.ibuf.slice(..), wgpu::IndexFormat::Uint16);
            rp.draw_indexed(0..part.index_count, 0, 0..1);
        }
    }

    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &gpu.resolve_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &gpu.readback_buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(gpu.bytes_per_row),
                rows_per_image: Some(RENDER_H),
            },
        },
        wgpu::Extent3d {
            width: RENDER_W,
            height: RENDER_H,
            depth_or_array_layers: 1,
        },
    );
    gpu.queue.submit(Some(enc.finish()));

    let slice = gpu.readback_buf.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    let _ = gpu.device.poll(wgpu::PollType::Wait);
    if rx.recv().ok().and_then(|r| r.ok()).is_none() {
        return None;
    }

    let mapped = slice.get_mapped_range();
    let row_bytes = (RENDER_W * 4) as usize;
    let stride = gpu.bytes_per_row as usize;
    let mut pixels = vec![0u8; row_bytes * (RENDER_H as usize)];
    for y in 0..(RENDER_H as usize) {
        let src = &mapped[y * stride..y * stride + row_bytes];
        pixels[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src);
    }
    drop(mapped);
    gpu.readback_buf.unmap();

    let img = RgbaImage::from_raw(RENDER_W, RENDER_H, pixels)?;
    Some(Arc::new(RenderImage::new(smallvec![Frame::new(img)])))
}
