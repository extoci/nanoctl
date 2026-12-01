#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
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
    }
    #[derive(Clone)]
    pub struct SendFrame;
    pub struct Decoder {
        pub decoded: u64,
        pub dropped: u64,
    }
    impl Decoder {
        pub fn new(_codec: Codec, _tx: mpsc::Sender<Result<SendFrame, String>>) -> Self {
            Self {
                decoded: 0,
                dropped: 0,
            }
        }
        pub fn decode(&mut self, _au: &[u8], _key: bool, _seq: u32) -> Result<()> {
            Ok(())
        }
    }
}
mod dualsense;
mod gamepad;
mod protocol;
mod session;
#[cfg(target_os = "macos")]
use gpui::surface;
use gpui::{
    App, Application, Bounds, Context, FocusHandle, FontWeight, KeyDownEvent,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render,
    ScrollWheelEvent, SharedString, Subscription, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, prelude::*, px, rgb, size,
};
use protocol::*;
use session::{Event, SessionHandle};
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
    events: async_channel::Receiver<Event>,
    event_tx: async_channel::Sender<Event>,
    discovered: Vec<DiscoveredHost>,
    agent_child: Option<std::process::Child>,
    agent_status: String,
    host: Option<HostInfo>,
    #[cfg(target_os = "macos")]
    frame: Option<core_video::pixel_buffer::CVPixelBuffer>,
    status: String,
    stats: String,
    connecting: bool,
    controls: bool,
    view_w: f64,
    view_h: f64,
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
    focus_subscription: Option<Subscription>,
    window_active: bool,
    last_input: Instant,
    controls_touched: Instant,
    more_open: bool,
    show_logs: bool,
    logs: Vec<String>,
    show_controllers: bool,
    controllers: controllers_view::ControllersUi,
}
impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.request_animation_frame();
        let vp = window.viewport_size();
        self.view_w = f32::from(vp.width) as f64;
        self.view_h = f32::from(vp.height) as f64;
        let active = window.is_window_active();
        if self.window_active && !active {
            if let Some(session) = &self.session {
                session.send_input(vec![7]);
            }
        }
        self.window_active = active;
        while let Ok(e) = self.events.try_recv() {
            match e {
                Event::Progress(s) => {
                    self.status = s.into();
                    push_log(&mut self.logs, self.status.clone());
                }
                Event::Host(h) => {
                    self.host = Some(*h);
                    self.status = "Connected".into();
                    push_log(&mut self.logs, self.status.clone());
                    self.connecting = false
                }
                Event::Frame(_f) => {
                    #[cfg(target_os = "macos")]
                    {
                        self.frame_w = _f.0.get_width() as f64;
                        self.frame_h = _f.0.get_height() as f64;
                        self.frame = Some(_f.0);
                    }
                }
                Event::Stats(s) => self.stats = s,
                Event::Log(s) | Event::Error(s) => {
                    self.status = s;
                    push_log(&mut self.logs, self.status.clone());
                }
                Event::Closed {
                    reason: s,
                    reconnecting: false,
                } => {
                    self.status = s;
                    push_log(&mut self.logs, self.status.clone());
                    self.session = None;
                    #[cfg(target_os = "macos")]
                    {
                        self.frame = None;
                    }
                    self.connecting = false
                }
                Event::Closed {
                    reason: s,
                    reconnecting: true,
                } => self.status = format!("Reconnecting: {s}"),
                Event::InputReady => {
                    self.status = "Connected".into();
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
                Event::ClipboardAvailable => {}
                Event::Hosts(h) => self.discovered = h,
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
                        self.pending_clipboard = Some(t);
                        self.clipboard_prompt = true
                    }
                }
            }
        }
        let connected = self.session.is_some();
        let root = div()
            .id("root")
            .size_full()
            .bg(rgb(0x050505))
            .text_color(rgb(0xf2f2f2))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| this.key(e, true, cx)))
            .on_key_up(cx.listener(|this, e: &gpui::KeyUpEvent, _, cx| this.key_up(e, cx)))
            .on_modifiers_changed(
                cx.listener(|this, e: &ModifiersChangedEvent, _, cx| this.modifiers_changed(e, cx)),
            );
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
            let show_controls = self.controls || self.clipboard_prompt || !has_frame;
            let mut area = div()
                .size_full()
                .flex()
                .relative()
                .bg(rgb(0x000000))
                .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, _| {
                    this.pointer(f32::from(e.position.x), f32::from(e.position.y))
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, e: &MouseDownEvent, _, cx| {
                        this.more_open = false;
                        this.mouse(e, true, 0);
                        cx.notify();
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, e: &MouseUpEvent, _, _| this.mouse_up(e, 0)),
                )
                .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, _| this.wheel(e)));
            #[cfg(target_os = "macos")]
            let rendered_frame = self.frame.clone();
            #[cfg(not(target_os = "macos"))]
            let rendered_frame: Option<()> = None;
            if let Some(_f) = rendered_frame {
                #[cfg(target_os = "macos")]
                {
                    area = area.child(surface(_f).size_full());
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
                                .w(px(342.))
                                .bg(rgb(0x24262a))
                                .border_1()
                                .border_color(rgb(0x383c42))
                                .rounded(px(34.))
                                .p_5()
                                .flex()
                                .flex_col()
                                .gap_4()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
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
                                                .text_color(rgb(0x8f969e))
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
                                .child(div().text_sm().text_color(rgb(0x8f969e)).child(detail))
                                .child(div().flex().justify_center().child(action_button(
                                    cx,
                                    "Cancel",
                                    "cancel-connect",
                                    |this, _, cx| {
                                        if let Some(s) = this.session.take() {
                                            s.disconnect()
                                        }
                                        this.status.clear();
                                        this.connecting = false;
                                        cx.notify()
                                    },
                                ))),
                        ),
                )
            }
            let mut chrome = div()
                .absolute()
                .top(px(14.))
                .right(px(14.))
                .flex()
                .items_center()
                .gap_2()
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
                .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()));
            if show_controls {
                chrome = chrome
                    .child(chrome_button(
                        cx,
                        "♪",
                        "sound",
                        self.audio_enabled,
                        |this, _, cx| this.toggle_audio(cx),
                    ))
                    .child(chrome_button(cx, "⧉", "paste", false, |this, _, cx| {
                        this.paste_host(cx)
                    }))
                    .child(chrome_button(cx, "▣", "display", false, |this, _, cx| {
                        this.next_display(cx)
                    }))
                    .child(chrome_button(cx, "≡", "stream", false, |this, _, cx| {
                        this.next_preset(cx)
                    }))
                    .child(chrome_button(
                        cx,
                        "…",
                        "more",
                        self.more_open,
                        |this, _, cx| {
                            this.more_open = !this.more_open;
                            cx.notify()
                        },
                    ));
            }
            chrome = chrome.child(chrome_button(
                cx,
                if show_controls { "×" } else { "⌄" },
                "toggle-controls",
                false,
                |this, _, cx| {
                    this.controls = !this.controls;
                    this.controls_touched = Instant::now();
                    if !this.controls {
                        this.more_open = false;
                    }
                    cx.notify()
                },
            ));
            area = area.child(chrome);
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
                        .top(px(66.))
                        .right(px(14.))
                        .w(px(272.))
                        .bg(rgb(0x2c3035))
                        .border_1()
                        .border_color(rgb(0x3f454c))
                        .rounded(px(12.))
                        .shadow_lg()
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
                        .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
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
                        .child(menu_row(cx, "Fullscreen", "menu-fullscreen", |_, w, cx| {
                            w.toggle_fullscreen();
                            cx.notify()
                        }))
                        .child(menu_danger_row(
                            cx,
                            "Disconnect",
                            "menu-disconnect",
                            |this, _, cx| {
                                if let Some(s) = this.session.take() {
                                    s.disconnect()
                                }
                                this.status.clear();
                                cx.notify()
                            },
                        )),
                )
            }
            if self.clipboard_prompt {
                area = area.child(
                    div()
                        .absolute()
                        .top(px(58.))
                        .left(px(0.))
                        .w_full()
                        .h(px(190.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(360.))
                                .bg(rgb(0x24262a))
                                .border_1()
                                .border_color(rgb(0x383c42))
                                .rounded(px(22.))
                                .p_4()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::BOLD)
                                        .child("Share clipboard?"),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(rgb(0x9a9a9a))
                                        .child("This computer wants to place text on your clipboard. Nothing is shared until you choose."),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap_2()
                                        .child(action_button(cx, "Allow", "allow", |this, _, cx| {
                                            this.clipboard_decision(true, cx)
                                        }))
                                        .child(action_button(cx, "Deny", "deny", |this, _, cx| {
                                            this.clipboard_decision(false, cx)
                                        })),
                                ),
                        ),
                )
            }
            if self.store.show_stats {
                area = area.child(
                    div()
                        .absolute()
                        .bottom(px(14.))
                        .left(px(14.))
                        .bg(rgb(0x24262a))
                        .border_1()
                        .border_color(rgb(0x383c42))
                        .rounded(px(16.))
                        .px_3()
                        .py_2()
                        .text_xs()
                        .text_color(rgb(0xb8b8b8))
                        .child(if self.stats.is_empty() {
                            self.status.clone()
                        } else {
                            format!("{}  {}", self.stats, self.status)
                        }),
                )
            }
            root.child(area)
        } else if self.show_controllers {
            root.child(controllers_view::render_controllers_view(self, window, cx))
        } else {
            let accent = rgb(0x57adff);
            let glass = rgb(0x24262a);
            let glass_border = rgb(0x383c42);
            let secondary = rgb(0x8f969e);
            let tertiary = rgb(0x626972);
            let discovered_keys: Vec<String> = self
                .discovered
                .iter()
                .map(|h| dedupe_host_key(&h.url))
                .collect();
            let visible_recents: Vec<String> = self
                .store
                .recents
                .iter()
                .filter(|host| !discovered_keys.contains(&dedupe_host_key(host)))
                .cloned()
                .collect();
            let mut c = div()
                .size_full()
                .relative()
                .flex()
                .flex_col()
                .items_center()
                .pt(px(72.))
                .gap_6()
                .child(
                    div()
                        .text_size(px(36.))
                        .font_weight(FontWeight::BOLD)
                        .child("nanoctl"),
                )
                .child(
                    div()
                        .w(px(420.))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .w_full()
                                .h(px(56.))
                                .rounded_full()
                                .bg(glass)
                                .border_1()
                                .border_color(glass_border)
                                .hover(|d| d.bg(rgb(0x292c31)))
                                .px_4()
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .text_color(if self.address.is_empty() {
                                            tertiary
                                        } else {
                                            rgb(0xf2f2f2)
                                        })
                                        .child(if self.address.is_empty() {
                                            "host.tailnet.ts.net".into()
                                        } else {
                                            self.address.clone()
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, w, _| {
                                                this.editing = true;
                                                w.focus(&this.focus)
                                            }),
                                        ),
                                )
                                .when(self.editing && !self.address.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .id("clear-address")
                                            .size(px(24.))
                                            .rounded_full()
                                            .bg(rgb(0x363a40))
                                            .cursor_pointer()
                                            .text_color(rgb(0xd8dce1))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child("×")
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.address.clear();
                                                    cx.notify()
                                                }),
                                            ),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id("connect")
                                .w_full()
                                .h(px(56.))
                                .rounded_full()
                                .bg(accent)
                                .hover(|d| d.bg(rgb(0x69baff)))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(rgb(0xffffff))
                                .font_weight(FontWeight::BOLD)
                                .opacity(if self.address.trim().is_empty() {
                                    0.55
                                } else {
                                    1.0
                                })
                                .child(if self.connecting {
                                    "Connecting"
                                } else {
                                    "Connect"
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.start(cx)),
                                ),
                        ),
                );
            if !self.discovered.is_empty() {
                let host_count = self.discovered.len();
                c = c.child(
                    div()
                        .w(px(420.))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .px_2()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(secondary)
                                        .child("On your tailnet"),
                                )
                                .child(
                                    div()
                                        .id("refresh-hosts")
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(secondary)
                                        .child("Refresh")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, _| {
                                                let mut seeds = this.store.recents.clone();
                                                if !this.address.trim().is_empty() {
                                                    seeds.insert(0, this.address.clone());
                                                }
                                                discover_hosts(seeds, this.event_tx.clone());
                                            }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .bg(glass)
                                .border_1()
                                .border_color(glass_border)
                                .rounded(px(22.))
                                .flex()
                                .flex_col()
                                .children(
                                    self.discovered
                                        .clone()
                                        .into_iter()
                                        .enumerate()
                                        .map(|(index, h)| {
                                            let display = host_display_name(&h);
                                            let endpoint = endpoint_label(&h.url);
                                            let online = h.online;
                                            div()
                                                .h(px(56.))
                                                .px_3()
                                                .cursor_pointer()
                                                .hover(|d| d.bg(rgb(0x2a2d32)))
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .when(index + 1 < host_count, |d| {
                                                    d.border_b_1().border_color(rgb(0x22262b))
                                                })
                                                .opacity(if online { 1.0 } else { 0.5 })
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_col()
                                                        .gap_1()
                                                        .child(
                                                            div()
                                                                .text_sm()
                                                                .font_weight(FontWeight::BOLD)
                                                                .child(display),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(secondary)
                                                                .child(endpoint),
                                                        ),
                                                )
                                                .when(!online, |d| {
                                                    d.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(tertiary)
                                                            .child("Offline"),
                                                    )
                                                })
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        if h.online {
                                                            this.address = h
                                                                .url
                                                                .trim_end_matches('/')
                                                                .to_string();
                                                            this.start(cx)
                                                        }
                                                    }),
                                                )
                                                .into_element()
                                        })
                                        .collect::<Vec<_>>(),
                                ),
                        ),
                )
            }
            if !visible_recents.is_empty() {
                let recent_count = visible_recents.len();
                c = c.child(
                    div()
                        .w(px(420.))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .px_2()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .text_color(secondary)
                                .child("Recent"),
                        )
                        .child(
                            div()
                                .w_full()
                                .bg(glass)
                                .border_1()
                                .border_color(glass_border)
                                .rounded(px(22.))
                                .flex()
                                .flex_col()
                                .children(
                                    visible_recents
                                        .into_iter()
                                        .enumerate()
                                        .map(|(index, r)| {
                                            let label = endpoint_label(&r);
                                            div()
                                                .h(px(48.))
                                                .px_3()
                                                .cursor_pointer()
                                                .hover(|d| d.bg(rgb(0x2a2d32)))
                                                .flex()
                                                .items_center()
                                                .when(index + 1 < recent_count, |d| {
                                                    d.border_b_1().border_color(rgb(0x22262b))
                                                })
                                                .child(div().text_sm().child(label))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.address = r.clone();
                                                        this.start(cx)
                                                    }),
                                                )
                                                .into_element()
                                        })
                                        .collect::<Vec<_>>(),
                                ),
                        ),
                )
            }
            c = c.child(
                div()
                    .w(px(420.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .text_color(secondary)
                            .child("Settings"),
                    )
                    .child(
                        div()
                            .w_full()
                            .bg(glass)
                            .border_1()
                            .border_color(glass_border)
                            .rounded(px(22.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .h(px(56.))
                                    .px_3()
                                    .border_b_1()
                                    .border_color(rgb(0x22262b))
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
                                                    .text_sm()
                                                    .font_weight(FontWeight::BOLD)
                                                    .child("Local sharing"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(secondary)
                                                    .child(self.agent_status.clone()),
                                            ),
                                    )
                                    .child(action_button(
                                        cx,
                                        if self.agent_child.is_some() {
                                            "Stop"
                                        } else {
                                            "Start"
                                        },
                                        "agent",
                                        |this, _, cx| this.toggle_agent(cx),
                                    )),
                            )
                            .child(
                                div()
                                    .h(px(56.))
                                    .px_3()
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
                                                    .text_sm()
                                                    .font_weight(FontWeight::BOLD)
                                                    .child("Controllers"),
                                            )
                                            .child(
                                                div().text_xs().text_color(secondary).child(
                                                    "Test inputs, DualSense triggers & lights",
                                                ),
                                            ),
                                    )
                                    .child(action_button(
                                        cx,
                                        "Open",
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
                    ),
            );
            c = c.child(
                div().w(px(420.)).flex().justify_end().child(
                    div()
                        .id("open-logs")
                        .cursor_pointer()
                        .text_xs()
                        .text_color(secondary)
                        .child("Logs")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.show_logs = true;
                                this.editing = false;
                                cx.notify()
                            }),
                        ),
                ),
            );
            if self.show_logs {
                let log_text = if self.logs.is_empty() {
                    "No log entries yet.".to_string()
                } else {
                    self.logs.join("\n")
                };
                c = c.child(
                    div()
                        .absolute()
                        .top(px(0.))
                        .left(px(0.))
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(520.))
                                .h(px(360.))
                                .bg(glass)
                                .border_1()
                                .border_color(glass_border)
                                .rounded(px(22.))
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
                                                .child("Debug logs"),
                                        )
                                        .child(action_button(
                                            cx,
                                            "Done",
                                            "close-logs",
                                            |this, _, cx| {
                                                this.show_logs = false;
                                                this.editing = true;
                                                cx.notify()
                                            },
                                        )),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .id("logs-scroll")
                                        .overflow_y_scroll()
                                        .rounded(px(14.))
                                        .bg(rgb(0x17191d))
                                        .p_3()
                                        .text_xs()
                                        .text_color(secondary)
                                        .child(log_text),
                                ),
                        ),
                )
            }
            if !self.status.is_empty() {
                c = c.child(
                    div()
                        .absolute()
                        .bottom(px(24.))
                        .left(px(0.))
                        .w_full()
                        .h(px(54.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .px_4()
                                .py_2()
                                .rounded_full()
                                .bg(glass)
                                .border_1()
                                .border_color(glass_border)
                                .text_sm()
                                .child(self.status.clone()),
                        ),
                )
            }
            root.child(c)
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

fn ctrl(t: &str, id: &str) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .px_3()
        .py_1()
        .bg(rgb(0x30343a))
        .rounded_md()
        .cursor_pointer()
        .child(t.to_string())
}
fn progress_step(label: &str, active: bool, complete: bool) -> impl IntoElement {
    let color = if complete {
        rgb(0x3ddb8a)
    } else if active {
        rgb(0x57adff)
    } else {
        rgb(0x626972)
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
                    rgb(0xf2f2f2)
                } else {
                    rgb(0x626972)
                })
                .child(label.to_string()),
        )
}
fn progress_line(complete: bool) -> impl IntoElement {
    div().w(px(16.)).h(px(2.)).mb_4().bg(if complete {
        rgb(0x3ddb8a)
    } else {
        rgb(0x383c42)
    })
}

fn chrome_button(
    cx: &Context<AppView>,
    t: &str,
    id: &str,
    active: bool,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static + Copy,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .size(px(44.))
        .rounded_full()
        .bg(if active { rgb(0x57adff) } else { rgb(0x24262a) })
        .border_1()
        .border_color(if active { rgb(0x57adff) } else { rgb(0x383c42) })
        .hover(|d| d.bg(if active { rgb(0x69baff) } else { rgb(0x2d3035) }))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .text_color(rgb(0xffffff))
        .text_size(px(17.))
        .font_weight(FontWeight::BOLD)
        .child(t.to_string())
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
        .text_color(rgb(0x8f969e))
        .child(t.to_string())
}
fn menu_separator() -> impl IntoElement {
    div().h(px(1.)).mx_3().my_1().bg(rgb(0x41464d))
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
        .hover(|d| d.bg(rgb(0x57adff)))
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
        .hover(|d| d.bg(rgb(0x57adff)))
        .text_sm()
        .child(label.to_string())
        .child(div().text_xs().text_color(rgb(0x9aa1a9)).child(value))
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
        .hover(|d| d.bg(rgb(0x57adff)))
        .text_sm()
        .text_color(rgb(0xff6b62))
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
        .bg(rgb(0x24262a))
        .border_1()
        .border_color(rgb(0x383c42))
        .rounded_full()
        .hover(|d| d.bg(rgb(0x2d3035)))
        .cursor_pointer()
        .text_color(rgb(0xf2f2f2))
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
    fn start(&mut self, cx: &mut Context<Self>) {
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
        self.controllers.close();
        self.store.remember(&self.address);
        self.connecting = true;
        self.status = "Connecting".into();
        let settings = self.store.hosts.get(&ep.key()).cloned().unwrap_or_default();
        let handle = rt().block_on(session::run(ep, self.event_tx.clone(), settings));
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
    fn key_code(key: &str) -> String {
        match key {
            "space" => "Space".into(),
            "enter" => "Enter".into(),
            "tab" => "Tab".into(),
            "backspace" => "Backspace".into(),
            "escape" => "Escape".into(),
            "delete" => "Delete".into(),
            "home" => "Home".into(),
            "end" => "End".into(),
            "left" => "ArrowLeft".into(),
            "right" => "ArrowRight".into(),
            "up" => "ArrowUp".into(),
            "down" => "ArrowDown".into(),
            x if x.len() == 1 => {
                let c = x.chars().next().unwrap();
                if c.is_ascii_alphabetic() {
                    format!("Key{}", c.to_ascii_uppercase())
                } else if c.is_ascii_digit() {
                    format!("Digit{c}")
                } else {
                    format!("Key{}", c.to_ascii_uppercase())
                }
            }
            x => x.into(),
        }
    }
    fn key_name(s: &str) -> &str {
        match s {
            "cmd" | "super" => "Meta",
            "ctrl" => "Control",
            "alt" => "Alt",
            "shift" => "Shift",
            "enter" => "Enter",
            "backspace" => "Backspace",
            "escape" => "Escape",
            "space" => " ",
            "left" => "ArrowLeft",
            "right" => "ArrowRight",
            "up" => "ArrowUp",
            "down" => "ArrowDown",
            x => x,
        }
    }
    fn key(&mut self, e: &KeyDownEvent, down: bool, cx: &mut Context<Self>) {
        if self.more_open && e.keystroke.key == "escape" {
            self.more_open = false;
            cx.notify();
            return;
        }
        if self.session.is_none() {
            if self.show_controllers {
                if e.keystroke.key == "escape" {
                    self.show_controllers = false;
                    self.controllers.close();
                    self.editing = true;
                    cx.notify();
                }
                return;
            }
            if self.editing {
                if e.keystroke.key == "enter" {
                    self.start(cx);
                    return;
                }
                if e.keystroke.key == "backspace" {
                    self.address.pop();
                } else if let Some(c) = &e.keystroke.key_char {
                    self.address.push_str(c)
                }
                cx.notify()
            }
            return;
        }
        let k = e.keystroke.key.clone();
        let key = e
            .keystroke
            .key_char
            .clone()
            .unwrap_or_else(|| Self::key_name(&k).to_string());
        let key = if k == "cmd"
            && self
                .host
                .as_ref()
                .is_some_and(|h| h.platform.as_deref() == Some("windows"))
            && self.store.command_to_control
        {
            "Control".into()
        } else {
            key
        };
        let code = Self::key_code(&k);
        if let Some(b) = encode_key(down, e.is_held, &code, &key) {
            if let Some(s) = &self.session {
                s.send_input(b)
            }
        }
    }
    fn key_up(&mut self, e: &gpui::KeyUpEvent, _: &mut Context<Self>) {
        if self.session.is_some() {
            let k = e.keystroke.key.clone();
            let key = e
                .keystroke
                .key_char
                .clone()
                .unwrap_or_else(|| Self::key_name(&k).to_string());
            let code = Self::key_code(&k);
            if let Some(b) = encode_key(false, false, &code, &key) {
                if let Some(s) = &self.session {
                    s.send_input(b)
                }
            }
        }
    }
    fn normalized(&self, x: f32, y: f32) -> (f64, f64) {
        if self.frame_w <= 0.0 || self.frame_h <= 0.0 || self.view_w <= 0.0 || self.view_h <= 0.0 {
            return (0.5, 0.5);
        }
        let image_ratio = self.frame_w / self.frame_h;
        let view_ratio = self.view_w / self.view_h;
        let (w, h) = if view_ratio > image_ratio {
            (self.view_h * image_ratio, self.view_h)
        } else {
            (self.view_w, self.view_w / image_ratio)
        };
        let ox = (self.view_w - w) / 2.0;
        let oy = (self.view_h - h) / 2.0;
        (
            ((x as f64 - ox) / w).clamp(0.0, 1.0),
            ((y as f64 - oy) / h).clamp(0.0, 1.0),
        )
    }
    fn pointer(&mut self, x: f32, y: f32) {
        self.last_input = Instant::now();
        if let Some(s) = &self.session {
            let (x, y) = self.normalized(x, y);
            s.send_input(encode_pointer_move(x, y))
        }
    }
    fn modifiers_changed(&mut self, e: &ModifiersChangedEvent, _: &mut Context<Self>) {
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
            if let Some(bytes) = encode_key(is, false, code, key) {
                if let Some(session) = &self.session {
                    session.send_input(bytes)
                }
            }
        }
        self.mods = current;
    }
    fn mouse(&mut self, e: &MouseDownEvent, down: bool, b: u8) {
        if let Some(s) = &self.session {
            s.send_input(encode_pointer_button(
                down,
                b,
                self.normalized(e.position.x.into(), e.position.y.into()).0,
                self.normalized(e.position.x.into(), e.position.y.into()).1,
            ))
        }
    }
    fn mouse_up(&mut self, e: &MouseUpEvent, b: u8) {
        if let Some(s) = &self.session {
            s.send_input(encode_pointer_button(
                false,
                b,
                self.normalized(e.position.x.into(), e.position.y.into()).0,
                self.normalized(e.position.x.into(), e.position.y.into()).1,
            ))
        }
    }
    fn wheel(&mut self, e: &ScrollWheelEvent) {
        if let Some(s) = &self.session {
            let d = e.delta.pixel_delta(gpui::px(20.));
            let (x, y) = self.normalized(e.position.x.into(), e.position.y.into());
            s.send_input(encode_wheel(
                x,
                y,
                f64::from(f32::from(d.x)),
                f64::from(f32::from(d.y)),
            ))
        }
    }
    fn controls_click(&mut self, cx: &mut Context<Self>) {
        if self.clipboard_prompt {
            return;
        }
        if let Some(s) = self.session.take() {
            s.disconnect()
        }
        cx.notify()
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
        self.controllers.close();
        if let Some(mut child) = self.agent_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
fn discover_hosts(recents: Vec<String>, tx: async_channel::Sender<Event>) {
    rt().spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap_or_default();
        let mut all = Vec::new();
        for recent in recents {
            let Ok(ep) = Endpoint::parse(&recent, true) else {
                continue;
            };
            let url = format!("{}v1/hosts", ep.base.as_str());
            if let Ok(response) = client.get(url).send().await {
                if let Ok(directory) = response.json::<HostDirectory>().await {
                    all.push(directory.self_host);
                    all.extend(directory.hosts);
                    break;
                }
            }
        }
        all.retain(|h| h.online && !h.url.is_empty());
        all.sort_by(|a, b| a.hostName.cmp(&b.hostName));
        all.dedup_by(|a, b| a.url == b.url);
        let _ = tx.send(Event::Hosts(all)).await;
    });
}
fn main() {
    Application::new().run(|cx: &mut App| {
        rt();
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
                |_, cx| {
                    let (tx, rx) = async_channel::unbounded();
                    let recents = store.recents.clone();
                    discover_hosts(recents, tx.clone());
                    cx.new(|cx| AppView {
                        store,
                        address: addr,
                        editing: true,
                        focus: cx.focus_handle(),
                        session: None,
                        events: rx,
                        event_tx: tx,
                        discovered: vec![],
                        agent_child: None,
                        agent_status: "Off".into(),
                        host: None,
                        #[cfg(target_os = "macos")]
                        frame: None,
                        status: String::new(),
                        stats: String::new(),
                        connecting: false,
                        controls: false,
                        view_w: 1120.0,
                        view_h: 760.0,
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
                        focus_subscription: None,
                        window_active: true,
                        last_input: Instant::now(),
                        controls_touched: Instant::now(),
                        more_open: false,
                        show_logs: false,
                        logs: vec![],
                        show_controllers: false,
                        controllers: controllers_view::ControllersUi::default(),
                    })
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
