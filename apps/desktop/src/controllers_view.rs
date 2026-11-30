//! Native GPUI Controllers testing view with full DualSense hardware lab
//! (inputs, dual-stick scopes, 2-finger touchpad, IMU, lightbar RGB, player LEDs,
//! mute LED, L2/R2 adaptive triggers, and rumble haptics).

use crate::AppView;
use crate::controller_hub::{
    ControllerCommand, ControllerHub, ControllerState, preview_dualsense_state,
};
use crate::dualsense::{
    ButtonState, DualSenseOutput, ImuState, LightbarBrightness, MuteLedMode, TouchPoint,
    TriggerEffect,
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

fn rgb_u32(c: [u8; 3]) -> u32 {
    ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | (c[2] as u32)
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

    let canvas = rgb(0x050505);
    let card = rgb(0x16181c);
    let card_border = rgb(0x2a2e35);
    let pill = rgb(0x24262a);
    let pill_border = rgb(0x383c42);
    let accent = rgb(0x57adff);
    let secondary = rgb(0x8f969e);
    let tertiary = rgb(0x626972);

    let subtitle = if let Some(ctrl) = &active {
        let transport = ctrl
            .transport
            .map(|t| format!(" · {}", t.label()))
            .unwrap_or_default();
        let hz = if ctrl.poll_hz > 0 {
            format!(" · {} Hz", ctrl.poll_hz)
        } else {
            String::new()
        };
        format!("{}{}{}", ctrl.kind.badge(), transport, hz)
    } else {
        "No controller connected".to_string()
    };

    // Header bar (clears macOS transparent titlebar traffic lights)
    let mut header_left = div()
        .flex()
        .items_center()
        .gap_3()
        .child(
            div()
                .id("controllers-back")
                .px_3()
                .py_1()
                .rounded_full()
                .bg(pill)
                .border_1()
                .border_color(pill_border)
                .hover(|d| d.bg(rgb(0x2e3238)))
                .cursor_pointer()
                .text_sm()
                .text_color(rgb(0xf2f2f2))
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
                .flex_col()
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::BOLD)
                        .child("Controllers"),
                )
                .child(div().text_xs().text_color(secondary).child(subtitle)),
        );

    if controllers.len() > 1 {
        let mut switcher = div().flex().items_center().gap_1().ml_3();
        for (idx, ctrl) in controllers.iter().enumerate() {
            let is_selected = active.as_ref().is_some_and(|a| a.id == ctrl.id);
            let id_clone = ctrl.id.clone();
            switcher = switcher.child(
                div()
                    .id(SharedString::from(format!("ctrl-pick-{idx}")))
                    .px_3()
                    .py_1()
                    .rounded_full()
                    .bg(if is_selected { accent } else { pill })
                    .border_1()
                    .border_color(if is_selected { accent } else { pill_border })
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(if is_selected {
                        rgb(0xffffff)
                    } else {
                        rgb(0xd0d5dc)
                    })
                    .child(format!("{}. {}", idx + 1, ctrl.kind.badge()))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.controllers.selected_id = Some(id_clone.clone());
                            cx.notify();
                        }),
                    ),
            );
        }
        header_left = header_left.child(switcher);
    }

    let mut header_right = div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .id("controllers-rescan")
                .px_3()
                .py_1()
                .rounded_full()
                .bg(pill)
                .border_1()
                .border_color(pill_border)
                .hover(|d| d.bg(rgb(0x2e3238)))
                .cursor_pointer()
                .text_xs()
                .text_color(rgb(0xd8dce1))
                .child("Rescan")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.controllers.rescan();
                        cx.notify();
                    }),
                ),
        )
        .child(
            div()
                .id("controllers-preview")
                .px_3()
                .py_1()
                .rounded_full()
                .bg(if preview_on { accent } else { pill })
                .border_1()
                .border_color(if preview_on { accent } else { pill_border })
                .hover(|d| {
                    d.bg(if preview_on {
                        rgb(0x69baff)
                    } else {
                        rgb(0x2e3238)
                    })
                })
                .cursor_pointer()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(if preview_on {
                    rgb(0xffffff)
                } else {
                    rgb(0xd8dce1)
                })
                .child(if preview_on { "Preview: On" } else { "Preview" })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.controllers.preview = !this.controllers.preview;
                        if this.controllers.preview {
                            this.controllers.preview_started = Instant::now();
                            this.controllers.selected_id = Some("preview:dualsense".into());
                        } else if this.controllers.selected_id.as_deref()
                            == Some("preview:dualsense")
                        {
                            this.controllers.selected_id = None;
                        }
                        cx.notify();
                    }),
                ),
        );

    if let Some(ctrl) = &active {
        if ctrl.has_hid_output {
            let id_reset = ctrl.id.clone();
            header_right = header_right.child(
                div()
                    .id("controllers-reset")
                    .px_3()
                    .py_1()
                    .rounded_full()
                    .bg(rgb(0x2a1c1d))
                    .border_1()
                    .border_color(rgb(0x5a3033))
                    .hover(|d| d.bg(rgb(0x3a2426)))
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(0xff8c85))
                    .child("Reset All")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.controllers.reset_outputs(&id_reset);
                            cx.notify();
                        }),
                    ),
            );
        }
    }

    let header = div()
        .w_full()
        .px_5()
        .pt(px(30.))
        .pb_2()
        .border_b_1()
        .border_color(rgb(0x1c1f24))
        .flex()
        .items_center()
        .justify_between()
        .child(header_left)
        .child(header_right);

    let body = if let Some(ctrl) = active {
        let left_col = div()
            .flex_1()
            .min_w(px(460.))
            .flex()
            .flex_col()
            .gap_3()
            .child(render_input_deck(
                &ctrl,
                phase_secs,
                card,
                card_border,
                secondary,
            ))
            .child(render_imu_and_status(&ctrl, card, card_border, secondary));

        let right_col = div()
            .w(px(400.))
            .flex()
            .flex_col()
            .gap_2()
            .child(render_lighting_card(
                cx,
                &ctrl,
                card,
                card_border,
                secondary,
            ))
            .child(render_adaptive_triggers_card(
                cx,
                &ctrl,
                trigger_target,
                card,
                card_border,
                secondary,
            ))
            .child(render_haptics_card(cx, &ctrl, card, card_border, secondary));

        div()
            .flex_1()
            .id("controllers-scroll")
            .overflow_y_scroll()
            .px_5()
            .py_3()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_start()
                    .gap_3()
                    .child(left_col)
                    .child(right_col),
            )
            .into_any_element()
    } else {
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .w(px(480.))
                    .bg(card)
                    .border_1()
                    .border_color(card_border)
                    .rounded(px(24.))
                    .p_6()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .size(px(56.))
                            .rounded_full()
                            .bg(rgb(0x1f242c))
                            .border_1()
                            .border_color(rgb(0x323945))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(24.))
                            .text_color(accent)
                            .child("◎"),
                    )
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .child("Waiting for a controller"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(secondary)
                            .child("Connect a DualSense, DualShock 4, Xbox, or any standard gamepad over USB or Bluetooth. DualSense controllers unlock live touchpad, IMU, lightbar, player LEDs, rumble, and adaptive trigger controls."),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pt_2()
                            .child(
                                div()
                                    .id("empty-rescan")
                                    .px_4()
                                    .py_2()
                                    .rounded_full()
                                    .bg(pill)
                                    .border_1()
                                    .border_color(pill_border)
                                    .hover(|d| d.bg(rgb(0x2e3238)))
                                    .cursor_pointer()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .child("Rescan Devices")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.controllers.rescan();
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("empty-preview")
                                    .px_4()
                                    .py_2()
                                    .rounded_full()
                                    .bg(accent)
                                    .hover(|d| d.bg(rgb(0x69baff)))
                                    .cursor_pointer()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(0xffffff))
                                    .child("Open DualSense Preview")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.controllers.preview = true;
                                            this.controllers.preview_started = Instant::now();
                                            this.controllers.selected_id =
                                                Some("preview:dualsense".into());
                                            cx.notify();
                                        }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(tertiary)
                            .child("Press Esc to return home"),
                    ),
            )
            .into_any_element()
    };

    div()
        .size_full()
        .bg(canvas)
        .flex()
        .flex_col()
        .child(header)
        .child(body)
}

fn render_input_deck(
    ctrl: &ControllerState,
    phase_secs: f32,
    card: gpui::Rgba,
    card_border: gpui::Rgba,
    secondary: gpui::Rgba,
) -> impl IntoElement {
    let b = ctrl.buttons;
    let is_ps = ctrl.kind.is_playstation();
    let brightness_scale = match ctrl.output.lightbar_brightness {
        LightbarBrightness::High => 1.0,
        LightbarBrightness::Medium => 0.56,
        LightbarBrightness::Low => 0.25,
    };
    let lb_color = rgb(scaled_rgb_u32(ctrl.output.lightbar_rgb, brightness_scale));

    // Top row: L2 / L1 and R1 / R2
    let triggers_row = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_2()
                .child(trigger_meter(
                    "L2",
                    ctrl.l2_analog,
                    ctrl.has_adaptive_triggers
                        .then_some(ctrl.output.left_trigger.label()),
                ))
                .child(bumper_pill(if is_ps { "L1" } else { "LB" }, b.l1)),
        )
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_2()
                .child(trigger_meter(
                    "R2",
                    ctrl.r2_analog,
                    ctrl.has_adaptive_triggers
                        .then_some(ctrl.output.right_trigger.label()),
                ))
                .child(bumper_pill(if is_ps { "R1" } else { "RB" }, b.r1)),
        );

    // Middle row: D-Pad | Touchpad + Center buttons | Face buttons
    let dpad = render_dpad(b);
    let center = render_touchpad_cluster(ctrl, lb_color, phase_secs, secondary);
    let face = render_face_buttons(b, is_ps);

    let middle_row = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .py_2()
        .child(dpad)
        .child(center)
        .child(face);

    // Bottom row: Left Stick & Right Stick precision scopes
    let sticks_row = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(stick_scope(
            "Left Stick",
            "L3",
            ctrl.left_stick,
            b.l3,
            secondary,
        ))
        .child(stick_scope(
            "Right Stick",
            "R3",
            ctrl.right_stick,
            b.r3,
            secondary,
        ));

    div()
        .w_full()
        .bg(card)
        .border_1()
        .border_color(card_border)
        .rounded(px(18.))
        .p_3()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .child(ctrl.name.clone()),
                )
                .child(div().flex().items_center().gap_2().when_some(
                    ctrl.battery_percent,
                    |d, pct| {
                        d.child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded_full()
                                .bg(rgb(0x1f242b))
                                .text_xs()
                                .text_color(if ctrl.charging {
                                    rgb(0x3ddb8a)
                                } else {
                                    secondary
                                })
                                .child(if ctrl.charging {
                                    format!("⚡ {pct}%")
                                } else {
                                    format!("Bat {pct}%")
                                }),
                        )
                    },
                )),
        )
        .child(triggers_row)
        .child(middle_row)
        .child(sticks_row)
}

fn trigger_meter(label: &str, value: u8, mode: Option<&str>) -> impl IntoElement {
    let pct = (value as f32 / 255.0).clamp(0.0, 1.0);
    let fill_w = (pct * 100.0).round();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(if value > 8 {
                                    rgb(0x57adff)
                                } else {
                                    rgb(0xd0d5dc)
                                })
                                .child(label.to_string()),
                        )
                        .when_some(mode, |d, m| {
                            d.child(
                                div()
                                    .px_2()
                                    .rounded_full()
                                    .bg(if m == "Off" {
                                        rgb(0x1d2026)
                                    } else {
                                        rgb(0x1d344a)
                                    })
                                    .text_size(px(10.))
                                    .text_color(if m == "Off" {
                                        rgb(0x767e88)
                                    } else {
                                        rgb(0x7cc1ff)
                                    })
                                    .child(m.to_string()),
                            )
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x8f969e))
                        .child(format!("{:3}% ({value})", (pct * 100.0).round() as u32)),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(10.))
                .rounded_full()
                .bg(rgb(0x0d0f12))
                .border_1()
                .border_color(rgb(0x262a32))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(gpui::relative(fill_w / 100.0))
                        .rounded_full()
                        .bg(rgb(0x57adff)),
                ),
        )
}

fn bumper_pill(label: &str, pressed: bool) -> impl IntoElement {
    div()
        .w_full()
        .h(px(26.))
        .rounded_full()
        .bg(if pressed {
            rgb(0x57adff)
        } else {
            rgb(0x1f2228)
        })
        .border_1()
        .border_color(if pressed {
            rgb(0x7cc1ff)
        } else {
            rgb(0x30353e)
        })
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .text_color(if pressed {
            rgb(0xffffff)
        } else {
            rgb(0xb0b7c0)
        })
        .child(label.to_string())
}

fn dpad_cell(label: &str, pressed: bool) -> impl IntoElement {
    div()
        .size(px(34.))
        .rounded(px(8.))
        .bg(if pressed {
            rgb(0x57adff)
        } else {
            rgb(0x1f2228)
        })
        .border_1()
        .border_color(if pressed {
            rgb(0x7cc1ff)
        } else {
            rgb(0x323740)
        })
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .text_color(if pressed {
            rgb(0xffffff)
        } else {
            rgb(0x9aa1a9)
        })
        .child(label.to_string())
}

fn render_dpad(b: ButtonState) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .child(dpad_cell("▲", b.dpad_up))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(dpad_cell("◀", b.dpad_left))
                .child(
                    div()
                        .size(px(34.))
                        .rounded(px(8.))
                        .bg(rgb(0x14171b))
                        .border_1()
                        .border_color(rgb(0x23272f)),
                )
                .child(dpad_cell("▶", b.dpad_right)),
        )
        .child(dpad_cell("▼", b.dpad_down))
}

fn face_btn(label: &str, pressed: bool, active_hex: u32) -> impl IntoElement {
    div()
        .size(px(36.))
        .rounded_full()
        .bg(if pressed {
            rgb(active_hex)
        } else {
            rgb(0x1f2228)
        })
        .border_1()
        .border_color(if pressed {
            rgb(0xffffff)
        } else {
            rgb(0x323740)
        })
        .flex()
        .items_center()
        .justify_center()
        .text_sm()
        .font_weight(FontWeight::BOLD)
        .text_color(if pressed {
            rgb(0xffffff)
        } else {
            rgb(active_hex)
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
        .gap_1()
        .child(face_btn(top, b.triangle, 0x3ddb8a))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(face_btn(left, b.square, 0xb88cff))
                .child(div().size(px(34.)))
                .child(face_btn(right, b.circle, 0xff6b62)),
        )
        .child(face_btn(bottom, b.cross, 0x57adff))
}

fn small_pill(label: &str, pressed: bool) -> impl IntoElement {
    div()
        .px_2()
        .py_1()
        .rounded_full()
        .bg(if pressed {
            rgb(0x57adff)
        } else {
            rgb(0x1f2228)
        })
        .border_1()
        .border_color(if pressed {
            rgb(0x7cc1ff)
        } else {
            rgb(0x323740)
        })
        .text_size(px(10.))
        .font_weight(FontWeight::BOLD)
        .text_color(if pressed {
            rgb(0xffffff)
        } else {
            rgb(0x9aa1a9)
        })
        .child(label.to_string())
}

fn render_touchpad_cluster(
    ctrl: &ControllerState,
    lb_color: gpui::Rgba,
    phase_secs: f32,
    secondary: gpui::Rgba,
) -> impl IntoElement {
    let b = ctrl.buttons;
    let pad_w = 200.0f32;
    let pad_h = 104.0f32;

    let mut pad = div()
        .w(px(pad_w))
        .h(px(pad_h))
        .relative()
        .rounded(px(14.))
        .bg(if b.touchpad {
            rgb(0x1b2736)
        } else {
            rgb(0x0d0f13)
        })
        .border_2()
        .border_color(if b.touchpad {
            rgb(0x57adff)
        } else if ctrl.has_hid_output {
            lb_color
        } else {
            rgb(0x2d323b)
        })
        .overflow_hidden()
        // Subtle center crosshairs
        .child(
            div()
                .absolute()
                .top(px(pad_h / 2.0))
                .left(px(0.))
                .w_full()
                .h(px(1.))
                .bg(rgb(0x1c2028)),
        )
        .child(
            div()
                .absolute()
                .left(px(pad_w / 2.0))
                .top(px(0.))
                .h_full()
                .w(px(1.))
                .bg(rgb(0x1c2028)),
        );

    if !ctrl.has_touchpad {
        pad = pad.child(
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(0x525862))
                .child("No Touchpad"),
        );
    } else {
        let dot_colors = [rgb(0x57adff), rgb(0x3ddb8a)];
        for (idx, touch) in ctrl.touches.iter().enumerate() {
            if touch.active {
                let x = (touch.norm_x() * (pad_w - 18.0)).clamp(0.0, pad_w - 18.0);
                let y = (touch.norm_y() * (pad_h - 18.0)).clamp(0.0, pad_h - 18.0);
                pad = pad.child(
                    div()
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .size(px(18.))
                        .rounded_full()
                        .bg(dot_colors[idx])
                        .border_2()
                        .border_color(rgb(0xffffff))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(9.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(0x050505))
                        .child(format!("{}", idx + 1)),
                );
            }
        }
    }

    // 5 Player LEDs bar directly beneath touchpad
    let mut led_bar = div().flex().items_center().justify_center().gap_2().pt_1();
    for i in 0..5 {
        let on = (ctrl.output.player_leds & (1 << i)) != 0 && ctrl.has_hid_output;
        led_bar = led_bar.child(div().size(px(6.)).rounded_full().bg(if on {
            rgb(0xffffff)
        } else {
            rgb(0x2a2e36)
        }));
    }

    let touch_readout = if ctrl.has_touchpad {
        let fmt_t = |label: &str, t: TouchPoint| {
            if t.active {
                format!("{label}: {:4},{:4}", t.x, t.y)
            } else {
                format!("{label}: —")
            }
        };
        format!(
            "{}   {}",
            fmt_t("T1", ctrl.touches[0]),
            fmt_t("T2", ctrl.touches[1])
        )
    } else {
        "Touchpad unavailable".to_string()
    };

    let mute_led_color = match ctrl.output.mute_led {
        MuteLedMode::Off => rgb(0x3a3f48),
        MuteLedMode::Solid => rgb(0xff9f43),
        MuteLedMode::Pulse => {
            let wave = 0.25 + 0.75 * (0.5 + 0.5 * (phase_secs * 5.0).sin());
            rgb(scaled_rgb_u32([0xff, 0x9f, 0x43], wave))
        }
    };

    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(small_pill(
                    if ctrl.kind.is_playstation() {
                        "Create"
                    } else {
                        "View"
                    },
                    b.create,
                ))
                .child(pad)
                .child(small_pill(
                    if ctrl.kind.is_playstation() {
                        "Options"
                    } else {
                        "Menu"
                    },
                    b.options,
                )),
        )
        .child(led_bar)
        .child(
            div()
                .text_size(px(10.))
                .text_color(secondary)
                .child(touch_readout),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .pt_1()
                .child(small_pill(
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
                        .py_1()
                        .rounded_full()
                        .bg(if b.mute { rgb(0xff9f43) } else { rgb(0x1f2228) })
                        .border_1()
                        .border_color(if b.mute { rgb(0xffbe76) } else { rgb(0x323740) })
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(div().size(px(6.)).rounded_full().bg(mute_led_color))
                        .child(
                            div()
                                .text_size(px(10.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(if b.mute { rgb(0x050505) } else { rgb(0x9aa1a9) })
                                .child("Mute"),
                        ),
                ),
        )
}

fn stick_scope(
    title: &str,
    click_label: &str,
    xy: [f32; 2],
    clicked: bool,
    secondary: gpui::Rgba,
) -> impl IntoElement {
    let size_px = 98.0f32;
    let radius = size_px / 2.0 - 8.0;
    let dot_x = size_px / 2.0 + xy[0].clamp(-1.0, 1.0) * radius - 7.0;
    let dot_y = size_px / 2.0 - xy[1].clamp(-1.0, 1.0) * radius - 7.0;
    let mag = (xy[0] * xy[0] + xy[1] * xy[1]).sqrt().min(1.0);

    div()
        .flex_1()
        .bg(rgb(0x101216))
        .border_1()
        .border_color(if clicked {
            rgb(0x57adff)
        } else {
            rgb(0x242830)
        })
        .rounded(px(16.))
        .p_3()
        .flex()
        .items_center()
        .gap_3()
        .child(
            div()
                .size(px(size_px))
                .relative()
                .rounded_full()
                .bg(rgb(0x090b0e))
                .border_1()
                .border_color(if clicked {
                    rgb(0x57adff)
                } else {
                    rgb(0x2e333c)
                })
                // Crosshairs
                .child(
                    div()
                        .absolute()
                        .top(px(size_px / 2.0))
                        .left(px(0.))
                        .w_full()
                        .h(px(1.))
                        .bg(rgb(0x1e232b)),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(size_px / 2.0))
                        .top(px(0.))
                        .h_full()
                        .w(px(1.))
                        .bg(rgb(0x1e232b)),
                )
                // Inner 15% deadzone ring
                .child(
                    div()
                        .absolute()
                        .left(px(size_px / 2.0 - 12.0))
                        .top(px(size_px / 2.0 - 12.0))
                        .size(px(24.))
                        .rounded_full()
                        .border_1()
                        .border_color(rgb(0x2a303a)),
                )
                // Live stick position dot
                .child(
                    div()
                        .absolute()
                        .left(px(dot_x))
                        .top(px(dot_y))
                        .size(px(14.))
                        .rounded_full()
                        .bg(if clicked {
                            rgb(0x3ddb8a)
                        } else {
                            rgb(0x57adff)
                        })
                        .border_2()
                        .border_color(rgb(0xffffff)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .child(title.to_string()),
                        )
                        .child(small_pill(click_label, clicked)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(secondary)
                        .child(format!("X  {:+.2}", xy[0])),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(secondary)
                        .child(format!("Y  {:+.2}", xy[1])),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x6c7480))
                        .child(format!("R   {:.2}", mag)),
                ),
        )
}

fn render_imu_and_status(
    ctrl: &ControllerState,
    card: gpui::Rgba,
    card_border: gpui::Rgba,
    secondary: gpui::Rgba,
) -> impl IntoElement {
    let imu: ImuState = ctrl.imu;
    div()
        .w_full()
        .bg(card)
        .border_1()
        .border_color(card_border)
        .rounded(px(18.))
        .p_3()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .child("Motion Sensors (IMU)"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(secondary)
                        .child(if ctrl.has_imu {
                            "6-axis Gyro + Accel"
                        } else {
                            "Not exposed on this controller"
                        }),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .gap_4()
                .opacity(if ctrl.has_imu { 1.0 } else { 0.45 })
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(secondary)
                                .child("Gyroscope (rad/s)"),
                        )
                        .child(signed_bar("Pitch", imu.gyro[0], 6.0, rgb(0x57adff)))
                        .child(signed_bar("Yaw", imu.gyro[1], 6.0, rgb(0x3ddb8a)))
                        .child(signed_bar("Roll", imu.gyro[2], 6.0, rgb(0xb88cff))),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(secondary)
                                .child("Accelerometer (g)"),
                        )
                        .child(signed_bar("X", imu.accel[0], 2.0, rgb(0xff9f43)))
                        .child(signed_bar("Y", imu.accel[1], 2.0, rgb(0x57adff)))
                        .child(signed_bar("Z", imu.accel[2], 2.0, rgb(0x3ddb8a))),
                ),
        )
}

fn signed_bar(label: &str, value: f32, max_abs: f32, color: gpui::Rgba) -> impl IntoElement {
    let norm = (value / max_abs).clamp(-1.0, 1.0);
    let half_pct = norm.abs() * 0.5;
    let left_pct = if norm >= 0.0 { 0.5 } else { 0.5 - half_pct };
    div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(36.))
                .text_xs()
                .text_color(rgb(0x8f969e))
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .h(px(8.))
                .relative()
                .rounded_full()
                .bg(rgb(0x0d0f12))
                .border_1()
                .border_color(rgb(0x232730))
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .left(gpui::relative(0.5))
                        .top(px(0.))
                        .w(px(1.))
                        .h_full()
                        .bg(rgb(0x323742)),
                )
                .child(
                    div()
                        .absolute()
                        .left(gpui::relative(left_pct))
                        .top(px(0.))
                        .w(gpui::relative(half_pct))
                        .h_full()
                        .bg(color),
                ),
        )
        .child(
            div()
                .w(px(46.))
                .text_xs()
                .text_color(rgb(0xb8bec6))
                .child(format!("{:+.2}", value)),
        )
}

fn render_lighting_card(
    cx: &Context<AppView>,
    ctrl: &ControllerState,
    card: gpui::Rgba,
    card_border: gpui::Rgba,
    secondary: gpui::Rgba,
) -> impl IntoElement {
    let enabled = ctrl.has_hid_output;
    let is_ds = ctrl.kind.is_dualsense();
    let out = ctrl.output;
    let id = ctrl.id.clone();
    let [r, g, b] = out.lightbar_rgb;

    let presets: [(&str, [u8; 3]); 8] = [
        ("PS Blue", [0x00, 0x66, 0xff]),
        ("White", [0xff, 0xff, 0xff]),
        ("Red", [0xff, 0x2a, 0x3c]),
        ("Emerald", [0x1e, 0xd7, 0x76]),
        ("Violet", [0x9b, 0x51, 0xff]),
        ("Amber", [0xff, 0x99, 0x00]),
        ("Cyan", [0x00, 0xd8, 0xff]),
        ("Off", [0x00, 0x00, 0x00]),
    ];

    let mut swatches = div().flex().items_center().gap_2();
    for (idx, (_, color)) in presets.iter().enumerate() {
        let active_swatch = out.lightbar_rgb == *color && !ctrl.rainbow;
        let id_c = id.clone();
        let mut next_out = out;
        next_out.lightbar_rgb = *color;
        swatches = swatches.child(
            div()
                .id(SharedString::from(format!("lb-preset-{idx}")))
                .size(px(26.))
                .rounded_full()
                .bg(rgb(rgb_u32(*color)))
                .border_2()
                .border_color(if active_swatch {
                    rgb(0xffffff)
                } else {
                    rgb(0x3a3f48)
                })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if enabled {
                            this.controllers.set_rainbow(&id_c, false);
                            this.controllers.apply_output(&id_c, next_out);
                            cx.notify();
                        }
                    }),
                ),
        );
    }

    let id_rainbow = id.clone();
    let rainbow_on = ctrl.rainbow;

    // 5 Player LEDs + presets
    let mut led_dots = div().flex().items_center().gap_2();
    for i in 0..5u8 {
        let bit = 1u8 << i;
        let on = (out.player_leds & bit) != 0;
        let id_c = id.clone();
        let mut next_out = out;
        next_out.player_leds ^= bit;
        led_dots = led_dots.child(
            div()
                .id(SharedString::from(format!("player-led-{i}")))
                .size(px(18.))
                .rounded_full()
                .bg(if on { rgb(0xffffff) } else { rgb(0x1f2228) })
                .border_1()
                .border_color(if on { rgb(0x57adff) } else { rgb(0x383c42) })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if enabled && is_ds {
                            this.controllers.apply_output(&id_c, next_out);
                            cx.notify();
                        }
                    }),
                ),
        );
    }

    let led_presets: [(&str, u8); 6] = [
        ("Off", 0x00),
        ("P1", 0x04),
        ("P2", 0x0a),
        ("P3", 0x15),
        ("P4", 0x1b),
        ("All", 0x1f),
    ];
    let mut led_preset_row = div().flex().items_center().gap_1();
    for (idx, (label, mask)) in led_presets.iter().enumerate() {
        let active_p = (out.player_leds & 0x1f) == *mask;
        let id_c = id.clone();
        let mut next_out = out;
        next_out.player_leds = *mask;
        led_preset_row = led_preset_row.child(segment_pill(
            cx,
            &format!("led-preset-{idx}"),
            label,
            active_p,
            move |this| {
                if enabled && is_ds {
                    this.controllers.apply_output(&id_c, next_out);
                }
            },
        ));
    }

    let brightness_row = div()
        .flex()
        .items_center()
        .gap_1()
        .child(brightness_pill(
            cx,
            &id,
            out,
            enabled && is_ds,
            "High",
            LightbarBrightness::High,
        ))
        .child(brightness_pill(
            cx,
            &id,
            out,
            enabled && is_ds,
            "Med",
            LightbarBrightness::Medium,
        ))
        .child(brightness_pill(
            cx,
            &id,
            out,
            enabled && is_ds,
            "Low",
            LightbarBrightness::Low,
        ));

    let mute_row = div()
        .flex()
        .items_center()
        .gap_1()
        .child(mute_pill(
            cx,
            &id,
            out,
            enabled && is_ds,
            "Off",
            MuteLedMode::Off,
        ))
        .child(mute_pill(
            cx,
            &id,
            out,
            enabled && is_ds,
            "Solid",
            MuteLedMode::Solid,
        ))
        .child(mute_pill(
            cx,
            &id,
            out,
            enabled && is_ds,
            "Pulse",
            MuteLedMode::Pulse,
        ));

    div()
        .w_full()
        .bg(card)
        .border_1()
        .border_color(card_border)
        .rounded(px(18.))
        .p_3()
        .opacity(if enabled { 1.0 } else { 0.45 })
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .child("Lightbar & LEDs"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(secondary)
                                .child(format!("#{r:02X}{g:02X}{b:02X}")),
                        ),
                )
                .child(
                    div()
                        .id("lb-rainbow")
                        .px_2()
                        .py_1()
                        .rounded_full()
                        .bg(if rainbow_on {
                            rgb(0x57adff)
                        } else {
                            rgb(0x24262a)
                        })
                        .border_1()
                        .border_color(if rainbow_on {
                            rgb(0x7cc1ff)
                        } else {
                            rgb(0x383c42)
                        })
                        .cursor_pointer()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(if rainbow_on {
                            rgb(0xffffff)
                        } else {
                            rgb(0xc8ced6)
                        })
                        .child("Rainbow")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                if enabled {
                                    this.controllers.set_rainbow(&id_rainbow, !rainbow_on);
                                    cx.notify();
                                }
                            }),
                        ),
                ),
        )
        .child(swatches)
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(rgb_step_bar(cx, "R", r, 0xff5252, &id, out, enabled, 0))
                .child(rgb_step_bar(cx, "G", g, 0x3ddb8a, &id, out, enabled, 1))
                .child(rgb_step_bar(cx, "B", b, 0x57adff, &id, out, enabled, 2)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(secondary).child("Brightness"))
                .child(brightness_row),
        )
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
                        .child(div().text_xs().text_color(secondary).child("Player LEDs"))
                        .child(led_dots),
                )
                .child(led_preset_row),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(secondary).child("Mute LED"))
                .child(mute_row),
        )
}

fn rgb_step_bar(
    cx: &Context<AppView>,
    label: &str,
    value: u8,
    fill_hex: u32,
    id: &str,
    out: DualSenseOutput,
    enabled: bool,
    channel: usize,
) -> impl IntoElement {
    let steps = 16usize;
    let active_step = ((value as f32 / 255.0) * (steps - 1) as f32).round() as usize;
    let mut bar = div().flex_1().flex().items_center().gap(px(2.));
    for s in 0..steps {
        let filled = s <= active_step && value > 0;
        let next_val = ((s as f32 / (steps - 1) as f32) * 255.0).round() as u8;
        let id_c = id.to_string();
        let mut next_out = out;
        next_out.lightbar_rgb[channel] = next_val;
        bar = bar.child(
            div()
                .id(SharedString::from(format!("rgb-{channel}-{s}")))
                .flex_1()
                .h(px(9.))
                .rounded(px(3.))
                .bg(if filled { rgb(fill_hex) } else { rgb(0x1b1e24) })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if enabled {
                            this.controllers.set_rainbow(&id_c, false);
                            this.controllers.apply_output(&id_c, next_out);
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
                .w(px(14.))
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(0x8f969e))
                .child(label.to_string()),
        )
        .child(bar)
        .child(
            div()
                .w(px(28.))
                .text_xs()
                .text_color(rgb(0xb8bec6))
                .child(format!("{value:3}")),
        )
}

fn brightness_pill(
    cx: &Context<AppView>,
    id: &str,
    out: DualSenseOutput,
    enabled: bool,
    label: &str,
    mode: LightbarBrightness,
) -> impl IntoElement {
    let id_c = id.to_string();
    let mut next_out = out;
    next_out.lightbar_brightness = mode;
    segment_pill(
        cx,
        format!("bright-{label}"),
        label,
        out.lightbar_brightness == mode,
        move |this| {
            if enabled {
                this.controllers.apply_output(&id_c, next_out);
            }
        },
    )
}

fn mute_pill(
    cx: &Context<AppView>,
    id: &str,
    out: DualSenseOutput,
    enabled: bool,
    label: &str,
    mode: MuteLedMode,
) -> impl IntoElement {
    let id_c = id.to_string();
    let mut next_out = out;
    next_out.mute_led = mode;
    segment_pill(
        cx,
        format!("mute-led-{label}"),
        label,
        out.mute_led == mode,
        move |this| {
            if enabled {
                this.controllers.apply_output(&id_c, next_out);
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

fn render_adaptive_triggers_card(
    cx: &Context<AppView>,
    ctrl: &ControllerState,
    target: TriggerTarget,
    card: gpui::Rgba,
    card_border: gpui::Rgba,
    secondary: gpui::Rgba,
) -> impl IntoElement {
    let enabled = ctrl.has_adaptive_triggers;
    let out = ctrl.output;
    let id = ctrl.id.clone();

    let current_effect = match target {
        TriggerTarget::Right => out.right_trigger,
        TriggerTarget::Left | TriggerTarget::Both => out.left_trigger,
    };

    let target_row = div()
        .flex()
        .items_center()
        .gap_1()
        .child(segment_pill(
            cx,
            "trig-target-both",
            "Both",
            target == TriggerTarget::Both,
            |this| this.controllers.trigger_target = TriggerTarget::Both,
        ))
        .child(segment_pill(
            cx,
            "trig-target-l2",
            "L2",
            target == TriggerTarget::Left,
            |this| this.controllers.trigger_target = TriggerTarget::Left,
        ))
        .child(segment_pill(
            cx,
            "trig-target-r2",
            "R2",
            target == TriggerTarget::Right,
            |this| this.controllers.trigger_target = TriggerTarget::Right,
        ));

    let presets: [(&str, TriggerEffect); 7] = [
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
            "Machine Gun",
            TriggerEffect::Vibration {
                position: 2,
                amplitude: 7,
                frequency: 35,
            },
        ),
        (
            "Bow",
            TriggerEffect::Bow {
                start: 1,
                end: 6,
                strength: 5,
                snap_force: 7,
            },
        ),
        (
            "Slope",
            TriggerEffect::SlopeFeedback {
                start: 1,
                end: 9,
                start_strength: 1,
                end_strength: 8,
            },
        ),
    ];

    let mut preset_row = div().flex().flex_wrap().gap_1();
    for (idx, (label, eff)) in presets.iter().enumerate() {
        let is_active = std::mem::discriminant(&current_effect) == std::mem::discriminant(eff)
            && match (current_effect, *eff) {
                (
                    TriggerEffect::Feedback { strength: a, .. },
                    TriggerEffect::Feedback { strength: b, .. },
                ) => (a <= 4) == (b <= 4),
                _ => true,
            };
        let id_c = id.clone();
        let next_out = apply_trigger_effect(out, target, *eff);
        preset_row = preset_row.child(segment_pill(
            cx,
            &format!("trig-preset-{idx}"),
            label,
            is_active,
            move |this| {
                if enabled {
                    this.controllers.apply_output(&id_c, next_out);
                }
            },
        ));
    }

    // Dynamic fine-tuning parameters for current trigger effect
    let mut params = div().flex().flex_col().gap_2();
    match current_effect {
        TriggerEffect::Off => {
            params = params.child(
                div()
                    .text_xs()
                    .text_color(secondary)
                    .child("Select a preset above to feel real-time resistance on L2 / R2."),
            );
        }
        TriggerEffect::Feedback { position, strength } => {
            params = params
                .child(param_step_bar(
                    cx,
                    "trig-fb-pos",
                    "Start Zone",
                    position,
                    0,
                    9,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Feedback {
                                position: val,
                                strength,
                            },
                        )
                    },
                ))
                .child(param_step_bar(
                    cx,
                    "trig-fb-str",
                    "Resistance",
                    strength,
                    1,
                    8,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Feedback {
                                position,
                                strength: val,
                            },
                        )
                    },
                ));
        }
        TriggerEffect::Weapon {
            start,
            end,
            strength,
        } => {
            params = params
                .child(param_step_bar(
                    cx,
                    "trig-wp-start",
                    "Start",
                    start,
                    2,
                    7,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Weapon {
                                start: val,
                                end: end.max(val + 1).min(8),
                                strength,
                            },
                        )
                    },
                ))
                .child(param_step_bar(
                    cx,
                    "trig-wp-end",
                    "Break",
                    end,
                    3,
                    8,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Weapon {
                                start: start.min(val.saturating_sub(1)).max(2),
                                end: val,
                                strength,
                            },
                        )
                    },
                ))
                .child(param_step_bar(
                    cx,
                    "trig-wp-str",
                    "Force",
                    strength,
                    1,
                    8,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Weapon {
                                start,
                                end,
                                strength: val,
                            },
                        )
                    },
                ));
        }
        TriggerEffect::Vibration {
            position,
            amplitude,
            frequency,
        } => {
            let freq_step = ((frequency as f32 / 10.0).round() as u8).clamp(1, 10);
            params = params
                .child(param_step_bar(
                    cx,
                    "trig-vib-pos",
                    "Start",
                    position,
                    0,
                    9,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Vibration {
                                position: val,
                                amplitude,
                                frequency,
                            },
                        )
                    },
                ))
                .child(param_step_bar(
                    cx,
                    "trig-vib-amp",
                    "Amplitude",
                    amplitude,
                    1,
                    8,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Vibration {
                                position,
                                amplitude: val,
                                frequency,
                            },
                        )
                    },
                ))
                .child(param_step_bar(
                    cx,
                    "trig-vib-freq",
                    &format!("Freq ({frequency} Hz)"),
                    freq_step,
                    1,
                    10,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Vibration {
                                position,
                                amplitude,
                                frequency: val.saturating_mul(10).max(5),
                            },
                        )
                    },
                ));
        }
        TriggerEffect::Bow {
            start,
            end,
            strength,
            snap_force,
        } => {
            params = params
                .child(param_step_bar(
                    cx,
                    "trig-bow-str",
                    "Pull Force",
                    strength,
                    1,
                    8,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Bow {
                                start,
                                end,
                                strength: val,
                                snap_force,
                            },
                        )
                    },
                ))
                .child(param_step_bar(
                    cx,
                    "trig-bow-snap",
                    "Snap Back",
                    snap_force,
                    1,
                    8,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::Bow {
                                start,
                                end,
                                strength,
                                snap_force: val,
                            },
                        )
                    },
                ));
        }
        TriggerEffect::SlopeFeedback {
            start,
            end,
            start_strength,
            end_strength,
        } => {
            params = params
                .child(param_step_bar(
                    cx,
                    "trig-slope-s",
                    "Start Force",
                    start_strength,
                    1,
                    8,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::SlopeFeedback {
                                start,
                                end,
                                start_strength: val,
                                end_strength,
                            },
                        )
                    },
                ))
                .child(param_step_bar(
                    cx,
                    "trig-slope-e",
                    "End Force",
                    end_strength,
                    1,
                    8,
                    &id,
                    enabled,
                    move |val| {
                        apply_trigger_effect(
                            out,
                            target,
                            TriggerEffect::SlopeFeedback {
                                start,
                                end,
                                start_strength,
                                end_strength: val,
                            },
                        )
                    },
                ));
        }
    }

    div()
        .w_full()
        .bg(card)
        .border_1()
        .border_color(card_border)
        .rounded(px(18.))
        .p_3()
        .opacity(if enabled { 1.0 } else { 0.45 })
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .child("Adaptive Triggers"),
                )
                .child(target_row),
        )
        .child(preset_row)
        .child(params)
}

fn param_step_bar(
    cx: &Context<AppView>,
    id_prefix: &str,
    label: &str,
    value: u8,
    min: u8,
    max: u8,
    ctrl_id: &str,
    enabled: bool,
    build_output: impl Fn(u8) -> DualSenseOutput + Copy + 'static,
) -> impl IntoElement {
    let mut row = div().flex_1().flex().items_center().gap(px(2.));
    for v in min..=max {
        let filled = v <= value;
        let id_c = ctrl_id.to_string();
        row = row.child(
            div()
                .id(SharedString::from(format!("{id_prefix}-{v}")))
                .flex_1()
                .h(px(9.))
                .rounded(px(3.))
                .bg(if filled { rgb(0x57adff) } else { rgb(0x1b1e24) })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if enabled {
                            this.controllers.apply_output(&id_c, build_output(v));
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
                .w(px(86.))
                .text_xs()
                .text_color(rgb(0x8f969e))
                .child(label.to_string()),
        )
        .child(row)
        .child(
            div()
                .w(px(20.))
                .text_xs()
                .text_color(rgb(0xb8bec6))
                .child(format!("{value}")),
        )
}

fn render_haptics_card(
    cx: &Context<AppView>,
    ctrl: &ControllerState,
    card: gpui::Rgba,
    card_border: gpui::Rgba,
    secondary: gpui::Rgba,
) -> impl IntoElement {
    let enabled = ctrl.has_hid_output;
    let out = ctrl.output;
    let id = ctrl.id.clone();

    let id_pl = id.clone();
    let id_pr = id.clone();
    let id_pb = id.clone();
    let id_stop = id.clone();
    let mut stop_out = out;
    stop_out.rumble_left = 0;
    stop_out.rumble_right = 0;

    div()
        .w_full()
        .bg(card)
        .border_1()
        .border_color(card_border)
        .rounded(px(18.))
        .p_3()
        .opacity(if enabled { 1.0 } else { 0.45 })
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .child("Haptics & Rumble"),
                )
                .child(div().text_xs().text_color(secondary).child(if enabled {
                    "Dual Motors"
                } else {
                    "DualSense HID"
                })),
        )
        .child(rumble_bar(
            cx,
            "Heavy (L)",
            out.rumble_left,
            &id,
            out,
            enabled,
            true,
        ))
        .child(rumble_bar(
            cx,
            "Light (R)",
            out.rumble_right,
            &id,
            out,
            enabled,
            false,
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(segment_pill(
                    cx,
                    "rumble-pulse-l",
                    "Pulse L",
                    false,
                    move |this| {
                        if enabled {
                            this.controllers.pulse_rumble(&id_pl, 220, 0, 350);
                        }
                    },
                ))
                .child(segment_pill(
                    cx,
                    "rumble-pulse-r",
                    "Pulse R",
                    false,
                    move |this| {
                        if enabled {
                            this.controllers.pulse_rumble(&id_pr, 0, 220, 350);
                        }
                    },
                ))
                .child(segment_pill(
                    cx,
                    "rumble-pulse-both",
                    "Dual Hit",
                    false,
                    move |this| {
                        if enabled {
                            this.controllers.pulse_rumble(&id_pb, 255, 255, 450);
                        }
                    },
                ))
                .child(segment_pill(
                    cx,
                    "rumble-stop",
                    "Stop",
                    false,
                    move |this| {
                        if enabled {
                            this.controllers.apply_output(&id_stop, stop_out);
                        }
                    },
                )),
        )
}

fn rumble_bar(
    cx: &Context<AppView>,
    label: &str,
    value: u8,
    id: &str,
    out: DualSenseOutput,
    enabled: bool,
    is_left: bool,
) -> impl IntoElement {
    let steps = 11usize; // 0%, 10% .. 100%
    let active_step = ((value as f32 / 255.0) * 10.0).round() as usize;
    let mut bar = div().flex_1().flex().items_center().gap(px(2.));
    for s in 0..steps {
        let filled = s <= active_step && value > 0;
        let next_val = ((s as f32 / 10.0) * 255.0).round() as u8;
        let id_c = id.to_string();
        let mut next_out = out;
        if is_left {
            next_out.rumble_left = next_val;
        } else {
            next_out.rumble_right = next_val;
        }
        bar = bar.child(
            div()
                .id(SharedString::from(format!(
                    "rumble-{}-{s}",
                    if is_left { "l" } else { "r" }
                )))
                .flex_1()
                .h(px(9.))
                .rounded(px(3.))
                .bg(if filled { rgb(0x3ddb8a) } else { rgb(0x1b1e24) })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if enabled {
                            this.controllers.apply_output(&id_c, next_out);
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
                .w(px(64.))
                .text_xs()
                .text_color(rgb(0x8f969e))
                .child(label.to_string()),
        )
        .child(bar)
        .child(
            div()
                .w(px(34.))
                .text_xs()
                .text_color(rgb(0xb8bec6))
                .child(format!("{pct:3}%")),
        )
}

fn segment_pill(
    cx: &Context<AppView>,
    id: impl Into<SharedString>,
    label: &str,
    active: bool,
    f: impl Fn(&mut AppView) + 'static,
) -> impl IntoElement {
    div()
        .id(id.into())
        .px_2()
        .py(px(2.))
        .rounded_full()
        .bg(if active { rgb(0x57adff) } else { rgb(0x24262a) })
        .border_1()
        .border_color(if active { rgb(0x7cc1ff) } else { rgb(0x383c42) })
        .hover(|d| d.bg(if active { rgb(0x69baff) } else { rgb(0x2f333a) }))
        .cursor_pointer()
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .text_color(if active { rgb(0xffffff) } else { rgb(0xc8ced6) })
        .child(label.to_string())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                f(this);
                cx.notify();
            }),
        )
}
