import Foundation
import XCTest
@testable import Nanoctl

final class SequencedInputWireTests: XCTestCase {
    func testSmallTextSharesSequenceWhileLargeTextStopsLaterSpeculation() {
        var sequencer = CriticalInputSequencer()
        let small = Data([6, 2, 0, 104, 105])
        let first = sequencer.prepare(small, enabled: true, critical: SequencedInputWire.isCritical(small, allowText: true))
        XCTAssertEqual(first.speculative, SequencedInputWire.encode(sequence: 0, payload: small))
        var large = Data([6, 129, 0])
        large.append(contentsOf: repeatElement(UInt8(97), count: 129))
        XCTAssertNil(sequencer.prepare(large, enabled: true, critical: SequencedInputWire.isCritical(large, allowText: true)).speculative)
        let enter = Data([5, 4, 3])
        let last = sequencer.prepare(enter, enabled: true, critical: SequencedInputWire.isCritical(enter, allowText: true))
        XCTAssertNil(last.speculative)
        XCTAssertEqual(last.reliable, SequencedInputWire.encode(sequence: 1, payload: enter))
    }

    func testReliableOnlyTextKeepsLaterEnterOnReliableChannelUntilRecovery() {
        for length in [2, 129, 10_000] {
            var sequencer = CriticalInputSequencer()
            var text = Data([6, UInt8(length & 0xff), UInt8(length >> 8)])
            text.append(contentsOf: repeatElement(UInt8(97), count: length))
            let textPacket = sequencer.prepare(text, enabled: true, critical: false)
            XCTAssertEqual(textPacket.reliable, text)
            XCTAssertNil(textPacket.speculative)
            let enter = Data([5, 4, 3])
            let keyPacket = sequencer.prepare(enter, enabled: true, critical: true)
            XCTAssertEqual(keyPacket.reliable, SequencedInputWire.encode(sequence: 0, payload: enter))
            XCTAssertNil(keyPacket.speculative, "Enter must wait behind reliable-only text")
            XCTAssertEqual(sequencer.recoveryMarker(), Data([21, 1, 0, 0, 0]))
            let afterResume = sequencer.prepare(enter, enabled: true, critical: true)
            XCTAssertEqual(afterResume.speculative, SequencedInputWire.encode(sequence: 2, payload: enter))
        }
    }

    func testRecoveryReservesSequenceAfterUnconfirmedKeyAndBeforeNewUdpInput() {
        var sequencer = CriticalInputSequencer()
        let key = Data([5, 4, 7])
        let unconfirmed = sequencer.prepare(key, enabled: true, critical: true)
        XCTAssertEqual(unconfirmed.speculative, SequencedInputWire.encode(sequence: 0, payload: key))
        // Both copies of sequence zero are lost when the old socket breaks.
        XCTAssertEqual(sequencer.recoveryMarker(), Data([21, 1, 0, 0, 0]))
        let resumed = sequencer.prepare(key, enabled: true, critical: true)
        XCTAssertEqual(resumed.speculative, SequencedInputWire.encode(sequence: 2, payload: key))
    }

    func testHostsWithoutRecoveryUseOrderedReliableInput() {
        var sequencer = CriticalInputSequencer()
        for data in [Data([6, 1, 0, 97]), Data([5, 4, 7]), Data([7])] {
            let packet = sequencer.prepare(data, enabled: false, critical: SequencedInputWire.isCritical(data))
            XCTAssertEqual(packet.reliable, data)
            XCTAssertNil(packet.speculative)
        }
        XCTAssertEqual(sequencer.nextSequence, 0)
    }

    func testEncodeMatchesHostWireFormat() {
        XCTAssertEqual(
            SequencedInputWire.encode(sequence: 0x0102_0304, payload: Data([5, 1, 2])),
            Data([20, 0x04, 0x03, 0x02, 0x01, 5, 1, 2])
        )
        XCTAssertEqual(
            SequencedInputWire.encode(sequence: 0, payload: Data([7])),
            Data([20, 0, 0, 0, 0, 7])
        )
    }

    func testOnlyCriticalInputKindsUseSequencedUdp() {
        for kind in [UInt8(3), 5, 7, 13] {
            XCTAssertTrue(SequencedInputWire.isCritical(Data([kind, 0])))
        }
        for kind in [UInt8(1), 2, 4, 8, 9, 10, 11, 12, 14, 20] {
            XCTAssertFalse(SequencedInputWire.isCritical(Data([kind, 0])))
        }
        XCTAssertFalse(SequencedInputWire.isCritical(Data()))
    }

    func testSmallTextIsCriticalButLargeOrMalformedTextIsNot() {
        XCTAssertTrue(SequencedInputWire.isCritical(Data([6, 2, 0, 104, 105]), allowText: true))
        XCTAssertTrue(SequencedInputWire.isCritical(Data([6, 0, 0]), allowText: true))
        XCTAssertFalse(SequencedInputWire.isCritical(Data([6, 2, 0, 104]), allowText: true))
        XCTAssertFalse(SequencedInputWire.isCritical(Data([6, 1, 0, 104, 105]), allowText: true))

        var oversized = Data([6, 129, 0])
        oversized.append(contentsOf: repeatElement(UInt8(97), count: 129))
        XCTAssertFalse(SequencedInputWire.isCritical(oversized, allowText: true))
        XCTAssertFalse(SequencedInputWire.isCritical(Data([6, 0, 0]), allowText: false))
    }
    func testCriticalInputRetryWavesAreSpacedAndBounded() {
        var queue = CriticalInputRetryQueue()
        queue.push(Data([1]), waves: 4)
        queue.push(Data([2]), waves: 2)
        XCTAssertEqual(queue.wave(), [Data([1]), Data([2])])
        XCTAssertEqual(queue.wave(), [Data([1]), Data([2])])
        XCTAssertEqual(queue.wave(), [Data([1])])
        XCTAssertEqual(queue.wave(), [Data([1])])
        XCTAssertTrue(queue.isEmpty)
    }

    func testAtCurrentWheelUsesSequencedUdpOnlyWithWheelCapability() {
        let valid = Data([4, 0, 0, 0, 0, 0, 0x40])
        XCTAssertTrue(SequencedInputWire.isCritical(valid, allowWheel: true))
        XCTAssertFalse(SequencedInputWire.isCritical(valid))
        XCTAssertFalse(SequencedInputWire.isCritical(Data([4, 0, 0, 0, 0, 0]), allowWheel: true))
        XCTAssertFalse(SequencedInputWire.isCritical(Data([4, 0, 0, 0, 0, 0, 0]), allowWheel: true))
        XCTAssertFalse(SequencedInputWire.isCritical(Data([4, 0, 0, 0, 0, 0x11, 0, 0x40]), allowWheel: true))
    }

    func testRepeatKeysStayOffSequencedCriticalPath() {
        let fresh = Data([13, 0, 4, 1, 75, 101, 121, 87, 119])
        let repeated = Data([13, 2, 4, 1, 75, 101, 121, 87, 119])
        let release = Data([13, 1, 4, 1, 75, 101, 121, 87, 119])
        XCTAssertTrue(SequencedInputWire.isCritical(fresh))
        XCTAssertFalse(SequencedInputWire.isCritical(repeated))
        XCTAssertTrue(SequencedInputWire.isCritical(release))
    }

}
