use std::mem;
use std::ptr;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use winapi::shared::ntdef::HANDLE;
use winapi::um::errhandlingapi::GetLastError;
use winapi::um::handleapi::CloseHandle;
use winapi::um::ioapiset::{DeviceIoControl, GetOverlappedResult};
use winapi::um::minwinbase::OVERLAPPED;
use winapi::um::synchapi::CreateEventW;

use crate::gamepad::ExtendedPadState;
use crate::gamepad_wire::{BatteryState, FeedbackMessage};

const IOCTL_PLUGIN_TARGET: u32 = 0x2AA004;
const IOCTL_UNPLUG_TARGET: u32 = 0x2AA008;
const IOCTL_WAIT_DEVICE_READY: u32 = 0x2AA010;
const IOCTL_DS4_SUBMIT_REPORT: u32 = 0x2AA80C;
const IOCTL_DS4_REQUEST_NOTIFICATION: u32 = 0x2AA810;
const TARGET_TYPE_DUALSHOCK4_WIRED: i32 = 2;
const DS4_VENDOR: u16 = 0x054C;
const DS4_PRODUCT: u16 = 0x05C4;

#[repr(C)]
struct PluginTarget {
    size: u32,
    serial_no: u32,
    target_type: i32,
    vendor_id: u16,
    product_id: u16,
}

#[repr(C)]
struct SerialRequest {
    size: u32,
    serial_no: u32,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Ds4Touch {
    packet_counter: u8,
    up_tracking1: u8,
    touch1: [u8; 3],
    up_tracking2: u8,
    touch2: [u8; 3],
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Ds4ReportEx {
    thumb_lx: u8,
    thumb_ly: u8,
    thumb_rx: u8,
    thumb_ry: u8,
    buttons: u16,
    special: u8,
    trigger_l: u8,
    trigger_r: u8,
    timestamp: u16,
    battery_level: u8,
    gyro_x: i16,
    gyro_y: i16,
    gyro_z: i16,
    accel_x: i16,
    accel_y: i16,
    accel_z: i16,
    unknown1: [u8; 5],
    battery_special: u8,
    unknown2: [u8; 2],
    touch_packets: u8,
    current_touch: Ds4Touch,
    previous_touch: [Ds4Touch; 2],
    reserved_tail: [u8; 3],
}

const _: [(); 63] = [(); mem::size_of::<Ds4ReportEx>()];

#[repr(C, packed)]
struct SubmitReportEx {
    size: u32,
    serial_no: u32,
    report: Ds4ReportEx,
}

#[repr(C)]
struct Ds4OutputReport {
    small_motor: u8,
    large_motor: u8,
    red: u8,
    green: u8,
    blue: u8,
}

#[repr(C)]
struct Ds4RequestNotification {
    size: u32,
    serial_no: u32,
    report: Ds4OutputReport,
    padding: [u8; 3],
}

impl Ds4RequestNotification {
    fn new(serial_no: u32) -> Self {
        Self {
            size: mem::size_of::<Self>() as u32,
            serial_no,
            report: Ds4OutputReport {
                small_motor: 0,
                large_motor: 0,
                red: 0,
                green: 0,
                blue: 0,
            },
            padding: [0; 3],
        }
    }
}

unsafe fn overlapped_io<T>(
    device: HANDLE,
    event: HANDLE,
    code: u32,
    data: &mut T,
) -> Result<(), u32> {
    let mut transferred = 0;
    let mut overlapped: OVERLAPPED = unsafe { mem::zeroed() };
    overlapped.hEvent = event;
    unsafe {
        DeviceIoControl(
            device,
            code,
            data as *mut T as *mut _,
            mem::size_of::<T>() as u32,
            ptr::null_mut(),
            0,
            &mut transferred,
            &mut overlapped,
        )
    };
    if unsafe { GetOverlappedResult(device, &mut overlapped, &mut transferred, 1) } == 0 {
        return Err(unsafe { GetLastError() });
    }
    Ok(())
}

fn calibrate_motion(raw: f32, bias: f32, scale: f32) -> i16 {
    let calibrated = ((raw + bias) / scale).round();
    calibrated.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

fn encode_gyro(rad_per_sec: f32, bias: f32, scale: f32) -> i16 {
    // DS4 gyro scale is 16 LSB/(deg/s) (1024 / 64); invert ViGEmBus's fixed HID calibration.
    calibrate_motion(rad_per_sec.to_degrees() * 16.0, bias, scale)
}

fn encode_accel(g: f32, bias: f32, scale: f32) -> i16 {
    // DS4 accelerometer scale is 8192 LSB/g; invert ViGEmBus's fixed HID calibration.
    calibrate_motion(g * 8192.0, bias, scale)
}

fn encode_battery(state: BatteryState, percent: u8) -> (u8, u8) {
    let known_pct = (percent != 255).then(|| percent.min(100));
    let level_byte = known_pct.map_or(0xff, |pct| ((u16::from(pct) * 255 + 50) / 100) as u8);
    let decile = known_pct.map_or(0x08, |pct| ((pct + 5) / 10).min(10));
    match state {
        BatteryState::Full => (0xff, 0x1b),
        BatteryState::Wired => (0xff, 0x1a),
        BatteryState::Charging => (level_byte, 0x10 | decile),
        BatteryState::Discharging | BatteryState::Unknown => (level_byte, decile),
    }
}

fn pack_touch_coordinate(x: u16, y: u16) -> [u8; 3] {
    let x = (u32::from(x) * 1919 / 65535) as u16;
    let y = (u32::from(y) * 942 / 65535) as u16;
    [
        (x & 0xff) as u8,
        ((x >> 8) as u8) | (((y & 0x0f) as u8) << 4),
        (y >> 4) as u8,
    ]
}

pub(crate) fn encode_touch(
    touches: &[Option<(u16, u16)>; 2],
    packet_counter: u8,
    tracking: [u8; 2],
) -> Ds4Touch {
    let mut encoded = Ds4Touch {
        packet_counter,
        up_tracking1: 0x80 | tracking[0],
        touch1: [0; 3],
        up_tracking2: 0x80 | tracking[1],
        touch2: [0; 3],
    };
    if let Some((x, y)) = touches[0] {
        encoded.up_tracking1 = tracking[0] & 0x7f;
        encoded.touch1 = pack_touch_coordinate(x, y);
    }
    if let Some((x, y)) = touches[1] {
        encoded.up_tracking2 = tracking[1] & 0x7f;
        encoded.touch2 = pack_touch_coordinate(x, y);
    }
    encoded
}

pub(crate) fn encode_extended(
    base: crate::gamepad::Ds4Report,
    state: &ExtendedPadState,
    timestamp: u16,
    packet_counter: u8,
    tracking: [u8; 2],
) -> Ds4ReportEx {
    let gyro = state.gyro.unwrap_or((0, 0.0, 0.0, 0.0));
    let accel = state.accel.unwrap_or((0, 0.0, 0.0, 0.0));
    let (battery_state, percent) = state.battery.unwrap_or((BatteryState::Unknown, 255));
    let (battery_level, battery_special) = encode_battery(battery_state, percent);
    Ds4ReportEx {
        thumb_lx: base.sticks[0],
        thumb_ly: base.sticks[1],
        thumb_rx: base.sticks[2],
        thumb_ry: base.sticks[3],
        buttons: base.buttons,
        special: base.special,
        trigger_l: base.triggers[0],
        trigger_r: base.triggers[1],
        timestamp,
        battery_level,
        gyro_x: encode_gyro(gyro.1, 1.0, 0.977_596),
        gyro_y: encode_gyro(gyro.2, 0.0, 0.972_370),
        gyro_z: encode_gyro(gyro.3, 0.0, 0.971_550),
        accel_x: encode_accel(accel.1, -297.0, 1.010_796),
        accel_y: encode_accel(accel.2, -42.0, 1.014_614),
        accel_z: encode_accel(accel.3, -512.0, 1.024_768),
        unknown1: [0; 5],
        battery_special,
        unknown2: [0; 2],
        touch_packets: 1,
        current_touch: encode_touch(&state.touches, packet_counter, tracking),
        previous_touch: [Ds4Touch::default(), Ds4Touch::default()],
        reserved_tail: [0; 3],
    }
}

fn output_feedback(slot: u8, report: &Ds4OutputReport) -> [FeedbackMessage; 2] {
    [
        FeedbackMessage::Rumble {
            slot,
            low_frequency: u16::from(report.large_motor) * 257,
            high_frequency: u16::from(report.small_motor) * 257,
            duration_ms: 0,
        },
        FeedbackMessage::Led {
            slot,
            red: report.red,
            green: report.green,
            blue: report.blue,
        },
    ]
}

#[derive(Default)]
struct TouchTracking {
    next: u8,
    ids: [u8; 2],
    down: [bool; 2],
}

impl TouchTracking {
    fn update(&mut self, down: [bool; 2]) -> [u8; 2] {
        let previous = self.down;
        self.down = down;
        for finger in 0..2 {
            if down[finger] && !previous[finger] {
                loop {
                    let id = self.next;
                    self.next = self.next.wrapping_add(1) & 0x7f;
                    let other = 1 - finger;
                    if !down[other] || self.ids[other] != id {
                        self.ids[finger] = id;
                        break;
                    }
                }
            }
        }
        self.ids
    }
}

pub(crate) struct Ds4ExTarget {
    client: vigem_client::Client,
    event: HANDLE,
    serial_no: u32,
    feedback: Arc<Mutex<Vec<FeedbackMessage>>>,
    touch_packet_counter: u8,
    touch_tracking: TouchTracking,
    extended: ExtendedPadState,
    last_report: Option<crate::gamepad::Ds4Report>,
    extended_retry: bool,
    timestamp: u16,
    last_timestamp_at: Option<std::time::Instant>,
    last_motion_emit_at: Option<std::time::Instant>,
    slot: u8,
}

unsafe impl Send for Ds4ExTarget {}

impl Ds4ExTarget {
    pub(crate) fn new(client: vigem_client::Client, slot: u8) -> Result<Self> {
        let event = unsafe { CreateEventW(ptr::null_mut(), 0, 0, ptr::null_mut()) };
        if event.is_null() {
            anyhow::bail!("ViGEmBus event creation failed");
        }
        Ok(Self {
            client,
            event,
            serial_no: 0,
            feedback: Arc::new(Mutex::new(Vec::new())),
            touch_packet_counter: 0,
            touch_tracking: TouchTracking::default(),
            extended: ExtendedPadState::default(),
            last_report: None,
            extended_retry: false,
            timestamp: 0,
            last_timestamp_at: None,
            last_motion_emit_at: None,
            slot,
        })
    }

    fn device(&self) -> HANDLE {
        use std::os::windows::io::AsRawHandle;
        self.client.as_raw_handle()
    }

    pub(crate) fn plugin(&mut self) -> Result<()> {
        let mut plugin = PluginTarget {
            size: mem::size_of::<PluginTarget>() as u32,
            serial_no: 1,
            target_type: TARGET_TYPE_DUALSHOCK4_WIRED,
            vendor_id: DS4_VENDOR,
            product_id: DS4_PRODUCT,
        };
        loop {
            let result = unsafe {
                overlapped_io(self.device(), self.event, IOCTL_PLUGIN_TARGET, &mut plugin)
            };
            if result.is_ok() {
                self.serial_no = plugin.serial_no;
                self.start_feedback_thread()?;
                return Ok(());
            }
            plugin.serial_no += 1;
            if plugin.serial_no >= u32::from(u16::MAX) {
                anyhow::bail!("no free ViGEmBus DS4 slots");
            }
        }
    }

    pub(crate) fn wait_ready(&mut self) -> Result<()> {
        let mut request = SerialRequest {
            size: mem::size_of::<SerialRequest>() as u32,
            serial_no: self.serial_no,
        };
        unsafe {
            overlapped_io(
                self.device(),
                self.event,
                IOCTL_WAIT_DEVICE_READY,
                &mut request,
            )
        }
        .map_err(|error| anyhow::anyhow!("ViGEmBus DS4 wait_ready failed: Win32 error {error}"))
    }

    pub(crate) fn set_extended(&mut self, state: &ExtendedPadState) -> bool {
        if self.extended == *state {
            return false;
        }
        self.extended = state.clone();
        true
    }

    pub(crate) fn note_report(&mut self, report: crate::gamepad::Ds4Report) {
        self.last_report = Some(report);
        self.extended_retry = false;
    }

    pub(crate) fn mark_extended_retry(&mut self, retry: bool) {
        self.extended_retry = retry;
    }

    pub(crate) fn last_report(&self) -> Option<crate::gamepad::Ds4Report> {
        self.last_report
    }

    fn next_timestamp(&mut self) -> u16 {
        let now = std::time::Instant::now();
        let elapsed_ticks = self.last_timestamp_at.map_or(1, |last| {
            (now.duration_since(last).as_nanos() / 5330).max(1) as u16
        });
        self.last_timestamp_at = Some(now);
        self.timestamp = self.timestamp.wrapping_add(elapsed_ticks);
        self.timestamp
    }

    pub(crate) fn update_ex(&mut self, base: crate::gamepad::Ds4Report) -> Result<(), u32> {
        let timestamp = self.next_timestamp();
        let state = &self.extended;
        let tracking = self
            .touch_tracking
            .update(state.touches.map(|touch| touch.is_some()));
        self.touch_packet_counter = self.touch_packet_counter.wrapping_add(1);
        let report = encode_extended(base, state, timestamp, self.touch_packet_counter, tracking);
        let mut submit = SubmitReportEx {
            size: mem::size_of::<SubmitReportEx>() as u32,
            serial_no: self.serial_no,
            report,
        };
        unsafe {
            overlapped_io(
                self.device(),
                self.event,
                IOCTL_DS4_SUBMIT_REPORT,
                &mut submit,
            )
        }
    }

    pub(crate) fn poll_feedback(&mut self) -> Vec<FeedbackMessage> {
        let motion_active = self.extended.gyro.is_some() || self.extended.accel.is_some();
        if motion_active
            && !self.extended_retry
            && let Some(report) = self.last_report
        {
            let due = self
                .last_motion_emit_at
                .is_none_or(|last| last.elapsed() >= std::time::Duration::from_millis(4));
            if due && self.update_ex(report).is_ok() {
                self.last_motion_emit_at = Some(std::time::Instant::now());
            }
        }
        if self.extended_retry
            && let Some(report) = self.last_report
            && self.update_ex(report).is_ok()
        {
            self.extended_retry = false;
        }
        std::mem::take(&mut *self.feedback.lock().unwrap())
    }

    fn start_feedback_thread(&mut self) -> Result<()> {
        let client = self
            .client
            .try_clone()
            .context("ViGEmBus handle duplication")?;
        let serial_no = self.serial_no;
        let slot = self.slot;
        let feedback = Arc::clone(&self.feedback);
        std::thread::spawn(move || unsafe {
            use std::os::windows::io::AsRawHandle;
            let device = client.as_raw_handle();
            let event = CreateEventW(ptr::null_mut(), 0, 0, ptr::null_mut());
            if event.is_null() {
                return;
            }
            loop {
                let mut request = Ds4RequestNotification::new(serial_no);
                let mut transferred = 0;
                let mut overlapped: OVERLAPPED = mem::zeroed();
                overlapped.hEvent = event;
                let size = mem::size_of::<Ds4RequestNotification>() as u32;
                DeviceIoControl(
                    device,
                    IOCTL_DS4_REQUEST_NOTIFICATION,
                    &mut request as *mut _ as *mut _,
                    size,
                    &mut request as *mut _ as *mut _,
                    size,
                    &mut transferred,
                    &mut overlapped,
                );
                if GetOverlappedResult(device, &mut overlapped, &mut transferred, 1) == 0 {
                    break;
                }
                let report = &request.report;
                let mut pending = feedback.lock().unwrap();
                for message in output_feedback(slot, report) {
                    if pending.len() >= 64 {
                        pending.remove(0);
                    }
                    pending.push(message);
                }
            }
            CloseHandle(event);
        });
        Ok(())
    }
}

impl Drop for Ds4ExTarget {
    fn drop(&mut self) {
        if self.serial_no != 0 {
            let mut unplug = SerialRequest {
                size: mem::size_of::<SerialRequest>() as u32,
                serial_no: self.serial_no,
            };
            let _ = unsafe {
                overlapped_io(self.device(), self.event, IOCTL_UNPLUG_TARGET, &mut unplug)
            };
        }
        unsafe { CloseHandle(self.event) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_report_maps_motion_battery_and_touch() {
        let base = crate::gamepad::Ds4Report {
            sticks: [1, 2, 3, 4],
            buttons: 0x1238,
            special: 3,
            triggers: [5, 6],
        };
        let mut state = ExtendedPadState::default();
        state.touches[0] = Some((0, 65535));
        state.gyro = Some((1_000_000, std::f32::consts::PI, 0.0, 0.0));
        state.accel = Some((1_000_000, 1.0, -1.0, 0.5));
        state.battery = Some((BatteryState::Charging, 82));
        let report = encode_extended(base, &state, 3_392, 7, [3, 4]);
        assert_eq!(report.sticks(), [1, 2, 3, 4]);
        let timestamp = report.timestamp;
        assert_eq!(timestamp, 3_392);
        assert_eq!(report.battery_level, 209);
        assert_eq!(report.battery_special, 0x18);
        let gyro_x = report.gyro_x;
        assert_eq!(gyro_x, 2947);
        let accel_x = report.accel_x;
        assert_eq!(accel_x, 7811);
        let accel_y = report.accel_y;
        assert_eq!(accel_y, -8115);
        assert_eq!(report.touch_packets, 1);
        assert_eq!(report.current_touch.packet_counter, 7);
        assert_eq!(report.current_touch.up_tracking1, 3);
        assert_eq!(report.current_touch.touch1, [0, 224, 58]);
        assert_eq!(mem::size_of::<Ds4ReportEx>(), 63);
        assert_eq!(mem::size_of::<SubmitReportEx>(), 71);
        assert_eq!(mem::size_of::<Ds4RequestNotification>(), 16);
        let rollover = encode_extended(base, &state, u16::MAX, 8, [3, 4]);
        let rollover_timestamp = rollover.timestamp;
        assert_eq!(rollover_timestamp, u16::MAX);
    }

    #[test]
    fn battery_encoding_matches_ds4_full_wired_and_percentage_ranges() {
        assert_eq!(encode_battery(BatteryState::Full, 100), (0xff, 0x1b));
        assert_eq!(encode_battery(BatteryState::Wired, 255), (0xff, 0x1a));
        assert_eq!(encode_battery(BatteryState::Discharging, 50), (128, 0x05));
        assert_eq!(encode_battery(BatteryState::Charging, 0), (0, 0x10));
        assert_eq!(encode_battery(BatteryState::Unknown, 255), (0xff, 0x08));
    }

    #[test]
    fn contact_ids_stay_distinct_while_one_finger_is_held_across_rollover() {
        let mut tracking = TouchTracking::default();
        let ids = tracking.update([true, true]);
        assert_ne!(ids[0], ids[1]);
        let held = ids[1];
        for _ in 0..256 {
            tracking.update([false, true]);
            let next = tracking.update([true, true]);
            assert_ne!(next[0], held);
            assert_eq!(next[1], held);
            assert!(next[0] < 128);
        }
    }

    #[test]
    fn output_feedback_scales_rumble_and_copies_lightbar() {
        let report = Ds4OutputReport {
            small_motor: 255,
            large_motor: 128,
            red: 1,
            green: 2,
            blue: 3,
        };
        assert_eq!(
            output_feedback(2, &report),
            [
                FeedbackMessage::Rumble {
                    slot: 2,
                    low_frequency: 128 * 257,
                    high_frequency: 65535,
                    duration_ms: 0,
                },
                FeedbackMessage::Led {
                    slot: 2,
                    red: 1,
                    green: 2,
                    blue: 3,
                },
            ]
        );
    }

    impl Ds4ReportEx {
        fn sticks(&self) -> [u8; 4] {
            [self.thumb_lx, self.thumb_ly, self.thumb_rx, self.thumb_ry]
        }
    }
}
