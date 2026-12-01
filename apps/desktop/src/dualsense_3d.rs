//! Real-time native 3D Sony DualSense renderer (software Z-buffered PBR/Blinn-Phong
//! rasterizer outputting a GPUI `RenderImage`).
//!
//! 3D mesh (`assets/dualsense3d.bin`) derived from:
//!   "PS5 Controller" by Taohid Animation (CC BY 4.0)
//!   https://sketchfab.com/3d-models/ps5-controller-b7bb9c5102a04cb0b1966c6d02bad7d6
//!   Interactive part separation by Safa Elmali / dualsense-studio (CC BY 4.0).

use crate::controller_hub::ControllerState;
use crate::dualsense::{LightbarBrightness, MuteLedMode};
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smallvec::smallvec;
use std::sync::{Arc, OnceLock};

const MESH_BYTES: &[u8] = include_bytes!("../assets/dualsense3d.bin");

pub const RENDER_W: usize = 640;
pub const RENDER_H: usize = 480;

#[derive(Clone, Copy)]
struct Vec3(f32, f32, f32);

impl Vec3 {
    #[inline]
    fn add(self, o: Self) -> Self {
        Self(self.0 + o.0, self.1 + o.1, self.2 + o.2)
    }
    #[inline]
    fn sub(self, o: Self) -> Self {
        Self(self.0 - o.0, self.1 - o.1, self.2 - o.2)
    }
    #[inline]
    fn scale(self, s: f32) -> Self {
        Self(self.0 * s, self.1 * s, self.2 * s)
    }
    #[inline]
    fn dot(self, o: Self) -> f32 {
        self.0 * o.0 + self.1 * o.1 + self.2 * o.2
    }
    #[inline]
    fn norm(self) -> Self {
        let l = (self.0 * self.0 + self.1 * self.1 + self.2 * self.2).sqrt();
        if l > 1e-6 {
            self.scale(1.0 / l)
        } else {
            Self(0.0, 0.0, 1.0)
        }
    }
}

#[derive(Clone, Copy)]
struct Mat3([[f32; 3]; 3]);

impl Mat3 {
    fn identity() -> Self {
        Self([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]])
    }

    fn rot_x(a: f32) -> Self {
        let (s, c) = a.sin_cos();
        Self([[1.0, 0.0, 0.0], [0.0, c, -s], [0.0, s, c]])
    }

    fn rot_y(a: f32) -> Self {
        let (s, c) = a.sin_cos();
        Self([[c, 0.0, s], [0.0, 1.0, 0.0], [-s, 0.0, c]])
    }

    fn rot_z(a: f32) -> Self {
        let (s, c) = a.sin_cos();
        Self([[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]])
    }

    fn mul(self, o: Self) -> Self {
        let mut r = [[0.0f32; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                r[i][j] =
                    self.0[i][0] * o.0[0][j] + self.0[i][1] * o.0[1][j] + self.0[i][2] * o.0[2][j];
            }
        }
        Self(r)
    }

    #[inline]
    fn apply(self, v: Vec3) -> Vec3 {
        Vec3(
            self.0[0][0] * v.0 + self.0[0][1] * v.1 + self.0[0][2] * v.2,
            self.0[1][0] * v.0 + self.0[1][1] * v.1 + self.0[1][2] * v.2,
            self.0[2][0] * v.0 + self.0[2][1] * v.1 + self.0[2][2] * v.2,
        )
    }
}

struct PartMesh {
    id: u8,
    verts: Vec<(Vec3, Vec3)>,
    indices: Vec<u16>,
}

struct DualSenseModel {
    parts: Vec<PartMesh>,
}

fn load_model() -> &'static DualSenseModel {
    static MODEL: OnceLock<DualSenseModel> = OnceLock::new();
    MODEL.get_or_init(|| {
        let b = MESH_BYTES;
        assert!(&b[0..4] == b"DS3D", "invalid dualsense3d.bin header");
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
                verts.push((Vec3(px, py, pz), Vec3(nx, ny, nz).norm()));
            }
            let mut indices = Vec::with_capacity(ni);
            for _ in 0..ni {
                indices.push(u16::from_le_bytes([b[off], b[off + 1]]));
                off += 2;
            }
            parts.push(PartMesh { id, verts, indices });
        }
        DualSenseModel { parts }
    })
}

#[derive(Clone, Copy)]
struct Material {
    albedo: [f32; 3],
    emissive: [f32; 3],
    spec_power: f32,
    spec_strength: f32,
    fresnel: f32,
    receive_lightbar: bool,
}

#[inline]
fn hex_rgb(c: u32) -> [f32; 3] {
    [
        ((c >> 16) & 0xff) as f32 / 255.0,
        ((c >> 8) & 0xff) as f32 / 255.0,
        (c & 0xff) as f32 / 255.0,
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

#[derive(Clone, Copy)]
struct PartTransform {
    pivot: Vec3,
    rot: Mat3,
    offset: Vec3,
}

impl PartTransform {
    fn identity() -> Self {
        Self {
            pivot: Vec3(0.0, 0.0, 0.0),
            rot: Mat3::identity(),
            offset: Vec3(0.0, 0.0, 0.0),
        }
    }

    fn translate(dx: f32, dy: f32, dz: f32) -> Self {
        Self {
            pivot: Vec3(0.0, 0.0, 0.0),
            rot: Mat3::identity(),
            offset: Vec3(dx, dy, dz),
        }
    }

    #[inline]
    fn apply_pos(&self, p: Vec3) -> Vec3 {
        self.rot
            .apply(p.sub(self.pivot))
            .add(self.pivot)
            .add(self.offset)
    }

    #[inline]
    fn apply_nrm(&self, n: Vec3) -> Vec3 {
        self.rot.apply(n)
    }
}

fn part_style_and_xform(
    part_id: u8,
    ctrl: &ControllerState,
    elapsed_secs: f32,
    lb_rgb: [f32; 3],
    lb_br: f32,
) -> (Material, PartTransform) {
    let cw = ctrl.colorway;
    let shell_front = hex_rgb(cw.shell);
    let shell_back = hex_rgb(cw.shell_lo);
    let trim = hex_rgb(cw.trim);
    let touchpad = hex_rgb(cw.touchpad);
    let btn_base = hex_rgb(cw.buttons);
    let active_blue = [0.23, 0.51, 0.96];

    let matte = |albedo: [f32; 3], receive_lightbar: bool| Material {
        albedo,
        emissive: [0.0, 0.0, 0.0],
        spec_power: 28.0,
        spec_strength: 0.28,
        fresnel: 0.22,
        receive_lightbar,
    };
    let glossy = |albedo: [f32; 3]| Material {
        albedo,
        emissive: [0.0, 0.0, 0.0],
        spec_power: 64.0,
        spec_strength: 0.45,
        fresnel: 0.30,
        receive_lightbar: true,
    };
    let button_mat = |pressed: bool, glow: [f32; 3]| {
        if pressed {
            Material {
                albedo: glow,
                emissive: [glow[0] * 0.65, glow[1] * 0.65, glow[2] * 0.65],
                spec_power: 48.0,
                spec_strength: 0.45,
                fresnel: 0.25,
                receive_lightbar: false,
            }
        } else {
            Material {
                albedo: btn_base,
                emissive: [0.0, 0.0, 0.0],
                spec_power: 44.0,
                spec_strength: 0.38,
                fresnel: 0.25,
                receive_lightbar: false,
            }
        }
    };

    match part_id {
        0 => (matte(shell_front, true), PartTransform::identity()),
        1 => (matte(shell_back, false), PartTransform::identity()),
        2 => (glossy(trim), PartTransform::identity()),
        3 => {
            // Touchpad
            let dy = if ctrl.buttons.touchpad { -0.045 } else { 0.0 };
            let mut m = matte(touchpad, true);
            if ctrl.buttons.touchpad {
                m.emissive = [lb_rgb[0] * 0.18, lb_rgb[1] * 0.18, lb_rgb[2] * 0.18];
            }
            (m, PartTransform::translate(0.0, 0.0, dy))
        }
        4 => {
            // Lightbar emissive surround
            let glow = [
                lb_rgb[0] * (0.25 + 1.15 * lb_br),
                lb_rgb[1] * (0.25 + 1.15 * lb_br),
                lb_rgb[2] * (0.25 + 1.15 * lb_br),
            ];
            (
                Material {
                    albedo: lb_rgb,
                    emissive: glow,
                    spec_power: 32.0,
                    spec_strength: 0.2,
                    fresnel: 0.1,
                    receive_lightbar: false,
                },
                PartTransform::identity(),
            )
        }
        5 => {
            // Player LEDs bar
            let active = ctrl.output.player_leds != 0;
            (
                Material {
                    albedo: if active {
                        [0.95, 0.97, 1.0]
                    } else {
                        [0.08, 0.09, 0.11]
                    },
                    emissive: if active {
                        [0.85, 0.92, 1.0]
                    } else {
                        [0.0, 0.0, 0.0]
                    },
                    spec_power: 24.0,
                    spec_strength: 0.15,
                    fresnel: 0.0,
                    receive_lightbar: false,
                },
                PartTransform::identity(),
            )
        }
        6 => {
            // Left thumbstick — 3D ball-joint tilt + L3 press
            let rx = ctrl.left_stick[1].clamp(-1.0, 1.0) * 0.42;
            let ry = ctrl.left_stick[0].clamp(-1.0, 1.0) * 0.42;
            let rot = Mat3::rot_y(ry).mul(Mat3::rot_x(rx));
            let dz = if ctrl.buttons.l3 { -0.06 } else { 0.0 };
            let m = if ctrl.buttons.l3 {
                Material {
                    albedo: active_blue,
                    emissive: [0.14, 0.32, 0.65],
                    spec_power: 32.0,
                    spec_strength: 0.30,
                    fresnel: 0.22,
                    receive_lightbar: false,
                }
            } else {
                matte([0.16, 0.17, 0.20], false)
            };
            (
                m,
                PartTransform {
                    pivot: Vec3(-0.834, -0.003, 0.56),
                    rot,
                    offset: Vec3(0.0, 0.0, dz),
                },
            )
        }
        7 => {
            // Right thumbstick — 3D ball-joint tilt + R3 press
            let rx = ctrl.right_stick[1].clamp(-1.0, 1.0) * 0.42;
            let ry = ctrl.right_stick[0].clamp(-1.0, 1.0) * 0.42;
            let rot = Mat3::rot_y(ry).mul(Mat3::rot_x(rx));
            let dz = if ctrl.buttons.r3 { -0.06 } else { 0.0 };
            let m = if ctrl.buttons.r3 {
                Material {
                    albedo: active_blue,
                    emissive: [0.14, 0.32, 0.65],
                    spec_power: 32.0,
                    spec_strength: 0.30,
                    fresnel: 0.22,
                    receive_lightbar: false,
                }
            } else {
                matte([0.16, 0.17, 0.20], false)
            };
            (
                m,
                PartTransform {
                    pivot: Vec3(0.836, -0.003, 0.56),
                    rot,
                    offset: Vec3(0.0, 0.0, dz),
                },
            )
        }
        8 => {
            // L2 analog trigger hinge
            let t = ctrl.l2_analog as f32 / 255.0;
            let col = lerp3([0.14, 0.15, 0.18], active_blue, t);
            (
                Material {
                    albedo: col,
                    emissive: [
                        active_blue[0] * t * 0.55,
                        active_blue[1] * t * 0.55,
                        active_blue[2] * t * 0.55,
                    ],
                    spec_power: 36.0,
                    spec_strength: 0.32,
                    fresnel: 0.20,
                    receive_lightbar: false,
                },
                PartTransform {
                    pivot: Vec3(-1.616, 1.56, -0.02),
                    rot: Mat3::rot_x(-t * 0.48),
                    offset: Vec3(0.0, -t * 0.06, 0.0),
                },
            )
        }
        9 => {
            // R2 analog trigger hinge
            let t = ctrl.r2_analog as f32 / 255.0;
            let col = lerp3([0.14, 0.15, 0.18], active_blue, t);
            (
                Material {
                    albedo: col,
                    emissive: [
                        active_blue[0] * t * 0.55,
                        active_blue[1] * t * 0.55,
                        active_blue[2] * t * 0.55,
                    ],
                    spec_power: 36.0,
                    spec_strength: 0.32,
                    fresnel: 0.20,
                    receive_lightbar: false,
                },
                PartTransform {
                    pivot: Vec3(1.616, 1.56, -0.02),
                    rot: Mat3::rot_x(-t * 0.48),
                    offset: Vec3(0.0, -t * 0.06, 0.0),
                },
            )
        }
        10 => (
            button_mat(ctrl.buttons.l1, active_blue),
            PartTransform::translate(0.0, if ctrl.buttons.l1 { -0.07 } else { 0.0 }, 0.0),
        ),
        11 => (
            button_mat(ctrl.buttons.r1, active_blue),
            PartTransform::translate(0.0, if ctrl.buttons.r1 { -0.07 } else { 0.0 }, 0.0),
        ),
        12 => (
            button_mat(ctrl.buttons.triangle, [0.16, 0.82, 0.56]),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.triangle { -0.055 } else { 0.0 }),
        ),
        13 => (
            button_mat(ctrl.buttons.circle, [0.95, 0.32, 0.32]),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.circle { -0.055 } else { 0.0 }),
        ),
        14 => (
            button_mat(ctrl.buttons.cross, [0.26, 0.55, 0.98]),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.cross { -0.055 } else { 0.0 }),
        ),
        15 => (
            button_mat(ctrl.buttons.square, [0.82, 0.32, 0.92]),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.square { -0.055 } else { 0.0 }),
        ),
        16 => (
            button_mat(ctrl.buttons.dpad_up, active_blue),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.dpad_up { -0.05 } else { 0.0 }),
        ),
        17 => (
            button_mat(ctrl.buttons.dpad_down, active_blue),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.dpad_down { -0.05 } else { 0.0 }),
        ),
        18 => (
            button_mat(ctrl.buttons.dpad_left, active_blue),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.dpad_left { -0.05 } else { 0.0 }),
        ),
        19 => (
            button_mat(ctrl.buttons.dpad_right, active_blue),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.dpad_right { -0.05 } else { 0.0 }),
        ),
        20 => (
            if ctrl.buttons.ps {
                button_mat(true, active_blue)
            } else {
                glossy([0.22, 0.24, 0.28])
            },
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.ps { -0.04 } else { 0.0 }),
        ),
        21 => {
            // Mute button with amber LED
            let glow = match ctrl.output.mute_led {
                MuteLedMode::Off => 0.0,
                MuteLedMode::Solid => 1.0,
                MuteLedMode::Pulse => (elapsed_secs * 3.8).sin() * 0.45 + 0.55,
            };
            let g = if ctrl.buttons.mute { 1.0 } else { glow };
            let m = if g > 0.02 {
                Material {
                    albedo: [0.98, 0.72, 0.16],
                    emissive: [0.95 * g, 0.58 * g, 0.08 * g],
                    spec_power: 40.0,
                    spec_strength: 0.35,
                    fresnel: 0.15,
                    receive_lightbar: false,
                }
            } else {
                glossy([0.20, 0.22, 0.26])
            };
            (
                m,
                PartTransform::translate(0.0, 0.0, if ctrl.buttons.mute { -0.04 } else { 0.0 }),
            )
        }
        22 => (
            button_mat(ctrl.buttons.create, active_blue),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.create { -0.045 } else { 0.0 }),
        ),
        23 => (
            button_mat(ctrl.buttons.options, active_blue),
            PartTransform::translate(0.0, 0.0, if ctrl.buttons.options { -0.045 } else { 0.0 }),
        ),
        _ => (matte(trim, false), PartTransform::identity()),
    }
}

/// Software-rasterize the 3D DualSense into a GPUI `RenderImage` (BGRA8).
pub fn render_dualsense_3d_image(
    ctrl: &ControllerState,
    elapsed_secs: f32,
    orbit_yaw: f32,
    orbit_pitch: f32,
    use_imu: bool,
) -> Arc<RenderImage> {
    let model = load_model();

    // Background matches the app's `#050505` stage seamlessly (BGRA = 0x05, 0x05, 0x05, 0xff)
    let mut pixels = vec![0u8; RENDER_W * RENDER_H * 4];
    for px in pixels.chunks_exact_mut(4) {
        px[0] = 0x05;
        px[1] = 0x05;
        px[2] = 0x05;
        px[3] = 0xff;
    }
    let mut zbuf = vec![f32::NEG_INFINITY; RENDER_W * RENDER_H];

    // Live IMU orientation (gravity-derived pitch/roll on real controller, subtle hover in Preview)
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

    // Rumble high-frequency 3D vibration
    let rumble = (ctrl.output.rumble_left.max(ctrl.output.rumble_right) as f32) / 255.0;
    let shake_x = if rumble > 0.02 {
        (elapsed_secs * 95.0).sin() * rumble * 0.045
    } else {
        0.0
    };
    let shake_y = if rumble > 0.02 {
        (elapsed_secs * 127.0).cos() * rumble * 0.045
    } else {
        0.0
    };

    let world_rot = Mat3::rot_x(orbit_pitch + imu_pitch)
        .mul(Mat3::rot_y(orbit_yaw + imu_yaw))
        .mul(Mat3::rot_z(imu_roll));

    // Camera parameters (perspective projection)
    let cam_dist = 7.4_f32;
    let focal = (RENDER_W as f32) * 0.94;
    let half_w = (RENDER_W as f32) * 0.5;
    let half_h = (RENDER_H as f32) * 0.5;

    // Studio 3-point lighting in camera space
    let key_dir = Vec3(-0.48, 0.62, 0.62).norm();
    let rim_dir = Vec3(0.68, 0.52, -0.52).norm();
    let fill_dir = Vec3(0.35, -0.65, 0.67).norm();
    let view_dir = Vec3(0.0, 0.0, 1.0);
    let key_half = key_dir.add(view_dir).norm();
    let rim_half = rim_dir.add(view_dir).norm();

    let lb_br = match ctrl.output.lightbar_brightness {
        LightbarBrightness::High => 1.0,
        LightbarBrightness::Medium => 0.55,
        LightbarBrightness::Low => 0.22,
    };
    let [r, g, b] = ctrl.output.lightbar_rgb;
    let lb_rgb = [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0];

    // Pre-transform buffer reused across parts
    let mut screen_pos: Vec<(f32, f32, f32)> = Vec::with_capacity(3500);
    let mut vert_col: Vec<[f32; 3]> = Vec::with_capacity(3500);

    for part in &model.parts {
        let (mat, pxform) = part_style_and_xform(part.id, ctrl, elapsed_secs, lb_rgb, lb_br);
        screen_pos.clear();
        vert_col.clear();

        for &(lp, ln) in &part.verts {
            let mp = pxform.apply_pos(lp);
            let mn = pxform.apply_nrm(ln);

            let wp = world_rot.apply(mp);
            let wn = world_rot.apply(mn).norm();

            let z_cam = cam_dist - wp.2;
            let inv_z = 1.0 / z_cam.max(0.5);
            let sx = half_w + (wp.0 + shake_x) * focal * inv_z;
            let sy = half_h - (wp.1 + shake_y) * focal * inv_z;
            screen_pos.push((sx, sy, wp.2));

            // Studio PBR-inspired shading (Gouraud per-vertex for 60fps smoothness)
            let ndl_key = wn.dot(key_dir).max(0.0);
            let ndl_rim = wn.dot(rim_dir).max(0.0);
            let ndl_fill = wn.dot(fill_dir).max(0.0);
            let hemi = 0.36 + 0.18 * (wn.1 * 0.5 + 0.5);

            let spec_key = wn.dot(key_half).max(0.0).powf(mat.spec_power) * mat.spec_strength;
            let spec_rim = wn.dot(rim_half).max(0.0).powf(18.0) * mat.spec_strength * 0.55;
            let ndv = wn.2.abs().clamp(0.0, 1.0);
            let fres = (1.0 - ndv).powf(3.0) * mat.fresnel;

            // Soft RGB lightbar bleed onto nearby touchpad / front shell
            let lb_spill = if mat.receive_lightbar && lb_br > 0.05 {
                let dx = (mp.0.abs() - 0.96).max(0.0);
                let dy = (mp.1 - 1.02).abs();
                let dz = (mp.2 - 0.66).abs();
                let d2 = dx * dx + dy * dy * 0.7 + dz * dz;
                (0.22 * lb_br / (1.0 + d2 * 7.5)).min(0.30)
            } else {
                0.0
            };

            let diff = hemi + ndl_key * 0.82 + ndl_fill * 0.16;
            let rim_col = [0.78, 0.88, 1.0];
            let mut cr = mat.albedo[0] * diff
                + rim_col[0] * (ndl_rim * 0.24 + fres + spec_rim)
                + spec_key
                + lb_rgb[0] * lb_spill
                + mat.emissive[0];
            let mut cg = mat.albedo[1] * diff
                + rim_col[1] * (ndl_rim * 0.24 + fres + spec_rim)
                + spec_key
                + lb_rgb[1] * lb_spill
                + mat.emissive[1];
            let mut cb = mat.albedo[2] * diff
                + rim_col[2] * (ndl_rim * 0.24 + fres + spec_rim)
                + spec_key
                + lb_rgb[2] * lb_spill
                + mat.emissive[2];

            // Gentle highlight rolloff preserving crisp satin white
            cr = cr / (1.0 + cr * 0.14);
            cg = cg / (1.0 + cg * 0.14);
            cb = cb / (1.0 + cb * 0.14);
            vert_col.push([cr.clamp(0.0, 1.0), cg.clamp(0.0, 1.0), cb.clamp(0.0, 1.0)]);
        }

        // Rasterize triangles with backface culling + Z-buffer
        for tri in part.indices.chunks_exact(3) {
            let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            let (x0, y0, z0) = screen_pos[i0];
            let (x1, y1, z1) = screen_pos[i1];
            let (x2, y2, z2) = screen_pos[i2];

            let area = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
            // Screen Y is flipped (downwards), so CCW in 3D maps to negative area
            if area >= -0.01 {
                continue;
            }
            let inv_area = 1.0 / area;

            let min_x = x0.min(x1).min(x2).floor().max(0.0) as usize;
            let max_x = x0.max(x1).max(x2).ceil().min((RENDER_W - 1) as f32) as usize;
            let min_y = y0.min(y1).min(y2).floor().max(0.0) as usize;
            let max_y = y0.max(y1).max(y2).ceil().min((RENDER_H - 1) as f32) as usize;
            if min_x > max_x || min_y > max_y {
                continue;
            }

            let c0 = vert_col[i0];
            let c1 = vert_col[i1];
            let c2 = vert_col[i2];

            for py in min_y..=max_y {
                let fy = py as f32 + 0.5;
                let row = py * RENDER_W;
                for px in min_x..=max_x {
                    let fx = px as f32 + 0.5;
                    let w0 = ((x1 - fx) * (y2 - fy) - (x2 - fx) * (y1 - fy)) * inv_area;
                    if w0 < 0.0 {
                        continue;
                    }
                    let w1 = ((x2 - fx) * (y0 - fy) - (x0 - fx) * (y2 - fy)) * inv_area;
                    if w1 < 0.0 {
                        continue;
                    }
                    let w2 = 1.0 - w0 - w1;
                    if w2 < 0.0 {
                        continue;
                    }
                    let z = w0 * z0 + w1 * z1 + w2 * z2;
                    let idx = row + px;
                    if z > zbuf[idx] {
                        zbuf[idx] = z;
                        let r = ((w0 * c0[0] + w1 * c1[0] + w2 * c2[0]) * 255.0) as u8;
                        let g = ((w0 * c0[1] + w1 * c1[1] + w2 * c2[1]) * 255.0) as u8;
                        let b = ((w0 * c0[2] + w1 * c1[2] + w2 * c2[2]) * 255.0) as u8;
                        let p = idx * 4;
                        pixels[p] = b;
                        pixels[p + 1] = g;
                        pixels[p + 2] = r;
                        pixels[p + 3] = 0xff;
                    }
                }
            }
        }
    }

    // Project live 2-finger touchpad contacts directly onto the 3D touchpad surface!
    let touch_colors: [[f32; 3]; 2] = [[0.23, 0.51, 0.98], [0.68, 0.34, 0.98]];
    for (ti, tp) in ctrl.touches.iter().enumerate() {
        if !tp.active {
            continue;
        }
        let lx = -0.92 + tp.norm_x() * 1.84;
        let ly = 1.54 - tp.norm_y() * 0.86;
        let lz = 0.84 + if ctrl.buttons.touchpad { -0.045 } else { 0.0 };
        let wp = world_rot.apply(Vec3(lx, ly, lz));
        let z_cam = cam_dist - wp.2;
        if z_cam <= 0.5 {
            continue;
        }
        let inv_z = 1.0 / z_cam;
        let sx = half_w + (wp.0 + shake_x) * focal * inv_z;
        let sy = half_h - (wp.1 + shake_y) * focal * inv_z;
        let tc = touch_colors[ti % 2];
        let rad = 11i32;
        let cx = sx.round() as i32;
        let cy = sy.round() as i32;
        for dy in -rad..=rad {
            let py = cy + dy;
            if py < 0 || py >= RENDER_H as i32 {
                continue;
            }
            for dx in -rad..=rad {
                let px = cx + dx;
                if px < 0 || px >= RENDER_W as i32 {
                    continue;
                }
                let d = ((dx * dx + dy * dy) as f32).sqrt();
                if d > rad as f32 {
                    continue;
                }
                let idx = py as usize * RENDER_W + px as usize;
                // Only draw when touchpad is facing the viewer (not occluded by back shell)
                if wp.2 + 0.14 < zbuf[idx] {
                    continue;
                }
                let alpha = if d < 3.6 {
                    0.95
                } else if (d - 7.5).abs() < 1.6 {
                    0.85
                } else {
                    (1.0 - d / rad as f32) * 0.35
                };
                let fg = if d < 3.6 { [1.0, 1.0, 1.0] } else { tc };
                let p = idx * 4;
                pixels[p] = (pixels[p] as f32 * (1.0 - alpha) + fg[2] * 255.0 * alpha) as u8;
                pixels[p + 1] =
                    (pixels[p + 1] as f32 * (1.0 - alpha) + fg[1] * 255.0 * alpha) as u8;
                pixels[p + 2] =
                    (pixels[p + 2] as f32 * (1.0 - alpha) + fg[0] * 255.0 * alpha) as u8;
            }
        }
    }

    // Project crisp PlayStation face-button glyphs onto the 3D caps (Z-occluded!)
    let mut draw_3d_seg = |a: Vec3, b: Vec3, col: [f32; 3]| {
        let wa = world_rot.apply(a);
        let wb = world_rot.apply(b);
        let za = cam_dist - wa.2;
        let zb = cam_dist - wb.2;
        if za <= 0.5 || zb <= 0.5 {
            return;
        }
        let ax = half_w + (wa.0 + shake_x) * focal / za;
        let ay = half_h - (wa.1 + shake_y) * focal / za;
        let bx = half_w + (wb.0 + shake_x) * focal / zb;
        let by = half_h - (wb.1 + shake_y) * focal / zb;
        let steps = ((bx - ax).hypot(by - ay).ceil() as i32).max(1);
        for s in 0..=steps {
            let t = s as f32 / steps as f32;
            let px = (ax + (bx - ax) * t).round() as i32;
            let py = (ay + (by - ay) * t).round() as i32;
            let z = wa.2 + (wb.2 - wa.2) * t;
            for oy in 0..=1 {
                for ox in 0..=1 {
                    let x = px + ox;
                    let y = py + oy;
                    if x < 0 || x >= RENDER_W as i32 || y < 0 || y >= RENDER_H as i32 {
                        continue;
                    }
                    let idx = y as usize * RENDER_W + x as usize;
                    if z + 0.10 < zbuf[idx] {
                        continue;
                    }
                    let p = idx * 4;
                    pixels[p] = (col[2] * 255.0) as u8;
                    pixels[p + 1] = (col[1] * 255.0) as u8;
                    pixels[p + 2] = (col[0] * 255.0) as u8;
                }
            }
        }
    };
    let glyph_base = hex_rgb(ctrl.colorway.glyph);
    let glyph_white = [1.0, 1.0, 1.0];
    // Triangle (center: 1.64, 1.115, 0.855)
    {
        let (cx, cy, cz) = (
            1.64,
            1.115,
            0.855 + if ctrl.buttons.triangle { -0.055 } else { 0.0 },
        );
        let col = if ctrl.buttons.triangle {
            glyph_white
        } else {
            glyph_base
        };
        let r = 0.095;
        let p0 = Vec3(cx, cy + r, cz);
        let p1 = Vec3(cx + r * 0.866, cy - r * 0.55, cz);
        let p2 = Vec3(cx - r * 0.866, cy - r * 0.55, cz);
        draw_3d_seg(p0, p1, col);
        draw_3d_seg(p1, p2, col);
        draw_3d_seg(p2, p0, col);
    }
    // Circle (center: 2.026, 0.729, 0.845)
    {
        let (cx, cy, cz) = (
            2.026,
            0.729,
            0.845 + if ctrl.buttons.circle { -0.055 } else { 0.0 },
        );
        let col = if ctrl.buttons.circle {
            glyph_white
        } else {
            glyph_base
        };
        let r = 0.088;
        let segs = 14;
        for i in 0..segs {
            let a0 = (i as f32 / segs as f32) * std::f32::consts::TAU;
            let a1 = ((i + 1) as f32 / segs as f32) * std::f32::consts::TAU;
            draw_3d_seg(
                Vec3(cx + a0.cos() * r, cy + a0.sin() * r, cz),
                Vec3(cx + a1.cos() * r, cy + a1.sin() * r, cz),
                col,
            );
        }
    }
    // Cross (center: 1.64, 0.343, 0.84)
    {
        let (cx, cy, cz) = (
            1.64,
            0.343,
            0.84 + if ctrl.buttons.cross { -0.055 } else { 0.0 },
        );
        let col = if ctrl.buttons.cross {
            glyph_white
        } else {
            glyph_base
        };
        let r = 0.075;
        draw_3d_seg(Vec3(cx - r, cy - r, cz), Vec3(cx + r, cy + r, cz), col);
        draw_3d_seg(Vec3(cx - r, cy + r, cz), Vec3(cx + r, cy - r, cz), col);
    }
    // Square (center: 1.256, 0.729, 0.865)
    {
        let (cx, cy, cz) = (
            1.256,
            0.729,
            0.865 + if ctrl.buttons.square { -0.055 } else { 0.0 },
        );
        let col = if ctrl.buttons.square {
            glyph_white
        } else {
            glyph_base
        };
        let r = 0.075;
        let a = Vec3(cx - r, cy - r, cz);
        let b = Vec3(cx + r, cy - r, cz);
        let c = Vec3(cx + r, cy + r, cz);
        let d = Vec3(cx - r, cy + r, cz);
        draw_3d_seg(a, b, col);
        draw_3d_seg(b, c, col);
        draw_3d_seg(c, d, col);
        draw_3d_seg(d, a, col);
    }

    let img = RgbaImage::from_raw(RENDER_W as u32, RENDER_H as u32, pixels)
        .expect("3d dualsense framebuffer dimensions match");
    Arc::new(RenderImage::new(smallvec![Frame::new(img)]))
}
