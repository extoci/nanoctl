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
        XCTAssertEqual(recovery.handle(.decoderFault, codec: "av1", candidates: codecs, now: 8), .retryUdp(["hevc", "h264"]))
        XCTAssertEqual(codecs.filter { !recovery.failedCodecs.contains($0) }, ["hevc", "h264"])

        recovery.beginAttempt()
        XCTAssertFalse(recovery.awaitingDecoderRecovery)
        XCTAssertEqual(recovery.handle(.unsupportedCodec, codec: "hevc", candidates: codecs, now: 9), .retryUdp(["h264"]))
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
        XCTAssertEqual(recovery.handle(.mediaStalled, codec: "av1", candidates: codecs, now: 8), .retryUdp(["av1"]))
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

    func testHealthyOutputRestoresTheRetryForALaterIndependentStall() {
        var recovery = UdpVideoRecovery()
        _ = recovery.handle(.mediaStalled, codec: "av1", candidates: codecs, now: 8)
        recovery.beginAttempt()
        for second in 0...10 {
            _ = recovery.handle(.decodedFrames((second + 1) * 90), codec: "av1", candidates: codecs, now: Double(9 + second))
        }
        XCTAssertEqual(recovery.handle(.mediaStalled, codec: "av1", candidates: codecs, now: 100), .retryUdp(["av1"]))
        XCTAssertTrue(recovery.failedCodecs.isEmpty)
    }

    func testBriefOutputDoesNotAllowAnEndlessUdpRestartLoop() {
        var recovery = UdpVideoRecovery()
        _ = recovery.handle(.mediaStalled, codec: "av1", candidates: codecs, now: 8)
        recovery.beginAttempt()
        _ = recovery.handle(.decodedFrames(1), codec: "av1", candidates: codecs, now: 9)
        _ = recovery.handle(.decodedFrames(2), codec: "av1", candidates: codecs, now: 10)
        XCTAssertEqual(recovery.handle(.mediaStalled, codec: "av1", candidates: codecs, now: 18), .useRtp)
    }

    func testHostWithdrawalOfThePinnedEncoderStillOffersWorkingCodecs() {
        XCTAssertEqual(UdpVideoRecovery.offer(compatible: codecs, retrying: ["av1"]), ["av1"])
        // The next hello withdraws the failed AV1 encoder. Keep connecting
        // with what the host can encode instead of repeatedly offering [].
        XCTAssertEqual(UdpVideoRecovery.offer(compatible: ["hevc", "h264"], retrying: ["av1"]), ["hevc", "h264"])
    }
}
