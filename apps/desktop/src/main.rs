// Wire protocol field names mirror the host JSON schema; GPUI view helpers often need
// the window, context, and interaction state as explicit parameters.
#![allow(non_snake_case)]
#![allow(clippy::collapsible_if)]
#![allow(clippy::too_many_arguments)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod audio_startup;
mod control_writer;
mod controller_hub;
mod controllers_view;
#[cfg(target_os = "macos")]
mod decoder;
mod dualsense_3d;
mod dualsense_paths;
mod dualsense_svg;
#[cfg(not(target_os = "macos"))]
mod decoder {
    use anyhow::Result;
    use std::sync::mpsc;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Codec {
        H264,
        Hevc,
    }
    impl Codec {
        pub fn negotiate(host: &[String], preference: Option<&str>) -> Self {
            let has = |name| host.iter().any(|c| c.eq_ignore_ascii_case(name));
            match preference {
                Some("hevc") if has("hevc") => Self::Hevc,
                _ => Self::H264,
            }
        }
        pub fn hardware(self) -> bool {
            true
        }
    }
    #[derive(Clone)]
    pub struct SendFrame;
    pub struct Decoder;
    impl Decoder {
        pub fn new(_codec: Codec, _tx: mpsc::Sender<Result<SendFrame, String>>) -> Self {
            Self
        }
        pub fn decode(&mut self, _au: &[u8], _key: bool, _seq: u32) -> Result<()> {
            Ok(())
        }
    }
}
mod dualsense;
#[cfg(any(target_os = "windows", test))]
mod game_mouse;
mod gamepad;
mod pointer_lock;
mod protocol;
#[cfg(any(target_os = "macos", target_os = "windows", test))]
mod relative_mouse_relay;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use relative_mouse_relay::RelativeMouseRelay;
mod session;
mod theme;
mod updater;
#[cfg(any(target_os = "windows", test))]
mod xinput_pads;
use gpui::{
    App, Application, Bounds, Context, FocusHandle, FontWeight, KeyDownEvent,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render,
    ScrollWheelEvent, SharedString, Subscription, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, prelude::*, px, rgb, rgba, size,
};
#[cfg(target_os = "macos")]
use gpui::{KeyBinding, Menu, MenuItem, SystemMenuType, surface};
gpui::actions!(nanoctl_desktop, [Quit]);
use protocol::*;
use session::{AppEvent, Event, SessionHandle, StreamStats};
use std::{sync::OnceLock, time::Instant};
fn rt() -> &'static tokio::runtime::Runtime {
    static R: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    R.get_or_init(|| tokio::runtime::Runtime::new().unwrap())
}

struct AppView {
    store: DesktopStore,
    address: String,
    editing: bool,
    focus: FocusHandle,
    session: Option<SessionHandle>,
    events: async_channel::Receiver<AppEvent>,
    event_tx: async_channel::Sender<AppEvent>,
    discovered: Vec<DiscoveredHost>,
    agent_child: Option<std::process::Child>,
    agent_status: String,
    host: Option<HostInfo>,
    #[cfg(target_os = "macos")]
    frame: Option<core_video::pixel_buffer::CVPixelBuffer>,
    status: String,
    stats: Option<StreamStats>,
    connecting: bool,
    reconnect: ReconnectState,
    controls: bool,
    view_w: f64,
    view_h: f64,
    scale_factor: f64,
    window_title: String,
    pending_clipboard: Option<String>,
    clipboard_prompt: bool,
    host_key: String,
    audio_enabled: bool,
    display_index: usize,
    preset: usize,
    audio_outputs: Vec<AudioOutput>,
    audio_output_index: usize,
    frame_w: f64,
    frame_h: f64,
    mods: (bool, bool, bool, bool),
    capslock: bool,
    keys: RemoteKeys,
    mouse_buttons: RemoteMouseButtons,
    pointer_lock: pointer_lock::PointerLock,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    relative_mouse_relay: Option<RelativeMouseRelay>,
    _activation_subscription: Subscription,
    last_input: Instant,
    controls_touched: Instant,
    more_open: bool,
    show_logs: bool,
    logs: Vec<String>,
    show_controllers: bool,
    controllers: controllers_view::ControllersUi,
    settings_open: bool,
    hosts_loading: bool,
    discovery_generation: u64,
    updates: updater::UpdateSnapshot,
    update_events: async_channel::Receiver<updater::UpdateSnapshot>,
    update_commands: async_channel::Sender<updater::UpdateCommand>,
}
impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.request_animation_frame();
        let vp = window.viewport_size();
        self.view_w = f32::from(vp.width) as f64;
        self.view_h = f32::from(vp.height) as f64;
        self.scale_factor = f64::from(window.scale_factor()).max(1.0);
        while let Ok(snapshot) = self.update_events.try_recv() {
            self.updates = snapshot;
        }
        if self.pointer_lock.is_active() {
            // GPUI may render before it hands over a key, so wait until after.
            cx.on_next_frame(window, |this, _, _| this.pointer_lock.ui_frame());
        }
        let active = window.is_window_active();
        if active && self.session.is_some() && self.pointer_lock.is_active() {
            self.flush_relative_mouse();
        }
        while let Ok(event) = self.events.try_recv() {
            let (session_id, e) = match event {
                AppEvent::Session { session_id, event } => (session_id, event),
                AppEvent::Hosts { generation, hosts } => {
                    apply_discovery_update(
                        self.discovery_generation,
                        generation,
                        &mut self.discovered,
                        &mut self.hosts_loading,
                        hosts,
                    );
                    continue;
                }
            };
            let was_reconnecting = self.reconnect.reconnecting;
            if !self.reconnect.observe(session_id, &e) {
                continue;
            }
            let video_recovered = was_reconnecting && !self.reconnect.reconnecting;
            match e {
                Event::Progress(s) => {
                    self.status = s.into();
                    push_log(&mut self.logs, self.status.clone());
                }
                Event::Host(h) => {
                    self.host = Some(*h);
                    if !self.reconnect.reconnecting {
                        self.status = "Connected".into();
                        push_log(&mut self.logs, self.status.clone());
                    }
                    self.connecting = false;
                }
                Event::Frame { frame: _f, .. } => {
                    if video_recovered {
                        self.status = "Connected".into();
                        push_log(&mut self.logs, self.status.clone());
                    }
                    #[cfg(target_os = "macos")]
                    {
                        self.frame_w = _f.0.get_width() as f64;
                        self.frame_h = _f.0.get_height() as f64;
                        self.frame = Some(_f.0);
                    }
                }
                Event::Stats(s) => self.stats = Some(s),
                Event::Log(s) => {
                    self.status = s;
                    push_log(&mut self.logs, self.status.clone());
                }
                Event::Closed {
                    reason: s,
                    reconnecting: false,
                    ..
                } => {
                    self.unlock_pointer_lock();
                    self.status = s;
                    push_log(&mut self.logs, self.status.clone());
                    self.reset_session_state();
                }
                Event::Closed {
                    reason: s,
                    reconnecting: true,
                    ..
                } => {
                    self.unlock_pointer_lock();
                    self.status = format!("Reconnecting: {s}");
                    push_log(&mut self.logs, self.status.clone());
                }
                Event::InputReady => {
                    if !self.reconnect.reconnecting {
                        self.status = "Connected".into();
                    }
                    self.connecting = false;
                    if let Some(s) = &self.session {
                        s.send_input(encode_audio(self.audio_enabled));
                        let h = self.store.hosts.get(&self.host_key);
                        s.send_control(
                            String::from_utf8(encode_quality(
                                h.and_then(|x| x.max_fps),
                                h.and_then(|x| x.max_bitrate_kbps),
                                None,
                                None,
                            ))
                            .unwrap_or_default(),
                        )
                    }
                }
                Event::Recording(_) => {}
                Event::AudioOutputs(o, sel) => {
                    self.audio_outputs = o;
                    if let Some(sel) = sel {
                        self.audio_output_index = self
                            .audio_outputs
                            .iter()
                            .position(|x| x.id == sel)
                            .unwrap_or(0)
                    }
                }
                Event::ClipboardText(t) => {
                    let allowed = self
                        .store
                        .hosts
                        .get(&self.host_key)
                        .and_then(|h| h.clipboard);
                    if allowed == Some(true) {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(t))
                    } else if allowed.is_none() {
                        self.release_remote_inputs();
                        self.pending_clipboard = Some(t);
                        self.clipboard_prompt = true
                    }
                }
            }
        }
        let connected = self.session.is_some();
        let desired_title = window_title_for_session(
            connected,
            self.host.as_ref().map(|h| h.hostName.as_str()),
            &self.address,
        );
        if desired_title != self.window_title {
            window.set_window_title(&desired_title);
            self.window_title = desired_title;
        }
        let root = div()
            .id("root")
            .size_full()
            .bg(rgb(theme::APP_BG))
            .text_color(rgb(theme::TEXT))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, w, cx| {
                this.key(e, w, cx);
                this.pointer_lock.ui_handled_input();
            }))
            .on_key_up(cx.listener(|this, e: &gpui::KeyUpEvent, _, cx| {
                this.key_up(e, cx);
                this.pointer_lock.ui_handled_input();
            }))
            .on_modifiers_changed(cx.listener(|this, e: &ModifiersChangedEvent, _, cx| {
                this.modifiers_changed(e, cx);
                this.pointer_lock.ui_handled_input();
            }));
        if connected {
            if self.controls
                && self.controls_touched.elapsed() >= std::time::Duration::from_secs(6)
                && !self.clipboard_prompt
            {
                self.controls = false;
                self.more_open = false;
            }
            #[cfg(target_os = "macos")]
            let has_frame = self.frame.is_some();
            #[cfg(not(target_os = "macos"))]
            let has_frame = false;
            let show_controls = self.controls || self.clipboard_prompt;
            let mut area = div()
                .size_full()
                .flex()
                .relative()
                .bg(rgb(theme::STREAM_BG))
                .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, _| {
                    this.pointer_with_hud(f32::from(e.position.x), f32::from(e.position.y));
                }))
                // Locked clicks belong to the host, even over local HUD buttons.
                .capture_any_mouse_down(cx.listener(|this, e: &MouseDownEvent, _, cx| {
                    if !this.pointer_lock.is_active() {
                        return;
                    }
                    cx.stop_propagation();
                    let button = match e.button {
                        MouseButton::Left => 0,
                        MouseButton::Middle => 1,
                        MouseButton::Right => 2,
                        _ => return,
                    };
                    this.mouse(e, button);
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, e: &MouseDownEvent, _, cx| {
                        this.mouse(e, 0);
                        if this.more_open {
                            this.more_open = false;
                            cx.notify();
                        }
                    }),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(|this, e: &MouseDownEvent, _, cx| {
                        this.mouse(e, 1);
                        if this.more_open {
                            this.more_open = false;
                            cx.notify();
                        }
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, e: &MouseDownEvent, _, cx| {
                        this.mouse(e, 2);
                        if this.more_open {
                            this.more_open = false;
                            cx.notify();
                        }
                    }),
                )
                // Release forwarded buttons before controls can stop the bubble phase.
                .capture_any_mouse_up(cx.listener(|this, e: &MouseUpEvent, _, cx| {
                    if this.pointer_lock.is_active() {
                        cx.stop_propagation();
                    }
                    let button = match e.button {
                        MouseButton::Left => 0,
                        MouseButton::Middle => 1,
                        MouseButton::Right => 2,
                        _ => return,
                    };
                    this.mouse_up(e, button);
                }))
                .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, _| this.wheel(e)));
            #[cfg(target_os = "macos")]
            let rendered_frame = self.frame.clone();
            #[cfg(not(target_os = "macos"))]
            let rendered_frame: Option<()> = None;
            if let Some(_f) = rendered_frame {
                #[cfg(target_os = "macos")]
                {
                    let rect = fit_video_rect(
                        self.view_w,
                        self.view_h,
                        self.frame_w,
                        self.frame_h,
                        self.scale_factor,
                    );
                    area = area.child(
                        div()
                            .absolute()
                            .left(px(rect.x as f32))
                            .top(px(rect.y as f32))
                            .w(px(rect.w as f32))
                            .h(px(rect.h as f32))
                            // The wrapper already fits and snaps the video. A second fit
                            // would move the painted edges away from pointer bounds.
                            .child(surface(_f).object_fit(VIDEO_OBJECT_FIT).size_full()),
                    );
                }
                if self.reconnect.reconnecting {
                    let detail = if self.status.is_empty() {
                        "Reconnecting to host…".to_string()
                    } else {
                        self.status.clone()
                    };
                    area = area.child(
                        div()
                            .absolute()
                            .top(px(theme::layout::STREAM_RECONNECT_TOP))
                            .left(px(0.))
                            .w_full()
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .bg(rgba(theme::OVERLAY_STRONG))
                                    .border_1()
                                    .border_color(rgb(theme::HAIRLINE_STRONG))
                                    .rounded_full()
                                    .px_4()
                                    .py_2()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .on_mouse_move(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Middle,
                                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                                    )
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                                    )
                                    .on_scroll_wheel(
                                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                                    )
                                    .child(
                                        div().size(px(8.)).rounded_full().bg(rgb(theme::WARNING)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(theme::TEXT))
                                            .child(compact_status_text(&detail, 170)),
                                    )
                                    .child(
                                        div()
                                            .id("reconnect-disconnect")
                                            .cursor_pointer()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(theme::ERROR))
                                            .child("Disconnect")
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.disconnect_session(cx);
                                                }),
                                            ),
                                    ),
                            ),
                    );
                }
            } else {
                let pending_host = self
                    .host
                    .as_ref()
                    .map(|h| h.hostName.clone())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| endpoint_label(&self.address));
                let detail = if self.status.is_empty() {
                    "Preparing your desktop".to_string()
                } else {
                    self.status.clone()
                };
                let lower = detail.to_lowercase();
                let stage = if lower.contains("media") || lower.contains("video") {
                    2
                } else if lower.contains("network")
                    || lower.contains("ice")
                    || lower.contains("peer")
                {
                    1
                } else {
                    0
                };
                area = area.child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px((self.view_w - 32.0)
                                    .clamp(292.0, theme::layout::CONNECT_CARD_WIDTH as f64)
                                    as f32))
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap_4()
                                .child(nano_mark(72.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_lg()
                                                .font_weight(FontWeight::BOLD)
                                                .child(pending_host),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(rgb(theme::TEXT_SECONDARY))
                                                .child("Preparing your desktop"),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(progress_step("Signaling", stage == 0, stage > 0))
                                        .child(progress_line(stage > 0))
                                        .child(progress_step("Network", stage == 1, stage > 1))
                                        .child(progress_line(stage > 1))
                                        .child(progress_step("Media", stage == 2, false)),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(px(18.))
                                        .text_center()
                                        .line_clamp(4)
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .child(connection_detail(&detail)),
                                )
                                .child(action_button(
                                    cx,
                                    "Cancel",
                                    "cancel-connect",
                                    |this, _, cx| this.disconnect_session(cx),
                                )),
                        ),
                )
            }
            let mut controls_bar = div()
                .bg(rgba(theme::OVERLAY))
                .border_1()
                .border_color(rgb(theme::HAIRLINE))
                .rounded_full()
                .px_1()
                .py_1()
                .flex()
                .items_center()
                .gap_1();
            if show_controls {
                controls_bar = controls_bar
                    .child(chrome_control(
                        cx,
                        "⌖".into(),
                        "mouse-mode",
                        32.,
                        self.pointer_lock.is_active(),
                        false,
                        |this, _, cx| {
                            let next = !this.pointer_lock.is_active();
                            this.set_relative_mouse(next, cx);
                        },
                    ))
                    .child(chrome_control(
                        cx,
                        "♪".into(),
                        "sound",
                        32.,
                        self.audio_enabled,
                        false,
                        |this, _, cx| this.toggle_audio(cx),
                    ))
                    .child(chrome_control(
                        cx,
                        "…".into(),
                        "more",
                        32.,
                        self.more_open,
                        false,
                        |this, _, cx| {
                            if !this.more_open {
                                this.release_remote_inputs();
                            }
                            this.more_open = !this.more_open;
                            cx.notify()
                        },
                    ))
                    .child(chrome_control(
                        cx,
                        "⛶".into(),
                        "fullscreen",
                        32.,
                        false,
                        false,
                        |_, w, cx| {
                            w.toggle_fullscreen();
                            cx.notify()
                        },
                    ))
                    .child(chrome_control(
                        cx,
                        "×".into(),
                        "disconnect",
                        32.,
                        false,
                        true,
                        |this, _, cx| this.disconnect_session(cx),
                    ));
            }
            controls_bar = controls_bar.child(chrome_control(
                cx,
                if show_controls { "⌃" } else { "⌄" }.into(),
                "toggle-controls",
                30.,
                false,
                false,
                |this, _, cx| {
                    if !this.controls {
                        this.release_remote_inputs();
                    }
                    this.controls = !this.controls;
                    this.controls_touched = Instant::now();
                    if !this.controls {
                        this.more_open = false;
                    }
                    cx.notify()
                },
            ));
            let chrome = div()
                .absolute()
                .top(px(theme::layout::STREAM_TOOLBAR_TOP))
                .left(px(0.))
                .w_full()
                .flex()
                .justify_center()
                .on_mouse_move(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.controls_touched = Instant::now();
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .on_mouse_up(
                    MouseButton::Middle,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .child(controls_bar);
            if has_frame || self.clipboard_prompt {
                area = area.child(chrome);
            }
            if self.more_open && show_controls {
                let output_label = self
                    .audio_outputs
                    .get(self.audio_output_index)
                    .map(|o| o.name.clone())
                    .unwrap_or_else(|| "System default".into());
                let display_label = self
                    .host
                    .as_ref()
                    .and_then(|h| h.display_list().get(self.display_index))
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| "Automatic".into());
                let preset_label = match self.preset {
                    0 => "Performance",
                    1 => "Balanced",
                    _ => "Quality",
                };
                area = area.child(
                    div()
                        .absolute()
                        .top(px(theme::layout::STREAM_MENU_TOP))
                        .right(px(14.))
                        .w(px(theme::layout::STREAM_MENU_WIDTH))
                        .bg(rgb(theme::SURFACE_RAISED))
                        .border_1()
                        .border_color(rgb(theme::HAIRLINE_STRONG))
                        .rounded(px(12.))
                        .py_1()
                        .flex()
                        .flex_col()
                        .on_mouse_move(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.controls_touched = Instant::now();
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_, _, _, cx| cx.stop_propagation()),
                        )
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|_, _, _, cx| cx.stop_propagation()),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|_, _, _, cx| cx.stop_propagation()),
                        )
                        .on_mouse_up(
                            MouseButton::Right,
                            cx.listener(|_, _, _, cx| cx.stop_propagation()),
                        )
                        .on_mouse_down(
                            MouseButton::Middle,
                            cx.listener(|_, _, _, cx| cx.stop_propagation()),
                        )
                        .on_mouse_up(
                            MouseButton::Middle,
                            cx.listener(|_, _, _, cx| cx.stop_propagation()),
                        )
                        .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                        .child(menu_label("Game mouse: Ctrl+Alt+Shift+G"))
                        .child(menu_value_row(
                            cx,
                            "Mouse mode",
                            if self.pointer_lock.is_active() {
                                "Game (locked)".into()
                            } else {
                                "Desktop".into()
                            },
                            "menu-mouse-mode",
                            |this, _, cx| {
                                let next = !this.pointer_lock.is_active();
                                this.set_relative_mouse(next, cx);
                            },
                        ))
                        .child(menu_value_row(
                            cx,
                            "Host output",
                            output_label,
                            "menu-output",
                            |this, _, cx| this.next_audio_output(cx),
                        ))
                        .child(menu_row(
                            cx,
                            "Paste to host",
                            "menu-paste",
                            |this, _, cx| this.paste_host(cx),
                        ))
                        .child(menu_value_row(
                            cx,
                            "Display",
                            display_label,
                            "menu-display",
                            |this, _, cx| this.next_display(cx),
                        ))
                        .child(menu_separator())
                        .child(menu_value_row(
                            cx,
                            "Preset",
                            preset_label.to_string(),
                            "menu-preset",
                            |this, _, cx| this.next_preset(cx),
                        ))
                        .child(menu_row(
                            cx,
                            if self.store.show_stats {
                                "✓ Stats"
                            } else {
                                "  Stats"
                            },
                            "menu-stats",
                            |this, _, cx| {
                                this.store.show_stats = !this.store.show_stats;
                                this.store.save();
                                cx.notify()
                            },
                        ))
                        .child(menu_separator())
                        .child(menu_row(
                            cx,
                            if window.is_fullscreen() {
                                "Exit fullscreen"
                            } else {
                                "Fullscreen"
                            },
                            "menu-fullscreen",
                            |_, w, cx| {
                                w.toggle_fullscreen();
                                cx.notify()
                            },
                        ))
                        .child(menu_danger_row(
                            cx,
                            "Disconnect",
                            "menu-disconnect",
                            |this, _, cx| this.disconnect_session(cx),
                        )),
                )
            }
            if self.clipboard_prompt {
                area = area.child(
                    div()
                        .absolute()
                        .size_full()
                        .bg(rgba(theme::SCRIM))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_mouse_move(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.controls_touched = Instant::now();
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_, _, _, cx| cx.stop_propagation()),
                        )
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|_, _, _, cx| cx.stop_propagation()),
                        )
                        .child(
                            div()
                                .w(px((self.view_w - 32.0).clamp(292.0, 400.0) as f32))
                                .bg(rgb(theme::SURFACE_RAISED))
                                .border_1()
                                .border_color(rgb(theme::HAIRLINE_STRONG))
                                .rounded(px(theme::radius::SHEET))
                                .shadow_lg()
                                .p(px(theme::space::LG))
                                .flex()
                                .flex_col()
                                .gap(px(theme::space::MD))
                                .child(
                                    div()
                                        .text_size(px(theme::type_scale::CAPTION))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(theme::ACCENT_TEXT))
                                        .child("CLIPBOARD REQUEST"),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme::type_scale::TITLE))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(theme::TEXT))
                                        .child("Share clipboard?"),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme::type_scale::BODY_SMALL))
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .child("The remote computer wants to place text on your clipboard. Nothing is shared until you choose."),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .justify_end()
                                        .gap(px(theme::space::SM))
                                        .child(action_button(cx, "Deny", "deny", |this, _, cx| {
                                            this.clipboard_decision(false, cx)
                                        }))
                                        .child(
                                            div()
                                                .id("allow")
                                                .px_4()
                                                .py_2()
                                                .bg(rgb(theme::ACCENT))
                                                .rounded_full()
                                                .hover(|d| d.bg(rgb(theme::ACCENT_HOVER)))
                                                .cursor_pointer()
                                                .text_size(px(theme::type_scale::BODY_SMALL))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(theme::TEXT_INVERSE))
                                                .child("Allow")
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.clipboard_decision(true, cx)
                                                    }),
                                                ),
                                        ),
                                ),
                        ),
                )
            }
            if self.store.show_stats && has_frame {
                area = area.child(render_stats_hud(self.stats.as_ref(), self.view_w < 700.0));
            }
            root.child(area)
        } else if self.show_controllers {
            root.child(controllers_view::render_controllers_view(self, window, cx))
        } else {
            root.child(self.render_home(cx))
        }
    }
}
fn push_log(logs: &mut Vec<String>, line: String) {
    if line.trim().is_empty() || logs.last() == Some(&line) {
        return;
    }
    if logs.len() >= 200 {
        logs.remove(0);
    }
    logs.push(line);
}
fn endpoint_label(url_text: &str) -> String {
    url::Url::parse(url_text)
        .ok()
        .and_then(|u| {
            u.host_str().map(|host| {
                u.port()
                    .map(|port| format!("{host}:{port}"))
                    .unwrap_or_else(|| host.to_string())
            })
        })
        .unwrap_or_else(|| url_text.trim_end_matches('/').to_string())
}
fn host_display_name(h: &DiscoveredHost) -> String {
    if !h.hostName.is_empty() {
        h.hostName.clone()
    } else if let Some(dns) = h.dnsName.as_ref().filter(|x| !x.is_empty()) {
        dns.clone()
    } else {
        endpoint_label(&h.url)
    }
}
fn dedupe_host_key(host: &str) -> String {
    host.trim_end_matches('/').to_lowercase()
}

fn status_health(status: &str) -> theme::Health {
    let lower = status.to_lowercase();
    if lower.contains("error")
        || lower.contains("failed")
        || lower.contains("denied")
        || lower.contains("authentication")
    {
        theme::Health::Error
    } else if lower.contains("reconnect")
        || lower.contains("waiting")
        || lower.contains("offline")
        || lower.contains("not running")
    {
        theme::Health::Warning
    } else if lower.contains("connected") || lower.contains("ready") {
        theme::Health::Good
    } else {
        theme::Health::Neutral
    }
}

fn host_os_label(os: Option<&str>) -> Option<&'static str> {
    let os = os?.to_lowercase();
    if os.contains("mac") || os.contains("darwin") {
        Some("macOS")
    } else if os.contains("windows") || os.contains("win32") {
        Some("Windows")
    } else if os.contains("linux") {
        Some("Linux")
    } else {
        None
    }
}

fn discovered_codec_labels(host: &DiscoveredHost) -> Vec<&'static str> {
    if host.codecs.is_empty() {
        return vec!["H.264"];
    }
    let mut labels = Vec::new();
    for (needle, label) in [("av1", "AV1"), ("hevc", "HEVC"), ("h264", "H.264")] {
        if host
            .codecs
            .iter()
            .any(|codec| codec.eq_ignore_ascii_case(needle))
        {
            labels.push(label);
        }
    }
    if labels.is_empty() {
        labels.push("H.264");
    }
    labels
}

fn section_header(title: &str, detail: Option<String>) -> impl IntoElement {
    div()
        .flex()
        .items_end()
        .justify_between()
        .child(
            div()
                .text_size(px(theme::type_scale::CAPTION))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(theme::TEXT_TERTIARY))
                .child(title.to_string()),
        )
        .when_some(detail, |row, detail| {
            row.child(
                div()
                    .text_size(px(theme::type_scale::CAPTION))
                    .text_color(rgb(theme::TEXT_TERTIARY))
                    .child(detail),
            )
        })
}

fn status_dot(color: u32) -> impl IntoElement {
    div()
        .size(px(7.))
        .rounded_full()
        .bg(rgb(color))
        .flex_shrink_0()
}

fn nano_mark(size: f32) -> impl IntoElement {
    let monitor_width = size * 0.64;
    let monitor_height = size * 0.42;
    let stroke = size * 0.055;
    div()
        .size(px(size))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .child(
                    div()
                        .relative()
                        .w(px(monitor_width))
                        .h(px(monitor_height))
                        .child(
                            div()
                                .absolute()
                                .size_full()
                                .rounded(px(size * 0.12))
                                .bg(rgb(theme::TEXT_INVERSE)),
                        )
                        .child(
                            div()
                                .absolute()
                                .left(px(stroke))
                                .top(px(stroke))
                                .w(px(monitor_width - stroke * 2.0))
                                .h(px(monitor_height - stroke * 2.0))
                                .rounded(px(size * 0.07))
                                .bg(rgb(theme::STREAM_BG)),
                        ),
                )
                .child(
                    div()
                        .w(px(size * 0.055))
                        .h(px(size * 0.14))
                        .bg(rgb(theme::TEXT_INVERSE)),
                )
                .child(
                    div()
                        .w(px(size * 0.34))
                        .h(px(size * 0.055))
                        .rounded_full()
                        .bg(rgb(theme::TEXT_INVERSE)),
                ),
        )
}

fn host_card(
    cx: &Context<AppView>,
    host: DiscoveredHost,
    index: usize,
    host_count: usize,
) -> impl IntoElement {
    let display = host_display_name(&host);
    let endpoint = theme::truncate_middle(&endpoint_label(&host.url), 44);
    let online = host.online;
    let click_url = host.url.trim_end_matches('/').to_string();
    let health = if online {
        theme::Health::Good
    } else {
        theme::Health::Neutral
    };
    let latency = host
        .latency_ms
        .map(theme::format_latency_ms)
        .unwrap_or_else(|| if online { "—" } else { "Offline" }.into());
    let mut facts = Vec::new();
    if let Some(os) = host_os_label(host.os.as_deref()) {
        facts.push(os.to_string());
    }
    facts.extend(
        discovered_codec_labels(&host)
            .into_iter()
            .map(str::to_string),
    );
    let facts = facts.join(" · ");
    div()
        .px_1()
        .py_3()
        .when(index + 1 < host_count, |d| {
            d.border_b_1().border_color(rgb(theme::HAIRLINE_SOFT))
        })
        .when(online, |d| {
            d.cursor_pointer()
                .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
        })
        .flex()
        .items_center()
        .gap_3()
        .child(status_dot(theme::health_color(health)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .truncate()
                        .text_size(px(theme::type_scale::BODY))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(if online {
                            theme::TEXT
                        } else {
                            theme::TEXT_TERTIARY
                        }))
                        .child(display),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(theme::type_scale::CAPTION))
                        .text_color(rgb(theme::TEXT_TERTIARY))
                        .child(if facts.is_empty() {
                            endpoint
                        } else {
                            format!("{endpoint} · {facts}")
                        }),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(theme::type_scale::CAPTION))
                .font(theme::tabular_font())
                .text_color(rgb(theme::TEXT_SECONDARY))
                .child(latency),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                if online {
                    this.address = click_url.clone();
                    this.start(window, cx)
                }
            }),
        )
}

fn recent_row(
    cx: &Context<AppView>,
    recent: String,
    index: usize,
    count: usize,
) -> impl IntoElement {
    let label = theme::truncate_middle(&endpoint_label(&recent), 48);
    let click_recent = recent.clone();
    div()
        .h(px(42.))
        .px_1()
        .cursor_pointer()
        .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
        .flex()
        .items_center()
        .gap_3()
        .when(index + 1 < count, |d| {
            d.border_b_1().border_color(rgb(theme::HAIRLINE_SOFT))
        })
        .child(status_dot(theme::TEXT_TERTIARY))
        .child(
            div()
                .flex_1()
                .truncate()
                .text_size(px(theme::type_scale::BODY))
                .text_color(rgb(theme::TEXT))
                .child(label),
        )
        .child(
            div()
                .text_size(px(theme::type_scale::CAPTION))
                .text_color(rgb(theme::TEXT_TERTIARY))
                .child("Connect"),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                this.address = click_recent.clone();
                this.start(window, cx)
            }),
        )
}

fn switch_control(enabled: bool) -> impl IntoElement {
    div()
        .w(px(38.))
        .h(px(22.))
        .rounded_full()
        .bg(if enabled {
            rgb(theme::ACCENT)
        } else {
            rgb(theme::SURFACE_HOVER)
        })
        .border_1()
        .border_color(if enabled {
            rgb(theme::ACCENT)
        } else {
            rgb(theme::HAIRLINE_STRONG)
        })
        .flex()
        .items_center()
        .when(enabled, |d| d.justify_end())
        .when(!enabled, |d| d.justify_start())
        .px(px(2.))
        .child(
            div()
                .size(px(16.))
                .rounded_full()
                .bg(rgb(theme::TEXT_INVERSE)),
        )
}

fn connection_detail(status: &str) -> String {
    let lower = status.to_lowercase();
    if lower.contains("could not reach the host") || lower.contains("failed to lookup") {
        "Could not reach the host. Check the address and Tailscale.".into()
    } else {
        status.to_string()
    }
}

fn compact_status_text(status: &str, max_chars: usize) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in status
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        if parts.last() != Some(&part) {
            parts.push(part);
        }
    }
    let compact = if parts.is_empty() {
        status.trim().to_string()
    } else {
        parts.join("; ")
    };
    theme::truncate_middle(&compact, max_chars)
}

fn render_status_toast(status: &str) -> impl IntoElement {
    let health = status_health(status);
    div()
        .absolute()
        .bottom(px(theme::layout::TOAST_BOTTOM))
        .left(px(0.))
        .w_full()
        .flex()
        .justify_center()
        .child(
            div()
                .h(px(38.))
                .px_4()
                .rounded_full()
                .bg(rgba(theme::OVERLAY_STRONG))
                .border_1()
                .border_color(rgb(theme::HAIRLINE_STRONG))
                .shadow_lg()
                .flex()
                .items_center()
                .gap_2()
                .child(status_dot(theme::health_color(health)))
                .child(
                    div()
                        .truncate()
                        .text_size(px(theme::type_scale::BODY_SMALL))
                        .text_color(rgb(theme::TEXT))
                        .child(compact_status_text(status, 72)),
                ),
        )
}

fn open_external_url(cx: &mut Context<AppView>, url: &str) {
    use std::borrow::BorrowMut;
    let app: &mut App = cx.borrow_mut();
    app.open_url(url);
}

fn spinner_frame_at(milliseconds: u64) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[(milliseconds / 90) as usize % FRAMES.len()]
}

fn spinner_frame() -> &'static str {
    let milliseconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    spinner_frame_at(milliseconds)
}

fn update_action_button(
    cx: &Context<AppView>,
    label: &str,
    id: &str,
    primary: bool,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .h(px(30.))
        .px_3()
        .rounded_full()
        .bg(if primary {
            rgb(theme::ACCENT)
        } else {
            rgb(theme::SURFACE_RAISED)
        })
        .border_1()
        .border_color(if primary {
            rgb(theme::ACCENT)
        } else {
            rgb(theme::HAIRLINE)
        })
        .hover(|d| {
            d.bg(if primary {
                rgb(theme::ACCENT_HOVER)
            } else {
                rgb(theme::SURFACE_HOVER)
            })
        })
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(theme::type_scale::CAPTION))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(if primary {
            theme::TEXT_INVERSE
        } else {
            theme::TEXT
        }))
        .child(label.to_string())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                f(this, window, cx)
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
        .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
}

fn update_text_button(
    cx: &Context<AppView>,
    label: &str,
    id: &str,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .h(px(30.))
        .px_2()
        .rounded_full()
        .cursor_pointer()
        .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(theme::type_scale::CAPTION))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(theme::TEXT_SECONDARY))
        .child(label.to_string())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                f(this, window, cx)
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
        .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
}

fn update_settings_description(snapshot: &updater::UpdateSnapshot) -> String {
    let mut parts = vec![format!("Version {}", snapshot.current_version)];
    if snapshot.checking {
        parts.push("checking GitHub for the latest release".to_string());
        return parts.join(" • ");
    }
    if let Some(update) = &snapshot.update {
        let mut state = format!("nanoctl {} is available", update.version);
        if snapshot.update_is_skipped() {
            state.push_str(" (skipped)");
        } else if snapshot.dismissed_version.as_deref() == Some(update.version.as_str()) {
            let dismissed_at = snapshot.dismissed_at_unix.unwrap_or(0);
            if updater::unix_now().saturating_sub(dismissed_at)
                < updater::DISMISSAL_SUPPRESSION.as_secs()
            {
                state.push_str(" (hidden)");
            }
        }
        parts.push(state);
    } else if snapshot.latest_version.is_some() {
        parts.push("up to date".to_string());
    } else {
        parts.push("no update check has completed yet".to_string());
    }
    if let Some(error) = &snapshot.error {
        parts.push(error.clone());
    }
    parts.push(format!(
        "last checked {}",
        updater::format_last_checked(snapshot.last_checked_unix, updater::unix_now())
    ));
    parts.join(" • ")
}

fn settings_update_row(
    cx: &Context<AppView>,
    snapshot: &updater::UpdateSnapshot,
) -> impl IntoElement {
    let update = snapshot.update.clone();
    let checking = snapshot.checking;
    div()
        .min_h(px(64.))
        .px_1()
        .py_3()
        .border_b_1()
        .border_color(rgb(theme::HAIRLINE_SOFT))
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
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
                                .text_size(px(theme::type_scale::BODY))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::TEXT))
                                .child("Check for Updates"),
                        )
                        .when(checking, |d| {
                            d.child(
                                div()
                                    .text_size(px(theme::type_scale::BODY_SMALL))
                                    .text_color(rgb(theme::ACCENT_TEXT))
                                    .child(spinner_frame()),
                            )
                        }),
                )
                .child(
                    div()
                        .text_size(px(theme::type_scale::BODY_SMALL))
                        .line_height(px(16.))
                        .text_color(rgb(if snapshot.error.is_some() {
                            theme::WARNING
                        } else {
                            theme::TEXT_SECONDARY
                        }))
                        .line_clamp(2)
                        .child(update_settings_description(snapshot)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .flex_shrink_0()
                .when_some(update, |d, update| {
                    let url = update.asset.url.clone();
                    d.child(update_action_button(
                        cx,
                        "Download",
                        "settings-update-download",
                        true,
                        move |_, _, cx| open_external_url(cx, &url),
                    ))
                })
                .child(update_action_button(
                    cx,
                    if checking { "Checking" } else { "Check Now" },
                    "settings-check-updates",
                    false,
                    |this, _, cx| this.request_update_check(cx),
                )),
        )
}

fn render_update_banner(cx: &Context<AppView>, update: updater::UpdateInfo) -> impl IntoElement {
    let dismiss_version = update.version.clone();
    let download_url = update.asset.url.clone();
    let release_url = update.release_url.clone();
    let skip_version = update.version.clone();
    let size = update
        .asset
        .size
        .map(|size| format!(" · {}", updater::format_bytes(size)))
        .unwrap_or_default();
    div()
        .rounded(px(theme::radius::LG))
        .border_1()
        .border_color(rgb(theme::HAIRLINE))
        .bg(rgb(theme::SURFACE_INSET))
        .px_4()
        .py_3()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(theme::type_scale::BODY))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT))
                        .child("Update available"),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(theme::type_scale::CAPTION))
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .child(format!("nanoctl {}{}", update.version, size)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(update_action_button(
                    cx,
                    "Download",
                    "banner-download-update",
                    true,
                    move |_, _, cx| open_external_url(cx, &download_url),
                ))
                .child(update_text_button(
                    cx,
                    "Notes",
                    "banner-release-notes",
                    move |_, _, cx| open_external_url(cx, &release_url),
                ))
                .child(update_text_button(
                    cx,
                    "Skip",
                    "banner-skip-version",
                    move |this, _, cx| {
                        this.send_update_command(
                            updater::UpdateCommand::SkipVersion(skip_version.clone()),
                            cx,
                        );
                    },
                ))
                .child(update_text_button(
                    cx,
                    "Hide",
                    "dismiss-update",
                    move |this, _, cx| {
                        this.send_update_command(
                            updater::UpdateCommand::DismissVersion(dismiss_version.clone()),
                            cx,
                        );
                    },
                )),
        )
}

fn settings_action_row(
    cx: &Context<AppView>,
    title: &str,
    description: String,
    action: &str,
    bordered: bool,
    id: &str,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static + Copy,
) -> impl IntoElement {
    div()
        .min_h(px(58.))
        .px_1()
        .py_3()
        .when(bordered, |d| {
            d.border_b_1().border_color(rgb(theme::HAIRLINE_SOFT))
        })
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(theme::type_scale::BODY))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT))
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(theme::type_scale::BODY_SMALL))
                        .line_height(px(16.))
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .line_clamp(2)
                        .child(description),
                ),
        )
        .child(action_button(cx, action, id, f))
}

fn settings_toggle_row(
    cx: &Context<AppView>,
    title: &str,
    description: &str,
    enabled: bool,
    bordered: bool,
    id: &str,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static + Copy,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .min_h(px(56.))
        .px_1()
        .py_3()
        .cursor_pointer()
        .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
        .when(bordered, |d| {
            d.border_b_1().border_color(rgb(theme::HAIRLINE_SOFT))
        })
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(theme::type_scale::BODY))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT))
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(theme::type_scale::BODY_SMALL))
                        .line_height(px(16.))
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .line_clamp(2)
                        .child(description.to_string()),
                ),
        )
        .child(switch_control(enabled))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, w, cx| {
                cx.stop_propagation();
                f(this, w, cx)
            }),
        )
}

fn progress_step(label: &str, active: bool, complete: bool) -> impl IntoElement {
    let color = if complete {
        rgb(theme::SUCCESS)
    } else if active {
        rgb(theme::ACCENT)
    } else {
        rgb(theme::TEXT_TERTIARY)
    };
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .child(div().size(px(10.)).rounded_full().bg(color))
        .child(
            div()
                .text_xs()
                .text_color(if active || complete {
                    rgb(theme::TEXT)
                } else {
                    rgb(theme::TEXT_TERTIARY)
                })
                .child(label.to_string()),
        )
}
fn progress_line(complete: bool) -> impl IntoElement {
    div().w(px(16.)).h(px(2.)).mb_4().bg(if complete {
        rgb(theme::SUCCESS)
    } else {
        rgb(theme::HAIRLINE)
    })
}

fn chrome_control(
    cx: &Context<AppView>,
    label: String,
    id: &str,
    width: f32,
    active: bool,
    danger: bool,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static + Copy,
) -> impl IntoElement {
    let foreground = if danger {
        theme::ERROR
    } else if active {
        theme::TEXT_INVERSE
    } else {
        theme::TEXT_SECONDARY
    };
    div()
        .id(SharedString::from(id.to_string()))
        .h(px(32.))
        .w(px(width))
        .rounded_full()
        .bg(if active {
            rgb(theme::ACCENT)
        } else {
            rgba(0x00000000)
        })
        .border_1()
        .border_color(rgba(0x00000000))
        .hover(|d| {
            d.bg(if danger {
                rgba(theme::ERROR_HOVER)
            } else if active {
                rgb(theme::ACCENT_HOVER)
            } else {
                rgb(theme::SURFACE_HOVER)
            })
        })
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .px_2()
        .text_color(rgb(foreground))
        .text_size(px(if width > 38. { 11. } else { 13. }))
        .font_weight(FontWeight::BOLD)
        .child(label)
        .on_mouse_move(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.controls_touched = Instant::now();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, w, cx| {
                cx.stop_propagation();
                this.controls_touched = Instant::now();
                f(this, w, cx)
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
        .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
}

fn menu_label(t: &str) -> impl IntoElement {
    div()
        .px_3()
        .pt_2()
        .pb_1()
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(theme::TEXT_SECONDARY))
        .child(t.to_string())
}
fn menu_separator() -> impl IntoElement {
    div()
        .h(px(1.))
        .mx_3()
        .my_1()
        .bg(rgb(theme::HAIRLINE_STRONG))
}
fn menu_row(
    cx: &Context<AppView>,
    t: &str,
    id: &str,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static + Copy,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .w_full()
        .h(px(30.))
        .mx_1()
        .px_4()
        .rounded_md()
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_between()
        .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
        .text_sm()
        .child(t.to_string())
        .on_mouse_move(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.controls_touched = Instant::now();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, w, cx| {
                cx.stop_propagation();
                this.more_open = false;
                this.controls_touched = Instant::now();
                f(this, w, cx)
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
        .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
}

fn menu_value_row(
    cx: &Context<AppView>,
    label: &str,
    value: String,
    id: &str,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static + Copy,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .h(px(30.))
        .mx_1()
        .px_4()
        .rounded_md()
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
        .text_sm()
        .child(label.to_string())
        .child(
            div()
                .text_xs()
                .text_color(rgb(theme::TEXT_SECONDARY))
                .child(value),
        )
        .on_mouse_move(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.controls_touched = Instant::now();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, w, cx| {
                cx.stop_propagation();
                this.more_open = false;
                this.controls_touched = Instant::now();
                f(this, w, cx)
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
        .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
}

fn menu_danger_row(
    cx: &Context<AppView>,
    t: &str,
    id: &str,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static + Copy,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .w_full()
        .h(px(28.))
        .mx_1()
        .px_3()
        .rounded_md()
        .cursor_pointer()
        .flex()
        .items_center()
        .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
        .text_sm()
        .text_color(rgb(theme::ERROR))
        .child(t.to_string())
        .on_mouse_move(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.controls_touched = Instant::now();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, w, cx| {
                cx.stop_propagation();
                this.more_open = false;
                this.controls_touched = Instant::now();
                f(this, w, cx)
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
        .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
}

fn action_button(
    cx: &Context<AppView>,
    t: &str,
    id: &str,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static + Copy,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .px_4()
        .py_2()
        .bg(rgb(theme::SURFACE_RAISED))
        .border_1()
        .border_color(rgb(theme::HAIRLINE))
        .rounded_full()
        .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
        .cursor_pointer()
        .text_color(rgb(theme::TEXT))
        .child(t.to_string())
        .on_mouse_move(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.last_input = Instant::now();
            this.controls_touched = Instant::now();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, w, cx| {
                cx.stop_propagation();
                this.controls_touched = Instant::now();
                f(this, w, cx)
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
        .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
}
impl AppView {
    fn send_update_command(
        &mut self,
        command: updater::UpdateCommand,
        cx: &mut Context<Self>,
    ) -> bool {
        let sent = self.update_commands.try_send(command).is_ok();
        cx.notify();
        sent
    }

    fn request_update_check(&mut self, cx: &mut Context<Self>) {
        if self.updates.checking {
            return;
        }
        if self.send_update_command(updater::UpdateCommand::CheckNow, cx) {
            self.updates.checking = true;
        }
    }

    fn render_home(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let width = (self.view_w - 40.0).clamp(300.0, 720.0);
        let can_connect = !self.address.trim().is_empty();
        let host_count = self.discovered.len();
        let discovered_keys: Vec<String> = self
            .discovered
            .iter()
            .map(|host| dedupe_host_key(&host.url))
            .collect();
        let visible_recents: Vec<String> = self
            .store
            .recents
            .iter()
            .filter(|host| !discovered_keys.contains(&dedupe_host_key(host)))
            .cloned()
            .collect();
        let has_recents = !visible_recents.is_empty();
        let host_rows = self
            .discovered
            .clone()
            .into_iter()
            .enumerate()
            .map(|(index, host)| host_card(cx, host, index, host_count).into_element())
            .collect::<Vec<_>>();
        let recent_count = visible_recents.len();
        let recent_rows = visible_recents
            .into_iter()
            .enumerate()
            .map(|(index, recent)| recent_row(cx, recent, index, recent_count).into_element())
            .collect::<Vec<_>>();
        let update_banner = self
            .updates
            .visible_update_at(updater::unix_now())
            .cloned()
            .map(|update| render_update_banner(cx, update).into_element());
        let hosts_content = if self.hosts_loading {
            div()
                .py_4()
                .text_size(px(theme::type_scale::BODY_SMALL))
                .text_color(rgb(theme::TEXT_TERTIARY))
                .child("Scanning your tailnet…")
                .into_element()
        } else if host_count == 0 {
            div()
                .py_4()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(theme::type_scale::BODY))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT))
                        .child("No hosts discovered"),
                )
                .child(
                    div()
                        .text_size(px(theme::type_scale::BODY_SMALL))
                        .line_height(px(17.))
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .child("Start Tailscale on a host or enter its address above."),
                )
                .into_element()
        } else {
            div().flex().flex_col().children(host_rows).into_element()
        };

        let mut shell = div()
            .id("home-shell")
            .size_full()
            .relative()
            .flex()
            .bg(rgb(theme::APP_BG))
            .text_color(rgb(theme::TEXT))
            .child(
                div()
                    .id("home-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .min_h_full()
                            .w_full()
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .w(px(width as f32))
                                    .flex_shrink_0()
                                    .py(px(48.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(30.))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap_3()
                                    .child(nano_mark(78.))
                                    .child(
                                        div()
                                            .text_size(px(30.))
                                            .line_height(px(34.))
                                            .font_weight(FontWeight::BOLD)
                                            .child("nanoctl"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .h(px(54.))
                                            .rounded_full()
                                            .bg(rgb(theme::SURFACE_INSET))
                                            .border_1()
                                            .border_color(if self.editing {
                                                rgb(theme::ACCENT)
                                            } else {
                                                rgb(theme::HAIRLINE)
                                            })
                                            .pl_4()
                                            .pr_1()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_size(px(theme::type_scale::BODY))
                                                    .text_color(if self.address.is_empty() {
                                                        rgb(theme::TEXT_TERTIARY)
                                                    } else {
                                                        rgb(theme::TEXT)
                                                    })
                                                    .child(if self.address.is_empty() {
                                                        "host.tailnet.ts.net".into()
                                                    } else {
                                                        self.address.clone()
                                                    }),
                                            )
                                            .when(!self.address.is_empty(), |d| {
                                                d.child(
                                                    div()
                                                        .id("clear-address")
                                                        .size(px(28.))
                                                        .rounded_full()
                                                        .cursor_pointer()
                                                        .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .text_color(rgb(theme::TEXT_TERTIARY))
                                                        .child("×")
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(|this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.address.clear();
                                                                cx.notify()
                                                            }),
                                                        ),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id("connect")
                                                    .h(px(44.))
                                                    .px_5()
                                                    .rounded_full()
                                                    .bg(if can_connect {
                                                        rgb(theme::ACCENT)
                                                    } else {
                                                        rgb(theme::SURFACE_HOVER)
                                                    })
                                                    .hover(|d| {
                                                        d.bg(if can_connect {
                                                            rgb(theme::ACCENT_HOVER)
                                                        } else {
                                                            rgb(theme::SURFACE_HOVER)
                                                        })
                                                    })
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_color(if can_connect {
                                                        rgb(theme::TEXT_INVERSE)
                                                    } else {
                                                        rgb(theme::TEXT_TERTIARY)
                                                    })
                                                    .font_weight(FontWeight::BOLD)
                                                    .child(if self.connecting {
                                                        "Connecting"
                                                    } else {
                                                        "Connect"
                                                    })
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.start(window, cx)
                                                        }),
                                                    ),
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, w, _| {
                                                    this.editing = true;
                                                    w.focus(&this.focus)
                                                }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .justify_center()
                                            .text_size(px(theme::type_scale::CAPTION))
                                            .text_color(rgb(theme::TEXT_TERTIARY))
                                            .child("Enter connects · ⌘V pastes"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(section_header("On your tailnet", None))
                                            .child(
                                                div()
                                                    .id("refresh-hosts")
                                                    .h(px(30.))
                                                    .px_2()
                                                    .rounded_md()
                                                    .cursor_pointer()
                                                    .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
                                                    .flex()
                                                    .items_center()
                                                    .text_size(px(theme::type_scale::CAPTION))
                                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                                    .child(if self.hosts_loading {
                                                        "Scanning"
                                                    } else {
                                                        "Refresh"
                                                    })
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.hosts_loading = true;
                                                            let mut seeds = this.store.recents.clone();
                                                            if !this.address.trim().is_empty() {
                                                                seeds.insert(0, this.address.clone());
                                                            }
                                                            this.discovery_generation += 1;
                                                            discover_hosts(seeds, this.event_tx.clone(), this.discovery_generation);
                                                            cx.notify();
                                                        }),
                                                    ),
                                            ),
                                    )
                                    .child(hosts_content)
                                    .when(has_recents, |d| {
                                        d.child(
                                            div()
                                                .pt_3()
                                                .flex()
                                                .flex_col()
                                                .gap_2()
                                                .child(section_header("Recent", None))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_col()
                                                        .children(recent_rows),
                                                ),
                                        )
                                    }),
                            )
                            .when_some(update_banner, |d, banner| d.child(banner))
                            .child(
                                div()
                                    .id("toggle-settings")
                                    .h(px(34.))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(section_header("Settings", None))
                                    .child(
                                        div()
                                            .text_size(px(theme::type_scale::CAPTION))
                                            .text_color(rgb(theme::TEXT_TERTIARY))
                                            .child(if self.settings_open { "Hide" } else { "Show" }),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.settings_open = !this.settings_open;
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .when(self.settings_open, |d| {
                                d.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(
                                            div()
                                                .border_t_1()
                                                .border_color(rgb(theme::HAIRLINE_SOFT))
                                                .child(settings_update_row(cx, &self.updates))
                                                .child(settings_toggle_row(
                                                    cx,
                                                    "Stream statistics",
                                                    "Show FPS, bitrate, latency, codec, and packet loss during sessions.",
                                                    self.store.show_stats,
                                                    true,
                                                    "pref-stats",
                                                    |this, _, cx| {
                                                        this.store.show_stats = !this.store.show_stats;
                                                        this.store.save();
                                                        cx.notify();
                                                    },
                                                ))
                                                .child(settings_toggle_row(
                                                    cx,
                                                    "Command acts as Control",
                                                    "Send Command as Control when connected to Windows hosts.",
                                                    self.store.command_to_control,
                                                    false,
                                                    "pref-command-control",
                                                    |this, _, cx| {
                                                        this.store.command_to_control =
                                                            !this.store.command_to_control;
                                                        this.store.save();
                                                        cx.notify();
                                                    },
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(section_header("This computer", None))
                                        .child(
                                            div()
                                                .border_t_1()
                                                .border_color(rgb(theme::HAIRLINE_SOFT))
                                                .child(settings_action_row(
                                                    cx,
                                                    "Local sharing",
                                                    format!(
                                                        "{}. Share this computer as a nanoctl host.",
                                                        self.agent_status
                                                    ),
                                                    if self.agent_child.is_some() { "Stop" } else { "Start" },
                                                    true,
                                                    "agent",
                                                    |this, _, cx| this.toggle_agent(cx),
                                                ))
                                                .child(settings_action_row(
                                                    cx,
                                                    "Controller testing",
                                                    "Inspect gamepads, DualSense triggers, rumble, and lightbar output.".to_string(),
                                                    "Open",
                                                    false,
                                                    "open-controllers",
                                                    |this, _, cx| {
                                                        this.show_controllers = true;
                                                        this.show_logs = false;
                                                        this.editing = false;
                                                        this.controllers.open();
                                                        cx.notify();
                                                    },
                                                )),
                                        ),
                                )
                                .child(div().flex().justify_center().child(
                                    div()
                                        .id("open-logs")
                                        .h(px(30.))
                                        .px_3()
                                        .rounded_full()
                                        .cursor_pointer()
                                        .hover(|d| d.bg(rgb(theme::SURFACE_HOVER)))
                                        .flex()
                                        .items_center()
                                        .text_size(px(theme::type_scale::CAPTION))
                                        .text_color(rgb(theme::TEXT_TERTIARY))
                                        .child("Debug logs")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.show_logs = true;
                                                this.editing = false;
                                                cx.notify()
                                            }),
                                        ),
                                ))
                            })
                    )),
            );
        if self.show_logs {
            shell = shell.child(self.render_logs_sheet(cx).into_element());
        }
        if !self.status.is_empty() {
            shell = shell.child(render_status_toast(&self.status));
        }
        shell
    }

    fn render_logs_sheet(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let log_text = if self.logs.is_empty() {
            "No log entries yet.".to_string()
        } else {
            self.logs.join("\n")
        };
        let width = (self.view_w - 40.0).clamp(320.0, 620.0);
        div()
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .size_full()
            .bg(rgba(theme::SCRIM))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(width as f32))
                    .h(px(390.))
                    .bg(rgba(theme::OVERLAY_STRONG))
                    .border_1()
                    .border_color(rgb(theme::HAIRLINE_STRONG))
                    .rounded(px(theme::radius::SHEET))
                    .shadow_lg()
                    .p_4()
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
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(theme::type_scale::TITLE))
                                            .font_weight(FontWeight::BOLD)
                                            .child("Debug logs"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme::type_scale::CAPTION))
                                            .text_color(rgb(theme::TEXT_TERTIARY))
                                            .child(format!("{} entries", self.logs.len())),
                                    ),
                            )
                            .child(action_button(cx, "Done", "close-logs", |this, _, cx| {
                                this.show_logs = false;
                                this.editing = false;
                                cx.notify()
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .id("logs-scroll")
                            .overflow_y_scroll()
                            .rounded(px(theme::radius::LG))
                            .bg(rgb(theme::SURFACE_INSET))
                            .border_1()
                            .border_color(rgb(theme::HAIRLINE_SOFT))
                            .p_3()
                            .text_size(px(theme::type_scale::BODY_SMALL))
                            .font(theme::tabular_font())
                            .text_color(rgb(theme::TEXT_SECONDARY))
                            .child(log_text),
                    ),
            )
    }
    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.address.trim().is_empty() {
            return;
        }
        let Ok(ep) = Endpoint::parse(&self.address, true) else {
            self.status = "Enter an HTTPS host address, optionally with a port".into();
            cx.notify();
            return;
        };
        self.host_key = ep.key();
        self.show_controllers = false;
        self.controllers.close(cx, Some(window));
        self.editing = false;
        self.store.remember(&self.address);
        self.connecting = true;
        self.status = "Connecting".into();
        let settings = self.store.hosts.get(&ep.key()).cloned().unwrap_or_default();
        let handle = rt().block_on(session::run(ep, self.event_tx.clone(), settings));
        self.reconnect = ReconnectState::new(handle.session_id);
        self.session = Some(handle);
        cx.notify()
    }
    fn toggle_audio(&mut self, cx: &mut Context<Self>) {
        self.audio_enabled = !self.audio_enabled;
        if let Some(s) = &self.session {
            s.send_input(encode_audio(self.audio_enabled))
        }
        cx.notify()
    }
    fn next_audio_output(&mut self, cx: &mut Context<Self>) {
        if self.audio_outputs.is_empty() {
            return;
        }
        self.audio_output_index = (self.audio_output_index + 1) % self.audio_outputs.len();
        if let Some(s) = &self.session {
            s.send_audio_output(self.audio_outputs[self.audio_output_index].id.clone())
        }
        cx.notify()
    }
    fn next_display(&mut self, cx: &mut Context<Self>) {
        let Some(host) = &self.host else { return };
        let displays = host.display_list();
        if displays.is_empty() {
            return;
        }
        self.display_index = (self.display_index + 1) % displays.len();
        if let Some(b) = encode_display(&displays[self.display_index].id) {
            if let Some(s) = &self.session {
                s.send_input(b)
            }
        }
        cx.notify()
    }
    fn next_preset(&mut self, cx: &mut Context<Self>) {
        self.preset = (self.preset + 1) % 3;
        let (fps, bitrate) = match self.preset {
            0 => (None, Some(20000)),
            1 => (Some(60), Some(10000)),
            _ => (None, None),
        };
        self.store
            .hosts
            .entry(self.host_key.clone())
            .or_default()
            .max_fps = fps;
        self.store
            .hosts
            .entry(self.host_key.clone())
            .or_default()
            .max_bitrate_kbps = bitrate;
        self.store.save();
        if let Some(s) = &self.session {
            s.send_control(
                String::from_utf8(encode_quality(fps, bitrate, None, None)).unwrap_or_default(),
            )
        }
        cx.notify()
    }
    fn toggle_agent(&mut self, cx: &mut Context<Self>) {
        if let Some(mut child) = self.agent_child.take() {
            let _ = child.kill();
            self.agent_status = "Off".into()
        } else {
            let home = std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default();
            let bundled = std::env::current_exe()
                .ok()
                .and_then(|x| x.parent().map(|p| p.join("nanoctl-agent")))
                .filter(|p| p.exists());
            let installed = home.join("Library/Application Support/nanoctl/bin/nanoctl");
            let bin = if installed.exists() {
                installed
            } else if let Some(x) = bundled {
                x
            } else {
                self.agent_status = "No bundled agent".into();
                cx.notify();
                return;
            };
            match std::process::Command::new(bin)
                .arg("run")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(child) => {
                    self.agent_child = Some(child);
                    self.agent_status = "Starting".into()
                }
                Err(e) => self.agent_status = e.to_string(),
            }
        }
        cx.notify()
    }
    fn release_remote_inputs(&mut self) {
        self.unlock_pointer_lock();
        self.mods = (false, false, false, false);
        self.mouse_buttons.clear();
        let releases = self.keys.release_all();
        if let Some(session) = &self.session {
            for release in releases {
                session.send_input(release);
            }
            session.send_input(encode_release());
        }
    }
    fn key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if is_app_quit_shortcut(e) {
            cx.quit();
            return;
        }
        if self.more_open && e.keystroke.key == "escape" {
            self.more_open = false;
            cx.notify();
            return;
        }
        if self.session.is_none() {
            if self.show_controllers {
                if e.keystroke.key == "escape" {
                    self.show_controllers = false;
                    self.controllers.close(cx, Some(window));
                    self.editing = true;
                    cx.notify();
                }
                return;
            }
            if self.show_logs {
                if e.keystroke.key == "escape" {
                    self.show_logs = false;
                    self.editing = true;
                    cx.notify();
                }
                return;
            }
            if self.editing {
                let mods = e.keystroke.modifiers;
                if (mods.platform || mods.control) && e.keystroke.key.eq_ignore_ascii_case("v") {
                    if let Some(text) = cx.read_from_clipboard().and_then(|x| x.text()) {
                        let pasted = sanitize_pasted_address(&text);
                        if !pasted.is_empty() {
                            self.address.push_str(&pasted);
                            cx.notify();
                        }
                    }
                    return;
                }
                if mods.platform && e.keystroke.key == "backspace" {
                    self.address.clear();
                    cx.notify();
                    return;
                }
                if e.keystroke.key == "enter" {
                    self.start(window, cx);
                    return;
                }
                if e.keystroke.key == "backspace" {
                    self.address.pop();
                } else if let Some(c) = &e.keystroke.key_char {
                    if !mods.control && !mods.platform {
                        self.address.push_str(c);
                    }
                }
                cx.notify()
            }
            return;
        }
        if let Some(press) = session_shortcut_press(e) {
            let SessionShortcutPress::Fresh(shortcut) = press else {
                return;
            };
            if shortcut != SessionShortcut::ToggleGameMouse {
                self.release_remote_inputs();
            }
            match shortcut {
                SessionShortcut::Disconnect => self.disconnect_session(cx),
                SessionShortcut::ToggleStats => {
                    self.store.show_stats = !self.store.show_stats;
                    self.store.save();
                }
                SessionShortcut::ToggleFullscreen => {
                    window.toggle_fullscreen();
                }
                SessionShortcut::PasteClipboard => {
                    self.paste_host(cx);
                }
                SessionShortcut::ToggleAudio => {
                    self.toggle_audio(cx);
                    return;
                }
                SessionShortcut::ToggleGameMouse => {
                    self.set_relative_mouse(!self.pointer_lock.is_active(), cx);
                }
                SessionShortcut::ToggleControls => {
                    self.controls = !self.controls;
                    self.controls_touched = Instant::now();
                    if !self.controls {
                        self.more_open = false;
                    }
                }
            }
            cx.notify();
            return;
        }
        let windows_host = self
            .host
            .as_ref()
            .is_some_and(|h| h.platform.as_deref() == Some("windows"));
        if let Some(b) = self.keys.press_encoded(
            &e.keystroke.key,
            e.keystroke.key_char.as_deref(),
            windows_host,
            self.store.command_to_control,
            e.is_held,
        ) {
            if let Some(s) = &self.session {
                s.send_input_slice(b.as_slice());
            }
        }
    }
    fn key_up(&mut self, e: &gpui::KeyUpEvent, _: &mut Context<Self>) {
        if let Some(b) = self.keys.release_encoded(&e.keystroke.key) {
            if let Some(s) = &self.session {
                s.send_input_slice(b.as_slice());
            }
        }
    }
    fn reset_session_state(&mut self) {
        self.release_remote_inputs();
        self.session = None;
        self.host = None;
        #[cfg(target_os = "macos")]
        {
            self.frame = None;
        }
        self.frame_w = 0.0;
        self.frame_h = 0.0;
        self.stats = None;
        self.connecting = false;
        self.reconnect = ReconnectState::default();
        self.more_open = false;
        self.clipboard_prompt = false;
        self.pending_clipboard = None;
        self.editing = true;
    }
    fn disconnect_session(&mut self, cx: &mut Context<Self>) {
        self.release_remote_inputs();
        if let Some(s) = self.session.take() {
            s.disconnect();
        }
        self.reset_session_state();
        self.status.clear();
        cx.notify();
    }
    fn normalized(&self, x: f32, y: f32) -> (f64, f64) {
        if self.frame_w <= 0.0 || self.frame_h <= 0.0 || self.view_w <= 0.0 || self.view_h <= 0.0 {
            return (0.5, 0.5);
        }
        let rect = fit_video_rect(
            self.view_w,
            self.view_h,
            self.frame_w,
            self.frame_h,
            self.scale_factor,
        );
        normalize_pointer_in_rect(f64::from(x), f64::from(y), rect)
    }
    fn set_relative_mouse(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let enabled = enabled && self.session.is_some() && !self.clipboard_prompt;
        if enabled == self.pointer_lock.is_active() {
            return;
        }
        self.release_remote_inputs();
        if enabled {
            self.more_open = false;
            self.controls = false;
            self.pointer_lock.lock(self.session.as_ref());
            if self.pointer_lock.is_active() {
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                {
                    self.relative_mouse_relay = self
                        .pointer_lock
                        .shared_deltas()
                        .zip(self.session.clone())
                        .and_then(|(deltas, session)| RelativeMouseRelay::start(deltas, session));
                }
                self.status = "Game mouse (Ctrl+Alt+Shift+G to unlock)".into();
            }
        }
        cx.notify();
    }
    fn unlock_pointer_lock(&mut self) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            self.relative_mouse_relay = None;
        }
        if self.pointer_lock.is_active() {
            // A reconnect keeps the host's buttons down, so their releases must
            // still be sent from the UI.
            let down = self.pointer_lock.unlock();
            self.mouse_buttons.adopt(down);
            if self.session.is_some() {
                self.status = "Connected".into();
            }
        }
    }
    fn flush_relative_mouse(&mut self) {
        if !self.pointer_lock.is_active() {
            return;
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            if self.relative_mouse_relay.is_some() {
                return;
            }
        }
        let deltas = self.pointer_lock.drain_deltas();
        if deltas.is_empty() {
            return;
        }
        self.last_input = Instant::now();
        if let Some(s) = &self.session {
            for (dx, dy) in deltas {
                if let Some(bytes) = encode_pointer_relative_array(dx, dy) {
                    s.send_input_slice(&bytes);
                }
            }
        }
    }
    fn pointer_with_hud(&mut self, x: f32, y: f32) {
        if self.pointer_lock.is_active() {
            self.flush_relative_mouse();
            self.controls = true;
            self.controls_touched = Instant::now();
            return;
        }
        if let Some(s) = &self.session {
            let (x, y) = self.normalized(x, y);
            let bytes = encode_pointer_move_array(x, y);
            s.send_input_slice(&bytes);
        }
        let now = Instant::now();
        self.last_input = now;
        self.controls = true;
        self.controls_touched = now;
    }
    fn modifiers_changed(&mut self, e: &ModifiersChangedEvent, _: &mut Context<Self>) {
        let capslock = capslock_changed(&mut self.capslock, e);
        if let (Some(session), Some(keys)) = (&self.session, capslock) {
            for key in keys {
                session.send_input(key);
            }
        }
        if self.session.is_none() {
            self.mods = (
                e.modifiers.control,
                e.modifiers.alt,
                e.modifiers.shift,
                e.modifiers.platform,
            );
            return;
        }
        let current = (
            e.modifiers.control,
            e.modifiers.alt,
            e.modifiers.shift,
            e.modifiers.platform,
        );
        let windows = self
            .host
            .as_ref()
            .is_some_and(|h| h.platform.as_deref() == Some("windows"));
        for (index, name, code) in [
            (0, "Control", "ControlLeft"),
            (1, "Alt", "AltLeft"),
            (2, "Shift", "ShiftLeft"),
            (3, "Meta", "MetaLeft"),
        ] {
            let was = [self.mods.0, self.mods.1, self.mods.2, self.mods.3][index];
            let is = [current.0, current.1, current.2, current.3][index];
            if was == is {
                continue;
            }
            let (mut key, mut code) = (name, code);
            if index == 3 && windows && self.store.command_to_control {
                key = "Control";
                code = "ControlLeft";
            }
            if let Some((buf, len)) = encode_key_stack(is, false, code, key) {
                if let Some(session) = &self.session {
                    session.send_input_slice(&buf[..len]);
                }
            } else if let Some(bytes) = encode_key(is, false, code, key) {
                if let Some(session) = &self.session {
                    session.send_input(bytes)
                }
            }
        }
        self.mods = current;
    }
    fn mouse(&mut self, e: &MouseDownEvent, button: u8) {
        if self.pointer_lock.sends_buttons() {
            self.pointer_lock.ui_reached_click(button, true);
            return;
        }
        if let Some(session) = &self.session {
            if self.pointer_lock.is_active() {
                let bytes = self.mouse_buttons.press_relative(button);
                session.send_input_slice(&bytes);
            } else {
                let (x, y) = self.normalized(e.position.x.into(), e.position.y.into());
                let bytes = self.mouse_buttons.press(button, x, y);
                session.send_input_slice(&bytes);
            }
        }
    }
    fn mouse_up(&mut self, e: &MouseUpEvent, button: u8) {
        if self.pointer_lock.sends_buttons() {
            self.pointer_lock.ui_reached_click(button, false);
            return;
        }
        let bytes = if self.pointer_lock.is_active() {
            self.mouse_buttons.release_relative(button)
        } else {
            let (x, y) = self.normalized(e.position.x.into(), e.position.y.into());
            self.mouse_buttons.release(button, x, y)
        };
        if let Some(bytes) = bytes {
            if let Some(session) = &self.session {
                session.send_input_slice(&bytes);
            }
        }
    }
    fn wheel(&mut self, e: &ScrollWheelEvent) {
        if let Some(s) = &self.session {
            let Some((dx, dy)) = scroll_delta_pixels(e.delta) else {
                return;
            };
            let (buf, len) = if self.pointer_lock.is_active() {
                encode_wheel_relative_stack(dx, dy)
            } else {
                let (x, y) = self.normalized(e.position.x.into(), e.position.y.into());
                encode_wheel_stack(x, y, dx, dy)
            };
            s.send_input_slice(&buf[..len]);
            self.pointer_lock.ui_handled_input();
        }
    }
    fn paste_host(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = cx.read_from_clipboard().and_then(|x| x.text()) {
            if let Some(s) = &self.session {
                s.send_clipboard(t)
            }
        }
    }
    fn clipboard_decision(&mut self, allow: bool, cx: &mut Context<Self>) {
        self.clipboard_prompt = false;
        if allow {
            if let Some(t) = self.pending_clipboard.take() {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(t))
            }
            if !self.host_key.is_empty() {
                self.store
                    .hosts
                    .entry(self.host_key.clone())
                    .or_default()
                    .clipboard = Some(true);
                self.store.save()
            }
        } else if !self.host_key.is_empty() {
            self.store
                .hosts
                .entry(self.host_key.clone())
                .or_default()
                .clipboard = Some(false);
            self.store.save()
        }
        cx.notify()
    }
}
impl Drop for AppView {
    fn drop(&mut self) {
        self.release_remote_inputs();
        self.controllers.shutdown();
        if let Some(mut child) = self.agent_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
async fn fetch_host_directory(
    client: reqwest::Client,
    recents: Vec<String>,
) -> Option<HostDirectory> {
    use futures_util::StreamExt as _;

    let mut pending = futures_util::stream::FuturesUnordered::new();
    let mut seen = std::collections::HashSet::new();
    for recent in recents {
        let Ok(ep) = Endpoint::parse(&recent, true) else {
            continue;
        };
        if !seen.insert(ep.key()) {
            continue;
        }
        let client = client.clone();
        pending.push(async move {
            let url = format!("{}v1/hosts", ep.base.as_str());
            client
                .get(url)
                .send()
                .await
                .ok()?
                .json::<HostDirectory>()
                .await
                .ok()
        });
    }
    while let Some(directory) = pending.next().await {
        if directory.is_some() {
            return directory;
        }
    }
    None
}

fn apply_discovery_update(
    active_generation: u64,
    generation: u64,
    discovered: &mut Vec<DiscoveredHost>,
    loading: &mut bool,
    hosts: Vec<DiscoveredHost>,
) {
    if generation == active_generation {
        *discovered = hosts;
        *loading = false;
    }
}

fn discover_hosts(recents: Vec<String>, tx: async_channel::Sender<AppEvent>, generation: u64) {
    rt().spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap_or_default();
        let mut all = Vec::new();
        if let Some(directory) = fetch_host_directory(client.clone(), recents).await {
            all.push(directory.self_host);
            all.extend(directory.hosts);
        }
        publish_discovered_hosts(all, client, tx, generation).await;
    });
}

async fn publish_discovered_hosts(
    all: Vec<DiscoveredHost>,
    client: reqwest::Client,
    tx: async_channel::Sender<AppEvent>,
    generation: u64,
) {
    let all = normalize_discovered_hosts(all);
    let _ = tx
        .send(AppEvent::Hosts {
            generation,
            hosts: all.clone(),
        })
        .await;
    let all = futures_util::future::join_all(
        all.into_iter()
            .map(|host| enrich_discovered_host(client.clone(), host)),
    )
    .await;
    let _ = tx
        .send(AppEvent::Hosts {
            generation,
            hosts: all,
        })
        .await;
}

async fn enrich_discovered_host(client: reqwest::Client, host: DiscoveredHost) -> DiscoveredHost {
    if !host.online {
        return host;
    }
    let Ok(ep) = Endpoint::parse(&host.url, true) else {
        return host;
    };
    // The reachability probe is display metadata, while `/v1/info` carries the
    // codecs needed to choose a startup encoder. Run them together so the probe's
    // handshake RTT is not added before capability discovery on high-latency links.
    let probe = async {
        let (address, port) = host_tcp_target(&ep.base)?;
        let started = std::time::Instant::now();
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            tokio::net::TcpStream::connect((address.as_str(), port)),
        )
        .await
        .ok()?
        .ok()?;
        Some(started.elapsed().as_secs_f64() * 1000.0)
    };
    let info = async {
        let info_url = format!("{}v1/info", ep.base.as_str());
        let response = client.get(info_url).send().await.ok()?;
        response.json::<HostInfo>().await.ok()
    };
    enrich_host_metadata(host, probe, info).await
}

async fn enrich_host_metadata(
    mut host: DiscoveredHost,
    probe: impl std::future::Future<Output = Option<f64>>,
    info: impl std::future::Future<Output = Option<HostInfo>>,
) -> DiscoveredHost {
    let (probe_latency, info) = tokio::join!(probe, info);
    host.latency_ms = probe_latency;
    if let Some(info) = info {
        host.codecs = info.capabilities.codecs;
    }
    host
}

fn host_tcp_target(url: &url::Url) -> Option<(String, u16)> {
    let host = url.host_str()?.to_string();
    let port = url.port_or_known_default()?;
    Some((host, port))
}
// Paint exactly the rectangle used to normalize remote pointer coordinates.
#[cfg(any(target_os = "macos", test))]
const VIDEO_OBJECT_FIT: gpui::ObjectFit = gpui::ObjectFit::Fill;

#[derive(Default)]
struct ReconnectState {
    session_id: Option<u64>,
    reconnecting: bool,
    minimum_generation: u64,
}

impl ReconnectState {
    fn new(session_id: u64) -> Self {
        Self {
            session_id: Some(session_id),
            ..Self::default()
        }
    }

    // Reject late decoder output before it can change the HUD or displayed frame.
    fn observe(&mut self, session_id: u64, event: &Event) -> bool {
        if self.session_id != Some(session_id) {
            return false;
        }
        match event {
            Event::Closed {
                generation,
                reconnecting,
                ..
            } => {
                self.minimum_generation = self
                    .minimum_generation
                    .max(generation.saturating_add(u64::from(*reconnecting)));
                self.reconnecting = *reconnecting;
            }
            Event::Frame { generation, .. } => {
                if *generation < self.minimum_generation {
                    return false;
                }
                self.minimum_generation = *generation;
                self.reconnecting = false;
            }
            // Signaling and input can recover while video is still stalled.
            _ => {}
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct VideoRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

fn snap_to_device_pixel(value: f64, scale_factor: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    (value * scale).round() / scale
}

fn fit_video_rect(
    view_w: f64,
    view_h: f64,
    frame_w: f64,
    frame_h: f64,
    scale_factor: f64,
) -> VideoRect {
    let vw = if view_w.is_finite() && view_w > 0.0 {
        view_w
    } else {
        0.0
    };
    let vh = if view_h.is_finite() && view_h > 0.0 {
        view_h
    } else {
        0.0
    };
    if vw == 0.0 || vh == 0.0 {
        return VideoRect {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
        };
    }
    if !frame_w.is_finite() || !frame_h.is_finite() || frame_w <= 0.0 || frame_h <= 0.0 {
        return VideoRect {
            x: 0.0,
            y: 0.0,
            w: vw,
            h: vh,
        };
    }
    let image_ratio = frame_w / frame_h;
    let view_ratio = vw / vh;
    let (raw_w, raw_h) = if view_ratio > image_ratio {
        (vh * image_ratio, vh)
    } else {
        (vw, vw / image_ratio)
    };
    let w = snap_to_device_pixel(raw_w, scale_factor).clamp(0.0, vw);
    let h = snap_to_device_pixel(raw_h, scale_factor).clamp(0.0, vh);
    let x = snap_to_device_pixel((vw - w) / 2.0, scale_factor).clamp(0.0, (vw - w).max(0.0));
    let y = snap_to_device_pixel((vh - h) / 2.0, scale_factor).clamp(0.0, (vh - h).max(0.0));
    VideoRect { x, y, w, h }
}

fn normalize_pointer_in_rect(x: f64, y: f64, rect: VideoRect) -> (f64, f64) {
    if !x.is_finite() || !y.is_finite() || rect.w <= 0.0 || rect.h <= 0.0 {
        return (0.5, 0.5);
    }
    (
        ((x - rect.x) / rect.w).clamp(0.0, 1.0),
        ((y - rect.y) / rect.h).clamp(0.0, 1.0),
    )
}

fn fps_health(fps: usize) -> theme::Health {
    if fps >= 50 {
        theme::Health::Good
    } else if fps >= 25 {
        theme::Health::Warning
    } else {
        theme::Health::Error
    }
}

fn packet_loss_health(percent: f64) -> theme::Health {
    if !percent.is_finite() || percent < 0.0 {
        return theme::Health::Neutral;
    }
    if percent < 0.5 {
        theme::Health::Good
    } else if percent < 2.0 {
        theme::Health::Warning
    } else {
        theme::Health::Error
    }
}

fn format_bitrate_kbps(kbps: u32) -> String {
    if kbps >= 1000 {
        format!("{:.1} Mb/s", kbps as f64 / 1000.0)
    } else {
        format!("{kbps} kb/s")
    }
}

fn format_packet_loss(percent: f64) -> String {
    if !percent.is_finite() || percent < 0.0 {
        "—".into()
    } else if percent < 0.05 {
        "0%".into()
    } else if percent < 10.0 {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.0}%")
    }
}

fn stats_hud_metric(
    label: &'static str,
    value: String,
    color: u32,
    width: f32,
) -> impl IntoElement {
    div()
        .w(px(width))
        .flex()
        .flex_col()
        .gap(px(1.))
        .child(
            div()
                .text_size(px(8.))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(theme::TEXT_TERTIARY))
                .child(label),
        )
        .child(
            div()
                .font(theme::tabular_font())
                .text_size(px(theme::type_scale::BODY_SMALL))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(color))
                .child(value),
        )
}

fn render_stats_hud(stats: Option<&StreamStats>, compact: bool) -> impl IntoElement {
    let neutral = theme::TEXT_SECONDARY;
    let fps = stats
        .map(|s| s.fps.to_string())
        .unwrap_or_else(|| "—".into());
    let fps_color = stats
        .map(|s| theme::health_color(fps_health(s.fps)))
        .unwrap_or(neutral);
    let bitrate = stats
        .map(|s| format_bitrate_kbps(s.bitrate_kbps))
        .unwrap_or_else(|| "—".into());
    let rtt = stats
        .and_then(|s| s.rtt_ms)
        .map(|ms| format!("{ms} ms"))
        .unwrap_or_else(|| "—".into());
    let rtt_color = stats
        .and_then(|s| s.rtt_ms)
        .map(|ms| theme::health_color(theme::latency_health(ms as f64)))
        .unwrap_or(neutral);
    let loss = stats
        .map(|s| format_packet_loss(s.packet_loss_percent))
        .unwrap_or_else(|| "—".into());
    let loss_color = stats
        .map(|s| theme::health_color(packet_loss_health(s.packet_loss_percent)))
        .unwrap_or(neutral);
    let codec = stats
        .map(|s| match s.codec {
            "av1" => "AV1",
            "hevc" => "HEVC",
            "h264" => "H.264",
            other => other,
        })
        .unwrap_or("—");
    div()
        .absolute()
        .bottom(px(theme::layout::HUD_EDGE))
        .left(px(theme::layout::HUD_EDGE))
        .bg(rgba(theme::HUD_BG))
        .border_1()
        .border_color(rgba(theme::GLASS_BORDER))
        .rounded(px(theme::radius::LG))
        .px(px(theme::space::MD))
        .py(px(theme::space::SM))
        .flex()
        .items_end()
        .gap(px(theme::space::MD))
        .child(stats_hud_metric("FPS", fps, fps_color, 34.))
        .child(stats_hud_metric(
            "BITRATE",
            bitrate,
            neutral,
            if compact { 58. } else { 68. },
        ))
        .child(stats_hud_metric("RTT", rtt, rtt_color, 46.))
        .when(!compact, |d| {
            d.child(stats_hud_metric("CODEC", codec.into(), neutral, 46.))
        })
        .child(stats_hud_metric("LOSS", loss, loss_color, 38.))
}

fn window_title_for_session(connected: bool, host_name: Option<&str>, address: &str) -> String {
    if !connected {
        return "nanoctl".to_string();
    }
    let label = host_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| endpoint_label(address));
    if label.is_empty() {
        "nanoctl".to_string()
    } else {
        format!("nanoctl — {label}")
    }
}

fn normalize_discovered_hosts(hosts: Vec<DiscoveredHost>) -> Vec<DiscoveredHost> {
    let mut by_key: std::collections::BTreeMap<String, DiscoveredHost> =
        std::collections::BTreeMap::new();
    for host in hosts {
        if host.url.trim().is_empty() {
            continue;
        }
        let key = dedupe_host_key(&host.url);
        match by_key.get(&key) {
            Some(existing) if existing.online && !host.online => {}
            _ => {
                by_key.insert(key, host);
            }
        }
    }
    let mut out: Vec<DiscoveredHost> = by_key.into_values().collect();
    out.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| {
                host_display_name(a)
                    .to_ascii_lowercase()
                    .cmp(&host_display_name(b).to_ascii_lowercase())
            })
            .then_with(|| a.url.cmp(&b.url))
    });
    out
}
fn main() {
    Application::new().run(|cx: &mut App| {
        rt();
        #[cfg(target_os = "macos")]
        {
            cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
            cx.set_menus(vec![Menu {
                name: "nanoctl".into(),
                items: vec![
                    MenuItem::os_submenu("Services", SystemMenuType::Services),
                    MenuItem::separator(),
                    MenuItem::action("Quit nanoctl", Quit),
                ],
            }]);
        }
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let store = DesktopStore::load();
        let addr = store.last_host.clone();
        let bounds = Bounds::centered(None, size(px(1120.), px(760.)), cx);
        let win = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("nanoctl".into()),
                        appears_transparent: cfg!(target_os = "macos"),
                        ..Default::default()
                    }),
                    window_min_size: Some(size(px(560.), px(600.))),
                    ..Default::default()
                },
                |window, cx| {
                    let (tx, rx) = async_channel::unbounded();
                    let (update_commands, update_command_rx) =
                        async_channel::unbounded::<updater::UpdateCommand>();
                    let (update_snapshots, update_snapshot_rx) =
                        async_channel::unbounded::<updater::UpdateSnapshot>();
                    rt().spawn(updater::run(update_command_rx, update_snapshots));
                    let recents = store.recents.clone();
                    let discovery_generation = 1;
                    discover_hosts(recents, tx.clone(), discovery_generation);
                    let view = cx.new(|cx| AppView {
                        store,
                        address: addr,
                        editing: true,
                        focus: cx.focus_handle(),
                        session: None,
                        events: rx,
                        event_tx: tx,
                        discovered: vec![],
                        discovery_generation,
                        agent_child: None,
                        agent_status: "Off".into(),
                        host: None,
                        #[cfg(target_os = "macos")]
                        frame: None,
                        status: String::new(),
                        stats: None,
                        connecting: false,
                        reconnect: ReconnectState::default(),
                        controls: false,
                        view_w: 1120.0,
                        view_h: 760.0,
                        scale_factor: 1.0,
                        window_title: "nanoctl".into(),
                        pending_clipboard: None,
                        clipboard_prompt: false,
                        host_key: String::new(),
                        audio_enabled: true,
                        display_index: 0,
                        preset: 2,
                        audio_outputs: vec![],
                        audio_output_index: 0,
                        frame_w: 0.0,
                        frame_h: 0.0,
                        mods: (false, false, false, false),
                        capslock: window.capslock().on,
                        keys: RemoteKeys::default(),
                        mouse_buttons: RemoteMouseButtons::default(),
                        pointer_lock: pointer_lock::PointerLock::new(),
                        #[cfg(any(target_os = "macos", target_os = "windows"))]
                        relative_mouse_relay: None,
                        _activation_subscription: cx.observe_window_activation(
                            window,
                            |this: &mut AppView, window, cx| {
                                if !window.is_window_active() {
                                    this.release_remote_inputs();
                                    cx.notify();
                                }
                            },
                        ),
                        last_input: Instant::now(),
                        controls_touched: Instant::now(),
                        more_open: false,
                        show_logs: false,
                        logs: vec![],
                        show_controllers: false,
                        controllers: controllers_view::ControllersUi::default(),
                        settings_open: false,
                        hosts_loading: true,
                        updates: updater::UpdateSnapshot::initial(),
                        update_events: update_snapshot_rx,
                        update_commands,
                    });
                    view.update(cx, |_, cx| {
                        cx.on_app_quit(|this: &mut AppView, cx| {
                            let session_commands = this
                                .session
                                .as_ref()
                                .map(|session| session.commands.clone());
                            this.disconnect_session(cx);
                            this.controllers.close(cx, None);
                            if let Some(mut child) = this.agent_child.take() {
                                let _ = child.kill();
                                let _ = child.wait();
                            }
                            // The session task drops its command receiver after sending
                            // `end` and closing the socket; GPUI bounds this wait to
                            // SHUTDOWN_TIMEOUT so a hung host cannot block quit.
                            let executor = cx.background_executor().clone();
                            async move {
                                if let Some(commands) = session_commands {
                                    while !commands.is_closed() {
                                        executor.timer(std::time::Duration::from_millis(5)).await;
                                    }
                                }
                            }
                        })
                        .detach();
                        cx.on_release(|this: &mut AppView, cx| {
                            this.controllers.close(cx, None);
                        })
                        .detach();
                    });
                    view
                },
            )
            .unwrap();
        win.update(cx, |v, w, cx| {
            w.focus(&v.focus);
            cx.activate(true)
        })
        .unwrap();
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionShortcut {
    Disconnect,
    ToggleStats,
    ToggleFullscreen,
    PasteClipboard,
    ToggleAudio,
    ToggleGameMouse,
    ToggleControls,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionShortcutPress {
    Fresh(SessionShortcut),
    Held,
}

fn is_app_quit_shortcut(event: &KeyDownEvent) -> bool {
    let mods = event.keystroke.modifiers;
    cfg!(target_os = "macos")
        && mods.platform
        && !mods.control
        && !mods.alt
        && !mods.shift
        && event.keystroke.key.eq_ignore_ascii_case("q")
}

fn session_shortcut_press(event: &KeyDownEvent) -> Option<SessionShortcutPress> {
    let mods = event.keystroke.modifiers;
    let shortcut = match_session_shortcut(
        &event.keystroke.key,
        mods.control,
        mods.alt,
        mods.shift,
        mods.platform,
    )?;
    Some(if event.is_held {
        SessionShortcutPress::Held
    } else {
        SessionShortcutPress::Fresh(shortcut)
    })
}

enum EncodedKey {
    Stack([u8; 64], usize),
    Heap(Vec<u8>),
}

impl EncodedKey {
    #[inline]
    fn encode(down: bool, repeat: bool, code: &str, key: &str) -> Option<Self> {
        if let Some((buf, len)) = encode_key_stack(down, repeat, code, key) {
            Some(Self::Stack(buf, len))
        } else {
            encode_key(down, repeat, code, key).map(Self::Heap)
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Stack(buf, len) => &buf[..*len],
            Self::Heap(vec) => vec.as_slice(),
        }
    }

    #[cfg(test)]
    fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Stack(buf, len) => buf[..len].to_vec(),
            Self::Heap(vec) => vec,
        }
    }
}

#[derive(Default)]
struct RemoteKeys {
    pressed: std::collections::BTreeMap<
        std::borrow::Cow<'static, str>,
        (std::borrow::Cow<'static, str>, std::borrow::Cow<'static, str>),
    >,
    repeat_sent_at: std::collections::BTreeMap<std::borrow::Cow<'static, str>, Instant>,
}

impl RemoteKeys {
    fn press_encoded(
        &mut self,
        raw_key: &str,
        key_char: Option<&str>,
        windows_host: bool,
        command_to_control: bool,
        repeat: bool,
    ) -> Option<EncodedKey> {
        self.press_encoded_at(
            raw_key,
            key_char,
            windows_host,
            command_to_control,
            repeat,
            repeat.then(Instant::now),
        )
    }

    #[cfg(test)]
    fn press(
        &mut self,
        raw_key: &str,
        key_char: Option<&str>,
        windows_host: bool,
        command_to_control: bool,
        repeat: bool,
    ) -> Option<Vec<u8>> {
        self.press_encoded(raw_key, key_char, windows_host, command_to_control, repeat)
            .map(EncodedKey::into_vec)
    }

    #[cfg(test)]
    fn press_at(
        &mut self,
        raw_key: &str,
        key_char: Option<&str>,
        windows_host: bool,
        command_to_control: bool,
        repeat: bool,
        now: Instant,
    ) -> Option<Vec<u8>> {
        self.press_encoded_at(
            raw_key,
            key_char,
            windows_host,
            command_to_control,
            repeat,
            Some(now),
        )
        .map(EncodedKey::into_vec)
    }

    fn press_encoded_at(
        &mut self,
        raw_key: &str,
        key_char: Option<&str>,
        windows_host: bool,
        command_to_control: bool,
        repeat: bool,
        now: Option<Instant>,
    ) -> Option<EncodedKey> {
        let physical_code = dom_key_code(raw_key);
        if let Some((code, key)) = self.pressed.get(physical_code) {
            if repeat {
                let now = now.unwrap_or_else(Instant::now);
                // The host synthesizes typematic input locally. Keep a one-second
                // hold-alive without queuing every OS repeat ahead of real input.
                if self.repeat_sent_at.get(physical_code).is_some_and(|sent| {
                    now.duration_since(*sent) < std::time::Duration::from_secs(1)
                }) {
                    return None;
                }
                self.repeat_sent_at
                    .insert(dom_key_code_cow(raw_key), now);
            }
            return EncodedKey::encode(true, repeat, code, key);
        }
        let (code, key) = map_key_for_host(raw_key, key_char, windows_host, command_to_control);
        let bytes = EncodedKey::encode(true, repeat, &code, &key)?;
        if !self.repeat_sent_at.is_empty() {
            self.repeat_sent_at.remove(physical_code);
        }
        self.pressed.insert(dom_key_code_cow(raw_key), (code, key));
        Some(bytes)
    }

    fn release_encoded(&mut self, raw_key: &str) -> Option<EncodedKey> {
        let physical_code = dom_key_code(raw_key);
        if !self.repeat_sent_at.is_empty() {
            self.repeat_sent_at.remove(physical_code);
        }
        let (code, key) = self.pressed.remove(physical_code)?;
        EncodedKey::encode(false, false, &code, &key)
    }

    #[cfg(test)]
    fn release(&mut self, raw_key: &str) -> Option<Vec<u8>> {
        self.release_encoded(raw_key).map(EncodedKey::into_vec)
    }

    fn release_all(&mut self) -> Vec<Vec<u8>> {
        self.repeat_sent_at.clear();
        std::mem::take(&mut self.pressed)
            .into_values()
            .filter_map(|(code, key)| encode_key(false, false, &code, &key))
            .collect()
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.pressed.clear();
        self.repeat_sent_at.clear();
    }
}

#[derive(Default)]
struct RemoteMouseButtons([bool; 3]);

impl RemoteMouseButtons {
    fn press(&mut self, button: u8, x: f64, y: f64) -> [u8; 6] {
        self.0[button as usize] = true;
        encode_pointer_button_array(true, button, x, y)
    }

    fn press_relative(&mut self, button: u8) -> [u8; 6] {
        self.0[button as usize] = true;
        encode_pointer_button_relative_array(true, button)
    }

    fn release(&mut self, button: u8, x: f64, y: f64) -> Option<[u8; 6]> {
        std::mem::take(&mut self.0[button as usize])
            .then(|| encode_pointer_button_array(false, button, x, y))
    }

    fn release_relative(&mut self, button: u8) -> Option<[u8; 6]> {
        std::mem::take(&mut self.0[button as usize])
            .then(|| encode_pointer_button_relative_array(false, button))
    }

    fn adopt(&mut self, down: [bool; 3]) {
        for (held, down) in self.0.iter_mut().zip(down) {
            *held |= down;
        }
    }

    fn clear(&mut self) {
        self.0 = [false; 3];
    }
}

fn capslock_changed(previous: &mut bool, event: &ModifiersChangedEvent) -> Option<[Vec<u8>; 2]> {
    if std::mem::replace(previous, event.capslock.on) == event.capslock.on {
        return None;
    }
    // Caps Lock is a latch. Each state change needs a complete press and release.
    Some([
        encode_key(true, false, "CapsLock", "CapsLock")?,
        encode_key(false, false, "CapsLock", "CapsLock")?,
    ])
}

fn match_session_shortcut(
    key: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    platform: bool,
) -> Option<SessionShortcut> {
    if ctrl && platform && !alt && !shift && key.eq_ignore_ascii_case("f") {
        return Some(SessionShortcut::ToggleFullscreen);
    }
    if ctrl && alt && shift && !platform {
        return match key.to_ascii_lowercase().as_str() {
            "q" => Some(SessionShortcut::Disconnect),
            "s" => Some(SessionShortcut::ToggleStats),
            "f" => Some(SessionShortcut::ToggleFullscreen),
            "v" => Some(SessionShortcut::PasteClipboard),
            "m" => Some(SessionShortcut::ToggleAudio),
            "g" => Some(SessionShortcut::ToggleGameMouse),
            "h" => Some(SessionShortcut::ToggleControls),
            _ => None,
        };
    }
    None
}

fn sanitize_pasted_address(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_string())
        .unwrap_or_default()
}

const DOM_LETTER_CODES: [&str; 26] = [
    "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK", "KeyL",
    "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV", "KeyW", "KeyX",
    "KeyY", "KeyZ",
];
const DOM_DIGIT_CODES: [&str; 10] = [
    "Digit0", "Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8",
    "Digit9",
];
const PRINTABLE_ASCII: &str = " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";

fn static_dom_key_code(key: &str) -> Option<&'static str> {
    Some(match key {
        "space" => "Space",
        "enter" => "Enter",
        "tab" => "Tab",
        "backspace" => "Backspace",
        "escape" => "Escape",
        "delete" => "Delete",
        "insert" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "capslock" => "CapsLock",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "cmd" | "super" => "MetaLeft",
        "ctrl" => "ControlLeft",
        "alt" => "AltLeft",
        "shift" => "ShiftLeft",
        "!" => "Digit1",
        "@" => "Digit2",
        "#" => "Digit3",
        "$" => "Digit4",
        "%" => "Digit5",
        "^" => "Digit6",
        "&" => "Digit7",
        "*" => "Digit8",
        "(" => "Digit9",
        ")" => "Digit0",
        "-" | "_" => "Minus",
        "=" | "+" => "Equal",
        "[" | "{" => "BracketLeft",
        "]" | "}" => "BracketRight",
        "\\" | "|" => "Backslash",
        ";" | ":" => "Semicolon",
        "'" | "\"" => "Quote",
        "`" | "~" => "Backquote",
        "," | "<" => "Comma",
        "." | ">" => "Period",
        "/" | "?" => "Slash",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        x if x.len() == 1 => {
            let b = x.as_bytes()[0];
            if b.is_ascii_alphabetic() {
                DOM_LETTER_CODES[usize::from(b.to_ascii_uppercase() - b'A')]
            } else if b.is_ascii_digit() {
                DOM_DIGIT_CODES[usize::from(b - b'0')]
            } else {
                return None;
            }
        }
        _ => return None,
    })
}

fn dom_key_code(key: &str) -> &str {
    static_dom_key_code(key).unwrap_or(key)
}

fn dom_key_code_cow(key: &str) -> std::borrow::Cow<'static, str> {
    match static_dom_key_code(key) {
        Some(code) => std::borrow::Cow::Borrowed(code),
        None => std::borrow::Cow::Owned(key.to_string()),
    }
}

fn key_str_cow(s: &str) -> std::borrow::Cow<'static, str> {
    if s.len() == 1 {
        let b = s.as_bytes()[0];
        if (0x20..=0x7e).contains(&b) {
            let idx = usize::from(b - 0x20);
            return std::borrow::Cow::Borrowed(&PRINTABLE_ASCII[idx..idx + 1]);
        }
    }
    std::borrow::Cow::Owned(s.to_string())
}

fn static_dom_key_name(s: &str) -> Option<&'static str> {
    Some(match s {
        "cmd" | "super" => "Meta",
        "ctrl" => "Control",
        "alt" => "Alt",
        "shift" => "Shift",
        "enter" => "Enter",
        "tab" => "Tab",
        "backspace" => "Backspace",
        "delete" => "Delete",
        "insert" => "Insert",
        "escape" => "Escape",
        "space" => " ",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "capslock" => "CapsLock",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        _ => return None,
    })
}

fn map_key_for_host(
    raw_key: &str,
    key_char: Option<&str>,
    windows_host: bool,
    command_to_control: bool,
) -> (std::borrow::Cow<'static, str>, std::borrow::Cow<'static, str>) {
    if matches!(raw_key, "cmd" | "super") && windows_host && command_to_control {
        return (
            std::borrow::Cow::Borrowed("ControlLeft"),
            std::borrow::Cow::Borrowed("Control"),
        );
    }
    let key = match key_char {
        Some(ch) => key_str_cow(ch),
        None => match static_dom_key_name(raw_key) {
            Some(name) => std::borrow::Cow::Borrowed(name),
            None => key_str_cow(raw_key),
        },
    };
    let code = dom_key_code_cow(raw_key);
    (code, key)
}

/// Converts a GPUI scroll delta into host-compatible pixel deltas.
/// Standard 3-line mouse wheel notches map to 100px (matching `nanoctl-agent`'s
/// `PIXELS_PER_NOTCH`). Negate both axes to convert GPUI's up-positive,
/// left-positive deltas to the host's browser-style down-positive, right-positive deltas.
fn scroll_delta_pixels(delta: gpui::ScrollDelta) -> Option<(f64, f64)> {
    const PIXELS_PER_LINE: f32 = 100.0 / 3.0;
    const MAX_DELTA: f64 = 2400.0;
    let d = delta.pixel_delta(gpui::px(PIXELS_PER_LINE));
    let dx = -f64::from(f32::from(d.x));
    let dy = -f64::from(f32::from(d.y));
    if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
        return None;
    }
    Some((
        dx.clamp(-MAX_DELTA, MAX_DELTA),
        dy.clamp(-MAX_DELTA, MAX_DELTA),
    ))
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn enrichment_starts_probe_and_info_before_either_finishes() {
        let (probe_started, probe_wait) = tokio::sync::oneshot::channel();
        let (info_started, info_wait) = tokio::sync::oneshot::channel();
        let probe = async move {
            let _ = probe_started.send(());
            tokio::time::timeout(std::time::Duration::from_millis(100), info_wait)
                .await
                .ok()?
                .ok()?;
            Some(12.5)
        };
        let info = async move {
            let _ = info_started.send(());
            tokio::time::timeout(std::time::Duration::from_millis(100), probe_wait)
                .await
                .ok()?
                .ok()?;
            serde_json::from_value(serde_json::json!({
                "hostName":"bench",
                "remoteInput":true,
                "viewer":{"mayControl":true},
                "capabilities":{"protocolVersion":2,"codecs":["h264"]}
            }))
            .ok()
        };
        let host = enrich_host_metadata(
            DiscoveredHost {
                hostName: "bench".into(),
                url: String::new(),
                dnsName: None,
                os: None,
                online: true,
                codecs: vec![],
                latency_ms: None,
            },
            probe,
            info,
        )
        .await;
        assert_eq!(host.latency_ms, Some(12.5));
        assert_eq!(host.codecs, ["h264"]);
    }

    #[tokio::test]
    async fn host_enrichment_collects_probe_latency_and_codecs() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 1024];
                    let read = tokio::time::timeout(
                        std::time::Duration::from_millis(500),
                        socket.read(&mut buf),
                    )
                    .await;
                    if matches!(read, Ok(Ok(0)) | Err(_)) {
                        return;
                    }
                    let body = r#"{"hostName":"bench","remoteInput":true,"viewer":{"mayControl":true},"capabilities":{"protocolVersion":2,"codecs":["h264","hevc"]}}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        });
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        let host = enrich_discovered_host(
            client,
            DiscoveredHost {
                hostName: "bench".into(),
                url: format!("http://127.0.0.1:{port}/"),
                dnsName: None,
                os: None,
                online: true,
                codecs: vec![],
                latency_ms: None,
            },
        )
        .await;
        assert!(host.latency_ms.is_some());
        assert_eq!(host.codecs, ["h264", "hevc"]);
        server.abort();
    }

    #[tokio::test]
    async fn unreachable_host_enrichment_bounds_probe_and_info_together() {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let host = enrich_discovered_host(
            client,
            DiscoveredHost {
                hostName: "unreachable".into(),
                url: "http://192.0.2.1:81/".into(),
                dnsName: None,
                os: None,
                online: true,
                codecs: vec![],
                latency_ms: None,
            },
        )
        .await;
        assert!(host.latency_ms.is_none());
        assert!(host.codecs.is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(2_350),
            "serializing the 500 ms probe before the 2 s info timeout would exceed the joined deadline"
        );
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    #[test]
    fn stream_buttons_release_during_capture_before_overlay_stops_bubbling() {
        let mut buttons = RemoteMouseButtons::default();
        for button in 0..3 {
            // A press on an overlay never reaches the stream's press handler.
            assert_eq!(buttons.release(button, 0.5, 0.5), None);
            let down = buttons.press(button, 0.25, 0.75);
            assert_eq!(&down[..2], &[3, button]);

            // Capture runs before the overlay's stop_propagation on mouse-up.
            let up = buttons
                .release(button, 0.5, 0.5)
                .expect("release over overlay");
            assert_eq!(&up[..2], &[3, 0x80 | button]);
            assert_eq!(buttons.release(button, 0.5, 0.5), None);
        }
        // Focus loss or a session shortcut releases all host inputs.
        for button in 0..3 {
            buttons.press(button, 0.5, 0.5);
        }
        buttons.clear();
        for button in 0..3 {
            assert_eq!(buttons.release(button, 0.5, 0.5), None);
        }
    }

    #[test]
    fn game_mouse_buttons_keep_relative_flags_and_release_only_forwarded_presses() {
        let mut buttons = RemoteMouseButtons::default();
        for button in 0..3 {
            assert_eq!(buttons.release_relative(button), None);
            assert_eq!(
                buttons.press_relative(button).as_slice(),
                encode_pointer_button_relative(true, button).as_slice()
            );
            assert_eq!(
                buttons.release_relative(button).map(|b| b.to_vec()),
                Some(encode_pointer_button_relative(false, button))
            );
            assert_eq!(buttons.release_relative(button), None);
            buttons.press_relative(button);
        }
        buttons.clear();
        for button in 0..3 {
            assert_eq!(buttons.release_relative(button), None);
        }
    }

    #[test]
    fn a_game_mouse_button_held_across_a_reconnect_is_still_released() {
        let mut buttons = RemoteMouseButtons::default();
        buttons.adopt([true, false, false]);
        assert!(buttons.release(0, 0.5, 0.5).is_some());
        assert_eq!(buttons.release(0, 0.5, 0.5), None);
        assert_eq!(buttons.release(1, 0.5, 0.5), None);
    }

    #[test]
    fn capslock_modifier_transitions_toggle_once_and_never_leave_the_key_held() {
        let mut previous = false;
        let mut packets = vec![];
        for (on, shift, expected_toggle) in [
            (false, false, false),
            (true, false, true),
            (true, true, false),
            (true, false, false),
            (false, false, true),
            (false, true, false),
            (true, true, true),
        ] {
            let event = ModifiersChangedEvent {
                capslock: gpui::Capslock { on },
                modifiers: gpui::Modifiers {
                    shift,
                    ..Default::default()
                },
            };
            let toggle = capslock_changed(&mut previous, &event);
            assert_eq!(toggle.is_some(), expected_toggle);
            assert_eq!(previous, on);
            if let Some(keys) = toggle {
                packets.extend(keys);
            }
        }
        assert_eq!(packets.len(), 6);
        for pair in packets.chunks_exact(2) {
            assert_eq!(
                pair[0],
                encode_key(true, false, "CapsLock", "CapsLock").unwrap()
            );
            assert_eq!(
                pair[1],
                encode_key(false, false, "CapsLock", "CapsLock").unwrap()
            );
        }
    }

    #[test]
    fn held_session_shortcuts_are_consumed_without_an_action() {
        for (key, shortcut) in [
            ("q", SessionShortcut::Disconnect),
            ("s", SessionShortcut::ToggleStats),
            ("f", SessionShortcut::ToggleFullscreen),
            ("v", SessionShortcut::PasteClipboard),
            ("m", SessionShortcut::ToggleAudio),
            ("g", SessionShortcut::ToggleGameMouse),
            ("h", SessionShortcut::ToggleControls),
        ] {
            let mut event = KeyDownEvent {
                keystroke: gpui::Keystroke {
                    key: key.into(),
                    modifiers: gpui::Modifiers {
                        control: true,
                        alt: true,
                        shift: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                is_held: false,
            };
            assert_eq!(
                session_shortcut_press(&event),
                Some(SessionShortcutPress::Fresh(shortcut))
            );
            event.is_held = true;
            assert_eq!(
                session_shortcut_press(&event),
                Some(SessionShortcutPress::Held)
            );
            event.keystroke.modifiers = gpui::Modifiers::default();
            assert_eq!(session_shortcut_press(&event), None);
        }
        let mut fullscreen = KeyDownEvent {
            keystroke: gpui::Keystroke {
                key: "f".into(),
                modifiers: gpui::Modifiers {
                    control: true,
                    platform: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            is_held: false,
        };
        assert_eq!(
            session_shortcut_press(&fullscreen),
            Some(SessionShortcutPress::Fresh(
                SessionShortcut::ToggleFullscreen
            ))
        );
        fullscreen.is_held = true;
        assert_eq!(
            session_shortcut_press(&fullscreen),
            Some(SessionShortcutPress::Held)
        );
    }

    #[test]
    fn macos_cmd_q_matches_app_quit_shortcut() {
        let cmd_q = KeyDownEvent {
            keystroke: gpui::Keystroke {
                key: "q".into(),
                modifiers: gpui::Modifiers {
                    platform: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            is_held: false,
        };
        assert_eq!(is_app_quit_shortcut(&cmd_q), cfg!(target_os = "macos"));

        let cmd_shift_q = KeyDownEvent {
            keystroke: gpui::Keystroke {
                key: "q".into(),
                modifiers: gpui::Modifiers {
                    platform: true,
                    shift: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            is_held: false,
        };
        assert!(!is_app_quit_shortcut(&cmd_shift_q));

        let plain_q = KeyDownEvent {
            keystroke: gpui::Keystroke {
                key: "q".into(),
                modifiers: gpui::Modifiers::default(),
                ..Default::default()
            },
            is_held: false,
        };
        assert!(!is_app_quit_shortcut(&plain_q));
    }

    #[test]
    fn scroll_directions_reach_the_wire_with_browser_signs() {
        fn decoded_deltas(packet: &[u8]) -> (f64, f64) {
            assert_eq!(packet[0], 4);
            let x_len = (packet[5] & 0x0f) as usize;
            let y_len = (packet[5] >> 4) as usize;
            assert_eq!(packet.len(), 6 + x_len + y_len);
            let decode = |bytes: &[u8]| {
                let mut wide = [0; 8];
                wide[..bytes.len()].copy_from_slice(bytes);
                f64::from_be_bytes(wide)
            };
            (decode(&packet[6..6 + x_len]), decode(&packet[6 + x_len..]))
        }
        // The host accepts positive Y for down and positive X for right.
        for (gpui_x, gpui_y, host_x, host_y) in [
            (0.0, 3.0, 0.0, -100.0),    // up
            (0.0, -3.0, 0.0, 100.0),    // down
            (3.0, 0.0, -100.0, 0.0),    // left
            (-3.0, 0.0, 100.0, 0.0),    // right
            (-3.0, 3.0, 100.0, -100.0), // diagonal
        ] {
            for delta in [
                gpui::ScrollDelta::Lines(gpui::point(gpui_x, gpui_y)),
                gpui::ScrollDelta::Pixels(gpui::point(
                    gpui::px(gpui_x * 100.0 / 3.0),
                    gpui::px(gpui_y * 100.0 / 3.0),
                )),
            ] {
                let (dx, dy) = scroll_delta_pixels(delta).unwrap();
                let packet = encode_wheel(0.5, 0.5, dx, dy);
                let (decoded_x, decoded_y) = decoded_deltas(&packet);
                assert!((decoded_x - host_x).abs() < 0.01);
                assert!((decoded_y - host_y).abs() < 0.01);
            }
        }
    }

    #[test]
    fn dom_key_code_maps_punctuation_function_and_nav_keys() {
        assert_eq!(dom_key_code("-"), "Minus");
        assert_eq!(dom_key_code("="), "Equal");
        assert_eq!(dom_key_code("["), "BracketLeft");
        assert_eq!(dom_key_code("]"), "BracketRight");
        assert_eq!(dom_key_code("."), "Period");
        assert_eq!(dom_key_code("/"), "Slash");
        assert_eq!(dom_key_code("`"), "Backquote");
        assert_eq!(dom_key_code("f1"), "F1");
        assert_eq!(dom_key_code("f12"), "F12");
        assert_eq!(dom_key_code("pageup"), "PageUp");
        assert_eq!(dom_key_code("pagedown"), "PageDown");
        assert_eq!(dom_key_code("a"), "KeyA");
        assert_eq!(dom_key_code("7"), "Digit7");
    }

    #[test]
    fn shifted_keys_release_the_same_identity_after_shift_is_released() {
        for (shifted, plain, code) in [
            ("!", "1", "Digit1"),
            ("@", "2", "Digit2"),
            ("#", "3", "Digit3"),
            ("$", "4", "Digit4"),
            ("%", "5", "Digit5"),
            ("^", "6", "Digit6"),
            ("&", "7", "Digit7"),
            ("*", "8", "Digit8"),
            ("(", "9", "Digit9"),
            (")", "0", "Digit0"),
            ("_", "-", "Minus"),
            ("+", "=", "Equal"),
            ("{", "[", "BracketLeft"),
            ("}", "]", "BracketRight"),
            ("|", "\\", "Backslash"),
            (":", ";", "Semicolon"),
            ("\"", "'", "Quote"),
            ("~", "`", "Backquote"),
            ("<", ",", "Comma"),
            (">", ".", "Period"),
            ("?", "/", "Slash"),
            ("A", "a", "KeyA"),
        ] {
            let mut keys = RemoteKeys::default();
            keys.press("shift", None, false, false, false).unwrap();
            let down = keys
                .press(shifted, Some(shifted), false, false, false)
                .unwrap();
            keys.release("shift").unwrap();
            let up = keys.release(plain).unwrap();
            assert_eq!(down[1], 0);
            assert_eq!(up[1], 1);
            assert_eq!(&down[4..4 + down[2] as usize], code.as_bytes());
            assert_eq!(&up[4..4 + up[2] as usize], code.as_bytes());
            assert_eq!(&down[4 + down[2] as usize..], shifted.as_bytes());
            assert_eq!(&down[4 + down[2] as usize..], &up[4 + up[2] as usize..]);
            assert_eq!(keys.release(plain), None);
        }
    }

    #[test]
    fn repeated_keys_and_focus_loss_keep_the_initial_identity() {
        let mut keys = RemoteKeys::default();
        let down = keys.press("!", Some("!"), false, false, false).unwrap();
        let repeat = keys.press("1", Some("1"), false, false, true).unwrap();
        assert_eq!(repeat[1], 2);
        assert_eq!(&down[2..], &repeat[2..]);
        let letter = keys.press("A", Some("A"), false, false, false).unwrap();
        let releases = keys.release_all();
        assert_eq!(releases.len(), 2);
        for press in [down, letter] {
            assert!(
                releases
                    .iter()
                    .any(|up| up[1] == 1 && up[2..] == press[2..])
            );
        }
        assert!(keys.release_all().is_empty());
        assert_eq!(keys.release("1"), None);
        assert_eq!(keys.release("a"), None);
        keys.press("1", Some("1"), false, false, false).unwrap();
        keys.clear();
        assert_eq!(keys.release("1"), None);
    }

    #[test]
    fn repeated_keys_are_throttled_to_hold_alives() {
        let mut keys = RemoteKeys::default();
        let start = Instant::now();
        keys.press_at("1", Some("1"), false, false, false, start)
            .unwrap();
        assert!(
            keys.press_at("1", Some("1"), false, false, true, start)
                .is_some()
        );
        assert!(
            keys.press_at(
                "1",
                Some("1"),
                false,
                false,
                true,
                start + std::time::Duration::from_millis(999),
            )
            .is_none()
        );
        assert!(
            keys.press_at(
                "1",
                Some("1"),
                false,
                false,
                true,
                start + std::time::Duration::from_secs(1),
            )
            .is_some()
        );
    }

    #[test]
    fn remapped_keys_release_the_identity_sent_before_the_setting_changed() {
        let mut keys = RemoteKeys::default();
        let down = keys.press("cmd", None, true, true, false).unwrap();
        let repeat = keys.press("cmd", None, true, false, true).unwrap();
        let up = keys.release("cmd").unwrap();
        assert_eq!(&down[4..], b"ControlLeftControl");
        assert_eq!(&down[2..], &repeat[2..]);
        assert_eq!(&down[2..], &up[2..]);
    }

    #[test]
    fn map_key_for_host_maps_cmd_to_control_for_windows() {
        assert_eq!(
            map_key_for_host("cmd", None, true, true),
            ("ControlLeft".into(), "Control".into())
        );
        assert_eq!(
            map_key_for_host("cmd", None, true, false),
            ("MetaLeft".into(), "Meta".into())
        );
        assert_eq!(
            map_key_for_host("cmd", None, false, true),
            ("MetaLeft".into(), "Meta".into())
        );
        assert_eq!(
            map_key_for_host("tab", None, true, true),
            ("Tab".into(), "Tab".into())
        );
    }

    #[test]
    fn session_shortcuts_match_moonlight_combos() {
        assert_eq!(
            match_session_shortcut("q", true, true, true, false),
            Some(SessionShortcut::Disconnect)
        );
        assert_eq!(
            match_session_shortcut("S", true, true, true, false),
            Some(SessionShortcut::ToggleStats)
        );
        assert_eq!(
            match_session_shortcut("f", true, false, false, true),
            Some(SessionShortcut::ToggleFullscreen)
        );
        assert_eq!(
            match_session_shortcut("v", true, true, true, false),
            Some(SessionShortcut::PasteClipboard)
        );
        assert_eq!(
            match_session_shortcut("m", true, true, true, false),
            Some(SessionShortcut::ToggleAudio)
        );
        assert_eq!(
            match_session_shortcut("h", true, true, true, false),
            Some(SessionShortcut::ToggleControls)
        );
        assert_eq!(match_session_shortcut("q", true, false, false, false), None);
    }

    #[test]
    fn game_mouse_shortcut_preserves_mute_and_escape() {
        assert_eq!(
            match_session_shortcut("g", true, true, true, false),
            Some(SessionShortcut::ToggleGameMouse)
        );
        assert_eq!(
            match_session_shortcut("G", true, true, true, false),
            Some(SessionShortcut::ToggleGameMouse)
        );
        assert_eq!(
            match_session_shortcut("m", true, true, true, false),
            Some(SessionShortcut::ToggleAudio)
        );
        for (ctrl, alt, shift, platform) in [
            (false, true, true, false),
            (true, false, true, false),
            (true, true, false, false),
            (true, true, true, true),
        ] {
            assert_eq!(
                match_session_shortcut("g", ctrl, alt, shift, platform),
                None
            );
        }
        assert_eq!(
            match_session_shortcut("escape", false, false, false, false),
            None
        );
        let mut keys = RemoteKeys::default();
        assert_eq!(
            keys.press("escape", None, false, false, false),
            encode_key(true, false, "Escape", "Escape")
        );
        assert_eq!(
            keys.release("escape"),
            encode_key(false, false, "Escape", "Escape")
        );
    }

    #[test]
    fn scroll_delta_pixels_scales_lines_preserves_pixels_and_filters_zeros() {
        let (dx, dy) = scroll_delta_pixels(gpui::ScrollDelta::Lines(gpui::point(0.0, 3.0)))
            .expect("line delta");
        assert_eq!(dx, 0.0);
        assert!((dy + 100.0).abs() < 0.01);

        let (px_x, px_y) = scroll_delta_pixels(gpui::ScrollDelta::Pixels(gpui::point(
            gpui::px(2.5),
            gpui::px(-12.25),
        )))
        .expect("pixel delta");
        assert!((px_x + 2.5).abs() < 0.001);
        assert!((px_y - 12.25).abs() < 0.001);

        assert_eq!(
            scroll_delta_pixels(gpui::ScrollDelta::Pixels(gpui::point(
                gpui::px(0.0),
                gpui::px(0.0)
            ))),
            None
        );
    }

    #[test]
    fn sanitize_pasted_address_trims_and_picks_first_non_empty_line() {
        assert_eq!(
            sanitize_pasted_address("\n  https://host.tailnet.ts.net:7337 \nsecond-line"),
            "https://host.tailnet.ts.net:7337"
        );
        assert_eq!(sanitize_pasted_address("   \n  "), "");
    }
}

#[cfg(test)]
mod windowing_tests {
    use super::*;

    #[test]
    fn reconnect_hud_ignores_frames_from_the_closed_connection() {
        #[cfg(target_os = "macos")]
        let frame = decoder::SendFrame(
            core_video::pixel_buffer::CVPixelBuffer::new(
                core_video::pixel_buffer::kCVPixelFormatType_32BGRA,
                2,
                2,
                None,
            )
            .expect("test video frame"),
        );
        #[cfg(not(target_os = "macos"))]
        let frame = decoder::SendFrame;
        let mut state = ReconnectState::new(1);
        assert!(state.observe(
            1,
            &Event::Frame {
                generation: 7,
                frame: frame.clone()
            }
        ));
        state.observe(
            1,
            &Event::Closed {
                generation: 7,
                reason: "Transport closed".into(),
                reconnecting: true,
            },
        );
        assert!(state.reconnecting);
        assert!(!state.observe(
            1,
            &Event::Frame {
                generation: 7,
                frame: frame.clone()
            }
        ));
        assert!(state.reconnecting);
        assert!(state.observe(
            1,
            &Event::Frame {
                generation: 8,
                frame: frame.clone()
            }
        ));
        assert!(!state.reconnecting);
        // Old callbacks stay rejected after the new connection has recovered.
        assert!(!state.observe(
            1,
            &Event::Frame {
                generation: 7,
                frame
            }
        ));
        assert!(!state.reconnecting);
    }

    #[test]
    fn new_session_renders_generation_one_after_late_previous_session_frame() {
        #[cfg(target_os = "macos")]
        let frame = decoder::SendFrame(
            core_video::pixel_buffer::CVPixelBuffer::new(
                core_video::pixel_buffer::kCVPixelFormatType_32BGRA,
                2,
                2,
                None,
            )
            .expect("test video frame"),
        );
        #[cfg(not(target_os = "macos"))]
        let frame = decoder::SendFrame;
        let previous_frame = Event::Frame {
            generation: 2,
            frame: frame.clone(),
        };
        let mut state = ReconnectState::new(1);
        assert!(state.observe(1, &previous_frame));
        // Disconnect resets the UI before the old decoder callback arrives.
        state = ReconnectState::default();
        assert!(!state.observe(1, &previous_frame));
        state = ReconnectState::new(2);
        for event in [
            previous_frame,
            Event::Closed {
                generation: 2,
                reason: "Previous session closed".into(),
                reconnecting: false,
            },
            Event::Progress("Media"),
            Event::Stats(test_stream_stats()),
            Event::ClipboardText("Old clipboard".into()),
        ] {
            assert!(!state.observe(1, &event));
        }
        assert!(
            state.observe(
                2,
                &Event::Frame {
                    generation: 1,
                    frame,
                }
            ),
            "the new session must render its first decoded frame"
        );
    }

    fn host(name: &str, url: &str, online: bool) -> DiscoveredHost {
        DiscoveredHost {
            hostName: name.to_string(),
            url: url.to_string(),
            dnsName: None,
            online,
            os: None,
            codecs: vec![],
            latency_ms: None,
        }
    }

    fn test_stream_stats() -> StreamStats {
        StreamStats {
            fps: 60,
            bitrate_kbps: 12_400,
            rtt_ms: Some(14),
            packet_loss_percent: 0.2,
            codec: "hevc",
        }
    }

    #[test]
    fn reconnect_hud_waits_for_decoded_video_and_clears_on_terminal_close() {
        let closed = |reconnecting| Event::Closed {
            generation: 1,
            reason: "Transport closed".into(),
            reconnecting,
        };
        let host = Event::Host(Box::new(HostInfo {
            hostName: "Studio".into(),
            platform: None,
            version: None,
            displays: None,
            remoteInput: true,
            udp_transport: Some(true),
            viewer: ViewerInfo { mayControl: true },
            capabilities: Capabilities::default(),
        }));
        let mut state = ReconnectState::new(1);
        state.observe(1, &host);
        assert!(!state.reconnecting);
        state.observe(1, &closed(true));
        assert!(state.reconnecting);
        for event in [
            Event::Progress("Signaling"),
            host,
            Event::Progress("Media"),
            Event::InputReady,
            Event::Stats(test_stream_stats()),
            Event::Log("Waiting for video".into()),
        ] {
            state.observe(1, &event);
            assert!(state.reconnecting);
        }
        #[cfg(target_os = "macos")]
        let frame = decoder::SendFrame(
            core_video::pixel_buffer::CVPixelBuffer::new(
                core_video::pixel_buffer::kCVPixelFormatType_32BGRA,
                2,
                2,
                None,
            )
            .expect("test video frame"),
        );
        #[cfg(not(target_os = "macos"))]
        let frame = decoder::SendFrame;
        state.observe(
            1,
            &Event::Frame {
                generation: 2,
                frame,
            },
        );
        assert!(!state.reconnecting);
        state.observe(1, &closed(true));
        assert!(state.reconnecting);
        state.observe(1, &closed(false));
        assert!(!state.reconnecting);
    }

    #[test]
    fn surface_paint_bounds_match_snapped_rect_and_pointer_mapping() {
        // Contain would shrink this snapped width to 1000.8889 and shift its left edge.
        let rect = fit_video_rect(1001.0, 600.0, 1600.0, 900.0, 2.0);
        assert_eq!(
            rect,
            VideoRect {
                x: 0.0,
                y: 18.5,
                w: 1001.0,
                h: 563.0
            }
        );
        let bounds = Bounds {
            origin: gpui::point(px(rect.x as f32), px(rect.y as f32)),
            size: size(px(rect.w as f32), px(rect.h as f32)),
        };
        let painted = VIDEO_OBJECT_FIT.get_bounds(bounds, size(1600u32.into(), 900u32.into()));
        assert_eq!(painted, bounds);
        for (u, v) in [(0.0, 0.0), (0.25, 0.75), (0.5, 0.5), (1.0, 1.0)] {
            let x = f64::from(f32::from(painted.origin.x))
                + u * f64::from(f32::from(painted.size.width));
            let y = f64::from(f32::from(painted.origin.y))
                + v * f64::from(f32::from(painted.size.height));
            assert_eq!(normalize_pointer_in_rect(x, y, rect), (u, v));
        }
    }

    #[test]
    fn fit_video_rect_letterboxes_and_snaps_to_retina_pixels() {
        // 16:9 frame inside 16:10 window (1280x800 @ 2x) -> horizontal bars top/bottom (1280x720)
        let r = fit_video_rect(1280.0, 800.0, 1920.0, 1080.0, 2.0);
        assert_eq!(
            r,
            VideoRect {
                x: 0.0,
                y: 40.0,
                w: 1280.0,
                h: 720.0
            }
        );

        // 4:3 frame inside 16:9 window (1600x900 @ 2x) -> vertical pillarbox (1200x900)
        let p = fit_video_rect(1600.0, 900.0, 1024.0, 768.0, 2.0);
        assert_eq!(
            p,
            VideoRect {
                x: 200.0,
                y: 0.0,
                w: 1200.0,
                h: 900.0
            }
        );

        // Retina 2x snapping keeps 0.5 logical px steps (exact device pixels)
        let odd = fit_video_rect(1001.0, 600.0, 1600.0, 900.0, 2.0);
        assert_eq!((odd.x * 2.0).fract(), 0.0);
        assert_eq!((odd.y * 2.0).fract(), 0.0);
        assert_eq!((odd.w * 2.0).fract(), 0.0);
        assert_eq!((odd.h * 2.0).fract(), 0.0);
        assert!(odd.x + odd.w <= 1001.0);
        assert!(odd.y + odd.h <= 600.0);
    }

    #[test]
    fn normalize_pointer_in_rect_clamps_letterbox_margins() {
        let rect = fit_video_rect(1280.0, 800.0, 1920.0, 1080.0, 2.0);
        // Inside top letterbox bar clamps y to 0.0
        assert_eq!(normalize_pointer_in_rect(640.0, 10.0, rect), (0.5, 0.0));
        // Exact center of video rect maps to (0.5, 0.5)
        assert_eq!(normalize_pointer_in_rect(640.0, 400.0, rect), (0.5, 0.5));
        // Bottom-right corner of video rect maps to (1.0, 1.0)
        assert_eq!(normalize_pointer_in_rect(1280.0, 760.0, rect), (1.0, 1.0));
        // Non-finite falls back safely to center
        assert_eq!(normalize_pointer_in_rect(f64::NAN, 100.0, rect), (0.5, 0.5));
    }

    #[test]
    fn compact_status_text_deduplicates_repeated_transport_errors() {
        assert_eq!(
            compact_status_text(
                "Connection refused (os error 61); Connection refused (os error 61)",
                96
            ),
            "Connection refused (os error 61)"
        );
        assert_eq!(
            compact_status_text("Connecting; Network; Network", 96),
            "Connecting; Network"
        );
    }

    #[test]
    fn stream_stats_formatting_is_stable_and_health_thresholded() {
        assert_eq!(format_bitrate_kbps(850), "850 kb/s");
        assert_eq!(format_bitrate_kbps(12_400), "12.4 Mb/s");
        assert_eq!(format_packet_loss(0.0), "0%");
        assert_eq!(format_packet_loss(0.74), "0.7%");
        assert_eq!(format_packet_loss(12.4), "12%");
        assert_eq!(fps_health(60), theme::Health::Good);
        assert_eq!(fps_health(30), theme::Health::Warning);
        assert_eq!(fps_health(12), theme::Health::Error);
        assert_eq!(packet_loss_health(0.2), theme::Health::Good);
        assert_eq!(packet_loss_health(1.0), theme::Health::Warning);
        assert_eq!(packet_loss_health(3.0), theme::Health::Error);
    }

    #[test]
    fn window_title_reflects_active_host_or_defaults() {
        assert_eq!(
            window_title_for_session(false, Some("Mac"), "https://a"),
            "nanoctl"
        );
        assert_eq!(
            window_title_for_session(true, Some("Studio Mac"), "https://studio.ts.net"),
            "nanoctl — Studio Mac"
        );
        assert_eq!(
            window_title_for_session(true, None, "https://box.tailnet.ts.net/"),
            "nanoctl — box.tailnet.ts.net"
        );
    }

    #[test]
    fn host_tcp_target_uses_url_host_and_default_scheme_port() {
        assert_eq!(
            host_tcp_target(&url::Url::parse("https://studio.example.ts.net/").unwrap()),
            Some(("studio.example.ts.net".into(), 443))
        );
        assert_eq!(
            host_tcp_target(&url::Url::parse("http://127.0.0.1:7337/").unwrap()),
            Some(("127.0.0.1".into(), 7337))
        );
    }

    #[test]
    fn normalize_discovered_hosts_preserves_offline_and_prefers_online_duplicates() {
        let hosts = vec![
            host("Zeta", "https://zeta.ts.net", false),
            host("Alpha", "https://alpha.ts.net/", false),
            host("Alpha", "https://alpha.ts.net", true),
            host("Beta", "https://beta.ts.net", true),
            host("Empty", "   ", true),
        ];
        let normalized = normalize_discovered_hosts(hosts);
        let summary: Vec<(&str, bool)> = normalized
            .iter()
            .map(|h| (h.hostName.as_str(), h.online))
            .collect();
        assert_eq!(
            summary,
            vec![("Alpha", true), ("Beta", true), ("Zeta", false)]
        );
    }
}

#[cfg(test)]
mod home_ui_tests {
    use super::*;

    fn discovered(name: &str, os: Option<&str>) -> DiscoveredHost {
        DiscoveredHost {
            hostName: name.into(),
            url: format!("https://{name}.ts.net"),
            dnsName: None,
            os: os.map(str::to_string),
            online: true,
            codecs: vec![],
            latency_ms: None,
        }
    }

    #[test]
    fn codec_pills_are_capability_ordered_and_h264_is_the_safe_fallback() {
        let mut host = discovered("studio", Some("macos"));
        assert_eq!(discovered_codec_labels(&host), vec!["H.264"]);
        host.codecs = vec!["h264".into(), "av1".into(), "hevc".into()];
        assert_eq!(discovered_codec_labels(&host), vec!["AV1", "HEVC", "H.264"]);
    }

    #[test]
    fn os_badges_only_show_known_platforms() {
        assert_eq!(host_os_label(Some("macos")), Some("macOS"));
        assert_eq!(host_os_label(Some("windows")), Some("Windows"));
        assert_eq!(host_os_label(Some("linux")), Some("Linux"));
        assert_eq!(host_os_label(Some("freebsd")), None);
        assert_eq!(host_os_label(None), None);
    }

    #[test]
    fn stale_discovery_phases_cannot_replace_a_new_scan() {
        let mut hosts = Vec::new();
        let mut loading = true;
        apply_discovery_update(
            1,
            1,
            &mut hosts,
            &mut loading,
            vec![discovered("A initial", None)],
        );
        assert_eq!(hosts[0].hostName, "A initial");
        assert!(!loading);
        // Refresh B starts after A's initial list, before A's enrichment ends.
        loading = true;
        apply_discovery_update(
            2,
            1,
            &mut hosts,
            &mut loading,
            vec![discovered("A final", None)],
        );
        assert_eq!(hosts[0].hostName, "A initial");
        assert!(loading);
        apply_discovery_update(
            2,
            2,
            &mut hosts,
            &mut loading,
            vec![discovered("B initial", None)],
        );
        assert_eq!(hosts[0].hostName, "B initial");
        assert!(!loading);
        for phase in ["A initial late", "A final late"] {
            apply_discovery_update(
                2,
                1,
                &mut hosts,
                &mut loading,
                vec![discovered(phase, None)],
            );
            assert_eq!(hosts[0].hostName, "B initial");
            assert!(!loading);
        }
        apply_discovery_update(
            2,
            2,
            &mut hosts,
            &mut loading,
            vec![discovered("B final", None)],
        );
        assert_eq!(hosts[0].hostName, "B final");
    }

    #[tokio::test]
    async fn host_directory_lookup_races_stalled_and_reachable_recents() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_addr = stalled.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = stalled.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _held = socket;
                    std::future::pending::<()>().await;
                });
            }
        });

        let reachable = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reachable_addr = reachable.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = reachable.accept().await else {
                return;
            };
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let body = format!(
                r#"{{"self":{{"hostName":"fast","online":true,"url":"http://{reachable_addr}"}},"hosts":[]}}"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let directory = fetch_host_directory(
            client,
            vec![
                format!("http://{stalled_addr}"),
                format!("http://{reachable_addr}"),
            ],
        )
        .await
        .expect("reachable recent directory");
        assert_eq!(directory.self_host.hostName, "fast");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "stalled recent serialized discovery: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn discovered_hosts_render_before_slow_capability_enrichment() {
        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_addr = stalled.local_addr().unwrap();
        let stalled_server = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                let Ok((socket, _)) = stalled.accept().await else {
                    break;
                };
                clients.spawn(async move {
                    let _held = socket;
                    std::future::pending::<()>().await;
                });
            }
        });
        let mut host = discovered("studio", Some("macos"));
        host.url = format!("http://{stalled_addr}");
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        let (tx, rx) = async_channel::unbounded();
        let task = tokio::spawn(publish_discovered_hosts(vec![host], client, tx, 1));
        let started = std::time::Instant::now();
        let event = tokio::time::timeout(std::time::Duration::from_millis(400), rx.recv())
            .await
            .expect("initial host list before enrichment")
            .unwrap();
        task.abort();
        let _ = task.await;
        stalled_server.abort();
        let _ = stalled_server.await;
        let AppEvent::Hosts { hosts, .. } = event else {
            panic!("expected host list");
        };
        assert_eq!(hosts[0].hostName, "studio");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "initial host list waited for enrichment: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn status_toast_severity_is_semantic() {
        assert_eq!(status_health("Connected"), theme::Health::Good);
        assert_eq!(status_health("Reconnecting: ICE"), theme::Health::Warning);
        assert_eq!(status_health("Authentication failed"), theme::Health::Error);
        assert_eq!(status_health("Preparing"), theme::Health::Neutral);
    }
}
