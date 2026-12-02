import Foundation
import XCTest
@testable import Nanoctl

@MainActor
final class ControlResumeTests: XCTestCase {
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
        }, sendRelease: { socket in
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
            try await current.acceptControlResume(replacement, resetHeldInput: {}, sendRelease: { _ in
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
            try await current.acceptControlResume(replacement, resetHeldInput: {}, sendRelease: { _ in
                // Teardown clears the pending socket if the deadline wins.
                current.resumeSocket = nil
            })
            XCTFail("an expired resume must not accept its socket")
        } catch is CancellationError {}
        XCTAssertTrue(current.socket === retired)
        XCTAssertFalse(current.acceptsControlMessages(from: replacement))
    }
}
