import CryptoKit
import Foundation

/// Packets of the host's `direct-connection` Lab. `crates/nanoctl-agent/src/direct.rs`
/// is the other end: `[0xd1][u64 counter BE][AES-256-GCM of kind + payload][tag]`.
enum DirectWire {
    enum Kind: UInt8 {
        case probe = 0
        case probeAck = 1
        case session = 2
    }

    static let magic: UInt8 = 0xd1
    static let headerLength = 9
    static let tagLength = 16

    private static func nonce(_ counter: UInt64) throws -> AES.GCM.Nonce {
        try AES.GCM.Nonce(data: [0, 0, 0, 0] + bigEndianBytes(counter))
    }

    static func bigEndianBytes(_ value: UInt64) -> [UInt8] {
        withUnsafeBytes(of: value.bigEndian) { Array($0) }
    }

    /// Each key encrypts one direction of one attempt, so counters never repeat.
    struct Sealer {
        private let key: SymmetricKey
        private var counter: UInt64 = 0

        init(key: Data) { self.key = SymmetricKey(data: key) }

        mutating func seal(_ kind: Kind, _ payload: [UInt8]) -> [UInt8]? {
            counter += 1
            let header = [DirectWire.magic] + DirectWire.bigEndianBytes(counter)
            guard let nonce = try? DirectWire.nonce(counter),
                  let box = try? AES.GCM.seal([kind.rawValue] + payload, using: key,
                                              nonce: nonce, authenticating: header) else { return nil }
            return header + box.ciphertext + box.tag
        }
    }

    struct Opened {
        let kind: Kind?
        let payload: [UInt8]
        let isNewest: Bool
    }

    /// Rejects changed packets, and ones it already accepted or cannot place.
    struct Opener {
        private static let window: UInt64 = 2_048
        private let key: SymmetricKey
        private var newest: UInt64 = 0
        private var seen = [Bool](repeating: false, count: Int(window))

        init(key: Data) { self.key = SymmetricKey(data: key) }

        mutating func open(_ packet: ArraySlice<UInt8>) -> Opened? {
            guard packet.count > DirectWire.headerLength + DirectWire.tagLength,
                  packet.first == DirectWire.magic else { return nil }
            let body = packet.startIndex + DirectWire.headerLength
            let tag = packet.endIndex - DirectWire.tagLength
            let header = packet[..<body]
            let counter = header.dropFirst().reduce(UInt64(0)) { $0 << 8 | UInt64($1) }
            guard isFresh(counter),
                  let nonce = try? DirectWire.nonce(counter),
                  let box = try? AES.GCM.SealedBox(nonce: nonce, ciphertext: packet[body..<tag], tag: packet[tag...]),
                  let plain = try? AES.GCM.open(box, using: key, authenticating: header),
                  let kind = plain.first else { return nil }
            let isNewest = counter > newest
            accept(counter)
            return Opened(kind: Kind(rawValue: kind), payload: Array(plain.dropFirst()), isNewest: isNewest)
        }

        private func isFresh(_ counter: UInt64) -> Bool {
            if counter > newest { return true }
            return newest - counter < Self.window && !seen[Int(counter % Self.window)]
        }

        private mutating func accept(_ counter: UInt64) {
            if counter > newest {
                if counter - newest >= Self.window {
                    seen = [Bool](repeating: false, count: Int(Self.window))
                } else {
                    for skipped in (newest + 1)...counter { seen[Int(skipped % Self.window)] = false }
                }
                newest = counter
            }
            seen[Int(counter % Self.window)] = true
        }
    }
}

/// The question "which address and port do you see?" for a public server.
enum Stun {
    static let cookie: UInt32 = 0x2112_a442

    static func request(id: [UInt8]) -> [UInt8] {
        [0, 1, 0, 0] + withUnsafeBytes(of: cookie.bigEndian) { Array($0) } + id
    }

    static func parse(_ packet: ArraySlice<UInt8>) -> (id: [UInt8], address: DirectAddress)? {
        let bytes = Array(packet)
        guard bytes.count >= 20, bytes[0] == 1, bytes[1] == 1,
              Array(bytes[4..<8]) == withUnsafeBytes(of: cookie.bigEndian, { Array($0) }) else { return nil }
        var at = 20
        while at + 4 <= bytes.count {
            let kind = Int(bytes[at]) << 8 | Int(bytes[at + 1])
            let length = Int(bytes[at + 2]) << 8 | Int(bytes[at + 3])
            guard at + 4 + length <= bytes.count else { return nil }
            // XOR-MAPPED-ADDRESS, IPv4.
            if kind == 0x20, length == 8, bytes[at + 5] == 1 {
                let port = (UInt16(bytes[at + 6]) << 8 | UInt16(bytes[at + 7])) ^ UInt16(cookie >> 16)
                let ip = bytes[(at + 8)..<(at + 12)].reduce(UInt32(0)) { $0 << 8 | UInt32($1) } ^ cookie
                return (Array(bytes[8..<20]), DirectAddress(ip: ip, port: port))
            }
            at += 4 + (length + 3) / 4 * 4
        }
        return nil
    }
}

/// An IPv4 address and port in host byte order.
struct DirectAddress: Hashable, CustomStringConvertible {
    let ip: UInt32
    let port: UInt16

    static let loopback: UInt32 = 0x7f00_0001

    init(ip: UInt32, port: UInt16) {
        self.ip = ip
        self.port = port
    }

    init?(_ text: String) {
        let parts = text.split(separator: ":", omittingEmptySubsequences: false)
        guard parts.count == 2, let port = UInt16(parts[1]), port != 0 else { return nil }
        let octets = parts[0].split(separator: ".", omittingEmptySubsequences: false).map { UInt8($0) }
        guard octets.count == 4, !octets.contains(nil) else { return nil }
        self.init(ip: octets.reduce(0) { $0 << 8 | UInt32($1 ?? 0) }, port: port)
    }

    init(_ address: sockaddr_in) {
        self.init(ip: UInt32(bigEndian: address.sin_addr.s_addr), port: UInt16(bigEndian: address.sin_port))
    }

    var socketAddress: sockaddr_in {
        var address = sockaddr_in()
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = port.bigEndian
        address.sin_addr.s_addr = ip.bigEndian
        return address
    }

    var description: String {
        [24, 16, 8, 0].map { String((ip >> UInt32($0)) & 0xff) }.joined(separator: ".") + ":\(port)"
    }

    static func resolve(host: String, port: UInt16) -> DirectAddress? {
        var hints = addrinfo()
        hints.ai_family = AF_INET
        var results: UnsafeMutablePointer<addrinfo>?
        guard getaddrinfo(host, nil, &hints, &results) == 0, let first = results else { return nil }
        defer { freeaddrinfo(results) }
        guard let raw = first.pointee.ai_addr else { return nil }
        let found = raw.withMemoryRebound(to: sockaddr_in.self, capacity: 1) { DirectAddress($0.pointee) }
        return DirectAddress(ip: found.ip, port: port)
    }
}

/// A nonblocking UDP socket read on one queue.
private final class DirectSocket {
    private let descriptor: Int32
    private let source: DispatchSourceRead
    private var buffer = [UInt8](repeating: 0, count: 2_048)
    let localPort: UInt16

    /// `onPacket` runs on `queue`. `onBroken` reports a socket iOS took away.
    init?(ip: UInt32, queue: DispatchQueue,
          onPacket: @escaping (ArraySlice<UInt8>, DirectAddress) -> Void, onBroken: @escaping () -> Void) {
        #if canImport(Darwin)
        let descriptor = socket(AF_INET, SOCK_DGRAM, 0)
        #else
        let descriptor = socket(AF_INET, Int32(SOCK_DGRAM.rawValue), 0)
        #endif
        guard descriptor >= 0 else { return nil }
        // A keyframe arrives in a burst.
        var size: Int32 = 1_048_576
        _ = setsockopt(descriptor, SOL_SOCKET, SO_RCVBUF, &size, socklen_t(MemoryLayout<Int32>.size))
        _ = setsockopt(descriptor, SOL_SOCKET, SO_SNDBUF, &size, socklen_t(MemoryLayout<Int32>.size))
        var address = DirectAddress(ip: ip, port: 0).socketAddress
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        let bound = withUnsafeMutablePointer(to: &address) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(descriptor, $0, length) == 0 && getsockname(descriptor, $0, &length) == 0
            }
        }
        guard bound, fcntl(descriptor, F_SETFL, O_NONBLOCK) == 0 else {
            close(descriptor)
            return nil
        }
        self.descriptor = descriptor
        localPort = UInt16(bigEndian: address.sin_port)
        source = DispatchSource.makeReadSource(fileDescriptor: descriptor, queue: queue)
        source.setEventHandler { [weak self] in
            guard let self, !self.drain(onPacket) else { return }
            onBroken()
        }
        source.setCancelHandler { close(descriptor) }
        source.resume()
    }

    deinit { source.cancel() }

    /// Returns false when the socket can no longer be read.
    private func drain(_ onPacket: (ArraySlice<UInt8>, DirectAddress) -> Void) -> Bool {
        for _ in 0..<64 {
            var from = sockaddr_in()
            var length = socklen_t(MemoryLayout<sockaddr_in>.size)
            let count = withUnsafeMutablePointer(to: &from) { pointer in
                pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    recvfrom(descriptor, &buffer, buffer.count, 0, $0, &length)
                }
            }
            if count < 0 {
                // A closed port at the other end is reported here too.
                return [EAGAIN, EWOULDBLOCK, EINTR, ECONNREFUSED].contains(errno)
            }
            onPacket(buffer[..<count], DirectAddress(from))
        }
        return true
    }

    func send(_ bytes: [UInt8], to target: DirectAddress) {
        var address = target.socketAddress
        withUnsafePointer(to: &address) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                _ = sendto(descriptor, bytes, bytes.count, 0, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
    }
}

/// One attempt to reach the host without Tailscale's relay. `UdpTransport`
/// keeps speaking its own protocol to a loopback port here.
final class DirectPath: @unchecked Sendable {
    struct Server {
        let host: String
        let port: UInt16
        static let cloudflare = [Server(host: "stun.cloudflare.com", port: 3478),
                                 Server(host: "turn.cloudflare.com", port: 3478)]
        static let google = [Server(host: "stun.l.google.com", port: 19302),
                             Server(host: "stun.l.google.com", port: 3478)]
    }

    enum Event {
        /// This phone's public addresses, one per server that answered.
        case addresses([String])
        case ready(localPort: UInt16, rttMs: Double)
        case failed(String)
    }

    private static let timeoutMs: UInt64 = 8_000
    private static let stunTimeoutMs: UInt64 = 1_000
    private static let samplesNeeded = 8

    private let queue = DispatchQueue(label: "nanoctl.direct.path", qos: .userInteractive)
    private let token: UInt64
    private let hosts: [DirectAddress]
    private let servers: [Server]
    private let fallbackServers: [Server]
    private let onEvent: @MainActor (Event) -> Void
    private var sealer: DirectWire.Sealer
    private var opener: DirectWire.Opener
    private var outer: DirectSocket?
    private var inner: DirectSocket?
    private var timer: DispatchSourceTimer?
    private var startedAtMs: UInt64 = 0
    private var ticks = 0
    private var stunPending: [(id: [UInt8], server: DirectAddress)] = []
    private var stunFound: [DirectAddress] = []
    private var stunStartedAtMs: UInt64?
    private var usedFallback = false
    private var host: DirectAddress?
    private var transport: DirectAddress?
    private var rtts: [Double] = []
    private var isReady = false

    /// `key` holds the host-to-phone key, then the phone-to-host key.
    init?(token: UInt64, key: Data, hosts: [DirectAddress], servers: [Server], fallbackServers: [Server],
          onEvent: @escaping @MainActor (Event) -> Void) {
        guard key.count == 64, !hosts.isEmpty else { return nil }
        self.token = token
        self.hosts = Array(hosts.prefix(8))
        self.servers = servers
        self.fallbackServers = fallbackServers
        self.onEvent = onEvent
        opener = DirectWire.Opener(key: Data(key.prefix(32)))
        sealer = DirectWire.Sealer(key: Data(key.suffix(32)))
    }

    func start() {
        queue.async { [self] in
            let broken: () -> Void = { [weak self] in self?.fail("socket closed") }
            outer = DirectSocket(ip: 0, queue: queue, onPacket: { [weak self] packet, from in
                self?.receiveOuter(packet, from: from)
            }, onBroken: broken)
            inner = DirectSocket(ip: DirectAddress.loopback, queue: queue, onPacket: { [weak self] packet, from in
                self?.receiveInner(packet, from: from)
            }, onBroken: broken)
            guard outer != nil, inner != nil else { return fail("no socket") }
            startedAtMs = Self.nowMs()
            ask(servers)
            let timer = DispatchSource.makeTimerSource(queue: queue)
            timer.schedule(deadline: .now(), repeating: .milliseconds(50))
            timer.setEventHandler { [weak self] in self?.tick() }
            timer.resume()
            self.timer = timer
        }
    }

    func stop() {
        queue.async { [self] in close() }
    }

    private func close() {
        timer?.cancel()
        timer = nil
        outer = nil
        inner = nil
    }

    private func fail(_ reason: String) {
        close()
        emit(.failed(reason))
    }

    private func emit(_ event: Event) {
        let onEvent = onEvent
        Task { @MainActor in onEvent(event) }
    }

    private static func nowMs() -> UInt64 { DispatchTime.now().uptimeNanoseconds / 1_000_000 }

    private func ask(_ servers: [Server]) {
        // A name lookup can block, so it must not hold up video.
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let found = servers.compactMap { DirectAddress.resolve(host: $0.host, port: $0.port) }
            self?.queue.async { [weak self] in
                guard let self, self.timer != nil else { return }
                self.stunPending = found.map { server in
                    ((0..<12).map { _ in UInt8.random(in: 0...255) }, server)
                }
                self.stunStartedAtMs = Self.nowMs()
                self.sendStun()
            }
        }
    }

    private func sendStun() {
        for (id, server) in stunPending { outer?.send(Stun.request(id: id), to: server) }
    }

    private func finishStunIfDone() {
        guard let started = stunStartedAtMs else { return }
        let expired = Self.nowMs() - started >= Self.stunTimeoutMs
        guard stunPending.isEmpty || expired else { return }
        stunStartedAtMs = nil
        stunPending = []
        if stunFound.isEmpty, !usedFallback, !fallbackServers.isEmpty {
            usedFallback = true
            ask(fallbackServers)
        } else if stunFound.isEmpty {
            if host == nil { fail("no public address") }
        } else {
            emit(.addresses(stunFound.map(\.description)))
        }
    }

    private func tick() {
        ticks += 1
        if ticks.isMultiple(of: 5) { sendStun() }
        finishStunIfDone()
        guard timer != nil else { return }
        if !isReady, Self.nowMs() - startedAtMs >= Self.timeoutMs { return fail("no direct route") }
        // The session's own pings keep the path open once it is in use.
        guard !isReady || ticks.isMultiple(of: 10) else { return }
        let stamp = DirectWire.bigEndianBytes(DispatchTime.now().uptimeNanoseconds)
        for target in host.map({ [$0] }) ?? hosts { send(.probe, stamp, to: target) }
    }

    private func send(_ kind: DirectWire.Kind, _ payload: [UInt8], to target: DirectAddress) {
        guard let packet = sealer.seal(kind, payload) else { return }
        outer?.send(packet, to: target)
    }

    private func receiveOuter(_ packet: ArraySlice<UInt8>, from: DirectAddress) {
        if packet.first != DirectWire.magic {
            guard let answer = Stun.parse(packet),
                  let at = stunPending.firstIndex(where: { $0.id == answer.id && $0.server == from }) else { return }
            stunPending.remove(at: at)
            stunFound.append(answer.address)
            finishStunIfDone()
            return
        }
        guard let opened = opener.open(packet) else { return }
        if host != nil, opened.isNewest { host = from }
        switch opened.kind {
        case .probe:
            // The host's first packet opens this phone's side for the reply.
            send(.probeAck, opened.payload, to: from)
            if host == nil {
                send(.probe, DirectWire.bigEndianBytes(DispatchTime.now().uptimeNanoseconds), to: from)
            }
        case .probeAck:
            guard opened.payload.count == 8 else { return }
            host = host ?? from
            let sent = opened.payload.reduce(UInt64(0)) { $0 << 8 | UInt64($1) }
            let now = DispatchTime.now().uptimeNanoseconds
            guard !isReady, now >= sent else { return }
            rtts.append(Double(now - sent) / 1_000_000)
            if rtts.count >= Self.samplesNeeded, let inner {
                isReady = true
                emit(.ready(localPort: inner.localPort, rttMs: rtts.sorted()[rtts.count / 2]))
            }
        case .session:
            if let transport { inner?.send(opened.payload, to: transport) }
        case nil:
            break
        }
    }

    private func receiveInner(_ packet: ArraySlice<UInt8>, from: DirectAddress) {
        // Another app can reach this loopback port. Only this session's
        // transport knows the token that follows the two header bytes.
        guard let host, packet.count >= 10,
              packet.dropFirst(2).prefix(8).reversed().reduce(UInt64(0), { $0 << 8 | UInt64($1) }) == token
        else { return }
        transport = from
        send(.session, Array(packet), to: host)
    }
}
