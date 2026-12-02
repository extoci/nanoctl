import CoreImage
import CoreVideo
import Metal
import XCTest
@testable import Nanoctl

private func taskMemory() -> (resident: UInt64, physical: UInt64, physicalPeak: UInt64) {
    var info = task_vm_info_data_t()
    var count = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.stride / MemoryLayout<integer_t>.stride)
    let result = withUnsafeMutablePointer(to: &info) { pointer in
        pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { rebound in
            task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), rebound, &count)
        }
    }
    guard result == KERN_SUCCESS else { return (0, 0, 0) }
    return (info.resident_size, info.phys_footprint, UInt64(bitPattern: info.ledger_phys_footprint_peak))
}

final class VideoRenderBenchmarkTests: XCTestCase {
    private enum BenchmarkError: Error {
        case encodingFailed
        case commandTimedOut
        case commandFailed(status: MTLCommandBufferStatus, error: Error?)
    }

    private let width = 1920
    private let height = 1080
    private let frames = 120
    private let warmup = 20

    private func sceneRGB(x: Int, y: Int, seed: Int) -> (r: Int, g: Int, b: Int) {
        // A high-detail hybrid scene: text/window edges on the left and a noisy,
        // saturated game-like region with moving sprites on the right. Content
        // does not change shader branching, but it exercises realistic chroma
        // detail instead of flat color planes.
        if x < width * 2 / 5 {
            let window = x > 48 && x < width * 2 / 5 - 32 && y > 72 && y < height - 96
            let textLine = window && y % 18 >= 3 && y % 18 <= 4 && x % 127 < 92
            let chrome = y < 104 || x < 64
            if textLine {
                return (218, 221, 226)
            } else if window {
                let shade = 30 + (x + seed * 9) % 18
                return (shade, shade + 4, shade + 10)
            } else if chrome {
                return (42, 45, 52)
            }
            return (18 + x * 18 / width, 20 + y * 16 / height, 28)
        }

        var noise = UInt32(truncatingIfNeeded: x &* 1_664_525 &+ y &* 1_013_904_223 &+ seed &* 97)
        noise ^= noise >> 13
        noise &*= 1_103_515_245
        noise ^= noise >> 16
        let detail = Int(noise & 0x3f)
        let arenaX = x - width * 2 / 5
        var r = 24 + detail + (arenaX * 70 / max(1, width - arenaX))
        var g = 34 + (detail / 2) + (y * 52 / height)
        var b = 62 + detail / 3

        for sprite in 0..<3 {
            let cx = width * 2 / 5 + 180 + ((seed * 173 + sprite * 311) % max(1, width * 3 / 5 - 300))
            let cy = 120 + ((seed * 211 + sprite * 197) % max(1, height - 240))
            let radius = 54 + sprite * 18
            let dx = x - cx
            let dy = y - cy
            if dx * dx + dy * dy < radius * radius {
                r = sprite == 0 ? 224 : 32
                g = sprite == 1 ? 214 : 64
                b = sprite == 2 ? 228 : 44
            }
        }
        return (r, g, b)
    }

    private func bt601Limited(_ r: Int, _ g: Int, _ b: Int) -> (y: Int, cb: Int, cr: Int) {
        let y = 16 + ((66 * r + 129 * g + 25 * b + 128) >> 8)
        let cb = 128 + ((-38 * r - 74 * g + 112 * b + 128) >> 8)
        let cr = 128 + ((112 * r - 94 * g - 18 * b + 128) >> 8)
        return (
            min(255, max(0, y)),
            min(255, max(0, cb)),
            min(255, max(0, cr))
        )
    }

    private func makeNV12(width: Int, height: Int, seed: UInt8) throws -> CVPixelBuffer {
        var buffer: CVPixelBuffer?
        let status = CVPixelBufferCreate(
            kCFAllocatorDefault,
            width,
            height,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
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

        let yBase = try XCTUnwrap(CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 0))
            .assumingMemoryBound(to: UInt8.self)
        let yStride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 0)
        let uvBase = try XCTUnwrap(CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 1))
            .assumingMemoryBound(to: UInt8.self)
        let uvStride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 1)

        for row in 0..<height {
            for x in 0..<width {
                let rgb = sceneRGB(x: x, y: row, seed: Int(seed))
                let ycbcr = bt601Limited(rgb.r, rgb.g, rgb.b)
                yBase[row * yStride + x] = UInt8(ycbcr.y)
                if row % 2 == 0 && x % 2 == 0 {
                    let offset = (row / 2) * uvStride + x
                    uvBase[offset] = UInt8(ycbcr.cb)
                    uvBase[offset + 1] = UInt8(ycbcr.cr)
                }
            }
        }

        CVBufferSetAttachment(pixelBuffer, kCVImageBufferYCbCrMatrixKey,
                              kCVImageBufferYCbCrMatrix_ITU_R_601_4, .shouldPropagate)
        CVBufferSetAttachment(pixelBuffer, kCVImageBufferTransferFunctionKey,
                              kCVImageBufferTransferFunction_sRGB, .shouldPropagate)
        CVBufferSetAttachment(pixelBuffer, kCVImageBufferColorPrimariesKey,
                              kCVImageBufferColorPrimaries_ITU_R_709_2, .shouldPropagate)
        return pixelBuffer
    }

    private func makeTarget(device: MTLDevice) throws -> MTLTexture {
        let descriptor = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm,
            width: width,
            height: height,
            mipmapped: false
        )
        descriptor.usage = [.renderTarget, .shaderRead, .shaderWrite]
        descriptor.storageMode = .shared
        return try XCTUnwrap(device.makeTexture(descriptor: descriptor))
    }

    private func percentile(_ values: [Double], _ fraction: Double) -> Double {
        values[min(values.count - 1, Int((Double(values.count - 1) * fraction).rounded()))]
    }

    private func benchmark(
        implementation: String,
        renderFrame: (CVPixelBuffer, MTLTexture, MTLCommandBuffer) -> Bool
    ) throws {
        guard let device = MTLCreateSystemDefaultDevice(),
              let queue = device.makeCommandQueue() else {
            throw XCTSkip("Metal is unavailable")
        }
        let target = try makeTarget(device: device)
        let buffers = try (0..<3).map { try makeNV12(width: width, height: height, seed: UInt8($0 + 1)) }

        func render(_ index: Int) throws -> (wall: Double, submit: Double, gpu: Double) {
            let command = try XCTUnwrap(queue.makeCommandBuffer())
            let start = CACurrentMediaTime()
            guard renderFrame(buffers[index % buffers.count], target, command) else {
                throw BenchmarkError.encodingFailed
            }
            let submitted = CACurrentMediaTime()
            let semaphore = DispatchSemaphore(value: 0)
            command.addCompletedHandler { _ in semaphore.signal() }
            command.commit()
            guard semaphore.wait(timeout: .now() + 2) == .success else {
                throw BenchmarkError.commandTimedOut
            }
            let end = CACurrentMediaTime()
            guard command.status == .completed, command.error == nil else {
                throw BenchmarkError.commandFailed(status: command.status, error: command.error)
            }
            let gpuStart = command.gpuStartTime
            let gpuEnd = command.gpuEndTime
            return (
                (end - start) * 1000,
                (submitted - start) * 1000,
                gpuEnd > gpuStart ? (gpuEnd - gpuStart) * 1000 : 0
            )
        }

        for index in 0..<warmup { _ = try render(index) }
        let allocatedBefore = device.currentAllocatedSize
        let memoryBefore = taskMemory()
        var wall: [Double] = []
        var submit: [Double] = []
        var gpu: [Double] = []
        for index in warmup..<(warmup + frames) {
            let sample = try render(index)
            wall.append(sample.wall)
            submit.append(sample.submit)
            gpu.append(sample.gpu)
        }
        let allocatedAfter = device.currentAllocatedSize
        let memoryAfter = taskMemory()

        wall.sort()
        submit.sort()
        gpu.sort()
        let result: [String: Any] = [
            "implementation": implementation,
            "width": width,
            "height": height,
            "frames": frames,
            "wall_ms_mean": wall.reduce(0, +) / Double(wall.count),
            "wall_ms_p50": percentile(wall, 0.50),
            "wall_ms_p95": percentile(wall, 0.95),
            "submit_ms_mean": submit.reduce(0, +) / Double(submit.count),
            "submit_ms_p50": percentile(submit, 0.50),
            "submit_ms_p95": percentile(submit, 0.95),
            "gpu_ms_mean": gpu.reduce(0, +) / Double(gpu.count),
            "gpu_ms_p50": percentile(gpu, 0.50),
            "gpu_ms_p95": percentile(gpu, 0.95),
            "metal_allocated_delta_bytes": allocatedAfter - allocatedBefore,
            "metal_allocated_after_bytes": allocatedAfter,
            "resident_memory_delta_bytes": Int64(memoryAfter.resident) - Int64(memoryBefore.resident),
            "physical_memory_delta_bytes": Int64(memoryAfter.physical) - Int64(memoryBefore.physical),
            "physical_peak_delta_bytes": Int64(memoryAfter.physicalPeak) - Int64(memoryBefore.physicalPeak),
        ]
        let data = try JSONSerialization.data(withJSONObject: result, options: [.prettyPrinted, .sortedKeys])
        print("VIDEO_RENDER_BENCHMARK \(String(decoding: data, as: UTF8.self).replacingOccurrences(of: "\n", with: ""))")
        try? data.write(to: URL(fileURLWithPath: "/tmp/nanoctl-render-\(implementation).json"))
        XCTAssertEqual(wall.count, frames)
    }

    @MainActor
    func testBenchmarkCoreImageNV12Render() throws {
        try XCTSkipUnless(
            ProcessInfo.processInfo.environment["NANOCTL_RUN_BENCHMARKS"] == "1",
            "Set NANOCTL_RUN_BENCHMARKS=1 to run NV12 render benchmarks"
        )
        let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
        var context: CIContext?
        try benchmark(implementation: "core-image") { buffer, target, command in
            if context == nil {
                context = CIContext(mtlDevice: target.device, options: [.cacheIntermediates: false])
            }
            guard let context else { return false }
            let bounds = CGRect(x: 0, y: 0, width: width, height: height)
            let black = CIImage(color: .black).cropped(to: bounds)
            let output = CIImage(cvPixelBuffer: buffer).composited(over: black)
            context.render(output, to: target, commandBuffer: command, bounds: bounds, colorSpace: colorSpace)
            return true
        }
    }

    @MainActor
    func testBenchmarkMetalNV12Render() throws {
        try XCTSkipUnless(
            ProcessInfo.processInfo.environment["NANOCTL_RUN_BENCHMARKS"] == "1",
            "Set NANOCTL_RUN_BENCHMARKS=1 to run NV12 render benchmarks"
        )
        var renderer: MetalNV12Renderer?
        try benchmark(implementation: "metal-nv12") { buffer, target, command in
            if renderer == nil {
                renderer = MetalNV12Renderer(device: target.device)
            }
            return renderer?.render(
                buffer: buffer,
                to: target,
                commandBuffer: command,
                rect: CGRect(x: 0, y: 0, width: width, height: height)
            ) ?? false
        }
    }
}
