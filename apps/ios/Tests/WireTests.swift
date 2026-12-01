import AVFoundation
import CoreVideo
import Foundation
import WebRTC
import XCTest
@testable import Nanoctl

final class WireTests: XCTestCase {
    func testMailboxOnlyReturnsTheMostRecentFrame() throws {
        let mailbox = FrameMailbox()
        let previous = try XCTUnwrap(mailbox.latest(after: -1)).number
        var created: CVPixelBuffer?
        XCTAssertEqual(CVPixelBufferCreate(kCFAllocatorDefault, 2, 2, kCVPixelFormatType_32BGRA,
                                           nil, &created), kCVReturnSuccess)
        let buffer = RTCCVPixelBuffer(pixelBuffer: try XCTUnwrap(created))
        mailbox.renderFrame(RTCVideoFrame(buffer: buffer, rotation: ._0, timeStampNs: 1))
        mailbox.renderFrame(RTCVideoFrame(buffer: buffer, rotation: ._0, timeStampNs: 2))
        let latest = try XCTUnwrap(mailbox.latest(after: previous))
        XCTAssertEqual(latest.frame?.timeStampNs, 2)
        XCTAssertNil(mailbox.latest(after: latest.number))
        mailbox.renderFrame(nil)
        let cleared = try XCTUnwrap(mailbox.latest(after: latest.number))
        XCTAssertNil(cleared.frame)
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

    func testTailnetCandidateFilterKeepsOnlyCgnatIPv4() {
        XCTAssertTrue(HostEndpoint.isTailnetIPv4Candidate(
            "candidate:842163049 1 udp 1677729535 100.102.202.1 62641 typ host generation 0 ufrag abcd network-id 1"
        ))
        XCTAssertFalse(HostEndpoint.isTailnetIPv4Candidate(
            "candidate:842163049 1 udp 1677729535 fd7a:115c:a1e0::6139:ca02 62641 typ host generation 0 ufrag abcd network-id 1"
        ))
        XCTAssertFalse(HostEndpoint.isTailnetIPv4Candidate(
            "candidate:842163049 1 udp 1677729535 192.168.1.20 62641 typ host generation 0 ufrag abcd network-id 1"
        ))
        XCTAssertFalse(HostEndpoint.isTailnetIPv4Candidate(
            "candidate:842163049 1 udp 1677729535 host.local 62641 typ host generation 0 ufrag abcd network-id 1"
        ))
        XCTAssertEqual(HostEndpoint.candidateAddressClass(
            "candidate:1 1 udp 1 100.102.202.1 62641 typ host"
        ), "tailnet-v4")
        XCTAssertEqual(HostEndpoint.candidateAddressClass(
            "candidate:1 1 udp 1 fd7a:115c:a1e0::6139:ca02 62641 typ host"
        ), "tailnet-v6")
        XCTAssertEqual(HostEndpoint.candidateAddressClass(
            "candidate:1 1 udp 1 192.168.1.20 62641 typ host"
        ), "v4")
        XCTAssertEqual(HostEndpoint.candidateAddressClass(
            "candidate:1 1 udp 1 fe80::1 62641 typ host"
        ), "v6")
        XCTAssertEqual(HostEndpoint.candidateAddressClass(
            "candidate:1 1 udp 1 127.0.0.1 62641 typ host"
        ), "loopback")
        XCTAssertEqual(HostEndpoint.candidateAddressClass(
            "candidate:1 1 udp 1 host.local 62641 typ host"
        ), "mdns")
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

    func testUdpWireRoundTripAndValidation() {
        let sessionId: UInt64 = 42
        let payload = Data("hello-udp".utf8)
        let encoded = UdpWire.encode(kind: .video, flags: 1, token: sessionId, payload: payload)
        let decoded = UdpWire.decode(encoded)
        XCTAssertNotNil(decoded)
        XCTAssertEqual(decoded?.0, UdpWire.Header(kind: .video, flags: 1, token: sessionId))
        XCTAssertEqual(decoded?.1, payload)

        XCTAssertNil(UdpWire.decode(Data(repeating: 0, count: 9)))
        var badVersion = encoded
        badVersion[0] = (2 << 6) | UdpWire.Kind.video.rawValue
        XCTAssertNil(UdpWire.decode(badVersion))

        let stats = UdpWire.encodeLinkStats(received: 120, lost: 3, rttMs: 18)
        XCTAssertEqual(stats.count, 10)
    }

    func testRejectsInsecureNonLoopbackAndAmbiguousURLs() {
        for url in ["http://127.0.0.1", "https://name:pass@host", "https://host/path", "https://host?x=1",
                    "https://host:0"] {
            XCTAssertThrowsError(try HostEndpoint(url))
        }
        XCTAssertThrowsError(try HostEndpoint("http://100.100.100.100:7337", allowSimulatorLoopback: true))
    }

    func testSignalVersionAndEpochIsolation() {
        let signal = SignalEnvelope(version: 2, sessionId: "s", controllerEpoch: "c", hostEpoch: "h",
                                    generation: 0, sequence: 0, sender: "host", sentAt: 1,
                                    payload: SignalPayload(type: "ice-complete"))
        XCTAssertTrue(signal.belongs(to: "s", controller: "c", generation: 0))
        XCTAssertFalse(signal.belongs(to: "new", controller: "c", generation: 0))
        XCTAssertFalse(signal.belongs(to: "s", controller: "new", generation: 0))
        XCTAssertFalse(signal.belongs(to: "s", controller: "c", generation: 1))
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

    func testRepeatAnchorUsesShortOneShotAfterEachStateChange() {
        XCTAssertGreaterThanOrEqual(RepeatAnchorPolicy.delay, 0.015)
        XCTAssertLessThanOrEqual(RepeatAnchorPolicy.delay, 0.020)
        var policy = RepeatAnchorPolicy()
        XCTAssertNil(policy.fireAt)
        let first = policy.stateChanged(at: 100)
        XCTAssertEqual(first, 100 + RepeatAnchorPolicy.delay, accuracy: 0.000001)
        XCTAssertEqual(policy.fireAt, first)
        let second = policy.stateChanged(at: 100.01)
        XCTAssertEqual(second, 100.01 + RepeatAnchorPolicy.delay, accuracy: 0.000001)
        XCTAssertEqual(policy.fireAt, second)
        policy.cancel()
        XCTAssertNil(policy.fireAt)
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

}
