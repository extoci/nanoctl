import AVFoundation
import AudioToolbox
import Foundation
import os

/// Low-latency Opus audio decoder and player for the direct UDP transport.
/// Decodes 20 ms 48 kHz stereo Opus frames using Apple's built-in AudioToolbox
/// Opus codec (iOS 17+) and plays them through AVAudioEngine.
final class OpusAudioPlayer {
    private static let sampleRate: Double = 48_000
    private static let channels: AVAudioChannelCount = 2
    private static let frameCount: AVAudioFrameCount = 960
    private static let maxQueuedBuffers = 2
    private static let maxReorderGap: Int32 = 2
    private static let reorderWaitMs = 15
    private static let preferredIOBufferDuration: TimeInterval = 0.005

    private let log = Logger(subsystem: "ai.nanoctl.viewer", category: "udp-audio")
    private let queue = DispatchQueue(label: "nanoctl.udp.audio", qos: .userInteractive)
    private var engine: AVAudioEngine?
    private var player: AVAudioPlayerNode?
    private var decoder: OpusPacketDecoder?
    private var concealer = OpusAudioConcealer(channels: Int(channels))
    private var pcmFormat: AVAudioFormat?
    private var queuedBuffers = 0
    private var enabled = true
    private var running = false
    private var generation = 0
    private var reorderTimer: DispatchSourceTimer?
    private var pending: [UInt32: (timestamp: UInt32, opus: Data)] = [:]
    private var expectedSequence: UInt32?
    private var lastTimestamp: UInt32?
    private var lastArrival: TimeInterval = 0

    func start(enabled: Bool = true) {
        queue.async {
            self.enabled = enabled
            guard !self.running else { return }
            self.setupAndStart()
        }
    }

    func setEnabled(_ enabled: Bool) {
        queue.async {
            guard self.enabled != enabled else { return }
            self.enabled = enabled
            self.resetPlayout()
        }
    }

    func stop() {
        queue.async {
            self.running = false
            self.resetPlayout()
            self.player?.stop()
            self.engine?.stop()
            self.player = nil
            self.engine = nil
            self.decoder = nil
            self.queuedBuffers = 0
        }
    }

    /// Arrival-driven playout: in-order packets decode and schedule onto
    /// `AVAudioPlayerNode` immediately (zero timer delay) with at most 2
    /// buffers in flight (20–40 ms) to prevent clock-drift buildup. Short
    /// 1–2 packet gaps wait up to 15 ms via a one-shot reorder timer before
    /// emitting a smooth concealed frame and draining queued successors.
    func receive(packet: Data) {
        guard packet.count > 8 else { return }
        let arrived = ProcessInfo.processInfo.systemUptime
        let sequence = packet.withUnsafeBytes { UInt32(littleEndian: $0.loadUnaligned(as: UInt32.self)) }
        let timestamp = packet.withUnsafeBytes { UInt32(littleEndian: $0.loadUnaligned(fromByteOffset: 4, as: UInt32.self)) }
        let opus = packet.subdata(in: 8..<packet.count)
        queue.async {
            guard self.running, self.enabled,
                  ProcessInfo.processInfo.systemUptime - arrived < 0.08 else { return }
            if arrived - self.lastArrival > 0.15 {
                // Resuming after a silence/DTX pause: resync sequence without
                // stopping AVAudioPlayerNode (avoids cold-start audio stalls).
                self.cancelReorderTimer()
                self.pending.removeAll(keepingCapacity: true)
                self.expectedSequence = nil
            }
            self.lastArrival = arrived

            if let expected = self.expectedSequence {
                let distance = Int32(bitPattern: sequence &- expected)
                guard distance >= 0 else { return }
                if distance > Self.maxReorderGap {
                    // Large jump (DTX/pause or burst loss): jump directly to
                    // the live sequence without tearing down the player node.
                    self.cancelReorderTimer()
                    self.pending.removeAll(keepingCapacity: true)
                    self.expectedSequence = sequence
                }
            } else {
                self.expectedSequence = sequence
            }

            self.pending[sequence] = (timestamp, opus)
            self.drainReady()
            if !self.pending.isEmpty {
                self.armReorderTimer()
            } else {
                self.cancelReorderTimer()
            }
        }
    }

    private func cancelReorderTimer() {
        reorderTimer?.cancel()
        reorderTimer = nil
    }

    private func armReorderTimer() {
        guard reorderTimer == nil else { return }
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + .milliseconds(Self.reorderWaitMs), leeway: .milliseconds(2))
        timer.setEventHandler { [weak self] in
            guard let self else { return }
            self.reorderTimer = nil
            self.handleReorderTimeout()
        }
        timer.resume()
        reorderTimer = timer
    }

    private func resetPlayout() {
        generation &+= 1
        cancelReorderTimer()
        pending.removeAll(keepingCapacity: true)
        expectedSequence = nil
        lastTimestamp = nil
        player?.stop()
        decoder?.reset()
        concealer.reset()
        queuedBuffers = 0
    }

    private func drainReady() {
        guard running, enabled, var sequence = expectedSequence else { return }
        while let packet = pending.removeValue(forKey: sequence) {
            if let last = lastTimestamp, packet.timestamp &- last > Self.frameCount * 4 {
                decoder?.reset()
                concealer.reset()
            }
            lastTimestamp = packet.timestamp
            decode(opusPacket: packet.opus)
            sequence = sequence &+ 1
        }
        expectedSequence = sequence
    }

    private func handleReorderTimeout() {
        guard running, enabled, let sequence = expectedSequence, !pending.isEmpty else { return }
        if pending[sequence] == nil {
            // A missing packet consumes one 20 ms slot with a smooth fade-out
            // instead of a hard zero jump that causes audible pops/clicks.
            if let format = pcmFormat,
               let concealed = concealer.makeConcealedBuffer(format: format, frameCount: Self.frameCount) {
                schedule(concealed)
            }
            expectedSequence = sequence &+ 1
        }
        drainReady()
        if !pending.isEmpty {
            armReorderTimer()
        }
    }

    private func schedule(_ pcm: AVAudioPCMBuffer) {
        guard queuedBuffers < Self.maxQueuedBuffers, let player else { return }
        queuedBuffers += 1
        let scheduledGeneration = generation
        player.scheduleBuffer(pcm, completionCallbackType: .dataPlayedBack) { [weak self] _ in
            self?.queue.async {
                guard let self, self.generation == scheduledGeneration else { return }
                self.queuedBuffers = max(0, self.queuedBuffers - 1)
            }
        }
        if !player.isPlaying { player.play() }
    }

    private func decode(opusPacket: Data) {
        guard running, enabled, let decoder, let player, let engine else { return }
        if !engine.isRunning {
            do {
                try engine.start()
                if !player.isPlaying { player.play() }
            } catch {
                return
            }
        }
        if let pcm = decoder.decode(opusPacket) {
            concealer.processDecoded(pcm)
            schedule(pcm)
        }
    }

    private func setupAndStart() {
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playback, mode: .default, options: [.mixWithOthers])
            try? session.setPreferredSampleRate(Self.sampleRate)
            try? session.setPreferredIOBufferDuration(Self.preferredIOBufferDuration)
            try session.setActive(true)
        } catch {
            log.error("UDP audio session setup failed: \(error.localizedDescription)")
        }

        guard let decoder = OpusPacketDecoder() else {
            log.error("UDP Opus AVAudioConverter unavailable")
            return
        }
        let pcmFmt = decoder.pcmFormat

        let eng = AVAudioEngine()
        let node = AVAudioPlayerNode()
        eng.attach(node)
        eng.connect(node, to: eng.mainMixerNode, format: pcmFmt)

        do {
            try eng.start()
            node.play()
            self.pcmFormat = pcmFmt
            self.decoder = decoder
            self.engine = eng
            self.player = node
            self.queuedBuffers = 0
            self.running = true
            log.info("UDP Opus audio player started (48kHz stereo)")
        } catch {
            log.error("UDP audio engine start failed: \(error.localizedDescription)")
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
