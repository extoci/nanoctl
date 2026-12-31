import GameController
import Network
import XCTest
import os
@testable import Nanoctl

@MainActor
final class GamepadHapticsTests: XCTestCase {
    func testInitialRumbleStartsEngineAndUpdatesTheSamePlayer() throws {
        let engine = FakeHapticEngine()
        let lane = HapticLane(makeEngine: { engine }, clock: secondsApart())
        defer { lane.stop() }
        XCTAssertEqual(engine.startCount, 1)
        XCTAssertTrue(engine.players.isEmpty)

        lane.update(intensity: 0.75, sharpness: 0.25)
        let player = try XCTUnwrap(engine.players.first)
        XCTAssertEqual(player.startCount, 1)
        XCTAssertTrue(player.isPlaying)
        XCTAssertEqual(player.updates, [.init(intensity: 0.75, sharpness: 0.25)])

        lane.update(intensity: 0.5, sharpness: 1)
        XCTAssertEqual(engine.startCount, 1)
        XCTAssertEqual(engine.players.count, 1)
        XCTAssertEqual(player.updates.last, HapticUpdate(intensity: 0.5, sharpness: 1))
    }

    func testBackgroundStopAndResetCleanUpAndRecoverOnNextFeedback() async throws {
        for callback in FakeHapticCallback.allCases {
            let engine = FakeHapticEngine()
            let cleanups = HapticCleanupQueue()
            let lane = HapticLane(makeEngine: { engine }, clock: secondsApart(), scheduleCleanup: { cleanups.enqueue($0) })
            defer { lane.stop() }
            lane.update(intensity: 1, sharpness: 0)
            let oldPlayer = try XCTUnwrap(engine.players.first)

            await Task.detached { engine.fire(callback) }.value
            XCTAssertEqual(cleanups.count, 1)
            cleanups.runAll()
            XCTAssertEqual(oldPlayer.stopCount, 1)
            XCTAssertFalse(oldPlayer.isPlaying)

            lane.update(intensity: 0.5, sharpness: 0.75)
            XCTAssertEqual(engine.startCount, 2)
            XCTAssertEqual(engine.players.count, 2)
            let replacement = try XCTUnwrap(engine.players.last)
            XCTAssertFalse(oldPlayer === replacement)
            XCTAssertTrue(replacement.isPlaying)
            XCTAssertEqual(replacement.updates, [.init(intensity: 0.5, sharpness: 0.75)])
        }
    }

    func testFeedbackConsumesPendingInvalidationBeforeDelayedCleanup() throws {
        for callback in FakeHapticCallback.allCases {
            let engine = FakeHapticEngine()
            let cleanups = HapticCleanupQueue()
            let lane = HapticLane(makeEngine: { engine }, clock: secondsApart(), scheduleCleanup: { cleanups.enqueue($0) })
            defer { lane.stop() }
            lane.update(intensity: 1, sharpness: 0)
            let oldPlayer = try XCTUnwrap(engine.players.first)

            // The callback returns synchronously, but its main-actor cleanup is
            // held until feedback has restarted the engine and created a player.
            engine.fire(callback)
            XCTAssertEqual(cleanups.count, 1)
            XCTAssertEqual(oldPlayer.stopCount, 0)
            lane.update(intensity: 0.5, sharpness: 0.25)
            XCTAssertEqual(engine.startCount, 2)
            XCTAssertEqual(engine.players.count, 2)
            XCTAssertEqual(oldPlayer.stopCount, 1)
            XCTAssertFalse(oldPlayer.isPlaying)
            let replacement = try XCTUnwrap(engine.players.last)
            XCTAssertFalse(oldPlayer === replacement)

            cleanups.runAll()
            XCTAssertEqual(replacement.stopCount, 0)
            lane.update(intensity: 0.75, sharpness: 0.5)
            XCTAssertEqual(engine.startCount, 2)
            XCTAssertEqual(engine.players.count, 2)
            XCTAssertEqual(replacement.updates.last, HapticUpdate(intensity: 0.75, sharpness: 0.5))
            XCTAssertTrue(replacement.isPlaying)

            // Feedback deadlines send zero intensity through this same path.
            lane.update(intensity: 0, sharpness: 0)
            XCTAssertEqual(replacement.stopCount, 1)
            XCTAssertFalse(replacement.isPlaying)
        }
    }

    func testDelayedCallbacksAfterAPlayerErrorLeaveRecoveryPlayerControllable() throws {
        let engine = FakeHapticEngine()
        let cleanups = HapticCleanupQueue()
        let lane = HapticLane(makeEngine: { engine }, clock: secondsApart(), scheduleCleanup: { cleanups.enqueue($0) })
        defer { lane.stop() }
        lane.update(intensity: 1, sharpness: 0)
        let oldPlayer = try XCTUnwrap(engine.players.first)
        oldPlayer.failNextSend()
        lane.update(intensity: 0.75, sharpness: 0)
        XCTAssertEqual(oldPlayer.stopCount, 1)

        engine.fire(.stopped)
        engine.fire(.reset)
        lane.update(intensity: 0.5, sharpness: 1)
        XCTAssertEqual(engine.players.count, 2)
        let replacement = try XCTUnwrap(engine.players.last)
        cleanups.runAll()
        XCTAssertEqual(replacement.stopCount, 0)
        XCTAssertTrue(replacement.isPlaying)

        lane.stop()
        XCTAssertEqual(replacement.stopCount, 1)
        XCTAssertFalse(replacement.isPlaying)
    }

    func testStopAndZeroIntensityReleasePlayerWithoutRestartingEngine() throws {
        let engine = FakeHapticEngine()
        let lane = HapticLane(makeEngine: { engine }, clock: secondsApart())
        defer { lane.stop() }
        for zeroIntensity in [false, true] {
            lane.update(intensity: 1, sharpness: 0)
            let player = try XCTUnwrap(engine.players.last)
            if zeroIntensity {
                lane.update(intensity: 0, sharpness: 0)
            } else {
                lane.stop()
            }
            XCTAssertEqual(player.stopCount, 1)
            XCTAssertFalse(player.isPlaying)
            lane.stop()
            XCTAssertEqual(player.stopCount, 1)
        }
        XCTAssertEqual(engine.startCount, 1)
        XCTAssertEqual(engine.players.count, 2)
    }

    func testPlayerStartAndParameterErrorsStopPlayerAndRecover() throws {
        for failStart in [false, true] {
            let engine = FakeHapticEngine()
            if failStart { engine.failNextPlayerStart() }
            let lane = HapticLane(makeEngine: { engine }, clock: secondsApart())
            defer { lane.stop() }
            lane.update(intensity: 1, sharpness: 0)
            let failedPlayer = try XCTUnwrap(engine.players.first)
            if !failStart {
                failedPlayer.failNextSend()
                lane.update(intensity: 0.75, sharpness: 0)
            }
            XCTAssertEqual(failedPlayer.stopCount, 1)
            XCTAssertFalse(failedPlayer.isPlaying)

            lane.update(intensity: 0.5, sharpness: 0.25)
            XCTAssertEqual(engine.startCount, 2)
            XCTAssertEqual(engine.players.count, 2)
            let replacement = try XCTUnwrap(engine.players.last)
            XCTAssertTrue(replacement.isPlaying)
            XCTAssertEqual(replacement.updates, [.init(intensity: 0.5, sharpness: 0.25)])
        }
    }

    /// iOS refused every restart of an engine it had stopped (error -4810).
    func testAStoppedEngineIsReplacedAndFailedStartsArePaced() throws {
        var engines: [FakeHapticEngine] = []
        var now: TimeInterval = 100
        var failStart = false
        let lane = HapticLane(makeEngine: {
            let engine = FakeHapticEngine()
            if failStart { engine.failNextStart() }
            engines.append(engine)
            return engine
        }, clock: { now })
        defer { lane.stop() }
        lane.update(intensity: 1, sharpness: 0)
        let oldPlayer = try XCTUnwrap(engines[0].players.first)

        now += 18
        engines[0].fire(.stopped)
        failStart = true
        lane.update(intensity: 0.75, sharpness: 0)
        XCTAssertFalse(oldPlayer.isPlaying)
        XCTAssertEqual(engines.count, 2)

        failStart = false
        lane.update(intensity: 0.75, sharpness: 0)
        XCTAssertEqual(engines.count, 2)

        now += HapticLane.retryInterval
        lane.update(intensity: 0.5, sharpness: 0.25)
        XCTAssertEqual(engines.map(\.startCount), [1, 1, 1])
        let replacement = try XCTUnwrap(engines[2].players.first)
        XCTAssertTrue(replacement.isPlaying)
        XCTAssertEqual(replacement.updates, [.init(intensity: 0.5, sharpness: 0.25)])
    }

    func testDeinitStopsActivePlayerAndEngine() throws {
        let engine = FakeHapticEngine()
        var lane: HapticLane? = HapticLane(makeEngine: { engine }, clock: secondsApart())
        lane?.update(intensity: 1, sharpness: 0)
        let player = try XCTUnwrap(engine.players.first)
        weak var weakLane = lane
        lane = nil
        XCTAssertNil(weakLane)
        XCTAssertEqual(player.stopCount, 1)
        XCTAssertFalse(player.isPlaying)
        XCTAssertEqual(engine.stopCount, 1)
    }
}

/// Engine starts are paced. This clock keeps the pacing out of the other tests.
private func secondsApart() -> () -> TimeInterval {
    var now: TimeInterval = 0
    return {
        now += 1
        return now
    }
}

private typealias HapticCleanup = @MainActor @Sendable () -> Void

private final class HapticCleanupQueue: Sendable {
    private let pending = OSAllocatedUnfairLock(initialState: [HapticCleanup]())

    var count: Int { pending.withLock { $0.count } }

    func enqueue(_ cleanup: @escaping HapticCleanup) {
        pending.withLock { $0.append(cleanup) }
    }

    @MainActor
    func runAll() {
        let cleanups = pending.withLock { pending in
            let cleanups = pending
            pending.removeAll()
            return cleanups
        }
        for cleanup in cleanups { cleanup() }
    }
}

private enum FakeHapticCallback: CaseIterable, Equatable, Sendable {
    case stopped, reset
}

private enum FakeHapticError: Error {
    case expected
}

private struct HapticUpdate: Equatable {
    let intensity: Float
    let sharpness: Float
}

private final class FakeHapticEngine: HapticEngineControlling {
    private struct State {
        var stopped: (@Sendable () -> Void)?
        var reset: (@Sendable () -> Void)?
        var startCount = 0
        var stopCount = 0
        var players: [FakeHapticPlayer] = []
        var failStart = false
        var failPlayerStart = false
    }

    private let state = OSAllocatedUnfairLock(initialState: State())

    var startCount: Int { state.withLock { $0.startCount } }
    var stopCount: Int { state.withLock { $0.stopCount } }
    var players: [FakeHapticPlayer] { state.withLock { $0.players } }

    func setHandlers(stopped: @escaping @Sendable () -> Void, reset: @escaping @Sendable () -> Void) {
        state.withLock {
            $0.stopped = stopped
            $0.reset = reset
        }
    }

    func fire(_ callback: FakeHapticCallback) {
        let handler = state.withLock { callback == .stopped ? $0.stopped : $0.reset }
        handler?()
    }

    func failNextStart() {
        state.withLock { $0.failStart = true }
    }

    func failNextPlayerStart() {
        state.withLock { $0.failPlayerStart = true }
    }

    func start() throws {
        try state.withLock {
            $0.startCount += 1
            if $0.failStart {
                $0.failStart = false
                throw FakeHapticError.expected
            }
        }
    }

    func makePlayer() throws -> any HapticPlayerControlling {
        state.withLock {
            let player = FakeHapticPlayer(failStart: $0.failPlayerStart)
            $0.failPlayerStart = false
            $0.players.append(player)
            return player
        }
    }

    func stop() {
        state.withLock { $0.stopCount += 1 }
    }
}

private final class FakeHapticPlayer: HapticPlayerControlling {
    private struct State {
        var startCount = 0
        var stopCount = 0
        var isPlaying = false
        var updates: [HapticUpdate] = []
        var failStart: Bool
        var failSend = false
    }

    private let state: OSAllocatedUnfairLock<State>

    init(failStart: Bool) {
        state = OSAllocatedUnfairLock(initialState: State(failStart: failStart))
    }

    var startCount: Int { state.withLock { $0.startCount } }
    var stopCount: Int { state.withLock { $0.stopCount } }
    var isPlaying: Bool { state.withLock { $0.isPlaying } }
    var updates: [HapticUpdate] { state.withLock { $0.updates } }

    func failNextSend() {
        state.withLock { $0.failSend = true }
    }

    func start() throws {
        try state.withLock {
            $0.startCount += 1
            $0.isPlaying = true
            if $0.failStart { throw FakeHapticError.expected }
        }
    }

    func send(intensity: Float, sharpness: Float) throws {
        try state.withLock {
            if $0.failSend {
                $0.failSend = false
                throw FakeHapticError.expected
            }
            $0.updates.append(.init(intensity: intensity, sharpness: sharpness))
        }
    }

    func stop() {
        state.withLock {
            $0.stopCount += 1
            $0.isPlaying = false
        }
    }
}

private final class MotionProbe: GCMotion {
    var reads = 0
    override var rotationRate: GCRotationRate {
        reads += 1
        return GCRotationRate(x: 1, y: 2, z: 3)
    }
}

final class DirectGamepadBridgeTests: XCTestCase {
    private func connectedTransport(onInput: ((Data) -> Void)? = nil) throws -> UdpTransport {
        let queue = DispatchQueue(label: "test.gamepad.listener")
        let listener = try NWListener(using: .udp, on: .any)
        addTeardownBlock { listener.cancel() }
        let ready = expectation(description: "gamepad listener ready")
        listener.stateUpdateHandler = { state in
            if case .ready = state { ready.fulfill() }
        }
        listener.newConnectionHandler = { connection in
            connection.start(queue: queue)
            var remaining = onInput == nil ? 0 : 2
            func receive() {
                connection.receiveMessage { data, _, _, _ in
                    guard let data, let (header, body) = UdpWire.decode(data) else { return }
                    if header.kind == .hello {
                        let ack = UdpWire.encode(kind: .helloAck, token: header.token)
                        connection.send(content: ack, completion: .idempotent)
                    } else if header.kind == .input {
                        onInput?(body)
                        remaining -= 1
                    }
                    if remaining > 0 { receive() }
                }
            }
            receive()
        }
        listener.start(queue: queue)
        wait(for: [ready], timeout: 3)
        let port = Int(try XCTUnwrap(listener.port?.rawValue))
        let transport = try XCTUnwrap(UdpTransport(host: "127.0.0.1", port: port, tokenHex: "0102030405060708"))
        let connected = expectation(description: "gamepad UDP connected")
        transport.onConnected = { connected.fulfill() }
        transport.start()
        wait(for: [connected], timeout: 3)
        return transport
    }

    @MainActor
    func testReleaseAndMotionReachUdpWhileMainThreadIsBlocked() throws {
        let packets = OSAllocatedUnfairLock(initialState: [Data]())
        let received = DispatchSemaphore(value: 0)
        let udp = try connectedTransport { data in
            packets.withLock { $0.append(data) }
            received.signal()
        }
        defer { udp.stop() }
        let slot = DirectUdpTransportSlot()
        slot.set(udp, gamepadAllowed: true, gamepadExtended: true)
        let bridge = DirectGamepadBridge(udpSlot: slot, scheduleRepeat: { _, _ in })
        let controller = GCController.withExtendedGamepad()
        let button = try XCTUnwrap(controller.extendedGamepad?.buttonA)
        button.setValue(1)
        bridge.setControllers([nil, nil, controller, nil])
        bridge.setActive(true)
        bridge.setSensorRate(slot: 2, sensor: .gyro, rateHz: 250)
        XCTAssertEqual(bridge.handlePadChanged(now: 0), .fallbackToMain)
        let baseline = try XCTUnwrap(bridge.reserveMainSend(now: 0).send)
        XCTAssertFalse(baseline.sparse)
        button.setValue(0)
        let start = DispatchTime.now().uptimeNanoseconds
        bridge.queue.async(execute: DispatchWorkItem {
            XCTAssertFalse(Thread.isMainThread)
            XCTAssertEqual(bridge.handlePadChanged(now: 1), .directSentNeedsMainSync)
            bridge.handleMotion(slot: 2, controller: controller, motion: MotionProbe(), now: 1)
        })
        XCTAssertEqual(received.wait(timeout: .now() + 3), .success)
        XCTAssertEqual(received.wait(timeout: .now() + 3), .success)
        print("Off-main release and gyro arrival in us", (DispatchTime.now().uptimeNanoseconds - start) / 1000)
        let payloads = packets.withLock { $0 }
        XCTAssertTrue(payloads.contains(Data([12, baseline.sequence &+ 1, 4, 0])))
        let motion = try XCTUnwrap(GamepadExtendedWire.encodeInput(.motion(
            slot: 2, sensor: .gyro, timestampUs: 1_000_000, x: 1, y: 2, z: 3
        )))
        XCTAssertTrue(payloads.contains(motion))
        XCTAssertEqual(bridge.handlePadChanged(now: 2), .ignored)
        XCTAssertEqual(bridge.reserveMainSend(now: 2).send?.sparse, false)
    }

    @MainActor
    func testRepeatReachesUdpWhileMainThreadIsBlocked() throws {
        let packets = OSAllocatedUnfairLock(initialState: [Data]())
        let received = DispatchSemaphore(value: 0)
        let udp = try connectedTransport { data in
            packets.withLock { $0.append(data) }
            received.signal()
        }
        defer { udp.stop() }
        let slot = DirectUdpTransportSlot()
        slot.set(udp, gamepadAllowed: true)
        let bridge = DirectGamepadBridge(udpSlot: slot)
        bridge.setControllers([GCController.withExtendedGamepad(), nil, nil, nil])
        bridge.setActive(true)
        defer { bridge.setActive(false) }
        // The baseline is only reserved, so the first packet must be the repeat.
        let baseline = try XCTUnwrap(bridge.reserveMainSend().send)
        XCTAssertEqual(received.wait(timeout: .now() + 3), .success)
        XCTAssertEqual(packets.withLock { $0.first }, Data([12, baseline.sequence &+ 1, 1, 0]))
    }

    func testChangeAfterBaselineExpiresStaysOnUdpAndBaselineRefreshIsBounded() throws {
        let slot = DirectUdpTransportSlot()
        let udp = try connectedTransport()
        defer { udp.stop() }
        slot.set(udp, gamepadAllowed: true)
        let controller = GCController.withExtendedGamepad()
        let button = try XCTUnwrap(controller.extendedGamepad?.buttonA)
        let bridge = DirectGamepadBridge(udpSlot: slot, scheduleRepeat: { _, _ in })
        bridge.setControllers([controller, nil, nil, nil])
        bridge.setActive(true)
        XCTAssertEqual(bridge.reserveMainSend(now: 0).send?.sparse, false)

        // The main thread has not refreshed the baseline for ten seconds.
        button.setValue(1)
        XCTAssertEqual(bridge.handlePadChanged(now: 10), .directSentNeedsMainSync)
        XCTAssertEqual(bridge.reserveMainSend(now: 10, force: true).send?.sparse, false)

        // The main tick sees a change first. It goes over UDP, then the baseline follows.
        button.setValue(0)
        XCTAssertEqual(bridge.reserveMainSend(now: 12.1, force: true).send?.sparse, true)
        XCTAssertEqual(bridge.reserveMainSend(now: 12.15, force: true).send?.sparse, false)

        // Changes on every tick cannot postpone the baseline forever.
        button.setValue(1)
        XCTAssertEqual(bridge.reserveMainSend(now: 14.2, force: true).send?.sparse, true)
        button.setValue(0)
        XCTAssertEqual(bridge.reserveMainSend(now: 14.45, force: true).send?.sparse, false)

        // A new host stream still needs a full report first.
        bridge.resetAll()
        button.setValue(1)
        XCTAssertEqual(bridge.handlePadChanged(now: 14.5), .fallbackToMain)
    }

    func testRepeatsRunOffMainWithOneWakeAndStopWhenInactive() throws {
        let slot = DirectUdpTransportSlot()
        let udp = try connectedTransport()
        defer { udp.stop() }
        slot.set(udp, gamepadAllowed: true)
        let controller = GCController.withExtendedGamepad()
        let button = try XCTUnwrap(controller.extendedGamepad?.buttonA)
        let delays = OSAllocatedUnfairLock(initialState: [TimeInterval]())
        let bridge = DirectGamepadBridge(udpSlot: slot, scheduleRepeat: { delay, _ in
            delays.withLock { $0.append(delay) }
        })
        func sequencesUsed(_ body: () -> Void) -> Int {
            let before = slot.reserveGamepadSequence()
            body()
            return Int(slot.reserveGamepadSequence() &- before) - 1
        }
        bridge.setControllers([controller, nil, nil, nil])
        bridge.setActive(true)
        _ = bridge.reserveMainSend(now: 100)
        XCTAssertEqual(delays.withLock { $0.count }, 1)

        // A later change moves the pending repeat instead of adding a wake.
        button.setValue(1)
        _ = bridge.handlePadChanged(now: 100.004)
        XCTAssertEqual(delays.withLock { $0.count }, 1)
        XCTAssertEqual(sequencesUsed { bridge.repeatWake(id: 1, now: 100.005) }, 0)
        XCTAssertEqual(try XCTUnwrap(delays.withLock { $0.last }), 0.004, accuracy: 0.000001)
        XCTAssertEqual(sequencesUsed { bridge.repeatWake(id: 2, now: 100.0091) }, 1)
        XCTAssertEqual(try XCTUnwrap(delays.withLock { $0.last }), 0.0129, accuracy: 0.000001)
        XCTAssertEqual(sequencesUsed { bridge.repeatWake(id: 3, now: 100.0221) }, 1)
        XCTAssertEqual(delays.withLock { $0.count }, 3)

        // A wake left over from an inactive or replaced session sends nothing
        // and does not start a second chain.
        button.setValue(0)
        _ = bridge.handlePadChanged(now: 101)
        bridge.setActive(false)
        bridge.setActive(true)
        _ = bridge.reserveMainSend(now: 101.001)
        XCTAssertEqual(delays.withLock { $0.count }, 4)
        bridge.setActive(false)
        XCTAssertEqual(sequencesUsed { bridge.repeatWake(id: 4, now: 101.02) }, 0)
        XCTAssertEqual(delays.withLock { $0.count }, 4)
    }

    func testAChangeBetweenRepeatsStillGetsItsFastRepeat() throws {
        let slot = DirectUdpTransportSlot()
        let udp = try connectedTransport()
        defer { udp.stop() }
        slot.set(udp, gamepadAllowed: true)
        let controller = GCController.withExtendedGamepad()
        let button = try XCTUnwrap(controller.extendedGamepad?.buttonA)
        let delays = OSAllocatedUnfairLock(initialState: [TimeInterval]())
        let bridge = DirectGamepadBridge(udpSlot: slot, scheduleRepeat: { delay, _ in
            delays.withLock { $0.append(delay) }
        })
        func sequencesUsed(_ body: () -> Void) -> Int {
            let before = slot.reserveGamepadSequence()
            body()
            return Int(slot.reserveGamepadSequence() &- before) - 1
        }
        bridge.setControllers([controller, nil, nil, nil])
        bridge.setActive(true)
        _ = bridge.reserveMainSend(now: 100)
        XCTAssertEqual(sequencesUsed { bridge.repeatWake(id: 1, now: 100.005) }, 1)
        XCTAssertEqual(try XCTUnwrap(delays.withLock { $0.last }), 0.013, accuracy: 0.000001)

        // A second change lands while the 18 ms repeat of the first is scheduled.
        button.setValue(1)
        _ = bridge.handlePadChanged(now: 100.0051)
        XCTAssertEqual(delays.withLock { $0.count }, 3)
        XCTAssertEqual(try XCTUnwrap(delays.withLock { $0.last }), 0.005, accuracy: 0.000001)
        XCTAssertEqual(sequencesUsed { bridge.repeatWake(id: 3, now: 100.0102) }, 1)
        XCTAssertEqual(delays.withLock { $0.count }, 4)
        // The replaced wake neither sends nor starts a second chain.
        XCTAssertEqual(sequencesUsed { bridge.repeatWake(id: 2, now: 100.018) }, 0)
        XCTAssertEqual(delays.withLock { $0.count }, 4)
        XCTAssertEqual(sequencesUsed { bridge.repeatWake(id: 4, now: 100.0232) }, 1)
        XCTAssertEqual(delays.withLock { $0.count }, 4)
    }

    func testMotionPacerKeepsJitteredSamplesWithinTheRequestedRate() {
        func sent(callbackHz: Double, jitter: Double, rateHz: UInt16 = 100) -> [Double] {
            var pacer = MotionPacer()
            pacer.setRate(rateHz)
            return (0..<Int(callbackHz * 10)).compactMap { i in
                let now = 50 + Double(i) / callbackHz + (i.isMultiple(of: 2) ? jitter : -jitter)
                guard pacer.isDue(at: now) else { return nil }
                pacer.sent(at: now)
                return now
            }
        }
        // Timing from the last send kept only half of the first two streams.
        for (hz, jitter) in [(100.0, 0.0002), (101.0, 0.0), (250.0, 0.0003), (500.0, 0.0)] {
            let times = sent(callbackHz: hz, jitter: jitter)
            XCTAssertGreaterThanOrEqual(times.count, 985, "\(hz) Hz")
            XCTAssertLessThanOrEqual(times.count, 1002, "\(hz) Hz")
        }

        // A stall earns one catch-up sample, not a burst.
        var pacer = MotionPacer()
        XCTAssertFalse(pacer.isDue(at: 0))
        pacer.setRate(100)
        pacer.sent(at: 0)
        pacer.sent(at: 5)
        XCTAssertTrue(pacer.isDue(at: 5.001))
        pacer.sent(at: 5.001)
        XCTAssertFalse(pacer.isDue(at: 5.002))
        pacer.setRate(100)
        XCTAssertFalse(pacer.isDue(at: 5.002))
        pacer.setRate(0)
        XCTAssertFalse(pacer.isDue(at: 9))
    }

    func testReplacedControllerWaitsForNewMotionRequest() throws {
        let slot = DirectUdpTransportSlot()
        let udp = try connectedTransport()
        defer { udp.stop() }
        slot.set(udp, gamepadAllowed: true, gamepadExtended: true)
        let bridge = DirectGamepadBridge(udpSlot: slot)
        let first = GCController.withExtendedGamepad()
        let second = GCController.withExtendedGamepad()
        bridge.setControllers([first, nil, nil, nil])
        bridge.setActive(true)
        bridge.setSensorRate(slot: 0, sensor: .gyro, rateHz: 250)
        let motion = MotionProbe()
        bridge.handleMotion(slot: 0, controller: first, motion: motion, now: 1)
        XCTAssertEqual(motion.reads, 1)
        bridge.setControllers([second, nil, nil, nil])
        bridge.handleMotion(slot: 0, controller: second, motion: motion, now: 2)
        bridge.setSensorRate(slot: 0, sensor: .gyro, rateHz: 250)
        bridge.handleMotion(slot: 0, controller: first, motion: motion, now: 3)
        XCTAssertEqual(motion.reads, 1)
    }

    func testRetryEmptyAfterSendFailure() throws {
        let bridge = DirectGamepadBridge(udpSlot: DirectUdpTransportSlot())
        bridge.setActive(true)
        XCTAssertEqual(bridge.reserveMainSend(now: 1, force: true).send?.message.pads, [])
        bridge.clearBaseline()
        XCTAssertEqual(bridge.reserveMainSend(now: 1.05, force: true).send?.message.pads, [])
        XCTAssertNil(bridge.reserveMainSend(now: 1.10, force: true).send)
    }

    func testBridgeUsesDedicatedUserInteractiveQueueAndGatesInactive() {
        let slot = DirectUdpTransportSlot()
        let bridge = DirectGamepadBridge(udpSlot: slot)
        XCTAssertEqual(bridge.queue.qos, .userInteractive)
        XCTAssertEqual(bridge.handlePadChanged(now: 10), .ignored)

        bridge.setActive(true)
        // Without any controller or full baseline, falls back to MainActor send.
        XCTAssertEqual(bridge.handlePadChanged(now: 10), .fallbackToMain)
    }

    func testDirectUdpSlotSharesGamepadSequenceAndGatesReadiness() {
        let slot = DirectUdpTransportSlot()
        XCTAssertEqual(slot.reserveGamepadSequence(), 0)
        XCTAssertEqual(slot.reserveGamepadSequence(), 1)
        slot.resetGamepadSequence()

        let report = GamepadMessage(pads: [[0, 0x1000, 0, 0, 0, 0, 0, 0]])
        // No active UDP transport -> returns false and does not advance sequence.
        XCTAssertFalse(slot.sendSparseGamepad(report))
        XCTAssertEqual(slot.reserveGamepadSequence(), 0)
        XCTAssertFalse(slot.sendGamepadMotion(slot: 0, sensor: .gyro, timestampUs: 100, x: 1, y: 2, z: 3))
    }

    func testAtomicSequenceReservationPreventsMainAndDirectQueueCollisions() throws {
        let slot = DirectUdpTransportSlot()
        let udp = try connectedTransport()
        defer { udp.stop() }
        slot.set(udp, gamepadAllowed: true, gamepadExtended: true)

        let neutral = GamepadMessage(pads: [[0, 0, 0, 0, 0, 0, 0, 0]])
        var collisions = 0
        for _ in 0..<256 {
            let mainSeq = slot.reserveGamepadSequence()
            XCTAssertTrue(slot.sendSparseGamepad(neutral))
            let nextMainSeq = slot.reserveGamepadSequence()
            let directSeq = nextMainSeq &- 1
            if directSeq == mainSeq {
                collisions += 1
            }
            XCTAssertEqual(directSeq, mainSeq &+ 1)
        }
        XCTAssertEqual(collisions, 0)
    }

    func testMainKeepaliveAndDirectReleasePreserveSampleOrderAndLastSent() throws {
        let slot = DirectUdpTransportSlot()
        let udp = try connectedTransport()
        defer { udp.stop() }
        slot.set(udp, gamepadAllowed: true, gamepadExtended: true)

        let controller = GCController.withExtendedGamepad()
        let pad = try XCTUnwrap(controller.extendedGamepad)
        // A timed repeat would take a sequence between the sends checked below.
        let bridge = DirectGamepadBridge(udpSlot: slot, scheduleRepeat: { _, _ in })
        bridge.setControllers([controller, nil, nil, nil])
        bridge.setActive(true)

        for i in 0..<256 {
            let t = TimeInterval(i) * 0.1
            // 1. Press A and establish full baseline via reserveMainSend.
            pad.buttonA.setValue(1)
            let baseline = bridge.reserveMainSend(now: t, force: true)
            let baseSend = try XCTUnwrap(baseline.send)
            XCTAssertEqual(baseSend.message.pads.first?[1], 0x1000)

            // 2. Release A and send directly on bridge queue, then fire main keepalive.
            pad.buttonA.setValue(0)
            let directOutcome = bridge.queue.sync { bridge.handlePadChanged(now: t + 0.05) }
            XCTAssertTrue(directOutcome == .directSentNeedsMainSync || directOutcome == .directSentAlreadyPending)

            let keepalive = bridge.reserveMainSend(now: t + 0.05, force: true)
            let keepSend = try XCTUnwrap(keepalive.send)
            // Keepalive must sample the released state (0), never the stale pressed state (0x1000),
            // and receive the strictly newer sequence number.
            XCTAssertEqual(keepSend.message.pads.first?[1], 0)
            XCTAssertEqual(keepSend.sequence, baseSend.sequence &+ 2)
            XCTAssertEqual(bridge.drainMainNotification()?.pads.first?[1], 0)
        }
    }
}
