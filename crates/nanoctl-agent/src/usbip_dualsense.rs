//! Embedded pure-Rust USB/IP v1.1.1 virtual wired Sony DualSense (`054C:0CE6`).
//!
//! Presents a composite USB 2.0 device with:
//! - Interface 0–2: USB Audio 1.0 (4-ch 48 kHz 16-bit OUT for speaker + HD haptics,
//!   2-ch 48 kHz 16-bit IN for mic)
//! - Interface 3: Sony DualSense HID (64-byte input report `0x01`, output report
//!   `0x02` for rumble/lightbar/adaptive triggers, calibration/MAC feature reports)
//!
//! On Windows, `usbip-win2` (WHLK-signed) attaches this localhost device so Windows
//! loads inbox `hidusb.sys` + `usbaudio.sys` under the same `BaseContainerID`.

use crate::gamepad::{ExtendedPadState, PadReport};
use crate::gamepad_wire::{
    BatteryState, FeedbackMessage, GamepadHapticsFrame, HAPTICS_FLAG_PCM16_LE,
    HAPTICS_FLAG_SPEAKER_AUDIO,
};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const SONY_VID: u16 = 0x054c;
pub const DUALSENSE_PID: u16 = 0x0ce6;

const USBIP_VERSION: u16 = 0x0111;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;
const USBIP_CMD_SUBMIT: u32 = 0x0000_0001;
const USBIP_CMD_UNLINK: u32 = 0x0000_0002;
const USBIP_RET_SUBMIT: u32 = 0x0000_0003;
const USBIP_RET_UNLINK: u32 = 0x0000_0004;

const EP_AUDIO_OUT: u32 = 0x01;
const EP_AUDIO_IN: u32 = 0x02;
const EP_HID_OUT: u32 = 0x03;
const EP_HID_IN: u32 = 0x04;

const HAPTICS_OUT_RATE_HZ: u16 = 3_000;
const SPEAKER_OUT_RATE_HZ: u16 = 16_000;
const HAPTICS_FRAME_SAMPLES: usize = 30; // 10 ms at 3 kHz
const SPEAKER_FRAME_SAMPLES: usize = 160; // 10 ms at 16 kHz
const MAX_QUEUED_HAPTICS: usize = 32;
const MAX_QUEUED_FEEDBACK: usize = 64;

/// USB Device Descriptor for Sony DualSense (`054C:0CE6`).
pub const DEVICE_DESCRIPTOR: [u8; 18] = [
    18,   // bLength
    0x01, // bDescriptorType (Device)
    0x00, 0x02, // bcdUSB 2.00
    0x00, // bDeviceClass (defined at interface level)
    0x00, // bDeviceSubClass
    0x00, // bDeviceProtocol
    64,   // bMaxPacketSize0
    0x4c, 0x05, // idVendor = 0x054C (Sony)
    0xe6, 0x0c, // idProduct = 0x0CE6 (DualSense)
    0x00, 0x01, // bcdDevice 1.00
    1,    // iManufacturer
    2,    // iProduct
    3,    // iSerialNumber
    1,    // bNumConfigurations
];

/// Sony DualSense USB HID report descriptor (supports Input 0x01 64B with
/// 6 axes, 4-bit D-pad hat, 14 buttons, and vendor telemetry; Output 0x02 48B;
/// and Feature reports 0x05/0x09/0x20).
pub const HID_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x05, // Usage (Game Pad)
    0xa1, 0x01, // Collection (Application)
    // Input Report 0x01 (63 payload bytes + 1 report ID = 64 bytes)
    0x85, 0x01, //   Report ID (1)
    // Bytes 1..6: LX, LY, RX, RY, L2, R2
    0x09, 0x30, //   Usage (X)
    0x09, 0x31, //   Usage (Y)
    0x09, 0x32, //   Usage (Z)
    0x09, 0x35, //   Usage (Rz)
    0x09, 0x33, //   Usage (Rx)
    0x09, 0x34, //   Usage (Ry)
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xff, 0x00, // Logical Maximum (255)
    0x75, 0x08, //   Report Size (8)
    0x95, 0x06, //   Report Count (6)
    0x81, 0x02, //   Input (Data,Var,Abs)
    // Byte 7: Report counter (vendor defined)
    0x06, 0x00, 0xff, // Usage Page (Vendor Defined 0xFF00)
    0x09, 0x20, //   Usage (0x20)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x02, //   Input (Data,Var,Abs)
    // Byte 8 low nibble: D-pad Hat Switch (0..7, 8 = null)
    0x05, 0x01, //   Usage Page (Generic Desktop)
    0x09, 0x39, //   Usage (Hat switch)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x07, //   Logical Maximum (7)
    0x35, 0x00, //   Physical Minimum (0)
    0x46, 0x3b, 0x01, // Physical Maximum (315)
    0x65, 0x14, //   Unit (Eng Rot: Angular Pos)
    0x75, 0x04, //   Report Size (4)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x42, //   Input (Data,Var,Abs,Null)
    // Byte 8 high nibble + Byte 9 + Byte 10 low 2 bits: 14 Buttons
    0x65, 0x00, //   Unit (None)
    0x05, 0x09, //   Usage Page (Button)
    0x19, 0x01, //   Usage Minimum (1)
    0x29, 0x0e, //   Usage Maximum (14)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x75, 0x01, //   Report Size (1)
    0x95, 0x0e, //   Report Count (14)
    0x81, 0x02, //   Input (Data,Var,Abs)
    // Byte 10 high 6 bits: Vendor Defined padding
    0x06, 0x00, 0xff, // Usage Page (Vendor Defined 0xFF00)
    0x09, 0x21, //   Usage (0x21)
    0x75, 0x06, //   Report Size (6)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x02, //   Input (Data,Var,Abs)
    // Bytes 11..63: Vendor Defined (IMU, timestamp, 2-finger touchpad, battery)
    0x09, 0x22, //   Usage (0x22)
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xff, 0x00, // Logical Maximum (255)
    0x75, 0x08, //   Report Size (8)
    0x95, 0x35, //   Report Count (53) -> total 63 bytes + 1 ID = 64 bytes
    0x81, 0x02, //   Input (Data,Var,Abs)
    // Output Report 0x02 (47 payload bytes + 1 report ID = 48 bytes)
    0x85, 0x02, //   Report ID (2)
    0x09, 0x23, //   Usage (0x23)
    0x95, 0x2f, //   Report Count (47)
    0x91, 0x02, //   Output (Data,Var,Abs)
    // Feature Report 0x05 (IMU calibration, 40 payload bytes)
    0x85, 0x05, //   Report ID (5)
    0x09, 0x24, //   Usage (0x24)
    0x95, 0x28, //   Report Count (40)
    0xb1, 0x02, //   Feature (Data,Var,Abs)
    // Feature Report 0x09 (MAC / pairing info, 19 payload bytes)
    0x85, 0x09, //   Report ID (9)
    0x09, 0x25, //   Usage (0x25)
    0x95, 0x13, //   Report Count (19)
    0xb1, 0x02, //   Feature (Data,Var,Abs)
    // Feature Report 0x20 (Firmware info, 63 payload bytes)
    0x85, 0x20, //   Report ID (32)
    0x09, 0x26, //   Usage (0x26)
    0x95, 0x3f, //   Report Count (63)
    0xb1, 0x02, //   Feature (Data,Var,Abs)
    0xc0, // End Collection
];

/// Build the composite USB Configuration Descriptor:
/// - Interface 0: Audio Control (links Streaming OUT #1 and Streaming IN #2)
/// - Interface 1: Audio Streaming OUT (4-ch 48 kHz 16-bit LE, EP 0x01)
/// - Interface 2: Audio Streaming IN (2-ch 48 kHz 16-bit LE, EP 0x82)
/// - Interface 3: HID (EP 0x84 IN 64B, EP 0x03 OUT 64B)
pub fn build_config_descriptor() -> Vec<u8> {
    let mut cfg = Vec::with_capacity(256);
    // Configuration descriptor placeholder (wTotalLength patched at end)
    cfg.extend_from_slice(&[
        9,    // bLength
        0x02, // bDescriptorType (Configuration)
        0, 0,    // wTotalLength (patched below)
        4,    // bNumInterfaces (AC, AS-OUT, AS-IN, HID)
        1,    // bConfigurationValue
        0,    // iConfiguration
        0xc0, // bmAttributes (Self-powered)
        250,  // bMaxPower (500 mA)
    ]);

    // Interface 0: Audio Control
    cfg.extend_from_slice(&[9, 0x04, 0, 0, 0, 0x01, 0x01, 0x00, 0]);
    // Build class-specific AC descriptors cleanly with exact lengths.
    let mut ac = Vec::new();
    // AC Header (10 bytes, wTotalLength patched)
    ac.extend_from_slice(&[10, 0x24, 0x01, 0x00, 0x01, 0, 0, 2, 1, 2]);
    // IT 1: USB Streaming (4-ch: FL, FR, RL, RR)
    ac.extend_from_slice(&[12, 0x24, 0x02, 1, 0x01, 0x01, 0, 4, 0x33, 0x00, 0, 0]);
    // OT 2: Speaker (from IT 1)
    ac.extend_from_slice(&[9, 0x24, 0x03, 2, 0x01, 0x03, 0, 1, 0]);
    // IT 3: Microphone (2-ch)
    ac.extend_from_slice(&[12, 0x24, 0x02, 3, 0x01, 0x02, 0, 2, 0x03, 0x00, 0, 0]);
    // OT 4: USB Streaming IN (from IT 3)
    ac.extend_from_slice(&[9, 0x24, 0x03, 4, 0x01, 0x01, 0, 3, 0]);
    let ac_len = ac.len() as u16;
    ac[5..7].copy_from_slice(&ac_len.to_le_bytes());
    cfg.extend_from_slice(&ac);

    // Interface 1, Alt 0: Audio Streaming OUT (zero bandwidth)
    cfg.extend_from_slice(&[9, 0x04, 1, 0, 0, 0x01, 0x02, 0x00, 0]);
    // Interface 1, Alt 1: Audio Streaming OUT (4-ch 48 kHz 16-bit PCM, EP 0x01)
    cfg.extend_from_slice(&[9, 0x04, 1, 1, 1, 0x01, 0x02, 0x00, 0]);
    // AS General (linked to IT 1, PCM format 0x0001)
    cfg.extend_from_slice(&[7, 0x24, 0x01, 1, 1, 0x01, 0x00]);
    // AS Format Type I: 4 channels, 2 bytes/subframe, 16-bit, 48000 Hz (0x00BB80)
    cfg.extend_from_slice(&[11, 0x24, 0x02, 0x01, 4, 2, 16, 1, 0x80, 0xbb, 0x00]);
    // Endpoint 0x01 ISO OUT (384 bytes/ms max packet = 0x0180)
    cfg.extend_from_slice(&[9, 0x05, 0x01, 0x09, 0x80, 0x01, 1, 0, 0]);
    // Class-specific AS ISO Endpoint
    cfg.extend_from_slice(&[7, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00]);

    // Interface 2, Alt 0: Audio Streaming IN (zero bandwidth)
    cfg.extend_from_slice(&[9, 0x04, 2, 0, 0, 0x01, 0x02, 0x00, 0]);
    // Interface 2, Alt 1: Audio Streaming IN (2-ch 48 kHz 16-bit PCM, EP 0x82)
    cfg.extend_from_slice(&[9, 0x04, 2, 1, 1, 0x01, 0x02, 0x00, 0]);
    // AS General (linked to OT 4, PCM format 0x0001)
    cfg.extend_from_slice(&[7, 0x24, 0x01, 4, 1, 0x01, 0x00]);
    // AS Format Type I: 2 channels, 2 bytes/subframe, 16-bit, 48000 Hz
    cfg.extend_from_slice(&[11, 0x24, 0x02, 0x01, 2, 2, 16, 1, 0x80, 0xbb, 0x00]);
    // Endpoint 0x82 ISO IN (192 bytes/ms max packet = 0x00C0)
    cfg.extend_from_slice(&[9, 0x05, 0x82, 0x05, 0xc0, 0x00, 1, 0, 0]);
    // Class-specific AS ISO Endpoint
    cfg.extend_from_slice(&[7, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00]);

    // Interface 3: HID (2 endpoints: 0x84 IN, 0x03 OUT)
    cfg.extend_from_slice(&[9, 0x04, 3, 0, 2, 0x03, 0x00, 0x00, 0]);
    let hid_len = HID_REPORT_DESCRIPTOR.len() as u16;
    cfg.extend_from_slice(&[
        9,
        0x21,
        0x11,
        0x01,
        0x00,
        1,
        0x22,
        (hid_len & 0xff) as u8,
        (hid_len >> 8) as u8,
    ]);
    // Endpoint 0x84 Interrupt IN (64 bytes, 4 ms interval)
    cfg.extend_from_slice(&[7, 0x05, 0x84, 0x03, 64, 0, 4]);
    // Endpoint 0x03 Interrupt OUT (64 bytes, 4 ms interval)
    cfg.extend_from_slice(&[7, 0x05, 0x03, 0x03, 64, 0, 4]);

    let total_len = cfg.len() as u16;
    cfg[2..4].copy_from_slice(&total_len.to_le_bytes());
    cfg
}

fn encode_usb_string_descriptor(s: &str) -> Vec<u8> {
    let utf16: Vec<u16> = s.encode_utf16().collect();
    let len = (2 + utf16.len() * 2).min(254);
    let mut out = Vec::with_capacity(len);
    out.push(len as u8);
    out.push(0x03);
    for ch in utf16.into_iter().take((len - 2) / 2) {
        out.extend_from_slice(&ch.to_le_bytes());
    }
    out
}

/// Build a 64-byte wired DualSense USB HID input report (`0x01`) from NanoCTL's
/// normalized `PadReport` + `ExtendedPadState`.
pub fn build_dualsense_usb_input_report(
    report: PadReport,
    extended: &ExtendedPadState,
    counter: u8,
    timestamp_ticks: u32,
) -> [u8; 64] {
    let mut out = [0u8; 64];
    out[0] = 0x01; // USB input report ID

    let s = report.state;
    let axis_u8 = |v: i16, invert: bool| -> u8 {
        let clamped = if invert { v.saturating_neg() } else { v };
        (((i32::from(clamped) + 32768) * 255) / 65535).clamp(0, 255) as u8
    };
    out[1] = axis_u8(s.3, false); // LX
    out[2] = axis_u8(s.4, true); // LY (DualSense Y+ is down)
    out[3] = axis_u8(s.5, false); // RX
    out[4] = axis_u8(s.6, true); // RY
    out[5] = s.1; // L2 analog
    out[6] = s.2; // R2 analog
    out[7] = counter;

    let buttons = s.0;
    let up = (buttons & 0x0001) != 0;
    let down = (buttons & 0x0002) != 0;
    let left = (buttons & 0x0004) != 0;
    let right = (buttons & 0x0008) != 0;
    let hat: u8 = match (up, right, down, left) {
        (true, false, false, false) => 0,
        (true, true, false, false) => 1,
        (false, true, false, false) => 2,
        (false, true, true, false) => 3,
        (false, false, true, false) => 4,
        (false, false, true, true) => 5,
        (false, false, false, true) => 6,
        (true, false, false, true) => 7,
        _ => 8,
    };
    let mut b0 = hat & 0x0f;
    if (buttons & 0x4000) != 0 {
        b0 |= 0x10; // Square (X)
    }
    if (buttons & 0x1000) != 0 {
        b0 |= 0x20; // Cross (A)
    }
    if (buttons & 0x2000) != 0 {
        b0 |= 0x40; // Circle (B)
    }
    if (buttons & 0x8000) != 0 {
        b0 |= 0x80; // Triangle (Y)
    }
    out[8] = b0;

    let mut b1 = 0u8;
    if (buttons & 0x0100) != 0 {
        b1 |= 0x01; // L1
    }
    if (buttons & 0x0200) != 0 {
        b1 |= 0x02; // R1
    }
    if s.1 > 0 || report.ds4.is_some_and(|d| d.left_trigger_pressed) {
        b1 |= 0x04; // L2 digital
    }
    if s.2 > 0 || report.ds4.is_some_and(|d| d.right_trigger_pressed) {
        b1 |= 0x08; // R2 digital
    }
    if (buttons & 0x0020) != 0 {
        b1 |= 0x10; // Create / Back
    }
    if (buttons & 0x0010) != 0 {
        b1 |= 0x20; // Options / Start
    }
    if (buttons & 0x0040) != 0 {
        b1 |= 0x40; // L3
    }
    if (buttons & 0x0080) != 0 {
        b1 |= 0x80; // R3
    }
    out[9] = b1;

    let mut b2 = 0u8;
    if (buttons & 0x0400) != 0 {
        b2 |= 0x01; // PS Home
    }
    if report.ds4.is_some_and(|d| d.touchpad_pressed) {
        b2 |= 0x02; // Touchpad click
    }
    out[10] = b2;

    // IMU: Gyro (i16 x3 at 16..22), Accel (i16 x3 at 22..28)
    if let Some((_, gx, gy, gz)) = extended.gyro {
        // Sony standard scale ~1024 LSB per rad/s
        let scale = |v: f32| (v * 1024.0).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        out[16..18].copy_from_slice(&scale(gx).to_le_bytes());
        out[18..20].copy_from_slice(&scale(gy).to_le_bytes());
        out[20..22].copy_from_slice(&scale(gz).to_le_bytes());
    }
    if let Some((_, ax, ay, az)) = extended.accel {
        // Sony standard accel scale ~8192 LSB/g
        let scale = |v: f32| (v * 8192.0).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        out[22..24].copy_from_slice(&scale(ax).to_le_bytes());
        out[24..26].copy_from_slice(&scale(ay).to_le_bytes());
        out[26..28].copy_from_slice(&scale(az).to_le_bytes());
    }
    out[28..32].copy_from_slice(&timestamp_ticks.to_le_bytes());

    // 2-finger touchpad (4 bytes per finger at 33..41)
    for (idx, touch) in extended.touches.iter().enumerate() {
        let base = 33 + idx * 4;
        if let Some((nx, ny)) = touch {
            let x = ((u32::from(*nx) * 1919) / 65535).min(1919) as u16;
            let y = ((u32::from(*ny) * 1079) / 65535).min(1079) as u16;
            out[base] = idx as u8; // bit 7 = 0 means active
            out[base + 1] = (x & 0xff) as u8;
            out[base + 2] = ((x >> 8) as u8 & 0x0f) | (((y & 0x0f) as u8) << 4);
            out[base + 3] = (y >> 4) as u8;
        } else {
            out[base] = 0x80 | (idx as u8); // bit 7 = 1 means inactive
        }
    }

    // Battery status at byte 53: low nibble = 0..10 level, high nibble = charging state
    let (bat_state, bat_pct) = extended.battery.unwrap_or((BatteryState::Wired, 100));
    let level = ((u16::from(bat_pct.min(100)) * 10) / 100).min(10) as u8;
    let status_nibble: u8 = match bat_state {
        BatteryState::Charging => 0x10,
        BatteryState::Full | BatteryState::Wired => 0x20,
        _ => 0x00,
    };
    out[53] = status_nibble | (level & 0x0f);
    out
}

/// Parse a wired DualSense USB HID output report (`0x02`) into NanoCTL `FeedbackMessage`s.
pub fn parse_dualsense_usb_output_report(slot: u8, data: &[u8]) -> Vec<FeedbackMessage> {
    let mut out = Vec::new();
    if data.len() < 48 || data[0] != 0x02 {
        return out;
    }
    let valid_flag0 = data[1];
    let valid_flag1 = data[2];

    if (valid_flag0 & 0x03) != 0 {
        let high_freq = u16::from(data[3]) * 257; // right motor
        let low_freq = u16::from(data[4]) * 257; // left motor
        out.push(FeedbackMessage::Rumble {
            slot,
            low_frequency: low_freq,
            high_frequency: high_freq,
            duration_ms: 0,
        });
    }

    if (valid_flag0 & 0x0c) != 0 {
        // Wire convention: 22 bytes = [right_trigger(11), left_trigger(11)]
        let mut payload = Vec::with_capacity(22);
        payload.extend_from_slice(&data[11..22]);
        payload.extend_from_slice(&data[22..33]);
        out.push(FeedbackMessage::AdaptiveTriggers { slot, payload });
    }

    if (valid_flag1 & 0x04) != 0 {
        out.push(FeedbackMessage::Led {
            slot,
            red: data[45],
            green: data[46],
            blue: data[47],
        });
    }
    out
}

/// Downsamples 4-channel 48 kHz 16-bit LE USB Audio OUT into:
/// - 3 kHz 8-bit stereo PCM HD haptics frames (channels 3–4, 16:1 decimation)
/// - 16 kHz 16-bit stereo PCM controller speaker frames (channels 1–2, 3:1 decimation)
#[derive(Default)]
pub struct DualSenseAudioCapture {
    slot: u8,
    haptics_seq: u32,
    speaker_seq: u32,
    haptics_acc_l: i32,
    haptics_acc_r: i32,
    haptics_acc_n: u8,
    haptics_buf: Vec<u8>,
    speaker_acc_l: i32,
    speaker_acc_r: i32,
    speaker_acc_n: u8,
    speaker_buf: Vec<u8>,
}

impl DualSenseAudioCapture {
    pub fn new(slot: u8) -> Self {
        Self {
            slot,
            haptics_buf: Vec::with_capacity(HAPTICS_FRAME_SAMPLES * 2),
            speaker_buf: Vec::with_capacity(SPEAKER_FRAME_SAMPLES * 4),
            ..Self::default()
        }
    }

    pub fn push_4ch_48khz_pcm16(&mut self, pcm: &[u8]) -> Vec<GamepadHapticsFrame> {
        let mut frames = Vec::new();
        for frame in pcm.chunks_exact(8) {
            let spk_l = i16::from_le_bytes([frame[0], frame[1]]);
            let spk_r = i16::from_le_bytes([frame[2], frame[3]]);
            let hap_l = i16::from_le_bytes([frame[4], frame[5]]);
            let hap_r = i16::from_le_bytes([frame[6], frame[7]]);

            // 16:1 decimation (48 kHz -> 3 kHz) for HD haptics (i8 stereo)
            self.haptics_acc_l += i32::from(hap_l);
            self.haptics_acc_r += i32::from(hap_r);
            self.haptics_acc_n += 1;
            if self.haptics_acc_n == 16 {
                let avg_l = (self.haptics_acc_l / 16) >> 8;
                let avg_r = (self.haptics_acc_r / 16) >> 8;
                self.haptics_buf.push((avg_l.clamp(-128, 127) as i8) as u8);
                self.haptics_buf.push((avg_r.clamp(-128, 127) as i8) as u8);
                self.haptics_acc_l = 0;
                self.haptics_acc_r = 0;
                self.haptics_acc_n = 0;

                if self.haptics_buf.len() >= HAPTICS_FRAME_SAMPLES * 2 {
                    let samples = std::mem::replace(
                        &mut self.haptics_buf,
                        Vec::with_capacity(HAPTICS_FRAME_SAMPLES * 2),
                    );
                    if samples.iter().any(|&b| b != 0) {
                        self.haptics_seq = self.haptics_seq.wrapping_add(1);
                        frames.push(GamepadHapticsFrame {
                            slot: self.slot,
                            sequence: self.haptics_seq,
                            sample_rate_hz: HAPTICS_OUT_RATE_HZ,
                            flags: 0,
                            samples,
                        });
                    }
                }
            }

            // 3:1 decimation (48 kHz -> 16 kHz) for controller speaker (i16 LE stereo)
            self.speaker_acc_l += i32::from(spk_l);
            self.speaker_acc_r += i32::from(spk_r);
            self.speaker_acc_n += 1;
            if self.speaker_acc_n == 3 {
                let avg_l =
                    (self.speaker_acc_l / 3).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                let avg_r =
                    (self.speaker_acc_r / 3).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                self.speaker_buf.extend_from_slice(&avg_l.to_le_bytes());
                self.speaker_buf.extend_from_slice(&avg_r.to_le_bytes());
                self.speaker_acc_l = 0;
                self.speaker_acc_r = 0;
                self.speaker_acc_n = 0;

                if self.speaker_buf.len() >= SPEAKER_FRAME_SAMPLES * 4 {
                    let samples = std::mem::replace(
                        &mut self.speaker_buf,
                        Vec::with_capacity(SPEAKER_FRAME_SAMPLES * 4),
                    );
                    if samples.iter().any(|&b| b != 0) {
                        self.speaker_seq = self.speaker_seq.wrapping_add(1);
                        frames.push(GamepadHapticsFrame {
                            slot: self.slot,
                            sequence: self.speaker_seq,
                            sample_rate_hz: SPEAKER_OUT_RATE_HZ,
                            flags: HAPTICS_FLAG_PCM16_LE | HAPTICS_FLAG_SPEAKER_AUDIO,
                            samples,
                        });
                    }
                }
            }
        }
        frames
    }
}

struct SharedDeviceState {
    report: PadReport,
    extended: ExtendedPadState,
    state_version: u64,
    feedback: VecDeque<FeedbackMessage>,
    haptics: VecDeque<GamepadHapticsFrame>,
    audio_capture: DualSenseAudioCapture,
    report_counter: u8,
    timestamp_ticks: u32,
}

impl SharedDeviceState {
    fn new(slot: u8) -> Self {
        Self {
            report: PadReport::neutral(crate::gamepad::PadKind::DualSense),
            extended: ExtendedPadState::default(),
            state_version: 0,
            feedback: VecDeque::new(),
            haptics: VecDeque::new(),
            audio_capture: DualSenseAudioCapture::new(slot),
            report_counter: 0,
            timestamp_ticks: 0,
        }
    }

    fn push_feedback(&mut self, msgs: Vec<FeedbackMessage>) {
        for msg in msgs {
            if self.feedback.len() >= MAX_QUEUED_FEEDBACK {
                self.feedback.pop_front();
            }
            self.feedback.push_back(msg);
        }
    }

    fn push_haptics(&mut self, frames: Vec<GamepadHapticsFrame>) {
        for frame in frames {
            if self.haptics.len() >= MAX_QUEUED_HAPTICS {
                self.haptics.pop_front();
            }
            self.haptics.push_back(frame);
        }
    }
}

/// Embedded localhost USB/IP virtual DualSense server for a single gamepad slot.
pub struct UsbIpDualSenseServer {
    slot: u8,
    bus_id: String,
    addr: SocketAddr,
    state: Arc<Mutex<SharedDeviceState>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    #[cfg(target_os = "windows")]
    attached_port: Option<String>,
}

impl UsbIpDualSenseServer {
    pub fn start(slot: u8, bind_addr: &str) -> Result<Self> {
        let listener = TcpListener::bind(bind_addr)
            .with_context(|| format!("Failed to bind USB/IP DualSense listener on {bind_addr}"))?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let bus_id = format!("1-{}", usize::from(slot) + 1);
        let state = Arc::new(Mutex::new(SharedDeviceState::new(slot)));
        let stop = Arc::new(AtomicBool::new(false));

        let worker_state = state.clone();
        let worker_stop = stop.clone();
        let worker_bus_id = bus_id.clone();
        let worker = thread::Builder::new()
            .name(format!("nanoctl-usbip-ds5-{slot}"))
            .spawn(move || {
                run_usbip_server(listener, slot, &worker_bus_id, worker_state, worker_stop);
            })
            .context("Failed to spawn USB/IP DualSense thread")?;

        Ok(Self {
            slot,
            bus_id,
            addr,
            state,
            stop,
            worker: Some(worker),
            #[cfg(target_os = "windows")]
            attached_port: None,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn bus_id(&self) -> &str {
        &self.bus_id
    }

    pub fn update_report(&self, report: PadReport) {
        if let Ok(mut guard) = self.state.lock() {
            guard.report = report;
            guard.state_version = guard.state_version.wrapping_add(1);
        }
    }

    pub fn update_extended(&self, extended: &ExtendedPadState) {
        if let Ok(mut guard) = self.state.lock() {
            guard.extended = extended.clone();
            guard.state_version = guard.state_version.wrapping_add(1);
        }
    }

    pub fn poll_feedback(&self) -> Vec<FeedbackMessage> {
        self.state
            .lock()
            .map(|mut guard| guard.feedback.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn poll_haptics(&self) -> Vec<GamepadHapticsFrame> {
        self.state
            .lock()
            .map(|mut guard| guard.haptics.drain(..).collect())
            .unwrap_or_default()
    }

    #[cfg(target_os = "windows")]
    pub fn attach_windows(&mut self) -> Result<()> {
        let Some(exe) = find_usbip_exe() else {
            anyhow::bail!("usbip.exe not found");
        };
        let port = self.addr.port().to_string();
        let output = std::process::Command::new(&exe)
            .args([
                "--tcp-port",
                &port,
                "attach",
                "-r",
                "127.0.0.1",
                "-b",
                &self.bus_id,
                "--once",
                "--terse",
            ])
            .output()
            .with_context(|| format!("Failed to invoke {} attach", exe.display()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("usbip attach failed: {}", stderr.trim());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let attached_port = stdout
            .trim()
            .lines()
            .last()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| (usize::from(self.slot) + 1).to_string());
        self.attached_port = Some(attached_port);
        Ok(())
    }
}

impl Drop for UsbIpDualSenseServer {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if let Some(port) = self.attached_port.take()
            && let Some(exe) = find_usbip_exe()
        {
            let _ = std::process::Command::new(exe)
                .args(["detach", "-p", &port])
                .output();
        }
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Detect whether `usbip-win2` is installed on Windows so `PadKind::DualSense`
/// can be selected natively instead of falling back to ViGEmBus DualShock 4.
pub fn usbip_win2_available() -> bool {
    #[cfg(target_os = "windows")]
    {
        if std::env::var_os("NANOCTL_FORCE_USBIP_DUALSENSE").is_some() {
            return true;
        }
        find_usbip_exe().is_some()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

#[cfg(target_os = "windows")]
pub fn find_usbip_exe() -> Option<std::path::PathBuf> {
    if let Some(custom) = std::env::var_os("NANOCTL_USBIP_EXE") {
        let p = std::path::PathBuf::from(custom);
        return p.is_file().then_some(p);
    }
    let candidates = [
        std::path::PathBuf::from(r"C:\Program Files\USBip\usbip.exe"),
        std::path::PathBuf::from(r"C:\Program Files\usbip-win2\usbip.exe"),
    ];
    for candidate in candidates {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("usbip.exe");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    None
}

fn run_usbip_server(
    listener: TcpListener,
    slot: u8,
    bus_id: &str,
    state: Arc<Mutex<SharedDeviceState>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                let _ = handle_usbip_client(stream, slot, bus_id, &state, &stop);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn write_device_info(out: &mut Vec<u8>, slot: u8, bus_id: &str, include_interfaces: bool) {
    let mut path = [0u8; 256];
    let path_str = format!("/sys/devices/nanoctl/dualsense/{bus_id}");
    path[..path_str.len().min(255)]
        .copy_from_slice(&path_str.as_bytes()[..path_str.len().min(255)]);
    out.extend_from_slice(&path);

    let mut busid = [0u8; 32];
    busid[..bus_id.len().min(31)].copy_from_slice(&bus_id.as_bytes()[..bus_id.len().min(31)]);
    out.extend_from_slice(&busid);

    out.extend_from_slice(&1u32.to_be_bytes()); // busnum
    out.extend_from_slice(&(u32::from(slot) + 1).to_be_bytes()); // devnum
    out.extend_from_slice(&2u32.to_be_bytes()); // speed = USB_SPEED_FULL (2)
    out.extend_from_slice(&SONY_VID.to_be_bytes());
    out.extend_from_slice(&DUALSENSE_PID.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes()); // bcdDevice
    out.push(0x00); // bDeviceClass
    out.push(0x00); // bDeviceSubClass
    out.push(0x00); // bDeviceProtocol
    out.push(1); // bConfigurationValue
    out.push(1); // bNumConfigurations
    out.push(4); // bNumInterfaces

    if include_interfaces {
        // Interface 0 (Audio Control), 1 (Audio Streaming OUT), 2 (Audio Streaming IN), 3 (HID)
        out.extend_from_slice(&[0x01, 0x01, 0x00, 0x00]);
        out.extend_from_slice(&[0x01, 0x02, 0x00, 0x00]);
        out.extend_from_slice(&[0x01, 0x02, 0x00, 0x00]);
        out.extend_from_slice(&[0x03, 0x00, 0x00, 0x00]);
    }
}

fn read_exact_or_stop(
    stream: &mut TcpStream,
    buf: &mut [u8],
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        if stop.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "stopped",
            ));
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "eof",
                ));
            }
            Ok(n) => filled += n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn send_hid_in_reply(
    stream: &mut TcpStream,
    seqnum: u32,
    transfer_len: usize,
    state: &Arc<Mutex<SharedDeviceState>>,
) -> std::io::Result<u64> {
    let (report_bytes, version) = if let Ok(mut guard) = state.lock() {
        guard.report_counter = guard.report_counter.wrapping_add(1);
        guard.timestamp_ticks = guard.timestamp_ticks.wrapping_add(12_000);
        let bytes = build_dualsense_usb_input_report(
            guard.report,
            &guard.extended,
            guard.report_counter,
            guard.timestamp_ticks,
        );
        (bytes, guard.state_version)
    } else {
        ([0u8; 64], 0)
    };
    let len = transfer_len.min(64);
    let mut ret = Vec::with_capacity(48 + len);
    ret.extend_from_slice(&USBIP_RET_SUBMIT.to_be_bytes());
    ret.extend_from_slice(&seqnum.to_be_bytes());
    ret.extend_from_slice(&0u32.to_be_bytes());
    ret.extend_from_slice(&0u32.to_be_bytes());
    ret.extend_from_slice(&0u32.to_be_bytes());
    ret.extend_from_slice(&0i32.to_be_bytes()); // status
    ret.extend_from_slice(&(len as u32).to_be_bytes()); // actual_length
    ret.extend_from_slice(&0u32.to_be_bytes()); // start_frame
    ret.extend_from_slice(&0u32.to_be_bytes()); // number_of_packets
    ret.extend_from_slice(&0u32.to_be_bytes()); // error_count
    ret.extend_from_slice(&[0u8; 8]); // padding
    ret.extend_from_slice(&report_bytes[..len]);
    stream.write_all(&ret)?;
    Ok(version)
}

fn read_urb_header_nonblocking_tick(
    stream: &mut TcpStream,
    buf: &mut [u8; 48],
    stop: &AtomicBool,
    pending_hid_in: &mut VecDeque<(u32, usize)>,
    last_hid_send: &mut Instant,
    last_state_version: &mut u64,
    state: &Arc<Mutex<SharedDeviceState>>,
) -> std::io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        if stop.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "stopped",
            ));
        }
        // Flush a pending HID IN URB immediately on state change or every 4 ms (250 Hz).
        if filled == 0 && !pending_hid_in.is_empty() {
            let cur_version = state
                .lock()
                .map(|g| g.state_version)
                .unwrap_or(*last_state_version);
            if (cur_version != *last_state_version
                || last_hid_send.elapsed() >= Duration::from_millis(4))
                && let Some((seqnum, transfer_len)) = pending_hid_in.pop_front()
            {
                *last_state_version = send_hid_in_reply(stream, seqnum, transfer_len, state)?;
                *last_hid_send = Instant::now();
            }
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "eof",
                ));
            }
            Ok(n) => filled += n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn handle_usbip_client(
    mut stream: TcpStream,
    slot: u8,
    bus_id: &str,
    state: &Arc<Mutex<SharedDeviceState>>,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let mut header = [0u8; 8];
    read_exact_or_stop(&mut stream, &mut header, stop)?;
    let version = u16::from_be_bytes([header[0], header[1]]);
    let code = u16::from_be_bytes([header[2], header[3]]);
    if version != USBIP_VERSION {
        return Ok(());
    }

    match code {
        OP_REQ_DEVLIST => {
            let mut reply = Vec::with_capacity(350);
            reply.extend_from_slice(&USBIP_VERSION.to_be_bytes());
            reply.extend_from_slice(&OP_REP_DEVLIST.to_be_bytes());
            reply.extend_from_slice(&0u32.to_be_bytes()); // status = OK
            reply.extend_from_slice(&1u32.to_be_bytes()); // num devices = 1
            write_device_info(&mut reply, slot, bus_id, true);
            stream.write_all(&reply)?;
            return Ok(());
        }
        OP_REQ_IMPORT => {
            let mut req_busid = [0u8; 32];
            read_exact_or_stop(&mut stream, &mut req_busid, stop)?;
            let req_str = std::str::from_utf8(&req_busid)
                .unwrap_or("")
                .trim_end_matches('\0');
            let mut reply = Vec::with_capacity(320);
            reply.extend_from_slice(&USBIP_VERSION.to_be_bytes());
            reply.extend_from_slice(&OP_REP_IMPORT.to_be_bytes());
            if req_str != bus_id {
                reply.extend_from_slice(&1u32.to_be_bytes()); // status = error
                stream.write_all(&reply)?;
                return Ok(());
            }
            reply.extend_from_slice(&0u32.to_be_bytes()); // status = OK
            write_device_info(&mut reply, slot, bus_id, false);
            stream.write_all(&reply)?;
        }
        _ => return Ok(()),
    }

    // Use a short read timeout in the URB loop so pending HID IN reports flush
    // promptly without spinning the CPU or starving audio/control URBs.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2)));

    // Imported URB loop
    let config_desc = build_config_descriptor();
    let mut pending_hid_in: VecDeque<(u32, usize)> = VecDeque::new();
    let mut last_hid_send = Instant::now() - Duration::from_millis(10);
    let mut last_state_version = state.lock().map(|g| g.state_version).unwrap_or(0);
    let mut iso_frame_counter: u32 = 0;

    while !stop.load(Ordering::Acquire) {
        let mut urb_hdr = [0u8; 48];
        if read_urb_header_nonblocking_tick(
            &mut stream,
            &mut urb_hdr,
            stop,
            &mut pending_hid_in,
            &mut last_hid_send,
            &mut last_state_version,
            state,
        )
        .is_err()
        {
            break;
        }
        let command = u32::from_be_bytes(urb_hdr[0..4].try_into().unwrap());
        let seqnum = u32::from_be_bytes(urb_hdr[4..8].try_into().unwrap());
        let direction = u32::from_be_bytes(urb_hdr[12..16].try_into().unwrap());
        let ep = u32::from_be_bytes(urb_hdr[16..20].try_into().unwrap());

        if command == USBIP_CMD_UNLINK {
            let unlink_seqnum = u32::from_be_bytes(urb_hdr[20..24].try_into().unwrap());
            let mut unlinked = false;
            if let Some(pos) = pending_hid_in.iter().position(|&(s, _)| s == unlink_seqnum) {
                pending_hid_in.remove(pos);
                unlinked = true;
            }
            let unlink_status: i32 = if unlinked { -104 } else { 0 }; // -ECONNRESET if cancelled
            let mut ret = [0u8; 48];
            ret[0..4].copy_from_slice(&USBIP_RET_UNLINK.to_be_bytes());
            ret[4..8].copy_from_slice(&seqnum.to_be_bytes());
            ret[20..24].copy_from_slice(&unlink_status.to_be_bytes());
            stream.write_all(&ret)?;
            continue;
        }
        if command != USBIP_CMD_SUBMIT {
            break;
        }

        let transfer_len = u32::from_be_bytes(urb_hdr[24..28].try_into().unwrap()) as usize;
        let raw_num_iso = i32::from_be_bytes(urb_hdr[32..36].try_into().unwrap());
        let num_iso_packets = if raw_num_iso > 0 {
            raw_num_iso as usize
        } else {
            0
        };
        let setup = &urb_hdr[40..48];

        // Read OUT payload (if direction == 0) + any ISO packet descriptors
        let mut out_data = Vec::new();
        if direction == 0 && transfer_len > 0 {
            out_data.resize(transfer_len.min(65_536), 0);
            read_exact_or_stop(&mut stream, &mut out_data, stop)?;
        }
        let mut iso_descs = Vec::new();
        if num_iso_packets > 0 {
            iso_descs.resize((num_iso_packets * 16).min(65_536), 0);
            read_exact_or_stop(&mut stream, &mut iso_descs, stop)?;
        }

        // Queue Interrupt IN (EP_HID_IN) so we respond immediately on input change
        // or at 4 ms intervals without spinning or stalling other endpoints.
        if ep == EP_HID_IN && direction == 1 {
            let cur_version = state
                .lock()
                .map(|g| g.state_version)
                .unwrap_or(last_state_version);
            if pending_hid_in.is_empty()
                && (cur_version != last_state_version
                    || last_hid_send.elapsed() >= Duration::from_millis(4))
            {
                last_state_version = send_hid_in_reply(&mut stream, seqnum, transfer_len, state)?;
                last_hid_send = Instant::now();
            } else {
                pending_hid_in.push_back((seqnum, transfer_len));
            }
            continue;
        }

        let mut in_data: Vec<u8> = Vec::new();
        let mut status: i32 = 0;

        if ep == 0 {
            // Control transfer
            let bm_req_type = setup[0];
            let b_request = setup[1];
            let w_value = u16::from_le_bytes([setup[2], setup[3]]);
            let w_length = u16::from_le_bytes([setup[6], setup[7]]) as usize;
            match (bm_req_type, b_request) {
                (0x80, 0x06) | (0x81, 0x06) => {
                    // GET_DESCRIPTOR
                    let desc_type = (w_value >> 8) as u8;
                    let desc_idx = (w_value & 0xff) as u8;
                    let full = match desc_type {
                        0x01 => DEVICE_DESCRIPTOR.to_vec(),
                        0x02 => config_desc.clone(),
                        0x03 => match desc_idx {
                            0 => vec![4, 0x03, 0x09, 0x04],
                            1 => encode_usb_string_descriptor("Sony Interactive Entertainment"),
                            2 => encode_usb_string_descriptor("Wireless Controller"),
                            3 => encode_usb_string_descriptor(&format!(
                                "NANOCTL-DS5-{:02}",
                                slot + 1
                            )),
                            _ => vec![2, 0x03],
                        },
                        0x22 => HID_REPORT_DESCRIPTOR.to_vec(),
                        _ => Vec::new(),
                    };
                    if full.is_empty() {
                        status = -32; // EPIPE
                    } else {
                        in_data.extend_from_slice(&full[..full.len().min(w_length)]);
                    }
                }
                (0xa1, 0x01) => {
                    // HID GET_REPORT (Feature reports 0x05 calibration, 0x09 MAC, 0x20 firmware)
                    let report_id = (w_value & 0xff) as u8;
                    let mut feat = vec![0u8; w_length.clamp(1, 64)];
                    feat[0] = report_id;
                    if report_id == 0x09 && feat.len() >= 7 {
                        // Synthetic Sony OUI MAC address
                        feat[1..7].copy_from_slice(&[0x00, 0x1a, 0x80, 0x55, 0x00, slot + 1]);
                    }
                    in_data = feat;
                }
                (0x21, 0x09) => {
                    // HID SET_REPORT
                    if !out_data.is_empty()
                        && let Ok(mut guard) = state.lock()
                    {
                        let msgs = parse_dualsense_usb_output_report(slot, &out_data);
                        guard.push_feedback(msgs);
                    }
                }
                (0x80, 0x00) | (0x81, 0x00) | (0x82, 0x00) => {
                    // GET_STATUS
                    in_data.extend_from_slice(&[0x00, 0x00][..w_length.min(2)]);
                }
                _ => {
                    // SET_CONFIGURATION / SET_INTERFACE / HID SET_IDLE -> ACK
                }
            }
        } else if ep == EP_HID_OUT && direction == 0 {
            if let Ok(mut guard) = state.lock() {
                let msgs = parse_dualsense_usb_output_report(slot, &out_data);
                guard.push_feedback(msgs);
            }
        } else if ep == EP_AUDIO_OUT && direction == 0 {
            if let Ok(mut guard) = state.lock() {
                if num_iso_packets > 0 {
                    for pkt in iso_descs.chunks_exact_mut(16) {
                        let offset = u32::from_be_bytes(pkt[0..4].try_into().unwrap()) as usize;
                        let length = u32::from_be_bytes(pkt[4..8].try_into().unwrap()) as usize;
                        let end = offset.saturating_add(length).min(out_data.len());
                        if offset < end {
                            let frames = guard
                                .audio_capture
                                .push_4ch_48khz_pcm16(&out_data[offset..end]);
                            guard.push_haptics(frames);
                        }
                        let actual = (end.saturating_sub(offset)) as u32;
                        pkt[8..12].copy_from_slice(&actual.to_be_bytes());
                        pkt[12..16].copy_from_slice(&0i32.to_be_bytes());
                    }
                } else {
                    let frames = guard.audio_capture.push_4ch_48khz_pcm16(&out_data);
                    guard.push_haptics(frames);
                }
            }
        } else if ep == EP_AUDIO_IN && direction == 1 {
            in_data.resize(transfer_len.min(65_536), 0);
            for pkt in iso_descs.chunks_exact_mut(16) {
                let length = u32::from_be_bytes(pkt[4..8].try_into().unwrap());
                pkt[8..12].copy_from_slice(&length.to_be_bytes());
                pkt[12..16].copy_from_slice(&0i32.to_be_bytes());
            }
        }

        let ret_start_frame = if num_iso_packets > 0 {
            let sf = iso_frame_counter;
            iso_frame_counter = iso_frame_counter.wrapping_add(num_iso_packets as u32);
            sf
        } else {
            0
        };
        let actual_len = if direction == 1 {
            in_data.len() as u32
        } else {
            out_data.len() as u32
        };
        let mut ret = Vec::with_capacity(48 + in_data.len() + iso_descs.len());
        ret.extend_from_slice(&USBIP_RET_SUBMIT.to_be_bytes());
        ret.extend_from_slice(&seqnum.to_be_bytes());
        ret.extend_from_slice(&0u32.to_be_bytes()); // devid = 0 in RET_SUBMIT
        ret.extend_from_slice(&0u32.to_be_bytes()); // direction = 0 in RET_SUBMIT
        ret.extend_from_slice(&0u32.to_be_bytes()); // ep = 0 in RET_SUBMIT
        ret.extend_from_slice(&status.to_be_bytes());
        ret.extend_from_slice(&actual_len.to_be_bytes());
        ret.extend_from_slice(&ret_start_frame.to_be_bytes()); // start_frame
        ret.extend_from_slice(&(num_iso_packets as u32).to_be_bytes());
        ret.extend_from_slice(&0u32.to_be_bytes()); // error_count
        ret.extend_from_slice(&[0u8; 8]); // padding
        if direction == 1 {
            ret.extend_from_slice(&in_data);
        }
        if !iso_descs.is_empty() {
            ret.extend_from_slice(&iso_descs);
        }
        stream.write_all(&ret)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::{Ds4Buttons, PadKind, Report};

    #[test]
    fn config_descriptor_total_length_and_interfaces_match() {
        let cfg = build_config_descriptor();
        let w_total = u16::from_le_bytes([cfg[2], cfg[3]]) as usize;
        assert_eq!(w_total, cfg.len());
        assert_eq!(cfg[4], 4); // AC, AS-OUT, AS-IN, HID
    }

    #[test]
    fn dualsense_usb_input_report_encodes_buttons_touch_imu_and_battery() {
        let report = PadReport {
            state: Report(0x1000 | 0x0001, 200, 128, 32767, -32768, 0, 0),
            ds4: Some(Ds4Buttons {
                left_trigger_pressed: true,
                right_trigger_pressed: false,
                touchpad_pressed: true,
            }),
        };
        let mut ext = ExtendedPadState::default();
        ext.touches[0] = Some((32768, 32768));
        ext.battery = Some((BatteryState::Charging, 80));
        let bytes = build_dualsense_usb_input_report(report, &ext, 7, 1000);
        assert_eq!(bytes[0], 0x01);
        assert_eq!(bytes[1], 255); // LX full right
        assert_eq!(bytes[5], 200); // L2
        assert_eq!(bytes[6], 128); // R2
        assert_eq!(bytes[7], 7); // counter
        assert_eq!(bytes[8] & 0x0f, 0); // D-pad Up
        assert_ne!(bytes[8] & 0x20, 0); // Cross (A)
        assert_ne!(bytes[10] & 0x02, 0); // Touchpad click
        assert_eq!(bytes[33] & 0x80, 0); // Finger 0 active
        assert_ne!(bytes[37] & 0x80, 0); // Finger 1 inactive
        assert_eq!(bytes[53], 0x18); // Charging (0x10) | 80% (8)
    }

    #[test]
    fn parse_dualsense_output_report_extracts_rumble_triggers_and_led() {
        let mut out = [0u8; 48];
        out[0] = 0x02;
        out[1] = 0x03 | 0x04 | 0x08; // rumble + right/left triggers
        out[2] = 0x04; // lightbar
        out[3] = 0x40; // right motor
        out[4] = 0x80; // left motor
        out[11] = 0x02; // right trigger weapon
        out[22] = 0x01; // left trigger feedback
        out[45] = 0x10;
        out[46] = 0x20;
        out[47] = 0x30;
        let msgs = parse_dualsense_usb_output_report(1, &out);
        assert_eq!(msgs.len(), 3);
        assert_eq!(
            msgs[0],
            FeedbackMessage::Rumble {
                slot: 1,
                low_frequency: 0x80 * 257,
                high_frequency: 0x40 * 257,
                duration_ms: 0,
            }
        );
        match &msgs[1] {
            FeedbackMessage::AdaptiveTriggers { slot, payload } => {
                assert_eq!(*slot, 1);
                assert_eq!(payload.len(), 22);
                assert_eq!(payload[0], 0x02);
                assert_eq!(payload[11], 0x01);
            }
            other => panic!("expected AdaptiveTriggers, got {other:?}"),
        }
        assert_eq!(
            msgs[2],
            FeedbackMessage::Led {
                slot: 1,
                red: 0x10,
                green: 0x20,
                blue: 0x30,
            }
        );
    }

    #[test]
    fn usbip_loopback_devlist_import_hid_and_audio_capture() {
        let server = UsbIpDualSenseServer::start(0, "127.0.0.1:0").expect("start server");
        let addr = server.local_addr();

        // 1. OP_REQ_DEVLIST
        {
            let mut client = TcpStream::connect(addr).unwrap();
            let mut req = Vec::new();
            req.extend_from_slice(&USBIP_VERSION.to_be_bytes());
            req.extend_from_slice(&OP_REQ_DEVLIST.to_be_bytes());
            req.extend_from_slice(&0u32.to_be_bytes());
            client.write_all(&req).unwrap();
            let mut hdr = [0u8; 12];
            client.read_exact(&mut hdr).unwrap();
            assert_eq!(u16::from_be_bytes([hdr[2], hdr[3]]), OP_REP_DEVLIST);
            assert_eq!(u32::from_be_bytes(hdr[8..12].try_into().unwrap()), 1);
        }

        // 2. OP_REQ_IMPORT + HID IN + HID OUT + 4-ch Audio OUT
        let mut client = TcpStream::connect(addr).unwrap();
        let mut import_req = Vec::new();
        import_req.extend_from_slice(&USBIP_VERSION.to_be_bytes());
        import_req.extend_from_slice(&OP_REQ_IMPORT.to_be_bytes());
        import_req.extend_from_slice(&0u32.to_be_bytes());
        let mut busid = [0u8; 32];
        busid[..3].copy_from_slice(b"1-1");
        import_req.extend_from_slice(&busid);
        client.write_all(&import_req).unwrap();
        let mut import_rep = [0u8; 320];
        client.read_exact(&mut import_rep).unwrap();
        assert_eq!(
            u16::from_be_bytes([import_rep[2], import_rep[3]]),
            OP_REP_IMPORT
        );
        assert_eq!(u32::from_be_bytes(import_rep[4..8].try_into().unwrap()), 0);

        // Submit HID IN (EP 4, direction 1, 64 bytes)
        let mut submit = [0u8; 48];
        submit[0..4].copy_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        submit[4..8].copy_from_slice(&1u32.to_be_bytes()); // seqnum
        submit[12..16].copy_from_slice(&1u32.to_be_bytes()); // IN
        submit[16..20].copy_from_slice(&EP_HID_IN.to_be_bytes());
        submit[24..28].copy_from_slice(&64u32.to_be_bytes());
        client.write_all(&submit).unwrap();
        let mut ret_hdr = [0u8; 48];
        client.read_exact(&mut ret_hdr).unwrap();
        assert_eq!(
            u32::from_be_bytes(ret_hdr[0..4].try_into().unwrap()),
            USBIP_RET_SUBMIT
        );
        let mut hid_in = [0u8; 64];
        client.read_exact(&mut hid_in).unwrap();
        assert_eq!(hid_in[0], 0x01);

        // Submit 10 ms (480 frames * 8 bytes = 3840 bytes) of 4-ch 48 kHz PCM on EP 1 OUT
        let mut pcm = Vec::with_capacity(480 * 8);
        for _ in 0..480 {
            pcm.extend_from_slice(&8000i16.to_le_bytes()); // spk L
            pcm.extend_from_slice(&(-8000i16).to_le_bytes()); // spk R
            pcm.extend_from_slice(&16000i16.to_le_bytes()); // hap L
            pcm.extend_from_slice(&(-16000i16).to_le_bytes()); // hap R
        }
        let mut audio_submit = [0u8; 48];
        audio_submit[0..4].copy_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        audio_submit[4..8].copy_from_slice(&2u32.to_be_bytes());
        audio_submit[12..16].copy_from_slice(&0u32.to_be_bytes()); // OUT
        audio_submit[16..20].copy_from_slice(&EP_AUDIO_OUT.to_be_bytes());
        audio_submit[24..28].copy_from_slice(&(pcm.len() as u32).to_be_bytes());
        client.write_all(&audio_submit).unwrap();
        client.write_all(&pcm).unwrap();
        client.read_exact(&mut ret_hdr).unwrap();

        let haptics = server.poll_haptics();
        assert_eq!(haptics.len(), 2); // 1 HD haptics frame + 1 speaker audio frame
        assert!(
            haptics
                .iter()
                .any(|f| f.sample_rate_hz == 3000 && f.flags == 0)
        );
        assert!(haptics.iter().any(|f| {
            f.sample_rate_hz == 16000
                && f.flags == (HAPTICS_FLAG_PCM16_LE | HAPTICS_FLAG_SPEAKER_AUDIO)
        }));
        let _ = PadKind::DualSense;
    }

    #[test]
    fn usbip_handles_negative_one_iso_count_iso_descriptors_and_hid_unlink() {
        let server = UsbIpDualSenseServer::start(0, "127.0.0.1:0").expect("start server");
        let addr = server.local_addr();
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // Import bus 1-1
        let mut import_req = Vec::new();
        import_req.extend_from_slice(&USBIP_VERSION.to_be_bytes());
        import_req.extend_from_slice(&OP_REQ_IMPORT.to_be_bytes());
        import_req.extend_from_slice(&0u32.to_be_bytes());
        let mut busid = [0u8; 32];
        busid[..3].copy_from_slice(b"1-1");
        import_req.extend_from_slice(&busid);
        client.write_all(&import_req).unwrap();
        let mut import_rep = [0u8; 320];
        client.read_exact(&mut import_rep).unwrap();

        // 1. Control GET_DESCRIPTOR(Device) with number_of_packets = -1 (0xFFFFFFFF) as usbip-win2 sends
        let mut ctrl = [0u8; 48];
        ctrl[0..4].copy_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        ctrl[4..8].copy_from_slice(&10u32.to_be_bytes());
        ctrl[12..16].copy_from_slice(&1u32.to_be_bytes()); // IN
        ctrl[16..20].copy_from_slice(&0u32.to_be_bytes()); // EP 0
        ctrl[24..28].copy_from_slice(&18u32.to_be_bytes());
        ctrl[32..36].copy_from_slice(&(-1i32).to_be_bytes());
        ctrl[40..48].copy_from_slice(&[0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x12, 0x00]);
        client.write_all(&ctrl).unwrap();
        let mut ret_hdr = [0u8; 48];
        client.read_exact(&mut ret_hdr).unwrap();
        assert_eq!(u32::from_be_bytes(ret_hdr[4..8].try_into().unwrap()), 10);
        assert_eq!(u32::from_be_bytes(ret_hdr[24..28].try_into().unwrap()), 18);
        let mut dev_desc = [0u8; 18];
        client.read_exact(&mut dev_desc).unwrap();
        assert_eq!(dev_desc, DEVICE_DESCRIPTOR);

        // 2. ISO OUT audio submit with 10 ISO packet descriptors (384 bytes each = 3840 bytes)
        let mut pcm = Vec::with_capacity(480 * 8);
        for _ in 0..480 {
            pcm.extend_from_slice(&6000i16.to_le_bytes());
            pcm.extend_from_slice(&(-6000i16).to_le_bytes());
            pcm.extend_from_slice(&12000i16.to_le_bytes());
            pcm.extend_from_slice(&(-12000i16).to_le_bytes());
        }
        let mut iso_submit = [0u8; 48];
        iso_submit[0..4].copy_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        iso_submit[4..8].copy_from_slice(&11u32.to_be_bytes());
        iso_submit[12..16].copy_from_slice(&0u32.to_be_bytes()); // OUT
        iso_submit[16..20].copy_from_slice(&EP_AUDIO_OUT.to_be_bytes());
        iso_submit[24..28].copy_from_slice(&(pcm.len() as u32).to_be_bytes());
        iso_submit[32..36].copy_from_slice(&10i32.to_be_bytes());
        let mut iso_descs = Vec::with_capacity(10 * 16);
        for i in 0..10u32 {
            iso_descs.extend_from_slice(&(i * 384).to_be_bytes()); // offset
            iso_descs.extend_from_slice(&384u32.to_be_bytes()); // length
            iso_descs.extend_from_slice(&0u32.to_be_bytes()); // actual_length
            iso_descs.extend_from_slice(&0u32.to_be_bytes()); // status
        }
        client.write_all(&iso_submit).unwrap();
        client.write_all(&pcm).unwrap();
        client.write_all(&iso_descs).unwrap();

        client.read_exact(&mut ret_hdr).unwrap();
        assert_eq!(u32::from_be_bytes(ret_hdr[4..8].try_into().unwrap()), 11);
        assert_eq!(u32::from_be_bytes(ret_hdr[32..36].try_into().unwrap()), 10);
        let mut ret_iso = vec![0u8; 10 * 16];
        client.read_exact(&mut ret_iso).unwrap();
        for pkt in ret_iso.chunks_exact(16) {
            assert_eq!(u32::from_be_bytes(pkt[8..12].try_into().unwrap()), 384);
            assert_eq!(i32::from_be_bytes(pkt[12..16].try_into().unwrap()), 0);
        }
        let haptics = server.poll_haptics();
        assert_eq!(haptics.len(), 2);

        // 3. Submit two HID IN URBs back-to-back: first completes immediately, second queues and can be unlinked
        let mut hid1 = [0u8; 48];
        hid1[0..4].copy_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        hid1[4..8].copy_from_slice(&12u32.to_be_bytes());
        hid1[12..16].copy_from_slice(&1u32.to_be_bytes());
        hid1[16..20].copy_from_slice(&EP_HID_IN.to_be_bytes());
        hid1[24..28].copy_from_slice(&64u32.to_be_bytes());
        hid1[32..36].copy_from_slice(&(-1i32).to_be_bytes());
        client.write_all(&hid1).unwrap();
        client.read_exact(&mut ret_hdr).unwrap();
        let mut hid_buf = [0u8; 64];
        client.read_exact(&mut hid_buf).unwrap();
        assert_eq!(hid_buf[0], 0x01);

        let mut hid2 = hid1;
        hid2[4..8].copy_from_slice(&13u32.to_be_bytes());
        client.write_all(&hid2).unwrap();
        let mut unlink = [0u8; 48];
        unlink[0..4].copy_from_slice(&USBIP_CMD_UNLINK.to_be_bytes());
        unlink[4..8].copy_from_slice(&14u32.to_be_bytes());
        unlink[20..24].copy_from_slice(&13u32.to_be_bytes()); // unlink_seqnum
        client.write_all(&unlink).unwrap();
        client.read_exact(&mut ret_hdr).unwrap();
        assert_eq!(
            u32::from_be_bytes(ret_hdr[0..4].try_into().unwrap()),
            USBIP_RET_UNLINK
        );
        assert_eq!(u32::from_be_bytes(ret_hdr[4..8].try_into().unwrap()), 14);
        assert_eq!(
            i32::from_be_bytes(ret_hdr[20..24].try_into().unwrap()),
            -104
        );
    }

    #[test]
    fn hid_report_descriptor_declares_hat_and_14_buttons() {
        assert!(HID_REPORT_DESCRIPTOR.windows(2).any(|w| w == [0x09, 0x39])); // Hat switch
        assert!(
            HID_REPORT_DESCRIPTOR
                .windows(6)
                .any(|w| w == [0x05, 0x09, 0x19, 0x01, 0x29, 0x0e])
        ); // 14 buttons
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore]
    fn live_windows_usbip_probe() {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

        let mut server = UsbIpDualSenseServer::start(0, "127.0.0.1:0").expect("start server");
        let exe = find_usbip_exe().expect("usbip.exe not found");
        println!(
            "Server listening on {} (bus_id={})",
            server.local_addr(),
            server.bus_id()
        );

        server.attach_windows().expect("attach_windows");
        println!("Attached on port {:?}", server.attached_port);
        std::thread::sleep(Duration::from_secs(3));

        // 1. Check PnP devices + ContainerId + AudioEndpoint
        let pnp = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                r#"
                $devs = Get-PnpDevice | Where-Object { $_.InstanceId -match '054C&PID_0CE6' -or $_.FriendlyName -match 'Wireless Controller' }
                foreach ($d in $devs) {
                    $cid = (Get-PnpDeviceProperty -InstanceId $d.InstanceId -KeyName 'DEVPKEY_Device_ContainerId' -ErrorAction SilentlyContinue).Data
                    $drv = (Get-PnpDeviceProperty -InstanceId $d.InstanceId -KeyName 'DEVPKEY_Device_Service' -ErrorAction SilentlyContinue).Data
                    Write-Output ("{0} | {1} | {2} | svc={3} | cid={4} | {5} | {6}" -f $d.Status, $d.Problem, $d.Class, $drv, $cid, $d.FriendlyName, $d.InstanceId)
                }
                "#,
            ])
            .output()
            .expect("pnp");
        println!("PNP:\n{}", String::from_utf8_lossy(&pnp.stdout));

        // 2. Live HID input (0x01), WinMM joyGetPosEx (joy.cpl API), and HID output (0x02)
        let test_report = PadReport {
            state: Report(0x1000 | 0x0001, 200, 128, 32767, -32768, 0, 0),
            ds4: Some(Ds4Buttons {
                left_trigger_pressed: true,
                right_trigger_pressed: false,
                touchpad_pressed: true,
            }),
        };
        let mut test_ext = ExtendedPadState::default();
        test_ext.touches[0] = Some((32768, 32768));
        test_ext.touches[1] = Some((65535, 0));
        test_ext.gyro = Some((1000, 1.0, -0.5, 0.25));
        test_ext.accel = Some((1000, 0.0, 1.0, 0.0));
        test_ext.battery = Some((BatteryState::Charging, 80));
        server.update_report(test_report);
        server.update_extended(&test_ext);
        std::thread::sleep(Duration::from_millis(50));

        let hid_ps = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                r#"
$code = @'
using System;
using System.Runtime.InteropServices;
using System.Text;

public class HidProbe {
    [StructLayout(LayoutKind.Sequential)]
    public struct JOYINFOEX {
        public uint dwSize;
        public uint dwFlags;
        public uint dwXpos;
        public uint dwYpos;
        public uint dwZpos;
        public uint dwRpos;
        public uint dwUpos;
        public uint dwVpos;
        public uint dwButtons;
        public uint dwButtonNumber;
        public uint dwPOV;
        public uint dwReserved1;
        public uint dwReserved2;
    }

    [DllImport("winmm.dll")]
    public static extern uint joyGetPosEx(uint uJoyID, ref JOYINFOEX pji);

    [DllImport("hid.dll")]
    public static extern void HidD_GetHidGuid(out Guid hidGuid);

    [StructLayout(LayoutKind.Sequential)]
    public struct SP_DEVICE_INTERFACE_DATA {
        public uint cbSize;
        public Guid InterfaceClassGuid;
        public uint Flags;
        public IntPtr Reserved;
    }

    [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr SetupDiGetClassDevs(ref Guid ClassGuid, IntPtr Enumerator, IntPtr hwndParent, uint Flags);

    [DllImport("setupapi.dll", SetLastError = true)]
    public static extern bool SetupDiEnumDeviceInterfaces(IntPtr DeviceInfoSet, IntPtr DeviceInfoData, ref Guid InterfaceClassGuid, uint MemberIndex, ref SP_DEVICE_INTERFACE_DATA DeviceInterfaceData);

    [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool SetupDiGetDeviceInterfaceDetail(IntPtr DeviceInfoSet, ref SP_DEVICE_INTERFACE_DATA DeviceInterfaceData, IntPtr DeviceInterfaceDetailData, uint DeviceInterfaceDetailDataSize, out uint RequiredSize, IntPtr DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true)]
    public static extern bool SetupDiDestroyDeviceInfoList(IntPtr DeviceInfoSet);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr CreateFile(string lpFileName, uint dwDesiredAccess, uint dwShareMode, IntPtr lpSecurityAttributes, uint dwCreationDisposition, uint dwFlagsAndAttributes, IntPtr hTemplateFile);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool ReadFile(IntPtr hFile, byte[] lpBuffer, uint nNumberOfBytesToRead, out uint lpNumberOfBytesRead, IntPtr lpOverlapped);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool WriteFile(IntPtr hFile, byte[] lpBuffer, uint nNumberOfBytesToWrite, out uint lpNumberOfBytesWritten, IntPtr lpOverlapped);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool CloseHandle(IntPtr hObject);

    public static void Run() {
        // 1. Check WinMM joyGetPosEx (joy.cpl API)
        var joy = new JOYINFOEX();
        joy.dwSize = (uint)Marshal.SizeOf(typeof(JOYINFOEX));
        joy.dwFlags = 0xFF; // JOY_RETURNALL
        uint jr = joyGetPosEx(0, ref joy);
        Console.WriteLine("JOY: res={0} X={1} Y={2} Buttons=0x{3:X} POV={4}", jr, joy.dwXpos, joy.dwYpos, joy.dwButtons, joy.dwPOV);

        // 2. Find HID\VID_054C&PID_0CE6 device path
        Guid hidGuid;
        HidD_GetHidGuid(out hidGuid);
        IntPtr info = SetupDiGetClassDevs(ref hidGuid, IntPtr.Zero, IntPtr.Zero, 0x12); // DIGCF_PRESENT | DIGCF_DEVICEINTERFACE
        string foundPath = null;
        var iface = new SP_DEVICE_INTERFACE_DATA();
        iface.cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVICE_INTERFACE_DATA));
        for (uint i = 0; SetupDiEnumDeviceInterfaces(info, IntPtr.Zero, ref hidGuid, i, ref iface); i++) {
            uint reqSize;
            SetupDiGetDeviceInterfaceDetail(info, ref iface, IntPtr.Zero, 0, out reqSize, IntPtr.Zero);
            IntPtr buf = Marshal.AllocHGlobal((int)reqSize);
            try {
                Marshal.WriteInt32(buf, IntPtr.Size == 8 ? 8 : 6);
                if (SetupDiGetDeviceInterfaceDetail(info, ref iface, buf, reqSize, out reqSize, IntPtr.Zero)) {
                    string path = Marshal.PtrToStringUni(IntPtr.Add(buf, 4));
                    if (path != null && path.ToLowerInvariant().Contains("vid_054c&pid_0ce6")) {
                        foundPath = path;
                        break;
                    }
                }
            } finally {
                Marshal.FreeHGlobal(buf);
            }
        }
        SetupDiDestroyDeviceInfoList(info);
        if (foundPath == null) throw new Exception("DualSense HID device path not found");
        Console.WriteLine("HID_PATH: " + foundPath);

        IntPtr h = CreateFile(foundPath, 0xC0000000u, 3u, IntPtr.Zero, 3u, 0u, IntPtr.Zero);
        if (h == new IntPtr(-1)) throw new Exception("CreateFile failed: " + Marshal.GetLastWin32Error());
        try {
            byte[] inBuf = new byte[64];
            uint nRead = 0;
            if (!ReadFile(h, inBuf, 64, out nRead, IntPtr.Zero)) {
                throw new Exception("ReadFile failed: " + Marshal.GetLastWin32Error());
            }
            Console.WriteLine("HID_IN len={0} hex={1}", nRead, BitConverter.ToString(inBuf, 0, (int)nRead));

            byte[] outBuf = new byte[48];
            outBuf[0] = 0x02;
            outBuf[1] = 0x03 | 0x04 | 0x08; // rumble + right/left triggers
            outBuf[2] = 0x04; // lightbar
            outBuf[3] = 0x40; // right motor
            outBuf[4] = 0x80; // left motor
            outBuf[11] = 0x02; // right trigger weapon
            outBuf[22] = 0x01; // left trigger feedback
            outBuf[45] = 0x10;
            outBuf[46] = 0x20;
            outBuf[47] = 0x30;
            uint nWritten = 0;
            if (!WriteFile(h, outBuf, 48, out nWritten, IntPtr.Zero)) {
                throw new Exception("WriteFile failed: " + Marshal.GetLastWin32Error());
            }
            Console.WriteLine("HID_OUT written={0}", nWritten);
        } finally {
            CloseHandle(h);
        }
    }
}
'@
Add-Type -TypeDefinition $code
[HidProbe]::Run()
                "#,
            ])
            .output()
            .expect("hid probe");
        let hid_stdout = String::from_utf8_lossy(&hid_ps.stdout);
        let hid_stderr = String::from_utf8_lossy(&hid_ps.stderr);
        println!(
            "HID PROBE status={}:\n{}\nERR:\n{}",
            hid_ps.status, hid_stdout, hid_stderr
        );
        assert!(hid_ps.status.success(), "HID probe failed: {hid_stderr}");
        std::thread::sleep(Duration::from_millis(50));
        let fb = server.poll_feedback();
        println!("RECEIVED FEEDBACK FROM WINDOWS HID OUT: {fb:?}");
        assert_eq!(
            fb.len(),
            3,
            "expected Rumble, AdaptiveTriggers, and Led feedback"
        );

        // 3. Check cpal audio output devices & play 4-ch 48 kHz audio
        let host = cpal::default_host();
        let mut found_ds_audio = None;
        if let Ok(outputs) = host.output_devices() {
            for dev in outputs {
                let name = dev
                    .description()
                    .map(|d| d.name().to_string())
                    .unwrap_or_default();
                println!("AUDIO OUTPUT: {name}");
                if name.contains("Wireless Controller") {
                    if let Ok(cfgs) = dev.supported_output_configs() {
                        for c in cfgs {
                            println!(
                                "  cfg: ch={} rate={}..{} fmt={:?}",
                                c.channels(),
                                c.min_sample_rate(),
                                c.max_sample_rate(),
                                c.sample_format()
                            );
                        }
                    }
                    found_ds_audio = Some(dev);
                }
            }
        }
        if let Some(dev) = found_ds_audio {
            let cfg = cpal::StreamConfig {
                channels: 4,
                sample_rate: 48_000,
                buffer_size: cpal::BufferSize::Default,
            };
            let mut phase = 0u64;
            let stream = dev
                .build_output_stream(
                    cfg,
                    move |data: &mut [f32], _| {
                        for frame in data.chunks_exact_mut(4) {
                            let t = phase as f32 / 48_000.0;
                            let spk = (2.0 * std::f32::consts::PI * 200.0 * t).sin() * 0.5;
                            let hap = (2.0 * std::f32::consts::PI * 80.0 * t).sin() * 0.7;
                            frame[0] = spk;
                            frame[1] = -spk;
                            frame[2] = hap;
                            frame[3] = -hap;
                            phase = phase.wrapping_add(1);
                        }
                    },
                    |err| eprintln!("audio stream err: {err}"),
                    None,
                )
                .expect("build 4-ch 48kHz output stream");
            stream.play().expect("play audio");
            std::thread::sleep(Duration::from_millis(400));
            drop(stream);
            let haptics = server.poll_haptics();
            let hap_count = haptics.iter().filter(|f| f.flags == 0).count();
            let spk_count = haptics
                .iter()
                .filter(|f| f.flags == (HAPTICS_FLAG_PCM16_LE | HAPTICS_FLAG_SPEAKER_AUDIO))
                .count();
            println!(
                "CAPTURED AUDIO FRAMES: total={} hd_haptics={} speaker={}",
                haptics.len(),
                hap_count,
                spk_count
            );
            assert!(hap_count > 0, "expected HD haptics frames from ch 3-4");
            assert!(spk_count > 0, "expected speaker frames from ch 1-2");
        } else {
            panic!("Wireless Controller audio output endpoint not found!");
        }

        // 3. Test Drop detaches cleanly
        drop(server);
        std::thread::sleep(Duration::from_secs(2));
        let port_out = std::process::Command::new(&exe)
            .args(["port"])
            .output()
            .expect("usbip port");
        let port_str = String::from_utf8_lossy(&port_out.stdout);
        println!("PORT AFTER DROP:\n{port_str}");
        assert!(
            !port_str.contains("054c:0ce6"),
            "leaked usbip port after drop!"
        );
    }
}
