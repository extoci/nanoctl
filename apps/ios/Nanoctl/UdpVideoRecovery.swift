/// Congestion does not identify a bad codec. Keep the current codec for loss
/// and for one media restart; exclude it only after an unsupported bitstream
/// or persistent decoder faults with no successful output during recovery.
struct UdpVideoRecovery {
    enum Event {
        case packetLoss
        case decodedFrames(Int)
        case decoderFault
        case unsupportedCodec
        case mediaStalled
        case transportFailed
    }

    enum Action: Equatable {
        case keepStreaming
        case retryUdp([String])
        case stop
        case reconnect
    }

    private(set) var failedCodecs: Set<String> = []
    private var restartedCodecs: Set<String> = []
    private var faultSince: Double?
    private var decodedFrames = 0
    private var healthySince: Double?
    private var lastDecodedAt: Double?
    var awaitingDecoderRecovery: Bool { faultSince != nil }

    static func offer(compatible: [String], retrying: [String]?) -> [String] {
        guard let retrying else { return compatible }
        let supported = retrying.filter { compatible.contains($0) }
        // A host can withdraw an encoder after it fails. A pinned retry must
        // not turn that capability change into an endless empty-offer loop.
        return supported.isEmpty ? compatible : supported
    }

    mutating func beginAttempt() {
        faultSince = nil
        decodedFrames = 0
        healthySince = nil
        lastDecodedAt = nil
    }

    mutating func handle(_ event: Event, codec: String, candidates: [String], now: Double) -> Action {
        switch event {
        case .packetLoss:
            return .keepStreaming
        case .decodedFrames(let count):
            if count > decodedFrames {
                if lastDecodedAt.map({ now - $0 <= 2 }) != true { healthySince = now }
                lastDecodedAt = now
                if let healthySince, now - healthySince >= 10 { restartedCodecs.remove(codec) }
                decodedFrames = count
                faultSince = nil
            }
            return .keepStreaming
        case .decoderFault:
            healthySince = nil
            lastDecodedAt = nil
            if faultSince == nil { faultSince = now }
            // Replacement keyframes and encoder reconfiguration get time to
            // recover. A few faults in one burst do not condemn the codec.
            guard now - faultSince! >= 8 else { return .keepStreaming }
        case .unsupportedCodec:
            break
        case .mediaStalled:
            // A stall alone does not prove codec failure. Restart the same
            // codec once, then use the other transport if it still has no video.
            healthySince = nil
            lastDecodedAt = nil
            return restartedCodecs.insert(codec).inserted ? .retryUdp([codec]) : .stop
        case .transportFailed:
            return .reconnect
        }
        failedCodecs.insert(codec)
        let remaining = candidates.filter { !failedCodecs.contains($0) }
        return remaining.isEmpty ? .stop : .retryUdp(remaining)
    }
}
