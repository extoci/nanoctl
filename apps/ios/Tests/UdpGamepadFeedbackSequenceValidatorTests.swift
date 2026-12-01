import Foundation
import XCTest
@testable import Nanoctl

final class UdpGamepadFeedbackSequenceValidatorTests: XCTestCase {
    private func payload(sequence: UInt32, feedback: GamepadFeedbackMessage) throws -> Data {
        var data = Data()
        var leSequence = sequence.littleEndian
        withUnsafeBytes(of: &leSequence) { data.append(contentsOf: $0) }
        data.append(try XCTUnwrap(GamepadExtendedWire.encodeFeedback(feedback)))
        return data
    }

    func testDelayedRumbleAfterStopIsDiscarded() throws {
        var validator = UdpGamepadFeedbackSequenceValidator()
        let active = GamepadFeedbackMessage.rumble(slot: 0, lowFrequency: 30_000, highFrequency: 20_000, durationMs: 0)
        let stop = GamepadFeedbackMessage.rumble(slot: 0, lowFrequency: 0, highFrequency: 0, durationMs: 0)

        XCTAssertEqual(validator.accept(try payload(sequence: 9, feedback: active)), active)
        XCTAssertEqual(validator.accept(try payload(sequence: 10, feedback: stop)), stop)
        XCTAssertNil(validator.accept(try payload(sequence: 9, feedback: active)))
        XCTAssertNil(validator.accept(try payload(sequence: 10, feedback: stop)))
        XCTAssertEqual(validator.accept(try payload(sequence: 11, feedback: active)), active)
    }

    func testSequenceLanesAreIndependentBySlotAndMotorFamily() throws {
        var validator = UdpGamepadFeedbackSequenceValidator()
        let rumble = GamepadFeedbackMessage.rumble(slot: 0, lowFrequency: 1, highFrequency: 2, durationMs: 0)
        let otherSlot = GamepadFeedbackMessage.rumble(slot: 1, lowFrequency: 1, highFrequency: 2, durationMs: 0)
        let trigger = GamepadFeedbackMessage.triggerRumble(slot: 0, left: 3, right: 4)

        XCTAssertEqual(validator.accept(try payload(sequence: 20, feedback: rumble)), rumble)
        XCTAssertEqual(validator.accept(try payload(sequence: 1, feedback: otherSlot)), otherSlot)
        XCTAssertEqual(validator.accept(try payload(sequence: 1, feedback: trigger)), trigger)
        XCTAssertNil(validator.accept(try payload(sequence: 19, feedback: rumble)))
        XCTAssertNil(validator.accept(try payload(sequence: 1, feedback: otherSlot)))
        XCTAssertNil(validator.accept(try payload(sequence: 1, feedback: trigger)))
    }

    func testSequenceNumbersWrapUsingSerialComparison() throws {
        var validator = UdpGamepadFeedbackSequenceValidator()
        let active = GamepadFeedbackMessage.rumble(slot: 2, lowFrequency: 1, highFrequency: 0, durationMs: 0)
        let stop = GamepadFeedbackMessage.rumble(slot: 2, lowFrequency: 0, highFrequency: 0, durationMs: 0)

        XCTAssertEqual(validator.accept(try payload(sequence: UInt32.max - 1, feedback: active)), active)
        XCTAssertEqual(validator.accept(try payload(sequence: UInt32.max, feedback: stop)), stop)
        XCTAssertEqual(validator.accept(try payload(sequence: 0, feedback: active)), active)
        XCTAssertNil(validator.accept(try payload(sequence: UInt32.max, feedback: stop)))
        XCTAssertNil(validator.accept(try payload(sequence: UInt32.max - 1, feedback: active)))
    }

    func testConfigurationFeedbackAndLegacyPayloadsAreRejectedOnUdp() throws {
        var validator = UdpGamepadFeedbackSequenceValidator()
        let rumble = GamepadFeedbackMessage.rumble(slot: 0, lowFrequency: 1, highFrequency: 0, durationMs: 0)
        let configured: [GamepadFeedbackMessage] = [
            .led(slot: 0, red: 255, green: 0, blue: 0),
            .sensorRate(slot: 0, sensor: .gyro, rateHz: 100),
            .adaptiveTriggers(slot: 0, payload: Data([1, 2, 3])),
            .unknown(tag: 99, slot: 0, payload: Data([1])),
        ]

        for feedback in configured {
            XCTAssertNil(validator.accept(try payload(sequence: 1, feedback: feedback)))
        }
        XCTAssertNil(validator.accept(try XCTUnwrap(GamepadExtendedWire.encodeFeedback(rumble))))
        XCTAssertNil(validator.accept(Data([1, 2, 3])))
    }
}
