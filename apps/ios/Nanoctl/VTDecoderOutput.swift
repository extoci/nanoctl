import CoreVideo
import Foundation
import VideoToolbox

/// The pixel layout both video decoders ask for.
///
/// Without a request, VideoToolbox can pick a compressed private layout. The
/// Metal renderer cannot sample it, so every frame takes the slower Core Image
/// path, and `nanoctl bench gaming` cannot read its marker.
enum VTDecoderOutput {
    static let formats: [OSType] = [
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    ]

    static var attributes: [CFString: Any] {
        [
            kCVPixelBufferPixelFormatTypeKey: formats.map { NSNumber(value: $0) },
            kCVPixelBufferMetalCompatibilityKey: true,
        ]
    }

    static func createSession(
        format: CMFormatDescription, session: inout VTDecompressionSession?
    ) -> OSStatus {
        func create(_ attributes: [CFString: Any]) -> OSStatus {
            VTDecompressionSessionCreate(
                allocator: kCFAllocatorDefault,
                formatDescription: format,
                decoderSpecification: nil,
                imageBufferAttributes: attributes as CFDictionary,
                outputCallback: nil,
                decompressionSessionOut: &session
            )
        }
        let status = create(attributes)
        // A slower picture is better than none if a decoder cannot output NV12.
        return status == noErr ? status : create([kCVPixelBufferMetalCompatibilityKey: true])
    }

    /// Four-character code for the log, such as `420v`.
    static func name(_ format: OSType) -> String {
        guard format != 0 else { return "none" }
        let bytes = [24, 16, 8, 0].map { UInt8(truncatingIfNeeded: format >> $0) }
        guard bytes.allSatisfy({ (0x20...0x7e).contains($0) }) else { return String(format) }
        return String(decoding: bytes, as: UTF8.self)
    }
}
