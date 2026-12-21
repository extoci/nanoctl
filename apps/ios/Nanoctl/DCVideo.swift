import CoreVideo
import QuartzCore
import Darwin
import Foundation

/// Native UDP access-unit reassembly, packet repair, and decode ordering.
/// H.264 and HEVC use Annex-B; AV1 uses low-overhead OBU temporal units.
/// The wire header carries a sequence, flags, and optional fragment indices
/// and send timestamp. Unrecoverable reference gaps request a fresh keyframe.
final class DCVideoReceiver {
    struct Stats {
        var msgs = 0
        var bytes = 0
        var heartbeats = 0
        var fed = 0
        var gaps = 0
        var kfRequests = 0
        var keys = 0
        var late = 0
        var fecRecovered = 0
        var transitMs = 0.0
    }

    struct Status {
        let stats: Stats
        let codec: VTDecoder.Codec?
        let decoded: Int
        let dropped: Int
        let faulted: Bool
        let expectedSeq: UInt32?
        let waitingForKey: Bool
        let reorderedCount: Int
        let pendingCount: Int
        let pendingBytes: Int
        let width: Int
        let height: Int
        let maintenanceScheduled: Bool
        var decodeTimes = SampleWindow()
    }

    // Match the browser viewer: unordered SCTP reorders neighboring access
    // units under load, and a frame-count window alone becomes seconds of dead
    // time after congestion adaptation lowers the frame rate.
    private var window: Int { requestRepair == nil ? 16 : 64 }
    private var partialWindow: Int { requestRepair == nil ? 16 : 64 }
    private let reorderAge: CFAbsoluteTime = 0.4
    private let prunedPartialLossAge: CFAbsoluteTime = 0.12
    private var keyframeReorderAge: CFAbsoluteTime { requestRepair == nil ? 10 : 1.2 }
    private let keyframeInflightRetryAge: CFAbsoluteTime = 1.2
    private let repairInitialDelay: CFAbsoluteTime = 0.008
    private var rttMs: Double?
    private var repairRetryInterval: CFAbsoluteTime {
        Self.repairRetryInterval(rttMs: rttMs)
    }

    /// How long a partial keyframe can receive nothing before a replacement
    /// is worth requesting. This covers three repair attempts. The partial
    /// keyframe stays in memory, so a late repair can still win.
    static func keyframeStallAge(rttMs: Double?) -> CFAbsoluteTime {
        min(1.2, max(0.3, repairRetryInterval(rttMs: rttMs) * 5))
    }

    static func repairRetryInterval(rttMs: Double?) -> CFAbsoluteTime {
        // Keep the initial reordering window separate from the return trip
        // of a requested retransmission.
        guard let rttMs else { return 0.08 }
        let rtt = rttMs / 1000
        let margin = min(0.02, max(0.008, rtt))
        return max(0.015, rtt + margin)
    }
    /// The codec SDP negotiation reported, used only when the stream itself
    /// carries no parameter sets to sniff. SDP can lie (the answer may merely
    /// mirror the offer's codec ordering); the bitstream does not.
    private let codecHint: VTDecoder.Codec?
    private var decoder: VTDecoder?
    /// The codec actually detected on the wire, once identified.
    private(set) var codec: VTDecoder.Codec?
    /// Sends the `KF` text message on the video channel.
    var requestKeyframe: () -> Void = {}
    /// Direct UDP can retransmit just the missing fragments. An empty list
    /// requests a whole frame whose first datagram never arrived.
    var requestRepair: ((UInt32, [UInt16]) -> Void)?
    private var repairRequests: [UInt32: (sentAt: CFAbsoluteTime, retryAt: CFAbsoluteTime, attempts: Int)] = [:]
    private var repairGap: (sequence: UInt32, since: CFAbsoluteTime)?
    /// Latest decoded frame.
    var onBuffer: (CVPixelBuffer) -> Void = { _ in }
    /// Fires when the stream cannot be sniffed as H.264 or HEVC (e.g. AV1
    /// negotiated while the data channels are still up) — the caller should
    /// try another native codec.
    var onUnsupported: () -> Void = {}
    /// Repeated decoder failure even across replacement keyframes; the caller
    /// should apply the native video recovery policy.
    var onPersistentFault: () -> Void = {}

    #if DEBUG
    struct ReassemblyTiming {
        let seq: UInt32
        let bytes: Int
        let parts: Int
        let firstSeen: CFAbsoluteTime?
        let completedAt: CFAbsoluteTime
        let fecRecovered: Bool
    }

    /// Debug/test-only reassembly probe. Release builds have no hook or branch.
    var reassemblyObserver: ((ReassemblyTiming) -> Void)?
    /// Benchmarks measure packet reassembly without paying decoder setup for
    /// synthetic payloads. Ordering and loss accounting still run unchanged.
    var disablesDecoderForBenchmarks = false
    #endif

    /// Only mutated on `queue`; read through `snapshot()` from other actors.
    private var stats = Stats()
    // Link-quality counters drained by `takeLinkStats`.
    private var received = 0
    // Only the video queue writes the loss counter. Readers use this atomic
    // snapshot without waiting for reassembly, FEC, or decoder work.
    private var recentLoss: Int32 = 0
    private var lost = 0 {
        didSet {
            let before: Int32 = oldValue > 0 ? 1 : 0
            let after: Int32 = lost > 0 ? 1 : 0
            if before != after {
                _ = OSAtomicCompareAndSwap32Barrier(before, after, &recentLoss)
            }
        }
    }
    private var undetectedKeys = 0

    static let pendingFrameLimit = 32
    static let pendingByteLimit = 2 * 1024 * 1024
    private static let maxFecShardLength = 1162

    // Confined to the receiver queue. Mutate the same frame for every packet
    // so the pending dictionary doesn't force a copy of the fragment array.
    private final class PendingFrame {
        let markerArrival = GamingProbe.shared.active ? CACurrentMediaTime() : nil
        let isKey: Bool
        let parts: Int
        var got: [Data?]
        var n = 0
        var firstMissing = 0
        let firstSeen: CFAbsoluteTime
        var lastSeen: CFAbsoluteTime
        var highestPart: Int
        var holeExposedAt: CFAbsoluteTime?
        var fecParityCount: Int = 0
        var fecShards: [Int: Data] = [:]
        var payloadBytes = 0

        var storageBytes: Int { payloadBytes + got.count * MemoryLayout<Data?>.stride }

        init(isKey: Bool, parts: Int, now: CFAbsoluteTime) {
            self.isKey = isKey
            self.parts = parts
            got = [Data?](repeating: nil, count: parts)
            firstSeen = now
            lastSeen = now
            highestPart = 0
        }
    }

    private var expectedSeq: UInt32?
    private var lastDeliveredSeq: UInt32?
    private var waitingForKey = true
    private var kfRequestedAt: CFAbsoluteTime = 0
    private var keyframeSeqsInFlight: Set<UInt32> = []
    private var keyframeInFlightAt: CFAbsoluteTime = 0
    private var peerSendsFec = false
    private var pending: [UInt32: PendingFrame] = [:]
    private var reordered: [UInt32: (au: Data, isKey: Bool, firstSeen: CFAbsoluteTime)] = [:]
    // Preserve arrival evidence independently of decode-buffer expiration.
    // This history is bounded to the missing-frame scan's maximum distance.
    private var completedSequences: Set<UInt32> = []
    private var completedOrder: [UInt32] = []
    private var missingSequences: Set<UInt32> = []
    private var missingOrder: [UInt32] = []
    private var lossScanSeq: UInt32?
    private var decodedWidth = 0
    private var decodedHeight = 0
    private var newestSeq: UInt32?
    private let reuseRepairWakeup: Bool
    private var maintenanceTimer: DispatchSourceTimer?
    private var maintenanceDeadline: CFAbsoluteTime?
    private var maintenanceGeneration: UInt64 = 0
    private var stopped = false
    private var consecutiveFaults = 0
    private var unsupportedNotified = false
    private let maxConsecutiveFaults = 3
    private let queue: DispatchQueue

    init(codec hint: VTDecoder.Codec? = nil,
         reuseRepairWakeup: Bool = ProcessInfo.processInfo.environment["NANOCTL_REUSE_REPAIR_WAKEUP"] == "1",
         queue: DispatchQueue = DispatchQueue(label: "nanoctl.dcvideo", qos: .userInteractive)) {
        self.reuseRepairWakeup = reuseRepairWakeup
        codecHint = hint
        self.queue = queue
    }

    deinit {
        maintenanceTimer?.cancel()
    }

    /// Starts repair immediately rather than after the first delta. On an idle
    /// host there may otherwise be no frame that can expose the initial need
    /// for a keyframe.
    func begin() {
        queue.async {
            guard !self.stopped else { return }
            self.requestKeyframeThrottled()
            self.scheduleMaintenance()
        }
    }

    func stop() {
        queue.async {
            self.stopped = true
            self.cancelMaintenance()
            self.pending.removeAll()
            self.reordered.removeAll()
            self.repairRequests.removeAll()
            self.repairGap = nil
            self.keyframeSeqsInFlight.removeAll()
        }
    }

    /// UDP pong samples arrive on the transport queue. All repair state stays
    /// on the receiver queue, including changes to an outstanding retry.
    func updateRttMs(_ value: Double?) {
        queue.async {
            guard !self.stopped else { return }
            self.rttMs = value.flatMap { $0.isFinite && $0 >= 0 ? $0 : nil }
            // A faster new sample must not shorten the wait for a request
            // already sent on the slower path.
            for (seq, request) in self.repairRequests {
                let retryAt = request.sentAt + self.repairRetryInterval * self.repairBackoff(request.attempts)
                self.repairRequests[seq]?.retryAt = max(request.retryAt, retryAt)
            }
            self.scheduleMaintenance()
        }
    }

    /// Queues a binary message from either video channel.
    func receive(_ data: Data) {
        queue.async {
            guard !self.stopped else { return }
            self.process(data)
            self.scheduleMaintenance()
        }
    }

    typealias LinkStats = (fractionLost: Double, transitMs: Double, frames: Int, lost: Int)

    func collectStats() async -> (Status, LinkStats) {
        await withCheckedContinuation { continuation in
            queue.async {
                var status = self.status()
                status.decodeTimes = self.decoder?.takeDecodeTimes() ?? SampleWindow()
                continuation.resume(returning: (status, self.drainLinkStats()))
            }
        }
    }

    func takeLinkStats() -> LinkStats {
        queue.sync { drainLinkStats() }
    }

    private func drainLinkStats() -> LinkStats {
        defer {
            lost = 0
            received = 0
        }
        let total = lost + received
        return (total > 0 ? Double(lost) / Double(total) : 0, stats.transitMs, received, lost)
    }

    /// Whether the current one-second stats window has observed a video
    /// sequence gap. Input retries use this as a loss-only fanout gate.
    func hasRecentLoss() -> Bool {
        OSAtomicAdd32Barrier(0, &recentLoss) != 0
    }

    func statusSnapshot() -> Status {
        queue.sync { status() }
    }

    private func status() -> Status {
        Status(stats: stats, codec: codec, decoded: decoder?.decoded ?? 0,
               dropped: decoder?.dropped ?? 0, faulted: (decoder?.faults ?? 0) > 0,
               expectedSeq: expectedSeq, waitingForKey: waitingForKey,
               reorderedCount: reordered.count, pendingCount: pending.count,
               pendingBytes: pendingBytes,
               width: decodedWidth, height: decodedHeight,
               maintenanceScheduled: maintenanceTimer != nil)
    }

    private func cancelMaintenance() {
        maintenanceGeneration &+= 1
        maintenanceTimer?.cancel()
        maintenanceTimer = nil
        maintenanceDeadline = nil
    }

    private func refreshRepairState(at now: CFAbsoluteTime) {
        repairRequests = repairRequests.filter { pending[$0.key] != nil || $0.key == expectedSeq }
        guard requestRepair != nil, !waitingForKey,
              let expected = expectedSeq, let newest = newestSeq,
              Int32(bitPattern: newest &- expected) > 0 else { repairGap = nil; return }
        if repairGap?.sequence != expected { repairGap = (expected, now) }
    }

    private func repairDeadline(for seq: UInt32, initial: CFAbsoluteTime) -> CFAbsoluteTime {
        guard let request = repairRequests[seq] else { return initial }
        return max(initial, request.retryAt)
    }

    private func repairBackoff(_ attempts: Int) -> Double {
        // Double the wait after each lost response, up to four RTT windows.
        Double(1 << min(attempts - 1, 2))
    }

    private func recordRepair(_ seq: UInt32, at now: CFAbsoluteTime) {
        let attempts = min((repairRequests[seq]?.attempts ?? 0) + 1, 3)
        repairRequests[seq] = (now, now + repairRetryInterval * repairBackoff(attempts), attempts)
    }

    /// No source is armed while the receiver is idle. Packet arrivals and
    /// decoder faults move the next one-shot deadline as state changes.
    private func scheduleMaintenance() {
        guard !stopped else { return }
        let now = CFAbsoluteTimeGetCurrent()
        refreshRepairState(at: now)
        var deadline: CFAbsoluteTime?
        func include(_ candidate: CFAbsoluteTime) {
            deadline = min(deadline ?? candidate, candidate)
        }
        for (seq, entry) in pending {
            let stale = expectedSeq.map { Int32(bitPattern: seq &- $0) < 0 } ?? false
            if stale && !(entry.isKey && canAcceptOlderKey(seq)) {
                include(now)
                continue
            }
            include(entry.firstSeen + (entry.isKey ? keyframeReorderAge : reorderAge))
            if requestRepair != nil {
                let triggerAt = min(entry.lastSeen, entry.holeExposedAt ?? entry.lastSeen) + repairInitialDelay
                include(repairDeadline(for: seq, initial: triggerAt))
            }
        }
        let holdForKeyRepair = requestRepair != nil && waitingForKey && isKeyframeInFlight(now: now)
        for (seq, entry) in reordered {
            let stale = expectedSeq.map { Int32(bitPattern: seq &- $0) < 0 } ?? false
            include(stale ? now : entry.firstSeen + (holdForKeyRepair ? keyframeReorderAge : reorderAge))
        }
        if let gap = repairGap {
            include(gap.since + reorderAge)
            if pending[gap.sequence] == nil {
                include(repairDeadline(for: gap.sequence, initial: gap.since + repairInitialDelay))
            }
        }
        if waitingForKey, kfRequestedAt > 0 || !pending.isEmpty || !reordered.isEmpty {
            let retry = kfRequestedAt + 0.4
            include(isKeyframeArriving(now: now) ? max(retry, keyframeInFlightAt + keyframeRequestHold) : retry)
        }
        guard let deadline else {
            if maintenanceTimer != nil { cancelMaintenance() }
            return
        }
        armMaintenance(for: deadline, now: now)
    }

    private func armMaintenance(for deadline: CFAbsoluteTime, now: CFAbsoluteTime) {
        if let previous = maintenanceDeadline {
            guard previous != deadline else { return }
            // In-order fragments push the tail timeout later. The existing
            // wakeup is already early enough. A new earlier deadline still wins.
            if reuseRepairWakeup && previous < deadline {
                maintenanceDeadline = deadline
                return
            }
        }
        let dispatchDeadline = DispatchTime.now() + max(0, deadline - now)
        if let timer = maintenanceTimer {
            maintenanceDeadline = deadline
            timer.schedule(deadline: dispatchDeadline, leeway: .milliseconds(1))
            return
        }
        cancelMaintenance()
        let generation = maintenanceGeneration
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: dispatchDeadline, leeway: .milliseconds(1))
        timer.setEventHandler { [weak self] in
            guard let self, !self.stopped, self.maintenanceGeneration == generation,
                  let deadline = self.maintenanceDeadline else { return }
            // An event can already be queued when a packet moves its deadline.
            let fired = CFAbsoluteTimeGetCurrent()
            if fired < deadline {
                if self.reuseRepairWakeup {
                    // This one-shot has fired. If the tail is still missing,
                    // wake again at the actual deadline, even on a silent link.
                    self.maintenanceDeadline = nil
                    self.armMaintenance(for: deadline, now: fired)
                }
                return
            }
            self.cancelMaintenance()
            self.expireReorderState()
            if self.waitingForKey { self.requestKeyframeThrottled(respectInFlight: true) }
            self.scheduleMaintenance()
        }
        maintenanceTimer = timer
        maintenanceDeadline = deadline
        timer.resume()
    }

    /// Allows an older in-flight keyframe to initialize playback before any
    /// frame has been delivered, or after a gap above `lastDeliveredSeq`, while
    /// preventing delayed older keyframes from moving playback backward.
    private func canAcceptOlderKey(_ seq: UInt32) -> Bool {
        guard waitingForKey else { return false }
        guard let lastDeliveredSeq else { return true }
        return Int32(bitPattern: seq &- lastDeliveredSeq) > 0
    }

    private func isKeyframeInFlight(now: CFAbsoluteTime) -> Bool {
        !keyframeSeqsInFlight.isEmpty && now - keyframeInFlightAt < keyframeInflightRetryAge
    }

    /// Without repair, only the original fragments can arrive. Keep waiting.
    private var keyframeRequestHold: CFAbsoluteTime {
        requestRepair == nil ? keyframeInflightRetryAge : Self.keyframeStallAge(rttMs: rttMs)
    }

    private func isKeyframeArriving(now: CFAbsoluteTime) -> Bool {
        !keyframeSeqsInFlight.isEmpty && now - keyframeInFlightAt < keyframeRequestHold
    }

    private func requestKeyframeThrottled(respectInFlight: Bool = false) {
        let now = CFAbsoluteTimeGetCurrent()
        if respectInFlight, isKeyframeArriving(now: now) { return }
        guard now - kfRequestedAt >= 0.4 else { return }
        kfRequestedAt = now
        stats.kfRequests += 1
        requestKeyframe()
    }

    // A missing delta invalidates dependent frames until the next IDR, but
    // those dependent frames are not independent evidence of network loss.
    // Count only sequence holes inside the observed window; otherwise one lost
    // frame is amplified into a sustained congestion signal while repair waits.
    private func countMissingVideoFrames(before end: UInt32) {
        guard let expectedSeq else { return }
        // Loss reporting advances independently of the decoder during keyframe repair.
        let start = lossScanSeq.flatMap { Int32(bitPattern: $0 &- expectedSeq) > 0 ? $0 : nil } ?? expectedSeq
        let distance = Int32(bitPattern: end &- start)
        guard distance > 0 else { return }
        var seq = end &- UInt32(min(distance, 256))
        while seq != end {
            if pending[seq] == nil { countMissingVideoFrame(seq) }
            seq &+= 1
        }
        lossScanSeq = end
    }

    private func countMissingVideoFrame(_ seq: UInt32) {
        guard !completedSequences.contains(seq), missingSequences.insert(seq).inserted else { return }
        lost += 1
        missingOrder.append(seq)
        if missingOrder.count > 256 { missingSequences.remove(missingOrder.removeFirst()) }
    }

    private func noteReferenceChainLoss() {
        waitingForKey = true
        stats.gaps += 1
        reordered.removeAll()
        requestKeyframeThrottled()
    }

    private func onDecoderFault() {
        guard !stopped else { return }
        waitingForKey = true
        reordered.removeAll()
        consecutiveFaults += 1
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "video", event: "video.decoder_fault", fields: [
                "consecutive_faults": consecutiveFaults,
            ])
        }
        requestKeyframeThrottled()
        if consecutiveFaults >= maxConsecutiveFaults {
            consecutiveFaults = 0
            onPersistentFault()
        }
        scheduleMaintenance()
    }

    private func requestMissingParts(at now: CFAbsoluteTime) {
        guard let requestRepair else { return }
        refreshRepairState(at: now)
        for (seq, entry) in pending {
            if let expected = expectedSeq, Int32(bitPattern: seq &- expected) < 0,
               !(entry.isKey && canAcceptOlderKey(seq)) { continue }
            let tailDue = now >= repairDeadline(for: seq, initial: entry.lastSeen + repairInitialDelay)
            let holeDue = entry.holeExposedAt.map {
                now >= repairDeadline(for: seq, initial: $0 + repairInitialDelay)
            } ?? false
            guard tailDue || holeDue else { continue }
            // When triggered early by an interior hole while the frame is still
            // arriving, only NACK holes strictly below `highestPart` so we do
            // not ask for trailing fragments the host has not sent yet.
            let limit = tailDue ? entry.got.count : min(entry.highestPart, entry.got.count)
            let missing = (0..<limit).filter { entry.got[$0] == nil }.prefix(256).map { UInt16($0) }
            if !missing.isEmpty {
                recordRepair(seq, at: now)
                requestRepair(seq, missing)
            }
        }
        guard let gap = repairGap else { return }
        let expected = gap.sequence
        if pending[expected] == nil,
           now >= repairDeadline(for: expected, initial: gap.since + repairInitialDelay) {
            recordRepair(expected, at: now)
            requestRepair(expected, [])
        }
        if now - gap.since >= reorderAge {
            countMissingVideoFrame(expected)
            noteReferenceChainLoss()
            repairGap = nil
        }
    }

    private func expireReorderState() {
        let now = CFAbsoluteTimeGetCurrent()
        requestMissingParts(at: now)
        var expired = false
        for (seq, entry) in pending {
            // While waiting for a keyframe, unordered deltas ahead of an
            // in-flight reliable IDR can initialize `expectedSeq` before the
            // remaining IDR fragments arrive. Keep that IDR alive for its full
            // reassembly window.
            if entry.isKey, canAcceptOlderKey(seq), now - entry.firstSeen < keyframeReorderAge { continue }
            // Partial fragments older than expectedSeq were already superseded
            // by a newer keyframe. Drop them silently so stale pre-recovery
            // partials never trigger a spurious reference-chain loss.
            if let expected = expectedSeq, Int32(bitPattern: seq &- expected) < 0 {
                pending.removeValue(forKey: seq)
                if entry.isKey { keyframeSeqsInFlight.remove(seq) }
                continue
            }
            // IDR fragments ride the reliable lane. A large keyframe can
            // legitimately take longer than the delta reorder window on a
            // constrained link; expiring it turns that latency into a permanent
            // black-screen/keyframe-request loop. Delta partials remain bounded
            // because they are too stale to be useful after this window.
            if entry.isKey, now - entry.firstSeen < keyframeReorderAge { continue }
            let distance = newestSeq.map { Int32(bitPattern: $0 &- seq) } ?? 0
            if (requestRepair == nil && distance > partialWindow) || now - entry.firstSeen >= reorderAge {
                pending.removeValue(forKey: seq)
                if entry.isKey { keyframeSeqsInFlight.remove(seq) }
                countMissingVideoFrame(seq)
                countMissingVideoFrames(before: seq)
                expired = true
            }
        }
        for (seq, entry) in reordered {
            if let expected = expectedSeq, Int32(bitPattern: seq &- expected) < 0 {
                reordered.removeValue(forKey: seq)
                continue
            }
            let holdForKeyRepair = requestRepair != nil && waitingForKey && isKeyframeInFlight(now: now)
            let retention = holdForKeyRepair ? keyframeReorderAge : reorderAge
            if now - entry.firstSeen >= retention {
                reordered.removeValue(forKey: seq)
                countMissingVideoFrames(before: seq)
                expired = true
            }
        }
        if expired, !waitingForKey {
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "video", event: "video.reorder_expired", fields: [
                    "pending_count": pending.count,
                    "reordered_count": reordered.count,
                ])
            }
            noteReferenceChainLoss()
        }
    }

    private func process(_ data: Data) {
        guard data.count >= 5 else { return }
        // UDP video payloads are zero-copy slices whose first byte is not
        // necessarily Data index zero.
        let base = data.startIndex
        let flags = data[base + 4]
        if flags & 0x10 != 0 {
            processFec(data)
            return
        }
        guard flags & ~0x0F == 0 else { return }
        let seq = data.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self) }
        let isKey = flags & 1 != 0
        let isFragmented = flags & 2 != 0
        let hasTimestamp = flags & 4 != 0
        let isHeartbeat = flags & 8 != 0
        var offset = 5
        var part = 0
        var parts = 1
        if isFragmented {
            guard data.count >= offset + 5 else { return }
            part = Int(data.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: offset, as: UInt16.self) })
            parts = Int(data.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: offset + 2, as: UInt16.self) })
            offset += 4
            guard parts > 0, part < parts else { return }
        }
        var transitMs: Double?
        if hasTimestamp {
            guard data.count >= offset + 8 else { return }
            let sentMs = data.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: offset, as: UInt64.self) }
            transitMs = Date().timeIntervalSince1970 * 1000 - Double(sentMs)
            offset += 8
        }
        if isHeartbeat {
            // Heartbeats carry the next live sequence as a watermark rather
            // than consuming it. A watermark ahead of the decoder means the
            // final delta before the idle period was lost even though no newer
            // frame exists to expose the gap.
            guard data.count == offset else { return }
            stats.bytes += data.count
            stats.msgs += 1
            stats.heartbeats += 1
            if let transitMs { stats.transitMs = transitMs }
            if newestSeq.map({ Int32(bitPattern: seq &- $0) > 0 }) ?? true { newestSeq = seq }
            guard let expected = expectedSeq else { return }
            let diff = Int32(bitPattern: seq &- expected)
            if diff > 0 {
                if requestRepair != nil {
                    expireReorderState()
                } else {
                    countMissingVideoFrames(before: seq)
                    if !waitingForKey { noteReferenceChainLoss() }
                }
            }
            return
        }
        guard data.count > offset else { return }
        stats.bytes += data.count
        stats.msgs += 1
        if let transitMs { stats.transitMs = transitMs }
        if newestSeq.map({ Int32(bitPattern: seq &- $0) > 0 }) ?? true { newestSeq = seq }
        expireReorderState()
        if completedSequences.contains(seq) {
            // Arrival history is also loss evidence. A frame evicted while
            // awaiting an IDR can still be needed after that IDR is repaired.
            // Accept its retransmission without counting a second arrival.
            guard requestRepair != nil, let expected = expectedSeq,
                  Int32(bitPattern: seq &- expected) >= 0, reordered[seq] == nil else { return }
        }
        // Drop fragments of already-delivered or superseded frames before
        // creating pending reassembly entries; otherwise reordered trailing
        // chunks from before an IDR linger in `pending` and fire a false gap.
        // While waiting for a keyframe, allow reliable IDR fragments through
        // even if faster unordered deltas already initialized `expectedSeq`.
        if !(isKey && canAcceptOlderKey(seq)), let expected = expectedSeq, Int32(bitPattern: seq &- expected) < 0 {
            stats.late += 1
            return
        }
        if isKey, parts > 1 {
            keyframeSeqsInFlight.insert(seq)
            keyframeInFlightAt = CFAbsoluteTimeGetCurrent()
        }
        // One throttled request is not a recovery guarantee: SCTP or the
        // host's forced-IDR cooldown can still drop/ignore it. While repair is
        // outstanding, live traffic and the maintenance timer both keep asking
        // unless a reliable IDR is already in flight.
        if waitingForKey { requestKeyframeThrottled(respectInFlight: true) }
        var chunk = data[(base + offset)..<data.endIndex]
        var firstSeen: CFAbsoluteTime? = nil
        var markerArrival: Double?

        if parts > 1 {
            let now = CFAbsoluteTimeGetCurrent()
            let entry = pending[seq] ?? PendingFrame(isKey: isKey, parts: parts, now: now)
            guard entry.parts == parts, entry.isKey == isKey, part < entry.got.count else { return }
            firstSeen = entry.firstSeen
            markerArrival = entry.markerArrival
            entry.lastSeen = now
            if part > entry.highestPart { entry.highestPart = part }
            if entry.got[part] == nil {
                entry.got[part] = chunk
                entry.n += 1
                entry.payloadBytes += chunk.count
            }
            updateHoleExposure(entry, at: now)
            if entry.n < parts {
                if let recovered = tryFecRecover(entry) {
                    pending.removeValue(forKey: seq)
                    repairRequests.removeValue(forKey: seq)
                    stats.fecRecovered += 1
                    deliverCompleteFrame(seq: seq, isKey: isKey, chunk: recovered, parts: entry.parts,
                                 firstSeen: entry.firstSeen, markerArrival: entry.markerArrival, fecRecovered: true)
                    return
                }
                storePending(entry, for: seq)
                return
            }
            pending.removeValue(forKey: seq)
            var joined = Data(capacity: entry.got.reduce(0) { $0 + ($1?.count ?? 0) })
            for piece in entry.got {
                if let piece { joined.append(piece) }
            }
            chunk = joined
        }

        deliverCompleteFrame(seq: seq, isKey: isKey, chunk: chunk, parts: parts, firstSeen: firstSeen, markerArrival: markerArrival)
    }

    private func updateHoleExposure(_ entry: PendingFrame, at now: CFAbsoluteTime) {
        // Received slots never become empty again. Scan each filled slot once.
        while entry.firstMissing < entry.parts, entry.got[entry.firstMissing] != nil {
            entry.firstMissing += 1
        }
        guard entry.highestPart >= entry.firstMissing + 3 else {
            entry.holeExposedAt = nil
            return
        }
        if entry.fecParityCount == 0 && !(entry.isKey && peerSendsFec) {
            entry.holeExposedAt = entry.holeExposedAt ?? now
            return
        }
        // `highestPart` is always a received fragment once any data has
        // arrived, so the number of holes below it is the inclusive span minus
        // the unique received count. Avoid a second full fragment scan for
        // every datagram in large 4K access units.
        let interiorMissing = entry.n == 0 ? 0 : entry.highestPart + 1 - entry.n
        let fecAllowance = max(entry.fecParityCount, entry.isKey ? 3 : 0)
        if interiorMissing > fecAllowance {
            entry.holeExposedAt = entry.holeExposedAt ?? now
        } else {
            entry.holeExposedAt = nil
        }
    }

    private func tryFecRecover(_ entry: PendingFrame) -> Data? {
        let missingCount = entry.parts - entry.n
        guard missingCount > 0,
              entry.fecParityCount > 0,
              entry.fecShards.count >= missingCount,
              let recoveredParts = VideoFecCodec.recover(
                  parts: entry.parts,
                  parityCount: entry.fecParityCount,
                  receivedData: entry.got,
                  receivedParity: entry.fecShards
              ) else { return nil }
        var joined = Data(capacity: recoveredParts.reduce(0) { $0 + $1.count })
        for piece in recoveredParts { joined.append(piece) }
        return joined
    }

    private func processFec(_ data: Data) {
        // Wire layout: [seq: u32 LE][flags: u8 (0x10 | isKey)][parity_idx: u16 LE][parts: u16 LE][parity_count: u8][shard_bytes...]
        guard data.count > 12, data.count - 10 <= Self.maxFecShardLength else { return }
        let base = data.startIndex
        let flags = data[base + 4]
        let isKey = flags & 1 != 0
        let seq = data.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self) }
        let parityIdx = Int(data.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 5, as: UInt16.self) })
        let parts = Int(data.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 7, as: UInt16.self) })
        let parityCount = Int(data[base + 9])
        guard parts >= 2, parts <= 239, parityCount >= 1, parityCount <= 16,
              parts + parityCount <= 255, parityIdx < parityCount else { return }

        peerSendsFec = true
        stats.bytes += data.count
        stats.msgs += 1
        if newestSeq.map({ Int32(bitPattern: seq &- $0) > 0 }) ?? true { newestSeq = seq }
        expireReorderState()
        if completedSequences.contains(seq) {
            guard requestRepair != nil, let expected = expectedSeq,
                  Int32(bitPattern: seq &- expected) >= 0, reordered[seq] == nil else { return }
        }
        if !(isKey && canAcceptOlderKey(seq)), let expected = expectedSeq, Int32(bitPattern: seq &- expected) < 0 {
            stats.late += 1
            return
        }

        let now = CFAbsoluteTimeGetCurrent()
        let entry = pending[seq] ?? PendingFrame(isKey: isKey, parts: parts, now: now)
        guard entry.parts == parts, entry.isKey == isKey,
              entry.fecParityCount == 0 || entry.fecParityCount == parityCount else { return }
        entry.lastSeen = now
        entry.fecParityCount = parityCount
        if entry.fecShards[parityIdx] == nil {
            entry.fecShards[parityIdx] = data[(base + 10)..<data.endIndex]
            entry.payloadBytes += data.count - 10
        }
        updateHoleExposure(entry, at: now)
        if let recovered = tryFecRecover(entry) {
            pending.removeValue(forKey: seq)
            repairRequests.removeValue(forKey: seq)
            stats.fecRecovered += 1
            deliverCompleteFrame(seq: seq, isKey: isKey, chunk: recovered, parts: entry.parts,
                                 firstSeen: entry.firstSeen, markerArrival: entry.markerArrival, fecRecovered: true)
            return
        }
        storePending(entry, for: seq)
    }

    private var pendingBytes: Int { pending.values.reduce(0) { $0 + $1.storageBytes } }

    private func storePending(_ entry: PendingFrame, for seq: UInt32) {
        pending[seq] = entry
        var bytes = pendingBytes
        var evicted = false
        while pending.count > Self.pendingFrameLimit || bytes > Self.pendingByteLimit {
            guard let oldest = pending.min(by: { $0.value.firstSeen < $1.value.firstSeen }) else { break }
            bytes -= oldest.value.storageBytes
            pending.removeValue(forKey: oldest.key)
            repairRequests.removeValue(forKey: oldest.key)
            keyframeSeqsInFlight.remove(oldest.key)
            countMissingVideoFrame(oldest.key)
            evicted = true
        }
        if evicted {
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "video", event: "video.pending_overflow", frameId: seq,
                    fields: ["pending_count": pending.count, "pending_bytes": bytes])
            }
            if !waitingForKey { noteReferenceChainLoss() }
        }
    }

    private func deliverCompleteFrame(seq: UInt32, isKey: Bool, chunk: Data, parts: Int,
                                      firstSeen: CFAbsoluteTime?, markerArrival: Double?, fecRecovered: Bool = false) {
        GamingProbe.shared.assembled(sequence: seq, arrival: markerArrival)
        #if DEBUG
        reassemblyObserver?(ReassemblyTiming(
            seq: seq, bytes: chunk.count, parts: parts, firstSeen: firstSeen,
            completedAt: CFAbsoluteTimeGetCurrent(), fecRecovered: fecRecovered
        ))
        #endif
        if FlightRecorder.isEnabled {
            let reassemblyUs = firstSeen.map { Int64(max(0, (CFAbsoluteTimeGetCurrent() - $0) * 1_000_000)) } ?? 0
            FlightRecorder.shared.record(cat: "video", event: "video.reassembled", frameId: seq, fields: [
                "bytes": chunk.count, "keyframe": isKey, "parts": parts,
                "reassembly_us": reassemblyUs, "fec_recovered": fecRecovered,
            ])
        }

        if isKey {
            stats.keys += 1
            keyframeSeqsInFlight.remove(seq)
            keyframeInFlightAt = CFAbsoluteTimeGetCurrent()
        }

        if expectedSeq == nil { expectedSeq = seq }
        var diff = Int32(bitPattern: seq &- expectedSeq!)
        if diff < 0, isKey, canAcceptOlderKey(seq) {
            expectedSeq = seq
            diff = 0
        }
        // Loss feedback needs a network-arrival denominator, not a decode
        // denominator. Complete access units still count as received while the
        // decoder waits for an IDR; only late duplicates are excluded.
        if diff >= 0, completedSequences.insert(seq).inserted {
            if !missingSequences.contains(seq) { received += 1 }
            completedOrder.append(seq)
            if completedOrder.count > 256 {
                completedSequences.remove(completedOrder.removeFirst())
            }
        }
        if diff < 0 {
            stats.late += 1
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "video", event: "video.late_drop", frameId: seq, fields: [
                    "diff": diff,
                    "keyframe": isKey,
                ])
            }
            return
        }
        if isKey {
            countMissingVideoFrames(before: seq)
            let now = CFAbsoluteTimeGetCurrent()
            for (buffered, entry) in pending where Int32(bitPattern: buffered &- seq) < 0 {
                if waitingForKey, !entry.isKey,
                   now - entry.firstSeen >= prunedPartialLossAge
                       || Int32(bitPattern: seq &- buffered) > partialWindow {
                    countMissingVideoFrame(buffered)
                }
                pending.removeValue(forKey: buffered)
            }
        }
        var deliverNow = diff == 0 && (isKey || !waitingForKey)
        if diff > 0, isKey {
            // A keyframe never depends on the missing deltas before it, so it
            // jumps the reorder window in every state. Older buffered deltas
            // are both undecodable and temporally stale once it exists.
            deliverNow = true
            for buffered in reordered.keys.filter({ Int32(bitPattern: $0 &- seq) < 0 }) {
                reordered.removeValue(forKey: buffered)
            }
        } else if diff > 0 || (waitingForKey && !isKey) {
            // Deltas are worth holding even while waiting for a key: the IDR
            // rides a separate reliable lane, so the first deltas encoded after
            // it can arrive before it. Discarding them creates a fresh gap
            // immediately after recovery and cascades into another request.
            reordered[seq] = (chunk, isKey, CFAbsoluteTimeGetCurrent())
            if reordered.count > window, !waitingForKey {
                if let newestSeq { countMissingVideoFrames(before: newestSeq) }
                noteReferenceChainLoss()
            }
        }

        if deliverNow { deliver(seq, au: chunk, isKey: isKey) }
        while !waitingForKey, let expected = expectedSeq, let entry = reordered[expected] {
            reordered.removeValue(forKey: expected)
            deliver(expected, au: entry.au, isKey: entry.isKey)
        }
    }

    private func deliver(_ seq: UInt32, au: Data, isKey: Bool) {
        expectedSeq = seq &+ 1
        if waitingForKey {
            guard isKey else {
                requestKeyframeThrottled(respectInFlight: true)
                return
            }
            waitingForKey = false
            kfRequestedAt = 0
        }
        stats.fed += 1
        lastDeliveredSeq = seq
        #if DEBUG
        if disablesDecoderForBenchmarks { return }
        #endif
        guard let decoder = ensureDecoder(au) else { return }
        decoder.decode(au, isKey: isKey, seq: seq)
    }

    /// The decoder is created from the first access unit that carries
    /// parameter sets — the codec is whatever the bitstream says it is.
    private func ensureDecoder(_ au: Data) -> VTDecoder? {
        if let decoder { return decoder }
        guard let detected = VTDecoder.detectCodec(au) else {
            undetectedKeys += 1
            if undetectedKeys > 4 {
                undetectedKeys = -1
                queue.async { [weak self] in self?.onUnsupported() }
            }
            return nil
        }
        if detected == .av1, !VTAV1CoreDecoder.videoToolboxAvailable {
            if !unsupportedNotified {
                unsupportedNotified = true
                queue.async { [weak self] in self?.onUnsupported() }
            }
            return nil
        }
        let decoder = VTDecoder(codec: detected)
        decoder.onFault = { [weak self] in self?.queue.async { self?.onDecoderFault() } }
        decoder.onFrame = { [weak self] buffer in
            self?.onBuffer(buffer)
            self?.queue.async {
                self?.decodedWidth = CVPixelBufferGetWidth(buffer)
                self?.decodedHeight = CVPixelBufferGetHeight(buffer)
                self?.consecutiveFaults = 0
            }
        }
        codec = detected
        self.decoder = decoder
        return decoder
    }
}

/// GF(2^8) Cauchy Reed-Solomon decoder (and test encoder) matching `udp_transport.rs`.
enum VideoFecCodec {
    private static let tables: (exp: [UInt8], log: [UInt8], multiply: ContiguousArray<UInt8>) = {
        var exp = [UInt8](repeating: 0, count: 512)
        var log = [UInt8](repeating: 0, count: 256)
        var x: UInt16 = 1
        for i in 0..<255 {
            exp[i] = UInt8(x)
            exp[i + 255] = UInt8(x)
            log[Int(x)] = UInt8(i)
            x <<= 1
            if x & 0x100 != 0 {
                x ^= 0x11d
            }
        }
        exp[510] = exp[0]
        exp[511] = exp[1]

        // One row per coefficient. The row in active use is only 256 bytes, so
        // the per-byte hot loop stays cache-resident and avoids repeated log/exp
        // indexing and bounds checks.
        var multiply = ContiguousArray<UInt8>(repeating: 0, count: 256 * 256)
        for a in 1..<256 {
            for b in 1..<256 {
                multiply[(a << 8) | b] = exp[Int(log[a]) + Int(log[b])]
            }
        }
        return (exp, log, multiply)
    }()

    @inline(__always)
    private static func mul(_ a: UInt8, _ b: UInt8) -> UInt8 {
        tables.multiply[(Int(a) << 8) | Int(b)]
    }

    @inline(__always)
    private static func inv(_ a: UInt8) -> UInt8 {
        tables.exp[255 - Int(tables.log[Int(a)])]
    }

    @inline(__always)
    private static func cauchyCoef(parityIdx: Int, dataIdx: Int, parityCount: Int) -> UInt8 {
        inv(UInt8(parityIdx) ^ UInt8(parityCount + dataIdx))
    }

    @inline(__always)
    private static func xorBytes(
        destination: UnsafeMutablePointer<UInt8>,
        source: UnsafePointer<UInt8>,
        count: Int
    ) {
        var index = 0
        while index < count {
            destination[index] ^= source[index]
            index += 1
        }
    }

    @inline(__always)
    private static func multiplyXor(
        destination: UnsafeMutablePointer<UInt8>,
        source: UnsafePointer<UInt8>,
        count: Int,
        coefficient: UInt8,
        multiplyTable: UnsafePointer<UInt8>
    ) {
        guard coefficient != 1 else {
            xorBytes(destination: destination, source: source, count: count)
            return
        }
        let row = Int(coefficient) << 8
        var index = 0
        while index < count {
            destination[index] ^= multiplyTable[row | Int(source[index])]
            index += 1
        }
    }

    @inline(__always)
    private static func multiplyInPlace(
        _ bytes: UnsafeMutablePointer<UInt8>,
        count: Int,
        coefficient: UInt8,
        multiplyTable: UnsafePointer<UInt8>
    ) {
        guard coefficient != 1 else { return }
        let row = Int(coefficient) << 8
        var index = 0
        while index < count {
            bytes[index] = multiplyTable[row | Int(bytes[index])]
            index += 1
        }
    }

    /// Encodes `parityCount` GF(2^8) Cauchy parity payloads (without the 10-byte FEC header).
    static func encodeParityShards(chunks: [Data], parityCount: Int) -> [Data] {
        guard chunks.count >= 2, parityCount >= 1, chunks.count + parityCount <= 255 else { return [] }
        let maxLen = chunks.reduce(0) { max($0, $1.count) }
        let shardLen = 2 + maxLen
        var out: [Data] = []
        out.reserveCapacity(parityCount)
        tables.multiply.withUnsafeBufferPointer { tableBuffer in
            guard let multiplyTable = tableBuffer.baseAddress else { return }
            for parityIdx in 0..<parityCount {
                var shard = [UInt8](repeating: 0, count: shardLen)
                shard.withUnsafeMutableBufferPointer { shardBuffer in
                    guard let destination = shardBuffer.baseAddress else { return }
                    for (dataIdx, chunk) in chunks.enumerated() {
                        let coefficient = cauchyCoef(parityIdx: parityIdx, dataIdx: dataIdx, parityCount: parityCount)
                        // Cauchy input rows are zero-padded to the shard width. Zero
                        // coefficients contribute nothing, so only encode the real
                        // two-byte length prefix and payload instead of copying and
                        // multiplying a full padded temporary for every fragment.
                        let length = UInt16(chunk.count)
                        destination[0] ^= mul(coefficient, UInt8(length & 0xff))
                        destination[1] ^= mul(coefficient, UInt8(length >> 8))
                        if !chunk.isEmpty {
                            chunk.withUnsafeBytes { raw in
                                guard let source = raw.bindMemory(to: UInt8.self).baseAddress else { return }
                                multiplyXor(
                                    destination: destination.advanced(by: 2),
                                    source: source,
                                    count: chunk.count,
                                    coefficient: coefficient,
                                    multiplyTable: multiplyTable
                                )
                            }
                        }
                    }
                }
                out.append(Data(shard))
            }
        }
        return out
    }

    /// Recovers missing data fragments using received data fragments and GF(2^8) Cauchy parity shards.
    static func recover(
        parts: Int,
        parityCount: Int,
        receivedData: [Data?],
        receivedParity: [Int: Data]
    ) -> [Data]? {
        guard parts >= 2, receivedData.count == parts, parts + parityCount <= 255 else { return nil }
        var missing: [Int] = []
        for index in 0..<parts where receivedData[index] == nil {
            missing.append(index)
        }
        if missing.isEmpty {
            return receivedData.compactMap { $0 }
        }
        let recoveryCount = missing.count
        guard receivedParity.count >= recoveryCount else { return nil }
        let chosenParity = Array(receivedParity.sorted { $0.key < $1.key }.prefix(recoveryCount))
        guard let shardLen = chosenParity.first?.value.count, shardLen >= 2 else { return nil }
        for (_, shard) in chosenParity where shard.count != shardLen { return nil }
        for chunk in receivedData {
            if let chunk, 2 + chunk.count > shardLen { return nil }
        }

        var matrix = [UInt8](repeating: 0, count: recoveryCount * recoveryCount)
        var rhs = [UInt8](repeating: 0, count: recoveryCount * shardLen)
        var singular = false
        tables.multiply.withUnsafeBufferPointer { tableBuffer in
            guard let multiplyTable = tableBuffer.baseAddress else { return }
            rhs.withUnsafeMutableBufferPointer { rhsBuffer in
                guard let rhsBase = rhsBuffer.baseAddress else { return }
                for (row, entry) in chosenParity.enumerated() {
                    let parityIdx = entry.key
                    let rowPtr = rhsBase.advanced(by: row * shardLen)
                    entry.value.withUnsafeBytes { raw in
                        guard let source = raw.bindMemory(to: UInt8.self).baseAddress else { return }
                        rowPtr.assign(from: source, count: shardLen)
                    }
                    for dataIdx in 0..<parts {
                        guard let chunk = receivedData[dataIdx] else { continue }
                        let coefficient = cauchyCoef(parityIdx: parityIdx, dataIdx: dataIdx, parityCount: parityCount)
                        let length = UInt16(chunk.count)
                        rowPtr[0] ^= mul(coefficient, UInt8(length & 0xff))
                        rowPtr[1] ^= mul(coefficient, UInt8(length >> 8))
                        if !chunk.isEmpty {
                            chunk.withUnsafeBytes { raw in
                                guard let source = raw.bindMemory(to: UInt8.self).baseAddress else { return }
                                multiplyXor(
                                    destination: rowPtr.advanced(by: 2),
                                    source: source,
                                    count: chunk.count,
                                    coefficient: coefficient,
                                    multiplyTable: multiplyTable
                                )
                            }
                        }
                    }
                    for (column, missingIdx) in missing.enumerated() {
                        matrix[row * recoveryCount + column] = cauchyCoef(
                            parityIdx: parityIdx,
                            dataIdx: missingIdx,
                            parityCount: parityCount
                        )
                    }
                }

                // Gauss-Jordan elimination over GF(2^8). Matrix rows and parity
                // payloads both live in flat contiguous storage; payload row
                // arithmetic uses raw buffers after the wire-size validation above.
                for column in 0..<recoveryCount {
                    guard let pivotRow = (column..<recoveryCount).first(where: {
                        matrix[$0 * recoveryCount + column] != 0
                    }) else {
                        singular = true
                        return
                    }
                    if pivotRow != column {
                        for index in 0..<recoveryCount {
                            matrix.swapAt(
                                pivotRow * recoveryCount + index,
                                column * recoveryCount + index
                            )
                        }
                        let pivotPtr = rhsBase.advanced(by: pivotRow * shardLen)
                        let columnPtr = rhsBase.advanced(by: column * shardLen)
                        for index in 0..<shardLen {
                            let value = pivotPtr[index]
                            pivotPtr[index] = columnPtr[index]
                            columnPtr[index] = value
                        }
                    }
                    let inversePivot = inv(matrix[column * recoveryCount + column])
                    if inversePivot != 1 {
                        for index in column..<recoveryCount {
                            let offset = column * recoveryCount + index
                            matrix[offset] = mul(matrix[offset], inversePivot)
                        }
                        multiplyInPlace(
                            rhsBase.advanced(by: column * shardLen),
                            count: shardLen,
                            coefficient: inversePivot,
                            multiplyTable: multiplyTable
                        )
                    }
                    for row in 0..<recoveryCount where row != column {
                        let factor = matrix[row * recoveryCount + column]
                        if factor == 0 { continue }
                        for index in column..<recoveryCount {
                            let rowOffset = row * recoveryCount + index
                            matrix[rowOffset] ^= mul(factor, matrix[column * recoveryCount + index])
                        }
                        multiplyXor(
                            destination: rhsBase.advanced(by: row * shardLen),
                            source: rhsBase.advanced(by: column * shardLen),
                            count: shardLen,
                            coefficient: factor,
                            multiplyTable: multiplyTable
                        )
                    }
                }
            }
        }

        // `return` inside the nested buffer closure cannot directly return nil
        // from `recover`; carry singularity out explicitly and keep the diagonal
        // check as a defensive verification of the completed elimination.
        guard !singular else { return nil }
        for index in 0..<recoveryCount {
            guard matrix[index * recoveryCount + index] == 1 else { return nil }
        }

        var result = receivedData
        for (index, missingIdx) in missing.enumerated() {
            let rowOffset = index * shardLen
            let length = Int(rhs[rowOffset]) | (Int(rhs[rowOffset + 1]) << 8)
            guard 2 + length <= shardLen else { return nil }
            result[missingIdx] = rhs.withUnsafeBufferPointer { buffer in
                guard let base = buffer.baseAddress else { return Data() }
                return Data(bytes: base.advanced(by: rowOffset + 2), count: length)
            }
        }
        return result.compactMap { $0 }
    }
}
