import CoreMedia
import VideoToolbox
import XCTest
@testable import Nanoctl

final class CodecNegotiationTests: XCTestCase {


    func testAutoPrefersHardwareDecodeByEfficiencyAndFallsBackToH264() {
        let order = CodecPreference.orderedCodecs(
            preference: .auto,
            hostCodecs: ["av1", "hevc", "h264"]
        ) { codec in codec == "av1" }
        XCTAssertEqual(order, ["av1", "h264", "hevc"])
    }

    func testAutoKeepsEfficiencyOrderWhenAdvancedCodecsAreHardwareDecodable() {
        let order = CodecPreference.orderedCodecs(
            preference: .auto,
            hostCodecs: ["av1", "hevc", "h264"]
        ) { codec in codec == "av1" || codec == "hevc" }
        XCTAssertEqual(order, ["av1", "hevc", "h264"])
    }

    func testAutoDoesNotOfferCodecHostCannotEncode() {
        let order = CodecPreference.orderedCodecs(
            preference: .auto,
            hostCodecs: ["hevc", "h264"]
        ) { _ in true }
        XCTAssertEqual(order, ["hevc", "h264"])
    }

    func testExplicitChoiceLeadsWhenBothSidesSupportIt() {
        let order = CodecPreference.orderedCodecs(
            preference: .av1,
            hostCodecs: ["av1", "hevc", "h264"]
        ) { $0 == "av1" }
        XCTAssertEqual(order, ["av1", "hevc", "h264"])
    }


}

final class AV1BitstreamTests: XCTestCase {
    func testBuildsFormatDescriptionFromLowOverheadSequenceHeader() throws {
        let bytes: [UInt8] = [
            0x12, 0x00, // temporal delimiter
            0x0a, 0x0b, // sequence header, 11-byte payload
            0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
        ]
        let format = try XCTUnwrap(AV1Bitstream.formatDescription(Data(bytes)))
        XCTAssertEqual(CMVideoFormatDescriptionGetDimensions(format).width, 160)
        XCTAssertEqual(CMVideoFormatDescriptionGetDimensions(format).height, 120)
    }
}

final class CodecDetectionTests: XCTestCase {
    func testDetectCodecSniffsAV1TemporalUnit() {
        // Temporal delimiter + sequence header + frame OBU, exactly tiled,
        // no Annex-B start codes.
        let bytes: [UInt8] = [
            0x12, 0x00,
            0x0a, 0x0b,
            0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
            0x32, 0x01, 0x00,
        ]
        XCTAssertEqual(VTDecoder.detectCodec(Data(bytes)), .av1)
    }


}
