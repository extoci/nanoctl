import Foundation
import Network
import os

/// Binary wire framing for the direct UDP transport (matches `udp_transport.rs`).
enum UdpWire {
    static let version: UInt8 = 1
    static let headerLength = 10

    enum Cap {
        static let videoFec: UInt8 = 1 << 0
    }

    enum Kind: UInt8 {
        case hello = 0x01
        case helloAck = 0x02
        case ping = 0x03
        case pong = 0x04
        case video = 0x10
        case audio = 0x11
        case videoFec = 0x12
        case input = 0x20
        case keyframeReq = 0x21
        case linkStats = 0x22
        case gamepadFeedback = 0x23
        case videoRepair = 0x24
        case rttReport = 0x25
    }

    struct Header: Equatable {
        let kind: Kind
        let flags: UInt8
        let token: UInt64
    }

    static func encode(kind: Kind, flags: UInt8 = 0, token: UInt64, payload: Data = Data()) -> Data {
        var out = Data(capacity: headerLength + payload.count)
        out.append((version << 6) | (kind.rawValue & 0x3F))
        out.append(flags)
        var leToken = token.littleEndian
        withUnsafeBytes(of: &leToken) { out.append(contentsOf: $0) }
        out.append(payload)
        return out
    }

    static func decode(_ data: Data) -> (Header, Data)? {
        guard data.count >= headerLength else { return nil }
        let b0 = data[data.startIndex]
        guard (b0 >> 6) == version, let kind = Kind(rawValue: b0 & 0x3F) else { return nil }
        let flags = data[data.startIndex + 1]
        var rawToken: UInt64 = 0
        _ = withUnsafeMutableBytes(of: &rawToken) { dst in
            data.copyBytes(to: dst, from: (data.startIndex + 2)..<(data.startIndex + 10))
        }
        let token = UInt64(littleEndian: rawToken)
        let payload = data.subdata(in: (data.startIndex + headerLength)..<data.endIndex)
        return (Header(kind: kind, flags: flags, token: token), payload)
    }

    static func encodeLinkStats(received: UInt32, lost: UInt32, rttMs: UInt16) -> Data {
        var out = Data(capacity: 10)
        var r = received.littleEndian
        var l = lost.littleEndian
        var rtt = rttMs.littleEndian
        withUnsafeBytes(of: &r) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: &l) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: &rtt) { out.append(contentsOf: $0) }
        return out
    }
}

/// Validates sequenced transient gamepad haptics. The UDP payload is
/// `[u32 sequence LE][wire-v3 feedback]`; each slot has independent rumble
/// and trigger-rumble lanes so a delayed packet cannot reapply older motor state.
struct UdpGamepadFeedbackSequenceValidator {
    private var lastSequences = [UInt32?](repeating: nil, count: 8)

    mutating func accept(_ payload: Data) -> GamepadFeedbackMessage? {
        guard payload.count >= 8 else { return nil }
        let start = payload.startIndex
        let sequence = UInt32(payload[start]) |
            UInt32(payload[start + 1]) << 8 |
            UInt32(payload[start + 2]) << 16 |
            UInt32(payload[start + 3]) << 24
        let wire = payload.subdata(in: (start + 4)..<payload.endIndex)
        guard let feedback = GamepadExtendedWire.decodeFeedback(wire),
              let lane = Self.lane(for: feedback) else { return nil }
        if let last = lastSequences[lane], !Self.isNewer(sequence, than: last) { return nil }
        lastSequences[lane] = sequence
        return feedback
    }

    private static func lane(for feedback: GamepadFeedbackMessage) -> Int? {
        switch feedback {
        case let .rumble(slot, _, _, _):
            return Int(slot) * 2
        case let .triggerRumble(slot, _, _):
            return Int(slot) * 2 + 1
        default:
            return nil
        }
    }

    private static func isNewer(_ sequence: UInt32, than last: UInt32) -> Bool {
        sequence != last && sequence &- last < 0x8000_0000
    }
}

/// Direct UDP media and low-latency input transport over Tailscale (or loopback),
/// replacing WebRTC ICE/DTLS/SCTP for native clients.
final class UdpTransport {
    private let log = AppLogger(subsystem: "ai.nanoctl.viewer", category: "udp")
    private let queue = DispatchQueue(label: "nanoctl.udp.transport", qos: .userInteractive)
    private let token: UInt64
    private let connection: NWConnection
    private var helloTimer: DispatchSourceTimer?
    private var pingTimer: DispatchSourceTimer?
    private var connected = false
    private var stopped = false
    private var feedbackSequenceValidator = UdpGamepadFeedbackSequenceValidator()
    private var startedAtMs: UInt64 = 0
    private var lastReceivedAtMs: UInt64 = 0
    private let rttLock = NSLock()
    private var latestPong: (sentMs: UInt64, receivedMs: UInt64, rttMs: Double)?
    var rttMs: Double? {
        rttLock.withLock {
            guard let latestPong, Self.monotonicNowMs() - latestPong.receivedMs <= 2_000 else { return nil }
            return latestPong.rttMs
        }
    }

    private var wireRttMs: UInt16? { rttMs.map { UInt16(clamping: max(1, Int($0))) } }

    static func monotonicNowMs() -> UInt64 {
        DispatchTime.now().uptimeNanoseconds / 1_000_000
    }

    static func computeRttMs(sentMs: UInt64, nowMs: UInt64) -> Double? {
        guard nowMs >= sentMs else { return nil }
        let delta = nowMs - sentMs
        guard delta < 10_000 else { return nil }
        return Double(delta)
    }

    var onConnected: (() -> Void)?
    var onDisconnected: ((String) -> Void)?
    var onVideo: ((Data) -> Void)?
    /// Accepted pong samples, delivered on the transport queue like video.
    var onRttUpdate: ((Double) -> Void)?
    var onAudio: ((Data) -> Void)?
    var onGamepadFeedback: ((GamepadFeedbackMessage) -> Void)?

    init?(host: String, port: Int, tokenHex: String) {
        guard (1...65535).contains(port),
              let portNum = NWEndpoint.Port(rawValue: UInt16(port)),
              let parsedToken = UInt64(tokenHex, radix: 16) else { return nil }
        self.token = parsedToken
        let params = NWParameters.udp
        params.serviceClass = .interactiveVideo
        self.connection = NWConnection(host: NWEndpoint.Host(host), port: portNum, using: params)
    }

    func start() {
        queue.async {
            guard !self.stopped else { return }
            self.startedAtMs = Self.monotonicNowMs()
            self.connection.stateUpdateHandler = { [weak self] state in
                guard let self, !self.stopped else { return }
                switch state {
                case .ready:
                    self.log.info("UDP socket ready; sending HELLO")
                    self.startHelloLoop()
                    self.receiveNext()
                case .failed(let error):
                    self.log.error("UDP connection failed: \(error.localizedDescription)")
                    self.handleFailure("UDP connection failed.")
                default:
                    break
                }
            }
            self.connection.start(queue: self.queue)
        }
    }

    func stop() {
        queue.async {
            guard !self.stopped else { return }
            self.stopped = true
            self.helloTimer?.cancel()
            self.helloTimer = nil
            self.pingTimer?.cancel()
            self.pingTimer = nil
            self.connection.stateUpdateHandler = nil
            self.connection.cancel()
            self.onVideo = nil
            self.onRttUpdate = nil
            self.onAudio = nil
            self.onConnected = nil
            self.onDisconnected = nil
            self.onGamepadFeedback = nil
        }
    }

    func sendInput(_ data: Data) {
        let packet = UdpWire.encode(kind: .input, token: token, payload: data)
        queue.async {
            guard !self.stopped, self.connected else { return }
            self.connection.send(content: packet, completion: .idempotent)
        }
    }

    func sendKeyframeRequest() {
        let packet = UdpWire.encode(kind: .keyframeReq, token: token)
        queue.async {
            guard !self.stopped else { return }
            self.connection.send(content: packet, completion: .idempotent)
        }
    }

    func sendVideoRepair(sequence: UInt32, missingParts: [UInt16]) {
        var payload = Data()
        var seq = sequence.littleEndian
        withUnsafeBytes(of: &seq) { payload.append(contentsOf: $0) }
        for part in missingParts.prefix(256) {
            var value = part.littleEndian
            withUnsafeBytes(of: &value) { payload.append(contentsOf: $0) }
        }
        let packet = UdpWire.encode(kind: .videoRepair, token: token, payload: payload)
        queue.async {
            guard !self.stopped, self.connected else { return }
            self.connection.send(content: packet, completion: .idempotent)
        }
    }

    func sendLinkStats(received: UInt32, lost: UInt32) {
        queue.async {
            guard !self.stopped, self.connected else { return }
            let payload = UdpWire.encodeLinkStats(received: received, lost: lost, rttMs: self.wireRttMs ?? 0)
            let packet = UdpWire.encode(kind: .linkStats, token: self.token, payload: payload)
            self.connection.send(content: packet, completion: .idempotent)
        }
    }

    func sendRttReport() {
        queue.async {
            guard !self.stopped, self.connected, let rtt = self.wireRttMs else { return }
            var value = rtt.littleEndian
            let payload = withUnsafeBytes(of: &value) { Data($0) }
            let packet = UdpWire.encode(kind: .rttReport, token: self.token, payload: payload)
            self.connection.send(content: packet, completion: .idempotent)
        }
    }

    private func startHelloLoop() {
        helloTimer?.cancel()
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now(), repeating: .milliseconds(50))
        timer.setEventHandler { [weak self] in
            guard let self, !self.stopped else { return }
            if self.connected {
                self.helloTimer?.cancel()
                self.helloTimer = nil
                return
            }
            if Self.monotonicNowMs() - self.startedAtMs > 8_000 {
                self.handleFailure("UDP handshake timed out.")
                return
            }
            let hello = UdpWire.encode(kind: .hello, flags: UdpWire.Cap.videoFec, token: self.token)
            self.connection.send(content: hello, completion: .idempotent)
        }
        timer.resume()
        helloTimer = timer
    }

    private func startPingLoop() {
        pingTimer?.cancel()
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + .milliseconds(100), repeating: .milliseconds(250))
        timer.setEventHandler { [weak self] in
            guard let self, !self.stopped, self.connected else { return }
            let now = Self.monotonicNowMs()
            if now - self.lastReceivedAtMs > 8_000 {
                self.handleFailure("UDP connection lost.")
                return
            }
            var ts = now.littleEndian
            let payload = withUnsafeBytes(of: &ts) { Data($0) }
            let ping = UdpWire.encode(kind: .ping, token: self.token, payload: payload)
            self.connection.send(content: ping, completion: .idempotent)
        }
        timer.resume()
        pingTimer = timer
    }

    private func receiveNext() {
        connection.receiveMessage { [weak self] content, _, _, error in
            guard let self, !self.stopped else { return }
            if let data = content, !data.isEmpty {
                self.handleDatagram(data)
            }
            if let error {
                self.log.debug("UDP receive error: \(error.localizedDescription)")
                if case .posix(let code) = error, code == .ECANCELED {
                    return
                }
            }
            self.receiveNext()
        }
    }

    private func handleDatagram(_ data: Data) {
        guard let (header, payload) = UdpWire.decode(data), header.token == token else { return }
        let arrivedAtMs = Self.monotonicNowMs()
        lastReceivedAtMs = arrivedAtMs

        switch header.kind {
        case .helloAck:
            if !connected {
                connected = true
                helloTimer?.cancel()
                helloTimer = nil
                startPingLoop()
                log.info("UDP transport connected")
                let cb = onConnected
                DispatchQueue.main.async { cb?() }
            }
        case .pong:
            if payload.count >= 8 {
                var rawTs: UInt64 = 0
                _ = withUnsafeMutableBytes(of: &rawTs) { dst in
                    payload.copyBytes(to: dst, from: payload.startIndex..<(payload.startIndex + 8))
                }
                let sentMs = UInt64(littleEndian: rawTs)
                if let sampleMs = Self.computeRttMs(sentMs: sentMs, nowMs: arrivedAtMs) {
                    let updated = rttLock.withLock {
                        guard latestPong.map({ sentMs > $0.sentMs }) ?? true else { return false }
                        latestPong = (sentMs, arrivedAtMs, sampleMs)
                        return true
                    }
                    if updated { onRttUpdate?(sampleMs) }
                }
            }
        case .video, .videoFec:
            onVideo?(payload)
        case .audio:
            // Audio payload: [u32 seq LE][u32 ts LE][opus bytes]
            if payload.count > 8 {
                onAudio?(payload)
            }
        case .gamepadFeedback:
            if let feedback = feedbackSequenceValidator.accept(payload) {
                let cb = onGamepadFeedback
                DispatchQueue.main.async { cb?(feedback) }
            }
        default:
            break
        }
    }

    private func handleFailure(_ reason: String) {
        guard !stopped else { return }
        stopped = true
        helloTimer?.cancel()
        helloTimer = nil
        pingTimer?.cancel()
        pingTimer = nil
        connection.cancel()
        let cb = onDisconnected
        DispatchQueue.main.async { cb?(reason) }
    }
}
