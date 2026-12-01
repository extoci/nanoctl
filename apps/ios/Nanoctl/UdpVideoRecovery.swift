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
        case retryUdp
        case useRtp
    }

    private(set) var failedCodecs: Set<String> = []
    private var restartedCodecs: Set<String> = []
    private var faultSince: Double?
    private var decodedFrames = 0
    var awaitingDecoderRecovery: Bool { faultSince != nil }

    mutating func beginAttempt() {
        faultSince = nil
        decodedFrames = 0
    }

    mutating func handle(_ event: Event, codec: String, candidates: [String], now: Double) -> Action {
        switch event {
        case .packetLoss:
            return .keepStreaming
        case .decodedFrames(let count):
            if count > decodedFrames {
                decodedFrames = count
                faultSince = nil
            }
            return .keepStreaming
        case .decoderFault:
            if faultSince == nil { faultSince = now }
            // Replacement keyframes and encoder reconfiguration get time to
            // recover. A few faults in one burst do not condemn the codec.
            guard now - faultSince! >= 8 else { return .keepStreaming }
        case .unsupportedCodec:
            break
        case .mediaStalled:
            // A stall alone does not prove codec failure. Restart the same
            // codec once, then use the other transport if it still has no video.
            return restartedCodecs.insert(codec).inserted ? .retryUdp : .useRtp
        case .transportFailed:
            return .useRtp
        }
        failedCodecs.insert(codec)
        return candidates.contains { !failedCodecs.contains($0) } ? .retryUdp : .useRtp
    }
}
