import Foundation

/// Sequence and timing policy for 20 ms UDP audio. All calls use the audio
/// queue and a monotonic clock. The player supplies buffer completion events.
struct OpusAudioPlayout {
    static let frameDuration: TimeInterval = 0.020
    static let reserveDuration: TimeInterval = 0.040
    static let maxReserveDuration: TimeInterval = 0.080
    static let schedulingMargin: TimeInterval = 0.010
    static let maxQueuedBuffers = 3
    // Two spare frames cover decoder pre-skip and rounding at the 80 ms target.
    private static let maxPrimingQueuedBuffers = Int(ceil(maxReserveDuration / frameDuration)) + 2
    static let maxPendingPackets = 3
    private static let maxConcealedFrames = 2
    private static let sampleRate: Double = 48_000
    private static let jitterExpandThreshold: TimeInterval = 0.012

    struct Packet {
        let timestamp: UInt32
        let opus: Data
    }

    enum Frame {
        case packet(Packet)
        case concealment
    }

    private(set) var queuedBuffers = 0
    private(set) var isPlaying = false
    private(set) var expectedSequence: UInt32?
    private(set) var queuedUntil: TimeInterval?
    private(set) var pending: [UInt32: Packet] = [:]
    private(set) var jitterEstimate: TimeInterval = 0
    private var primingDeadline: TimeInterval?
    private var primedDuration: TimeInterval = 0
    private var concealedFrames = 0
    private var lastArrival: TimeInterval?
    private var lastTransit: TimeInterval?

    /// Adapts between 40 ms (clean LAN) and 80 ms (jittery Wi-Fi/5G) using
    /// RFC 3550 inter-arrival jitter so bursty links avoid underrun pops
    /// without penalizing clean-link latency.
    var effectiveReserveDuration: TimeInterval {
        guard jitterEstimate > Self.jitterExpandThreshold else { return Self.reserveDuration }
        let extra = (jitterEstimate - Self.jitterExpandThreshold) * 2.5
        return min(Self.maxReserveDuration, Self.reserveDuration + extra)
    }

    private var effectiveMaxQueuedBuffers: Int {
        // Keep capacity stable until playback starts, even if jitter falls
        // while partially primed buffers are waiting for more audio.
        !isPlaying || effectiveReserveDuration > 0.050 ? Self.maxPrimingQueuedBuffers : Self.maxQueuedBuffers
    }

    mutating func receive(sequence: UInt32, timestamp: UInt32, opus: Data, at now: TimeInterval) {
        if let lastArrival, now - lastArrival > 0.15 {
            // DTX or a long pause starts a new sequence window. Queued audio
            // finishes normally, and an empty player primes again on resume.
            pending.removeAll(keepingCapacity: true)
            expectedSequence = nil
            lastTransit = nil
        }
        if let expected = expectedSequence {
            let distance = Int32(bitPattern: sequence &- expected)
            guard distance >= 0 else { return }
        } else {
            expectedSequence = sequence
        }
        // RFC 3550 inter-arrival jitter estimate: J += (|D| - J) / 16.
        let transit = now - Double(timestamp) / Self.sampleRate
        if let prevTransit = lastTransit {
            let delta = abs(transit - prevTransit)
            if delta < 0.25 {
                jitterEstimate += (delta - jitterEstimate) / 16.0
            }
        }
        lastTransit = transit
        lastArrival = now
        pending[sequence] = Packet(timestamp: timestamp, opus: opus)
        if pending.count > Self.maxPendingPackets, let expected = expectedSequence {
            // Trim only a real pending-buffer overflow, not a sequence gap.
            // A distant arrival must not evict a retained recovery packet.
            let ordered = pending.keys.sorted { ($0 &- expected) < ($1 &- expected) }
            for old in ordered.prefix(ordered.count - Self.maxPendingPackets) {
                pending.removeValue(forKey: old)
            }
            expectedSequence = ordered[ordered.count - Self.maxPendingPackets]
        }
    }

    /// Merely selecting a frame does not consume it. In particular, a full
    /// output queue cannot pop, decode, or advance past a recovered packet.
    mutating func nextFrame(at now: TimeInterval) -> Frame? {
        guard queuedBuffers < effectiveMaxQueuedBuffers, let sequence = expectedSequence else { return nil }
        if let packet = pending[sequence] { return .packet(packet) }
        if queuedBuffers == 0 || concealedFrames >= Self.maxConcealedFrames {
            // After a longer gap or an exhausted output, prime from the
            // nearest retained live packet instead of generating more silence.
            guard let next = pending.keys.min(by: { ($0 &- sequence) < ($1 &- sequence) }),
                  let packet = pending[next] else { return nil }
            expectedSequence = next
            return .packet(packet)
        }
        guard let deadline = nextWakeup, now >= deadline else { return nil }
        return .concealment
    }

    /// Commit only after the player has accepted a buffer. Returns true when
    /// the adaptive reserve is ready and the player should start or resume.
    mutating func didSchedule(duration: TimeInterval, concealed: Bool, at now: TimeInterval) -> Bool {
        precondition(queuedBuffers < effectiveMaxQueuedBuffers)
        guard let sequence = expectedSequence else { return false }
        pending.removeValue(forKey: sequence)
        expectedSequence = sequence &+ 1
        concealedFrames = concealed ? concealedFrames + 1 : 0
        queuedBuffers += 1
        if isPlaying {
            // Anchor against wall-clock `now` so delayed playback callbacks or
            // long-session clock drift never leave `queuedUntil` in the past.
            queuedUntil = max(queuedUntil ?? now, now) + duration
            return false
        }
        primedDuration += duration
        let targetReserve = effectiveReserveDuration
        if primingDeadline == nil { primingDeadline = now + targetReserve }
        // The native decoder can trim the first packet. Count its actual
        // duration toward the reserve. A full queue must always start playback:
        // only playback can free a slot if unusually short buffers fill it first.
        // Exhausting concealment must also play the available reserve.
        guard primedDuration + 0.000_001 >= targetReserve
            || queuedBuffers >= effectiveMaxQueuedBuffers
            || concealedFrames >= Self.maxConcealedFrames else { return false }
        isPlaying = true
        queuedUntil = now + primedDuration
        primingDeadline = nil
        return true
    }

    mutating func didComplete() {
        guard queuedBuffers > 0 else { return }
        queuedBuffers -= 1
        if queuedBuffers == 0 {
            isPlaying = false
            queuedUntil = nil
            primingDeadline = nil
            primedDuration = 0
        }
    }

    /// Wake before the scheduled tail runs dry, even when no successor packet
    /// arrives. A full queue waits for completion rather than spinning a timer.
    var nextWakeup: TimeInterval? {
        guard queuedBuffers > 0, queuedBuffers < effectiveMaxQueuedBuffers,
              concealedFrames < Self.maxConcealedFrames else { return nil }
        if let queuedUntil { return queuedUntil - Self.schedulingMargin }
        return primingDeadline
    }
}
