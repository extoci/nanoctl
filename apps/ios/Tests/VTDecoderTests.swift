import CoreMedia
import CoreVideo
import XCTest
@testable import Nanoctl

final class VTDecoderTests: XCTestCase {
    func testTeardownCallbacksCannotFaultTheReplacementGeneration() {
        let state = VTDecoderCallbackState()
        let retired = state.beginFrame()
        state.markFault(generation: retired)

        state.invalidate {
            // VideoToolbox can invoke an old callback inside invalidate.
            XCTAssertFalse(state.isCurrentGeneration(retired))
            state.finishFrame(generation: retired)
            state.markFault(generation: retired)
        }
        XCTAssertFalse(state.takeFault())
        XCTAssertEqual(state.inflightCount, 0)

        let replacement = state.beginFrame()
        XCTAssertNotEqual(retired, replacement)
        state.finishFrame(generation: retired)
        state.markFault(generation: retired)
        XCTAssertEqual(state.inflightCount, 1)
        XCTAssertFalse(state.takeFault())

        state.markFault(generation: replacement)
        XCTAssertTrue(state.takeFault())
        state.finishFrame(generation: replacement)
        XCTAssertEqual(state.inflightCount, 0)
    }

    func testCallbackThatPassedGenerationCheckCannotFaultAfterInvalidation() {
        let state = VTDecoderCallbackState()
        let retired = state.beginFrame()
        XCTAssertTrue(state.isCurrentGeneration(retired))
        // Model invalidation between the callback's check and fault write.
        state.invalidate {}
        state.markFault(generation: retired)
        XCTAssertFalse(state.takeFault())
    }


    func testOutOfOrderCallbacksNeverMovePresentationBackward() {
        let state = VTDecoderCallbackState()
        let older = state.beginFrame()
        let newer = state.beginFrame()
        XCTAssertTrue(state.acceptPresentation(generation: newer, pts: 32_000, decodeUs: 400))
        XCTAssertFalse(state.acceptPresentation(generation: older, pts: 16_000, decodeUs: 20000))
        XCTAssertTrue(state.acceptPresentation(generation: newer, pts: 48_000, decodeUs: 600))
        XCTAssertEqual(state.takeDecodeTimes().summary, "n=2 avg=500 max=600")
        XCTAssertEqual(state.takeDecodeTimes().count, 0)
        state.finishFrame(generation: older)
        state.finishFrame(generation: newer)
    }

    func testAV1ParserAcceptsNonZeroDataSliceIndices() throws {
        let temporalUnit: [UInt8] = [
            0x12, 0x00,
            0x0a, 0x0b,
            0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
        ]
        var packet = Data([0, 0, 0, 0, 7])
        packet.append(contentsOf: temporalUnit)
        let slice = packet[5..<packet.endIndex]
        let obus = AV1Bitstream.obus(slice)
        XCTAssertEqual(obus.count, 2)
        XCTAssertEqual(obus.last?.range.upperBound, slice.endIndex)
        XCTAssertNotNil(AV1Bitstream.formatDescription(slice))
    }

    func testParameterOnlyPacketsMergeBeforeAnySessionExists() {
        let decoder = VTDecoder(codec: .hevc)
        let vps: [UInt8] = [0x40, 0x01, 0x0c]
        let sps: [UInt8] = [0x42, 0x01, 0x01]
        let pps: [UInt8] = [0x44, 0x01, 0xc1]
        decoder.decode(annexB(vps), isKey: false, seq: 0)
        decoder.decode(annexB(sps, pps), isKey: false, seq: 1)
        XCTAssertEqual(Set(decoder.parameters), Set([Data(vps), Data(sps), Data(pps)]))
        XCTAssertTrue(decoder.awaitingKeyframe)
        XCTAssertEqual(decoder.callbackState.inflightCount, 0)
    }

    func testH264ParameterOnlyChangeInvalidatesAndRetainsOtherParameters() throws {
        try assertH264FormatChangeRequiresKeyframe(parameterOnly: true)
    }

    func testH264FormatChangeOnDeltaRequiresKeyframe() throws {
        try assertH264FormatChangeRequiresKeyframe(parameterOnly: false)
    }

    private func assertH264FormatChangeRequiresKeyframe(parameterOnly: Bool) throws {
        // Force VideoToolbox's format-rejection path independently of which
        // format changes a particular simulator decoder accepts in place.
        let decoder = VTDecoder(codec: .h264, canAcceptFormat: { _, _ in false })
        let initial = expectation(description: "initial H264 keyframe decoded")
        decoder.onFrame = { _ in initial.fulfill() }
        var requests = 0
        decoder.onFault = { requests += 1 }
        decoder.decode(UDPVideoFixture.frames[0], isKey: true, seq: 0)
        wait(for: [initial], timeout: 5)
        XCTAssertEqual(requests, 0)

        let nals = VTDecoder.annexBNals(UDPVideoFixture.frames[0])
        var sps = try XCTUnwrap(nals.first { $0.first == 0x67 })
        let pps = try XCTUnwrap(nals.first { $0.first == 0x68 })
        sps[3] = 0x0b // Change level_idc from 1.0 to 1.1; keep the picture format.
        var update = annexB(Array(sps))
        if !parameterOnly { update.append(UDPVideoFixture.frames[1]) }
        let retired = decoder.callbackState.beginFrame()
        decoder.decode(update, isKey: false, seq: 1)

        XCTAssertEqual(Set(decoder.parameters), Set([sps, pps]))
        XCTAssertFalse(decoder.callbackState.isCurrentGeneration(retired))
        XCTAssertTrue(decoder.awaitingKeyframe)
        XCTAssertEqual(requests, 1)
        XCTAssertEqual(decoder.callbackState.inflightCount, 0)
        decoder.decode(UDPVideoFixture.frames[1], isKey: false, seq: 2)
        XCTAssertEqual(requests, 1)
        XCTAssertTrue(decoder.awaitingKeyframe)
        XCTAssertEqual(decoder.decoded, 1)

        // The replacement keyframe omits SPS/PPS. Recovery must use the merge.
        let key = try XCTUnwrap(nals.first { $0.first == 0x65 })
        let recovered = expectation(description: "keyframe and dependent frame decoded after recovery")
        recovered.expectedFulfillmentCount = 2
        decoder.onFrame = { _ in recovered.fulfill() }
        decoder.decode(annexB(Array(key)), isKey: true, seq: 3)
        XCTAssertFalse(decoder.awaitingKeyframe)
        XCTAssertEqual(Set(decoder.parameters), Set([sps, pps]))
        decoder.decode(UDPVideoFixture.frames[1], isKey: false, seq: 4)
        wait(for: [recovered], timeout: 5)
        XCTAssertEqual(requests, 1)
        XCTAssertEqual(decoder.decoded, 3)
    }

    func testAV1FormatChangeOnDeltaRequestsRecoveryAndRetainsFormat() throws {
        let decoder = VTAV1CoreDecoder()
        var requests = 0
        decoder.onFault = { requests += 1 }
        for width in [64, 128] {
            let payload = av1ReducedStillSequenceHeader(
                profile: 0, width: width, height: 64,
                primaries: 1, transfer: 1, matrix: 1, colorRangeBit: 0
            )
            var data = Data([0x0a, UInt8(payload.count)])
            data.append(payload)
            XCTAssertFalse(decoder.decode(data, timestamp: 0, timescale: 1_000_000, isKey: false))
            let format = try XCTUnwrap(decoder.format)
            XCTAssertEqual(CMVideoFormatDescriptionGetDimensions(format).width, Int32(width))
            XCTAssertTrue(decoder.awaitingKeyframe)
            XCTAssertEqual(decoder.callbackState.inflightCount, 0)
        }
        XCTAssertEqual(requests, 2)
        // A frame OBU without a sequence header cannot create a fresh session.
        XCTAssertFalse(decoder.decode(Data([0x32, 0x01, 0x00]), timestamp: 1, timescale: 1_000_000))
        XCTAssertTrue(decoder.awaitingKeyframe)
        XCTAssertEqual(requests, 2)
        XCTAssertEqual(decoder.decoded, 0)
    }

    func testAV1RejectsEmptyAndTruncatedSequenceHeaders() {
        XCTAssertNil(AV1Bitstream.parseSequenceHeader(Data()))
        XCTAssertNil(AV1Bitstream.parseSequenceHeader(Data([0])))
        XCTAssertNil(AV1Bitstream.formatDescription(Data([0x0a, 0x00])))
        let payload = av1ReducedStillSequenceHeader(
            profile: 0, width: 64, height: 64,
            primaries: 12, transfer: 13, matrix: 1, colorRangeBit: 0
        )
        XCTAssertNotNil(AV1Bitstream.parseSequenceHeader(payload))
        for count in 0..<payload.count {
            let truncated = Data(payload.prefix(count))
            XCTAssertNil(AV1Bitstream.parseSequenceHeader(truncated), "accepted \(count) of \(payload.count) bytes")
            var obu = Data([0x0a, UInt8(truncated.count)])
            obu.append(truncated)
            XCTAssertNil(AV1Bitstream.formatDescription(obu))
        }
    }

    func testAVCCStripsParameterSetsAndPreservesMultiSlicePayloadOrder() {
        let sps: [UInt8] = [0x67, 0x42, 0xc0, 0x1f, 0x00, 0x00, 0x03, 0x00]
        let pps: [UInt8] = [0x68, 0xce, 0x3c, 0x80]
        let aud: [UInt8] = [0x09, 0xf0]
        let firstSlice: [UInt8] = [0x65, 0xb8, 0x00, 0x04, 0x11]
        let sei: [UInt8] = [0x06, 0x05, 0x02, 0xaa, 0xbb]
        let secondSlice: [UInt8] = [0x65, 0x18, 0xe0, 0x00, 0x22]
        let au = annexB(sps, pps, aud, firstSlice, sei, secondSlice)

        var parameters: [Data] = []
        let converted = VTDecoder.avcc(au, codec: .h264, parameters: &parameters)

        XCTAssertEqual(parameters, [Data(sps), Data(pps)])
        XCTAssertEqual(converted, avcc(aud, firstSlice, sei, secondSlice))
    }

    func testAVCCAcceptsNonZeroDataSliceIndices() {
        let sps: [UInt8] = [0x67, 0x42, 0xc0]
        let pps: [UInt8] = [0x68, 0xce]
        let slice: [UInt8] = [0x65, 0x88, 0x84]
        var wrapped = Data(repeating: 0xee, count: 10)
        wrapped.append(annexB(sps, pps, slice))
        wrapped.append(0xee)
        let au = wrapped[10..<(wrapped.count - 1)]

        var parameters: [Data] = []
        XCTAssertEqual(VTDecoder.avcc(au, codec: .h264, parameters: &parameters), avcc(slice))
        XCTAssertEqual(parameters, [Data(sps), Data(pps)])
    }

    func testAVCCRejectsParameterSetOnlyAccessUnits() {
        var parameters: [Data] = []
        let au = annexB([0x67, 0x42], [0x68, 0xce])
        XCTAssertNil(VTDecoder.avcc(au, codec: .h264, parameters: &parameters))
        XCTAssertEqual(parameters.count, 2)
    }

    private func scalarNalRanges(_ au: Data) -> [Range<Int>] {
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

    func testFastAnnexBScanMatchesScalarAtBlockBoundaries() {
        for offset in 0...65 {
            var bytes = Data(repeating: 0x55, count: offset)
            bytes.append(contentsOf: [0, 0, 1, 0x67, 0, 0, 3, 1, 0, 0, 0, 1, 0x68])
            bytes.append(Data(repeating: 0, count: 32))
            bytes.append(contentsOf: [1, 0x65, 0, 0, 1, 0, 0, 0, 1, 0x41])
            for length in 0...bytes.count {
                let input = bytes.prefix(length)
                XCTAssertEqual(VTDecoder.annexBNalRanges(input),
                               scalarNalRanges(input),
                               "offset \(offset), length \(length)")
            }
        }
    }

    func testAnnexBNalRangesHandlesMixedStartCodesAndHEVCParameterSets() {
        let vps: [UInt8] = [0x40, 0x01, 0x0c]
        let sps: [UInt8] = [0x42, 0x01, 0x01]
        let pps: [UInt8] = [0x44, 0x01, 0xc1]
        let idr: [UInt8] = [0x26, 0x01, 0xaf, 0x00]
        var au = Data()
        au.append(contentsOf: [0, 0, 0, 1] + vps)
        au.append(contentsOf: [0, 0, 1] + sps)
        au.append(contentsOf: [0, 0, 0, 1] + pps)
        au.append(contentsOf: [0, 0, 1] + idr)

        let ranges = VTDecoder.annexBNalRanges(au)
        XCTAssertEqual(ranges.count, 4)
        XCTAssertEqual(VTDecoder.detectCodec(au), .hevc)

        var parameters: [Data] = []
        let converted = VTDecoder.avcc(au, codec: .hevc, parameters: &parameters)
        XCTAssertEqual(parameters, [Data(vps), Data(sps), Data(pps)])
        XCTAssertEqual(converted, avcc(idr))
    }

    func testMergeParametersPreservesUnchangedParameterSetsOnPartialUpdate() {
        let sps = Data([0x67, 0x42, 0xc0, 0x1f])
        let ppsOld = Data([0x68, 0xce, 0x3c, 0x80])
        let ppsNew = Data([0x68, 0xce, 0x3c, 0x99])
        let merged = VTDecoder.mergeParameters(existing: [sps, ppsOld], incoming: [ppsNew], codec: .h264)
        XCTAssertEqual(Set(merged), Set([sps, ppsNew]))

        let vps = Data([0x40, 0x01, 0x0c])
        let hevcSps = Data([0x42, 0x01, 0x01])
        let hevcPpsOld = Data([0x44, 0x01, 0xc1])
        let hevcPpsNew = Data([0x44, 0x01, 0xd2])
        let hevcMerged = VTDecoder.mergeParameters(
            existing: [vps, hevcSps, hevcPpsOld],
            incoming: [hevcPpsNew],
            codec: .hevc
        )
        XCTAssertEqual(Set(hevcMerged), Set([vps, hevcSps, hevcPpsNew]))
    }

    func testAV1SequenceHeaderSRGBIdentityImpliesFullRangeAndMapsDisplayP3() {
        // Minimal reduced_still_picture=1 AV1 sequence header with sRGB identity
        // (primaries=1, transfer=13, matrix=0) and trailing zero bits.
        let srgbPayload = av1ReducedStillSequenceHeader(
            profile: 1, width: 64, height: 64,
            primaries: 1, transfer: 13, matrix: 0,
            colorRangeBit: 0
        )
        let info = AV1Bitstream.parseSequenceHeader(srgbPayload)
        XCTAssertNotNil(info)
        XCTAssertEqual(info?.width, 64)
        XCTAssertEqual(info?.height, 64)
        XCTAssertEqual(info?.colorRange, 1, "AV1 §5.5.2 requires full range for sRGB identity")
        XCTAssertEqual(info?.subsamplingX, 0)
        XCTAssertEqual(info?.subsamplingY, 0)

        let p3Payload = av1ReducedStillSequenceHeader(
            profile: 0, width: 64, height: 64,
            primaries: 12, transfer: 13, matrix: 1,
            colorRangeBit: 0
        )
        var obu = Data([0x0a, UInt8(p3Payload.count)])
        obu.append(p3Payload)
        let format = AV1Bitstream.formatDescription(obu)
        XCTAssertNotNil(format)
        if let format {
            let primaries = CMFormatDescriptionGetExtension(
                format,
                extensionKey: kCMFormatDescriptionExtension_ColorPrimaries
            ) as? String
            XCTAssertEqual(primaries, kCVImageBufferColorPrimaries_P3_D65 as String)
        }
    }

    private func av1ReducedStillSequenceHeader(
        profile: Int,
        width: Int,
        height: Int,
        primaries: Int,
        transfer: Int,
        matrix: Int,
        colorRangeBit: Int
    ) -> Data {
        var bits: [Int] = []
        func push(_ value: Int, _ count: Int) {
            for shift in stride(from: count - 1, through: 0, by: -1) {
                bits.append((value >> shift) & 1)
            }
        }
        push(profile, 3)
        push(1, 1) // still_picture
        push(1, 1) // reduced_still_picture_header
        push(0, 5) // seq_level_idx[0]
        push(7, 4) // frame_width_bits_minus_1 -> 8 bits
        push(7, 4) // frame_height_bits_minus_1 -> 8 bits
        push(width - 1, 8)
        push(height - 1, 8)
        push(0, 1) // use_128x128_superblock
        push(0, 1) // enable_filter_intra
        push(0, 1) // enable_intra_edge_filter
        push(0, 1) // enable_superres
        push(0, 1) // enable_cdef
        push(0, 1) // enable_restoration
        push(0, 1) // high_bitdepth
        if profile != 1 { push(0, 1) } // mono_chrome
        push(1, 1) // color_description_present_flag
        push(primaries, 8)
        push(transfer, 8)
        push(matrix, 8)
        if !(primaries == 1 && transfer == 13 && matrix == 0) {
            push(colorRangeBit, 1)
            if profile == 0 {
                push(0, 2) // chroma_sample_position
            }
        }
        push(0, 1) // separate_uv_delta_q
        push(0, 1) // film_grain_params_present
        var out = Data()
        var index = 0
        while index < bits.count {
            var byte: UInt8 = 0
            for bit in 0..<8 {
                byte <<= 1
                if index + bit < bits.count {
                    byte |= UInt8(bits[index + bit])
                }
            }
            out.append(byte)
            index += 8
        }
        return out
    }

    private func annexB(_ nals: [UInt8]...) -> Data {
        var out = Data()
        for nal in nals {
            out.append(contentsOf: [0, 0, 0, 1])
            out.append(contentsOf: nal)
        }
        return out
    }

    private func avcc(_ nals: [UInt8]...) -> Data {
        var out = Data()
        for nal in nals {
            var length = UInt32(nal.count).bigEndian
            withUnsafeBytes(of: &length) { out.append(contentsOf: $0) }
            out.append(contentsOf: nal)
        }
        return out
    }
}
