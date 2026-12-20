import CoreVideo
import XCTest
@testable import Nanoctl

final class GamingProbeTests: XCTestCase {
    func testWindowsMarkerSurvivesScalingAndRejectsStaleFrames() throws {
        for width in [854, 1920, 2560] {
            var image: CVPixelBuffer?
            let height = width * 9 / 16
            XCTAssertEqual(CVPixelBufferCreate(nil, width, height,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, nil, &image), kCVReturnSuccess)
            let buffer = try XCTUnwrap(image)
            XCTAssertEqual(CVPixelBufferLockBaseAddress(buffer, []), kCVReturnSuccess)
            let luma = try XCTUnwrap(CVPixelBufferGetBaseAddressOfPlane(buffer, 0))
            let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0)
            let word: UInt32 = 0x12340784
            for y in 0..<(height / 32) {
                for x in 0..<(width / 4) {
                    let bit = x * 128 / width
                    let value: UInt8 = word & (1 << (31 - bit)) == 0 ? 32 : 217
                    luma.storeBytes(of: value, toByteOffset: y * stride + x, as: UInt8.self)
                }
            }
            CVPixelBufferUnlockBaseAddress(buffer, [])
            XCTAssertTrue(GamingProbe.matches(buffer, run: 0x1234, id: 7))
            XCTAssertFalse(GamingProbe.matches(buffer, run: 0x1234, id: 8))
            XCTAssertFalse(GamingProbe.matches(buffer, run: 0x5678, id: 7))
        }
    }
}
