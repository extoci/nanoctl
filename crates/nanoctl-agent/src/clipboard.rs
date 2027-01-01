#[cfg(feature = "media")]
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::Duration;

use tokio::sync::watch;

#[cfg(feature = "media")]
use crate::clipboard_image::{self, Image};

#[cfg(feature = "media")]
enum Set {
    Text(String),
    /// Answers once the picture can be pasted.
    Image(Image, tokio::sync::oneshot::Sender<bool>),
}

#[cfg(feature = "media")]
#[derive(Clone)]
pub struct Backend {
    sets: mpsc::SyncSender<Set>,
    pub changes: watch::Receiver<Option<String>>,
    current: watch::Receiver<Option<String>>,
}

#[cfg(feature = "media")]
pub fn backend() -> Option<Backend> {
    static BACKEND: OnceLock<Option<Backend>> = OnceLock::new();
    BACKEND.get_or_init(start).clone()
}

pub fn parse(bytes: &[u8]) -> Option<String> {
    if bytes.len() >= crate::session_input::MAX_CONTROL_MESSAGE_BYTES
        || !matches!(
            bytes.first().copied(),
            Some(b'{' | b' ' | b'\t' | b'\r' | b'\n')
        )
    {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    (value.get("type")?.as_str()? == "clipboard")
        .then(|| value.get("text")?.as_str().map(str::to_owned))?
}

pub fn encode(text: &str) -> Option<String> {
    let message = serde_json::json!({"type":"clipboard", "text":text}).to_string();
    (message.len() < crate::session_input::MAX_CONTROL_MESSAGE_BYTES).then_some(message)
}

#[derive(Default)]
struct State {
    last: Option<String>,
}

impl State {
    fn changed(&mut self, text: String, current: &watch::Sender<Option<String>>) -> Option<String> {
        if self.last.as_ref() == Some(&text) {
            return None;
        }
        self.last = Some(text.clone());
        let message = encode(&text);
        if message.is_none() {
            tracing::warn!("skipping oversized host clipboard text");
        }
        current.send_replace(message.clone());
        message
    }
}

#[cfg(feature = "media")]
impl Backend {
    pub fn current(&self) -> Option<String> {
        self.current.borrow().clone()
    }

    pub fn set(&self, text: String) {
        let _ = self.sets.try_send(Set::Text(text));
    }

    pub async fn set_image(&self, image: Image) -> bool {
        let (done, result) = tokio::sync::oneshot::channel();
        self.sets.try_send(Set::Image(image, done)).is_ok() && result.await.unwrap_or(false)
    }
}

#[cfg(feature = "media")]
const SET_RETRY_ATTEMPTS: usize = 5;
#[cfg(feature = "media")]
const SET_RETRY_DELAY: Duration = Duration::from_millis(20);

fn set_text_with_retry<E>(
    mut write: impl FnMut(&str) -> Result<(), E>,
    text: &str,
    max_attempts: usize,
    delay: Duration,
) -> bool {
    for attempt in 0..max_attempts.max(1) {
        if write(text).is_ok() {
            return true;
        }
        if attempt + 1 < max_attempts && !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
    false
}

fn drain_latest<T>(first: T, receiver: &mpsc::Receiver<T>) -> T {
    let mut latest = first;
    while let Ok(next) = receiver.try_recv() {
        latest = next;
    }
    latest
}

#[cfg(feature = "media")]
fn start() -> Option<Backend> {
    let (sets, requests) = mpsc::sync_channel::<Set>(16);
    let (changes, receiver) = watch::channel(None);
    let (current, snapshot) = watch::channel(None);
    let (ready, opened) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            let Ok(mut clipboard) = arboard::Clipboard::new() else {
                let _ = ready.send(false);
                return;
            };
            let mut state = State::default();
            if let Ok(text) = clipboard.get_text() {
                changes.send_replace(state.changed(text, &current));
            }
            let _ = ready.send(true);
            let images = crate::labs::active().contains(crate::labs::CLIPBOARD);
            let mut seen = clipboard_image::changes();
            loop {
                match requests.recv_timeout(Duration::from_millis(350)) {
                    Ok(first) => match drain_latest(first, &requests) {
                        Set::Image(image, done) => {
                            let set = image.write(&mut clipboard).is_ok();
                            let _ = done.send(set);
                            if set {
                                // The viewer has it. Offer it under the id the viewer knows.
                                clipboard_image::offer(image.pack().ok());
                                seen = clipboard_image::changes();
                                state.last = None;
                                current.send_replace(None);
                                changes.send_replace(None);
                            }
                        }
                        Set::Text(text) => {
                            if set_text_with_retry(
                                |value| clipboard.set_text(value.to_owned()),
                                &text,
                                SET_RETRY_ATTEMPTS,
                                SET_RETRY_DELAY,
                            ) {
                                current.send_replace(encode(&text));
                                state.last = Some(text);
                                clipboard_image::offer(None);
                                changes.send_replace(None);
                            }
                        }
                    },
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if let Ok(text) = clipboard.get_text() {
                    if let Some(message) = state.changed(text, &current) {
                        clipboard_image::offer(None);
                        changes.send_replace(Some(message));
                    }
                } else if images
                    // One receiver stays with the backend. The others are viewers.
                    && changes.receiver_count() > 1
                    && clipboard_image::changes() != seen
                {
                    seen = clipboard_image::changes();
                    let copied = Image::read(&mut clipboard).and_then(|image| image.pack().ok());
                    if let Some(image) = &copied {
                        // Text copied before this picture is new again when it comes back.
                        state.last = None;
                        let message = clipboard_image::announce(&image.id);
                        current.send_replace(Some(message.clone()));
                        changes.send_replace(Some(message));
                    }
                    clipboard_image::offer(copied);
                }
            }
        })
        .ok()?;
    opened.recv().ok()?.then_some(Backend {
        sets,
        changes: receiver,
        current: snapshot,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_and_limits() {
        for text in ["", "hello", "\"\n🦀"] {
            assert_eq!(
                parse(encode(text).unwrap().as_bytes()).as_deref(),
                Some(text)
            );
        }
        for invalid in [
            r#"{"type":"clipboard","text":3}"#,
            "null",
            "bad",
            r#"{"type":"key","text":"a"}"#,
        ] {
            assert!(parse(invalid.as_bytes()).is_none());
        }
        assert!(encode(&"\n".repeat(65536)).is_none());
        assert!(parse(&vec![b' '; 65536]).is_none());
    }

    #[test]
    fn oversized_host_text_clears_current_snapshot() {
        let mut state = State::default();
        let (current, mut snapshot) = watch::channel(None);
        let (changes, mut updates) = watch::channel(None);
        let mut poll = |text| {
            if let Some(message) = state.changed(text, &current) {
                changes.send_replace(Some(message));
            }
        };
        poll("host".into());
        assert_eq!(
            parse(snapshot.borrow_and_update().as_ref().unwrap().as_bytes()).as_deref(),
            Some("host")
        );
        updates.borrow_and_update();
        let oversized = "x".repeat(crate::session_input::MAX_CONTROL_MESSAGE_BYTES);
        poll(oversized.clone());
        assert!(snapshot.borrow_and_update().is_none());
        assert!(!updates.has_changed().unwrap());
        poll(oversized.clone());
        assert!(!snapshot.has_changed().unwrap());
        assert!(!updates.has_changed().unwrap());
        assert_eq!(state.last.as_ref(), Some(&oversized));
    }

    #[test]
    fn suppresses_repeated_and_viewer_text() {
        let mut state = State::default();
        let (current, _snapshot) = watch::channel(None);
        assert!(state.changed("host".into(), &current).is_some());
        assert!(state.changed("host".into(), &current).is_none());
        state.last = Some("viewer".into());
        assert!(state.changed("viewer".into(), &current).is_none());
        assert!(state.changed(String::new(), &current).is_some());
    }

    #[test]
    fn retries_transient_clipboard_write_failures() {
        let mut attempts = 0;
        let ok = set_text_with_retry(
            |_| {
                attempts += 1;
                if attempts < 3 { Err(()) } else { Ok(()) }
            },
            "hello",
            5,
            Duration::ZERO,
        );
        assert!(ok);
        assert_eq!(attempts, 3);

        let mut failed_attempts = 0;
        let failed = set_text_with_retry(
            |_| {
                failed_attempts += 1;
                Err::<(), ()>(())
            },
            "hello",
            3,
            Duration::ZERO,
        );
        assert!(!failed);
        assert_eq!(failed_attempts, 3);
    }

    #[test]
    fn coalesces_queued_clipboard_requests_to_latest() {
        let (tx, rx) = mpsc::sync_channel::<String>(4);
        tx.send("first".into()).unwrap();
        tx.send("second".into()).unwrap();
        tx.send("latest".into()).unwrap();
        let first = rx.recv().unwrap();
        assert_eq!(drain_latest(first, &rx), "latest");
    }

    #[cfg(feature = "media")]
    #[test]
    #[ignore = "requires a desktop clipboard; DISPLAY=:0 cargo test --features media manual_x_clipboard -- --ignored --nocapture"]
    fn manual_x_clipboard() {
        let mut clipboard = arboard::Clipboard::new().unwrap();
        let previous = clipboard.get_text().ok();
        let text = format!("nanoctl clipboard check {}", std::process::id());
        clipboard.set_text(text.clone()).unwrap();
        assert_eq!(clipboard.get_text().unwrap(), text);
        println!("arboard X clipboard text write/read succeeded");
        if let Some(previous) = previous {
            clipboard.set_text(previous).unwrap();
        }
    }
}
