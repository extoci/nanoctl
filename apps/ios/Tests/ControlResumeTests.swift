import Foundation
import XCTest
@testable import Nanoctl

@MainActor
final class ControlResumeTests: XCTestCase {
    func testResumeSendsSequenceRecoveryMarkerBeforeAcceptingNewInput() async throws {
        let network = URLSession(configuration: .ephemeral)
        defer { network.invalidateAndCancel() }
        let url = try XCTUnwrap(URL(string: "ws://127.0.0.1:7337/v1/connect"))
        let retired = network.webSocketTask(with: url)
        let replacement = network.webSocketTask(with: url)
        let current = Connection(socket: retired)
        current.resumePolicy.begin(nowMs: 1_000)
        current.resumeSocket = replacement
        var sequencer = CriticalInputSequencer()
        _ = sequencer.prepare(Data([5, 4, 7]), enabled: true, critical: true)
        let marker = sequencer.recoveryMarker()
        try await current.acceptControlResume(replacement, releasePayload: marker, resetHeldInput: {}, sendRelease: { socket, payload in
            XCTAssertTrue(socket === replacement)
            XCTAssertTrue(current.resumePolicy.isRecovering)
            XCTAssertEqual(payload, Data([21, 1, 0, 0, 0]))
        })
        XCTAssertTrue(current.acceptsControlMessages(from: replacement))
        XCTAssertEqual(sequencer.nextSequence, 2)
    }

    func testResumeClearsHeldInputAndSendsReleaseBeforeAcceptingNewInput() async throws {
        let network = URLSession(configuration: .ephemeral)
        defer { network.invalidateAndCancel() }
        let url = try XCTUnwrap(URL(string: "ws://127.0.0.1:7337/v1/connect"))
        let retired = network.webSocketTask(with: url)
        let replacement = network.webSocketTask(with: url)
        let current = Connection(socket: retired)
        current.resumePolicy.begin(nowMs: 1_000)
        current.resumeSocket = replacement
        var events: [String] = []
        var heldInput = true

        try await current.acceptControlResume(replacement, resetHeldInput: {
            heldInput = false
            events.append("reset")
        }, sendRelease: { socket, payload in
            XCTAssertEqual(payload, Data([7]))
            XCTAssertTrue(socket === replacement, "release-all must use the accepted socket")
            XCTAssertFalse(heldInput)
            XCTAssertTrue(current.resumePolicy.isRecovering, "input must remain blocked during send")
            XCTAssertFalse(current.acceptsControlMessages(from: replacement))
            events.append("release")
        })

        XCTAssertEqual(events, ["reset", "release"])
        XCTAssertTrue(current.socket === replacement)
        XCTAssertFalse(current.resumePolicy.isRecovering)
        XCTAssertTrue(current.acceptsControlMessages(from: replacement))
        XCTAssertFalse(current.acceptsControlMessages(from: retired))
    }

    func testRetiringSocketCannotDeliverEndOrCloseDuringResumeOrRetry() async throws {
        let network = URLSession(configuration: .ephemeral)
        defer { network.invalidateAndCancel() }
        let url = try XCTUnwrap(URL(string: "ws://127.0.0.1:7337/v1/connect"))
        let retired = network.webSocketTask(with: url)
        let replacement = network.webSocketTask(with: url)
        let current = Connection(socket: retired)
        XCTAssertTrue(current.acceptsControlMessages(from: retired))
        current.resumePolicy.begin(nowMs: 1_000)
        current.resumeSocket = replacement
        XCTAssertFalse(current.acceptsControlMessages(from: retired))
        XCTAssertFalse(current.acceptsControlMessages(from: replacement))
        // A failed candidate leaves the old socket blocked during backoff too.
        current.resumeSocket = nil
        XCTAssertFalse(current.acceptsControlMessages(from: retired))
    }

    func testFailedReleaseKeepsInputBlockedAndDoesNotAdoptSocket() async throws {
        struct SendFailure: Error {}
        let network = URLSession(configuration: .ephemeral)
        defer { network.invalidateAndCancel() }
        let url = try XCTUnwrap(URL(string: "ws://127.0.0.1:7337/v1/connect"))
        let retired = network.webSocketTask(with: url)
        let replacement = network.webSocketTask(with: url)
        let current = Connection(socket: retired)
        current.resumePolicy.begin(nowMs: 1_000)
        current.resumeSocket = replacement
        do {
            try await current.acceptControlResume(replacement, resetHeldInput: {}, sendRelease: { _, _ in
                throw SendFailure()
            })
            XCTFail("a failed release must fail acceptance")
        } catch is SendFailure {}
        XCTAssertTrue(current.socket === retired)
        XCTAssertTrue(current.resumePolicy.isRecovering)
        XCTAssertFalse(current.acceptsControlMessages(from: retired))
        XCTAssertFalse(current.acceptsControlMessages(from: replacement))
    }

    func testExpiredResumeCannotAdoptSocketAfterReleaseCompletes() async throws {
        let network = URLSession(configuration: .ephemeral)
        defer { network.invalidateAndCancel() }
        let url = try XCTUnwrap(URL(string: "ws://127.0.0.1:7337/v1/connect"))
        let retired = network.webSocketTask(with: url)
        let replacement = network.webSocketTask(with: url)
        let current = Connection(socket: retired)
        current.resumePolicy.begin(nowMs: 1_000)
        current.resumeSocket = replacement
        do {
            try await current.acceptControlResume(replacement, resetHeldInput: {}, sendRelease: { _, _ in
                // Teardown clears the pending socket if the deadline wins.
                current.resumeSocket = nil
            })
            XCTFail("an expired resume must not accept its socket")
        } catch is CancellationError {}
        XCTAssertTrue(current.socket === retired)
        XCTAssertFalse(current.acceptsControlMessages(from: replacement))
    }
}
