//! Minimal native GPUI Controllers testing view for DualSense, DualShock 4,
//! and generic gamepads.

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
    pub preview_colorway_idx: usize,
    pub trigger_target: TriggerTarget,
    pub view_3d: bool,
    pub use_imu: bool,
    pub orbit_yaw: f32,
    pub orbit_pitch: f32,
    pub dragging_3d: bool,
    pub last_drag_pos: Option<(f32, f32)>,
    pub prev_3d_frame: Option<Arc<RenderImage>>,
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
            preview_colorway_idx: 0,
            trigger_target: TriggerTarget::Both,
            view_3d: true,
            use_imu: false,
            orbit_yaw: -0.26,
            orbit_pitch: 0.30,
            dragging_3d: false,
            last_drag_pos: None,
            prev_3d_frame: None,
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
        self.dragging_3d = false;
        self.last_drag_pos = None;
    }

    pub fn stop_actuators(&mut self) {
        self.preview_pulse_until = None;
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

    pub fn active_controller(&mut self) -> (Vec<ControllerState>, Option<ControllerState>) {
        let mut list = self
            .hub
            .as_ref()
            .map(|h| h.snapshot().controllers)
            .unwrap_or_default();

        if self.allow_preview && self.preview {
            if let Some(until) = self.preview_pulse_until {
                if Instant::now() >= until {
                    self.preview_pulse_until = None;
                    self.preview_output.rumble_left = 0;
                    self.preview_output.rumble_right = 0;
                }
            }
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
            let demo_id = demo.id.clone();
            list.push(demo.clone());
            if self.selected_id.as_deref() == Some(demo_id.as_str())
                || self.selected_id.as_deref() == Some("preview:dualsense")
                || self.selected_id.as_deref() == Some("preview:dualshock4")
                || list.len() == 1
            {
                self.selected_id = Some(demo_id);
                return (list, Some(demo));
            }
        }

        if list.is_empty() {
            self.selected_id = None;
            return (list, None);
        }

        let selected = self
            .selected_id
            .as_deref()
            .and_then(|id| list.iter().find(|c| c.id == id))
            .cloned()
            .or_else(|| list.first().cloned());
        self.selected_id = selected.as_ref().map(|c| c.id.clone());
        (list, selected)
    }

    pub fn apply_output(&mut self, id: &str, output: DualSenseOutput) {
        if id.starts_with("preview:") {
            self.preview_pulse_until = None;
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

    let (controllers, active) = app.controllers.active_controller();
    let preview_on = app.controllers.preview;
    let view_3d = app.controllers.view_3d;
    let use_imu = app.controllers.use_imu;
    let trigger_target = app.controllers.trigger_target;
    let phase_secs = app.controllers.preview_started.elapsed().as_secs_f32();

    // Hex-inspired 4-tier dark neutral surface hierarchy:
    // L0 window frame (#070709) -> L1 elevated panels (#111214) -> L2 grouped cards (#16171a) -> L3 controls (#1d1f25 / #282b33)
    let bg = rgb(0x070709);
    let panel_bg = rgb(0x111214);
    let panel_border = rgb(0x1e2026);
    let hairline = rgb(0x1f2128);
    let muted = rgb(0x8b909a);
    let subtle = rgb(0x5a606c);

    // Top bar — minimal, single line
    let mut top_left = div()
        .flex()
        .items_center()
        .gap_3()
        .child(
            div()
                .id("ctrl-back")
                .px_2()
                .py_1()
                .rounded(px(6.))
                .hover(|d| d.bg(rgb(0x16181c)))
                .cursor_pointer()
                .text_sm()
                .text_color(rgb(0xb8bec7))
                .child("← Back")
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
                .flex()
                .items_center()
                .gap_2()
                .when_some(active.as_ref(), |d, c| {
                    let is_demo = c.id.starts_with("preview:");
                    d.child(div().size(px(7.)).rounded_full().bg(if is_demo {
                        rgb(0x60a5fa)
                    } else {
                        rgb(0x34d399)
                    }))
                })
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xf3f4f6))
                        .child(
                            active
                                .as_ref()
                                .map(|c| c.name.clone())
                                .unwrap_or_else(|| "Controllers".into()),
                        ),
                ),
        );

    if let Some(c) = &active {
        let meta = format_controller_meta(c);
        if !meta.is_empty() {
            top_left = top_left.child(div().text_xs().text_color(muted).child(meta));
        }
        if let Some(err) = &c.last_error {
            top_left = top_left.child(
                div()
                    .px_2()
                    .py(px(2.))
                    .rounded(px(6.))
                    .bg(rgb(0x2a1818))
                    .border_1()
                    .border_color(rgb(0x522626))
                    .text_xs()
                    .text_color(rgb(0xff9b93))
                    .child(format!("HID error: {err}")),
            );
        }
    }

    if controllers.len() > 1 {
        let mut switcher = div().flex().items_center().gap_1().pl_2();
        for (idx, c) in controllers.iter().enumerate() {
            let is_sel = active.as_ref().is_some_and(|a| a.id == c.id);
            let id = c.id.clone();
            switcher = switcher.child(text_tab(
                cx,
                format!("ctrl-sel-{idx}"),
                &c.name,
                is_sel,
                move |this| this.controllers.selected_id = Some(id.clone()),
            ));
        }
        top_left = top_left.child(switcher);
    }

    let preview_model = app.controllers.preview_model;
    let sep = || div().w(px(1.)).h(px(14.)).bg(hairline).mx_1();

    let view_segment = div()
        .flex()
        .items_center()
        .p(px(2.))
        .rounded(px(7.))
        .bg(rgb(0x111318))
        .border_1()
        .border_color(hairline)
        .child(text_tab(cx, "ctrl-view-3d", "3D", view_3d, |this| {
            this.controllers.view_3d = true;
        }))
        .child(text_tab(cx, "ctrl-view-2d", "2D", !view_3d, |this| {
            this.controllers.view_3d = false;
        }));

    let mut top_right = div().flex().items_center().gap_2();

    if active.is_some() {
        top_right = top_right.child(view_segment);
        if view_3d {
            top_right = top_right.child(text_tab(
                cx,
                "ctrl-imu-toggle",
                "Motion Tilt",
                use_imu,
                |this| {
                    this.controllers.use_imu = !this.controllers.use_imu;
                },
            ));
        }
        top_right = top_right.child(sep());
    }

    if app.controllers.allow_preview {
        if preview_on {
            let demo_seg = div()
                .flex()
                .items_center()
                .p(px(2.))
                .rounded(px(7.))
                .bg(rgb(0x111318))
                .border_1()
                .border_color(hairline)
                .child(text_tab(
                    cx,
                    "ctrl-demo-ps5",
                    "PS5",
                    preview_model == PreviewModel::DualSense,
                    |this| {
                        this.controllers.preview_model = PreviewModel::DualSense;
                        this.controllers.preview_colorway_idx = 0;
                        this.controllers.selected_id = Some(PreviewModel::DualSense.id().into());
                    },
                ))
                .child(text_tab(
                    cx,
                    "ctrl-demo-ps4",
                    "PS4",
                    preview_model == PreviewModel::DualShock4,
                    |this| {
                        this.controllers.preview_model = PreviewModel::DualShock4;
                        this.controllers.preview_colorway_idx = 0;
                        this.controllers.selected_id = Some(PreviewModel::DualShock4.id().into());
                    },
                ));
            top_right = top_right.child(demo_seg).child(text_tab(
                cx,
                "ctrl-preview-exit",
                "Exit Demo",
                false,
                |this| {
                    this.controllers.preview = false;
                    if this
                        .controllers
                        .selected_id
                        .as_deref()
                        .is_some_and(|s| s.starts_with("preview:"))
                    {
                        this.controllers.selected_id = None;
                    }
                },
            ));
        } else {
            top_right = top_right.child(text_tab(cx, "ctrl-preview", "Demo", false, |this| {
                this.controllers.preview = true;
                this.controllers.preview_started = Instant::now();
                this.controllers.selected_id = Some(this.controllers.preview_model.id().into());
            }));
        }
    }

    top_right = top_right.child(text_tab(cx, "ctrl-rescan", "Rescan", false, |this| {
        this.controllers.rescan()
    }));

    if let Some(c) = &active {
        if c.has_hid_output {
            let id = c.id.clone();
            top_right = top_right.child(sep()).child(text_tab(
                cx,
                "ctrl-reset",
                "Reset Outputs",
                false,
                move |this| {
                    this.controllers.reset_outputs(&id);
                },
            ));
        }
    }

    let top_bar = div()
        .w_full()
        .px_4()
        .pt(if cfg!(target_os = "macos") {
            px(30.)
        } else {
            px(12.)
        })
        .pb_2()
        .flex()
        .items_center()
        .justify_between()
        .child(top_left)
        .child(top_right);

    let body = if let Some(ctrl) = active {
        let frame_3d = if view_3d {
            if let Some(old) = app.controllers.prev_3d_frame.take() {
                let _ = window.drop_image(old);
            }
            if let Some(next) = render_dualsense_3d_image(
                &ctrl,
                phase_secs,
                app.controllers.orbit_yaw,
                app.controllers.orbit_pitch,
                use_imu,
            ) {
                app.controllers.prev_3d_frame = Some(next.clone());
                Some(next)
            } else {
                None
            }
        } else {
            None
        };
        let left_stage = render_input_stage(
            cx,
            &ctrl,
            phase_secs,
            frame_3d,
            ctrl.id.starts_with("preview:"),
            app.controllers.preview_colorway_idx,
            muted,
            subtle,
        );
        let right_inspector = render_inspector(cx, &ctrl, trigger_target, hairline, muted);

        div()
            .flex_1()
            .w_full()
            .px_3()
            .pb_3()
            .flex()
            .flex_row()
            .gap_3()
            .overflow_hidden()
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .rounded(px(12.))
                    .bg(panel_bg)
                    .border_1()
                    .border_color(panel_border)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(left_stage),
            )
            .child(right_inspector)
            .into_any_element()
    } else {
        div()
            .flex_1()
            .w_full()
            .px_3()
            .pb_3()
            .flex()
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .rounded(px(12.))
                    .bg(panel_bg)
                    .border_1()
                    .border_color(panel_border)
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .child(
                        div()
                            .px_5()
                            .py_5()
                            .rounded(px(10.))
                            .bg(rgb(0x16171a))
                            .border_1()
                            .border_color(rgb(0x23252c))
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(0xf3f4f6))
                                    .child("No controller connected"),
                            )
                            .child(div().text_xs().text_color(muted).child(
                                "Plug in or pair a DualSense, DualShock 4, or standard gamepad.",
                            ))
                            .child({
                                let mut row = div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .pt_1()
                                    .child(text_tab(cx, "empty-rescan", "Rescan", false, |this| {
                                        this.controllers.rescan();
                                    }));
                                if app.controllers.allow_preview {
                                    row = row
                                        .child(text_tab(
                                            cx,
                                            "empty-preview-ps5",
                                            "Demo DualSense",
                                            true,
                                            |this| {
                                                this.controllers.preview = true;
                                                this.controllers.preview_model =
                                                    PreviewModel::DualSense;
                                                this.controllers.preview_colorway_idx = 0;
                                                this.controllers.preview_started = Instant::now();
                                                this.controllers.selected_id =
                                                    Some(PreviewModel::DualSense.id().into());
                                            },
                                        ))
                                        .child(text_tab(
                                            cx,
                                            "empty-preview-ps4",
                                            "Demo DualShock 4",
                                            true,
                                            |this| {
                                                this.controllers.preview = true;
                                                this.controllers.preview_model =
                                                    PreviewModel::DualShock4;
                                                this.controllers.preview_colorway_idx = 0;
                                                this.controllers.preview_started = Instant::now();
                                                this.controllers.selected_id =
                                                    Some(PreviewModel::DualShock4.id().into());
                                            },
                                        ));
                                }
                                row
                            }),
                    ),
            )
            .into_any_element()
    };

    div()
        .size_full()
        .bg(bg)
        .flex()
        .flex_col()
        .child(top_bar)
        .child(body)
}

fn render_input_stage(
    cx: &Context<AppView>,
    ctrl: &ControllerState,
    phase_secs: f32,
    frame_3d: Option<Arc<RenderImage>>,
    is_preview: bool,
    preview_colorway_idx: usize,
    muted: gpui::Rgba,
    subtle: gpui::Rgba,
) -> impl IntoElement {
    let l2_pct = ((ctrl.l2_analog as f32 / 255.0) * 100.0).round() as u32;
    let r2_pct = ((ctrl.r2_analog as f32 / 255.0) * 100.0).round() as u32;

    // Concise bottom telemetry strip: sticks, triggers, active touch coords, and 1-line IMU
    let touch_str = if ctrl.has_touchpad {
        let parts: Vec<String> = ctrl
            .touches
            .iter()
            .enumerate()
            .filter(|(_, t)| t.active)
            .map(|(i, t)| format!("T{} {},{}", i + 1, t.x, t.y))
            .collect();
        if parts.is_empty() {
            "Touch —".to_string()
        } else {
            parts.join("  ")
        }
    } else {
        String::new()
    };

    let mut telemetry = div()
        .flex()
        .items_center()
        .justify_center()
        .gap_5()
        .text_xs()
        .text_color(muted)
        .child(format!("L2 {l2_pct}%  ·  R2 {r2_pct}%"))
        .child(format!(
            "LS {:+.2}, {:+.2}",
            ctrl.left_stick[0], ctrl.left_stick[1]
        ))
        .child(format!(
            "RS {:+.2}, {:+.2}",
            ctrl.right_stick[0], ctrl.right_stick[1]
        ));
    if !touch_str.is_empty() {
        telemetry = telemetry.child(touch_str);
    }

    let imu_line = if ctrl.has_imu {
        format!(
            "Gyro {:+.2} {:+.2} {:+.2} rad/s   ·   Accel {:+.2} {:+.2} {:+.2} g",
            ctrl.imu.gyro[0],
            ctrl.imu.gyro[1],
            ctrl.imu.gyro[2],
            ctrl.imu.accel[0],
            ctrl.imu.accel[1],
            ctrl.imu.accel[2],
        )
    } else {
        "No IMU".to_string()
    };

    let is_3d_stage = frame_3d.is_some();
    let mut stage = div()
        .flex_1()
        .h_full()
        .px_6()
        .py_5()
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .gap_3()
        .child(if let Some(render_img) = frame_3d {
            div()
                .id("ctrl-3d-stage")
                .flex_1()
                .w_full()
                .min_h(px(320.))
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
                .min_h(px(320.))
                .child(render_dualsense_canvas(ctrl, phase_secs))
                .into_any_element()
        });

    // In Demo mode, show minimal clickable colorway dots for the active model
    // (connected DualSense controllers auto-detect their shell color from serial).
    if is_preview {
        let palette = if ctrl.kind == ControllerKind::DualShock4 {
            DS4_PREVIEW_COLORWAYS
        } else {
            PREVIEW_COLORWAYS
        };
        let mut dots = div().flex().items_center().justify_center().gap_2();
        for (idx, cw) in palette.iter().enumerate() {
            let selected = idx == preview_colorway_idx % palette.len();
            dots = dots.child(
                div()
                    .id(SharedString::from(format!("ctrl-cw-{idx}")))
                    .size(px(14.))
                    .rounded_full()
                    .bg(rgb(cw.shell))
                    .border_1()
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

    if is_3d_stage {
        stage = stage.child(
            div()
                .text_xs()
                .text_color(subtle)
                .child("Drag to rotate · Double-click to recenter"),
        );
    }

    stage.child(
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .child(telemetry)
            .child(div().text_xs().text_color(subtle).child(imu_line)),
    )
}

fn render_inspector(
    cx: &Context<AppView>,
    ctrl: &ControllerState,
    target: TriggerTarget,
    hairline: gpui::Rgba,
    muted: gpui::Rgba,
) -> impl IntoElement {
    let hid = ctrl.has_hid_output;
    let is_ds = ctrl.has_adaptive_triggers;
    let out = ctrl.output;
    let id = ctrl.id.clone();

    // 1. Lightbar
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
    let mut swatches = div().flex().items_center().gap_2();
    for (color, name) in presets {
        let active = !ctrl.rainbow && out.lightbar_rgb == color;
        let id_c = id.clone();
        let mut next = out;
        next.lightbar_rgb = color;
        swatches = swatches.child(
            div()
                .id(SharedString::from(format!("sw-{name}")))
                .size(px(18.))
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

    let brightness = div()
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
        ));

    let card_bg = rgb(0x16171a);
    let card_border = rgb(0x23252c);
    let row_divider = rgb(0x1f2128);

    let mut lightbar_card = div()
        .w_full()
        .rounded(px(10.))
        .bg(card_bg)
        .border_1()
        .border_color(card_border)
        .opacity(if hid { 1.0 } else { 0.45 })
        .flex()
        .flex_col()
        .child(
            div()
                .px_3()
                .py_3()
                .border_b_1()
                .border_color(row_divider)
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xe5e7eb))
                        .child("Rainbow cycle"),
                )
                .child(toggle_switch(cx, "lb-rainbow", rb, move |this| {
                    if hid {
                        this.controllers.set_rainbow(&id_rb, !rb);
                    }
                })),
        )
        .child(div().px_3().py_3().child(swatches));
    if is_ds {
        lightbar_card = lightbar_card.child(
            div()
                .px_3()
                .py_2()
                .border_t_1()
                .border_color(row_divider)
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(muted).child("Brightness"))
                .child(brightness),
        );
    }
    let lightbar_section = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("Lightbar", muted))
        .child(lightbar_card);

    // 2. Player & Mute LEDs
    let mut led_dots = div().flex().items_center().gap_2();
    for i in 0..5u8 {
        let bit = 1u8 << i;
        let on = (out.player_leds & bit) != 0;
        let id_c = id.clone();
        let mut next = out;
        next.player_leds ^= bit;
        led_dots = led_dots.child(
            div()
                .id(SharedString::from(format!("pled-{i}")))
                .size(px(16.))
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

    let mute_tabs = div()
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
        ));

    let leds_section = div()
        .w_full()
        .opacity(if hid && is_ds { 1.0 } else { 0.45 })
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("Indicators", muted))
        .child(
            div()
                .w_full()
                .rounded(px(10.))
                .bg(card_bg)
                .border_1()
                .border_color(card_border)
                .flex()
                .flex_col()
                .child(
                    div()
                        .px_3()
                        .py_3()
                        .border_b_1()
                        .border_color(row_divider)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xe5e7eb))
                                .child("Player LEDs"),
                        )
                        .child(led_dots),
                )
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_xs().text_color(rgb(0xe5e7eb)).child("Mute LED"))
                        .child(mute_tabs),
                ),
        );

    // 3. Adaptive Triggers
    let current_effect = match target {
        TriggerTarget::Right => out.right_trigger,
        TriggerTarget::Left | TriggerTarget::Both => out.left_trigger,
    };

    let target_tabs = div()
        .flex()
        .items_center()
        .gap_1()
        .child(text_tab(
            cx,
            "trig-both",
            "Both",
            target == TriggerTarget::Both,
            |this| this.controllers.trigger_target = TriggerTarget::Both,
        ))
        .child(text_tab(
            cx,
            "trig-l2",
            "L2",
            target == TriggerTarget::Left,
            |this| this.controllers.trigger_target = TriggerTarget::Left,
        ))
        .child(text_tab(
            cx,
            "trig-r2",
            "R2",
            target == TriggerTarget::Right,
            |this| this.controllers.trigger_target = TriggerTarget::Right,
        ));

    let preset_tabs = div()
        .flex()
        .flex_wrap()
        .gap_1()
        .child(trigger_preset_tab(
            cx,
            "tp-off",
            "Off",
            matches!(current_effect, TriggerEffect::Off),
            &id,
            out,
            target,
            is_ds,
            TriggerEffect::Off,
        ))
        .child(trigger_preset_tab(
            cx,
            "tp-soft",
            "Soft",
            matches!(current_effect, TriggerEffect::Feedback { strength, .. } if strength <= 4),
            &id,
            out,
            target,
            is_ds,
            TriggerEffect::Feedback {
                position: 2,
                strength: 3,
            },
        ))
        .child(trigger_preset_tab(
            cx,
            "tp-rigid",
            "Rigid",
            matches!(current_effect, TriggerEffect::Feedback { strength, .. } if strength > 4),
            &id,
            out,
            target,
            is_ds,
            TriggerEffect::Feedback {
                position: 0,
                strength: 8,
            },
        ))
        .child(trigger_preset_tab(
            cx,
            "tp-weapon",
            "Weapon",
            matches!(current_effect, TriggerEffect::Weapon { .. }),
            &id,
            out,
            target,
            is_ds,
            TriggerEffect::Weapon {
                start: 2,
                end: 6,
                strength: 7,
            },
        ))
        .child(trigger_preset_tab(
            cx,
            "tp-vib",
            "Pulse",
            matches!(current_effect, TriggerEffect::Vibration { .. }),
            &id,
            out,
            target,
            is_ds,
            TriggerEffect::Vibration {
                position: 1,
                amplitude: 7,
                frequency: 28,
            },
        ))
        .child(trigger_preset_tab(
            cx,
            "tp-bow",
            "Bow",
            matches!(current_effect, TriggerEffect::Bow { .. }),
            &id,
            out,
            target,
            is_ds,
            TriggerEffect::Bow {
                start: 1,
                end: 6,
                strength: 6,
                snap_force: 7,
            },
        ))
        .child(trigger_preset_tab(
            cx,
            "tp-slope",
            "Slope",
            matches!(current_effect, TriggerEffect::SlopeFeedback { .. }),
            &id,
            out,
            target,
            is_ds,
            TriggerEffect::SlopeFeedback {
                start: 1,
                end: 8,
                start_strength: 2,
                end_strength: 8,
            },
        ));

    let params = render_trigger_params(cx, current_effect, &id, out, target, is_ds, muted);

    let triggers_section = div()
        .w_full()
        .opacity(if is_ds { 1.0 } else { 0.45 })
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(section_title("Adaptive Triggers", muted))
                .child(target_tabs),
        )
        .child(
            div()
                .w_full()
                .rounded(px(10.))
                .bg(card_bg)
                .border_1()
                .border_color(card_border)
                .px_3()
                .py_3()
                .flex()
                .flex_col()
                .gap_3()
                .child(preset_tabs)
                .when_some(params, |d, p| {
                    d.child(div().pt_2().border_t_1().border_color(row_divider).child(p))
                }),
        );

    // 4. Rumble
    let id_l = id.clone();
    let id_r = id.clone();
    let id_b = id.clone();
    let id_s = id.clone();
    let mut stop_out = out;
    stop_out.rumble_left = 0;
    stop_out.rumble_right = 0;

    let rumble_section = div()
        .w_full()
        .opacity(if hid { 1.0 } else { 0.45 })
        .flex()
        .flex_col()
        .gap_2()
        .child(section_title("Rumble", muted))
        .child(
            div()
                .w_full()
                .rounded(px(10.))
                .bg(card_bg)
                .border_1()
                .border_color(card_border)
                .flex()
                .flex_col()
                .child(
                    div()
                        .px_3()
                        .py_3()
                        .border_b_1()
                        .border_color(row_divider)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(rumble_bar(
                            cx,
                            "L",
                            out.rumble_left,
                            &id,
                            out,
                            hid,
                            true,
                            muted,
                        ))
                        .child(rumble_bar(
                            cx,
                            "R",
                            out.rumble_right,
                            &id,
                            out,
                            hid,
                            false,
                            muted,
                        )),
                )
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .flex()
                        .items_center()
                        .gap_1()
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
                        .child(text_tab(cx, "rumble-pb", "Dual", false, move |this| {
                            if hid {
                                this.controllers.pulse_rumble(&id_b, 255, 255, 450);
                            }
                        }))
                        .child(text_tab(cx, "rumble-stop", "Stop", false, move |this| {
                            if hid {
                                this.controllers.apply_output(&id_s, stop_out);
                            }
                        })),
                ),
        );

    let mut inspector = div()
        .w(px(336.))
        .h_full()
        .id("ctrl-inspector")
        .overflow_y_scroll()
        .rounded(px(12.))
        .bg(rgb(0x111214))
        .border_1()
        .border_color(hairline)
        .px_4()
        .py_4()
        .flex()
        .flex_col()
        .gap_4()
        .child(lightbar_section);
    if is_ds {
        inspector = inspector.child(leds_section).child(triggers_section);
    }
    inspector.child(rumble_section)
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

fn section_title(text: &str, muted: gpui::Rgba) -> impl IntoElement {
    div()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(muted)
        .child(text.to_string())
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
        .px_2()
        .py(px(4.))
        .rounded(px(6.))
        .bg(if active { rgb(0x272a32) } else { rgb(0x16171a) })
        .border_1()
        .border_color(if active { rgb(0x343843) } else { rgb(0x23252c) })
        .hover(|d| d.bg(if active { rgb(0x2e323c) } else { rgb(0x1d1f25) }))
        .cursor_pointer()
        .text_xs()
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active { rgb(0xf3f4f6) } else { rgb(0x9ca3af) })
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

    #[test]
    fn format_controller_meta_includes_transport_battery_and_poll_hz() {
        let mut c = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::WHITE,
        );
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
    fn scaled_rgb_u32_clamps_factor() {
        assert_eq!(scaled_rgb_u32([0xff, 0x80, 0x00], 1.5), 0xff8000);
        assert_eq!(scaled_rgb_u32([0xff, 0x80, 0x00], -0.5), 0x000000);
        assert_eq!(
            scaled_rgb_u32([100, 200, 50], 0.5),
            (50 << 16) | (100 << 8) | 25
        );
    }
}
