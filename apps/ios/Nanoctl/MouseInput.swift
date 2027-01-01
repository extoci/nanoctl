import CoreGraphics
import Foundation

enum MouseMode: String, CaseIterable, Equatable {
    case desktop
    case game
}

struct MouseButtonTransition: Equatable {
    let down: Bool
    let button: Int
}

struct RelativeMouseDelta: Equatable {
    let dx: Int
    let dy: Int
}

/// Accumulates sub-pixel relative mouse deltas from `GCMouse` (which reports
/// `Float` deltas with positive-Y up) into screen-space integer deltas
/// (positive-Y down) for wire v3 kind 14 without losing fractional motion.
struct RelativeMouseAccumulator {
    private(set) var remainderX: Double = 0
    private(set) var remainderY: Double = 0

    mutating func add(rawDeltaX: Double, rawDeltaY: Double, invertY: Bool = true,
                      sensitivity: Double = 1) -> RelativeMouseDelta? {
        guard rawDeltaX.isFinite, rawDeltaY.isFinite, sensitivity.isFinite, sensitivity > 0 else {
            return nil
        }
        let nextX = remainderX + rawDeltaX * sensitivity
        let nextY = remainderY + (invertY ? -rawDeltaY : rawDeltaY) * sensitivity
        guard nextX.isFinite, nextY.isFinite else { return nil }
        // Bound before integer conversion. Drop motion beyond one wire packet
        // so an extreme report cannot leave a backlog of phantom movement.
        let boundedX = min(Double(Int16.max), max(Double(Int16.min), nextX))
        let boundedY = min(Double(Int16.max), max(Double(Int16.min), nextY))
        let dx = Int(boundedX.rounded(.towardZero))
        let dy = Int(boundedY.rounded(.towardZero))
        remainderX = boundedX - Double(dx)
        remainderY = boundedY - Double(dy)
        guard dx != 0 || dy != 0 else { return nil }
        return RelativeMouseDelta(dx: dx, dy: dy)
    }

    mutating func reset() {
        remainderX = 0
        remainderY = 0
    }
}

/// UIKit mouse-event mapping shared by the touch surface and unit tests.
/// UIEvent button masks are bitsets of `1 << (buttonNumber - 1)`. iOS numbers
/// the physical right button second and the middle button third, while nanoctl's
/// host wire format uses 0=left, 1=middle, 2=right, 3=back, 4=forward.
enum MouseInput {
    static let binaryPointerRelativeKind: UInt8 = 14
    static let binaryPointerButtonKind: UInt8 = 3
    static let relativeButtonFlag: UInt8 = 0x40

    private static let buttons: [(mask: Int, button: Int)] = [
        (1 << 0, 0),
        (1 << 1, 2),
        (1 << 2, 1),
        (1 << 3, 3),
        (1 << 4, 4),
    ]

    /// iOS 14+ includes the released button in the release event's mask. Convert
    /// both press and release events into the resulting held-button mask.
    static func normalizedButtonMask(eventMask: Int, releasing: Bool, previous: Int) -> Int {
        releasing ? previous & ~eventMask : eventMask
    }

    static func forEachTransition(
        from previous: Int,
        to current: Int,
        _ body: (MouseButtonTransition) -> Void
    ) {
        let changed = previous ^ current
        guard changed != 0 else { return }
        var count = 0
        for entry in buttons where changed & entry.mask != 0 {
            count += 1
            body(MouseButtonTransition(down: current & entry.mask != 0, button: entry.button))
        }
        if count > 0 && FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "input", event: "input.mouse_buttons", fields: [
                "transition_count": count,
                "mask": current,
            ])
        }
    }

    static func transitions(from previous: Int, to current: Int) -> [MouseButtonTransition] {
        var list: [MouseButtonTransition] = []
        forEachTransition(from: previous, to: current) { list.append($0) }
        return list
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

    /// `GCMouseInput.scroll` reports positive Y up and positive X right.
    /// nanoctl's wire format uses positive deltaY down and positive deltaX right.
    static func gcScrollPixels(deltaX: Float, deltaY: Float) -> (Double, Double) {
        let sx = deltaX.isFinite ? Double(deltaX) * 100 : 0
        let sy = deltaY.isFinite ? Double(-deltaY) * 100 : 0
        return (sx, sy)
    }

    /// Encodes wire v3 kind `14` relative pointer motion (5 bytes, little-endian i16).
    static func encodeRelativeMove(dx: Int, dy: Int) -> Data? {
        let clampedX = Int16(min(Int(Int16.max), max(Int(Int16.min), dx)))
        let clampedY = Int16(min(Int(Int16.max), max(Int(Int16.min), dy)))
        guard clampedX != 0 || clampedY != 0 else { return nil }
        let ux = UInt16(bitPattern: clampedX)
        let uy = UInt16(bitPattern: clampedY)
        var buf: (UInt8, UInt8, UInt8, UInt8, UInt8) = (
            binaryPointerRelativeKind,
            UInt8(ux & 0xff), UInt8(ux >> 8),
            UInt8(uy & 0xff), UInt8(uy >> 8)
        )
        return withUnsafeBytes(of: &buf) { Data($0) }
    }

    /// Encodes wire v3 kind `3` pointer button down/up. Setting `relative: true`
    /// sets flag bit `0x40` so the host clicks without warping the cursor.
    static func encodeButton(down: Bool, button: Int, x: Double = 0, y: Double = 0,
                             relative: Bool = false) -> Data? {
        guard (0...4).contains(button) else { return nil }
        let flags = UInt8(down ? 0 : 0x80) | (relative ? relativeButtonFlag : 0) | UInt8(button)
        let xu = relative ? 0 : UInt16((min(1, max(0, x)) * 65535).rounded())
        let yu = relative ? 0 : UInt16((min(1, max(0, y)) * 65535).rounded())
        var buf: (UInt8, UInt8, UInt8, UInt8, UInt8, UInt8) = (
            binaryPointerButtonKind,
            flags,
            UInt8(xu & 0xff), UInt8(xu >> 8),
            UInt8(yu & 0xff), UInt8(yu >> 8)
        )
        return withUnsafeBytes(of: &buf) { Data($0) }
    }

    /// Kind `4` keeps the legacy position and compact f64 layout. An optional
    /// trailing flags byte selects scrolling at the current cursor position.
    /// Encodes into a single stack buffer (max 23 bytes) with zero intermediate
    /// `[UInt8]` arrays or `Data` reallocations.
    static func encodeWheel(x: Double, y: Double, deltaX: Double, deltaY: Double,
                            relative: Bool = false) -> Data {
        let xu = UInt16((min(1, max(0, x)) * 65535).rounded())
        let yu = UInt16((min(1, max(0, y)) * 65535).rounded())
        let xBits = deltaX.bitPattern
        let yBits = deltaY.bitPattern
        let xLen = xBits == 0 ? 0 : (8 - xBits.trailingZeroBitCount / 8)
        let yLen = yBits == 0 ? 0 : (8 - yBits.trailingZeroBitCount / 8)
        let total = 6 + xLen + yLen + (relative ? 1 : 0)
        return withUnsafeTemporaryAllocation(of: UInt8.self, capacity: total) { buf in
            buf[0] = 4
            buf[1] = UInt8(xu & 0xff)
            buf[2] = UInt8(xu >> 8)
            buf[3] = UInt8(yu & 0xff)
            buf[4] = UInt8(yu >> 8)
            buf[5] = UInt8(xLen | (yLen << 4))
            var offset = 6
            for i in 0..<xLen {
                buf[offset] = UInt8((xBits >> UInt64(56 - i * 8)) & 0xff)
                offset += 1
            }
            for i in 0..<yLen {
                buf[offset] = UInt8((yBits >> UInt64(56 - i * 8)) & 0xff)
                offset += 1
            }
            if relative {
                buf[offset] = relativeButtonFlag
            }
            return Data(bytes: buf.baseAddress!, count: total)
        }
    }
}
