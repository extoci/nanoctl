//! Clean-room Sony DualSense / DualSense Edge / DualShock 4 HID protocol
//! parser and output report encoder (USB & Bluetooth).

pub const SONY_VID: u16 = 0x054c;
pub const DUALSENSE_PID: u16 = 0x0ce6;
pub const DUALSENSE_EDGE_PID: u16 = 0x0df2;
pub const DUALSHOCK4_V1_PID: u16 = 0x05c4;
pub const DUALSHOCK4_V2_PID: u16 = 0x09cc;
pub const DUALSHOCK4_DONGLE_PID: u16 = 0x0ba0;

pub const TOUCHPAD_MAX_X: u16 = 1919;
pub const DUALSENSE_TOUCHPAD_MAX_Y: u16 = 1079;
pub const DS4_TOUCHPAD_MAX_Y: u16 = 943;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SonyModel {
    DualSense,
    DualSenseEdge,
    DualShock4,
}

impl SonyModel {
    pub fn from_product_id(product_id: u16) -> Option<Self> {
        match product_id {
            DUALSENSE_PID => Some(Self::DualSense),
            DUALSENSE_EDGE_PID => Some(Self::DualSenseEdge),
            DUALSHOCK4_V1_PID | DUALSHOCK4_V2_PID | DUALSHOCK4_DONGLE_PID => Some(Self::DualShock4),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::DualSense => "DualSense",
            Self::DualSenseEdge => "DualSense Edge",
            Self::DualShock4 => "DualShock 4",
        }
    }

    pub fn is_dualsense(self) -> bool {
        matches!(self, Self::DualSense | Self::DualSenseEdge)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Usb,
    Bluetooth,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TouchPoint {
    pub id: u8,
    pub active: bool,
    pub x: u16,
    pub y: u16,
    pub max_x: u16,
    pub max_y: u16,
}

impl TouchPoint {
    pub fn norm_x(self) -> f32 {
        if self.max_x == 0 {
            0.0
        } else {
            (self.x as f32 / self.max_x as f32).clamp(0.0, 1.0)
        }
    }

    pub fn norm_y(self) -> f32 {
        if self.max_y == 0 {
            0.0
        } else {
            (self.y as f32 / self.max_y as f32).clamp(0.0, 1.0)
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ImuState {
    /// Angular velocity in rad/s (pitch, yaw, roll).
    pub gyro: [f32; 3],
    /// Linear acceleration in g (x, y, z).
    pub accel: [f32; 3],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ButtonState {
    pub cross: bool,
    pub circle: bool,
    pub square: bool,
    pub triangle: bool,
    pub dpad_up: bool,
    pub dpad_down: bool,
    pub dpad_left: bool,
    pub dpad_right: bool,
    pub l1: bool,
    pub r1: bool,
    pub l2: bool,
    pub r2: bool,
    pub l3: bool,
    pub r3: bool,
    pub create: bool,
    pub options: bool,
    pub ps: bool,
    pub touchpad: bool,
    pub mute: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SonyInputState {
    pub model: SonyModel,
    pub transport: Transport,
    pub buttons: ButtonState,
    /// Left stick normalized to [-1.0, 1.0], +Y is up.
    pub left_stick: [f32; 2],
    /// Right stick normalized to [-1.0, 1.0], +Y is up.
    pub right_stick: [f32; 2],
    /// Analog trigger values 0..=255.
    pub l2_analog: u8,
    pub r2_analog: u8,
    pub touches: [TouchPoint; 2],
    pub imu: ImuState,
    pub battery_percent: Option<u8>,
    pub charging: bool,
    pub trigger_status_left: u8,
    pub trigger_status_right: u8,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SonyCalibration {
    pub gyro_bias: [f32; 3],
    pub gyro_scale: [f32; 3],
    pub accel_bias: [f32; 3],
    pub accel_scale: [f32; 3],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TriggerEffect {
    #[default]
    Off,
    /// Oscillating pulse starting at `position` (0..=9) with `amplitude` (1..=8) and `frequency` Hz (1..=255).
    Vibration {
        position: u8,
        amplitude: u8,
        frequency: u8,
    },
    /// Raw 11-byte DualSense firmware trigger effect block from a remote host.
    Raw([u8; 11]),
}

impl TriggerEffect {
    pub fn encode(self) -> [u8; 11] {
        let mut out = [0u8; 11];
        match self {
            Self::Off => {
                out[0] = 0x05;
            }
            Self::Vibration {
                position,
                amplitude,
                frequency,
            } => {
                let pos = position.min(9);
                let amp = (amplitude.clamp(1, 8) - 1) & 0x07;
                let freq = frequency.max(1);
                let mut zones: u16 = 0;
                let mut amp_packed: u32 = 0;
                for z in pos..10 {
                    zones |= 1u16 << z;
                    amp_packed |= (amp as u32) << (3 * z);
                }
                out[0] = 0x26;
                out[1] = (zones & 0xff) as u8;
                out[2] = ((zones >> 8) & 0x03) as u8;
                out[3] = (amp_packed & 0xff) as u8;
                out[4] = ((amp_packed >> 8) & 0xff) as u8;
                out[5] = ((amp_packed >> 16) & 0xff) as u8;
                out[6] = ((amp_packed >> 24) & 0xff) as u8;
                out[9] = freq;
            }
            Self::Raw(raw) => {
                out = raw;
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualSenseOutput {
    pub rumble_left: u8,
    pub rumble_right: u8,
    pub lightbar_rgb: [u8; 3],
    pub left_trigger: TriggerEffect,
    pub right_trigger: TriggerEffect,
    /// The actuators belong to haptic sound whenever they do not rumble.
    pub audio_haptics: bool,
}

impl Default for DualSenseOutput {
    fn default() -> Self {
        Self {
            rumble_left: 0,
            rumble_right: 0,
            lightbar_rgb: [0x00, 0x66, 0xff],
            left_trigger: TriggerEffect::Off,
            right_trigger: TriggerEffect::Off,
            audio_haptics: false,
        }
    }
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Pre-seeded CRC-32 state after feeding the Sony Bluetooth HID output header byte `0xa2`.
const CRC32_BT_SEED: u32 = {
    let crc = 0xffff_ffffu32;
    (crc >> 8) ^ CRC32_TABLE[((crc ^ 0xa2) & 0xff) as usize]
};

pub fn crc32_bt_output(report_without_crc: &[u8]) -> u32 {
    let mut crc = CRC32_BT_SEED;
    for &b in report_without_crc {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc ^ b as u32) & 0xff) as usize];
    }
    !crc
}

fn norm_axis(byte: u8) -> f32 {
    let centered = byte as f32 - 128.0;
    let denom = if byte < 128 { 128.0 } else { 127.0 };
    (centered / denom).clamp(-1.0, 1.0)
}

fn read_i16_le(data: &[u8], offset: usize) -> i16 {
    if offset + 2 > data.len() {
        return 0;
    }
    i16::from_le_bytes([data[offset], data[offset + 1]])
}

fn decode_buttons(b0: u8, b1: u8, b2: u8) -> ButtonState {
    let dpad = b0 & 0x0f;
    ButtonState {
        square: (b0 & 0x10) != 0,
        cross: (b0 & 0x20) != 0,
        circle: (b0 & 0x40) != 0,
        triangle: (b0 & 0x80) != 0,
        dpad_up: matches!(dpad, 0..=1 | 7),
        dpad_right: matches!(dpad, 1..=3),
        dpad_down: matches!(dpad, 3..=5),
        dpad_left: matches!(dpad, 5..=7),
        l1: (b1 & 0x01) != 0,
        r1: (b1 & 0x02) != 0,
        l2: (b1 & 0x04) != 0,
        r2: (b1 & 0x08) != 0,
        create: (b1 & 0x10) != 0,
        options: (b1 & 0x20) != 0,
        l3: (b1 & 0x40) != 0,
        r3: (b1 & 0x80) != 0,
        ps: (b2 & 0x01) != 0,
        touchpad: (b2 & 0x02) != 0,
        mute: (b2 & 0x04) != 0,
    }
}

fn decode_touches(data: &[u8], offset: usize, max_y: u16) -> [TouchPoint; 2] {
    let mut out = [TouchPoint::default(); 2];
    if offset + 8 > data.len() {
        return out;
    }
    for (index, slot) in out.iter_mut().enumerate() {
        let at = offset + index * 4;
        let first = data[at];
        let active = (first & 0x80) == 0;
        let id = first & 0x7f;
        let x = (data[at + 1] as u16) | (((data[at + 2] & 0x0f) as u16) << 8);
        let y = ((data[at + 2] >> 4) as u16) | ((data[at + 3] as u16) << 4);
        *slot = TouchPoint {
            id,
            active,
            x: x.min(TOUCHPAD_MAX_X),
            y: y.min(max_y),
            max_x: TOUCHPAD_MAX_X,
            max_y,
        };
    }
    out
}

fn scale_imu(
    model: SonyModel,
    raw_gyro: [i16; 3],
    raw_accel: [i16; 3],
    cal: Option<&SonyCalibration>,
) -> ImuState {
    let fallback_gyro_scale = if model.is_dualsense() { 64.0 } else { 1.0 };
    let mut gyro = [0.0f32; 3];
    let mut accel = [0.0f32; 3];
    for i in 0..3 {
        let g = if let Some(c) = cal {
            (raw_gyro[i] as f32 - c.gyro_bias[i]) * c.gyro_scale[i]
        } else {
            raw_gyro[i] as f32 * fallback_gyro_scale
        };
        gyro[i] = if model.is_dualsense() {
            (g / 1024.0) * (std::f32::consts::PI / 180.0)
        } else {
            (g / 16.0) * (std::f32::consts::PI / 180.0)
        };
        let a = if let Some(c) = cal {
            (raw_accel[i] as f32 - c.accel_bias[i]) * c.accel_scale[i]
        } else {
            raw_accel[i] as f32
        };
        accel[i] = a / 8192.0;
    }
    ImuState { gyro, accel }
}

pub fn parse_sony_calibration(
    report: &[u8],
    model: SonyModel,
    bluetooth: bool,
) -> Option<SonyCalibration> {
    let expected_id = if model.is_dualsense() || bluetooth {
        0x05
    } else {
        0x02
    };
    if report.len() < 35 || report[0] != expected_id {
        return None;
    }
    let gyro_bias = [
        read_i16_le(report, 1) as f32,
        read_i16_le(report, 3) as f32,
        read_i16_le(report, 5) as f32,
    ];
    let (plus, minus) = if !model.is_dualsense() && bluetooth {
        (
            [
                read_i16_le(report, 7) as f32,
                read_i16_le(report, 9) as f32,
                read_i16_le(report, 11) as f32,
            ],
            [
                read_i16_le(report, 13) as f32,
                read_i16_le(report, 15) as f32,
                read_i16_le(report, 17) as f32,
            ],
        )
    } else {
        (
            [
                read_i16_le(report, 7) as f32,
                read_i16_le(report, 11) as f32,
                read_i16_le(report, 15) as f32,
            ],
            [
                read_i16_le(report, 9) as f32,
                read_i16_le(report, 13) as f32,
                read_i16_le(report, 17) as f32,
            ],
        )
    };
    let speed_plus = read_i16_le(report, 19) as f32;
    let speed_minus = read_i16_le(report, 21) as f32;
    let mut gyro_scale = [1.0f32; 3];
    for i in 0..3 {
        if model.is_dualsense() {
            let denom = plus[i] - minus[i];
            gyro_scale[i] = if denom.abs() < f32::EPSILON {
                1.0
            } else {
                ((speed_plus + speed_minus) * 1024.0) / denom
            };
        } else {
            let denom = (plus[i] - gyro_bias[i]).abs() + (minus[i] - gyro_bias[i]).abs();
            gyro_scale[i] = if denom < f32::EPSILON {
                1.0
            } else {
                ((speed_plus + speed_minus) * 16.0) / denom
            };
        }
    }
    let accel_plus = [
        read_i16_le(report, 23) as f32,
        read_i16_le(report, 27) as f32,
        read_i16_le(report, 31) as f32,
    ];
    let accel_minus = [
        read_i16_le(report, 25) as f32,
        read_i16_le(report, 29) as f32,
        read_i16_le(report, 33) as f32,
    ];
    let mut accel_bias = [0.0f32; 3];
    let mut accel_scale = [1.0f32; 3];
    for i in 0..3 {
        let range = accel_plus[i] - accel_minus[i];
        accel_bias[i] = accel_plus[i] - range / 2.0;
        accel_scale[i] = if range.abs() < f32::EPSILON {
            1.0
        } else {
            (2.0 * 8192.0) / range
        };
    }
    let expected_gyro = if model.is_dualsense() { 64.0 } else { 1.0 };
    let valid = gyro_bias.iter().all(|v| v.abs() <= 1024.0)
        && gyro_scale
            .iter()
            .all(|v| (1.0 - v / expected_gyro).abs() <= 0.5)
        && accel_bias.iter().all(|v| v.abs() <= 1024.0)
        && accel_scale.iter().all(|v| (1.0 - v).abs() <= 0.5);
    valid.then_some(SonyCalibration {
        gyro_bias,
        gyro_scale,
        accel_bias,
        accel_scale,
    })
}

pub fn decode_sony_input(
    data: &[u8],
    model: SonyModel,
    cal: Option<&SonyCalibration>,
) -> Option<SonyInputState> {
    if model.is_dualsense() {
        decode_dualsense(data, model, cal)
    } else {
        decode_dualshock4(data, cal)
    }
}

fn decode_dualsense(
    data: &[u8],
    model: SonyModel,
    cal: Option<&SonyCalibration>,
) -> Option<SonyInputState> {
    if data.is_empty() {
        return None;
    }
    let report_id = data[0];
    let usb = report_id == 0x01 && data.len() >= 10;
    let bluetooth = report_id == 0x31 && data.len() >= 12;
    if !usb && !bluetooth {
        return None;
    }
    // Bluetooth DualSense sends compact 10-byte 0x01 reports until feature report 0x05 is read.
    let simple = report_id == 0x01 && (data.len() == 10 || data.len() == 78);
    let o = if bluetooth { 2 } else { 1 };
    if simple {
        let b0 = data[o + 4];
        let b1 = data[o + 5];
        let b2 = data[o + 6];
        return Some(SonyInputState {
            model,
            transport: Transport::Bluetooth,
            buttons: decode_buttons(b0, b1, b2),
            left_stick: [norm_axis(data[o]), -norm_axis(data[o + 1])],
            right_stick: [norm_axis(data[o + 2]), -norm_axis(data[o + 3])],
            l2_analog: data[o + 7],
            r2_analog: data[o + 8],
            touches: [TouchPoint::default(); 2],
            imu: ImuState::default(),
            battery_percent: None,
            charging: false,
            trigger_status_left: 0,
            trigger_status_right: 0,
        });
    }
    if data.len() < o + 54 {
        return None;
    }
    let b0 = data[o + 7];
    let b1 = data[o + 8];
    let b2 = data[o + 9];
    let raw_gyro = [
        read_i16_le(data, o + 15),
        read_i16_le(data, o + 17),
        read_i16_le(data, o + 19),
    ];
    let raw_accel = [
        read_i16_le(data, o + 21),
        read_i16_le(data, o + 23),
        read_i16_le(data, o + 25),
    ];
    let touches = if data.len() >= o + 40 {
        decode_touches(data, o + 32, DUALSENSE_TOUCHPAD_MAX_Y)
    } else {
        [TouchPoint::default(); 2]
    };
    let trigger_status_right = data.get(o + 42).copied().unwrap_or(0);
    let trigger_status_left = data.get(o + 43).copied().unwrap_or(0);
    let battery_raw = data[o + 52];
    let connect_state = data[o + 53];
    let battery_level = battery_raw & 0x0f;
    let charging = (connect_state & 0x08) != 0 || (battery_raw & 0x10) != 0;
    let battery_percent = Some(((battery_level as u16) * 10 + 5).min(100) as u8);
    Some(SonyInputState {
        model,
        transport: if bluetooth {
            Transport::Bluetooth
        } else {
            Transport::Usb
        },
        buttons: decode_buttons(b0, b1, b2),
        left_stick: [norm_axis(data[o]), -norm_axis(data[o + 1])],
        right_stick: [norm_axis(data[o + 2]), -norm_axis(data[o + 3])],
        l2_analog: data[o + 4],
        r2_analog: data[o + 5],
        touches,
        imu: scale_imu(model, raw_gyro, raw_accel, cal),
        battery_percent,
        charging,
        trigger_status_left,
        trigger_status_right,
    })
}

fn decode_dualshock4(data: &[u8], cal: Option<&SonyCalibration>) -> Option<SonyInputState> {
    if data.is_empty() {
        return None;
    }
    let report_id = data[0];
    let usb = report_id == 0x01 && data.len() >= 10;
    let bluetooth = (0x11..=0x19).contains(&report_id) && data.len() >= 12;
    if !usb && !bluetooth {
        return None;
    }
    let simple = usb && data.len() == 10;
    let o = if bluetooth { 3 } else { 1 };
    if !simple && data.len() < o + 42 {
        return None;
    }
    let b0 = data[o + 4];
    let b1 = data[o + 5];
    let b2 = data[o + 6];
    if simple {
        return Some(SonyInputState {
            model: SonyModel::DualShock4,
            transport: Transport::Bluetooth,
            buttons: decode_buttons(b0, b1, b2),
            left_stick: [norm_axis(data[o]), -norm_axis(data[o + 1])],
            right_stick: [norm_axis(data[o + 2]), -norm_axis(data[o + 3])],
            l2_analog: data[o + 7],
            r2_analog: data[o + 8],
            touches: [TouchPoint::default(); 2],
            imu: ImuState::default(),
            battery_percent: None,
            charging: false,
            trigger_status_left: 0,
            trigger_status_right: 0,
        });
    }
    let raw_gyro = [
        read_i16_le(data, o + 12),
        read_i16_le(data, o + 14),
        read_i16_le(data, o + 16),
    ];
    let raw_accel = [
        read_i16_le(data, o + 18),
        read_i16_le(data, o + 20),
        read_i16_le(data, o + 22),
    ];
    let touches = if data.len() >= o + 42 {
        decode_touches(data, o + 34, DS4_TOUCHPAD_MAX_Y)
    } else {
        [TouchPoint::default(); 2]
    };
    let battery_raw = data[o + 29];
    let battery_percent = if battery_raw == 0xff {
        Some(100)
    } else {
        Some(((battery_raw & 0x0f) * 11).min(100))
    };
    let charging = battery_raw == 0xff || (battery_raw & 0x10) != 0;
    Some(SonyInputState {
        model: SonyModel::DualShock4,
        transport: if bluetooth {
            Transport::Bluetooth
        } else {
            Transport::Usb
        },
        buttons: decode_buttons(b0, b1, b2),
        left_stick: [norm_axis(data[o]), -norm_axis(data[o + 1])],
        right_stick: [norm_axis(data[o + 2]), -norm_axis(data[o + 3])],
        l2_analog: data[o + 7],
        r2_analog: data[o + 8],
        touches,
        imu: scale_imu(SonyModel::DualShock4, raw_gyro, raw_accel, cal),
        battery_percent,
        charging,
        trigger_status_left: 0,
        trigger_status_right: 0,
    })
}

pub const MAX_SONY_OUTPUT_REPORT_LEN: usize = 78;

pub fn encode_dualsense_output_into(
    transport: Transport,
    output: &DualSenseOutput,
    sequence: u8,
    clear_bt_fade: bool,
    out: &mut [u8; MAX_SONY_OUTPUT_REPORT_LEN],
) -> usize {
    let usb = transport == Transport::Usb;
    let len = if usb { 48 } else { 78 };
    out[..len].fill(0);
    let o = if usb {
        out[0] = 0x02;
        1
    } else {
        out[0] = 0x31;
        out[1] = (sequence & 0x0f) << 4;
        out[2] = 0x10;
        3
    };
    // valid_flag0: rumble + haptics select + right trigger + left trigger
    out[o] = 0x01 | 0x02 | 0x04 | 0x08;
    // valid_flag1: mute LED + lightbar RGB + player LEDs
    out[o + 1] = 0x01 | 0x04 | 0x10;
    if output.audio_haptics && output.rumble_left == 0 && output.rumble_right == 0 {
        // Haptic sound stays silent while the rumble flags are set. Also ask
        // for full motor power and no power saving, whose bytes stay 0.
        out[o] = 0x04 | 0x08;
        out[o + 1] |= 0x02 | 0x40;
    }
    out[o + 2] = output.rumble_right;
    out[o + 3] = output.rumble_left;
    out[o + 8] = 0; // Mute LED off

    let right_effect = output.right_trigger.encode();
    out[o + 10..o + 21].copy_from_slice(&right_effect);
    let left_effect = output.left_trigger.encode();
    out[o + 21..o + 32].copy_from_slice(&left_effect);

    // valid_flag2: lightbar brightness (+ optional BT lightbar fade-out clear)
    out[o + 38] = 0x01 | if clear_bt_fade { 0x02 } else { 0x00 };
    if clear_bt_fade {
        out[o + 41] = 0x02;
    }
    out[o + 42] = 0; // Full brightness
    // Set bit 5 (0x20) for instant brightness without slow fade-in
    out[o + 43] = 0x04 | 0x20; // Center player LED
    out[o + 44] = output.lightbar_rgb[0];
    out[o + 45] = output.lightbar_rgb[1];
    out[o + 46] = output.lightbar_rgb[2];

    if !usb {
        let crc = crc32_bt_output(&out[..len - 4]);
        out[len - 4..len].copy_from_slice(&crc.to_le_bytes());
    }
    len
}

#[cfg(test)]
fn encode_dualsense_output(
    transport: Transport,
    output: &DualSenseOutput,
    sequence: u8,
    clear_bt_fade: bool,
) -> Vec<u8> {
    let mut buf = [0u8; MAX_SONY_OUTPUT_REPORT_LEN];
    let len = encode_dualsense_output_into(transport, output, sequence, clear_bt_fade, &mut buf);
    buf[..len].to_vec()
}

pub fn encode_ds4_output_into(
    transport: Transport,
    output: &DualSenseOutput,
    out: &mut [u8; MAX_SONY_OUTPUT_REPORT_LEN],
) -> usize {
    let usb = transport == Transport::Usb;
    let len = if usb { 32 } else { 78 };
    out[..len].fill(0);
    if usb {
        out[0] = 0x05;
        out[1] = 0x03; // rumble + lightbar
        out[4] = output.rumble_right;
        out[5] = output.rumble_left;
        out[6] = output.lightbar_rgb[0];
        out[7] = output.lightbar_rgb[1];
        out[8] = output.lightbar_rgb[2];
    } else {
        out[0] = 0x11;
        out[1] = 0xc4;
        out[2] = 0x00;
        out[3] = 0x03;
        out[6] = output.rumble_right;
        out[7] = output.rumble_left;
        out[8] = output.lightbar_rgb[0];
        out[9] = output.lightbar_rgb[1];
        out[10] = output.lightbar_rgb[2];
        let crc = crc32_bt_output(&out[..len - 4]);
        out[len - 4..len].copy_from_slice(&crc.to_le_bytes());
    }
    len
}

#[cfg(test)]
fn encode_ds4_output(transport: Transport, output: &DualSenseOutput) -> Vec<u8> {
    let mut buf = [0u8; MAX_SONY_OUTPUT_REPORT_LEN];
    let len = encode_ds4_output_into(transport, output, &mut buf);
    buf[..len].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_dualsense_usb_full_report() {
        let mut report = vec![0u8; 64];
        report[0] = 0x01;
        // Sticks: L=(255, 0) => (+1, +1), R=(0, 255) => (-1, -1)
        report[1] = 255;
        report[2] = 0;
        report[3] = 0;
        report[4] = 255;
        // Triggers
        report[5] = 180;
        report[6] = 240;
        // Buttons: Cross (0x20) + DPad Up (0), L1 (0x01) + Options (0x20), PS (0x01) + Touchpad (0x02) + Mute (0x04)
        report[8] = 0x20;
        report[9] = 0x21;
        report[10] = 0x07;
        // Touch 0: active (bit 7 = 0, id = 3), x = 960 (0x3c0), y = 540 (0x21c)
        report[33] = 0x03;
        report[34] = 0xc0;
        report[35] = 0x03 | ((0x0c) << 4);
        report[36] = 0x21;
        // Touch 1: inactive (bit 7 = 1)
        report[37] = 0x80;
        // Battery: level 7, charging bit in connect_state
        report[53] = 0x07;
        report[54] = 0x08;

        let state = decode_sony_input(&report, SonyModel::DualSense, None).unwrap();
        assert_eq!(state.transport, Transport::Usb);
        assert!(state.buttons.cross);
        assert!(state.buttons.dpad_up);
        assert!(state.buttons.l1);
        assert!(state.buttons.options);
        assert!(state.buttons.ps);
        assert!(state.buttons.touchpad);
        assert!(state.buttons.mute);
        assert!((state.left_stick[0] - 1.0).abs() < 0.01);
        assert!((state.left_stick[1] - 1.0).abs() < 0.01);
        assert!((state.right_stick[0] + 1.0).abs() < 0.01);
        assert!((state.right_stick[1] + 1.0).abs() < 0.01);
        assert_eq!(state.l2_analog, 180);
        assert_eq!(state.r2_analog, 240);
        assert!(state.touches[0].active);
        assert_eq!(state.touches[0].x, 960);
        assert_eq!(state.touches[0].y, 540);
        assert!(!state.touches[1].active);
        assert_eq!(state.battery_percent, Some(75));
        assert!(state.charging);
    }

    #[test]
    fn encode_dualsense_usb_and_bt_outputs() {
        let output = DualSenseOutput {
            rumble_left: 200,
            rumble_right: 120,
            lightbar_rgb: [0x12, 0x34, 0x56],
            left_trigger: TriggerEffect::Raw([0x25, 0x44, 0, 6, 0, 0, 0, 0, 0, 0, 0]),
            right_trigger: TriggerEffect::Vibration {
                position: 3,
                amplitude: 6,
                frequency: 40,
            },
            ..Default::default()
        };

        let usb = encode_dualsense_output(Transport::Usb, &output, 0, false);
        assert_eq!(usb.len(), 48);
        assert_eq!(usb[0], 0x02);
        assert_eq!(usb[1], 0x0f);
        assert_eq!(usb[2], 0x15);
        assert_eq!(usb[3], 120);
        assert_eq!(usb[4], 200);
        assert_eq!(usb[9], 0);
        assert_eq!(usb[11], 0x26); // right trigger vibration opcode
        assert_eq!(usb[20], 40); // vibration frequency
        assert_eq!(usb[22], 0x25); // left trigger weapon opcode
        assert_eq!(usb[25], 6); // strength 7 -> 6
        assert_eq!(usb[43], 0); // full brightness
        assert_eq!(usb[44], 0x24); // center LED, instant
        assert_eq!(&usb[45..48], &[0x12, 0x34, 0x56]);

        let bt = encode_dualsense_output(Transport::Bluetooth, &output, 5, true);
        assert_eq!(bt.len(), 78);
        assert_eq!(bt[0], 0x31);
        assert_eq!(bt[1], 0x50);
        assert_eq!(bt[2], 0x10);
        assert_eq!(bt[44], 0x02); // clear_bt_fade
        assert_eq!(&bt[47..50], &[0x12, 0x34, 0x56]);
        let expected_crc = crc32_bt_output(&bt[..74]);
        assert_eq!(&bt[74..78], &expected_crc.to_le_bytes());
    }

    #[test]
    fn haptic_sound_gets_the_actuators_only_while_nothing_rumbles() {
        let mut output = DualSenseOutput {
            audio_haptics: true,
            ..Default::default()
        };
        let bt = encode_dualsense_output(Transport::Bluetooth, &output, 0, false);
        assert_eq!((bt[3], bt[4]), (0x0c, 0x57));
        assert_eq!((bt[12], bt[39]), (0, 0));
        output.rumble_left = 1;
        let bt = encode_dualsense_output(Transport::Bluetooth, &output, 0, false);
        assert_eq!((bt[3], bt[4]), (0x0f, 0x15));
    }

    #[test]
    fn decode_and_encode_dualshock4_usb_and_bt() {
        assert_eq!(
            SonyModel::from_product_id(DUALSHOCK4_V1_PID),
            Some(SonyModel::DualShock4)
        );
        assert_eq!(
            SonyModel::from_product_id(DUALSHOCK4_V2_PID),
            Some(SonyModel::DualShock4)
        );
        assert_eq!(
            SonyModel::from_product_id(DUALSHOCK4_DONGLE_PID),
            Some(SonyModel::DualShock4)
        );

        let mut usb_in = [0u8; 64];
        usb_in[0] = 0x01;
        usb_in[1] = 128;
        usb_in[2] = 128;
        usb_in[3] = 255;
        usb_in[4] = 0;
        usb_in[5] = 0x20 | 0x02; // Cross + D-pad right
        usb_in[6] = 0x01 | 0x20; // L1 + Options
        usb_in[7] = 0x02; // Touchpad click
        usb_in[8] = 180; // L2
        usb_in[9] = 64; // R2
        usb_in[30] = 0x18; // USB cable + battery level 8
        let st = decode_sony_input(&usb_in, SonyModel::DualShock4, None).unwrap();
        assert_eq!(st.model, SonyModel::DualShock4);
        assert_eq!(st.transport, Transport::Usb);
        assert!(st.buttons.cross && st.buttons.dpad_right && st.buttons.l1 && st.buttons.options);
        assert!(st.buttons.touchpad);
        assert_eq!(st.l2_analog, 180);
        assert_eq!(st.r2_analog, 64);
        assert!(st.charging);
        assert_eq!(st.battery_percent, Some(88));

        let out = DualSenseOutput {
            lightbar_rgb: [0x11, 0x22, 0x33],
            rumble_left: 200,
            rumble_right: 90,
            ..Default::default()
        };
        let usb_out = encode_ds4_output(Transport::Usb, &out);
        assert_eq!(usb_out.len(), 32);
        assert_eq!(usb_out[0], 0x05);
        assert_eq!(&usb_out[4..9], &[90, 200, 0x11, 0x22, 0x33]);

        let bt_out = encode_ds4_output(Transport::Bluetooth, &out);
        assert_eq!(bt_out.len(), 78);
        assert_eq!(bt_out[0], 0x11);
        assert_eq!(&bt_out[6..11], &[90, 200, 0x11, 0x22, 0x33]);
    }

    fn reference_crc32_bt_output(report_without_crc: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in std::iter::once(&0xa2u8).chain(report_without_crc.iter()) {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn crc32_lut_matches_bitwise_reference_and_into_clears_dirty_buffer() {
        assert_eq!(crc32_bt_output(&[]), reference_crc32_bt_output(&[]));
        assert_eq!(crc32_bt_output(&[0x31]), reference_crc32_bt_output(&[0x31]));
        let mut payload = [0u8; 74];
        let mut state = 0x1234_5678u32;
        for _ in 0..512 {
            for b in &mut payload {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                *b = (state >> 24) as u8;
            }
            assert_eq!(
                crc32_bt_output(&payload),
                reference_crc32_bt_output(&payload)
            );
        }

        let output = DualSenseOutput {
            rumble_left: 180,
            rumble_right: 95,
            lightbar_rgb: [12, 34, 56],
            left_trigger: TriggerEffect::Raw([0x25, 0x44, 0, 6, 0, 0, 0, 0, 0, 0, 0]),
            right_trigger: TriggerEffect::Vibration {
                position: 3,
                amplitude: 6,
                frequency: 40,
            },
            ..Default::default()
        };
        for transport in [Transport::Usb, Transport::Bluetooth] {
            let mut dirty = [0xffu8; MAX_SONY_OUTPUT_REPORT_LEN];
            let len = encode_dualsense_output_into(transport, &output, 7, true, &mut dirty);
            assert_eq!(
                &dirty[..len],
                encode_dualsense_output(transport, &output, 7, true).as_slice()
            );

            let mut dirty_ds4 = [0xffu8; MAX_SONY_OUTPUT_REPORT_LEN];
            let len_ds4 = encode_ds4_output_into(transport, &output, &mut dirty_ds4);
            assert_eq!(
                &dirty_ds4[..len_ds4],
                encode_ds4_output(transport, &output).as_slice()
            );
        }
    }
}
