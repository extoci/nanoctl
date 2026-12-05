import Foundation
import XCTest
@testable import Nanoctl

final class SequencedInputWireTests: XCTestCase {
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
        for kind in [UInt8(1), 2, 4, 6, 8, 9, 10, 11, 12, 14, 20] {
            XCTAssertFalse(SequencedInputWire.isCritical(Data([kind, 0])))
        }
        XCTAssertFalse(SequencedInputWire.isCritical(Data()))
    }
}
