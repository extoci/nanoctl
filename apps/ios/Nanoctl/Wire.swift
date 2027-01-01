import Foundation

struct HostEndpoint {
    let base: URL
    let socket: URL
    let origin: String

    /// nanoctl media is tailnet-only: the host publishes only Tailscale ICE
    /// addresses. Physical-interface candidates on the viewer can still win
    /// ICE priority, especially because VPN interfaces rank below Wi-Fi, but
    /// packets sourced from those interfaces cannot make the return trip
    /// through the tunnel. Treat MagicDNS names and Tailscale CGNAT/ULA
    /// addresses as requiring the VPN/unknown adapter classes. Literal LAN
    /// addresses remain direct so simulator and development loopback keep
    /// working.
    var usesTailnetMediaPath: Bool {
        guard let host = base.host().map(Self.normalizedHost) else { return false }
        if isLoopbackHost(host) { return false }
        if host.hasSuffix(".ts.net") { return true }
        if host.hasPrefix("fd7a:115c:a1e0:") { return true }
        let octets = host.split(separator: ".").compactMap { Int($0) }
        if octets.count == 4 {
            return octets[0] == 100 && (64...127).contains(octets[1])
        }
        if host.contains(":") || host.hasSuffix(".local") || host.hasSuffix(".lan") { return false }
        return true
    }

    var isLoopback: Bool {
        guard let host = base.host().map(Self.normalizedHost) else { return false }
        return isLoopbackHost(host)
    }

    private static func normalizedHost(_ host: String) -> String {
        let lower = host.lowercased()
        guard lower.hasPrefix("["), lower.hasSuffix("]") else { return lower }
        return String(lower.dropFirst().dropLast())
    }

    private func isLoopbackHost(_ host: String) -> Bool {
        host == "localhost" || host == "::1" || host.hasPrefix("127.")
    }

    init(_ address: String, allowSimulatorLoopback: Bool = false) throws {
        let text = address.trimmingCharacters(in: .whitespacesAndNewlines)
        guard var parts = URLComponents(string: text.contains("://") ? text : "https://\(text)"),
              let host = parts.host, !host.isEmpty,
              parts.user == nil, parts.password == nil, parts.query == nil, parts.fragment == nil,
              parts.path.isEmpty || parts.path == "/",
              parts.scheme == "https" ||
                (allowSimulatorLoopback && parts.scheme == "http" &&
                    ["127.0.0.1", "::1", "localhost"].contains(Self.normalizedHost(host))),
              (1...65535).contains(parts.port ?? 7337)
        else { throw ViewerError("Enter an HTTPS host address, optionally with a port.") }
        parts.port = parts.port ?? 7337
        parts.path = ""
        guard let base = parts.url else { throw ViewerError("Invalid host address.") }
        self.base = base
        origin = base.absoluteString
        parts.scheme = parts.scheme == "https" ? "wss" : "ws"
        parts.path = "/v1/connect"
        guard let socket = parts.url else { throw ViewerError("Invalid WebSocket address.") }
        self.socket = socket
    }

    func socketURL(resumeToken: String?) -> URL {
        guard let resumeToken, !resumeToken.isEmpty,
              var parts = URLComponents(url: socket, resolvingAgainstBaseURL: false) else {
            return socket
        }
        parts.queryItems = [URLQueryItem(name: "resume", value: resumeToken)]
        return parts.url ?? socket
    }
}

struct ViewerError: LocalizedError {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}

struct DisplayInfo: Decodable, Equatable, Identifiable {
    let id: String
    let name: String
    let width: Int
    let height: Int
    let scaleFactor: Double?
    let primary: Bool?
}

struct AudioOutput: Decodable, Equatable, Identifiable {
    let id: String
    let name: String
    let isDefault: Bool?
}

struct DiscoveredHost: Decodable, Equatable, Identifiable {
    let hostName: String
    let dnsName: String?
    let os: String?
    let online: Bool
    var url: String
    /// Directory agent that told us about this host; populated locally, not by the wire.
    var source: String?

    var id: String { url }
    var displayName: String {
        if !hostName.isEmpty { return hostName }
        if let dnsName, !dnsName.isEmpty { return dnsName }
        return URL(string: url)?.host() ?? url
    }

    var endpointLabel: String {
        guard let endpoint = URL(string: url), let host = endpoint.host() else { return url }
        return endpoint.port.map { "\(host):\($0)" } ?? host
    }

    enum CodingKeys: String, CodingKey {
        case hostName, dnsName, os, online, url
    }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        hostName = try values.decodeIfPresent(String.self, forKey: .hostName) ?? "nanoctl host"
        dnsName = try values.decodeIfPresent(String.self, forKey: .dnsName)
        os = try values.decodeIfPresent(String.self, forKey: .os)
        online = try values.decodeIfPresent(Bool.self, forKey: .online) ?? true
        url = try values.decodeIfPresent(String.self, forKey: .url) ?? ""
        source = nil
    }
}

struct HostDirectory: Decodable {
    let selfHost: DiscoveredHost
    let hosts: [DiscoveredHost]

    enum CodingKeys: String, CodingKey {
        case selfHost = "self"
        case hosts
    }
}

struct HostInfo: Decodable {
    struct Viewer: Decodable { let mayControl: Bool }
    struct Capabilities: Decodable {
        let protocolVersion: Int
        let gamepad: Bool?
        let codecs: [String]?
        let systemAudio: Bool?
        let audioOutputs: [AudioOutput]?
        let input: Bool?
        let clipboard: Bool?
        let displays: [DisplayInfo]?
        let displaySelection: Bool?
        let binaryInput: Bool?
        let binaryWebSocketInput: Bool?
        let sequencedInput: Bool?
        let sequencedInputRecovery: Bool?
        let sequencedTextInput: Bool?
        let sequencedWheelInput: Bool?
        let mouseSideButtons: Bool?
        let gamepadExtended: Bool?
        let liveRecording: Bool?
        let route: Bool?
        let directConnection: Bool?
        let labs: [String]?
    }

    let hostName: String
    let platform: String?
    let version: String?
    let displays: [DisplayInfo]?
    let remoteInput: Bool
    let udpTransport: Bool?
    let viewer: Viewer
    let capabilities: Capabilities
    /// What a log needs to compare two sessions. An older host sends no Labs
    /// list, which is not the same as having none on.
    var logFields: [String: Any] {
        var fields: [String: Any] = [:]
        if let version { fields["host_version"] = version }
        if let labs = capabilities.labs { fields["labs"] = labs }
        return fields
    }
    /// Older hosts offer the direct connection as a Lab.
    var offersDirectConnection: Bool {
        capabilities.directConnection ?? capabilities.labs?.contains("direct-connection") ?? false
    }
    var canControl: Bool { remoteInput && viewer.mayControl }
    var displayList: [DisplayInfo] { displays ?? capabilities.displays ?? [] }
    var audioAvailable: Bool { capabilities.systemAudio == true || capabilities.audioOutputs != nil }
}

struct ServerMessage: Decodable {
    let type: String
    let sessionId: String?
    let host: HostInfo?
    let reason: String?
    let outputs: [AudioOutput]?
    let selectedId: String?
    let requestedId: String?
    let accepted: Bool?
    let port: Int?
    let token: String?
    let codec: String?
    let audio: Bool?
    let mtu: Int?
    let videoRepair: Bool?
    let address: String?
    let base64: String?
    let text: String?
    let enabled: Bool?
    let recordingId: UInt64?
    let id: UInt64?
    let addresses: [String]?
    let key: String?
    let route: String?
    let relay: String?

    /// What the overlay and the log call the way Tailscale reaches the host.
    var routeLabel: String? {
        switch route {
        case "local": "tailnet, local network"
        case "direct": "tailnet, direct"
        case "relay": relay.flatMap { $0.isEmpty ? nil : "tailnet, relay \($0)" } ?? "tailnet, relay"
        default: nil
        }
    }
}

/// Wire-v3 kind 20 sequenced critical input. The ordered control channel
/// remains authoritative recovery; this wrapper only makes the speculative
/// UDP copy deduplicatable and reorderable on the host.
enum SequencedInputWire {
    static let kind: UInt8 = 20
    static let recoveryKind: UInt8 = 21
    static let maxSequencedTextBytes = 128

    static func isCritical(_ payload: Data, allowText: Bool = false, allowWheel: Bool = false) -> Bool {
        guard let inner = payload.first else { return false }
        if inner == 6 {
            guard allowText else { return false }
            // Chat/IME text is latency-critical, but large strings do not
            // belong in duplicated UDP datagrams or ahead of bounded keys.
            guard payload.count >= 3 else { return false }
            let length = Int(payload[1]) | (Int(payload[2]) << 8)
            return length <= maxSequencedTextBytes && payload.count == length + 3
        }
        if inner == 4 {
            guard allowWheel, payload.count >= 6 else { return false }
            let xLength = Int(payload[5] & 0x0f)
            let yLength = Int(payload[5] >> 4)
            guard xLength <= 8, yLength <= 8 else { return false }
            let payloadLength = 6 + xLength + yLength
            return payload.count == payloadLength + 1 && payload[payloadLength] == 0x40
        }
        if (inner == 5 || inner == 13), payload.count > 1, payload[1] & 2 != 0 {
            // Hosts synthesize typematic repeats locally. Repeat packets are
            // reliable hold-alives only, not latency-critical sequence entries.
            return false
        }
        return inner == 3 || inner == 5 || inner == 7 || inner == 13
    }

    static func encode(sequence: UInt32, payload: Data) -> Data {
        let total = 5 + payload.count
        let leSequence = sequence.littleEndian
        var out = Data(count: total)
        out.withUnsafeMutableBytes { dst in
            dst[0] = kind
            dst[1] = UInt8(truncatingIfNeeded: leSequence)
            dst[2] = UInt8(truncatingIfNeeded: leSequence >> 8)
            dst[3] = UInt8(truncatingIfNeeded: leSequence >> 16)
            dst[4] = UInt8(truncatingIfNeeded: leSequence >> 24)
            if !payload.isEmpty, let base = dst.baseAddress {
                payload.copyBytes(to: base.advanced(by: 5).assumingMemoryBound(to: UInt8.self), count: payload.count)
            }
        }
        return out
    }
}

/// Keeps reliable-only text ahead of later critical input. A recovery marker
/// consumes a sequence, so new UDP input cannot pass the resume release.
struct CriticalInputSequencer {
    private(set) var nextSequence: UInt32 = 0
    private var allowsSpeculation = true

    mutating func prepare(_ payload: Data, enabled: Bool, critical: Bool) -> (reliable: Data, speculative: Data?) {
        guard enabled else { return (payload, nil) }
        if payload.first == 6 && !critical { allowsSpeculation = false }
        guard critical else { return (payload, nil) }
        let wrapped = SequencedInputWire.encode(sequence: nextSequence, payload: payload)
        nextSequence &+= 1
        return (wrapped, allowsSpeculation ? wrapped : nil)
    }

    mutating func recoveryMarker() -> Data {
        var marker = Data([SequencedInputWire.recoveryKind])
        var sequence = nextSequence.littleEndian
        withUnsafeBytes(of: &sequence) { marker.append(contentsOf: $0) }
        nextSequence &+= 1
        allowsSpeculation = true
        return marker
    }
}

enum GamepadControllerKind: String, Equatable {
    case generic, xbox360, dualShock4, dualSense, nintendo

    var wireValue: UInt8 {
        switch self {
        case .generic: return 0
        case .xbox360: return 1
        case .dualShock4: return 2
        case .dualSense: return 3
        case .nintendo: return 4
        }
    }

    static func wire(_ value: UInt8) -> GamepadControllerKind? {
        switch value {
        case 0: return .generic
        case 1: return .xbox360
        case 2: return .dualShock4
        case 3: return .dualSense
        case 4: return .nintendo
        default: return nil
        }
    }
}

enum GamepadEmulation: String, Hashable {
    case auto, xbox360, dualShock4, dualSense

    var wireValue: UInt8 {
        switch self {
        case .auto: return 0
        case .xbox360: return 1
        case .dualShock4: return 2
        case .dualSense: return 3
        }
    }

    static func wire(_ value: UInt8) -> GamepadEmulation? {
        switch value {
        case 0: return .auto
        case 1: return .xbox360
        case 2: return .dualShock4
        case 3: return .dualSense
        default: return nil
        }
    }
}

enum GamepadTouchEvent: String, Equatable {
    case down, move, up

    var wireValue: UInt8 {
        switch self {
        case .down: return 0
        case .move: return 1
        case .up: return 2
        }
    }

    static func wire(_ value: UInt8) -> GamepadTouchEvent? {
        switch value {
        case 0: return .down
        case 1: return .move
        case 2: return .up
        default: return nil
        }
    }
}

enum GamepadSensor: String, Equatable {
    case gyro, accel

    var wireValue: UInt8 { self == .gyro ? 0 : 1 }
    static func wire(_ value: UInt8) -> GamepadSensor? {
        value == 0 ? .gyro : value == 1 ? .accel : nil
    }
}

enum GamepadBatteryState: String, Equatable {
    case unknown, discharging, charging, full, wired

    var wireValue: UInt8 {
        switch self {
        case .unknown: return 0
        case .discharging: return 1
        case .charging: return 2
        case .full: return 3
        case .wired: return 4
        }
    }

    static func wire(_ value: UInt8) -> GamepadBatteryState? {
        switch value {
        case 0: return .unknown
        case 1: return .discharging
        case 2: return .charging
        case 3: return .full
        case 4: return .wired
        default: return nil
        }
    }
}

enum GamepadExtendedInput: Equatable {
    case arrival(slot: UInt8, controllerKind: GamepadControllerKind, emulation: GamepadEmulation, capabilities: UInt16)
    case touch(slot: UInt8, pointer: UInt8, event: GamepadTouchEvent, x: UInt16, y: UInt16)
    case motion(slot: UInt8, sensor: GamepadSensor, timestampUs: UInt32, x: Float32, y: Float32, z: Float32)
    case battery(slot: UInt8, state: GamepadBatteryState, percent: UInt8)
}

enum GamepadFeedbackMessage: Equatable {
    case rumble(slot: UInt8, lowFrequency: UInt16, highFrequency: UInt16, durationMs: UInt16)
    case triggerRumble(slot: UInt8, left: UInt16, right: UInt16)
    case led(slot: UInt8, red: UInt8, green: UInt8, blue: UInt8)
    case sensorRate(slot: UInt8, sensor: GamepadSensor, rateHz: UInt16)
    case adaptiveTriggers(slot: UInt8, payload: Data)
    case unknown(tag: UInt8, slot: UInt8, payload: Data)
}

struct GamepadHapticsFrame: Equatable {
    static let headerLength = 8
    static let maxSamplesBytes = 1024
    static let flagPcm16Le: UInt8 = 0x01
    static let flagSpeakerAudio: UInt8 = 0x02
    static let flagsMask: UInt8 = flagPcm16Le | flagSpeakerAudio

    let slot: UInt8
    let sequence: UInt32
    let sampleRateHz: UInt16
    let flags: UInt8
    let samples: Data

    var isPcm16Le: Bool { (flags & Self.flagPcm16Le) != 0 }
    var isSpeakerAudio: Bool { (flags & Self.flagSpeakerAudio) != 0 }

    static func decode(_ data: Data) -> GamepadHapticsFrame? {
        guard data.count >= headerLength else { return nil }
        let bytes = [UInt8](data)
        let slot = bytes[0]
        guard slot <= 3 else { return nil }
        let sequence = UInt32(bytes[1]) | (UInt32(bytes[2]) << 8)
            | (UInt32(bytes[3]) << 16) | (UInt32(bytes[4]) << 24)
        let sampleRateHz = UInt16(bytes[5]) | (UInt16(bytes[6]) << 8)
        let flags = bytes[7]
        guard sampleRateHz > 0, (flags & ~flagsMask) == 0 else { return nil }
        let samples = Data(bytes[headerLength...])
        let frameAlign = (flags & flagPcm16Le) != 0 ? 4 : 2
        guard !samples.isEmpty, samples.count <= maxSamplesBytes, samples.count % frameAlign == 0 else {
            return nil
        }
        return GamepadHapticsFrame(
            slot: slot,
            sequence: sequence,
            sampleRateHz: sampleRateHz,
            flags: flags,
            samples: samples
        )
    }
}

enum GamepadExtendedWire {
    static let arrivalKind: UInt8 = 15
    static let touchKind: UInt8 = 16
    static let motionKind: UInt8 = 17
    static let batteryKind: UInt8 = 18
    static let feedbackKind: UInt8 = 19
    static let maxFeedbackPayload = 64

    static func validSlot(_ slot: UInt8) -> Bool { slot <= 3 }
    private static func validBatteryPercent(_ percent: UInt8) -> Bool { percent <= 100 || percent == 255 }

    private static func appendU16(_ value: UInt16, to data: inout Data) {
        data.append(UInt8(value & 0xff))
        data.append(UInt8(value >> 8))
    }

    private static func appendU32(_ value: UInt32, to data: inout Data) {
        for shift in stride(from: 0, through: 24, by: 8) { data.append(UInt8((value >> UInt32(shift)) & 0xff)) }
    }

    private static func appendF32(_ value: Float32, to data: inout Data) {
        appendU32(value.bitPattern, to: &data)
    }

    private static func u16(_ bytes: [UInt8], _ offset: Int) -> UInt16 {
        UInt16(bytes[offset]) | UInt16(bytes[offset + 1]) << 8
    }

    private static func u32(_ bytes: [UInt8], _ offset: Int) -> UInt32 {
        UInt32(bytes[offset]) | UInt32(bytes[offset + 1]) << 8 |
            UInt32(bytes[offset + 2]) << 16 | UInt32(bytes[offset + 3]) << 24
    }

    private static func f32(_ bytes: [UInt8], _ offset: Int) -> Float32 {
        Float32(bitPattern: u32(bytes, offset))
    }

    static func encodeInput(_ message: GamepadExtendedInput) -> Data? {
        switch message {
        case let .arrival(slot, controllerKind, emulation, capabilities):
            guard validSlot(slot) else { return nil }
            return Data([arrivalKind, slot, controllerKind.wireValue, emulation.wireValue,
                         UInt8(capabilities & 0xff), UInt8(capabilities >> 8)])
        case let .touch(slot, pointer, event, x, y):
            guard validSlot(slot), pointer <= 1 else { return nil }
            return Data([touchKind, slot, pointer, event.wireValue,
                         UInt8(x & 0xff), UInt8(x >> 8), UInt8(y & 0xff), UInt8(y >> 8)])
        case let .motion(slot, sensor, timestampUs, x, y, z):
            guard validSlot(slot), x.isFinite, y.isFinite, z.isFinite else { return nil }
            var data = Data(capacity: 19)
            data.append(motionKind)
            data.append(slot)
            data.append(sensor.wireValue)
            appendU32(timestampUs, to: &data)
            appendF32(x, to: &data)
            appendF32(y, to: &data)
            appendF32(z, to: &data)
            return data
        case let .battery(slot, state, percent):
            guard validSlot(slot), validBatteryPercent(percent) else { return nil }
            return Data([batteryKind, slot, state.wireValue, percent])
        }
    }

    static func decodeInput(_ data: Data) -> GamepadExtendedInput? {
        let bytes = [UInt8](data)
        guard bytes.count >= 2, validSlot(bytes[1]) else { return nil }
        switch bytes[0] {
        case arrivalKind:
            guard bytes.count == 6, let controllerKind = GamepadControllerKind.wire(bytes[2]),
                  let emulation = GamepadEmulation.wire(bytes[3]) else { return nil }
            return .arrival(slot: bytes[1], controllerKind: controllerKind, emulation: emulation,
                            capabilities: u16(bytes, 4))
        case touchKind:
            guard bytes.count == 8, bytes[2] <= 1, let event = GamepadTouchEvent.wire(bytes[3]) else { return nil }
            return .touch(slot: bytes[1], pointer: bytes[2], event: event, x: u16(bytes, 4), y: u16(bytes, 6))
        case motionKind:
            guard bytes.count == 19, let sensor = GamepadSensor.wire(bytes[2]) else { return nil }
            return .motion(slot: bytes[1], sensor: sensor, timestampUs: u32(bytes, 3),
                           x: f32(bytes, 7), y: f32(bytes, 11), z: f32(bytes, 15))
        case batteryKind:
            guard bytes.count == 4, validBatteryPercent(bytes[3]),
                  let state = GamepadBatteryState.wire(bytes[2]) else { return nil }
            return .battery(slot: bytes[1], state: state, percent: bytes[3])
        default:
            return nil
        }
    }

    static func encodeFeedback(_ message: GamepadFeedbackMessage) -> Data? {
        let tag: UInt8
        let slot: UInt8
        var payload = Data()
        switch message {
        case let .rumble(messageSlot, lowFrequency, highFrequency, durationMs):
            tag = 1; slot = messageSlot
            appendU16(lowFrequency, to: &payload)
            appendU16(highFrequency, to: &payload)
            appendU16(durationMs, to: &payload)
        case let .triggerRumble(messageSlot, left, right):
            tag = 2; slot = messageSlot
            appendU16(left, to: &payload)
            appendU16(right, to: &payload)
        case let .led(messageSlot, red, green, blue):
            tag = 3; slot = messageSlot
            payload.append(contentsOf: [red, green, blue])
        case let .sensorRate(messageSlot, sensor, rateHz):
            tag = 4; slot = messageSlot
            payload.append(sensor.wireValue)
            appendU16(rateHz, to: &payload)
        case let .adaptiveTriggers(messageSlot, adaptivePayload):
            guard !adaptivePayload.isEmpty, adaptivePayload.count <= 22 else { return nil }
            tag = 5; slot = messageSlot; payload = adaptivePayload
        case let .unknown(feedbackTag, messageSlot, unknownPayload):
            guard feedbackTag >= 6 else { return nil }
            tag = feedbackTag; slot = messageSlot; payload = unknownPayload
        }
        guard validSlot(slot), payload.count <= maxFeedbackPayload else { return nil }
        var data = Data([feedbackKind, tag, slot, UInt8(payload.count)])
        data.append(payload)
        return data
    }

    static func decodeFeedback(_ data: Data) -> GamepadFeedbackMessage? {
        let bytes = [UInt8](data)
        guard bytes.count >= 4, bytes[0] == feedbackKind, validSlot(bytes[2]) else { return nil }
        let length = Int(bytes[3])
        guard length <= maxFeedbackPayload, bytes.count == 4 + length else { return nil }
        let payload = Data(bytes[4...])
        let slot = bytes[2]
        func payloadU16(_ offset: Int) -> UInt16 { u16(bytes, 4 + offset) }
        switch bytes[1] {
        case 1:
            guard length == 6 else { return nil }
            return .rumble(slot: slot, lowFrequency: payloadU16(0), highFrequency: payloadU16(2), durationMs: payloadU16(4))
        case 2:
            guard length == 4 else { return nil }
            return .triggerRumble(slot: slot, left: payloadU16(0), right: payloadU16(2))
        case 3:
            guard length == 3 else { return nil }
            return .led(slot: slot, red: payload[0], green: payload[1], blue: payload[2])
        case 4:
            guard length == 3, let sensor = GamepadSensor.wire(payload[0]) else { return nil }
            return .sensorRate(slot: slot, sensor: sensor, rateHz: payloadU16(1))
        case 5:
            guard (1...22).contains(length) else { return nil }
            return .adaptiveTriggers(slot: slot, payload: payload)
        case 6...255:
            return .unknown(tag: bytes[1], slot: slot, payload: payload)
        default:
            return nil
        }
    }
}

struct GamepadMessage: Encodable, Equatable {
    struct DualShock4: Encodable, Equatable {
        let slot: Int
        let leftTriggerPressed: Bool
        let rightTriggerPressed: Bool
        let touchpadPressed: Bool
    }

    let type = "gamepad"
    let pads: [[Int]]
    var dualShock4: [DualShock4]? = nil

    @inline(__always)
    private func dualShock4Flags(slot: Int) -> UInt8? {
        guard let list = dualShock4 else { return nil }
        for item in list.reversed() where item.slot == slot {
            var flags: UInt8 = 1
            if item.leftTriggerPressed { flags |= 2 }
            if item.rightTriggerPressed { flags |= 4 }
            if item.touchpadPressed { flags |= 8 }
            return flags
        }
        return nil
    }

    @inline(__always)
    private func slotIndices() -> (mask: UInt8, s0: Int, s1: Int, s2: Int, s3: Int)? {
        guard pads.count <= 4 else { return nil }
        var mask: UInt8 = 0
        var s0 = -1, s1 = -1, s2 = -1, s3 = -1
        for (idx, pad) in pads.enumerated() {
            guard pad.count == 8 else { return nil }
            let slot = pad[0]
            guard (0...3).contains(slot) else { return nil }
            let bit = UInt8(1 << slot)
            guard mask & bit == 0 else { return nil }
            mask |= bit
            switch slot {
            case 0: s0 = idx
            case 1: s1 = idx
            case 2: s2 = idx
            default: s3 = idx
            }
        }
        return (mask, s0, s1, s2, s3)
    }

    /// Binary input v3 full gamepad report (`2, sequence, slot mask, then
    /// 13 bytes per masked slot`), matching the viewer and the agent.
    func binary(sequence: UInt8) -> Data? {
        guard let slots = slotIndices() else { return nil }
        var data = Data(capacity: 3 + pads.count * 13)
        data.append(2)
        data.append(sequence)
        data.append(slots.mask)
        let ordered = (slots.s0, slots.s1, slots.s2, slots.s3)
        for slot in 0..<4 {
            let idx = switch slot {
            case 0: ordered.0
            case 1: ordered.1
            case 2: ordered.2
            default: ordered.3
            }
            guard idx >= 0 else { continue }
            let pad = pads[idx]
            guard let buttons = UInt16(exactly: pad[1]),
                  let left = UInt8(exactly: pad[2]), let right = UInt8(exactly: pad[3]),
                  let ax0 = Int16(exactly: pad[4]), let ax1 = Int16(exactly: pad[5]),
                  let ax2 = Int16(exactly: pad[6]), let ax3 = Int16(exactly: pad[7]) else { return nil }
            let u0 = UInt16(bitPattern: ax0)
            let u1 = UInt16(bitPattern: ax1)
            let u2 = UInt16(bitPattern: ax2)
            let u3 = UInt16(bitPattern: ax3)
            data.append(UInt8(buttons & 0xff))
            data.append(UInt8(buttons >> 8))
            data.append(left)
            data.append(right)
            data.append(UInt8(u0 & 0xff))
            data.append(UInt8(u0 >> 8))
            data.append(UInt8(u1 & 0xff))
            data.append(UInt8(u1 >> 8))
            data.append(UInt8(u2 & 0xff))
            data.append(UInt8(u2 >> 8))
            data.append(UInt8(u3 & 0xff))
            data.append(UInt8(u3 >> 8))
            data.append(dualShock4Flags(slot: slot) ?? 0)
        }
        return data
    }

    /// Maximum byte length of a sparse gamepad payload: 3-byte header + 4 slots * 15 bytes.
    static let maxSparseWireBytes = 3 + 4 * 15

    /// Writes a sparse input v3 gamepad payload directly into `dst` (which must
    /// have capacity for at least `maxSparseWireBytes` bytes) and returns the
    /// exact byte count written, or `nil` if any slot/field is out of range.
    func writeSparsePayload(sequence: UInt8, into dst: UnsafeMutablePointer<UInt8>) -> Int? {
        guard let slots = slotIndices() else { return nil }
        dst[0] = 12
        dst[1] = sequence
        dst[2] = slots.mask
        var offset = 3
        let ordered = (slots.s0, slots.s1, slots.s2, slots.s3)
        for slot in 0..<4 {
            let idx = switch slot {
            case 0: ordered.0
            case 1: ordered.1
            case 2: ordered.2
            default: ordered.3
            }
            guard idx >= 0 else { continue }
            let pad = pads[idx]
            guard let buttons = UInt16(exactly: pad[1]),
                  let left = UInt8(exactly: pad[2]), let right = UInt8(exactly: pad[3]),
                  let ax0 = Int16(exactly: pad[4]), let ax1 = Int16(exactly: pad[5]),
                  let ax2 = Int16(exactly: pad[6]), let ax3 = Int16(exactly: pad[7]) else { return nil }
            let u0 = UInt16(bitPattern: ax0)
            let u1 = UInt16(bitPattern: ax1)
            let u2 = UInt16(bitPattern: ax2)
            let u3 = UInt16(bitPattern: ax3)
            let ds4Flags = dualShock4Flags(slot: slot)
            var fields: UInt8 = 0
            if buttons != 0 { fields |= 1 }
            if left != 0 { fields |= 2 }
            if right != 0 { fields |= 4 }
            if u0 != 0 { fields |= 8 }
            if u1 != 0 { fields |= 16 }
            if u2 != 0 { fields |= 32 }
            if u3 != 0 { fields |= 64 }
            if ds4Flags != nil { fields |= 128 }
            dst[offset] = fields; offset += 1
            if buttons != 0 {
                var compact = buttons
                repeat {
                    let byte = UInt8(compact & 0x7f)
                    compact >>= 7
                    dst[offset] = compact != 0 ? byte | 0x80 : byte; offset += 1
                } while compact != 0
            }
            if left != 0 { dst[offset] = left; offset += 1 }
            if right != 0 { dst[offset] = right; offset += 1 }
            if u0 != 0 { dst[offset] = UInt8(u0 & 0xff); dst[offset + 1] = UInt8(u0 >> 8); offset += 2 }
            if u1 != 0 { dst[offset] = UInt8(u1 & 0xff); dst[offset + 1] = UInt8(u1 >> 8); offset += 2 }
            if u2 != 0 { dst[offset] = UInt8(u2 & 0xff); dst[offset + 1] = UInt8(u2 >> 8); offset += 2 }
            if u3 != 0 { dst[offset] = UInt8(u3 & 0xff); dst[offset + 1] = UInt8(u3 >> 8); offset += 2 }
            if let ds4Flags { dst[offset] = ds4Flags; offset += 1 }
        }
        return offset
    }

    /// Sparse input v3 gamepad report (`12, sequence, slot mask, then field-masked
    /// slots`). Zero-valued fields are omitted but each slot remains absolute state.
    func sparseBinary(sequence: UInt8) -> Data? {
        withUnsafeTemporaryAllocation(of: UInt8.self, capacity: Self.maxSparseWireBytes) { buf in
            guard let base = buf.baseAddress,
                  let count = writeSparsePayload(sequence: sequence, into: base) else { return nil }
            return Data(bytes: base, count: count)
        }
    }

    static func axis(_ value: Float) -> Int {
        guard value.isFinite else { return 0 }
        let unit = min(1, max(-1, value))
        return Int((unit * (unit < 0 ? 32768 : 32767)).rounded())
    }

    static func trigger(_ value: Float) -> Int {
        guard value.isFinite else { return 0 }
        return Int((min(1, max(0, value)) * 255).rounded())
    }
}
