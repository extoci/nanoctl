import CoreGraphics
import Foundation

/// Trackpad: slide moves the cursor relatively, tap clicks, tap twice and hold
/// drags. Direct: tap where you want to click, touch and hold to right-click.
/// Pinch: dedicated zoom/pan mode (two fingers pinch/pan, one finger pans while
/// zoomed, double-tap resets zoom) without sending remote pointer input.
enum TouchMode: String, CaseIterable {
    case trackpad
    case direct
    case pinch

    var label: String {
        switch self {
        case .trackpad: "Trackpad"
        case .direct: "Direct touch"
        case .pinch: "Pinch & pan"
        }
    }

    var systemImage: String {
        switch self {
        case .trackpad: "rectangle.and.hand.point.up.left"
        case .direct: "hand.point.up.left"
        case .pinch: "plus.magnifyingglass"
        }
    }

    var hint: String {
        switch self {
        case .trackpad: "Trackpad: drag to move, tap to click"
        case .direct: "Direct touch: tap where you want to click"
        case .pinch: "Pinch & pan: pinch to zoom, drag to pan, double-tap to reset"
        }
    }

    var next: TouchMode {
        switch self {
        case .trackpad: .direct
        case .direct: .pinch
        case .pinch: .trackpad
        }
    }
}

struct TouchSample {
    let id: Int
    let x: CGFloat
    let y: CGFloat
    /// Milliseconds.
    let t: Double
}

struct Zoom: Equatable {
    var scale: CGFloat = 1
    var offsetX: CGFloat = 0
    var offsetY: CGFloat = 0
}

struct PointerEvent: Equatable {
    let action: String
    let x: Double
    let y: Double
    var button = 0
    var deltaX: Double = 0
    var deltaY: Double = 0
    var relative = false
}

@MainActor
final class TouchGestures {
    typealias Schedule = (_ milliseconds: Double, _ fire: @escaping @MainActor () -> Void) -> () -> Void

    var mode: TouchMode
    var relativeMode = false
    /// Whether the host scrolls by less than a notch. A Mac host adds pixels up
    /// to whole lines, so a leftover would eat the start of a reversed scroll.
    var takesFineScroll: () -> Bool = { true }
    var pointerSensitivity: Double
    var scrollSpeed: Double
    var geometry: () -> CGRect?
    var viewport: () -> CGRect?
    var send: (PointerEvent) -> Void
    var onCursor: ((CGPoint) -> Void)?
    var onZoom: ((Zoom) -> Void)?
    var onContact: ((Bool) -> Void)?
    var cursor = CGPoint(x: 0.5, y: 0.5)
    var zoom = Zoom()

    private struct Finger { var start: TouchSample; var last: TouchSample }
    private enum Decision { case pending, scroll, pinch }
    private struct Pair { var center: CGPoint; var distance: CGFloat; var zoom: Zoom }

    private let schedule: Schedule
    private var fingers: [Int: Finger] = [:]
    private var order: [Int] = []
    private var count = 0
    private var started = 0.0
    private var moved = false
    private var consumed = false
    private var held = false
    private var lastTap = -Double.infinity
    private var lastTwoTap = -Double.infinity
    private var cancelTimer: (() -> Void)?
    private var decision = Decision.pending
    private var pair: Pair?
    private var scroll = CGPoint.zero
    private var scrollingX = false
    private var scrollingY = false
    private var relativeAccumulator = RelativeMouseAccumulator()
    private static let relativePointsToPixels: Double = 2

    init(mode: TouchMode, geometry: @escaping () -> CGRect?,
         viewport: (() -> CGRect?)? = nil,
         send: @escaping (PointerEvent) -> Void,
         pointerSensitivity: Double = 1, scrollSpeed: Double = 1,
         schedule: @escaping Schedule = TouchGestures.dispatchSchedule) {
        self.mode = mode
        self.pointerSensitivity = pointerSensitivity
        self.scrollSpeed = scrollSpeed
        self.geometry = geometry
        self.viewport = viewport ?? geometry
        self.send = send
        self.schedule = schedule
    }

    nonisolated static func dispatchSchedule(_ milliseconds: Double, _ fire: @escaping @MainActor () -> Void) -> () -> Void {
        let work = DispatchWorkItem { MainActor.assumeIsolated { fire() } }
        DispatchQueue.main.asyncAfter(deadline: .now() + milliseconds / 1000, execute: work)
        return { work.cancel() }
    }

    func down(_ sample: TouchSample) {
        guard fingers[sample.id] == nil else { return }
        let firstContact = fingers.isEmpty
        if firstContact {
            started = sample.t
            count = 0
            moved = false
            consumed = false
            decision = .pending
            scroll = .zero
            scrollingX = false
            scrollingY = false
            relativeAccumulator.reset()
        }
        fingers[sample.id] = Finger(start: sample, last: sample)
        if firstContact { onContact?(true) }
        order.append(sample.id)
        count = max(count, fingers.count)
        clearTimer()
        if count == 1 {
            if mode != .pinch, mode == .trackpad || relativeMode, sample.t - lastTap < 300 {
                press()
                consumed = true
                lastTap = -.infinity
            } else if mode == .direct, !relativeMode {
                cancelTimer = schedule(500) { [weak self] in
                    guard let self, self.fingers.count == 1, !self.moved else { return }
                    self.locate(CGPoint(x: sample.x, y: sample.y))
                    self.click(2)
                    self.consumed = true
                }
            }
        } else {
            release()
            if fingers.count == 2 {
                let position = pairPosition()
                pair = Pair(center: position.center, distance: max(1, position.distance), zoom: zoom)
            }
        }
    }

    func move(_ sample: TouchSample) {
        guard var finger = fingers[sample.id] else { return }
        let previous = finger.last
        finger.last = sample
        fingers[sample.id] = finger
        if !moved && distance(finger.start, sample) >= 10 {
            moved = true
            clearTimer()
        }
        if mode == .pinch, fingers.count == 1 {
            guard zoom.scale > 1 else { return }
            let dx = sample.x - previous.x
            let dy = sample.y - previous.y
            guard dx != 0 || dy != 0 else { return }
            moved = true
            consumed = true
            applyZoom(clampedZoom(scale: zoom.scale,
                                  offsetX: zoom.offsetX + dx,
                                  offsetY: zoom.offsetY + dy))
            return
        }
        if count == 1 {
            if consumed && !held { return }
            if relativeMode {
                let speed = distance(previous, sample) / max(1, sample.t - previous.t)
                let gain = 1 + min(0.5, speed / 4)
                let scale = Self.relativePointsToPixels * Double(gain)
                if let delta = relativeAccumulator.add(
                    rawDeltaX: Double(sample.x - previous.x) * scale,
                    rawDeltaY: Double(sample.y - previous.y) * scale,
                    invertY: false,
                    sensitivity: pointerSensitivity
                ) {
                    send(PointerEvent(action: "move", x: 0, y: 0,
                                      deltaX: Double(delta.dx), deltaY: Double(delta.dy),
                                      relative: true))
                }
            } else if mode == .direct {
                guard moved else { return }
                if !held {
                    locate(CGPoint(x: finger.start.x, y: finger.start.y))
                    press()
                }
                locate(CGPoint(x: sample.x, y: sample.y))
            } else {
                guard let area = geometry(), area.width > 0, area.height > 0 else { return }
                let speed = distance(previous, sample) / max(1, sample.t - previous.t)
                let gain = 1 + min(0.5, speed / 4)
                let sensitivity = CGFloat(pointerSensitivity)
                cursor = CGPoint(x: clamp(cursor.x + (sample.x - previous.x) / area.width * gain * sensitivity),
                                 y: clamp(cursor.y + (sample.y - previous.y) / area.height * gain * sensitivity))
                emit("move")
                onCursor?(cursor)
            }
            return
        }
        guard count == 2, fingers.count == 2, var pair else { return }
        let current = pairPosition()
        let dx = current.center.x - pair.center.x
        let dy = current.center.y - pair.center.y
        if decision == .pending {
            let ratio = current.distance / max(1, pair.distance)
            let distanceDelta = abs(current.distance - pair.distance)
            let moveDelta = hypot(dx, dy)
            if mode == .pinch {
                guard distanceDelta >= 2 || moveDelta >= 2 else { return }
                decision = .pinch
            } else if (distanceDelta >= 12 || abs(ratio - 1) > 0.1) && distanceDelta >= moveDelta * 0.6 {
                decision = .pinch
            } else if moveDelta >= 15 {
                decision = .scroll
            } else {
                return
            }
            moved = true
            consumed = true
        }
        if decision == .pinch {
            let ratio = current.distance / max(1, pair.distance)
            let newScale = clamp(pair.zoom.scale * ratio, 1, 4)
            let nextZoom: Zoom
            if newScale < 1.02 {
                nextZoom = Zoom()
            } else {
                let scaleFactor = newScale / max(1, pair.zoom.scale)
                let center = viewportCenter()
                let startRelX = pair.center.x - center.x
                let startRelY = pair.center.y - center.y
                let currentRelX = current.center.x - center.x
                let currentRelY = current.center.y - center.y
                let rawX = currentRelX - scaleFactor * (startRelX - pair.zoom.offsetX)
                let rawY = currentRelY - scaleFactor * (startRelY - pair.zoom.offsetY)
                nextZoom = clampedZoom(scale: newScale, offsetX: rawX, offsetY: rawY)
            }
            applyZoom(nextZoom)
        } else {
            let speed = CGFloat(scrollSpeed)
            scroll.x -= dx * 5 * speed
            scroll.y -= dy * 5 * speed
            let wholeNotches = relativeMode || !takesFineScroll()
            let deltaX = Self.takeScroll(&scroll.x, scrolling: &scrollingX, wholeNotches: wholeNotches)
            let deltaY = Self.takeScroll(&scroll.y, scrolling: &scrollingY, wholeNotches: wholeNotches)
            if deltaX != 0 || deltaY != 0 {
                send(PointerEvent(action: "wheel", x: relativeMode ? 0 : cursor.x, y: relativeMode ? 0 : cursor.y,
                                  deltaX: deltaX, deltaY: deltaY, relative: relativeMode))
            }
            pair.center = current.center
            self.pair = pair
        }
    }

    func up(_ sample: TouchSample) {
        guard fingers[sample.id] != nil else { return }
        move(sample)
        clearTimer()
        release()
        fingers[sample.id] = nil
        order.removeAll { $0 == sample.id }
        if fingers.count < 2 { pair = nil }
        if fingers.isEmpty { onContact?(false) }
        guard fingers.isEmpty else { return }
        if !moved && !consumed && sample.t - started < 250 {
            if mode == .pinch {
                if count == 1 && sample.t - lastTap < 300 {
                    applyZoom(Zoom())
                    lastTap = -.infinity
                } else if count == 2 && sample.t - lastTwoTap < 300 {
                    applyZoom(Zoom())
                    lastTwoTap = -.infinity
                } else {
                    if count == 1 { lastTap = sample.t }
                    if count == 2 { lastTwoTap = sample.t }
                }
            } else {
                if mode == .direct, !relativeMode { locate(CGPoint(x: sample.x, y: sample.y)) }
                if count == 2 && sample.t - lastTwoTap < 300 {
                    applyZoom(Zoom())
                    lastTwoTap = -.infinity
                } else {
                    click(count == 3 ? 1 : count == 2 ? 2 : 0)
                    if count == 1 { lastTap = sample.t }
                    if count == 2 { lastTwoTap = sample.t }
                }
            }
        }
        pair = nil
    }

    func clampZoom() {
        let clamped = clampedZoom(scale: zoom.scale, offsetX: zoom.offsetX, offsetY: zoom.offsetY)
        if clamped != zoom {
            applyZoom(clamped)
        }
    }

    func cancel() { reset() }

    func reset() {
        clearTimer()
        release()
        if !fingers.isEmpty { onContact?(false) }
        fingers.removeAll()
        order.removeAll()
        pair = nil
        relativeAccumulator.reset()
        lastTap = -.infinity
        lastTwoTap = -.infinity
    }

    /// An axis starts after one whole notch (100 pixels), so a vertical scroll
    /// does not drift sideways. It then follows the fingers in 5-pixel steps,
    /// each exactly 6 Windows wheel units. Games count wheel events, so game
    /// mode keeps whole notches.
    private static func takeScroll(_ pending: inout CGFloat, scrolling: inout Bool,
                                   wholeNotches: Bool) -> CGFloat {
        guard scrolling || abs(pending) >= 100 else { return 0 }
        scrolling = true
        let step: CGFloat = wholeNotches ? 100 : 5
        let steps = (pending / step).rounded(.towardZero)
        guard steps != 0 else { return 0 }
        pending -= steps * step
        return steps * step
    }

    private func clearTimer() {
        cancelTimer?()
        cancelTimer = nil
    }

    private func pairPosition() -> (center: CGPoint, distance: CGFloat) {
        guard order.count >= 2,
              let a = fingers[order[0]]?.last,
              let b = fingers[order[1]]?.last else { return (.zero, 0) }
        return (CGPoint(x: (a.x + b.x) / 2, y: (a.y + b.y) / 2), hypot(a.x - b.x, a.y - b.y))
    }

    private func locate(_ point: CGPoint) {
        guard let area = geometry(), area.width > 0, area.height > 0 else { return }
        cursor = CGPoint(x: clamp((point.x - area.minX) / area.width), y: clamp((point.y - area.minY) / area.height))
        emit("move")
        onCursor?(cursor)
    }

    private func emit(_ action: String, _ button: Int = 0) {
        send(PointerEvent(action: action, x: relativeMode ? 0 : cursor.x, y: relativeMode ? 0 : cursor.y,
                          button: button, relative: relativeMode))
    }

    private func press() {
        emit("down")
        held = true
    }

    private func release() {
        if held { emit("up") }
        held = false
    }

    private func click(_ button: Int) {
        emit("down", button)
        emit("up", button)
    }

    private func viewportCenter() -> CGPoint {
        guard let rect = viewport(), rect.width > 0, rect.height > 0 else { return .zero }
        return CGPoint(x: rect.midX, y: rect.midY)
    }

    private func clampedZoom(scale: CGFloat, offsetX: CGFloat, offsetY: CGFloat) -> Zoom {
        let clampedScale = clamp(scale, 1, 4)
        guard clampedScale >= 1.02 else { return Zoom() }
        guard let rect = viewport(), rect.width > 0, rect.height > 0 else {
            return Zoom(scale: clampedScale, offsetX: offsetX, offsetY: offsetY)
        }
        let maxOffsetX = max(0, rect.width * (clampedScale - 1) / 2)
        let maxOffsetY = max(0, rect.height * (clampedScale - 1) / 2)
        return Zoom(scale: clampedScale,
                    offsetX: clamp(offsetX, -maxOffsetX, maxOffsetX),
                    offsetY: clamp(offsetY, -maxOffsetY, maxOffsetY))
    }

    private func applyZoom(_ next: Zoom) {
        zoom = next
        onZoom?(zoom)
    }

    private func distance(_ a: TouchSample, _ b: TouchSample) -> CGFloat { hypot(a.x - b.x, a.y - b.y) }
    private func clamp(_ n: CGFloat, _ low: CGFloat = 0, _ high: CGFloat = 1) -> CGFloat { min(high, max(low, n)) }
}
