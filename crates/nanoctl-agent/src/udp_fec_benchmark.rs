//! Discrete-event transport benchmark. The codec and pacer are real; the clock,
//! capacity, propagation, queue and burst loss are simulated. No video decoder
//! runs here, so results describe access-unit assembly, not display latency.
use super::*;
use std::collections::{BTreeMap, VecDeque};

const FRAME_COUNT: usize = 600;
const NACK_DELAY: Duration = Duration::from_millis(8);

#[derive(Clone, Copy)]
enum Shard {
    Data(usize),
    Parity(usize),
}

enum Event {
    Frame(usize),
    Live(usize, usize),
    Arrival(usize, Shard),
    Nack(usize),
    Request(usize, Vec<usize>, Duration),
    Repair(usize, Vec<usize>, usize, Instant),
    Expire(usize),
}

struct Frame {
    captured: Duration,
    key: bool,
    chunks: Vec<Vec<u8>>,
    parity: Vec<Vec<u8>>,
    received: Vec<Option<Vec<u8>>>,
    received_parity: Vec<(usize, Vec<u8>)>,
    last_arrival: Duration,
    hole_since: Option<Duration>,
    highest: usize,
    retry_at: Duration,
    attempts: u32,
    done: bool,
    encode_time: Duration,
}

#[derive(Default, Debug)]
struct Measurements {
    latencies_ms: Vec<f64>,
    expired: usize,
    recovered: usize,
    repair_deadlines: usize,
    wire_bytes: usize,
    parity_bytes: usize,
    repair_bytes: usize,
    dropped: usize,
    sent: usize,
    encode_time: Duration,
    recover_time: Duration,
}

struct Simulation {
    start: Instant,
    events: BTreeMap<(Duration, usize), Event>,
    event_id: usize,
    frames: Vec<Frame>,
    ready: VecDeque<usize>,
    active: bool,
    repair_active: bool,
    repair_queue: VecDeque<(usize, Vec<usize>, Duration)>,
    pacer: UdpPacer,
    policy: VideoFecPolicy,
    fec: bool,
    capacity_bps: f64,
    one_way: Duration,
    link_free: Duration,
    rng: u64,
    loss_burst: bool,
    recurrence: Option<usize>,
    report_frames: usize,
    metrics: Measurements,
}

impl Simulation {
    fn new(capacity_mbps: f64, rtt_ms: u64, fec: bool) -> Self {
        let start = Instant::now();
        let frames = (0..FRAME_COUNT)
            .map(|frame| {
                // 60 fps, 90 KB scene changes, 18-32 KB high-motion deltas.
                // FEC operates on compressed bytes, whose content does not affect
                // coding cost. Vary every byte and the short final shard.
                let size = if frame % 120 == 0 {
                    90_000
                } else {
                    18_000 + (frame * 7919) % 14_000
                };
                let bytes: Vec<u8> = (0..size)
                    .map(|i| (i.wrapping_mul(37) ^ (i >> 7) ^ frame.wrapping_mul(113)) as u8)
                    .collect();
                let chunks: Vec<_> = bytes.chunks(UDP_VIDEO_CHUNK).map(<[u8]>::to_vec).collect();
                Frame {
                    captured: Duration::from_secs_f64(frame as f64 / 60.0),
                    key: frame % 120 == 0,
                    received: vec![None; chunks.len()],
                    chunks,
                    parity: Vec::new(),
                    received_parity: Vec::new(),
                    last_arrival: Duration::ZERO,
                    hole_since: None,
                    highest: 0,
                    retry_at: Duration::ZERO,
                    attempts: 0,
                    done: false,
                    encode_time: Duration::ZERO,
                }
            })
            .collect();
        let mut sim = Self {
            start,
            events: BTreeMap::new(),
            event_id: 0,
            frames,
            ready: VecDeque::new(),
            active: false,
            repair_active: false,
            repair_queue: VecDeque::new(),
            pacer: UdpPacer::new(start),
            policy: VideoFecPolicy::default(),
            fec,
            capacity_bps: capacity_mbps * 1_000_000.0,
            one_way: Duration::from_micros(rtt_ms * 500),
            link_free: Duration::ZERO,
            rng: 42,
            loss_burst: false,
            recurrence: None,
            report_frames: 0,
            metrics: Measurements::default(),
        };
        for frame in 0..FRAME_COUNT {
            sim.schedule(sim.frames[frame].captured, Event::Frame(frame));
            // A capture-relative deadline is stricter than the receiver's
            // first-arrival deadline. Include propagation but not queue delay.
            let budget = Duration::from_millis(if sim.frames[frame].key { 1200 } else { 400 });
            sim.schedule(
                sim.frames[frame].captured + sim.one_way + budget,
                Event::Expire(frame),
            );
        }
        sim
    }

    fn schedule(&mut self, at: Duration, event: Event) {
        self.event_id += 1;
        self.events.insert((at, self.event_id), event);
    }

    fn random(&mut self) -> u64 {
        self.rng = self.rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        self.rng >> 32
    }

    fn start_next_frame(&mut self, now: Duration) {
        if self.active {
            return;
        }
        let Some(id) = self.ready.pop_front() else {
            return;
        };
        self.active = true;
        let frame = &mut self.frames[id];
        let parts = frame.chunks.len();
        let parity_count = if self.fec {
            self.policy
                .parity_count(parts, frame.key, false, self.start + now)
        } else {
            0
        };
        if parity_count > 0 {
            let started = Instant::now();
            let mut accumulator = VideoFecAccumulator::default();
            for (part, chunk) in frame.chunks.iter().enumerate() {
                if let Some(parity) = accumulator.push_and_maybe_encode(
                    id as u32,
                    frame.key,
                    part as u16,
                    parts as u16,
                    chunk,
                    parity_count,
                ) {
                    frame.parity = parity.iter().map(<[u8]>::to_vec).collect();
                }
            }
            frame.encode_time = started.elapsed();
            self.metrics.encode_time += frame.encode_time;
        }
        let bytes = frame
            .chunks
            .iter()
            .map(|c| UDP_HEADER_LEN + 17 + c.len())
            .sum();
        self.pacer
            .start_frame(bytes, 12_500, frame.key, self.start + now);
        self.schedule(now, Event::Live(id, 0));
    }

    fn start_next_repair(&mut self, now: Duration) {
        if self.repair_active {
            return;
        }
        while let Some((id, missing, arrival)) = self.repair_queue.pop_front() {
            let bytes = missing
                .iter()
                .map(|&p| self.packet_bytes(id, Shard::Data(p)))
                .sum();
            if missing.is_empty() {
                continue;
            }
            if let Some(deadline) = self.pacer.start_repair(
                bytes,
                self.frames[id].key,
                self.start + arrival,
                self.start + now,
            ) {
                self.repair_active = true;
                self.schedule(now, Event::Repair(id, missing, 0, deadline));
                return;
            }
            self.metrics.repair_deadlines += 1;
        }
    }

    fn finish_repair(&mut self, now: Duration) {
        self.pacer.set_repair_rate(0.0, self.start + now);
        self.repair_active = false;
        self.start_next_repair(now);
    }

    fn packet_bytes(&self, id: usize, shard: Shard) -> usize {
        UDP_HEADER_LEN
            + match shard {
                Shard::Data(part) => 17 + self.frames[id].chunks[part].len(),
                Shard::Parity(part) => self.frames[id].parity[part].len(),
            }
    }

    fn transmit(&mut self, now: Duration, id: usize, shard: Shard, repair: bool) {
        let bytes = self.packet_bytes(id, shard);
        self.metrics.sent += 1;
        self.metrics.wire_bytes += bytes;
        if matches!(shard, Shard::Parity(_)) {
            self.metrics.parity_bytes += bytes;
        }
        if repair {
            self.metrics.repair_bytes += bytes;
        }
        // Every packet, including parity and repair, uses this same link queue.
        // Count IPv4/UDP headers in serialization and allow 150 ms of queueing.
        let departure = self.link_free.max(now)
            + Duration::from_secs_f64((bytes + 28) as f64 * 8.0 / self.capacity_bps);
        if departure > now + Duration::from_millis(150) {
            self.metrics.dropped += 1;
            return;
        }
        self.link_free = departure;
        if self.report_frames > 0 {
            if self.recurrence == Some(id) && matches!(shard, Shard::Data(3)) && !repair {
                self.metrics.dropped += 1;
                return;
            }
            self.schedule(departure + self.one_way, Event::Arrival(id, shard));
            return;
        }
        // Gilbert-Elliott: about 2.7% loss with mean bursts of 1.54 packets.
        let threshold = if self.loss_burst { 350 } else { 18 };
        self.loss_burst = self.random() % 1000 < threshold;
        if self.loss_burst {
            self.metrics.dropped += 1;
            return;
        }
        let jitter = Duration::from_micros(self.random() % 3000);
        self.schedule(departure + self.one_way + jitter, Event::Arrival(id, shard));
    }

    fn arrive(&mut self, now: Duration, id: usize, shard: Shard) {
        let frame = &mut self.frames[id];
        if frame.done {
            return;
        }
        frame.last_arrival = now;
        match shard {
            Shard::Data(part) => {
                frame.received[part] = Some(frame.chunks[part].clone());
                frame.highest = frame.highest.max(part);
            }
            Shard::Parity(part) => {
                if !frame.received_parity.iter().any(|(idx, _)| *idx == part) {
                    frame
                        .received_parity
                        .push((part, frame.parity[part][VIDEO_FEC_HEADER_LEN..].to_vec()));
                }
            }
        }
        let missing = frame.received.iter().filter(|c| c.is_none()).count();
        let mut complete = missing == 0;
        if !complete && missing <= frame.received_parity.len() {
            let started = Instant::now();
            let recovered = super::tests::fec_recover_chunks(
                frame.chunks.len(),
                frame.parity.len(),
                &frame.received,
                &frame.received_parity,
            )
            .expect("real erasure decoder must recover enough delivered shards");
            let elapsed = started.elapsed();
            self.metrics.recover_time += elapsed;
            assert_eq!(
                recovered, frame.chunks,
                "every recovered access-unit byte must match"
            );
            // Charge the measured CPU time against the assembly deadline too.
            let deadline = frame.captured
                + self.one_way
                + Duration::from_millis(if frame.key { 1200 } else { 400 });
            if now + elapsed < deadline {
                self.metrics.recovered += 1;
                complete = true;
                self.metrics
                    .latencies_ms
                    .push((now + elapsed - frame.captured).as_secs_f64() * 1000.0);
            }
        } else if complete {
            self.metrics
                .latencies_ms
                .push((now - frame.captured).as_secs_f64() * 1000.0);
        }
        if complete {
            if self.recurrence == Some(id) {
                eprintln!(
                    "frame={id} parity={} attempts={} assembly={:.2}ms",
                    frame.parity.len(),
                    frame.attempts,
                    self.metrics.latencies_ms.last().unwrap()
                );
            }
            frame.done = true;
            return;
        }
        // Match per-frame early-hole NACK and the receiver's 8 ms tail timer.
        let first = frame.received.iter().position(Option::is_none).unwrap();
        let interior = frame.received[..frame.highest]
            .iter()
            .filter(|c| c.is_none())
            .count();
        let allowance = if !frame.received_parity.is_empty() {
            frame.parity.len()
        } else if self.fec && frame.key {
            3
        } else {
            0
        };
        if frame.highest >= first + 3 && interior > allowance {
            frame.hole_since.get_or_insert(now);
        } else {
            frame.hole_since = None;
        }
        let due = frame.hole_since.unwrap_or(now).min(now) + NACK_DELAY;
        self.schedule(due.max(self.frames[id].retry_at), Event::Nack(id));
    }

    fn run(mut self) -> Measurements {
        while let Some(((now, _), event)) = self.events.pop_first() {
            match event {
                Event::Frame(id) => {
                    if self.report_frames > 0 && id > 0 && id.is_multiple_of(self.report_frames) {
                        self.policy
                            .note_link_stats(self.report_frames as u32, 0, self.start + now);
                    }
                    self.ready.push_back(id);
                    self.start_next_frame(now);
                }
                Event::Live(id, index) => {
                    let data_count = self.frames[id].chunks.len();
                    let shard = if index < data_count {
                        Shard::Data(index)
                    } else {
                        Shard::Parity(index - data_count)
                    };
                    let delay = self
                        .pacer
                        .delay_for(self.packet_bytes(id, shard), self.start + now);
                    if !delay.is_zero() {
                        self.schedule(now + delay, Event::Live(id, index));
                        continue;
                    }
                    self.transmit(now, id, shard, false);
                    if index + 1 < data_count + self.frames[id].parity.len() {
                        // Production computes parity after the final data shard.
                        let cost = if index + 1 == data_count {
                            self.frames[id].encode_time
                        } else {
                            Duration::ZERO
                        };
                        self.schedule(now + cost, Event::Live(id, index + 1));
                    } else {
                        self.pacer.finish_frame(self.start + now);
                        self.active = false;
                        self.start_next_frame(now);
                    }
                }
                Event::Arrival(id, shard) => self.arrive(now, id, shard),
                Event::Nack(id) => {
                    let frame = &mut self.frames[id];
                    if frame.done || now < frame.retry_at {
                        continue;
                    }
                    let tail_due = now >= frame.last_arrival + NACK_DELAY;
                    let hole_due = frame.hole_since.is_some_and(|at| now >= at + NACK_DELAY);
                    if !tail_due && !hole_due {
                        continue;
                    }
                    let limit = if tail_due {
                        frame.chunks.len()
                    } else {
                        frame.highest
                    };
                    let missing = (0..limit)
                        .filter(|&p| frame.received[p].is_none())
                        .collect();
                    frame.attempts = (frame.attempts + 1).min(3);
                    let retry = (self.one_way * 2 + Duration::from_millis(20))
                        .max(Duration::from_millis(40));
                    frame.retry_at = now + retry * (1 << (frame.attempts - 1));
                    let retry_at = frame.retry_at;
                    let arrival = now + self.one_way;
                    // A small host dispatch delay retains the original arrival
                    // timestamp used by #461's start_repair deadline handling.
                    self.schedule(
                        arrival + Duration::from_millis(2),
                        Event::Request(id, missing, arrival),
                    );
                    self.schedule(retry_at, Event::Nack(id));
                }
                Event::Request(id, missing, arrival) => {
                    self.policy.note_repair_request(self.start + now);
                    self.repair_queue.push_back((id, missing, arrival));
                    self.start_next_repair(now);
                }
                Event::Repair(id, parts, index, deadline) => {
                    if self.start + now >= deadline {
                        self.metrics.repair_deadlines += 1;
                        self.finish_repair(now);
                        continue;
                    }
                    let shard = Shard::Data(parts[index]);
                    let delay = self
                        .pacer
                        .delay_for(self.packet_bytes(id, shard), self.start + now);
                    if !delay.is_zero() {
                        self.schedule(now + delay, Event::Repair(id, parts, index, deadline));
                        continue;
                    }
                    self.transmit(now, id, shard, true);
                    if index + 1 < parts.len() {
                        self.schedule(now, Event::Repair(id, parts, index + 1, deadline));
                    } else {
                        self.finish_repair(now);
                    }
                }
                Event::Expire(id) => {
                    if !self.frames[id].done {
                        self.frames[id].done = true;
                        self.metrics.expired += 1;
                    }
                }
            }
        }
        assert_eq!(
            self.metrics.latencies_ms.len() + self.metrics.expired,
            FRAME_COUNT
        );
        self.metrics
    }
}

#[test]
fn repeated_glitches() {
    for report in [30, 60] {
        for rtt in [8, 45, 80] {
            for recurrence in [None, Some(4 * report + 15)] {
                let mut sim = Simulation::new(40.0, rtt, true);
                sim.policy.note_repair_request(sim.start);
                sim.report_frames = report;
                sim.recurrence = recurrence;
                let m = sim.run();
                assert_eq!(m.expired, 0);
                assert_eq!(m.dropped, usize::from(recurrence.is_some()));
                eprintln!(
                    "report={report} rtt={rtt} recurrence={recurrence:?} parity={} repair={} recovered={}",
                    m.parity_bytes, m.repair_bytes, m.recovered
                );
            }
        }
    }
}

#[test]
fn benchmark_gaming_scrolling_fec_vs_nack_under_wifi_and_5g_loss() {
    // Include a link below the stream bitrate. Parity can increase queueing;
    // report that cost instead of imposing an assumed percentage improvement.
    for (name, capacity, rtt) in [
        ("wifi", 30.0, 8),
        ("5g", 18.0, 45),
        ("constrained", 10.0, 80),
    ] {
        for fec in [false, true] {
            let mut m = Simulation::new(capacity, rtt, fec).run();
            m.latencies_ms.sort_by(f64::total_cmp);
            let mean = m.latencies_ms.iter().sum::<f64>() / m.latencies_ms.len().max(1) as f64;
            let p95 = m
                .latencies_ms
                .get(m.latencies_ms.len() * 95 / 100)
                .copied()
                .unwrap_or(0.0);
            eprintln!(
                "[bench] {name} capacity={capacity}Mbps RTT={rtt}ms FEC={fec}: assembled={}/{} mean={mean:.2}ms p95={p95:.2}ms expired={} recovered={} repair_deadlines={} wire={}B parity={}B repair={}B dropped={}/{} encode_cpu={:.2}ms recover_cpu={:.2}ms",
                m.latencies_ms.len(),
                FRAME_COUNT,
                m.expired,
                m.recovered,
                m.repair_deadlines,
                m.wire_bytes,
                m.parity_bytes,
                m.repair_bytes,
                m.dropped,
                m.sent,
                m.encode_time.as_secs_f64() * 1000.0,
                m.recover_time.as_secs_f64() * 1000.0,
            );
            assert!(
                m.dropped > 0 && m.repair_bytes > 0,
                "loss and repair must be exercised"
            );
            if fec {
                assert!(m.parity_bytes > 0);
                // An overloaded link can drop every recoverable parity set.
                if name != "constrained" {
                    assert!(m.recovered > 0);
                }
            } else {
                assert_eq!(m.parity_bytes, 0);
            }
        }
    }
}
