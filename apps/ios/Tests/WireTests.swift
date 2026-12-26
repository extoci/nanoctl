import AVFoundation
import CoreVideo
import Foundation
import XCTest
import Network
@testable import Nanoctl

final class WireTests: XCTestCase {
    func testHostLogFieldsNameTheActiveLabs() throws {
        func host(_ labs: String) throws -> HostInfo {
            try JSONDecoder().decode(HostInfo.self, from: Data("""
            {"hostName":"pc","version":"3.0.1","remoteInput":true,"viewer":{"mayControl":true},
             "capabilities":{"protocolVersion":2\(labs)}}
            """.utf8))
        }
        let active = try host(#","labs":["early-repair"]"#).logFields
        XCTAssertEqual(active["labs"] as? [String], ["early-repair"])
        XCTAssertEqual(active["host_version"] as? String, "3.0.1")
        XCTAssertEqual(try host(#","labs":[]"#).logFields["labs"] as? [String], [])
        XCTAssertNil(try host("").logFields["labs"], "an older host does not say")
    }

    func testDirectConnectionIsOfferedByCapabilityOrByAnOlderHostsLab() throws {
        func offers(_ fields: String) throws -> Bool {
            try JSONDecoder().decode(HostInfo.self, from: Data("""
            {"hostName":"pc","remoteInput":true,"viewer":{"mayControl":true},
             "capabilities":{"protocolVersion":2\(fields)}}
            """.utf8)).offersDirectConnection
        }
        XCTAssertTrue(try offers(#","directConnection":true,"labs":[]"#))
        XCTAssertFalse(try offers(#","directConnection":false"#), "the host turned it off")
        XCTAssertTrue(try offers(#","labs":["direct-connection"]"#))
        XCTAssertFalse(try offers(#","labs":["early-repair"]"#))
        XCTAssertFalse(try offers(""))
    }

    func testRouteLabelSaysHowTailscaleReachesTheHost() throws {
        func label(_ fields: String) throws -> String? {
            try JSONDecoder().decode(ServerMessage.self, from: Data("{\"type\":\"route\"\(fields)}".utf8)).routeLabel
        }
        XCTAssertEqual(try label(#","route":"local""#), "tailnet, local network")
        XCTAssertEqual(try label(#","route":"direct""#), "tailnet, direct")
        XCTAssertEqual(try label(#","route":"relay","relay":"fra""#), "tailnet, relay fra")
        XCTAssertEqual(try label(#","route":"relay","relay":"""#), "tailnet, relay")
        XCTAssertNil(try label(#","route":"new-kind""#))
        XCTAssertNil(try label(""))
    }

    func testMailboxOnlyReturnsTheMostRecentFrame() throws {
        let mailbox = PixelMailbox()
        let previous = try XCTUnwrap(mailbox.latest(after: -1)).number
        var created: CVPixelBuffer?
        XCTAssertEqual(CVPixelBufferCreate(kCFAllocatorDefault, 2, 2, kCVPixelFormatType_32BGRA,
                                           nil, &created), kCVReturnSuccess)
        let buffer = try XCTUnwrap(created)
        mailbox.put(buffer)
        mailbox.put(buffer)
        let latest = try XCTUnwrap(mailbox.latest(after: previous))
        XCTAssertEqual(latest.number, previous + 2)
        XCTAssertTrue(latest.buffer === buffer)
        XCTAssertNil(mailbox.latest(after: latest.number))
        mailbox.put(nil)
        XCTAssertNil(try XCTUnwrap(mailbox.latest(after: latest.number)).buffer)
    }

    #if DEBUG && targetEnvironment(simulator)
    func testMarkerDecodesFrameAndRejectsWrongChecksum() throws {
        let sequence = 487, input = 12
        let checksum = ((sequence >> 8) ^ sequence ^ input ^ 0xa5) & 255
        let word = (sequence << 16) | (input << 8) | checksum
        var created: CVPixelBuffer?
        XCTAssertEqual(CVPixelBufferCreate(kCFAllocatorDefault, 440, 4, kCVPixelFormatType_32BGRA,
                                           nil, &created), kCVReturnSuccess)
        let buffer = try XCTUnwrap(created)
        func paint(_ word: Int) throws {
            let bits = [1, 0] + (0..<32).reversed().map { (word >> $0) & 1 } + [0, 1]
            XCTAssertEqual(CVPixelBufferLockBaseAddress(buffer, []), kCVReturnSuccess)
            defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
            let base = try XCTUnwrap(CVPixelBufferGetBaseAddress(buffer)).assumingMemoryBound(to: UInt8.self)
            for row in 0..<4 {
                for x in 0..<440 {
                    let offset = row * CVPixelBufferGetBytesPerRow(buffer) + x * 4
                    if x < 40 {
                        base[offset] = 255; base[offset + 1] = 255; base[offset + 2] = 0
                    } else if x >= 400 {
                        base[offset] = 255; base[offset + 1] = 0; base[offset + 2] = 255
                    } else {
                        let channel = UInt8(bits[(x - 40) / 10] * 255)
                        base[offset] = channel; base[offset + 1] = channel; base[offset + 2] = channel
                    }
                    base[offset + 3] = 255
                }
            }
        }
        try paint(word)
        XCTAssertEqual(FrameMarker.read(buffer)?.sequence, sequence)
        XCTAssertEqual(FrameMarker.read(buffer)?.input, input)
        try paint(word ^ 1)
        XCTAssertNil(FrameMarker.read(buffer))
    }
    #endif

    func testOriginIncludesPortAndDoesNotUseWebSocketScheme() throws {
        let endpoint = try HostEndpoint("play.example.ts.net")
        XCTAssertEqual(endpoint.origin, "https://play.example.ts.net:7337")
        XCTAssertEqual(endpoint.socket.absoluteString, "wss://play.example.ts.net:7337/v1/connect")
        let loopback = try HostEndpoint("http://127.0.0.1:7777", allowSimulatorLoopback: true)
        XCTAssertEqual(loopback.origin, "http://127.0.0.1:7777")
        XCTAssertEqual(loopback.socket.absoluteString, "ws://127.0.0.1:7777/v1/connect")
    }

    func testTailnetMediaPathDetection() throws {
        XCTAssertTrue(try HostEndpoint("play.example.ts.net").usesTailnetMediaPath)
        XCTAssertTrue(try HostEndpoint("100.100.100.100").usesTailnetMediaPath)
        XCTAssertTrue(try HostEndpoint("100.64.0.1").usesTailnetMediaPath)
        XCTAssertTrue(try HostEndpoint("malachite").usesTailnetMediaPath)
        XCTAssertFalse(try HostEndpoint("100.63.255.255").usesTailnetMediaPath)
        XCTAssertFalse(try HostEndpoint("192.168.1.20").usesTailnetMediaPath)
        XCTAssertFalse(try HostEndpoint("desktop.local").usesTailnetMediaPath)
        XCTAssertFalse(try HostEndpoint("http://127.0.0.1:7777", allowSimulatorLoopback: true).usesTailnetMediaPath)
        XCTAssertTrue(try HostEndpoint("https://[fd7a:115c:a1e0::1]").usesTailnetMediaPath)
    }

    func testBracketedIPv6LoopbackIsRecognized() throws {
        let endpoint = try HostEndpoint("http://[::1]:7777", allowSimulatorLoopback: true)
        XCTAssertTrue(endpoint.isLoopback)
        XCTAssertFalse(endpoint.usesTailnetMediaPath)
        XCTAssertEqual(endpoint.socket.absoluteString, "ws://[::1]:7777/v1/connect")
    }



    func testNativeOpusDecoderAcceptsRawTwentyMillisecondPackets() throws {
        let decoder = try XCTUnwrap(OpusPacketDecoder())
        // A standard 20 ms Opus comfort-noise packet without a container header.
        // Core Audio can trim priming samples from the first output buffer.
        // Check startup and steady playback, then repeat after a stream reset.
        for _ in 0..<2 {
            decoder.reset()
            for packetIndex in 0..<4 {
                let pcm = try XCTUnwrap(decoder.decode(Data([0xf8, 0xff, 0xfe])))
                XCTAssertEqual(pcm.format.sampleRate, 48_000)
                XCTAssertEqual(pcm.format.channelCount, 2)
                if packetIndex == 0 {
                    XCTAssertGreaterThan(pcm.frameLength, 0)
                    XCTAssertLessThanOrEqual(pcm.frameLength, 960)
                } else {
                    XCTAssertEqual(pcm.frameLength, 960)
                }
            }
        }
    }

    func testOpusAudioConcealerFadesOutSmoothlyAndFadesInOnRecovery() throws {
        let format = try XCTUnwrap(AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2))
        var concealer = OpusAudioConcealer(channels: 2)

        let first = try XCTUnwrap(AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 960))
        first.frameLength = 960
        for ch in 0..<2 {
            first.floatChannelData?[ch].initialize(repeating: 0.8, count: 960)
        }
        concealer.processDecoded(first)

        // First missing packet should start continuously near 0.8 and decay to 0.
        let concealed1 = try XCTUnwrap(concealer.makeConcealedBuffer(format: format, frameCount: 960))
        let ch0 = try XCTUnwrap(concealed1.floatChannelData?[0])
        XCTAssertEqual(ch0[0], 0.8, accuracy: 0.01)
        XCTAssertGreaterThan(ch0[0], ch0[120])
        XCTAssertEqual(ch0[OpusAudioConcealer.fadeOutSamples], 0.0, accuracy: 0.0001)

        // Second consecutive missing packet should be pure silence.
        let concealed2 = try XCTUnwrap(concealer.makeConcealedBuffer(format: format, frameCount: 960))
        XCTAssertEqual(concealed2.floatChannelData?[0][0] ?? 1.0, 0.0, accuracy: 0.0001)

        // Next recovered packet should ramp smoothly up from 0 to avoid a click.
        let recovered = try XCTUnwrap(AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 960))
        recovered.frameLength = 960
        for ch in 0..<2 {
            recovered.floatChannelData?[ch].initialize(repeating: 0.6, count: 960)
        }
        concealer.processDecoded(recovered)
        let recCh0 = try XCTUnwrap(recovered.floatChannelData?[0])
        XCTAssertEqual(recCh0[0], 0.0, accuracy: 0.0001)
        XCTAssertEqual(recCh0[OpusAudioConcealer.fadeInSamples], 0.6, accuracy: 0.0001)
    }

    func testStartupReceiptsCoverOnlyContiguousVideo() throws {
        var progress = UdpWire.VideoProgress()
        func fragment(_ part: UInt8, seq: UInt8 = 1) throws -> Data {
            var msg = Data([seq, 2, 3, 4, part == 0 ? 7 : 3, part, 0, 40, 0])
            msg.append(Data(count: 1160 + (part == 0 ? 8 : 0)))
            let packet = UdpWire.encode(kind: .video, flags: 3, token: 42, payload: msg)
            return try XCTUnwrap(UdpWire.decode(packet)).1
        }
        for part: UInt8 in 0..<15 where part != 3 {
            XCTAssertNil(progress.record(try fragment(part)))
        }
        XCTAssertNil(progress.record(try fragment(3, seq: 2)))
        XCTAssertEqual(progress.record(try fragment(3)), Data([1, 2, 3, 4, 15, 0]))
        XCTAssertNil(progress.record(try fragment(3)))
        for part: UInt8 in 15..<19 {
            XCTAssertNil(progress.record(try fragment(part)))
        }
        XCTAssertEqual(progress.record(try fragment(19)), Data([1, 2, 3, 4, 20, 0]))
    }

    func testUdpWireRoundTripAndValidation() {
        let sessionId: UInt64 = 42
        let payload = Data("hello-udp".utf8)
        let encoded = UdpWire.encode(kind: .video, flags: 1, token: sessionId, payload: payload)
        let decoded = UdpWire.decode(encoded)
        XCTAssertNotNil(decoded)
        XCTAssertEqual(decoded?.0, UdpWire.Header(kind: .video, flags: 1, token: sessionId))
        XCTAssertEqual(decoded?.1, payload)
        XCTAssertEqual(decoded?.1.startIndex, encoded.startIndex + UdpWire.headerLength,
                       "video payloads must remain zero-copy slices of the received datagram")

        XCTAssertNil(UdpWire.decode(Data(repeating: 0, count: 9)))
        var badVersion = encoded
        badVersion[0] = (2 << 6) | UdpWire.Kind.video.rawValue
        XCTAssertNil(UdpWire.decode(badVersion))

        let stats = UdpWire.encodeLinkStats(received: 120, lost: 3, rttMs: 18)
        XCTAssertEqual(stats.count, 10)
    }

    func testUdpRttCalculationUsesBoundedMonotonicDelta() {
        XCTAssertEqual(UdpTransport.computeRttMs(sentMs: 1_000, nowMs: 1_042), 42)
        XCTAssertEqual(UdpTransport.computeRttMs(sentMs: 1_000, nowMs: 1_000), 0)
        XCTAssertNil(UdpTransport.computeRttMs(sentMs: 1_050, nowMs: 1_000))
        XCTAssertNil(UdpTransport.computeRttMs(sentMs: 1_000, nowMs: 11_000))
        XCTAssertGreaterThan(UdpTransport.monotonicNowMs(), 0)
    }

    func testRejectsInsecureNonLoopbackAndAmbiguousURLs() {
        for url in ["http://127.0.0.1", "https://name:pass@host", "https://host/path", "https://host?x=1",
                    "https://host:0"] {
            XCTAssertThrowsError(try HostEndpoint(url))
        }
        XCTAssertThrowsError(try HostEndpoint("http://100.100.100.100:7337", allowSimulatorLoopback: true))
    }



    func testGamepadUsesHostCompatibleRangesAndOptionalExtension() throws {
        XCTAssertEqual(GamepadMessage.axis(-1), -32768)
        XCTAssertEqual(GamepadMessage.axis(1), 32767)
        XCTAssertEqual(GamepadMessage.axis(.nan), 0)
        XCTAssertEqual(GamepadMessage.trigger(0.5), 128)
        let pads = [[0, 0x1000, 255, 0, 0, -32768, 32767, 0]]
        func encode(_ message: GamepadMessage) throws -> [String: Any] {
            let data = try JSONEncoder().encode(message)
            return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        }
        let standard = try encode(.init(pads: pads))
        XCTAssertEqual(standard["type"] as? String, "gamepad")
        XCTAssertEqual(standard["pads"] as? [[Int]], pads)
        XCTAssertNil(standard["dualShock4"])
        let sony = try encode(.init(pads: pads, dualShock4: [
            .init(slot: 0, leftTriggerPressed: true, rightTriggerPressed: false, touchpadPressed: false)
        ]))
        let extensionData = try XCTUnwrap((sony["dualShock4"] as? [[String: Any]])?.first)
        XCTAssertEqual(extensionData["slot"] as? Int, 0)
        XCTAssertEqual(extensionData["leftTriggerPressed"] as? Bool, true)
    }

    func testRepeatAnchorPreservesShortBurstRecoveryAfterFastRetry() {
        XCTAssertGreaterThan(RepeatAnchorPolicy.delay, 0)
        XCTAssertLessThanOrEqual(RepeatAnchorPolicy.delay, 0.005)
        var policy = RepeatAnchorPolicy()
        XCTAssertNil(policy.fireAt)
        let first = policy.stateChanged(at: 100)
        XCTAssertEqual(first, 100 + RepeatAnchorPolicy.delay, accuracy: 0.000001)
        XCTAssertEqual(policy.fireAt, first)
        let second = policy.stateChanged(at: 100.01)
        XCTAssertEqual(second, 100.01 + RepeatAnchorPolicy.delay, accuracy: 0.000001)
        XCTAssertEqual(policy.fireAt, second)
        XCTAssertEqual(policy.fired(at: second), 100.01 + 0.018)
        XCTAssertNil(policy.fired(at: 100.028))
        _ = policy.stateChanged(at: 101)
        XCTAssertNil(policy.fired(at: 101.020))
        _ = policy.stateChanged(at: 102)
        policy.cancel()
        XCTAssertNil(policy.fireAt)
        XCTAssertNil(policy.fired(at: 102.005))
    }

    func testDualShockTouchpadClickSetsBinaryFlag() {
        let clicked = GamepadMessage(pads: [[0, 0, 0, 0, 0, 0, 0, 0]], dualShock4: [
            .init(slot: 0, leftTriggerPressed: false, rightTriggerPressed: false, touchpadPressed: true),
        ])
        XCTAssertEqual(clicked.binary(sequence: 1)?.last, 0x09)
        XCTAssertEqual(clicked.sparseBinary(sequence: 1)?.last, 0x09)
        let released = GamepadMessage(pads: [[0, 0, 0, 0, 0, 0, 0, 0]], dualShock4: [
            .init(slot: 0, leftTriggerPressed: false, rightTriggerPressed: false, touchpadPressed: false),
        ])
        XCTAssertEqual(released.binary(sequence: 1)?.last, 0x01)
        XCTAssertEqual(released.sparseBinary(sequence: 1)?.last, 0x01)
    }

    func testGamepadBinaryMatchesAgentWireFormat() {
        // Same bytes as the agent's `Snapshot::parse_binary` test vector.
        let report = GamepadMessage(pads: [[2, 0x1001, 7, 8, -32768, 32767, -1, 1]], dualShock4: [
            .init(slot: 2, leftTriggerPressed: true, rightTriggerPressed: false, touchpadPressed: true)
        ])
        XCTAssertEqual(report.binary(sequence: 9), Data([
            2, 9, 4,
            0x01, 0x10, 7, 8, 0x00, 0x80, 0xff, 0x7f, 0xff, 0xff, 0x01, 0x00, 0x0b,
        ]))
        XCTAssertEqual(report.sparseBinary(sequence: 9), Data([
            12, 9, 4,
            0xff, 0x81, 0x20, 7, 8, 0x00, 0x80, 0xff, 0x7f, 0xff, 0xff, 0x01, 0x00, 0x0b,
        ]))
        XCTAssertEqual(GamepadMessage(pads: [[1, 0, 0, 7, -2, 0, 0, 0]]).sparseBinary(sequence: 10), Data([
            12, 10, 2, 12, 7, 0xfe, 0xff,
        ]))
        XCTAssertEqual(GamepadMessage(pads: []).binary(sequence: 0), Data([2, 0, 0]))
        XCTAssertNil(GamepadMessage(pads: [[0, 0x10000, 0, 0, 0, 0, 0, 0]]).binary(sequence: 0))
        XCTAssertNil(GamepadMessage(pads: Array(repeating: [0, 0, 0, 0, 0, 0, 0, 0], count: 5)).binary(sequence: 0))
    }

    func testHostDirectoryDecodesSelfAndPeers() throws {
        let directory = try JSONDecoder().decode(HostDirectory.self, from: Data(#"""
        {
          "self": {"hostName":"studio-mac","dnsName":"studio-mac.tail.ts.net","url":"https://studio-mac:7337"},
          "hosts": [
            {"hostName":"gaming-pc","dnsName":"gaming-pc.tail.ts.net","os":"windows","online":true,"url":"https://gaming-pc:7337"},
            {"hostName":"offline-linux","os":"linux","online":false,"url":"https://offline-linux:7337"}
          ]
        }
        """#.utf8))
        XCTAssertEqual(directory.selfHost.displayName, "studio-mac")
        XCTAssertEqual(directory.hosts.count, 2)
        XCTAssertTrue(directory.selfHost.online)
        XCTAssertNil(directory.selfHost.os)
        XCTAssertEqual(directory.hosts[0].os, "windows")
        XCTAssertNil(directory.hosts[1].dnsName)
    }

    func testGamepadStatusBatteryLabelHandlesUnknownAndCharging() {
        XCTAssertEqual(GamepadStatus(id: 1, slot: 0, name: "Controller", recognition: "DualSense",
                                     hostDevice: "DualShock 4", batteryPercent: 82,
                                     batteryState: "charging", capabilities: [], emulation: .auto).batteryLabel, "82% · charging")
        XCTAssertEqual(GamepadStatus(id: 1, slot: 0, name: "Controller", recognition: "Xbox controller",
                                     hostDevice: "Xbox 360", batteryPercent: nil,
                                     batteryState: "", capabilities: [], emulation: .auto).batteryLabel, "Battery unknown")
    }

    func testGamepadCapabilitiesTouchMappingAndRumbleWatchdog() {
        let capabilities = GamepadCapabilities.make(rumble: true, touchpad: true, gyro: true,
                                                    accel: true, rgbLed: true, battery: true)
        XCTAssertEqual(capabilities, 0x007d)
        XCTAssertEqual(GamepadCapabilities.names(capabilities),
                       ["Rumble", "Touchpad", "Gyro", "Accelerometer", "LED", "Battery"])

        XCTAssertEqual(GamepadTouchMapper.coordinate(-1), 0)
        XCTAssertEqual(GamepadTouchMapper.coordinate(0), 32768)
        XCTAssertEqual(GamepadTouchMapper.coordinate(1), 65535)
        XCTAssertNil(GamepadTouchMapper.contact(x: 0, y: 0))
        XCTAssertEqual(GamepadTouchMapper.contact(x: -1, y: 1)?.x, 0)
        XCTAssertEqual(GamepadTouchMapper.contact(x: -1, y: 1)?.y, 0)

        let continuous = GamepadRumblePlan(lowFrequency: 32768, highFrequency: 65535, durationMs: 0)
        XCTAssertEqual(continuous.intensity, 1)
        XCTAssertEqual(continuous.sharpness, 1)
        XCTAssertEqual(continuous.stopAfter, 0.75, accuracy: 0.0001)
        let finite = GamepadRumblePlan(lowFrequency: 65535, highFrequency: 0, durationMs: 250)
        XCTAssertEqual(finite.stopAfter, 0.35, accuracy: 0.0001)
    }

    func testMultiGamepadBinaryUsesIndependentSlotsInSortedOrder() {
        let message = GamepadMessage(pads: [
            [2, 0x2000, 9, 0, 0, 0, 0, 0],
            [0, 0x1000, 7, 0, 100, -100, 0, 0],
        ], dualShock4: [
            .init(slot: 2, leftTriggerPressed: true, rightTriggerPressed: false, touchpadPressed: false),
        ])
        XCTAssertEqual(message.binary(sequence: 3), Data([
            2, 3, 5,
            0x00, 0x10, 7, 0, 100, 0, 0x9c, 0xff, 0, 0, 0, 0, 0,
            0x00, 0x20, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
        ]))
        XCTAssertEqual(message.sparseBinary(sequence: 3).map { Data($0.prefix(3)) }, Data([12, 3, 5]))
    }
    func testExtendedGamepadGoldenVectors() throws {
        func data(_ hex: String) -> Data {
            var out = Data()
            var index = hex.startIndex
            while index < hex.endIndex {
                let next = hex.index(index, offsetBy: 2)
                out.append(UInt8(hex[index..<next], radix: 16)!)
                index = next
            }
            return out
        }
        var root = URL(fileURLWithPath: #filePath)
        for _ in 0..<4 { root.deleteLastPathComponent() }
        let vectorsData = try Data(contentsOf: root.appendingPathComponent("packages/protocol/test/gamepad-extended-vectors.json"))
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: vectorsData) as? [String: Any])
        let inputs = try XCTUnwrap(json["inputs"] as? [String: [String: Any]])
        XCTAssertEqual(inputs["arrival"]?["hex"] as? String, "0f0103027d00")
        XCTAssertEqual(inputs["touch"]?["hex"] as? String, "10020101008000c0")
        XCTAssertEqual(inputs["motion"]?["hex"] as? String, "11030040420f000000c03f000020c00000803e")
        XCTAssertEqual(inputs["battery"]?["hex"] as? String, "12000252")

        let arrival = GamepadExtendedInput.arrival(slot: 1, controllerKind: .dualSense, emulation: .dualShock4, capabilities: 125)
        XCTAssertEqual(GamepadExtendedWire.encodeInput(arrival), data("0f0103027d00"))
        XCTAssertEqual(GamepadExtendedWire.decodeInput(data("0f0103027d00")), arrival)
        let touch = GamepadExtendedInput.touch(slot: 2, pointer: 1, event: .move, x: 32768, y: 49152)
        XCTAssertEqual(GamepadExtendedWire.encodeInput(touch), data("10020101008000c0"))
        XCTAssertEqual(GamepadExtendedWire.decodeInput(data("10020101008000c0")), touch)
        let motion = GamepadExtendedInput.motion(slot: 3, sensor: .gyro, timestampUs: 1_000_000, x: 1.5, y: -2.5, z: 0.25)
        XCTAssertEqual(GamepadExtendedWire.encodeInput(motion), data("11030040420f000000c03f000020c00000803e"))
        XCTAssertEqual(GamepadExtendedWire.decodeInput(data("11030040420f000000c03f000020c00000803e")), motion)
        let motionDatagram = UdpTransport.encodeGamepadMotionDatagram(
            token: 0x0102_0304_0506_0708,
            slot: 3,
            sensor: .gyro,
            timestampUs: 1_000_000,
            x: 1.5,
            y: -2.5,
            z: 0.25
        )
        XCTAssertEqual(
            motionDatagram,
            UdpWire.encode(kind: .input, token: 0x0102_0304_0506_0708, payload: data("11030040420f000000c03f000020c00000803e"))
        )
        let battery = GamepadExtendedInput.battery(slot: 0, state: .charging, percent: 82)
        XCTAssertEqual(GamepadExtendedWire.encodeInput(battery), data("12000252"))
        XCTAssertEqual(GamepadExtendedWire.decodeInput(data("12000252")), battery)
    }

    func testRumblePreservesIndependentMotorAmplitudes() {
        let low = GamepadRumblePlan(lowFrequency: 65535, highFrequency: 0, durationMs: 0)
        XCTAssertEqual(low.lowIntensity, 1)
        XCTAssertEqual(low.highIntensity, 0)
        let high = GamepadRumblePlan(lowFrequency: 0, highFrequency: 65535, durationMs: 0)
        XCTAssertEqual(high.lowIntensity, 0)
        XCTAssertEqual(high.highIntensity, 1)
    }

    func testExtendedGamepadFeedbackGoldenVectors() throws {
        func data(_ hex: String) -> Data {
            var out = Data()
            var index = hex.startIndex
            while index < hex.endIndex {
                let next = hex.index(index, offsetBy: 2)
                out.append(UInt8(hex[index..<next], radix: 16)!)
                index = next
            }
            return out
        }
        var root = URL(fileURLWithPath: #filePath)
        for _ in 0..<4 { root.deleteLastPathComponent() }
        let vectorsData = try Data(contentsOf: root.appendingPathComponent("packages/protocol/test/gamepad-extended-vectors.json"))
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: vectorsData) as? [String: Any])
        let feedback = try XCTUnwrap(json["feedback"] as? [String: [String: Any]])
        XCTAssertEqual(feedback["rumble"]?["hex"] as? String, "130102061027204efa00")
        XCTAssertEqual(feedback["triggerRumble"]?["hex"] as? String, "1302010434127856")
        XCTAssertEqual(feedback["led"]?["hex"] as? String, "13030003ff8000")
        XCTAssertEqual(feedback["sensorRate"]?["hex"] as? String, "13040303007800")
        XCTAssertEqual(feedback["adaptiveTriggers"]?["hex"] as? String, "1305020401102030")
        XCTAssertEqual(feedback["unknown"]?["hex"] as? String, "13630102aabb")

        let rumble = GamepadFeedbackMessage.rumble(slot: 2, lowFrequency: 10_000, highFrequency: 20_000, durationMs: 250)
        XCTAssertEqual(GamepadExtendedWire.encodeFeedback(rumble), data("130102061027204efa00"))
        XCTAssertEqual(GamepadExtendedWire.decodeFeedback(data("130102061027204efa00")), rumble)
        let trigger = GamepadFeedbackMessage.triggerRumble(slot: 1, left: 4_660, right: 22_136)
        XCTAssertEqual(GamepadExtendedWire.encodeFeedback(trigger), data("1302010434127856"))
        XCTAssertEqual(GamepadExtendedWire.decodeFeedback(data("1302010434127856")), trigger)
        let led = GamepadFeedbackMessage.led(slot: 0, red: 255, green: 128, blue: 0)
        XCTAssertEqual(GamepadExtendedWire.encodeFeedback(led), data("13030003ff8000"))
        XCTAssertEqual(GamepadExtendedWire.decodeFeedback(data("13030003ff8000")), led)
        let sensor = GamepadFeedbackMessage.sensorRate(slot: 3, sensor: .gyro, rateHz: 120)
        XCTAssertEqual(GamepadExtendedWire.encodeFeedback(sensor), data("13040303007800"))
        XCTAssertEqual(GamepadExtendedWire.decodeFeedback(data("13040303007800")), sensor)
        let adaptive = GamepadFeedbackMessage.adaptiveTriggers(slot: 2, payload: data("01102030"))
        XCTAssertEqual(GamepadExtendedWire.encodeFeedback(adaptive), data("1305020401102030"))
        XCTAssertEqual(GamepadExtendedWire.decodeFeedback(data("1305020401102030")), adaptive)
        let unknown = GamepadFeedbackMessage.unknown(tag: 99, slot: 1, payload: data("aabb"))
        XCTAssertEqual(GamepadExtendedWire.encodeFeedback(unknown), data("13630102aabb"))
        XCTAssertEqual(GamepadExtendedWire.decodeFeedback(data("13630102aabb")), unknown)
    }

    func testDualSenseEmulationHapticsAndAdaptiveTriggers() {
        XCTAssertEqual(GamepadEmulation.dualSense.wireValue, 3)
        XCTAssertEqual(GamepadEmulation.wire(3), .dualSense)

        var payload = Data([0, 7, 0, 0, 0, 0xb8, 0x0b, 0x00, 64, 0x00, 64, 0x00])
        let frame = GamepadHapticsFrame.decode(payload)
        XCTAssertNotNil(frame)
        XCTAssertEqual(frame?.slot, 0)
        XCTAssertEqual(frame?.sequence, 7)
        XCTAssertEqual(frame?.sampleRateHz, 3000)
        XCTAssertEqual(frame?.isPcm16Le, false)
        XCTAssertEqual(frame?.isSpeakerAudio, false)

        if let frame, let env = GamepadHapticsStereoEnvelope.analyze(frame) {
            XCTAssertGreaterThan(env.leftIntensity, 0.4)
            XCTAssertEqual(env.rightIntensity, 0, accuracy: 0.001)
        } else {
            XCTFail("Expected non-nil haptics envelope")
        }

        // Speaker audio frames are skipped by handle CoreHaptics DSP.
        payload[7] = GamepadHapticsFrame.flagSpeakerAudio
        if let speakerFrame = GamepadHapticsFrame.decode(payload) {
            XCTAssertNil(GamepadHapticsStereoEnvelope.analyze(speakerFrame))
        } else {
            XCTFail("Expected valid speaker frame")
        }

        XCTAssertEqual(
            DualSenseAdaptiveTriggerCommand.parse(block: [0x01, 0x40, 0x80]),
            .feedback(startPosition: Float(0x40) / 255, resistiveStrength: Float(0x80) / 255)
        )
        XCTAssertEqual(
            DualSenseAdaptiveTriggerCommand.parse(block: [0x02, 0x20, 0x60, 0xff]),
            .weapon(startPosition: Float(0x20) / 255, endPosition: Float(0x60) / 255, resistiveStrength: 1.0)
        )
        XCTAssertEqual(
            DualSenseAdaptiveTriggerCommand.parse(block: [0x05]),
            .off
        )
    }

    func testUdpSendInputBypassesBlockedVideoReceiveQueue() throws {
        let token: UInt64 = 0x1122_3344_5566_7788
        let tokenHex = String(format: "%016llx", token)
        let listenerQueue = DispatchQueue(label: "test.udp.listener", qos: .userInteractive)
        let listener = try NWListener(using: .udp, on: .any)
        let ready = expectation(description: "listener ready")
        let inputReceived = expectation(description: "input arrived while video queue blocked")
        let videoQueueBlocked = DispatchSemaphore(value: 0)
        let unblockVideoQueue = DispatchSemaphore(value: 0)
        let payload = Data([12, 1, 1, 1, 0x80, 0x20])

        listener.stateUpdateHandler = { state in
            if case .ready = state { ready.fulfill() }
        }
        listener.newConnectionHandler = { conn in
            conn.start(queue: listenerQueue)
            func pump() {
                conn.receiveMessage { data, _, _, _ in
                    if let data, let (header, body) = UdpWire.decode(data) {
                        if header.kind == .hello {
                            let ack = UdpWire.encode(kind: .helloAck, token: token)
                            conn.send(content: ack, completion: .idempotent)
                            // Send a video packet to occupy UdpTransport's serial receive queue.
                            let video = UdpWire.encode(kind: .video, token: token, payload: Data([1, 2, 3, 4, 5]))
                            conn.send(content: video, completion: .idempotent)
                        } else if header.kind == .input {
                            XCTAssertEqual(header.token, token)
                            XCTAssertEqual(body, payload)
                            inputReceived.fulfill()
                            return
                        }
                    }
                    pump()
                }
            }
            pump()
        }
        listener.start(queue: listenerQueue)
        defer { listener.cancel() }
        wait(for: [ready], timeout: 3)
        let port = Int(try XCTUnwrap(listener.port?.rawValue))

        let transport = try XCTUnwrap(UdpTransport(host: "127.0.0.1", port: port, tokenHex: tokenHex))
        let connected = expectation(description: "udp connected")
        defer {
            unblockVideoQueue.signal()
            transport.stop()
        }
        transport.onConnected = { connected.fulfill() }
        transport.onVideo = { _ in
            videoQueueBlocked.signal()
            // Keep the receive queue busy until the listener sees the packet.
            _ = unblockVideoQueue.wait(timeout: .now() + 5)
        }
        transport.start()
        wait(for: [connected], timeout: 3)
        XCTAssertEqual(videoQueueBlocked.wait(timeout: .now() + 3), .success)

        // Fire a sparse gamepad packet from an off-main input queue while
        // nanoctl.udp.transport is completely blocked inside onVideo.
        let sendStartNs = DispatchTime.now().uptimeNanoseconds
        DispatchQueue.global(qos: .userInteractive).async {
            transport.sendInput(payload)
        }
        wait(for: [inputReceived], timeout: 3)
        let deliveryUs = (DispatchTime.now().uptimeNanoseconds - sendStartNs) / 1_000
        print("[bench-ios-udp-input] delivery while video queue blocked: \(deliveryUs)us")
    }

    func testUdpTransportParametersUseInteractiveVoiceServiceClass() {
        XCTAssertEqual(UdpTransport.makeParameters().serviceClass, .interactiveVoice)
    }

    func testDirectPointerAndRelativeMoveDatagramsMatchWireEncoding() {
        let token: UInt64 = 0x0123_4567_89AB_CDEF
        let absDirect = UdpTransport.encodePointerMoveDatagram(token: token, x: 0.25, y: 0.75)
        let xu = UInt16((0.25 * 65535.0).rounded())
        let yu = UInt16((0.75 * 65535.0).rounded())
        let absLegacy = UdpWire.encode(
            kind: .input,
            token: token,
            payload: Data([1, UInt8(xu & 0xff), UInt8(xu >> 8), UInt8(yu & 0xff), UInt8(yu >> 8)])
        )
        XCTAssertEqual(absDirect, absLegacy)

        let relDirect = UdpTransport.encodeRelativeMoveDatagram(token: token, dx: -17, dy: 42)
        let relLegacy = UdpWire.encode(
            kind: .input,
            token: token,
            payload: MouseInput.encodeRelativeMove(dx: -17, dy: 42)!
        )
        XCTAssertEqual(relDirect, relLegacy)

        let touchDirect = UdpTransport.encodeGamepadTouchMoveDatagram(
            token: token,
            slot: 1,
            pointer: 0,
            x: 0x1234,
            y: 0x5678
        )
        let touchLegacy = UdpWire.encode(
            kind: .input,
            token: token,
            payload: GamepadExtendedWire.encodeInput(.touch(slot: 1, pointer: 0, event: .move, x: 0x1234, y: 0x5678))!
        )
        XCTAssertEqual(touchDirect, touchLegacy)
        XCTAssertEqual(touchDirect.count, 18)

        XCTAssertTrue(Session.usesDirectUdpWheel(relative: false, sequencedWheelInput: false))
        XCTAssertTrue(Session.usesDirectUdpWheel(relative: false, sequencedWheelInput: true))
        XCTAssertTrue(Session.usesDirectUdpWheel(relative: true, sequencedWheelInput: false))
        XCTAssertFalse(Session.usesDirectUdpWheel(relative: true, sequencedWheelInput: true))

        let wheelDirect = UdpTransport.encodeWheelDatagram(
            token: token,
            x: 0.4,
            y: 0.6,
            deltaX: -12.5,
            deltaY: 120.0,
            relative: false
        )
        let wheelLegacy = UdpWire.encode(
            kind: .input,
            token: token,
            payload: MouseInput.encodeWheel(x: 0.4, y: 0.6, deltaX: -12.5, deltaY: 120.0, relative: false)
        )
        XCTAssertEqual(wheelDirect, wheelLegacy)

        let relWheelDirect = UdpTransport.encodeWheelDatagram(
            token: token,
            x: 0,
            y: 0,
            deltaX: 0,
            deltaY: -120.0,
            relative: true
        )
        let relWheelLegacy = UdpWire.encode(
            kind: .input,
            token: token,
            payload: MouseInput.encodeWheel(x: 0, y: 0, deltaX: 0, deltaY: -120.0, relative: true)
        )
        XCTAssertEqual(relWheelDirect, relWheelLegacy)

        let report = GamepadMessage(
            pads: [
                [0, 0x0501, 200, 0, -16384, 32767, 0, -32768],
                [2, 0x0002, 0, 128, 1234, -5678, 9012, 0],
            ],
            dualShock4: [
                GamepadMessage.DualShock4(
                    slot: 0,
                    leftTriggerPressed: true,
                    rightTriggerPressed: true,
                    touchpadPressed: false
                ),
            ]
        )
        let sparseDirect = UdpTransport.encodeSparseGamepadDatagram(
            token: token,
            report: report,
            sequence: 77
        )
        let sparseLegacy = report.sparseBinary(sequence: 77).map {
            UdpWire.encode(kind: .input, token: token, payload: $0)
        }
        XCTAssertNotNil(sparseDirect)
        XCTAssertEqual(sparseDirect, sparseLegacy)
    }

}
