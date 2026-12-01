import CoreMedia
import CoreVideo
import XCTest
@testable import Nanoctl

final class VTDecoderTests: XCTestCase {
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

    func testAVCCRejectsParameterSetOnlyAccessUnits() {
        var parameters: [Data] = []
        let au = annexB([0x67, 0x42], [0x68, 0xce])
        XCTAssertNil(VTDecoder.avcc(au, codec: .h264, parameters: &parameters))
        XCTAssertEqual(parameters.count, 2)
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
            push(0, 1) // separate_uv_delta_q
        }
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
