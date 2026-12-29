use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};

static ADMISSION: OnceLock<Arc<AtomicBool>> = OnceLock::new();

enum State<T> {
    Waiting(Box<dyn FnOnce() -> Option<T> + Send>),
    Running(Receiver<Option<T>>),
    Complete,
}

/// A pending constructor owns no thread until shared admission is available.
pub(crate) struct AudioStartup<T> {
    state: State<T>,
    admission: Arc<AtomicBool>,
}

struct Permit(Arc<AtomicBool>);

impl Permit {
    fn acquire(admission: &Arc<AtomicBool>) -> Option<Self> {
        admission
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(admission.clone()))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl<T: Send + 'static> AudioStartup<T> {
    pub(crate) fn new(start: impl FnOnce() -> Option<T> + Send + 'static) -> Self {
        let admission = ADMISSION.get_or_init(|| Arc::new(AtomicBool::new(false)));
        Self::with_admission(admission.clone(), start)
    }

    fn with_admission(
        admission: Arc<AtomicBool>,
        start: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Self {
        Self {
            state: State::Waiting(Box::new(start)),
            admission,
        }
    }

    /// None means pending; Some(None) means startup failed.
    pub(crate) fn poll(&mut self) -> Option<Option<T>> {
        if matches!(self.state, State::Waiting(_)) {
            let permit = Permit::acquire(&self.admission)?;
            let State::Waiting(start) = std::mem::replace(&mut self.state, State::Complete) else {
                unreachable!();
            };
            // A rendezvous keeps an unclaimed player on its owner thread.
            let (sender, receiver) = mpsc::sync_channel(0);
            let spawned = std::thread::Builder::new()
                .name("audio-output-start".to_owned())
                .spawn(move || {
                    let _permit = permit;
                    // Dropping a failed send disposes of a stale native player
                    // before admission is released, on this worker thread.
                    drop(sender.send(start()));
                });
            if spawned.is_err() {
                return Some(None);
            }
            self.state = State::Running(receiver);
        }

        let State::Running(receiver) = &mut self.state else {
            return None;
        };
        let result = match receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Disconnected) => Some(None),
            Err(TryRecvError::Empty) => None,
        };
        if result.is_some() {
            self.state = State::Complete;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        thread,
        time::{Duration, Instant},
    };

    struct ReleaseOnDrop(Option<mpsc::Sender<()>>);

    impl ReleaseOnDrop {
        fn release(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.release();
        }
    }

    fn finish<T: Send + 'static>(startup: &mut AudioStartup<T>) -> Option<T> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(result) = startup.poll() {
                return result;
            }
            assert!(Instant::now() < deadline, "audio startup did not complete");
            thread::yield_now();
        }
    }

    struct HeldPlayer {
        owner: thread::ThreadId,
        disposing: mpsc::Sender<(thread::ThreadId, thread::ThreadId)>,
        release: Receiver<()>,
    }

    impl Drop for HeldPlayer {
        fn drop(&mut self) {
            let _ = self.disposing.send((self.owner, thread::current().id()));
            let _ = self.release.recv();
        }
    }

    #[test]
    fn cancellation_keeps_admission_through_late_player_disposal() {
        let admission = Arc::new(AtomicBool::new(false));
        let (entered, started) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let mut release = ReleaseOnDrop(Some(release));
        let (disposing, disposal_started) = mpsc::channel();
        let (dispose, disposal_blocked) = mpsc::channel();
        let mut dispose = ReleaseOnDrop(Some(dispose));
        let mut first = AudioStartup::with_admission(admission.clone(), move || {
            let _ = entered.send(());
            let _ = blocked.recv();
            Some(HeldPlayer {
                owner: thread::current().id(),
                disposing,
                release: disposal_blocked,
            })
        });
        assert!(first.poll().is_none());
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        drop(first);

        let (invoked, calls) = mpsc::channel();
        for _ in 0..20 {
            let invoked = invoked.clone();
            let mut cancelled =
                AudioStartup::<HeldPlayer>::with_admission(admission.clone(), move || {
                    let _ = invoked.send(());
                    None
                });
            assert!(cancelled.poll().is_none());
            drop(cancelled);
        }
        assert!(matches!(
            calls.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));

        release.release();
        let (created_on, dropped_on) = disposal_started
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert_eq!(created_on, dropped_on);
        assert!(admission.load(Ordering::Acquire));
        let mut next = AudioStartup::with_admission(admission.clone(), || Some(7));
        assert!(next.poll().is_none());
        dispose.release();
        assert_eq!(finish(&mut next), Some(7));
        assert!(matches!(calls.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn successful_startup_delivers_only_once() {
        let mut startup = AudioStartup::new(|| Some(42));
        assert_eq!(finish(&mut startup), Some(42));
        assert!(startup.poll().is_none());
    }

    #[test]
    fn failed_or_panicking_startup_releases_admission_without_retrying() {
        for panic in [false, true] {
            let admission = Arc::new(AtomicBool::new(false));
            let mut startup = AudioStartup::<usize>::with_admission(admission.clone(), move || {
                assert!(!panic, "controlled startup panic");
                None
            });
            assert_eq!(finish(&mut startup), None);
            assert!(startup.poll().is_none());
            let mut next = AudioStartup::with_admission(admission, || Some(9));
            assert_eq!(finish(&mut next), Some(9));
        }
    }
}
