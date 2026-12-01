import XCTest
@testable import Nanoctl

@MainActor
final class KeyboardTests: XCTestCase {
    func testNamedKeysUseCompactWireIdentifiers() throws {
        let space = try XCTUnwrap(RemoteKey.special("Space"))
        XCTAssertEqual(space.binary(down: true, repeating: false), Data([5, 4, 6]))
        XCTAssertEqual(space.binary(down: false, repeating: false), Data([5, 5, 6]))
        let shift = try XCTUnwrap(RemoteKey.special("Shift"))
        XCTAssertEqual(shift.binary(down: true, repeating: false), Data([5, 4, 30]))
        let arrow = try XCTUnwrap(RemoteKey.special("ArrowRight"))
        XCTAssertEqual(arrow.binary(down: true, repeating: false), Data([5, 4, 10]))
    }

    func testPrintableKeysUseUtf8WireBytes() {
        let key = RemoteKey(code: "", value: "å")
        XCTAssertEqual(key.binary(down: true, repeating: false), Data([5, 0, 0xc3, 0xa5]))
        XCTAssertEqual(key.binary(down: true, repeating: true), Data([5, 2, 0xc3, 0xa5]))
        XCTAssertNil(RemoteKey(code: "", value: "too-long-for-the-thirty-two-byte-key-wire-limit")
            .binary(down: true, repeating: false))
    }

    func testStickyModifierWrapsFirstTextCharacterAndReleases() {
        var events: [(Bool, RemoteKey)] = []
        var texts: [String] = []
        let forwarder = KeyboardForwarder(sendKey: { down, key, _ in
            events.append((down, key))
            return true
        }, sendText: { text in
            texts.append(text)
            return true
        })
        let control = RemoteKey.special("Control")!
        XCTAssertTrue(forwarder.toggleSticky(control))
        XCTAssertTrue(forwarder.insertText("abc"))
        XCTAssertEqual(events.map { [$0.1.value, $0.0 ? "down" : "up"] }, [
            ["Control", "down"], ["a", "down"], ["a", "up"], ["Control", "up"],
        ])
        XCTAssertEqual(texts, ["bc"])
    }

    func testStickyShiftUppercasesFirstTextCharacterAndReleases() {
        var events: [(Bool, RemoteKey)] = []
        var texts: [String] = []
        let forwarder = KeyboardForwarder(sendKey: { down, key, _ in
            events.append((down, key))
            return true
        }, sendText: { text in
            texts.append(text)
            return true
        })
        let shift = RemoteKey.special("Shift")!
        XCTAssertTrue(forwarder.toggleSticky(shift))
        XCTAssertTrue(forwarder.insertText("abc"))
        XCTAssertEqual(events.map { [$0.1.value, $0.0 ? "down" : "up"] }, [
            ["Shift", "down"], ["Shift", "up"],
        ])
        XCTAssertEqual(texts, ["Abc"])
    }

    func testTapReleasesLatchedModifier() {
        var events: [(Bool, RemoteKey)] = []
        let forwarder = KeyboardForwarder(sendKey: { down, key, _ in
            events.append((down, key))
            return true
        }, sendText: { _ in true })
        let alt = RemoteKey.special("Alt")!
        let escape = RemoteKey.special("Escape")!
        forwarder.toggleSticky(alt)
        forwarder.tap(escape)
        XCTAssertEqual(events.map { [$0.1.value, $0.0 ? "down" : "up"] }, [
            ["Alt", "down"], ["Escape", "down"], ["Escape", "up"], ["Alt", "up"],
        ])
    }

    func testPhysicalPrintableKeysEncodeWithExtendedBinaryWire() throws {
        let keyW = try XCTUnwrap(RemoteKey(keyCode: .keyboardW, characters: "w", charactersIgnoringModifiers: "w"))
        XCTAssertEqual(keyW.code, "KeyW")
        XCTAssertEqual(keyW.value, "w")
        XCTAssertEqual(keyW.binary(down: true, repeating: false), Data([13, 0, 4, 1] + Array("KeyWw".utf8)))
        XCTAssertEqual(keyW.binary(down: false, repeating: false), Data([13, 1, 4, 1] + Array("KeyWw".utf8)))
        XCTAssertEqual(keyW.binary(down: true, repeating: true), Data([13, 2, 4, 1] + Array("KeyWw".utf8)))

        let ctrlC = try XCTUnwrap(RemoteKey(keyCode: .keyboardC, characters: "\u{03}", charactersIgnoringModifiers: "c"))
        XCTAssertEqual(ctrlC.code, "KeyC")
        XCTAssertEqual(ctrlC.value, "c")

        let digit = try XCTUnwrap(RemoteKey(keyCode: .keyboard1, characters: "!", charactersIgnoringModifiers: "1"))
        XCTAssertEqual(digit.code, "Digit1")
        XCTAssertEqual(digit.value, "!")
    }

    func testRightSideModifiersPreservePhysicalCodeViaExtendedWire() throws {
        let rightShift = try XCTUnwrap(RemoteKey(keyCode: .keyboardRightShift, characters: "", charactersIgnoringModifiers: ""))
        XCTAssertEqual(rightShift.code, "ShiftRight")
        XCTAssertEqual(rightShift.value, "Shift")
        XCTAssertNil(rightShift.named)
        XCTAssertEqual(rightShift.binary(down: true, repeating: false),
                       Data([13, 0, 10, 5] + Array("ShiftRightShift".utf8)))

        let leftShift = try XCTUnwrap(RemoteKey(keyCode: .keyboardLeftShift, characters: "", charactersIgnoringModifiers: ""))
        XCTAssertEqual(leftShift.code, "ShiftLeft")
        XCTAssertEqual(leftShift.named, 30)
        XCTAssertEqual(leftShift.binary(down: true, repeating: false), Data([5, 4, 30]))
    }

    func testStageReleasesHeldModifiersOnWillResignActive() {
        let desktop = Desktop()
        let stage = Stage(desktop: desktop)
        let cmd = RemoteKey.special("Meta")!
        _ = stage.keyboardForwarder.toggleSticky(cmd)
        XCTAssertTrue(stage.keyboardForwarder.stickyActive)

        NotificationCenter.default.post(name: UIApplication.willResignActiveNotification, object: nil)
        XCTAssertFalse(stage.keyboardForwarder.stickyActive)
    }
}
