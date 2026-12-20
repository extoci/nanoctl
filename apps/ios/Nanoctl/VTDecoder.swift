import QuartzCore
import CoreMedia
import CoreVideo
import Foundation
import OSLog
import VideoToolbox

private let log = AppLogger(subsystem: "ai.nanoctl.viewer", category: "vtdecoder")

/// Low-latency VideoToolbox decoder fed whole Annex-B access units from the
/// `nanoctl.video.v1` data channels — the direct equivalent of the browser
/// viewer's WebCodecs `latencyMode: "realtime"` path, with no jitter buffer.
///
/// The decoder configures lazily from the first access unit carrying the
/// codec's parameter sets and reconfigures whenever they change (resize,
/// encoder reset). Decode errors invalidate the session and surface `onFault`
/// so the caller can request a fresh keyframe.
final class VTDecoder {
    enum Codec: String {
        case h264
        case hevc
        case av1
    }

    let codec: Codec
    /// Latest decoded frame, called on the decode callback queue.
    var onFrame: ((CVPixelBuffer) -> Void)?
    /// Decoder or bitstream failure; caller should drop deltas until a keyframe.
    var onFault: (() -> Void)?

    private let stateLock = NSLock()
    private var decodedCount = 0
    private var droppedCount = 0
    private var faultCount = 0

    private var session: VTDecompressionSession?
    private var av1Core: VTAV1CoreDecoder?
    private var format: CMFormatDescription?
    private(set) var parameters: [Data] = []
    private(set) var awaitingKeyframe = false
    let callbackState = VTDecoderCallbackState()
    private let maxInflight = 3
    private let canAcceptFormat: (VTDecompressionSession, CMFormatDescription) -> Bool

    var decoded: Int { stateLock.withLock { decodedCount } }
    var dropped: Int { stateLock.withLock { droppedCount } }
    var faults: Int { stateLock.withLock { faultCount } }

    init(
        codec: Codec,
        canAcceptFormat: @escaping (VTDecompressionSession, CMFormatDescription) -> Bool = {
            VTDecompressionSessionCanAcceptFormatDescription($0, formatDescription: $1)
        }
    ) {
        self.codec = codec
        self.canAcceptFormat = canAcceptFormat
    }

    deinit { invalidate() }

    func takeDecodeTimes() -> SampleWindow {
        (av1Core?.callbackState ?? callbackState).takeDecodeTimes()
    }

    /// Feeds one Annex-B access unit. `seq` drives presentation ordering and
    /// timestamps, mirroring the browser's `seq * 16_000` microseconds.
    func decode(_ au: Data, isKey: Bool, seq: UInt32) {
        if callbackState.takeFault() { fault() }
        if codec == .av1 {
            if av1Core == nil {
                let core = VTAV1CoreDecoder(maxInflight: maxInflight)
                core.onFrame = { [weak self] buffer, _ in
                    guard let self else { return }
                    self.stateLock.withLock { self.decodedCount += 1 }
                    self.onFrame?(buffer)
                }
                core.onFault = { [weak self] in
                    guard let self else { return }
                    self.stateLock.withLock { self.faultCount += 1 }
                    self.onFault?()
                }
                av1Core = core
            }
            if av1Core?.decode(au, timestamp: Int64(seq) * 16_000,
                               timescale: 1_000_000, isKey: isKey) != true {
                stateLock.withLock { droppedCount += 1 }
            }
            return
        }
        let nalRanges = Self.annexBNalRanges(au)
        let scan = Self.scanAVCC(au, ranges: nalRanges, codec: codec)
        let parameters = scan.parameters
        let merged = Self.mergeParameters(existing: self.parameters, incoming: parameters, codec: codec)
        // Most access units carry no parameter sets. Never allocate canonical
        // arrays for those frames; when sets do arrive, compare the small
        // rank-unique collection without sorting copies on the decode path.
        if !parameters.isEmpty && !sameParameterSets(merged, self.parameters) {
            self.parameters = merged
            format = nil
            if let session {
                // Parameter sets changed (resize/encoder reset/VUI update).
                // Reuse the existing session in-place when VideoToolbox accepts
                // the new format description; otherwise wait for a keyframe.
                guard let newFormat = Self.format(codec: codec, sets: merged) else {
                    fault()
                    return
                }
                if canAcceptFormat(session, newFormat) {
                    self.format = newFormat
                } else if !isKey {
                    fault()
                } else {
                    invalidate()
                    self.format = newFormat
                }
            } else if !isKey {
                fault()
            }
        }
        // Parameter-only packets must update the cached configuration before
        // this return. The next keyframe may carry no parameter sets.
        guard scan.outputLength > 0 else {
            stateLock.withLock { droppedCount += 1 }
            return
        }
        if !isKey && (awaitingKeyframe || session == nil) {
            if !awaitingKeyframe { fault() }
            stateLock.withLock { droppedCount += 1 }
            return
        }
        if session == nil {
            guard ensureSession(parameters: self.parameters, prebuiltFormat: format) else {
                fault()
                stateLock.withLock { droppedCount += 1 }
                return
            }
        }
        if callbackState.inflightCount > maxInflight && !isKey {
            stateLock.withLock { droppedCount += 1 }
            // The dropped delta is a reference-frame loss. Decode errors are
            // not the only resync trigger: silently continuing here would
            // smear every following delta until the next periodic keyframe.
            fault()
            return
        }
        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: scan.outputLength,
            blockAllocator: kCFAllocatorDefault, customBlockSource: nil,
            offsetToData: 0, dataLength: scan.outputLength, flags: CMBlockBufferFlags(kCMBlockBufferAssureMemoryNowFlag), blockBufferOut: &block
        ) == kCMBlockBufferNoErr, let block else { return }
        var blockPointer: UnsafeMutablePointer<CChar>?
        guard CMBlockBufferGetDataPointer(
            block, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: nil, dataPointerOut: &blockPointer
        ) == kCMBlockBufferNoErr, let blockPointer,
              Self.writeAVCC(au, ranges: nalRanges, codec: codec, destination: UnsafeMutableRawPointer(blockPointer),
                             capacity: scan.outputLength) == scan.outputLength,
              let format else { return }

        var timing = CMSampleTimingInfo(
            duration: CMTime.invalid,
            presentationTimeStamp: CMTime(value: Int64(seq) * 16_000, timescale: 1_000_000),
            decodeTimeStamp: CMTime.invalid
        )
        var sampleSize = scan.outputLength
        var sample: CMSampleBuffer?
        guard CMSampleBufferCreate(
            allocator: kCFAllocatorDefault, dataBuffer: block, dataReady: true,
            makeDataReadyCallback: nil, refcon: nil, formatDescription: format,
            sampleCount: 1, sampleTimingEntryCount: 1, sampleTimingArray: &timing,
            sampleSizeEntryCount: 1, sampleSizeArray: &sampleSize, sampleBufferOut: &sample
        ) == noErr, let sample else { return }
        // Present every frame as soon as it is decoded — never hold for reorder.
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true),
           CFArrayGetCount(attachments) > 0 {
            let first = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0),
                                      to: CFMutableDictionary.self)
            CFDictionarySetValue(first,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque())
        }

        var status = submitDecode(sample: sample, seq: seq, isKey: isKey, auBytes: au.count)
        if status == kVTInvalidSessionErr && isKey && !self.parameters.isEmpty {
            // App foregrounding or mediaserverd reset invalidates the session.
            // Rebuild immediately and retry this keyframe so we avoid waiting
            // an extra RTT for another IDR.
            let savedParameters = self.parameters
            invalidate()
            if ensureSession(parameters: savedParameters) {
                status = submitDecode(sample: sample, seq: seq, isKey: isKey, auBytes: au.count)
            }
        }
        if status != noErr {
            fault()
        } else if callbackState.takeFault() {
            fault()
        } else {
            awaitingKeyframe = false
        }
    }

    private func submitDecode(sample: CMSampleBuffer, seq: UInt32, isKey: Bool, auBytes: Int) -> OSStatus {
        let submitted = GamingProbe.shared.active ? CACurrentMediaTime() : 0
        let submitNs = DispatchTime.now().uptimeNanoseconds
        let codecName = codec.rawValue
        let decodeGeneration = callbackState.beginFrame()
        guard let session else {
            callbackState.finishFrame(generation: decodeGeneration)
            return kVTInvalidSessionErr
        }
        let status = VTDecompressionSessionDecodeFrame(
            session, sampleBuffer: sample,
            flags: [._EnableAsynchronousDecompression, ._1xRealTimePlayback],
            infoFlagsOut: nil
        ) { [weak self] status, _, buffer, presentation, _ in
            guard let self else { return }
            let decodeUs = Int((DispatchTime.now().uptimeNanoseconds - submitNs) / 1_000)
            self.callbackState.finishFrame(generation: decodeGeneration)
            // Ignore callbacks from invalidated sessions so their teardown
            // errors cannot poison a freshly recreated session.
            guard self.callbackState.isCurrentGeneration(decodeGeneration) else { return }
            guard status == noErr else {
                log.error("decode callback status=\(status)")
                if FlightRecorder.isEnabled {
                    FlightRecorder.shared.record(cat: "video", event: "video.decode_error", frameId: seq, fields: [
                        "codec": codecName,
                        "status": status,
                        "stage": "callback",
                    ])
                }
                // Invalidating here would wait on this very callback.
                self.callbackState.markFault(generation: decodeGeneration)
                return
            }
            guard let buffer else { return }
            let pts = presentation.isValid ? presentation.value : Int64(seq) * 16_000
            guard self.callbackState.acceptPresentation(generation: decodeGeneration, pts: pts, decodeUs: decodeUs) else { return }
            self.stateLock.withLock { self.decodedCount += 1 }
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "video", event: "video.decode_complete", frameId: seq, fields: [
                    "codec": codecName,
                    "keyframe": isKey,
                    "bytes": auBytes,
                    "decode_us": decodeUs,
                    "width": CVPixelBufferGetWidth(buffer),
                    "height": CVPixelBufferGetHeight(buffer),
                ])
            }
            GamingProbe.shared.decode(buffer, sequence: seq, submitted: submitted)
            self.onFrame?(buffer)
        }
        if status != noErr {
            callbackState.finishFrame(generation: decodeGeneration)
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "video", event: "video.decode_error", frameId: seq,
                    fields: ["codec": codecName, "status": status, "stage": "submit"])
            }
        }
        return status
    }

    func invalidate() {
        callbackState.invalidate {
            if let session { VTDecompressionSessionInvalidate(session) }
        }
        session = nil
        format = nil
        // Keep parameter sets for a recovery keyframe that omits them.
    }

    private func fault() {
        invalidate()
        awaitingKeyframe = true
        let count = stateLock.withLock { faultCount += 1; return faultCount }
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "video", event: "video.decode_reset",
                fields: ["codec": codec.rawValue, "faults": count])
        }
        onFault?()
    }

    private func ensureSession(parameters: [Data], prebuiltFormat: CMFormatDescription? = nil) -> Bool {
        // Reuse the stream's own parameter sets; fall back to the previous ones
        // when this access unit carried none.
        let sets = parameters.isEmpty ? self.parameters : parameters
        guard !sets.isEmpty, let format = prebuiltFormat ?? Self.format(codec: codec, sets: sets) else {
            return false
        }
        self.format = format
        self.parameters = sets
        var session: VTDecompressionSession?
        let attributes: [CFString: Any] = [
            kCVPixelBufferMetalCompatibilityKey: true,
        ]
        let status = VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault, formatDescription: format,
            decoderSpecification: nil, imageBufferAttributes: attributes as CFDictionary,
            outputCallback: nil, decompressionSessionOut: &session
        )
        guard status == noErr, let session else {
            log.error("session create status=\(status)")
            return false
        }
        VTSessionSetProperty(session, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        self.session = session
        return true
    }

    /// Merges incoming parameter sets into `existing` by NAL unit type so a
    /// partial update (e.g. a new PPS without resending SPS) preserves the
    /// remaining active parameter sets.
    static func mergeParameters(existing: [Data], incoming: [Data], codec: Codec) -> [Data] {
        guard !incoming.isEmpty else { return existing }
        var merged = existing
        for nal in incoming {
            let rank = parameterSetRank(nal, codec: codec)
            merged.removeAll { parameterSetRank($0, codec: codec) == rank }
            merged.append(nal)
        }
        return merged
    }

    private static func parameterSetRank(_ set: Data, codec: Codec) -> Int {
        guard let first = set.first else { return Int.max }
        if codec == .h264 {
            switch first & 0x1f {
            case 7: return 0
            case 8: return 1
            default: return Int.max
            }
        }
        switch (first >> 1) & 0x3f {
        case 32: return 0
        case 33: return 1
        case 34: return 2
        default: return Int.max
        }
    }

    /// Order-independent equality for parameter sets. `mergeParameters`
    /// keeps at most one NAL of each parameter-set rank, so a nested rank
    /// lookup over two or three entries replaces the old per-frame sorted-copy
    /// comparison without changing ordering semantics.
    private func sameParameterSets(_ lhs: [Data], _ rhs: [Data]) -> Bool {
        guard lhs.count == rhs.count else { return false }
        for set in lhs {
            let rank = Self.parameterSetRank(set, codec: codec)
            guard let match = rhs.first(where: { Self.parameterSetRank($0, codec: codec) == rank }),
                  match == set else { return false }
        }
        return true
    }

    /// Builds a format description from the codec's parameter sets.
    private static func format(codec: Codec, sets: [Data]) -> CMFormatDescription? {
        var format: CMFormatDescription?
        let ordered = sets.sorted { parameterSetRank($0, codec: codec) < parameterSetRank($1, codec: codec) }
        log.info("format: \(ordered.count) sets")
        let status = ordered.withParameterSets { pointers, sizes in
            guard let pointers, let sizes else { return OSStatus(-1) }
            switch codec {
            case .h264:
                guard ordered.count >= 2 else { return OSStatus(-1) }
                return CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    allocator: kCFAllocatorDefault, parameterSetCount: ordered.count,
                    parameterSetPointers: pointers, parameterSetSizes: sizes,
                    nalUnitHeaderLength: 4, formatDescriptionOut: &format)
            case .av1:
                // AV1 never takes the Annex-B parameter-set path; VTAV1CoreDecoder
                // builds its format description from the sequence header OBU.
                return OSStatus(-1)
            case .hevc:
                guard ordered.count >= 3 else { return OSStatus(-1) }
                return CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    allocator: kCFAllocatorDefault, parameterSetCount: ordered.count,
                    parameterSetPointers: pointers, parameterSetSizes: sizes,
                    nalUnitHeaderLength: 4, extensions: nil, formatDescriptionOut: &format)
            }
        }
        if status != noErr { log.error("format create status=\(status)") }
        return status == noErr ? format : nil
    }

    private static let fastAnnexB = ProcessInfo.processInfo.environment["NANOCTL_FAST_ANNEX_B"] == "1"

    /// Locates the byte ranges of NAL units in an Annex-B access unit without
    /// allocating per-NAL `Data` copies.
    static func annexBNalRanges(_ au: Data) -> [Range<Int>] {
        annexBNalRanges(au, fastScan: fastAnnexB)
    }

    static func annexBNalRanges(_ au: Data, fastScan: Bool) -> [Range<Int>] {
        fastScan ? fastNalRanges(au) : scalarNalRanges(au)
    }

    private static func fastNalRanges(_ au: Data) -> [Range<Int>] {
        au.withUnsafeBytes { raw in
            var ranges: [Range<Int>] = []
            var start: Int?
            var i = 0
            while i + 2 < raw.count {
                // Both prefixes contain 00 00 01. Include the next byte so
                // the last candidate in each block can span the boundary.
                if raw.count - i >= 17 {
                    let a = raw.loadUnaligned(fromByteOffset: i, as: SIMD16<UInt8>.self)
                    let b = raw.loadUnaligned(fromByteOffset: i + 1, as: SIMD16<UInt8>.self)
                    if (a | b).min() != 0 {
                        i += 16
                        continue
                    }
                }
                let end = min(i + 16, raw.count - 2)
                while i < end {
                    if raw[i] == 0 && raw[i + 1] == 0 && raw[i + 2] == 1 {
                        if let from = start {
                            // Include a preceding zero in the four-byte prefix.
                            let to = i > from && raw[i - 1] == 0 ? i - 1 : i
                            if from < to { ranges.append(from..<to) }
                        }
                        i += 3
                        start = i
                    } else {
                        i += 1
                    }
                }
            }
            if let from = start, from < raw.count { ranges.append(from..<raw.count) }
            return ranges
        }
    }

    private static func scalarNalRanges(_ au: Data) -> [Range<Int>] {
        var ranges: [Range<Int>] = []
        au.withUnsafeBytes { raw in
            let bytes = raw.bindMemory(to: UInt8.self)
            var i = 0
            var start: Int?
            while i + 2 < bytes.count {
                if bytes[i] == 0 && bytes[i + 1] == 0 {
                    let head: Int
                    if bytes[i + 2] == 1 {
                        head = 3
                    } else if bytes[i + 2] == 0 && i + 3 < bytes.count && bytes[i + 3] == 1 {
                        head = 4
                    } else {
                        i += 1
                        continue
                    }
                    if let from = start, i > from {
                        ranges.append(from..<i)
                    }
                    start = i + head
                    i += head
                } else {
                    i += 1
                }
            }
            if let from = start, bytes.count > from {
                ranges.append(from..<bytes.count)
            }
        }
        return ranges
    }

    /// Splits an Annex-B access unit into its NAL units.
    static func annexBNals(_ au: Data) -> [Data] {
        let ranges = annexBNalRanges(au)
        guard !ranges.isEmpty else { return [] }
        return au.withUnsafeBytes { raw in
            let bytes = raw.bindMemory(to: UInt8.self)
            return ranges.map { Data(bytes[$0]) }
        }
    }

    /// Sniffs the codec from an access unit's own parameter-set NAL headers.
    /// SDP negotiation only says which codecs were offered; the bitstream does
    /// not lie. Parameter-set types are disjoint between the two codecs, so a
    /// match on one side rules the other out.
    static func detectCodec(_ au: Data) -> Codec? {
        var h264 = false
        var hevc = false
        let ranges = annexBNalRanges(au)
        au.withUnsafeBytes { raw in
            let bytes = raw.bindMemory(to: UInt8.self)
            for range in ranges where !range.isEmpty {
                let header = bytes[range.lowerBound]
                switch header & 0x1f {
                case 7, 8: h264 = true // H.264 SPS/PPS
                default: break
                }
                switch (header >> 1) & 0x3f {
                case 32, 33, 34: hevc = true // HEVC VPS/SPS/PPS
                default: break
                }
            }
        }
        // AV1 low-overhead OBUs tile the temporal unit exactly with explicit
        // sizes; Annex-B streams essentially never do. Check it first because
        // AV1 payloads may legitimately contain 00 00 01 byte patterns.
        let obus = AV1Bitstream.obus(au)
        if let last = obus.last, last.range.upperBound == au.endIndex,
           obus.contains(where: { $0.type == 1 }),
           obus.contains(where: { $0.type == 3 || $0.type == 6 }) {
            return .av1
        }
        if hevc && !h264 { return .hevc }
        if h264 { return .h264 }
        return nil
    }

    private static func nalType(_ header: UInt8, codec: Codec) -> UInt8 {
        codec == .h264 ? header & 0x1f : (header >> 1) & 0x3f
    }

    private static func isParameterSet(_ type: UInt8, codec: Codec) -> Bool {
        codec == .h264 ? (type == 7 || type == 8) : (type == 32 || type == 33 || type == 34)
    }

    /// Scans an Annex-B access unit once, collecting parameter sets and the
    /// exact AVCC payload size. The production decode path uses that size to
    /// write directly into CMBlockBuffer memory instead of building a temporary
    /// `Data` and copying it a second time.
    private static func scanAVCC(
        _ au: Data,
        ranges: [Range<Int>],
        codec: Codec,
        existingParameters: [Data] = []
    ) -> (parameters: [Data], outputLength: Int) {
        guard codec != .av1, !ranges.isEmpty else { return (existingParameters, 0) }
        var parameters = existingParameters
        var outputLength = 0
        au.withUnsafeBytes { raw in
            let bytes = raw.bindMemory(to: UInt8.self)
            for range in ranges where !range.isEmpty {
                let type = nalType(bytes[range.lowerBound], codec: codec)
                if isParameterSet(type, codec: codec) {
                    parameters.removeAll { nalType($0[$0.startIndex], codec: codec) == type }
                    parameters.append(Data(bytes[range]))
                } else {
                    outputLength += 4 + range.count
                }
            }
        }
        return (parameters, outputLength)
    }

    /// Writes 4-byte length-prefixed AVCC payload NAL units into caller-owned
    /// contiguous memory. `capacity` must be the exact size from `scanAVCC`;
    /// the caller validates the returned byte count before use.
    private static func writeAVCC(
        _ au: Data,
        ranges: [Range<Int>],
        codec: Codec,
        destination: UnsafeMutableRawPointer,
        capacity: Int
    ) -> Int? {
        var output = 0
        au.withUnsafeBytes { raw in
            let bytes = raw.bindMemory(to: UInt8.self)
            guard let source = bytes.baseAddress else { return }
            for range in ranges where !range.isEmpty {
                let type = nalType(bytes[range.lowerBound], codec: codec)
                guard !isParameterSet(type, codec: codec) else { continue }
                guard output + 4 + range.count <= capacity else { return }
                var length = UInt32(range.count).bigEndian
                withUnsafeBytes(of: &length) {
                    guard let base = $0.baseAddress else { return }
                    destination.advanced(by: output).copyMemory(from: base, byteCount: 4)
                }
                output += 4
                destination.advanced(by: output).copyMemory(
                    from: source.advanced(by: range.lowerBound),
                    byteCount: range.count
                )
                output += range.count
            }
        }
        return output == capacity ? output : nil
    }

    /// Converts an Annex-B access unit to the 4-byte length-prefixed framing
    /// VTDecompressionSession consumes, collecting parameter-set NAL units.
    /// Kept as a small allocation-independent-testable wrapper; the decode hot
    /// path uses `writeAVCC` directly into CMBlockBuffer memory.
    static func avcc(_ au: Data, codec: Codec, parameters: inout [Data]) -> Data? {
        let ranges = annexBNalRanges(au)
        let scan = scanAVCC(au, ranges: ranges, codec: codec, existingParameters: parameters)
        parameters = scan.parameters
        guard scan.outputLength > 0 else { return nil }
        var out = Data(count: scan.outputLength)
        let written = out.withUnsafeMutableBytes { raw -> Int? in
            guard let base = raw.baseAddress else { return nil }
            return writeAVCC(au, ranges: ranges, codec: codec, destination: base, capacity: scan.outputLength)
        }
        return written == scan.outputLength ? out : nil
    }
}

/// Callback state shared by both VideoToolbox decode paths. Session teardown
/// can invoke callbacks synchronously, so retire their generation first.
final class VTDecoderCallbackState {
    private let stateLock = NSLock()
    private var generation = 0
    private var inflight = 0
    private var faultPending = false
    private var lastPresentedPts: Int64?
    private var decodeTimes = SampleWindow()

    func takeDecodeTimes() -> SampleWindow {
        stateLock.withLock { decodeTimes.drain() }
    }

    var inflightCount: Int { stateLock.withLock { inflight } }

    func beginFrame() -> Int {
        stateLock.withLock {
            inflight += 1
            return generation
        }
    }

    func finishFrame(generation: Int) {
        stateLock.withLock {
            guard self.generation == generation else { return }
            inflight -= 1
        }
    }

    func isCurrentGeneration(_ generation: Int) -> Bool {
        stateLock.withLock { self.generation == generation }
    }

    /// Rejects out-of-order decode callbacks whose presentation timestamp is
    /// older than the latest frame already presented in this generation.
    func acceptPresentation(generation: Int, pts: Int64?, decodeUs: Int) -> Bool {
        stateLock.withLock {
            guard self.generation == generation else { return false }
            if let pts {
                if let last = lastPresentedPts, pts < last { return false }
                lastPresentedPts = pts
            }
            decodeTimes.add(decodeUs)
            return true
        }
    }

    func markFault(generation: Int) {
        stateLock.withLock {
            guard self.generation == generation else { return }
            faultPending = true
        }
    }

    func takeFault() -> Bool {
        stateLock.withLock {
            let faulted = faultPending
            faultPending = false
            return faulted
        }
    }

    func invalidate(_ teardown: () -> Void) {
        stateLock.withLock {
            generation += 1
            inflight = 0
            faultPending = false
            lastPresentedPts = nil
        }
        // Never hold stateLock while VideoToolbox waits for its callbacks.
        teardown()
    }
}

private extension Array where Element == Data {
    /// Calls `body` with the parameter-set pointers and sizes. `NSData` keeps
    /// the backing storage alive and stable for the duration of the call.
    func withParameterSets<T>(
        _ body: (UnsafePointer<UnsafePointer<UInt8>>?, UnsafePointer<Int>?) -> T
    ) -> T {
        let storage = map { $0 as NSData }
        var pointers = storage.map { $0.bytes.assumingMemoryBound(to: UInt8.self) }
        var sizes = storage.map(\.count)
        return pointers.withUnsafeBufferPointer { p in
            sizes.withUnsafeBufferPointer { s in
                body(p.baseAddress, s.baseAddress)
            }
        }
    }
}
