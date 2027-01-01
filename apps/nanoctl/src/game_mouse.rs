//! Orders raw game mouse events against the input the window toolkit still handles.
//!
//! On Windows a dedicated thread receives raw mouse input, so a slow UI frame
//! cannot delay motion or clicks. Keys and the wheel stay on the UI thread. A
//! click that follows one of them waits until the UI has sent it, and motion
//! never overtakes a waiting click.

use crate::{
    pointer_lock::{DeltaAccumulator, split_i16_deltas},
    protocol::{encode_pointer_button_relative_array, encode_pointer_relative_array},
    session::SessionHandle,
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

pub(crate) trait GameMouseSink: Send {
    fn motion(&mut self, dx: i32, dy: i32);
    fn button(&mut self, button: u8, down: bool);
}

/// Sends through the session's normal input path.
pub(crate) struct SessionSink {
    pub(crate) deltas: Arc<DeltaAccumulator>,
    pub(crate) session: Option<SessionHandle>,
}

impl GameMouseSink for SessionSink {
    fn motion(&mut self, dx: i32, dy: i32) {
        self.deltas.add_int(dx, dy);
    }

    fn button(&mut self, button: u8, down: bool) {
        let Some(session) = &self.session else {
            return;
        };
        // Without direct UDP, motion waits for the relay. Send what it has not
        // taken yet before the click.
        let (dx, dy) = self.deltas.drain();
        for (dx, dy) in split_i16_deltas(dx, dy) {
            if let Some(bytes) = encode_pointer_relative_array(dx, dy) {
                session.send_input_slice(&bytes);
            }
        }
        session.send_input_slice(&encode_pointer_button_relative_array(down, button));
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Event {
    Motion { dx: i32, dy: i32 },
    Button { button: u8, down: bool },
}

struct Pending {
    event: Event,
    /// Time of the UI event that has to be sent first.
    after: Option<u32>,
}

struct State<S> {
    sink: S,
    /// Buttons the host has been told are down, or will be.
    held: [bool; 5],
    pending: VecDeque<Pending>,
    /// Newest key or wheel event the UI has not handled yet.
    ui_event: Option<u32>,
    /// Newest time up to which the UI has handled its input.
    ui_handled: Option<u32>,
    /// Clicks sent before the UI saw its own copy, by button and direction.
    ahead: [[u32; 2]; 5],
}

pub(crate) struct GameMouse<S = SessionSink>(Mutex<State<S>>);

/// Message times are a wrapping millisecond clock.
fn reached(now: u32, target: u32) -> bool {
    now.wrapping_sub(target) as i32 >= 0
}

impl<S: GameMouseSink> GameMouse<S> {
    pub(crate) fn new(sink: S) -> Self {
        Self(Mutex::new(State {
            sink,
            held: [false; 5],
            pending: VecDeque::new(),
            ui_event: None,
            ui_handled: None,
            ahead: [[0; 2]; 5],
        }))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State<S>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Input thread: a key changed or the wheel turned. The UI will send it.
    pub(crate) fn ui_event_queued(&self, time: u32) {
        let mut state = self.state();
        if state.ui_handled.is_none_or(|done| !reached(done, time)) {
            state.ui_event = Some(time);
        }
    }

    /// Input thread: relative motion while the stream window has focus.
    pub(crate) fn motion(&self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        let mut state = self.state();
        match state.pending.back_mut() {
            None => state.sink.motion(dx, dy),
            Some(Pending {
                event: Event::Motion { dx: x, dy: y },
                ..
            }) => {
                *x = x.saturating_add(dx);
                *y = y.saturating_add(dy);
            }
            Some(_) => state.pending.push_back(Pending {
                event: Event::Motion { dx, dy },
                after: None,
            }),
        }
    }

    /// Input thread: a button changed. A press needs focus. A release only
    /// needs a press that was forwarded, so losing focus cannot hold a button.
    pub(crate) fn button(&self, button: u8, down: bool, focused: bool) {
        let mut state = self.state();
        let index = usize::from(button);
        if down && !focused || !down && !state.held[index] {
            return;
        }
        state.held[index] = down;
        if state.pending.is_empty() && state.ui_event.is_none() {
            state.ahead[index][usize::from(down)] += 1;
            state.sink.button(button, down);
        } else {
            let after = state.ui_event;
            state.pending.push_back(Pending {
                event: Event::Button { button, down },
                after,
            });
        }
    }

    /// Buttons that may be down on the host once the input thread has stopped.
    /// A waiting release was never sent, so its button still counts.
    pub(crate) fn down_on_host(&self) -> [bool; 5] {
        let state = self.state();
        let mut down = state.held;
        for next in &state.pending {
            if let Event::Button {
                button,
                down: false,
            } = next.event
            {
                down[usize::from(button)] = true;
            }
        }
        down
    }

    /// Keep the queue check and the drain together. The input thread must not
    /// queue a new key between those two operations.
    pub(crate) fn ui_frame(&self, drained_at: impl FnOnce() -> Option<u32>) -> bool {
        let mut state = self.state();
        let Some(time) = drained_at() else {
            return false;
        };
        state.ui_handled(time, true);
        true
    }

    /// UI thread: handled input up to `time`. `drained` means that no key or
    /// button is left in its queue. Otherwise input with the same time may be.
    pub(crate) fn ui_handled(&self, time: u32, drained: bool) {
        self.state().ui_handled(time, drained);
    }

    /// UI thread: reached its own copy of a click, so it has sent everything
    /// that came before this click.
    pub(crate) fn ui_reached_click(&self, button: u8, down: bool) {
        let mut state = self.state();
        let ahead = &mut state.ahead[usize::from(button)][usize::from(down)];
        if *ahead > 0 {
            *ahead -= 1;
            return;
        }
        let click = Event::Button { button, down };
        if let Some(index) = state.pending.iter().position(|next| next.event == click) {
            for _ in 0..=index {
                state.send_next();
            }
        }
    }
}

impl<S: GameMouseSink> State<S> {
    fn ui_handled(&mut self, time: u32, drained: bool) {
        let done = if drained { time } else { time.wrapping_sub(1) };
        // Even after a drain, a later key can have the same timestamp.
        // Only events already in this queue are known to be handled through `time`.
        self.ui_handled = Some(time.wrapping_sub(1));
        if self.ui_event.is_some_and(|event| reached(done, event)) {
            self.ui_event = None;
        }
        if drained {
            self.ahead = [[0; 2]; 5];
        }
        while self
            .pending
            .front()
            .is_some_and(|next| next.after.is_none_or(|event| reached(done, event)))
        {
            self.send_next();
        }
    }

    fn send_next(&mut self) {
        match self.pending.pop_front().map(|next| next.event) {
            Some(Event::Motion { dx, dy }) => self.sink.motion(dx, dy),
            Some(Event::Button { button, down }) => self.sink.button(button, down),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Command, DirectUdpSlot};
    use std::{
        sync::{atomic::AtomicBool, mpsc},
        time::{Duration, Instant},
    };

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<Event>>>);

    impl Log {
        fn take(&self) -> Vec<Event> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    impl GameMouseSink for Log {
        fn motion(&mut self, dx: i32, dy: i32) {
            self.0.lock().unwrap().push(Event::Motion { dx, dy });
        }
        fn button(&mut self, button: u8, down: bool) {
            self.0.lock().unwrap().push(Event::Button { button, down });
        }
    }

    fn setup() -> (GameMouse<Log>, Log) {
        let log = Log::default();
        (GameMouse::new(log.clone()), log)
    }

    const fn motion(dx: i32, dy: i32) -> Event {
        Event::Motion { dx, dy }
    }

    const fn button(button: u8, down: bool) -> Event {
        Event::Button { button, down }
    }

    #[test]
    fn motion_and_clicks_are_sent_in_order_without_the_ui() {
        let (mouse, log) = setup();
        mouse.motion(3, -2);
        mouse.button(0, true, true);
        mouse.motion(1, 1);
        mouse.button(0, false, true);
        assert_eq!(
            log.take(),
            [
                motion(3, -2),
                button(0, true),
                motion(1, 1),
                button(0, false)
            ]
        );
    }

    #[test]
    fn a_click_waits_for_an_earlier_key_and_motion_stays_behind_it() {
        let (mouse, log) = setup();
        mouse.ui_event_queued(100);
        // Motion never waited for keys, so it may still pass one.
        mouse.motion(1, 0);
        mouse.button(0, true, true);
        mouse.motion(2, 0);
        mouse.motion(3, 0);
        mouse.button(0, false, true);
        assert_eq!(log.take(), [motion(1, 0)]);
        mouse.ui_handled(90, false);
        assert!(log.take().is_empty());
        mouse.ui_handled(100, true);
        assert_eq!(
            log.take(),
            [button(0, true), motion(5, 0), button(0, false)]
        );
        mouse.button(1, true, true);
        assert_eq!(log.take(), [button(1, true)]);
    }

    #[test]
    fn a_click_between_two_keys_with_the_same_time_keeps_its_place() {
        let (mouse, log) = setup();
        // This click reached the host first. The UI still has a copy queued.
        mouse.button(0, true, true);
        mouse.button(0, false, true);
        mouse.ui_event_queued(100);
        mouse.button(0, true, true);
        mouse.ui_event_queued(100);
        assert_eq!(log.take(), [button(0, true), button(0, false)]);
        mouse.ui_reached_click(0, true);
        mouse.ui_reached_click(0, false);
        // The UI sends the first key. The second one has the same time.
        mouse.ui_handled(100, false);
        assert!(log.take().is_empty());
        mouse.ui_reached_click(0, true);
        assert_eq!(log.take(), [button(0, true)]);
        // The second key is still queued, so the release waits for it.
        mouse.button(0, false, true);
        assert!(log.take().is_empty());
        mouse.ui_handled(100, true);
        assert_eq!(log.take(), [button(0, false)]);
    }

    #[test]
    fn a_key_the_ui_already_handled_does_not_hold_clicks() {
        let (mouse, log) = setup();
        assert!(mouse.ui_frame(|| Some(100)));
        mouse.ui_event_queued(99);
        mouse.button(2, true, true);
        assert_eq!(log.take(), [button(2, true)]);

        // A new key may arrive in the same clock tick as the previous drain.
        mouse.ui_event_queued(100);
        mouse.button(2, false, true);
        assert!(log.take().is_empty());
        assert!(mouse.ui_frame(|| Some(100)));
        assert_eq!(log.take(), [button(2, false)]);
    }

    #[test]
    fn message_time_wraps() {
        let (mouse, log) = setup();
        mouse.ui_handled(u32::MAX - 5, true);
        mouse.ui_event_queued(3);
        mouse.button(0, true, true);
        assert!(log.take().is_empty());
        mouse.ui_handled(3, true);
        assert_eq!(log.take(), [button(0, true)]);
    }

    #[test]
    fn losing_focus_blocks_presses_but_not_the_release_of_a_held_button() {
        let (mouse, log) = setup();
        mouse.button(0, false, true);
        mouse.button(1, true, false);
        mouse.button(1, false, false);
        assert!(log.take().is_empty());
        mouse.button(0, true, true);
        mouse.button(0, false, false);
        mouse.button(0, false, false);
        assert_eq!(log.take(), [button(0, true), button(0, false)]);
    }

    #[test]
    fn unlocking_reports_buttons_the_host_still_has_down() {
        let (mouse, _) = setup();
        mouse.button(0, true, true);
        mouse.button(1, true, true);
        mouse.button(1, false, true);
        mouse.button(2, true, true);
        // This release waits for a key, so the host has not seen it.
        mouse.ui_event_queued(100);
        mouse.button(2, false, true);
        assert_eq!(mouse.down_on_host(), [true, false, true, false, false]);
    }

    fn session(capacity: usize) -> (SessionHandle, async_channel::Receiver<Command>) {
        let (commands, receiver) = async_channel::bounded(capacity);
        (
            SessionHandle {
                session_id: 1,
                commands,
                wants: Arc::new(AtomicBool::new(true)),
                direct_udp: DirectUdpSlot::default(),
            },
            receiver,
        )
    }

    #[test]
    fn queued_motion_is_sent_before_a_click_without_direct_udp() {
        let (session, receiver) = session(8);
        let deltas = Arc::new(DeltaAccumulator::default());
        let mouse = GameMouse::new(SessionSink {
            deltas,
            session: Some(session),
        });
        mouse.motion(6, -4);
        mouse.button(0, true, true);
        let sent: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|command| match command {
                Command::Input(bytes) => bytes,
                _ => panic!("expected plain input"),
            })
            .collect();
        assert_eq!(
            sent,
            [
                encode_pointer_relative_array(6, -4).unwrap().to_vec(),
                encode_pointer_button_relative_array(true, 0).to_vec()
            ]
        );
    }

    /// Simulates a 1000 Hz mouse during 50 ms UI frames. The UI thread handles
    /// its queue only between frames, like the toolkit. "Before" sends mouse events
    /// from that queue. "After" sends them from the input thread and leaves
    /// keys on the UI. Both use the real session code and a loopback socket.
    #[test]
    #[ignore = "simulation: run with --ignored --nocapture"]
    fn simulate_input_delay_during_slow_ui_frames() {
        const FRAME: Duration = Duration::from_millis(50);
        const EVENTS: usize = 1_000;
        #[derive(Clone, Copy)]
        enum Ui {
            Motion,
            Click(bool),
            Key(u32),
        }
        for (name, input_thread, with_keys) in [
            ("before", false, false),
            ("after", true, false),
            ("after, key change every 100 ms", true, true),
        ] {
            let host = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            host.set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let address = host.local_addr().unwrap();
            let client = crate::rt().block_on(async {
                let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
                socket.connect(address).await.unwrap();
                Arc::new(socket)
            });
            let (session, _commands) = session(4096);
            let slot = session.direct_udp_slot();
            let _guard = slot.install_for_test(client, 7);
            let deltas = Arc::new(DeltaAccumulator::default());
            deltas.set_direct_udp(Some(slot));
            let mouse = Arc::new(GameMouse::new(SessionSink {
                deltas,
                session: Some(session),
            }));
            let (queue, ui) = mpsc::channel::<Ui>();
            let ui_mouse = mouse.clone();
            let ui_thread = std::thread::spawn(move || {
                let mut handled = 0;
                loop {
                    std::thread::sleep(FRAME);
                    loop {
                        match ui.try_recv() {
                            Ok(Ui::Motion) => ui_mouse.motion(1, 0),
                            Ok(Ui::Click(down)) if input_thread => {
                                ui_mouse.ui_reached_click(0, down)
                            }
                            Ok(Ui::Click(down)) => ui_mouse.button(0, down, true),
                            Ok(Ui::Key(time)) => {
                                handled = time;
                                ui_mouse.ui_handled(time, false);
                            }
                            Err(mpsc::TryRecvError::Empty) => {
                                ui_mouse.ui_handled(handled, true);
                                break;
                            }
                            Err(mpsc::TryRecvError::Disconnected) => return,
                        }
                    }
                }
            });
            let receiver = std::thread::spawn(move || {
                let mut arrivals = Vec::new();
                let mut packet = [0u8; 64];
                while let Ok(len) = host.recv(&mut packet) {
                    arrivals.push((packet[10] == 20, Instant::now(), len));
                }
                arrivals
            });
            let started = Instant::now();
            let (mut moves, mut clicks) = (Vec::new(), Vec::new());
            for index in 0..EVENTS {
                let due = started + Duration::from_millis(index as u64);
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                let time = index as u32;
                if with_keys && index % 100 == 7 {
                    mouse.ui_event_queued(time);
                    queue.send(Ui::Key(time)).unwrap();
                }
                let now = Instant::now();
                if index % 20 == 10 {
                    let down = index % 40 == 10;
                    clicks.push(now);
                    if input_thread {
                        mouse.button(0, down, true);
                    }
                    queue.send(Ui::Click(down)).unwrap();
                } else {
                    moves.push(now);
                    if input_thread {
                        mouse.motion(1, 0);
                    } else {
                        queue.send(Ui::Motion).unwrap();
                    }
                }
            }
            drop(queue);
            ui_thread.join().unwrap();
            let arrivals = receiver.join().unwrap();
            let report = |kind: &str, sent: &[Instant], is_click: bool| {
                let got: Vec<_> = arrivals.iter().filter(|a| a.0 == is_click).collect();
                // Motion behind a waiting click is merged, so match by index
                // only when every event has its own packet.
                if got.len() != sent.len() {
                    println!(
                        "{name}: {kind}: {} packets for {} events",
                        got.len(),
                        sent.len()
                    );
                    return;
                }
                let mut ms: Vec<f64> = sent
                    .iter()
                    .zip(got)
                    .map(|(sent, got)| (got.1 - *sent).as_secs_f64() * 1_000.0)
                    .collect();
                ms.sort_by(f64::total_cmp);
                let at = |p: f64| ms[((ms.len() - 1) as f64 * p) as usize];
                println!(
                    "{name}: {kind}: p50={:.3} ms p95={:.3} ms max={:.3} ms n={}",
                    at(0.5),
                    at(0.95),
                    at(1.0),
                    ms.len()
                );
            };
            report("motion", &moves, false);
            report("clicks", &clicks, true);
        }
    }
}
