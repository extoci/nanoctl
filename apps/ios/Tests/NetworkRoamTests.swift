import Darwin
import Foundation
import XCTest
@testable import Nanoctl

final class NetworkRoamTests: XCTestCase {
    func testRoamDetectorTriggersImmediateRebindOnWifiToCellularSwitch() {
        var detector = NetworkRoamDetector(debounceMs: 250)
        let wifi = NetworkPathSnapshot(
            isSatisfied: true,
            interfaceTypes: [.wifi],
            interfaceNames: ["en0", "utun3"]
        )
        let cellular = NetworkPathSnapshot(
            isSatisfied: true,
            interfaceTypes: [.cellular],
            interfaceNames: ["pdp_ip0", "utun3"],
            isExpensive: true
        )

        XCTAssertEqual(detector.observe(wifi, nowMs: 1_000), .none)
        XCTAssertEqual(detector.observe(cellular, nowMs: 1_500), .rebind(reason: "interface-changed"))
        XCTAssertEqual(detector.observe(wifi, nowMs: 2_000), .rebind(reason: "interface-changed"))
    }

    func testRoamDetectorIgnoresIdenticalInterfacesAndDebouncesRapidFlapping() {
        var detector = NetworkRoamDetector(debounceMs: 250)
        let wifi = NetworkPathSnapshot(
            isSatisfied: true,
            interfaceTypes: [.wifi],
            interfaceNames: ["en0"],
            isConstrained: false
        )
        let wifiConstrained = NetworkPathSnapshot(
            isSatisfied: true,
            interfaceTypes: [.wifi],
            interfaceNames: ["en0"],
            isConstrained: true
        )
        let cellular = NetworkPathSnapshot(
            isSatisfied: true,
            interfaceTypes: [.cellular],
            interfaceNames: ["pdp_ip0"]
        )

        XCTAssertEqual(detector.observe(wifi, nowMs: 1_000), .none)
        // Metadata-only update without interface change does not rebind.
        XCTAssertEqual(detector.observe(wifiConstrained, nowMs: 1_100), .none)
        // Interface switch triggers immediately.
        XCTAssertEqual(detector.observe(cellular, nowMs: 1_200), .rebind(reason: "interface-changed"))
        // Flap back within 250 ms waits for the trailing update.
        XCTAssertEqual(detector.observe(wifi, nowMs: 1_300), .none)
        // Returning to the already delivered route cancels the pending flap.
        XCTAssertEqual(detector.observe(cellular, nowMs: 1_500), .none)
        XCTAssertNil(detector.pendingUpdateAtMs)
    }

    func testRoamDetectorHandlesUnsatisfiedToRestoredTransition() {
        var detector = NetworkRoamDetector(debounceMs: 250)
        let wifi = NetworkPathSnapshot(
            isSatisfied: true,
            interfaceTypes: [.wifi],
            interfaceNames: ["en0"]
        )
        let offline = NetworkPathSnapshot(
            isSatisfied: false,
            interfaceTypes: [],
            interfaceNames: []
        )

        XCTAssertEqual(detector.observe(wifi, nowMs: 1_000), .none)
        XCTAssertEqual(detector.observe(offline, nowMs: 1_500), .networkLost)
        XCTAssertEqual(detector.observe(wifi, nowMs: 2_000), .rebind(reason: "network-restored"))
    }

    func testPathSnapshotPreservesInterfacePreferenceOrder() {
        let wifiFirst = NetworkPathSnapshot(isSatisfied: true,
                                            interfaceTypes: [.wifi, .cellular],
                                            interfaceNames: ["en0", "pdp_ip0"],
                                            usedInterfaceTypes: [.wifi, .cellular])
        let cellularFirst = NetworkPathSnapshot(isSatisfied: true,
                                                interfaceTypes: [.cellular, .wifi],
                                                interfaceNames: ["pdp_ip0", "en0"],
                                                usedInterfaceTypes: [.wifi, .cellular])
        XCTAssertEqual(wifiFirst.interfaceNames, ["en0", "pdp_ip0"])
        XCTAssertNotEqual(wifiFirst, cellularFirst)
        var detector = NetworkRoamDetector()
        XCTAssertEqual(detector.observe(wifiFirst, nowMs: 1_000), .none)
        XCTAssertEqual(detector.observe(cellularFirst, nowMs: 1_100), .rebind(reason: "interface-changed"))
    }

    func testPathSnapshotDetectsChangedInterfaceUseWithSameAvailableInterfaces() {
        let wifi = NetworkPathSnapshot(isSatisfied: true,
                                       interfaceTypes: [.wifi, .cellular],
                                       interfaceNames: ["en0", "pdp_ip0"],
                                       usedInterfaceTypes: [.wifi])
        let cellular = NetworkPathSnapshot(isSatisfied: true,
                                           interfaceTypes: [.wifi, .cellular],
                                           interfaceNames: ["en0", "pdp_ip0"],
                                           usedInterfaceTypes: [.cellular])
        var detector = NetworkRoamDetector()
        XCTAssertEqual(detector.observe(wifi, nowMs: 1_000), .none)
        XCTAssertEqual(detector.observe(cellular, nowMs: 1_100), .rebind(reason: "interface-changed"))
    }

    func testTrailingUpdateDeliversLatestPathWithoutAnotherMonitorCallback() {
        let initial = NetworkPathSnapshot(isSatisfied: true, interfaceTypes: [.loopback], interfaceNames: ["lo0"])
        let a = NetworkPathSnapshot(isSatisfied: true, interfaceTypes: [.wifi], interfaceNames: ["en0"])
        let b = NetworkPathSnapshot(isSatisfied: true, interfaceTypes: [.cellular], interfaceNames: ["pdp_ip0"])
        let c = NetworkPathSnapshot(isSatisfied: true, interfaceTypes: [.wiredEthernet], interfaceNames: ["en1"])
        var detector = NetworkRoamDetector(debounceMs: 250)
        XCTAssertEqual(detector.observe(initial, nowMs: 900), .none)
        XCTAssertEqual(detector.observe(a, nowMs: 1_000), .rebind(reason: "interface-changed"))
        XCTAssertEqual(detector.observe(b, nowMs: 1_050), .none)
        XCTAssertEqual(detector.observe(c, nowMs: 1_100), .none)
        XCTAssertEqual(detector.pendingUpdateAtMs, 1_250)
        XCTAssertEqual(detector.flushPending(nowMs: 1_249), .none)
        XCTAssertEqual(detector.flushPending(nowMs: 1_250), .rebind(reason: "interface-changed"))
        XCTAssertNil(detector.pendingUpdateAtMs)
        // C was delivered, so observing it again must not schedule another rebind.
        XCTAssertEqual(detector.observe(c, nowMs: 1_300), .none)
        XCTAssertNil(detector.pendingUpdateAtMs)
    }

    func testOfflinePathCancelsPendingRebindAndRestorationStillDelivers() {
        let wifi = NetworkPathSnapshot(isSatisfied: true, interfaceTypes: [.wifi], interfaceNames: ["en0"])
        let cellular = NetworkPathSnapshot(isSatisfied: true, interfaceTypes: [.cellular], interfaceNames: ["pdp_ip0"])
        let offline = NetworkPathSnapshot(isSatisfied: false, interfaceTypes: [], interfaceNames: [])
        var detector = NetworkRoamDetector()
        XCTAssertEqual(detector.observe(wifi, nowMs: 900), .none)
        XCTAssertEqual(detector.observe(cellular, nowMs: 1_000), .rebind(reason: "interface-changed"))
        XCTAssertEqual(detector.observe(wifi, nowMs: 1_050), .none)
        XCTAssertEqual(detector.observe(offline, nowMs: 1_100), .networkLost)
        XCTAssertNil(detector.pendingUpdateAtMs)
        XCTAssertEqual(detector.flushPending(nowMs: 1_150), .none)
        XCTAssertEqual(detector.observe(cellular, nowMs: 1_200), .none)
        XCTAssertEqual(detector.pendingUpdateAtMs, 1_250)
        XCTAssertEqual(detector.flushPending(nowMs: 1_250), .rebind(reason: "network-restored"))
    }

    func testReconnectBackoffIsFastAndImmediateOnPathChange() {
        XCTAssertEqual(ReconnectBackoff.delayMilliseconds(attempt: 1), 250)
        XCTAssertEqual(ReconnectBackoff.delayMilliseconds(attempt: 2), 500)
        XCTAssertEqual(ReconnectBackoff.delayMilliseconds(attempt: 3), 1_000)
        XCTAssertEqual(ReconnectBackoff.delayMilliseconds(attempt: 4), 2_000)
        XCTAssertEqual(ReconnectBackoff.delayMilliseconds(attempt: 10), 10_000)
        XCTAssertEqual(ReconnectBackoff.delayMilliseconds(attempt: 5, pathChanged: true), 0)
    }

    func testHostEndpointSocketURLAppendsResumeToken() throws {
        let endpoint = try HostEndpoint("https://host.tailnet.ts.net:7337")
        XCTAssertEqual(endpoint.socketURL(resumeToken: nil).absoluteString, "wss://host.tailnet.ts.net:7337/v1/connect")
        XCTAssertEqual(endpoint.socketURL(resumeToken: "").absoluteString, "wss://host.tailnet.ts.net:7337/v1/connect")
        XCTAssertEqual(
            endpoint.socketURL(resumeToken: "1111222233334444").absoluteString,
            "wss://host.tailnet.ts.net:7337/v1/connect?resume=1111222233334444"
        )
    }

    func testUdpTransportRebindMigratesTokenToNewSocketAndRequestsKeyframe() throws {
        let fd = Darwin.socket(AF_INET, SOCK_DGRAM, 0)
        XCTAssertGreaterThanOrEqual(fd, 0)
        defer { Darwin.close(fd) }

        var bindAddr = sockaddr_in()
        bindAddr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        bindAddr.sin_family = sa_family_t(AF_INET)
        bindAddr.sin_port = 0
        bindAddr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        let bindRes = withUnsafePointer(to: &bindAddr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        XCTAssertEqual(bindRes, 0)

        var boundAddr = sockaddr_in()
        var boundLen = socklen_t(MemoryLayout<sockaddr_in>.size)
        let nameRes = withUnsafeMutablePointer(to: &boundAddr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.getsockname(fd, $0, &boundLen)
            }
        }
        XCTAssertEqual(nameRes, 0)
        let serverPort = Int(UInt16(bigEndian: boundAddr.sin_port))

        var tv = timeval(tv_sec: 2, tv_usec: 0)
        _ = setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        let tokenHex = "1111222233334444"
        let expectedToken: UInt64 = 0x1111222233334444
        let transport = try XCTUnwrap(UdpTransport(host: "127.0.0.1", port: serverPort, tokenHex: tokenHex))
        defer { transport.stop() }

        let connectedExp = expectation(description: "initial UDP connected")
        let reboundExp = expectation(description: "UDP socket rebound")
        let keyframeExp = expectation(description: "keyframe requested after roam")
        var disconnectedReason: String?

        transport.onConnected = { connectedExp.fulfill() }
        transport.onRebound = { reboundExp.fulfill() }
        transport.onDisconnected = { reason in disconnectedReason = reason }

        var initialPeerPort: UInt16 = 0
        var roamedPeerPort: UInt16 = 0
        let serverQueue = DispatchQueue(label: "nanoctl.test.udp.roam.server")
        let stopServer = DispatchSemaphore(value: 0)

        serverQueue.async {
            var buf = [UInt8](repeating: 0, count: 2048)
            var kfFulfilled = false
            while stopServer.wait(timeout: .now()) == .timedOut {
                var peer = sockaddr_in()
                var peerLen = socklen_t(MemoryLayout<sockaddr_in>.size)
                let n = withUnsafeMutablePointer(to: &peer) {
                    $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                        Darwin.recvfrom(fd, &buf, buf.count, 0, $0, &peerLen)
                    }
                }
                guard n > 0 else { continue }
                let data = Data(buf[0..<n])
                guard let (hdr, _) = UdpWire.decode(data), hdr.token == expectedToken else { continue }
                let srcPort = UInt16(bigEndian: peer.sin_port)
                if hdr.kind == .hello {
                    if initialPeerPort == 0 {
                        initialPeerPort = srcPort
                    } else if srcPort != initialPeerPort && roamedPeerPort == 0 {
                        roamedPeerPort = srcPort
                    }
                    let ack = UdpWire.encode(kind: .helloAck, token: expectedToken)
                    _ = ack.withUnsafeBytes { raw in
                        withUnsafePointer(to: &peer) {
                            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                                Darwin.sendto(fd, raw.baseAddress, ack.count, 0, $0, peerLen)
                            }
                        }
                    }
                } else if hdr.kind == .keyframeReq && roamedPeerPort != 0 && srcPort == roamedPeerPort && !kfFulfilled {
                    kfFulfilled = true
                    keyframeExp.fulfill()
                }
            }
        }

        transport.start()
        wait(for: [connectedExp], timeout: 3.0)

        let roamStart = UdpTransport.monotonicNowMs()
        transport.rebind(reason: "wifi-to-5g")
        wait(for: [reboundExp, keyframeExp], timeout: 3.0)
        let roamElapsedMs = UdpTransport.monotonicNowMs() - roamStart

        stopServer.signal()
        XCTAssertNil(disconnectedReason, "rebind must not fire onDisconnected")
        XCTAssertNotEqual(initialPeerPort, 0)
        XCTAssertNotEqual(roamedPeerPort, 0)
        XCTAssertNotEqual(initialPeerPort, roamedPeerPort, "rebind must bind a fresh local UDP socket")
        XCTAssertLessThan(roamElapsedMs, 1_000, "roam rebind + keyframe request should complete well under 1s")
    }
}
