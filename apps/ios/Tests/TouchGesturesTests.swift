import XCTest
@testable import Nanoctl

@MainActor
final class TouchGesturesTests: XCTestCase {
    private var events: [PointerEvent] = []
    private var zooms: [Zoom] = []
    private var timer: (() -> Void)?

    private func sample(_ id: Int, _ x: CGFloat = 100, _ y: CGFloat = 100, _ t: Double = 0) -> TouchSample {
        TouchSample(id: id, x: x, y: y, t: t)
    }

    private func setup(_ mode: TouchMode = .trackpad, area: CGRect? = CGRect(x: 0, y: 0, width: 1000, height: 500),
                       pointerSensitivity: Double = 1, scrollSpeed: Double = 1) -> TouchGestures {
        events = []
        zooms = []
        timer = nil
        let gestures = TouchGestures(mode: mode, geometry: { area }, send: { [unowned self] in events.append($0) },
                                     pointerSensitivity: pointerSensitivity, scrollSpeed: scrollSpeed,
                                     schedule: { [unowned self] _, fire in
                                         timer = { MainActor.assumeIsolated { fire() } }
                                         return { [unowned self] in timer = nil }
                                     })
        gestures.onZoom = { [unowned self] in zooms.append($0) }
        return gestures
    }

    private var buttons: [PointerEvent] { events.filter { $0.action != "move" } }

    func testTrackpadTapClicksAtCursorAndDirectTapMovesToFinger() {
        for mode in [TouchMode.trackpad, .direct] {
            let g = setup(mode)
            g.down(sample(1))
            g.up(sample(1, 100, 100, 100))
            let x = mode == .direct ? 0.1 : 0.5, y = mode == .direct ? 0.2 : 0.5
            XCTAssertEqual(buttons, [PointerEvent(action: "down", x: x, y: y), PointerEvent(action: "up", x: x, y: y)])
        }
    }

    func testTrackpadDragMovesRelativelyWithoutPressingAndDirectDragReleases() {
        for mode in [TouchMode.trackpad, .direct] {
            let g = setup(mode)
            g.down(sample(1))
            g.move(sample(1, 200, 100, 100))
            g.up(sample(1, 200, 100, 300))
            XCTAssertGreaterThan(g.cursor.x, mode == .trackpad ? 0.5 : 0.1)
            XCTAssertEqual(buttons.map(\.action), mode == .direct ? ["down", "up"] : [])
        }
    }

    func testTrackpadMovementAcceleratesWithSpeed() {
        let slow = setup()
        slow.down(sample(1))
        slow.move(sample(1, 200, 100, 1000))
        let fast = setup()
        fast.down(sample(1))
        fast.move(sample(1, 200, 100, 10))
        XCTAssertEqual(slow.cursor.x, 0.6025, accuracy: 0.001)
        XCTAssertEqual(fast.cursor.x, 0.65, accuracy: 0.001)
    }

    func testPointerSensitivityScalesTrackpadMovement() {
        let gentle = setup(pointerSensitivity: 0.5)
        gentle.down(sample(1))
        gentle.move(sample(1, 200, 100, 1000))
        let quick = setup(pointerSensitivity: 1.5)
        quick.down(sample(1))
        quick.move(sample(1, 200, 100, 1000))
        XCTAssertGreaterThan(quick.cursor.x - 0.5, (gentle.cursor.x - 0.5) * 2)
    }

    func testScrollSpeedChangesWheelEmissionRate() {
        let slow = setup(scrollSpeed: 0.25)
        slow.down(sample(1))
        slow.down(sample(2, 200))
        slow.move(sample(1, 100, 140, 100))
        slow.move(sample(2, 200, 140, 100))
        XCTAssertFalse(events.contains { $0.action == "wheel" })

        let fast = setup(scrollSpeed: 2)
        fast.down(sample(1))
        fast.down(sample(2, 200))
        fast.move(sample(1, 100, 140, 100))
        fast.move(sample(2, 200, 140, 100))
        XCTAssertTrue(events.contains { $0.action == "wheel" && abs($0.deltaY) >= 200 })
    }

    func testDoubleTapAndHoldDragsAndCancelReleases() {
        let g = setup()
        g.down(sample(1))
        g.up(sample(1, 100, 100, 100))
        g.down(sample(1, 100, 100, 200))
        g.move(sample(1, 250, 100, 400))
        g.cancel()
        XCTAssertEqual(buttons.map(\.action), ["down", "up", "down", "up"])
        let count = events.count
        g.reset()
        XCTAssertEqual(events.count, count)
    }

    func testTwoAndThreeFingerTapsClickRightAndMiddle() {
        for fingers in [2, 3] {
            let g = setup()
            for id in 1...fingers { g.down(sample(id, CGFloat(id * 100))) }
            for id in 1...fingers { g.up(sample(id, CGFloat(id * 100), 100, 100)) }
            let button = fingers == 2 ? 2 : 1
            XCTAssertEqual(buttons.map(\.button), [button, button])
        }
    }

    func testParallelTwoFingerMotionEmitsWholeNaturalScrollSteps() {
        let g = setup()
        g.down(sample(1))
        g.down(sample(2, 200))
        g.move(sample(1, 100, 140, 100))
        g.move(sample(2, 200, 140, 100))
        g.up(sample(1, 100, 140, 200))
        g.up(sample(2, 200, 140, 200))
        XCTAssertTrue(events.contains { $0.action == "wheel" && $0.deltaY == -100 })
        XCTAssertTrue(events.allSatisfy { $0.action == "wheel" })
    }

    func testAHostWithoutFineScrollGetsWholeNotches() {
        let g = setup()
        g.takesFineScroll = { false }
        g.down(sample(1))
        g.down(sample(2, 200))
        for frame in 1...50 {
            let y = 100 + CGFloat(frame) * 2, t = Double(frame) * 8
            g.move(sample(1, 100, y, t))
            g.move(sample(2, 200, y, t))
        }
        XCTAssertEqual(events.filter { $0.action == "wheel" }.map(\.deltaY), Array(repeating: -100, count: 5))
    }

    func testScrollFollowsFingersAfterFirstNotchExceptInGameMode() {
        for relative in [false, true] {
            let g = setup()
            g.relativeMode = relative
            g.down(sample(1))
            g.down(sample(2, 200))
            // Both fingers move 2 points per frame down and drift slightly sideways.
            for frame in 1...50 {
                let y = 100 + CGFloat(frame) * 2, x = CGFloat(frame) * 0.2, t = Double(frame) * 8
                g.move(sample(1, 100 + x, y, t))
                g.move(sample(2, 200 + x, y, t))
            }
            let wheels = events.filter { $0.action == "wheel" }
            // 100 points of finger travel is 500 pixels in either mode.
            XCTAssertEqual(wheels.map(\.deltaY).reduce(0, +), -500)
            XCTAssertTrue(wheels.allSatisfy { $0.deltaX == 0 })
            XCTAssertEqual(wheels.first?.deltaY, -100)
            if relative {
                XCTAssertEqual(wheels.map(\.deltaY), Array(repeating: -100, count: 5))
            } else {
                XCTAssertTrue(wheels.dropFirst().allSatisfy { $0.deltaY == -5 })
                // Reversing responds on the next finger move.
                g.move(sample(1, 110, 196, 408))
                XCTAssertEqual(events.last?.deltaY, 10)
            }
            g.cancel()

            // The next gesture has to pass the first notch again.
            events.removeAll()
            g.down(sample(1))
            g.down(sample(2, 200))
            g.move(sample(1, 100, 116, 508))
            g.move(sample(2, 200, 116, 508))
            XCTAssertTrue(events.isEmpty)
        }
    }

    func testDirectLongPressRightClicksWithoutALeftClick() {
        let g = setup(.direct)
        g.down(sample(1))
        timer?()
        g.up(sample(1, 100, 100, 600))
        XCTAssertEqual(buttons.map(\.button), [2, 2])
    }

    func testPinchZoomsAndPansLocallyAndPinchingBackResets() {
        let g = setup()
        // Center around (500, 250) on a 1000x500 viewport so focal-point anchoring keeps offsets exact.
        g.down(sample(1, 450, 250))
        g.down(sample(2, 550, 250))
        g.move(sample(1, 430, 250, 100))
        XCTAssertEqual(g.zoom.scale, 1.2, accuracy: 0.001)
        g.move(sample(2, 580, 260, 110))
        XCTAssertEqual(g.zoom.offsetY, 5, accuracy: 0.001)
        g.move(sample(1, 480, 260, 120))
        XCTAssertEqual(g.zoom.scale, 1)
        g.up(sample(1, 480, 260, 130))
        g.up(sample(2, 580, 260, 130))
        XCTAssertFalse(zooms.isEmpty)
        XCTAssertTrue(events.isEmpty)
    }

    func testPinchAnchorsFocalPointAndClampsPan() {
        let g = setup(.pinch)
        // Viewport is 1000x500 (center 500, 250). Pinch at (700, 250) -> 2x scale.
        // Anchoring (700, 250) at 2x requires offsetX = (700 - 500) * (1 - 2) = -200.
        g.down(sample(1, 650, 250))
        g.down(sample(2, 750, 250))
        g.move(sample(1, 600, 250, 50))
        g.move(sample(2, 800, 250, 50))
        XCTAssertEqual(g.zoom.scale, 2.0, accuracy: 0.001)
        XCTAssertEqual(g.zoom.offsetX, -200, accuracy: 0.001)
        XCTAssertEqual(g.zoom.offsetY, 0, accuracy: 0.001)

        // Panning far past the edge clamps to maxOffset = viewport * (scale - 1) / 2 = (500, 250).
        g.up(sample(2, 800, 250, 80))
        g.move(sample(1, 2000, 2000, 120))
        XCTAssertEqual(g.zoom.offsetX, 500, accuracy: 0.001)
        XCTAssertEqual(g.zoom.offsetY, 250, accuracy: 0.001)
        XCTAssertTrue(events.isEmpty)
    }

    func testPinchModeZoomsPansWithOneFingerAndResetsOnDoubleTapWithoutRemoteEvents() {
        let g = setup(.pinch)
        // Single tap does not send remote click.
        g.down(sample(1, 200, 200, 0))
        g.up(sample(1, 200, 200, 50))
        XCTAssertTrue(events.isEmpty)

        // Two-finger pinch with slight drift still zooms (never misfires as scroll).
        g.down(sample(1, 450, 250, 500))
        g.down(sample(2, 550, 250, 500))
        g.move(sample(1, 400, 270, 550))
        g.move(sample(2, 600, 270, 550))
        g.up(sample(1, 400, 270, 600))
        g.up(sample(2, 600, 270, 600))
        XCTAssertEqual(g.zoom.scale, 2.0, accuracy: 0.001)
        XCTAssertEqual(g.zoom.offsetY, 20, accuracy: 0.001)
        XCTAssertTrue(events.isEmpty)

        // One-finger drag pans while zoomed without sending remote pointer events.
        g.down(sample(3, 500, 250, 700))
        g.move(sample(3, 560, 220, 750))
        g.up(sample(3, 560, 220, 800))
        XCTAssertEqual(g.zoom.offsetX, 60, accuracy: 0.001)
        XCTAssertEqual(g.zoom.offsetY, -10, accuracy: 0.001)
        XCTAssertTrue(events.isEmpty)

        // Double-tap resets zoom to 1x.
        g.down(sample(4, 300, 300, 1000))
        g.up(sample(4, 300, 300, 1050))
        g.down(sample(5, 300, 300, 1150))
        g.up(sample(5, 300, 300, 1200))
        XCTAssertEqual(g.zoom, Zoom())
        XCTAssertTrue(events.isEmpty)
    }

    func testTouchModeCyclesThroughTrackpadDirectAndPinch() {
        XCTAssertEqual(TouchMode.trackpad.next, .direct)
        XCTAssertEqual(TouchMode.direct.next, .pinch)
        XCTAssertEqual(TouchMode.pinch.next, .trackpad)
    }

    func testDoubleTwoFingerTapResetsZoom() {
        let g = setup()
        g.zoom = Zoom(scale: 2, offsetX: 20, offsetY: 30)
        for t in [0.0, 200] {
            g.down(sample(1, 100, 100, t))
            g.down(sample(2, 200, 100, t))
            g.up(sample(1, 100, 100, t + 50))
            g.up(sample(2, 200, 100, t + 50))
        }
        XCTAssertEqual(g.zoom, Zoom())
    }

    func testContactCallbackTracksFirstAndLastFinger() {
        let g = setup()
        var states: [Bool] = []
        g.onContact = { states.append($0) }
        g.down(sample(1))
        g.down(sample(2, 200))
        g.up(sample(2, 200, 100, 100))
        g.up(sample(1, 100, 100, 110))
        XCTAssertEqual(states, [true, false])
    }

    func testUnknownInputAndMissingGeometryAreHarmless() {
        let g = setup(.direct, area: nil)
        g.up(sample(1))
        g.move(sample(1))
        g.cancel()
        g.reset()
        XCTAssertTrue(events.isEmpty)
    }

    func testRelativeModeEmitsUnboundedRelativeDeltasForBothTouchModes() {
        for mode in [TouchMode.trackpad, .direct] {
            let g = setup(mode, area: nil, pointerSensitivity: 1)
            g.relativeMode = true
            let startCursor = g.cursor

            g.down(sample(1, 0, 0, 0))
            g.move(sample(1, 400, 100, 1000))
            g.move(sample(1, 800, 150, 2000))
            g.up(sample(1, 800, 150, 2500))

            XCTAssertEqual(g.cursor, startCursor)
            XCTAssertTrue(buttons.isEmpty)
            let moves = events.filter { $0.action == "move" }
            XCTAssertEqual(moves.count, 2)
            XCTAssertTrue(moves.allSatisfy { $0.relative && $0.x == 0 && $0.y == 0 })
            XCTAssertGreaterThan(moves[0].deltaX, 700)
            XCTAssertGreaterThan(moves[0].deltaY, 150)
            XCTAssertGreaterThan(moves[1].deltaX, 700)
            XCTAssertGreaterThan(moves[1].deltaY, 75)
        }
    }

    func testRelativeModeLeavesPinchModeAsViewOnlyControl() {
        let g = setup(.pinch, area: nil, pointerSensitivity: 1)
        g.relativeMode = true

        g.down(sample(1, 0, 0, 0))
        g.move(sample(1, 400, 100, 1000))
        g.up(sample(1, 400, 100, 1500))
        g.down(sample(1, 50, 50, 1600))
        g.up(sample(1, 50, 50, 1650))

        XCTAssertTrue(events.isEmpty)
        XCTAssertTrue(buttons.isEmpty)
    }

    func testRelativeModeRetainsSubPixelMotionAndResetsOnNewContact() {
        let g = setup(.trackpad, pointerSensitivity: 0.5)
        g.relativeMode = true

        g.down(sample(1, 10, 10, 0))
        g.move(sample(1, 10.4, 10, 100))
        XCTAssertTrue(events.isEmpty)
        g.move(sample(1, 10.8, 10, 200))
        XCTAssertTrue(events.isEmpty)
        g.move(sample(1, 11.2, 10, 300))
        XCTAssertEqual(events, [PointerEvent(action: "move", x: 0, y: 0, deltaX: 1, deltaY: 0, relative: true)])
        g.up(sample(1, 11.2, 10, 400))

        events.removeAll()
        g.down(sample(2, 10, 10, 500))
        g.move(sample(2, 10.4, 10, 600))
        XCTAssertTrue(events.isEmpty)
    }

    func testRelativeModeTapsDragAndScrollEmitRelativeEvents() {
        let g = setup(.direct)
        g.relativeMode = true

        g.down(sample(1, 100, 100, 0))
        g.up(sample(1, 100, 100, 80))
        XCTAssertEqual(events, [
            PointerEvent(action: "down", x: 0, y: 0, button: 0, relative: true),
            PointerEvent(action: "up", x: 0, y: 0, button: 0, relative: true),
        ])

        events.removeAll()
        g.down(sample(1, 100, 100, 180))
        g.move(sample(1, 150, 120, 280))
        g.cancel()
        XCTAssertEqual(events.first, PointerEvent(action: "down", x: 0, y: 0, button: 0, relative: true))
        XCTAssertEqual(events.last, PointerEvent(action: "up", x: 0, y: 0, button: 0, relative: true))
        XCTAssertTrue(events.contains { $0.action == "move" && $0.relative && $0.deltaX > 0 && $0.deltaY > 0 })

        events.removeAll()
        g.down(sample(1, 100, 100, 400))
        g.down(sample(2, 200, 100, 400))
        g.move(sample(1, 100, 140, 500))
        g.move(sample(2, 200, 140, 500))
        g.up(sample(1, 100, 140, 600))
        g.up(sample(2, 200, 140, 600))
        XCTAssertTrue(events.contains { $0.action == "wheel" && $0.relative && $0.x == 0 && $0.y == 0 && $0.deltaY == -100 })
    }
}
