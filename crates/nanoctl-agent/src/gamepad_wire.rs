pub const GAMEPAD_ARRIVAL_KIND: u8 = 15;
pub const GAMEPAD_TOUCH_KIND: u8 = 16;
pub const GAMEPAD_MOTION_KIND: u8 = 17;
pub const GAMEPAD_BATTERY_KIND: u8 = 18;
pub const GAMEPAD_FEEDBACK_KIND: u8 = 19;
pub const GAMEPAD_FEEDBACK_MAX_PAYLOAD: usize = 64;

#[cfg(test)]
pub const CAPABILITY_RUMBLE: u16 = 0x0001;
#[cfg(test)]
pub const CAPABILITY_TRIGGER_RUMBLE: u16 = 0x0002;
pub const CAPABILITY_TOUCHPAD: u16 = 0x0004;
pub const CAPABILITY_GYRO: u16 = 0x0008;
pub const CAPABILITY_ACCEL: u16 = 0x0010;
#[cfg(test)]
pub const CAPABILITY_RGB_LED: u16 = 0x0020;
pub const CAPABILITY_BATTERY: u16 = 0x0040;
#[cfg(test)]
pub const CAPABILITY_ADAPTIVE_TRIGGERS: u16 = 0x0080;
pub const CAPABILITY_HD_HAPTICS: u16 = 0x0100;
#[cfg(test)]
pub const CAPABILITY_SPEAKER: u16 = 0x0200;

pub const GAMEPAD_HAPTICS_HEADER_LEN: usize = 8;
pub const GAMEPAD_HAPTICS_MAX_SAMPLES_BYTES: usize = 1024;
pub const HAPTICS_FLAG_PCM16_LE: u8 = 0x01;
pub const HAPTICS_FLAG_SPEAKER_AUDIO: u8 = 0x02;
pub const HAPTICS_FLAGS_MASK: u8 = HAPTICS_FLAG_PCM16_LE | HAPTICS_FLAG_SPEAKER_AUDIO;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
pub enum ControllerKind {
    Generic,
    Xbox360,
    DualShock4,
    DualSense,
    Nintendo,
}

impl ControllerKind {
    #[cfg(test)]
    fn encode(self) -> u8 {
        match self {
            Self::Generic => 0,
            Self::Xbox360 => 1,
            Self::DualShock4 => 2,
            Self::DualSense => 3,
            Self::Nintendo => 4,
        }
    }

    fn decode(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Generic,
            1 => Self::Xbox360,
            2 => Self::DualShock4,
            3 => Self::DualSense,
            4 => Self::Nintendo,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
pub enum EmulationMode {
    Auto,
    Xbox360,
    DualShock4,
    DualSense,
}

impl EmulationMode {
    #[cfg(test)]
    fn encode(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Xbox360 => 1,
            Self::DualShock4 => 2,
            Self::DualSense => 3,
        }
    }

    fn decode(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Auto,
            1 => Self::Xbox360,
            2 => Self::DualShock4,
            3 => Self::DualSense,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
pub enum TouchEvent {
    Down,
    Move,
    Up,
}

impl TouchEvent {
    #[cfg(test)]
    fn encode(self) -> u8 {
        match self {
            Self::Down => 0,
            Self::Move => 1,
            Self::Up => 2,
        }
    }

    fn decode(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Down,
            1 => Self::Move,
            2 => Self::Up,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
pub enum SensorKind {
    Gyro,
    Accel,
}

impl SensorKind {
    fn encode(self) -> u8 {
        match self {
            Self::Gyro => 0,
            Self::Accel => 1,
        }
    }

    fn decode(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Gyro,
            1 => Self::Accel,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
pub enum BatteryState {
    Unknown,
    Discharging,
    Charging,
    Full,
    Wired,
}

impl BatteryState {
    #[cfg(test)]
    fn encode(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Discharging => 1,
            Self::Charging => 2,
            Self::Full => 3,
            Self::Wired => 4,
        }
    }

    fn decode(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Unknown,
            1 => Self::Discharging,
            2 => Self::Charging,
            3 => Self::Full,
            4 => Self::Wired,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub enum InputMessage {
    Arrival {
        slot: u8,
        controller_kind: ControllerKind,
        emulation: EmulationMode,
        capabilities: u16,
    },
    Touch {
        slot: u8,
        pointer: u8,
        event: TouchEvent,
        x: u16,
        y: u16,
    },
    Motion {
        slot: u8,
        sensor: SensorKind,
        timestamp_us: u32,
        x: f32,
        y: f32,
        z: f32,
    },
    Battery {
        slot: u8,
        state: BatteryState,
        percent: u8,
    },
}

// A Mac host can't make a virtual PlayStation controller, which is what sends lights and triggers.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedbackMessage {
    Rumble {
        slot: u8,
        low_frequency: u16,
        high_frequency: u16,
        duration_ms: u16,
    },
    TriggerRumble {
        slot: u8,
        left: u16,
        right: u16,
    },
    Led {
        slot: u8,
        red: u8,
        green: u8,
        blue: u8,
    },
    SensorRate {
        slot: u8,
        sensor: SensorKind,
        rate_hz: u16,
    },
    AdaptiveTriggers {
        slot: u8,
        payload: Vec<u8>,
    },
    /// What a newer host might send. Only the shared test messages have one.
    #[cfg(test)]
    Unknown {
        tag: u8,
        slot: u8,
        payload: Vec<u8>,
    },
}

/// Stereo PCM audio-haptics or controller-speaker frame carried in UDP
/// `PacketKind::GamepadHaptics` (`0x26`) datagrams.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GamepadHapticsFrame {
    pub slot: u8,
    pub sequence: u32,
    pub sample_rate_hz: u16,
    pub flags: u8,
    pub samples: Vec<u8>,
}

pub fn encode_haptics_frame_into(
    frame: &GamepadHapticsFrame,
    out: &mut Vec<u8>,
) -> Result<(), &'static str> {
    let bytes_per_stereo_frame = if frame.flags & HAPTICS_FLAG_PCM16_LE != 0 {
        4
    } else {
        2
    };
    if !valid_slot(frame.slot)
        || frame.sample_rate_hz == 0
        || frame.flags & !HAPTICS_FLAGS_MASK != 0
        || frame.samples.is_empty()
        || frame.samples.len() > GAMEPAD_HAPTICS_MAX_SAMPLES_BYTES
        || !frame.samples.len().is_multiple_of(bytes_per_stereo_frame)
    {
        return Err("invalid gamepad haptics frame");
    }
    out.reserve(GAMEPAD_HAPTICS_HEADER_LEN + frame.samples.len());
    out.push(frame.slot);
    out.extend_from_slice(&frame.sequence.to_le_bytes());
    out.extend_from_slice(&frame.sample_rate_hz.to_le_bytes());
    out.push(frame.flags);
    out.extend_from_slice(&frame.samples);
    Ok(())
}

#[cfg(test)]
pub fn encode_haptics_frame(frame: &GamepadHapticsFrame) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    encode_haptics_frame_into(frame, &mut out)?;
    Ok(out)
}

#[cfg(test)]
pub fn parse_haptics_frame(data: &[u8]) -> Result<GamepadHapticsFrame, &'static str> {
    if data.len() <= GAMEPAD_HAPTICS_HEADER_LEN {
        return Err("truncated gamepad haptics frame");
    }
    let slot = data[0];
    let sequence = u32_at(data, 1);
    let sample_rate_hz = u16_at(data, 5);
    let flags = data[7];
    let samples = &data[GAMEPAD_HAPTICS_HEADER_LEN..];
    let bytes_per_stereo_frame = if flags & HAPTICS_FLAG_PCM16_LE != 0 {
        4
    } else {
        2
    };
    if !valid_slot(slot)
        || sample_rate_hz == 0
        || flags & !HAPTICS_FLAGS_MASK != 0
        || samples.len() > GAMEPAD_HAPTICS_MAX_SAMPLES_BYTES
        || !samples.len().is_multiple_of(bytes_per_stereo_frame)
    {
        return Err("invalid gamepad haptics frame");
    }
    Ok(GamepadHapticsFrame {
        slot,
        sequence,
        sample_rate_hz,
        flags,
        samples: samples.to_vec(),
    })
}

fn valid_slot(slot: u8) -> bool {
    slot <= 3
}

pub fn transient_feedback_lane(message: &FeedbackMessage) -> Option<usize> {
    let (slot, family) = match message {
        FeedbackMessage::Rumble { slot, .. } => (*slot, 0),
        FeedbackMessage::TriggerRumble { slot, .. } => (*slot, 1),
        _ => return None,
    };
    valid_slot(slot).then_some(usize::from(slot) * 2 + family)
}

fn valid_battery_percent(percent: u8) -> bool {
    percent <= 100 || percent == 255
}

#[cfg(test)]
pub fn encode_input(message: &InputMessage) -> Result<Vec<u8>, &'static str> {
    match *message {
        InputMessage::Arrival {
            slot,
            controller_kind,
            emulation,
            capabilities,
        } => {
            if !valid_slot(slot) {
                return Err("invalid gamepad arrival slot");
            }
            Ok(vec![
                GAMEPAD_ARRIVAL_KIND,
                slot,
                controller_kind.encode(),
                emulation.encode(),
                (capabilities & 0xff) as u8,
                (capabilities >> 8) as u8,
            ])
        }
        InputMessage::Touch {
            slot,
            pointer,
            event,
            x,
            y,
        } => {
            if !valid_slot(slot) || pointer > 1 {
                return Err("invalid gamepad touch slot or pointer");
            }
            Ok(vec![
                GAMEPAD_TOUCH_KIND,
                slot,
                pointer,
                event.encode(),
                (x & 0xff) as u8,
                (x >> 8) as u8,
                (y & 0xff) as u8,
                (y >> 8) as u8,
            ])
        }
        InputMessage::Motion {
            slot,
            sensor,
            timestamp_us,
            x,
            y,
            z,
        } => {
            if !valid_slot(slot) || ![x, y, z].into_iter().all(|value| value.is_finite()) {
                return Err("invalid gamepad motion sample");
            }
            let mut out = vec![GAMEPAD_MOTION_KIND, slot, sensor.encode()];
            out.extend_from_slice(&timestamp_us.to_le_bytes());
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
            out.extend_from_slice(&z.to_le_bytes());
            Ok(out)
        }
        InputMessage::Battery {
            slot,
            state,
            percent,
        } => {
            if !valid_slot(slot) || !valid_battery_percent(percent) {
                return Err("invalid gamepad battery report");
            }
            Ok(vec![GAMEPAD_BATTERY_KIND, slot, state.encode(), percent])
        }
    }
}

fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

fn f32_at(data: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

pub fn parse_input(data: &[u8]) -> Result<InputMessage, &'static str> {
    let Some((&kind, rest)) = data.split_first() else {
        return Err("truncated extended gamepad input");
    };
    let slot = *rest.first().ok_or("truncated extended gamepad slot")?;
    if !valid_slot(slot) {
        return Err("invalid extended gamepad slot");
    }
    match kind {
        GAMEPAD_ARRIVAL_KIND => {
            if data.len() != 6 {
                return Err("invalid gamepad arrival length");
            }
            Ok(InputMessage::Arrival {
                slot,
                controller_kind: ControllerKind::decode(data[2])
                    .ok_or("invalid controller kind")?,
                emulation: EmulationMode::decode(data[3]).ok_or("invalid emulation mode")?,
                capabilities: u16_at(data, 4),
            })
        }
        GAMEPAD_TOUCH_KIND => {
            if data.len() != 8 || data[2] > 1 {
                return Err("invalid gamepad touch report");
            }
            Ok(InputMessage::Touch {
                slot,
                pointer: data[2],
                event: TouchEvent::decode(data[3]).ok_or("invalid touch event")?,
                x: u16_at(data, 4),
                y: u16_at(data, 6),
            })
        }
        GAMEPAD_MOTION_KIND => {
            if data.len() != 19 {
                return Err("invalid gamepad motion length");
            }
            Ok(InputMessage::Motion {
                slot,
                sensor: SensorKind::decode(data[2]).ok_or("invalid motion sensor")?,
                timestamp_us: u32_at(data, 3),
                x: f32_at(data, 7),
                y: f32_at(data, 11),
                z: f32_at(data, 15),
            })
        }
        GAMEPAD_BATTERY_KIND => {
            if data.len() != 4 || !valid_battery_percent(data[3]) {
                return Err("invalid gamepad battery report");
            }
            Ok(InputMessage::Battery {
                slot,
                state: BatteryState::decode(data[2]).ok_or("invalid battery state")?,
                percent: data[3],
            })
        }
        _ => Err("unknown extended gamepad input kind"),
    }
}

/// Appends a feedback message to an existing buffer without a temporary payload.
pub fn encode_feedback_into(
    message: &FeedbackMessage,
    out: &mut Vec<u8>,
) -> Result<(), &'static str> {
    let (tag, slot, payload_len) = match message {
        FeedbackMessage::Rumble { slot, .. } => (1, *slot, 6),
        FeedbackMessage::TriggerRumble { slot, .. } => (2, *slot, 4),
        FeedbackMessage::Led { slot, .. } => (3, *slot, 3),
        FeedbackMessage::SensorRate { slot, .. } => (4, *slot, 3),
        FeedbackMessage::AdaptiveTriggers { slot, payload } => {
            if payload.is_empty() || payload.len() > 22 {
                return Err("invalid adaptive trigger payload");
            }
            (5, *slot, payload.len())
        }
        #[cfg(test)]
        FeedbackMessage::Unknown { tag, slot, payload } => {
            if *tag < 6 {
                return Err("invalid unknown feedback tag");
            }
            (*tag, *slot, payload.len())
        }
    };
    if !valid_slot(slot) || payload_len > GAMEPAD_FEEDBACK_MAX_PAYLOAD {
        return Err("invalid gamepad feedback message");
    }
    out.reserve(4 + payload_len);
    out.extend_from_slice(&[GAMEPAD_FEEDBACK_KIND, tag, slot, payload_len as u8]);
    match message {
        FeedbackMessage::Rumble {
            low_frequency,
            high_frequency,
            duration_ms,
            ..
        } => {
            out.extend_from_slice(&low_frequency.to_le_bytes());
            out.extend_from_slice(&high_frequency.to_le_bytes());
            out.extend_from_slice(&duration_ms.to_le_bytes());
        }
        FeedbackMessage::TriggerRumble { left, right, .. } => {
            out.extend_from_slice(&left.to_le_bytes());
            out.extend_from_slice(&right.to_le_bytes());
        }
        FeedbackMessage::Led {
            red, green, blue, ..
        } => out.extend_from_slice(&[*red, *green, *blue]),
        FeedbackMessage::SensorRate {
            sensor, rate_hz, ..
        } => {
            out.push(sensor.encode());
            out.extend_from_slice(&rate_hz.to_le_bytes());
        }
        FeedbackMessage::AdaptiveTriggers { payload, .. } => out.extend_from_slice(payload),
        #[cfg(test)]
        FeedbackMessage::Unknown { payload, .. } => out.extend_from_slice(payload),
    }
    Ok(())
}

pub fn encode_feedback(message: &FeedbackMessage) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    encode_feedback_into(message, &mut out)?;
    Ok(out)
}

#[cfg(test)]
pub fn parse_feedback(data: &[u8]) -> Result<FeedbackMessage, &'static str> {
    if data.len() < 4 || data[0] != GAMEPAD_FEEDBACK_KIND {
        return Err("invalid gamepad feedback header");
    }
    let tag = data[1];
    let slot = data[2];
    let len = usize::from(data[3]);
    if !valid_slot(slot) || len > GAMEPAD_FEEDBACK_MAX_PAYLOAD || data.len() != 4 + len {
        return Err("invalid gamepad feedback length");
    }
    let payload = &data[4..];
    match tag {
        1 => {
            if len != 6 {
                return Err("invalid rumble feedback length");
            }
            Ok(FeedbackMessage::Rumble {
                slot,
                low_frequency: u16_at(payload, 0),
                high_frequency: u16_at(payload, 2),
                duration_ms: u16_at(payload, 4),
            })
        }
        2 => {
            if len != 4 {
                return Err("invalid trigger rumble feedback length");
            }
            Ok(FeedbackMessage::TriggerRumble {
                slot,
                left: u16_at(payload, 0),
                right: u16_at(payload, 2),
            })
        }
        3 => {
            if len != 3 {
                return Err("invalid LED feedback length");
            }
            Ok(FeedbackMessage::Led {
                slot,
                red: payload[0],
                green: payload[1],
                blue: payload[2],
            })
        }
        4 => {
            if len != 3 {
                return Err("invalid sensor-rate feedback length");
            }
            Ok(FeedbackMessage::SensorRate {
                slot,
                sensor: SensorKind::decode(payload[0]).ok_or("invalid feedback sensor")?,
                rate_hz: u16_at(payload, 1),
            })
        }
        5 => {
            if !(1..=22).contains(&len) {
                return Err("invalid adaptive trigger feedback length");
            }
            Ok(FeedbackMessage::AdaptiveTriggers {
                slot,
                payload: payload.to_vec(),
            })
        }
        6..=255 => Ok(FeedbackMessage::Unknown {
            tag,
            slot,
            payload: payload.to_vec(),
        }),
        0 => Err("invalid gamepad feedback tag"),
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::Value;

    use super::*;

    const VECTORS: &str = include_str!("../../../fixtures/gamepad-extended-vectors.json");

    #[derive(Deserialize)]
    struct VectorFile {
        inputs: Value,
        feedback: Value,
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
            .collect()
    }

    fn controller_kind(value: &str) -> ControllerKind {
        match value {
            "generic" => ControllerKind::Generic,
            "xbox360" => ControllerKind::Xbox360,
            "dualShock4" => ControllerKind::DualShock4,
            "dualSense" => ControllerKind::DualSense,
            "nintendo" => ControllerKind::Nintendo,
            _ => unreachable!(),
        }
    }

    fn input_value(value: &Value) -> InputMessage {
        match value["type"].as_str().unwrap() {
            "gamepad-arrival" => InputMessage::Arrival {
                slot: value["slot"].as_u64().unwrap() as u8,
                controller_kind: controller_kind(value["controllerKind"].as_str().unwrap()),
                emulation: match value["emulation"].as_str().unwrap() {
                    "auto" => EmulationMode::Auto,
                    "xbox360" => EmulationMode::Xbox360,
                    "dualShock4" => EmulationMode::DualShock4,
                    "dualSense" => EmulationMode::DualSense,
                    _ => unreachable!(),
                },
                capabilities: value["capabilities"].as_u64().unwrap() as u16,
            },
            "gamepad-touch" => InputMessage::Touch {
                slot: value["slot"].as_u64().unwrap() as u8,
                pointer: value["pointer"].as_u64().unwrap() as u8,
                event: match value["event"].as_str().unwrap() {
                    "down" => TouchEvent::Down,
                    "move" => TouchEvent::Move,
                    "up" => TouchEvent::Up,
                    _ => unreachable!(),
                },
                x: value["x"].as_u64().unwrap() as u16,
                y: value["y"].as_u64().unwrap() as u16,
            },
            "gamepad-motion" => InputMessage::Motion {
                slot: value["slot"].as_u64().unwrap() as u8,
                sensor: match value["sensor"].as_str().unwrap() {
                    "gyro" => SensorKind::Gyro,
                    "accel" => SensorKind::Accel,
                    _ => unreachable!(),
                },
                timestamp_us: value["timestampUs"].as_u64().unwrap() as u32,
                x: value["x"].as_f64().unwrap() as f32,
                y: value["y"].as_f64().unwrap() as f32,
                z: value["z"].as_f64().unwrap() as f32,
            },
            "gamepad-battery" => InputMessage::Battery {
                slot: value["slot"].as_u64().unwrap() as u8,
                state: match value["state"].as_str().unwrap() {
                    "unknown" => BatteryState::Unknown,
                    "discharging" => BatteryState::Discharging,
                    "charging" => BatteryState::Charging,
                    "full" => BatteryState::Full,
                    "wired" => BatteryState::Wired,
                    _ => unreachable!(),
                },
                percent: value["percent"].as_u64().unwrap() as u8,
            },
            _ => unreachable!(),
        }
    }

    fn feedback_value(value: &Value) -> FeedbackMessage {
        let slot = value["slot"].as_u64().unwrap() as u8;
        match value["type"].as_str().unwrap() {
            "gamepad-rumble" => FeedbackMessage::Rumble {
                slot,
                low_frequency: value["lowFrequency"].as_u64().unwrap() as u16,
                high_frequency: value["highFrequency"].as_u64().unwrap() as u16,
                duration_ms: value["durationMs"].as_u64().unwrap() as u16,
            },
            "gamepad-trigger-rumble" => FeedbackMessage::TriggerRumble {
                slot,
                left: value["left"].as_u64().unwrap() as u16,
                right: value["right"].as_u64().unwrap() as u16,
            },
            "gamepad-led" => FeedbackMessage::Led {
                slot,
                red: value["red"].as_u64().unwrap() as u8,
                green: value["green"].as_u64().unwrap() as u8,
                blue: value["blue"].as_u64().unwrap() as u8,
            },
            "gamepad-sensor-rate" => FeedbackMessage::SensorRate {
                slot,
                sensor: match value["sensor"].as_str().unwrap() {
                    "gyro" => SensorKind::Gyro,
                    "accel" => SensorKind::Accel,
                    _ => unreachable!(),
                },
                rate_hz: value["rateHz"].as_u64().unwrap() as u16,
            },
            "gamepad-adaptive-triggers" => FeedbackMessage::AdaptiveTriggers {
                slot,
                payload: hex_bytes(value["payloadHex"].as_str().unwrap()),
            },
            "gamepad-unknown-feedback" => FeedbackMessage::Unknown {
                tag: value["tag"].as_u64().unwrap() as u8,
                slot,
                payload: hex_bytes(value["payloadHex"].as_str().unwrap()),
            },
            _ => unreachable!(),
        }
    }

    #[test]
    fn golden_input_vectors_round_trip() {
        assert_eq!(
            125,
            CAPABILITY_RUMBLE
                | CAPABILITY_TOUCHPAD
                | CAPABILITY_GYRO
                | CAPABILITY_ACCEL
                | CAPABILITY_RGB_LED
                | CAPABILITY_BATTERY
        );
        assert_eq!(
            0x82,
            CAPABILITY_TRIGGER_RUMBLE | CAPABILITY_ADAPTIVE_TRIGGERS
        );
        let vectors: VectorFile = serde_json::from_str(VECTORS).unwrap();
        for (_, vector) in vectors.inputs.as_object().unwrap() {
            let bytes = hex_bytes(vector["hex"].as_str().unwrap());
            let message = input_value(&vector["value"]);
            assert_eq!(encode_input(&message).unwrap(), bytes);
            assert_eq!(parse_input(&bytes).unwrap(), message);
        }
    }

    #[test]
    fn golden_feedback_vectors_round_trip() {
        let vectors: VectorFile = serde_json::from_str(VECTORS).unwrap();
        for (_, vector) in vectors.feedback.as_object().unwrap() {
            let bytes = hex_bytes(vector["hex"].as_str().unwrap());
            let message = feedback_value(&vector["value"]);
            assert_eq!(encode_feedback(&message).unwrap(), bytes);
            assert_eq!(parse_feedback(&bytes).unwrap(), message);
        }
    }

    #[test]
    fn transient_feedback_lanes_cover_only_absolute_haptics() {
        let rumble = FeedbackMessage::Rumble {
            slot: 2,
            low_frequency: 1,
            high_frequency: 2,
            duration_ms: 0,
        };
        let trigger = FeedbackMessage::TriggerRumble {
            slot: 2,
            left: 1,
            right: 2,
        };
        assert_eq!(transient_feedback_lane(&rumble), Some(4));
        assert_eq!(transient_feedback_lane(&trigger), Some(5));
        for message in [
            FeedbackMessage::Led {
                slot: 2,
                red: 1,
                green: 2,
                blue: 3,
            },
            FeedbackMessage::SensorRate {
                slot: 2,
                sensor: SensorKind::Gyro,
                rate_hz: 100,
            },
            FeedbackMessage::AdaptiveTriggers {
                slot: 2,
                payload: vec![1],
            },
            FeedbackMessage::Unknown {
                tag: 99,
                slot: 2,
                payload: vec![1],
            },
            FeedbackMessage::Rumble {
                slot: 4,
                low_frequency: 1,
                high_frequency: 2,
                duration_ms: 0,
            },
        ] {
            assert_eq!(transient_feedback_lane(&message), None);
        }
    }

    #[test]
    fn rejects_malformed_messages() {
        assert!(parse_input(&[GAMEPAD_ARRIVAL_KIND, 4, 3, 2, 0, 0]).is_err());
        assert!(parse_input(&[GAMEPAD_TOUCH_KIND, 0, 2, 1, 0, 0, 0, 0]).is_err());
        assert!(parse_input(&[GAMEPAD_BATTERY_KIND, 0, 2, 101]).is_err());
        assert!(parse_feedback(&[GAMEPAD_FEEDBACK_KIND, 1, 0, 5, 0, 0, 0, 0, 0]).is_err());
        assert!(parse_feedback(&[GAMEPAD_FEEDBACK_KIND, 5, 0, 0]).is_err());
        assert!(
            encode_feedback(&FeedbackMessage::AdaptiveTriggers {
                slot: 0,
                payload: Vec::new(),
            })
            .is_err()
        );
    }

    #[test]
    fn dualsense_emulation_and_haptics_frame_round_trip() {
        let arrival = InputMessage::Arrival {
            slot: 0,
            controller_kind: ControllerKind::DualSense,
            emulation: EmulationMode::DualSense,
            capabilities: CAPABILITY_RUMBLE
                | CAPABILITY_TOUCHPAD
                | CAPABILITY_GYRO
                | CAPABILITY_ACCEL
                | CAPABILITY_RGB_LED
                | CAPABILITY_BATTERY
                | CAPABILITY_ADAPTIVE_TRIGGERS
                | CAPABILITY_HD_HAPTICS
                | CAPABILITY_SPEAKER,
        };
        let encoded = encode_input(&arrival).unwrap();
        assert_eq!(encoded, vec![15, 0, 3, 3, 0xfd, 0x03]);
        assert_eq!(parse_input(&encoded).unwrap(), arrival);

        let frame = GamepadHapticsFrame {
            slot: 1,
            sequence: 42,
            sample_rate_hz: 3000,
            flags: 0,
            samples: vec![0x10, 0xf0, 0x20, 0xe0, 0x30, 0xd0],
        };
        let wire = encode_haptics_frame(&frame).unwrap();
        assert_eq!(wire.len(), GAMEPAD_HAPTICS_HEADER_LEN + 6);
        assert_eq!(parse_haptics_frame(&wire).unwrap(), frame);

        let speaker_pcm16 = GamepadHapticsFrame {
            slot: 0,
            sequence: 7,
            sample_rate_hz: 24000,
            flags: HAPTICS_FLAG_PCM16_LE | HAPTICS_FLAG_SPEAKER_AUDIO,
            samples: vec![0x01, 0x02, 0x03, 0x04],
        };
        let wire = encode_haptics_frame(&speaker_pcm16).unwrap();
        assert_eq!(parse_haptics_frame(&wire).unwrap(), speaker_pcm16);

        assert!(
            encode_haptics_frame(&GamepadHapticsFrame {
                slot: 4,
                sequence: 0,
                sample_rate_hz: 3000,
                flags: 0,
                samples: vec![0, 0],
            })
            .is_err()
        );
        assert!(
            encode_haptics_frame(&GamepadHapticsFrame {
                slot: 0,
                sequence: 0,
                sample_rate_hz: 3000,
                flags: 0,
                samples: vec![1, 2, 3],
            })
            .is_err()
        );
        assert!(
            encode_haptics_frame(&GamepadHapticsFrame {
                slot: 0,
                sequence: 0,
                sample_rate_hz: 3000,
                flags: 0x04,
                samples: vec![0, 0],
            })
            .is_err()
        );
    }
}
