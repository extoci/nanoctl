import Foundation
import XCTest
@testable import Nanoctl

private func benchmarkTaskMemory() -> (resident: UInt64, physical: UInt64, physicalPeak: UInt64) {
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

/// Realistic packet-loss/reassembly benchmarks for the native UDP video hot path.
/// The payload bytes are opaque to reassembly and FEC; realism comes from the
/// compressed-size distribution, fragmentation, packet ordering, loss bursts,
/// parity ratios, keyframe sizes, and wire headers of high-motion 1080p60/4K60.
/// Loss runs condition on FEC-bounded data loss with intact parity packets.
final class VideoReassemblyBenchmarkTests: XCTestCase {
    private struct Profile {
        let name: String
        let width: Int
        let height: Int
        let bitrateMbps: Double
        let fps: Int
        let keyframeInterval: Int
        let keyframeScale: Double

        var averageFrameBytes: Int { Int(bitrateMbps * 1_000_000 / 8 / Double(fps)) }
    }

    private struct BenchmarkFrame {
        let seq: UInt32
        let isKey: Bool
        let chunks: [Data]
        let parity: [Data]

        var bytes: Int { chunks.reduce(0) { $0 + $1.count } }
        var parts: Int { chunks.count }
    }

    private struct PacketEvent {
        let seq: UInt32
        let part: Int
        let isParity: Bool
        let data: Data
    }

    private enum StreamOrdering: String {
        case ordered
        case reordered
    }

    private struct StreamSummary {
        let durationsMs: [Double]
        let fecDurationsMs: [Double]
        let reassembled: Int
        let fecRecovered: Int
        let bytes: Int
        let memoryBefore: (resident: UInt64, physical: UInt64, physicalPeak: UInt64)
        let memoryAfter: (resident: UInt64, physical: UInt64, physicalPeak: UInt64)
        let status: DCVideoReceiver.Status
        let repairRequests: Int
        let repairedParts: Int
        let offeredPackets: Int
        let droppedPackets: Int
    }

    private let profiles = [
        Profile(name: "1080p60-high-motion-15mbps", width: 1920, height: 1080,
                bitrateMbps: 15, fps: 60, keyframeInterval: 120, keyframeScale: 4.4),
        Profile(name: "4k60-high-motion-35mbps", width: 3840, height: 2160,
                bitrateMbps: 35, fps: 60, keyframeInterval: 120, keyframeScale: 3.2),
    ]
    private let chunkSize = 1160
    private let benchmarkFrames = 144

    private func requireBenchmarks() throws {
        #if !DEBUG
        throw XCTSkip("Video reassembly benchmarks require Debug observer and decoder bypass hooks")
        #else
        // xcodebuild does not reliably forward shell environment variables into
        // hosted iOS tests, so local benchmark runs can opt in with either the
        // conventional variable or a sentinel file.
        try XCTSkipUnless(
            ProcessInfo.processInfo.environment["NANOCTL_RUN_BENCHMARKS"] == "1"
                || FileManager.default.fileExists(atPath: "/tmp/NANOCTL_RUN_BENCHMARKS"),
            "Set NANOCTL_RUN_BENCHMARKS=1 to run video reassembly benchmarks"
        )
        #endif
    }

    func testBenchmarkVideoReassemblyFecAndNackPipeline() throws {
        try requireBenchmarks()
        for profile in profiles {
            let frames = makeFrames(profile: profile, count: benchmarkFrames, seed: 0x5eed)
            XCTAssertFalse(frames.isEmpty)

            for ordering in [StreamOrdering.ordered, .reordered] {
                let summary = runStreamBenchmark(
                    frames: frames,
                    lossRate: 0,
                    includeFec: true,
                    ordering: ordering,
                    repairImmediately: false
                )
                emitStreamResult(
                    name: "reassembly-\(ordering.rawValue)", profile: profile,
                    lossRate: 0, summary: summary
                )
            }

            for lossRate in [0.02, 0.05, 0.08] {
                let summary = runStreamBenchmark(
                    frames: frames,
                    lossRate: lossRate,
                    includeFec: true,
                    ordering: .reordered,
                    repairImmediately: false
                )
                emitStreamResult(
                    name: "fec-bursty-recovery", profile: profile,
                    lossRate: lossRate, summary: summary
                )
                try emitDirectFecResult(profile: profile, frames: frames, lossRate: lossRate)
            }

            let nack = runStreamBenchmark(
                frames: frames,
                lossRate: 0.05,
                includeFec: false,
                ordering: .reordered,
                repairImmediately: true
            )
            emitStreamResult(
                name: "nack-hole-repair", profile: profile,
                lossRate: 0.05, summary: nack
            )
        }
    }

    private func runStreamBenchmark(
        frames: [BenchmarkFrame],
        lossRate: Double,
        includeFec: Bool,
        ordering: StreamOrdering,
        repairImmediately: Bool
    ) -> StreamSummary {
        let events = makePacketStream(
            frames: frames,
            lossRate: lossRate,
            includeFec: includeFec,
            ordering: ordering
        )
        let frameLookup = Dictionary(frames.map { ($0.seq, $0) }, uniquingKeysWith: { first, _ in first })
        let offeredPackets = frames.reduce(0) { $0 + $1.parts + (includeFec ? $1.parity.count : 0) }
        let completion = XCTestExpectation(description: "All expected frames reassemble")
        completion.expectedFulfillmentCount = frames.count
        completion.assertForOverFulfill = true
        let receiver = DCVideoReceiver()
        #if DEBUG
        receiver.disablesDecoderForBenchmarks = true
        #endif
        receiver.requestRepair = { _, _ in }
        var durations: [Double] = []
        var fecDurations: [Double] = []
        var completedSequences = Set<UInt32>()
        var bytes = 0
        #if DEBUG
        receiver.reassemblyObserver = { timing in
            completedSequences.insert(timing.seq)
            completion.fulfill()
            bytes += timing.bytes
            guard let firstSeen = timing.firstSeen else { return }
            let duration = max(0, (timing.completedAt - firstSeen) * 1000)
            durations.append(duration)
            if timing.fecRecovered { fecDurations.append(duration) }
        }
        #endif
        var repairRequests = 0
        var repairedParts = 0
        if repairImmediately {
            receiver.requestRepair = { [weak receiver] seq, missing in
                repairRequests += 1
                repairedParts += missing.count
                guard let frame = frameLookup[seq] else { return }
                for part in missing {
                    let index = Int(part)
                    guard index < frame.chunks.count else { continue }
                    receiver?.receive(self.fragmentPacket(
                        seq: frame.seq, isKey: frame.isKey, part: index,
                        parts: frame.parts, payload: frame.chunks[index]
                    ))
                }
            }
        }

        let before = benchmarkTaskMemory()
        if repairImmediately {
            // Real loss repair is paced: at 60–120 Hz only a few partial frames are
            // outstanding before the first NACK response returns. Flooding all 144
            // frames instantly would hit the deliberate 2 MiB pending cap instead.
            var index = 0
            while index < events.count {
                var batchSeqs = Set<UInt32>()
                while index < events.count, batchSeqs.count < 6 || batchSeqs.contains(events[index].seq) {
                    batchSeqs.insert(events[index].seq)
                    receiver.receive(events[index].data)
                    index += 1
                }
                // The test compresses wall-clock pacing. Synchronize each batch
                // with the serial receive queue so a burst cannot create an
                // artificial multihundred-millisecond backlog that real 60 Hz
                // network arrival would never produce.
                _ = receiver.statusSnapshot()
                Thread.sleep(forTimeInterval: 0.1)
                _ = receiver.takeLinkStats()
            }
        } else {
            for event in events {
                receiver.receive(event.data)
            }
            _ = receiver.takeLinkStats()
        }
        // Timer-driven repairs must complete every expected access unit before
        // the run can contribute benchmark measurements.
        let completionResult = XCTWaiter.wait(for: [completion], timeout: 0.8)
        let after = benchmarkTaskMemory()
        let status = receiver.statusSnapshot()
        receiver.stop()
        // statusSnapshot synchronizes with the receiver queue. Drain stop() so
        // callbacks cannot mutate the samples or repair counters during summary reads.
        _ = receiver.statusSnapshot()
        XCTAssertEqual(completionResult, .completed, "Timed out before all frames reassembled")
        XCTAssertEqual(completedSequences, Set(frames.map { $0.seq }))
        XCTAssertEqual(durations.count, frames.count, "Every frame must have a timing sample")
        return StreamSummary(
            durationsMs: durations,
            fecDurationsMs: fecDurations,
            reassembled: durations.count,
            fecRecovered: fecDurations.count,
            bytes: bytes,
            memoryBefore: before,
            memoryAfter: after,
            status: status,
            repairRequests: repairRequests,
            repairedParts: repairedParts,
            offeredPackets: offeredPackets,
            droppedPackets: offeredPackets - events.count
        )
    }

    private func emitDirectFecResult(profile: Profile, frames: [BenchmarkFrame], lossRate: Double) throws {
        var samples: [Double] = []
        var recoveredBytes = 0
        var recoveredParts = 0
        let candidates = frames.filter { frame in
            !missingIndices(parts: frame.parts, lossRate: lossRate, parityCount: frame.parity.count, seed: frame.seq).isEmpty
        }
        XCTAssertFalse(candidates.isEmpty, "The direct FEC workload must require recovery")
        let offeredPackets = candidates.reduce(0) { $0 + $1.parts + $1.parity.count }
        let before = benchmarkTaskMemory()
        for frame in candidates {
            var receivedData: [Data?] = frame.chunks.map { $0 }
            let missing = missingIndices(
                parts: frame.parts,
                lossRate: lossRate,
                parityCount: frame.parity.count,
                seed: frame.seq
            )
            for index in missing { receivedData[index] = nil }
            var parity: [Int: Data] = [:]
            for (index, shard) in frame.parity.enumerated() { parity[index] = shard }
            let started = DispatchTime.now().uptimeNanoseconds
            let recovered = VideoFecCodec.recover(
                parts: frame.parts,
                parityCount: frame.parity.count,
                receivedData: receivedData,
                receivedParity: parity
            )
            let ended = DispatchTime.now().uptimeNanoseconds
            let recoveredChunks = try XCTUnwrap(recovered, "FEC recovery failed for frame \(frame.seq)")
            XCTAssertEqual(recoveredChunks, frame.chunks, "FEC must recover the original chunks")
            recoveredBytes += recoveredChunks.reduce(0) { $0 + $1.count }
            recoveredParts += missing.count
            samples.append(Double(ended - started) / 1_000_000)
        }
        let after = benchmarkTaskMemory()
        XCTAssertEqual(samples.count, candidates.count)
        emit([
            "benchmark": "fec-codec-direct",
            "profile": profile.name,
            "width": profile.width,
            "height": profile.height,
            "bitrate_mbps": profile.bitrateMbps,
            "loss_model": "conditional-fec-bounded-recovery",
            "nominal_loss_rate": lossRate,
            "measured_packet_loss_rate": offeredPackets > 0 ? Double(recoveredParts) / Double(offeredPackets) : 0,
            "offered_packets": offeredPackets,
            "dropped_packets": recoveredParts,
            "parity_packets_dropped": 0,
            "expected_recoveries": candidates.count,
            "recoveries": samples.count,
            "recovered_parts_total": recoveredParts,
            "recovered_bytes_total": recoveredBytes,
            "fec_ms_mean": mean(samples),
            "fec_ms_p50": percentile(samples, 0.50),
            "fec_ms_p95": percentile(samples, 0.95),
            "fec_ms_p99": percentile(samples, 0.99),
            "resident_memory_delta_bytes": Int64(after.resident) - Int64(before.resident),
            "physical_memory_delta_bytes": Int64(after.physical) - Int64(before.physical),
            "physical_peak_delta_bytes": Int64(after.physicalPeak) - Int64(before.physicalPeak),
        ], fileName: "nanoctl-fec-direct-\(profile.name)-\(Int(lossRate * 100)).json")
    }

    private func emitStreamResult(
        name: String,
        profile: Profile,
        lossRate: Double,
        summary: StreamSummary
    ) {
        emit([
            "benchmark": name,
            "profile": profile.name,
            "width": profile.width,
            "height": profile.height,
            "bitrate_mbps": profile.bitrateMbps,
            "loss_model": "conditional-fec-bounded-recovery",
            "nominal_loss_rate": lossRate,
            "measured_packet_loss_rate": summary.offeredPackets > 0 ? Double(summary.droppedPackets) / Double(summary.offeredPackets) : 0,
            "offered_packets": summary.offeredPackets,
            "dropped_packets": summary.droppedPackets,
            "parity_packets_dropped": 0,
            "frames": benchmarkFrames,
            "reassembled_frames": summary.reassembled,
            "input_bytes": summary.bytes,
            "reassembly_ms_mean": mean(summary.durationsMs),
            "reassembly_ms_p50": percentile(summary.durationsMs, 0.50),
            "reassembly_ms_p95": percentile(summary.durationsMs, 0.95),
            "reassembly_ms_p99": percentile(summary.durationsMs, 0.99),
            "fec_recoveries": summary.fecRecovered,
            "fec_frame_ms_mean": mean(summary.fecDurationsMs),
            "fec_frame_ms_p50": percentile(summary.fecDurationsMs, 0.50),
            "fec_frame_ms_p95": percentile(summary.fecDurationsMs, 0.95),
            "fec_frame_ms_p99": percentile(summary.fecDurationsMs, 0.99),
            "decoder_queue_frames_fed": summary.status.stats.fed,
            "sequence_gaps": summary.status.stats.gaps,
            "late_frames": summary.status.stats.late,
            "pending_frames": summary.status.pendingCount,
            "pending_bytes": summary.status.pendingBytes,
            "repair_requests": summary.repairRequests,
            "repair_parts": summary.repairedParts,
            "resident_memory_delta_bytes": Int64(summary.memoryAfter.resident) - Int64(summary.memoryBefore.resident),
            "physical_memory_delta_bytes": Int64(summary.memoryAfter.physical) - Int64(summary.memoryBefore.physical),
            "physical_peak_delta_bytes": Int64(summary.memoryAfter.physicalPeak) - Int64(summary.memoryBefore.physicalPeak),
        ], fileName: "nanoctl-\(name)-\(profile.name)-\(Int(lossRate * 100)).json")
    }

    private func emit(_ object: [String: Any], fileName: String) {
        guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.prettyPrinted, .sortedKeys]) else { return }
        print("VIDEO_REASSEMBLY_BENCHMARK \(String(decoding: data, as: UTF8.self).replacingOccurrences(of: "\n", with: ""))")
        try? data.write(to: URL(fileURLWithPath: "/tmp/\(fileName)"))
    }

    private func makeFrames(profile: Profile, count: Int, seed: UInt32) -> [BenchmarkFrame] {
        (0..<count).map { index in
            let seq = UInt32(index)
            let isKey = index % profile.keyframeInterval == 0
            let noise = unitNoise(seed &+ seq &* 97)
            let motionBurst = index % 17 < 3 ? 1.12 : 1.0
            let size: Int
            if isKey {
                size = Int(Double(profile.averageFrameBytes) * profile.keyframeScale * (0.9 + 0.2 * noise))
            } else {
                size = Int(Double(profile.averageFrameBytes) * (0.84 + 0.32 * noise) * motionBurst)
            }
            let parts = max(2, (size + chunkSize - 1) / chunkSize)
            precondition(parts <= 239, "benchmark keyframe exceeds the FEC wire shard limit")
            let chunks = (0..<parts).map { part in
                let start = part * chunkSize
                let length = min(chunkSize, size - start)
                return patternedData(count: length, seed: seq &+ UInt32(part))
            }
            let parityCount: Int
            if isKey {
                parityCount = min(16, max(2, Int(ceil(Double(parts) * 0.15))))
            } else {
                parityCount = min(12, max(1, Int(ceil(Double(parts) * 0.15))))
            }
            return BenchmarkFrame(
                seq: seq,
                isKey: isKey,
                chunks: chunks,
                parity: VideoFecCodec.encodeParityShards(chunks: chunks, parityCount: parityCount)
            )
        }
    }

    private func patternedData(count: Int, seed: UInt32) -> Data {
        var pattern = [UInt8](repeating: 0, count: 64)
        for index in pattern.indices {
            let value = UInt32(index &* 31 &+ 17) &+ seed &* 13 &+ UInt32(index / 7)
            pattern[index] = UInt8(truncatingIfNeeded: value)
        }
        var out = Data()
        out.reserveCapacity(count)
        while out.count < count {
            out.append(contentsOf: pattern.prefix(min(pattern.count, count - out.count)))
        }
        return out
    }

    private func unitNoise(_ seed: UInt32) -> Double {
        var x = seed == 0 ? 0x9e3779b9 : seed
        x ^= x << 13
        x ^= x >> 17
        x ^= x << 5
        return Double(x % 1024) / 1024.0
    }

    private func parityCount(parts: Int, isKey: Bool) -> Int {
        if isKey {
            return min(16, max(2, Int(ceil(Double(parts) * 0.15))))
        }
        return min(12, max(1, Int(ceil(Double(parts) * 0.15))))
    }

    private func missingIndices(parts: Int, lossRate: Double, parityCount: Int, seed: UInt32) -> [Int] {
        // Conditional recovery workload: drop at least one data packet per frame,
        // cap loss at the FEC capacity, and retain every parity packet. The nominal
        // rate is a target for data loss, not an independent wire packet loss rate.
        // Results report initial dropped packets / all offered data and parity
        // packets. NACK retransmissions are excluded from that denominator.
        guard lossRate > 0 else { return [] }
        let desired = max(1, min(parityCount, Int((Double(parts) * lossRate).rounded())))
        let burstCount = desired >= 4 ? 2 : 1
        var missing = Set<Int>()
        for burst in 0..<burstCount {
            let centerNoise = unitNoise(seed &+ UInt32(burst &* 8191))
            let center = 1 + Int(centerNoise * Double(max(1, parts - 3)))
            let burstLength = Int(ceil(Double(desired) / Double(burstCount)))
            for offset in 0..<burstLength {
                missing.insert((center + offset) % parts)
                if missing.count == desired { break }
            }
            if missing.count == desired { break }
        }
        var filler = 0
        while missing.count < desired {
            missing.insert((filler * 7 + Int(seed)) % parts)
            filler += 1
        }
        return Array(missing).sorted()
    }

    private func makePacketStream(
        frames: [BenchmarkFrame],
        lossRate: Double,
        includeFec: Bool,
        ordering: StreamOrdering
    ) -> [PacketEvent] {
        var stream: [PacketEvent] = []
        stream.reserveCapacity(frames.reduce(0) { $0 + $1.parts + $1.parity.count })
        var heldTail: [PacketEvent] = []
        for frame in frames {
            // NACK runs measure steady-state hole repair. Keep the opening
            // keyframe and its immediate reference chain intact; cold-start IDR
            // loss is a recovery policy scenario, not a hole-latency benchmark.
            let effectiveLossRate = includeFec || frame.seq >= 3 ? lossRate : 0
            let missing = Set(missingIndices(
                parts: frame.parts,
                lossRate: effectiveLossRate,
                parityCount: frame.parity.count,
                seed: frame.seq &+ 19
            ))
            var events: [PacketEvent] = []
            for (part, chunk) in frame.chunks.enumerated() where !missing.contains(part) {
                events.append(PacketEvent(
                    seq: frame.seq,
                    part: part,
                    isParity: false,
                    data: fragmentPacket(seq: frame.seq, isKey: frame.isKey, part: part, parts: frame.parts, payload: chunk)
                ))
            }
            if ordering == .reordered {
                // Small transport jitter: neighboring datagrams overtake one another,
                // while preserving realistic bursts rather than adversarially reversing
                // the whole access unit.
                var index = 1
                while index + 2 < min(events.count, 18) {
                    events.swapAt(index, index + 2)
                    index += 5
                }
            }
            if includeFec {
                for (index, shard) in frame.parity.enumerated() {
                    events.append(PacketEvent(
                        seq: frame.seq,
                        part: index,
                        isParity: true,
                        data: fecPacket(seq: frame.seq, isKey: frame.isKey, index: index,
                                        parts: frame.parts, parityCount: frame.parity.count, shard: shard)
                    ))
                }
            }
            if ordering == .reordered, frame.seq % 9 == 3, events.count > 8 {
                heldTail = Array(events.suffix(2))
                events.removeLast(2)
            }
            stream.append(contentsOf: events)
            if ordering == .reordered, frame.seq % 9 == 4, !heldTail.isEmpty {
                stream.append(contentsOf: heldTail)
                heldTail.removeAll()
            }
        }
        stream.append(contentsOf: heldTail)
        return stream
    }

    private func fragmentPacket(seq: UInt32, isKey: Bool, part: Int, parts: Int, payload: Data) -> Data {
        var out = Data()
        out.reserveCapacity(17 + payload.count)
        var seqLE = seq.littleEndian
        var partLE = UInt16(part).littleEndian
        var partsLE = UInt16(parts).littleEndian
        var sentMs = UInt64(Date().timeIntervalSince1970 * 1000).littleEndian
        withUnsafeBytes(of: &seqLE) { out.append(contentsOf: $0) }
        out.append((isKey ? 1 : 0) | 2 | 4)
        withUnsafeBytes(of: &partLE) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: &partsLE) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: &sentMs) { out.append(contentsOf: $0) }
        out.append(payload)
        return udpVideoPayloadSlice(out)
    }

    private func fecPacket(seq: UInt32, isKey: Bool, index: Int, parts: Int, parityCount: Int, shard: Data) -> Data {
        var out = Data()
        out.reserveCapacity(10 + shard.count)
        var seqLE = seq.littleEndian
        var indexLE = UInt16(index).littleEndian
        var partsLE = UInt16(parts).littleEndian
        withUnsafeBytes(of: &seqLE) { out.append(contentsOf: $0) }
        out.append((isKey ? 1 : 0) | 0x10)
        withUnsafeBytes(of: &indexLE) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: &partsLE) { out.append(contentsOf: $0) }
        out.append(UInt8(parityCount))
        out.append(shard)
        return udpVideoPayloadSlice(out)
    }

    private func udpVideoPayloadSlice(_ packet: Data) -> Data {
        // UdpWire hands DCVideo a zero-copy slice beginning after the 10-byte
        // transport header. Preserve that nonzero-index shape in the benchmark;
        // it is the production input representation rather than normalized data.
        var wire = Data(repeating: 0, count: UdpWire.headerLength)
        wire.append(packet)
        return wire[UdpWire.headerLength..<wire.endIndex]
    }

    private func mean(_ values: [Double]) -> Double {
        guard !values.isEmpty else { return 0 }
        return values.reduce(0, +) / Double(values.count)
    }

    private func percentile(_ values: [Double], _ fraction: Double) -> Double {
        guard !values.isEmpty else { return 0 }
        let sorted = values.sorted()
        return sorted[min(sorted.count - 1, Int((Double(sorted.count - 1) * fraction).rounded()))]
    }
}
