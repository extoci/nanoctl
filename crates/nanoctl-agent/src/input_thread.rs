//! Experimental dedicated input receiver thread, env-gated.
//!
//! Motivation: on an otherwise idle host (the realistic hardware-encoded
//! gaming case) a blocked UDP socket receive costs a measured ~100us of
//! sleep/wake latency per packet before any input processing can begin,
//! while a spinning pickup sees the same packet in ~16us. Moving latency
//! critical input reception to a dedicated thread that spin-polls the socket
//! removes that wake cost for every input event without starving tokio
//! runtime workers.
//!
//! This module is strictly additive and opt-in: with no environment override
//! nothing changes. When NANOCTL_INPUT_THREAD_PORT is set, the agent binds a
//! second UDP socket on that port and services it from a dedicated thread.
//! Input packets are dispatched inline in that thread through the same
//! controller fast paths the network task uses. Anything the thread cannot
//! complete inline is forwarded to a bridge task that runs the original
//! control handler, so behavior falls back to the existing lanes.
//!
//! NANOCTL_UDP_SPIN_RECV_US bounds how long the thread spin-polls after the
//! most recent packet before falling back to a blocking receive (default
//! 4000us). Blocking (rather than sleep-polling) keeps sparse-input pickup
//! interrupt-driven, so single events never pay a polling granularity
//! penalty; when the viewer stops sending input entirely the thread sleeps
//! in the kernel and CPU use drops to zero.

use std::net::{IpAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::input::InputLane;
use crate::session_input::{
    SessionInput, dispatch_locked,
};
use crate::udp_transport::{PacketKind, decode_packet};

pub(crate) fn env_config() -> Option<(u16, u64)> {
    let port: u16 = std::env::var("NANOCTL_INPUT_THREAD_PORT").ok()?.parse().ok()?;
    if port == 0 {
        return None;
    }
    let spin_us = std::env::var("NANOCTL_UDP_SPIN_RECV_US")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4000);
    Some((port, spin_us))
}

/// Start the dedicated input thread plus the async bridge task. Returns the
/// bridge task handle; the receiver thread is joined on shutdown through the
/// returned std handle inside the caller's shutdown path.
pub(crate) fn spawn(
    bind_ip: IpAddr,
    token: u64,
    input: SessionInput,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<(
    std::thread::JoinHandle<()>,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
)> {
    let (port, spin_us) = env_config()?;
    // Bind before returning so the port never drops packets once the session
    // reports ready; a datagram to a not-yet-bound port triggers an ICMP
    // reset that poisons the sender's next receive on Windows.
    // A previous session's receiver thread can still be inside its short
    // blocking receive when a new session starts; retry briefly rather than
    // silently losing the thread for the whole session.
    let addr = std::net::SocketAddr::new(bind_ip, port);
    let mut socket = None;
    for attempt in 0..10 {
        match UdpSocket::bind(addr) {
            Ok(bound) => {
                socket = Some(bound);
                break;
            }
            Err(error) if attempt < 9 => {
                tracing::debug!(%error, "input thread port busy, retrying");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
    let socket = socket?;
    if socket.set_nonblocking(true).is_err() {
        return None;
    }
    let (bridge, bridge_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let thread_shutdown = shutdown.clone();
    let controller = input.input_controller().clone();
    let revoked = input.input_revoked().clone();
    let handle = std::thread::Builder::new()
        .name("nanoctl-input-recv".into())
        .spawn(move || {
            // The whole point of a dedicated input thread is picking up input
            // before anything else; it must not lose scheduling races to
            // encoder or video-processing threads on the host.
            #[cfg(target_os = "windows")]
            unsafe {
                #[link(name = "kernel32")]
                unsafe extern "system" {
                    fn GetCurrentThread() -> *mut std::ffi::c_void;
                    fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
                }
                const THREAD_PRIORITY_HIGHEST: i32 = 2;
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
            tracing::info!(port, spin_us, "dedicated input receiver thread ready");
            let mut buf = vec![0_u8; 64 * 1024];
            let mut since_packet = Instant::now();
            let mut shutdown = thread_shutdown;
            let mut stop = *shutdown.borrow_and_update();
            let mut last_shutdown_check = Instant::now();
            while !stop {
                // Continuous input can keep the thread out of the blocking
                // branch indefinitely, so shutdown is polled here on a cheap
                // time throttle rather than only when parked.
                if last_shutdown_check.elapsed() >= Duration::from_millis(5) {
                    last_shutdown_check = Instant::now();
                    if shutdown.has_changed().unwrap_or(false) {
                        stop = *shutdown.borrow_and_update();
                        continue;
                    }
                }
                // Hybrid receive: spin hot for a bounded window after the last
                // packet so bursts are picked up without a sleep/wake cycle,
                // then block interrupt-driven on the socket. Blocking (unlike
                // a sleep-poll) wakes the moment the kernel sees the datagram,
                // so sparse input pays no polling granularity penalty.
                if since_packet.elapsed().as_micros() as u64 >= spin_us {
                    let _ = socket.set_nonblocking(false);
                    let _ = socket.set_read_timeout(Some(Duration::from_millis(10)));
                    let blocked = socket.recv_from(&mut buf);
                    let _ = socket.set_nonblocking(true);
                    if shutdown.has_changed().unwrap_or(false) {
                        stop = *shutdown.borrow_and_update();
                    }
                    match blocked {
                        Ok((len, from)) => {
                            since_packet = Instant::now();
                            process_packet(
                                &input, &controller, &revoked, &socket, token, bind_ip,
                                &buf[..len], from, &bridge,
                            );
                        }
                        Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(ref error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(_) => std::thread::sleep(Duration::from_millis(1)),
                    }
                    continue;
                }
                match socket.recv_from(&mut buf) {
                    Ok((len, from)) => {
                        since_packet = Instant::now();
                        process_packet(
                            &input, &controller, &revoked, &socket, token, bind_ip,
                            &buf[..len], from, &bridge,
                        );
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::hint::spin_loop();
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
            tracing::info!("input receiver thread stopped");
        })
        .ok()?;
    Some((handle, bridge_rx))
}


#[allow(clippy::too_many_arguments)]
fn process_packet(
    input: &SessionInput,
    controller: &Arc<std::sync::Mutex<crate::input::InputController>>,
    revoked: &Arc<std::sync::atomic::AtomicBool>,
    socket: &UdpSocket,
    token: u64,
    bind_ip: IpAddr,
    packet: &[u8],
    from: std::net::SocketAddr,
    bridge: &tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) {
    let Some((hdr, payload)) = decode_packet(packet) else {
        return;
    };
    if hdr.token != token
        || !(crate::tailnet::is_tailnet_ip(from.ip())
            || (bind_ip.is_loopback() && from.ip().is_loopback()))
    {
        return;
    }
    match hdr.kind {
        PacketKind::Hello => {
            let ack = crate::udp_transport::encode_packet(PacketKind::HelloAck, 0, token, &[]);
            let _ = socket.send_to(&ack, from);
        }
        PacketKind::Ping => {
            let pong = crate::udp_transport::encode_packet(PacketKind::Pong, 0, token, payload);
            let _ = socket.send_to(&pong, from);
        }
        PacketKind::Input => {
            handle_input_packet(input, controller, revoked, payload, bridge);
        }
        _ => {}
    }
}

fn handle_input_packet(
    input: &SessionInput,
    controller: &Arc<std::sync::Mutex<crate::input::InputController>>,
    revoked: &Arc<std::sync::atomic::AtomicBool>,
    payload: &[u8],
    bridge: &tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) {
    // Fast reliable path: keys and self-contained clicks dispatch inline
    // exactly as the production network task fast path does.
    if input.try_fast_reliable_input(payload) {
        return;
    }
    // Motion and wheel input is dispatched inline under the controller lock:
    // this thread is the only UDP input receiver when active, so no lane
    // queue can hold older events of these kinds and inline dispatch cannot
    // reorder them. Blocking briefly on contention is exactly what the
    // production input workers do and keeps the socket draining in order.
    if matches!(payload.first(), Some(1 | 4 | 14)) && !revoked.load(Ordering::Acquire) {
        let lane = InputLane::PointerMotion;
        let mut guard = controller.lock().unwrap_or_else(|e| e.into_inner());
        if revoked.load(Ordering::Acquire) {
            return;
        }
        if let Err(error) = dispatch_locked(&mut guard, payload, lane) {
            tracing::warn!(error = %error, "input thread dispatch rejected");
        }
        return;
    }
    // Admit directly into the production lanes synchronously: a bounded lane
    // is essentially never full for input-rate traffic, so the fallback
    // bridge hop (an extra task wake) applies only to genuinely exceptional
    // packets instead of every wheel/gamepad event.
    if input.try_send_sync(bytes::Bytes::copy_from_slice(payload), false) {
        return;
    }
    let _ = bridge.send(payload.to_vec());
}
