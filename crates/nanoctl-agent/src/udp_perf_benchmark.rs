//! Microbenchmarks for the UDP packetization, FEC, repair-cache, and pacing hot
//! paths. These run as tests so CI exercises them, but meaningful numbers come
//! from `cargo test --release ... -- --nocapture --test-threads=1`.
use super::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

static ALLOC_EVENTS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static THREAD_ALLOC_EVENTS: Cell<u64> = const { Cell::new(0) };
}

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = THREAD_ALLOC_EVENTS.try_with(|events| events.set(events.get() + 1));
        ALLOC_EVENTS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOCATOR: CountingAllocator = CountingAllocator;

fn allocation_snapshot() -> (u64, u64) {
    (
        ALLOC_EVENTS.load(Ordering::Relaxed),
        ALLOC_BYTES.load(Ordering::Relaxed),
    )
}

#[test]
fn gamepad_feedback_encoding_has_no_steady_state_allocations() {
    let pool = Mutex::new(Vec::new());
    let session_id: u64 = 1;
    for slot in 0..4 {
        for feedback in [
            FeedbackMessage::Rumble {
                slot,
                low_frequency: 0x1234,
                high_frequency: 0xabcd,
                duration_ms: 100,
            },
            FeedbackMessage::Rumble {
                slot,
                low_frequency: 0,
                high_frequency: 0,
                duration_ms: 0,
            },
            FeedbackMessage::TriggerRumble {
                slot,
                left: 0x3456,
                right: 0xef01,
            },
        ] {
            let expected = encode_feedback(&feedback).unwrap();
            // Prime the packet buffer and pool capacity before measuring.
            drop(encode_feedback_pooled_packet(&pool, session_id, 0, &feedback).unwrap());
            let before = THREAD_ALLOC_EVENTS.with(Cell::get);
            for seq in 1..=512_u32 {
                let packet =
                    encode_feedback_pooled_packet(&pool, session_id, seq, &feedback).unwrap();
                let (header, payload) = decode_packet(black_box(packet.as_slice())).unwrap();
                assert_eq!(header.kind, PacketKind::GamepadFeedback);
                assert_eq!(header.token, session_id);
                assert_eq!(&payload[..4], seq.to_le_bytes());
                assert_eq!(&payload[4..], expected);
            }
            let allocations = THREAD_ALLOC_EVENTS.with(Cell::get) - before;
            assert_eq!(
                allocations, 0,
                "feedback encoding must reuse the packet buffer"
            );
        }
    }
}

#[derive(Clone)]
struct BenchFrame {
    key: bool,
    messages: Vec<Bytes>,
    payload_bytes: usize,
}

fn make_frame(seq: u32, key: bool, payload_bytes: usize) -> BenchFrame {
    let parts = payload_bytes.div_ceil(UDP_VIDEO_CHUNK);
    let mut remaining = payload_bytes;
    let mut messages = Vec::with_capacity(parts);
    for part in 0..parts {
        let chunk_len = remaining.min(UDP_VIDEO_CHUNK);
        remaining -= chunk_len;
        let mut message = Vec::with_capacity(9 + chunk_len);
        message.extend_from_slice(&seq.to_le_bytes());
        message.push(2 | u8::from(key));
        message.extend_from_slice(&(part as u16).to_le_bytes());
        message.extend_from_slice(&(parts as u16).to_le_bytes());
        for i in 0..chunk_len {
            message.push((i.wrapping_mul(31) ^ part.wrapping_mul(17) ^ seq as usize) as u8);
        }
        messages.push(Bytes::from(message));
    }
    BenchFrame {
        key,
        messages,
        payload_bytes,
    }
}

fn gaming_1080p60_frames(count: usize) -> Vec<BenchFrame> {
    (0..count)
        .map(|frame| {
            let key = frame % 120 == 0;
            let size = if key {
                120_000 + (frame * 13_007) % 130_000
            } else {
                20_000 + (frame * 7_919) % 20_000
            };
            make_frame(frame as u32, key, size)
        })
        .collect()
}

fn gaming_4k60_frames(count: usize) -> Vec<BenchFrame> {
    (0..count)
        .map(|frame| {
            let key = frame % 120 == 0;
            let size = if key {
                400_000 + (frame * 17_711) % 200_000
            } else {
                45_000 + (frame * 9_973) % 40_000
            };
            make_frame(frame as u32, key, size)
        })
        .collect()
}

fn sized_corpus(key: bool, count: usize, min_size: usize, max_size: usize) -> Vec<BenchFrame> {
    let span = max_size - min_size + 1;
    (0..count)
        .map(|index| {
            let size = min_size + (index.wrapping_mul(48_271).wrapping_add(17)) % span;
            make_frame(10_000 + index as u32 + u32::from(key) * 20_000, key, size)
        })
        .collect()
}

fn packetize_and_fec(
    frame: &BenchFrame,
    parity_count: usize,
    acc: &mut VideoFecAccumulator,
    packet_pool: &Mutex<Vec<Vec<u8>>>,
) -> usize {
    let token = 0x5eed_5eed_5eed_5eed_u64;
    let flags = u8::from(frame.key);
    let mut wire_bytes = 0;
    let mut parity_packets = None;
    for message in &frame.messages {
        let datagram = encode_pooled_packet(packet_pool, PacketKind::Video, flags, token, message);
        wire_bytes += datagram.len();
        black_box(&datagram);
        if let Some((seq, key, part, parts, chunk)) = parse_video_fragment_header(message) {
            black_box(seq);
            black_box(key);
            parity_packets = acc.push_and_maybe_encode(seq, key, part, parts, chunk, parity_count);
        }
    }
    if let Some(batch) = parity_packets {
        for payload in batch.iter() {
            let datagram =
                encode_pooled_packet(packet_pool, PacketKind::VideoFec, flags, token, payload);
            wire_bytes += datagram.len();
            black_box(&datagram);
        }
        acc.recycle_parity_storage(batch.into_storage());
    }
    wire_bytes
}

#[derive(Default)]
struct Distribution {
    times_ms: Vec<f64>,
    allocations: Vec<u64>,
    bytes: usize,
    frames: usize,
}

impl Distribution {
    fn push(&mut self, time: Duration, allocations: u64, bytes: usize) {
        self.times_ms.push(time.as_secs_f64() * 1000.0);
        self.allocations.push(allocations);
        self.bytes += bytes;
        self.frames += 1;
    }

    fn finish(mut self) -> FinishedDistribution {
        self.times_ms.sort_by(f64::total_cmp);
        let pick = |pct: usize| {
            self.times_ms
                .get(self.times_ms.len().saturating_sub(1) * pct / 100)
                .copied()
                .unwrap_or(0.0)
        };
        let mean_ms = self.times_ms.iter().sum::<f64>() / self.times_ms.len().max(1) as f64;
        let mean_alloc = self.allocations.iter().sum::<u64>() as f64 / self.frames.max(1) as f64;
        let mean_bytes = self.bytes as f64 / self.frames.max(1) as f64;
        let gbps = if mean_ms > 0.0 {
            mean_bytes * 8.0 / (mean_ms / 1_000.0) / 1_000_000_000.0
        } else {
            0.0
        };
        FinishedDistribution {
            frames: self.frames,
            mean_ms,
            p50_ms: pick(50),
            p95_ms: pick(95),
            p99_ms: pick(99),
            mean_alloc,
            mean_bytes,
            gbps,
        }
    }
}

struct FinishedDistribution {
    frames: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    mean_alloc: f64,
    mean_bytes: f64,
    gbps: f64,
}

fn measure_packetize(
    label: &str,
    delta_loss_bps: u16,
    key_size: (usize, usize),
    delta_size: (usize, usize),
) -> (FinishedDistribution, FinishedDistribution) {
    let mut policy = VideoFecPolicy::default();
    let now = Instant::now();
    if delta_loss_bps > 0 {
        policy.note_repair_request(now);
        let lost = u32::from(delta_loss_bps);
        policy.note_link_stats(10_000 - lost, lost, now);
    }
    let mut acc = VideoFecAccumulator::default();
    let packet_pool = Mutex::new(Vec::new());
    let keyframes = sized_corpus(true, 96, key_size.0, key_size.1);
    let deltaframes = sized_corpus(false, 240, delta_size.0, delta_size.1);
    // Warm up the GF tables and steady-state capacities outside the measured region.
    for frame in keyframes
        .iter()
        .max_by_key(|frame| frame.messages.len())
        .into_iter()
        .chain(deltaframes.iter().max_by_key(|frame| frame.messages.len()))
    {
        let parity = policy.parity_count(frame.messages.len(), frame.key, now);
        black_box(packetize_and_fec(frame, parity, &mut acc, &packet_pool));
    }

    let mut keys = Distribution::default();
    let mut deltas = Distribution::default();
    for frame in keyframes.iter().chain(deltaframes.iter()) {
        let parity = policy.parity_count(frame.messages.len(), frame.key, now);
        let (before_events, _) = allocation_snapshot();
        let started = Instant::now();
        let bytes = packetize_and_fec(frame, parity, &mut acc, &packet_pool);
        let elapsed = started.elapsed();
        let (after_events, _) = allocation_snapshot();
        let allocations = after_events.saturating_sub(before_events);
        if frame.key {
            keys.push(elapsed, allocations, bytes);
        } else {
            deltas.push(elapsed, allocations, bytes);
        }
    }
    let keys = keys.finish();
    let deltas = deltas.finish();
    eprintln!(
        "[perf] {label} keyframes: frames={} mean={:.4}ms p50={:.4}ms p95={:.4}ms p99={:.4}ms throughput={:.2}Gbps alloc/frame={:.1} bytes/frame={:.0}",
        keys.frames,
        keys.mean_ms,
        keys.p50_ms,
        keys.p95_ms,
        keys.p99_ms,
        keys.gbps,
        keys.mean_alloc,
        keys.mean_bytes
    );
    eprintln!(
        "[perf] {label} deltas: frames={} mean={:.4}ms p50={:.4}ms p95={:.4}ms p99={:.4}ms throughput={:.2}Gbps alloc/frame={:.1} bytes/frame={:.0}",
        deltas.frames,
        deltas.mean_ms,
        deltas.p50_ms,
        deltas.p95_ms,
        deltas.p99_ms,
        deltas.gbps,
        deltas.mean_alloc,
        deltas.mean_bytes
    );
    (keys, deltas)
}

fn measure_repair_cache(label: &str, frames: &[BenchFrame]) {
    let mut cache = VideoRepairCache::default();
    let now = Instant::now();
    // Prime enough sustained traffic to fill and wrap the bounded slab ring;
    // measurements represent steady state rather than one-time slab growth.
    for _ in 0..3 {
        for frame in frames {
            for message in &frame.messages {
                cache.remember(message, now);
            }
        }
    }
    let mut remember = Distribution::default();
    for frame in frames {
        let (before_events, _) = allocation_snapshot();
        let started = Instant::now();
        for message in &frame.messages {
            cache.remember(message, now);
        }
        let elapsed = started.elapsed();
        let (after_events, _) = allocation_snapshot();
        remember.push(
            elapsed,
            after_events.saturating_sub(before_events),
            frame.payload_bytes,
        );
    }
    let remember = remember.finish();
    let warm_seq = frames.len() as u32 - 1;
    let warm = cache.requested(&warm_seq.to_le_bytes(), now, now);
    black_box(&warm);
    cache.recycle_requested(warm);
    let mut lookup_times = Vec::new();
    let mut lookup_allocs = Vec::new();
    for (index, frame) in frames.iter().enumerate().step_by(7) {
        let seq = index as u32;
        let parts = frame.messages.len().min(REPAIR_MAX_PARTS);
        let mut request = seq.to_le_bytes().to_vec();
        for part in (0..parts).step_by(3) {
            request.extend_from_slice(&(part as u16).to_le_bytes());
        }
        let (before_events, _) = allocation_snapshot();
        let started = Instant::now();
        let messages = cache.requested(&request, now, now);
        let elapsed = started.elapsed();
        let (after_events, _) = allocation_snapshot();
        black_box(&messages);
        cache.recycle_requested(messages);
        lookup_times.push(elapsed.as_secs_f64() * 1_000_000.0);
        lookup_allocs.push(after_events.saturating_sub(before_events));
    }
    lookup_times.sort_by(f64::total_cmp);
    let lookup_p95 = lookup_times
        .get(lookup_times.len().saturating_sub(1) * 95 / 100)
        .copied()
        .unwrap_or(0.0);
    let lookup_mean_alloc =
        lookup_allocs.iter().sum::<u64>() as f64 / lookup_allocs.len().max(1) as f64;
    eprintln!(
        "[perf] {label} repair-cache: remember mean={:.4}ms p50={:.4}ms p95={:.4}ms p99={:.4}ms alloc/frame={:.1}; nack_lookup_p95={:.2}us lookup_alloc={:.1} cache_bytes={}",
        remember.mean_ms,
        remember.p50_ms,
        remember.p95_ms,
        remember.p99_ms,
        remember.mean_alloc,
        lookup_p95,
        lookup_mean_alloc,
        cache.bytes
    );
}

fn measure_pacer(label: &str, frames: &[BenchFrame], target_kbps: u32) {
    let start = Instant::now();
    let mut now = start;
    let mut pacer = UdpPacer::new(now);
    let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17;
    let mut times = Vec::with_capacity(frames.len());
    let mut operations = 0_u64;
    let mut simulated = Duration::ZERO;
    for frame in frames {
        let wire_bytes = frame.messages.len() * datagram;
        let started_cpu = Instant::now();
        pacer.start_frame(wire_bytes, target_kbps, frame.key, now);
        for _ in 0..frame.messages.len() {
            loop {
                operations += 1;
                let delay = pacer.delay_for(datagram, now);
                if delay.is_zero() {
                    break;
                }
                simulated += delay;
                now += delay;
            }
        }
        pacer.finish_frame(now);
        times.push(started_cpu.elapsed().as_secs_f64() * 1_000_000.0);
    }
    times.sort_by(f64::total_cmp);
    let p95 = times
        .get(times.len().saturating_sub(1) * 95 / 100)
        .copied()
        .unwrap_or(0.0);
    eprintln!(
        "[perf] {label} pacer: cpu_p95={:.2}us/frame calls/frame={:.1} simulated={:.2}ms",
        p95,
        operations as f64 / frames.len().max(1) as f64,
        simulated.as_secs_f64() * 1000.0
    );
}

fn measure_lossy_side_traffic() {
    let mut allocations = 0_u64;
    let mut elapsed = Duration::ZERO;
    let token = 7;
    let packet_pool = Mutex::new(Vec::new());
    for seq in 0..180_u32 {
        let (before_events, _) = allocation_snapshot();
        let started = Instant::now();
        // Worst-case interactive second: one 20 ms Opus packet and roughly two
        // input updates per 60 fps frame share the same UDP socket.
        let audio = encode_audio_pooled_packet(&packet_pool, token, seq, seq * 960, &[0xaa; 240]);
        black_box(&audio);
        for input_seq in 0..2_u32 {
            let input = encode_pooled_packet(
                &packet_pool,
                PacketKind::Input,
                0,
                token,
                &[input_seq as u8, 1, 2, 3, 4, 5, 6, 7],
            );
            black_box(&input);
        }
        elapsed += started.elapsed();
        let (after_events, _) = allocation_snapshot();
        allocations += after_events.saturating_sub(before_events);
    }
    eprintln!(
        "[perf] lossy-link audio+input side traffic: mean={:.2}us/frame alloc/frame={:.1}",
        elapsed.as_secs_f64() * 1_000_000.0 / 180.0,
        allocations as f64 / 180.0
    );
}

#[test]
fn benchmark_udp_transport_hot_paths_realistic_workloads() {
    let frames_1080 = gaming_1080p60_frames(180);
    let frames_4k = gaming_4k60_frames(180);
    measure_packetize(
        "1080p60-15Mbps-clean",
        0,
        (120_000, 250_000),
        (20_000, 40_000),
    );
    measure_packetize("4k60-35Mbps-clean", 0, (400_000, 600_000), (45_000, 85_000));
    measure_packetize(
        "1080p60-loss2-active-fec",
        200,
        (120_000, 250_000),
        (20_000, 40_000),
    );
    measure_packetize(
        "1080p60-loss8-active-fec",
        800,
        (120_000, 250_000),
        (20_000, 40_000),
    );
    measure_repair_cache("1080p60-loss8", &frames_1080);
    measure_repair_cache("4k60-loss8", &frames_4k);
    measure_pacer("1080p60-15Mbps", &frames_1080, 15_000);
    measure_pacer("4k60-35Mbps", &frames_4k, 35_000);
    measure_lossy_side_traffic();
}
