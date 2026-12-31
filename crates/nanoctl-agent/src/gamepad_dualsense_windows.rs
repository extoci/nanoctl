//! Plugs the virtual DualSense into Windows with the usbip-win2 driver.

use std::{
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use windows::{
    Win32::{
        Media::Audio::{
            DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDeviceEnumerator, MMDeviceEnumerator,
            eCapture, eCommunications, eConsole, eMultimedia, eRender,
        },
        System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize,
        },
    },
    core::{GUID, HSTRING, PCWSTR, PWSTR},
};

use super::{
    ExtendedPadState, GamepadBackend, PadKind, PadReport, UpdateStatus, dualsense::Device,
};
use crate::gamepad_wire::{FeedbackMessage, GamepadHapticsFrame};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// The first plug-in also installs Windows' audio driver for the controller.
const SOUND_WATCH: Duration = Duration::from_secs(20);
const DRIVER_CHECK: Duration = Duration::from_secs(5);

/// One plug or unplug at a time. A replacement controller must not appear
/// while the old one is still leaving.
static PLUG: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn driver_tool() -> Option<PathBuf> {
    let tool = Path::new(&std::env::var_os("ProgramFiles")?).join(r"USBip\usbip.exe");
    tool.is_file().then_some(tool)
}

/// Whether the Lab is on and the driver is installed. This runs for every
/// controller report, so it looks for the driver only now and then.
pub(super) fn available() -> bool {
    static CHECKED: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    if !crate::labs::active().contains(crate::labs::DUALSENSE) {
        return false;
    }
    let mut checked = lock(&CHECKED);
    if let Some((at, installed)) = *checked
        && at.elapsed() < DRIVER_CHECK
    {
        return installed;
    }
    let installed = driver_tool().is_some();
    if !installed && checked.is_none() {
        tracing::warn!("the DualSense Lab is on, but the usbip-win2 driver is not installed");
    }
    *checked = Some((Instant::now(), installed));
    installed
}

fn run_tool(args: &[&str]) -> Result<String> {
    let tool = driver_tool().context("the usbip-win2 driver is not installed")?;
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("cannot start usbip.exe")?;
    let started = Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() > COMMAND_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("usbip.exe did not finish");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "usbip.exe failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[derive(Default)]
struct Plug {
    /// The driver's port once Windows has the controller.
    port: Option<String>,
    failed: bool,
    removed: bool,
}

pub(super) struct DualSense {
    slot: usize,
    device: Option<Device>,
    plug: Arc<Mutex<Plug>>,
    feedback_ready: Option<Arc<tokio::sync::Notify>>,
    last: Option<PadReport>,
    extended: ExtendedPadState,
    /// A DualShock 4, when Windows did not take the DualSense.
    fallback: Option<Box<dyn GamepadBackend>>,
}

impl DualSense {
    /// Returns at once. Plugging in takes a moment, and input must not wait.
    pub(super) fn plug(
        slot: usize,
        feedback_ready: Option<Arc<tokio::sync::Notify>>,
    ) -> Result<Self> {
        let device = Device::start(slot as u8, feedback_ready.clone())?;
        let plug = Arc::new(Mutex::new(Plug::default()));
        let port = device.port().to_string();
        let bus_id = device.bus_id().to_owned();
        std::thread::Builder::new()
            .name(format!("dualsense-{slot}-plug"))
            .spawn({
                let plug = plug.clone();
                move || plug_in(slot, &port, &bus_id, &plug)
            })?;
        Ok(Self {
            slot,
            device: Some(device),
            plug,
            feedback_ready,
            last: None,
            extended: ExtendedPadState::default(),
            fallback: None,
        })
    }

    /// The controller that games see, or `None` while the DualSense works.
    fn fallback(&mut self) -> Result<Option<&mut Box<dyn GamepadBackend>>> {
        if self.fallback.is_none() && lock(&self.plug).failed {
            let mut pad =
                super::attach(self.slot, PadKind::DualShock4, self.feedback_ready.clone())?;
            pad.store_extended(&self.extended);
            if let Some(report) = self.last {
                pad.update(report)?;
            }
            self.device = None;
            self.fallback = Some(pad);
        }
        Ok(self.fallback.as_mut())
    }
}

impl GamepadBackend for DualSense {
    fn update(&mut self, report: PadReport) -> Result<UpdateStatus> {
        self.last = Some(report);
        if let Some(pad) = self.fallback()? {
            return pad.update(report);
        }
        if let Some(device) = &self.device {
            device.update(report);
        }
        Ok(UpdateStatus::Applied)
    }

    fn update_extended(&mut self, state: &ExtendedPadState) -> Result<bool> {
        self.extended.clone_from(state);
        if let Some(pad) = self.fallback()? {
            return pad.update_extended(state);
        }
        if let Some(device) = &self.device {
            device.update_extended(state);
        }
        Ok(true)
    }

    fn store_extended(&mut self, state: &ExtendedPadState) {
        self.extended.clone_from(state);
        if let Some(pad) = &mut self.fallback {
            pad.store_extended(state);
        } else if let Some(device) = &self.device {
            device.update_extended(state);
        }
    }

    fn maintain(&mut self) -> bool {
        // Also swaps in the DualShock 4 when nobody touches the controller.
        match self.fallback() {
            Ok(Some(pad)) => pad.maintain(),
            _ => false,
        }
    }

    fn poll_feedback(&mut self) -> Vec<FeedbackMessage> {
        if let Some(pad) = &mut self.fallback {
            return pad.poll_feedback();
        }
        self.device
            .as_ref()
            .map_or_else(Vec::new, Device::take_feedback)
    }

    fn poll_haptics(&mut self) -> Vec<GamepadHapticsFrame> {
        self.device
            .as_ref()
            .map_or_else(Vec::new, Device::take_haptics)
    }
}

impl Drop for DualSense {
    fn drop(&mut self) {
        let device = self.device.take();
        let plug = self.plug.clone();
        lock(&plug).removed = true;
        let unplug = move || {
            let _plugging = lock(&PLUG);
            // Unplug before the connection closes. The driver would otherwise
            // keep trying to get the controller back.
            let port = lock(&plug).port.take();
            if let Some(port) = port
                && let Err(error) = run_tool(&["detach", "-p", &port])
            {
                tracing::warn!(%error, "cannot unplug the virtual DualSense");
            }
            drop(device);
        };
        let _ = std::thread::Builder::new()
            .name(format!("dualsense-{}-unplug", self.slot))
            .spawn(unplug);
    }
}

fn plug_in(slot: usize, port: &str, bus_id: &str, plug: &Mutex<Plug>) {
    let plugging = lock(&PLUG);
    if lock(plug).removed {
        return;
    }
    let _com = Com::start();
    let sound = Sound::remember()
        .inspect_err(|error| tracing::warn!(%error, "cannot read the default sound devices"))
        .ok();
    let started = Instant::now();
    let result = run_tool(&[
        "--tcp-port",
        port,
        "attach",
        "-r",
        "127.0.0.1",
        "-b",
        bus_id,
        "--once",
        // USBip 0.9.8.1's default mode can blue-screen Windows: it completes a
        // transfer while its buffer is still locked (usbip-win2 issue 209).
        // This mode copies instead. Versions before 0.9.8.0 reject the option,
        // so they fall back to the DualShock 4.
        "--receive-mode",
        "low-latency",
        "--terse",
    ]);
    let took = started.elapsed().as_millis() as u64;
    let result = result.and_then(|port| {
        port.parse::<u16>()
            .with_context(|| format!("usbip.exe gave no port: {port}"))?;
        Ok(port)
    });
    crate::flight_recorder::record_json(
        "input",
        "gamepad.dualsense",
        serde_json::json!({
            "slot": slot,
            "plugged_in": result.is_ok(),
            "took_ms": took,
            "error": result.as_ref().err().map(|error| format!("{error:#}")),
        }),
    );
    match result {
        Ok(port) => {
            tracing::info!(slot, took_ms = took, "virtual DualSense plugged in");
            lock(plug).port = Some(port);
        }
        Err(error) => {
            tracing::warn!(slot, %error, "cannot plug in a DualSense; using a DualShock 4");
            lock(plug).failed = true;
            return;
        }
    }
    drop(plugging);
    if let Some(sound) = sound {
        while started.elapsed() < SOUND_WATCH && !lock(plug).removed {
            if let Err(error) = sound.restore() {
                tracing::warn!(%error, "cannot keep the default sound device");
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

struct Com(bool);

impl Com {
    fn start() -> Self {
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Windows can make a new controller the default speaker and microphone. That
/// would silence the PC, and the stream with it, so this puts the choice back.
struct Sound {
    devices: IMMDeviceEnumerator,
    present: Vec<String>,
    defaults: Vec<(EDataFlow, ERole, String)>,
}

const CHOICES: [(EDataFlow, ERole); 6] = [
    (eRender, eConsole),
    (eRender, eMultimedia),
    (eRender, eCommunications),
    (eCapture, eConsole),
    (eCapture, eMultimedia),
    (eCapture, eCommunications),
];

impl Sound {
    fn remember() -> windows::core::Result<Self> {
        let devices: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let mut present = Vec::new();
        for flow in [eRender, eCapture] {
            let list = unsafe { devices.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)? };
            for index in 0..unsafe { list.GetCount()? } {
                present.push(owned(unsafe { list.Item(index)?.GetId()? }));
            }
        }
        let defaults = CHOICES
            .into_iter()
            .filter_map(|(flow, role)| Some((flow, role, default_id(&devices, flow, role)?)))
            .collect();
        Ok(Self {
            devices,
            present,
            defaults,
        })
    }

    fn restore(&self) -> windows::core::Result<()> {
        for (flow, role, before) in &self.defaults {
            let Some(now) = default_id(&self.devices, *flow, *role) else {
                continue;
            };
            // A device that was already there is the user's own choice.
            if now == *before || self.present.contains(&now) {
                continue;
            }
            policy::set_default(before, *role)?;
            tracing::info!("kept the default sound device");
        }
        Ok(())
    }
}

fn default_id(devices: &IMMDeviceEnumerator, flow: EDataFlow, role: ERole) -> Option<String> {
    unsafe {
        let device = devices.GetDefaultAudioEndpoint(flow, role).ok()?;
        Some(owned(device.GetId().ok()?))
    }
}

fn owned(text: PWSTR) -> String {
    let value = unsafe { text.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(text.0.cast())) };
    value
}

const POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

#[allow(dead_code, non_snake_case)]
mod policy {
    use super::*;
    use windows::core::HRESULT;

    pub(super) fn set_default(device: &str, role: ERole) -> windows::core::Result<()> {
        let device = HSTRING::from(device);
        unsafe {
            let policy: IPolicyConfig = CoCreateInstance(&POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)?;
            policy
                .SetDefaultEndpoint(PCWSTR(device.as_ptr()), role)
                .ok()
        }
    }

    // Windows has no documented call that changes the default device. This is the
    // interface that its own sound settings use. Only the last method is called;
    // the others keep its place in the table.
    #[windows_core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    unsafe trait IPolicyConfig: windows_core::IUnknown {
        fn GetMixFormat(&self) -> HRESULT;
        fn GetDeviceFormat(&self) -> HRESULT;
        fn ResetDeviceFormat(&self) -> HRESULT;
        fn SetDeviceFormat(&self) -> HRESULT;
        fn GetProcessingPeriod(&self) -> HRESULT;
        fn SetProcessingPeriod(&self) -> HRESULT;
        fn GetShareMode(&self) -> HRESULT;
        fn SetShareMode(&self) -> HRESULT;
        fn GetPropertyValue(&self) -> HRESULT;
        fn SetPropertyValue(&self) -> HRESULT;
        fn SetDefaultEndpoint(&self, device: PCWSTR, role: ERole) -> HRESULT;
    }
}
