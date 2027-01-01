import GameController
import os
import UIKit

/// Lock-protected off-MainActor bridge for 1000Hz `GCMouse` relative motion so
/// deltas dispatch directly over UDP from a `.userInteractive` queue without
/// waiting behind SwiftUI layout or Metal presentation on the main thread.
final class DirectRelativeMouseBridge: @unchecked Sendable {
    private struct State {
        var enabled = false
        var sensitivity: Double = 1.0
        var scrollSpeed: Double = 1.0
        var udpSlot: DirectUdpTransportSlot?
        var accumulator = RelativeMouseAccumulator()
    }

    private let lock = OSAllocatedUnfairLock(initialState: State())

    func configure(
        enabled: Bool,
        sensitivity: Double,
        scrollSpeed: Double = 1.0,
        udpSlot: DirectUdpTransportSlot?
    ) {
        lock.withLock { state in
            if !enabled && state.enabled {
                state.accumulator.reset()
            }
            state.enabled = enabled
            state.sensitivity = sensitivity
            state.scrollSpeed = scrollSpeed
            state.udpSlot = udpSlot
        }
    }

    func setSensitivity(_ sensitivity: Double) {
        lock.withLock { $0.sensitivity = sensitivity }
    }

    func setScrollSpeed(_ scrollSpeed: Double) {
        lock.withLock { $0.scrollSpeed = scrollSpeed }
    }

    func reset() {
        lock.withLock { $0.accumulator.reset() }
    }

    enum ScrollConsumeResult {
        case send(UdpTransport, Double, Double)
        case absorbed
        case fallback
    }

    /// Converts a `GCMouse` scroll event off the MainActor and returns the UDP
    /// transport + scaled deltas when direct relative wheel UDP is allowed,
    /// `.absorbed` for zero-delta events, or `.fallback` when sequenced wheel
    /// or non-UDP transport requires MainActor dispatch.
    func consumeScroll(deltaX: Float, deltaY: Float) -> ScrollConsumeResult {
        let (sx, sy) = MouseInput.gcScrollPixels(deltaX: deltaX, deltaY: deltaY)
        guard sx != 0 || sy != 0 else { return .absorbed }
        return lock.withLock { state in
            guard state.enabled, let udp = state.udpSlot?.relativeWheelTransport else {
                return .fallback
            }
            return .send(udp, sx * state.scrollSpeed, sy * state.scrollSpeed)
        }
    }

    enum ConsumeResult {
        case send(UdpTransport, Int16, Int16)
        case absorbed
        case fallback
    }

    /// Accumulates a raw `GCMouse` delta and returns the UDP transport + clamped
    /// integer delta ready to send outside the lock, `.absorbed` for subpixel
    /// accumulation, or `.fallback` if inactive / no UDP transport.
    func consume(rawDeltaX: Double, rawDeltaY: Double) -> ConsumeResult {
        enum LockedResult {
            case send(UdpTransport, Int, Int)
            case absorbed
            case fallback
        }
        let result: LockedResult = lock.withLock { state in
            guard state.enabled, let udp = state.udpSlot?.current else { return .fallback }
            guard let delta = state.accumulator.add(
                rawDeltaX: rawDeltaX,
                rawDeltaY: rawDeltaY,
                invertY: true,
                sensitivity: state.sensitivity
            ) else { return .absorbed }
            return .send(udp, delta.dx, delta.dy)
        }
        switch result {
        case .fallback:
            return .fallback
        case .absorbed:
            return .absorbed
        case .send(let udp, let dx, let dy):
            let clampedX = Int16(min(Int(Int16.max), max(Int(Int16.min), dx)))
            let clampedY = Int16(min(Int(Int16.max), max(Int(Int16.min), dy)))
            guard clampedX != 0 || clampedY != 0 else { return .absorbed }
            return .send(udp, clampedX, clampedY)
        }
    }
}

/// Edge-to-edge video plus the raw touch surface and trackpad cursor. Owned
/// by `Desktop` so SwiftUI re-renders never recreate the Metal view.
@MainActor
final class Stage: UIView {
    let video = VideoView()
    private let surface = TouchSurface()
    private let cursor = UIView()
    private weak var desktop: Desktop?
    private var external = false
    private var inputWasReady = false
    private var mouseActive = false
    private var touchModeBeforeExternal: TouchMode?
    private var keyboardHideObserver: NSObjectProtocol?
    private var resignActiveObserver: NSObjectProtocol?
    private var mouseConnectObserver: NSObjectProtocol?
    private var mouseDisconnectObserver: NSObjectProtocol?
    private var attachedMouse: GCMouse?
    private let gcMouseQueue = DispatchQueue(label: "nanoctl.gc-mouse", qos: .userInteractive)
    private let relativeBridge = DirectRelativeMouseBridge()
    private var relativeAccumulator = RelativeMouseAccumulator()
    private var heldRelativeButtons = Set<Int>()
    var onPointerLockChange: ((Bool) -> Void)?
    private(set) var mouseMode: MouseMode = .desktop
    private(set) lazy var keyboardForwarder = KeyboardForwarder(
        sendKey: { [weak self] down, key, repeating in
            self?.desktop?.session.sendKey(down, key: key, repeating: repeating) ?? false
        },
        sendText: { [weak self] text in
            self?.desktop?.session.sendText(text) ?? false
        })
    private lazy var keyboardInput = KeyboardInputView(forwarder: keyboardForwarder)
    var onKeyboardVisible: ((Bool) -> Void)?
    private(set) lazy var gestures = TouchGestures(
        mode: TouchMode(rawValue: UserDefaults.standard.string(forKey: "touchMode") ?? "") ?? .trackpad,
        geometry: { [weak self] in self?.inputGeometry() },
        viewport: { [weak self] in self?.surface.bounds },
        send: { [weak self] event in
            guard let session = self?.desktop?.session else { return }
            if event.relative && event.action == "move" {
                session.sendRelativePointerMove(dx: Int(event.deltaX), dy: Int(event.deltaY))
            } else {
                session.sendPointer(x: event.x, y: event.y, action: event.action, button: event.button,
                                    deltaX: event.deltaX, deltaY: event.deltaY, relative: event.relative)
            }
        },
        pointerSensitivity: Self.inputScale(forKey: "inputPointerSensitivity"),
        scrollSpeed: Self.inputScale(forKey: "inputScrollSpeed"))

    private static func inputScale(forKey key: String) -> Double {
        let value = UserDefaults.standard.double(forKey: key)
        return value > 0 ? value : 1
    }

    var pointerSensitivity: Double {
        get { gestures.pointerSensitivity }
        set {
            gestures.pointerSensitivity = newValue
            relativeBridge.setSensitivity(newValue)
            UserDefaults.standard.set(newValue, forKey: "inputPointerSensitivity")
        }
    }

    var scrollSpeed: Double {
        get { gestures.scrollSpeed }
        set {
            gestures.scrollSpeed = newValue
            relativeBridge.setScrollSpeed(newValue)
            UserDefaults.standard.set(newValue, forKey: "inputScrollSpeed")
        }
    }

    func setMouseMode(_ mode: MouseMode) {
        let effective: MouseMode = (mode == .game && desktop?.session.inputReady == true) ? .game : .desktop
        guard effective != mouseMode else { return }
        mouseMode = effective
        gestures.reset()
        gestures.relativeMode = (effective == .game)
        surface.pointerLocked = (effective == .game)
        if effective == .game {
            surface.resetMouseInput()
            relativeAccumulator.reset()
            attachGCMouse()
            onPointerLockChange?(true)
        } else {
            detachGCMouse()
            onPointerLockChange?(false)
        }
        placeCursor()
    }

    func releasePointerLock() {
        guard mouseMode == .game || !heldRelativeButtons.isEmpty || attachedMouse != nil else { return }
        mouseMode = .desktop
        gestures.reset()
        gestures.relativeMode = false
        surface.pointerLocked = false
        detachGCMouse()
        onPointerLockChange?(false)
        placeCursor()
    }

    private func attachGCMouse(excluding disconnectedMouse: GCMouse? = nil) {
        detachGCMouse()
        let mice = GCMouse.mice().filter { $0 !== disconnectedMouse }
        let mouse = mice.first(where: { $0 === GCMouse.current }) ?? mice.first
        guard mouseMode == .game, let mouse,
              let input = mouse.mouseInput else {
            return
        }
        attachedMouse = mouse
        let bridge = relativeBridge
        bridge.configure(
            enabled: true,
            sensitivity: pointerSensitivity,
            scrollSpeed: scrollSpeed,
            udpSlot: desktop?.session.directUdpSlot
        )
        mouse.handlerQueue = gcMouseQueue
        input.mouseMovedHandler = { [weak self] _, deltaX, deltaY in
            switch bridge.consume(rawDeltaX: Double(deltaX), rawDeltaY: Double(deltaY)) {
            case .send(let udp, let dx, let dy):
                udp.sendRelativeMove(dx: dx, dy: dy)
            case .absorbed:
                break
            case .fallback:
                DispatchQueue.main.async {
                    self?.handleRelativeMouseMove(rawDeltaX: Double(deltaX), rawDeltaY: Double(deltaY))
                }
            }
        }
        input.leftButton.pressedChangedHandler = { [weak self] _, _, pressed in
            DispatchQueue.main.async { self?.handleRelativeMouseButton(0, pressed: pressed) }
        }
        input.rightButton?.pressedChangedHandler = { [weak self] _, _, pressed in
            DispatchQueue.main.async { self?.handleRelativeMouseButton(2, pressed: pressed) }
        }
        input.middleButton?.pressedChangedHandler = { [weak self] _, _, pressed in
            DispatchQueue.main.async { self?.handleRelativeMouseButton(1, pressed: pressed) }
        }
        // Back, then forward.
        for (index, button) in (input.auxiliaryButtons ?? []).prefix(2).enumerated() {
            button.pressedChangedHandler = { [weak self] _, _, pressed in
                DispatchQueue.main.async { self?.handleRelativeMouseButton(3 + index, pressed: pressed) }
            }
        }
        input.scroll.valueChangedHandler = { [weak self] _, xValue, yValue in
            switch bridge.consumeScroll(deltaX: xValue, deltaY: yValue) {
            case .send(let udp, let dx, let dy):
                udp.sendWheel(x: 0, y: 0, deltaX: dx, deltaY: dy, relative: true)
            case .absorbed:
                break
            case .fallback:
                DispatchQueue.main.async {
                    self?.handleRelativeMouseScroll(deltaX: xValue, deltaY: yValue)
                }
            }
        }
    }

    private func detachGCMouse() {
        relativeBridge.configure(enabled: false, sensitivity: pointerSensitivity, udpSlot: nil)
        if let input = attachedMouse?.mouseInput {
            input.mouseMovedHandler = nil
            input.leftButton.pressedChangedHandler = nil
            input.rightButton?.pressedChangedHandler = nil
            input.middleButton?.pressedChangedHandler = nil
            input.auxiliaryButtons?.forEach { $0.pressedChangedHandler = nil }
            input.scroll.valueChangedHandler = nil
        }
        attachedMouse = nil
        releaseHeldRelativeButtons()
        relativeAccumulator.reset()
    }

    private func releaseHeldRelativeButtons() {
        guard !heldRelativeButtons.isEmpty else { return }
        let buttons = heldRelativeButtons.sorted()
        heldRelativeButtons.removeAll()
        for button in buttons {
            desktop?.session.sendPointer(x: 0, y: 0, action: "up", button: button, relative: true)
        }
    }

    private func handleRelativeMouseMove(rawDeltaX: Double, rawDeltaY: Double) {
        guard mouseMode == .game, desktop?.session.inputReady == true else { return }
        guard let delta = relativeAccumulator.add(rawDeltaX: rawDeltaX, rawDeltaY: rawDeltaY,
                                                  invertY: true, sensitivity: pointerSensitivity) else { return }
        desktop?.session.sendRelativePointerMove(dx: delta.dx, dy: delta.dy)
    }

    private func handleRelativeMouseButton(_ button: Int, pressed: Bool) {
        guard mouseMode == .game, desktop?.session.inputReady == true else { return }
        desktop?.session.sendPointer(x: 0, y: 0, action: pressed ? "down" : "up",
                                     button: button, relative: true)
        if pressed {
            heldRelativeButtons.insert(button)
        } else {
            heldRelativeButtons.remove(button)
        }
    }

    private func handleRelativeMouseScroll(deltaX: Float, deltaY: Float) {
        guard mouseMode == .game, desktop?.session.inputReady == true else { return }
        let (sx, sy) = MouseInput.gcScrollPixels(deltaX: deltaX, deltaY: deltaY)
        guard sx != 0 || sy != 0 else { return }
        desktop?.session.sendPointer(x: 0, y: 0, action: "wheel",
                                     deltaX: sx * scrollSpeed, deltaY: sy * scrollSpeed,
                                     relative: true)
    }

    var touchMode: TouchMode {
        get { gestures.mode }
        set {
            let effective = external ? .trackpad : newValue
            touchModeBeforeExternal = external && newValue != .trackpad ? newValue : nil
            gestures.reset()
            gestures.mode = effective
            UserDefaults.standard.set(newValue.rawValue, forKey: "touchMode")
            placeCursor()
        }
    }

    init(desktop: Desktop) {
        self.desktop = desktop
        super.init(frame: .zero)
        desktop.session.onInputReset = { [weak self] in self?.releaseHeldInput() }
        backgroundColor = .black
        clipsToBounds = true
        for child in [video, surface] {
            child.frame = bounds
            child.autoresizingMask = [.flexibleWidth, .flexibleHeight]
            addSubview(child)
        }
        keyboardInput.center = CGPoint(x: 0.5, y: 0.5)
        addSubview(keyboardInput)
        keyboardHideObserver = NotificationCenter.default.addObserver(
            forName: UIResponder.keyboardDidHideNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, !self.keyboardInput.isFirstResponder else { return }
                self.onKeyboardVisible?(false)
            }
        }
        resignActiveObserver = NotificationCenter.default.addObserver(
            forName: UIApplication.willResignActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.releaseHeldInput()
            }
        }
        mouseConnectObserver = NotificationCenter.default.addObserver(
            forName: .GCMouseDidConnect,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.mouseMode == .game else { return }
                self.attachGCMouse()
            }
        }
        mouseDisconnectObserver = NotificationCenter.default.addObserver(
            forName: .GCMouseDidDisconnect,
            object: nil,
            queue: .main
        ) { [weak self] notification in
            MainActor.assumeIsolated {
                guard let self else { return }
                if let mouse = notification.object as? GCMouse, mouse === self.attachedMouse {
                    self.detachGCMouse()
                    if self.mouseMode == .game {
                        self.attachGCMouse(excluding: mouse)
                    }
                }
            }
        }
        surface.gestures = gestures
        surface.onTouchInput = { [weak self] in
            guard let self else { return }
            guard self.mouseActive else { return }
            self.mouseActive = false
            self.placeCursor()
        }
        surface.mouseGeometry = { [weak self] in self?.inputGeometry() }
        surface.sendMouse = { [weak self] event in
            guard let self else { return }
            self.desktop?.session.sendPointer(x: event.x, y: event.y, action: event.action, button: event.button,
                                              deltaX: event.deltaX, deltaY: event.deltaY)
            self.gestures.cursor = CGPoint(x: event.x, y: event.y)
            if !self.mouseActive {
                self.mouseActive = true
                self.placeCursor()
            }
        }
        gestures.onCursor = { [weak self] _ in self?.placeCursor() }
        gestures.takesFineScroll = { [weak self] in self?.desktop?.session.takesFineScroll == true }
        gestures.onContact = { [weak self] contacting in self?.setCursorContact(contacting) }
        gestures.onZoom = { [weak self] zoom in
            self?.video.transform = CGAffineTransform(translationX: zoom.offsetX, y: zoom.offsetY)
                .scaledBy(x: zoom.scale, y: zoom.scale)
            self?.placeCursor()
            self?.publishViewportSize()
        }
        cursor.isUserInteractionEnabled = false
        cursor.bounds = CGRect(x: 0, y: 0, width: 20, height: 20)
        cursor.layer.cornerRadius = 10
        cursor.layer.borderWidth = 1.5
        cursor.layer.borderColor = UIColor.white.withAlphaComponent(0.94).cgColor
        cursor.backgroundColor = UIColor.black.withAlphaComponent(0.3)
        cursor.layer.shadowColor = UIColor.black.cgColor
        cursor.layer.shadowOpacity = 0.42
        cursor.layer.shadowRadius = 5
        cursor.layer.shadowOffset = .zero
        let dot = UIView(frame: CGRect(x: 8, y: 8, width: 4, height: 4))
        dot.layer.cornerRadius = 2
        dot.backgroundColor = .white
        dot.autoresizingMask = [.flexibleLeftMargin, .flexibleRightMargin, .flexibleTopMargin, .flexibleBottomMargin]
        cursor.addSubview(dot)
        addSubview(cursor)
    }

    required init?(coder: NSCoder) { nil }

    deinit {
        if let keyboardHideObserver {
            NotificationCenter.default.removeObserver(keyboardHideObserver)
        }
        if let resignActiveObserver {
            NotificationCenter.default.removeObserver(resignActiveObserver)
        }
        if let mouseConnectObserver {
            NotificationCenter.default.removeObserver(mouseConnectObserver)
        }
        if let mouseDisconnectObserver {
            NotificationCenter.default.removeObserver(mouseDisconnectObserver)
        }
    }

    func releaseHeldInput() {
        releasePointerLock()
        gestures.reset()
        surface.resetMouseInput()
        keyboardForwarder.releaseAll()
        if desktop?.session.inputReady == true {
            desktop?.session.sendRelease()
        }
    }

    func update(external: Bool) {
        guard let desktop else { return }
        self.external = external
        if external, gestures.mode != .trackpad {
            touchModeBeforeExternal = gestures.mode
            gestures.reset()
            gestures.mode = .trackpad
        } else if !external, let restore = touchModeBeforeExternal {
            touchModeBeforeExternal = nil
            if UserDefaults.standard.string(forKey: "touchMode") == restore.rawValue {
                gestures.reset()
                gestures.mode = restore
            }
        }
        let session = desktop.session
        let hasVideo = desktop.hasVideo
        surface.isUserInteractionEnabled = session.inputReady
        if !session.inputReady {
            releasePointerLock()
            gestures.reset()
            surface.resetMouseInput()
            keyboardForwarder.releaseAll()
            setKeyboardVisible(false)
        }
        if session.inputReady, !inputWasReady, !keyboardInput.isFirstResponder {
            keyboardInput.becomeFirstResponder()
        }
        inputWasReady = session.inputReady
        if external, gestures.zoom != Zoom() {
            gestures.zoom = Zoom()
            gestures.onZoom?(Zoom())
        }
        video.isHidden = external || !hasVideo
        video.show(pixels: hasVideo && !external && session.transport == .udp ? session.pixelMailbox : nil)
        placeCursor()
        publishViewportSize()
    }

    override var canBecomeFirstResponder: Bool { true }

    func restoreInputFocus() {
        guard desktop?.session.inputReady == true, !keyboardInput.isFirstResponder else { return }
        keyboardInput.becomeFirstResponder()
    }

    func setKeyboardVisible(_ visible: Bool) {
        keyboardInput.wantsSoftwareKeyboard = visible
        if visible {
            guard desktop?.session.inputReady == true else { return }
            if !keyboardInput.isFirstResponder { keyboardInput.becomeFirstResponder() }
            keyboardInput.reloadInputViews()
            if keyboardInput.isFirstResponder { onKeyboardVisible?(true) }
        } else {
            keyboardInput.reloadInputViews()
            keyboardForwarder.releaseAll()
            onKeyboardVisible?(false)
        }
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        forwardKeyPresses(presses, with: event, phase: .began)
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        forwardKeyPresses(presses, with: event, phase: .ended)
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        forwardKeyPresses(presses, with: event, phase: .cancelled)
    }

    private enum KeyPressPhase { case began, ended, cancelled }

    private func forwardSuperPresses(_ remaining: Set<UIPress>, with event: UIPressesEvent?, phase: KeyPressPhase) {
        switch phase {
        case .began: super.pressesBegan(remaining, with: event)
        case .ended: super.pressesEnded(remaining, with: event)
        case .cancelled: super.pressesCancelled(remaining, with: event)
        }
    }

    private func forwardKeyPresses(_ presses: Set<UIPress>, with event: UIPressesEvent?, phase: KeyPressPhase) {
        guard desktop?.session.inputReady == true else {
            forwardSuperPresses(presses, with: event, phase: phase)
            return
        }
        var remaining: Set<UIPress>?
        let down = phase == .began
        for press in presses {
            guard let key = press.key, keyboardForwarder.press(key, down: down) else {
                if remaining == nil { remaining = [] }
                remaining?.insert(press)
                continue
            }
        }
        guard let remaining, !remaining.isEmpty else { return }
        forwardSuperPresses(remaining, with: event, phase: phase)
    }

    /// The letterboxed video rect in surface coordinates, including zoom.
    private func inputGeometry() -> CGRect? {
        let area = external ? surface.bounds : video.convert(video.inputArea, to: surface)
        return area.isEmpty ? nil : area
    }

    private func setCursorContact(_ contacting: Bool) {
        UIView.animate(withDuration: 0.16, delay: 0, options: [.beginFromCurrentState, .curveEaseOut]) {
            self.cursor.transform = contacting ? CGAffineTransform(scaleX: 0.78, y: 0.78) : .identity
            self.cursor.backgroundColor = contacting
                ? UIColor.white.withAlphaComponent(0.22)
                : UIColor.black.withAlphaComponent(0.3)
        }
    }

    private func placeCursor() {
        let hidden = mouseMode == .game || mouseActive || gestures.mode != .trackpad || external
            || desktop?.hasVideo != true || desktop?.session.inputReady != true
        if cursor.isHidden != hidden { cursor.isHidden = hidden }
        guard !hidden, let area = inputGeometry() else { return }
        cursor.center = surface.convert(CGPoint(x: area.minX + gestures.cursor.x * area.width,
                                                y: area.minY + gestures.cursor.y * area.height), to: self)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        gestures.clampZoom()
        placeCursor()
        publishViewportSize()
    }

    private func publishViewportSize() {
        guard let desktop else { return }
        // Zooming and external output can expose detail outside the nominal
        // letterboxed viewport, so they must not ask the host to downscale.
        guard !external, gestures.zoom.scale <= 1.01 else {
            desktop.session.setViewportSize(width: nil, height: nil)
            return
        }
        // Send the whole view, not the letterboxed picture. The picture's shape
        // comes from the last decoded frame, which the host already rounded, so
        // a request based on it changes the next frame and never settles.
        let area = video.bounds
        guard !area.isEmpty else {
            desktop.session.setViewportSize(width: nil, height: nil)
            return
        }
        let scale = window?.windowScene?.screen.scale ?? traitCollection.displayScale
        let pixels = Session.viewportPixels(area.size, scale: scale)
        desktop.session.setViewportSize(width: pixels.width, height: pixels.height)
    }
}

/// Raw multi-touch feed for `TouchGestures`; UIKit recognizers would delay
/// or swallow the taps and holds the trackpad needs.
final class TouchSurface: UIView, UIPointerInteractionDelegate {
    var gestures: TouchGestures?
    var mouseGeometry: (() -> CGRect?)?
    var sendMouse: ((PointerEvent) -> Void)?
    var onTouchInput: (() -> Void)?
    var pointerLocked = false
    private var mouseButtonMask = 0
    private var mousePosition: CGPoint?
    private var lastContinuousScrollTranslation = CGPoint.zero
    private var lastDiscreteScrollTranslation = CGPoint.zero

    init() {
        super.init(frame: .zero)
        isMultipleTouchEnabled = true
        addInteraction(UIPointerInteraction(delegate: self))
        addMouseWheelRecognizer(mask: .continuous, action: #selector(mouseWheelMovedContinuous(_:)))
        addMouseWheelRecognizer(mask: .discrete, action: #selector(mouseWheelMovedDiscrete(_:)))
    }

    required init?(coder: NSCoder) { nil }

    private func sample(_ touch: UITouch) -> TouchSample {
        let point = touch.location(in: self)
        return TouchSample(id: ObjectIdentifier(touch).hashValue, x: point.x, y: point.y, t: touch.timestamp * 1000)
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        if handleMouseButtonEvent(down: true, touches: touches, event: event) { return }
        onTouchInput?()
        let showRipple = gestures?.mode == .direct && gestures?.relativeMode != true
        for touch in touches {
            gestures?.down(sample(touch))
        }
        if showRipple {
            for touch in touches {
                ripple(at: touch.location(in: self))
            }
        }
    }

    private func ripple(at point: CGPoint) {
        let size: CGFloat = 24
        let view = UIView(frame: CGRect(x: point.x - size / 2, y: point.y - size / 2, width: size, height: size))
        view.isUserInteractionEnabled = false
        view.layer.cornerRadius = size / 2
        view.layer.borderWidth = 1.5
        view.layer.borderColor = UIColor.white.withAlphaComponent(0.32).cgColor
        view.backgroundColor = UIColor.white.withAlphaComponent(0.08)
        addSubview(view)
        UIView.animate(withDuration: 0.28, delay: 0, options: [.curveEaseOut]) {
            view.transform = CGAffineTransform(scaleX: 1.75, y: 1.75)
            view.alpha = 0
        } completion: { _ in
            view.removeFromSuperview()
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        if let mouse = touches.first(where: { $0.type == .indirectPointer }) {
            guard !pointerLocked else { return }
            updateMousePosition(mouse.location(in: self))
            return
        }
        for touch in touches {
            gestures?.move(sample(touch))
        }
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        if handleMouseButtonEvent(down: false, touches: touches, event: event) { return }
        for touch in touches {
            gestures?.up(sample(touch))
        }
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        resetMouseInput()
        gestures?.cancel()
    }

    private func normalizedMousePoint(_ point: CGPoint) -> CGPoint? {
        guard let area = mouseGeometry?() else { return nil }
        return MouseInput.normalizedPoint(point, in: area)
    }

    @discardableResult
    func updateMousePosition(_ point: CGPoint, in area: CGRect? = nil) -> Bool {
        guard let area = area ?? mouseGeometry?() else { return false }
        let normalized = MouseInput.normalizedPoint(point, in: area)
        guard normalized != mousePosition else { return true }
        mousePosition = normalized
        emitMouse("move")
        return true
    }

    private func emitMouse(_ action: String, button: Int = 0, deltaX: Double = 0, deltaY: Double = 0) {
        guard let mousePosition else { return }
        sendMouse?(PointerEvent(action: action, x: Double(mousePosition.x), y: Double(mousePosition.y),
                                button: button, deltaX: deltaX, deltaY: deltaY))
    }

    private func handleMouseButtonEvent(down: Bool, touches: Set<UITouch>, event: UIEvent?) -> Bool {
        guard let event, let mouse = touches.first(where: { $0.type == .indirectPointer }) else { return false }
        guard !pointerLocked else { return true }
        handleMouseButton(down: down, eventMask: event.buttonMask.rawValue, at: mouse.location(in: self))
        return true
    }

    func handleMouseButton(down: Bool, eventMask: Int, at point: CGPoint) {
        if let normalized = normalizedMousePoint(point) {
            mousePosition = normalized
        }
        let previousMask = mouseButtonMask
        let nextMask = MouseInput.normalizedButtonMask(eventMask: eventMask, releasing: !down, previous: previousMask)
        mouseButtonMask = nextMask
        MouseInput.forEachTransition(from: previousMask, to: nextMask) { transition in
            emitMouse(transition.down ? "down" : "up", button: transition.button)
        }
    }

    func resetMouseInput() {
        let previousMask = mouseButtonMask
        mouseButtonMask = 0
        MouseInput.forEachTransition(from: previousMask, to: 0) { transition in
            emitMouse("up", button: transition.button)
        }
        mousePosition = nil
        lastContinuousScrollTranslation = .zero
        lastDiscreteScrollTranslation = .zero
    }

    private func addMouseWheelRecognizer(mask: UIScrollTypeMask, action: Selector) {
        let recognizer = UIPanGestureRecognizer(target: self, action: action)
        // Scroll events must not claim raw finger touches or held-button mouse drags.
        recognizer.allowedTouchTypes = []
        recognizer.allowedScrollTypesMask = mask
        addGestureRecognizer(recognizer)
    }

    private func sendMouseWheel(deltaX: Double, deltaY: Double, gesture: UIPanGestureRecognizer) {
        guard !pointerLocked else { return }
        guard deltaX != 0 || deltaY != 0 else { return }
        if let normalized = normalizedMousePoint(gesture.location(in: self)) {
            mousePosition = normalized
        }
        emitMouse("wheel", deltaX: deltaX, deltaY: deltaY)
    }

    @objc private func mouseWheelMovedContinuous(_ gesture: UIPanGestureRecognizer) {
        switch gesture.state {
        case .began, .changed:
            break
        default:
            lastContinuousScrollTranslation = .zero
            return
        }
        let current = gesture.translation(in: self)
        let delta = CGPoint(x: current.x - lastContinuousScrollTranslation.x,
                            y: current.y - lastContinuousScrollTranslation.y)
        lastContinuousScrollTranslation = current
        guard delta.x != 0 || delta.y != 0 else { return }
        sendMouseWheel(deltaX: MouseInput.continuousScrollPixels(delta: delta.x, dimension: bounds.width),
                       deltaY: MouseInput.continuousScrollPixels(delta: delta.y, dimension: bounds.height),
                       gesture: gesture)
    }

    @objc private func mouseWheelMovedDiscrete(_ gesture: UIPanGestureRecognizer) {
        switch gesture.state {
        case .began, .changed:
            break
        default:
            lastDiscreteScrollTranslation = .zero
            return
        }
        let current = gesture.translation(in: self)
        let delta = CGPoint(x: current.x - lastDiscreteScrollTranslation.x,
                            y: current.y - lastDiscreteScrollTranslation.y)
        lastDiscreteScrollTranslation = current
        guard delta.x != 0 || delta.y != 0 else { return }
        sendMouseWheel(deltaX: MouseInput.discreteScrollPixels(delta: delta.x),
                       deltaY: MouseInput.discreteScrollPixels(delta: delta.y),
                       gesture: gesture)
    }

    func pointerInteraction(_ interaction: UIPointerInteraction,
                            regionFor request: UIPointerRegionRequest,
                            defaultRegion: UIPointerRegion) -> UIPointerRegion? {
        guard !pointerLocked, let area = mouseGeometry?() else { return nil }
        if mouseButtonMask == 0 {
            updateMousePosition(request.location, in: area)
        }
        return UIPointerRegion(rect: area)
    }

    // Keep the system pointer visible. Moonlight can hide it because GameStream
    // hosts render the remote cursor into the video; nanoctl does not yet do so
    // consistently across capture backends.
}
