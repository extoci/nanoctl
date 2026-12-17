//! Opt-in UDP input receiver. Both sockets use the session's production queues.
//! Only admitted input extends the bounded spin window. Idle reception blocks.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::udp_transport::{PacketKind, decode_packet};

const MAX_SPIN_US: u64 = 10_000;
const INPUT_RECV_BUF_TIERS: [usize; 3] = [1024 * 1024, 512 * 1024, 256 * 1024];
/// DSCP EF (46 << 2 = 0xB8): Expedited Forwarding / WMM AC_VO.
#[cfg(not(target_os = "windows"))]
const INPUT_UDP_DSCP_EF_TOS: u32 = 0xB8;
/// Check `Instant::now()` once every 32 WouldBlock polls during active spin to
/// avoid back-to-back clock reads without materially extending the spin window.
const SPIN_CLOCK_CHECK_STRIDE: u32 = 32;

fn tune_input_socket(socket: &UdpSocket, ipv4: bool) {
    let sock = socket2::SockRef::from(socket);
    for size in INPUT_RECV_BUF_TIERS {
        if sock.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if ipv4 {
            let _ = sock.set_tos_v4(INPUT_UDP_DSCP_EF_TOS);
        } else {
            let _ = sock.set_tclass_v6(INPUT_UDP_DSCP_EF_TOS);
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
        const NET_SERVICE_TYPE_VO: libc::c_int = 4;
        let service_type = NET_SERVICE_TYPE_VO;
        unsafe {
            let _ = libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&raw const service_type).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    #[cfg(target_os = "windows")]
    let _ = ipv4;
}

fn config(port: &str, spin_us: Option<&str>) -> Option<(u16, Duration)> {
    let port = port.parse::<u16>().ok().filter(|port| *port != 0)?;
    let spin_us = spin_us
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(4000);
    Some((port, Duration::from_micros(spin_us.min(MAX_SPIN_US))))
}

#[cfg(feature = "media")]
fn env_config() -> Option<(u16, Duration)> {
    config(
        &std::env::var("NANOCTL_INPUT_THREAD_PORT").ok()?,
        std::env::var("NANOCTL_UDP_SPIN_RECV_US").ok().as_deref(),
    )
}

struct Stop {
    stopped: AtomicBool,
    cancel: tokio::sync::watch::Sender<bool>,
    wake: UdpSocket,
    address: SocketAddr,
}

impl Stop {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.cancel.send_replace(true);
        // Wake a blocking recv_from. This packet cannot dispatch input.
        let _ = self.wake.send_to(&[], self.address);
    }
}

/// The session owns this handle outside its abortable task list. Drop cancels
/// bounded queue admission, wakes blocked reception, and joins the OS thread.
pub(crate) struct InputReceiverThread {
    stop: Arc<Stop>,
    monitor: tokio::task::JoinHandle<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for InputReceiverThread {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.monitor.abort();
    }
}

#[cfg(feature = "media")]
pub(crate) fn spawn(
    bind_ip: IpAddr,
    token: u64,
    input: crate::session_input::SessionInput,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<InputReceiverThread> {
    let (port, spin) = env_config()?;
    let socket = UdpSocket::bind(SocketAddr::new(bind_ip, port)).ok()?;
    spawn_on_socket(socket, token, spin, input, shutdown).ok()
}

#[cfg(feature = "media")]
pub(crate) fn spawn_on_socket(
    socket: UdpSocket,
    token: u64,
    spin: Duration,
    input: crate::session_input::SessionInput,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<InputReceiverThread> {
    let runtime = tokio::runtime::Handle::current();
    spawn_receiver(
        socket,
        token,
        spin,
        shutdown,
        UdpSocket::recv_from,
        move |bytes, cancel| {
            if !crate::input::valid_udp_input(bytes) {
                return false;
            }
            let reliable =
                bytes.first().copied() == Some(crate::session_input::BINARY_SEQUENCED_INPUT);
            if reliable {
                if input.is_duplicate_sequenced_input(bytes) {
                    return false;
                }
                if input.try_fast_reliable_input(bytes)
                    || input.try_fast_positioned_input(bytes, true)
                {
                    return true;
                }
            } else {
                if input.try_fast_pointer_motion(bytes) {
                    return true;
                }
                if let Some(accepted) = input.try_fast_gamepad(bytes) {
                    return accepted;
                }
                if input.try_fast_positioned_input(bytes, false) {
                    return true;
                }
            }
            if *cancel.borrow() {
                return false;
            }
            runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = cancel.changed() => false,
                    accepted = input.send_udp(bytes) => accepted,
                }
            })
        },
    )
}

/// Elevate a dedicated real-time input OS thread (`nanoctl-input-recv`,
/// `nanoctl-gamepad`) so video encoding/capture CPU bursts do not preempt
/// input admission or demote it onto Apple Silicon efficiency cores.
pub(crate) fn elevate_input_thread_priority() {
    #[cfg(target_os = "macos")]
    {
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        unsafe {
            let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        }
    }
    #[cfg(target_os = "windows")]
    {
        const THREAD_PRIORITY_HIGHEST: i32 = 2;
        unsafe extern "system" {
            fn GetCurrentThread() -> *mut std::ffi::c_void;
            fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
        }
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
    }
}

fn spawn_receiver(
    socket: UdpSocket,
    token: u64,
    spin: Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    mut recv: impl FnMut(&UdpSocket, &mut [u8]) -> std::io::Result<(usize, SocketAddr)> + Send + 'static,
    mut admit: impl FnMut(&[u8], &mut tokio::sync::watch::Receiver<bool>) -> bool + Send + 'static,
) -> std::io::Result<InputReceiverThread> {
    let address = socket.local_addr()?;
    let bind_ip = address.ip();
    tune_input_socket(&socket, bind_ip.is_ipv4());
    let wake_ip = if bind_ip.is_unspecified() {
        if bind_ip.is_ipv4() {
            "127.0.0.1"
        } else {
            "::1"
        }
        .parse()
        .unwrap()
    } else {
        bind_ip
    };
    let wake = UdpSocket::bind(SocketAddr::new(wake_ip, 0))?;
    let (cancel, mut cancelled) = tokio::sync::watch::channel(false);
    let stop = Arc::new(Stop {
        stopped: AtomicBool::new(false),
        cancel,
        wake,
        address: SocketAddr::new(wake_ip, address.port()),
    });
    socket.set_nonblocking(true)?;
    let thread_stop = stop.clone();
    let thread = std::thread::Builder::new()
        .name("nanoctl-input-recv".into())
        .spawn(move || {
            elevate_input_thread_priority();
            // Queue admission has no OS dispatch and never waits on the input
            // controller. A full queue waits here, with shutdown cancellation.
            let mut buf = vec![0_u8; 64 * 1024];
            let capped_spin = spin.min(Duration::from_micros(MAX_SPIN_US));
            let spin_enabled = !capped_spin.is_zero();
            let mut hot_until = Instant::now();
            let mut blocking = false;
            let mut spinning = false;
            let mut spin_polls: u32 = 0;
            while !thread_stop.stopped.load(Ordering::Acquire) {
                let should_block = if !spin_enabled || !spinning {
                    true
                } else if spin_polls.is_multiple_of(SPIN_CLOCK_CHECK_STRIDE) {
                    if Instant::now() >= hot_until {
                        spinning = false;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if blocking != should_block {
                    if socket.set_nonblocking(!should_block).is_err() {
                        break;
                    }
                    blocking = should_block;
                }
                match recv(&socket, &mut buf) {
                    Ok((len, from)) => {
                        if thread_stop.stopped.load(Ordering::Acquire) {
                            break;
                        }
                        if process_packet(&socket, token, bind_ip, &buf[..len], from, |payload| {
                            admit(payload, &mut cancelled)
                        }) && spin_enabled
                        {
                            hot_until = Instant::now() + capped_spin;
                            spinning = true;
                            spin_polls = 1;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        spin_polls = spin_polls.wrapping_add(1);
                        std::hint::spin_loop();
                    }
                    // An ICMP reply to an earlier HelloAck/Pong can surface
                    // as WSAECONNRESET on Windows, or connection refused on
                    // other hosts. The shared socket remains usable. Retry
                    // without granting these errors a new spin window.
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::Interrupted
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionRefused
                        ) => {}
                    Err(_) => break,
                }
            }
        })?;
    let monitor_stop = stop.clone();
    let monitor = tokio::spawn(async move {
        if !*shutdown.borrow() && shutdown.has_changed().is_ok() {
            loop {
                if shutdown.changed().await.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
        monitor_stop.stop();
    });
    Ok(InputReceiverThread {
        stop,
        monitor,
        thread: Some(thread),
    })
}

/// True only when the production queues accepted input. Authenticated control
/// packets, invalid envelopes and refused admission never rearm the spin window.
fn process_packet(
    socket: &UdpSocket,
    token: u64,
    bind_ip: IpAddr,
    packet: &[u8],
    from: SocketAddr,
    admit: impl FnOnce(&[u8]) -> bool,
) -> bool {
    let Some((header, payload)) = decode_packet(packet) else {
        return false;
    };
    if header.token != token
        || !(crate::tailnet::is_tailnet_ip(from.ip())
            || (bind_ip.is_loopback() && from.ip().is_loopback()))
    {
        return false;
    }
    match header.kind {
        PacketKind::Hello if payload.is_empty() => {
            let ack = crate::udp_transport::encode_packet(PacketKind::HelloAck, 0, token, &[]);
            let _ = socket.send_to(&ack, from);
            false
        }
        PacketKind::Ping => {
            let pong = crate::udp_transport::encode_packet(PacketKind::Pong, 0, token, payload);
            let _ = socket.send_to(&pong, from);
            false
        }
        PacketKind::Input => admit(payload),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_input::{TestUdpQueues, UdpInputSender};
    use crate::udp_transport::encode_packet;
    use std::sync::atomic::AtomicUsize;

    const TOKEN: u64 = 123;

    fn receiver(
        sender: UdpInputSender,
        spin: Duration,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> (InputReceiverThread, Arc<AtomicUsize>) {
        receiver_with_recv(sender, spin, shutdown, UdpSocket::recv_from)
    }

    fn receiver_with_recv(
        sender: UdpInputSender,
        spin: Duration,
        shutdown: tokio::sync::watch::Receiver<bool>,
        recv: impl FnMut(&UdpSocket, &mut [u8]) -> std::io::Result<(usize, SocketAddr)> + Send + 'static,
    ) -> (InputReceiverThread, Arc<AtomicUsize>) {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let runtime = tokio::runtime::Handle::current();
        let entered = Arc::new(AtomicUsize::new(0));
        let observed = entered.clone();
        let receiver = spawn_receiver(socket, TOKEN, spin, shutdown, recv, move |bytes, stop| {
            observed.fetch_add(1, Ordering::Release);
            runtime.block_on(async {
                if *stop.borrow() {
                    return false;
                }
                tokio::select! {
                    biased;
                    _ = stop.changed() => false,
                    accepted = sender.admit(bytes) => accepted,
                }
            })
        })
        .unwrap();
        (receiver, entered)
    }

    async fn wait_until(mut ready: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("receiver did not make progress");
    }

    async fn send(client: &tokio::net::UdpSocket, receiver: &InputReceiverThread, payload: &[u8]) {
        client
            .send_to(
                &encode_packet(PacketKind::Input, 0, TOKEN, payload),
                receiver.stop.address,
            )
            .await
            .unwrap();
    }

    async fn barrier(client: &tokio::net::UdpSocket, receiver: &InputReceiverThread) {
        client
            .send_to(
                &encode_packet(PacketKind::Ping, 0, TOKEN, b"barrier"),
                receiver.stop.address,
            )
            .await
            .unwrap();
        let mut buf = [0; 128];
        let (len, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let (header, bytes) = decode_packet(&buf[..len]).unwrap();
        assert_eq!(header.kind, PacketKind::Pong);
        assert_eq!(bytes, b"barrier");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receive_error_from_an_old_peer_does_not_stop_later_input() {
        use std::io::{Error, ErrorKind};
        for (spin, kind) in [
            (Duration::ZERO, ErrorKind::ConnectionReset),
            (
                Duration::from_micros(MAX_SPIN_US),
                ErrorKind::ConnectionReset,
            ),
            (Duration::ZERO, ErrorKind::ConnectionRefused),
        ] {
            let mut queues = TestUdpQueues::new();
            let (_shutdown, stop) = tokio::sync::watch::channel(false);
            let injected = Arc::new(AtomicBool::new(false));
            let observed = injected.clone();
            // Windows reports ICMP from a previous HelloAck/Pong send as
            // WSAECONNRESET on a later receive, not as a failed input packet.
            let mut error = Some(
                if cfg!(target_os = "windows") && kind == ErrorKind::ConnectionReset {
                    Error::from_raw_os_error(10054)
                } else {
                    Error::from(kind)
                },
            );
            let mut received = false;
            let (receiver, _) =
                receiver_with_recv(queues.sender.clone(), spin, stop, move |socket, buf| {
                    if received && let Some(error) = error.take() {
                        observed.store(true, Ordering::Release);
                        return Err(error);
                    }
                    let result = socket.recv_from(buf);
                    received |= result.is_ok();
                    result
                });
            let address = receiver.stop.address;
            let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            send(&client, &receiver, &[14, 10, 0, 20, 0]).await;
            assert_eq!(queues.motion().await.as_ref(), &[14, 10, 0, 20, 0]);
            wait_until(|| injected.load(Ordering::Acquire)).await;
            send(&client, &receiver, &[7]).await;
            assert_eq!(queues.reliable().await.as_ref(), &[7]);
            barrier(&client, &receiver).await;
            drop(receiver);
            let _reused = UdpSocket::bind(address).expect("receiver leaked the port");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receiver_preserves_keys_clicks_and_release_all_while_worker_is_busy() {
        let mut queues = TestUdpQueues::new();
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let (receiver, _) = receiver(queues.sender.clone(), Duration::ZERO, stop);
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // Leave the worker stopped. Every event must remain queued in order.
        let events: &[&[u8]] = &[
            &[5, 0, b'w'],
            &[5, 1, b'w'],
            &[3, 0x40, 0, 0, 0, 0],
            &[3, 0xc0, 0, 0, 0, 0],
            &[7],
            &[4, 0, 0, 0, 0, 0, 0x40],
            &[4, 0, 0, 0, 0, 0, 0x40],
        ];
        for bytes in events {
            send(&client, &receiver, bytes).await;
        }
        barrier(&client, &receiver).await;
        for expected in events {
            assert_eq!(queues.reliable().await.as_ref(), *expected);
        }
        queues.revoke();
        assert!(!queues.sender.admit(&[5, 0, b'w']).await);
        drop(receiver);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overload_keeps_one_pending_admission_and_preserves_release_order() {
        let mut queues = TestUdpQueues::new();
        // Fill exactly the real production reliable queue, without consuming.
        for _ in 0..1024 {
            assert!(queues.sender.admit(&[5, 0, b'w']).await);
        }
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let (receiver, entered) = receiver(queues.sender.clone(), Duration::ZERO, stop);
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        send(&client, &receiver, &[5, 1, b'w']).await;
        send(&client, &receiver, &[7]).await;
        wait_until(|| entered.load(Ordering::Acquire) == 1).await;
        // A later packet must not enter an unbounded bridge or bypass this wait.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(entered.load(Ordering::Acquire), 1);
        for _ in 0..1024 {
            assert_eq!(queues.reliable().await.as_ref(), &[5, 0, b'w']);
        }
        assert_eq!(queues.reliable().await.as_ref(), &[5, 1, b'w']);
        assert_eq!(queues.reliable().await.as_ref(), &[7]);
        barrier(&client, &receiver).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overloaded_gamepad_route_keeps_the_final_neutral_report() {
        let mut queues = TestUdpQueues::new();
        for _ in 0..32 {
            assert!(queues.sender.admit(&[12, 1, 0]).await);
        }
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let (receiver, entered) = receiver(queues.sender.clone(), Duration::ZERO, stop);
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        send(&client, &receiver, &[12, 2, 0]).await;
        wait_until(|| entered.load(Ordering::Acquire) == 1).await;
        for _ in 0..32 {
            assert_eq!(queues.motion().await.as_ref(), &[12, 1, 0]);
        }
        assert_eq!(queues.motion().await.as_ref(), &[12, 2, 0]);
        barrier(&client, &receiver).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn both_socket_routes_share_pending_absolute_and_relative_motion() {
        let mut queues = TestUdpQueues::new();
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let (original, _) = receiver(queues.sender.clone(), Duration::ZERO, stop.clone());
        let (dedicated, _) = receiver(queues.sender.clone(), Duration::ZERO, stop);
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        send(&client, &original, &[1, 100, 0, 200, 0]).await;
        barrier(&client, &original).await;
        send(&client, &dedicated, &[14, 10, 0, 20, 0]).await;
        barrier(&client, &dedicated).await;
        assert_eq!(queues.motion().await.as_ref(), &[1, 100, 0, 200, 0]);
        assert_eq!(queues.motion().await.as_ref(), &[14, 10, 0, 20, 0]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closed_watch_stops_hot_and_blocked_receivers_and_releases_port() {
        for spin in [Duration::ZERO, Duration::from_micros(MAX_SPIN_US)] {
            let queues = TestUdpQueues::new();
            let (shutdown, stop) = tokio::sync::watch::channel(false);
            let (receiver, _) = receiver(queues.sender.clone(), spin, stop);
            let address = receiver.stop.address;
            let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            send(&client, &receiver, &[14, 10, 0, 20, 0]).await;
            barrier(&client, &receiver).await;
            drop(shutdown);
            wait_until(|| receiver.thread.as_ref().unwrap().is_finished()).await;
            drop(receiver);
            let _reused = UdpSocket::bind(address).expect("receiver leaked the port");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owned_drop_cancels_full_queue_admission_and_joins_without_a_monitor_turn() {
        let queues = TestUdpQueues::new();
        for _ in 0..1024 {
            assert!(queues.sender.admit(&[5, 0, b'w']).await);
        }
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let (receiver, entered) = receiver(queues.sender.clone(), Duration::ZERO, stop);
        let address = receiver.stop.address;
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        send(&client, &receiver, &[7]).await;
        wait_until(|| entered.load(Ordering::Acquire) == 1).await;
        // This is the session's Drop path, with no async join task to abort.
        drop(receiver);
        let _reused = UdpSocket::bind(address).expect("receiver leaked the port");
    }

    #[test]
    fn invalid_or_non_input_traffic_cannot_grant_spin() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let local: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let public: SocketAddr = "192.0.2.1:12345".parse().unwrap();
        let packet = |kind, token| encode_packet(kind, 0, token, &[14, 10, 0, 20, 0]);
        for (bytes, from) in [
            (vec![0], local),
            (packet(PacketKind::Input, TOKEN + 1), local),
            (packet(PacketKind::Input, TOKEN), public),
            (packet(PacketKind::Video, TOKEN), local),
            (packet(PacketKind::Hello, TOKEN), local),
            (packet(PacketKind::Ping, TOKEN), local),
        ] {
            assert!(!process_packet(
                &socket,
                TOKEN,
                local.ip(),
                &bytes,
                from,
                |_| panic!("invalid traffic reached admission")
            ));
        }
        let input = packet(PacketKind::Input, TOKEN);
        assert!(!process_packet(
            &socket,
            TOKEN,
            local.ip(),
            &input,
            local,
            |_| false
        ));
        assert!(process_packet(
            &socket,
            TOKEN,
            local.ip(),
            &input,
            local,
            |_| true
        ));
        assert!(!process_packet(
            &socket,
            TOKEN,
            "0.0.0.0".parse().unwrap(),
            &input,
            local,
            |_| panic!("source fence lost")
        ));
        assert_eq!(
            config("1234", Some("18446744073709551615")),
            Some((1234, Duration::from_micros(MAX_SPIN_US)))
        );
        assert_eq!(config("1234", Some("0")), Some((1234, Duration::ZERO)));
        assert!(config("0", None).is_none());
    }

    #[cfg(feature = "media")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp benchmark_input_thread_sync_fast_path_vs_block_on -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_input_thread_sync_fast_path_vs_block_on() {
        use std::sync::atomic::AtomicU64;

        const EVENTS: usize = 300;
        let injected = Arc::new(AtomicU64::new(0));
        let counter = injected.clone();
        let controller = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::with_mock_injection(Arc::new(move |_| {
                counter.fetch_add(1, Ordering::Release);
            })),
        ));
        let (display, _) = tokio::sync::watch::channel(String::new());
        let (_fb_tx, fb_rx) = tokio::sync::watch::channel(None);
        let (session_stop_tx, session_stop_rx) = tokio::sync::watch::channel(false);
        let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (input, tasks) = crate::session_input::SessionInput::start(
            controller,
            display,
            fb_rx,
            session_stop_rx,
            revoked,
        );

        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut old_us = Vec::with_capacity(EVENTS * 2);
        let mut new_us = Vec::with_capacity(EVENTS * 2);

        // ABBA: false = old (runtime.block_on + send_udp), true = new (spawn_on_socket sync fast path)
        for is_new in [false, true, true, false] {
            let server = UdpSocket::bind("127.0.0.1:0").unwrap();
            let server_addr = server.local_addr().unwrap();
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            let _receiver = if is_new {
                spawn_on_socket(
                    server,
                    TOKEN,
                    Duration::from_micros(200),
                    input.clone(),
                    stop_rx,
                )
                .unwrap()
            } else {
                let runtime = tokio::runtime::Handle::current();
                let udp_input = input.clone();
                spawn_receiver(
                    server,
                    TOKEN,
                    Duration::from_micros(200),
                    stop_rx,
                    UdpSocket::recv_from,
                    move |bytes, cancel| {
                        runtime.block_on(async {
                            if *cancel.borrow() {
                                return false;
                            }
                            tokio::select! {
                                biased;
                                _ = cancel.changed() => false,
                                accepted = udp_input.send_udp(bytes) => accepted,
                            }
                        })
                    },
                )
                .unwrap()
            };

            let pkt = encode_packet(PacketKind::Input, 0, TOKEN, &[14, 3, 0, 1, 0]);
            // Warmup
            for _ in 0..20 {
                let target = injected.load(Ordering::Acquire) + 1;
                client.send_to(&pkt, server_addr).unwrap();
                while injected.load(Ordering::Acquire) < target {
                    std::hint::spin_loop();
                }
            }

            for _ in 0..EVENTS {
                let target = injected.load(Ordering::Acquire) + 1;
                let t0 = Instant::now();
                client.send_to(&pkt, server_addr).unwrap();
                while injected.load(Ordering::Acquire) < target {
                    std::hint::spin_loop();
                }
                let us = t0.elapsed().as_secs_f64() * 1_000_000.0;
                if is_new {
                    new_us.push(us);
                } else {
                    old_us.push(us);
                }
                // Simulate 1000Hz gaming mouse cadence so workers go idle between packets.
                std::thread::sleep(Duration::from_micros(500));
            }
            let _ = stop_tx.send(true);
        }
        let _ = session_stop_tx.send(true);
        for task in tasks {
            task.abort();
        }

        old_us.sort_by(|a, b| a.total_cmp(b));
        new_us.sort_by(|a, b| a.total_cmp(b));
        let p = |v: &[f64], pct: usize| v[(v.len() * pct / 100).min(v.len() - 1)];
        eprintln!(
            "[bench-input-thread-sync] 1000Hz UDP send_to -> inject (ABBA N={}): old(block_on+worker) P50={:.2}us P95={:.2}us P99={:.2}us max={:.2}us | new(sync-fast-path) P50={:.2}us P95={:.2}us P99={:.2}us max={:.2}us | P50 speedup={:.2}x P95 speedup={:.2}x",
            old_us.len(),
            p(&old_us, 50),
            p(&old_us, 95),
            p(&old_us, 99),
            old_us[old_us.len() - 1],
            p(&new_us, 50),
            p(&new_us, 95),
            p(&new_us, 99),
            new_us[new_us.len() - 1],
            p(&old_us, 50) / p(&new_us, 50).max(0.01),
            p(&old_us, 95) / p(&new_us, 95).max(0.01),
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn elevate_input_thread_priority_sets_user_interactive_qos() {
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        unsafe extern "C" {
            fn pthread_self() -> *mut std::ffi::c_void;
            fn pthread_get_qos_class_np(
                pthread: *mut std::ffi::c_void,
                qos_class: *mut u32,
                relative_priority: *mut i32,
            ) -> i32;
        }
        let qos = std::thread::spawn(|| {
            elevate_input_thread_priority();
            let mut class = 0u32;
            let mut rel = 0i32;
            let rc = unsafe { pthread_get_qos_class_np(pthread_self(), &mut class, &mut rel) };
            assert_eq!(rc, 0);
            class
        })
        .join()
        .unwrap();
        assert_eq!(qos, QOS_CLASS_USER_INTERACTIVE);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp benchmark_input_thread_qos_under_encode_cpu_load -- --ignored --nocapture --test-threads=1"]
    fn benchmark_input_thread_qos_under_encode_cpu_load() {
        use std::sync::atomic::AtomicU64;

        const QOS_CLASS_DEFAULT: u32 = 0x15;
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }

        // Saturate CPU cores to simulate concurrent 120fps AV1/HEVC encoding load.
        let load_stop = Arc::new(AtomicBool::new(false));
        let n_burners = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let burners: Vec<_> = (0..n_burners)
            .map(|seed| {
                let stop = load_stop.clone();
                std::thread::spawn(move || {
                    let mut x = (seed as u64).wrapping_add(1);
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..4096 {
                            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                        }
                        std::hint::black_box(x);
                    }
                })
            })
            .collect();

        let epoch = Instant::now();
        let mut old_us = Vec::new();
        let mut new_us = Vec::new();

        for elevated in [false, true, true, false] {
            let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let rx_addr = rx_sock.local_addr().unwrap();
            let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let done_ns = Arc::new(AtomicU64::new(0));
            let done_ns_w = done_ns.clone();
            let seq = Arc::new(AtomicU64::new(0));
            let seq_w = seq.clone();
            let worker_stop = Arc::new(AtomicBool::new(false));
            let worker_stop_w = worker_stop.clone();

            let worker = std::thread::spawn(move || {
                if elevated {
                    elevate_input_thread_priority();
                } else {
                    unsafe {
                        let _ = pthread_set_qos_class_self_np(QOS_CLASS_DEFAULT, 0);
                    }
                }
                let mut buf = [0u8; 64];
                while !worker_stop_w.load(Ordering::Acquire) {
                    if let Ok((n, _)) = rx_sock.recv_from(&mut buf)
                        && n == 8
                    {
                        let id = u64::from_le_bytes(buf[..8].try_into().unwrap());
                        done_ns_w.store(epoch.elapsed().as_nanos() as u64, Ordering::Release);
                        seq_w.store(id, Ordering::Release);
                    }
                }
            });

            std::thread::sleep(Duration::from_millis(10));
            for i in 1..=250u64 {
                std::thread::sleep(Duration::from_millis(1));
                let t0 = epoch.elapsed().as_nanos() as u64;
                tx_sock.send_to(&i.to_le_bytes(), rx_addr).unwrap();
                while seq.load(Ordering::Acquire) < i {
                    std::hint::spin_loop();
                }
                let dt_us = done_ns.load(Ordering::Acquire).saturating_sub(t0) as f64 / 1000.0;
                if elevated {
                    new_us.push(dt_us);
                } else {
                    old_us.push(dt_us);
                }
            }

            worker_stop.store(true, Ordering::Release);
            let _ = tx_sock.send_to(&[0u8; 1], rx_addr);
            let _ = worker.join();
        }

        load_stop.store(true, Ordering::Release);
        for b in burners {
            let _ = b.join();
        }

        old_us.sort_by(|a, b| a.total_cmp(b));
        new_us.sort_by(|a, b| a.total_cmp(b));
        let p = |v: &[f64], pct: usize| v[(v.len() * pct / 100).min(v.len() - 1)];
        eprintln!(
            "[bench-input-thread-qos] 1000Hz UDP wakeup under {n_burners}-core encode CPU saturation (ABBA N={}): old(default-QoS) P50={:.1}us P95={:.1}us P99={:.1}us max={:.1}us | new(USER_INTERACTIVE) P50={:.1}us P95={:.1}us P99={:.1}us max={:.1}us | P95 speedup={:.2}x max speedup={:.2}x",
            old_us.len(),
            p(&old_us, 50),
            p(&old_us, 95),
            p(&old_us, 99),
            old_us[old_us.len() - 1],
            p(&new_us, 50),
            p(&new_us, 95),
            p(&new_us, 99),
            new_us[new_us.len() - 1],
            p(&old_us, 95) / p(&new_us, 95).max(0.1),
            old_us[old_us.len() - 1] / new_us[new_us.len() - 1].max(0.1),
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn tune_input_socket_sets_dscp_ef_and_macos_vo_service_type() {
        let v4 = UdpSocket::bind("127.0.0.1:0").unwrap();
        tune_input_socket(&v4, true);
        let sock4 = socket2::SockRef::from(&v4);
        assert_eq!(sock4.tos_v4().unwrap(), INPUT_UDP_DSCP_EF_TOS);
        assert!(sock4.recv_buffer_size().unwrap() >= 256 * 1024);

        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
            const NET_SERVICE_TYPE_VO: libc::c_int = 4;
            let mut val: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    v4.as_raw_fd(),
                    libc::SOL_SOCKET,
                    SO_NET_SERVICE_TYPE,
                    (&raw mut val).cast::<libc::c_void>(),
                    &raw mut len,
                )
            };
            assert_eq!(rc, 0);
            assert_eq!(val, NET_SERVICE_TYPE_VO);
        }
    }
}
