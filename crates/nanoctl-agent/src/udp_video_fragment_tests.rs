use super::tests::fec_recover_chunks;
use super::*;
use std::hint::black_box;

fn legacy_fragment_with_sent_ms(
    seq: u32,
    is_keyframe: bool,
    data: &[u8],
    chunk: usize,
    sent_ms: u64,
) -> Vec<Bytes> {
    let parts = data.len().div_ceil(chunk).max(1) as u16;
    let timestamped = is_keyframe || seq.is_multiple_of(16);
    let mut base_flags = if is_keyframe { VIDEO_FLAG_KEYFRAME } else { 0 };
    if parts > 1 {
        base_flags |= VIDEO_FLAG_FRAGMENTED;
    }
    let mut messages = Vec::with_capacity(usize::from(parts));
    for part in 0..parts {
        let start = usize::from(part) * chunk;
        let end = (start + chunk).min(data.len());
        let include_timestamp = timestamped && (part == 0 || part + 1 == parts);
        let flags = if include_timestamp {
            base_flags | VIDEO_FLAG_TIMESTAMP
        } else {
            base_flags
        };
        let mut header = 5 + usize::from(include_timestamp) * 8;
        if parts > 1 {
            header += 4;
        }
        let mut msg = Vec::with_capacity(end - start + header);
        msg.extend_from_slice(&seq.to_le_bytes());
        msg.push(flags);
        if parts > 1 {
            msg.extend_from_slice(&part.to_le_bytes());
            msg.extend_from_slice(&parts.to_le_bytes());
        }
        if include_timestamp {
            msg.extend_from_slice(&sent_ms.to_le_bytes());
        }
        msg.extend_from_slice(&data[start..end]);
        messages.push(Bytes::from(msg));
    }
    messages
}

fn coalesced_fragment_with_sent_ms(
    seq: u32,
    is_keyframe: bool,
    data: &[u8],
    chunk: usize,
    sent_ms: u64,
) -> Vec<Bytes> {
    let parts = data.len().div_ceil(chunk).max(1) as u16;
    let timestamped = is_keyframe || seq.is_multiple_of(16);
    let mut base_flags = if is_keyframe { VIDEO_FLAG_KEYFRAME } else { 0 };
    if parts > 1 {
        base_flags |= VIDEO_FLAG_FRAGMENTED;
    }
    let base_header = 5 + usize::from(parts > 1) * 4;
    let mut storage = bytes::BytesMut::with_capacity(
        usize::from(parts) * base_header
            + usize::from(timestamped) * 8 * usize::from(parts.min(2))
            + data.len(),
    );
    let mut messages = Vec::with_capacity(usize::from(parts));
    for part in 0..parts {
        let start = usize::from(part) * chunk;
        let end = (start + chunk).min(data.len());
        let include_timestamp = timestamped && (part == 0 || part + 1 == parts);
        let flags = if include_timestamp {
            base_flags | VIDEO_FLAG_TIMESTAMP
        } else {
            base_flags
        };
        storage.extend_from_slice(&seq.to_le_bytes());
        storage.extend_from_slice(&[flags]);
        if parts > 1 {
            storage.extend_from_slice(&part.to_le_bytes());
            storage.extend_from_slice(&parts.to_le_bytes());
        }
        if include_timestamp {
            storage.extend_from_slice(&sent_ms.to_le_bytes());
        }
        storage.extend_from_slice(&data[start..end]);
        messages.push(storage.split().freeze());
    }
    messages
}

fn streaming_fragments_with_sent_ms(
    seq: u32,
    is_keyframe: bool,
    data: &[u8],
    chunk: usize,
    sent_ms: u64,
) -> Vec<Vec<u8>> {
    let fragmenter =
        VideoFragmenter::new_with_sent_ms_for_test(seq, is_keyframe, data, chunk, sent_ms);
    let mut scratch = Vec::with_capacity(VIDEO_FRAGMENT_HEADER_MAX_LEN + chunk);
    let mut messages = Vec::with_capacity(usize::from(fragmenter.parts()));
    for part in 0..fragmenter.parts() {
        fragmenter.write_part_into(part, &mut scratch);
        messages.push(scratch.clone());
    }
    messages
}

fn test_sent_ms(seq: u32, is_keyframe: bool) -> u64 {
    if is_keyframe || seq.is_multiple_of(16) {
        1_700_000_123_456
    } else {
        0
    }
}

fn assert_streaming_matches_independent_legacy(
    seq: u32,
    is_keyframe: bool,
    data: &[u8],
    chunk: usize,
) {
    let sent_ms = test_sent_ms(seq, is_keyframe);
    let expected = legacy_fragment_with_sent_ms(seq, is_keyframe, data, chunk, sent_ms);
    let actual = streaming_fragments_with_sent_ms(seq, is_keyframe, data, chunk, sent_ms);
    assert_eq!(actual.len(), expected.len());
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_eq!(
            actual.as_slice(),
            expected.as_ref(),
            "streaming fragments must be byte-identical, including timestamps"
        );
    }
}

fn assert_thread_allocation_counter_observes_control() {
    let before = crate::test_alloc::thread_allocation_snapshot();
    let controlled = Vec::<u8>::with_capacity(1);
    black_box(controlled.as_ptr());
    let after = crate::test_alloc::thread_allocation_snapshot();
    assert!(
        after > before,
        "the thread allocation counter must observe a control allocation"
    );
}

#[test]
fn video_fragmenter_matches_independent_wire_oracle_and_has_zero_steady_state_allocations() {
    assert_thread_allocation_counter_observes_control();
    let cases = [
        (0_u32, false, 0_usize),
        (1, false, 10),
        (16, false, 10),
        (16, false, 2 * UDP_VIDEO_CHUNK),
        (17, false, 2 * UDP_VIDEO_CHUNK),
        (32, true, 2 * UDP_VIDEO_CHUNK + 317),
        (32, true, 207_225),
        (33, false, 30_531),
        (48, false, 65_997),
        (64, true, 511_549),
    ];
    let mut scratch = Vec::with_capacity(VIDEO_FRAGMENT_HEADER_MAX_LEN + UDP_VIDEO_CHUNK);
    for (seq, key, len) in cases {
        let payload: Vec<u8> = (0..len)
            .map(|i| ((i.wrapping_mul(37) ^ seq as usize) & 0xff) as u8)
            .collect();
        assert_streaming_matches_independent_legacy(seq, key, &payload, UDP_VIDEO_CHUNK);

        let sent_ms = test_sent_ms(seq, key);
        let expected = legacy_fragment_with_sent_ms(seq, key, &payload, UDP_VIDEO_CHUNK, sent_ms);
        let fragmenter = VideoFragmenter::new_with_sent_ms_for_test(
            seq,
            key,
            &payload,
            UDP_VIDEO_CHUNK,
            sent_ms,
        );
        assert_eq!(usize::from(fragmenter.parts()), expected.len());
        let expected_wire: usize = expected
            .iter()
            .map(|message| message.len() + UDP_HEADER_LEN)
            .sum();
        assert_eq!(fragmenter.wire_bytes(), expected_wire);

        // Warm the exact write shape before asserting that the synchronous copy
        // path is allocation-free. Only these writes are measured; constructor,
        // socket, pool, repair, FEC, and statistics costs are outside this claim.
        for part in 0..fragmenter.parts() {
            fragmenter.write_datagram(part, 77, &mut scratch);
        }
        let before = crate::test_alloc::thread_allocation_snapshot();
        for part in 0..fragmenter.parts() {
            let chunk = fragmenter.write_datagram(part, 77, &mut scratch);
            let (header, message) = decode_packet(&scratch).unwrap();
            assert_eq!(header.kind, PacketKind::Video);
            assert_eq!(header.flags, u8::from(key));
            assert_eq!(header.token, 77);
            assert_eq!(message, expected[usize::from(part)].as_ref());
            assert_eq!(chunk, &message[fragmenter.header_len_for_part(part)..]);
        }
        let after = crate::test_alloc::thread_allocation_snapshot();
        assert_eq!(
            after - before,
            0,
            "warmed VideoFragmenter writes allocated during seq={seq} len={len}"
        );
    }
}

#[test]
fn video_fragmenter_production_constructor_writes_one_fresh_timestamp_per_frame() {
    let payload = vec![0x5a; 2 * UDP_VIDEO_CHUNK + 19];
    for (seq, is_keyframe, expect_timestamp) in
        [(1, false, false), (16, false, true), (17, true, true)]
    {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let fragmenter = VideoFragmenter::new(seq, is_keyframe, &payload, UDP_VIDEO_CHUNK);
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let mut first = Vec::new();
        let mut last = Vec::new();
        fragmenter.write_part_into(0, &mut first);
        fragmenter.write_part_into(fragmenter.parts() - 1, &mut last);
        if expect_timestamp {
            let timestamp_offset = 5 + usize::from(fragmenter.parts() > 1) * 4;
            let read_timestamp = |message: &[u8]| {
                u64::from_le_bytes(
                    message[timestamp_offset..timestamp_offset + 8]
                        .try_into()
                        .unwrap(),
                )
            };
            assert_ne!(first[4] & VIDEO_FLAG_TIMESTAMP, 0);
            let first_timestamp = read_timestamp(&first);
            let tolerance_ms = 1_000;
            assert!(
                (before.saturating_sub(tolerance_ms)..=after.saturating_add(tolerance_ms))
                    .contains(&first_timestamp),
                "timestamp {first_timestamp} outside constructor range {before}..={after}"
            );
            assert_ne!(last[4] & VIDEO_FLAG_TIMESTAMP, 0);
            assert_eq!(read_timestamp(&last), first_timestamp);
            let mut middle = Vec::new();
            fragmenter.write_part_into(1, &mut middle);
            assert_eq!(middle[4] & VIDEO_FLAG_TIMESTAMP, 0);
            let last_part = fragmenter.parts() - 1;
            let tail_len = payload.len() - usize::from(last_part) * UDP_VIDEO_CHUNK;
            assert_eq!(
                last.len(),
                fragmenter.header_len_for_part(last_part) + tail_len
            );
        } else {
            assert_eq!(first[4] & VIDEO_FLAG_TIMESTAMP, 0);
            assert_eq!(
                first.len(),
                fragmenter.header_len_for_part(0) + payload.len().min(UDP_VIDEO_CHUNK)
            );
        }
    }
}

fn observe_bytes(bytes: &[u8]) -> u64 {
    let mut acc = bytes.len() as u64;
    let mut chunks = bytes.chunks_exact(size_of::<u64>());
    for chunk in &mut chunks {
        acc = acc.rotate_left(7) ^ u64::from_le_bytes(chunk.try_into().unwrap());
    }
    let mut tail = 0_u64;
    for (index, byte) in chunks.remainder().iter().enumerate() {
        tail |= u64::from(*byte) << (index * 8);
    }
    black_box(acc ^ tail)
}

fn observe_slice(sink: &mut u64, bytes: &[u8]) {
    *sink = sink.wrapping_add(observe_bytes(black_box(bytes)));
}

fn benchmark_sent_ms(seq: u32, is_keyframe: bool) -> u64 {
    if is_keyframe || seq.is_multiple_of(16) {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or_default()
    } else {
        0
    }
}

fn time_fragment_path(iterations: usize, mut write_frame: impl FnMut(u32, &mut u64)) -> (f64, u64) {
    let mut sink = 0_u64;
    for i in 0..8_u32 {
        write_frame(1_000 + i, &mut sink);
    }
    black_box(sink);
    sink = 0;
    let started = Instant::now();
    for i in 0..iterations {
        write_frame(i as u32 + 1, &mut sink);
    }
    let elapsed = started.elapsed();
    (elapsed.as_secs_f64() * 1e6 / iterations as f64, sink)
}

fn measure_allocation_events(iterations: usize, mut write_frame: impl FnMut(u32, &mut u64)) -> u64 {
    let mut sink = 0_u64;
    let before = crate::test_alloc::thread_allocation_snapshot();
    for i in 0..iterations {
        write_frame(i as u32 + 1, &mut sink);
    }
    let after = crate::test_alloc::thread_allocation_snapshot();
    black_box(sink);
    after - before
}

#[test]
fn benchmark_video_fragmentation_realistic_gaming_workloads() {
    let profiles = [
        ("1080p60-keyframe", true, 207_225_usize, 120_usize),
        ("1080p60-delta", false, 30_531_usize, 600_usize),
        ("4k60-keyframe", true, 511_549_usize, 120_usize),
        ("4k60-delta", false, 65_997_usize, 600_usize),
    ];
    let mut scratch = Vec::with_capacity(VIDEO_FRAGMENT_HEADER_MAX_LEN + UDP_VIDEO_CHUNK);
    for (name, is_key, size, iterations) in profiles {
        let payload: Vec<u8> = (0..size)
            .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
            .collect();
        let parts = size.div_ceil(UDP_VIDEO_CHUNK).max(1);
        if size == 511_549 {
            assert_eq!(parts, 441, "511549 payload bytes make 441 wire parts");
        }
        assert_streaming_matches_independent_legacy(33, is_key, &payload, UDP_VIDEO_CHUNK);

        // Time without allocation-count instrumentation. The counting guard also
        // prevents this benchmark from racing another test's measurement scope.
        let (legacy_us, legacy_sink) = {
            let _counting = crate::test_alloc::AllocationCountingGuard::disabled();
            time_fragment_path(iterations, |seq, sink| {
                let sent_ms = benchmark_sent_ms(seq, is_key);
                let messages =
                    legacy_fragment_with_sent_ms(seq, is_key, &payload, UDP_VIDEO_CHUNK, sent_ms);
                for message in &messages {
                    observe_slice(sink, message);
                }
            })
        };
        let (coalesced_us, coalesced_sink) = {
            let _counting = crate::test_alloc::AllocationCountingGuard::disabled();
            time_fragment_path(iterations, |seq, sink| {
                let sent_ms = benchmark_sent_ms(seq, is_key);
                let messages = coalesced_fragment_with_sent_ms(
                    seq,
                    is_key,
                    &payload,
                    UDP_VIDEO_CHUNK,
                    sent_ms,
                );
                for message in &messages {
                    observe_slice(sink, message);
                }
            })
        };
        let (streaming_us, streaming_sink) = {
            let _counting = crate::test_alloc::AllocationCountingGuard::disabled();
            time_fragment_path(iterations, |seq, sink| {
                let fragmenter = VideoFragmenter::new(seq, is_key, &payload, UDP_VIDEO_CHUNK);
                for part in 0..fragmenter.parts() {
                    fragmenter.write_part_into(part, &mut scratch);
                    observe_slice(sink, &scratch);
                }
            })
        };
        black_box((legacy_sink, coalesced_sink, streaming_sink));

        // Allocation instrumentation is deliberately outside the timed regions.
        let allocation_iterations = 4_usize;
        let legacy_allocations = measure_allocation_events(allocation_iterations, |seq, sink| {
            let sent_ms = benchmark_sent_ms(seq, is_key);
            let messages =
                legacy_fragment_with_sent_ms(seq, is_key, &payload, UDP_VIDEO_CHUNK, sent_ms);
            for message in &messages {
                observe_slice(sink, message);
            }
        });
        let coalesced_allocations =
            measure_allocation_events(allocation_iterations, |seq, sink| {
                let sent_ms = benchmark_sent_ms(seq, is_key);
                let messages = coalesced_fragment_with_sent_ms(
                    seq,
                    is_key,
                    &payload,
                    UDP_VIDEO_CHUNK,
                    sent_ms,
                );
                for message in &messages {
                    observe_slice(sink, message);
                }
            });
        let streaming_fragmenters: Vec<_> = (0..allocation_iterations)
            .map(|i| VideoFragmenter::new(i as u32 + 1, is_key, &payload, UDP_VIDEO_CHUNK))
            .collect();
        let streaming_allocations =
            measure_allocation_events(allocation_iterations, |seq, sink| {
                let fragmenter = &streaming_fragmenters[seq as usize - 1];
                for part in 0..fragmenter.parts() {
                    fragmenter.write_part_into(part, &mut scratch);
                    observe_slice(sink, &scratch);
                }
            });

        assert_eq!(
            legacy_allocations,
            (parts + 1) as u64 * allocation_iterations as u64,
            "legacy fragmentation allocates one outer Vec plus one Vec per part"
        );
        assert_eq!(
            streaming_allocations, 0,
            "warmed streaming fragment writes must allocate zero times"
        );
        println!(
            "[frag-perf] {name}: parts/frame={parts} legacy={legacy_us:.2}us ({:.1} alloc/f) | coalesced={coalesced_us:.2}us ({:.1} alloc/f) | streaming={streaming_us:.2}us ({:.1} alloc/f)",
            legacy_allocations as f64 / allocation_iterations as f64,
            coalesced_allocations as f64 / allocation_iterations as f64,
            streaming_allocations as f64 / allocation_iterations as f64,
        );
    }
}

async fn receive_udp_packet(client: &UdpSocket) -> (PacketHeader, Vec<u8>) {
    let mut buf = [0_u8; 2048];
    let (len, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
        .await
        .expect("timed out waiting for a UDP packet")
        .unwrap();
    let (header, payload) = decode_packet(&buf[..len]).expect("received malformed UDP packet");
    (header, payload.to_vec())
}

#[tokio::test]
async fn video_fragmenter_send_video_boundary_preserves_wire_repair_and_fec_bytes() {
    let host = Arc::new(
        bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .unwrap(),
    );
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
    let token = 0x4f43_4954_4553_5453_u64;
    let sink = UdpVideoSink::new(host, peer_addr, token);
    sink.set_peer_caps(UDP_CAP_VIDEO_FEC);

    for (seq, payload_len, label) in [
        (32_u32, 2 * UDP_VIDEO_CHUNK, "exact chunk boundary"),
        (33, 2 * UDP_VIDEO_CHUNK + 317, "short tail"),
    ] {
        let payload: Vec<u8> = (0..payload_len)
            .map(|i| ((i.wrapping_mul(41) ^ seq as usize ^ (i >> 3)) & 0xff) as u8)
            .collect();
        let fragmenter = VideoFragmenter::new(seq, true, &payload, UDP_VIDEO_CHUNK);
        let parts = usize::from(fragmenter.parts());
        assert_eq!(parts, payload_len.div_ceil(UDP_VIDEO_CHUNK));
        sink.start_video_frame(fragmenter.wire_bytes(), 20_000, true);

        let mut scratch = Vec::with_capacity(VIDEO_FRAGMENT_HEADER_MAX_LEN + UDP_VIDEO_CHUNK);
        let mut expected_messages = Vec::with_capacity(parts);
        for part in 0..fragmenter.parts() {
            fragmenter.write_part_into(part, &mut scratch);
            expected_messages.push(scratch.clone());
            assert!(
                sink.send_video(&scratch, true).await.unwrap(),
                "loopback peer must accept the video datagram"
            );
            // The writer reuses this storage immediately after send_video returns.
            // Force every byte stale so retained wire, repair, or FEC references
            // cannot accidentally keep passing the boundary test.
            scratch.fill(0xa5);
        }
        assert!(scratch.iter().all(|byte| *byte == 0xa5));
        sink.finish_video_frame();

        const EXPECTED_PARITY_COUNT: usize = 2;
        let mut video_messages: Vec<Option<Vec<u8>>> = vec![None; parts];
        let mut parity_packets: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut parity_wire_bytes = 0_u64;
        for _ in 0..parts + EXPECTED_PARITY_COUNT {
            let (header, packet_payload) = receive_udp_packet(&client).await;
            assert_eq!(header.token, token);
            assert_eq!(header.flags, 1);
            match header.kind {
                PacketKind::Video => {
                    let parsed = parse_video_fragment_header(&packet_payload)
                        .map(|(wire_seq, wire_key, part, wire_parts, _)| {
                            (wire_seq, wire_key, part, wire_parts)
                        })
                        .expect("video fragment must parse");
                    assert_eq!(parsed.0, seq);
                    assert!(parsed.1);
                    assert_eq!(usize::from(parsed.3), parts);
                    let part = usize::from(parsed.2);
                    assert!(part < parts);
                    assert!(
                        video_messages[part].is_none(),
                        "duplicate video part {part}"
                    );
                    video_messages[part] = Some(packet_payload);
                }
                PacketKind::VideoFec => {
                    assert!(packet_payload.len() > VIDEO_FEC_HEADER_LEN);
                    assert_eq!(
                        u32::from_le_bytes(packet_payload[0..4].try_into().unwrap()),
                        seq
                    );
                    assert_eq!(packet_payload[4], VIDEO_FEC_FLAG | 1);
                    assert_eq!(
                        u16::from_le_bytes(packet_payload[7..9].try_into().unwrap()),
                        parts as u16
                    );
                    assert_eq!(usize::from(packet_payload[9]), EXPECTED_PARITY_COUNT);
                    let index =
                        usize::from(u16::from_le_bytes(packet_payload[5..7].try_into().unwrap()));
                    assert!(index < EXPECTED_PARITY_COUNT);
                    assert!(
                        !parity_packets
                            .iter()
                            .any(|(existing, _)| *existing == index),
                        "duplicate parity shard {index}"
                    );
                    parity_wire_bytes += (UDP_HEADER_LEN + packet_payload.len()) as u64;
                    parity_packets.push((index, packet_payload));
                }
                other => panic!("unexpected packet kind {other:?}"),
            }
        }
        assert_eq!(parity_packets.len(), EXPECTED_PARITY_COUNT);
        assert_eq!(sink.take_fec_bytes(), parity_wire_bytes);
        for (part, expected) in expected_messages.iter().enumerate() {
            assert_eq!(
                video_messages[part].as_deref(),
                Some(expected.as_slice()),
                "{label}: socket bytes for part {part} changed after scratch overwrite"
            );
        }

        let original_chunks: Vec<Vec<u8>> = expected_messages
            .iter()
            .map(|message| {
                parse_video_fragment_header(message)
                    .expect("expected fragment must parse")
                    .4
                    .to_vec()
            })
            .collect();
        if payload_len % UDP_VIDEO_CHUNK == 0 {
            assert!(
                original_chunks
                    .iter()
                    .all(|chunk| chunk.len() == UDP_VIDEO_CHUNK),
                "exact-boundary frame must contain only full chunks"
            );
        } else {
            assert!(
                original_chunks[..original_chunks.len() - 1]
                    .iter()
                    .all(|chunk| chunk.len() == UDP_VIDEO_CHUNK)
            );
            assert_eq!(original_chunks.last().unwrap().len(), 317);
        }

        // Repair requests must return the exact bytes retained before the scratch
        // overwrite, including the short tail part.
        let stride = (parts - 1).max(1);
        let requested_parts: Vec<usize> = (0..parts).step_by(stride).collect();
        let mut request = seq.to_le_bytes().to_vec();
        for part in &requested_parts {
            request.extend_from_slice(&(*part as u16).to_le_bytes());
        }
        sink.resend_video(&request, Instant::now()).await;
        let mut repaired: Vec<Option<Vec<u8>>> = vec![None; parts];
        for _ in 0..requested_parts.len() {
            let (header, repair_payload) = receive_udp_packet(&client).await;
            assert_eq!(header.kind, PacketKind::Video);
            assert_eq!(header.token, token);
            let parsed = parse_video_fragment_header(&repair_payload)
                .map(|(wire_seq, _, part, _, _)| (wire_seq, part))
                .expect("repair fragment must parse");
            assert_eq!(parsed.0, seq);
            let part = usize::from(parsed.1);
            assert!(requested_parts.contains(&part));
            repaired[part] = Some(repair_payload);
        }
        let expected_repair_bytes: usize = requested_parts
            .iter()
            .map(|part| expected_messages[*part].len() + UDP_HEADER_LEN)
            .sum();
        assert_eq!(sink.take_repair_bytes(), expected_repair_bytes as u64);
        for part in requested_parts.iter().copied() {
            assert_eq!(
                repaired[part].as_deref(),
                Some(expected_messages[part].as_slice()),
                "{label}: repaired bytes for part {part} changed after scratch overwrite"
            );
        }

        // Drop the same boundary parts from the data shard set and recover the
        // original encoded payload bit-for-bit from the parity emitted by the
        // production send path.
        let parity_count = usize::from(parity_packets[0].1[9]);
        let received_data: Vec<Option<Vec<u8>>> = original_chunks
            .iter()
            .enumerate()
            .map(|(part, chunk)| (!requested_parts.contains(&part)).then(|| chunk.clone()))
            .collect();
        let received_parity: Vec<(usize, Vec<u8>)> = parity_packets
            .iter()
            .map(|(index, packet)| (*index, packet[VIDEO_FEC_HEADER_LEN..].to_vec()))
            .collect();
        let recovered = fec_recover_chunks(parts, parity_count, &received_data, &received_parity)
            .expect("production parity must recover the dropped boundary shards");
        assert_eq!(recovered, original_chunks, "{label}: FEC chunks differ");
        assert_eq!(
            recovered.concat(),
            payload,
            "{label}: recovered payload differs"
        );
    }
}

#[cfg(feature = "udp")]
/// Supply one real encoded keyframe from media-bench --frames 1 --bitstream-out.
/// Measure the arrival of the last data fragment, before decode or display.
#[tokio::test]
#[ignore = "release benchmark, requires NANOCTL_BENCH_KEYFRAME"]
async fn benchmark_startup_delivery() {
    let path = std::env::var("NANOCTL_BENCH_KEYFRAME").unwrap();
    let data = std::fs::read(&path).unwrap();
    assert!(data.len() > UdpPacer::INITIAL_KEYFRAME_BURST_BYTES);
    for (mbps, rtt_ms) in [(1000, 1), (100, 2), (100, 10), (25, 30), (3, 60)] {
        let mut samples = [Vec::new(), Vec::new()];
        for _ in 0..5 {
            let mut parity = None;
            for (index, times) in samples.iter_mut().enumerate() {
                let (elapsed, fec) = tokio::time::timeout(
                    Duration::from_secs(5),
                    startup_delivery(&data, index == 1, mbps, Duration::from_millis(rtt_ms)),
                )
                .await
                .unwrap();
                assert_eq!(*parity.get_or_insert(fec), fec);
                times.push(elapsed);
            }
        }
        let [before, after] = samples.map(|mut times| {
            times.sort_unstable();
            times[times.len() / 2].as_secs_f64() * 1_000.0
        });
        println!(
            "{path} {mbps} Mbps {rtt_ms}ms RTT, median {before:.2} -> {after:.2} ms ({:.1}x)",
            before / after
        );
    }
}

#[cfg(feature = "udp")]
async fn startup_delivery(
    data: &[u8],
    progress: bool,
    mbps: u64,
    rtt: Duration,
) -> (Duration, u64) {
    let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let session = UdpHostSession::start(
        addr,
        &["h264".into()],
        false,
        false,
        false,
        None,
        tokio::sync::mpsc::channel(8).0,
    )
    .await
    .unwrap();
    let client = Arc::new(bind_udp_socket(addr).await.unwrap());
    client
        .connect(SocketAddr::new(addr, session.port()))
        .await
        .unwrap();
    let caps = UDP_CAP_VIDEO_FEC
        | UDP_CAP_CONNECTED_KEYFRAME
        | if progress { UDP_CAP_VIDEO_PROGRESS } else { 0 };
    client
        .send(&encode_packet(PacketKind::Hello, caps, session.token, &[]))
        .await
        .unwrap();
    let mut ack = [0; UDP_HEADER_LEN];
    let len = client.recv(&mut ack).await.unwrap();
    let (header, _) = decode_packet(&ack[..len]).unwrap();
    assert_eq!(header.kind, PacketKind::HelloAck);
    assert_eq!(header.flags, caps);
    let sink = &session.test_sink;
    let frame = VideoFragmenter::new(1, true, data, UDP_VIDEO_CHUNK);
    let start = Instant::now();
    let send = async {
        sink.start_video_frame(frame.wire_bytes(), 2_000, true);
        let sent = sink.send_video_fragmenter(&frame).await.unwrap().unwrap();
        sink.finish_video_frame();
        assert_eq!(sent, frame.wire_bytes() as u64);
    };
    let receive = async {
        let mut pending = tokio::task::JoinSet::new();
        let mut buf = [0; 1500];
        let mut assembled = Vec::with_capacity(data.len());
        let mut departure = start;
        for count in 1..=frame.parts() {
            let n = client.recv(&mut buf).await.unwrap();
            // FIFO serialization plus one-way propagation. Queue receipts
            // independently so waiting for an ACK never stalls the receiver.
            departure = departure.max(Instant::now())
                + Duration::from_nanos((n as u64 + 28) * 8_000 / mbps);
            let (header, video) = decode_packet(&buf[..n]).unwrap();
            assert_eq!(header.kind, PacketKind::Video);
            assert_eq!(header.flags & UDP_VIDEO_REQUEST_PROGRESS != 0, progress);
            assert_eq!(u16::from_le_bytes([video[5], video[6]]), count - 1);
            assembled.extend_from_slice(&video[frame.header_len_for_part(count - 1)..]);
            if progress && count < frame.parts() && count.is_multiple_of(VIDEO_PROGRESS_INTERVAL) {
                let mut receipt = [0; 6];
                receipt[..4].copy_from_slice(&video[..4]);
                receipt[4..].copy_from_slice(&count.to_le_bytes());
                let packet = encode_packet(PacketKind::VideoProgress, 0, header.token, &receipt);
                let due = departure + rtt;
                let socket = client.clone();
                pending.spawn(async move {
                    tokio::time::sleep_until(due.into()).await;
                    socket.send(&packet).await.unwrap();
                });
            }
        }
        assert_eq!(assembled, data);
        let arrival = departure + rtt / 2 - start;
        while let Some(result) = pending.join_next().await {
            result.unwrap();
        }
        arrival
    };
    let ((), elapsed) = tokio::join!(send, receive);
    let fec = sink.take_fec_bytes();
    session.close().await;
    (elapsed, fec)
}
