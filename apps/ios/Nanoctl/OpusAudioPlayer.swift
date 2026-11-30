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
    private var converter: AVAudioConverter?
    private var opusFormat: AVAudioFormat?
    private var pcmFormat: AVAudioFormat?
    private var queuedBuffers = 0
    private var enabled = true
    private var running = false

    func start(enabled: Bool = true) {
        queue.async {
            self.enabled = enabled
            guard !self.running else { return }
            self.setupAndStart()
        }
    }

    func setEnabled(_ enabled: Bool) {
        queue.async {
            self.enabled = enabled
        }
    }

    func stop() {
        queue.async {
            self.running = false
            self.player?.stop()
            self.engine?.stop()
            self.player = nil
            self.engine = nil
            self.converter = nil
            self.queuedBuffers = 0
        }
    }

    func receive(opusPacket: Data) {
        guard !opusPacket.isEmpty else { return }
        queue.async {
            guard self.running, self.enabled,
                  let converter = self.converter,
                  let opusFormat = self.opusFormat,
                  let pcmFormat = self.pcmFormat,
                  let player = self.player,
                  let engine = self.engine else { return }

            if !engine.isRunning {
                do {
                    try engine.start()
                    if !player.isPlaying { player.play() }
                } catch {
                    return
                }
            }

            // Cap queued playout buffers to keep audio latency tight (<80 ms).
            if self.queuedBuffers >= Self.maxQueuedBuffers {
                return
            }

            let compressed = AVAudioCompressedBuffer(
                format: opusFormat,
                packetCapacity: 1,
                maximumPacketSize: max(opusPacket.count, 1)
            )
            compressed.packetCount = 1
            compressed.byteLength = UInt32(opusPacket.count)
            opusPacket.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return }
                memcpy(compressed.data, base, opusPacket.count)
            }
            if let desc = compressed.packetDescriptions {
                desc[0] = AudioStreamPacketDescription(
                    mStartOffset: 0,
                    mVariableFramesInPacket: Self.frameCount,
                    mDataByteSize: UInt32(opusPacket.count)
                )
            }

            guard let pcm = AVAudioPCMBuffer(pcmFormat: pcmFormat, frameCapacity: Self.frameCount) else {
                return
            }

            var provided = false
            var convError: NSError?
            let status = converter.convert(to: pcm, error: &convError) { _, outStatus in
                if provided {
                    outStatus.pointee = .noDataNow
                    return nil
                }
                provided = true
                outStatus.pointee = .haveData
                return compressed
            }

            guard status != .error, pcm.frameLength > 0 else {
                return
            }

            self.queuedBuffers += 1
            player.scheduleBuffer(pcm, completionCallbackType: .dataPlayedBack) { [weak self] _ in
                self?.queue.async {
                    guard let self else { return }
                    self.queuedBuffers = max(0, self.queuedBuffers - 1)
                }
            }
            if !player.isPlaying {
                player.play()
            }
        }
    }

    private func setupAndStart() {
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playback, mode: .default, options: [.mixWithOthers])
            try session.setActive(true)
        } catch {
            log.error("UDP audio session setup failed: \(error.localizedDescription)")
        }

        var asbd = AudioStreamBasicDescription(
            mSampleRate: Self.sampleRate,
            mFormatID: kAudioFormatOpus,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: Self.frameCount,
            mBytesPerFrame: 0,
            mChannelsPerFrame: Self.channels,
            mBitsPerChannel: 0,
            mReserved: 0
        )
        guard let opusFmt = AVAudioFormat(streamDescription: &asbd),
              let pcmFmt = AVAudioFormat(standardFormatWithSampleRate: Self.sampleRate, channels: Self.channels),
              let conv = AVAudioConverter(from: opusFmt, to: pcmFmt) else {
            log.error("UDP Opus AVAudioConverter unavailable")
            return
        }

        let eng = AVAudioEngine()
        let node = AVAudioPlayerNode()
        eng.attach(node)
        eng.connect(node, to: eng.mainMixerNode, format: pcmFmt)

        do {
            try eng.start()
            node.play()
            self.opusFormat = opusFmt
            self.pcmFormat = pcmFmt
            self.converter = conv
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
