import CoreGraphics

struct MouseButtonTransition: Equatable {
    let down: Bool
    let button: Int
}

/// UIKit mouse-event mapping shared by the touch surface and unit tests.
/// UIEvent button masks are bitsets of `1 << (buttonNumber - 1)`. iOS numbers
/// the physical right button second and the middle button third, while nanoctl's
/// host wire format uses 0=left, 1=middle, 2=right.
enum MouseInput {
    private static let buttons: [(mask: Int, button: Int)] = [
        (1 << 0, 0),
        (1 << 1, 2),
        (1 << 2, 1),
    ]

    /// iOS 14+ includes the released button in the release event's mask. Convert
    /// both press and release events into the resulting held-button mask.
    static func normalizedButtonMask(eventMask: Int, releasing: Bool, previous: Int) -> Int {
        releasing ? previous & ~eventMask : eventMask
    }

    static func transitions(from previous: Int, to current: Int) -> [MouseButtonTransition] {
        let changed = previous ^ current
        return buttons.compactMap { entry in
            guard changed & entry.mask != 0 else { return nil }
            return MouseButtonTransition(down: current & entry.mask != 0, button: entry.button)
        }
    }

    static func normalizedPoint(_ point: CGPoint, in area: CGRect) -> CGPoint? {
        guard area.width > 0, area.height > 0 else { return nil }
        return CGPoint(
            x: min(1, max(0, (point.x - area.minX) / area.width)),
            y: min(1, max(0, (point.y - area.minY) / area.height))
        )
    }

    /// Moonlight scales a full continuous-wheel swipe to twenty wheel notches
    /// (2400 wheel units). nanoctl's wire format takes CSS-pixel-equivalents,
    /// so the same distance is 2000 pixels. Positive nanoctl deltas scroll
    /// down/right; positive UIKit translation follows the opposite direction.
    static func continuousScrollPixels(delta: CGFloat, dimension: CGFloat) -> Double {
        guard dimension > 0 else { return 0 }
        return Double(-delta / dimension * 2000)
    }

    static func discreteScrollPixels(delta: CGFloat) -> Double {
        guard delta != 0 else { return 0 }
        return delta > 0 ? -100 : 100
    }
}
