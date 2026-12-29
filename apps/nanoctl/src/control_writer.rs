//! Owns the WebSocket writer once a session streams.
//!
//! WebSocket messages cannot overlap, so a large paste occupies the connection
//! until the host has read all of it. Sessions queue messages here instead of
//! waiting for the socket, which keeps UDP input and video running.

use futures_util::{Sink, SinkExt};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{Error, Message};

const QUEUE_CAPACITY: usize = 1024;
// A peer can keep sending video over UDP while its control socket stops reading.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for a host that does not confirm a written paste.
const PASTE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

enum Item {
    Message(Message),
    /// Reports when the socket has accepted the message.
    Confirmed(Message, oneshot::Sender<()>),
    Paste(Message, u64),
    Close(Message, oneshot::Sender<()>),
}

/// The queue is full because the host stopped reading.
#[derive(Debug, PartialEq)]
pub(crate) struct Stalled;

impl std::fmt::Display for Stalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Control connection stalled")
    }
}

impl std::error::Error for Stalled {}

#[derive(Default)]
struct Paste {
    last_id: u64,
    in_flight: bool,
    written_at: Option<Instant>,
}

impl Paste {
    fn in_flight(&self, now: Instant) -> bool {
        self.in_flight
            && self
                .written_at
                .is_none_or(|at| now.saturating_duration_since(at) < PASTE_CONFIRM_TIMEOUT)
    }
}

#[derive(Clone)]
pub(crate) struct ControlWriter {
    queue: mpsc::Sender<Item>,
    paste: Arc<Mutex<Paste>>,
}

impl ControlWriter {
    /// Returns the writer, its task, and the error that ends it early.
    pub(crate) fn new<S>(
        mut socket: S,
    ) -> (
        Self,
        impl Future<Output = ()> + Send + 'static,
        oneshot::Receiver<Error>,
    )
    where
        S: Sink<Message, Error = Error> + Unpin + Send + 'static,
    {
        let (queue, mut items) = mpsc::channel(QUEUE_CAPACITY);
        let paste = Arc::new(Mutex::new(Paste::default()));
        let (failed, failure) = oneshot::channel();
        let written = paste.clone();
        let task = async move {
            while let Some(item) = items.recv().await {
                let closing = matches!(&item, Item::Close(..));
                let write = async {
                    match item {
                        Item::Message(message) => socket.send(message).await,
                        Item::Confirmed(message, done) => {
                            let result = socket.send(message).await;
                            if result.is_ok() {
                                let _ = done.send(());
                            }
                            result
                        }
                        Item::Paste(message, id) => {
                            socket.feed(message).await?;
                            // The host answers this after it has read the paste.
                            socket
                                .send(Message::Ping(id.to_le_bytes().to_vec().into()))
                                .await?;
                            let mut paste = lock(&written);
                            if paste.last_id == id {
                                paste.written_at = Some(Instant::now());
                            }
                            Ok(())
                        }
                        Item::Close(message, done) => {
                            let _ = socket.send(message).await;
                            let _ = socket.send(Message::Close(None)).await;
                            let _ = socket.close().await;
                            let _ = done.send(());
                            Ok(())
                        }
                    }
                };
                let result = tokio::time::timeout(WRITE_TIMEOUT, write)
                    .await
                    .unwrap_or_else(|_| Err(Error::Io(std::io::ErrorKind::TimedOut.into())));
                if let Err(error) = result {
                    let _ = failed.send(error);
                    return;
                }
                if closing {
                    return;
                }
            }
        };
        (Self { queue, paste }, task, failure)
    }

    /// Queues a message. Waits only while the queue is full.
    pub(crate) async fn send(&self, message: Message) {
        // A closed queue means the task failed, which it reports itself.
        let _ = self.queue.send(Item::Message(message)).await;
    }

    /// Queues a message without waiting. Fails when the queue is full, which
    /// means that the connection has stalled.
    pub(crate) fn try_send(&self, message: Message) -> Result<(), Stalled> {
        self.try_queue(Item::Message(message))
    }

    fn try_queue(&self, item: Item) -> Result<(), Stalled> {
        match self.queue.try_send(item) {
            Err(mpsc::error::TrySendError::Full(_)) => Err(Stalled),
            // A closed queue means the task failed, which it reports itself.
            _ => Ok(()),
        }
    }

    pub(crate) fn try_send_paste(&self, message: Message) -> Result<(), Stalled> {
        let id = {
            let mut paste = lock(&self.paste);
            paste.last_id += 1;
            paste.in_flight = true;
            paste.written_at = None;
            paste.last_id
        };
        self.try_queue(Item::Paste(message, id))
    }

    /// Queues a full controller report, unless a paste is in the way.
    ///
    /// Full reports carry an 8-bit sequence. Newer reports keep going out over
    /// UDP, so a full report stuck behind a paste could arrive more than half
    /// the range late and look newer than all of them.
    pub(crate) fn try_send_report(
        &self,
        message: Message,
        now: Instant,
    ) -> Option<oneshot::Receiver<()>> {
        let (done, written) = oneshot::channel();
        // Keep the lock while queueing, so that no paste can get in between.
        let paste = lock(&self.paste);
        if paste.in_flight(now) {
            return None;
        }
        self.queue
            .try_send(Item::Confirmed(message, done))
            .ok()
            .map(|()| written)
    }

    pub(crate) fn paste_in_flight(&self, now: Instant) -> bool {
        lock(&self.paste).in_flight(now)
    }

    /// The host answered the ping that followed a paste.
    pub(crate) fn pong(&self, payload: &[u8]) {
        let mut paste = lock(&self.paste);
        if payload == paste.last_id.to_le_bytes() {
            paste.in_flight = false;
        }
    }

    /// Sends the last message and closes the socket.
    pub(crate) async fn close(&self, message: Message) {
        let (done, closed) = oneshot::channel();
        if self.queue.send(Item::Close(message, done)).await.is_ok() {
            let _ = closed.await;
        }
    }
}

fn lock(paste: &Mutex<Paste>) -> std::sync::MutexGuard<'_, Paste> {
    paste.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

    const LIMIT: Duration = Duration::from_secs(5);

    async fn pair(
        buffer: usize,
    ) -> (
        WebSocketStream<tokio::io::DuplexStream>,
        WebSocketStream<tokio::io::DuplexStream>,
    ) {
        let (client, host) = tokio::io::duplex(buffer);
        (
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            WebSocketStream::from_raw_socket(host, Role::Server, None).await,
        )
    }

    fn report(sequence: u8) -> Message {
        Message::Binary(vec![2, sequence, 0].into())
    }

    #[tokio::test]
    async fn a_full_queue_fails_instead_of_waiting() {
        // The task never runs, like a socket that accepts nothing.
        let (writer, _task, _failure) =
            ControlWriter::new(futures_util::sink::drain().sink_map_err(|never| match never {}));
        let message = || Message::Text("{}".into());
        for _ in 0..QUEUE_CAPACITY {
            writer.try_send(message()).unwrap();
        }
        assert_eq!(writer.try_send(message()), Err(Stalled));
        assert_eq!(writer.try_send_paste(message()), Err(Stalled));
    }

    #[tokio::test(start_paused = true)]
    async fn a_host_that_stops_reading_ends_the_writer_even_with_an_empty_queue() {
        let (client, _host) = pair(1024).await;
        let (writer, task, failure) = ControlWriter::new(client);
        writer
            .try_send_paste(Message::Text("x".repeat(60_000).into()))
            .unwrap();
        tokio::time::timeout(WRITE_TIMEOUT + LIMIT, task)
            .await
            .unwrap();
        assert!(
            matches!(failure.await, Ok(Error::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut)
        );
    }

    #[tokio::test]
    async fn queueing_never_waits_for_a_paste_and_keeps_order() {
        let (client, mut host) = pair(1024).await;
        let (sink, mut stream) = client.split();
        let (writer, task, _failure) = ControlWriter::new(sink);
        let task = tokio::spawn(task);
        let paste = Message::Text("x".repeat(60_000).into());
        tokio::time::timeout(LIMIT, async {
            // The host reads nothing yet, so the socket is full right away.
            writer.send(Message::Text("first".into())).await;
            writer.try_send_paste(paste.clone()).unwrap();
            writer.send(Message::Text("second".into())).await;
            writer.try_send(Message::Text("third".into())).unwrap();
            assert!(writer.paste_in_flight(Instant::now()));
            assert!(writer.try_send_report(report(1), Instant::now()).is_none());

            assert_eq!(host.next().await.unwrap().unwrap(), "first".into());
            assert_eq!(host.next().await.unwrap().unwrap(), paste);
            assert!(matches!(
                host.next().await.unwrap().unwrap(),
                Message::Ping(_)
            ));
            assert_eq!(host.next().await.unwrap().unwrap(), "second".into());
            assert_eq!(host.next().await.unwrap().unwrap(), "third".into());
            // A WebSocket peer answers pings by itself.
            let Message::Pong(payload) = stream.next().await.unwrap().unwrap() else {
                panic!("expected a pong");
            };
            writer.pong(&payload);
            assert!(!writer.paste_in_flight(Instant::now()));
            let written = writer.try_send_report(report(2), Instant::now()).unwrap();
            assert_eq!(host.next().await.unwrap().unwrap(), report(2));
            written.await.unwrap();
        })
        .await
        .unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn only_the_latest_paste_ends_the_wait_and_a_silent_host_cannot_extend_it() {
        let (client, _host) = pair(1 << 20).await;
        let (sink, _stream) = client.split();
        let (writer, task, _failure) = ControlWriter::new(sink);
        writer.try_send_paste(Message::Text("a".into())).unwrap();
        writer.try_send_paste(Message::Text("b".into())).unwrap();
        writer.pong(&1u64.to_le_bytes());
        writer.pong(b"other");
        let now = Instant::now();
        assert!(writer.paste_in_flight(now));
        // Confirmation starts only after the write succeeds.
        assert!(writer.paste_in_flight(now + PASTE_CONFIRM_TIMEOUT * 2));
        let task = tokio::spawn(task);
        tokio::time::timeout(LIMIT, async {
            while lock(&writer.paste).written_at.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(writer.paste_in_flight(Instant::now()));
        assert!(!writer.paste_in_flight(Instant::now() + PASTE_CONFIRM_TIMEOUT));
        writer.pong(&2u64.to_le_bytes());
        assert!(!writer.paste_in_flight(Instant::now()));
        task.abort();
    }

    #[tokio::test]
    async fn close_sends_the_last_message_and_failure_is_reported() {
        let (client, mut host) = pair(1 << 20).await;
        let (sink, _stream) = client.split();
        let (writer, task, _failure) = ControlWriter::new(sink);
        let task = tokio::spawn(task);
        tokio::time::timeout(LIMIT, writer.close(Message::Text("end".into())))
            .await
            .unwrap();
        assert_eq!(host.next().await.unwrap().unwrap(), "end".into());
        assert!(host.next().await.unwrap().unwrap().is_close());
        task.await.unwrap();

        let (client, host) = pair(64).await;
        drop(host);
        let (sink, _stream) = client.split();
        let (writer, task, failure) = ControlWriter::new(sink);
        writer.send(Message::Text("lost".into())).await;
        task.await;
        assert!(failure.await.is_ok());
    }

    /// Forwards one direction at a fixed rate, like a slow uplink.
    async fn throttle(
        mut from: tokio::net::tcp::OwnedReadHalf,
        mut to: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        bytes_per_ms: usize,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut chunk = vec![0; bytes_per_ms];
        let mut tick = tokio::time::interval(Duration::from_millis(1));
        loop {
            tick.tick().await;
            match from.read(&mut chunk).await {
                Ok(len) if len > 0 && to.write_all(&chunk[..len]).await.is_ok() => {}
                _ => return,
            }
        }
    }

    /// Simulates one 60 KB paste on a slow uplink while a 1000 Hz controller
    /// is in use and its periodic full report falls due. "Before" is the old
    /// shared writer lock. The WebSockets and TCP sockets are real. The uplink
    /// is a rate-limited reader, and UDP reports are an in-process counter.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "simulation: run with --ignored --nocapture"]
    async fn simulate_controller_reports_during_a_paste() {
        use std::sync::atomic::{AtomicU64, Ordering};
        const REPORTS: u64 = 1_000;
        for (rate, mbps) in [(250, 2), (1_250, 10)] {
            for send_buffer in [None, Some(8 * 1024)] {
                for after in [false, true] {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    socket2::SockRef::from(&listener)
                        .set_recv_buffer_size(4 * 1024)
                        .unwrap();
                    let tcp = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                        .await
                        .unwrap();
                    if let Some(size) = send_buffer {
                        socket2::SockRef::from(&tcp)
                            .set_send_buffer_size(size)
                            .unwrap();
                    }
                    let (uplink, mut downlink) = listener.accept().await.unwrap().0.into_split();
                    let (near, far) = tokio::io::duplex(1024);
                    let (mut near_read, near_write) = tokio::io::split(near);
                    tokio::spawn(throttle(uplink, near_write, rate));
                    tokio::spawn(
                        async move { tokio::io::copy(&mut near_read, &mut downlink).await },
                    );
                    let mut host = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
                    let client = WebSocketStream::from_raw_socket(tcp, Role::Client, None).await;
                    let (sink, mut stream) = client.split();

                    // Newest report the host has from UDP, as an unwrapped sequence.
                    let udp = Arc::new(AtomicU64::new(0));
                    let host_udp = udp.clone();
                    let host_task = tokio::spawn(async move {
                        let (mut paste_at, mut full) = (None, None);
                        while paste_at.is_none() || full.is_none() {
                            match host.next().await.unwrap().unwrap() {
                                Message::Text(_) => paste_at = Some(Instant::now()),
                                Message::Binary(bytes) => {
                                    let sent = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                                    full =
                                        Some(host_udp.load(Ordering::SeqCst).saturating_sub(sent));
                                }
                                _ => {}
                            }
                        }
                        // Keep the socket open until the client is done.
                        (paste_at.unwrap(), full.unwrap(), host)
                    });

                    let paste = Message::Text("x".repeat(60_000).into());
                    let (writer, task, _failure) = if after {
                        let (writer, task, failure) = ControlWriter::new(sink);
                        (Ok(writer), Some(tokio::spawn(task)), Some(failure))
                    } else {
                        (Err(Arc::new(tokio::sync::Mutex::new(sink))), None, None)
                    };
                    if let Ok(writer) = writer.clone() {
                        tokio::spawn(async move {
                            while let Some(Ok(message)) = stream.next().await {
                                if let Message::Pong(payload) = message {
                                    writer.pong(&payload);
                                }
                            }
                        });
                    }
                    let started = Instant::now();
                    let session_writer = writer.clone();
                    let session = tokio::spawn(async move {
                        match session_writer {
                            Ok(writer) => writer.try_send_paste(paste).unwrap(),
                            Err(sink) => sink.lock().await.send(paste).await.unwrap(),
                        }
                        started.elapsed()
                    });
                    // The full report falls due 5 ms into the paste.
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    let mut full_due = true;
                    let mut last_report = Instant::now();
                    let mut longest_gap = Duration::ZERO;
                    let mut tick = tokio::time::interval(Duration::from_millis(1));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    for sequence in 1..=REPORTS {
                        tick.tick().await;
                        longest_gap = longest_gap.max(last_report.elapsed());
                        udp.store(sequence, Ordering::SeqCst);
                        last_report = Instant::now();
                        if full_due {
                            let full = Message::Binary(sequence.to_le_bytes().to_vec().into());
                            match &writer {
                                Ok(writer) => {
                                    if let Some(written) =
                                        writer.try_send_report(full, Instant::now())
                                    {
                                        written.await.unwrap();
                                        full_due = false;
                                    }
                                }
                                Err(sink) => {
                                    sink.lock().await.send(full).await.unwrap();
                                    full_due = false;
                                }
                            }
                        }
                    }
                    let blocked = session.await.unwrap();
                    let (paste_at, lag, _host) = tokio::time::timeout(LIMIT, host_task)
                        .await
                        .unwrap()
                        .unwrap();
                    println!(
                        "{mbps} Mbps, send buffer {}: {}: session loop blocked {:.1} ms, \
                         longest controller gap {:.1} ms, full report {lag} reports late{}, \
                         paste delivered after {:.0} ms",
                        send_buffer.map_or("default".into(), |size| format!("{size}")),
                        if after { "after " } else { "before" },
                        blocked.as_secs_f64() * 1_000.0,
                        longest_gap.as_secs_f64() * 1_000.0,
                        if lag > 127 { " (wraps)" } else { "" },
                        (paste_at - started).as_secs_f64() * 1_000.0,
                    );
                    if after {
                        assert!(lag <= 127);
                    }
                    if let Some(task) = task {
                        task.abort();
                    }
                }
            }
        }
    }
}
