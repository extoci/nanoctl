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
    private var format: CMFormatDescription?
    private let stateLock = NSLock()
    private var callbackFaulted = false
    private var decodedCount = 0
    private var droppedCount = 0
    private var faultCount = 0
    private var inflight = 0
    private var generation = 0
    private let maxInflight: Int?

    init(maxInflight: Int? = nil) { self.maxInflight = maxInflight }

    deinit { invalidate() }

    /// Feeds one temporal unit in the AV1 low-overhead bitstream format.
    /// Returns false when the frame could not be accepted; callback failures
    /// are reported here on the next frame because VideoToolbox cannot be
    /// invalidated from inside its own callback.
    @discardableResult
    func decode(_ data: Data, timestamp: Int64, timescale: CMTimeScale, isKey: Bool = false) -> Bool {
        if takeCallbackFault() {
            return fault()
        }
        guard !data.isEmpty else { return false }
        if let discovered = AV1Bitstream.formatDescription(data),
           !(format.map({ CMFormatDescriptionEqual($0, otherFormatDescription: discovered) }) ?? false) {
            if let session, VTDecompressionSessionCanAcceptFormatDescription(session, formatDescription: discovered) {
                format = discovered
            } else {
                invalidate()
                format = discovered
            }
        }
        if session == nil {
            guard let format, createSession(format: format) else { return fault() }
        }
        if let maxInflight, inflightCount() > maxInflight, !isKey {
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
        var sizes = [data.count]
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
            sampleSizeArray: &sizes,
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

        var status = submitDecode(sample: sample)
        if status == kVTInvalidSessionErr && isKey {
            let savedFormat = format
            invalidate()
            self.format = savedFormat
            if createSession(format: savedFormat) {
                status = submitDecode(sample: sample)
            }
        }
        if status != noErr {
            av1Log.error("AV1 decode submit status=\(status)")
            return fault()
        }
        if takeCallbackFault() {
            return fault()
        }
        return true
    }

    private func submitDecode(sample: CMSampleBuffer) -> OSStatus {
        let decodeGeneration = generationValue()
        incrementInflight()
        guard let session else {
            decrementInflight(generation: decodeGeneration)
            return kVTInvalidSessionErr
        }
        let status = VTDecompressionSessionDecodeFrame(
            session,
            sampleBuffer: sample,
            flags: [._EnableAsynchronousDecompression, ._1xRealTimePlayback],
            infoFlagsOut: nil
        ) { [weak self] status, _, imageBuffer, presentation, _ in
            guard let self else { return }
            self.decrementInflight(generation: decodeGeneration)
            guard self.isCurrentGeneration(decodeGeneration) else { return }
            guard status == noErr else {
                av1Log.error("AV1 decode callback status=\(status)")
                self.markCallbackFault()
                return
            }
            guard let imageBuffer else { return }
            self.stateLock.withLock { self.decodedCount += 1 }
            self.onFrame?(imageBuffer, presentation)
        }
        if status != noErr {
            decrementInflight(generation: decodeGeneration)
        }
        return status
    }

    func invalidate() {
        if let session { VTDecompressionSessionInvalidate(session) }
        session = nil
        format = nil
        stateLock.withLock {
            generation += 1
            inflight = 0
        }
    }

    private func fault() -> Bool {
        stateLock.withLock {
            callbackFaulted = false
            faultCount += 1
        }
        invalidate()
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

    private func takeCallbackFault() -> Bool {
        stateLock.withLock {
            let faulted = callbackFaulted
            callbackFaulted = false
            return faulted
        }
    }

    private func markCallbackFault() {
        stateLock.withLock { callbackFaulted = true }
    }

    private func incrementInflight() {
        stateLock.withLock { inflight += 1 }
    }

    private func decrementInflight(generation: Int) {
        stateLock.withLock {
            guard self.generation == generation else { return }
            inflight -= 1
        }
    }

    private func inflightCount() -> Int {
        stateLock.withLock { inflight }
    }

    private func generationValue() -> Int {
        stateLock.withLock { generation }
    }

    private func isCurrentGeneration(_ generation: Int) -> Bool {
        stateLock.withLock { self.generation == generation }
    }
}

/// VideoToolbox AV1 decoder plugged into libwebrtc's RTP decode pipeline.
/// stasel's bundled AV1 decoder is dav1d (software); on devices with an AV1
/// decoder block this keeps AV1 viable without paying the CPU and latency cost
/// of software 4K decode.
