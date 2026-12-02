import CoreImage
import CoreVideo
import Metal
import XCTest
@testable import Nanoctl

final class MetalNV12RendererTests: XCTestCase {
    private func makeNV12(
        width: Int = 16,
        height: Int = 16,
        y: UInt8 = 128,
        cb: UInt8 = 128,
        cr: UInt8 = 128,
        fullRange: Bool = false
    ) throws -> CVPixelBuffer {
        var buffer: CVPixelBuffer?
        let format = fullRange
            ? kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        let status = CVPixelBufferCreate(
            kCFAllocatorDefault,
            width,
            height,
            format,
            [
                kCVPixelBufferMetalCompatibilityKey: true,
                kCVPixelBufferIOSurfacePropertiesKey: [:],
            ] as CFDictionary,
            &buffer
        )
        XCTAssertEqual(status, kCVReturnSuccess)
        let pixelBuffer = try XCTUnwrap(buffer)
        XCTAssertEqual(CVPixelBufferLockBaseAddress(pixelBuffer, []), kCVReturnSuccess)
        defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, []) }
        if let yBase = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 0) {
            let stride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 0)
            for row in 0..<height {
                memset(yBase.advanced(by: row * stride), Int32(y), width)
            }
        }
        if let uvBase = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 1) {
            let stride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 1)
            for row in 0..<height / 2 {
                let line = uvBase.advanced(by: row * stride).assumingMemoryBound(to: UInt8.self)
                for column in 0..<width / 2 {
                    line[column * 2] = cb
                    line[column * 2 + 1] = cr
                }
            }
        }
        return pixelBuffer
    }

    private func attachColor(
        _ buffer: CVPixelBuffer,
        matrix: CFString,
        transfer: CFString = kCVImageBufferTransferFunction_sRGB,
        primaries: CFString = kCVImageBufferColorPrimaries_ITU_R_709_2
    ) {
        CVBufferSetAttachment(buffer, kCVImageBufferYCbCrMatrixKey, matrix, .shouldPropagate)
        CVBufferSetAttachment(buffer, kCVImageBufferTransferFunctionKey, transfer, .shouldPropagate)
        CVBufferSetAttachment(buffer, kCVImageBufferColorPrimariesKey, primaries, .shouldPropagate)
    }

    func testReadsBT601SRGBMetadataFromPixelBufferAttachments() throws {
        let buffer = try makeNV12()
        attachColor(buffer, matrix: kCVImageBufferYCbCrMatrix_ITU_R_601_4)
        let metadata = try XCTUnwrap(VideoColorMetadata(buffer: buffer))
        XCTAssertEqual(metadata.matrix, .bt601)
        XCTAssertFalse(metadata.fullRange)
        XCTAssertEqual(MetalNV12Renderer.support(for: buffer), .supported)
        XCTAssertEqual(metadata.conversion.rCr, 1.402, accuracy: 0.0001)
        XCTAssertEqual(metadata.conversion.gCb, -0.344136, accuracy: 0.0001)
        XCTAssertEqual(metadata.conversion.gCr, -0.714136, accuracy: 0.0001)
        XCTAssertEqual(metadata.conversion.bCb, 1.772, accuracy: 0.0001)
    }

    func testReadsBT709AndBT2020Matrices() throws {
        let bt709 = try makeNV12()
        attachColor(bt709, matrix: kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        XCTAssertEqual(VideoColorMetadata(buffer: bt709)?.matrix, .bt709)
        XCTAssertEqual(VideoColorMetadata(buffer: bt709)?.conversion.rCr ?? 0, 1.5748, accuracy: 0.0001)
        XCTAssertEqual(VideoColorMetadata(buffer: bt709)?.conversion.gCb ?? 0, -0.187324, accuracy: 0.0001)
        XCTAssertEqual(VideoColorMetadata(buffer: bt709)?.conversion.gCr ?? 0, -0.468124, accuracy: 0.0001)

        let bt2020 = try makeNV12()
        attachColor(bt2020, matrix: kCVImageBufferYCbCrMatrix_ITU_R_2020)
        XCTAssertEqual(VideoColorMetadata(buffer: bt2020)?.matrix, .bt2020)
        XCTAssertEqual(VideoColorMetadata(buffer: bt2020)?.conversion.rCr ?? 0, 1.4746, accuracy: 0.0001)
    }

    func testHDRAndWideGamutBuffersUseFallback() throws {
        let hdr = try makeNV12()
        attachColor(
            hdr,
            matrix: kCVImageBufferYCbCrMatrix_ITU_R_2020,
            transfer: kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ,
            primaries: kCVImageBufferColorPrimaries_ITU_R_2020
        )
        XCTAssertNil(VideoColorMetadata(buffer: hdr))
        XCTAssertEqual(MetalNV12Renderer.support(for: hdr), .unsupportedColorMetadata)

        var bgra: CVPixelBuffer?
        XCTAssertEqual(CVPixelBufferCreate(kCFAllocatorDefault, 16, 16, kCVPixelFormatType_32BGRA, nil, &bgra), kCVReturnSuccess)
        XCTAssertEqual(MetalNV12Renderer.support(for: try XCTUnwrap(bgra)), .notNV12)
    }

    private func renderPixels(
        buffer: CVPixelBuffer,
        size: Int = 16
    ) throws -> [UInt8] {
        guard let device = MTLCreateSystemDefaultDevice() else {
            throw XCTSkip("Metal is unavailable")
        }
        let queue = try XCTUnwrap(device.makeCommandQueue())
        let renderer = try XCTUnwrap(MetalNV12Renderer(device: device))
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm,
            width: size,
            height: size,
            mipmapped: false
        )
        descriptor.usage = [.renderTarget, .shaderRead]
        descriptor.storageMode = .shared
        let target = try XCTUnwrap(device.makeTexture(descriptor: descriptor))
        let command = try XCTUnwrap(queue.makeCommandBuffer())
        XCTAssertTrue(renderer.render(
            buffer: buffer,
            to: target,
            commandBuffer: command,
            rect: CGRect(x: 0, y: 0, width: size, height: size)
        ))
        command.commit()
        command.waitUntilCompleted()
        XCTAssertEqual(command.status, .completed)

        var bytes = [UInt8](repeating: 0, count: size * size * 4)
        target.getBytes(
            &bytes,
            bytesPerRow: size * 4,
            from: MTLRegionMake2D(0, 0, size, size),
            mipmapLevel: 0
        )
        return bytes
    }

    private func renderCenter(
        buffer: CVPixelBuffer,
        size: Int = 16
    ) throws -> (r: Int, g: Int, b: Int) {
        let bytes = try renderPixels(buffer: buffer, size: size)
        let index = (size / 2 * size + size / 2) * 4
        return (Int(bytes[index + 2]), Int(bytes[index + 1]), Int(bytes[index]))
    }

    private func renderCenterCoreImage(
        buffer: CVPixelBuffer,
        size: Int = 16
    ) throws -> (r: Int, g: Int, b: Int) {
        guard let device = MTLCreateSystemDefaultDevice(),
              let queue = device.makeCommandQueue() else {
            throw XCTSkip("Metal is unavailable")
        }
        let context = CIContext(mtlDevice: device, options: [.cacheIntermediates: false])
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm,
            width: size,
            height: size,
            mipmapped: false
        )
        descriptor.usage = [.renderTarget, .shaderRead, .shaderWrite]
        descriptor.storageMode = .shared
        let target = try XCTUnwrap(device.makeTexture(descriptor: descriptor))
        let command = try XCTUnwrap(queue.makeCommandBuffer())
        context.render(
            CIImage(cvPixelBuffer: buffer),
            to: target,
            commandBuffer: command,
            bounds: CGRect(x: 0, y: 0, width: size, height: size),
            colorSpace: CGColorSpace(name: CGColorSpace.sRGB)!
        )
        command.commit()
        command.waitUntilCompleted()
        var bytes = [UInt8](repeating: 0, count: 4)
        target.getBytes(
            &bytes,
            bytesPerRow: size * 4,
            from: MTLRegionMake2D(size / 2, size / 2, 1, 1),
            mipmapLevel: 0
        )
        return (Int(bytes[2]), Int(bytes[1]), Int(bytes[0]))
    }

    func testRendersLimitedBT601RedAccurately() throws {
        let buffer = try makeNV12(y: 81, cb: 90, cr: 240)
        attachColor(buffer, matrix: kCVImageBufferYCbCrMatrix_ITU_R_601_4)
        let pixel = try renderCenter(buffer: buffer)
        XCTAssertGreaterThanOrEqual(pixel.r, 246)
        XCTAssertLessThanOrEqual(pixel.g, 10)
        XCTAssertLessThanOrEqual(pixel.b, 10)
    }

    func testBT601AndBT709ProduceTheirSpecifiedColors() throws {
        for (matrixConstant, matrix) in [
            (kCVImageBufferYCbCrMatrix_ITU_R_601_4, VideoYCbCrMatrix.bt601),
            (kCVImageBufferYCbCrMatrix_ITU_R_709_2, VideoYCbCrMatrix.bt709),
        ] {
            let y: UInt8 = 100
            let cb: UInt8 = 150
            let cr: UInt8 = 170
            let buffer = try makeNV12(y: y, cb: cb, cr: cr)
            attachColor(buffer, matrix: matrixConstant)
            let pixel = try renderCenter(buffer: buffer)
            let conversion = VideoColorConversion(matrix: matrix, fullRange: false)
            let yy = (Float(y) / 255 - conversion.yOffset) * conversion.yScale
            let cbCentered = (Float(cb) / 255 - 128.0 / 255.0) * conversion.chromaScale
            let crCentered = (Float(cr) / 255 - 128.0 / 255.0) * conversion.chromaScale
            let expected = (
                r: Int((yy + conversion.rCr * crCentered).clamped(to: 0...1) * 255),
                g: Int((yy + conversion.gCb * cbCentered + conversion.gCr * crCentered).clamped(to: 0...1) * 255),
                b: Int((yy + conversion.bCb * cbCentered).clamped(to: 0...1) * 255)
            )
            XCTAssertEqual(pixel.r, expected.r, accuracy: 4, "matrix \(matrix)")
            XCTAssertEqual(pixel.g, expected.g, accuracy: 4, "matrix \(matrix)")
            XCTAssertEqual(pixel.b, expected.b, accuracy: 4, "matrix \(matrix)")
        }
    }

    func testChromaSitingAlignsHorizontalAndVerticalEdges() throws {
        let buffer = try makeNV12()
        attachColor(buffer, matrix: kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        XCTAssertEqual(CVPixelBufferLockBaseAddress(buffer, []), kCVReturnSuccess)
        do {
            defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
            let base = try XCTUnwrap(CVPixelBufferGetBaseAddressOfPlane(buffer, 1))
            let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 1)
            for row in 0..<8 {
                let line = base.advanced(by: row * stride).assumingMemoryBound(to: UInt8.self)
                for column in 0..<8 {
                    line[column * 2] = column < 4 ? 96 : 160
                    line[column * 2 + 1] = row < 4 ? 96 : 160
                }
            }
        }

        // For left/top siting, luma pixel 7 is halfway between chroma samples
        // at luma pixels 6 and 8. Pixel 8 lands on the first high chroma sample.
        let cases: [(location: CFString, cb: [Float], cr: [Float])] = [
            (kCVImageBufferChromaLocation_Center, [112, 144], [112, 144]),
            (kCVImageBufferChromaLocation_Left, [128, 160], [112, 144]),
            (kCVImageBufferChromaLocation_Top, [112, 144], [128, 160]),
            (kCVImageBufferChromaLocation_TopLeft, [128, 160], [128, 160]),
            (kCVImageBufferChromaLocation_BottomLeft, [128, 160], [96, 128]),
            (kCVImageBufferChromaLocation_Bottom, [112, 144], [96, 128]),
        ]
        for testCase in cases {
            CVBufferSetAttachment(buffer, kCVImageBufferChromaLocationTopFieldKey, testCase.location, .shouldPropagate)
            let bytes = try renderPixels(buffer: buffer)
            for sample in 0..<2 {
                let coordinate = 7 + sample
                let index = (coordinate * 16 + coordinate) * 4
                let y: Float = (128.0 - 16.0) / 219.0
                let cb = (testCase.cb[sample] - 128) / 224
                let cr = (testCase.cr[sample] - 128) / 224
                let expected = [
                    y + 1.8556 * cb,
                    y - 0.187324 * cb - 0.468124 * cr,
                    y + 1.5748 * cr,
                ]
                for channel in 0..<3 {
                    XCTAssertEqual(
                        Int(bytes[index + channel]),
                        Int((expected[channel].clamped(to: 0...1) * 255).rounded()),
                        accuracy: 2,
                        "siting \(testCase.location), pixel \(coordinate), BGR channel \(channel)"
                    )
                }
            }
        }
    }

    func testRendersLimitedRangeNeutralBlackExactly() throws {
        for transfer in [kCVImageBufferTransferFunction_sRGB, kCVImageBufferTransferFunction_ITU_R_709_2] {
            let buffer = try makeNV12(y: 16, cb: 128, cr: 128)
            attachColor(buffer, matrix: kCVImageBufferYCbCrMatrix_ITU_R_709_2, transfer: transfer)
            let pixel = try renderCenter(buffer: buffer)
            XCTAssertEqual(pixel.r, 0)
            XCTAssertEqual(pixel.g, 0)
            XCTAssertEqual(pixel.b, 0)
        }
    }

    func testDirectColorMatchesCoreImageForTaggedBT601AndBT709() throws {
        for (matrixConstant, transfer) in [
            (kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferTransferFunction_sRGB),
            (kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2),
        ] {
            let buffer = try makeNV12(y: 100, cb: 150, cr: 170)
            attachColor(buffer, matrix: matrixConstant, transfer: transfer)
            let direct = try renderCenter(buffer: buffer)
            let reference = try renderCenterCoreImage(buffer: buffer)
            XCTAssertEqual(direct.r, reference.r, accuracy: 5, "red matrix \(matrixConstant)")
            XCTAssertEqual(direct.g, reference.g, accuracy: 5, "green matrix \(matrixConstant)")
            XCTAssertEqual(direct.b, reference.b, accuracy: 5, "blue matrix \(matrixConstant)")
        }
    }

    func testBT709TransferMatchesCoreImageAcrossNeutralTones() throws {
        for y: UInt8 in [20, 40, 100, 180, 235] {
            let buffer = try makeNV12(y: y, cb: 128, cr: 128)
            attachColor(buffer, matrix: kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                        transfer: kCVImageBufferTransferFunction_ITU_R_709_2)
            let direct = try renderCenter(buffer: buffer)
            let reference = try renderCenterCoreImage(buffer: buffer)
            XCTAssertEqual(direct.r, reference.r, accuracy: 5, "red y \(y)")
            XCTAssertEqual(direct.g, reference.g, accuracy: 5, "green y \(y)")
            XCTAssertEqual(direct.b, reference.b, accuracy: 5, "blue y \(y)")
        }
    }

    func testRendersFullRangeNeutralRampWithoutVideoRangeExpansion() throws {
        let black = try makeNV12(y: 0, cb: 128, cr: 128, fullRange: true)
        attachColor(black, matrix: kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        let blackPixel = try renderCenter(buffer: black)
        XCTAssertEqual(blackPixel.r, 0)
        XCTAssertEqual(blackPixel.g, 0)
        XCTAssertEqual(blackPixel.b, 0)

        let white = try makeNV12(y: 255, cb: 128, cr: 128, fullRange: true)
        attachColor(white, matrix: kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        let whitePixel = try renderCenter(buffer: white)
        XCTAssertGreaterThanOrEqual(whitePixel.r, 253)
        XCTAssertGreaterThanOrEqual(whitePixel.g, 253)
        XCTAssertGreaterThanOrEqual(whitePixel.b, 253)
    }
}

private extension Comparable {
    func clamped(to range: ClosedRange<Self>) -> Self {
        min(max(self, range.lowerBound), range.upperBound)
    }
}
