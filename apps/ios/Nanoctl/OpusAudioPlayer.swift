import AVFoundation
import AudioToolbox
import Foundation
import os
import UIKit

/// Low-latency Opus audio decoder and player for the direct UDP transport.
/// Decodes 20 ms 48 kHz stereo Opus frames using Apple's built-in AudioToolbox
/// Opus codec (iOS 17+) and plays them through AVAudioEngine.
final class OpusAudioPlayer {
    private static let sampleRate: Double = 48_000
    private static let channels: AVAudioChannelCount = 2
    private static let frameCount: AVAudioFrameCount = 960
    private static let preferredIOBufferDuration: TimeInterval = 0.005

    private let log = Logger(subsystem: "ai.nanoctl.viewer", category: "udp-audio")
    private let queue = DispatchQueue(label: "nanoctl.udp.audio", qos: .userInteractive)
    private var engine: AVAudioEngine?
    private var player: AVAudioPlayerNode?
    private var decoder: OpusPacketDecoder?
    private var concealer = OpusAudioConcealer(channels: Int(channels))
    private var pcmFormat: AVAudioFormat?
    private var playout = OpusAudioPlayout()
    private var enabled = true
    // Tracks the requested lifetime. The engine can be absent while recovering.
    private var running = false
    private var generation = 0
    private var playoutTimer: DispatchSourceTimer?
    private var timerRevision = 0
    private var lastTimestamp: UInt32?
    private var sessionObservers: [NSObjectProtocol] = []
    private var interrupted = false
    private var recoveryTimer: DispatchSourceTimer?
    private var recoveryAttempts = 0
    private var recoveryRevision = 0
    private static let maxRecoveryAttempts = 5

    deinit {
        playoutTimer?.cancel()
        recoveryTimer?.cancel()
        removeSessionObservers()
    }

    func start(enabled: Bool = true) {
        queue.async {
            self.enabled = enabled
            if !self.running {
                self.running = true
                self.installSessionObservers()
            }
            self.resumeAudio()
        }
    }

    func setEnabled(_ enabled: Bool) {
        queue.async {
            guard self.enabled != enabled else { return }
            self.enabled = enabled
            self.resetPlayout()
            if enabled { self.resumeAudio() }
        }
    }

    /// An interruption begin notification is not guaranteed to have an end.
    /// Foreground activation and explicit start/unmute requests can resume it.
    func resumeFromForeground() {
        queue.async { self.resumeAudio() }
    }

    private func resumeAudio() {
        guard running else { return }
        interrupted = false
        cancelRecovery()
        restartEngineAfterRouteOrConfigChange()
    }

    func stop() {
        queue.async {
            self.running = false
            self.interrupted = false
            self.cancelRecovery()
            self.removeSessionObservers()
            self.resetPlayout()
            self.player?.stop()
            self.engine?.stop()
            self.player = nil
            self.engine = nil
            self.decoder = nil
            self.pcmFormat = nil
        }
    }

    /// Decode arrivals while output has capacity. Prime 40 ms before playback
    /// and conceal missing frames before the scheduled audio reaches its end.
    func receive(packet: Data) {
        guard packet.count > 8 else { return }
        let arrived = ProcessInfo.processInfo.systemUptime
        let sequence = packet.withUnsafeBytes { UInt32(littleEndian: $0.loadUnaligned(as: UInt32.self)) }
        let timestamp = packet.withUnsafeBytes { UInt32(littleEndian: $0.loadUnaligned(fromByteOffset: 4, as: UInt32.self)) }
        let opus = packet.subdata(in: 8..<packet.count)
        queue.async {
            guard self.running, self.enabled, !self.interrupted else { return }
            let ageMs = (ProcessInfo.processInfo.systemUptime - arrived) * 1000
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "audio", event: ageMs >= 80 ? "audio.stale_drop" : "audio.rx", fields: [
                    "packet_seq": sequence, "timestamp": timestamp, "age_ms": ageMs, "bytes": opus.count,
                ])
            }
            guard ageMs < 80 else { return }
            self.playout.receive(sequence: sequence, timestamp: timestamp, opus: opus, at: arrived)
            self.drainReady()
        }
    }

    private func cancelPlayoutTimer() {
        timerRevision &+= 1
        playoutTimer?.cancel()
        playoutTimer = nil
    }

    private func armPlayoutTimer() {
        cancelPlayoutTimer()
        guard let deadline = playout.nextWakeup else { return }
        let revision = timerRevision
        let timer = DispatchSource.makeTimerSource(queue: queue)
        let delay = max(0, deadline - ProcessInfo.processInfo.systemUptime)
        timer.schedule(deadline: .now() + delay, leeway: .milliseconds(1))
        timer.setEventHandler { [weak self] in
            guard let self, self.timerRevision == revision else { return }
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "audio", event: "audio.reorder_timer_fire")
            }
            self.cancelPlayoutTimer()
            self.drainReady()
        }
        playoutTimer = timer
        timer.resume()
    }

    private func resetPlayout() {
        generation &+= 1
        cancelPlayoutTimer()
        playout = OpusAudioPlayout()
        lastTimestamp = nil
        player?.stop()
        decoder?.reset()
        concealer.reset()
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "audio", event: "audio.playout_reset")
        }
    }

    private func drainReady() {
        guard running, enabled, !interrupted else { return }
        guard let player, let engine, let decoder, let format = pcmFormat else {
            // Avoid retrying every packet while a rebuild is already scheduled
            // or its bounded retry budget has been exhausted.
            if recoveryAttempts == 0 { restartEngineAfterRouteOrConfigChange() }
            return
        }
        if !engine.isRunning {
            if recoveryTimer == nil, recoveryAttempts < Self.maxRecoveryAttempts {
                restartEngineAfterRouteOrConfigChange()
            }
            return
        }
        while let frame = playout.nextFrame(at: ProcessInfo.processInfo.systemUptime) {
            let pcm: AVAudioPCMBuffer?
            let concealed: Bool
            switch frame {
            case .packet(let packet):
                if let last = lastTimestamp, packet.timestamp &- last > Self.frameCount * 4 {
                    decoder.reset()
                }
                lastTimestamp = packet.timestamp
                if let decoded = decoder.decode(packet.opus) {
                    concealer.processDecoded(decoded)
                    pcm = decoded
                    concealed = false
                } else {
                    pcm = concealer.makeConcealedBuffer(format: format, frameCount: Self.frameCount)
                    concealed = true
                    if FlightRecorder.isEnabled {
                        FlightRecorder.shared.record(cat: "audio", event: "audio.conceal", fields: [
                            "reason": "decode_failed",
                        ])
                    }
                }
            case .concealment:
                pcm = concealer.makeConcealedBuffer(format: format, frameCount: Self.frameCount)
                concealed = true
                if FlightRecorder.isEnabled {
                    FlightRecorder.shared.record(cat: "audio", event: "audio.conceal", fields: [
                        "reason": "missing_packet",
                    ])
                }
            }
            guard let pcm else {
                resetPlayout()
                return
            }
            let scheduledGeneration = generation
            player.scheduleBuffer(pcm, completionCallbackType: .dataPlayedBack) { [weak self] _ in
                self?.queue.async {
                    guard let self, self.generation == scheduledGeneration else { return }
                    self.playout.didComplete()
                    if !self.playout.isPlaying {
                        if FlightRecorder.isEnabled {
                            FlightRecorder.shared.record(cat: "audio", event: "audio.underrun")
                        }
                        self.player?.pause()
                    }
                    // A recovered packet stays pending while the queue is full.
                    // Refill the freed slot without waiting for another arrival.
                    self.drainReady()
                }
            }
            let start = playout.didSchedule(
                duration: Double(pcm.frameLength) / Self.sampleRate,
                concealed: concealed, at: ProcessInfo.processInfo.systemUptime
            )
            if start {
                if FlightRecorder.isEnabled {
                    FlightRecorder.shared.record(cat: "audio", event: "audio.play_start")
                }
                player.play()
            }
        }
        armPlayoutTimer()
    }

    private func setupAndStart() -> Bool {
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playback, mode: .default, options: [.mixWithOthers])
            try? session.setPreferredSampleRate(Self.sampleRate)
            try? session.setPreferredIOBufferDuration(Self.preferredIOBufferDuration)
            try session.setActive(true)
            if FlightRecorder.isEnabled {
                let outputs = session.currentRoute.outputs.map { $0.portType.rawValue }
                FlightRecorder.shared.record(cat: "audio", event: "audio.session_config", fields: [
                    "sample_rate": session.sampleRate,
                    "io_buffer_duration_ms": session.ioBufferDuration * 1000.0,
                    "outputs": outputs,
                ])
            }
        } catch {
            log.error("UDP audio session setup failed: \(error.localizedDescription)")
            return false
        }

        guard let decoder = OpusPacketDecoder() else {
            log.error("UDP Opus AVAudioConverter unavailable")
            return false
        }
        let pcmFmt = decoder.pcmFormat

        let eng = AVAudioEngine()
        let node = AVAudioPlayerNode()
        eng.attach(node)
        eng.connect(node, to: eng.mainMixerNode, format: pcmFmt)

        do {
            try eng.start()
            self.pcmFormat = pcmFmt
            self.decoder = decoder
            self.engine = eng
            self.player = node
            self.playout = OpusAudioPlayout()
            self.installSessionObservers(for: eng)
            self.cancelRecovery()
            log.info("UDP Opus audio player started (48kHz stereo)")
            return true
        } catch {
            log.error("UDP audio engine start failed: \(error.localizedDescription)")
            return false
        }
    }

    private func cancelRecovery() {
        recoveryRevision &+= 1
        recoveryTimer?.cancel()
        recoveryTimer = nil
        recoveryAttempts = 0
    }

    private func scheduleRecovery() {
        guard running, !interrupted, recoveryTimer == nil,
              recoveryAttempts < Self.maxRecoveryAttempts else { return }
        let delay = 0.25 * pow(2.0, Double(recoveryAttempts))
        recoveryAttempts += 1
        let revision = recoveryRevision
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + delay)
        timer.setEventHandler { [weak self] in
            guard let self, self.recoveryRevision == revision else { return }
            self.recoveryTimer?.cancel()
            self.recoveryTimer = nil
            self.restartEngineAfterRouteOrConfigChange()
        }
        recoveryTimer = timer
        timer.resume()
    }

    private func removeSessionObservers() {
        let center = NotificationCenter.default
        for observer in sessionObservers {
            center.removeObserver(observer)
        }
        sessionObservers.removeAll(keepingCapacity: true)
    }

    private func installSessionObservers(for engine: AVAudioEngine? = nil) {
        removeSessionObservers()
        let center = NotificationCenter.default
        let session = AVAudioSession.sharedInstance()

        sessionObservers.append(
            center.addObserver(forName: UIApplication.didBecomeActiveNotification, object: nil, queue: nil) { [weak self] _ in
                self?.resumeFromForeground()
            }
        )
        sessionObservers.append(
            center.addObserver(
                forName: AVAudioSession.routeChangeNotification,
                object: session,
                queue: nil
            ) { [weak self] note in
                let rawReason = note.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt ?? 0
                let reason = AVAudioSession.RouteChangeReason(rawValue: rawReason)
                self?.queue.async {
                    self?.handleRouteChange(reason)
                }
            }
        )
        sessionObservers.append(
            center.addObserver(
                forName: AVAudioSession.interruptionNotification,
                object: session,
                queue: nil
            ) { [weak self] note in
                let rawType = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt ?? 0
                let type = AVAudioSession.InterruptionType(rawValue: rawType)
                self?.queue.async {
                    self?.handleInterruption(type)
                }
            }
        )
        sessionObservers.append(
            center.addObserver(
                forName: AVAudioSession.mediaServicesWereResetNotification,
                object: session,
                queue: nil
            ) { [weak self] _ in
                self?.queue.async {
                    guard let self, self.running else { return }
                    self.log.warning("Audio media services reset; rebuilding UDP Opus player")
                    self.cancelRecovery()
                    self.interrupted = false
                    self.resetPlayout()
                    self.player?.stop()
                    self.engine?.stop()
                    self.player = nil
                    self.engine = nil
                    self.decoder = nil
                    self.pcmFormat = nil
                    self.installSessionObservers()
                    self.restartEngineAfterRouteOrConfigChange()
                }
            }
        )
        // A nil object would observe every engine, including failed setup attempts.
        guard let engine else { return }
        sessionObservers.append(
            center.addObserver(
                forName: .AVAudioEngineConfigurationChange,
                object: engine,
                queue: nil
            ) { [weak self] _ in
                self?.queue.async {
                    self?.handleEngineConfigurationChange()
                }
            }
        )
    }

    private func handleRouteChange(_ reason: AVAudioSession.RouteChangeReason?) {
        guard running else { return }
        switch reason {
        case .newDeviceAvailable, .oldDeviceUnavailable, .categoryChange, .override, .wakeFromSleep:
            log.info("Audio route changed (\(reason?.rawValue ?? 0)); restarting UDP audio engine")
            cancelRecovery()
            restartEngineAfterRouteOrConfigChange()
        default:
            break
        }
    }

    private func handleInterruption(_ type: AVAudioSession.InterruptionType?) {
        guard running else { return }
        switch type {
        case .began:
            cancelRecovery()
            interrupted = true
            resetPlayout()
            engine?.pause()
            log.info("Audio session interrupted; paused UDP audio")
        case .ended:
            resumeAudio()
            log.info("Audio session interruption ended; resumed UDP audio")
        default:
            break
        }
    }

    private func handleEngineConfigurationChange() {
        guard running, !interrupted else { return }
        log.info("Audio engine configuration changed; re-priming UDP audio")
        restartEngineAfterRouteOrConfigChange()
    }

    private func restartEngineAfterRouteOrConfigChange() {
        guard running, !interrupted else { return }
        resetPlayout()
        guard let engine, let player, let pcmFormat, decoder != nil else {
            if !setupAndStart() { scheduleRecovery() }
            return
        }
        do {
            let session = AVAudioSession.sharedInstance()
            try? session.setPreferredSampleRate(Self.sampleRate)
            try? session.setPreferredIOBufferDuration(Self.preferredIOBufferDuration)
            try session.setActive(true)
            if !engine.isRunning {
                engine.disconnectNodeOutput(player)
                engine.connect(player, to: engine.mainMixerNode, format: pcmFormat)
                try engine.start()
            }
            cancelRecovery()
            drainReady()
        } catch {
            log.error("UDP audio engine restart failed: \(error.localizedDescription)")
            scheduleRecovery()
        }
    }
}

/// Packet decoding is independent of audio output so native tests can verify
/// the agent's raw Opus format without an audio device or an active session.
final class OpusPacketDecoder {
    static let frameCount: AVAudioFrameCount = 960
    let pcmFormat: AVAudioFormat
    private let opusFormat: AVAudioFormat
    private let converter: AVAudioConverter

    init?() {
        var asbd = AudioStreamBasicDescription(
            mSampleRate: 48_000, mFormatID: kAudioFormatOpus, mFormatFlags: 0,
            mBytesPerPacket: 0, mFramesPerPacket: Self.frameCount, mBytesPerFrame: 0,
            mChannelsPerFrame: 2, mBitsPerChannel: 0, mReserved: 0
        )
        guard let opus = AVAudioFormat(streamDescription: &asbd),
              let pcm = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 2),
              let converter = AVAudioConverter(from: opus, to: pcm) else { return nil }
        self.opusFormat = opus
        self.pcmFormat = pcm
        self.converter = converter
    }

    func reset() { converter.reset() }

    func decode(_ packet: Data) -> AVAudioPCMBuffer? {
        guard !packet.isEmpty else { return nil }
        let compressed = AVAudioCompressedBuffer(format: opusFormat, packetCapacity: 1, maximumPacketSize: packet.count)
        compressed.packetCount = 1
        compressed.byteLength = UInt32(packet.count)
        packet.withUnsafeBytes { bytes in
            if let base = bytes.baseAddress { memcpy(compressed.data, base, packet.count) }
        }
        compressed.packetDescriptions?[0] = AudioStreamPacketDescription(
            mStartOffset: 0, mVariableFramesInPacket: Self.frameCount, mDataByteSize: UInt32(packet.count)
        )
        guard let pcm = AVAudioPCMBuffer(pcmFormat: pcmFormat, frameCapacity: Self.frameCount) else { return nil }
        var provided = false
        var error: NSError?
        let status = converter.convert(to: pcm, error: &error) { _, inputStatus in
            guard !provided else { inputStatus.pointee = .noDataNow; return nil }
            provided = true
            inputStatus.pointee = .haveData
            return compressed
        }
        return status != .error && pcm.frameLength > 0 ? pcm : nil
    }
}

/// Smoothly fades out on dropped Opus packets and fades back in on recovery so
/// single-packet UDP drops do not produce hard-zero clicks/pops.
struct OpusAudioConcealer {
    static let fadeOutSamples = 240 // 5 ms at 48 kHz
    static let fadeInSamples = 96   // 2 ms at 48 kHz

    private let channels: Int
    private var lastTail: [[Float]]
    private var needsFadeIn = false

    init(channels: Int) {
        self.channels = max(1, channels)
        self.lastTail = Array(repeating: [], count: max(1, channels))
    }

    mutating func reset() {
        for ch in 0..<channels { lastTail[ch].removeAll(keepingCapacity: true) }
        needsFadeIn = false
    }

    /// Records the trailing samples of a valid decoded frame and applies a
    /// short fade-in if the previous slot was concealed.
    mutating func processDecoded(_ pcm: AVAudioPCMBuffer) {
        let count = Int(pcm.frameLength)
        guard count > 0, let data = pcm.floatChannelData else { return }
        let chCount = min(channels, Int(pcm.format.channelCount))
        if needsFadeIn {
            let ramp = min(Self.fadeInSamples, count)
            for ch in 0..<chCount {
                let samples = data[ch]
                for i in 0..<ramp {
                    samples[i] *= Float(i) / Float(ramp)
                }
            }
            needsFadeIn = false
        }
        let tailLen = min(Self.fadeOutSamples, count)
        let start = count - tailLen
        for ch in 0..<chCount {
            let src = UnsafeBufferPointer(start: data[ch].advanced(by: start), count: tailLen)
            lastTail[ch] = Array(src)
        }
    }

    /// Builds a concealed PCM frame: mirrors and smoothly fades the previous
    /// frame's tail to zero on the first drop, then emits silence on consecutive
    /// drops so the waveform stays continuous without repeating old audio.
    mutating func makeConcealedBuffer(format: AVAudioFormat, frameCount: AVAudioFrameCount) -> AVAudioPCMBuffer? {
        guard let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: frameCount) else { return nil }
        buffer.frameLength = frameCount
        let total = Int(frameCount)
        guard let data = buffer.floatChannelData else { return buffer }
        let chCount = min(channels, Int(format.channelCount))
        for ch in 0..<chCount {
            let dst = data[ch]
            dst.initialize(repeating: 0, count: total)
            let tail = lastTail[ch]
            if !tail.isEmpty {
                let ramp = min(tail.count, total)
                // Mirror the tail in reverse with a linear ramp down to 0 so
                // sample 0 matches the previous frame's final sample cleanly.
                for i in 0..<ramp {
                    let gain = Float(ramp - i) / Float(ramp)
                    dst[i] = tail[tail.count - 1 - i] * gain
                }
                lastTail[ch].removeAll(keepingCapacity: true)
            }
        }
        needsFadeIn = true
        return buffer
    }
}
