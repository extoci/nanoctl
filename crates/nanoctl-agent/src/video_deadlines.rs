//! Short Windows video pacing waits. A dedicated sleeper keeps Tokio free for
//! input and audio. A wake only prompts the sender to check its credit again.
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub(super) struct Deadlines {
    requests: mpsc::SyncSender<Instant>,
    completed: watch::Receiver<Instant>,
}

impl Deadlines {
    pub(super) fn start() -> Option<Self> {
        let (requests, queue) = mpsc::sync_channel::<Instant>(1);
        let (wake, completed) = watch::channel(Instant::now());
        std::thread::Builder::new()
            .name("nanoctl-video-timer".into())
            .spawn(move || {
                while let Ok(deadline) = queue.recv() {
                    // Rust uses high-resolution waitable timers on modern Windows.
                    let left = deadline.saturating_duration_since(Instant::now());
                    if !left.is_zero() {
                        std::thread::sleep(left);
                    }
                    if wake.send(Instant::now()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| tracing::warn!(%error, "video timer unavailable"))
            .ok()?;
        Some(Self {
            requests,
            completed,
        })
    }

    pub(super) async fn sleep(&self, deadline: Instant) -> bool {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let fallback = tokio::time::sleep(remaining);
        tokio::pin!(fallback);
        if remaining <= Duration::from_millis(2) && self.requests.try_send(deadline).is_ok() {
            // A cancelled wait can finish during a later one. Only accept a
            // timestamp that also covers this deadline. Never queue behind a
            // slow worker when the normal runtime timer fires first.
            let mut completed = self.completed.clone();
            tokio::select! {
                Ok(_) = completed.wait_for(|at| *at >= deadline) => return true,
                _ = &mut fallback => return false,
            }
        }
        fallback.await;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stale_wake_and_worker_exit_leave_the_runtime_deadline_in_charge() {
        let (requests, queue) = mpsc::sync_channel(1);
        let (wake, completed) = watch::channel(Instant::now());
        let timer = Deadlines { requests, completed };
        let deadline = Instant::now() + Duration::from_millis(2);
        let stale = async {
            tokio::task::yield_now().await;
            wake.send(deadline - Duration::from_micros(1)).unwrap();
            drop(wake);
        };
        let (precise, ()) = tokio::join!(timer.sleep(deadline), stale);
        assert!(!precise);
        assert!(Instant::now() >= deadline);
        drop(queue);
        let next = Instant::now() + Duration::from_millis(1);
        assert!(!timer.sleep(next).await);
        assert!(Instant::now() >= next);
    }
}
