import CoreHaptics
import GameController
import UIKit
import os

struct RepeatAnchorPolicy: Equatable {
    static let delay: TimeInterval = 0.005
    private var finalRepeat: TimeInterval?

    private(set) var fireAt: TimeInterval?

    mutating func stateChanged(at now: TimeInterval) -> TimeInterval {
        let fireAt = now + Self.delay
        self.fireAt = fireAt
        finalRepeat = now + 0.018
        return fireAt
    }

    // Retain the original anchor for bursts that swallow the fast copy.
    mutating func fired(at now: TimeInterval) -> TimeInterval? {
        fireAt = finalRepeat.flatMap { $0 > now ? $0 : nil }
        finalRepeat = nil
        return fireAt
    }

    mutating func cancel() {
        fireAt = nil
        finalRepeat = nil
    }
}

/// Paces motion samples to the rate the host asked for. Due times advance by
/// whole periods, so a callback that lands slightly early or late does not
/// discard the next sample. One late sample is the most it can catch up.
struct MotionPacer: Equatable {
    private(set) var rateHz: UInt16 = 0
    private var nextAt: TimeInterval?

    mutating func setRate(_ rateHz: UInt16) {
        if rateHz != self.rateHz { nextAt = nil }
        self.rateHz = rateHz
    }

    func isDue(at now: TimeInterval) -> Bool {
        rateHz > 0 && nextAt.map { now >= $0 } ?? true
    }

    mutating func sent(at now: TimeInterval) {
        guard rateHz > 0 else { return }
        nextAt = max((nextAt ?? now) + 1 / TimeInterval(rateHz), now)
    }
}

enum GamepadCapabilities {
    static let rumble: UInt16 = 0x0001
    static let triggerRumble: UInt16 = 0x0002
    static let touchpad: UInt16 = 0x0004
    static let gyro: UInt16 = 0x0008
    static let accel: UInt16 = 0x0010
    static let rgbLed: UInt16 = 0x0020
    static let battery: UInt16 = 0x0040
    static let adaptiveTriggers: UInt16 = 0x0080
    static let hdHaptics: UInt16 = 0x0100

    static func make(rumble: Bool = false, triggerRumble: Bool = false, touchpad: Bool = false,
                     gyro: Bool = false, accel: Bool = false, rgbLed: Bool = false,
                     battery: Bool = false, adaptiveTriggers: Bool = false,
                     hdHaptics: Bool = false) -> UInt16 {
        var bits: UInt16 = 0
        if rumble { bits |= Self.rumble }
        if triggerRumble { bits |= Self.triggerRumble }
        if touchpad { bits |= Self.touchpad }
        if gyro { bits |= Self.gyro }
        if accel { bits |= Self.accel }
        if rgbLed { bits |= Self.rgbLed }
        if battery { bits |= Self.battery }
        if adaptiveTriggers { bits |= Self.adaptiveTriggers }
        if hdHaptics { bits |= Self.hdHaptics }
        return bits
    }

    static func names(_ bits: UInt16) -> [String] {
        [
            (Self.rumble, "Rumble"), (Self.triggerRumble, "Trigger rumble"),
            (Self.touchpad, "Touchpad"), (Self.gyro, "Gyro"), (Self.accel, "Accelerometer"),
            (Self.rgbLed, "LED"), (Self.battery, "Battery"), (Self.adaptiveTriggers, "Adaptive triggers"),
            (Self.hdHaptics, "HD haptics"),
        ].compactMap { bits & $0.0 != 0 ? $0.1 : nil }
    }
}

enum DualSenseAdaptiveTriggerCommand: Equatable {
    case off
    case feedback(startPosition: Float, resistiveStrength: Float)
    case weapon(startPosition: Float, endPosition: Float, resistiveStrength: Float)
    case vibration(startPosition: Float, amplitude: Float, frequency: Float)

    static func parse(block: [UInt8]) -> DualSenseAdaptiveTriggerCommand {
        guard !block.isEmpty else { return .off }
        let mode = block[0]
        func b(_ index: Int) -> UInt8 { index < block.count ? block[index] : 0 }
        func pos(_ raw: UInt8) -> Float { min(1, max(0, Float(raw) / 255)) }
        func strength(_ raw: UInt8) -> Float { min(1, max(0, Float(raw) / 255)) }
        switch mode {
        case 0x00, 0x05:
            return .off
        case 0x01:
            return .feedback(startPosition: pos(b(1)), resistiveStrength: strength(b(2)))
        case 0x02:
            let start = pos(b(1))
            let end = max(start, pos(b(2)))
            return .weapon(startPosition: start, endPosition: end, resistiveStrength: strength(b(3)))
        case 0x06:
            let freq = min(1, max(0, Float(b(1)) / 255))
            return .vibration(startPosition: pos(b(3)), amplitude: strength(b(2)), frequency: freq)
        case 0x21:
            // Extended 10-zone feedback: derive start zone + peak strength.
            let zones = UInt16(b(1)) | (UInt16(b(2)) << 8)
            var firstZone = 0
            for z in 0..<10 {
                if (zones & (1 << z)) != 0 { firstZone = z; break }
            }
            let peak = max(b(3), b(4), b(5), b(6))
            return .feedback(startPosition: Float(firstZone) / 9.0, resistiveStrength: min(1, Float(peak & 0x07) / 7.0))
        case 0x26:
            let freq = min(1, max(0, Float(b(9)) / 255))
            let peak = max(b(3), b(4), b(5), b(6))
            return .vibration(startPosition: 0.0, amplitude: min(1, Float(peak & 0x07) / 7.0), frequency: freq)
        default:
            return .off
        }
    }
}

struct GamepadHapticsStereoEnvelope: Equatable {
    let leftIntensity: Float
    let rightIntensity: Float
    let leftSharpness: Float
    let rightSharpness: Float

    /// Synthesizes per-handle CoreHaptics intensity (RMS) and sharpness
    /// (normalized first-difference energy) from a `GamepadHapticsFrame`.
    static func analyze(_ frame: GamepadHapticsFrame) -> GamepadHapticsStereoEnvelope? {
        guard !frame.isSpeakerAudio else { return nil }
        var leftSq: Float = 0
        var rightSq: Float = 0
        var leftDiff: Float = 0
        var rightDiff: Float = 0
        var prevL: Float = 0
        var prevR: Float = 0
        var count = 0

        frame.samples.withUnsafeBytes { raw in
            let bytes = raw.bindMemory(to: UInt8.self)
            let total = bytes.count
            if frame.isPcm16Le {
                var i = 0
                while i + 3 < total {
                    let lRaw = Int16(bitPattern: UInt16(bytes[i]) | (UInt16(bytes[i + 1]) << 8))
                    let rRaw = Int16(bitPattern: UInt16(bytes[i + 2]) | (UInt16(bytes[i + 3]) << 8))
                    let l = Float(lRaw) / 32768.0
                    let r = Float(rRaw) / 32768.0
                    leftSq += l * l
                    rightSq += r * r
                    if count > 0 {
                        leftDiff += abs(l - prevL)
                        rightDiff += abs(r - prevR)
                    }
                    prevL = l; prevR = r; count += 1; i += 4
                }
            } else {
                var i = 0
                while i + 1 < total {
                    let l = Float(Int8(bitPattern: bytes[i])) / 128.0
                    let r = Float(Int8(bitPattern: bytes[i + 1])) / 128.0
                    leftSq += l * l
                    rightSq += r * r
                    if count > 0 {
                        leftDiff += abs(l - prevL)
                        rightDiff += abs(r - prevR)
                    }
                    prevL = l; prevR = r; count += 1; i += 2
                }
            }
        }
        guard count > 0 else { return nil }
        let n = Float(count)
        let leftRms = sqrt(leftSq / n)
        let rightRms = sqrt(rightSq / n)
        let leftInt = min(1, leftRms * 1.414)
        let rightInt = min(1, rightRms * 1.414)
        let leftSharp = leftRms > 0.01 ? min(1, (leftDiff / n) / (leftRms * 2.0)) : 0
        let rightSharp = rightRms > 0.01 ? min(1, (rightDiff / n) / (rightRms * 2.0)) : 0
        return GamepadHapticsStereoEnvelope(
            leftIntensity: leftInt,
            rightIntensity: rightInt,
            leftSharpness: leftSharp,
            rightSharpness: rightSharp
        )
    }
}

struct GamepadTouchMapper {
    static func coordinate(_ value: Float) -> UInt16 {
        guard value.isFinite else { return 0 }
        let normalized = (min(1, max(-1, value)) + 1) / 2
        return UInt16((normalized * 65535).rounded())
    }

    static func contact(x: Float, y: Float) -> (x: UInt16, y: UInt16)? {
        // Apple's Sony touchpad inputs expose positions but no explicit finger
        // state. A released finger returns to exact zero; keep the protocol
        // state machine isolated here if Apple exposes a better signal later.
        guard x != 0 || y != 0 else { return nil }
        // DS4 touch coordinates use zero at the top edge, while Apple's
        // positive Y direction is upward. Invert only the vertical axis.
        return (coordinate(x), coordinate(-y))
    }
}

struct GamepadRumblePlan: Equatable {
    let intensity: Float
    let lowIntensity: Float
    let highIntensity: Float
    let sharpness: Float
    let stopAfter: TimeInterval

    init(lowFrequency: UInt16, highFrequency: UInt16, durationMs: UInt16) {
        lowIntensity = Float(lowFrequency) / 65535
        highIntensity = Float(highFrequency) / 65535
        intensity = max(lowIntensity, highIntensity)
        sharpness = Float(highFrequency) / 65535
        stopAfter = durationMs == 0 ? 0.75 : TimeInterval(durationMs) / 1000 + 0.1
    }
}

struct GamepadStatus: Identifiable, Equatable {
    let id: Int
    let slot: Int
    let name: String
    let recognition: String
    let hostDevice: String
    let batteryPercent: Int?
    let batteryState: String
    let capabilities: [String]
    let emulation: GamepadEmulation

    var batteryLabel: String {
        guard let batteryPercent else { return "Battery unknown" }
        return batteryState.isEmpty ? "\(batteryPercent)%" : "\(batteryPercent)% · \(batteryState)"
    }
}

private struct TouchContact: Equatable {
    let x: UInt16
    let y: UInt16
}

private struct ArrivalSignature: Equatable {
    let kind: GamepadControllerKind
    let emulation: GamepadEmulation
    let capabilities: UInt16
}

private struct BatteryKey: Equatable {
    let state: GamepadBatteryState
    let percent: UInt8
}

private struct SlotRuntime {
    var touches: [TouchContact?] = [nil, nil]
    var arrival: ArrivalSignature?
    var batteryKey: BatteryKey?
    var rumbleDeadline: TimeInterval?
    var triggerRumbleDeadline: TimeInterval?
}

protocol HapticPlayerControlling: AnyObject, Sendable {
    func start() throws
    func send(intensity: Float, sharpness: Float) throws
    func stop()
}

protocol HapticEngineControlling: AnyObject, Sendable {
    func setHandlers(stopped: @escaping @Sendable () -> Void, reset: @escaping @Sendable () -> Void)
    func start() throws
    func makePlayer() throws -> any HapticPlayerControlling
    func stop()
}

// Core Haptics supports calls from any thread. The wrappers keep their references
// immutable so lane deinitialization can also stop playback off the main actor.
private final class CoreHapticPlayer: HapticPlayerControlling, @unchecked Sendable {
    private let player: any CHHapticAdvancedPatternPlayer

    init(_ player: any CHHapticAdvancedPatternPlayer) {
        self.player = player
    }

    func start() throws {
        try player.start(atTime: CHHapticTimeImmediate)
    }

    func send(intensity: Float, sharpness: Float) throws {
        try player.sendParameters([
            CHHapticDynamicParameter(parameterID: .hapticIntensityControl, value: intensity, relativeTime: 0),
            CHHapticDynamicParameter(parameterID: .hapticSharpnessControl, value: sharpness, relativeTime: 0),
        ], atTime: CHHapticTimeImmediate)
    }

    func stop() {
        try? player.stop(atTime: CHHapticTimeImmediate)
    }
}

private final class CoreHapticEngine: HapticEngineControlling, @unchecked Sendable {
    private let engine: CHHapticEngine

    init(_ engine: CHHapticEngine) {
        self.engine = engine
        engine.isAutoShutdownEnabled = false
    }

    func setHandlers(stopped: @escaping @Sendable () -> Void, reset: @escaping @Sendable () -> Void) {
        engine.stoppedHandler = { reason in
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "haptics", event: "haptics.engine_stopped", fields: [
                    "reason": reason.rawValue,
                ])
            }
            stopped()
        }
        engine.resetHandler = reset
    }

    func start() throws {
        try engine.start()
    }

    func makePlayer() throws -> any HapticPlayerControlling {
        let event = CHHapticEvent(eventType: .hapticContinuous, parameters: [
            CHHapticEventParameter(parameterID: .hapticIntensity, value: 1),
            CHHapticEventParameter(parameterID: .hapticSharpness, value: 0),
        ], relativeTime: 0, duration: TimeInterval(GCHapticDurationInfinite))
        let pattern = try CHHapticPattern(events: [event], parameters: [])
        return CoreHapticPlayer(try engine.makeAdvancedPlayer(with: pattern))
    }

    func stop() {
        engine.stop(completionHandler: nil)
    }
}

@MainActor
final class HapticLane {
    /// Creating and starting an engine is slow, and rumble can change 100 times a second.
    static let retryInterval: TimeInterval = 0.25

    private let makeEngine: () -> (any HapticEngineControlling)?
    private let scheduleCleanup: @Sendable (@escaping @MainActor @Sendable () -> Void) -> Void
    private let clock: () -> TimeInterval
    private var engine: (any HapticEngineControlling)?
    private var retryAt: TimeInterval = 0
    private var player: (any HapticPlayerControlling)?
    private let invalidations = OSAllocatedUnfairLock(initialState: UInt64(0))
    private var handledGeneration: UInt64 = 0
    private var needsStart = true

    convenience init?(controller: GCController, locality: GCHapticsLocality) {
        guard controller.haptics != nil else { return nil }
        self.init(makeEngine: { [weak controller] in
            controller?.haptics?.createEngine(withLocality: locality).map(CoreHapticEngine.init)
        })
    }

    init(makeEngine: @escaping () -> (any HapticEngineControlling)?,
         clock: @escaping () -> TimeInterval = { ProcessInfo.processInfo.systemUptime },
         scheduleCleanup: @escaping @Sendable (@escaping @MainActor @Sendable () -> Void) -> Void = { cleanup in
             Task { @MainActor in cleanup() }
         }) {
        self.makeEngine = makeEngine
        self.clock = clock
        self.scheduleCleanup = scheduleCleanup
        _ = ensureEngineRunning()
    }

    deinit {
        player?.stop()
        engine?.stop()
    }

    private func newEngine() -> (any HapticEngineControlling)? {
        guard let engine = makeEngine() else { return nil }
        let invalidate: @Sendable () -> Void = { [weak self, invalidations, scheduleCleanup] in
            // Record the callback before returning to Core Haptics. Feedback may
            // arrive on the main actor before the queued cleanup gets to run.
            let generation = invalidations.withLock { generation in
                generation += 1
                return generation
            }
            scheduleCleanup { [weak self] in
                self?.handleInvalidation(generation)
            }
        }
        engine.setHandlers(stopped: invalidate, reset: invalidate)
        return engine
    }

    /// iOS can refuse to start an engine again after it stopped it, so the next
    /// start always gets a new one.
    private func discardEngine() {
        stop()
        needsStart = true
        engine?.setHandlers(stopped: {}, reset: {})
        engine?.stop()
        engine = nil
    }

    private func handleInvalidation(_ generation: UInt64) {
        guard generation > handledGeneration else { return }
        handledGeneration = generation
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "haptics", event: "haptics.engine_invalidated", fields: [
                "generation": generation,
            ])
        }
        discardEngine()
    }

    private func ensureEngineRunning() -> Bool {
        // Consume pending callbacks before reusing a player or restarting. A
        // delayed cleanup for this generation must leave its replacement alone.
        handleInvalidation(invalidations.withLock { $0 })
        guard needsStart else { return true }
        guard clock() >= retryAt else { return false }
        retryAt = clock() + Self.retryInterval
        discardEngine()
        do {
            engine = newEngine()
            guard let engine else { throw CHHapticError(.notSupported) }
            try engine.start()
            needsStart = false
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "haptics", event: "haptics.engine_start", fields: [
                    "ok": true,
                ])
            }
            return true
        } catch {
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "haptics", event: "haptics.engine_start", fields: [
                    "ok": false,
                    "error": error.localizedDescription,
                ])
            }
            discardEngine()
            return false
        }
    }

    func update(intensity: Float, sharpness: Float) {
        guard intensity > 0 else {
            stop()
            return
        }
        guard ensureEngineRunning(), let engine else { return }
        do {
            if player == nil {
                let nextPlayer = try engine.makePlayer()
                // Keep the reference before start, which can partially succeed
                // and then throw. The catch must attempt to stop that player.
                player = nextPlayer
                try nextPlayer.start()
            }
            try player?.send(intensity: intensity, sharpness: sharpness)
        } catch {
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "haptics", event: "haptics.player_error", fields: [
                    "error": error.localizedDescription,
                ])
            }
            discardEngine()
        }
    }

    func stop() {
        player?.stop()
        player = nil
    }
}

/// Off-MainActor bridge for 250–500 Hz `GCController` stick/button/trigger and
/// DualSense/DualShock IMU callbacks. Dispatches sparse gamepad reports and
/// motion packets straight over `DirectUdpTransportSlot` from a dedicated
/// `.userInteractive` queue so Metal `nextDrawable()` / UIKit main-thread
/// stalls never delay controller input.
final class DirectGamepadBridge: @unchecked Sendable {
    private struct MotionState {
        var gyro = MotionPacer()
        var accel = MotionPacer()
    }

    private struct State {
        var active = false
        var controllers: [GCController?] = Array(repeating: nil, count: 4)
        var lastSent: GamepadMessage?
        var fullAt: TimeInterval?
        var motion = Array(repeating: MotionState(), count: 4)
        var mainNotifyPending = false
        var repeats = RepeatAnchorPolicy()
        var repeatWakeAt: TimeInterval?
        var repeatWakeID = 0

        /// Forgets everything sent to the current host. A scheduled wake cannot
        /// be recalled, so keep track of it or a second chain of wakes would start.
        mutating func reset() {
            self = State(active: active, controllers: controllers,
                         repeatWakeAt: repeatWakeAt, repeatWakeID: repeatWakeID)
        }
    }

    typealias Schedule = @Sendable (_ delay: TimeInterval, _ fire: @escaping @Sendable () -> Void) -> Void

    let queue = DispatchQueue(label: "nanoctl.gamepad.input", qos: .userInteractive)
    private let udpSlot: DirectUdpTransportSlot
    private let scheduleRepeat: Schedule?
    private let lock = OSAllocatedUnfairLock(initialState: State())

    init(udpSlot: DirectUdpTransportSlot, scheduleRepeat: Schedule? = nil) {
        self.udpSlot = udpSlot
        self.scheduleRepeat = scheduleRepeat
    }

    func setActive(_ active: Bool) {
        lock.withLock { state in
            state.active = active
            if !active { state.reset() }
        }
    }

    func setControllers(_ controllers: [GCController?]) {
        lock.withLock { state in
            for slot in state.controllers.indices where state.controllers[slot] !== controllers[slot] {
                state.motion[slot] = MotionState()
            }
            state.controllers = controllers
            state.lastSent = nil
            state.fullAt = nil
            state.repeats.cancel()
        }
    }

    func resetAll() {
        lock.withLock { $0.reset() }
    }

    @discardableResult
    func setSensorRate(slot: Int, sensor: GamepadSensor, rateHz: UInt16) -> Bool {
        lock.withLock { state in
            guard state.motion.indices.contains(slot) else { return false }
            switch sensor {
            case .gyro: state.motion[slot].gyro.setRate(rateHz)
            case .accel: state.motion[slot].accel.setRate(rateHz)
            }
            return state.motion[slot].gyro.rateHz > 0 || state.motion[slot].accel.rateHz > 0
        }
    }

    func clearBaseline() {
        lock.withLock {
            $0.fullAt = nil
            $0.lastSent = nil
        }
    }

    struct ReservedMainSend {
        let message: GamepadMessage
        let sequence: UInt8
        let sparse: Bool
    }

    /// Atomically samples the attached controllers, reserves the next monotonic
    /// sequence number, and commits `lastSent`/`fullAt` under the same lock used
    /// by `handlePadChanged`, guaranteeing sample order matches sequence order.
    func reserveMainSend(now: TimeInterval = ProcessInfo.processInfo.systemUptime,
                         force: Bool = false) -> (send: ReservedMainSend?, hasPads: Bool) {
        lock.withLock { state in
            guard state.active else { return (nil, false) }
            let message = Self.buildMessage(controllers: state.controllers).message
            if message.pads.isEmpty {
                guard state.lastSent == nil else { return (nil, false) }
                let seq = udpSlot.reserveGamepadSequence()
                state.lastSent = message
                state.fullAt = now
                return (ReservedMainSend(message: message, sequence: seq, sparse: false), false)
            }
            let changed = message != state.lastSent
            // Full reports use the reliable channel, which can stall behind lost
            // data. Send a new change over UDP and let the next tick refresh the
            // baseline, but never put that off for long.
            let needsFull = state.fullAt.map { now - $0 >= (changed ? 2.25 : 2) } ?? true
            guard changed || needsFull || force else { return (nil, true) }
            let seq = udpSlot.reserveGamepadSequence()
            state.lastSent = message
            if needsFull { state.fullAt = now }
            if changed { startRepeats(&state, changedAt: now) }
            return (ReservedMainSend(message: message, sequence: seq, sparse: !needsFull), true)
        }
    }

    func drainMainNotification() -> GamepadMessage? {
        lock.withLock { state in
            state.mainNotifyPending = false
            return state.lastSent
        }
    }

    private func startRepeats(_ state: inout State, changedAt now: TimeInterval) {
        _ = state.repeats.stateChanged(at: now)
        armRepeat(&state, now: now)
    }

    /// Keeps one wake in effect. A stick that moves on every report pushes the
    /// repeat back without queueing a timer for each report. A repeat that is due
    /// before the scheduled wake gets a new one, and the old one does nothing.
    private func armRepeat(_ state: inout State, now: TimeInterval) {
        guard let fireAt = state.repeats.fireAt else { return }
        if let wakeAt = state.repeatWakeAt, wakeAt <= fireAt { return }
        state.repeatWakeAt = fireAt
        state.repeatWakeID &+= 1
        let id = state.repeatWakeID
        let delay = max(0, fireAt - now)
        let fire: @Sendable () -> Void = { [weak self] in self?.repeatWake(id: id) }
        if let scheduleRepeat {
            scheduleRepeat(delay, fire)
        } else {
            queue.asyncAfter(deadline: .now() + delay, execute: fire)
        }
    }

    /// Repeats the current state after a change, in case UDP lost the change.
    /// Runs on `queue`, so a stalled main thread cannot leave a button held.
    func repeatWake(id: Int, now: TimeInterval = ProcessInfo.processInfo.systemUptime) {
        lock.withLock { state in
            guard id == state.repeatWakeID else { return }
            state.repeatWakeAt = nil
            guard state.active, let fireAt = state.repeats.fireAt else { return }
            defer { armRepeat(&state, now: now) }
            guard now >= fireAt else { return }
            _ = state.repeats.fired(at: now)
            // Without a baseline the host drops sparse reports. The main tick sends one.
            guard state.fullAt != nil else { return }
            let message = Self.buildMessage(controllers: state.controllers).message
            guard !message.pads.isEmpty else { return }
            let changed = message != state.lastSent
            guard udpSlot.sendSparseGamepad(message) else {
                state.fullAt = nil
                return
            }
            state.lastSent = message
            if changed { _ = state.repeats.stateChanged(at: now) }
        }
    }

    private static func report(
        _ pad: GCExtendedGamepad,
        slot: Int,
        leftTrigger: GCControllerButtonInput,
        rightTrigger: GCControllerButtonInput
    ) -> [Int] {
        var mask = 0
        if pad.buttonA.isPressed { mask |= 0x1000 }
        if pad.buttonB.isPressed { mask |= 0x2000 }
        if pad.buttonX.isPressed { mask |= 0x4000 }
        if pad.buttonY.isPressed { mask |= 0x8000 }
        if pad.leftShoulder.isPressed { mask |= 0x0100 }
        if pad.rightShoulder.isPressed { mask |= 0x0200 }
        if pad.buttonOptions?.isPressed == true { mask |= 0x0020 }
        if pad.buttonMenu.isPressed { mask |= 0x0010 }
        if pad.buttonHome?.isPressed == true { mask |= 0x0400 }
        if pad.leftThumbstickButton?.isPressed == true { mask |= 0x0040 }
        if pad.rightThumbstickButton?.isPressed == true { mask |= 0x0080 }
        let dpad = pad.dpad
        if dpad.up.isPressed { mask |= 0x0001 }
        if dpad.down.isPressed { mask |= 0x0002 }
        if dpad.left.isPressed { mask |= 0x0004 }
        if dpad.right.isPressed { mask |= 0x0008 }
        let leftStick = pad.leftThumbstick
        let rightStick = pad.rightThumbstick
        return [slot, mask, GamepadMessage.trigger(leftTrigger.value), GamepadMessage.trigger(rightTrigger.value),
                GamepadMessage.axis(leftStick.xAxis.value), GamepadMessage.axis(leftStick.yAxis.value),
                GamepadMessage.axis(rightStick.xAxis.value), GamepadMessage.axis(rightStick.yAxis.value)]
    }

    static func buildMessage(controllers: [GCController?]) -> (message: GamepadMessage, hasSony: Bool) {
        var pads: [[Int]] = []
        pads.reserveCapacity(1)
        var sony: [GamepadMessage.DualShock4] = []
        for (slot, controller) in controllers.enumerated() {
            guard let pad = controller?.extendedGamepad else { continue }
            let leftTrigger = pad.leftTrigger
            let rightTrigger = pad.rightTrigger
            pads.append(report(pad, slot: slot, leftTrigger: leftTrigger, rightTrigger: rightTrigger))
            if let dualSense = pad as? GCDualSenseGamepad {
                sony.append(.init(slot: slot, leftTriggerPressed: leftTrigger.isPressed,
                                  rightTriggerPressed: rightTrigger.isPressed,
                                  touchpadPressed: dualSense.touchpadButton.isPressed))
            } else if let dualShock = pad as? GCDualShockGamepad {
                sony.append(.init(slot: slot, leftTriggerPressed: leftTrigger.isPressed,
                                  rightTriggerPressed: rightTrigger.isPressed,
                                  touchpadPressed: dualShock.touchpadButton.isPressed))
            }
        }
        var message = GamepadMessage(pads: pads)
        if !sony.isEmpty { message.dualShock4 = sony }
        return (message, !sony.isEmpty)
    }

    /// Invoked on `queue` (`.userInteractive`) by `GCExtendedGamepad.valueChangedHandler`.
    /// Returns whether the caller should schedule a coalesced MainActor follow-up
    /// (`syncTouches`) or fall back to MainActor `send()`.
    enum PadDispatchOutcome: Equatable {
        case ignored
        case directSentNeedsMainSync
        case directSentAlreadyPending
        case fallbackToMain
    }

    func handlePadChanged(now: TimeInterval = ProcessInfo.processInfo.systemUptime) -> PadDispatchOutcome {
        lock.withLock { state in
            guard state.active else { return .ignored }
            // The host needs one full report before it accepts sparse ones. Later
            // full reports only refresh it, so their age must not delay a change.
            guard state.fullAt != nil else { return .fallbackToMain }
            let (message, hasSony) = Self.buildMessage(controllers: state.controllers)
            guard !message.pads.isEmpty else { return .fallbackToMain }
            if message != state.lastSent {
                guard udpSlot.sendSparseGamepad(message) else {
                    state.fullAt = nil
                    return .fallbackToMain
                }
                state.lastSent = message
                startRepeats(&state, changedAt: now)
            } else if !hasSony {
                return .ignored
            }
            if state.mainNotifyPending { return .directSentAlreadyPending }
            state.mainNotifyPending = true
            return .directSentNeedsMainSync
        }
    }

    /// Invoked on `queue` (`.userInteractive`) by `GCMotion.valueChangedHandler`.
    func handleMotion(slot: Int, controller: GCController, motion: GCMotion,
                      now: TimeInterval = ProcessInfo.processInfo.systemUptime) {
        lock.withLock { state in
            guard state.active, state.controllers.indices.contains(slot),
                  state.controllers[slot] === controller else { return }
            var timing = state.motion[slot]
            let gyroDue = timing.gyro.isDue(at: now)
            let accelDue = timing.accel.isDue(at: now)
            guard gyroDue || accelDue else { return }
            let timestampUs = UInt32((now * 1_000_000).truncatingRemainder(dividingBy: 4_294_967_296))
            if gyroDue {
                let rot = motion.rotationRate
                if udpSlot.sendGamepadMotion(slot: UInt8(slot), sensor: .gyro, timestampUs: timestampUs,
                                             x: Float(rot.x), y: Float(rot.y), z: Float(rot.z)) {
                    timing.gyro.sent(at: now)
                }
            }
            if accelDue {
                // DualShock accelerometers include gravity in their raw readings.
                let user = motion.userAcceleration
                let gravity = motion.gravity
                if udpSlot.sendGamepadMotion(slot: UInt8(slot), sensor: .accel, timestampUs: timestampUs,
                                             x: Float(user.x + gravity.x), y: Float(user.y + gravity.y),
                                             z: Float(user.z + gravity.z)) {
                    timing.accel.sent(at: now)
                }
            }
            state.motion[slot] = timing
        }
    }
}

@MainActor
final class Gamepad {
    private let session: Session
    private let directBridge: DirectGamepadBridge
    private var active = false
    /// Stable host slots. A controller keeps its slot across other controllers
    /// connecting or disconnecting; slot identity matters because Windows sees
    /// these as independent virtual gamepads.
    private var controllers: [GCController?] = Array(repeating: nil, count: 4)
    private var runtimes = Array(repeating: SlotRuntime(), count: 4)
    private var emulationOverrides = Array(repeating: GamepadEmulation.auto, count: 4)
    private struct HapticLaneKey: Hashable {
        let slot: Int
        let locality: GCHapticsLocality
    }

    private var haptics: [HapticLaneKey: HapticLane] = [:]
    private var keepalive: Timer?
    private var lastSent: GamepadMessage?
    private var statusTimer: Timer?
    private(set) var statuses: [GamepadStatus] = []
    var onChange: (() -> Void)?
    var onStatuses: (([GamepadStatus]) -> Void)? {
        didSet { onStatuses?(statuses) }
    }

    init(session: Session) {
        self.session = session
        self.directBridge = DirectGamepadBridge(udpSlot: session.directUdpSlot)
        session.onGamepadFeedback = { [weak self] feedback in
            MainActor.assumeIsolated { self?.handleFeedback(feedback) }
        }
        session.onGamepadHaptics = { [weak self] frame in
            MainActor.assumeIsolated { self?.handleHaptics(frame) }
        }
        session.onControlClosed = { [weak self] in
            MainActor.assumeIsolated { self?.controlTransportClosed() }
        }
        NotificationCenter.default.addObserver(self, selector: #selector(controllerNotification),
                                               name: .GCControllerDidConnect, object: nil)
        NotificationCenter.default.addObserver(self, selector: #selector(controllerNotification),
                                               name: .GCControllerDidDisconnect, object: nil)
        controllersChanged()
        let timer = Timer(timeInterval: 5, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.publishStatuses() }
        }
        RunLoop.main.add(timer, forMode: .common)
        statusTimer = timer
    }

    deinit {
        statusTimer?.invalidate()
    }

    var status: String {
        guard !statuses.isEmpty else { return "No gamepad paired" }
        let names = statuses.map { "\($0.recognition) → \($0.hostDevice)" }
        let name = names.count == 1 ? names[0] : "\(names.count) gamepads · \(names.joined(separator: " + "))"
        return session.gamepadAllowed ? name : "\(name) · host gamepad unavailable"
    }

    func setActive(_ active: Bool) {
        self.active = active
        directBridge.setActive(active)
        keepalive?.invalidate()
        keepalive = nil
        if active {
            // The host neutralizes pads after 750 ms without a report. The
            // 50 ms tick refreshes the actual state, so losing both a change
            // and its fast repeat cannot leave a button held until the 2 s full.
            let timer = Timer(timeInterval: 0.05, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated { self?.send(force: true) }
            }
            RunLoop.main.add(timer, forMode: .common)
            keepalive = timer
            send(force: true)
        } else {
            releaseTouches()
            release()
            stopAllHaptics()
            stopMotionSensors()
            runtimes = Array(repeating: SlotRuntime(), count: 4)
        }
    }

    func setEmulation(_ emulation: GamepadEmulation, slot: Int) {
        guard (1...4).contains(slot), emulationOverrides[slot - 1] != emulation else { return }
        emulationOverrides[slot - 1] = emulation
        runtimes[slot - 1].arrival = nil
        publishStatuses()
        send(force: true)
    }

    @objc nonisolated private func controllerNotification() {
        DispatchQueue.main.async { [weak self] in self?.controllersChanged() }
    }

    private func controllersChanged() {
        let available = GCController.controllers().filter { $0.extendedGamepad != nil }
        var next: [GCController?] = Array(repeating: nil, count: controllers.count)

        // Keep existing controllers in their old slots so a second player
        // joining does not move the first player's virtual controller.
        for (slot, controller) in controllers.enumerated() {
            if let controller, available.contains(controller) { next[slot] = controller }
        }
        for controller in available where !next.contains(where: { $0 === controller }) {
            guard let slot = next.firstIndex(where: { $0 == nil }) else { break }
            next[slot] = controller
        }

        let unchanged = controllers.map { $0.map(ObjectIdentifier.init) } == next.map { $0.map(ObjectIdentifier.init) }
        if unchanged { return }
        let retained = Set(next.compactMap { $0 }.map(ObjectIdentifier.init))
        for (slot, controller) in controllers.enumerated() {
            guard let controller, !retained.contains(ObjectIdentifier(controller)) else { continue }
            endTouches(slot: slot)
            stopHaptics(slot: slot)
            runtimes[slot] = SlotRuntime()
            controller.extendedGamepad?.valueChangedHandler = nil
            controller.motion?.valueChangedHandler = nil
            if controller.motion?.sensorsRequireManualActivation == true {
                controller.motion?.sensorsActive = false
            }
        }
        controllers = next
        directBridge.setControllers(next)
        publishStatuses()
        let bridge = directBridge
        for (slot, controller) in controllers.enumerated() {
            guard let controller else { continue }
            // Lights up the player number on controllers that have one.
            controller.playerIndex = GCControllerPlayerIndex(rawValue: slot) ?? .indexUnset
            controller.handlerQueue = bridge.queue
            controller.extendedGamepad?.valueChangedHandler = { [weak self, weak bridge] _, _ in
                guard let bridge else { return }
                switch bridge.handlePadChanged() {
                case .ignored, .directSentAlreadyPending:
                    break
                case .directSentNeedsMainSync:
                    DispatchQueue.main.async { [weak self] in
                        self?.syncAfterDirectSend()
                    }
                case .fallbackToMain:
                    DispatchQueue.main.async { [weak self] in
                        self?.send()
                    }
                }
            }
            controller.motion?.valueChangedHandler = { [weak bridge, weak controller] motion in
                guard let bridge, let controller else { return }
                bridge.handleMotion(slot: slot, controller: controller, motion: motion)
            }
        }

        // The next report must be full: it is both the sparse baseline and the
        // host's detach signal for any slot that disappeared.
        lastSent = nil
        send(force: true)
        onChange?()
    }

    private func controllerKind(_ controller: GCController, pad: GCExtendedGamepad) -> GamepadControllerKind {
        if pad is GCDualSenseGamepad { return .dualSense }
        if pad is GCDualShockGamepad { return .dualShock4 }
        if pad is GCXboxGamepad { return .xbox360 }
        if controller.vendorName?.localizedCaseInsensitiveContains("nintendo") == true { return .nintendo }
        return .generic
    }

    private func capabilities(_ controller: GCController, pad: GCExtendedGamepad) -> UInt16 {
        let localities = controller.haptics?.supportedLocalities ?? []
        let handleRumble = !localities.isDisjoint(with: [.handles, .leftHandle, .rightHandle, .default])
        let triggerRumble = !localities.isDisjoint(with: [.triggers, .leftTrigger, .rightTrigger])
        let sony = pad is GCDualSenseGamepad || pad is GCDualShockGamepad
        let isDualSense = pad is GCDualSenseGamepad
        return GamepadCapabilities.make(
            rumble: handleRumble,
            triggerRumble: triggerRumble,
            touchpad: sony,
            gyro: controller.motion?.hasRotationRate == true,
            accel: controller.motion?.hasGravityAndUserAcceleration == true,
            rgbLed: controller.light != nil,
            battery: controller.battery != nil,
            adaptiveTriggers: isDualSense,
            hdHaptics: handleRumble && isDualSense
        )
    }

    private func effectiveEmulation(kind: GamepadControllerKind, slot: Int) -> GamepadEmulation {
        let selected = emulationOverrides[slot]
        if selected != .auto { return selected }
        switch kind {
        case .dualSense: return .dualSense
        case .dualShock4: return .dualShock4
        default: return .xbox360
        }
    }

    private func hostDevice(emulation: GamepadEmulation) -> String {
        switch emulation {
        case .dualSense: return "DualSense"
        case .dualShock4: return "DualShock 4"
        default: return "Xbox 360"
        }
    }

    private func publishStatuses() {
        let next = controllers.enumerated().compactMap { slot, controller -> GamepadStatus? in
            guard let controller, let pad = controller.extendedGamepad else { return nil }
            let kind = controllerKind(controller, pad: pad)
            let recognition: String
            switch kind {
            case .dualSense: recognition = "DualSense"
            case .dualShock4: recognition = "DualShock 4"
            case .xbox360:
                recognition = controller.vendorName?.contains("Xbox") == true ? "Xbox controller" : (controller.vendorName ?? "Xbox-compatible")
            case .nintendo: recognition = controller.vendorName ?? "Nintendo controller"
            case .generic: recognition = controller.vendorName ?? "MFi gamepad"
            }
            let emulation = effectiveEmulation(kind: kind, slot: slot)
            var percent: Int?
            var batteryState = ""
            if let battery = controller.battery {
                if battery.batteryState != .unknown, battery.batteryLevel >= 0 {
                    percent = Int((min(1, battery.batteryLevel) * 100).rounded())
                }
                switch battery.batteryState {
                case .charging: batteryState = "charging"
                case .full: batteryState = "full"
                case .discharging: batteryState = "on battery"
                default: batteryState = ""
                }
            }
            return GamepadStatus(id: slot, slot: slot + 1,
                                 name: controller.vendorName ?? recognition,
                                 recognition: recognition, hostDevice: hostDevice(emulation: emulation),
                                 batteryPercent: percent, batteryState: batteryState,
                                 capabilities: GamepadCapabilities.names(capabilities(controller, pad: pad)),
                                 emulation: emulationOverrides[slot])
        }
        guard next != statuses else { return }
        statuses = next
        onStatuses?(next)
    }

    private func controlTransportClosed() {
        stopAllHaptics()
        stopMotionSensors()
        // Arrival, battery, touch, motion-rate, and sparse-baseline state all
        // belong to the closed peer connection. The replacement host peer has
        // never seen them, even when the same physical controller is still present.
        runtimes = Array(repeating: SlotRuntime(), count: 4)
        directBridge.resetAll()
        lastSent = nil
    }

    private func syncAfterDirectSend() {
        let latest = directBridge.drainMainNotification()
        guard active else { return }
        if let latest { lastSent = latest }
        syncTouches()
    }

    private func release() {
        if lastSent != nil { session.sendGamepad(GamepadMessage(pads: [])) }
        lastSent = nil
    }

    private func touchpads(_ pad: GCExtendedGamepad) -> (GCControllerDirectionPad, GCControllerDirectionPad)? {
        if let dualSense = pad as? GCDualSenseGamepad {
            return (dualSense.touchpadPrimary, dualSense.touchpadSecondary)
        }
        if let dualShock = pad as? GCDualShockGamepad {
            return (dualShock.touchpadPrimary, dualShock.touchpadSecondary)
        }
        return nil
    }

    private func sendArrivals() {
        for (slot, controller) in controllers.enumerated() {
            guard let controller, let pad = controller.extendedGamepad else { continue }
            let kind = controllerKind(controller, pad: pad)
            let signature = ArrivalSignature(kind: kind, emulation: effectiveEmulation(kind: kind, slot: slot),
                                             capabilities: capabilities(controller, pad: pad))
            guard runtimes[slot].arrival != signature else { continue }
            if session.sendGamepadExtended(.arrival(slot: UInt8(slot), controllerKind: kind,
                                                    emulation: signature.emulation,
                                                    capabilities: signature.capabilities)) {
                runtimes[slot].arrival = signature
                runtimes[slot].batteryKey = nil
                sendBattery(slot: slot, controller: controller)
            }
        }
    }

    private func batteryWire(_ battery: GCDeviceBattery) -> BatteryKey {
        let state: GamepadBatteryState = switch battery.batteryState {
        case .charging: .charging
        case .full: .full
        case .discharging: .discharging
        default: .unknown
        }
        let percent = battery.batteryLevel >= 0 ? UInt8((min(1, battery.batteryLevel) * 100).rounded()) : 255
        return BatteryKey(state: state, percent: percent)
    }

    private func sendBattery(slot: Int, controller: GCController) {
        guard let battery = controller.battery else { return }
        let wire = batteryWire(battery)
        guard runtimes[slot].batteryKey != wire else { return }
        if session.sendGamepadExtended(.battery(slot: UInt8(slot), state: wire.state, percent: wire.percent)) {
            runtimes[slot].batteryKey = wire
        }
    }

    private func syncBatteries() {
        for (slot, controller) in controllers.enumerated() {
            if let controller { sendBattery(slot: slot, controller: controller) }
        }
    }

    private func syncTouchPointer(slot: Int, pointer: Int, input: GCControllerDirectionPad) {
        let next = GamepadTouchMapper.contact(x: input.xAxis.value, y: input.yAxis.value)
            .map { TouchContact(x: $0.x, y: $0.y) }
        let previous = runtimes[slot].touches[pointer]
        guard next != previous else { return }
        let event: GamepadTouchEvent
        let x: UInt16
        let y: UInt16
        switch (previous, next) {
        case (nil, let contact?):
            event = .down; x = contact.x; y = contact.y
        case (_?, nil):
            event = .up; x = previous?.x ?? 0; y = previous?.y ?? 0
        case (_?, let contact?):
            event = .move; x = contact.x; y = contact.y
        default:
            return
        }
        if session.sendGamepadExtended(.touch(slot: UInt8(slot), pointer: UInt8(pointer),
                                               event: event, x: x, y: y)) {
            runtimes[slot].touches[pointer] = next
        }
    }

    private func syncTouches() {
        for (slot, controller) in controllers.enumerated() {
            guard let controller, let pad = controller.extendedGamepad,
                  let (primary, secondary) = touchpads(pad) else { continue }
            syncTouchPointer(slot: slot, pointer: 0, input: primary)
            syncTouchPointer(slot: slot, pointer: 1, input: secondary)
        }
    }

    private func endTouches(slot: Int) {
        for pointer in 0..<2 {
            guard let contact = runtimes[slot].touches[pointer] else { continue }
            _ = session.sendGamepadExtended(.touch(slot: UInt8(slot), pointer: UInt8(pointer), event: .up,
                                                   x: contact.x, y: contact.y))
            runtimes[slot].touches[pointer] = nil
        }
    }

    private func releaseTouches() {
        for slot in 0..<4 { endTouches(slot: slot) }
    }

    private func stopMotionSensors() {
        for controller in controllers.compactMap({ $0 }) {
            if let motion = controller.motion, motion.sensorsRequireManualActivation {
                motion.sensorsActive = false
            }
        }
    }

    private func hapticLane(slot: Int, controller: GCController, locality: GCHapticsLocality) -> HapticLane? {
        let key = HapticLaneKey(slot: slot, locality: locality)
        if let lane = haptics[key] { return lane }
        guard let lane = HapticLane(controller: controller, locality: locality) else { return nil }
        haptics[key] = lane
        return lane
    }

    private func handleLocalities(_ controller: GCController) -> [GCHapticsLocality] {
        let supported = controller.haptics?.supportedLocalities ?? []
        if supported.contains(.leftHandle) || supported.contains(.rightHandle) { return [.leftHandle, .rightHandle].filter { supported.contains($0) } }
        if supported.contains(.handles) { return [.handles] }
        return supported.contains(.default) ? [.default] : []
    }

    private func triggerLocalities(_ controller: GCController) -> (left: GCHapticsLocality?, right: GCHapticsLocality?) {
        let supported = controller.haptics?.supportedLocalities ?? []
        if supported.contains(.leftTrigger) || supported.contains(.rightTrigger) {
            return (supported.contains(.leftTrigger) ? .leftTrigger : nil,
                    supported.contains(.rightTrigger) ? .rightTrigger : nil)
        }
        return supported.contains(.triggers) ? (.triggers, .triggers) : (nil, nil)
    }

    private func playRumble(slot: Int, lowFrequency: UInt16, highFrequency: UInt16, durationMs: UInt16) {
        guard let controller = controllers[slot] else { return }
        let plan = GamepadRumblePlan(lowFrequency: lowFrequency, highFrequency: highFrequency, durationMs: durationMs)
        for locality in handleLocalities(controller) {
            let intensity = locality == .leftHandle ? plan.lowIntensity
                : locality == .rightHandle ? plan.highIntensity : plan.intensity
            let sharpness: Float = locality == .leftHandle ? 0
                : locality == .rightHandle ? 1 : plan.sharpness
            hapticLane(slot: slot, controller: controller, locality: locality)?
                .update(intensity: intensity, sharpness: sharpness)
        }
        runtimes[slot].rumbleDeadline = plan.intensity > 0 ? Date.timeIntervalSinceReferenceDate + plan.stopAfter : nil
    }

    private func playTriggerRumble(slot: Int, left: UInt16, right: UInt16) {
        guard let controller = controllers[slot] else { return }
        let localities = triggerLocalities(controller)
        if let locality = localities.left {
            let intensity = locality == localities.right ? Float(max(left, right)) : Float(left)
            hapticLane(slot: slot, controller: controller, locality: locality)?
                .update(intensity: intensity / 65535, sharpness: 0.5)
        }
        if let locality = localities.right, locality != localities.left {
            hapticLane(slot: slot, controller: controller, locality: locality)?
                .update(intensity: Float(right) / 65535, sharpness: 0.5)
        }
        runtimes[slot].triggerRumbleDeadline = left == 0 && right == 0 ? nil : Date.timeIntervalSinceReferenceDate + 0.75
    }

    private func stopHaptics(slot: Int) {
        let keys = haptics.keys.filter { $0.slot == slot }
        for key in keys {
            haptics.removeValue(forKey: key)?.stop()
        }
        runtimes[slot].rumbleDeadline = nil
        runtimes[slot].triggerRumbleDeadline = nil
    }

    private func stopAllHaptics() {
        for lane in haptics.values { lane.stop() }
        haptics.removeAll()
        for slot in 0..<4 {
            runtimes[slot].rumbleDeadline = nil
            runtimes[slot].triggerRumbleDeadline = nil
        }
    }

    private func enforceFeedbackDeadlines() {
        let now = Date.timeIntervalSinceReferenceDate
        for slot in 0..<4 {
            if runtimes[slot].rumbleDeadline.map({ now >= $0 }) == true {
                playRumble(slot: slot, lowFrequency: 0, highFrequency: 0, durationMs: 0)
            }
            if runtimes[slot].triggerRumbleDeadline.map({ now >= $0 }) == true {
                playTriggerRumble(slot: slot, left: 0, right: 0)
            }
        }
    }

    private func handleFeedback(_ feedback: GamepadFeedbackMessage) {
        guard active else { return }
        let slot = Int(feedbackSlot(feedback))
        guard (0..<4).contains(slot) else { return }
        if FlightRecorder.isEnabled {
            let kind: String
            switch feedback {
            case .rumble: kind = "rumble"
            case .triggerRumble: kind = "trigger_rumble"
            case .led: kind = "led"
            case .sensorRate: kind = "sensor_rate"
            case .adaptiveTriggers: kind = "adaptive_triggers"
            case .unknown: kind = "unknown"
            }
            FlightRecorder.shared.record(cat: "haptics", event: "haptics.feedback", fields: [
                "slot": slot,
                "kind": kind,
            ])
        }
        switch feedback {
        case let .rumble(_, lowFrequency, highFrequency, durationMs):
            playRumble(slot: slot, lowFrequency: lowFrequency, highFrequency: highFrequency, durationMs: durationMs)
        case let .triggerRumble(_, left, right):
            playTriggerRumble(slot: slot, left: left, right: right)
        case let .led(_, red, green, blue):
            controllers[slot]?.light?.color = GCColor(red: Float(red) / 255, green: Float(green) / 255, blue: Float(blue) / 255)
        case let .sensorRate(_, sensor, rateHz):
            let enabled = directBridge.setSensorRate(slot: slot, sensor: sensor, rateHz: rateHz)
            if let motion = controllers[slot]?.motion, motion.sensorsRequireManualActivation {
                motion.sensorsActive = enabled
            }
        case let .adaptiveTriggers(_, payload):
            applyAdaptiveTriggers(slot: slot, payload: payload)
        case .unknown:
            break
        }
    }

    private func applyAdaptiveTriggers(slot: Int, payload: Data) {
        guard let dualSense = controllers[slot]?.extendedGamepad as? GCDualSenseGamepad,
              !payload.isEmpty else { return }
        let bytes = [UInt8](payload)
        let rightBlock = Array(bytes.prefix(11))
        applyTriggerCommand(DualSenseAdaptiveTriggerCommand.parse(block: rightBlock), to: dualSense.rightTrigger)
        if bytes.count > 11 {
            let leftBlock = Array(bytes.dropFirst(11).prefix(11))
            applyTriggerCommand(DualSenseAdaptiveTriggerCommand.parse(block: leftBlock), to: dualSense.leftTrigger)
        }
    }

    private func applyTriggerCommand(_ command: DualSenseAdaptiveTriggerCommand, to trigger: GCDualSenseAdaptiveTrigger) {
        switch command {
        case .off:
            trigger.setModeOff()
        case let .feedback(startPosition, resistiveStrength):
            trigger.setModeFeedbackWithStartPosition(startPosition, resistiveStrength: resistiveStrength)
        case let .weapon(startPosition, endPosition, resistiveStrength):
            trigger.setModeWeaponWithStartPosition(startPosition, endPosition: endPosition, resistiveStrength: resistiveStrength)
        case let .vibration(startPosition, amplitude, frequency):
            trigger.setModeVibrationWithStartPosition(startPosition, amplitude: amplitude, frequency: frequency)
        }
    }

    private func handleHaptics(_ frame: GamepadHapticsFrame) {
        guard active else { return }
        let slot = Int(frame.slot)
        guard (0..<4).contains(slot), let controller = controllers[slot],
              let envelope = GamepadHapticsStereoEnvelope.analyze(frame) else { return }
        for locality in handleLocalities(controller) {
            let intensity: Float
            let sharpness: Float
            switch locality {
            case .leftHandle:
                intensity = envelope.leftIntensity
                sharpness = envelope.leftSharpness
            case .rightHandle:
                intensity = envelope.rightIntensity
                sharpness = envelope.rightSharpness
            default:
                intensity = max(envelope.leftIntensity, envelope.rightIntensity)
                sharpness = max(envelope.leftSharpness, envelope.rightSharpness)
            }
            hapticLane(slot: slot, controller: controller, locality: locality)?
                .update(intensity: intensity, sharpness: sharpness)
        }
        runtimes[slot].rumbleDeadline = (envelope.leftIntensity > 0.01 || envelope.rightIntensity > 0.01)
            ? Date.timeIntervalSinceReferenceDate + 0.15
            : nil
    }

    private func feedbackSlot(_ feedback: GamepadFeedbackMessage) -> UInt8 {
        switch feedback {
        case let .rumble(slot, _, _, _): return slot
        case let .triggerRumble(slot, _, _): return slot
        case let .led(slot, _, _, _): return slot
        case let .sensorRate(slot, _, _): return slot
        case let .adaptiveTriggers(slot, _): return slot
        case let .unknown(_, slot, _): return slot
        }
    }

    private func send(force: Bool = false) {
        guard active else { return }
        if force {
            enforceFeedbackDeadlines()
            sendArrivals()
            syncBatteries()
        }
        guard session.canSendGamepadNow else {
            // Trigger host gamepad readiness probe on Windows if a controller is attached.
            let hasPads = controllers.contains(where: { $0?.extendedGamepad != nil })
            if hasPads {
                _ = session.sendGamepad(DirectGamepadBridge.buildMessage(controllers: controllers).message)
            }
            return
        }
        let reserved = directBridge.reserveMainSend(force: force)
        if let send = reserved.send {
            if session.sendGamepad(send.message, sparse: send.sparse, sequence: send.sequence) {
                lastSent = send.message
            } else {
                // A replacement host stream needs a full baseline before sparse state.
                directBridge.clearBaseline()
            }
        }
        if reserved.hasPads { syncTouches() }
    }
}
