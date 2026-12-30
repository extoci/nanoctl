//! Per-message Windows UDP segmentation. Audio and input share the socket,
//! so never set a socket-wide segment size.
use super::*;
use std::os::windows::io::AsRawSocket;
use windows_sys::Win32::Networking::WinSock::{
    CMSGHDR, IPPROTO_UDP, UDP_SEND_MSG_SIZE, WSABUF, WSAMSG, WSASendMsg, getsockopt,
};

/// Most of the saving is there by 16 packets, and one group stays under 20 KB.
const MAX_GROUP: u16 = 16;

pub(super) fn supported(socket: &UdpSocket) -> bool {
    let mut value = 0u32;
    let mut len = size_of::<u32>() as i32;
    // SAFETY: the live socket and output DWORD are valid for this synchronous query.
    unsafe {
        getsockopt(
            socket.as_raw_socket() as _,
            IPPROTO_UDP,
            UDP_SEND_MSG_SIZE,
            (&raw mut value).cast(),
            &mut len,
        ) == 0
    }
}

// WSA_CMSG_LEN excludes trailing alignment padding. Control.len includes it.
#[repr(C)]
struct Control {
    header: CMSGHDR,
    segment: u32,
    #[cfg(target_pointer_width = "64")]
    padding: u32,
}

fn send_group(
    socket: &UdpSocket,
    peer: SocketAddr,
    bytes: &[u8],
    stride: usize,
) -> std::io::Result<()> {
    let peer = socket2::SockAddr::from(peer);
    let mut control = Control {
        header: CMSGHDR {
            cmsg_len: size_of::<CMSGHDR>() + size_of::<u32>(),
            cmsg_level: IPPROTO_UDP,
            cmsg_type: UDP_SEND_MSG_SIZE,
        },
        segment: stride as u32,
        #[cfg(target_pointer_width = "64")]
        padding: 0,
    };
    let mut data = WSABUF {
        len: bytes.len() as u32,
        buf: bytes.as_ptr().cast_mut(),
    };
    let message = WSAMSG {
        name: peer.as_ptr().cast_mut().cast(),
        namelen: peer.len(),
        lpBuffers: &mut data,
        dwBufferCount: 1,
        Control: WSABUF {
            len: size_of::<Control>() as u32,
            buf: (&raw mut control).cast(),
        },
        dwFlags: 0,
    };
    let mut sent = 0;
    // SAFETY: the socket is nonblocking. Without OVERLAPPED the call borrows
    // all send buffers only until it returns. Winsock reads the input buffers.
    let result = unsafe {
        WSASendMsg(
            socket.as_raw_socket() as _,
            &message,
            0,
            &mut sent,
            std::ptr::null_mut(),
            None,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if sent as usize != bytes.len() {
        return Err(std::io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

impl UdpVideoSink {
    pub(super) async fn send_ready_group(
        &self,
        frame: &VideoFragmenter<'_>,
        first: u16,
        peer: SocketAddr,
        packet: &mut PooledUdpPacket<'_>,
    ) -> std::io::Result<u16> {
        // The timestamped first packet and the shorter tail take the regular path.
        if first == 0 || frame.chunk != UDP_VIDEO_CHUNK {
            return Ok(0);
        }
        let stride = UDP_HEADER_LEN + frame.header_len_for_part(first) + frame.chunk;
        // Never wait to form a group. Take what the pacer would release right now.
        let count = self.pacing.lock().unwrap().take_ready(
            stride,
            (frame.parts() - first - 1).min(MAX_GROUP),
            Instant::now(),
        );
        if count == 0 {
            return Ok(0);
        }
        let bytes = packet.bytes.as_mut().unwrap();
        let total = stride * usize::from(count);
        frame.write_datagram(first, self.token, bytes);
        bytes.reserve(total - stride);
        for part in first + 1..first + count {
            bytes.extend_from_within(..UDP_HEADER_LEN);
            frame.append_part_into(part, frame.part_payload(part), bytes);
        }
        if let Err(error) = send_group(&self.socket, peer, bytes, stride) {
            if error.kind() == std::io::ErrorKind::WriteZero {
                return Err(error);
            }
            for (part, packet) in (first..).zip(bytes.chunks_exact(stride)) {
                send_datagram_fast(&self.socket, packet, peer).await?;
                self.repair.lock().unwrap().remember_part(
                    frame.seq,
                    part,
                    usize::from(frame.parts()),
                    &packet[UDP_HEADER_LEN..],
                    Instant::now(),
                );
            }
            // The same packets went out one at a time, so Windows refused the
            // grouping itself. A full socket buffer is only temporary.
            if error.kind() != std::io::ErrorKind::WouldBlock {
                self.segment_video.store(false, Ordering::Relaxed);
            }
            return Ok(count);
        }
        let now = Instant::now();
        let mut cache = self.repair.lock().unwrap();
        for (part, packet) in (first..).zip(bytes.chunks_exact(stride)) {
            cache.remember_part(
                frame.seq,
                part,
                usize::from(frame.parts()),
                &packet[UDP_HEADER_LEN..],
                now,
            );
        }
        Ok(count)
    }
}

#[tokio::test]
async fn segmented_delta_preserves_packet_boundaries_timestamps_and_repairs() {
    let host = Arc::new(
        bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .unwrap(),
    );
    if !supported(&host) {
        return;
    }
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
    let sink = UdpVideoSink::new(host, peer, 77);
    sink.segment_video.store(true, Ordering::Relaxed);
    let data: Vec<_> = (0..UDP_VIDEO_CHUNK * 9 + 173).map(|i| i as u8).collect();
    let frame = VideoFragmenter::new_with_sent_ms_for_test(16, false, &data, UDP_VIDEO_CHUNK, 1234);
    sink.start_video_frame(frame.wire_bytes(), 100_000, false);
    sink.pacing.lock().unwrap().tokens = frame.wire_bytes() as f64;
    assert_eq!(
        sink.send_video_fragmenter(&frame).await.unwrap(),
        Some(frame.wire_bytes() as u64)
    );
    assert!(
        sink.segment_video.load(Ordering::Relaxed),
        "Windows rejected segmentation"
    );
    let now = Instant::now();
    let cache = sink
        .repair
        .lock()
        .unwrap()
        .requested(&frame.seq.to_le_bytes(), now, now);
    let mut repairs = cache.iter();
    let mut buf = [0; 8192];
    let mut expected = Vec::new();
    for part in 0..frame.parts() {
        frame.write_datagram(part, 77, &mut expected);
        let (size, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..size], expected);
        assert_eq!(repairs.next(), Some((part, &expected[UDP_HEADER_LEN..])));
    }
    assert!(repairs.next().is_none());
}

#[tokio::test]
async fn segmented_frames_match_individual_data_and_parity_after_loss() {
    let host = Arc::new(
        bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .unwrap(),
    );
    if !supported(&host) {
        return;
    }
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
    let sink = UdpVideoSink::new(host, peer, 77);
    sink.set_peer_caps(UDP_CAP_VIDEO_FEC);
    sink.note_repair_request(Instant::now());
    let data: Vec<_> = (0..UDP_VIDEO_CHUNK * 13 + 173)
        .map(|i| (i ^ (i >> 7)) as u8)
        .collect();
    for (seq, key, parity) in [(16, false, 2), (17, true, 3)] {
        let frame =
            VideoFragmenter::new_with_sent_ms_for_test(seq, key, &data, UDP_VIDEO_CHUNK, 1234);
        let mut reference = Vec::new();
        for grouped in [false, true] {
            sink.segment_video.store(grouped, Ordering::Relaxed);
            sink.start_video_frame(frame.wire_bytes(), 100_000, key);
            sink.pacing.lock().unwrap().tokens = 32_000.0;
            let sent = sink.send_video_fragmenter(&frame).await.unwrap();
            sink.finish_video_frame();
            assert_eq!(sent, Some(frame.wire_bytes() as u64));
            assert_eq!(sink.segment_video.load(Ordering::Relaxed), grouped);
            let mut packets = Vec::new();
            for _ in 0..frame.parts() + parity {
                let mut buf = [0; 8192];
                let (size, _) =
                    tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
                        .await
                        .unwrap()
                        .unwrap();
                packets.push(buf[..size].to_vec());
            }
            assert_eq!(
                decode_packet(packets.last().unwrap()).unwrap().0.kind,
                PacketKind::VideoFec
            );
            if grouped {
                assert_eq!(packets, reference);
            } else {
                reference = packets;
            }
        }
    }
}
