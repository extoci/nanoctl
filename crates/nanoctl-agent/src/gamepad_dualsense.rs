//! A virtual wired DualSense, for games that only turn on adaptive triggers and
//! detailed haptics when they see the real controller.
//!
//! ViGEmBus cannot make one, so this serves the controller over USB/IP on
//! loopback and the signed usbip-win2 driver plugs it into Windows. Windows
//! then uses its own HID and USB audio drivers. Games send haptics as sound:
//! channels 3 and 4 of the controller's audio output drive its two actuators.

use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

use super::{ExtendedPadState, PadReport, encode_ds4};
use crate::gamepad_wire::{BatteryState, FeedbackMessage, GamepadHapticsFrame};
use crate::vigem_ds4_encoding::{TouchTracking, encode_accel, encode_gyro};

const USBIP_VERSION: u16 = 0x0111;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;
const CMD_SUBMIT: u32 = 1;
const CMD_UNLINK: u32 = 2;
const RET_SUBMIT: u32 = 3;
const RET_UNLINK: u32 = 4;
const HEADER_LEN: usize = 48;
const ISO_LEN: usize = 16;
const MAX_TRANSFER: usize = 1 << 20;
const MAX_ISO_PACKETS: usize = 1024;

const EP_AUDIO_OUT: u32 = 1;
const EP_AUDIO_IN: u32 = 2;
const EP_HID_OUT: u32 = 3;
const EP_HID_IN: u32 = 4;

/// How often a real controller repeats an unchanged state.
const REPORT_INTERVAL: Duration = Duration::from_millis(4);
const MAX_QUEUED_REPORTS: usize = 8;
const MAX_QUEUED_FEEDBACK: usize = 64;
const MAX_QUEUED_HAPTICS: usize = 32;
/// Bluetooth controllers queue every colour they get, so a fast fade would
/// still be playing long after the game finished it.
const LIGHT_INTERVAL: Duration = Duration::from_millis(33);
const HAPTICS_RATE_HZ: u16 = 3_000;
/// 48 kHz to 3 kHz.
const HAPTICS_DECIMATION: i32 = 16;
/// Stereo 8-bit samples for 10 ms.
const HAPTICS_FRAME_BYTES: usize = 60;

/// USB Device Descriptor for Sony DualSense (`054C:0CE6`).
const DEVICE_DESCRIPTOR: [u8; 18] = [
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
    0,    // iSerialNumber (a real one has none)
    1,    // bNumConfigurations
];

/// The report descriptor of a real wired DualSense, byte for byte. Sony's
/// controller library, which many games use, is picky about it.
const HID_REPORT_DESCRIPTOR: &[u8] = &[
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
    // Byte 8 high nibble + Byte 9 + Byte 10 low 3 bits: 15 Buttons
    0x65, 0x00, //   Unit (None)
    0x05, 0x09, //   Usage Page (Button)
    0x19, 0x01, //   Usage Minimum (1)
    0x29, 0x0f, //   Usage Maximum (15)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x75, 0x01, //   Report Size (1)
    0x95, 0x0f, //   Report Count (15)
    0x81, 0x02, //   Input (Data,Var,Abs)
    // Byte 10 high 5 bits + Byte 11: vendor defined
    0x06, 0x00, 0xff, // Usage Page (Vendor Defined 0xFF00)
    0x09, 0x21, //   Usage (0x21)
    0x95, 0x0d, //   Report Count (13)
    0x81, 0x02, //   Input (Data,Var,Abs)
    // Bytes 12..63: sequence, IMU, timestamp, 2-finger touchpad, battery
    0x06, 0x00, 0xff, // Usage Page (Vendor Defined 0xFF00)
    0x09, 0x22, //   Usage (0x22)
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xff, 0x00, // Logical Maximum (255)
    0x75, 0x08, //   Report Size (8)
    0x95, 0x34, //   Report Count (52)
    0x81, 0x02, //   Input (Data,Var,Abs)
    // Output report 0x02 (47 bytes)
    0x85, 0x02, 0x09, 0x23, 0x95, 0x2f, 0x91, 0x02,
    // Feature reports: ID, usage, length without the ID
    0x85, 0x05, 0x09, 0x33, 0x95, 0x28, 0xb1, 0x02, // Motion calibration
    0x85, 0x08, 0x09, 0x34, 0x95, 0x2f, 0xb1, 0x02, //
    0x85, 0x09, 0x09, 0x24, 0x95, 0x13, 0xb1, 0x02, // Addresses
    0x85, 0x0a, 0x09, 0x25, 0x95, 0x1a, 0xb1, 0x02, //
    0x85, 0x20, 0x09, 0x26, 0x95, 0x3f, 0xb1, 0x02, // Firmware
    0x85, 0x21, 0x09, 0x27, 0x95, 0x04, 0xb1, 0x02, //
    0x85, 0x22, 0x09, 0x40, 0x95, 0x3f, 0xb1, 0x02, //
    0x85, 0x80, 0x09, 0x28, 0x95, 0x3f, 0xb1, 0x02, //
    0x85, 0x81, 0x09, 0x29, 0x95, 0x3f, 0xb1, 0x02, //
    0x85, 0x82, 0x09, 0x2a, 0x95, 0x09, 0xb1, 0x02, //
    0x85, 0x83, 0x09, 0x2b, 0x95, 0x3f, 0xb1, 0x02, //
    0x85, 0x84, 0x09, 0x2c, 0x95, 0x3f, 0xb1, 0x02, //
    0x85, 0x85, 0x09, 0x2d, 0x95, 0x02, 0xb1, 0x02, //
    0x85, 0xa0, 0x09, 0x2e, 0x95, 0x01, 0xb1, 0x02, //
    0x85, 0xe0, 0x09, 0x2f, 0x95, 0x3f, 0xb1, 0x02, //
    0x85, 0xf0, 0x09, 0x30, 0x95, 0x3f, 0xb1, 0x02, //
    0x85, 0xf1, 0x09, 0x31, 0x95, 0x3f, 0xb1, 0x02, //
    0x85, 0xf2, 0x09, 0x32, 0x95, 0x0f, 0xb1, 0x02, //
    0x85, 0xf4, 0x09, 0x35, 0x95, 0x3f, 0xb1, 0x02, //
    0x85, 0xf5, 0x09, 0x36, 0x95, 0x03, 0xb1, 0x02, //
    0xc0, // End Collection
];

/// Build the composite USB Configuration Descriptor:
/// - Interface 0: Audio Control (links Streaming OUT #1 and Streaming IN #2)
/// - Interface 1: Audio Streaming OUT (4-ch 48 kHz 16-bit LE, EP 0x01)
/// - Interface 2: Audio Streaming IN (2-ch 48 kHz 16-bit LE, EP 0x82)
/// - Interface 3: HID (EP 0x84 IN 64B, EP 0x03 OUT 64B)
fn build_config_descriptor() -> Vec<u8> {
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

fn encode_input(
    report: PadReport,
    extended: &ExtendedPadState,
    tracking: [u8; 2],
    counter: u32,
    elapsed: Duration,
) -> [u8; 64] {
    let mut out = [0; 64];
    // Buttons use the same bits as a DualShock 4.
    let pad = encode_ds4(report.state, report.ds4.unwrap_or_default());
    out[0] = 0x01;
    out[1..5].copy_from_slice(&pad.sticks);
    out[5..7].copy_from_slice(&pad.triggers);
    out[7] = counter as u8;
    out[8..10].copy_from_slice(&pad.buttons.to_le_bytes());
    out[10] = pad.special;
    out[12..16].copy_from_slice(&counter.to_le_bytes());

    let (_, x, y, z) = extended.gyro.unwrap_or_default();
    for (axis, value) in [x, y, z].into_iter().enumerate() {
        let at = 16 + axis * 2;
        out[at..at + 2].copy_from_slice(&encode_gyro(value, 0.0, 1.0).to_le_bytes());
    }
    let (_, x, y, z) = extended.accel.unwrap_or_default();
    for (axis, value) in [x, y, z].into_iter().enumerate() {
        let at = 22 + axis * 2;
        out[at..at + 2].copy_from_slice(&encode_accel(value, 0.0, 1.0).to_le_bytes());
    }
    // Games turn rotation speed into an angle with this clock. One tick is 1/3 us.
    out[28..32].copy_from_slice(&((elapsed.as_micros() * 3) as u32).to_le_bytes());

    for (finger, touch) in extended.touches.iter().enumerate() {
        let at = 33 + finger * 4;
        let id = tracking[finger] & 0x7f;
        out[at] = 0x80 | id;
        if let Some((x, y)) = touch {
            let x = (u32::from(*x) * 1919 / 65535) as u16;
            let y = (u32::from(*y) * 1079 / 65535) as u16;
            out[at] = id;
            out[at + 1] = x as u8;
            out[at + 2] = (x >> 8) as u8 | ((y & 0x0f) as u8) << 4;
            out[at + 3] = (y >> 4) as u8;
        }
    }

    let (state, percent) = extended.battery.unwrap_or((BatteryState::Wired, 100));
    let charge = match state {
        BatteryState::Charging => 0x10,
        BatteryState::Full | BatteryState::Wired => 0x20,
        BatteryState::Discharging | BatteryState::Unknown => 0,
    };
    out[53] = charge | (percent.min(100) / 10);
    // Data and power come over USB.
    out[54] = 0x18;
    out
}

fn feature_report(id: u8, slot: u8) -> Option<Vec<u8>> {
    Some(match id {
        // Motion calibration that matches the scale in `encode_input`.
        0x05 => {
            let mut out = vec![0; 41];
            out[0] = id;
            let gyro = [8640, -8640, 8640, -8640, 8640, -8640, 540, 540];
            let accel = [8192, -8192, 8192, -8192, 8192, -8192];
            for (at, value) in (7..).step_by(2).zip(gyro.into_iter().chain(accel)) {
                out[at..at + 2].copy_from_slice(&i16::to_le_bytes(value));
            }
            out
        }
        // Controller address, lowest byte first.
        0x09 => {
            let mut out = vec![0; 20];
            out[..7].copy_from_slice(&[id, slot + 1, 0, 0x55, 0x80, 0x1a, 0]);
            // Every real one has these. The paired console's address stays empty.
            out[7..10].copy_from_slice(&[0x08, 0x25, 0]);
            out
        }
        // Firmware, as a real one describes itself. Games use the newer rumble
        // mode from version 2.24.
        0x20 => {
            let mut out = vec![0; 64];
            out[0] = id;
            out[1..12].copy_from_slice(b"Jul  4 2025");
            out[12..20].copy_from_slice(b"10:10:32");
            // Type and series, hardware, main firmware, then its parts.
            out[20..36]
                .copy_from_slice(&[2, 0, 4, 0, 0x11, 7, 0, 0, 0x2a, 0, 0x10, 1, 0, 0xa8, 1, 0]);
            out[44..46].copy_from_slice(&0x0630_u16.to_le_bytes());
            out[48..57].copy_from_slice(&[0x3c, 0, 1, 0, 0x0a, 0, 2, 0, 6]);
            out
        }
        // Reports the descriptor lists but nobody outside Sony has explained.
        _ => {
            let length = HID_REPORT_DESCRIPTOR
                .windows(8)
                .find(|item| item[..2] == [0x85, id] && item[6..] == [0xb1, 0x02])?[5];
            let mut out = vec![0; usize::from(length) + 1];
            out[0] = id;
            out
        }
    })
}

/// The last state a game asked for. Games repeat it with every report, and
/// triggers and lights travel on the reliable channel, so only changes go out.
#[derive(Default)]
struct Output {
    rumble: (u8, u8),
    triggers: [u8; 22],
    light: Option<[u8; 3]>,
}

impl Output {
    fn apply(&mut self, slot: u8, data: &[u8]) -> Vec<FeedbackMessage> {
        let mut changes = Vec::new();
        if data.len() < 48 || data[0] != 0x02 {
            return changes;
        }
        // A report without a rumble flag hands the actuators back to audio
        // haptics, which stops the rumble.
        let rumble = if data[1] & 0x03 != 0 || data[39] & 0x04 != 0 {
            (data[4], data[3])
        } else {
            (0, 0)
        };
        if rumble != self.rumble {
            self.rumble = rumble;
            changes.push(FeedbackMessage::Rumble {
                slot,
                low_frequency: u16::from(rumble.0) * 257,
                high_frequency: u16::from(rumble.1) * 257,
                duration_ms: 0,
            });
        }
        let mut triggers = self.triggers;
        if data[1] & 0x04 != 0 {
            triggers[..11].copy_from_slice(&data[11..22]);
        }
        if data[1] & 0x08 != 0 {
            triggers[11..].copy_from_slice(&data[22..33]);
        }
        if triggers != self.triggers {
            self.triggers = triggers;
            changes.push(FeedbackMessage::AdaptiveTriggers {
                slot,
                payload: triggers.to_vec(),
            });
        }
        let light = [data[45], data[46], data[47]];
        if data[2] & 0x04 != 0 && self.light != Some(light) {
            self.light = Some(light);
            let [red, green, blue] = light;
            changes.push(FeedbackMessage::Led {
                slot,
                red,
                green,
                blue,
            });
        }
        changes
    }
}

/// Keeps only the newest colour until the next one may go out.
#[derive(Default)]
struct Light {
    waiting: Option<FeedbackMessage>,
    sent: Option<Instant>,
}

impl Light {
    fn take(&mut self, now: Instant) -> Option<FeedbackMessage> {
        if self
            .sent
            .is_some_and(|sent| now.duration_since(sent) < LIGHT_INTERVAL)
        {
            return None;
        }
        let light = self.waiting.take()?;
        self.sent = Some(now);
        Some(light)
    }
}

/// Takes the actuator channels out of the controller's 48 kHz audio.
#[derive(Default)]
struct Haptics {
    sequence: u32,
    sum: [i32; 2],
    count: i32,
    samples: Vec<u8>,
}

impl Haptics {
    fn push(&mut self, slot: u8, pcm: &[u8], frames: &mut VecDeque<GamepadHapticsFrame>) {
        for frame in pcm.chunks_exact(8) {
            self.sum[0] += i32::from(i16::from_le_bytes([frame[4], frame[5]]));
            self.sum[1] += i32::from(i16::from_le_bytes([frame[6], frame[7]]));
            self.count += 1;
            if self.count < HAPTICS_DECIMATION {
                continue;
            }
            self.count = 0;
            for sum in std::mem::take(&mut self.sum) {
                let sample = (sum / HAPTICS_DECIMATION + 128) >> 8;
                self.samples.push(sample.min(127) as i8 as u8);
            }
            if self.samples.len() < HAPTICS_FRAME_BYTES {
                continue;
            }
            let samples = std::mem::take(&mut self.samples);
            if samples.iter().all(|sample| *sample == 0) {
                continue;
            }
            self.sequence = self.sequence.wrapping_add(1);
            if frames.len() == MAX_QUEUED_HAPTICS {
                frames.pop_front();
            }
            frames.push_back(GamepadHapticsFrame {
                slot,
                sequence: self.sequence,
                sample_rate_hz: HAPTICS_RATE_HZ,
                flags: 0,
                samples,
            });
        }
    }
}

/// An audio transfer that completes when a real controller would finish it.
struct AudioReply {
    due: Instant,
    sequence: u32,
    packet: Vec<u8>,
}

struct State {
    report: PadReport,
    /// States that Windows has not read yet, oldest first.
    queued: VecDeque<PadReport>,
    extended: ExtendedPadState,
    touch: TouchTracking,
    changed: bool,
    counter: u32,
    last_report: Option<Instant>,
    /// Windows' waiting reads: sequence and length.
    reads: VecDeque<(u32, usize)>,
    replies: VecDeque<Vec<u8>>,
    audio: Vec<AudioReply>,
    audio_due: [Option<Instant>; 2],
    output: Output,
    light: Light,
    haptics: Haptics,
    feedback: Vec<FeedbackMessage>,
    haptics_frames: VecDeque<GamepadHapticsFrame>,
    connection: Option<TcpStream>,
    connected: bool,
}

impl State {
    fn input(&mut self, elapsed: Duration) -> [u8; 64] {
        let down = self.extended.touches.map(|touch| touch.is_some());
        encode_input(
            self.report,
            &self.extended,
            self.touch.update(down),
            self.counter,
            elapsed,
        )
    }
}

struct Shared {
    slot: u8,
    bus_id: String,
    started: Instant,
    state: Mutex<State>,
    wake: Condvar,
    stop: AtomicBool,
    feedback_ready: Option<Arc<tokio::sync::Notify>>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state());
        self.wake.notify_all();
    }

    fn feedback_waiting(&self) {
        if let Some(ready) = &self.feedback_ready {
            ready.notify_one();
        }
    }
}

/// The USB/IP server for one controller. Dropping it closes the connection.
pub(super) struct Device {
    shared: Arc<Shared>,
    port: u16,
    server: Option<JoinHandle<()>>,
}

impl Device {
    pub(super) fn start(
        slot: u8,
        feedback_ready: Option<Arc<tokio::sync::Notify>>,
    ) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .context("cannot start the DualSense server")?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Shared {
            slot,
            bus_id: format!("1-{}", slot + 1),
            started: Instant::now(),
            state: Mutex::new(State {
                report: PadReport::neutral(super::PadKind::DualSense),
                queued: VecDeque::new(),
                extended: ExtendedPadState::default(),
                touch: TouchTracking::default(),
                changed: false,
                counter: 0,
                last_report: None,
                reads: VecDeque::new(),
                replies: VecDeque::new(),
                audio: Vec::new(),
                audio_due: [None; 2],
                output: Output::default(),
                light: Light::default(),
                haptics: Haptics::default(),
                feedback: Vec::new(),
                haptics_frames: VecDeque::new(),
                connection: None,
                connected: false,
            }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            feedback_ready,
        });
        let server = std::thread::Builder::new()
            .name(format!("dualsense-{slot}"))
            .spawn({
                let shared = shared.clone();
                move || serve(&listener, &shared)
            })?;
        Ok(Self {
            shared,
            port,
            server: Some(server),
        })
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn bus_id(&self) -> &str {
        &self.shared.bus_id
    }

    pub(super) fn update(&self, report: PadReport) {
        self.shared.update(|state| {
            // A press and its release can both arrive before the next read.
            let full = state.queued.len() == MAX_QUEUED_REPORTS;
            match state.queued.back_mut() {
                Some(last) if full || last.same_edges(&report) => *last = report,
                _ => state.queued.push_back(report),
            }
        });
    }

    pub(super) fn update_extended(&self, extended: &ExtendedPadState) {
        self.shared.update(|state| {
            state.changed |= state.extended != *extended;
            state.extended.clone_from(extended);
        });
    }

    pub(super) fn take_feedback(&self) -> Vec<FeedbackMessage> {
        let mut state = self.shared.state();
        let mut feedback = std::mem::take(&mut state.feedback);
        feedback.extend(state.light.take(Instant::now()));
        feedback
    }

    pub(super) fn take_haptics(&self) -> Vec<GamepadHapticsFrame> {
        self.shared.state().haptics_frames.drain(..).collect()
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(connection) = self.shared.state().connection.take() {
            let _ = connection.shutdown(Shutdown::Both);
        }
        self.shared.wake.notify_all();
        // Ends the wait for a connection.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

fn serve(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        let result = stream.and_then(|stream| serve_connection(stream, shared));
        if let Err(error) = result
            && !shared.stop.load(Ordering::Acquire)
        {
            tracing::warn!(%error, slot = shared.slot, "virtual DualSense connection ended");
        }
    }
}

fn serve_connection(mut stream: TcpStream, shared: &Arc<Shared>) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    if !import(&mut stream, shared)? {
        return Ok(());
    }
    stream.set_read_timeout(None)?;

    shared.update(|state| {
        state.connection = stream.try_clone().ok();
        state.connected = true;
        state.reads.clear();
        state.replies.clear();
        state.audio.clear();
        state.audio_due = [None; 2];
    });
    // Drop may have looked for the connection just before it was stored.
    if shared.stop.load(Ordering::Acquire) {
        shared.state().connected = false;
        return Ok(());
    }
    let sender = std::thread::Builder::new()
        .name(format!("dualsense-{}-send", shared.slot))
        .spawn({
            let shared = shared.clone();
            let stream = stream.try_clone()?;
            move || send_replies(stream, &shared)
        });
    let result = match &sender {
        Ok(_) => read_requests(&mut stream, shared),
        Err(_) => Ok(()),
    };
    let _ = stream.shutdown(Shutdown::Both);
    shared.update(|state| {
        state.connection = None;
        state.connected = false;
    });
    if let Ok(sender) = sender {
        let _ = sender.join();
    }
    result
}

/// Answers the driver's request for this controller.
fn import(stream: &mut TcpStream, shared: &Shared) -> std::io::Result<bool> {
    let mut request = [0; 8];
    stream.read_exact(&mut request)?;
    if request[..4] != [USBIP_VERSION.to_be_bytes(), OP_REQ_IMPORT.to_be_bytes()].concat() {
        return Ok(false);
    }
    let mut wanted = [0; 32];
    stream.read_exact(&mut wanted)?;
    let mut bus_id = [0; 32];
    bus_id[..shared.bus_id.len()].copy_from_slice(shared.bus_id.as_bytes());

    let mut reply = Vec::with_capacity(320);
    reply.extend_from_slice(&USBIP_VERSION.to_be_bytes());
    reply.extend_from_slice(&OP_REP_IMPORT.to_be_bytes());
    if wanted != bus_id {
        reply.extend_from_slice(&1_u32.to_be_bytes());
        stream.write_all(&reply)?;
        return Ok(false);
    }
    reply.extend_from_slice(&0_u32.to_be_bytes());
    let mut path = [0; 256];
    let name = format!("/nanoctl/dualsense/{}", shared.bus_id);
    path[..name.len()].copy_from_slice(name.as_bytes());
    reply.extend_from_slice(&path);
    reply.extend_from_slice(&bus_id);
    for value in [1, u32::from(shared.slot) + 1, 2] {
        // Bus, device, full speed.
        reply.extend_from_slice(&value.to_be_bytes());
    }
    for value in [0x054c_u16, 0x0ce6, 0x0100] {
        reply.extend_from_slice(&value.to_be_bytes());
    }
    // Class, subclass, protocol, configuration, configurations, interfaces.
    reply.extend_from_slice(&[0, 0, 0, 1, 1, 4]);
    stream.write_all(&reply)?;
    Ok(true)
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

fn submit_reply(sequence: u32, status: i32, length: usize, frame: u32, packets: usize) -> Vec<u8> {
    let mut reply = Vec::with_capacity(HEADER_LEN + length + packets * ISO_LEN);
    for value in [
        RET_SUBMIT,
        sequence,
        0,
        0,
        0,
        status as u32,
        length as u32,
        frame,
        packets as u32,
        0,
        0,
        0,
    ] {
        reply.extend_from_slice(&value.to_be_bytes());
    }
    reply
}

fn read_requests(stream: &mut TcpStream, shared: &Shared) -> std::io::Result<()> {
    let invalid = |reason| std::io::Error::new(std::io::ErrorKind::InvalidData, reason);
    let mut header = [0; HEADER_LEN];
    let mut data = Vec::new();
    let mut packets = Vec::new();
    let mut asked = Vec::new();
    loop {
        match stream.read_exact(&mut header) {
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        }
        let sequence = word(&header, 4);
        match word(&header, 0) {
            CMD_SUBMIT => {}
            CMD_UNLINK => {
                shared.update(|state| cancel(state, sequence, word(&header, 20)));
                continue;
            }
            _ => return Err(invalid("unknown USB/IP command")),
        }
        let incoming = word(&header, 12) == 1;
        let endpoint = word(&header, 16);
        let length = word(&header, 24) as usize;
        // The driver sends -1 for transfers that are not isochronous.
        let count = (word(&header, 32) as i32).max(0) as usize;
        if length > MAX_TRANSFER || count > MAX_ISO_PACKETS {
            return Err(invalid("oversized USB/IP transfer"));
        }
        data.clear();
        if !incoming {
            data.resize(length, 0);
            stream.read_exact(&mut data)?;
        }
        packets.resize(count * ISO_LEN, 0);
        stream.read_exact(&mut packets)?;

        match (endpoint, incoming) {
            (EP_HID_IN, true) => shared.update(|state| state.reads.push_back((sequence, length))),
            (EP_HID_OUT, false) => {
                game_output(shared, &data);
                shared.update(|state| {
                    state
                        .replies
                        .push_back(submit_reply(sequence, 0, length, 0, 0));
                });
            }
            (EP_AUDIO_OUT, false) | (EP_AUDIO_IN, true) => {
                let mut waiting = false;
                shared.update(|state| {
                    if !incoming {
                        let State {
                            haptics,
                            haptics_frames,
                            ..
                        } = state;
                        for packet in packets.as_chunks::<ISO_LEN>().0 {
                            let start = (word(packet, 0) as usize).min(data.len());
                            let end = start.saturating_add(word(packet, 4) as usize);
                            let pcm = &data[start..end.min(data.len())];
                            haptics.push(shared.slot, pcm, haptics_frames);
                        }
                        waiting = !haptics_frames.is_empty();
                    }
                    queue_audio(state, shared.started, sequence, incoming, &mut packets);
                });
                if waiting {
                    shared.feedback_waiting();
                }
            }
            (0, _) => {
                let setup = &header[40..48];
                let answer = if setup[..4] == [0xa1, 0x01, 0x01, 0x01] {
                    // The current state, for games that poll instead of waiting.
                    Some(shared.state().input(shared.started.elapsed()).to_vec())
                } else {
                    control(setup, shared.slot)
                };
                // Shows how far a game got when it ignores the controller.
                if matches!(setup[..2], [0xa1, 0x01] | [0x21, 0x09]) {
                    let request = (setup[0], setup[3], setup[2]);
                    if !asked.contains(&request) {
                        asked.push(request);
                        tracing::info!(
                            slot = shared.slot,
                            write = setup[0] == 0x21,
                            kind = setup[3],
                            report = format_args!("{:#04x}", setup[2]),
                            answered = answer.is_some(),
                            "a program used a DualSense report"
                        );
                    }
                }
                // SET_REPORT carries the same data as the output endpoint.
                if header[40..42] == [0x21, 0x09] {
                    game_output(shared, &data);
                }
                let reply = match answer {
                    Some(mut answer) if incoming => {
                        answer.truncate(length);
                        let mut reply = submit_reply(sequence, 0, answer.len(), 0, 0);
                        reply.extend_from_slice(&answer);
                        reply
                    }
                    Some(_) => submit_reply(sequence, 0, length, 0, 0),
                    // Stall, as a controller does for a request it does not know.
                    None => submit_reply(sequence, -32, 0, 0, 0),
                };
                shared.update(|state| state.replies.push_back(reply));
            }
            _ => shared.update(|state| {
                state
                    .replies
                    .push_back(submit_reply(sequence, -32, 0, 0, 0));
            }),
        }
    }
}

fn game_output(shared: &Shared, data: &[u8]) {
    let mut state = shared.state();
    let changes = state.output.apply(shared.slot, data);
    if changes.is_empty() {
        return;
    }
    for change in changes {
        if matches!(change, FeedbackMessage::Led { .. }) {
            state.light.waiting = Some(change);
        } else {
            state.feedback.push(change);
        }
    }
    let excess = state.feedback.len().saturating_sub(MAX_QUEUED_FEEDBACK);
    state.feedback.drain(..excess);
    drop(state);
    shared.feedback_waiting();
}

/// Windows sends the next sound as soon as this one completes, so replying at
/// once would play it faster than real time. One packet is 1 ms.
fn queue_audio(
    state: &mut State,
    started: Instant,
    sequence: u32,
    incoming: bool,
    packets: &mut [u8],
) {
    let mut length = 0;
    for packet in packets.as_chunks_mut::<ISO_LEN>().0 {
        length += word(packet, 4) as usize;
        packet.copy_within(4..8, 8);
        packet[12..].fill(0);
    }
    let length = length.min(MAX_TRANSFER);
    let count = packets.len() / ISO_LEN;
    let last = &mut state.audio_due[usize::from(incoming)];
    let start = last.map_or_else(Instant::now, |due| due.max(Instant::now()));
    let due = start + Duration::from_millis(count as u64);
    *last = Some(due);
    let frame = start.saturating_duration_since(started).as_millis() as u32;
    let mut packet = submit_reply(sequence, 0, length, frame, count);
    if incoming {
        // The microphone is silent.
        packet.resize(HEADER_LEN + length, 0);
    }
    packet.extend_from_slice(packets);
    state.audio.push(AudioReply {
        due,
        sequence,
        packet,
    });
}

fn cancel(state: &mut State, sequence: u32, target: u32) {
    let waiting = state.reads.len() + state.audio.len();
    state.reads.retain(|(read, _)| *read != target);
    state.audio.retain(|reply| reply.sequence != target);
    let cancelled = state.reads.len() + state.audio.len() < waiting;
    let mut reply = vec![0; HEADER_LEN];
    reply[..4].copy_from_slice(&RET_UNLINK.to_be_bytes());
    reply[4..8].copy_from_slice(&sequence.to_be_bytes());
    // -ECONNRESET. Zero means the reply was already sent.
    let status: i32 = if cancelled { -104 } else { 0 };
    reply[20..24].copy_from_slice(&status.to_be_bytes());
    state.replies.push_back(reply);
}

fn control(setup: &[u8], slot: u8) -> Option<Vec<u8>> {
    let value = u16::from_le_bytes([setup[2], setup[3]]);
    let mut answer = match (setup[0], setup[1]) {
        (0x80 | 0x81, 0x06) => match (value >> 8, value & 0xff) {
            (0x01, _) => DEVICE_DESCRIPTOR.to_vec(),
            (0x02, _) => build_config_descriptor(),
            (0x03, 0) => vec![4, 0x03, 0x09, 0x04],
            (0x03, 1) => encode_usb_string_descriptor("Sony Interactive Entertainment"),
            (0x03, 2) => encode_usb_string_descriptor("DualSense Wireless Controller"),
            (0x22, _) => HID_REPORT_DESCRIPTOR.to_vec(),
            _ => return None,
        },
        (0xa1, 0x01) if value >> 8 == 3 => feature_report(value as u8, slot)?,
        // GET_STATUS and GET_INTERFACE.
        (0x80..=0x82, 0x00) => vec![0, 0],
        (0x81, 0x0a) => vec![0],
        (request, _) if request & 0x80 != 0 => return None,
        _ => Vec::new(),
    };
    answer.truncate(usize::from(u16::from_le_bytes([setup[6], setup[7]])));
    Some(answer)
}

/// The only thread that writes, so a report leaves as soon as it changes even
/// while the reader waits for the driver.
fn send_replies(mut stream: TcpStream, shared: &Shared) {
    let mut state = shared.state();
    while state.connected && !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let mut ready: Vec<Vec<u8>> = state.replies.drain(..).collect();
        let mut wait: Option<Duration> = None;
        state.audio.retain_mut(|reply| {
            if reply.due <= now {
                ready.push(std::mem::take(&mut reply.packet));
                return false;
            }
            let left = reply.due - now;
            wait = Some(wait.map_or(left, |wait| wait.min(left)));
            true
        });
        if !state.reads.is_empty() {
            let repeat = state.last_report.map_or(Duration::ZERO, |last| {
                REPORT_INTERVAL.saturating_sub(now - last)
            });
            if state.changed || !state.queued.is_empty() || repeat.is_zero() {
                ready.push(next_report(&mut state, shared.started, now));
            } else {
                wait = Some(wait.map_or(repeat, |wait| wait.min(repeat)));
            }
        }
        if ready.is_empty() {
            state = match wait {
                Some(wait) => shared
                    .wake
                    .wait_timeout(state, wait)
                    .map(|(state, _)| state)
                    .unwrap_or_else(|error| error.into_inner().0),
                None => shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner()),
            };
            continue;
        }
        drop(state);
        for reply in ready {
            if stream.write_all(&reply).is_err() {
                // Ends the reader too.
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        }
        state = shared.state();
    }
}

fn next_report(state: &mut State, started: Instant, now: Instant) -> Vec<u8> {
    let (sequence, length) = state.reads.pop_front().expect("a waiting read");
    if let Some(report) = state.queued.pop_front() {
        state.report = report;
    }
    state.changed = false;
    state.last_report = Some(now);
    state.counter = state.counter.wrapping_add(1);
    let input = state.input(now - started);
    let length = length.min(input.len());
    let mut reply = submit_reply(sequence, 0, length, 0, 0);
    reply.extend_from_slice(&input[..length]);
    reply
}

#[cfg(test)]
mod tests {
    use super::super::{Ds4Buttons, Report};
    use super::*;

    fn press(buttons: u16) -> PadReport {
        PadReport {
            state: Report(buttons, 0, 0, 0, 0, 0, 0),
            ds4: Some(Ds4Buttons::default()),
        }
    }

    /// The driver's side of the connection.
    struct Driver(TcpStream);

    impl Driver {
        fn attach(device: &Device) -> Self {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, device.port())).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [
                USBIP_VERSION.to_be_bytes(),
                OP_REQ_IMPORT.to_be_bytes(),
                [0; 2],
                [0; 2],
            ]
            .concat();
            request.extend_from_slice(device.bus_id().as_bytes());
            request.resize(40, 0);
            stream.write_all(&request).unwrap();
            let mut reply = [0; 320];
            stream.read_exact(&mut reply).unwrap();
            assert_eq!(reply[4..8], [0; 4]);
            Self(stream)
        }

        fn submit(&mut self, sequence: u32, endpoint: u32, incoming: bool, length: usize) {
            self.send(sequence, endpoint, incoming, length, -1, &[0; 8]);
        }

        fn send(
            &mut self,
            sequence: u32,
            endpoint: u32,
            incoming: bool,
            length: usize,
            packets: i32,
            setup: &[u8; 8],
        ) {
            let mut request = Vec::new();
            for value in [
                CMD_SUBMIT,
                sequence,
                0,
                u32::from(incoming),
                endpoint,
                0,
                length as u32,
                0,
                packets as u32,
                0,
            ] {
                request.extend_from_slice(&value.to_be_bytes());
            }
            request.extend_from_slice(setup);
            self.0.write_all(&request).unwrap();
        }

        fn reply(&mut self) -> [u32; 12] {
            let mut header = [0; HEADER_LEN];
            self.0.read_exact(&mut header).unwrap();
            std::array::from_fn(|index| word(&header, index * 4))
        }

        fn input(&mut self, sequence: u32) -> [u8; 64] {
            self.submit(sequence, EP_HID_IN, true, 64);
            assert_eq!(self.reply()[1], sequence);
            let mut report = [0; 64];
            self.0.read_exact(&mut report).unwrap();
            report
        }
    }

    #[test]
    fn descriptors_have_the_lengths_they_state() {
        let config = build_config_descriptor();
        assert_eq!(
            usize::from(u16::from_le_bytes([config[2], config[3]])),
            config.len()
        );
        let mut at = 0;
        while at < config.len() {
            at += usize::from(config[at]);
        }
        assert_eq!(at, config.len());
    }

    /// Games can ignore a controller that does not answer like the real one.
    #[test]
    fn it_identifies_itself_as_a_real_dualsense() {
        assert_eq!(HID_REPORT_DESCRIPTOR.len(), 273);
        let ask = |id: u8| control(&[0xa1, 1, id, 3, 3, 0, 64, 0], 1);
        for (id, length) in [(0x05, 41), (0x09, 20), (0x20, 64), (0x22, 64), (0xf5, 4)] {
            let answer = ask(id).unwrap();
            assert_eq!((answer[0], answer.len()), (id, length));
        }
        assert_eq!(ask(0x09).unwrap()[7..10], [0x08, 0x25, 0]);
        assert_ne!(ask(0x09), control(&[0xa1, 1, 9, 3, 3, 0, 64, 0], 0));
        assert_eq!(ask(0x77), None);
    }

    #[test]
    fn a_quick_tap_reaches_windows_as_a_press_and_a_release() {
        let device = Device::start(0, None).unwrap();
        let mut driver = Driver::attach(&device);
        assert_eq!(driver.input(1)[8], 8);
        device.update(press(0x1000));
        device.update(press(0));
        assert_eq!(driver.input(2)[8], 0x28);
        assert_eq!(driver.input(3)[8], 8);
    }

    #[test]
    fn motion_and_touch_reach_the_game_and_its_lights_come_back() {
        let device = Device::start(0, None).unwrap();
        let mut driver = Driver::attach(&device);
        device.update_extended(&ExtendedPadState {
            touches: [None, Some((u16::MAX, u16::MAX))],
            gyro: Some((0, 90_f32.to_radians(), 0.0, 0.0)),
            accel: Some((0, 0.0, 1.0, 0.0)),
            battery: Some((BatteryState::Charging, 80)),
            ..Default::default()
        });
        let input = driver.input(1);
        assert_eq!(i16::from_le_bytes([input[16], input[17]]), 90 * 16);
        assert_eq!(i16::from_le_bytes([input[24], input[25]]), 8192);
        assert_eq!(input[33] & 0x80, 0x80);
        // The far corner of a 1920 by 1080 touchpad.
        assert_eq!(input[37] & 0x80, 0);
        assert_eq!(input[38..41], [0x7f, 0x77, 0x43]);
        assert_eq!(input[53], 0x18);

        let mut report = [0; 48];
        report[0] = 0x02;
        report[2] = 0x04;
        report[45..].copy_from_slice(&[1, 2, 3]);
        driver.submit(2, EP_HID_OUT, false, report.len());
        driver.0.write_all(&report).unwrap();
        assert_eq!(driver.reply()[1], 2);
        assert_eq!(
            device.take_feedback(),
            [FeedbackMessage::Led {
                slot: 0,
                red: 1,
                green: 2,
                blue: 3
            }]
        );
    }

    #[test]
    fn a_change_answers_a_waiting_read_without_other_traffic() {
        let device = Device::start(0, None).unwrap();
        let mut driver = Driver::attach(&device);
        for sequence in 1..50 {
            driver.input(sequence);
            driver.submit(1000 + sequence, EP_HID_IN, true, 64);
            let sent = Instant::now();
            device.update(press(if sequence % 2 == 0 { 0 } else { 0x1000 }));
            driver.reply();
            let mut report = [0; 64];
            driver.0.read_exact(&mut report).unwrap();
            assert_eq!(report[8] & 0x20 != 0, sequence % 2 != 0);
            // Loose, for a busy test machine.
            assert!(sent.elapsed() < Duration::from_millis(100));
        }
    }

    #[test]
    fn audio_plays_in_real_time_and_becomes_haptics() {
        let device = Device::start(0, None).unwrap();
        let mut driver = Driver::attach(&device);
        // 200 ms in transfers of 10 ms, with 3 waiting as Windows keeps them.
        let transfer = |driver: &mut Driver, sequence| {
            driver.send(sequence, EP_AUDIO_OUT, false, 3840, 10, &[0; 8]);
            let mut data = Vec::new();
            for _ in 0..480 {
                for sample in [9000_i16, 9000, 16000, -16000] {
                    data.extend_from_slice(&sample.to_le_bytes());
                }
            }
            for packet in 0..10_u32 {
                for value in [packet * 384, 384, 0, 0] {
                    data.extend_from_slice(&value.to_be_bytes());
                }
            }
            driver.0.write_all(&data).unwrap();
        };
        let started = Instant::now();
        for sequence in 1..=3 {
            transfer(&mut driver, sequence);
        }
        for sequence in 1..=20 {
            let reply = driver.reply();
            assert_eq!((reply[1], reply[6], reply[8]), (sequence, 3840, 10));
            let mut packets = [0; 160];
            driver.0.read_exact(&mut packets).unwrap();
            assert_eq!(word(&packets, 8), 384);
            if sequence <= 17 {
                transfer(&mut driver, sequence + 3);
            }
        }
        assert!(started.elapsed() >= Duration::from_millis(199));
        let frames = device.take_haptics();
        assert_eq!(frames.len(), 20);
        assert_eq!(frames[19].samples[..2], [63, -62_i8 as u8]);
    }

    #[test]
    fn a_cancelled_read_gets_no_report() {
        let device = Device::start(0, None).unwrap();
        let mut driver = Driver::attach(&device);
        driver.input(1);
        driver.submit(2, EP_HID_IN, true, 64);
        let mut unlink = [0; HEADER_LEN];
        unlink[..4].copy_from_slice(&CMD_UNLINK.to_be_bytes());
        unlink[4..8].copy_from_slice(&3_u32.to_be_bytes());
        unlink[20..24].copy_from_slice(&2_u32.to_be_bytes());
        driver.0.write_all(&unlink).unwrap();
        let mut reply = driver.reply();
        // The read can also finish just before the cancel arrives.
        let expected = if reply[0] == RET_SUBMIT {
            driver.0.read_exact(&mut [0; 64]).unwrap();
            reply = driver.reply();
            0
        } else {
            -104
        };
        assert_eq!((reply[0], reply[1]), (RET_UNLINK, 3));
        assert_eq!(reply[5] as i32, expected);
        driver.input(4);
    }

    #[test]
    fn a_fast_fade_sends_the_newest_colour_without_a_backlog() {
        let colour = |red| FeedbackMessage::Led {
            slot: 0,
            red,
            green: 0,
            blue: 0,
        };
        let start = Instant::now();
        let mut light = Light::default();
        let mut sent = Vec::new();
        // One change per millisecond for 200 ms, then the game stops.
        for ms in 0..=250_u8 {
            if ms < 200 {
                light.waiting = Some(colour(ms));
            }
            sent.extend(light.take(start + Duration::from_millis(ms.into())));
        }
        assert!(sent.len() <= 8, "{} colours", sent.len());
        assert_eq!(sent.first(), Some(&colour(0)));
        assert_eq!(sent.last(), Some(&colour(199)));
    }

    #[test]
    fn only_changes_from_the_game_are_sent() {
        let mut output = Output::default();
        let mut report = [0; 48];
        report[0] = 0x02;
        report[1] = 0x01 | 0x04;
        report[2] = 0x04;
        report[3..5].copy_from_slice(&[0x40, 0x80]);
        report[11] = 0x25;
        report[45] = 9;
        assert_eq!(output.apply(0, &report).len(), 3);
        assert!(output.apply(0, &report).is_empty());

        // The left trigger alone must not reset the right one, and a report
        // without the rumble flag stops the motors.
        report[1] = 0x08;
        report[11] = 0;
        report[22] = 0x21;
        let changes = output.apply(0, &report);
        let mut payload = vec![0; 22];
        payload[0] = 0x25;
        payload[11] = 0x21;
        assert_eq!(
            changes,
            [
                FeedbackMessage::Rumble {
                    slot: 0,
                    low_frequency: 0,
                    high_frequency: 0,
                    duration_ms: 0
                },
                FeedbackMessage::AdaptiveTriggers { slot: 0, payload },
            ]
        );
    }
}
