import Foundation
import Network
import os

/// Binary wire framing for the direct UDP transport (matches `udp_transport.rs`).
enum UdpWire {
    static let version: UInt8 = 1
    static let headerLength = 10
    static let videoRequestProgress: UInt8 = 1 << 1

    enum Cap {
        static let videoFec: UInt8 = 1 << 0
        static let videoProgress: UInt8 = 1 << 2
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
        case gamepadHaptics = 0x26
        case videoProgress = 0x27
    }

    struct Header: Equatable {
        let kind: Kind
        let flags: UInt8
        let token: UInt64
    }

    static func encode(kind: Kind, flags: UInt8 = 0, token: UInt64, payload: Data = Data()) -> Data {
        let total = headerLength + payload.count
        let leToken = token.littleEndian
        var out = Data(count: total)
        out.withUnsafeMutableBytes { dst in
            dst[0] = (version << 6) | (kind.rawValue & 0x3F)
            dst[1] = flags
            dst[2] = UInt8(truncatingIfNeeded: leToken)
            dst[3] = UInt8(truncatingIfNeeded: leToken >> 8)
            dst[4] = UInt8(truncatingIfNeeded: leToken >> 16)
            dst[5] = UInt8(truncatingIfNeeded: leToken >> 24)
            dst[6] = UInt8(truncatingIfNeeded: leToken >> 32)
            dst[7] = UInt8(truncatingIfNeeded: leToken >> 40)
            dst[8] = UInt8(truncatingIfNeeded: leToken >> 48)
            dst[9] = UInt8(truncatingIfNeeded: leToken >> 56)
            if !payload.isEmpty, let base = dst.baseAddress {
                payload.copyBytes(to: base.advanced(by: headerLength).assumingMemoryBound(to: UInt8.self), count: payload.count)
            }
        }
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
        let payloadRange = (data.startIndex + headerLength)..<data.endIndex
        // Video datagrams dominate bandwidth. Keep their payload as a slice of
        // the received datagram so DCVideo can reassemble without an extra copy;
        // lower-rate control/audio payloads stay normalized for simpler indexing.
        let payload = switch kind {
        case .video, .videoFec: data[payloadRange]
        default: data.subdata(in: payloadRange)
        }
        return (Header(kind: kind, flags: flags, token: token), payload)
    }

    /// Acknowledge groups of five contiguous fragments of the opening keyframe.
    /// A gap outside the reorder window leaves the host on its normal timer.
    struct VideoProgress {
        private var frame: (UInt32, UInt16)?
        private var confirmed: UInt16 = 0
        private var received: UInt32 = 0

        mutating func record(_ video: Data) -> Data? {
            video.withUnsafeBytes { (raw: UnsafeRawBufferPointer) -> Data? in
                guard raw.count >= 9, raw[4] & ~4 == 3,
                      raw.count == (raw[4] & 4 == 0 ? 9 : 17) + 1160 else { return nil }
                let seq = UInt32(littleEndian: raw.loadUnaligned(as: UInt32.self))
                let part = UInt16(littleEndian: raw.loadUnaligned(fromByteOffset: 5, as: UInt16.self))
                let parts = UInt16(littleEndian: raw.loadUnaligned(fromByteOffset: 7, as: UInt16.self))
                let offset = Int(part) - Int(confirmed)
                guard (0..<32).contains(offset), Int(part) + 1 < Int(parts) else { return nil }
                if let frame, frame != (seq, parts) { return nil }
                frame = (seq, parts)
                received |= 1 << offset
                let prefix = (~received).trailingZeroBitCount / 5 * 5
                guard prefix > 0 else { return nil }
                received >>= prefix
                confirmed += UInt16(prefix)
                var receipt = Data(raw.prefix(4))
                withUnsafeBytes(of: confirmed.littleEndian) { receipt.append(contentsOf: $0) }
                return receipt
            }
        }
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

enum NetworkInterfaceKind: String, Hashable {
    case wifi
    case cellular
    case wiredEthernet
    case loopback
    case other

    init(_ type: NWInterface.InterfaceType) {
        switch type {
        case .wifi: self = .wifi
        case .cellular: self = .cellular
        case .wiredEthernet: self = .wiredEthernet
        case .loopback: self = .loopback
        case .other: self = .other
        @unknown default: self = .other
        }
    }
}

struct NetworkPathSnapshot: Equatable {
    let isSatisfied: Bool
    let interfaceTypes: [NetworkInterfaceKind]
    let interfaceNames: [String]
    let usedInterfaceTypes: [NetworkInterfaceKind]
    let isExpensive: Bool
    let isConstrained: Bool

    init(
        isSatisfied: Bool,
        interfaceTypes: [NetworkInterfaceKind],
        interfaceNames: [String],
        usedInterfaceTypes: [NetworkInterfaceKind]? = nil,
        isExpensive: Bool = false,
        isConstrained: Bool = false
    ) {
        self.isSatisfied = isSatisfied
        // NWPath lists interfaces in preference order. Keep the type/name
        // association and order, including multiple interfaces of one type.
        self.interfaceTypes = interfaceTypes
        self.interfaceNames = interfaceNames
        self.usedInterfaceTypes = usedInterfaceTypes ?? interfaceTypes
        self.isExpensive = isExpensive
        self.isConstrained = isConstrained
    }

    init(nwPath: NWPath) {
        let interfaces = nwPath.availableInterfaces
        self.init(
            isSatisfied: nwPath.status == .satisfied,
            interfaceTypes: interfaces.map { NetworkInterfaceKind($0.type) },
            interfaceNames: interfaces.map(\.name),
            usedInterfaceTypes: interfaces.filter { nwPath.usesInterfaceType($0.type) }
                .map { NetworkInterfaceKind($0.type) },
            isExpensive: nwPath.isExpensive,
            isConstrained: nwPath.isConstrained
        )
    }

    /// Physical / tunnel interface signature; ignores transient metadata changes
    /// that do not require rebinding the UDP socket.
    var routingChangedSignature: ([NetworkInterfaceKind], [String], [NetworkInterfaceKind]) {
        (interfaceTypes, interfaceNames, usedInterfaceTypes)
    }
}

/// Deterministic state machine for detecting Wi-Fi ↔ 5G and interface changes
/// from `NWPathMonitor` updates without spinning during rapid OS flapping.
struct NetworkRoamDetector {
    enum Action: Equatable {
        case none
        case networkLost
        case rebind(reason: String)
    }

    static let defaultDebounceMs: UInt64 = 250

    private let debounceMs: UInt64
    private var lastSatisfiedPath: NetworkPathSnapshot?
    private var wasUnsatisfied = false
    private var lastRoamAtMs: UInt64?
    private var pendingPath: NetworkPathSnapshot?

    var pendingUpdateAtMs: UInt64? {
        guard pendingPath != nil, let lastRoamAtMs else { return nil }
        return lastRoamAtMs + debounceMs
    }

    init(debounceMs: UInt64 = defaultDebounceMs) {
        self.debounceMs = debounceMs
    }

    mutating func observe(_ path: NetworkPathSnapshot, nowMs: UInt64) -> Action {
        pendingPath = nil
        guard path.isSatisfied else {
            wasUnsatisfied = true
            return .networkLost
        }

        guard wasUnsatisfied || lastSatisfiedPath != nil else {
            lastSatisfiedPath = path
            return .none
        }

        let routeChanged = lastSatisfiedPath.map { $0.routingChangedSignature != path.routingChangedSignature } ?? true
        guard wasUnsatisfied || routeChanged else {
            lastSatisfiedPath = path
            return .none
        }

        if let lastRoamAtMs, nowMs >= lastRoamAtMs, nowMs - lastRoamAtMs < debounceMs {
            pendingPath = path
            return .none
        }
        let reason = wasUnsatisfied ? "network-restored" : "interface-changed"
        wasUnsatisfied = false
        lastSatisfiedPath = path
        lastRoamAtMs = nowMs
        return .rebind(reason: reason)
    }

    /// Called by Session's timer even if NWPathMonitor sends no further update.
    mutating func flushPending(nowMs: UInt64) -> Action {
        guard let pendingPath, let dueAtMs = pendingUpdateAtMs, nowMs >= dueAtMs else { return .none }
        return observe(pendingPath, nowMs: nowMs)
    }
}

/// Fast exponential reconnect backoff: 250 ms first retry (vs 1 s previously),
/// doubling up to 10 s (vs 30 s), and 0 ms when a network path transition
/// indicates connectivity just changed or returned.
enum ReconnectBackoff {
    static let scheduleMs: [UInt64] = [250, 500, 1_000, 2_000, 4_000, 8_000, 10_000]

    static func delayMilliseconds(attempt: Int, pathChanged: Bool = false) -> UInt64 {
        if pathChanged { return 0 }
        let index = max(0, min(attempt - 1, scheduleMs.count - 1))
        return scheduleMs[index]
    }
}

/// Direct UDP media and low-latency input transport over Tailscale (or loopback),
/// replacing WebRTC ICE/DTLS/SCTP for native clients.
final class UdpTransport {
    private let log = AppLogger(subsystem: "ai.nanoctl.viewer", category: "udp")
    private let queue = DispatchQueue(label: "nanoctl.udp.transport", qos: .userInteractive)
    private let host: NWEndpoint.Host
    private let port: NWEndpoint.Port
    private let token: UInt64
    let tokenHex: String
    private var connection: NWConnection
    /// Loopback port of a `DirectPath`, or nil when Tailscale carries the session.
    private var directPort: NWEndpoint.Port?
    private var connectionGeneration: UInt64 = 0
    private var helloTimer: DispatchSourceTimer?
    private var pingTimer: DispatchSourceTimer?
    private var connected = false
    private var rebindPending = false
    private var rebindStartedAtMs: UInt64 = 0
    private var lastAutoRebindAtMs: UInt64 = 0
    private var stopped = false
    private var feedbackSequenceValidator = UdpGamepadFeedbackSequenceValidator()
    private var startedAtMs: UInt64 = 0
    private var lastReceivedAtMs: UInt64 = 0
    private let rttLock = NSLock()
    // The receive queue publishes the active socket. Input can submit to
    // Network.framework while that queue is busy processing video.
    private let inputLock = NSLock()
    private var inputConnection: NWConnection?
    private var inputStopped = false
    private var latestPong: (sentMs: UInt64, receivedMs: UInt64, rttMs: Double)?
    private static let handshakeTimeoutMs: UInt64 = 6_000
    private static let rebindTimeoutMs: UInt64 = 4_000
    private static let silenceTimeoutMs: UInt64 = 8_000
    // Tailscale is still there, so leave a silent direct path early.
    private static let directRebindTimeoutMs: UInt64 = 1_500
    private static let directSilenceTimeoutMs: UInt64 = 2_500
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

    /// Receives kept waiting at once. With only one, every packet of a burst
    /// waits for the previous one to be handled and asked for again.
    private static let receiveDepth = 32

    static func makeParameters() -> NWParameters {
        let params = NWParameters.udp
        params.serviceClass = .interactiveVoice
        return params
    }

    var onConnected: (() -> Void)?
    /// Fired on the main queue after an in-place UDP socket rebind migrates
    /// the authenticated session token onto a new network interface.
    var onRebound: (() -> Void)?
    var onDisconnected: ((String) -> Void)?
    /// Fired on the main queue after the session returned to Tailscale by itself.
    var onDirectLost: (() -> Void)?
    var onVideo: ((Data) -> Void)?
    /// Accepted pong samples, delivered on the transport queue like video.
    var onRttUpdate: ((Double) -> Void)?
    var onAudio: ((Data) -> Void)?
    var onGamepadFeedback: ((GamepadFeedbackMessage) -> Void)?
    var onGamepadHaptics: ((GamepadHapticsFrame) -> Void)?

    init?(host: String, port: Int, tokenHex: String) {
        guard (1...65535).contains(port),
              let portNum = NWEndpoint.Port(rawValue: UInt16(port)),
              let parsedToken = UInt64(tokenHex, radix: 16) else { return nil }
        self.host = NWEndpoint.Host(host)
        self.port = portNum
        self.token = parsedToken
        self.tokenHex = tokenHex
        self.connection = NWConnection(host: self.host, port: self.port, using: Self.makeParameters())
    }

    func start() {
        queue.async {
            guard !self.stopped else { return }
            self.startedAtMs = Self.monotonicNowMs()
            self.connectionGeneration &+= 1
            self.attachAndStart(self.connection, generation: self.connectionGeneration, isRebind: false)
        }
    }

    /// Rebinds the underlying UDP socket onto the active network interface
    /// while preserving the authenticated 64-bit session token and callbacks.
    /// `localPort` moves the session onto a direct path. Every other rebind
    /// returns it to the host's Tailscale address.
    func rebind(reason: String, via localPort: UInt16? = nil) {
        queue.async {
            guard !self.stopped else { return }
            self.rebindLocked(reason: reason, via: localPort)
        }
    }

    private func rebindLocked(reason: String, via localPort: UInt16? = nil) {
        let now = Self.monotonicNowMs()
        if directPort != nil, localPort == nil {
            DispatchQueue.main.async { [weak self] in self?.onDirectLost?() }
        }
        directPort = localPort.flatMap { NWEndpoint.Port(rawValue: $0) }
        self.connectionGeneration &+= 1
        let gen = self.connectionGeneration
        self.helloTimer?.cancel()
        self.helloTimer = nil

        let previous = self.connection
        inputLock.withLock { inputConnection = nil }
        previous.stateUpdateHandler = nil
        previous.betterPathUpdateHandler = nil
        previous.viabilityUpdateHandler = nil
        previous.cancel()

        let fresh = NWConnection(host: directPort == nil ? self.host : "127.0.0.1",
                                 port: directPort ?? self.port, using: Self.makeParameters())
        self.connection = fresh
        self.rebindPending = true
        self.rebindStartedAtMs = now
        self.log.info("UDP socket rebinding (reason=\(reason), gen=\(gen))")
        self.attachAndStart(fresh, generation: gen, isRebind: true)
        if connected { publishInputConnection() }
    }

    private func attachAndStart(_ conn: NWConnection, generation: UInt64, isRebind: Bool) {
        conn.stateUpdateHandler = { [weak self] state in
            guard let self, !self.stopped, self.connectionGeneration == generation else { return }
            switch state {
            case .ready:
                self.log.info(isRebind ? "UDP rebound socket ready; migrating session token" : "UDP socket ready; sending HELLO")
                self.startHelloLoop(for: conn, generation: generation, isRebind: isRebind)
                conn.batch {
                    for _ in 0..<Self.receiveDepth { self.receiveNext(for: conn, generation: generation) }
                }
            case .failed(let error):
                self.log.error("UDP connection failed: \(error.localizedDescription)")
                let now = Self.monotonicNowMs()
                if self.connected && !self.rebindPending && now - self.lastAutoRebindAtMs > 1_000 {
                    self.lastAutoRebindAtMs = now
                    self.rebindLocked(reason: "socket-failed")
                } else {
                    self.handleFailure("UDP connection failed.")
                }
            default:
                break
            }
        }
        conn.betterPathUpdateHandler = { [weak self] betterPathAvailable in
            guard let self, betterPathAvailable, !self.stopped,
                  self.connectionGeneration == generation, self.connected else { return }
            let now = Self.monotonicNowMs()
            guard now - self.lastAutoRebindAtMs > 500 else { return }
            self.lastAutoRebindAtMs = now
            self.rebindLocked(reason: "better-path")
        }
        conn.viabilityUpdateHandler = { [weak self] isViable in
            guard let self, !isViable, !self.stopped,
                  self.connectionGeneration == generation, self.connected, !self.rebindPending else { return }
            let now = Self.monotonicNowMs()
            guard now - self.lastAutoRebindAtMs > 500 else { return }
            self.lastAutoRebindAtMs = now
            self.rebindLocked(reason: "path-not-viable")
        }
        conn.start(queue: self.queue)
    }

    func stop() {
        GamingProbe.shared.stop(owner: token)
        stopInput()
        queue.async {
            guard !self.stopped else { return }
            self.stopped = true
            self.helloTimer?.cancel()
            self.helloTimer = nil
            self.pingTimer?.cancel()
            self.pingTimer = nil
            self.connection.stateUpdateHandler = nil
            self.connection.betterPathUpdateHandler = nil
            self.connection.viabilityUpdateHandler = nil
            self.connection.cancel()
            self.onVideo = nil
            self.onRttUpdate = nil
            self.onAudio = nil
            self.onConnected = nil
            self.onRebound = nil
            self.onDisconnected = nil
            self.onDirectLost = nil
            self.onGamepadFeedback = nil
            self.onGamepadHaptics = nil
        }
    }

    private func stopInput() {
        inputLock.withLock {
            inputStopped = true
            inputConnection = nil
        }
    }

    private func publishInputConnection() {
        inputLock.withLock {
            if !inputStopped { inputConnection = connection }
        }
    }

    // Video samples belong to the receive queue. Input samples share inputLock.
    private var videoBytes = SampleWindow()
    private var videoProgress = UdpWire.VideoProgress()
    private var gamepadBytes = SampleWindow()
    private var gamepadQueueUs = SampleWindow()

    @inline(__always)
    static func encodePointerMoveDatagram(token: UInt64, x: Double, y: Double) -> Data {
        let xu = UInt16((min(1, max(0, x)) * 65535).rounded())
        let yu = UInt16((min(1, max(0, y)) * 65535).rounded())
        let le = token.littleEndian
        var buf: (UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
                  UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8) = (
            (UdpWire.version << 6) | (UdpWire.Kind.input.rawValue & 0x3F),
            0,
            UInt8(truncatingIfNeeded: le),
            UInt8(truncatingIfNeeded: le >> 8),
            UInt8(truncatingIfNeeded: le >> 16),
            UInt8(truncatingIfNeeded: le >> 24),
            UInt8(truncatingIfNeeded: le >> 32),
            UInt8(truncatingIfNeeded: le >> 40),
            UInt8(truncatingIfNeeded: le >> 48),
            UInt8(truncatingIfNeeded: le >> 56),
            1,
            UInt8(xu & 0xff), UInt8(xu >> 8),
            UInt8(yu & 0xff), UInt8(yu >> 8)
        )
        return withUnsafeBytes(of: &buf) { Data($0) }
    }

    @inline(__always)
    static func encodeRelativeMoveDatagram(token: UInt64, dx: Int16, dy: Int16) -> Data {
        let ux = UInt16(bitPattern: dx)
        let uy = UInt16(bitPattern: dy)
        let le = token.littleEndian
        var buf: (UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
                  UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8) = (
            (UdpWire.version << 6) | (UdpWire.Kind.input.rawValue & 0x3F),
            0,
            UInt8(truncatingIfNeeded: le),
            UInt8(truncatingIfNeeded: le >> 8),
            UInt8(truncatingIfNeeded: le >> 16),
            UInt8(truncatingIfNeeded: le >> 24),
            UInt8(truncatingIfNeeded: le >> 32),
            UInt8(truncatingIfNeeded: le >> 40),
            UInt8(truncatingIfNeeded: le >> 48),
            UInt8(truncatingIfNeeded: le >> 56),
            14,
            UInt8(ux & 0xff), UInt8(ux >> 8),
            UInt8(uy & 0xff), UInt8(uy >> 8)
        )
        return withUnsafeBytes(of: &buf) { Data($0) }
    }

    func sendPointerMove(x: Double, y: Double) {
        let conn: NWConnection? = inputLock.withLock { inputConnection }
        guard let conn else { return }
        let packet = Self.encodePointerMoveDatagram(token: token, x: x, y: y)
        conn.send(content: GamingProbe.shared.tag(packet, owner: token), completion: .idempotent)
    }

    func sendRelativeMove(dx: Int16, dy: Int16) {
        let conn: NWConnection? = inputLock.withLock { inputConnection }
        guard let conn else { return }
        let packet = Self.encodeRelativeMoveDatagram(token: token, dx: dx, dy: dy)
        conn.send(content: GamingProbe.shared.tag(packet, owner: token), completion: .idempotent)
    }

    /// Encodes a complete 29-byte UDP input datagram for DualSense/DualShock
    /// IMU gyro/accel samples (10-byte UDP header + 19-byte extended motion
    /// payload) in a single stack buffer, eliminating 5 intermediate `Data`
    /// reallocations on 250Hz-500Hz motion callbacks.
    static func encodeGamepadMotionDatagram(
        token: UInt64,
        slot: UInt8,
        sensor: GamepadSensor,
        timestampUs: UInt32,
        x: Float32,
        y: Float32,
        z: Float32
    ) -> Data {
        let le = token.littleEndian
        let ts = timestampUs.littleEndian
        let bx = x.bitPattern.littleEndian
        let by = y.bitPattern.littleEndian
        let bz = z.bitPattern.littleEndian
        var buf: (UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
                  UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
                  UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
                  UInt8, UInt8, UInt8, UInt8, UInt8) = (
            (UdpWire.version << 6) | (UdpWire.Kind.input.rawValue & 0x3F),
            0,
            UInt8(truncatingIfNeeded: le),
            UInt8(truncatingIfNeeded: le >> 8),
            UInt8(truncatingIfNeeded: le >> 16),
            UInt8(truncatingIfNeeded: le >> 24),
            UInt8(truncatingIfNeeded: le >> 32),
            UInt8(truncatingIfNeeded: le >> 40),
            UInt8(truncatingIfNeeded: le >> 48),
            UInt8(truncatingIfNeeded: le >> 56),
            GamepadExtendedWire.motionKind,
            slot,
            sensor.wireValue,
            UInt8(truncatingIfNeeded: ts),
            UInt8(truncatingIfNeeded: ts >> 8),
            UInt8(truncatingIfNeeded: ts >> 16),
            UInt8(truncatingIfNeeded: ts >> 24),
            UInt8(truncatingIfNeeded: bx),
            UInt8(truncatingIfNeeded: bx >> 8),
            UInt8(truncatingIfNeeded: bx >> 16),
            UInt8(truncatingIfNeeded: bx >> 24),
            UInt8(truncatingIfNeeded: by),
            UInt8(truncatingIfNeeded: by >> 8),
            UInt8(truncatingIfNeeded: by >> 16),
            UInt8(truncatingIfNeeded: by >> 24),
            UInt8(truncatingIfNeeded: bz),
            UInt8(truncatingIfNeeded: bz >> 8),
            UInt8(truncatingIfNeeded: bz >> 16),
            UInt8(truncatingIfNeeded: bz >> 24)
        )
        return withUnsafeBytes(of: &buf) { Data($0) }
    }

    func sendGamepadMotion(
        slot: UInt8,
        sensor: GamepadSensor,
        timestampUs: UInt32,
        x: Float32,
        y: Float32,
        z: Float32
    ) {
        let conn: NWConnection? = inputLock.withLock { inputConnection }
        guard let conn else { return }
        let packet = Self.encodeGamepadMotionDatagram(
            token: token,
            slot: slot,
            sensor: sensor,
            timestampUs: timestampUs,
            x: x,
            y: y,
            z: z
        )
        conn.send(content: GamingProbe.shared.tag(packet, owner: token), completion: .idempotent)
    }

    /// Encodes a DualSense touchpad move directly into one 18-byte UDP
    /// datagram (10-byte UDP header + 8-byte touch payload), avoiding
    /// intermediate Data allocations and TCP/WebSocket framing.
    static func encodeGamepadTouchMoveDatagram(
        token: UInt64,
        slot: UInt8,
        pointer: UInt8,
        x: UInt16,
        y: UInt16
    ) -> Data {
        let t = token.littleEndian
        var buf: (
            UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
            UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8
        ) = (
            (UdpWire.version << 6) | (UdpWire.Kind.input.rawValue & 0x3F),
            0,
            UInt8(truncatingIfNeeded: t),
            UInt8(truncatingIfNeeded: t >> 8),
            UInt8(truncatingIfNeeded: t >> 16),
            UInt8(truncatingIfNeeded: t >> 24),
            UInt8(truncatingIfNeeded: t >> 32),
            UInt8(truncatingIfNeeded: t >> 40),
            UInt8(truncatingIfNeeded: t >> 48),
            UInt8(truncatingIfNeeded: t >> 56),
            GamepadExtendedWire.touchKind,
            slot,
            pointer,
            GamepadTouchEvent.move.wireValue,
            UInt8(x & 0xff),
            UInt8(x >> 8),
            UInt8(y & 0xff),
            UInt8(y >> 8)
        )
        return withUnsafeBytes(of: &buf) { Data($0) }
    }

    func sendGamepadTouchMove(slot: UInt8, pointer: UInt8, x: UInt16, y: UInt16) {
        let conn: NWConnection? = inputLock.withLock { inputConnection }
        guard let conn else { return }
        let packet = Self.encodeGamepadTouchMoveDatagram(
            token: token,
            slot: slot,
            pointer: pointer,
            x: x,
            y: y
        )
        conn.send(content: GamingProbe.shared.tag(packet, owner: token), completion: .idempotent)
    }

    /// Encodes a sparse gamepad report directly into one UDP datagram
    /// (10-byte UDP header + up to 63-byte sparse payload) on a single stack
    /// buffer, avoiding the intermediate Data allocation and memcpy on every
    /// 250Hz-500Hz iOS gamepad stick/button report.
    static func encodeSparseGamepadDatagram(
        token: UInt64,
        report: GamepadMessage,
        sequence: UInt8
    ) -> Data? {
        let maxTotal = UdpWire.headerLength + GamepadMessage.maxSparseWireBytes
        return withUnsafeTemporaryAllocation(of: UInt8.self, capacity: maxTotal) { buf in
            guard let base = buf.baseAddress else { return nil }
            let t = token.littleEndian
            base[0] = (UdpWire.version << 6) | (UdpWire.Kind.input.rawValue & 0x3F)
            base[1] = 0
            base[2] = UInt8(truncatingIfNeeded: t)
            base[3] = UInt8(truncatingIfNeeded: t >> 8)
            base[4] = UInt8(truncatingIfNeeded: t >> 16)
            base[5] = UInt8(truncatingIfNeeded: t >> 24)
            base[6] = UInt8(truncatingIfNeeded: t >> 32)
            base[7] = UInt8(truncatingIfNeeded: t >> 40)
            base[8] = UInt8(truncatingIfNeeded: t >> 48)
            base[9] = UInt8(truncatingIfNeeded: t >> 56)
            guard let payloadLen = report.writeSparsePayload(
                sequence: sequence,
                into: base.advanced(by: UdpWire.headerLength)
            ) else { return nil }
            return Data(bytes: base, count: UdpWire.headerLength + payloadLen)
        }
    }

    /// Sends a sparse gamepad report directly over UDP in a single buffer,
    /// returning the payload byte count on success or `nil` if invalid/not ready.
    func sendSparseGamepad(_ report: GamepadMessage, sequence: UInt8) -> Int? {
        let conn: NWConnection? = inputLock.withLock { inputConnection }
        guard let conn,
              let packet = Self.encodeSparseGamepadDatagram(
                  token: token,
                  report: report,
                  sequence: sequence
              ) else { return nil }
        conn.send(content: GamingProbe.shared.tag(packet, owner: token), completion: .idempotent)
        recordGamepadSend(bytes: packet.count)
        return packet.count - UdpWire.headerLength
    }

    /// Single-buffer UDP wheel datagram (10-byte UDP header + 6..23-byte wheel
    /// payload) built on the stack with zero intermediate `Data` allocations.
    static func encodeWheelDatagram(
        token: UInt64,
        x: Double,
        y: Double,
        deltaX: Double,
        deltaY: Double,
        relative: Bool = false
    ) -> Data {
        let t = token.littleEndian
        let xu = UInt16((min(1, max(0, x)) * 65535).rounded())
        let yu = UInt16((min(1, max(0, y)) * 65535).rounded())
        let xBits = deltaX.bitPattern
        let yBits = deltaY.bitPattern
        let xLen = xBits == 0 ? 0 : (8 - xBits.trailingZeroBitCount / 8)
        let yLen = yBits == 0 ? 0 : (8 - yBits.trailingZeroBitCount / 8)
        let total = 16 + xLen + yLen + (relative ? 1 : 0)
        return withUnsafeTemporaryAllocation(of: UInt8.self, capacity: total) { buf in
            buf[0] = (UdpWire.version << 6) | (UdpWire.Kind.input.rawValue & 0x3F)
            buf[1] = 0
            buf[2] = UInt8(truncatingIfNeeded: t)
            buf[3] = UInt8(truncatingIfNeeded: t >> 8)
            buf[4] = UInt8(truncatingIfNeeded: t >> 16)
            buf[5] = UInt8(truncatingIfNeeded: t >> 24)
            buf[6] = UInt8(truncatingIfNeeded: t >> 32)
            buf[7] = UInt8(truncatingIfNeeded: t >> 40)
            buf[8] = UInt8(truncatingIfNeeded: t >> 48)
            buf[9] = UInt8(truncatingIfNeeded: t >> 56)
            buf[10] = 4
            buf[11] = UInt8(xu & 0xff)
            buf[12] = UInt8(xu >> 8)
            buf[13] = UInt8(yu & 0xff)
            buf[14] = UInt8(yu >> 8)
            buf[15] = UInt8(xLen | (yLen << 4))
            var offset = 16
            for i in 0..<xLen {
                buf[offset] = UInt8((xBits >> UInt64(56 - i * 8)) & 0xff)
                offset += 1
            }
            for i in 0..<yLen {
                buf[offset] = UInt8((yBits >> UInt64(56 - i * 8)) & 0xff)
                offset += 1
            }
            if relative {
                buf[offset] = 0x40
            }
            return Data(bytes: buf.baseAddress!, count: total)
        }
    }

    func sendWheel(x: Double, y: Double, deltaX: Double, deltaY: Double, relative: Bool = false) {
        guard let conn: NWConnection = inputLock.withLock({ inputConnection }) else { return }
        let packet = Self.encodeWheelDatagram(
            token: token,
            x: x,
            y: y,
            deltaX: deltaX,
            deltaY: deltaY,
            relative: relative
        )
        conn.send(content: GamingProbe.shared.tag(packet, owner: token), completion: .idempotent)
    }

    func sendInputDuplicate(_ data: Data) {
        guard let conn: NWConnection = inputLock.withLock({ inputConnection }) else { return }
        let packet = UdpWire.encode(kind: .input, token: token, payload: data)
        let tagged = GamingProbe.shared.tag(packet, owner: token)
        conn.send(content: tagged, completion: .idempotent)
        conn.send(content: tagged, completion: .idempotent)
    }

    func sendInput(_ data: Data) {
        guard let conn: NWConnection = inputLock.withLock({ inputConnection }) else { return }
        let packet = UdpWire.encode(kind: .input, token: token, payload: data)
        conn.send(content: GamingProbe.shared.tag(packet, owner: token), completion: .idempotent)
        if data.first == 12 || data.first == 13 {
            recordGamepadSend(bytes: packet.count)
        }
    }

    private func recordGamepadSend(bytes: Int) {
        inputLock.withLock {
            gamepadQueueUs.add(0)
            gamepadBytes.add(bytes)
        }
    }

    func sendKeyframeRequest() {
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "udp", event: "udp.keyframe_req")
        }
        let packet = UdpWire.encode(kind: .keyframeReq, token: token)
        queue.async {
            guard !self.stopped else { return }
            self.connection.send(content: packet, completion: .idempotent)
        }
    }

    func sendVideoRepair(sequence: UInt32, missingParts: [UInt16]) {
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "udp", event: "udp.nack_tx", frameId: sequence, fields: [
                "missing_count": missingParts.count,
                "whole_frame": missingParts.isEmpty,
            ])
        }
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
            var sizes = "video+fec_datagram_bytes \(self.videoBytes.drain().summary)"
            let (bytes, queueUs) = self.inputLock.withLock {
                (self.gamepadBytes.drain(), self.gamepadQueueUs.drain())
            }
            if bytes.count > 0 {
                sizes += " gamepad_datagram_bytes \(bytes.summary)"
                sizes += " gamepad_queue_us \(queueUs.summary)"
            }
            AppLog.shared.add(category: "udp", level: "info", message: sizes)
            let rtt = self.wireRttMs ?? 0
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "udp", event: "udp.link_stats_tx", fields: [
                    "received": received,
                    "lost": lost,
                    "rtt_ms": rtt,
                ])
            }
            let payload = UdpWire.encodeLinkStats(received: received, lost: lost, rttMs: rtt)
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

    private func startHelloLoop(for conn: NWConnection, generation: UInt64, isRebind: Bool) {
        helloTimer?.cancel()
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now(), repeating: .milliseconds(50))
        timer.setEventHandler { [weak self] in
            guard let self, !self.stopped, self.connectionGeneration == generation else { return }
            if !isRebind && self.connected {
                self.helloTimer?.cancel()
                self.helloTimer = nil
                return
            }
            if isRebind && !self.rebindPending {
                self.helloTimer?.cancel()
                self.helloTimer = nil
                return
            }
            let now = Self.monotonicNowMs()
            let origin = isRebind ? self.rebindStartedAtMs : self.startedAtMs
            let direct = self.directPort != nil
            let budget = isRebind ? (direct ? Self.directRebindTimeoutMs : Self.rebindTimeoutMs) : Self.handshakeTimeoutMs
            if now - origin > budget {
                if direct { return self.rebindLocked(reason: "direct-path-timeout") }
                self.handleFailure(isRebind ? "UDP roam timed out." : "UDP handshake timed out.")
                return
            }
            let hello = UdpWire.encode(kind: .hello, flags: UdpWire.Cap.videoFec | UdpWire.Cap.videoProgress, token: self.token)
            conn.send(content: hello, completion: .idempotent)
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
            if self.directPort != nil && !self.rebindPending
                && now - self.lastReceivedAtMs > Self.directSilenceTimeoutMs {
                return self.rebindLocked(reason: "direct-path-silent")
            }
            if !self.rebindPending && now - self.lastReceivedAtMs > Self.silenceTimeoutMs {
                self.handleFailure("UDP connection lost.")
                return
            }
            var ts = now.littleEndian
            let payload = withUnsafeBytes(of: &ts) { Data($0) }
            let ping = UdpWire.encode(kind: .ping, flags: GamingProbe.supportsPresentation ? 0xb0 : 0,
                                      token: self.token, payload: payload)
            self.connection.send(content: ping, completion: .idempotent)
        }
        timer.resume()
        pingTimer = timer
    }

    private func receiveNext(for conn: NWConnection, generation: UInt64) {
        conn.receiveMessage { [weak self] content, _, _, error in
            guard let self, !self.stopped, self.connectionGeneration == generation else { return }
            if let data = content, !data.isEmpty {
                self.handleDatagram(data)
            }
            if let error {
                self.log.debug("UDP receive error: \(error.localizedDescription)")
                if FlightRecorder.isEnabled {
                    FlightRecorder.shared.record(cat: "udp", event: "udp.recv_error", fields: [
                        "error": error.localizedDescription,
                    ])
                }
                if case .posix(let code) = error, code == .ECANCELED {
                    return
                }
            }
            self.receiveNext(for: conn, generation: generation)
        }
    }

    private func handleDatagram(_ data: Data) {
        guard let (header, payload) = UdpWire.decode(data), header.token == token else { return }
        let arrivedAtMs = Self.monotonicNowMs()
        lastReceivedAtMs = arrivedAtMs

        if rebindPending {
            rebindPending = false
            helloTimer?.cancel()
            helloTimer = nil
            if !connected {
                connected = true
                publishInputConnection()
                startPingLoop()
                let cb = onConnected
                DispatchQueue.main.async { cb?() }
            } else {
                // Request an immediate keyframe so video recovers on the next frame after roaming.
                let kf = UdpWire.encode(kind: .keyframeReq, token: token)
                connection.send(content: kf, completion: .idempotent)
                if pingTimer == nil { startPingLoop() }
                log.info("UDP session migrated onto rebound socket")
                let cb = onRebound
                DispatchQueue.main.async { cb?() }
            }
        }

        switch header.kind {
        case .helloAck:
            if !connected {
                connected = true
                publishInputConnection()
                helloTimer?.cancel()
                helloTimer = nil
                startPingLoop()
                log.info("UDP transport connected")
                if FlightRecorder.isEnabled {
                    FlightRecorder.shared.record(cat: "udp", event: "udp.connected")
                }
                let cb = onConnected
                DispatchQueue.main.async { cb?() }
            }
        case .pong:
            if GamingProbe.supportsPresentation, header.flags == 0xb0, payload.count == 10 {
                let run = payload.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 8, as: UInt16.self) }
                GamingProbe.shared.arm(run: run, owner: token) { [weak self] data in
                    self?.queue.async { [weak self] in
                        guard let self, !self.stopped else { return }
                        let packet = UdpWire.encode(kind: .ping, flags: 0xb1, token: self.token, payload: data)
                        self.connection.send(content: packet, completion: .idempotent)
                    }
                }
            } else {
                GamingProbe.shared.stop(owner: token)
            }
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
                    if updated {
                        if FlightRecorder.isEnabled {
                            FlightRecorder.shared.record(cat: "udp", event: "udp.rtt_sample", fields: [
                                "rtt_ms": sampleMs,
                            ])
                        }
                        onRttUpdate?(sampleMs)
                    }
                }
            }
        case .video, .videoFec:
            videoBytes.add(data.count)
            if header.kind == .video, header.flags & UdpWire.videoRequestProgress != 0,
               let receipt = videoProgress.record(payload) {
                let packet = UdpWire.encode(kind: .videoProgress, token: token, payload: receipt)
                connection.send(content: packet, completion: .idempotent)
            }
            onVideo?(payload)
        case .audio:
            // Audio payload: [u32 seq LE][u32 ts LE][opus bytes]
            if payload.count > 8 {
                onAudio?(payload)
            }
        case .gamepadFeedback:
            if let feedback = feedbackSequenceValidator.accept(payload) {
                if FlightRecorder.isEnabled {
                    FlightRecorder.shared.record(cat: "haptics", event: "haptics.udp_feedback", fields: [
                        "accepted": true,
                        "bytes": payload.count,
                    ])
                }
                let cb = onGamepadFeedback
                DispatchQueue.main.async { cb?(feedback) }
            } else if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "haptics", event: "haptics.udp_feedback", fields: [
                    "accepted": false,
                    "reason": "stale_or_invalid",
                    "bytes": payload.count,
                ])
            }
        case .gamepadHaptics:
            if let frame = GamepadHapticsFrame.decode(payload) {
                let cb = onGamepadHaptics
                DispatchQueue.main.async { cb?(frame) }
            }
        default:
            break
        }
    }

    private func handleFailure(_ reason: String) {
        guard !stopped else { return }
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "udp", event: "udp.failure", fields: [
                "reason": reason,
            ])
        }
        stopped = true
        stopInput()
        helloTimer?.cancel()
        helloTimer = nil
        pingTimer?.cancel()
        pingTimer = nil
        connection.stateUpdateHandler = nil
        connection.betterPathUpdateHandler = nil
        connection.viabilityUpdateHandler = nil
        connection.cancel()
        let cb = onDisconnected
        DispatchQueue.main.async { cb?(reason) }
    }
}
