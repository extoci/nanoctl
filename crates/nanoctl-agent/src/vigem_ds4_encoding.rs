use crate::gamepad_wire::BatteryState;

fn calibrate_motion(raw: f32, bias: f32, scale: f32) -> i16 {
    let calibrated = (raw / scale + bias).round();
    calibrated.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

pub(crate) fn encode_gyro(rad_per_sec: f32, bias: f32, scale: f32) -> i16 {
    // DS4 gyro scale is 16 LSB/(deg/s) (1024 / 64); invert ViGEmBus's fixed HID calibration.
    calibrate_motion(rad_per_sec.to_degrees() * 16.0, bias, scale)
}

pub(crate) fn encode_accel(g: f32, bias: f32, scale: f32) -> i16 {
    // DS4 accelerometer scale is 8192 LSB/g; invert ViGEmBus's fixed HID calibration.
    calibrate_motion(g * 8192.0, bias, scale)
}

pub(crate) fn encode_battery(state: BatteryState, percent: u8) -> (u8, u8) {
    let known_pct = (percent != 255).then(|| percent.min(100));
    let level_byte = known_pct.map_or(0xff, |pct| ((u16::from(pct) * 255 + 50) / 100) as u8);
    let decile = known_pct.map_or(0x08, |pct| pct / 10);
    match state {
        BatteryState::Full => (0xff, 0x1b),
        BatteryState::Wired => (0xff, 0x1a),
        BatteryState::Charging => (level_byte, 0x10 | decile),
        BatteryState::Discharging | BatteryState::Unknown => (level_byte, decile),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_percentage_uses_ten_percent_buckets() {
        for (percent, level, bucket) in [
            (0, 0, 0),
            (5, 13, 0),
            (9, 23, 0),
            (10, 26, 1),
            (45, 115, 4),
            (99, 252, 9),
            (100, 255, 10),
            (254, 255, 10),
        ] {
            assert_eq!(
                encode_battery(BatteryState::Discharging, percent),
                (level, bucket),
                "{percent}%"
            );
            assert_eq!(
                encode_battery(BatteryState::Charging, percent),
                (level, 0x10 | bucket),
                "{percent}% charging"
            );
        }
        assert_eq!(encode_battery(BatteryState::Full, 100), (0xff, 0x1b));
        assert_eq!(encode_battery(BatteryState::Wired, 255), (0xff, 0x1a));
        assert_eq!(encode_battery(BatteryState::Unknown, 255), (0xff, 0x08));
    }

    #[test]
    fn motion_round_trips_advertised_calibration() {
        for (bias, scale) in [(1.0, 0.977_596), (0.0, 0.972_370), (0.0, 0.971_550)] {
            for radians in [-10.0_f32, -1.0, 0.0, 1.0, 10.0] {
                let desired = radians.to_degrees() * 16.0;
                let sample = encode_gyro(radians, bias, scale);
                let decoded = (f32::from(sample) - bias) * scale;
                assert!(
                    (decoded - desired).abs() <= scale,
                    "gyro {radians}: {decoded} != {desired}"
                );
            }
        }
        for (bias, scale) in [(-297.0, 1.010_796), (-42.0, 1.014_614), (-512.0, 1.024_768)] {
            for g in [-2.0, -1.0, -0.5, 0.0, 0.5, 1.0, 2.0] {
                let desired = g * 8192.0;
                let sample = encode_accel(g, bias, scale);
                let decoded = (f32::from(sample) - bias) * scale;
                assert!(
                    (decoded - desired).abs() <= scale,
                    "accel {g}: {decoded} != {desired}"
                );
            }
        }
        assert_eq!(encode_accel(0.0, -512.0, 1.024_768), -512);
    }

    #[test]
    fn motion_clamps_to_report_range() {
        assert_eq!(encode_accel(f32::MAX, -512.0, 1.024_768), i16::MAX);
        assert_eq!(encode_accel(-f32::MAX, -512.0, 1.024_768), i16::MIN);
    }
}
