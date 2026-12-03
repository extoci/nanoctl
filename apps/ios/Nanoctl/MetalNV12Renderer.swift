import CoreVideo
import Metal
import simd

enum VideoYCbCrMatrix: Equatable {
    case bt601
    case bt709
    case bt2020

    // Kr/Kb pairs used to derive the inverse R'G'B' matrix. BT.601 matches
    // the desktop encoder's NV12 conversion; BT.709 and BT.2020 cover the
    // other matrices VideoToolbox can propagate from codec VUI metadata.
    var coefficients: (kr: Float, kb: Float) {
        switch self {
        case .bt601: (0.299, 0.114)
        case .bt709: (0.2126, 0.0722)
        case .bt2020: (0.2627, 0.0593)
        }
    }
}

struct VideoColorConversion: Equatable {
    var yOffset: Float
    var yScale: Float
    var chromaScale: Float
    var rCr: Float
    var gCb: Float
    var gCr: Float
    var bCb: Float

    init(matrix: VideoYCbCrMatrix, fullRange: Bool) {
        yOffset = fullRange ? 0 : 16.0 / 255.0
        yScale = fullRange ? 1 : 255.0 / 219.0
        chromaScale = fullRange ? 1 : 255.0 / 224.0
        let (kr, kb) = matrix.coefficients
        rCr = 2 * (1 - kr)
        let kg = 1 - kr - kb
        gCb = -2 * (1 - kb) * kb / kg
        gCr = -2 * (1 - kr) * kr / kg
        bCb = 2 * (1 - kb)
    }
}

enum VideoTransferFunction: Equatable {
    case bt709
    case srgb
}

struct VideoColorMetadata: Equatable {
    var matrix: VideoYCbCrMatrix
    var transfer: VideoTransferFunction
    var fullRange: Bool
    var conversion: VideoColorConversion

    init?(buffer: CVPixelBuffer) {
        let format = CVPixelBufferGetPixelFormatType(buffer)
        switch format {
        case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange:
            fullRange = false
        case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange:
            fullRange = true
        default:
            return nil
        }

        // Wide-gamut and HDR transfers need real color management. Those rare
        // buffers intentionally use the Core Image fallback instead of being
        // approximated by this SDR sRGB shader.
        let transferName = Self.attachment(buffer, kCVImageBufferTransferFunctionKey)
        if transferName == kCVImageBufferTransferFunction_sRGB as String {
            transfer = .srgb
        } else if transferName == nil || transferName == kCVImageBufferTransferFunction_ITU_R_709_2 as String {
            transfer = .bt709
        } else {
            return nil
        }
        if let primaries = Self.attachment(buffer, kCVImageBufferColorPrimariesKey),
           primaries != kCVImageBufferColorPrimaries_ITU_R_709_2 as String {
            return nil
        }

        let matrixName = Self.attachment(buffer, kCVImageBufferYCbCrMatrixKey)
        if matrixName == kCVImageBufferYCbCrMatrix_ITU_R_601_4 as String {
            matrix = .bt601
        } else if matrixName == kCVImageBufferYCbCrMatrix_ITU_R_2020 as String {
            matrix = .bt2020
        } else if matrixName == nil || matrixName == kCVImageBufferYCbCrMatrix_ITU_R_709_2 as String {
            // HD screen content is BT.709 unless the codec says otherwise.
            matrix = .bt709
        } else {
            return nil
        }
        conversion = VideoColorConversion(matrix: matrix, fullRange: fullRange)
    }

    private static func attachment(_ buffer: CVPixelBuffer, _ key: CFString) -> String? {
        var mode = CVAttachmentMode.shouldPropagate
        return CVBufferCopyAttachment(buffer, key, &mode) as? String
    }
}

private struct VideoVertexUniforms {
    var rect: SIMD4<Float>
    var target: SIMD4<Float>
}

private struct VideoFragmentUniforms {
    var range: SIMD4<Float>
    var coefficients: SIMD4<Float>
    var options: SIMD4<Float>
    var chromaOffset: SIMD4<Float>
}

/// Zero-copy NV12 renderer. VideoToolbox already allocates Metal-compatible
/// IOSurfaces, so each frame is referenced as two plane textures and converted
/// in one fragment shader without a CPU copy or an intermediate RGB image.
final class MetalNV12Renderer {
    enum DirectSupport: Equatable {
        case supported
        case notNV12
        case unsupportedColorMetadata
    }

    private static let shaderSource = """
    #include <metal_stdlib>
    using namespace metal;

    struct VertexUniforms {
        float4 rect;
        float4 target;
    };

    struct FragmentUniforms {
        float4 range;
        float4 coefficients;
        float4 options;
        float4 chromaOffset;
    };

    struct VertexOut {
        float4 position [[position]];
        float2 uv;
    };

    vertex VertexOut nv12Vertex(uint vertexID [[vertex_id]], constant VertexUniforms &uniforms [[buffer(0)]]) {
        float2 unit = float2((vertexID & 1) != 0 ? 1.0 : 0.0, (vertexID & 2) != 0 ? 1.0 : 0.0);
        float2 pixel = uniforms.rect.xy + unit * uniforms.rect.zw;
        float2 ndc = float2(2.0 * pixel.x / uniforms.target.x - 1.0,
                            1.0 - 2.0 * pixel.y / uniforms.target.y);
        VertexOut out;
        out.position = float4(ndc, 0.0, 1.0);
        out.uv = unit;
        return out;
    }

    float bt709ToLinear(float value) {
        // Match Core Image's Rec. 709 color management, which uses the
        // platform's gamma-1.961 curve rather than the studio-signal inverse.
        return pow(value, 1.961);
    }

    float linearToSrgb(float value) {
        if (value <= 0.0031308) { return value * 12.92; }
        return 1.055 * pow(value, 1.0 / 2.4) - 0.055;
    }

    fragment float4 nv12Fragment(VertexOut in [[stage_in]],
                                 texture2d<float> luma [[texture(0)]],
                                 texture2d<float> chroma [[texture(1)]],
                                 constant FragmentUniforms &uniforms [[buffer(0)]]) {
        constexpr sampler sample(address::clamp_to_edge, filter::linear);
        float y = luma.sample(sample, in.uv).r;
        float2 cbCr = chroma.sample(sample, in.uv + uniforms.chromaOffset.xy).rg - float2(128.0 / 255.0);
        float scaledY = (y - uniforms.range.x) * uniforms.range.y;
        float cb = cbCr.x * uniforms.range.z;
        float cr = cbCr.y * uniforms.range.z;
        float3 rgb;
        rgb.r = scaledY + uniforms.coefficients.x * cr;
        rgb.g = scaledY + uniforms.coefficients.y * cb + uniforms.coefficients.z * cr;
        rgb.b = scaledY + uniforms.coefficients.w * cb;
        rgb = clamp(rgb, 0.0, 1.0);
        if (uniforms.options.x > 0.5) {
            float3 linear = float3(bt709ToLinear(rgb.r), bt709ToLinear(rgb.g), bt709ToLinear(rgb.b));
            rgb = float3(linearToSrgb(linear.r), linearToSrgb(linear.g), linearToSrgb(linear.b));
        }
        return float4(clamp(rgb, 0.0, 1.0), 1.0);
    }
    """

    private let pipeline: MTLRenderPipelineState?
    private var textureCache: CVMetalTextureCache?
    private let passDescriptor = MTLRenderPassDescriptor()

    init?(device: MTLDevice) {
        var cache: CVMetalTextureCache?
        guard CVMetalTextureCacheCreate(kCFAllocatorDefault, nil, device, nil, &cache) == kCVReturnSuccess,
              let cache,
              let library = try? device.makeLibrary(source: Self.shaderSource, options: nil),
              let vertex = library.makeFunction(name: "nv12Vertex"),
              let fragment = library.makeFunction(name: "nv12Fragment") else {
            pipeline = nil
            return nil
        }
        textureCache = cache
        let descriptor = MTLRenderPipelineDescriptor()
        descriptor.vertexFunction = vertex
        descriptor.fragmentFunction = fragment
        descriptor.colorAttachments[0].pixelFormat = .bgra8Unorm
        pipeline = try? device.makeRenderPipelineState(descriptor: descriptor)
        guard pipeline != nil else { return nil }
    }

    static func support(for buffer: CVPixelBuffer) -> DirectSupport {
        let format = CVPixelBufferGetPixelFormatType(buffer)
        guard format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            || format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange else {
            return .notNV12
        }
        return VideoColorMetadata(buffer: buffer) == nil ? .unsupportedColorMetadata : .supported
    }

    func render(
        buffer: CVPixelBuffer,
        to target: MTLTexture,
        commandBuffer: MTLCommandBuffer,
        rect: CGRect
    ) -> Bool {
        guard let pipeline, textureCache != nil, let metadata = VideoColorMetadata(buffer: buffer) else {
            return false
        }
        let width = CVPixelBufferGetWidth(buffer)
        let height = CVPixelBufferGetHeight(buffer)
        guard width > 1, height > 1,
              let lumaReference = texture(from: buffer, plane: 0, width: width, height: height, format: .r8Unorm),
              let chromaReference = texture(from: buffer, plane: 1, width: (width + 1) / 2, height: (height + 1) / 2, format: .rg8Unorm),
              let luma = CVMetalTextureGetTexture(lumaReference),
              let chroma = CVMetalTextureGetTexture(chromaReference) else {
            return false
        }

        passDescriptor.colorAttachments[0].texture = target
        passDescriptor.colorAttachments[0].loadAction = .clear
        passDescriptor.colorAttachments[0].storeAction = .store
        passDescriptor.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        let encoder = commandBuffer.makeRenderCommandEncoder(descriptor: passDescriptor)
        // The encoder retains its attachments. Release the reusable descriptor's
        // reference so an idle renderer does not retain the last output texture.
        passDescriptor.colorAttachments[0].texture = nil
        guard let encoder else { return false }
        encoder.setRenderPipelineState(pipeline)

        var vertexUniforms = VideoVertexUniforms(
            rect: SIMD4(Float(rect.minX), Float(rect.minY), Float(rect.width), Float(rect.height)),
            target: SIMD4(Float(target.width), Float(target.height), 0, 0)
        )
        encoder.setVertexBytes(&vertexUniforms, length: MemoryLayout<VideoVertexUniforms>.stride, index: 0)

        let conversion = metadata.conversion
        var fragmentUniforms = VideoFragmentUniforms(
            range: SIMD4(conversion.yOffset, conversion.yScale, conversion.chromaScale, 0),
            coefficients: SIMD4(conversion.rCr, conversion.gCb, conversion.gCr, conversion.bCb),
            options: SIMD4(metadata.transfer == .bt709 ? 1 : 0, 0, 0, 0),
            chromaOffset: {
                let offset = chromaOffset(buffer, width: width, height: height)
                return SIMD4(offset.x, offset.y, 0, 0)
            }()
        )
        encoder.setFragmentBytes(&fragmentUniforms, length: MemoryLayout<VideoFragmentUniforms>.stride, index: 0)
        encoder.setFragmentTexture(luma, index: 0)
        encoder.setFragmentTexture(chroma, index: 1)
        encoder.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        encoder.endEncoding()

        // CVMetalTexture owns the live binding to the decoder's IOSurface. Keep
        // both wrappers alive until the GPU no longer samples them; otherwise the
        // pixel buffer can return to VideoToolbox's pool while the frame is in flight.
        commandBuffer.addCompletedHandler { _ in
            withExtendedLifetime(lumaReference) {}
            withExtendedLifetime(chromaReference) {}
        }
        return true
    }

    private func texture(
        from buffer: CVPixelBuffer,
        plane: Int,
        width: Int,
        height: Int,
        format: MTLPixelFormat
    ) -> CVMetalTexture? {
        guard let textureCache else { return nil }
        var reference: CVMetalTexture?
        let status = CVMetalTextureCacheCreateTextureFromImage(
            kCFAllocatorDefault,
            textureCache,
            buffer,
            nil,
            format,
            width,
            height,
            plane,
            &reference
        )
        return status == kCVReturnSuccess ? reference : nil
    }

    private func chromaOffset(_ buffer: CVPixelBuffer, width: Int, height: Int) -> SIMD2<Float> {
        var mode = CVAttachmentMode.shouldPropagate
        guard let location = CVBufferCopyAttachment(buffer, kCVImageBufferChromaLocationTopFieldKey, &mode) as? String else {
            return .zero
        }
        var x: Float = 0
        var y: Float = 0
        // The shader adds this to the sampling coordinate, so left/top siting
        // moves the lookup half a luma pixel right/down from centered chroma.
        if location == kCVImageBufferChromaLocation_Left as String {
            x = 0.5 / Float(width)
        } else if location == kCVImageBufferChromaLocation_Top as String {
            y = 0.5 / Float(height)
        } else if location == kCVImageBufferChromaLocation_TopLeft as String {
            x = 0.5 / Float(width)
            y = 0.5 / Float(height)
        } else if location == kCVImageBufferChromaLocation_BottomLeft as String {
            x = 0.5 / Float(width)
            y = -0.5 / Float(height)
        } else if location == kCVImageBufferChromaLocation_Bottom as String {
            y = -0.5 / Float(height)
        }
        return SIMD2(x, y)
    }
}
