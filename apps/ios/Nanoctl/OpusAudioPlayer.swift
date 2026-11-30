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
    private static let maxQueuedBuffers = 4

    private let log = Logger(subsystem: "ai.nanoctl.viewer", category: "udp-audio")
    private let queue = DispatchQueue(label: "nanoctl.udp.audio", qos: .userInteractive)
    private var engine: AVAudioEngine?
    private var player: AVAudioPlayerNode?
    private var decoder: OpusPacketDecoder?
    private var pcmFormat: AVAudioFormat?
    private var queuedBuffers = 0
    private var enabled = true
    private var running = false
    private var generation = 0
    private var playoutTimer: DispatchSourceTimer?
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

    /// Keep at most 80 ms of packets and wait 40 ms for network reordering.
    func receive(packet: Data) {
        guard packet.count > 8 else { return }
        let arrived = ProcessInfo.processInfo.systemUptime
        let sequence = packet.withUnsafeBytes { UInt32(littleEndian: $0.loadUnaligned(as: UInt32.self)) }
        let timestamp = packet.withUnsafeBytes { UInt32(littleEndian: $0.loadUnaligned(fromByteOffset: 4, as: UInt32.self)) }
        let opus = packet.subdata(in: 8..<packet.count)
        queue.async {
            guard self.running, self.enabled,
                  ProcessInfo.processInfo.systemUptime - arrived < 0.1 else { return }
            if arrived - self.lastArrival > 0.1 { self.resetPlayout() }
            self.lastArrival = arrived
            if let expected = self.expectedSequence {
                let distance = Int32(bitPattern: sequence &- expected)
                guard distance >= 0 else { return }
                if distance >= Int32(Self.maxQueuedBuffers) {
                    self.resetPlayout()
                }
            }
            if self.expectedSequence == nil { self.expectedSequence = sequence }
            self.pending[sequence] = (timestamp, opus)
            if self.playoutTimer == nil {
                let timer = DispatchSource.makeTimerSource(queue: self.queue)
                timer.schedule(deadline: .now() + .milliseconds(40), repeating: .milliseconds(20))
                timer.setEventHandler { [weak self] in self?.playNext() }
                timer.resume()
                self.playoutTimer = timer
            }
        }
    }

    private func resetPlayout() {
        generation &+= 1
        playoutTimer?.cancel()
        playoutTimer = nil
        pending.removeAll(keepingCapacity: true)
        expectedSequence = nil
        lastTimestamp = nil
        player?.stop()
        decoder?.reset()
        queuedBuffers = 0
    }

    private func playNext() {
        guard running, enabled, let sequence = expectedSequence else { return }
        if let packet = pending.removeValue(forKey: sequence) {
            if let last = lastTimestamp, packet.timestamp &- last > Self.frameCount * 4 {
                decoder?.reset()
            }
            lastTimestamp = packet.timestamp
            decode(opusPacket: packet.opus)
        } else if !pending.isEmpty {
            // A missing packet consumes one 20 ms slot. Do not replay old audio.
            if let format = pcmFormat,
               let silence = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: Self.frameCount) {
                silence.frameLength = Self.frameCount
                if let channels = silence.floatChannelData {
                    for channel in 0..<Int(Self.channels) {
                        channels[channel].initialize(repeating: 0, count: Int(Self.frameCount))
                    }
                }
                schedule(silence)
            }
        } else {
            return
        }
        expectedSequence = sequence &+ 1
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
        if let pcm = decoder.decode(opusPacket) { schedule(pcm) }
    }

    private func setupAndStart() {
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playback, mode: .default, options: [.mixWithOthers])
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
