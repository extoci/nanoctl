import XCTest
@testable import Nanoctl

final class UdpVideoRecoveryTests: XCTestCase {
    private let codecs = ["av1", "hevc", "h264"]

    func testLossAndFaultBurstsWithSuccessfulOutputKeepAv1() {
        var recovery = UdpVideoRecovery()
        for second in 0..<120 {
            let now = Double(second)
            XCTAssertEqual(recovery.handle(.packetLoss, codec: "av1", candidates: codecs, now: now), .keepStreaming)
            XCTAssertEqual(recovery.handle(.decoderFault, codec: "av1", candidates: codecs, now: now), .keepStreaming)
            XCTAssertEqual(recovery.handle(.decodedFrames((second + 1) * 90), codec: "av1", candidates: codecs, now: now), .keepStreaming)
        }
        XCTAssertTrue(recovery.failedCodecs.isEmpty)
        XCTAssertFalse(recovery.awaitingDecoderRecovery)
    }

    func testPersistentDecoderFailureWaitsForKeyframeRecoveryThenTriesHevcOnUdp() {
        var recovery = UdpVideoRecovery()
        XCTAssertEqual(recovery.handle(.decoderFault, codec: "av1", candidates: codecs, now: 0), .keepStreaming)
        XCTAssertEqual(recovery.handle(.decoderFault, codec: "av1", candidates: codecs, now: 7.9), .keepStreaming)
        XCTAssertEqual(recovery.handle(.decoderFault, codec: "av1", candidates: codecs, now: 8), .retryUdp)
        XCTAssertEqual(codecs.filter { !recovery.failedCodecs.contains($0) }, ["hevc", "h264"])

        recovery.beginAttempt()
        XCTAssertFalse(recovery.awaitingDecoderRecovery)
        XCTAssertEqual(recovery.handle(.unsupportedCodec, codec: "hevc", candidates: codecs, now: 9), .retryUdp)
        XCTAssertEqual(codecs.filter { !recovery.failedCodecs.contains($0) }, ["h264"])
        recovery.beginAttempt()
        XCTAssertEqual(recovery.handle(.unsupportedCodec, codec: "h264", candidates: codecs, now: 10), .useRtp)
    }

    func testDecodedOutputClearsThePendingCodecFailure() {
        var recovery = UdpVideoRecovery()
        _ = recovery.handle(.decoderFault, codec: "av1", candidates: codecs, now: 0)
        _ = recovery.handle(.decodedFrames(1), codec: "av1", candidates: codecs, now: 7)
        XCTAssertEqual(recovery.handle(.decoderFault, codec: "av1", candidates: codecs, now: 8), .keepStreaming)
        XCTAssertEqual(recovery.handle(.decoderFault, codec: "av1", candidates: codecs, now: 15.9), .keepStreaming)
        XCTAssertTrue(recovery.failedCodecs.isEmpty)
    }

    func testUnexplainedStallRetriesTheSameCodecOnceWithoutCallingItBad() {
        var recovery = UdpVideoRecovery()
        XCTAssertEqual(recovery.handle(.mediaStalled, codec: "av1", candidates: codecs, now: 8), .retryUdp)
        recovery.beginAttempt()
        XCTAssertTrue(recovery.failedCodecs.isEmpty)
        XCTAssertEqual(recovery.handle(.mediaStalled, codec: "av1", candidates: codecs, now: 16), .useRtp)
        XCTAssertTrue(recovery.failedCodecs.isEmpty)
    }

    func testDeadUdpTransportDoesNotCycleThroughCodecs() {
        var recovery = UdpVideoRecovery()
        XCTAssertEqual(recovery.handle(.transportFailed, codec: "av1", candidates: codecs, now: 0), .useRtp)
        XCTAssertTrue(recovery.failedCodecs.isEmpty)
    }
}
