// Controller capability helpers are part of the hardware abstraction surface.
#![allow(dead_code)]

//! Background controller hub combining direct Sony HID (DualSense, DualSense Edge,
//! DualShock 4) with `gilrs` for all other connected gamepads. On Windows, Xbox
//! pads found by `gilrs` get their input from XInput.

use crate::dualsense::{
    ButtonState, DualSenseColorway, DualSenseOutput, ImuState, LightbarBrightness,
    MAX_SONY_OUTPUT_REPORT_LEN, MuteLedMode, SONY_VID, SonyCalibration, SonyModel, TouchPoint,
    Transport, TriggerEffect, build_serial_info_request, colorway_from_serial, decode_sony_input,
    encode_ds4_output_into, encode_dualsense_output_into, parse_serial_from_system_info_report,
    parse_sony_calibration,
};
use crate::haptics_player;
use crate::protocol::GamepadFeedback;
use gilrs::ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder, Repeat, Replay, Ticks};
use gilrs::{Axis, Button, Gamepad, Gilrs};
use hidapi::{DeviceInfo, HidApi, HidDevice};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// hidapi's macOS backend enumerates through one process-global IOHIDManager
// that it schedules on the run loop of whichever thread initializes it first.
// Initialize it on a thread that never exits, so closing one hub (Controllers
// window or session) cannot leave the manager on a freed run loop, and
// serialize enumeration because hubs share that manager.
static HID_DISCOVERY: Mutex<()> = Mutex::new(());

fn hid_discovery_lock() -> std::sync::MutexGuard<'static, ()> {
    HID_DISCOVERY.lock().unwrap_or_else(|e| e.into_inner())
}

fn new_hid_api() -> Option<HidApi> {
    static RUN_LOOP_OWNER: OnceLock<()> = OnceLock::new();
    RUN_LOOP_OWNER.get_or_init(|| {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let spawned = thread::Builder::new()
            .name("nanoctl-hid-run-loop".into())
            .spawn(move || {
                drop(HidApi::new());
                let _ = ready_tx.send(());
                loop {
                    thread::park();
                }
            });
        if spawned.is_ok() {
            let _ = ready_rx.recv();
        }
    });
    let _discovery = hid_discovery_lock();
    HidApi::new().ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerKind {
    DualSense,
    DualSenseEdge,
    DualShock4,
    Generic,
}

impl ControllerKind {
    pub fn from_sony(model: SonyModel) -> Self {
        match model {
            SonyModel::DualSense => Self::DualSense,
            SonyModel::DualSenseEdge => Self::DualSenseEdge,
            SonyModel::DualShock4 => Self::DualShock4,
        }
    }

    pub fn is_playstation(self) -> bool {
        !matches!(self, Self::Generic)
    }

    pub fn is_dualsense(self) -> bool {
        matches!(self, Self::DualSense | Self::DualSenseEdge)
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::DualSense => "DualSense",
            Self::DualSenseEdge => "DualSense Edge",
            Self::DualShock4 => "DualShock 4",
            Self::Generic => "Gamepad",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ControllerState {
    pub id: String,
    pub name: String,
    pub kind: ControllerKind,
    pub colorway: DualSenseColorway,
    pub serial: Option<String>,
    pub transport: Option<Transport>,
    pub has_hid_output: bool,
    pub has_adaptive_triggers: bool,
    pub has_touchpad: bool,
    pub has_imu: bool,
    pub buttons: ButtonState,
    pub left_stick: [f32; 2],
    pub right_stick: [f32; 2],
    pub l2_analog: u8,
    pub r2_analog: u8,
    pub touches: [TouchPoint; 2],
    pub imu: ImuState,
    pub battery_percent: Option<u8>,
    pub charging: bool,
    pub poll_hz: u32,
    pub output: DualSenseOutput,
    pub rainbow: bool,
    pub last_error: Option<String>,
}

fn clone_opt_string_into(src: &Option<String>, dst: &mut Option<String>) {
    match (src, dst) {
        (Some(s), Some(d)) => d.clone_from(s),
        (Some(s), dst_slot @ None) => *dst_slot = Some(s.clone()),
        (None, dst_slot) => *dst_slot = None,
    }
}

impl ControllerState {
    fn copy_from(&mut self, src: &Self) {
        self.id.clone_from(&src.id);
        self.name.clone_from(&src.name);
        self.kind = src.kind;
        self.colorway = src.colorway;
        clone_opt_string_into(&src.serial, &mut self.serial);
        self.transport = src.transport;
        self.has_hid_output = src.has_hid_output;
        self.has_adaptive_triggers = src.has_adaptive_triggers;
        self.has_touchpad = src.has_touchpad;
        self.has_imu = src.has_imu;
        self.buttons = src.buttons;
        self.left_stick = src.left_stick;
        self.right_stick = src.right_stick;
        self.l2_analog = src.l2_analog;
        self.r2_analog = src.r2_analog;
        self.touches = src.touches;
        self.imu = src.imu;
        self.battery_percent = src.battery_percent;
        self.charging = src.charging;
        self.poll_hz = src.poll_hz;
        self.output = src.output;
        self.rainbow = src.rainbow;
        clone_opt_string_into(&src.last_error, &mut self.last_error);
    }
}

fn sync_controllers_vec(src: &[ControllerState], dst: &mut Vec<ControllerState>) {
    let common = src.len().min(dst.len());
    for (d, s) in dst[..common].iter_mut().zip(&src[..common]) {
        d.copy_from(s);
    }
    if src.len() > common {
        dst.extend(src[common..].iter().cloned());
    } else {
        dst.truncate(src.len());
    }
}

#[derive(Debug, Clone, Default)]
pub struct ControllerSnapshot {
    pub controllers: Vec<ControllerState>,
    pub hid_available: bool,
    pub hid_error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OutputPatch {
    pub lightbar_rgb: Option<[u8; 3]>,
    pub lightbar_brightness: Option<LightbarBrightness>,
    pub player_leds: Option<u8>,
    pub mute_led: Option<MuteLedMode>,
    pub rumble_left: Option<u8>,
    pub rumble_right: Option<u8>,
    pub left_trigger: Option<TriggerEffect>,
    pub right_trigger: Option<TriggerEffect>,
}

#[derive(Debug, Clone)]
pub enum ControllerCommand {
    HostFeedback {
        id: String,
        feedback: GamepadFeedback,
    },
    SetOutput {
        id: String,
        patch: OutputPatch,
    },
    PulseRumble {
        id: String,
        left: u8,
        right: u8,
        duration_ms: u64,
    },
    PulseTriggers {
        id: String,
        left: TriggerEffect,
        right: TriggerEffect,
        duration_ms: u64,
    },
    SetRainbow {
        id: String,
        enabled: bool,
    },
    ResetOutputs {
        id: String,
    },
    StopActuators,
    Shutdown,
}

const MAX_INPUT_REPORT_LEN: usize = 128;

struct OpenSonyHid {
    model: SonyModel,
    device: HidDevice,
    transport: Transport,
    calibration: Option<SonyCalibration>,
    state: ControllerState,
    sequence: u8,
    bt_fade_cleared: bool,
    pulses: OutputPulses,
    haptics: HapticsOutput,
    /// The current rumble stands in for haptics the controller cannot play yet.
    rumble_from_haptics: bool,
    /// Set when `state.output` still has to be written to the controller.
    output_pending: bool,
    /// Newest undecoded input report. `latest_len` is 0 when there is none.
    latest: [u8; MAX_INPUT_REPORT_LEN],
    latest_len: usize,
    reports_in_window: u32,
    window_start: Instant,
    rainbow_phase: f32,
    last_rainbow_write: Instant,
}

enum HapticsOutput {
    /// No game sent haptics yet, so the second handle is not open.
    Unused,
    Wanted,
    Ready(haptics_player::Player),
    Unsupported,
}

#[derive(Default)]
pub(crate) struct OutputPulses {
    rumble_until: Option<Instant>,
    rumble_restore: Option<(u8, u8)>,
    trigger_until: Option<Instant>,
    trigger_restore: Option<(TriggerEffect, TriggerEffect)>,
}

impl OutputPulses {
    pub(crate) fn apply_patch(&mut self, output: &mut DualSenseOutput, patch: OutputPatch) {
        if let Some(rgb) = patch.lightbar_rgb {
            output.lightbar_rgb = rgb;
        }
        if let Some(brightness) = patch.lightbar_brightness {
            output.lightbar_brightness = brightness;
        }
        if let Some(leds) = patch.player_leds {
            output.player_leds = leds;
        }
        if let Some(mode) = patch.mute_led {
            output.mute_led = mode;
        }
        // A manual actuator edit ends that group's test pulse. Restore the
        // untouched side so it cannot retain a pulse value without a deadline.
        if patch.rumble_left.is_some() || patch.rumble_right.is_some() {
            self.rumble_until = None;
            if let Some((left, right)) = self.rumble_restore.take() {
                output.rumble_left = left;
                output.rumble_right = right;
            }
            if let Some(left) = patch.rumble_left {
                output.rumble_left = left;
            }
            if let Some(right) = patch.rumble_right {
                output.rumble_right = right;
            }
        }
        if patch.left_trigger.is_some() || patch.right_trigger.is_some() {
            self.trigger_until = None;
            if let Some((left, right)) = self.trigger_restore.take() {
                output.left_trigger = left;
                output.right_trigger = right;
            }
            if let Some(left) = patch.left_trigger {
                output.left_trigger = left;
            }
            if let Some(right) = patch.right_trigger {
                output.right_trigger = right;
            }
        }
    }

    pub(crate) fn pulse_rumble(
        &mut self,
        output: &mut DualSenseOutput,
        left: u8,
        right: u8,
        until: Instant,
    ) {
        self.rumble_restore
            .get_or_insert((output.rumble_left, output.rumble_right));
        output.rumble_left = left;
        output.rumble_right = right;
        self.rumble_until = Some(until);
    }

    pub(crate) fn pulse_triggers(
        &mut self,
        output: &mut DualSenseOutput,
        left: TriggerEffect,
        right: TriggerEffect,
        until: Instant,
    ) {
        self.trigger_restore
            .get_or_insert((output.left_trigger, output.right_trigger));
        output.left_trigger = left;
        output.right_trigger = right;
        self.trigger_until = Some(until);
    }

    pub(crate) fn expire(&mut self, output: &mut DualSenseOutput, now: Instant) -> bool {
        let mut changed = false;
        if self.trigger_until.is_some_and(|until| now >= until) {
            self.trigger_until = None;
            let (left, right) = self
                .trigger_restore
                .take()
                .unwrap_or((TriggerEffect::Off, TriggerEffect::Off));
            output.left_trigger = left;
            output.right_trigger = right;
            changed = true;
        }
        if self.rumble_until.is_some_and(|until| now >= until) {
            self.rumble_until = None;
            let (left, right) = self.rumble_restore.take().unwrap_or((0, 0));
            output.rumble_left = left;
            output.rumble_right = right;
            changed = true;
        }
        changed
    }
}

impl OpenSonyHid {
    /// Sleeps until this controller sends a report or one poll interval passes.
    /// Returns false when the wait failed and the caller still has to pause.
    fn wait_for_report(&mut self) -> bool {
        match self
            .device
            .read_timeout(&mut self.latest, ACTIVE_POLL_INTERVAL.as_millis() as i32)
        {
            Ok(0) => true,
            Ok(len) => {
                self.latest_len = len;
                self.reports_in_window = self.reports_in_window.saturating_add(1);
                true
            }
            // The next nonblocking read reports the error and drops the device.
            Err(_) => false,
        }
    }

    /// Plays haptic sound on the actuators. Returns false when the controller
    /// needs rumble instead.
    fn play_haptics(&mut self, samples: &[u8]) -> bool {
        if !self.model.is_dualsense()
            || self.transport != Transport::Bluetooth
            || samples.is_empty()
        {
            return false;
        }
        let HapticsOutput::Ready(player) = &self.haptics else {
            if matches!(self.haptics, HapticsOutput::Unused) {
                self.haptics = HapticsOutput::Wanted;
            }
            return false;
        };
        let output = &mut self.state.output;
        if std::mem::take(&mut self.rumble_from_haptics) {
            (output.rumble_left, output.rumble_right) = (0, 0);
            self.pulses.rumble_until = None;
            self.output_pending = true;
        }
        // As on a cable, rumble that the game asked for silences the sound.
        if output.rumble_left != 0 || output.rumble_right != 0 {
            return true;
        }
        if !player.push(samples) {
            self.haptics = HapticsOutput::Unsupported;
            output.audio_haptics = false;
            self.output_pending = true;
            return false;
        }
        if !output.audio_haptics {
            output.audio_haptics = true;
            self.output_pending = true;
        }
        true
    }

    fn write_output(&mut self) {
        self.output_pending = false;
        let mut report = [0u8; MAX_SONY_OUTPUT_REPORT_LEN];
        let len = if self.model.is_dualsense() {
            let clear_fade = self.transport == Transport::Bluetooth && !self.bt_fade_cleared;
            let len = encode_dualsense_output_into(
                self.transport,
                &self.state.output,
                self.sequence,
                clear_fade,
                &mut report,
            );
            self.sequence = self.sequence.wrapping_add(1);
            if clear_fade {
                self.bt_fade_cleared = true;
            }
            len
        } else {
            encode_ds4_output_into(self.transport, &self.state.output, &mut report)
        };
        match self.device.write(&report[..len]) {
            Ok(_) => self.state.last_error = None,
            Err(err) => self.state.last_error = Some(err.to_string()),
        }
    }

    fn reset_outputs(&mut self) {
        self.state.rainbow = false;
        self.pulses = OutputPulses::default();
        self.state.output = DualSenseOutput::default();
        self.output_pending = true;
    }

    fn stop_actuators_on_close(&mut self) {
        self.state.output.rumble_left = 0;
        self.state.output.rumble_right = 0;
        self.state.output.left_trigger = TriggerEffect::Off;
        self.state.output.right_trigger = TriggerEffect::Off;
        self.state.output.audio_haptics = false;
        self.pulses = OutputPulses::default();
        self.write_output();
    }
}

pub struct ControllerHub {
    snapshot: Arc<Mutex<ControllerSnapshot>>,
    cmd_tx: async_channel::Sender<ControllerCommand>,
    input_rx: async_channel::Receiver<()>,
    motion_wanted: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ControllerHub {
    pub fn start() -> Self {
        let snapshot = Arc::new(Mutex::new(ControllerSnapshot::default()));
        let (cmd_tx, cmd_rx) = async_channel::unbounded();
        // Capacity one is a coalescing wake-up slot: a session that is busy
        // serializing one report only needs to know that input changed again.
        let (input_tx, input_rx) = async_channel::bounded(1);
        let snap_clone = Arc::clone(&snapshot);
        let motion_wanted = Arc::new(AtomicBool::new(false));
        let worker_motion_wanted = Arc::clone(&motion_wanted);
        let worker = thread::Builder::new()
            .name("nanoctl-controller-hub".into())
            .spawn(move || {
                crate::relative_mouse_relay::elevate_input_thread_priority();
                run_worker(snap_clone, cmd_rx, input_tx, worker_motion_wanted)
            })
            .ok();
        Self {
            snapshot,
            cmd_tx,
            input_rx,
            motion_wanted,
            worker,
        }
    }

    pub fn snapshot(&self) -> ControllerSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Borrows the current controller list under the snapshot lock without
    /// cloning `ControllerState` structs or their `String` IDs/names.
    pub fn with_controllers<R>(&self, f: impl FnOnce(&[ControllerState]) -> R) -> R {
        match self.snapshot.lock() {
            Ok(guard) => f(&guard.controllers),
            Err(_) => f(&[]),
        }
    }

    pub fn send(&self, cmd: ControllerCommand) {
        let _ = self.cmd_tx.try_send(cmd);
        self.wake_worker();
    }

    pub fn input_events(&self) -> async_channel::Receiver<()> {
        self.input_rx.clone()
    }

    /// Selects whether new IMU samples wake `input_events`. Keep this off unless
    /// the host asked for motion: a controller at rest still reports IMU noise.
    pub fn set_motion_wanted(&self, wanted: bool) {
        self.motion_wanted.store(wanted, Ordering::Relaxed);
    }

    /// Ends an idle wait early so commands and shutdown do not sit out the idle interval.
    fn wake_worker(&self) {
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.try_send(ControllerCommand::Shutdown);
        self.wake_worker();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ControllerHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn feedback_duration(duration_ms: u16) -> Duration {
    Duration::from_millis(if duration_ms == 0 {
        500
    } else {
        u64::from(duration_ms).clamp(50, 2_000)
    })
}

fn apply_host_feedback(output: &mut DualSenseOutput, feedback: &GamepadFeedback) -> bool {
    match feedback {
        GamepadFeedback::Rumble {
            low_frequency,
            high_frequency,
            ..
        } => {
            output.rumble_left = (u32::from(*low_frequency) * 255 / 65_535) as u8;
            output.rumble_right = (u32::from(*high_frequency) * 255 / 65_535) as u8;
        }
        GamepadFeedback::TriggerRumble { left, right, .. } => {
            let vibration = |value: u16| {
                if value == 0 {
                    TriggerEffect::Off
                } else {
                    TriggerEffect::Vibration {
                        position: 0,
                        amplitude: ((u32::from(value) * 7 / 65_535) + 1) as u8,
                        frequency: 60,
                    }
                }
            };
            output.left_trigger = vibration(*left);
            output.right_trigger = vibration(*right);
        }
        GamepadFeedback::Led {
            red, green, blue, ..
        } => output.lightbar_rgb = [*red, *green, *blue],
        GamepadFeedback::AdaptiveTriggers { payload, .. } => {
            if payload.is_empty() {
                return false;
            }
            // Standard 22-byte DualSense output payload: right trigger [0..11], left trigger [11..22].
            let mut right = [0u8; 11];
            let right_len = payload.len().min(11);
            right[..right_len].copy_from_slice(&payload[..right_len]);
            output.right_trigger = TriggerEffect::Raw(right);
            if payload.len() > 11 {
                let mut left = [0u8; 11];
                let left_len = (payload.len() - 11).min(11);
                left[..left_len].copy_from_slice(&payload[11..11 + left_len]);
                output.left_trigger = TriggerEffect::Raw(left);
            }
        }
        GamepadFeedback::SensorRate { .. }
        | GamepadFeedback::Haptics { .. }
        | GamepadFeedback::Unknown { .. } => return false,
    }
    true
}

/// Result of one device scan.
struct HidScan {
    /// Every connected Sony controller, or `None` when enumeration failed.
    present_ids: Option<Vec<String>>,
    /// Controllers that were not open yet when the scan was requested.
    opened: Vec<OpenSonyHid>,
    /// Second handles for the controllers that asked for haptics.
    haptics: Vec<(String, HidDevice)>,
    available: bool,
    error: Option<String>,
}

struct ScanRequest {
    open_ids: Vec<String>,
    haptics_ids: Vec<String>,
}

/// Enumerates and opens controllers on its own thread. Enumeration queries every
/// HID device on the system, so running it between input polls would pause all
/// connected controllers on each scan.
struct HidDiscovery {
    requests: Option<mpsc::Sender<ScanRequest>>,
    scans: mpsc::Receiver<HidScan>,
    in_flight: bool,
    worker: Option<JoinHandle<()>>,
}

impl HidDiscovery {
    /// `hub` is unparked after each scan so an idle hub picks it up at once.
    fn start(hub: thread::Thread) -> Self {
        let (requests, request_rx) = mpsc::channel::<ScanRequest>();
        let (scan_tx, scans) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("nanoctl-hid-discovery".into())
            .spawn(move || {
                let mut api = None;
                while let Ok(request) = request_rx.recv() {
                    if scan_tx.send(scan_hid_devices(&mut api, &request)).is_err() {
                        return;
                    }
                    hub.unpark();
                }
            })
            .ok();
        Self {
            requests: Some(requests),
            scans,
            in_flight: false,
            worker,
        }
    }

    fn request(&mut self, request: ScanRequest) {
        self.in_flight = self
            .requests
            .as_ref()
            .is_some_and(|requests| requests.send(request).is_ok());
    }

    fn finish(&mut self, scan: Option<HidScan>) -> Option<HidScan> {
        if scan.is_some() {
            self.in_flight = false;
        }
        scan
    }

    fn try_take(&mut self) -> Option<HidScan> {
        let scan = self.scans.try_recv().ok();
        self.finish(scan)
    }

    fn wait(&mut self) -> Option<HidScan> {
        if !self.in_flight {
            return None;
        }
        let scan = self.scans.recv().ok();
        self.finish(scan)
    }
}

impl Drop for HidDiscovery {
    fn drop(&mut self) {
        // Join, so a stopped hub never leaves a controller open.
        self.requests = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn scan_hid_devices(api: &mut Option<HidApi>, request: &ScanRequest) -> HidScan {
    if let Some(api) = api.as_mut() {
        let refreshed = {
            let _discovery = hid_discovery_lock();
            api.refresh_devices()
        };
        if let Err(err) = refreshed {
            return HidScan {
                present_ids: None,
                opened: Vec::new(),
                haptics: Vec::new(),
                available: true,
                error: Some(err.to_string()),
            };
        }
    } else {
        // Creating the API already enumerates once.
        *api = new_hid_api();
    }
    let Some(api) = api.as_ref() else {
        return HidScan {
            present_ids: None,
            opened: Vec::new(),
            haptics: Vec::new(),
            available: false,
            error: Some("HID API unavailable".to_string()),
        };
    };
    let mut present_ids = Vec::new();
    let mut opened: Vec<OpenSonyHid> = Vec::new();
    let mut haptics = Vec::new();
    for info in api.device_list() {
        if info.vendor_id() != SONY_VID {
            continue;
        }
        let Some(model) = SonyModel::from_product_id(info.product_id()) else {
            continue;
        };
        let id = format!("hid:{}", info.path().to_string_lossy());
        let wants_haptics =
            request.haptics_ids.contains(&id) && !haptics.iter().any(|(opened, _)| *opened == id);
        let known = request.open_ids.contains(&id) || opened.iter().any(|dev| dev.state.id == id);
        present_ids.push(id.clone());
        if known && !wants_haptics {
            continue;
        }
        let device = {
            // Opening rewrites hidapi's global error string, as enumeration does.
            let _discovery = hid_discovery_lock();
            info.open_device(api)
        };
        if wants_haptics {
            crate::recorder::note("haptics.player", || match &device {
                Ok(_) => serde_json::json!({ "opened": true }),
                Err(error) => serde_json::json!({ "failed": error.to_string() }),
            });
            haptics.extend(device.ok().map(|device| (id, device)));
        } else if let Ok(device) = device {
            opened.push(prepare_sony_device(id, model, info, device));
        }
    }
    HidScan {
        present_ids: Some(present_ids),
        opened,
        haptics,
        available: true,
        error: None,
    }
}

/// Reads the metadata of a newly opened controller. The feature reports are slow
/// over Bluetooth, so this runs on the discovery thread.
fn prepare_sony_device(
    id: String,
    model: SonyModel,
    info: &DeviceInfo,
    device: HidDevice,
) -> OpenSonyHid {
    let _ = device.set_blocking_mode(false);
    // Request calibration feature report:
    // - DualSense uses 0x05 (USB and BT; on BT also enables full 0x31 reports)
    // - DualShock 4 uses 0x02 on USB and 0x05 on Bluetooth
    let mut cal_buf = [0u8; 64];
    let calibration = if model == SonyModel::DualShock4 {
        cal_buf[0] = 0x02;
        device
            .get_feature_report(&mut cal_buf)
            .ok()
            .and_then(|n| parse_sony_calibration(&cal_buf[..n], model, false))
            .or_else(|| {
                cal_buf.fill(0);
                cal_buf[0] = 0x05;
                device
                    .get_feature_report(&mut cal_buf)
                    .ok()
                    .and_then(|n| parse_sony_calibration(&cal_buf[..n], model, true))
            })
    } else {
        cal_buf[0] = 0x05;
        device.get_feature_report(&mut cal_buf).ok().and_then(|n| {
            parse_sony_calibration(&cal_buf[..n], model, false)
                .or_else(|| parse_sony_calibration(&cal_buf[..n], model, true))
        })
    };
    let serial = if model.is_dualsense() {
        read_dualsense_serial(&device).or_else(|| {
            info.serial_number()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
    } else {
        info.serial_number()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let colorway = serial
        .as_deref()
        .and_then(colorway_from_serial)
        .unwrap_or_else(|| DualSenseColorway::default_for(model));
    let name = info
        .product_string()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| model.display_name())
        .to_string();
    let state = ControllerState {
        id,
        name,
        kind: ControllerKind::from_sony(model),
        colorway,
        serial,
        transport: Some(Transport::Usb),
        has_hid_output: true,
        has_adaptive_triggers: model.is_dualsense(),
        has_touchpad: true,
        has_imu: true,
        buttons: ButtonState::default(),
        left_stick: [0.0, 0.0],
        right_stick: [0.0, 0.0],
        l2_analog: 0,
        r2_analog: 0,
        touches: [TouchPoint::default(); 2],
        imu: ImuState::default(),
        battery_percent: None,
        charging: false,
        poll_hz: 0,
        output: DualSenseOutput::default(),
        rainbow: false,
        last_error: None,
    };
    OpenSonyHid {
        model,
        device,
        transport: Transport::Usb,
        calibration,
        state,
        sequence: 0,
        bt_fade_cleared: false,
        pulses: OutputPulses::default(),
        haptics: HapticsOutput::Unused,
        rumble_from_haptics: false,
        output_pending: false,
        latest: [0; MAX_INPUT_REPORT_LEN],
        latest_len: 0,
        reports_in_window: 0,
        window_start: Instant::now(),
        rainbow_phase: 0.0,
        last_rainbow_write: Instant::now(),
    }
}

fn run_worker(
    snapshot: Arc<Mutex<ControllerSnapshot>>,
    cmd_rx: async_channel::Receiver<ControllerCommand>,
    input_tx: async_channel::Sender<()>,
    motion_wanted: Arc<AtomicBool>,
) {
    let mut discovery = HidDiscovery::start(thread::current());
    let mut hid_available = false;
    let mut hid_error = None;
    let mut sony_devices: HashMap<String, OpenSonyHid> = HashMap::new();
    let mut gilrs = Gilrs::new().ok();
    #[cfg(target_os = "windows")]
    let mut xinput = crate::xinput_pads::XInputPads::new();
    let mut effects: HashMap<String, Effect> = HashMap::new();
    let mut last_scan: Option<Instant> = None;
    let mut last_input_signature: Vec<InputSignatureEntry> = Vec::new();
    let mut dead_ids: Vec<String> = Vec::new();
    let mut opened_sony_models: Vec<SonyModel> = Vec::new();
    let mut buf = [0u8; MAX_INPUT_REPORT_LEN];
    let mut controllers: Vec<ControllerState> = Vec::new();
    let mut initialized = false;

    loop {
        let mut state_dirty = !initialized;

        // 1. Look for new Sony HID devices every two seconds, off this thread.
        if !discovery.in_flight && last_scan.is_none_or(|at| at.elapsed() >= HID_SCAN_INTERVAL) {
            last_scan = Some(Instant::now());
            discovery.request(ScanRequest {
                open_ids: sony_devices.keys().cloned().collect(),
                haptics_ids: sony_devices
                    .iter()
                    .filter(|(_, dev)| matches!(dev.haptics, HapticsOutput::Wanted))
                    .map(|(id, _)| id.clone())
                    .collect(),
            });
        }
        // Wait for the first scan only. Publishing before it would announce a
        // PlayStation controller as a generic pad until its HID device opens.
        let scan = if initialized {
            discovery.try_take()
        } else {
            discovery.wait()
        };
        initialized = true;
        if let Some(scan) = scan {
            state_dirty = true;
            hid_available = scan.available;
            hid_error = scan.error;
            if let Some(present_ids) = scan.present_ids {
                for dev in scan.opened {
                    sony_devices.insert(dev.state.id.clone(), dev);
                }
                for (id, device) in scan.haptics {
                    if let Some(dev) = sony_devices.get_mut(&id) {
                        dev.haptics = haptics_player::Player::start(device)
                            .map_or(HapticsOutput::Unsupported, HapticsOutput::Ready);
                    }
                }
                sony_devices.retain(|id, _| present_ids.contains(id));
            }
        }

        // 2. Poll open Sony HID devices (drain queued reports to stay low-latency)
        let now = Instant::now();
        let mut motion_changed = false;
        dead_ids.clear();
        for (id, dev) in sony_devices.iter_mut() {
            for _ in 0..16 {
                match dev.device.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        dev.reports_in_window = dev.reports_in_window.saturating_add(1);
                        std::mem::swap(&mut buf, &mut dev.latest);
                        dev.latest_len = n;
                    }
                    Err(_) => {
                        dead_ids.push(id.clone());
                        break;
                    }
                }
            }
            let latest_len = std::mem::take(&mut dev.latest_len);
            if latest_len > 0
                && let Some(parsed) = decode_sony_input(
                    &dev.latest[..latest_len],
                    dev.model,
                    dev.calibration.as_ref(),
                )
            {
                state_dirty = true;
                dev.transport = parsed.transport;
                dev.state.transport = Some(parsed.transport);
                dev.state.buttons = parsed.buttons;
                dev.state.left_stick = parsed.left_stick;
                dev.state.right_stick = parsed.right_stick;
                dev.state.l2_analog = parsed.l2_analog;
                dev.state.r2_analog = parsed.r2_analog;
                dev.state.touches = parsed.touches;
                motion_changed |= dev.state.imu != parsed.imu;
                dev.state.imu = parsed.imu;
                if parsed.battery_percent.is_some() {
                    dev.state.battery_percent = parsed.battery_percent;
                }
                dev.state.charging = parsed.charging;
            }
            let elapsed = now.duration_since(dev.window_start);
            if elapsed >= Duration::from_millis(500) {
                state_dirty = true;
                let secs = elapsed.as_secs_f32().max(0.001);
                dev.state.poll_hz = (dev.reports_in_window as f32 / secs).round() as u32;
                dev.reports_in_window = 0;
                dev.window_start = now;
            }
        }
        if !dead_ids.is_empty() {
            state_dirty = true;
            for id in dead_ids.drain(..) {
                sony_devices.remove(&id);
            }
        }

        // 3. Poll generic controllers via gilrs (deduplicating Sony HID devices by model)
        if let Some(g) = gilrs.as_mut() {
            let mut gilrs_changed = false;
            while let Some(_event) = g.next_event() {
                #[cfg(target_os = "windows")]
                if matches!(
                    _event.event,
                    gilrs::EventType::Connected | gilrs::EventType::Disconnected
                ) {
                    xinput.devices_changed();
                }
                gilrs_changed = true;
            }
            state_dirty |= gilrs_changed;
            #[cfg(target_os = "windows")]
            {
                state_dirty |= xinput.poll(g, gilrs_changed, now);
            }
        }

        if state_dirty {
            let mut count = 0usize;
            opened_sony_models.clear();
            for dev in sony_devices.values() {
                if count < controllers.len() {
                    controllers[count].copy_from(&dev.state);
                } else {
                    controllers.push(dev.state.clone());
                }
                count += 1;
                opened_sony_models.push(dev.model);
            }

            if let Some(g) = gilrs.as_mut() {
                for (gid, pad) in g.gamepads() {
                    if !pad.is_connected() {
                        continue;
                    }
                    if should_skip_gilrs_pad(
                        &opened_sony_models,
                        pad.vendor_id(),
                        pad.product_id(),
                        pad.name(),
                    ) {
                        continue;
                    }
                    #[cfg(target_os = "windows")]
                    if let Some(state) = xinput.state(gid, &pad, now) {
                        if count < controllers.len() {
                            controllers[count].copy_from(state);
                        } else {
                            controllers.push(state.clone());
                        }
                        count += 1;
                        continue;
                    }
                    if count < controllers.len() {
                        fill_gilrs_state(gid, &pad, &mut controllers[count]);
                    } else {
                        controllers.push(gilrs_to_state(gid, &pad));
                    }
                    count += 1;
                }
            }
            controllers.truncate(count);
            sort_controllers(&mut controllers);

            // Only wake sessions for input-relevant state transitions. Output
            // feedback, battery bookkeeping, and poll-rate metadata change in the
            // same worker loop but must not make every session reserialize input.
            let input_changed = update_input_signature(&controllers, &mut last_input_signature);

            if let Ok(mut guard) = snapshot.lock() {
                sync_controllers_vec(&controllers, &mut guard.controllers);
                guard.hid_available = hid_available;
                if guard.hid_error != hid_error {
                    guard.hid_error = hid_error.clone();
                }
            }
            if input_changed || (motion_changed && motion_wanted.load(Ordering::Relaxed)) {
                let _ = input_tx.try_send(());
            }
        }

        // 4. Apply commands *after* publishing input. HID output writes block
        // until the controller accepts them, so only mark devices here and
        // write the newest output once below, however many commands queued up.
        let mut output_dirty = false;
        let mut should_shutdown = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            output_dirty = true;
            match cmd {
                ControllerCommand::HostFeedback { id, mut feedback } => {
                    let mut from_haptics = false;
                    if let GamepadFeedback::Haptics {
                        slot,
                        samples,
                        rumble,
                    } = &feedback
                    {
                        if let Some(dev) = sony_devices.get_mut(&id) {
                            let asked = matches!(dev.haptics, HapticsOutput::Wanted);
                            if dev.play_haptics(samples) {
                                continue;
                            }
                            if !asked && matches!(dev.haptics, HapticsOutput::Wanted) {
                                last_scan = None;
                            }
                        }
                        let Some((low_frequency, high_frequency)) = *rumble else {
                            continue;
                        };
                        feedback = GamepadFeedback::Rumble {
                            slot: *slot,
                            low_frequency,
                            high_frequency,
                            duration_ms: crate::haptics::RUMBLE_HOLD_MS,
                        };
                        from_haptics = true;
                    }
                    if let Some(dev) = sony_devices.get_mut(&id) {
                        if apply_host_feedback(&mut dev.state.output, &feedback) {
                            match &feedback {
                                GamepadFeedback::Rumble { duration_ms, .. } => {
                                    dev.rumble_from_haptics = from_haptics;
                                    dev.pulses.rumble_until =
                                        Some(Instant::now() + feedback_duration(*duration_ms));
                                }
                                GamepadFeedback::TriggerRumble { .. } => {
                                    dev.pulses.trigger_until =
                                        Some(Instant::now() + feedback_duration(0));
                                }
                                _ => {}
                            }
                            dev.output_pending = true;
                        }
                    } else if let (
                        Some(g),
                        GamepadFeedback::Rumble {
                            low_frequency,
                            high_frequency,
                            duration_ms,
                            ..
                        },
                    ) = (gilrs.as_mut(), feedback)
                    {
                        if let Some(old) = effects.remove(&id) {
                            let _ = old.stop();
                        }
                        if low_frequency != 0 || high_frequency != 0 {
                            let gid = g
                                .gamepads()
                                .find(|(gid, _)| format!("gilrs:{gid:?}") == id)
                                .map(|(gid, _)| gid);
                            if let Some(gid) = gid {
                                let duration = Ticks::from(feedback_duration(duration_ms));
                                if let Ok(effect) = EffectBuilder::new()
                                    .add_effect(BaseEffect {
                                        kind: BaseEffectType::Strong {
                                            magnitude: low_frequency,
                                        },
                                        scheduling: Replay {
                                            play_for: duration,
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    })
                                    .add_effect(BaseEffect {
                                        kind: BaseEffectType::Weak {
                                            magnitude: high_frequency,
                                        },
                                        scheduling: Replay {
                                            play_for: duration,
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    })
                                    .gamepads(&[gid])
                                    .repeat(Repeat::For(duration))
                                    .finish(g)
                                {
                                    let _ = effect.play();
                                    effects.insert(id, effect);
                                }
                            }
                        }
                    }
                }
                ControllerCommand::SetOutput { id, patch } => {
                    if let Some(dev) = sony_devices.get_mut(&id) {
                        dev.pulses.apply_patch(&mut dev.state.output, patch);
                        dev.output_pending = true;
                    }
                }
                ControllerCommand::PulseRumble {
                    id,
                    left,
                    right,
                    duration_ms,
                } => {
                    if let Some(dev) = sony_devices.get_mut(&id) {
                        dev.pulses.pulse_rumble(
                            &mut dev.state.output,
                            left,
                            right,
                            Instant::now() + Duration::from_millis(duration_ms.max(50)),
                        );
                        dev.output_pending = true;
                    }
                }
                ControllerCommand::PulseTriggers {
                    id,
                    left,
                    right,
                    duration_ms,
                } => {
                    if let Some(dev) = sony_devices.get_mut(&id) {
                        dev.pulses.pulse_triggers(
                            &mut dev.state.output,
                            left,
                            right,
                            Instant::now() + Duration::from_millis(duration_ms.max(50)),
                        );
                        dev.output_pending = true;
                    }
                }
                ControllerCommand::SetRainbow { id, enabled } => {
                    if let Some(dev) = sony_devices.get_mut(&id) {
                        dev.state.rainbow = enabled;
                        if !enabled {
                            dev.output_pending = true;
                        }
                    }
                }
                ControllerCommand::ResetOutputs { id } => {
                    if let Some(dev) = sony_devices.get_mut(&id) {
                        dev.reset_outputs();
                    }
                }
                ControllerCommand::StopActuators => {
                    for dev in sony_devices.values_mut() {
                        dev.stop_actuators_on_close();
                    }
                }
                ControllerCommand::Shutdown => {
                    should_shutdown = true;
                    break;
                }
            }
        }
        if should_shutdown {
            for effect in effects.values() {
                let _ = effect.stop();
            }
            effects.clear();
            for dev in sony_devices.values_mut() {
                dev.stop_actuators_on_close();
            }
            break;
        }

        // 5. Run blocking USB/Bluetooth HID output writes (commands, pulse expiry
        // and rainbow LED updates) last, at most once per device, so hid_write
        // stalls cannot delay outgoing gamepad UDP.
        for dev in sony_devices.values_mut() {
            if dev.pulses.expire(&mut dev.state.output, now) {
                dev.output_pending = true;
            }
            if dev.state.rainbow
                && now.duration_since(dev.last_rainbow_write) >= Duration::from_millis(33)
            {
                dev.last_rainbow_write = now;
                dev.rainbow_phase = (dev.rainbow_phase + 0.015) % 1.0;
                dev.state.output.lightbar_rgb = hsv_to_rgb(dev.rainbow_phase, 1.0, 1.0);
                dev.output_pending = true;
            }
            if dev.output_pending {
                output_dirty = true;
                dev.write_output();
            }
        }
        if output_dirty && let Ok(mut guard) = snapshot.lock() {
            for dev in sony_devices.values() {
                if let Some(slot) = guard.controllers.iter_mut().find(|c| c.id == dev.state.id) {
                    slot.output = dev.state.output;
                    slot.rainbow = dev.state.rainbow;
                    slot.last_error.clone_from(&dev.state.last_error);
                }
            }
        }

        wait_for_input(&mut sony_devices, controllers.len());
    }
}

/// How often to look for newly connected Sony controllers.
const HID_SCAN_INTERVAL: Duration = Duration::from_secs(2);
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(1);
/// With no controller there is no input to read, only a new connection to notice.
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Waits for the next worker pass. A lone Sony controller wakes the worker as soon
/// as its report arrives. Other setups have several sources and stay on a timer.
fn wait_for_input(sony_devices: &mut HashMap<String, OpenSonyHid>, controller_count: usize) {
    if controller_count == 1
        && sony_devices.len() == 1
        && let Some(dev) = sony_devices.values_mut().next()
        && dev.wait_for_report()
    {
        return;
    }
    wait_for_next_poll(controller_count > 0);
}

fn wait_for_next_poll(has_controllers: bool) {
    if has_controllers {
        // Keep `sleep` here: it uses a high-resolution timer on Windows, parking does not.
        thread::sleep(ACTIVE_POLL_INTERVAL);
    } else {
        thread::park_timeout(IDLE_POLL_INTERVAL);
    }
}

type InputSignatureEntry = (
    String,
    ButtonState,
    [f32; 2],
    [f32; 2],
    u8,
    u8,
    [TouchPoint; 2],
);

/// Compares `controllers` against `last` without allocating, and updates `last`
/// in place (reusing both `Vec` and `String` capacity) only when an input-relevant
/// field actually changed.
fn update_input_signature(
    controllers: &[ControllerState],
    last: &mut Vec<InputSignatureEntry>,
) -> bool {
    let unchanged = controllers.len() == last.len()
        && controllers.iter().zip(last.iter()).all(|(pad, prev)| {
            prev.0 == pad.id
                && prev.1 == pad.buttons
                && prev.2 == pad.left_stick
                && prev.3 == pad.right_stick
                && prev.4 == pad.l2_analog
                && prev.5 == pad.r2_analog
                && prev.6 == pad.touches
        });
    if unchanged {
        return false;
    }
    if last.len() > controllers.len() {
        last.truncate(controllers.len());
    }
    for (idx, pad) in controllers.iter().enumerate() {
        if let Some(entry) = last.get_mut(idx) {
            if entry.0 != pad.id {
                entry.0.clear();
                entry.0.push_str(&pad.id);
            }
            entry.1 = pad.buttons;
            entry.2 = pad.left_stick;
            entry.3 = pad.right_stick;
            entry.4 = pad.l2_analog;
            entry.5 = pad.r2_analog;
            entry.6 = pad.touches;
        } else {
            last.push((
                pad.id.clone(),
                pad.buttons,
                pad.left_stick,
                pad.right_stick,
                pad.l2_analog,
                pad.r2_analog,
                pad.touches,
            ));
        }
    }
    true
}

#[cfg(test)]
fn input_signature(controllers: &[ControllerState]) -> Vec<InputSignatureEntry> {
    let mut out = Vec::with_capacity(controllers.len());
    update_input_signature(controllers, &mut out);
    out
}

fn should_skip_gilrs_pad(
    opened_sony_models: &[SonyModel],
    vendor_id: Option<u16>,
    product_id: Option<u16>,
    name: &str,
) -> bool {
    if opened_sony_models.is_empty() {
        return false;
    }
    if let Some(vid) = vendor_id {
        if vid != SONY_VID {
            return false;
        }
        if let Some(model) = product_id.and_then(SonyModel::from_product_id) {
            return opened_sony_models.contains(&model);
        }
        return true;
    }
    let lower = name.to_lowercase();
    if lower.contains("dualsense") {
        return opened_sony_models.iter().any(|m| m.is_dualsense());
    }
    if lower.contains("dualshock") {
        return opened_sony_models.contains(&SonyModel::DualShock4);
    }
    lower.trim() == "wireless controller"
}

fn sort_controllers(controllers: &mut [ControllerState]) {
    controllers.sort_by(|a, b| {
        let a_hid = a.id.starts_with("hid:");
        let b_hid = b.id.starts_with("hid:");
        b_hid.cmp(&a_hid).then_with(|| a.id.cmp(&b.id))
    });
}

fn gilrs_trigger(pad: &Gamepad<'_>, btn: Button, z_axis: Axis) -> u8 {
    trigger_value(
        pad.button_data(btn).map(|d| d.value()),
        pad.axis_data(z_axis).map(|d| d.value()),
        pad.is_pressed(btn),
    )
}

fn trigger_value(button: Option<f32>, z_axis: Option<f32>, pressed: bool) -> u8 {
    if let Some(v) = button
        && v.is_finite()
        && v > 0.0
    {
        return (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    if let Some(z) = z_axis
        && z.is_finite()
    {
        return (((z + 1.0) * 0.5).clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    if pressed { 255 } else { 0 }
}

/// Every button except the triggers, whose press also depends on their analog value.
pub(crate) fn gilrs_buttons(pad: &Gamepad<'_>) -> ButtonState {
    ButtonState {
        cross: pad.is_pressed(Button::South),
        circle: pad.is_pressed(Button::East),
        square: pad.is_pressed(Button::West),
        triangle: pad.is_pressed(Button::North),
        dpad_up: pad.is_pressed(Button::DPadUp),
        dpad_down: pad.is_pressed(Button::DPadDown),
        dpad_left: pad.is_pressed(Button::DPadLeft),
        dpad_right: pad.is_pressed(Button::DPadRight),
        l1: pad.is_pressed(Button::LeftTrigger),
        r1: pad.is_pressed(Button::RightTrigger),
        l3: pad.is_pressed(Button::LeftThumb),
        r3: pad.is_pressed(Button::RightThumb),
        create: pad.is_pressed(Button::Select),
        options: pad.is_pressed(Button::Start),
        ps: pad.is_pressed(Button::Mode),
        ..Default::default()
    }
}

/// Updates an existing `ControllerState` in-place from a `gilrs::Gamepad`,
/// reusing its `id` and `name` heap buffers so 1000Hz Xbox/generic controller
/// polling performs zero steady-state heap allocations.
pub(crate) fn fill_gilrs_state(id: gilrs::GamepadId, pad: &Gamepad<'_>, dst: &mut ControllerState) {
    use std::fmt::Write as _;

    let kind = match pad.product_id() {
        Some(pid) if pad.vendor_id() == Some(SONY_VID) => SonyModel::from_product_id(pid)
            .map(ControllerKind::from_sony)
            .unwrap_or(ControllerKind::Generic),
        _ => ControllerKind::Generic,
    };
    let (battery_percent, charging) = match pad.power_info() {
        gilrs::PowerInfo::Discharging(pct) => (Some(pct), false),
        gilrs::PowerInfo::Charging(pct) => (Some(pct), true),
        gilrs::PowerInfo::Charged => (Some(100), true),
        gilrs::PowerInfo::Wired => (Some(100), true),
        gilrs::PowerInfo::Unknown => (None, false),
    };
    let l2_analog = gilrs_trigger(pad, Button::LeftTrigger2, Axis::LeftZ);
    let r2_analog = gilrs_trigger(pad, Button::RightTrigger2, Axis::RightZ);

    dst.id.clear();
    let _ = write!(&mut dst.id, "gilrs:{id:?}");
    dst.name.clear();
    dst.name.push_str(pad.name());
    dst.kind = kind;
    dst.colorway = DualSenseColorway::MIDNIGHT_BLACK;
    dst.serial = None;
    dst.transport = None;
    dst.has_hid_output = false;
    dst.has_adaptive_triggers = false;
    dst.has_touchpad = false;
    dst.has_imu = false;
    dst.buttons = ButtonState {
        l2: pad.is_pressed(Button::LeftTrigger2) || l2_analog > 20,
        r2: pad.is_pressed(Button::RightTrigger2) || r2_analog > 20,
        ..gilrs_buttons(pad)
    };
    dst.left_stick = [
        pad.value(Axis::LeftStickX).clamp(-1.0, 1.0),
        pad.value(Axis::LeftStickY).clamp(-1.0, 1.0),
    ];
    dst.right_stick = [
        pad.value(Axis::RightStickX).clamp(-1.0, 1.0),
        pad.value(Axis::RightStickY).clamp(-1.0, 1.0),
    ];
    dst.l2_analog = l2_analog;
    dst.r2_analog = r2_analog;
    dst.touches = [TouchPoint::default(); 2];
    dst.imu = ImuState::default();
    dst.battery_percent = battery_percent;
    dst.charging = charging;
    dst.poll_hz = 125;
    dst.output = DualSenseOutput::default();
    dst.rainbow = false;
    dst.last_error = None;
}

pub(crate) fn gilrs_to_state(id: gilrs::GamepadId, pad: &Gamepad<'_>) -> ControllerState {
    let kind = match pad.product_id() {
        Some(pid) if pad.vendor_id() == Some(SONY_VID) => SonyModel::from_product_id(pid)
            .map(ControllerKind::from_sony)
            .unwrap_or(ControllerKind::Generic),
        _ => ControllerKind::Generic,
    };
    let (battery_percent, charging) = match pad.power_info() {
        gilrs::PowerInfo::Discharging(pct) => (Some(pct), false),
        gilrs::PowerInfo::Charging(pct) => (Some(pct), true),
        gilrs::PowerInfo::Charged => (Some(100), true),
        gilrs::PowerInfo::Wired => (Some(100), true),
        gilrs::PowerInfo::Unknown => (None, false),
    };
    let l2_analog = gilrs_trigger(pad, Button::LeftTrigger2, Axis::LeftZ);
    let r2_analog = gilrs_trigger(pad, Button::RightTrigger2, Axis::RightZ);
    ControllerState {
        id: format!("gilrs:{id:?}"),
        name: pad.name().to_string(),
        kind,
        colorway: DualSenseColorway::MIDNIGHT_BLACK,
        serial: None,
        transport: None,
        has_hid_output: false,
        has_adaptive_triggers: false,
        has_touchpad: false,
        has_imu: false,
        buttons: ButtonState {
            l2: pad.is_pressed(Button::LeftTrigger2) || l2_analog > 20,
            r2: pad.is_pressed(Button::RightTrigger2) || r2_analog > 20,
            ..gilrs_buttons(pad)
        },
        left_stick: [
            pad.value(Axis::LeftStickX).clamp(-1.0, 1.0),
            pad.value(Axis::LeftStickY).clamp(-1.0, 1.0),
        ],
        right_stick: [
            pad.value(Axis::RightStickX).clamp(-1.0, 1.0),
            pad.value(Axis::RightStickY).clamp(-1.0, 1.0),
        ],
        l2_analog,
        r2_analog,
        touches: [TouchPoint::default(); 2],
        imu: ImuState::default(),
        battery_percent,
        charging,
        poll_hz: 125,
        output: DualSenseOutput::default(),
        rainbow: false,
        last_error: None,
    }
}

pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let h6 = (h.rem_euclid(1.0)) * 6.0;
    let c = v * s;
    let x = c * (1.0 - ((h6 % 2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h6 as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [
        ((r + m) * 255.0).round() as u8,
        ((g + m) * 255.0).round() as u8,
        ((b + m) * 255.0).round() as u8,
    ]
}

/// Query the DualSense's 17-character serial number via Feature Report `0x80`/`0x81`.
fn read_dualsense_serial(device: &HidDevice) -> Option<String> {
    let req = build_serial_info_request();
    device.send_feature_report(&req).ok()?;
    for _ in 0..4 {
        let mut resp = [0u8; 64];
        resp[0] = 0x81;
        if let Ok(n) = device.get_feature_report(&mut resp)
            && let Some(serial) = parse_serial_from_system_info_report(&resp[..n])
        {
            return Some(serial);
        }
        thread::sleep(Duration::from_millis(5));
    }
    None
}

/// Interactive preview DualSense state used only when the user explicitly toggles
/// Preview mode (e.g. without a physical DualSense attached).
pub fn preview_dualsense_state(
    t: f32,
    mut output: DualSenseOutput,
    rainbow: bool,
    colorway: DualSenseColorway,
) -> ControllerState {
    if rainbow {
        output.lightbar_rgb = hsv_to_rgb((t * 0.25) % 1.0, 1.0, 1.0);
    }
    let lx = (t * 1.3).cos() * 0.72;
    let ly = (t * 1.3).sin() * 0.72;
    let rx = (t * 0.9 + 1.2).sin() * 0.65;
    let ry = (t * 1.7).cos() * 0.55;
    let l2 = (((t * 1.1).sin() * 0.5 + 0.5) * 255.0).round() as u8;
    let r2 = (((t * 1.4 + 1.8).sin() * 0.5 + 0.5) * 255.0).round() as u8;
    let phase = (t * 1.5) as usize % 8;
    let tx0 = (((t * 0.8).sin() * 0.35 + 0.38) * 1919.0).round() as u16;
    let ty0 = (((t * 1.1).cos() * 0.32 + 0.50) * 1079.0).round() as u16;
    let tx1 = (((t * 0.65 + 2.0).cos() * 0.25 + 0.68) * 1919.0).round() as u16;
    let ty1 = (((t * 0.95 + 1.0).sin() * 0.28 + 0.52) * 1079.0).round() as u16;
    ControllerState {
        id: "preview:dualsense".into(),
        name: "DualSense Wireless Controller (Preview)".into(),
        kind: ControllerKind::DualSense,
        colorway,
        serial: Some(format!("G241{}PREVIEW00001", colorway.code)),
        transport: Some(Transport::Usb),
        has_hid_output: true,
        has_adaptive_triggers: true,
        has_touchpad: true,
        has_imu: true,
        buttons: ButtonState {
            cross: phase == 0,
            circle: phase == 1,
            triangle: phase == 2,
            square: phase == 3,
            dpad_up: phase == 4,
            dpad_right: phase == 5,
            dpad_down: phase == 6,
            dpad_left: phase == 7,
            l1: l2 > 210,
            r1: r2 > 210,
            l2: l2 > 30,
            r2: r2 > 30,
            l3: false,
            r3: false,
            create: false,
            options: false,
            ps: false,
            touchpad: phase == 2,
            mute: output.mute_led != MuteLedMode::Off,
        },
        left_stick: [lx, ly],
        right_stick: [rx, ry],
        l2_analog: l2,
        r2_analog: r2,
        touches: [
            TouchPoint {
                id: 1,
                active: true,
                x: tx0,
                y: ty0,
                max_x: 1919,
                max_y: 1079,
            },
            TouchPoint {
                id: 2,
                active: (t * 0.7).sin() > -0.2,
                x: tx1,
                y: ty1,
                max_x: 1919,
                max_y: 1079,
            },
        ],
        imu: ImuState {
            gyro: [
                (t * 1.6).sin() * 1.8,
                (t * 1.1).cos() * 1.4,
                (t * 0.9).sin() * 1.1,
            ],
            accel: [
                (t * 0.7).sin() * 0.35,
                0.96 + (t * 1.2).cos() * 0.08,
                (t * 0.85).cos() * 0.28,
            ],
        },
        battery_percent: Some(85),
        charging: true,
        poll_hz: 250,
        output,
        rainbow,
        last_error: None,
    }
}

/// Generates a live animated synthetic DualShock 4 state for UI preview when
/// no physical DualShock 4 is plugged in.
pub fn preview_dualshock4_state(
    phase_secs: f32,
    output: DualSenseOutput,
    rainbow: bool,
    colorway: DualSenseColorway,
) -> ControllerState {
    let mut s = preview_dualsense_state(phase_secs, output, rainbow, colorway);
    s.id = "preview:dualshock4".into();
    s.name = "DualShock 4 (Demo)".into();
    s.kind = ControllerKind::DualShock4;
    s.serial = None;
    s.transport = Some(Transport::Bluetooth);
    s.has_adaptive_triggers = false;
    s.buttons.mute = false;
    s.touches[0].max_y = 943;
    s.touches[0].y = s.touches[0].y.min(943);
    s.touches[1].max_y = 943;
    s.touches[1].y = s.touches[1].y.min(943);
    s.battery_percent = Some(72);
    s.charging = false;
    s
}

#[cfg(test)]
mod feedback_tests {
    use super::*;
    use crate::protocol::UdpGamepadFeedbackSequenceValidator;

    #[test]
    fn accepted_feedback_updates_outputs_and_a_stale_packet_cannot_restart_rumble() {
        let rumble = |seq: u32, low: u16, high: u16| {
            let mut payload = seq.to_le_bytes().to_vec();
            payload.extend_from_slice(&[19, 1, 0, 6]);
            payload.extend_from_slice(&low.to_le_bytes());
            payload.extend_from_slice(&high.to_le_bytes());
            payload.extend_from_slice(&500_u16.to_le_bytes());
            payload
        };
        let mut validator = UdpGamepadFeedbackSequenceValidator::default();
        let mut output = DualSenseOutput::default();
        let start = rumble(10, u16::MAX, 0);
        assert!(apply_host_feedback(
            &mut output,
            &validator.accept(&start).unwrap()
        ));
        assert_eq!((output.rumble_left, output.rumble_right), (255, 0));
        assert!(apply_host_feedback(
            &mut output,
            &validator.accept(&rumble(11, 0, 0)).unwrap()
        ));
        assert!(validator.accept(&start).is_none());
        assert_eq!((output.rumble_left, output.rumble_right), (0, 0));
        apply_host_feedback(
            &mut output,
            &GamepadFeedback::TriggerRumble {
                slot: 0,
                left: u16::MAX,
                right: 0,
            },
        );
        assert!(matches!(
            output.left_trigger,
            TriggerEffect::Vibration { .. }
        ));
        assert_eq!(output.right_trigger, TriggerEffect::Off);
        apply_host_feedback(
            &mut output,
            &GamepadFeedback::Led {
                slot: 0,
                red: 1,
                green: 2,
                blue: 3,
            },
        );
        assert_eq!(output.lightbar_rgb, [1, 2, 3]);
        assert!(apply_host_feedback(
            &mut output,
            &GamepadFeedback::AdaptiveTriggers {
                slot: 0,
                payload: vec![
                    0x02, 0x20, 0x50, 0x06, 0, 0, 0, 0, 0, 0, 0, // right
                    0x01, 0x30, 0x05, 0, 0, 0, 0, 0, 0, 0, 0, // left
                ],
            },
        ));
        assert_eq!(
            output.right_trigger.encode(),
            [0x02, 0x20, 0x50, 0x06, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            output.left_trigger.encode(),
            [0x01, 0x30, 0x05, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert!(!apply_host_feedback(
            &mut output,
            &GamepadFeedback::AdaptiveTriggers {
                slot: 0,
                payload: Vec::new(),
            },
        ));
        assert_eq!(feedback_duration(u16::MAX), Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn concurrent_hubs_start_and_stop_without_racing_hid_discovery() {
        for _ in 0..4 {
            let hubs: Vec<_> = (0..6)
                .map(|_| std::thread::spawn(super::ControllerHub::start))
                .map(|handle| handle.join().unwrap())
                .collect();
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(hubs);
        }
    }

    use super::*;

    #[test]
    fn led_edits_do_not_restart_expired_pulses_or_cancel_active_pulses() {
        let edits = [
            OutputPatch {
                lightbar_rgb: Some([255, 0, 0]),
                ..Default::default()
            },
            OutputPatch {
                lightbar_brightness: Some(LightbarBrightness::Low),
                ..Default::default()
            },
            OutputPatch {
                player_leds: Some(0b01010),
                ..Default::default()
            },
            OutputPatch {
                mute_led: Some(MuteLedMode::Solid),
                ..Default::default()
            },
        ];
        for expired in [true, false] {
            for patch in edits {
                let mut output = DualSenseOutput::default();
                let mut pulses = OutputPulses::default();
                let until = Instant::now() + Duration::from_millis(400);
                let vibration = TriggerEffect::Vibration {
                    position: 1,
                    amplitude: 5,
                    frequency: 32,
                };
                pulses.pulse_rumble(&mut output, 100, 120, until);
                pulses.pulse_triggers(&mut output, vibration, vibration, until);
                // The click was prepared while the UI still showed the pulse.
                if expired {
                    assert!(pulses.expire(&mut output, until));
                }
                let before = output;
                pulses.apply_patch(&mut output, patch);
                assert_eq!(output.rumble_left, before.rumble_left);
                assert_eq!(output.rumble_right, before.rumble_right);
                assert_eq!(output.left_trigger, before.left_trigger);
                assert_eq!(output.right_trigger, before.right_trigger);
                assert_eq!(pulses.rumble_until, (!expired).then_some(until));
                assert_eq!(pulses.trigger_until, (!expired).then_some(until));
                assert_eq!(
                    output.lightbar_rgb,
                    patch.lightbar_rgb.unwrap_or(before.lightbar_rgb)
                );
                assert_eq!(
                    output.lightbar_brightness,
                    patch
                        .lightbar_brightness
                        .unwrap_or(before.lightbar_brightness)
                );
                assert_eq!(
                    output.player_leds,
                    patch.player_leds.unwrap_or(before.player_leds)
                );
                assert_eq!(output.mute_led, patch.mute_led.unwrap_or(before.mute_led));
                assert_eq!(pulses.expire(&mut output, until), !expired);
                assert_eq!((output.rumble_left, output.rumble_right), (0, 0));
                assert_eq!(output.left_trigger, TriggerEffect::Off);
                assert_eq!(output.right_trigger, TriggerEffect::Off);
            }
        }
    }

    #[test]
    fn output_updates_preserve_unrelated_trigger_pulses() {
        for stop_rumble in [false, true] {
            let mut output = DualSenseOutput {
                rumble_left: 100,
                rumble_right: 120,
                left_trigger: TriggerEffect::Feedback {
                    position: 2,
                    strength: 3,
                },
                ..Default::default()
            };
            let restored_left = output.left_trigger;
            let effect = TriggerEffect::Vibration {
                position: 1,
                amplitude: 5,
                frequency: 32,
            };
            let mut pulses = OutputPulses::default();
            let until = Instant::now() + Duration::from_millis(400);
            pulses.pulse_triggers(&mut output, effect, effect, until);
            let patch = if stop_rumble {
                OutputPatch {
                    rumble_left: Some(0),
                    rumble_right: Some(0),
                    ..Default::default()
                }
            } else {
                OutputPatch {
                    lightbar_rgb: Some([255, 0, 0]),
                    ..Default::default()
                }
            };
            pulses.apply_patch(&mut output, patch);
            let edited = output;
            assert_eq!(pulses.trigger_until, Some(until));
            assert!(!pulses.expire(&mut output, until - Duration::from_millis(1)));
            assert_eq!(output.left_trigger, effect);
            assert!(pulses.expire(&mut output, until));
            assert_eq!(output.left_trigger, restored_left);
            assert_eq!(output.right_trigger, TriggerEffect::Off);
            assert_eq!(output.lightbar_rgb, edited.lightbar_rgb);
            assert_eq!(output.rumble_left, edited.rumble_left);
            assert_eq!(output.rumble_right, edited.rumble_right);
        }
    }

    #[test]
    fn trigger_updates_preserve_rumble_pulse_and_stop_rumble_cancels_only_rumble() {
        let mut output = DualSenseOutput::default();
        let mut pulses = OutputPulses::default();
        let until = Instant::now() + Duration::from_millis(400);
        pulses.pulse_rumble(&mut output, 100, 120, until);
        let effect = TriggerEffect::Feedback {
            position: 2,
            strength: 3,
        };
        pulses.apply_patch(
            &mut output,
            OutputPatch {
                left_trigger: Some(effect),
                ..Default::default()
            },
        );
        assert_eq!(pulses.rumble_until, Some(until));
        assert!(pulses.expire(&mut output, until));
        assert_eq!((output.rumble_left, output.rumble_right), (0, 0));
        assert_eq!(output.left_trigger, effect);

        pulses.pulse_rumble(&mut output, 100, 120, until);
        pulses.apply_patch(
            &mut output,
            OutputPatch {
                rumble_left: Some(0),
                rumble_right: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(pulses.rumble_until, None);
        assert_eq!(pulses.rumble_restore, None);
        assert!(!pulses.expire(&mut output, until));
    }

    #[test]
    fn manual_actuator_edits_restore_the_untouched_side_of_a_pulse() {
        let mut output = DualSenseOutput::default();
        let mut pulses = OutputPulses::default();
        let until = Instant::now() + Duration::from_millis(400);
        let vibration = TriggerEffect::Vibration {
            position: 1,
            amplitude: 5,
            frequency: 32,
        };
        pulses.pulse_rumble(&mut output, 100, 120, until);
        pulses.pulse_triggers(&mut output, vibration, vibration, until);
        pulses.apply_patch(
            &mut output,
            OutputPatch {
                rumble_left: Some(50),
                ..Default::default()
            },
        );
        assert_eq!((output.rumble_left, output.rumble_right), (50, 0));
        assert_eq!(pulses.rumble_until, None);
        assert_eq!(pulses.trigger_until, Some(until));
        pulses.apply_patch(
            &mut output,
            OutputPatch {
                left_trigger: Some(TriggerEffect::Off),
                ..Default::default()
            },
        );
        assert_eq!(output.left_trigger, TriggerEffect::Off);
        assert_eq!(output.right_trigger, TriggerEffect::Off);
        assert_eq!(pulses.trigger_until, None);
        assert!(!pulses.expire(&mut output, until));
    }

    #[tokio::test]
    #[ignore]
    async fn input_event_channel_wake_latency_benchmark() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (tx, rx) = async_channel::bounded(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_producer = Arc::clone(&stop);
        let producer = thread::spawn(move || {
            while !stop_producer.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(4));
                let _ = tx.try_send(Instant::now());
            }
        });

        let mut latencies_ms = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while latencies_ms.len() < 400 && Instant::now() < deadline {
            if let Ok(Ok(sent)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            {
                latencies_ms.push(sent.elapsed().as_secs_f64() * 1000.0);
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = producer.join();
        latencies_ms.sort_by(f64::total_cmp);
        assert!(latencies_ms.len() >= 200);
        let mean = latencies_ms.iter().sum::<f64>() / latencies_ms.len() as f64;
        let p50 = latencies_ms[latencies_ms.len() / 2];
        let p95 = latencies_ms[(latencies_ms.len() * 95) / 100];
        let max = *latencies_ms.last().unwrap();
        println!(
            "input-event channel wake latency: mean={mean:.3} ms p50={p50:.3} ms p95={p95:.3} ms max={max:.3} ms samples={}",
            latencies_ms.len()
        );
    }

    #[test]
    fn input_signature_ignores_output_and_battery_metadata() {
        let mut pad = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::MIDNIGHT_BLACK,
        );
        pad.id = "pad".into();
        let before = input_signature(std::slice::from_ref(&pad));
        pad.output.lightbar_rgb = [9, 8, 7];
        pad.battery_percent = Some(80);
        pad.poll_hz = 250;
        assert_eq!(before, input_signature(std::slice::from_ref(&pad)));
        pad.buttons.cross = !pad.buttons.cross;
        assert_ne!(before, input_signature(std::slice::from_ref(&pad)));
    }

    #[test]
    fn trigger_z_axis_uses_the_full_signed_range() {
        for (z, expected) in [(-1.0, 0), (0.0, 128), (0.5, 191), (1.0, 255)] {
            assert_eq!(trigger_value(None, Some(z), false), expected, "Z = {z}");
            assert_eq!(trigger_value(Some(0.0), Some(z), false), expected);
        }
        assert_eq!(trigger_value(None, Some(-2.0), false), 0);
        assert_eq!(trigger_value(None, Some(2.0), false), 255);
    }

    #[test]
    fn trigger_missing_or_invalid_axis_uses_digital_fallback() {
        for z in [
            None,
            Some(f32::NAN),
            Some(f32::INFINITY),
            Some(f32::NEG_INFINITY),
        ] {
            assert_eq!(trigger_value(None, z, false), 0);
            assert_eq!(trigger_value(None, z, true), 255);
        }
    }

    #[test]
    fn trigger_analog_values_take_priority_over_digital_state() {
        assert_eq!(trigger_value(Some(0.25), Some(1.0), true), 64);
        assert_eq!(trigger_value(None, Some(0.0), true), 128);
        assert_eq!(trigger_value(None, Some(-1.0), true), 0);
        assert_eq!(trigger_value(Some(f32::NAN), Some(0.0), false), 128);
    }

    #[test]
    fn sony_gilrs_dedup_matches_opened_model() {
        assert!(!should_skip_gilrs_pad(
            &[],
            Some(SONY_VID),
            Some(0x0ce6),
            "DualSense Wireless Controller",
        ));
        assert!(should_skip_gilrs_pad(
            &[SonyModel::DualSense],
            Some(SONY_VID),
            Some(0x0ce6),
            "DualSense Wireless Controller",
        ));
        assert!(!should_skip_gilrs_pad(
            &[SonyModel::DualSense],
            Some(SONY_VID),
            Some(0x09cc),
            "DualShock 4",
        ));
        assert!(should_skip_gilrs_pad(
            &[SonyModel::DualShock4],
            None,
            None,
            "DualShock 4 Wireless Controller",
        ));
        assert!(!should_skip_gilrs_pad(
            &[SonyModel::DualSense],
            Some(0x045e),
            Some(0x0b12),
            "Xbox Wireless Controller",
        ));
    }

    #[test]
    fn sort_controllers_puts_hid_before_gilrs_deterministically() {
        let mut list = vec![
            preview_dualsense_state(
                0.0,
                DualSenseOutput::default(),
                false,
                DualSenseColorway::WHITE,
            ),
            preview_dualsense_state(
                0.0,
                DualSenseOutput::default(),
                false,
                DualSenseColorway::WHITE,
            ),
            preview_dualsense_state(
                0.0,
                DualSenseOutput::default(),
                false,
                DualSenseColorway::WHITE,
            ),
        ];
        list[0].id = "gilrs:2".into();
        list[1].id = "hid:b".into();
        list[2].id = "hid:a".into();
        sort_controllers(&mut list);
        let ids: Vec<&str> = list.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["hid:a", "hid:b", "gilrs:2"]);
    }

    #[test]
    fn hsv_to_rgb_primary_colors() {
        assert_eq!(hsv_to_rgb(0.0, 1.0, 1.0), [255, 0, 0]);
        assert_eq!(hsv_to_rgb(1.0 / 3.0, 1.0, 1.0), [0, 255, 0]);
        assert_eq!(hsv_to_rgb(2.0 / 3.0, 1.0, 1.0), [0, 0, 255]);
    }

    #[test]
    fn update_input_signature_reuses_buffers_and_detects_all_changes() {
        let mut pad = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::MIDNIGHT_BLACK,
        );
        pad.id = "hid:dualsense-0".into();
        let mut last = Vec::new();
        assert!(update_input_signature(
            std::slice::from_ref(&pad),
            &mut last
        ));
        let vec_ptr = last.as_ptr();
        let id_ptr = last[0].0.as_ptr();

        // Metadata changes must not trigger wakeups or reallocate.
        pad.battery_percent = Some(75);
        pad.poll_hz = 250;
        assert!(!update_input_signature(
            std::slice::from_ref(&pad),
            &mut last
        ));

        // Stick/button changes trigger wakeup while reusing Vec and String buffers.
        pad.left_stick[0] = 0.5;
        assert!(update_input_signature(
            std::slice::from_ref(&pad),
            &mut last
        ));
        assert_eq!(last.as_ptr(), vec_ptr);
        assert_eq!(last[0].0.as_ptr(), id_ptr);
        assert!(!update_input_signature(
            std::slice::from_ref(&pad),
            &mut last
        ));

        // Touch contacts wake the session too, instead of waiting for its timer.
        pad.touches[0].active = !pad.touches[0].active;
        assert!(update_input_signature(
            std::slice::from_ref(&pad),
            &mut last
        ));
        assert!(!update_input_signature(
            std::slice::from_ref(&pad),
            &mut last
        ));

        // Disconnect shrinks signature.
        assert!(update_input_signature(&[], &mut last));
        assert!(last.is_empty());
        assert!(!update_input_signature(&[], &mut last));
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/nanoctl/Cargo.toml benchmark_controller_hub_250hz_poll -- --ignored --nocapture --test-threads=1"]
    fn benchmark_controller_hub_250hz_poll() {
        const TICKS: usize = 50_000; // 200s of 250Hz controller polling
        let mut pads: Vec<ControllerState> = (0..2)
            .map(|idx| {
                let mut pad = preview_dualsense_state(
                    0.0,
                    DualSenseOutput::default(),
                    false,
                    DualSenseColorway::MIDNIGHT_BLACK,
                );
                pad.id = format!("hid:dualsense-usb-{idx}");
                pad
            })
            .collect();
        let raw_report = [0x01u8; 64];

        // Baseline: allocate Vec<u8> for HID drain + allocate Vec<InputSignatureEntry> with String clones
        let t_old = Instant::now();
        let mut old_changes = 0usize;
        let mut old_sig = Vec::new();
        for tick in 0..TICKS {
            let latest = Some(raw_report.to_vec());
            std::hint::black_box(&latest);
            if tick % 4 == 0 {
                pads[0].left_stick[0] = ((tick % 100) as f32) * 0.01;
            }
            let sig = input_signature(&pads);
            if sig != old_sig {
                old_sig = sig;
                old_changes += 1;
            }
        }
        let old_ms = t_old.elapsed().as_secs_f64() * 1000.0;

        // Candidate: stack buffer swap for HID drain + zero-alloc in-place update_input_signature
        pads[0].left_stick[0] = 0.0;
        let t_new = Instant::now();
        let mut new_changes = 0usize;
        let mut new_sig = Vec::new();
        let mut buf = raw_report;
        let mut latest_buf = [0u8; 64];
        for tick in 0..TICKS {
            std::mem::swap(&mut buf, &mut latest_buf);
            std::hint::black_box(&latest_buf);
            if tick % 4 == 0 {
                pads[0].left_stick[0] = ((tick % 100) as f32) * 0.01;
            }
            if update_input_signature(&pads, &mut new_sig) {
                new_changes += 1;
            }
        }
        let new_ms = t_new.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(old_changes, new_changes);

        eprintln!(
            "[controller-hub-250hz] {TICKS} 250Hz ticks (2 DualSense): old_alloc={old_ms:.3}ms new_zero_alloc={new_ms:.3}ms speedup={:.2}x (200k -> 0 steady-state allocs)",
            old_ms / new_ms.max(1e-6),
        );
    }

    #[test]
    fn hub_polls_slowly_only_without_controllers_and_wakes_for_commands() {
        let started = Instant::now();
        for _ in 0..5 {
            wait_for_next_poll(true);
        }
        // Five active polls finish well before five idle ones would (250 ms).
        assert!(started.elapsed() < IDLE_POLL_INTERVAL * 4);

        // A pending wake-up, as left by `send` or `shutdown`, skips the idle wait.
        thread::current().unpark();
        let started = Instant::now();
        wait_for_next_poll(false);
        assert!(started.elapsed() < IDLE_POLL_INTERVAL);
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/nanoctl/Cargo.toml benchmark_controller_hub_poll_latency -- --ignored --nocapture --test-threads=1"]
    fn benchmark_controller_hub_poll_latency() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        // Measure realistic input-edge detection latency (hardware report arrival -> hub wake)
        // for 4ms (250Hz) vs 1ms (1000Hz) polling intervals.
        fn measure(interval: Duration, samples: usize) -> Vec<u64> {
            let epoch = Instant::now();
            let stop = Arc::new(AtomicBool::new(false));
            let pending = Arc::new(AtomicBool::new(false));
            let produced_ns = Arc::new(AtomicU64::new(0));
            let (tx, rx) = std::sync::mpsc::channel::<u64>();

            let stop_w = stop.clone();
            let pending_w = pending.clone();
            let produced_w = produced_ns.clone();
            let worker = thread::spawn(move || {
                while !stop_w.load(Ordering::Acquire) {
                    if pending_w.swap(false, Ordering::AcqRel) {
                        let t0 = produced_w.load(Ordering::Acquire);
                        let t1 = epoch.elapsed().as_nanos() as u64;
                        let _ = tx.send(t1.saturating_sub(t0));
                    }
                    thread::sleep(interval);
                }
            });

            let mut latencies = Vec::with_capacity(samples);
            for i in 0..samples {
                // Stagger arrival phase across the polling interval to simulate unsynchronized USB/BT input.
                let jitter_us = ((i * 173) % 900) as u64 + 100;
                thread::sleep(Duration::from_micros(jitter_us));
                produced_ns.store(epoch.elapsed().as_nanos() as u64, Ordering::Release);
                pending.store(true, Ordering::Release);
                latencies.push(rx.recv().unwrap());
            }
            stop.store(true, Ordering::Release);
            let _ = worker.join();
            latencies.sort_unstable();
            latencies
        }

        let old = measure(IDLE_POLL_INTERVAL, 100);
        let new = measure(ACTIVE_POLL_INTERVAL, 100);
        let pct = |v: &[u64], p: usize| v[(v.len() * p / 100).min(v.len() - 1)] as f64 / 1000.0;
        eprintln!(
            "[controller-hub-poll-latency] N=100 unsynchronized controller input edges:\n  OLD (4ms / 250Hz): p50={:.1}us p95={:.1}us max={:.1}us\n  NEW (1ms / 1000Hz): p50={:.1}us p95={:.1}us max={:.1}us\n  speedup: p50={:.2}x p95={:.2}x",
            pct(&old, 50),
            pct(&old, 95),
            *old.last().unwrap() as f64 / 1000.0,
            pct(&new, 50),
            pct(&new, 95),
            *new.last().unwrap() as f64 / 1000.0,
            pct(&old, 50) / pct(&new, 50).max(1.0),
            pct(&old, 95) / pct(&new, 95).max(1.0),
        );
    }

    #[test]
    fn sync_controllers_vec_reuses_string_and_vec_allocations() {
        let mut src = vec![preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::MIDNIGHT_BLACK,
        )];
        src[0].serial = Some("F123456789ABCDEF".into());
        let mut dst = Vec::new();
        sync_controllers_vec(&src, &mut dst);

        let vec_ptr = dst.as_ptr();
        let id_ptr = dst[0].id.as_ptr();
        let name_ptr = dst[0].name.as_ptr();
        let serial_ptr = dst[0].serial.as_ref().unwrap().as_ptr();

        src[0].left_stick = [0.75, -0.5];
        src[0].l2_analog = 200;
        sync_controllers_vec(&src, &mut dst);

        assert_eq!(dst.as_ptr(), vec_ptr, "Vec buffer must be reused in-place");
        assert_eq!(dst[0].id.as_ptr(), id_ptr, "id String must be reused");
        assert_eq!(dst[0].name.as_ptr(), name_ptr, "name String must be reused");
        assert_eq!(
            dst[0].serial.as_ref().unwrap().as_ptr(),
            serial_ptr,
            "serial String must be reused"
        );
        assert_eq!(dst[0].left_stick, [0.75, -0.5]);
        assert_eq!(dst[0].l2_analog, 200);
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/nanoctl/Cargo.toml benchmark_controller_hub_snapshot_sync_zero_alloc -- --ignored --nocapture --test-threads=1"]
    fn benchmark_controller_hub_snapshot_sync_zero_alloc() {
        const TICKS: usize = 100_000;
        let mut pad = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::MIDNIGHT_BLACK,
        );
        pad.serial = Some("F123456789ABCDEF".into());
        let snapshot = Mutex::new(ControllerSnapshot::default());
        let mut scratch = Vec::new();
        let mut old_ns = Vec::new();
        let mut new_ns = Vec::new();

        for is_new in [false, true, true, false] {
            let t0 = Instant::now();
            for i in 0..TICKS {
                // Realistic 1000Hz DualSense poll with 250Hz USB/BT report arrival (1 dirty tick per 4 polls).
                let dirty = i % 4 == 0;
                if dirty {
                    pad.left_stick[0] = ((i % 200) as f32 - 100.0) / 100.0;
                }
                if is_new {
                    if dirty {
                        if scratch.is_empty() {
                            scratch.push(pad.clone());
                        } else {
                            scratch[0].copy_from(&pad);
                        }
                        if let Ok(mut guard) = snapshot.lock() {
                            sync_controllers_vec(&scratch, &mut guard.controllers);
                        }
                    }
                } else {
                    let mut controllers = Vec::with_capacity(1);
                    controllers.push(pad.clone());
                    if let Ok(mut guard) = snapshot.lock() {
                        guard.controllers = controllers;
                    }
                }
            }
            let per_tick = t0.elapsed().as_nanos() as f64 / TICKS as f64;
            if is_new {
                new_ns.push(per_tick);
            } else {
                old_ns.push(per_tick);
            }
        }

        let old_mean = old_ns.iter().sum::<f64>() / old_ns.len() as f64;
        let new_mean = new_ns.iter().sum::<f64>() / new_ns.len() as f64;
        eprintln!(
            "[bench-controller-hub-sync] 1000Hz poll / 250Hz DualSense reports (ABBA N={TICKS}): old(alloc+unconditional-lock)={old_mean:.1}ns/tick new(dirty-track+zero-alloc)={new_mean:.1}ns/tick speedup={:.2}x",
            old_mean / new_mean.max(0.1),
        );
    }
}
