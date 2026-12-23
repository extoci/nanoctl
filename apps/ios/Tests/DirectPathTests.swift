import XCTest
@testable import Nanoctl

final class DirectPathTests: XCTestCase {
    /// `crates/nanoctl-agent/src/direct_tests.rs` checks the same bytes.
    func testPacketsMatchTheHostFormat() throws {
        let key = Data(0..<32)
        var sealer = DirectWire.Sealer(key: key)
        let packet = try XCTUnwrap(sealer.seal(.session, Array("nanoctl".utf8)))
        XCTAssertEqual(packet.map { String(format: "%02x", $0) }.joined(),
                       "d1000000000000000117b8de922b974472161b9d97723e2de992a536a9b9e3a434")
        var opener = DirectWire.Opener(key: key)
        let opened = try XCTUnwrap(opener.open(packet[...]))
        XCTAssertEqual(opened.kind, .session)
        XCTAssertEqual(opened.payload, Array("nanoctl".utf8))
        XCTAssertNil(opener.open(packet[...]), "replayed")
    }

    func testChangedPacketsAreIgnoredAndReorderedOnesAreNot() throws {
        let key = Data(repeating: 7, count: 32)
        var sealer = DirectWire.Sealer(key: key)
        var opener = DirectWire.Opener(key: key)
        let packets = try (0..<2_100).map { _ in try XCTUnwrap(sealer.seal(.session, [1, 2, 3])) }
        for at in packets[0].indices {
            var changed = packets[0]
            changed[at] ^= 1
            XCTAssertNil(opener.open(changed[...]), "byte \(at)")
        }
        XCTAssertNil(opener.open(packets[0][..<12]))
        XCTAssertNotNil(opener.open(packets[2_000][...]))
        XCTAssertNotNil(opener.open(packets[1_000][...]), "late but inside the window")
        XCTAssertNil(opener.open(packets[1_000][...]))
        XCTAssertNotNil(opener.open(packets[2_099][...]))
        XCTAssertNil(opener.open(packets[10][...]), "older than the window")
    }

    func testAddressesAndStunAnswers() throws {
        XCTAssertEqual(DirectAddress("203.0.113.9:42199")?.description, "203.0.113.9:42199")
        for bad in ["", "1.2.3:4", "1.2.3.4", "1.2.3.4:0", "1.2.3.400:5", "[::1]:5", "1.2.3.4:70000"] {
            XCTAssertNil(DirectAddress(bad), bad)
        }
        let id = Array("abcdefghijkl".utf8)
        let address = try XCTUnwrap(DirectAddress("203.0.113.9:42199"))
        let packet = Self.stunAnswer(id: id, address: address)
        XCTAssertEqual(Stun.parse(packet[...])?.address, address)
        XCTAssertEqual(Stun.parse(packet[...])?.id, id)
        for length in 0..<packet.count { XCTAssertNil(Stun.parse(packet[..<length])) }
    }

    func testSmallGainsDoNotMoveTheSession() {
        XCTAssertTrue(DirectConnector.isWorthMoving(directMs: 90, tailscaleMs: 160))
        XCTAssertFalse(DirectConnector.isWorthMoving(directMs: 20, tailscaleMs: 21))
        XCTAssertTrue(DirectConnector.isWorthMoving(directMs: 90, tailscaleMs: nil))
        XCTAssertEqual(DirectConnector.median([3, 1, 2]), 2)
        XCTAssertNil(DirectConnector.median([]))
    }

    static func stunAnswer(id: [UInt8], address: DirectAddress) -> [UInt8] {
        let port = address.port ^ 0x2112
        let ip = address.ip ^ Stun.cookie
        return [1, 1, 0, 12, 0x21, 0x12, 0xa4, 0x42] + id + [0, 0x20, 0, 8, 0, 1]
            + [UInt8(port >> 8), UInt8(port & 0xff)]
            + [24, 16, 8, 0].map { UInt8((ip >> UInt32($0)) & 0xff) }
    }
}

/// The real transport on a fake host: Tailscale first, the tunnel, then back.
final class DirectTransportTests: XCTestCase {
    private final class Peer {
        let descriptor = socket(AF_INET, SOCK_DGRAM, 0)
        let port: UInt16
        private var buffer = [UInt8](repeating: 0, count: 2_048)

        init() {
            var address = DirectAddress(ip: DirectAddress.loopback, port: 0).socketAddress
            var length = socklen_t(MemoryLayout<sockaddr_in>.size)
            var wait = timeval(tv_sec: 0, tv_usec: 20_000)
            let fd = self.descriptor
            withUnsafeMutablePointer(to: &address) { pointer in
                pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    _ = bind(fd, $0, length)
                    _ = getsockname(fd, $0, &length)
                }
            }
            setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &wait, socklen_t(MemoryLayout<timeval>.size))
            port = UInt16(bigEndian: address.sin_port)
        }

        deinit { close(descriptor) }

        func receive() -> ([UInt8], DirectAddress)? {
            var from = sockaddr_in()
            var length = socklen_t(MemoryLayout<sockaddr_in>.size)
            let count = withUnsafeMutablePointer(to: &from) { pointer in
                pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    recvfrom(descriptor, &buffer, buffer.count, 0, $0, &length)
                }
            }
            return count > 0 ? (Array(buffer[..<count]), DirectAddress(from)) : nil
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

    private static let token: UInt64 = 0x1111_2222_3333_4444

    private static func answer(_ packet: [UInt8]) -> [UInt8]? {
        guard let (header, payload) = UdpWire.decode(Data(packet)), header.token == token else { return nil }
        switch header.kind {
        case .hello: return Array(UdpWire.encode(kind: .helloAck, token: token))
        case .ping: return Array(UdpWire.encode(kind: .pong, token: token, payload: Data(payload)))
        default: return nil
        }
    }

    @MainActor
    func testSessionMovesToTheTunnelAndReturnsWhenItGoesSilent() throws {
        let tailscale = Peer()
        let stun = Peer()
        let direct = Peer()
        let running = Flag(true)
        let tunnelOpen = Flag(true)
        let throughTunnel = Flag(false)
        let hostKey = Data(repeating: 1, count: 32)
        let phoneKey = Data(repeating: 2, count: 32)
        defer { running.set(false) }

        DispatchQueue.global().async {
            while running.value {
                guard let (packet, from) = tailscale.receive(), let reply = Self.answer(packet) else { continue }
                tailscale.send(reply, to: from)
            }
        }
        DispatchQueue.global().async {
            while running.value {
                guard let (packet, from) = stun.receive(), packet.count == 20 else { continue }
                stun.send(DirectPathTests.stunAnswer(id: Array(packet[8...]), address: from), to: from)
            }
        }
        DispatchQueue.global().async {
            var sealer = DirectWire.Sealer(key: hostKey)
            var opener = DirectWire.Opener(key: phoneKey)
            while running.value {
                guard let (packet, from) = direct.receive(), tunnelOpen.value,
                      let opened = opener.open(packet[...]) else { continue }
                if opened.kind == .probe, let ack = sealer.seal(.probeAck, opened.payload) {
                    direct.send(ack, to: from)
                } else if opened.kind == .session, let reply = Self.answer(opened.payload),
                          let sealed = sealer.seal(.session, reply) {
                    throughTunnel.set(true)
                    direct.send(sealed, to: from)
                }
            }
        }

        let udp = try XCTUnwrap(UdpTransport(host: "127.0.0.1", port: Int(tailscale.port),
                                             tokenHex: String(Self.token, radix: 16)))
        defer { udp.stop() }
        let connected = expectation(description: "connected")
        udp.onConnected = { connected.fulfill() }
        udp.onDisconnected = { XCTFail("disconnected: \($0)") }
        udp.start()
        wait(for: [connected], timeout: 5)

        let addresses = expectation(description: "public address")
        let ready = expectation(description: "ready")
        var localPort: UInt16 = 0
        let path = try XCTUnwrap(DirectPath(
            token: Self.token, key: hostKey + phoneKey,
            hosts: [DirectAddress(ip: DirectAddress.loopback, port: direct.port)],
            servers: [], fallbackServers: [.init(host: "127.0.0.1", port: stun.port)],
            onEvent: { event in
                switch event {
                case .addresses(let found):
                    XCTAssertEqual(found.count, 1)
                    addresses.fulfill()
                case .ready(let port, _):
                    localPort = port
                    ready.fulfill()
                case .failed(let reason):
                    XCTFail(reason)
                }
            }))
        defer { path.stop() }
        path.start()
        wait(for: [addresses, ready], timeout: 5)

        let moved = expectation(description: "moved")
        udp.onRebound = { moved.fulfill() }
        udp.onDirectLost = { XCTFail("lost too early") }
        udp.rebind(reason: "test", via: localPort)
        wait(for: [moved], timeout: 3)
        XCTAssertTrue(throughTunnel.value)

        let lost = expectation(description: "lost")
        let returned = expectation(description: "returned")
        udp.onDirectLost = { lost.fulfill() }
        udp.onRebound = { returned.fulfill() }
        tunnelOpen.set(false)
        wait(for: [lost, returned], timeout: 5)
    }
}

private final class Flag: @unchecked Sendable {
    private let lock = NSLock()
    private var stored: Bool
    init(_ value: Bool) { stored = value }
    var value: Bool { lock.withLock { stored } }
    func set(_ value: Bool) { lock.withLock { stored = value } }
}
