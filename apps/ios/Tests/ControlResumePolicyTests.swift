import XCTest
@testable import Nanoctl

final class ControlResumePolicyTests: XCTestCase {
    func testFailedResumeRetriesWithBackoffThenRequiresFreshConnection() {
        var policy = ControlResumePolicy()
        policy.begin(nowMs: 1_000)
        XCTAssertTrue(policy.startAttempt(nowMs: 1_000))
        XCTAssertEqual(policy.retryDelayMilliseconds(nowMs: 1_010), 250)
        XCTAssertTrue(policy.startAttempt(nowMs: 1_260))
        XCTAssertEqual(policy.retryDelayMilliseconds(nowMs: 1_270), 500)
        XCTAssertTrue(policy.startAttempt(nowMs: 1_770))
        XCTAssertNil(policy.retryDelayMilliseconds(nowMs: 1_780))
        XCTAssertFalse(policy.startAttempt(nowMs: 1_780))
    }

    func testStalledResumeHitsDeadlineEvenWithAttemptsRemaining() {
        var policy = ControlResumePolicy()
        policy.begin(nowMs: 1_000)
        XCTAssertTrue(policy.startAttempt(nowMs: 1_000))
        XCTAssertEqual(policy.remainingMilliseconds(nowMs: 6_999), 1)
        XCTAssertNil(policy.retryDelayMilliseconds(nowMs: 6_999))
        XCTAssertEqual(policy.remainingMilliseconds(nowMs: 7_000), 0)
        XCTAssertFalse(policy.startAttempt(nowMs: 7_000))
        XCTAssertFalse(policy.startAttempt(nowMs: 8_000))
    }

    func testRepeatedPathChangesCannotExtendResumeDeadline() {
        var policy = ControlResumePolicy()
        XCTAssertFalse(policy.isRecovering)
        policy.begin(nowMs: 1_000)
        XCTAssertTrue(policy.startAttempt(nowMs: 1_000))
        policy.begin(nowMs: 5_000)
        XCTAssertEqual(policy.attempts, 1)
        XCTAssertEqual(policy.remainingMilliseconds(nowMs: 5_000), 2_000)
        XCTAssertTrue(policy.isRecovering)
        policy = ControlResumePolicy()
        XCTAssertFalse(policy.isRecovering)
        policy.begin(nowMs: 8_000)
        XCTAssertEqual(policy.remainingMilliseconds(nowMs: 8_000), 6_000)
        XCTAssertTrue(policy.startAttempt(nowMs: 8_000))
    }
}
