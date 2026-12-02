import Foundation
import XCTest
@testable import Nanoctl

final class OpusAudioPlayoutTests: XCTestCase {
    func testPlaybackWaitsForFortyMillisecondsOfAudio() throws {
        var playback = Playback()
        playback.receive(0, at: 0)
        XCTAssertFalse(playback.state.isPlaying)
        XCTAssertEqual(playback.state.queuedBuffers, 1)

        playback.receive(1, at: 0.020)
        XCTAssertEqual(playback.starts, [0.020])
        XCTAssertEqual(try XCTUnwrap(playback.state.queuedUntil), 0.060, accuracy: 0.000_001)
        XCTAssertEqual(playback.state.queuedBuffers, 2)
    }

    func testSingleLossIsConcealedBeforeUnderrunWithoutASuccessorArrival() throws {
        var playback = Playback()
        playback.receive(0, at: 0)
        playback.receive(1, at: 0.023)
        let underrun = try XCTUnwrap(playback.state.queuedUntil)
        playback.complete(at: 0.043)

        // Packet 2 is lost. No packet has arrived to announce the gap.
        let deadline = try XCTUnwrap(playback.state.nextWakeup)
        XCTAssertLessThan(deadline, underrun)
        playback.drain(at: deadline)
        let concealed = try XCTUnwrap(playback.scheduled.last)
        XCTAssertTrue(concealed.concealed)
        XCTAssertEqual(concealed.sequence, 2)
        XCTAssertLessThan(concealed.time, underrun)
        XCTAssertGreaterThan(try XCTUnwrap(playback.state.queuedUntil), underrun)

        playback.complete(at: 0.063)
        // Packet 3 arrives 7 ms late, after the old queue would have run dry.
        playback.receive(3, at: 0.067)
        XCTAssertEqual(playback.scheduled.map(\.sequence), [0, 1, 2, 3])
        XCTAssertFalse(try XCTUnwrap(playback.scheduled.last).concealed)
        XCTAssertEqual(playback.starts.count, 1)
    }

    func testReserveAbsorbsArrivalJitterWithoutConcealingValidPackets() {
        var playback = Playback()
        playback.receive(0, at: 0)
        playback.receive(1, at: 0.020)
        playback.complete(at: 0.040)
        playback.receive(2, at: 0.047)
        playback.complete(at: 0.060)
        playback.receive(3, at: 0.068)
        XCTAssertEqual(playback.scheduled.map(\.sequence), [0, 1, 2, 3])
        XCTAssertFalse(playback.scheduled.contains(where: \.concealed))
        XCTAssertEqual(playback.starts.count, 1)
    }

    func testTwoLossesRetainRecoveryAtCapacityAndDrainOnCompletion() throws {
        var playback = Playback()
        playback.receive(0, at: 0)
        playback.receive(1, at: 0.020)
        // Delay completion delivery to exercise output backpressure.
        playback.drain(at: try XCTUnwrap(playback.state.nextWakeup))
        XCTAssertEqual(playback.state.queuedBuffers, OpusAudioPlayout.maxQueuedBuffers)
        XCTAssertNil(playback.state.nextWakeup)
        playback.receive(4, at: 0.060)
        XCTAssertNotNil(playback.state.pending[4])
        XCTAssertFalse(playback.scheduled.contains { $0.sequence == 4 })

        playback.complete(at: 0.061)
        playback.drain(at: try XCTUnwrap(playback.state.nextWakeup))
        // Concealed packets 2 and 3 fill the queue. Packet 4 must stay pending.
        XCTAssertEqual(playback.scheduled.map(\.sequence), [0, 1, 2, 3])
        XCTAssertEqual(playback.state.expectedSequence, 4)
        XCTAssertNotNil(playback.state.pending[4])
        XCTAssertEqual(playback.state.queuedBuffers, OpusAudioPlayout.maxQueuedBuffers)

        // No new network packet is needed to decode and schedule packet 4.
        playback.complete(at: 0.071)
        XCTAssertEqual(playback.scheduled.map(\.sequence), [0, 1, 2, 3, 4])
        XCTAssertFalse(try XCTUnwrap(playback.scheduled.last).concealed)
        XCTAssertNil(playback.state.pending[4])
        XCTAssertEqual(playback.state.expectedSequence, 5)
        XCTAssertEqual(playback.state.queuedBuffers, OpusAudioPlayout.maxQueuedBuffers)
    }

    func testDistantArrivalOnlyTrimsRecoveryAfterPendingBufferActuallyOverflows() throws {
        var playback = Playback()
        playback.receive(0, at: 0)
        playback.receive(1, at: 0.020)
        playback.receive(2, at: 0.040)
        XCTAssertEqual(playback.state.queuedBuffers, OpusAudioPlayout.maxQueuedBuffers)
        playback.receive(3, at: 0.060)
        playback.receive(6, at: 0.070)
        playback.receive(7, at: 0.080)
        XCTAssertNotNil(playback.state.pending[3])
        XCTAssertEqual(playback.state.expectedSequence, 3)
        XCTAssertEqual(playback.state.pending.count, OpusAudioPlayout.maxPendingPackets)

        playback.receive(8, at: 0.090)
        XCTAssertNil(playback.state.pending[3])
        XCTAssertEqual(playback.state.pending.count, OpusAudioPlayout.maxPendingPackets)
        XCTAssertEqual(playback.state.expectedSequence, 6)
        playback.complete(at: 0.091)
        XCTAssertEqual(try XCTUnwrap(playback.scheduled.last).sequence, 6)
    }

    func testReserveUsesTheActualDurationOfATrimmedFirstBuffer() throws {
        var state = OpusAudioPlayout()
        for sequence in UInt32(0)..<3 {
            let time = Double(sequence) * OpusAudioPlayout.frameDuration
            state.receive(sequence: sequence, timestamp: sequence * 960, opus: Data([1]), at: time)
            XCTAssertNotNil(state.nextFrame(at: time))
            let start = state.didSchedule(duration: sequence == 0 ? 0.0135 : 0.020, concealed: false, at: time)
            XCTAssertEqual(start, sequence == 2)
        }
        XCTAssertEqual(state.queuedBuffers, OpusAudioPlayout.maxQueuedBuffers)
        XCTAssertEqual(try XCTUnwrap(state.queuedUntil), 0.0935, accuracy: 0.000_001)
    }

    func testMaximumReserveStartsWithATrimmedFirstBuffer() throws {
        var state = stateWithMaximumJitterReserve()
        XCTAssertEqual(state.effectiveReserveDuration, 0.080)
        for sequence in UInt32(0)..<5 {
            let time = 10 + Double(sequence) * OpusAudioPlayout.frameDuration
            state.receive(sequence: sequence, timestamp: sequence * 960, opus: Data([1]), at: time)
            guard state.nextFrame(at: time) != nil else {
                return XCTFail("Priming filled the queue before reaching the reserve")
            }
            let start = state.didSchedule(duration: sequence == 0 ? 0.0135 : 0.020, concealed: false, at: time)
            XCTAssertEqual(start, sequence == 4)
        }
        XCTAssertTrue(state.isPlaying)
        XCTAssertEqual(try XCTUnwrap(state.queuedUntil), 10.1735, accuracy: 0.000_001)
    }

    func testFullPrimingQueueStartsEvenWhenBuffersCannotReachReserve() {
        var state = stateWithMaximumJitterReserve()
        // Exercise the last-resort capacity guard with buffers shorter than
        // normal Opus frames. A full, paused queue can never deliver completions.
        for sequence in UInt32(0)..<10 {
            state.receive(sequence: sequence, timestamp: sequence * 960, opus: Data([1]), at: 10)
            guard state.nextFrame(at: 10) != nil else { break }
            if state.didSchedule(duration: 0.001, concealed: false, at: 10) { break }
        }
        XCTAssertTrue(state.isPlaying)
        XCTAssertLessThan(state.queuedBuffers, 10)
        state.didComplete()
        XCTAssertNotNil(state.nextFrame(at: 10))
    }

    func testMaximumReserveStartsAfterPrimingExhaustsConcealment() throws {
        var state = stateWithMaximumJitterReserve()
        state.receive(sequence: 0, timestamp: 0, opus: Data([1]), at: 10)
        XCTAssertNotNil(state.nextFrame(at: 10))
        XCTAssertFalse(state.didSchedule(duration: 0.0135, concealed: false, at: 10))
        for loss in 1...2 {
            let deadline = try XCTUnwrap(state.nextWakeup)
            guard case .concealment? = state.nextFrame(at: deadline) else {
                return XCTFail("Expected concealment at the priming deadline")
            }
            XCTAssertEqual(state.didSchedule(duration: 0.020, concealed: true, at: deadline), loss == 2)
        }
        XCTAssertTrue(state.isPlaying)
    }

    private func stateWithMaximumJitterReserve() -> OpusAudioPlayout {
        var state = OpusAudioPlayout()
        // Bursts 140 ms apart keep the sequence window live and raise the
        // RFC 3550 jitter estimate to the maximum adaptive reserve.
        for sequence in UInt32(0)..<64 {
            state.receive(sequence: sequence, timestamp: sequence * 960, opus: Data([1]),
                          at: Double(sequence / 2) * 0.140)
        }
        return state
    }

    func testFirstPacketLossDuringPrimingHasABoundedWait() throws {
        var playback = Playback()
        playback.receive(0, at: 0)
        XCTAssertEqual(try XCTUnwrap(playback.state.nextWakeup), 0.040, accuracy: 0.000_001)
        playback.drain(at: 0.040)
        XCTAssertEqual(playback.starts, [0.040])
        XCTAssertEqual(playback.scheduled.map(\.sequence), [0, 1])
        XCTAssertTrue(try XCTUnwrap(playback.scheduled.last).concealed)
        XCTAssertEqual(try XCTUnwrap(playback.state.queuedUntil), 0.080, accuracy: 0.000_001)
    }

    func testPlaybackPrimesAgainAfterConcealmentAndSilenceEnd() throws {
        var playback = Playback()
        playback.receive(0, at: 0)
        playback.receive(1, at: 0.020)
        playback.complete(at: 0.040)
        playback.drain(at: try XCTUnwrap(playback.state.nextWakeup))
        playback.complete(at: 0.060)
        playback.drain(at: try XCTUnwrap(playback.state.nextWakeup))
        XCTAssertNil(playback.state.nextWakeup)
        playback.complete(at: 0.080)
        playback.complete(at: 0.100)
        XCTAssertFalse(playback.state.isPlaying)

        playback.receive(10, at: 0.300)
        XCTAssertFalse(playback.state.isPlaying)
        playback.receive(11, at: 0.320)
        XCTAssertEqual(playback.starts, [0.020, 0.320])
        XCTAssertEqual(playback.state.queuedBuffers, 2)
    }

    /// The same state machine used by OpusAudioPlayer, with explicit arrival,
    /// deadline, and completion times instead of an audio device or sleeps.
    private struct Playback {
        struct Scheduled {
            let sequence: UInt32
            let concealed: Bool
            let time: TimeInterval
        }
        var state = OpusAudioPlayout()
        var scheduled: [Scheduled] = []
        var starts: [TimeInterval] = []

        mutating func receive(_ sequence: UInt32, at time: TimeInterval) {
            state.receive(sequence: sequence, timestamp: sequence &* 960, opus: Data([1]), at: time)
            drain(at: time)
        }

        mutating func complete(at time: TimeInterval) {
            state.didComplete()
            drain(at: time)
        }

        mutating func drain(at time: TimeInterval) {
            while let frame = state.nextFrame(at: time) {
                let concealed: Bool
                switch frame {
                case .packet: concealed = false
                case .concealment: concealed = true
                }
                scheduled.append(Scheduled(sequence: state.expectedSequence!, concealed: concealed, time: time))
                if state.didSchedule(duration: OpusAudioPlayout.frameDuration, concealed: concealed, at: time) {
                    starts.append(time)
                }
            }
        }
    }
}
