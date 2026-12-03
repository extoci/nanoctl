//! Native GPUI Controllers Hub for DualSense, DualShock 4, and generic gamepads.

use crate::AppView;
use crate::controller_hub::{
    ControllerCommand, ControllerHub, ControllerKind, ControllerState, preview_dualsense_state,
    preview_dualshock4_state,
};
use crate::dualsense::{
    DS4_PREVIEW_COLORWAYS, DualSenseOutput, LightbarBrightness, MuteLedMode, PREVIEW_COLORWAYS,
    TriggerEffect,
};
use crate::dualsense_3d::render_dualsense_3d_image;
use crate::dualsense_svg::render_dualsense_canvas;
use gpui::{
    Context, FontWeight, MouseButton, ObjectFit, RenderImage, SharedString, Window, div, img,
    prelude::*, px, rgb,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTarget {
    Both,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewModel {
    DualSense,
    DualShock4,
}

impl PreviewModel {
    pub fn id(self) -> &'static str {
        match self {
            Self::DualSense => "preview:dualsense",
            Self::DualShock4 => "preview:dualshock4",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTab {
    Overview,
    Triggers,
    Lightbar,
    Calibration,
}

impl InspectorTab {
    const ALL: [Self; 4] = [
        Self::Overview,
        Self::Triggers,
        Self::Lightbar,
        Self::Calibration,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Triggers => "Triggers & Haptics",
            Self::Lightbar => "Lightbar & LEDs",
            Self::Calibration => "Calibration",
        }
    }

    fn compact_label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Triggers => "Triggers",
            Self::Lightbar => "Lightbar",
            Self::Calibration => "Calibrate",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Triggers => 1,
            Self::Lightbar => 2,
            Self::Calibration => 3,
        }
    }
}

pub struct ControllersUi {
    pub hub: Option<ControllerHub>,
    pub selected_id: Option<String>,
    pub allow_preview: bool,
    pub preview: bool,
    pub preview_model: PreviewModel,
    pub preview_started: Instant,
    pub preview_output: DualSenseOutput,
    pub preview_rainbow: bool,
    pub preview_pulse_until: Option<Instant>,
    pub preview_trigger_until: Option<Instant>,
    pub preview_rumble_restore: Option<(u8, u8)>,
    pub preview_trigger_restore: Option<(TriggerEffect, TriggerEffect)>,
    pub preview_colorway_idx: usize,
    pub trigger_target: TriggerTarget,
    pub active_tab: InspectorTab,
    pub deadzone_percent: u8,
    pub swap_sticks: bool,
    pub invert_stick_y: bool,
    pub left_center: [f32; 2],
    pub right_center: [f32; 2],
    pub view_3d: bool,
    pub use_imu: bool,
    pub orbit_yaw: f32,
    pub orbit_pitch: f32,
    pub dragging_3d: bool,
    pub last_drag_pos: Option<(f32, f32)>,
    pub prev_3d_frame: Option<Arc<RenderImage>>,
    pub frame_3d_key: Option<u64>,
    pub window_active: bool,
}

impl Default for ControllersUi {
    fn default() -> Self {
        let allow_preview = std::env::args().any(|a| a == "--controller-preview");
        Self {
            hub: None,
            selected_id: None,
            allow_preview,
            preview: false,
            preview_model: PreviewModel::DualSense,
            preview_started: Instant::now(),
            preview_output: DualSenseOutput::default(),
            preview_rainbow: false,
            preview_pulse_until: None,
            preview_trigger_until: None,
            preview_rumble_restore: None,
            preview_trigger_restore: None,
            preview_colorway_idx: 0,
            trigger_target: TriggerTarget::Both,
            active_tab: InspectorTab::Overview,
            deadzone_percent: 0,
            swap_sticks: false,
            invert_stick_y: false,
            left_center: [0.0, 0.0],
            right_center: [0.0, 0.0],
            view_3d: true,
            use_imu: false,
            orbit_yaw: -0.26,
            orbit_pitch: 0.30,
            dragging_3d: false,
            last_drag_pos: None,
            prev_3d_frame: None,
            frame_3d_key: None,
            window_active: true,
        }
    }
}

impl ControllersUi {
    pub fn open(&mut self) {
        if self.hub.is_none() {
            self.hub = Some(ControllerHub::start());
        }
        self.preview_started = Instant::now();
    }

    pub fn close(&mut self) {
        if let Some(mut hub) = self.hub.take() {
            hub.shutdown();
        }
        self.preview = false;
        self.preview_pulse_until = None;
        self.preview_trigger_until = None;
        self.preview_rumble_restore = None;
        self.preview_trigger_restore = None;
        self.dragging_3d = false;
        self.last_drag_pos = None;
        self.prev_3d_frame = None;
        self.frame_3d_key = None;
    }

    pub fn stop_actuators(&mut self) {
        self.preview_pulse_until = None;
        self.preview_trigger_until = None;
        self.preview_rumble_restore = None;
        self.preview_trigger_restore = None;
        self.preview_output.rumble_left = 0;
        self.preview_output.rumble_right = 0;
        self.preview_output.left_trigger = TriggerEffect::Off;
        self.preview_output.right_trigger = TriggerEffect::Off;
        self.dragging_3d = false;
        self.last_drag_pos = None;
        if let Some(hub) = &self.hub {
            hub.send(ControllerCommand::StopActuators);
        }
    }

    fn expire_preview_effects(&mut self) {
        let now = Instant::now();
        if self.preview_pulse_until.is_some_and(|until| now >= until) {
            self.preview_pulse_until = None;
            let (left, right) = self.preview_rumble_restore.take().unwrap_or((0, 0));
            self.preview_output.rumble_left = left;
            self.preview_output.rumble_right = right;
        }
        if self.preview_trigger_until.is_some_and(|until| now >= until) {
            self.preview_trigger_until = None;
            let (left, right) = self
                .preview_trigger_restore
                .take()
                .unwrap_or((TriggerEffect::Off, TriggerEffect::Off));
            self.preview_output.left_trigger = left;
            self.preview_output.right_trigger = right;
        }
    }

    pub fn active_controller(&mut self) -> (Vec<ControllerState>, Option<ControllerState>) {
        self.expire_preview_effects();
        let mut list = self
            .hub
            .as_ref()
            .map(|h| h.snapshot().controllers)
            .unwrap_or_default();

        if self.allow_preview && self.preview {
            let t = self.preview_started.elapsed().as_secs_f32();
            let demo = match self.preview_model {
                PreviewModel::DualSense => {
                    let cw = PREVIEW_COLORWAYS[self.preview_colorway_idx % PREVIEW_COLORWAYS.len()];
                    preview_dualsense_state(t, self.preview_output, self.preview_rainbow, cw)
                }
                PreviewModel::DualShock4 => {
                    let cw = DS4_PREVIEW_COLORWAYS
                        [self.preview_colorway_idx % DS4_PREVIEW_COLORWAYS.len()];
                    preview_dualshock4_state(t, self.preview_output, self.preview_rainbow, cw)
                }
            };
            list.push(demo);
        }

        let Some(index) = choose_controller_index(&list, self.selected_id.as_deref()) else {
            self.selected_id = None;
            return (list, None);
        };
        self.selected_id = Some(list[index].id.clone());
        let selected = list[index].clone();
        (list, Some(selected))
    }

    pub fn move_selection(&mut self, delta: isize) {
        let (list, active) = self.active_controller();
        if list.is_empty() {
            return;
        }
        let current = active
            .as_ref()
            .and_then(|a| list.iter().position(|c| c.id == a.id))
            .unwrap_or(0) as isize;
        let len = list.len() as isize;
        let next = (current + delta).rem_euclid(len) as usize;
        self.selected_id = Some(list[next].id.clone());
    }

    pub fn move_tab(&mut self, delta: isize) {
        let len = InspectorTab::ALL.len() as isize;
        let next = (self.active_tab.index() as isize + delta).rem_euclid(len) as usize;
        self.active_tab = InspectorTab::ALL[next];
    }

    pub fn select_tab(&mut self, index: usize) {
        if let Some(tab) = InspectorTab::ALL.get(index) {
            self.active_tab = *tab;
        }
    }

    pub fn handle_navigation_key(&mut self, key: &str) -> bool {
        match key {
            "up" | "arrowup" => {
                self.move_selection(-1);
                true
            }
            "down" | "arrowdown" => {
                self.move_selection(1);
                true
            }
            "left" | "arrowleft" => {
                self.move_tab(-1);
                true
            }
            "right" | "arrowright" => {
                self.move_tab(1);
                true
            }
            _ if key.len() == 1 && matches!(key.as_bytes()[0], b'1'..=b'4') => {
                self.select_tab((key.as_bytes()[0] - b'1') as usize);
                true
            }
            _ => false,
        }
    }

    pub fn apply_output(&mut self, id: &str, output: DualSenseOutput) {
        if id.starts_with("preview:") {
            self.preview_pulse_until = None;
            self.preview_trigger_until = None;
            self.preview_rumble_restore = None;
            self.preview_trigger_restore = None;
            self.preview_output = output;
            return;
        }
        if let Some(hub) = &self.hub {
            hub.send(ControllerCommand::SetOutput {
                id: id.to_string(),
                output,
            });
        }
    }

    pub fn pulse_rumble(&mut self, id: &str, left: u8, right: u8, duration_ms: u64) {
        if id.starts_with("preview:") {
            self.preview_rumble_restore.get_or_insert((
                self.preview_output.rumble_left,
                self.preview_output.rumble_right,
            ));
            self.preview_output.rumble_left = left;
            self.preview_output.rumble_right = right;
            self.preview_pulse_until = Some(Instant::now() + Duration::from_millis(duration_ms));
            return;
        }
        if let Some(hub) = &self.hub {
            hub.send(ControllerCommand::PulseRumble {
                id: id.to_string(),
                left,
                right,
                duration_ms,
            });
        }
    }

    pub fn pulse_triggers(&mut self, id: &str, target: TriggerTarget, duration_ms: u64) {
        let effect = TriggerEffect::Vibration {
            position: 1,
            amplitude: 5,
            frequency: 32,
        };
        let (left, right) = match target {
            TriggerTarget::Both => (effect, effect),
            TriggerTarget::Left => (effect, TriggerEffect::Off),
            TriggerTarget::Right => (TriggerEffect::Off, effect),
        };
        if id.starts_with("preview:") {
            self.preview_trigger_restore.get_or_insert((
                self.preview_output.left_trigger,
                self.preview_output.right_trigger,
            ));
            self.preview_output.left_trigger = left;
            self.preview_output.right_trigger = right;
            self.preview_trigger_until = Some(Instant::now() + Duration::from_millis(duration_ms));
            return;
        }
        if let Some(hub) = &self.hub {
            hub.send(ControllerCommand::PulseTriggers {
                id: id.to_string(),
                left,
                right,
                duration_ms,
            });
        }
    }

    pub fn set_rainbow(&mut self, id: &str, enabled: bool) {
        if id.starts_with("preview:") {
            self.preview_rainbow = enabled;
            return;
        }
        if let Some(hub) = &self.hub {
            hub.send(ControllerCommand::SetRainbow {
                id: id.to_string(),
                enabled,
            });
        }
    }

    pub fn reset_outputs(&mut self, id: &str) {
        if id.starts_with("preview:") {
            self.preview_pulse_until = None;
            self.preview_trigger_until = None;
            self.preview_rumble_restore = None;
            self.preview_trigger_restore = None;
            self.preview_output = DualSenseOutput::default();
            self.preview_rainbow = false;
            return;
        }
        if let Some(hub) = &self.hub {
            hub.send(ControllerCommand::ResetOutputs { id: id.to_string() });
        }
    }

    pub fn rescan(&self) {
        if let Some(hub) = &self.hub {
            hub.send(ControllerCommand::Rescan);
        }
    }
}

fn choose_controller_index(list: &[ControllerState], selected_id: Option<&str>) -> Option<usize> {
    if list.is_empty() {
        return None;
    }
    selected_id
        .and_then(|id| list.iter().position(|c| c.id == id))
        .or(Some(0))
}

fn scaled_rgb_u32(c: [u8; 3], factor: f32) -> u32 {
    let f = factor.clamp(0.0, 1.0);
    let r = (c[0] as f32 * f).round() as u32;
    let g = (c[1] as f32 * f).round() as u32;
    let b = (c[2] as f32 * f).round() as u32;
    (r << 16) | (g << 8) | b
}

fn format_controller_meta(c: &ControllerState) -> String {
    let mut meta = Vec::new();
    meta.push(c.colorway.name.to_string());
    if let Some(t) = c.transport {
        meta.push(t.label().to_string());
    }
    if let Some(pct) = c.battery_percent {
        if c.charging {
            meta.push(format!("{pct}% charging"));
        } else {
            meta.push(format!("{pct}%"));
        }
    }
    if c.poll_hz > 0 {
        meta.push(format!("{} Hz", c.poll_hz));
    }
    meta.join(" · ")
}

fn battery_text(c: &ControllerState) -> String {
    match (c.battery_percent, c.charging) {
        (Some(pct), true) => format!("{pct}% · charging"),
        (Some(pct), false) => format!("{pct}%"),
        (None, true) => "charging".into(),
        (None, false) => "unknown".into(),
    }
}

fn calibrated_stick(raw: [f32; 2], center: [f32; 2], deadzone_percent: u8) -> [f32; 2] {
    let mut x = (raw[0] - center[0]).clamp(-1.0, 1.0);
    let mut y = (raw[1] - center[1]).clamp(-1.0, 1.0);
    let dz = (deadzone_percent as f32 / 100.0).clamp(0.0, 0.9);
    let mag = (x * x + y * y).sqrt();
    if mag <= dz || mag <= f32::EPSILON {
        return [0.0, 0.0];
    }
    let scale = ((mag - dz) / (1.0 - dz).max(0.1)) / mag;
    x = (x * scale).clamp(-1.0, 1.0);
    y = (y * scale).clamp(-1.0, 1.0);
    [x, y]
}

fn transformed_controller(ctrl: &ControllerState, ui: &ControllersUi) -> ControllerState {
    let mut out = ctrl.clone();
    if ui.swap_sticks {
        std::mem::swap(&mut out.left_stick, &mut out.right_stick);
    }
    if ui.invert_stick_y {
        out.left_stick[1] = -out.left_stick[1];
        out.right_stick[1] = -out.right_stick[1];
    }
    out.left_stick = calibrated_stick(out.left_stick, ui.left_center, ui.deadzone_percent);
    out.right_stick = calibrated_stick(out.right_stick, ui.right_center, ui.deadzone_percent);
    out
}

fn button_mask(c: &ControllerState) -> u32 {
    let b = &c.buttons;
    let mut mask = 0u32;
    for (bit, pressed) in [
        (0, b.cross),
        (1, b.circle),
        (2, b.square),
        (3, b.triangle),
        (4, b.dpad_up),
        (5, b.dpad_down),
        (6, b.dpad_left),
        (7, b.dpad_right),
        (8, b.l1),
        (9, b.r1),
        (10, b.l2),
        (11, b.r2),
        (12, b.l3),
        (13, b.r3),
        (14, b.create),
        (15, b.options),
        (16, b.ps),
        (17, b.touchpad),
        (18, b.mute),
    ] {
        if pressed {
            mask |= 1 << bit;
        }
    }
    mask
}

fn fnv_mix(mut h: u64, v: u64) -> u64 {
    h ^= v;
    h = h.wrapping_mul(0x1000_0000_01b3);
    h
}

fn quant(value: f32, scale: f32) -> u64 {
    (value * scale).round() as i32 as u32 as u64
}

fn visual_fingerprint(ctrl: &ControllerState, yaw: f32, pitch: f32, use_imu: bool) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    h = fnv_mix(h, ctrl.kind as u64);
    h = fnv_mix(h, ctrl.colorway.shell as u64);
    h = fnv_mix(h, ctrl.colorway.glyph as u64);
    h = fnv_mix(h, button_mask(ctrl) as u64);
    for v in [
        ctrl.left_stick[0],
        ctrl.left_stick[1],
        ctrl.right_stick[0],
        ctrl.right_stick[1],
        yaw,
        pitch,
    ] {
        h = fnv_mix(h, quant(v, 200.0));
    }
    h = fnv_mix(h, u64::from(ctrl.l2_analog));
    h = fnv_mix(h, u64::from(ctrl.r2_analog));
    for touch in ctrl.touches {
        h = fnv_mix(h, u64::from(touch.active));
        h = fnv_mix(h, u64::from(touch.x / 4));
        h = fnv_mix(h, u64::from(touch.y / 4));
    }
    if use_imu {
        for v in ctrl.imu.gyro.into_iter().chain(ctrl.imu.accel) {
            h = fnv_mix(h, quant(v, 40.0));
        }
    }
    h = fnv_mix(h, u64::from(ctrl.output.rumble_left));
    h = fnv_mix(h, u64::from(ctrl.output.rumble_right));
    for c in ctrl.output.lightbar_rgb {
        h = fnv_mix(h, u64::from(c));
    }
    h = fnv_mix(h, ctrl.output.lightbar_brightness as u64);
    h = fnv_mix(h, u64::from(ctrl.output.player_leds));
    h = fnv_mix(h, ctrl.output.mute_led as u64);
    for effect in [ctrl.output.left_trigger, ctrl.output.right_trigger] {
        for byte in effect.encode() {
            h = fnv_mix(h, u64::from(byte));
        }
    }
    h
}

fn render_cached_3d(
    ui: &mut ControllersUi,
    window: &mut Window,
    ctrl: &ControllerState,
    phase_secs: f32,
) -> Option<Arc<RenderImage>> {
    let key = visual_fingerprint(ctrl, ui.orbit_yaw, ui.orbit_pitch, ui.use_imu);
    let rumble_active = ctrl.output.rumble_left > 0 || ctrl.output.rumble_right > 0;
    if !rumble_active
        && ui.frame_3d_key == Some(key)
        && let Some(frame) = &ui.prev_3d_frame
    {
        return Some(frame.clone());
    }
    let next =
        render_dualsense_3d_image(ctrl, phase_secs, ui.orbit_yaw, ui.orbit_pitch, ui.use_imu)?;
    if let Some(old) = ui.prev_3d_frame.take() {
        let _ = window.drop_image(old);
    }
    ui.prev_3d_frame = Some(next.clone());
    ui.frame_3d_key = Some(key);
    Some(next)
}

fn clear_cached_3d(ui: &mut ControllersUi, window: &mut Window) {
    if let Some(old) = ui.prev_3d_frame.take() {
        let _ = window.drop_image(old);
    }
    ui.frame_3d_key = None;
}

pub fn render_controllers_view(
    app: &mut AppView,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> impl IntoElement {
    let win_active = window.is_window_active();
    if app.controllers.window_active && !win_active {
        app.controllers.stop_actuators();
    }
    app.controllers.window_active = win_active;

    let viewport = window.viewport_size();
    let viewport_w = f32::from(viewport.width);
    let viewport_h = f32::from(viewport.height);
    let compact = viewport_w < 780.0;
    let short = viewport_h < 720.0;

    let (controllers, active_raw) = app.controllers.active_controller();
    let active_visual = active_raw
        .as_ref()
        .map(|c| transformed_controller(c, &app.controllers));
    let phase_secs = app.controllers.preview_started.elapsed().as_secs_f32();

    let frame_3d = if app.controllers.view_3d {
        active_visual
            .as_ref()
            .and_then(|ctrl| render_cached_3d(&mut app.controllers, window, ctrl, phase_secs))
    } else {
        clear_cached_3d(&mut app.controllers, window);
        None
    };
    if active_visual.is_none() {
        clear_cached_3d(&mut app.controllers, window);
    }

    let active_name = active_raw
        .as_ref()
        .map(|c| c.name.clone())
        .unwrap_or_else(|| "Controllers".into());
    let mut title_meta = Vec::new();
    if let Some(c) = &active_raw {
        title_meta.push(format_controller_meta(c));
    }
    if controllers.len() > 1 {
        title_meta.push(format!("{} devices", controllers.len()));
    }

    let mut header_actions = div().flex().items_center().gap_2().flex_shrink_0();
    if active_raw.is_some() {
        header_actions = header_actions.child(segmented_pair(
            cx,
            "ctrl-view",
            "3D",
            "2D",
            app.controllers.view_3d,
            |this, left| this.controllers.view_3d = left,
        ));
        if app.controllers.view_3d && !compact {
            let enabled = app.controllers.use_imu;
            header_actions =
                header_actions.child(text_tab(cx, "ctrl-imu-toggle", "Motion", enabled, |this| {
                    this.controllers.use_imu = !this.controllers.use_imu
                }));
        }
    }
    if app.controllers.allow_preview {
        if app.controllers.preview {
            header_actions = header_actions
                .child(segmented_pair(
                    cx,
                    "ctrl-demo-model",
                    "PS5",
                    "PS4",
                    app.controllers.preview_model == PreviewModel::DualSense,
                    |this, ps5| {
                        this.controllers.preview_model = if ps5 {
                            PreviewModel::DualSense
                        } else {
                            PreviewModel::DualShock4
                        };
                        this.controllers.preview_colorway_idx = 0;
                        this.controllers.selected_id =
                            Some(this.controllers.preview_model.id().into());
                    },
                ))
                .child(text_tab(cx, "ctrl-demo-exit", "Exit Demo", false, |this| {
                    this.controllers.preview = false;
                    if this
                        .controllers
                        .selected_id
                        .as_deref()
                        .is_some_and(|id| id.starts_with("preview:"))
                    {
                        this.controllers.selected_id = None;
                    }
                }));
        } else {
            header_actions =
                header_actions.child(text_tab(cx, "ctrl-demo", "Demo", false, |this| {
                    this.controllers.preview = true;
                    this.controllers.preview_started = Instant::now();
                    this.controllers.selected_id = Some(this.controllers.preview_model.id().into());
                }));
        }
    }
    header_actions = header_actions.child(text_tab(cx, "ctrl-rescan", "Rescan", false, |this| {
        this.controllers.rescan();
    }));
    if let Some(c) = active_raw.as_ref().filter(|c| c.has_hid_output) {
        let id = c.id.clone();
        header_actions =
            header_actions.child(text_tab(cx, "ctrl-reset", "Reset", false, move |this| {
                this.controllers.reset_outputs(&id);
            }));
    }

    let top_bar = div()
        .w_full()
        .px_4()
        .pt(if cfg!(target_os = "macos") {
            px(30.)
        } else {
            px(12.)
        })
        .pb_3()
        .flex()
        .items_center()
        .gap_3()
        .child(
            div()
                .id("ctrl-back")
                .h(px(30.))
                .px_3()
                .rounded(px(8.))
                .hover(|d| d.bg(rgb(0x191c22)))
                .cursor_pointer()
                .flex()
                .items_center()
                .text_sm()
                .text_color(rgb(0xd7dbe2))
                .child(if compact { "‹" } else { "‹ Back" })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.show_controllers = false;
                        this.controllers.close();
                        this.editing = true;
                        cx.notify();
                    }),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xf5f7fa))
                        .truncate()
                        .child(active_name),
                )
                .child(div().text_xs().text_color(rgb(0x8f98a5)).truncate().child(
                    if title_meta.is_empty() {
                        "Controller testing and tuning".into()
                    } else {
                        title_meta.join("  ·  ")
                    },
                )),
        )
        .child(header_actions);

    let hid_error = app
        .controllers
        .hub
        .as_ref()
        .and_then(|hub| hub.snapshot().hid_error);
    let rail = render_device_rail(
        cx,
        &controllers,
        active_raw.as_ref().map(|c| c.id.as_str()),
        app.controllers.allow_preview,
        app.controllers.preview,
        compact,
        hid_error.as_deref(),
    );

    let workspace = if let (Some(raw), Some(visual)) = (active_raw.as_ref(), active_visual.as_ref())
    {
        div()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(render_stage(
                cx,
                visual,
                phase_secs,
                frame_3d,
                app.controllers.preview_colorway_idx,
                compact,
                short,
            ))
            .child(render_inspector(
                cx,
                raw,
                app.controllers.trigger_target,
                app.controllers.active_tab,
                app.controllers.deadzone_percent,
                app.controllers.swap_sticks,
                app.controllers.invert_stick_y,
                app.controllers.left_center,
                app.controllers.right_center,
                compact,
                short,
            ))
            .into_any_element()
    } else {
        render_empty_workspace(cx, app.controllers.allow_preview).into_any_element()
    };

    let body = div()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .px_3()
        .pb_3()
        .flex()
        .flex_row()
        .gap_3()
        .overflow_hidden()
        .child(rail)
        .child(workspace);

    div()
        .size_full()
        .bg(rgb(0x08090c))
        .text_color(rgb(0xf5f7fa))
        .flex()
        .flex_col()
        .track_focus(&app.focus)
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
            if this.controllers.handle_navigation_key(&event.keystroke.key) {
                cx.notify();
                cx.stop_propagation();
            }
        }))
        .child(top_bar)
        .child(body)
}

fn render_device_rail(
    cx: &Context<AppView>,
    controllers: &[ControllerState],
    active_id: Option<&str>,
    allow_preview: bool,
    preview_on: bool,
    compact: bool,
    hid_error: Option<&str>,
) -> gpui::Div {
    let rail_w = if compact { px(196.) } else { px(276.) };
    let mut list = div()
        .id("ctrl-device-list")
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_2();

    if controllers.is_empty() {
        list = list.child(
            div()
                .rounded(px(12.))
                .border_1()
                .border_color(rgb(0x252a33))
                .bg(rgb(0x111419))
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("No controllers"))
                .child(div().text_xs().text_color(rgb(0x8f98a5)).line_clamp(3).child(
                    "Connect a DualSense, DualShock 4, or standard gamepad over USB or Bluetooth.",
                ))
                .child(text_tab(cx, "rail-empty-rescan", "Rescan", false, |this| {
                    this.controllers.rescan();
                })),
        );
    } else {
        for (index, c) in controllers.iter().enumerate() {
            list = list.child(render_device_card(
                cx,
                c,
                index,
                active_id == Some(c.id.as_str()),
                compact,
            ));
        }
    }

    if let Some(error) = hid_error {
        list = list.child(
            div()
                .rounded(px(10.))
                .bg(rgb(0x2a1818))
                .border_1()
                .border_color(rgb(0x522626))
                .p_2()
                .text_xs()
                .text_color(rgb(0xff9b93))
                .line_clamp(3)
                .child(format!("HID error: {error}")),
        );
    }

    let mut footer = div().pt_2().flex().flex_col().gap_2();
    if allow_preview && !preview_on {
        footer = footer.child(text_tab(
            cx,
            "rail-demo",
            "Add Demo Controller",
            false,
            |this| {
                this.controllers.preview = true;
                this.controllers.preview_started = Instant::now();
                this.controllers.selected_id = Some(this.controllers.preview_model.id().into());
            },
        ));
    }
    if !compact {
        footer = footer.child(
            div()
                .text_xs()
                .text_color(rgb(0x626c78))
                .child("↑↓ select device · ←→ switch tab"),
        );
    }

    div()
        .w(rail_w)
        .flex_shrink_0()
        .h_full()
        .rounded(px(14.))
        .bg(rgb(0x0f1116))
        .border_1()
        .border_color(rgb(0x20252d))
        .p_3()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Devices"),
                )
                .child(
                    div()
                        .px_2()
                        .py(px(2.))
                        .rounded_full()
                        .bg(rgb(0x1a1e25))
                        .text_xs()
                        .text_color(rgb(0x9aa3af))
                        .child(controllers.len().to_string()),
                ),
        )
        .child(list)
        .child(footer)
}

fn render_device_card(
    cx: &Context<AppView>,
    c: &ControllerState,
    index: usize,
    selected: bool,
    compact: bool,
) -> impl IntoElement {
    let id = c.id.clone();
    let select_id = c.id.clone();
    let transport = c.transport.map(|t| t.label()).unwrap_or("System");
    let error = c.last_error.is_some();
    let status = if error {
        rgb(0xff453a)
    } else if c.id.starts_with("preview:") {
        rgb(0x0a84ff)
    } else {
        rgb(0x30d158)
    };
    let mut meta = div().flex().items_center().gap_1().flex_wrap();
    meta = meta.child(badge(c.kind.badge(), rgb(0x223142), rgb(0x8ec9ff)));
    meta = meta.child(badge(transport, rgb(0x20242b), rgb(0xa7afbb)));
    meta = meta.child(badge(
        format!("S{}", index + 1),
        rgb(0x20242b),
        rgb(0xa7afbb),
    ));
    if c.id.starts_with("preview:") {
        meta = meta.child(badge("Demo", rgb(0x172f4a), rgb(0x7cc4ff)));
    }
    if c.kind.is_dualsense() && !compact {
        meta = meta.child(badge("Adaptive", rgb(0x252f28), rgb(0x80e39a)));
    }

    let mut card = div()
        .id(SharedString::from(format!("ctrl-device-{id}")))
        .w_full()
        .rounded(px(12.))
        .bg(if selected {
            rgb(0x172133)
        } else {
            rgb(0x12151b)
        })
        .border_1()
        .border_color(if selected {
            rgb(0x0a84ff)
        } else {
            rgb(0x242932)
        })
        .p_3()
        .cursor_pointer()
        .hover(|d| {
            d.bg(if selected {
                rgb(0x1a2740)
            } else {
                rgb(0x171b22)
            })
        })
        .flex()
        .flex_col()
        .gap_2()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                this.controllers.selected_id = Some(select_id.clone());
                cx.notify();
            }),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().size(px(8.)).rounded_full().bg(status).flex_shrink_0())
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(0xf5f7fa))
                        .line_clamp(2)
                        .child(c.name.clone()),
                ),
        )
        .child(meta);

    if !compact {
        card = card.child(render_battery_strip(c));
    }
    if error {
        card = card.child(
            div()
                .text_xs()
                .text_color(rgb(0xff9b93))
                .truncate()
                .child(c.last_error.clone().unwrap_or_default()),
        );
    }
    card
}

fn badge(text: impl Into<String>, bg: gpui::Rgba, fg: gpui::Rgba) -> gpui::Div {
    div()
        .px(px(6.))
        .py(px(2.))
        .rounded_full()
        .bg(bg)
        .text_xs()
        .text_color(fg)
        .whitespace_nowrap()
        .child(text.into())
}

fn render_battery_strip(c: &ControllerState) -> gpui::Div {
    let frac = c.battery_percent.unwrap_or(0) as f32 / 100.0;
    let color = if c.charging {
        rgb(0x30d158)
    } else if c.battery_percent.is_some_and(|p| p <= 20) {
        rgb(0xff453a)
    } else {
        rgb(0x0a84ff)
    };
    let mut cells = div().flex_1().flex().items_center().gap(px(2.));
    for i in 0..8 {
        cells = cells.child(div().flex_1().h(px(5.)).rounded(px(2.)).bg(
            if (i as f32) < frac * 8.0 {
                color
            } else {
                rgb(0x282d36)
            },
        ));
    }
    div().flex().items_center().gap_2().child(cells).child(
        div()
            .w(px(84.))
            .text_xs()
            .text_color(rgb(0x9aa3af))
            .text_right()
            .whitespace_nowrap()
            .child(if c.charging {
                format!("{}% charge", c.battery_percent.unwrap_or(0))
            } else {
                battery_text(c)
            }),
    )
}

fn render_empty_workspace(cx: &Context<AppView>, allow_preview: bool) -> gpui::Div {
    let mut actions = div()
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .child(text_tab(
            cx,
            "workspace-rescan",
            "Rescan Devices",
            true,
            |this| this.controllers.rescan(),
        ));
    if allow_preview {
        actions = actions.child(text_tab(cx, "workspace-demo", "Open Demo", false, |this| {
            this.controllers.preview = true;
            this.controllers.preview_started = Instant::now();
            this.controllers.selected_id = Some(this.controllers.preview_model.id().into());
        }));
    }
    div()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .rounded(px(14.))
        .bg(rgb(0x0f1116))
        .border_1()
        .border_color(rgb(0x20252d))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(390.))
                .max_w_full()
                .p_5()
                .rounded(px(16.))
                .bg(rgb(0x13161c))
                .border_1()
                .border_color(rgb(0x262c35))
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .child(div().size(px(54.)).rounded_full().bg(rgb(0x0a84ff)).opacity(0.18))
                .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("Connect a controller"))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(0x9aa3af))
                        .text_center()
                        .child("USB and Bluetooth controllers appear here with live input, battery, haptics, lightbar, and calibration controls."),
                )
                .child(actions),
        )
}

fn render_stage(
    cx: &Context<AppView>,
    ctrl: &ControllerState,
    phase_secs: f32,
    frame_3d: Option<Arc<RenderImage>>,
    preview_colorway_idx: usize,
    compact: bool,
    short: bool,
) -> gpui::Div {
    let min_stage = if short { px(210.) } else { px(300.) };
    let is_3d_frame = frame_3d.is_some();
    let visual = if let Some(render_img) = frame_3d {
        div()
            .id("ctrl-3d-stage")
            .flex_1()
            .w_full()
            .min_h(min_stage)
            .cursor_grab()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                    if ev.click_count >= 2 {
                        this.controllers.orbit_yaw = -0.26;
                        this.controllers.orbit_pitch = 0.30;
                        this.controllers.dragging_3d = false;
                        this.controllers.last_drag_pos = None;
                    } else {
                        this.controllers.dragging_3d = true;
                        this.controllers.last_drag_pos =
                            Some((f32::from(ev.position.x), f32::from(ev.position.y)));
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &gpui::MouseMoveEvent, _, cx| {
                if !this.controllers.dragging_3d {
                    return;
                }
                let x = f32::from(ev.position.x);
                let y = f32::from(ev.position.y);
                if let Some((lx, ly)) = this.controllers.last_drag_pos {
                    this.controllers.orbit_yaw += (x - lx) * 0.009;
                    this.controllers.orbit_pitch =
                        (this.controllers.orbit_pitch + (y - ly) * 0.009).clamp(-1.45, 1.45);
                }
                this.controllers.last_drag_pos = Some((x, y));
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.controllers.dragging_3d = false;
                    this.controllers.last_drag_pos = None;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.controllers.dragging_3d = false;
                    this.controllers.last_drag_pos = None;
                }),
            )
            .child(img(render_img).size_full().object_fit(ObjectFit::Contain))
            .into_any_element()
    } else {
        div()
            .flex_1()
            .w_full()
            .min_h(min_stage)
            .child(render_dualsense_canvas(ctrl, phase_secs))
            .into_any_element()
    };

    let mut footer = div()
        .flex()
        .items_center()
        .gap_3()
        .flex_wrap()
        .child(trigger_meter_compact("L2", ctrl.l2_analog))
        .child(trigger_meter_compact("R2", ctrl.r2_analog))
        .child(stick_readout("Left stick", ctrl.left_stick))
        .child(stick_readout("Right stick", ctrl.right_stick));
    if ctrl.has_touchpad && !compact {
        footer = footer.child(touch_readout(ctrl));
    }

    let mut stage = div()
        .flex_1()
        .min_h(px(0.))
        .rounded(px(14.))
        .bg(rgb(0x0f1116))
        .border_1()
        .border_color(rgb(0x20252d))
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(rgb(0x1d222a))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w(px(0.))
                        .child(badge(ctrl.kind.badge(), rgb(0x223142), rgb(0x8ec9ff)))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .child(ctrl.colorway.name),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x626c78))
                        .child(if is_3d_frame {
                            "Drag to rotate · double-click to recenter"
                        } else {
                            "Live input preview"
                        }),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .px_4()
                .py_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(visual),
        );

    if ctrl.id.starts_with("preview:") {
        let palette = if ctrl.kind == ControllerKind::DualShock4 {
            DS4_PREVIEW_COLORWAYS
        } else {
            PREVIEW_COLORWAYS
        };
        let mut dots = div().flex().items_center().justify_center().gap_2().pb_1();
        for (idx, cw) in palette.iter().enumerate() {
            let selected = idx == preview_colorway_idx % palette.len();
            dots = dots.child(
                div()
                    .id(SharedString::from(format!("ctrl-cw-{idx}")))
                    .size(px(15.))
                    .rounded_full()
                    .bg(rgb(cw.shell))
                    .border_2()
                    .border_color(if selected {
                        rgb(0xffffff)
                    } else {
                        rgb(0x2a2e36)
                    })
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.controllers.preview_colorway_idx = idx;
                            cx.notify();
                        }),
                    ),
            );
        }
        stage = stage.child(dots);
    }

    stage.child(
        div()
            .px_4()
            .py_2()
            .border_t_1()
            .border_color(rgb(0x1d222a))
            .child(footer),
    )
}

fn trigger_meter_compact(label: &str, value: u8) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x8f98a5))
                .child(label.to_string()),
        )
        .child(segment_cells(
            value as f32 / 255.0,
            10,
            rgb(0x0a84ff),
            px(5.),
        ))
        .child(
            div()
                .w(px(34.))
                .text_xs()
                .text_color(rgb(0xc7cdd6))
                .child(format!(
                    "{}%",
                    ((value as f32 / 255.0) * 100.0).round() as u32
                )),
        )
}

fn segment_cells(frac: f32, count: usize, color: gpui::Rgba, height: gpui::Pixels) -> gpui::Div {
    let mut row = div().w(px(92.)).flex().items_center().gap(px(2.));
    for i in 0..count {
        row = row.child(div().flex_1().h(height).rounded(px(2.)).bg(
            if (i as f32) < frac.clamp(0.0, 1.0) * count as f32 {
                color
            } else {
                rgb(0x282d36)
            },
        ));
    }
    row
}

fn stick_readout(label: &str, stick: [f32; 2]) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x8f98a5))
                .child(label.to_string()),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(0xc7cdd6))
                .child(format!("{:+.2}, {:+.2}", stick[0], stick[1])),
        )
}

fn touch_readout(ctrl: &ControllerState) -> gpui::Div {
    let text = ctrl
        .touches
        .iter()
        .enumerate()
        .filter(|(_, t)| t.active)
        .map(|(i, t)| format!("T{} {},{}", i + 1, t.x, t.y))
        .collect::<Vec<_>>()
        .join("  ");
    div()
        .text_xs()
        .text_color(rgb(0x8f98a5))
        .child(if text.is_empty() {
            "Touch idle".into()
        } else {
            text
        })
}

#[allow(clippy::too_many_arguments)]
fn render_inspector(
    cx: &Context<AppView>,
    ctrl: &ControllerState,
    target: TriggerTarget,
    active_tab: InspectorTab,
    deadzone_percent: u8,
    swap_sticks: bool,
    invert_stick_y: bool,
    left_center: [f32; 2],
    right_center: [f32; 2],
    compact: bool,
    short: bool,
) -> gpui::Div {
    let mut tabs = div()
        .flex()
        .items_center()
        .gap_1()
        .p(px(3.))
        .rounded(px(9.))
        .bg(rgb(0x111419))
        .border_1()
        .border_color(rgb(0x22272f));
    for tab in InspectorTab::ALL {
        tabs = tabs.child(text_tab(
            cx,
            format!("inspector-tab-{}", tab.index()),
            if compact {
                tab.compact_label()
            } else {
                tab.label()
            },
            tab == active_tab,
            move |this| this.controllers.active_tab = tab,
        ));
    }

    let content = match active_tab {
        InspectorTab::Overview => {
            render_overview_tab(ctrl, deadzone_percent, left_center, right_center)
        }
        InspectorTab::Triggers => render_triggers_tab(cx, ctrl, target, compact),
        InspectorTab::Lightbar => render_lightbar_tab(cx, ctrl),
        InspectorTab::Calibration => render_calibration_tab(
            cx,
            ctrl,
            deadzone_percent,
            swap_sticks,
            invert_stick_y,
            left_center,
            right_center,
        ),
    };

    div()
        .h(if short { px(248.) } else { px(292.) })
        .flex_shrink_0()
        .rounded(px(14.))
        .bg(rgb(0x0f1116))
        .border_1()
        .border_color(rgb(0x20252d))
        .p_3()
        .flex()
        .flex_col()
        .gap_3()
        .child(tabs)
        .child(
            div()
                .id(SharedString::from(format!(
                    "ctrl-inspector-scroll-{}",
                    active_tab.index()
                )))
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .pr_1()
                .child(content),
        )
}

fn render_overview_tab(
    ctrl: &ControllerState,
    deadzone_percent: u8,
    left_center: [f32; 2],
    right_center: [f32; 2],
) -> gpui::Div {
    let adjusted_l = calibrated_stick(ctrl.left_stick, left_center, deadzone_percent);
    let adjusted_r = calibrated_stick(ctrl.right_stick, right_center, deadzone_percent);
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .gap_3()
                .flex_wrap()
                .child(info_card(
                    "Device",
                    vec![
                        ("Model", ctrl.kind.badge().into()),
                        (
                            "Sony HID",
                            if ctrl.kind.is_playstation() {
                                "Supported".into()
                            } else {
                                "Generic".into()
                            },
                        ),
                        ("Colorway", ctrl.colorway.name.into()),
                        (
                            "Serial",
                            ctrl.serial.clone().unwrap_or_else(|| "Not exposed".into()),
                        ),
                        ("Firmware", "Not exposed by HID".into()),
                    ],
                ))
                .child(info_card(
                    "Connection",
                    vec![
                        (
                            "Transport",
                            ctrl.transport.map(|t| t.label()).unwrap_or("System").into(),
                        ),
                        (
                            "Input rate",
                            if ctrl.poll_hz > 0 {
                                format!("{} Hz", ctrl.poll_hz)
                            } else {
                                "Idle".into()
                            },
                        ),
                        ("Battery", battery_text(ctrl)),
                        (
                            "HID output",
                            if ctrl.has_hid_output {
                                "Available".into()
                            } else {
                                "Unavailable".into()
                            },
                        ),
                    ],
                )),
        )
        .child(
            div()
                .rounded(px(10.))
                .bg(rgb(0x13161c))
                .border_1()
                .border_color(rgb(0x252a33))
                .p_3()
                .flex()
                .flex_col()
                .gap_3()
                .child(section_header(
                    "Live input",
                    "Buttons, sticks, triggers, touchpad, and motion",
                ))
                .child(
                    div()
                        .flex()
                        .gap_4()
                        .flex_wrap()
                        .child(stick_plot("Left stick", ctrl.left_stick, adjusted_l))
                        .child(stick_plot("Right stick", ctrl.right_stick, adjusted_r))
                        .child(trigger_column(ctrl))
                        .when(ctrl.has_touchpad, |d| d.child(touchpad_plot(ctrl))),
                )
                .child(button_grid(ctrl))
                .when(ctrl.has_imu, |d| d.child(imu_row(ctrl))),
        )
}

fn info_card(title: &str, rows: Vec<(&str, String)>) -> gpui::Div {
    let mut body = div().flex().flex_col().gap_2();
    for (label, value) in rows {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .w(px(78.))
                        .text_xs()
                        .text_color(rgb(0x8f98a5))
                        .child(label.to_string()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_xs()
                        .text_color(rgb(0xe6eaf0))
                        .truncate()
                        .child(value),
                ),
        );
    }
    div()
        .flex_1()
        .min_w(px(250.))
        .max_w_full()
        .rounded(px(10.))
        .bg(rgb(0x13161c))
        .border_1()
        .border_color(rgb(0x252a33))
        .p_3()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(title.to_string()),
        )
        .child(body)
}

fn section_header(title: &str, subtitle: &str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(1.))
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(title.to_string()),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x8f98a5))
                .child(subtitle.to_string()),
        )
}

fn stick_plot(label: &str, raw: [f32; 2], adjusted: [f32; 2]) -> gpui::Div {
    let dot = |stick: [f32; 2], color: gpui::Rgba, size: f32| {
        div()
            .absolute()
            .left(px(30.0 + stick[0].clamp(-1.0, 1.0) * 25.0 - size / 2.0))
            .top(px(30.0 - stick[1].clamp(-1.0, 1.0) * 25.0 - size / 2.0))
            .size(px(size))
            .rounded_full()
            .bg(color)
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x8f98a5))
                .child(label.to_string()),
        )
        .child(
            div()
                .relative()
                .size(px(60.))
                .rounded_full()
                .bg(rgb(0x191d24))
                .border_1()
                .border_color(rgb(0x2a3039))
                .child(dot(raw, rgb(0x525c68), 7.0))
                .child(dot(adjusted, rgb(0x0a84ff), 9.0)),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(0xc7cdd6))
                .child(format!("{:+.2}, {:+.2}", adjusted[0], adjusted[1])),
        )
}

fn trigger_column(ctrl: &ControllerState) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_xs().text_color(rgb(0x8f98a5)).child("Triggers"))
        .child(trigger_meter_compact("L2", ctrl.l2_analog))
        .child(trigger_meter_compact("R2", ctrl.r2_analog))
        .child(div().text_xs().text_color(rgb(0x626c78)).child(format!(
            "L {} · R {}",
            ctrl.output.left_trigger.label(),
            ctrl.output.right_trigger.label()
        )))
}

fn touchpad_plot(ctrl: &ControllerState) -> gpui::Div {
    let mut pad = div()
        .relative()
        .w(px(110.))
        .h(px(62.))
        .rounded(px(8.))
        .bg(rgb(0x191d24))
        .border_1()
        .border_color(rgb(0x2a3039));
    for touch in ctrl.touches {
        if touch.active {
            pad = pad.child(
                div()
                    .absolute()
                    .left(px(4.0 + touch.norm_x() * 96.0))
                    .top(px(4.0 + touch.norm_y() * 48.0))
                    .size(px(8.))
                    .rounded_full()
                    .bg(rgb(0x0a84ff)),
            );
        }
    }
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_xs().text_color(rgb(0x8f98a5)).child("Touchpad"))
        .child(pad)
}

fn button_grid(ctrl: &ControllerState) -> gpui::Div {
    let b = &ctrl.buttons;
    let items = [
        ("Cross", b.cross),
        ("Circle", b.circle),
        ("Square", b.square),
        ("Triangle", b.triangle),
        ("L1", b.l1),
        ("R1", b.r1),
        ("L2", b.l2),
        ("R2", b.r2),
        ("L3", b.l3),
        ("R3", b.r3),
        ("Create", b.create),
        ("Options", b.options),
        ("PS", b.ps),
        ("Pad", b.touchpad),
        ("Mute", b.mute),
        ("↑", b.dpad_up),
        ("↓", b.dpad_down),
        ("←", b.dpad_left),
        ("→", b.dpad_right),
    ];
    let mut grid = div().flex().flex_wrap().gap_1();
    for (label, pressed) in items {
        grid = grid.child(
            div()
                .px_2()
                .py(px(3.))
                .rounded(px(6.))
                .bg(if pressed {
                    rgb(0x0a84ff)
                } else {
                    rgb(0x1b1f26)
                })
                .border_1()
                .border_color(if pressed {
                    rgb(0x66b8ff)
                } else {
                    rgb(0x282e37)
                })
                .text_xs()
                .text_color(if pressed {
                    rgb(0xffffff)
                } else {
                    rgb(0x8f98a5)
                })
                .child(label),
        );
    }
    grid
}

fn imu_row(ctrl: &ControllerState) -> gpui::Div {
    div()
        .flex()
        .gap_3()
        .flex_wrap()
        .child(div().text_xs().text_color(rgb(0x8f98a5)).child(format!(
            "Gyro {:+.2} {:+.2} {:+.2} rad/s",
            ctrl.imu.gyro[0], ctrl.imu.gyro[1], ctrl.imu.gyro[2]
        )))
        .child(div().text_xs().text_color(rgb(0x8f98a5)).child(format!(
            "Accel {:+.2} {:+.2} {:+.2} g",
            ctrl.imu.accel[0], ctrl.imu.accel[1], ctrl.imu.accel[2]
        )))
}

fn trigger_preset_active(current: TriggerEffect, preset: TriggerEffect) -> bool {
    match preset {
        TriggerEffect::Off => matches!(current, TriggerEffect::Off),
        TriggerEffect::Feedback { strength, .. } if strength <= 4 => {
            matches!(current, TriggerEffect::Feedback { strength: current, .. } if current <= 4)
        }
        TriggerEffect::Feedback { .. } => {
            matches!(current, TriggerEffect::Feedback { strength: current, .. } if current > 4)
        }
        TriggerEffect::Weapon { .. } => matches!(current, TriggerEffect::Weapon { .. }),
        TriggerEffect::Vibration { .. } => matches!(current, TriggerEffect::Vibration { .. }),
        TriggerEffect::Bow { .. } => matches!(current, TriggerEffect::Bow { .. }),
        TriggerEffect::SlopeFeedback { .. } => {
            matches!(current, TriggerEffect::SlopeFeedback { .. })
        }
    }
}

fn render_triggers_tab(
    cx: &Context<AppView>,
    ctrl: &ControllerState,
    target: TriggerTarget,
    compact: bool,
) -> gpui::Div {
    let hid = ctrl.has_hid_output;
    let is_ds = ctrl.has_adaptive_triggers;
    let out = ctrl.output;
    let id = ctrl.id.clone();
    let current_effect = match target {
        TriggerTarget::Right => out.right_trigger,
        TriggerTarget::Left | TriggerTarget::Both => out.left_trigger,
    };

    let mut targets = div().flex().items_center().gap_1();
    for (label, value) in [
        ("Both", TriggerTarget::Both),
        ("L2", TriggerTarget::Left),
        ("R2", TriggerTarget::Right),
    ] {
        targets = targets.child(text_tab(
            cx,
            format!("trig-target-{label}"),
            label,
            target == value,
            move |this| this.controllers.trigger_target = value,
        ));
    }

    let presets = [
        ("Off", TriggerEffect::Off),
        (
            "Soft",
            TriggerEffect::Feedback {
                position: 2,
                strength: 3,
            },
        ),
        (
            "Rigid",
            TriggerEffect::Feedback {
                position: 0,
                strength: 8,
            },
        ),
        (
            "Weapon",
            TriggerEffect::Weapon {
                start: 2,
                end: 6,
                strength: 7,
            },
        ),
        (
            "Pulse",
            TriggerEffect::Vibration {
                position: 1,
                amplitude: 7,
                frequency: 28,
            },
        ),
        (
            "Bow",
            TriggerEffect::Bow {
                start: 1,
                end: 6,
                strength: 6,
                snap_force: 7,
            },
        ),
        (
            "Slope",
            TriggerEffect::SlopeFeedback {
                start: 1,
                end: 8,
                start_strength: 2,
                end_strength: 8,
            },
        ),
    ];
    let mut preset_row = div().flex().flex_wrap().gap_1();
    for (label, effect) in presets {
        preset_row = preset_row.child(trigger_preset_tab(
            cx,
            &format!("tp-{label}"),
            label,
            trigger_preset_active(current_effect, effect),
            &id,
            out,
            target,
            is_ds,
            effect,
        ));
    }
    let params = render_trigger_params(cx, current_effect, &id, out, target, is_ds, rgb(0x8f98a5));

    let id_test = id.clone();
    let id_l = id.clone();
    let id_r = id.clone();
    let id_b = id.clone();
    let id_s = id.clone();
    let mut stop_out = out;
    stop_out.rumble_left = 0;
    stop_out.rumble_right = 0;

    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .rounded(px(10.))
                .bg(rgb(0x13161c))
                .border_1()
                .border_color(rgb(0x252a33))
                .p_3()
                .opacity(if is_ds { 1.0 } else { 0.48 })
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .when(!compact, |d| d.items_center().justify_between())
                        .when(compact, |d| d.flex_col().items_start())
                        .gap_2()
                        .child(section_header(
                            "Adaptive triggers",
                            "Resistance profiles are written for a finite test or held until reset",
                        ))
                        .child(targets),
                )
                .child(preset_row)
                .when_some(params, |d, p| d.child(p))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(text_tab(
                            cx,
                            "trigger-safe-test",
                            "Test Trigger (400 ms)",
                            false,
                            move |this| {
                                if is_ds {
                                    this.controllers.pulse_triggers(
                                        &id_test,
                                        this.controllers.trigger_target,
                                        400,
                                    );
                                }
                            },
                        ))
                        .child(div().text_xs().text_color(rgb(0x626c78)).child(if is_ds {
                            "Finite pulse; outputs stop automatically"
                        } else {
                            "Requires DualSense adaptive triggers"
                        })),
                ),
        )
        .child(
            div()
                .rounded(px(10.))
                .bg(rgb(0x13161c))
                .border_1()
                .border_color(rgb(0x252a33))
                .p_3()
                .opacity(if hid { 1.0 } else { 0.48 })
                .flex()
                .flex_col()
                .gap_3()
                .child(section_header(
                    "Haptics",
                    "Fine motor levels and finite safe test pulses",
                ))
                .child(rumble_bar(
                    cx,
                    "L",
                    out.rumble_left,
                    &id,
                    out,
                    hid,
                    true,
                    rgb(0x8f98a5),
                ))
                .child(rumble_bar(
                    cx,
                    "R",
                    out.rumble_right,
                    &id,
                    out,
                    hid,
                    false,
                    rgb(0x8f98a5),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .flex_wrap()
                        .child(text_tab(cx, "rumble-pl", "Pulse L", false, move |this| {
                            if hid {
                                this.controllers.pulse_rumble(&id_l, 220, 0, 350);
                            }
                        }))
                        .child(text_tab(cx, "rumble-pr", "Pulse R", false, move |this| {
                            if hid {
                                this.controllers.pulse_rumble(&id_r, 0, 220, 350);
                            }
                        }))
                        .child(text_tab(
                            cx,
                            "rumble-pb",
                            "Pulse Both",
                            false,
                            move |this| {
                                if hid {
                                    this.controllers.pulse_rumble(&id_b, 255, 255, 450);
                                }
                            },
                        ))
                        .child(text_tab(cx, "rumble-stop", "Stop", false, move |this| {
                            if hid {
                                this.controllers.apply_output(&id_s, stop_out);
                            }
                        })),
                ),
        )
}

fn render_lightbar_tab(cx: &Context<AppView>, ctrl: &ControllerState) -> gpui::Div {
    let hid = ctrl.has_hid_output;
    let is_ds = ctrl.has_adaptive_triggers;
    let out = ctrl.output;
    let id = ctrl.id.clone();
    let presets: [([u8; 3], &str); 8] = [
        ([0x00, 0x66, 0xff], "blue"),
        ([0xff, 0xff, 0xff], "white"),
        ([0xff, 0x3b, 0x30], "red"),
        ([0x1e, 0xd7, 0x76], "green"),
        ([0x9b, 0x59, 0xff], "violet"),
        ([0xff, 0x9f, 0x0a], "amber"),
        ([0x00, 0xd4, 0xff], "cyan"),
        ([0x00, 0x00, 0x00], "off"),
    ];
    let mut swatches = div().flex().items_center().gap_2().flex_wrap();
    for (color, name) in presets {
        let active = !ctrl.rainbow && out.lightbar_rgb == color;
        let id_c = id.clone();
        let mut next = out;
        next.lightbar_rgb = color;
        swatches = swatches.child(
            div()
                .id(SharedString::from(format!("sw-{name}")))
                .size(px(24.))
                .rounded_full()
                .bg(rgb(scaled_rgb_u32(color, 1.0)))
                .border_2()
                .border_color(if active { rgb(0xffffff) } else { rgb(0x2a2e35) })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if hid {
                            this.controllers.set_rainbow(&id_c, false);
                            this.controllers.apply_output(&id_c, next);
                            cx.notify();
                        }
                    }),
                ),
        );
    }

    let id_rb = id.clone();
    let rb = ctrl.rainbow;
    let mut player_dots = div().flex().items_center().gap_2();
    for i in 0..5u8 {
        let bit = 1u8 << i;
        let on = (out.player_leds & bit) != 0;
        let id_c = id.clone();
        let mut next = out;
        next.player_leds ^= bit;
        player_dots = player_dots.child(
            div()
                .id(SharedString::from(format!("pled-{i}")))
                .size(px(18.))
                .rounded_full()
                .bg(if on { rgb(0xf2f4f7) } else { rgb(0x272a33) })
                .border_1()
                .border_color(if on { rgb(0xffffff) } else { rgb(0x2c313a) })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if hid && is_ds {
                            this.controllers.apply_output(&id_c, next);
                            cx.notify();
                        }
                    }),
                ),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .rounded(px(10.))
                .bg(rgb(0x13161c))
                .border_1()
                .border_color(rgb(0x252a33))
                .p_3()
                .opacity(if hid { 1.0 } else { 0.48 })
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(section_header(
                            "Lightbar",
                            "Preset colors, custom RGB, brightness, and rainbow cycle",
                        ))
                        .child(toggle_switch(cx, "lb-rainbow", rb, move |this| {
                            if hid {
                                this.controllers.set_rainbow(&id_rb, !rb);
                            }
                        })),
                )
                .child(swatches)
                .child(color_channel_bar(
                    cx,
                    "Red",
                    "red",
                    out.lightbar_rgb[0],
                    &id,
                    out,
                    hid,
                    0,
                ))
                .child(color_channel_bar(
                    cx,
                    "Green",
                    "green",
                    out.lightbar_rgb[1],
                    &id,
                    out,
                    hid,
                    1,
                ))
                .child(color_channel_bar(
                    cx,
                    "Blue",
                    "blue",
                    out.lightbar_rgb[2],
                    &id,
                    out,
                    hid,
                    2,
                ))
                .when(is_ds, |d| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x8f98a5))
                                    .child("Brightness"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(brightness_tab(
                                        cx,
                                        &id,
                                        out,
                                        hid && is_ds,
                                        "High",
                                        LightbarBrightness::High,
                                    ))
                                    .child(brightness_tab(
                                        cx,
                                        &id,
                                        out,
                                        hid && is_ds,
                                        "Med",
                                        LightbarBrightness::Medium,
                                    ))
                                    .child(brightness_tab(
                                        cx,
                                        &id,
                                        out,
                                        hid && is_ds,
                                        "Low",
                                        LightbarBrightness::Low,
                                    )),
                            ),
                    )
                }),
        )
        .child(
            div()
                .rounded(px(10.))
                .bg(rgb(0x13161c))
                .border_1()
                .border_color(rgb(0x252a33))
                .p_3()
                .opacity(if hid && is_ds { 1.0 } else { 0.48 })
                .flex()
                .flex_col()
                .gap_3()
                .child(section_header(
                    "Player & mute LEDs",
                    "Slot indication and microphone status light",
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x8f98a5))
                                .child("Player LEDs"),
                        )
                        .child(player_dots),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_xs().text_color(rgb(0x8f98a5)).child("Mute LED"))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(mute_tab(
                                    cx,
                                    &id,
                                    out,
                                    hid && is_ds,
                                    "Off",
                                    MuteLedMode::Off,
                                ))
                                .child(mute_tab(
                                    cx,
                                    &id,
                                    out,
                                    hid && is_ds,
                                    "Solid",
                                    MuteLedMode::Solid,
                                ))
                                .child(mute_tab(
                                    cx,
                                    &id,
                                    out,
                                    hid && is_ds,
                                    "Pulse",
                                    MuteLedMode::Pulse,
                                )),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn color_channel_bar(
    cx: &Context<AppView>,
    label: &str,
    prefix: &str,
    value: u8,
    ctrl_id: &str,
    out: DualSenseOutput,
    enabled: bool,
    channel: usize,
) -> gpui::Div {
    let active_step = ((value as f32 / 255.0) * 10.0).round() as u8;
    let mut track = div().flex_1().flex().items_center().gap(px(2.));
    for step in 0..=10u8 {
        let id_c = ctrl_id.to_string();
        let mut next = out;
        next.lightbar_rgb[channel] = ((step as f32 / 10.0) * 255.0).round() as u8;
        track = track.child(
            div()
                .id(SharedString::from(format!("cc-{prefix}-{step}")))
                .flex_1()
                .h(px(7.))
                .rounded(px(2.))
                .bg(if step <= active_step && value > 0 {
                    rgb(0x0a84ff)
                } else {
                    rgb(0x272a33)
                })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if enabled {
                            this.controllers.apply_output(&id_c, next);
                            cx.notify();
                        }
                    }),
                ),
        );
    }
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(48.))
                .text_xs()
                .text_color(rgb(0x8f98a5))
                .child(label.to_string()),
        )
        .child(track)
        .child(
            div()
                .w(px(30.))
                .text_xs()
                .text_color(rgb(0xc7cdd6))
                .text_right()
                .child(value.to_string()),
        )
}

fn render_calibration_tab(
    cx: &Context<AppView>,
    ctrl: &ControllerState,
    deadzone_percent: u8,
    swap_sticks: bool,
    invert_stick_y: bool,
    left_center: [f32; 2],
    right_center: [f32; 2],
) -> gpui::Div {
    let adjusted_l = calibrated_stick(ctrl.left_stick, left_center, deadzone_percent);
    let adjusted_r = calibrated_stick(ctrl.right_stick, right_center, deadzone_percent);
    let raw_left_center = ctrl.left_stick;
    let raw_right_center = ctrl.right_stick;
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .rounded(px(10.))
                .bg(rgb(0x13161c))
                .border_1()
                .border_color(rgb(0x252a33))
                .p_3()
                .flex()
                .flex_col()
                .gap_3()
                .child(section_header("Deadzone", "Radial deadzone applied to the hub visualizer and diagnostics"))
                .child(ui_step_bar(cx, "Deadzone", "dz", deadzone_percent / 3, deadzone_percent, 0, 10, move |this, v| {
                    this.controllers.deadzone_percent = v * 3;
                }))
                .child(
                    div()
                        .flex()
                        .gap_4()
                        .flex_wrap()
                        .child(stick_plot("Left adjusted", ctrl.left_stick, adjusted_l))
                        .child(stick_plot("Right adjusted", ctrl.right_stick, adjusted_r)),
                ),
        )
        .child(
            div()
                .rounded(px(10.))
                .bg(rgb(0x13161c))
                .border_1()
                .border_color(rgb(0x252a33))
                .p_3()
                .flex()
                .flex_col()
                .gap_3()
                .child(section_header("Neutral calibration", "Capture the current stick positions as local visual center points"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(text_tab(cx, "cal-capture", "Capture Neutral", false, move |this| {
                            this.controllers.left_center = raw_left_center;
                            this.controllers.right_center = raw_right_center;
                        }))
                        .child(text_tab(cx, "cal-reset", "Reset Calibration", false, |this| {
                            this.controllers.left_center = [0.0, 0.0];
                            this.controllers.right_center = [0.0, 0.0];
                            this.controllers.deadzone_percent = 0;
                        }))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x626c78))
                                .child(format!("Centers L {:+.2},{:+.2} · R {:+.2},{:+.2}", left_center[0], left_center[1], right_center[0], right_center[1])),
                        ),
                ),
        )
        .child(
            div()
                .rounded(px(10.))
                .bg(rgb(0x13161c))
                .border_1()
                .border_color(rgb(0x252a33))
                .p_3()
                .flex()
                .flex_col()
                .gap_3()
                .child(section_header("Visualizer mapping", "Preview-only remapping; host forwarding continues to use raw controller input"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(toggle_row(cx, "map-swap", "Swap sticks", swap_sticks, |this, on| {
                            this.controllers.swap_sticks = on;
                        }))
                        .child(toggle_row(cx, "map-invert", "Invert stick Y", invert_stick_y, |this, on| {
                            this.controllers.invert_stick_y = on;
                        })),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x626c78))
                        .child("Standard PlayStation mapping: Cross/Circle/Square/Triangle, shoulders, analog triggers, Create/Options, PS, touchpad."),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn ui_step_bar(
    cx: &Context<AppView>,
    label: &str,
    prefix: &str,
    value: u8,
    display_value: u8,
    min: u8,
    max: u8,
    apply: impl Fn(&mut AppView, u8) + Copy + 'static,
) -> gpui::Div {
    let mut track = div().flex_1().flex().items_center().gap(px(2.));
    for v in min..=max {
        track = track.child(
            div()
                .id(SharedString::from(format!("{prefix}-{v}")))
                .flex_1()
                .h(px(7.))
                .rounded(px(2.))
                .bg(if v <= value && display_value > 0 {
                    rgb(0x0a84ff)
                } else {
                    rgb(0x272a33)
                })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        apply(this, v);
                        cx.notify();
                    }),
                ),
        );
    }
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(72.))
                .text_xs()
                .text_color(rgb(0x8f98a5))
                .child(label.to_string()),
        )
        .child(track)
        .child(
            div()
                .w(px(34.))
                .text_xs()
                .text_color(rgb(0xc7cdd6))
                .text_right()
                .child(format!("{display_value}%")),
        )
}

fn toggle_row(
    cx: &Context<AppView>,
    id: &str,
    label: &str,
    on: bool,
    apply: impl Fn(&mut AppView, bool) + Copy + 'static,
) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(toggle_switch(cx, format!("toggle-{id}"), on, move |this| {
            apply(this, !on)
        }))
        .child(
            div()
                .text_xs()
                .text_color(rgb(0xc7cdd6))
                .child(label.to_string()),
        )
}

fn segmented_pair(
    cx: &Context<AppView>,
    id: &str,
    left_label: &str,
    right_label: &str,
    left_active: bool,
    apply: impl Fn(&mut AppView, bool) + Copy + 'static,
) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .p(px(2.))
        .rounded(px(8.))
        .bg(rgb(0x111419))
        .border_1()
        .border_color(rgb(0x22272f))
        .child(text_tab(
            cx,
            format!("{id}-left"),
            left_label,
            left_active,
            move |this| apply(this, true),
        ))
        .child(text_tab(
            cx,
            format!("{id}-right"),
            right_label,
            !left_active,
            move |this| apply(this, false),
        ))
}

fn toggle_switch(
    cx: &Context<AppView>,
    id: impl Into<SharedString>,
    on: bool,
    f: impl Fn(&mut AppView) + 'static,
) -> impl IntoElement {
    div()
        .id(id.into())
        .w(px(34.))
        .h(px(19.))
        .p(px(2.))
        .rounded_full()
        .bg(if on { rgb(0x4f46e5) } else { rgb(0x272a32) })
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_end()
        .when(!on, |d| d.justify_start())
        .child(div().size(px(15.)).rounded_full().bg(rgb(0xf8fafc)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                f(this);
                cx.notify();
            }),
        )
}

fn text_tab(
    cx: &Context<AppView>,
    id: impl Into<SharedString>,
    label: &str,
    active: bool,
    f: impl Fn(&mut AppView) + 'static,
) -> impl IntoElement {
    div()
        .id(id.into())
        .flex()
        .items_center()
        .justify_center()
        .h(px(28.))
        .px_3()
        .rounded(px(7.))
        .bg(if active { rgb(0x0a84ff) } else { rgb(0x161a20) })
        .border_1()
        .border_color(if active { rgb(0x3ba4ff) } else { rgb(0x252b34) })
        .hover(|d| d.bg(if active { rgb(0x2a96ff) } else { rgb(0x1d222a) }))
        .cursor_pointer()
        .text_xs()
        .whitespace_nowrap()
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active { rgb(0xffffff) } else { rgb(0xa7afbb) })
        .child(label.to_string())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                f(this);
                cx.notify();
            }),
        )
}

fn brightness_tab(
    cx: &Context<AppView>,
    id: &str,
    out: DualSenseOutput,
    enabled: bool,
    label: &str,
    mode: LightbarBrightness,
) -> impl IntoElement {
    let id_c = id.to_string();
    let mut next = out;
    next.lightbar_brightness = mode;
    text_tab(
        cx,
        format!("br-{label}"),
        label,
        out.lightbar_brightness == mode,
        move |this| {
            if enabled {
                this.controllers.apply_output(&id_c, next);
            }
        },
    )
}

fn mute_tab(
    cx: &Context<AppView>,
    id: &str,
    out: DualSenseOutput,
    enabled: bool,
    label: &str,
    mode: MuteLedMode,
) -> impl IntoElement {
    let id_c = id.to_string();
    let mut next = out;
    next.mute_led = mode;
    text_tab(
        cx,
        format!("mu-{label}"),
        label,
        out.mute_led == mode,
        move |this| {
            if enabled {
                this.controllers.apply_output(&id_c, next);
            }
        },
    )
}

fn apply_trigger_effect(
    out: DualSenseOutput,
    target: TriggerTarget,
    effect: TriggerEffect,
) -> DualSenseOutput {
    let mut next = out;
    match target {
        TriggerTarget::Both => {
            next.left_trigger = effect;
            next.right_trigger = effect;
        }
        TriggerTarget::Left => next.left_trigger = effect,
        TriggerTarget::Right => next.right_trigger = effect,
    }
    next
}

#[allow(clippy::too_many_arguments)]
fn trigger_preset_tab(
    cx: &Context<AppView>,
    id: &str,
    label: &str,
    active: bool,
    ctrl_id: &str,
    out: DualSenseOutput,
    target: TriggerTarget,
    enabled: bool,
    effect: TriggerEffect,
) -> impl IntoElement {
    let id_c = ctrl_id.to_string();
    let next = apply_trigger_effect(out, target, effect);
    text_tab(cx, id.to_string(), label, active, move |this| {
        if enabled {
            this.controllers.apply_output(&id_c, next);
        }
    })
}

fn render_trigger_params(
    cx: &Context<AppView>,
    effect: TriggerEffect,
    ctrl_id: &str,
    out: DualSenseOutput,
    target: TriggerTarget,
    enabled: bool,
    muted: gpui::Rgba,
) -> Option<gpui::Div> {
    match effect {
        TriggerEffect::Off => None,
        TriggerEffect::Feedback { position, strength } => Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(step_bar(
                    cx,
                    "Start",
                    "fb-pos",
                    position,
                    0,
                    9,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Feedback {
                                position: v,
                                strength,
                            },
                        )
                    },
                ))
                .child(step_bar(
                    cx,
                    "Force",
                    "fb-str",
                    strength,
                    1,
                    8,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Feedback {
                                position,
                                strength: v,
                            },
                        )
                    },
                )),
        ),
        TriggerEffect::Weapon {
            start,
            end,
            strength,
        } => Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(step_bar(
                    cx,
                    "Start",
                    "wp-s",
                    start,
                    2,
                    7,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Weapon {
                                start: v,
                                end: end.max(v + 1).min(8),
                                strength,
                            },
                        )
                    },
                ))
                .child(step_bar(
                    cx,
                    "Break",
                    "wp-e",
                    end,
                    3,
                    8,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Weapon {
                                start: start.min(v.saturating_sub(1)).max(2),
                                end: v,
                                strength,
                            },
                        )
                    },
                ))
                .child(step_bar(
                    cx,
                    "Force",
                    "wp-f",
                    strength,
                    1,
                    8,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Weapon {
                                start,
                                end,
                                strength: v,
                            },
                        )
                    },
                )),
        ),
        TriggerEffect::Vibration {
            position,
            amplitude,
            frequency,
        } => {
            let freq_step = ((frequency as f32 / 60.0) * 8.0).round().clamp(1.0, 8.0) as u8;
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(step_bar(
                        cx,
                        "Start",
                        "vb-p",
                        position,
                        0,
                        9,
                        ctrl_id,
                        enabled,
                        muted,
                        move |v| {
                            apply_trigger_effect(
                                out,
                                target,
                                TriggerEffect::Vibration {
                                    position: v,
                                    amplitude,
                                    frequency,
                                },
                            )
                        },
                    ))
                    .child(step_bar(
                        cx,
                        "Force",
                        "vb-a",
                        amplitude,
                        1,
                        8,
                        ctrl_id,
                        enabled,
                        muted,
                        move |v| {
                            apply_trigger_effect(
                                out,
                                target,
                                TriggerEffect::Vibration {
                                    position,
                                    amplitude: v,
                                    frequency,
                                },
                            )
                        },
                    ))
                    .child(step_bar(
                        cx,
                        "Rate",
                        "vb-f",
                        freq_step,
                        1,
                        8,
                        ctrl_id,
                        enabled,
                        muted,
                        move |v| {
                            let hz = ((v as f32 / 8.0) * 60.0).round().clamp(5.0, 60.0) as u8;
                            apply_trigger_effect(
                                out,
                                target,
                                TriggerEffect::Vibration {
                                    position,
                                    amplitude,
                                    frequency: hz,
                                },
                            )
                        },
                    )),
            )
        }
        TriggerEffect::Bow {
            start,
            end,
            strength,
            snap_force,
        } => Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(step_bar(
                    cx,
                    "Start",
                    "bw-s",
                    start,
                    0,
                    7,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Bow {
                                start: v,
                                end: end.max(v + 1).min(8),
                                strength,
                                snap_force,
                            },
                        )
                    },
                ))
                .child(step_bar(
                    cx,
                    "Pull",
                    "bw-f",
                    strength,
                    1,
                    8,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Bow {
                                start,
                                end,
                                strength: v,
                                snap_force,
                            },
                        )
                    },
                ))
                .child(step_bar(
                    cx,
                    "Snap",
                    "bw-k",
                    snap_force,
                    1,
                    8,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Bow {
                                start,
                                end,
                                strength,
                                snap_force: v,
                            },
                        )
                    },
                )),
        ),
        TriggerEffect::SlopeFeedback {
            start,
            end,
            start_strength,
            end_strength,
        } => Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(step_bar(
                    cx,
                    "From",
                    "sl-s",
                    start_strength,
                    1,
                    8,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::SlopeFeedback {
                                start,
                                end,
                                start_strength: v,
                                end_strength,
                            },
                        )
                    },
                ))
                .child(step_bar(
                    cx,
                    "To",
                    "sl-e",
                    end_strength,
                    1,
                    8,
                    ctrl_id,
                    enabled,
                    muted,
                    move |v| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::SlopeFeedback {
                                start,
                                end,
                                start_strength,
                                end_strength: v,
                            },
                        )
                    },
                )),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn step_bar(
    cx: &Context<AppView>,
    label: &str,
    prefix: &str,
    value: u8,
    min: u8,
    max: u8,
    ctrl_id: &str,
    enabled: bool,
    muted: gpui::Rgba,
    build: impl Fn(u8) -> DualSenseOutput + Copy + 'static,
) -> impl IntoElement {
    let mut track = div().flex_1().flex().items_center().gap(px(2.));
    for v in min..=max {
        let filled = v <= value;
        let id_c = ctrl_id.to_string();
        track = track.child(
            div()
                .id(SharedString::from(format!("{prefix}-{v}")))
                .flex_1()
                .h(px(6.))
                .rounded(px(2.))
                .bg(if filled { rgb(0x57adff) } else { rgb(0x272a33) })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if enabled {
                            this.controllers.apply_output(&id_c, build(v));
                            cx.notify();
                        }
                    }),
                ),
        );
    }
    div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(40.))
                .text_xs()
                .text_color(muted)
                .child(label.to_string()),
        )
        .child(track)
        .child(
            div()
                .w(px(16.))
                .text_xs()
                .text_color(rgb(0xa4abb5))
                .child(format!("{value}")),
        )
}

#[allow(clippy::too_many_arguments)]
fn rumble_bar(
    cx: &Context<AppView>,
    label: &str,
    value: u8,
    id: &str,
    out: DualSenseOutput,
    enabled: bool,
    is_left: bool,
    muted: gpui::Rgba,
) -> impl IntoElement {
    let steps = 11usize;
    let active_step = ((value as f32 / 255.0) * 10.0).round() as usize;
    let mut track = div().flex_1().flex().items_center().gap(px(2.));
    for s in 0..steps {
        let filled = s <= active_step && value > 0;
        let next_val = ((s as f32 / 10.0) * 255.0).round() as u8;
        let id_c = id.to_string();
        let mut next = out;
        if is_left {
            next.rumble_left = next_val;
        } else {
            next.rumble_right = next_val;
        }
        track = track.child(
            div()
                .id(SharedString::from(format!(
                    "rb-{}-{s}",
                    if is_left { "l" } else { "r" }
                )))
                .flex_1()
                .h(px(6.))
                .rounded(px(2.))
                .bg(if filled { rgb(0xf2f4f7) } else { rgb(0x272a33) })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if enabled {
                            this.controllers.apply_output(&id_c, next);
                            cx.notify();
                        }
                    }),
                ),
        );
    }
    let pct = ((value as f32 / 255.0) * 100.0).round() as u32;
    div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(14.))
                .text_xs()
                .text_color(muted)
                .child(label.to_string()),
        )
        .child(track)
        .child(
            div()
                .w(px(32.))
                .text_xs()
                .text_color(rgb(0xa4abb5))
                .child(format!("{pct:3}%")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dualsense::{DualSenseColorway, Transport};

    fn sample_controller(id: &str) -> ControllerState {
        let mut c = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::WHITE,
        );
        c.id = id.into();
        c
    }

    #[test]
    fn format_controller_meta_includes_transport_battery_and_poll_hz() {
        let mut c = sample_controller("hid:test");
        c.transport = Some(Transport::Usb);
        c.battery_percent = Some(85);
        c.charging = true;
        c.poll_hz = 250;
        assert_eq!(
            format_controller_meta(&c),
            "White · USB · 85% charging · 250 Hz"
        );

        c.charging = false;
        c.poll_hz = 0;
        c.transport = None;
        assert_eq!(format_controller_meta(&c), "White · 85%");
    }

    #[test]
    fn battery_text_covers_unknown_and_charging_states() {
        let mut c = sample_controller("hid:test");
        c.battery_percent = None;
        c.charging = false;
        assert_eq!(battery_text(&c), "unknown");
        c.charging = true;
        assert_eq!(battery_text(&c), "charging");
        c.battery_percent = Some(42);
        assert_eq!(battery_text(&c), "42% · charging");
        c.charging = false;
        assert_eq!(battery_text(&c), "42%");
    }

    #[test]
    fn selection_preserves_existing_device_and_falls_back_after_unplug() {
        let a = sample_controller("a");
        let b = sample_controller("b");
        assert_eq!(
            choose_controller_index(&[a.clone(), b.clone()], Some("b")),
            Some(1)
        );
        assert_eq!(
            choose_controller_index(&[a.clone(), b], Some("missing")),
            Some(0)
        );
        assert_eq!(choose_controller_index(&[], Some("a")), None);
    }

    #[test]
    fn keyboard_navigation_wraps_tabs_and_selects_numbered_tabs() {
        let mut ui = ControllersUi::default();
        assert_eq!(ui.active_tab, InspectorTab::Overview);
        assert!(ui.handle_navigation_key("left"));
        assert_eq!(ui.active_tab, InspectorTab::Calibration);
        assert!(ui.handle_navigation_key("right"));
        assert_eq!(ui.active_tab, InspectorTab::Overview);
        assert!(ui.handle_navigation_key("3"));
        assert_eq!(ui.active_tab, InspectorTab::Lightbar);
        assert!(!ui.handle_navigation_key("escape"));
    }

    #[test]
    fn deadzone_zeroes_small_input_and_rescales_edge_input() {
        assert_eq!(calibrated_stick([0.05, -0.05], [0.0, 0.0], 10), [0.0, 0.0]);
        let out = calibrated_stick([1.0, 0.0], [0.0, 0.0], 20);
        assert!(
            (out[0] - 1.0).abs() < 0.001,
            "edge input remains full scale: {out:?}"
        );
        let mid = calibrated_stick([0.6, 0.0], [0.0, 0.0], 20);
        assert!(
            mid[0] > 0.45 && mid[0] < 0.55,
            "radial rescale is continuous: {mid:?}"
        );
    }

    #[test]
    fn calibration_center_is_subtracted_before_deadzone() {
        let out = calibrated_stick([0.14, 0.0], [0.1, 0.0], 10);
        assert_eq!(out, [0.0, 0.0]);
    }

    #[test]
    fn visual_mapping_swaps_sticks_and_inverts_y() {
        let mut c = sample_controller("preview:test");
        c.left_stick = [0.25, 0.5];
        c.right_stick = [-0.75, -0.25];
        let ui = ControllersUi {
            swap_sticks: true,
            invert_stick_y: true,
            ..Default::default()
        };
        let mapped = transformed_controller(&c, &ui);
        assert_eq!(mapped.left_stick, [-0.75, 0.25]);
        assert_eq!(mapped.right_stick, [0.25, -0.5]);
    }

    #[test]
    fn trigger_preset_matching_distinguishes_strength_bands() {
        let soft = TriggerEffect::Feedback {
            position: 2,
            strength: 3,
        };
        let rigid = TriggerEffect::Feedback {
            position: 0,
            strength: 8,
        };
        assert!(trigger_preset_active(
            soft,
            TriggerEffect::Feedback {
                position: 9,
                strength: 1
            }
        ));
        assert!(!trigger_preset_active(soft, rigid));
        assert!(trigger_preset_active(
            rigid,
            TriggerEffect::Feedback {
                position: 2,
                strength: 8
            }
        ));
        assert!(trigger_preset_active(
            TriggerEffect::Weapon {
                start: 2,
                end: 5,
                strength: 4
            },
            TriggerEffect::Weapon {
                start: 1,
                end: 6,
                strength: 7
            }
        ));
        assert!(!trigger_preset_active(TriggerEffect::Off, rigid));
    }

    #[test]
    fn visual_fingerprint_is_stable_and_tracks_input_changes() {
        let mut c = sample_controller("preview:test");
        c.output.rumble_left = 0;
        c.output.rumble_right = 0;
        let base = visual_fingerprint(&c, -0.2, 0.3, false);
        assert_eq!(base, visual_fingerprint(&c, -0.2, 0.3, false));
        c.left_stick[0] += 0.02;
        assert_ne!(base, visual_fingerprint(&c, -0.2, 0.3, false));
        let stick_changed = visual_fingerprint(&c, -0.2, 0.3, false);
        assert_ne!(stick_changed, visual_fingerprint(&c, -0.1, 0.3, false));
        assert_eq!(stick_changed, visual_fingerprint(&c, -0.2, 0.3, false));
    }

    #[test]
    fn preview_pulses_restore_prior_actuator_state() {
        let mut ui = ControllersUi::default();
        let held_left = TriggerEffect::Feedback {
            position: 0,
            strength: 8,
        };
        let held_right = TriggerEffect::Weapon {
            start: 2,
            end: 6,
            strength: 7,
        };
        ui.preview_output.left_trigger = held_left;
        ui.preview_output.right_trigger = held_right;
        ui.preview_output.rumble_left = 33;
        ui.preview_output.rumble_right = 44;

        ui.pulse_triggers("preview:test", TriggerTarget::Left, 1);
        assert!(matches!(
            ui.preview_output.left_trigger,
            TriggerEffect::Vibration { .. }
        ));
        assert_eq!(ui.preview_output.right_trigger, TriggerEffect::Off);
        std::thread::sleep(Duration::from_millis(4));
        ui.expire_preview_effects();
        assert_eq!(ui.preview_output.left_trigger, held_left);
        assert_eq!(ui.preview_output.right_trigger, held_right);

        ui.pulse_rumble("preview:test", 220, 110, 1);
        ui.pulse_rumble("preview:test", 255, 255, 1);
        assert_eq!(ui.preview_output.rumble_left, 255);
        assert_eq!(ui.preview_output.rumble_right, 255);
        std::thread::sleep(Duration::from_millis(4));
        ui.expire_preview_effects();
        assert_eq!(ui.preview_output.rumble_left, 33);
        assert_eq!(ui.preview_output.rumble_right, 44);
    }

    #[test]
    fn scaled_rgb_u32_clamps_factor() {
        assert_eq!(scaled_rgb_u32([0xff, 0x80, 0x00], 1.5), 0xff8000);
        assert_eq!(scaled_rgb_u32([0xff, 0x80, 0x00], -0.5), 0x000000);
        assert_eq!(
            scaled_rgb_u32([100, 200, 50], 0.5),
            (50 << 16) | (100 << 8) | 25
        );
    }
}
