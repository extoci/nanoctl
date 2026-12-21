import XCTest
@testable import Nanoctl

final class DCVideoTests: XCTestCase {
    func testRepairRetriesUseShorterIntervalsOnLowRttLinks() {
        for (rtt, interval) in [(3.0, 0.015), (10, 0.020), (20, 0.040), (120, 0.140)] {
            XCTAssertEqual(DCVideoReceiver.repairRetryInterval(rttMs: rtt), interval, accuracy: 0.000001)
        }
        XCTAssertEqual(DCVideoReceiver.repairRetryInterval(rttMs: nil), 0.08)
    }

    func testInputLossSnapshotDoesNotWaitForBusyVideoQueue() {
        let queue = DispatchQueue(label: "nanoctl.test.busy-video")
        let receiver = DCVideoReceiver(queue: queue)
        receiver.receive(message(0, keyframe: true))
        receiver.receive(message(2, keyframe: true))
        queue.sync {}
        let busy = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        defer {
            release.signal()
            receiver.stop()
        }
        queue.async {
            busy.signal()
            release.wait()
        }
        XCTAssertEqual(busy.wait(timeout: .now() + 2), .success)
        let read = expectation(description: "input reads loss while video queue is blocked")
        DispatchQueue.global(qos: .userInteractive).async {
            XCTAssertTrue(receiver.hasRecentLoss())
            read.fulfill()
        }
        wait(for: [read], timeout: 1)
    }

    func testAsyncStatsDrainLossOnceAndKeepCumulativeCounters() async {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        receiver.receive(message(0, keyframe: true))
        receiver.receive(message(2, keyframe: true))
        let (status, link) = await receiver.collectStats()
        XCTAssertEqual(status.stats.msgs, 2)
        XCTAssertEqual(link.lost, 1)
        XCTAssertEqual(link.frames, 2)
        XCTAssertFalse(receiver.hasRecentLoss())
        let (next, empty) = await receiver.collectStats()
        XCTAssertEqual(next.stats.msgs, 2)
        XCTAssertEqual(empty.frames, 0)
        XCTAssertEqual(empty.lost, 0)
    }

    func testLossSnapshotTracksCurrentStatsWindow() {
        let queue = DispatchQueue(label: "nanoctl.test.loss-window")
        let receiver = DCVideoReceiver(queue: queue)
        defer { receiver.stop() }
        XCTAssertFalse(receiver.hasRecentLoss())
        receiver.receive(message(0, keyframe: true))
        receiver.receive(message(2, keyframe: true))
        queue.sync {}
        XCTAssertTrue(receiver.hasRecentLoss())
        XCTAssertEqual(receiver.takeLinkStats().lost, 1)
        XCTAssertFalse(receiver.hasRecentLoss())
        receiver.receive(message(4, keyframe: true))
        queue.sync {}
        XCTAssertTrue(receiver.hasRecentLoss())
    }

    private func nonzeroSlice(_ data: Data) -> Data {
        var wrapped = Data(repeating: 0xee, count: 10)
        wrapped.append(data)
        wrapped.append(0xee)
        return wrapped[10..<(wrapped.count - 1)]
    }

    private func fecPacket(_ seq: UInt32, keyframe: Bool = false, index: UInt16 = 0,
                           parts: UInt16, parityCount: UInt8 = 1, shard: Data) -> Data {
        var seqLE = seq.littleEndian
        var indexLE = index.littleEndian
        var partsLE = parts.littleEndian
        var data = Data(bytes: &seqLE, count: 4)
        data.append(keyframe ? 0x11 : 0x10)
        withUnsafeBytes(of: &indexLE) { data.append(contentsOf: $0) }
        withUnsafeBytes(of: &partsLE) { data.append(contentsOf: $0) }
        data.append(parityCount)
        data.append(shard)
        return data
    }


    func testFecEncoderMatchesRustCauchyWireVectors() {
        let chunks = [Data([1, 2, 3]), Data([4, 5]), Data([6])]
        let shards = VideoFecCodec.encodeParityShards(chunks: chunks, parityCount: 2)
        let expected: [[UInt8]] = [
            [0x3d, 0x00, 0xf6, 0x02, 0x8f],
            [0xa7, 0x00, 0x03, 0x79, 0x01],
        ]
        XCTAssertEqual(shards.map { Array($0) }, expected)
        let recovered = VideoFecCodec.recover(
            parts: 3,
            parityCount: 2,
            receivedData: [chunks[0], nil, nil],
            receivedParity: [0: shards[0], 1: shards[1]]
        )
        XCTAssertEqual(recovered ?? [], chunks)
    }

    func testFecRecoveryHandlesVariableTailSizesAndMultiPacketLoss() {
        var chunks: [Data] = []
        for index in 0..<9 {
            let count = index == 8 ? 37 : 1160
            var bytes = [UInt8]()
            bytes.reserveCapacity(count)
            for byte in 0..<count {
                bytes.append(UInt8((byte + index * 31) & 0xff))
            }
            chunks.append(Data(bytes))
        }
        var tailBytes = [UInt8]()
        for byte in 0..<173 { tailBytes.append(UInt8((byte + 11) & 0xff)) }
        chunks[3] = Data(tailBytes)
        chunks[6] = Data()
        let parity = VideoFecCodec.encodeParityShards(chunks: chunks, parityCount: 3)
        var received: [Data?] = chunks
        received[1] = nil
        received[3] = nil
        received[6] = nil
        let recovered = VideoFecCodec.recover(
            parts: chunks.count,
            parityCount: 3,
            receivedData: received,
            receivedParity: [0: parity[0], 1: parity[1], 2: parity[2]]
        )
        XCTAssertEqual(recovered ?? [], chunks)
    }

    func testFecPendingLimitEvictsOldestFrameAndKeepsRecentParity() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        receiver.requestRepair = { _, _ in }
        receiver.receive(message(0, keyframe: true))
        _ = receiver.takeLinkStats()
        let chunks = [Data([1]), Data([2]), Data([3])]
        let shard = VideoFecCodec.encodeParityShards(chunks: chunks, parityCount: 1)[0]
        for seq in UInt32(1)...UInt32(33) {
            receiver.receive(fecPacket(seq, parts: 3, shard: shard))
        }
        XCTAssertEqual(receiver.statusSnapshot().pendingCount, 32)
        // The oldest frame has lost its parity. A recent frame still recovers.
        for seq in [UInt32(1), UInt32(33)] {
            for part in 0..<2 {
                receiver.receive(fragment(seq, keyframe: false, part: UInt16(part), parts: 3,
                                          payload: Array(chunks[part])))
            }
        }
        XCTAssertEqual(receiver.statusSnapshot().stats.fecRecovered, 1)
        receiver.receive(fragment(1, keyframe: false, part: 2, parts: 3, payload: [3]))
        XCTAssertEqual(receiver.statusSnapshot().stats.fecRecovered, 1)
        XCTAssertEqual(receiver.takeLinkStats().frames, 1, "the evicted frame was already counted as lost")
    }

    func testDataAndFecSharePendingByteBudget() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        receiver.requestRepair = { _, _ in }
        let payload = [UInt8](repeating: 7, count: 1160)
        let shard = Data(repeating: 7, count: 1162)
        // Keyframes retain their full 1.2 s assembly window during this test.
        for seq in UInt32(1)...UInt32(8) {
            for part in UInt16(0)..<UInt16(200) {
                receiver.receive(fragment(seq, keyframe: true, part: part, parts: 239, payload: payload))
            }
            for parity in UInt16(0)..<UInt16(16) {
                receiver.receive(fecPacket(seq, keyframe: true, index: parity, parts: 239,
                                           parityCount: 16, shard: shard))
            }
        }
        // Fill the remaining budget with valid data chunks, leaving 1000 bytes.
        // One parity shard must then evict the oldest frame, below the count cap.
        let metadataBytes = 239 * MemoryLayout<Data?>.stride
        let room = DCVideoReceiver.pendingByteLimit - receiver.statusSnapshot().pendingBytes - metadataBytes - 1000
        XCTAssertGreaterThan(room, 0)
        guard room > 0 else { return }
        var remaining = room
        var part: UInt16 = 0
        while remaining > 0 {
            let count = min(remaining, 1160)
            receiver.receive(fragment(9, keyframe: true, part: part, parts: 239,
                                      payload: Array(payload.prefix(count))))
            remaining -= count
            part += 1
        }
        let before = receiver.statusSnapshot()
        XCTAssertEqual(before.pendingCount, 9)
        XCTAssertEqual(before.pendingBytes, DCVideoReceiver.pendingByteLimit - 1000)
        receiver.receive(fecPacket(9, keyframe: true, parts: 239, parityCount: 16, shard: shard))
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.pendingCount, 8)
        XCTAssertLessThanOrEqual(status.pendingBytes, DCVideoReceiver.pendingByteLimit)
        XCTAssertGreaterThan(status.pendingBytes, DCVideoReceiver.pendingByteLimit / 2)
        receiver.stop()
        XCTAssertEqual(receiver.statusSnapshot().pendingBytes, 0)
    }


    func testVideoAndFecAcceptNonZeroDataSlices() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        receiver.receive(nonzeroSlice(message(0, keyframe: true)))
        XCTAssertEqual(receiver.takeLinkStats().frames, 1)

        let chunks = [Data([1]), Data([2])]
        let shard = VideoFecCodec.encodeParityShards(chunks: chunks, parityCount: 1)[0]
        receiver.receive(nonzeroSlice(fecPacket(1, parts: 2, shard: shard)))
        receiver.receive(nonzeroSlice(fragment(1, keyframe: false, part: 0, parts: 2, payload: [1])))
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.stats.fecRecovered, 1)
        XCTAssertEqual(receiver.takeLinkStats().frames, 1)
    }

    func testSequenceWrapDeliversAcrossZeroWithoutReordering() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        receiver.receive(message(UInt32.max, keyframe: true))
        receiver.receive(message(0))
        receiver.receive(message(1))
        let stats = receiver.takeLinkStats()
        XCTAssertEqual(stats.frames, 3)
        XCTAssertEqual(stats.lost, 0)
        XCTAssertEqual(receiver.statusSnapshot().expectedSeq, 2)
    }

    func testDelayedOlderKeyframeCannotMoveStreamBackward() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        receiver.receive(message(10, keyframe: true))
        receiver.receive(message(20, keyframe: true))
        receiver.receive(message(15, keyframe: true))
        receiver.receive(message(21))
        let stats = receiver.takeLinkStats()
        XCTAssertEqual(stats.frames, 3)
        XCTAssertEqual(receiver.statusSnapshot().expectedSeq, 22)
    }

    func testBurstOf240HighRateFragmentedFramesLeavesNoPendingWork() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        receiver.requestRepair = { _, _ in }
        for seq in UInt32(0)..<UInt32(240) {
            for part in (0..<30).reversed() {
                receiver.receive(fragment(seq, keyframe: seq == 0, part: UInt16(part), parts: 30, payload: [UInt8(part)]))
            }
        }
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.pendingCount, 0)
        XCTAssertEqual(status.stats.gaps, 0)
        XCTAssertEqual(receiver.takeLinkStats().frames, 240)
    }

    func testOversizedFecShardIsRejectedBeforeCreatingOrChangingPendingFrame() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        let valid = fecPacket(1, parts: 3, shard: Data(repeating: 0, count: 1162))
        receiver.receive(valid)
        let before = receiver.statusSnapshot()
        XCTAssertEqual(before.pendingCount, 1)
        let oversized = Data(repeating: 0, count: 1163)
        receiver.receive(fecPacket(1, parts: 3, shard: oversized))
        receiver.receive(fecPacket(2, parts: 3, shard: oversized))
        let after = receiver.statusSnapshot()
        XCTAssertEqual(after.pendingCount, before.pendingCount)
        XCTAssertEqual(after.pendingBytes, before.pendingBytes)
        XCTAssertEqual(after.stats.msgs, before.stats.msgs)
    }

    func testUnprotectedDeltaKeepsEarlyNackAfterFecKeyframe() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        let chunks = [Data([1]), Data([2])]
        let shard = VideoFecCodec.encodeParityShards(chunks: chunks, parityCount: 1)[0]
        receiver.receive(fecPacket(0, keyframe: true, parts: 2, shard: shard))
        receiver.receive(fragment(0, keyframe: true, part: 0, parts: 2, payload: [1]))
        XCTAssertEqual(receiver.statusSnapshot().stats.fecRecovered, 1)
        let requested = expectation(description: "interior hole repaired while delta tail is still arriving")
        var firstRequest = true // Accessed only by the receiver queue.
        let lock = NSLock()
        var tailQueued = false
        let repair = fragment(1, keyframe: false, part: 1, parts: 60, payload: [1])
        receiver.requestRepair = { [weak receiver] seq, missing in
            guard firstRequest else { return }
            firstRequest = false
            XCTAssertEqual(seq, 1)
            XCTAssertFalse(lock.withLock { tailQueued }, "repair must start before the tail arrives")
            XCTAssertEqual(missing, [1], "an early NACK must exclude the unsent tail")
            receiver?.receive(repair)
            requested.fulfill()
        }
        for part in UInt16(0)..<UInt16(60) where part != 1 {
            if part == 59 { lock.withLock { tailQueued = true } }
            receiver.receive(fragment(1, keyframe: false, part: part, parts: 60, payload: [1]))
            Thread.sleep(forTimeInterval: 0.002)
        }
        wait(for: [requested], timeout: 0.3)
        XCTAssertEqual(receiver.statusSnapshot().expectedSeq, 2)
    }

    func testUdpWaitsForCellularRttBeforeRetryingRepair() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        let repaired = expectation(description: "cellular repair queued")
        var firstRequestAt: TimeInterval? // Accessed only by the receiver queue.
        let repair = fragment(1, keyframe: false, part: 1, parts: 2, payload: [2])
        receiver.requestRepair = { [weak receiver] seq, missing in
            XCTAssertEqual(seq, 1)
            XCTAssertEqual(missing, [1])
            let now = ProcessInfo.processInfo.systemUptime
            if let firstRequestAt {
                // The simulated response can run late on a busy worker. Check
                // the 140 ms retry interval with the same tolerance as the backoff test.
                XCTAssertGreaterThanOrEqual(now - firstRequestAt, 0.135)
                return
            }
            firstRequestAt = now
            DispatchQueue.global().asyncAfter(deadline: .now() + .milliseconds(120)) { [weak receiver] in
                receiver?.receive(repair)
                repaired.fulfill()
            }
        }
        receiver.updateRttMs(120)
        receiver.receive(message(0, keyframe: true))
        receiver.receive(fragment(1, keyframe: false, part: 0, parts: 2, payload: [1]))
        receiver.receive(message(2))
        wait(for: [repaired], timeout: 0.3)
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.expectedSeq, 3)
        XCTAssertFalse(status.waitingForKey)
        XCTAssertFalse(status.maintenanceScheduled)
    }

    func testUdpBacksOffWhenRepairResponsesAreLost() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        let retried = expectation(description: "three repair attempts")
        retried.expectedFulfillmentCount = 3
        let lock = NSLock()
        var times: [TimeInterval] = []
        receiver.requestRepair = { _, _ in
            let count = lock.withLock {
                times.append(ProcessInfo.processInfo.systemUptime)
                return times.count
            }
            if count <= 3 { retried.fulfill() }
        }
        receiver.updateRttMs(120)
        // A partial keyframe has a 1.2 s repair window.
        receiver.receive(fragment(0, keyframe: true, part: 0, parts: 2, payload: [1]))
        wait(for: [retried], timeout: 1)
        let attempts = lock.withLock { times }
        guard attempts.count >= 3 else { return }
        XCTAssertGreaterThanOrEqual(attempts[1] - attempts[0], 0.135)
        XCTAssertGreaterThanOrEqual(attempts[2] - attempts[1], 0.275)
    }

    func testMaintenanceIsUnscheduledWhenEmptyAndAfterPromptRepair() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        XCTAssertFalse(receiver.statusSnapshot().maintenanceScheduled)
        receiver.receive(message(0, keyframe: true))
        XCTAssertFalse(receiver.statusSnapshot().maintenanceScheduled)
        let repaired = expectation(description: "tail fragment repaired without new video traffic")
        let repair = fragment(1, keyframe: false, part: 1, parts: 2, payload: [2])
        receiver.requestRepair = { [weak receiver] seq, missing in
            XCTAssertEqual(seq, 1)
            XCTAssertEqual(missing, [1])
            receiver?.receive(repair)
            repaired.fulfill()
        }
        let startedAt = ProcessInfo.processInfo.systemUptime
        receiver.receive(fragment(1, keyframe: false, part: 0, parts: 2, payload: [1]))
        wait(for: [repaired], timeout: 0.2)
        let status = receiver.statusSnapshot()
        XCTAssertLessThan(ProcessInfo.processInfo.systemUptime - startedAt, 0.1)
        XCTAssertEqual(status.pendingCount, 0)
        XCTAssertEqual(status.expectedSeq, 2)
        XCTAssertFalse(status.maintenanceScheduled)
        Thread.sleep(forTimeInterval: 0.05)
        XCTAssertFalse(receiver.statusSnapshot().maintenanceScheduled)
    }

    func testReusedWakeupRepairsMissingTailAfterDeadlineMoves() {
        let receiver = DCVideoReceiver(reuseRepairWakeup: true)
        defer { receiver.stop() }
        let repaired = expectation(description: "repair after the last in-order fragment")
        let tail = fragment(1, keyframe: false, part: 2, parts: 3, payload: [3])
        receiver.requestRepair = { [weak receiver] seq, missing in
            XCTAssertEqual(seq, 1)
            XCTAssertEqual(missing, [2])
            receiver?.receive(tail)
            repaired.fulfill()
        }
        receiver.receive(message(0, keyframe: true))
        receiver.receive(fragment(1, keyframe: false, part: 0, parts: 3, payload: [1]))
        XCTAssertTrue(receiver.statusSnapshot().maintenanceScheduled)
        receiver.receive(fragment(1, keyframe: false, part: 1, parts: 3, payload: [2]))
        wait(for: [repaired], timeout: 0.2)
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.expectedSeq, 2)
        XCTAssertFalse(status.maintenanceScheduled)
    }

    func testMaintenanceExpiresPartialsAndRetriesKeyframesWithoutTraffic() {
        let receiver = DCVideoReceiver()
        defer { receiver.stop() }
        let retried = expectation(description: "expiry requests a keyframe and retries it")
        retried.expectedFulfillmentCount = 2
        var requests = 0 // Accessed only by the receiver queue.
        receiver.requestKeyframe = {
            requests += 1
            if requests == 2 || requests == 3 { retried.fulfill() }
        }
        receiver.receive(message(0, keyframe: true))
        receiver.receive(fragment(1, keyframe: false, part: 0, parts: 2, payload: [1]))
        XCTAssertTrue(receiver.statusSnapshot().maintenanceScheduled)
        wait(for: [retried], timeout: 1.5)
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.pendingCount, 0)
        XCTAssertTrue(status.waitingForKey)
        XCTAssertTrue(status.maintenanceScheduled)
    }

    func testStalledKeyframeIsReplacedSoonAndCanStillBeRepaired() {
        XCTAssertEqual(DCVideoReceiver.keyframeStallAge(rttMs: 10), 0.3, accuracy: 0.001)
        XCTAssertEqual(DCVideoReceiver.keyframeStallAge(rttMs: 100), 0.6, accuracy: 0.001)
        XCTAssertEqual(DCVideoReceiver.keyframeStallAge(rttMs: 2_000), 1.2, accuracy: 0.001)

        for repairOriginal in [false, true] {
            let receiver = DCVideoReceiver()
            defer { receiver.stop() }
            let requested = expectation(description: "replacement requested on a silent link")
            requested.assertForOverFulfill = false
            receiver.requestRepair = { _, _ in } // Every repair is lost.
            receiver.requestKeyframe = { requested.fulfill() }
            receiver.updateRttMs(10)
            let startedAt = ProcessInfo.processInfo.systemUptime
            receiver.receive(fragment(5, keyframe: true, part: 0, parts: 2, payload: [1]))
            wait(for: [requested], timeout: 0.9)
            XCTAssertGreaterThanOrEqual(ProcessInfo.processInfo.systemUptime - startedAt, 0.28)
            XCTAssertEqual(receiver.statusSnapshot().pendingCount, 1)
            if repairOriginal {
                receiver.receive(fragment(5, keyframe: true, part: 1, parts: 2, payload: [2]))
                XCTAssertEqual(receiver.statusSnapshot().expectedSeq, 6)
            } else {
                receiver.receive(message(9, keyframe: true))
                XCTAssertEqual(receiver.statusSnapshot().expectedSeq, 10)
            }
            XCTAssertFalse(receiver.statusSnapshot().waitingForKey)
        }
    }

    func testStopCancelsMaintenanceAndIgnoresLateCallbacks() {
        let receiver = DCVideoReceiver()
        receiver.requestRepair = { _, _ in XCTFail("repair after stop") }
        receiver.begin()
        XCTAssertTrue(receiver.statusSnapshot().maintenanceScheduled)
        receiver.stop()
        receiver.begin()
        receiver.updateRttMs(120)
        receiver.receive(fragment(0, keyframe: true, part: 0, parts: 2, payload: [1]))
        receiver.receive(message(0, keyframe: true))
        XCTAssertFalse(receiver.statusSnapshot().maintenanceScheduled)
        Thread.sleep(forTimeInterval: 0.05)
        XCTAssertFalse(receiver.statusSnapshot().maintenanceScheduled)
        XCTAssertEqual(receiver.statusSnapshot().stats.fed, 0)
    }

    func testLossEvidenceSurvivesExpiryRecoveryAndSequenceWrap() {
        for start in [UInt32(0), UInt32.max - 1] {
            let receiver = DCVideoReceiver()
            receiver.receive(message(start, keyframe: true))
            receiver.receive(message(start &+ 2))
            receiver.receive(message(start &+ 3))
            Thread.sleep(forTimeInterval: 0.6)
            let stats = receiver.takeLinkStats()
            XCTAssertEqual(stats.lost, 1)
            XCTAssertEqual(stats.frames, 3)
            XCTAssertEqual(receiver.takeLinkStats().lost, 0)
            receiver.receive(fragment(start &+ 2, keyframe: false, part: 0, parts: 2, payload: [1]))
            receiver.receive(fragment(start &+ 1, keyframe: false, part: 1, parts: 2, payload: [1]))
            Thread.sleep(forTimeInterval: 0.6)
            XCTAssertEqual(receiver.takeLinkStats().lost, 0)
            receiver.receive(message(start &+ 4, keyframe: true))
            XCTAssertEqual(receiver.takeLinkStats().lost, 0)
            receiver.receive(fragment(start &+ 5, keyframe: false, part: 0, parts: 2, payload: [1]))
            receiver.receive(message(start &+ 6))
            Thread.sleep(forTimeInterval: 0.6)
            XCTAssertEqual(receiver.takeLinkStats().lost, 1)
            receiver.receive(fragment(start &+ 5, keyframe: false, part: 1, parts: 2, payload: [1]))
            Thread.sleep(forTimeInterval: 0.6)
            XCTAssertEqual(receiver.takeLinkStats().lost, 0)
            receiver.receive(message(start &+ 7, keyframe: true))
            _ = receiver.takeLinkStats()
            receiver.receive(fragment(start &+ 8, keyframe: false, part: 0, parts: 2, payload: [1]))
            Thread.sleep(forTimeInterval: 0.6)
            XCTAssertEqual(receiver.takeLinkStats().lost, 1)
            receiver.receive(message(start &+ 10))
            receiver.receive(message(start &+ 12))
            Thread.sleep(forTimeInterval: 0.6)
            let repairStats = receiver.takeLinkStats()
            XCTAssertEqual(repairStats.lost, 2)
            XCTAssertEqual(repairStats.frames, 2)
            receiver.receive(message(start &+ 13, keyframe: true))
            XCTAssertEqual(receiver.takeLinkStats().lost, 0)

            receiver.receive(message(start &+ 17))
            receiver.receive(message(start &+ 15, keyframe: true))
            receiver.receive(message(start &+ 16))
            let reorderedStats = receiver.takeLinkStats()
            XCTAssertEqual(reorderedStats.lost, 1)
            XCTAssertEqual(reorderedStats.frames, 3)
            XCTAssertEqual(receiver.statusSnapshot().expectedSeq, start &+ 18)
        }
    }

    func testUdpRepairsMissingFragmentsAndWholeFramesWithoutResettingVideo() {
        let receiver = DCVideoReceiver()
        let repaired = expectation(description: "both lost frames repaired")
        repaired.expectedFulfillmentCount = 2
        receiver.requestRepair = { [weak self, weak receiver] seq, missing in
            guard let self, let receiver else { return }
            if seq == 1 {
                XCTAssertEqual(missing, [1])
                receiver.receive(self.fragment(1, keyframe: false, part: 1, parts: 2, payload: [2]))
                repaired.fulfill()
            } else if seq == 2 {
                XCTAssertTrue(missing.isEmpty)
                receiver.receive(self.message(2))
                repaired.fulfill()
            }
        }
        receiver.receive(message(0, keyframe: true))
        receiver.receive(fragment(1, keyframe: false, part: 0, parts: 2, payload: [1]))
        // Missing frame 2 is completely absent. Frame 3 proves a sequence gap.
        receiver.receive(message(3))
        wait(for: [repaired], timeout: 1)
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.expectedSeq, 4)
        XCTAssertFalse(status.waitingForKey)
        XCTAssertEqual(status.stats.fed, 4)
        XCTAssertEqual(receiver.takeLinkStats().lost, 0)
    }

    func testUdpRepairsMissingKeyframePartsBeforeRequestingAnotherKeyframe() {
        let receiver = DCVideoReceiver()
        let repaired = expectation(description: "keyframe repaired")
        receiver.requestRepair = { [weak self, weak receiver] seq, missing in
            guard let self, let receiver, seq == 0 else { return }
            XCTAssertEqual(missing, [1])
            receiver.receive(self.fragment(0, keyframe: true, part: 1, parts: 2, payload: [2]))
            repaired.fulfill()
        }
        receiver.receive(fragment(0, keyframe: true, part: 0, parts: 2, payload: [1]))
        receiver.receive(message(1))
        wait(for: [repaired], timeout: 1)
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.expectedSeq, 2)
        XCTAssertFalse(status.waitingForKey)
        XCTAssertEqual(receiver.takeLinkStats().lost, 0)
    }

    func testUdpKeepsDependentFramesWhileAKeyframeRepairCrossesTheDeltaTimeout() {
        let receiver = DCVideoReceiver()
        let repaired = expectation(description: "delayed keyframe repair")
        var scheduled = false
        receiver.requestRepair = { [weak self, weak receiver] seq, missing in
            guard let self, let receiver, seq == 0, !scheduled else { return }
            scheduled = true
            XCTAssertEqual(missing, [1])
            DispatchQueue.global().asyncAfter(deadline: .now() + 0.5) {
                receiver.receive(self.fragment(0, keyframe: true, part: 1, parts: 2, payload: [2]))
                repaired.fulfill()
            }
        }
        receiver.receive(fragment(0, keyframe: true, part: 0, parts: 2, payload: [1]))
        for seq in UInt32(1)...UInt32(71) { receiver.receive(message(seq)) }
        wait(for: [repaired], timeout: 1.5)
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.expectedSeq, 72)
        XCTAssertEqual(status.stats.fed, 72)
        XCTAssertFalse(status.waitingForKey)
        XCTAssertEqual(receiver.takeLinkStats().lost, 0)
    }

    func testUdpRepairProducesDecodedH264Frames() {
        let receiver = DCVideoReceiver(codec: .h264)
        let decoded = expectation(description: "all repaired H264 frames decoded")
        decoded.expectedFulfillmentCount = 3
        receiver.onBuffer = { _ in decoded.fulfill() }
        var packets: [[Data]] = []
        for (index, frame) in UDPVideoFixture.frames.enumerated() {
            let parts = (frame.count + 1159) / 1160
            var framePackets: [Data] = []
            for part in 0..<parts {
                let start = part * 1160
                let end = min(frame.count, start + 1160)
                let payload = Array(frame[start..<end])
                let packet = fragment(UInt32(index), keyframe: index == 0,
                                      part: UInt16(part), parts: UInt16(parts), payload: payload)
                framePackets.append(packet)
            }
            packets.append(framePackets)
        }
        receiver.requestRepair = { [weak receiver] sequence, missing in
            guard let receiver, Int(sequence) < packets.count else { return }
            let frame = packets[Int(sequence)]
            let indices = missing.isEmpty ? Array(frame.indices) : missing.map(Int.init)
            for index in indices where index < frame.count { receiver.receive(frame[index]) }
        }
        for (sequence, frame) in packets.enumerated() {
            for (part, packet) in frame.enumerated() where !(sequence == 0 && part == 1) {
                receiver.receive(packet)
            }
        }
        // This is the suite's first VideoToolbox session. A cold CI simulator can
        // take over 30 s to start it, and this test checks repair, not decode speed.
        wait(for: [decoded], timeout: 90)
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.decoded, 3)
        XCTAssertEqual(status.expectedSeq, 3)
        XCTAssertFalse(status.waitingForKey)
    }

    private func message(_ seq: UInt32, keyframe: Bool = false, payload: [UInt8] = [1]) -> Data {
        var data = Data()
        var wireSeq = seq.littleEndian
        withUnsafeBytes(of: &wireSeq) { data.append(contentsOf: $0) }
        data.append(keyframe ? 1 : 0)
        data.append(contentsOf: payload)
        return data
    }

    private func fragment(_ seq: UInt32, keyframe: Bool, part: UInt16, parts: UInt16, payload: [UInt8]) -> Data {
        var data = Data()
        var wireSeq = seq.littleEndian
        var wirePart = part.littleEndian
        var wireParts = parts.littleEndian
        withUnsafeBytes(of: &wireSeq) { data.append(contentsOf: $0) }
        data.append((keyframe ? 1 : 0) | 2)
        withUnsafeBytes(of: &wirePart) { data.append(contentsOf: $0) }
        withUnsafeBytes(of: &wireParts) { data.append(contentsOf: $0) }
        data.append(contentsOf: payload)
        return data
    }

    func testReorderWindowOverflowRequestsAReplacementKeyframe() {
        let receiver = DCVideoReceiver()
        let lock = NSLock()
        var requests = 0
        let requested = expectation(description: "replacement keyframe requested")
        receiver.requestKeyframe = {
            lock.lock()
            requests += 1
            let count = requests
            lock.unlock()
            if count == 2 { requested.fulfill() }
        }

        // The first keyframe is accepted from the initial waiting-for-key state;
        // arbitrary bytes are enough here because this test exercises sequence
        // repair before codec detection, not VideoToolbox decoding.
        receiver.receive(message(0, keyframe: true, payload: [0, 0, 0, 1, 0x67]))
        for seq in UInt32(2)...UInt32(18) {
            receiver.receive(message(seq, payload: [0, 0, 0, 1, 0x41]))
        }
        Thread.sleep(forTimeInterval: 0.3)
        receiver.receive(message(19, payload: [0, 0, 0, 1, 0x41]))
        wait(for: [requested], timeout: 1)
        let status = receiver.statusSnapshot()
        XCTAssertGreaterThanOrEqual(status.stats.gaps, 1)
    }

    func testIncompleteKeyframeSurvivesDeltaReorderWindow() {
        let receiver = DCVideoReceiver()
        receiver.receive(fragment(0, keyframe: true, part: 0, parts: 2, payload: [0, 0, 0, 1, 0x67]))
        for seq in UInt32(1)...UInt32(24) {
            receiver.receive(message(seq, payload: [0, 0, 0, 1, 0x41]))
        }
        Thread.sleep(forTimeInterval: 0.55)
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.pendingCount, 1, "reliable IDR reassembly must outlive the lossy delta reorder window")
    }

    func testInitialKeyframePreservesOvertakingDeltas() {
        let receiver = DCVideoReceiver()
        receiver.receive(fragment(0, keyframe: true, part: 0, parts: 2, payload: [1]))
        receiver.receive(message(1))
        receiver.receive(message(2))
        receiver.receive(fragment(0, keyframe: true, part: 1, parts: 2, payload: [1]))
        let status = receiver.statusSnapshot()
        XCTAssertFalse(status.waitingForKey)
        XCTAssertEqual(status.expectedSeq, 3)
        XCTAssertEqual(status.stats.fed, 3)
        XCTAssertEqual(receiver.takeLinkStats().lost, 0)
    }

    func testReferenceChainLossIsNotAmplifiedIntoEveryWaitingFrame() {
        let receiver = DCVideoReceiver()
        receiver.receive(message(0, keyframe: true, payload: [0, 0, 0, 1, 0x67]))
        for seq in UInt32(2)...UInt32(19) {
            receiver.receive(message(seq, payload: [0, 0, 0, 1, 0x41]))
        }
        Thread.sleep(forTimeInterval: 0.2)
        let stats = receiver.takeLinkStats()
        XCTAssertLessThan(stats.fractionLost, 0.2, "one missing delta must not become a sustained majority-loss report")
        XCTAssertGreaterThan(stats.frames, 0)
        XCTAssertGreaterThan(stats.lost, 0)
    }





    func testStalePartialDeltaAfterSinglePartKeyframeDoesNotTriggerGap() {
        let receiver = DCVideoReceiver()
        receiver.receive(message(10, keyframe: true, payload: [0, 0, 0, 1, 0x67]))
        receiver.receive(fragment(11, keyframe: false, part: 0, parts: 2, payload: [0, 0, 0, 1, 0x41]))
        receiver.receive(message(15, keyframe: true, payload: [0, 0, 0, 1, 0x67]))
        // Late fragment from before the recovery keyframe must be ignored.
        receiver.receive(fragment(11, keyframe: false, part: 1, parts: 2, payload: [1, 2, 3]))
        Thread.sleep(forTimeInterval: 0.5)
        let status = receiver.statusSnapshot()
        XCTAssertEqual(status.pendingCount, 0)
        XCTAssertEqual(status.stats.gaps, 0)
    }
}
