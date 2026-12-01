import XCTest
@testable import Nanoctl

final class MouseInputTests: XCTestCase {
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
    }
}
