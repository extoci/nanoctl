/// Bounds the entire control-channel recovery, including stalled WebSocket
/// handshakes and release-all sends. Path updates must not extend this deadline.
struct ControlResumePolicy {
    static let deadlineMs: UInt64 = 6_000
    static let maxAttempts = 3

    private(set) var startedAtMs: UInt64?
    private(set) var attempts = 0

    var isRecovering: Bool { startedAtMs != nil }

    mutating func begin(nowMs: UInt64) {
        guard !isRecovering else { return }
        startedAtMs = nowMs
        attempts = 0
    }

    func remainingMilliseconds(nowMs: UInt64) -> UInt64 {
        guard let startedAtMs, nowMs >= startedAtMs else { return 0 }
        let elapsed = nowMs - startedAtMs
        return elapsed < Self.deadlineMs ? Self.deadlineMs - elapsed : 0
    }

    mutating func startAttempt(nowMs: UInt64) -> Bool {
        guard attempts < Self.maxAttempts, remainingMilliseconds(nowMs: nowMs) > 0 else { return false }
        attempts += 1
        return true
    }

    /// Nil means the caller must open a fresh session.
    func retryDelayMilliseconds(nowMs: UInt64) -> UInt64? {
        guard attempts < Self.maxAttempts else { return nil }
        let delay = ReconnectBackoff.delayMilliseconds(attempt: attempts)
        return delay < remainingMilliseconds(nowMs: nowMs) ? delay : nil
    }
}
