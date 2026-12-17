import UIKit

/// Browser-compatible key identity for the compact input wire. Printable keys
/// travel as their shifted character when one is available because host Unicode
/// injection does not necessarily combine with a separately pressed Shift key.
/// Key-up remains stable through `pressed` even if Shift is released first.
struct RemoteKey: Equatable {
    let code: String
    let value: String
    let named: UInt8?

    init(code: String, value: String, named: UInt8? = nil) {
        self.code = code
        self.value = value
        self.named = named
    }

    init?(_ key: UIKey) {
        self.init(keyCode: key.keyCode, characters: key.characters,
                  charactersIgnoringModifiers: key.charactersIgnoringModifiers)
    }

    init?(keyCode: UIKeyboardHIDUsage, characters: String, charactersIgnoringModifiers: String) {
        if let named = Self.namedKeys[keyCode] {
            self.init(code: named.code, value: named.value, named: named.id)
            return
        }
        if let extended = Self.extendedKeys[keyCode] {
            self.init(code: extended.code, value: extended.value)
            return
        }
        let character: String?
        if Self.isPrintableSingleChar(characters) {
            character = characters
        } else if Self.isPrintableSingleChar(charactersIgnoringModifiers) {
            character = charactersIgnoringModifiers
        } else {
            character = nil
        }
        guard let character else { return nil }
        self.init(code: Self.physicalCodes[keyCode] ?? "", value: character)
    }

    private static func isPrintableSingleChar(_ candidate: String) -> Bool {
        candidate.count == 1
            && candidate.unicodeScalars.first.map { !CharacterSet.controlCharacters.contains($0) } == true
    }

    private static let namedKeys: [UIKeyboardHIDUsage: (code: String, value: String, id: UInt8)] = [
        .keyboardDeleteOrBackspace: ("Backspace", "Backspace", 1),
        .keyboardDeleteForward: ("Delete", "Delete", 2),
        .keyboardReturnOrEnter: ("Enter", "Enter", 3),
        .keyboardEscape: ("Escape", "Escape", 4),
        .keyboardTab: ("Tab", "Tab", 5),
        .keyboardSpacebar: ("Space", " ", 6),
        .keyboardUpArrow: ("ArrowUp", "ArrowUp", 7),
        .keyboardDownArrow: ("ArrowDown", "ArrowDown", 8),
        .keyboardLeftArrow: ("ArrowLeft", "ArrowLeft", 9),
        .keyboardRightArrow: ("ArrowRight", "ArrowRight", 10),
        .keyboardHome: ("Home", "Home", 11),
        .keyboardEnd: ("End", "End", 12),
        .keyboardPageUp: ("PageUp", "PageUp", 13),
        .keyboardPageDown: ("PageDown", "PageDown", 14),
        .keyboardF1: ("F1", "F1", 15),
        .keyboardF2: ("F2", "F2", 16),
        .keyboardF3: ("F3", "F3", 17),
        .keyboardF4: ("F4", "F4", 18),
        .keyboardF5: ("F5", "F5", 19),
        .keyboardF6: ("F6", "F6", 20),
        .keyboardF7: ("F7", "F7", 21),
        .keyboardF8: ("F8", "F8", 22),
        .keyboardF9: ("F9", "F9", 23),
        .keyboardF10: ("F10", "F10", 24),
        .keyboardF11: ("F11", "F11", 25),
        .keyboardF12: ("F12", "F12", 26),
        .keyboardCapsLock: ("CapsLock", "CapsLock", 27),
        .keyboardPrintScreen: ("PrintScreen", "PrintScreen", 28),
        .keyboardInsert: ("Insert", "Insert", 29),
        .keyboardLeftShift: ("ShiftLeft", "Shift", 30),
        .keyboardLeftControl: ("ControlLeft", "Control", 31),
        .keyboardLeftAlt: ("AltLeft", "Alt", 32),
        .keyboardLeftGUI: ("MetaLeft", "Meta", 33),
    ]

    private static let extendedKeys: [UIKeyboardHIDUsage: (code: String, value: String)] = [
        .keypadEnter: ("NumpadEnter", "Enter"),
        .keypadNumLock: ("NumLock", "NumLock"),
        .keyboardRightShift: ("ShiftRight", "Shift"),
        .keyboardRightControl: ("ControlRight", "Control"),
        .keyboardRightAlt: ("AltRight", "Alt"),
        .keyboardRightGUI: ("MetaRight", "Meta"),
    ]

    private static let physicalCodes: [UIKeyboardHIDUsage: String] = [
        .keyboardA: "KeyA", .keyboardB: "KeyB", .keyboardC: "KeyC", .keyboardD: "KeyD",
        .keyboardE: "KeyE", .keyboardF: "KeyF", .keyboardG: "KeyG", .keyboardH: "KeyH",
        .keyboardI: "KeyI", .keyboardJ: "KeyJ", .keyboardK: "KeyK", .keyboardL: "KeyL",
        .keyboardM: "KeyM", .keyboardN: "KeyN", .keyboardO: "KeyO", .keyboardP: "KeyP",
        .keyboardQ: "KeyQ", .keyboardR: "KeyR", .keyboardS: "KeyS", .keyboardT: "KeyT",
        .keyboardU: "KeyU", .keyboardV: "KeyV", .keyboardW: "KeyW", .keyboardX: "KeyX",
        .keyboardY: "KeyY", .keyboardZ: "KeyZ",
        .keyboard0: "Digit0", .keyboard1: "Digit1", .keyboard2: "Digit2", .keyboard3: "Digit3",
        .keyboard4: "Digit4", .keyboard5: "Digit5", .keyboard6: "Digit6", .keyboard7: "Digit7",
        .keyboard8: "Digit8", .keyboard9: "Digit9",
        .keyboardHyphen: "Minus", .keyboardEqualSign: "Equal",
        .keyboardOpenBracket: "BracketLeft", .keyboardCloseBracket: "BracketRight",
        .keyboardBackslash: "Backslash", .keyboardNonUSPound: "Backslash",
        .keyboardSemicolon: "Semicolon",
        .keyboardQuote: "Quote", .keyboardGraveAccentAndTilde: "Backquote",
        .keyboardComma: "Comma", .keyboardPeriod: "Period", .keyboardSlash: "Slash",
        .keyboardNonUSBackslash: "IntlBackslash",
        .keypad0: "Numpad0", .keypad1: "Numpad1", .keypad2: "Numpad2", .keypad3: "Numpad3",
        .keypad4: "Numpad4", .keypad5: "Numpad5", .keypad6: "Numpad6", .keypad7: "Numpad7",
        .keypad8: "Numpad8", .keypad9: "Numpad9",
        .keypadPeriod: "NumpadDecimal", .keypadPlus: "NumpadAdd",
        .keypadHyphen: "NumpadSubtract", .keypadAsterisk: "NumpadMultiply",
        .keypadSlash: "NumpadDivide",
    ]

    static func special(_ name: String) -> RemoteKey? {
        namedKeys.first { $0.value.value == name || $0.value.code == name }.map {
            RemoteKey(code: $0.value.code, value: $0.value.value, named: $0.value.id)
        }
    }

    func binary(down: Bool, repeating: Bool) -> Data? {
        let flags = (down ? 0 : 1) | (repeating ? 2 : 0)
        if let named {
            var buf: (UInt8, UInt8, UInt8) = (5, UInt8(flags | 4), named)
            return withUnsafeBytes(of: &buf) { Data($0) }
        }
        let valueUtf8 = value.utf8
        let valueLen = valueUtf8.count
        guard valueLen > 0, valueLen <= 32 else { return nil }
        if !code.isEmpty {
            let codeUtf8 = code.utf8
            let codeLen = codeUtf8.count
            guard codeLen <= 32 else { return nil }
            var data = Data(capacity: 4 + codeLen + valueLen)
            data.append(13)
            data.append(UInt8(flags))
            data.append(UInt8(codeLen))
            data.append(UInt8(valueLen))
            data.append(contentsOf: codeUtf8)
            data.append(contentsOf: valueUtf8)
            return data
        }
        var data = Data(capacity: 2 + valueLen)
        data.append(5)
        data.append(UInt8(flags))
        data.append(contentsOf: valueUtf8)
        return data
    }
}

/// Owns keyboard press state and the sticky modifier keys shown above the
/// software keyboard. All sends stay on the reliable ordered control channel.
@MainActor
final class KeyboardForwarder {
    private let sendKey: (_ down: Bool, _ key: RemoteKey, _ repeating: Bool) -> Bool
    private let sendText: (_ text: String) -> Bool
    private var pressed: [UIKeyboardHIDUsage: RemoteKey] = [:]
    private var repeatSentAt: [UIKeyboardHIDUsage: TimeInterval] = [:]
    private var sticky: [RemoteKey] = []

    init(sendKey: @escaping (_ down: Bool, _ key: RemoteKey, _ repeating: Bool) -> Bool,
         sendText: @escaping (_ text: String) -> Bool) {
        self.sendKey = sendKey
        self.sendText = sendText
    }

    var stickyActive: Bool { !sticky.isEmpty }

    func isSticky(_ key: RemoteKey) -> Bool { sticky.contains(key) }

    @discardableResult
    func press(_ key: UIKey, down: Bool) -> Bool {
        let keyCode = key.keyCode
        if down {
            if let held = pressed[keyCode] {
                // The host synthesizes typematic input locally. Repeat
                // datagrams only prove that the viewer is still holding the
                // key, so throttle them like the web viewer. Reuse the initial
                // key identity even if modifiers changed while the key stayed down.
                let now = Date.timeIntervalSinceReferenceDate
                if now - (repeatSentAt[keyCode] ?? 0) < 1.0 { return true }
                repeatSentAt[keyCode] = now
                return sendKey(true, held, true)
            }
            guard let remote = RemoteKey(key) else { return false }
            pressed[keyCode] = remote
            return sendKey(true, remote, false)
        }
        if !repeatSentAt.isEmpty {
            repeatSentAt.removeValue(forKey: keyCode)
        }
        guard let release = pressed.removeValue(forKey: keyCode) ?? RemoteKey(key) else {
            return false
        }
        return sendKey(false, release, false)
    }

    @discardableResult
    func tap(_ key: RemoteKey) -> Bool {
        let sent = sendKey(true, key, false) && sendKey(false, key, false)
        releaseSticky()
        return sent
    }

    @discardableResult
    func toggleSticky(_ key: RemoteKey) -> Bool {
        if let index = sticky.firstIndex(of: key) {
            sticky.remove(at: index)
            return sendKey(false, key, false)
        }
        sticky.append(key)
        return sendKey(true, key, false)
    }

    @discardableResult
    func insertText(_ text: String) -> Bool {
        guard !text.isEmpty else { return true }
        var sent = true
        var textToSend = text
        if stickyActive, let first = text.first {
            let onlyShift = sticky.allSatisfy { $0.value == "Shift" }
            if onlyShift {
                // Unicode text insertion preserves case even on hosts whose
                // keycode injection does not combine Shift with a printable key.
                textToSend = String(first).uppercased() + text.dropFirst()
            } else {
                let shifted = sticky.contains { $0.value == "Shift" }
                let key = RemoteKey(code: "", value: shifted ? String(first).uppercased() : String(first))
                sent = sendKey(true, key, false) && sendKey(false, key, false)
                textToSend = String(text.dropFirst())
            }
        }
        if !textToSend.isEmpty { sent = sendText(textToSend) && sent }
        releaseSticky()
        return sent
    }

    func releaseSticky() {
        let keys = sticky
        sticky.removeAll()
        for key in keys { _ = sendKey(false, key, false) }
    }

    func releaseAll() {
        releaseSticky()
        for key in pressed.values { _ = sendKey(false, key, false) }
        pressed.removeAll()
        repeatSentAt.removeAll()
    }
}

/// Invisible UIKeyInput sink. It exists only to summon the software keyboard;
/// committed text is forwarded remotely instead of accumulating locally.
@MainActor
final class KeyboardInputView: UIView, UIKeyInput {
    let forwarder: KeyboardForwarder
    private let accessory: KeyboardAccessoryView
    private let emptyInputView = UIView(frame: .zero)

    var keyboardType: UIKeyboardType = .default
    var returnKeyType: UIReturnKeyType = .default
    var autocorrectionType: UITextAutocorrectionType = .no
    var autocapitalizationType: UITextAutocapitalizationType = .none
    var spellCheckingType: UITextSpellCheckingType = .no
    var smartQuotesType: UITextSmartQuotesType = .no
    var smartDashesType: UITextSmartDashesType = .no
    var smartInsertDeleteType: UITextSmartInsertDeleteType = .no

    var hasText: Bool { true }
    var wantsSoftwareKeyboard = false
    override var canBecomeFirstResponder: Bool { true }
    override var inputView: UIView? { wantsSoftwareKeyboard ? nil : emptyInputView }
    override var inputAccessoryView: UIView? { wantsSoftwareKeyboard ? accessory : nil }

    init(forwarder: KeyboardForwarder) {
        self.forwarder = forwarder
        accessory = KeyboardAccessoryView(forwarder: forwarder)
        super.init(frame: CGRect(x: 0, y: 0, width: 1, height: 1))
        alpha = 0.01
        isUserInteractionEnabled = false
    }

    required init?(coder: NSCoder) { nil }

    func insertText(_ text: String) {
        if text == "\n" || text == "\r" {
            if let enter = RemoteKey.special("Enter") { _ = forwarder.tap(enter) }
        } else {
            _ = forwarder.insertText(text)
        }
        accessory.refresh()
    }

    func deleteBackward() {
        if let backspace = RemoteKey.special("Backspace") { _ = forwarder.tap(backspace) }
        accessory.refresh()
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        forward(presses, event: event, phase: .began)
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        forward(presses, event: event, phase: .ended)
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        forward(presses, event: event, phase: .cancelled)
    }

    private enum PressPhase { case began, ended, cancelled }

    private func forward(_ presses: Set<UIPress>, event: UIPressesEvent?, phase: PressPhase) {
        var remaining: Set<UIPress>?
        let down = phase == .began
        for press in presses {
            guard let key = press.key, forwarder.press(key, down: down) else {
                if remaining == nil { remaining = [] }
                remaining?.insert(press)
                continue
            }
        }
        guard let remaining, !remaining.isEmpty else { return }
        switch phase {
        case .began: super.pressesBegan(remaining, with: event)
        case .ended: super.pressesEnded(remaining, with: event)
        case .cancelled: super.pressesCancelled(remaining, with: event)
        }
    }
}

private final class KeyboardAccessoryView: UIView {
    private struct Item {
        let title: String
        let key: RemoteKey
        let modifier: Bool
    }

    private let forwarder: KeyboardForwarder
    private var buttons: [ObjectIdentifier: RemoteKey] = [:]
    private var modifierButtons: [ObjectIdentifier: UIButton] = [:]
    private let scroll = UIScrollView()
    private let stack = UIStackView()

    init(forwarder: KeyboardForwarder) {
        self.forwarder = forwarder
        super.init(frame: CGRect(x: 0, y: 0, width: UIScreen.main.bounds.width, height: 50))
        autoresizingMask = [.flexibleWidth, .flexibleHeight]
        backgroundColor = UIColor.black.withAlphaComponent(0.78)
        let separator = UIView(frame: CGRect(x: 0, y: 0, width: bounds.width, height: 1 / UIScreen.main.scale))
        separator.backgroundColor = UIColor.white.withAlphaComponent(0.09)
        separator.autoresizingMask = [.flexibleWidth]
        addSubview(separator)
        scroll.showsHorizontalScrollIndicator = false
        stack.axis = .horizontal
        stack.spacing = 8
        stack.alignment = .center
        stack.layoutMargins = UIEdgeInsets(top: 6, left: 10, bottom: 6, right: 10)
        stack.isLayoutMarginsRelativeArrangement = true
        scroll.addSubview(stack)
        addSubview(scroll)
        scroll.translatesAutoresizingMaskIntoConstraints = false
        stack.translatesAutoresizingMaskIntoConstraints = false
        NSLayoutConstraint.activate([
            scroll.leadingAnchor.constraint(equalTo: leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: trailingAnchor),
            scroll.topAnchor.constraint(equalTo: topAnchor),
            scroll.bottomAnchor.constraint(equalTo: bottomAnchor),
            stack.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor),
            stack.topAnchor.constraint(equalTo: scroll.contentLayoutGuide.topAnchor),
            stack.bottomAnchor.constraint(equalTo: scroll.contentLayoutGuide.bottomAnchor),
            stack.heightAnchor.constraint(equalTo: scroll.frameLayoutGuide.heightAnchor),
        ])
        for item in Self.items { addButton(item) }
    }

    required init?(coder: NSCoder) { nil }

    override var intrinsicContentSize: CGSize { CGSize(width: UIView.noIntrinsicMetric, height: 50) }

    private static var items: [Item] {
        func key(_ name: String) -> RemoteKey? { RemoteKey.special(name) }
        return [
            ("Esc", key("Escape"), false),
            ("Tab", key("Tab"), false),
            ("Shift", key("Shift"), true),
            ("Ctrl", key("Control"), true),
            ("Alt", key("Alt"), true),
            ("Win", key("Meta"), true),
            ("←", key("ArrowLeft"), false),
            ("↑", key("ArrowUp"), false),
            ("↓", key("ArrowDown"), false),
            ("→", key("ArrowRight"), false),
            ("Home", key("Home"), false),
            ("End", key("End"), false),
            ("PgUp", key("PageUp"), false),
            ("PgDn", key("PageDown"), false),
            ("Del", key("Delete"), false),
        ].compactMap { item in
            item.1.map { Item(title: item.0, key: $0, modifier: item.2) }
        }
    }

    private func addButton(_ item: Item) {
        var configuration = UIButton.Configuration.plain()
        var attributes = AttributeContainer()
        attributes.font = UIFont.systemFont(ofSize: 13, weight: .semibold)
        configuration.attributedTitle = AttributedString(item.title, attributes: attributes)
        configuration.baseForegroundColor = .white
        configuration.background.backgroundColor = UIColor.white.withAlphaComponent(0.12)
        configuration.background.strokeColor = UIColor.white.withAlphaComponent(0.08)
        configuration.background.strokeWidth = 1
        configuration.background.cornerRadius = 15
        configuration.contentInsets = NSDirectionalEdgeInsets(top: 7, leading: 12, bottom: 7, trailing: 12)
        let button = UIButton(configuration: configuration)
        button.addTarget(self, action: #selector(tapped(_:)), for: .touchUpInside)
        button.tag = item.modifier ? 1 : 0
        buttons[ObjectIdentifier(button)] = item.key
        if item.modifier { modifierButtons[ObjectIdentifier(button)] = button }
        stack.addArrangedSubview(button)
    }

    @objc private func tapped(_ button: UIButton) {
        guard let key = buttons[ObjectIdentifier(button)] else { return }
        NanoHaptics.selection()
        if button.tag == 1 { _ = forwarder.toggleSticky(key) }
        else { _ = forwarder.tap(key) }
        refresh()
    }

    func refresh() {
        for (id, button) in modifierButtons {
            guard let key = buttons[id] else { continue }
            button.configuration?.background.backgroundColor = forwarder.isSticky(key)
                ? UIColor(red: 0.34, green: 0.68, blue: 1.0, alpha: 0.86)
                : UIColor.white.withAlphaComponent(0.12)
        }
    }
}
