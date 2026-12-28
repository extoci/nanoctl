//! Mac-only experiment. Compile the shipping session sources unchanged so the
//! transport, codec negotiation and decoder match the GPUI baseline.
use core_foundation::base::TCFType;
use rune::{NativeSurface, Waker, native_surface::macos::PixelBuffer};
use std::sync::{Arc, Mutex, OnceLock};

use crate::{
    protocol::{Endpoint, HostSettings},
    session::{self, AppEvent, Event, SessionHandle},
};

pub(crate) fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Runtime::new().unwrap())
}

pub struct Stream {
    pub surface: NativeSurface,
    pub status: String,
    updates: async_channel::Receiver<String>,
    handle: Option<SessionHandle>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(handle) = &self.handle {
            handle.disconnect();
        }
    }
}

impl Stream {
    pub fn connect(address: &str, wake: Waker) -> Self {
        let surface = NativeSurface::new();
        let (tx, updates) = async_channel::unbounded();
        let endpoint = match Endpoint::parse(address, false) {
            Ok(ep) => ep,
            Err(e) => {
                return Self {
                    surface,
                    status: e.to_string(),
                    updates,
                    handle: None,
                };
            }
        };
        surface.set_waker(wake.clone());
        let samples = Mutex::new(Vec::with_capacity(300));
        surface.set_observer(Arc::new(move |frame| {
            if let Some(end) = frame.completed_at {
                let mut times = samples.lock().unwrap();
                times.push(
                    end.saturating_duration_since(frame.submitted_at)
                        .as_micros(),
                );
                if times.len() == 300 {
                    times.sort_unstable();
                    eprintln!(
                        "Rune submit to GPU completion (300 frames) p50 {} µs, p95 {} µs",
                        times[149], times[284]
                    );
                    times.clear();
                }
            }
        }));
        let (events, rx) = async_channel::bounded(32);
        let settings = HostSettings {
            clipboard: Some(false),
            ..Default::default()
        };
        let handle = rt().block_on(session::run(endpoint, events, settings));
        let target = surface.clone();
        rt().spawn(async move {
            let mut id = 0;
            let mut showing = false;
            while let Ok(event) = rx.recv().await {
                let AppEvent::Session { event, .. } = event else {
                    continue;
                };
                let status = match event {
                    Event::Frame { frame, .. } => {
                        id += 1;
                        // SAFETY: VideoToolbox has finished decoding. SendFrame owns
                        // this immutable buffer until Rune takes its own retain.
                        let buffer =
                            unsafe { PixelBuffer::from_raw(frame.0.as_concrete_TypeRef().cast()) };
                        if let Err(e) = buffer.and_then(|b| target.push(b, id)) {
                            let _ = tx.try_send(e);
                            wake();
                            break;
                        }
                        if showing {
                            continue;
                        }
                        showing = true;
                        String::new()
                    }
                    Event::Closed { reason, .. } => {
                        showing = false;
                        target.clear();
                        reason
                    }
                    Event::Progress(msg) if !showing => msg.into(),
                    Event::Stats(stats) => {
                        eprintln!(
                            "{} fps, {} kbps, RTT {:?} ms",
                            stats.fps, stats.bitrate_kbps, stats.rtt_ms
                        );
                        continue;
                    }
                    _ => continue,
                };
                if tx.try_send(status).is_err() {
                    break;
                }
                wake();
            }
        });
        Self {
            surface,
            status: "Connecting…".into(),
            updates,
            handle: Some(handle),
        }
    }

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(status) = self.updates.try_recv() {
            self.status = status;
            changed = true;
        }
        changed
    }
}
