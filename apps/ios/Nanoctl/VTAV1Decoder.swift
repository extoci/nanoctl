import QuartzCore
import CoreMedia
import CoreVideo
import Foundation
import OSLog
import VideoToolbox

private let av1Log = AppLogger(subsystem: "ai.nanoctl.viewer", category: "vtav1")

/// Low-overhead-OBU AV1 decoder backed by VideoToolbox. The same core serves
/// the jitter-buffered RTP decoder and nanoctl's direct data-channel path.
final class VTAV1CoreDecoder {
    /// Some Simulator runtimes report AV1 hardware support while omitting the
    /// decoder itself, so probe session creation with a known sequence header.
    static let videoToolboxAvailable: Bool = {
        if #available(iOS 26.2, *) {
            VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_AV1)
        }
        guard VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1) else { return false }
        let bytes: [UInt8] = [
            0x12, 0x00,
            0x0a, 0x0b,
            0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
        ]
        guard let format = AV1Bitstream.formatDescription(Data(bytes)) else { return false }
        var session: VTDecompressionSession?
        let status = VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            formatDescription: format,
            decoderSpecification: nil,
            imageBufferAttributes: nil,
            outputCallback: nil,
            decompressionSessionOut: &session
        )
        if let session { VTDecompressionSessionInvalidate(session) }
        return status == noErr && session != nil
    }()

    /// Decoded image and the presentation timestamp supplied to `decode`.
    var onFrame: ((CVPixelBuffer, CMTime) -> Void)?
    /// Decoder or bitstream failure. The caller should resynchronize from a keyframe.
    var onFault: (() -> Void)?

    var decoded: Int { stateLock.withLock { decodedCount } }
    var dropped: Int { stateLock.withLock { droppedCount } }
    var faults: Int { stateLock.withLock { faultCount } }

    private var session: VTDecompressionSession?
    private(set) var format: CMFormatDescription?
    private(set) var awaitingKeyframe = false
    let callbackState = VTDecoderCallbackState()
    private let stateLock = NSLock()
    private var decodedCount = 0
    private var droppedCount = 0
    private var faultCount = 0
    private let maxInflight: Int?

    init(maxInflight: Int? = nil) { self.maxInflight = maxInflight }

    deinit { invalidate() }

    /// Feeds one temporal unit in the AV1 low-overhead bitstream format.
    /// Returns false when the frame could not be accepted; callback failures
    /// are reported here on the next frame because VideoToolbox cannot be
    /// invalidated from inside its own callback.
    @discardableResult
    func decode(_ data: Data, timestamp: Int64, timescale: CMTimeScale, isKey: Bool = false) -> Bool {
        if callbackState.takeFault() { fault() }
        guard !data.isEmpty else { return false }
        if let discovered = AV1Bitstream.formatDescription(data),
           !(format.map({ CMFormatDescriptionEqual($0, otherFormatDescription: discovered) }) ?? false) {
            if let session, VTDecompressionSessionCanAcceptFormatDescription(session, formatDescription: discovered) {
                format = discovered
            } else {
                invalidate()
                format = discovered
                if !isKey { return fault() }
            }
        }
        if !isKey && (awaitingKeyframe || session == nil) {
            if !awaitingKeyframe { fault() }
            return false
        }
        if session == nil {
            guard let format, createSession(format: format) else { return fault() }
        }
        if let maxInflight, callbackState.inflightCount > maxInflight, !isKey {
            stateLock.withLock { droppedCount += 1 }
            // A dropped delta breaks the reference chain just like packet loss.
            // Resynchronize instead of smearing every following frame.
            return fault()
        }
        guard session != nil, let format else { return false }

        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault,
            memoryBlock: nil,
            blockLength: data.count,
            blockAllocator: kCFAllocatorDefault,
            customBlockSource: nil,
            offsetToData: 0,
            dataLength: data.count,
            flags: 0,
            blockBufferOut: &block
        ) == kCMBlockBufferNoErr, let block else { return fault() }
        let copied = data.withUnsafeBytes { raw -> OSStatus in
            guard let base = raw.baseAddress else { return -1 }
            return CMBlockBufferReplaceDataBytes(
                with: base,
                blockBuffer: block,
                offsetIntoDestination: 0,
                dataLength: data.count
            )
        }
        guard copied == kCMBlockBufferNoErr else { return fault() }

        var timing = CMSampleTimingInfo(
            duration: CMTime.invalid,
            presentationTimeStamp: CMTime(value: timestamp, timescale: timescale),
            decodeTimeStamp: CMTime.invalid
        )
        var sampleSize = data.count
        var sample: CMSampleBuffer?
        guard CMSampleBufferCreate(
            allocator: kCFAllocatorDefault,
            dataBuffer: block,
            dataReady: true,
            makeDataReadyCallback: nil,
            refcon: nil,
            formatDescription: format,
            sampleCount: 1,
            sampleTimingEntryCount: 1,
            sampleTimingArray: &timing,
            sampleSizeEntryCount: 1,
            sampleSizeArray: &sampleSize,
            sampleBufferOut: &sample
        ) == noErr, let sample else { return fault() }
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true),
           CFArrayGetCount(attachments) > 0 {
            let first = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                first,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
        }

        var status = submitDecode(sample: sample, isKey: isKey, auBytes: data.count)
        if status == kVTInvalidSessionErr && isKey {
            let savedFormat = format
            invalidate()
            self.format = savedFormat
            if createSession(format: savedFormat) {
                status = submitDecode(sample: sample, isKey: isKey, auBytes: data.count)
            }
        }
        if status != noErr {
            av1Log.error("AV1 decode submit status=\(status)")
            return fault()
        }
        if callbackState.takeFault() {
            return fault()
        }
        awaitingKeyframe = false
        return true
    }

    private func submitDecode(sample: CMSampleBuffer, isKey: Bool, auBytes: Int) -> OSStatus {
        let submitted = GamingProbe.shared.active ? CACurrentMediaTime() : 0
        let submitNs = DispatchTime.now().uptimeNanoseconds
        let decodeGeneration = callbackState.beginFrame()
        guard let session else {
            callbackState.finishFrame(generation: decodeGeneration)
            return kVTInvalidSessionErr
        }
        let status = VTDecompressionSessionDecodeFrame(
            session,
            sampleBuffer: sample,
            flags: [._EnableAsynchronousDecompression, ._1xRealTimePlayback],
            infoFlagsOut: nil
        ) { [weak self] status, _, imageBuffer, presentation, _ in
            guard let self else { return }
            let decodeUs = Int((DispatchTime.now().uptimeNanoseconds - submitNs) / 1_000)
            self.callbackState.finishFrame(generation: decodeGeneration)
            guard self.callbackState.isCurrentGeneration(decodeGeneration) else { return }
            guard status == noErr else {
                av1Log.error("AV1 decode callback status=\(status)")
                if FlightRecorder.isEnabled {
                    FlightRecorder.shared.record(cat: "video", event: "video.decode_error",
                        fields: ["codec": "av1", "status": status, "stage": "callback"])
                }
                self.callbackState.markFault(generation: decodeGeneration)
                return
            }
            guard let imageBuffer else { return }
            let pts = presentation.isValid ? presentation.value : nil
            guard self.callbackState.acceptPresentation(generation: decodeGeneration, pts: pts, decodeUs: decodeUs) else { return }
            self.stateLock.withLock { self.decodedCount += 1 }
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "video", event: "video.decode_complete", fields: [
                    "codec": "av1", "keyframe": isKey, "bytes": auBytes,
                    "decode_us": decodeUs,
                    "width": CVPixelBufferGetWidth(imageBuffer), "height": CVPixelBufferGetHeight(imageBuffer),
                ])
            }
            if submitted > 0, presentation.isValid, presentation.timescale == 1_000_000,
               let seq = UInt32(exactly: presentation.value / 16_000) {
                GamingProbe.shared.decode(imageBuffer, sequence: seq, submitted: submitted)
            }
            self.onFrame?(imageBuffer, presentation)
        }
        if status != noErr {
            callbackState.finishFrame(generation: decodeGeneration)
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "video", event: "video.decode_error",
                    fields: ["codec": "av1", "status": status, "stage": "submit"])
            }
        }
        return status
    }

    func invalidate() {
        callbackState.invalidate {
            if let session { VTDecompressionSessionInvalidate(session) }
        }
        session = nil
        // Keep the sequence format for a recovery keyframe that omits it.
    }

    @discardableResult
    private func fault() -> Bool {
        invalidate()
        awaitingKeyframe = true
        let count = stateLock.withLock { faultCount += 1; return faultCount }
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "video", event: "video.decode_reset",
                fields: ["codec": "av1", "faults": count])
        }
        onFault?()
        return false
    }

    private func createSession(format: CMFormatDescription) -> Bool {
        if #available(iOS 26.2, *) {
            VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_AV1)
        }
        var session: VTDecompressionSession?
        let attributes: [CFString: Any] = [kCVPixelBufferMetalCompatibilityKey: true]
        let status = VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            formatDescription: format,
            decoderSpecification: nil,
            imageBufferAttributes: attributes as CFDictionary,
            outputCallback: nil,
            decompressionSessionOut: &session
        )
        guard status == noErr, let session else {
            av1Log.error("AV1 session create status=\(status)")
            return false
        }
        VTSessionSetProperty(session, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        self.session = session
        return true
    }
}

/// VideoToolbox AV1 decoder plugged into libwebrtc's RTP decode pipeline.
/// stasel's bundled AV1 decoder is dav1d (software); on devices with an AV1
/// decoder block this keeps AV1 viable without paying the CPU and latency cost
/// of software 4K decode.
