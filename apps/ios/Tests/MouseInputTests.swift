import UIKit
import XCTest
@testable import Nanoctl

final class MouseInputTests: XCTestCase {
    func testRelativeScrollFollowsLiveTransportAndSequencingCapability() throws {
        let slot = DirectUdpTransportSlot()
        let bridge = DirectRelativeMouseBridge()
        let udp = try XCTUnwrap(UdpTransport(host: "127.0.0.1", port: 9, tokenHex: "0000000000001111"))
        bridge.configure(enabled: true, sensitivity: 1, scrollSpeed: 2, udpSlot: slot)
        slot.set(udp, directWheel: true)
        guard case let .send(target, dx, dy) = bridge.consumeScroll(deltaX: 0.5, deltaY: 1) else {
            return XCTFail("Expected direct scroll")
        }
        XCTAssertTrue(target === udp)
        XCTAssertEqual(dx, 100)
        XCTAssertEqual(dy, -200)
        slot.set(udp, directWheel: false)
        guard case .fallback = bridge.consumeScroll(deltaX: 0, deltaY: 1) else {
            return XCTFail("Sequenced wheels must use the session")
        }
        slot.set(nil)
        guard case .fallback = bridge.consumeScroll(deltaX: 0, deltaY: 1) else {
            return XCTFail("A disconnected bridge must drop its direct target")
        }
        let replacement = try XCTUnwrap(UdpTransport(host: "127.0.0.1", port: 9, tokenHex: "0000000000002222"))
        slot.set(replacement, directWheel: true)
        guard case let .send(reconnected, _, _) = bridge.consumeScroll(deltaX: 0, deltaY: 1) else {
            return XCTFail("Expected direct scroll after reconnect")
        }
        XCTAssertTrue(reconnected === replacement)
    }

    @MainActor
    func testWheelRecognizersAcceptOnlyScrollEvents() {
        let surface = TouchSurface()
        let recognizers = (surface.gestureRecognizers ?? []).compactMap { $0 as? UIPanGestureRecognizer }

        XCTAssertEqual(recognizers.count, 2)
        XCTAssertEqual(recognizers.filter { $0.allowedScrollTypesMask == .continuous }.count, 1)
        XCTAssertEqual(recognizers.filter { $0.allowedScrollTypesMask == .discrete }.count, 1)
        for recognizer in recognizers {
            XCTAssertTrue(recognizer.allowedTouchTypes.isEmpty)
        }
    }

    @MainActor
    func testMouseDragKeepsButtonHeldUntilRelease() {
        let surface = TouchSurface()
        surface.mouseGeometry = { CGRect(x: 0, y: 0, width: 200, height: 100) }
        var events: [PointerEvent] = []
        surface.sendMouse = { events.append($0) }

        surface.handleMouseButton(down: true, eventMask: 1, at: CGPoint(x: 50, y: 50))
        surface.updateMousePosition(CGPoint(x: 100, y: 50))
        surface.updateMousePosition(CGPoint(x: 150, y: 50))
        surface.handleMouseButton(down: false, eventMask: 1, at: CGPoint(x: 150, y: 50))
        surface.resetMouseInput()

        XCTAssertEqual(events, [
            PointerEvent(action: "down", x: 0.25, y: 0.5),
            PointerEvent(action: "move", x: 0.5, y: 0.5),
            PointerEvent(action: "move", x: 0.75, y: 0.5),
            PointerEvent(action: "up", x: 0.75, y: 0.5),
        ])
    }

    @MainActor
    func testMouseCancellationReleasesRemainingButtonsAndClearsPosition() {
        let surface = TouchSurface()
        surface.mouseGeometry = { CGRect(x: 0, y: 0, width: 200, height: 100) }
        var events: [PointerEvent] = []
        surface.sendMouse = { events.append($0) }
        let point = CGPoint(x: 100, y: 50)

        surface.handleMouseButton(down: true, eventMask: 1, at: point)
        surface.handleMouseButton(down: true, eventMask: 3, at: point)
        surface.handleMouseButton(down: false, eventMask: 2, at: point)
        surface.touchesCancelled([], with: nil)
        surface.resetMouseInput()
        surface.updateMousePosition(point)
        surface.handleMouseButton(down: true, eventMask: 1, at: point)
        surface.resetMouseInput()

        XCTAssertEqual(events, [
            PointerEvent(action: "down", x: 0.5, y: 0.5),
            PointerEvent(action: "down", x: 0.5, y: 0.5, button: 2),
            PointerEvent(action: "up", x: 0.5, y: 0.5, button: 2),
            PointerEvent(action: "up", x: 0.5, y: 0.5),
            PointerEvent(action: "move", x: 0.5, y: 0.5),
            PointerEvent(action: "down", x: 0.5, y: 0.5),
            PointerEvent(action: "up", x: 0.5, y: 0.5),
        ])
    }

    func testButtonMasksMapIosNumberingToHostButtons() {
        XCTAssertEqual(
            MouseInput.transitions(from: 0, to: 1),
            [MouseButtonTransition(down: true, button: 0)]
        )
        XCTAssertEqual(
            MouseInput.transitions(from: 0, to: 2),
            [MouseButtonTransition(down: true, button: 2)]
        )
        XCTAssertEqual(
            MouseInput.transitions(from: 0, to: 4),
            [MouseButtonTransition(down: true, button: 1)]
        )
        XCTAssertEqual(
            MouseInput.transitions(from: 0, to: 8 | 16),
            [MouseButtonTransition(down: true, button: 3), MouseButtonTransition(down: true, button: 4)]
        )
    }

    func testReleaseMaskMatchesIos14ReleasedButtonBehavior() {
        let held = 1 | 2
        let releasedRightEventMask = 2
        let remaining = MouseInput.normalizedButtonMask(
            eventMask: releasedRightEventMask,
            releasing: true,
            previous: held
        )
        XCTAssertEqual(remaining, 1)
        XCTAssertEqual(
            MouseInput.transitions(from: held, to: remaining),
            [MouseButtonTransition(down: false, button: 2)]
        )
    }

    func testPointNormalizesAndClampsToVideoGeometry() {
        let area = CGRect(x: 100, y: 50, width: 200, height: 100)
        XCTAssertEqual(MouseInput.normalizedPoint(CGPoint(x: 200, y: 100), in: area), CGPoint(x: 0.5, y: 0.5))
        XCTAssertEqual(MouseInput.normalizedPoint(CGPoint(x: 0, y: 200), in: area), CGPoint(x: 0, y: 1))
        XCTAssertNil(MouseInput.normalizedPoint(.zero, in: .zero))
    }

    func testScrollScalingMatchesNanoctlPixelWireUnits() {
        XCTAssertEqual(MouseInput.continuousScrollPixels(delta: 400, dimension: 800), -1000)
        XCTAssertEqual(MouseInput.continuousScrollPixels(delta: -4, dimension: 800), 10)
        XCTAssertEqual(MouseInput.discreteScrollPixels(delta: 8), -100)
        XCTAssertEqual(MouseInput.discreteScrollPixels(delta: -8), 100)
        XCTAssertEqual(MouseInput.discreteScrollPixels(delta: 0), 0)
        let (gx, gy) = MouseInput.gcScrollPixels(deltaX: 0.5, deltaY: 1.0)
        XCTAssertEqual(gx, 50)
        XCTAssertEqual(gy, -100)
    }

    func testRelativeMouseAccumulatorInvertsYAndRetainsFractionalMotion() {
        var acc = RelativeMouseAccumulator()
        XCTAssertNil(acc.add(rawDeltaX: 0.4, rawDeltaY: 0.4))
        XCTAssertEqual(acc.add(rawDeltaX: 0.4, rawDeltaY: 0.4), nil)
        XCTAssertEqual(acc.add(rawDeltaX: 0.4, rawDeltaY: 0.4), RelativeMouseDelta(dx: 1, dy: -1))
        XCTAssertEqual(acc.add(rawDeltaX: -2.0, rawDeltaY: -3.0, sensitivity: 1.5), RelativeMouseDelta(dx: -2, dy: 4))
        XCTAssertNil(acc.add(rawDeltaX: .nan, rawDeltaY: 1.0))
        acc.reset()
        XCTAssertEqual(acc.remainderX, 0)
        XCTAssertEqual(acc.remainderY, 0)
    }

    func testRelativePointerWireEncodingMatchesHostProtocol() {
        XCTAssertNil(MouseInput.encodeRelativeMove(dx: 0, dy: 0))
        XCTAssertEqual(
            MouseInput.encodeRelativeMove(dx: -12, dy: 300),
            Data([14, 0xf4, 0xff, 0x2c, 0x01])
        )
        XCTAssertEqual(
            MouseInput.encodeButton(down: true, button: 0, relative: true),
            Data([3, 0x40, 0, 0, 0, 0])
        )
        XCTAssertEqual(
            MouseInput.encodeButton(down: false, button: 2, relative: true),
            Data([3, 0xc2, 0, 0, 0, 0])
        )
        XCTAssertEqual(
            MouseInput.encodeButton(down: true, button: 4, relative: true),
            Data([3, 0x44, 0, 0, 0, 0])
        )
        XCTAssertNil(MouseInput.encodeButton(down: true, button: 5, relative: true))
    }

    func testWheelEncodingKeepsLegacyBytesAndFlagsScrollingAtCurrentPosition() {
        let legacy = Data([4, 0, 0, 0xff, 0xff, 0x22, 0xc0, 0x29, 0x40, 0x5e])
        XCTAssertEqual(MouseInput.encodeWheel(x: 0, y: 1, deltaX: -12.5, deltaY: 120), legacy)
        XCTAssertEqual(
            MouseInput.encodeWheel(x: 0, y: 1, deltaX: -12.5, deltaY: 120, relative: true),
            legacy + Data([0x40])
        )
        XCTAssertEqual(
            MouseInput.encodeWheel(x: 0, y: 0, deltaX: 0, deltaY: 0, relative: true),
            Data([4, 0, 0, 0, 0, 0, 0x40])
        )
    }

    func testRelativeAccumulatorBoundsExtremeFiniteValuesAndRecovers() {
        var acc = RelativeMouseAccumulator()
        XCTAssertEqual(
            acc.add(rawDeltaX: .greatestFiniteMagnitude, rawDeltaY: .greatestFiniteMagnitude),
            RelativeMouseDelta(dx: Int(Int16.max), dy: Int(Int16.min))
        )
        XCTAssertNil(acc.add(rawDeltaX: 0, rawDeltaY: 0))
        XCTAssertEqual(acc.add(rawDeltaX: 1, rawDeltaY: 1), RelativeMouseDelta(dx: 1, dy: -1))
        XCTAssertEqual(
            acc.add(rawDeltaX: -.greatestFiniteMagnitude, rawDeltaY: -.greatestFiniteMagnitude),
            RelativeMouseDelta(dx: Int(Int16.min), dy: Int(Int16.max))
        )
        XCTAssertNil(acc.add(rawDeltaX: .greatestFiniteMagnitude, rawDeltaY: 1, sensitivity: 2))
        XCTAssertEqual(acc.remainderX, 0)
        XCTAssertEqual(acc.remainderY, 0)
        XCTAssertEqual(acc.add(rawDeltaX: 1, rawDeltaY: 1), RelativeMouseDelta(dx: 1, dy: -1))
    }

    func testRelativeAccumulatorRejectsNonFiniteValuesWithoutChangingRemainders() {
        var acc = RelativeMouseAccumulator()
        XCTAssertNil(acc.add(rawDeltaX: 0.25, rawDeltaY: 0.5))
        for invalid in [Double.nan, .infinity, -.infinity] {
            XCTAssertNil(acc.add(rawDeltaX: invalid, rawDeltaY: 1))
            XCTAssertNil(acc.add(rawDeltaX: 1, rawDeltaY: invalid))
            XCTAssertNil(acc.add(rawDeltaX: 1, rawDeltaY: 1, sensitivity: invalid))
            XCTAssertEqual(acc.remainderX, 0.25)
            XCTAssertEqual(acc.remainderY, -0.5)
        }
    }

    @MainActor
    func testTouchSurfaceIgnoresIndirectPointerWhilePointerLocked() {
        let surface = TouchSurface()
        surface.mouseGeometry = { CGRect(x: 0, y: 0, width: 200, height: 100) }
        var events: [PointerEvent] = []
        surface.sendMouse = { events.append($0) }
        surface.pointerLocked = true

        XCTAssertNil(surface.pointerInteraction(
            UIPointerInteraction(delegate: surface),
            regionFor: UIPointerRegionRequest(),
            defaultRegion: UIPointerRegion(rect: .zero)
        ))
        XCTAssertTrue(events.isEmpty)
    }

    func testDirectRelativeMouseBridgeTracksUdpTransportSlotAcrossReconnect() throws {
        let slot = DirectUdpTransportSlot()
        let bridge = DirectRelativeMouseBridge()
        bridge.configure(enabled: true, sensitivity: 1.0, udpSlot: slot)

        // Before UDP connects, bridge falls back instead of dropping or sending on nil.
        if case .fallback = bridge.consume(rawDeltaX: 4, rawDeltaY: -2) {
        } else {
            XCTFail("expected fallback when UDP slot is nil")
        }

        // First UDP transport connects.
        let first = try XCTUnwrap(UdpTransport(host: "127.0.0.1", port: 9, tokenHex: "0000000000001111"))
        slot.set(first)
        if case .send(let udp, let dx, let dy) = bridge.consume(rawDeltaX: 4, rawDeltaY: -2) {
            XCTAssertTrue(udp === first)
            XCTAssertEqual(dx, 4)
            XCTAssertEqual(dy, 2)
        } else {
            XCTFail("expected direct send on first UDP transport")
        }

        // Disconnect / control-WS recovery clears slot.
        slot.set(nil)
        if case .fallback = bridge.consume(rawDeltaX: 3, rawDeltaY: 1) {
        } else {
            XCTFail("expected fallback after slot cleared")
        }

        // Reconnect installs a fresh UDP transport without re-calling configure().
        let second = try XCTUnwrap(UdpTransport(host: "127.0.0.1", port: 9, tokenHex: "0000000000002222"))
        slot.set(second)
        if case .send(let udp, let dx, let dy) = bridge.consume(rawDeltaX: -5, rawDeltaY: 3) {
            XCTAssertTrue(udp === second)
            XCTAssertEqual(dx, -5)
            XCTAssertEqual(dy, -3)
        } else {
            XCTFail("expected direct send on reconnected UDP transport")
        }
    }
}
