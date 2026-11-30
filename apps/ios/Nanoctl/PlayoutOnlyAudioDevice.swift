import AVFAudio
import Foundation
import WebRTC

private let playoutLog = AppLogger(subsystem: "ai.nanoctl.viewer", category: "audio")

/// WebRTC audio device that renders remote audio through AVAudioEngine's output
/// graph without attaching the input node. Unlike the default VoiceProcessingIO
/// device module, this never opens the microphone.
final class PlayoutOnlyAudioDevice: NSObject {
    private let audioSession = AVAudioSession.sharedInstance()
    private var delegate: RTCAudioDeviceDelegate?
    private var audioEngine: AVAudioEngine?
    private var sourceNode: AVAudioSourceNode?
    private var outputFormat: AVAudioFormat?
    private var observers: [NSObjectProtocol] = []
    private var shouldPlay = false
    private var interrupted = false
    private var outputLatencySeconds = 0.0
    private var outputGraphConnected = false

    private func configureAudioSession() throws {
        // .playback already routes to Bluetooth A2DP automatically; passing
        // .allowBluetoothA2DP with .playback fails with OSStatus -50 on iOS.
        try audioSession.setCategory(.playback, mode: .default, options: [.mixWithOthers])
        try audioSession.setActive(true)
    }

    private func stopHardware() {
        guard let audioEngine, audioEngine.isRunning else { return }
        audioEngine.stop()
        delegate?.notifyAudioOutputInterrupted()
    }

    private func resetSourceNode() {
        guard let audioEngine, let sourceNode else { return }
        if audioEngine.isRunning {
            audioEngine.stop()
        }
        delegate?.notifyAudioOutputInterrupted()
        audioEngine.detach(sourceNode)
        self.sourceNode = nil
        outputFormat = nil
    }

    @discardableResult
    private func updateAudioEngine() -> Bool {
        guard let audioEngine, let delegate else { return false }
        guard shouldPlay, !interrupted else {
            stopHardware()
            return true
        }
        do {
            try configureAudioSession()
        } catch {
            playoutLog.error("audio session configuration failed: \(error.localizedDescription)")
            return false
        }

        if sourceNode == nil {
            let channels = AVAudioChannelCount(max(1, min(2, audioSession.outputNumberOfChannels)))
            guard let rtcFormat = AVAudioFormat(
                commonFormat: .pcmFormatInt16,
                sampleRate: audioSession.sampleRate,
                channels: channels,
                interleaved: true
            ) else {
                playoutLog.error("invalid audio output format")
                return false
            }

            guard let engineFormat = AVAudioFormat(
                standardFormatWithSampleRate: audioSession.sampleRate,
                channels: channels
            ) else { return false }
            let getPlayoutData = delegate.getPlayoutData
            let source = AVAudioSourceNode(format: rtcFormat) { isSilence, timestamp, frameCount, outputData in
                var flags: AudioUnitRenderActionFlags = []
                let status = getPlayoutData(&flags, timestamp, 0, frameCount, outputData)
                guard status == noErr else { return status }
                isSilence.pointee = ObjCBool(flags.contains(.unitRenderAction_OutputIsSilence))
                return noErr
            }
            audioEngine.attach(source)
            audioEngine.connect(source, to: audioEngine.mainMixerNode, format: engineFormat)
            if !outputGraphConnected {
                // Output-only chains can rate-convert into the output node. Leaving
                // this connection's format unset lets AVAudioEngine follow route
                // sample-rate and channel-count changes.
                audioEngine.connect(audioEngine.mainMixerNode, to: audioEngine.outputNode, format: nil)
                outputGraphConnected = true
            }
            sourceNode = source

            let changed = outputFormat != rtcFormat || outputLatencySeconds != audioSession.outputLatency
            outputFormat = rtcFormat
            outputLatencySeconds = audioSession.outputLatency
            if changed {
                delegate.notifyAudioOutputParametersChange()
            }
        }

        guard !audioEngine.isRunning else { return true }
        audioEngine.prepare()
        do {
            try audioEngine.start()
            return true
        } catch {
            playoutLog.error("audio engine start failed: \(error.localizedDescription)")
            return false
        }
    }

    private func observeAudioSession() {
        guard observers.isEmpty else { return }
        let center = NotificationCenter.default
        observers.append(center.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: audioSession,
            queue: nil
        ) { [weak self] notification in
            guard let self,
                  let raw = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? NSNumber,
                  let type = AVAudioSession.InterruptionType(rawValue: raw.uintValue) else { return }
            switch type {
            case .began:
                self.delegate?.dispatchAsync {
                    self.interrupted = true
                    self.stopHardware()
                }
            case .ended:
                self.delegate?.dispatchAsync {
                    self.interrupted = false
                    self.updateAudioEngine()
                }
            @unknown default:
                break
            }
        })
        observers.append(center.addObserver(
            forName: AVAudioSession.routeChangeNotification,
            object: audioSession,
            queue: nil
        ) { [weak self] _ in
            guard let self else { return }
            self.delegate?.dispatchAsync {
                self.resetSourceNode()
                self.updateAudioEngine()
            }
        })
        observers.append(center.addObserver(
            forName: AVAudioSession.mediaServicesWereResetNotification,
            object: audioSession,
            queue: nil
        ) { [weak self] _ in
            guard let self else { return }
            self.delegate?.dispatchAsync {
                self.resetSourceNode()
                self.updateAudioEngine()
            }
        })
        if let audioEngine {
            observers.append(center.addObserver(
                forName: .AVAudioEngineConfigurationChange,
                object: audioEngine,
                queue: nil
            ) { [weak self] _ in
                guard let self else { return }
                self.delegate?.dispatchAsync {
                    self.resetSourceNode()
                    self.updateAudioEngine()
                }
            })
        }
    }
}

extension PlayoutOnlyAudioDevice: RTCAudioDevice {
    var deviceInputSampleRate: Double { audioSession.sampleRate }
    var inputIOBufferDuration: TimeInterval { audioSession.ioBufferDuration }
    var inputNumberOfChannels: Int { 1 }
    var inputLatency: TimeInterval { 0 }

    var deviceOutputSampleRate: Double { outputFormat?.sampleRate ?? audioSession.sampleRate }
    var outputIOBufferDuration: TimeInterval { audioSession.ioBufferDuration }
    var outputNumberOfChannels: Int {
        Int(outputFormat?.channelCount ?? AVAudioChannelCount(max(1, min(2, audioSession.outputNumberOfChannels))))
    }
    var outputLatency: TimeInterval { outputLatencySeconds }

    var isInitialized: Bool { delegate != nil && audioEngine != nil }

    func initialize(with delegate: RTCAudioDeviceDelegate) -> Bool {
        guard self.delegate == nil else { return false }
        audioEngine = AVAudioEngine()
        self.delegate = delegate
        observeAudioSession()
        return true
    }

    func terminateDevice() -> Bool {
        shouldPlay = false
        stopHardware()
        resetSourceNode()
        audioEngine = nil
        outputGraphConnected = false
        delegate = nil
        for observer in observers { NotificationCenter.default.removeObserver(observer) }
        observers = []
        return true
    }

    var isPlayoutInitialized: Bool { isInitialized }
    func initializePlayout() -> Bool {
        guard isPlayoutInitialized else { return false }
        do {
            try configureAudioSession()
            let channels = AVAudioChannelCount(max(1, min(2, audioSession.outputNumberOfChannels)))
            outputFormat = AVAudioFormat(
                commonFormat: .pcmFormatInt16,
                sampleRate: audioSession.sampleRate,
                channels: channels,
                interleaved: true
            )
            outputLatencySeconds = audioSession.outputLatency
            return outputFormat != nil
        } catch {
            playoutLog.error("initialize playout failed: \(error.localizedDescription)")
            return false
        }
    }
    var isPlaying: Bool { shouldPlay }

    func startPlayout() -> Bool {
        shouldPlay = true
        let started = updateAudioEngine()
        if !started { playoutLog.error("start playout failed") }
        return started
    }

    func stopPlayout() -> Bool {
        shouldPlay = false
        stopHardware()
        return true
    }

    var isRecordingInitialized: Bool { false }
    func initializeRecording() -> Bool { false }
    var isRecording: Bool { false }
    func startRecording() -> Bool { false }
    func stopRecording() -> Bool { true }
}
