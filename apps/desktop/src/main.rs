mod audio;
#[cfg(target_os = "macos")]
mod decoder;
mod gamepad;
mod protocol;
mod session;
use gpui::{
    App, Application, Bounds, Context, FocusHandle, FontWeight, KeyDownEvent,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render,
    ScrollWheelEvent, SharedString, Subscription, Window, WindowBounds, WindowOptions, div,
    prelude::*, px, rgb, size, surface,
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
                Event::Progress(s) => self.status = s.into(),
                Event::Host(h) => {
                    self.host = Some(*h);
                    self.status = "Connected".into();
                    self.connecting = false
                }
                Event::Frame(f) => {
                    self.frame_w = f.0.get_width() as f64;
                    self.frame_h = f.0.get_height() as f64;
                    self.frame = Some(f.0)
                }
                Event::Stats(s) => self.stats = s,
                Event::Log(s) => self.status = s,
                Event::Error(s) => self.status = s,
                Event::Closed {
                    reason: s,
                    reconnecting: false,
                } => {
                    self.status = s;
                    self.session = None;
                    self.frame = None;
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
            let show_controls = self.last_input.elapsed() < std::time::Duration::from_secs(4)
                || self.clipboard_prompt
                || self.frame.is_none();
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
                    cx.listener(|this, e: &MouseDownEvent, _, _| this.mouse(e, true, 0)),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, e: &MouseUpEvent, _, _| this.mouse_up(e, 0)),
                )
                .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, _| this.wheel(e)));
            if let Some(f) = self.frame.clone() {
                area = area.child(surface(f).size_full())
            } else {
                area = area.child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .text_size(px(34.))
                                .font_weight(FontWeight::BOLD)
                                .child("Opening the machine"),
                        )
                        .child(div().text_sm().text_color(rgb(0x8d8d8d)).child(
                            if self.status.is_empty() {
                                "Negotiating media".into()
                            } else {
                                self.status.clone()
                            },
                        )),
                )
            }
            area = area.child(
                div()
                    .absolute()
                    .top(px(14.))
                    .left(px(14.))
                    .px_3()
                    .py_2()
                    .bg(rgb(0x101010))
                    .border_1()
                    .border_color(rgb(0x282828))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(7.)).rounded_md().bg(rgb(0x34d399)))
                    .child(
                        div().text_sm().child(
                            self.host
                                .as_ref()
                                .map(|h| h.hostName.clone())
                                .filter(|n| !n.is_empty())
                                .unwrap_or_else(|| "nanoctl session".into()),
                        ),
                    ),
            );
            if show_controls {
                area = area.child(
                    div()
                        .absolute()
                        .bottom(px(16.))
                        .left(px(0.))
                        .w_full()
                        .h(px(52.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .px_2()
                                .py_2()
                                .bg(rgb(0x101010))
                                .border_1()
                                .border_color(rgb(0x2b2b2b))
                                .rounded_md()
                                .flex()
                                .items_center()
                                .gap_2()
                                .on_mouse_move(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.last_input = Instant::now();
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
                                .child(action_button(cx, "Sound", "sound", |this, _, cx| {
                                    this.toggle_audio(cx)
                                }))
                                .child(action_button(cx, "Output", "output", |this, _, cx| {
                                    this.next_audio_output(cx)
                                }))
                                .child(action_button(cx, "Display", "display", |this, _, cx| {
                                    this.next_display(cx)
                                }))
                                .child(action_button(cx, "Preset", "preset", |this, _, cx| {
                                    this.next_preset(cx)
                                }))
                                .child(action_button(cx, "Stats", "stats", |this, _, cx| {
                                    this.store.show_stats = !this.store.show_stats;
                                    this.store.save();
                                    cx.notify()
                                }))
                                .child(action_button(cx, "Full", "fullscreen", |_, w, cx| {
                                    w.toggle_fullscreen();
                                    cx.notify()
                                }))
                                .child(action_button(cx, "Paste", "paste", |this, _, cx| {
                                    this.paste_host(cx)
                                }))
                                .child(action_button(cx, "End", "disconnect", |this, _, cx| {
                                    if let Some(s) = this.session.take() {
                                        s.disconnect()
                                    }
                                    this.status.clear();
                                    cx.notify()
                                })),
                        ),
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
                                .bg(rgb(0x101010))
                                .border_1()
                                .border_color(rgb(0x303030))
                                .rounded_md()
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
                        .top(px(14.))
                        .right(px(14.))
                        .bg(rgb(0x101010))
                        .border_1()
                        .border_color(rgb(0x282828))
                        .rounded_md()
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
        } else {
            let mut c = div()
                .size_full()
                .relative()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_5()
                .child(
                    div()
                        .absolute()
                        .top(px(24.))
                        .left(px(28.))
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().size(px(8.)).rounded_md().bg(rgb(0xffffff)))
                        .child(div().text_sm().font_weight(FontWeight::BOLD).child("nanoctl")),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .text_size(px(54.))
                                .font_weight(FontWeight::BOLD)
                                .child("Control any machine."),
                        )
                        .child(
                            div()
                                .text_color(rgb(0x9a9a9a))
                                .child("Native remote desktop for your tailnet. Fast video, precise input, no browser shell."),
                        ),
                )
                .child(
                    div()
                        .w(px(620.))
                        .bg(rgb(0x101010))
                        .border_1()
                        .border_color(rgb(0x2a2a2a))
                        .rounded_md()
                        .p_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .px_3()
                                .py_2()
                                .text_color(if self.address.is_empty() {
                                    rgb(0x686868)
                                } else {
                                    rgb(0xf0f0f0)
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
                        .child(
                            div()
                                .id("connect")
                                .px_4()
                                .py_2()
                                .bg(rgb(0xf2f2f2))
                                .rounded_md()
                                .cursor_pointer()
                                .text_color(rgb(0x050505))
                                .font_weight(FontWeight::BOLD)
                                .child(if self.connecting { "Connecting" } else { "Connect" })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.start(cx)),
                                ),
                        ),
                );
            if !self.status.is_empty() {
                c = c.child(
                    div()
                        .text_sm()
                        .text_color(rgb(0x9a9a9a))
                        .child(self.status.clone()),
                )
            }
            if !self.discovered.is_empty() {
                c = c.child(
                    div()
                        .w(px(620.))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x777777))
                                .child("ON YOUR TAILNET"),
                        )
                        .children(
                            self.discovered
                                .clone()
                                .into_iter()
                                .take(3)
                                .map(|h| {
                                    let label =
                                        format!("{}  {}", h.hostName, h.os.unwrap_or_default());
                                    div()
                                        .bg(rgb(0x101010))
                                        .border_1()
                                        .border_color(rgb(0x242424))
                                        .rounded_md()
                                        .px_4()
                                        .py_3()
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(div().text_sm().child(label))
                                        .child(div().text_color(rgb(0x777777)).child("→"))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.address =
                                                    h.url.trim_end_matches('/').to_string();
                                                this.start(cx)
                                            }),
                                        )
                                        .into_element()
                                })
                                .collect::<Vec<_>>(),
                        ),
                )
            }
            if !self.store.recents.is_empty() {
                c = c.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().text_xs().text_color(rgb(0x777777)).child("RECENT"))
                        .children(
                            self.store
                                .recents
                                .clone()
                                .into_iter()
                                .take(3)
                                .map(|r| {
                                    div()
                                        .bg(rgb(0x101010))
                                        .border_1()
                                        .border_color(rgb(0x242424))
                                        .rounded_md()
                                        .px_3()
                                        .py_1()
                                        .cursor_pointer()
                                        .text_sm()
                                        .text_color(rgb(0xbdbdbd))
                                        .child(r.clone())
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
                )
            }
            c = c.child(
                div()
                    .absolute()
                    .bottom(px(24.))
                    .left(px(28.))
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().text_sm().text_color(rgb(0x858585)).child(format!(
                        "Local sharing {}",
                        self.agent_status.to_lowercase()
                    )))
                    .child(action_button(
                        cx,
                        if self.agent_child.is_some() {
                            "Stop sharing"
                        } else {
                            "Start sharing"
                        },
                        "agent",
                        |this, _, cx| this.toggle_agent(cx),
                    )),
            );
            root.child(c)
        }
    }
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
fn action_button(
    cx: &Context<AppView>,
    t: &str,
    id: &str,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static + Copy,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id.to_string()))
        .px_3()
        .py_1()
        .bg(rgb(0x151515))
        .border_1()
        .border_color(rgb(0x2b2b2b))
        .rounded_md()
        .cursor_pointer()
        .text_color(rgb(0xe8e8e8))
        .child(t.to_string())
        .on_mouse_move(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.last_input = Instant::now();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, w, cx| {
                cx.stop_propagation();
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
        if self.session.is_none() {
            if self.editing {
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
                        frame: None,
                        status: String::new(),
                        stats: String::new(),
                        connecting: false,
                        controls: true,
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
