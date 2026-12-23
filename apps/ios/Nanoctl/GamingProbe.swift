import CoreVideo
import Foundation
import Metal
import Darwin
import QuartzCore

/// A benchmark samples actual UDP sends. Only the phone's media clock is used
/// for the total. The Windows marker must survive capture, compression and display.
final class GamingProbe: @unchecked Sendable {
    static let shared = GamingProbe()

    // Simulator Metal cannot report presentation. Never start a run there.
    #if targetEnvironment(simulator)
    static let supportsPresentation = false
    #else
    static let supportsPresentation = true
    #endif

    private let lock = NSLock()
    // Use the same iOS 17 atomic gate as FlightRecorder. No probe lock in normal play.
    private var enabled: Int32 = 0
    var active: Bool { OSAtomicAdd32Barrier(0, &enabled) != 0 }
    private var assembly: [UInt32: (Double, Double)] = [:]
    private var run: UInt16 = 0
    private var owner: UInt64 = 0
    private var validUntil: Double = 0
    private var nextSample: Double = 0
    private var serial: UInt8 = 0
    private var pending: Sample?
    private var decoded: [ObjectIdentifier: Decode] = [:]
    private var report: ((Data) -> Void)?
    private var tally = Tally()

    /// How far the frames of one input got. Explains a marker that never matched.
    struct Tally: Equatable {
        var assembled = 0
        var decoded = 0
        var presented = 0
        var pixelFormat: OSType = 0

        var reason: String {
            if assembled == 0 { return "no_video" }
            if decoded == 0 { return "not_decoded" }
            if presented == 0 { return "not_presented" }
            if !GamingProbe.isReadable(pixelFormat) { return "pixel_format" }
            return "marker_not_in_picture"
        }
    }

    private struct Sample {
        let run: UInt16
        let id: UInt8
        let start: Double
    }

    private struct Decode {
        let sequence: UInt32
        let arrival: Double
        let assembled: Double
        let submit: Double
    }

    func arm(run: UInt16, owner: UInt64, report: @escaping (Data) -> Void) {
        lock.withLock {
            if self.run != run || self.owner != owner {
                pending = nil
                serial = 0
                nextSample = 0
                self.run = run
                self.owner = owner
            }
            validUntil = CACurrentMediaTime() + 1
            self.report = report
            OSAtomicCompareAndSwap32Barrier(0, 1, &enabled)
        }
    }

    func stop(owner: UInt64) {
        guard active else { return }
        lock.withLock {
            guard self.owner == owner else { return }
            OSAtomicCompareAndSwap32Barrier(1, 0, &enabled)
            validUntil = 0
            pending = nil
            decoded.removeAll()
            report = nil
        }
    }

    func tag(_ packet: Data, owner: UInt64) -> Data {
        guard active else { return packet }
        var missed: (UInt8, Tally)?
        let id: UInt8? = lock.withLock {
            guard validUntil != 0, self.owner == owner, serial < 255 else { return nil }
            let now = CACurrentMediaTime()
            guard now < validUntil, now >= nextSample else { return nil }
            if let pending { missed = (pending.id, tally) }
            tally = Tally()
            serial += 1
            nextSample = now + 0.5
            pending = Sample(run: run, id: serial, start: now)
            assembly.removeAll(keepingCapacity: true)
            decoded.removeAll(keepingCapacity: true)
            return serial
        }
        if let (id, tally) = missed, FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "video", event: "bench.marker_missed", fields: [
                "input": Int(id),
                "reason": tally.reason,
                "assembled": tally.assembled,
                "decoded": tally.decoded,
                "presented": tally.presented,
                "pixel_format": VTDecoderOutput.name(tally.pixelFormat),
            ])
        }
        guard let id else { return packet }
        var tagged = packet
        tagged[tagged.startIndex + 1] = id
        return tagged
    }

    func assembled(sequence: UInt32, arrival: Double?) {
        guard active else { return }
        let now = CACurrentMediaTime()
        lock.withLock {
            guard pending != nil, now < nextSample else { return }
            if assembly.count >= 64 { assembly.removeAll(keepingCapacity: true) }
            assembly[sequence] = (arrival ?? now, now)
            tally.assembled += 1
        }
    }

    func decode(_ buffer: CVPixelBuffer, sequence: UInt32, submitted: Double) {
        guard active else { return }
        lock.withLock {
            guard let pending, submitted < nextSample,
                  let (arrival, complete) = assembly.removeValue(forKey: sequence),
                  pending.start <= arrival, arrival <= complete, complete <= submitted else { return }
            tally.decoded += 1
            if decoded.count >= 32 { decoded.removeAll(keepingCapacity: true) }
            decoded[ObjectIdentifier(buffer)] = Decode(sequence: sequence, arrival: arrival, assembled: complete, submit: submitted)
        }
    }

    private func onPresentation(_ drawable: CAMetalDrawable, handler: @escaping @Sendable (Double) -> Void) {
        #if !targetEnvironment(simulator)
        drawable.addPresentedHandler { handler($0.presentedTime) }
        #endif
    }

    func observe(_ drawable: CAMetalDrawable, buffer: CVPixelBuffer, received: Double, render: Double) {
        guard active else { return }
        let match: (Sample, Decode)? = lock.withLock {
            guard let pending, received < nextSample, let frame = decoded[ObjectIdentifier(buffer)],
                  frame.submit <= received, received <= render else { return nil }
            return (pending, frame)
        }
        guard let (sample, frame) = match else { return }
        onPresentation(drawable) { [weak self] time in
            guard let self, time >= render, time - sample.start < 0.5,
                  self.lock.withLock({
                      guard self.pending?.start == sample.start else { return false }
                      self.tally.presented += 1
                      self.tally.pixelFormat = CVPixelBufferGetPixelFormatType(buffer)
                      return true
                  }),
                  Self.matches(buffer, run: sample.run, id: sample.id) else { return }
            let send: ((Data) -> Void)? = self.lock.withLock {
                guard self.pending?.start == sample.start else { return nil }
                self.pending = nil
                return self.report
            }
            var data = Data()
            func append<T: FixedWidthInteger>(_ n: T) {
                withUnsafeBytes(of: n.littleEndian) { data.append(contentsOf: $0) }
            }
            append(sample.run)
            append(sample.id)
            append(frame.sequence)
            for at in [frame.arrival, frame.assembled, frame.submit, received, render, time] {
                append(UInt16(((at - sample.start) * 10_000).rounded()))
            }
            send?(data)
        }
    }

    static func isReadable(_ format: OSType) -> Bool {
        VTDecoderOutput.formats.contains(format)
    }

    // Read only 32 luma samples after presentation. No pixel data leaves the phone.
    static func matches(_ buffer: CVPixelBuffer, run: UInt16, id: UInt8) -> Bool {
        guard isReadable(CVPixelBufferGetPixelFormatType(buffer)),
              CVPixelBufferLockBaseAddress(buffer, .readOnly) == kCVReturnSuccess else { return false }
        defer { CVPixelBufferUnlockBaseAddress(buffer, .readOnly) }
        guard let plane = CVPixelBufferGetBaseAddressOfPlane(buffer, 0) else { return false }
        let width = CVPixelBufferGetWidthOfPlane(buffer, 0)
        let y = CVPixelBufferGetHeightOfPlane(buffer, 0) / 64
        let row = plane.advanced(by: y * CVPixelBufferGetBytesPerRowOfPlane(buffer, 0))
        let check = UInt8(truncatingIfNeeded: run >> 8) ^ UInt8(truncatingIfNeeded: run) ^ id ^ 0xa5
        let word = UInt32(run) << 16 | UInt32(id) << 8 | UInt32(check)
        for i in 0..<32 {
            let value = row.load(fromByteOffset: width * (2 * i + 1) / 256, as: UInt8.self)
            let white = word & (1 << (31 - i)) != 0
            if white ? value < 160 : value > 96 { return false }
        }
        return true
    }
}
