import CoreVideo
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
        let width: Int
        let height: Int
        let maintenanceScheduled: Bool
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
        // Leave time for the retransmission to return before asking again.
        rttMs.map { max(0.04, $0 / 1000 + 0.02) } ?? 0.08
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

    /// Only mutated on `queue`; read through `snapshot()` from other actors.
    private var stats = Stats()
    // Link-quality counters drained by `takeLinkStats`.
    private var received = 0
    private var lost = 0
    private var undetectedKeys = 0

    private var expectedSeq: UInt32?
    private var waitingForKey = true
    private var kfRequestedAt: CFAbsoluteTime = 0
    private var keyframeSeqsInFlight: Set<UInt32> = []
    private var keyframeInFlightAt: CFAbsoluteTime = 0
    private var pending: [UInt32: (isKey: Bool, parts: Int, got: [Data?], n: Int, firstSeen: CFAbsoluteTime, lastSeen: CFAbsoluteTime)] = [:]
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
    private var maintenanceTimer: DispatchSourceTimer?
    private var maintenanceDeadline: CFAbsoluteTime?
    private var maintenanceGeneration: UInt64 = 0
    private var stopped = false
    private var consecutiveFaults = 0
    private var unsupportedNotified = false
    private let maxConsecutiveFaults = 3
    private let queue = DispatchQueue(label: "nanoctl.dcvideo", qos: .userInteractive)

    init(codec hint: VTDecoder.Codec? = nil) {
        codecHint = hint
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

    /// Rolling loss fraction plus the counters since the last call.
    func takeLinkStats() -> (fractionLost: Double, transitMs: Double, frames: Int, lost: Int) {
        var lost = 0
        var received = 0
        var transit = 0.0
        queue.sync {
            lost = self.lost
            received = self.received
            transit = stats.transitMs
            self.lost = 0
            self.received = 0
        }
        let total = lost + received
        return (total > 0 ? Double(lost) / Double(total) : 0, transit, received, lost)
    }

    func statusSnapshot() -> Status {
        queue.sync {
            Status(stats: stats, codec: codec, decoded: decoder?.decoded ?? 0,
                   dropped: decoder?.dropped ?? 0, faulted: (decoder?.faults ?? 0) > 0,
                   expectedSeq: expectedSeq, waitingForKey: waitingForKey,
                   reorderedCount: reordered.count, pendingCount: pending.count,
                   width: decodedWidth, height: decodedHeight,
                   maintenanceScheduled: maintenanceTimer != nil)
        }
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
            if stale && !(entry.isKey && waitingForKey) {
                include(now)
                continue
            }
            include(entry.firstSeen + (entry.isKey ? keyframeReorderAge : reorderAge))
            if requestRepair != nil {
                include(repairDeadline(for: seq, initial: entry.lastSeen + repairInitialDelay))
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
            include(isKeyframeInFlight(now: now) ? max(retry, keyframeInFlightAt + keyframeInflightRetryAge) : retry)
        }
        guard let deadline else {
            if maintenanceTimer != nil { cancelMaintenance() }
            return
        }
        guard maintenanceDeadline != deadline else { return }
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
            guard CFAbsoluteTimeGetCurrent() >= deadline else { return }
            self.cancelMaintenance()
            self.expireReorderState()
            if self.waitingForKey { self.requestKeyframeThrottled(respectInFlight: true) }
            self.scheduleMaintenance()
        }
        maintenanceTimer = timer
        maintenanceDeadline = deadline
        timer.resume()
    }

    private func isKeyframeInFlight(now: CFAbsoluteTime) -> Bool {
        !keyframeSeqsInFlight.isEmpty && now - keyframeInFlightAt < keyframeInflightRetryAge
    }

    private func requestKeyframeThrottled(respectInFlight: Bool = false) {
        let now = CFAbsoluteTimeGetCurrent()
        if respectInFlight, isKeyframeInFlight(now: now) { return }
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
               !(entry.isKey && waitingForKey) { continue }
            guard now >= repairDeadline(for: seq, initial: entry.lastSeen + repairInitialDelay) else { continue }
            let missing = entry.got.indices.filter { entry.got[$0] == nil }.prefix(256).map { UInt16($0) }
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
            if entry.isKey, waitingForKey, now - entry.firstSeen < keyframeReorderAge { continue }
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
            noteReferenceChainLoss()
        }
    }

    private func process(_ data: Data) {
        guard data.count >= 5 else { return }
        let flags = data[4]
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
        if !(isKey && waitingForKey), let expected = expectedSeq, Int32(bitPattern: seq &- expected) < 0 {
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
        var chunk = data.subdata(in: offset..<data.count)

        if parts > 1 {
            var entry = pending[seq] ?? (isKey, parts, [Data?](repeating: nil, count: parts), 0, CFAbsoluteTimeGetCurrent(), CFAbsoluteTimeGetCurrent())
            guard entry.parts == parts, entry.isKey == isKey, part < entry.got.count else { return }
            entry.lastSeen = CFAbsoluteTimeGetCurrent()
            if entry.got[part] == nil {
                entry.got[part] = chunk
                entry.n += 1
            }
            if entry.n < parts {
                pending[seq] = entry
                // Bounded repair state: loss must never turn fragmented-frame
                // bookkeeping into an hours-long memory leak. Thirty-two access
                // units is far beyond the reorder window but tiny in memory.
                if pending.count > 32 {
                    pending.removeAll(keepingCapacity: true)
                    if !waitingForKey {
                        waitingForKey = true
                        stats.gaps += 1
                        requestKeyframeThrottled()
                    }
                }
                return
            }
            pending.removeValue(forKey: seq)
            var joined = Data(capacity: entry.got.reduce(0) { $0 + ($1?.count ?? 0) })
            for piece in entry.got.compactMap({ $0 }) { joined.append(piece) }
            chunk = joined
        }

        if isKey {
            stats.keys += 1
            keyframeSeqsInFlight.remove(seq)
            keyframeInFlightAt = CFAbsoluteTimeGetCurrent()
        }

        if expectedSeq == nil { expectedSeq = seq }
        var diff = Int32(bitPattern: seq &- expectedSeq!)
        if diff < 0, isKey, waitingForKey {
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
