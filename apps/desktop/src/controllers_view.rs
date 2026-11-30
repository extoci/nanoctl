//! Minimal native GPUI Controllers testing view for DualSense, DualShock 4,
//! and generic gamepads.

use crate::AppView;
use crate::controller_hub::{
    ControllerCommand, ControllerHub, ControllerState, preview_dualsense_state,
};
use crate::dualsense::{
    ButtonState, DualSenseOutput, LightbarBrightness, MuteLedMode, TriggerEffect,
};
use gpui::{Context, FontWeight, MouseButton, SharedString, div, prelude::*, px, rgb};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTarget {
    Both,
    Left,
    Right,
}

pub struct ControllersUi {
    pub hub: Option<ControllerHub>,
    pub selected_id: Option<String>,
    pub preview: bool,
    pub preview_started: Instant,
    pub preview_output: DualSenseOutput,
    pub preview_rainbow: bool,
    pub preview_pulse_until: Option<Instant>,
    pub trigger_target: TriggerTarget,
}

impl Default for ControllersUi {
    fn default() -> Self {
        Self {
            hub: None,
            selected_id: None,
            preview: false,
            preview_started: Instant::now(),
            preview_output: DualSenseOutput::default(),
            preview_rainbow: false,
            preview_pulse_until: None,
            trigger_target: TriggerTarget::Both,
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
    }

    pub fn active_controller(&mut self) -> (Vec<ControllerState>, Option<ControllerState>) {
        let mut list = self
            .hub
            .as_ref()
            .map(|h| h.snapshot().controllers)
            .unwrap_or_default();

        if self.preview {
            if let Some(until) = self.preview_pulse_until {
                if Instant::now() >= until {
                    self.preview_pulse_until = None;
                    self.preview_output.rumble_left = 0;
                    self.preview_output.rumble_right = 0;
                }
            }
            let t = self.preview_started.elapsed().as_secs_f32();
            let demo = preview_dualsense_state(t, self.preview_output, self.preview_rainbow);
            list.push(demo.clone());
            if self.selected_id.as_deref() == Some("preview:dualsense") || list.len() == 1 {
                self.selected_id = Some("preview:dualsense".into());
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
        if id == "preview:dualsense" {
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
        if id == "preview:dualsense" {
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
        if id == "preview:dualsense" {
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
        if id == "preview:dualsense" {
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

pub fn render_controllers_view(app: &mut AppView, cx: &mut Context<AppView>) -> impl IntoElement {
    let (controllers, active) = app.controllers.active_controller();
    let preview_on = app.controllers.preview;
    let trigger_target = app.controllers.trigger_target;
    let phase_secs = app.controllers.preview_started.elapsed().as_secs_f32();

    let bg = rgb(0x050505);
    let hairline = rgb(0x1a1d22);
    let muted = rgb(0x7c838d);
    let subtle = rgb(0x4c525c);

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
                        cx.notify();
                    }),
                ),
        )
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(0xf2f4f7))
                .child(
                    active
                        .as_ref()
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| "Controllers".into()),
                ),
        );

    if let Some(c) = &active {
        let mut meta = Vec::new();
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
        if !meta.is_empty() {
            top_left = top_left.child(div().text_xs().text_color(muted).child(meta.join(" · ")));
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

    let mut top_right = div()
        .flex()
        .items_center()
        .gap_2()
        .child(text_tab(cx, "ctrl-rescan", "Rescan", false, |this| {
            this.controllers.rescan()
        }))
        .child(text_tab(
            cx,
            "ctrl-preview",
            if preview_on { "Preview" } else { "Preview" },
            preview_on,
            |this| {
                this.controllers.preview = !this.controllers.preview;
                if this.controllers.preview {
                    this.controllers.preview_started = Instant::now();
                    this.controllers.selected_id = Some("preview:dualsense".into());
                } else if this.controllers.selected_id.as_deref() == Some("preview:dualsense") {
                    this.controllers.selected_id = None;
                }
            },
        ));

    if let Some(c) = &active {
        if c.has_hid_output {
            let id = c.id.clone();
            top_right = top_right.child(text_tab(cx, "ctrl-reset", "Reset", false, move |this| {
                this.controllers.reset_outputs(&id);
            }));
        }
    }

    let top_bar = div()
        .w_full()
        .px_6()
        .pt(if cfg!(target_os = "macos") {
            px(30.)
        } else {
            px(12.)
        })
        .pb_3()
        .border_b_1()
        .border_color(hairline)
        .flex()
        .items_center()
        .justify_between()
        .child(top_left)
        .child(top_right);

    let body = if let Some(ctrl) = active {
        let left_stage = render_input_stage(&ctrl, phase_secs, muted, subtle);
        let right_inspector = render_inspector(cx, &ctrl, trigger_target, hairline, muted);

        div()
            .flex_1()
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(left_stage)
            .child(right_inspector)
            .into_any_element()
    } else {
        div()
            .flex_1()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(0xe8ecf2))
                    .child("No controller connected"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Plug in or pair a DualSense, DualShock 4, or standard gamepad."),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_2()
                    .child(text_tab(cx, "empty-rescan", "Rescan", false, |this| {
                        this.controllers.rescan();
                    }))
                    .child(text_tab(
                        cx,
                        "empty-preview",
                        "Open Preview",
                        true,
                        |this| {
                            this.controllers.preview = true;
                            this.controllers.preview_started = Instant::now();
                            this.controllers.selected_id = Some("preview:dualsense".into());
                        },
                    )),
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
    ctrl: &ControllerState,
    phase_secs: f32,
    muted: gpui::Rgba,
    subtle: gpui::Rgba,
) -> impl IntoElement {
    let b = ctrl.buttons;
    let is_ps = ctrl.kind.is_playstation();
    let brightness_scale = match ctrl.output.lightbar_brightness {
        LightbarBrightness::High => 1.0,
        LightbarBrightness::Medium => 0.55,
        LightbarBrightness::Low => 0.24,
    };
    let lb_color = rgb(scaled_rgb_u32(ctrl.output.lightbar_rgb, brightness_scale));

    // Top: L2/L1 and R1/R2
    let shoulders = div()
        .w_full()
        .max_w(px(560.))
        .flex()
        .items_center()
        .gap_6()
        .child(shoulder_pair(
            "L2",
            if is_ps { "L1" } else { "LB" },
            ctrl.l2_analog,
            b.l1,
            ctrl.has_adaptive_triggers
                .then_some(ctrl.output.left_trigger.label())
                .filter(|s| *s != "Off"),
            muted,
        ))
        .child(shoulder_pair(
            "R2",
            if is_ps { "R1" } else { "RB" },
            ctrl.r2_analog,
            b.r1,
            ctrl.has_adaptive_triggers
                .then_some(ctrl.output.right_trigger.label())
                .filter(|s| *s != "Off"),
            muted,
        ));

    // Center: D-Pad | Touchpad + Center Buttons | Face Buttons
    let center = div()
        .w_full()
        .max_w(px(560.))
        .flex()
        .items_center()
        .justify_between()
        .child(render_dpad(b))
        .child(render_touchpad_center(
            ctrl, lb_color, phase_secs, muted, subtle,
        ))
        .child(render_face_buttons(b, is_ps));

    // Bottom: Left & Right Stick scopes (borderless, clean)
    let sticks = div()
        .w_full()
        .max_w(px(460.))
        .flex()
        .items_center()
        .justify_around()
        .child(stick_scope("L", ctrl.left_stick, b.l3, muted))
        .child(stick_scope("R", ctrl.right_stick, b.r3, muted));

    // Quiet single-line IMU readout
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

    div()
        .flex_1()
        .h_full()
        .px_8()
        .py_6()
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .child(shoulders)
        .child(center)
        .child(sticks)
        .child(div().text_xs().text_color(subtle).child(imu_line))
}

fn shoulder_pair(
    trig_label: &str,
    bumper_label: &str,
    analog: u8,
    bumper_pressed: bool,
    mode: Option<&str>,
    muted: gpui::Rgba,
) -> impl IntoElement {
    let pct = (analog as f32 / 255.0).clamp(0.0, 1.0);
    let pct_i = (pct * 100.0).round() as u32;
    let label_str = match mode {
        Some(m) => format!("{trig_label} · {m}"),
        None => trig_label.to_string(),
    };

    div()
        .flex_1()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .child(div().text_color(muted).child(label_str))
                        .child(div().text_color(rgb(0xa4abb5)).child(format!("{pct_i}%"))),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(4.))
                        .rounded_full()
                        .bg(rgb(0x181b20))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(gpui::relative(pct))
                                .rounded_full()
                                .bg(rgb(0x57adff)),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(22.))
                .rounded(px(6.))
                .bg(if bumper_pressed {
                    rgb(0x57adff)
                } else {
                    rgb(0x131519)
                })
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if bumper_pressed {
                    rgb(0x050505)
                } else {
                    rgb(0x8a919c)
                })
                .child(bumper_label.to_string()),
        )
}

fn dpad_cell(label: &str, pressed: bool) -> impl IntoElement {
    div()
        .size(px(30.))
        .rounded(px(6.))
        .bg(if pressed {
            rgb(0x57adff)
        } else {
            rgb(0x131519)
        })
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .text_color(if pressed {
            rgb(0x050505)
        } else {
            rgb(0x6e7580)
        })
        .child(label.to_string())
}

fn render_dpad(b: ButtonState) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(3.))
        .child(dpad_cell("▲", b.dpad_up))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(3.))
                .child(dpad_cell("◀", b.dpad_left))
                .child(div().size(px(30.)).rounded(px(6.)).bg(rgb(0x0d0f12)))
                .child(dpad_cell("▶", b.dpad_right)),
        )
        .child(dpad_cell("▼", b.dpad_down))
}

fn face_btn(label: &str, pressed: bool) -> impl IntoElement {
    div()
        .size(px(32.))
        .rounded_full()
        .bg(if pressed {
            rgb(0xf2f4f7)
        } else {
            rgb(0x131519)
        })
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(if pressed {
            rgb(0x050505)
        } else {
            rgb(0x9aa1ab)
        })
        .child(label.to_string())
}

fn render_face_buttons(b: ButtonState, is_ps: bool) -> impl IntoElement {
    let (top, right, bottom, left) = if is_ps {
        ("△", "○", "✕", "□")
    } else {
        ("Y", "B", "A", "X")
    };
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(3.))
        .child(face_btn(top, b.triangle))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(3.))
                .child(face_btn(left, b.square))
                .child(div().size(px(30.)))
                .child(face_btn(right, b.circle)),
        )
        .child(face_btn(bottom, b.cross))
}

fn render_touchpad_center(
    ctrl: &ControllerState,
    lb_color: gpui::Rgba,
    phase_secs: f32,
    muted: gpui::Rgba,
    subtle: gpui::Rgba,
) -> impl IntoElement {
    let b = ctrl.buttons;
    let pad_w = 216.0f32;
    let pad_h = 112.0f32;

    let mut pad = div()
        .w(px(pad_w))
        .h(px(pad_h))
        .relative()
        .rounded(px(12.))
        .bg(if b.touchpad {
            rgb(0x151e29)
        } else {
            rgb(0x0d0f12)
        })
        .border_2()
        .border_color(if b.touchpad {
            rgb(0x57adff)
        } else if ctrl.has_hid_output {
            lb_color
        } else {
            rgb(0x1e2228)
        })
        .overflow_hidden();

    if !ctrl.has_touchpad {
        pad = pad.child(
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(subtle)
                .child("No Touchpad"),
        );
    } else {
        let dot_colors = [rgb(0x57adff), rgb(0xf2f4f7)];
        for (idx, touch) in ctrl.touches.iter().enumerate() {
            if touch.active {
                let x = (touch.norm_x() * (pad_w - 14.0)).clamp(0.0, pad_w - 14.0);
                let y = (touch.norm_y() * (pad_h - 14.0)).clamp(0.0, pad_h - 14.0);
                pad = pad.child(
                    div()
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .size(px(14.))
                        .rounded_full()
                        .bg(dot_colors[idx]),
                );
            }
        }
    }

    // 5 Player LEDs directly under touchpad
    let mut leds = div().flex().items_center().justify_center().gap_2().pt_1();
    for i in 0..5 {
        let on = (ctrl.output.player_leds & (1 << i)) != 0 && ctrl.has_hid_output;
        leds = leds.child(div().size(px(5.)).rounded_full().bg(if on {
            rgb(0xf2f4f7)
        } else {
            rgb(0x23272e)
        }));
    }

    // Quiet touch coordinates
    let coords = if ctrl.has_touchpad {
        let parts: Vec<String> = ctrl
            .touches
            .iter()
            .enumerate()
            .filter(|(_, t)| t.active)
            .map(|(i, t)| format!("T{} {},{}", i + 1, t.x, t.y))
            .collect();
        if parts.is_empty() {
            "—".to_string()
        } else {
            parts.join("  ·  ")
        }
    } else {
        String::new()
    };

    let mute_led_color = match ctrl.output.mute_led {
        MuteLedMode::Off => rgb(0x2f343d),
        MuteLedMode::Solid => rgb(0xff9f43),
        MuteLedMode::Pulse => {
            let wave = 0.22 + 0.78 * (0.5 + 0.5 * (phase_secs * 5.0).sin());
            rgb(scaled_rgb_u32([0xff, 0x9f, 0x43], wave))
        }
    };

    let micro_btn = |label: &str, pressed: bool| {
        div()
            .px_2()
            .py(px(2.))
            .rounded(px(5.))
            .bg(if pressed {
                rgb(0x57adff)
            } else {
                rgb(0x131519)
            })
            .text_size(px(10.))
            .text_color(if pressed { rgb(0x050505) } else { muted })
            .child(label.to_string())
    };

    let center_buttons = div()
        .flex()
        .items_center()
        .gap_2()
        .pt_1()
        .child(micro_btn(
            if ctrl.kind.is_playstation() {
                "Create"
            } else {
                "View"
            },
            b.create,
        ))
        .child(micro_btn(
            if ctrl.kind.is_playstation() {
                "PS"
            } else {
                "Home"
            },
            b.ps,
        ))
        .child(
            div()
                .px_2()
                .py(px(2.))
                .rounded(px(5.))
                .bg(if b.mute { rgb(0x57adff) } else { rgb(0x131519) })
                .flex()
                .items_center()
                .gap_1()
                .child(div().size(px(5.)).rounded_full().bg(mute_led_color))
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(if b.mute { rgb(0x050505) } else { muted })
                        .child("Mute"),
                ),
        )
        .child(micro_btn(
            if ctrl.kind.is_playstation() {
                "Options"
            } else {
                "Menu"
            },
            b.options,
        ));

    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .child(pad)
        .child(leds)
        .child(div().text_size(px(10.)).text_color(subtle).child(coords))
        .child(center_buttons)
}

fn stick_scope(label: &str, stick: [f32; 2], pressed: bool, muted: gpui::Rgba) -> impl IntoElement {
    let size = 104.0f32;
    let half = size / 2.0;
    let r = half - 8.0;
    let dx = (stick[0].clamp(-1.0, 1.0) * r).clamp(-r, r);
    let dy = (stick[1].clamp(-1.0, 1.0) * r).clamp(-r, r);

    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_2()
        .child(
            div()
                .size(px(size))
                .relative()
                .rounded_full()
                .bg(rgb(0x0c0e11))
                .border_1()
                .border_color(if pressed {
                    rgb(0x57adff)
                } else {
                    rgb(0x23272f)
                })
                .child(
                    div()
                        .absolute()
                        .top(px(half))
                        .left(px(0.))
                        .w_full()
                        .h(px(1.))
                        .bg(rgb(0x181b21)),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(half))
                        .top(px(0.))
                        .h_full()
                        .w(px(1.))
                        .bg(rgb(0x181b21)),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(half + dx - 5.0))
                        .top(px(half + dy - 5.0))
                        .size(px(10.))
                        .rounded_full()
                        .bg(if pressed {
                            rgb(0xffffff)
                        } else {
                            rgb(0x57adff)
                        }),
                ),
        )
        .child(
            div()
                .text_xs()
                .text_color(muted)
                .child(format!("{label}  {:+.2}, {:+.2}", stick[0], stick[1])),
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

    let lightbar_section = div()
        .w_full()
        .pb_4()
        .border_b_1()
        .border_color(hairline)
        .opacity(if hid { 1.0 } else { 0.4 })
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(section_title("Lightbar", muted))
                .child(text_tab(cx, "lb-rainbow", "Rainbow", rb, move |this| {
                    if hid {
                        this.controllers.set_rainbow(&id_rb, !rb);
                    }
                })),
        )
        .child(swatches)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(muted).child("Brightness"))
                .child(brightness),
        );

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
                .bg(if on { rgb(0xf2f4f7) } else { rgb(0x181b20) })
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
        .py_4()
        .border_b_1()
        .border_color(hairline)
        .opacity(if hid && is_ds { 1.0 } else { 0.4 })
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(muted).child("Player LEDs"))
                .child(led_dots),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(muted).child("Mute LED"))
                .child(mute_tabs),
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
        .py_4()
        .border_b_1()
        .border_color(hairline)
        .opacity(if is_ds { 1.0 } else { 0.4 })
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(section_title("Adaptive Triggers", muted))
                .child(target_tabs),
        )
        .child(preset_tabs)
        .when_some(params, |d, p| d.child(p));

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
        .pt_4()
        .opacity(if hid { 1.0 } else { 0.4 })
        .flex()
        .flex_col()
        .gap_3()
        .child(section_title("Rumble", muted))
        .child(
            div()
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
        );

    div()
        .w(px(320.))
        .h_full()
        .id("ctrl-inspector")
        .overflow_y_scroll()
        .border_l_1()
        .border_color(hairline)
        .px_5()
        .py_5()
        .flex()
        .flex_col()
        .child(lightbar_section)
        .child(leds_section)
        .child(triggers_section)
        .child(rumble_section)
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
        .px_2()
        .py(px(3.))
        .rounded(px(6.))
        .bg(if active { rgb(0x232730) } else { rgb(0x050505) })
        .hover(|d| d.bg(if active { rgb(0x2a2f3a) } else { rgb(0x14171c) }))
        .cursor_pointer()
        .text_xs()
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active { rgb(0xf2f4f7) } else { rgb(0x7c838d) })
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
                .bg(if filled { rgb(0x57adff) } else { rgb(0x181b20) })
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
                .bg(if filled { rgb(0xf2f4f7) } else { rgb(0x181b20) })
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
