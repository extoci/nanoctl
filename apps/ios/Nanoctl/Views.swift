import AVKit
import SwiftUI

struct RootView: View {
    let desktop: Desktop

    var body: some View {
        let model = desktop.model
        ZStack {
            if model.active {
                SessionView(desktop: desktop)
                    .transition(.opacity.combined(with: .scale(scale: 0.985)))
            } else {
                ConnectView(desktop: desktop)
                    .transition(.opacity.combined(with: .scale(scale: 1.015)))
            }
        }
        .overlay(alignment: .bottom) {
            if let toast = model.toast {
                NanoToast(toast: toast)
                    .padding(24)
                    .transition(.move(edge: .bottom).combined(with: .opacity).combined(with: .scale(scale: 0.94)))
                    .allowsHitTesting(false)
            }
        }
        .animation(.smooth, value: model.active)
        .animation(.smooth, value: model.toast)
        .preferredColorScheme(.dark)
    }
}

// MARK: - Connect

struct ConnectView: View {
    static func label(_ host: String) -> String {
        guard let url = URL(string: host), let name = url.host() else { return host }
        return url.port.map { "\(name):\($0)" } ?? name
    }

    private static func dedupeKey(_ host: String) -> String {
        host.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "/"))
    }

    let desktop: Desktop
    @State private var address = UserDefaults.standard.string(forKey: "host") ?? ""
    @State private var showLogs = false
    @FocusState private var focused: Bool

    var body: some View {
        let model = desktop.model
        let discoveredURLs = Set(model.discoveredHosts.map { Self.dedupeKey($0.url) })
        let visibleRecents = model.recents.filter { !discoveredURLs.contains(Self.dedupeKey($0)) }
        ZStack {
            ConnectBackdrop()
            ScrollView {
                VStack(spacing: 24) {
                    Text("nanoctl")
                        .font(.system(size: 36, weight: .bold, design: .rounded))
                        .tracking(-0.8)
                        .padding(.top, 84)

                    VStack(spacing: 12) {
                        HStack(spacing: 8) {
                            TextField("host.tailnet.ts.net", text: $address)
                                .textContentType(.URL)
                                .keyboardType(.URL)
                                .textInputAutocapitalization(.never)
                                .autocorrectionDisabled()
                                .submitLabel(.go)
                                .focused($focused)
                                .onSubmit(connect)
                            if focused, !address.isEmpty {
                                Button {
                                    address = ""
                                    NanoHaptics.selection()
                                } label: {
                                    Image(systemName: "xmark.circle.fill")
                                        .font(.system(size: 17, weight: .medium))
                                        .foregroundStyle(.tertiary)
                                        .frame(width: 30, height: 30)
                                        .contentShape(Circle())
                                }
                                .buttonStyle(NanoPressButtonStyle(scale: 0.9))
                                .accessibilityLabel("Clear host address")
                            }
                        }
                        .padding(.horizontal, 18)
                        .frame(minHeight: 56)
                        .glass(in: Capsule())

                        Button(action: connect) {
                            Text("Connect")
                                .font(.headline)
                                .frame(maxWidth: .infinity)
                                .frame(minHeight: 40)
                        }
                        .glassButton(prominent: true)
                        .controlSize(.large)
                        .tint(NanoTheme.accent)
                        .disabled(address.trimmingCharacters(in: .whitespaces).isEmpty)
                        .opacity(address.trimmingCharacters(in: .whitespaces).isEmpty ? 0.55 : 1)
                    }
                    .frame(maxWidth: 420)

                    if model.discoveringHosts || !model.discoveredHosts.isEmpty || model.discoveryNotice != nil {
                        VStack(alignment: .leading, spacing: 10) {
                            HStack {
                                NanoSectionHeader("On your tailnet")
                                Spacer()
                                if model.discoveringHosts {
                                    ProgressView()
                                        .controlSize(.small)
                                        .padding(.trailing, 10)
                                } else {
                                    Button {
                                        focused = false
                                        NanoHaptics.selection()
                                        desktop.refreshHosts(extraSeed: address)
                                    } label: {
                                        Text("Refresh")
                                            .font(.caption.weight(.medium))
                                            .frame(minWidth: 44, minHeight: 44, alignment: .trailing)
                                            .contentShape(Rectangle())
                                    }
                                    .foregroundStyle(.secondary)
                                    .buttonStyle(NanoPressButtonStyle(scale: 0.96))
                                    .padding(.trailing, 10)
                                }
                            }
                            if let notice = model.discoveryNotice {
                                Text(notice)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    .padding(.horizontal, 10)
                            }
                            if !model.discoveredHosts.isEmpty {
                                VStack(spacing: 0) {
                                    ForEach(model.discoveredHosts) { host in
                                        Button {
                                            address = host.url
                                            connect()
                                        } label: {
                                            HStack {
                                                VStack(alignment: .leading, spacing: 3) {
                                                    Text(host.displayName)
                                                        .font(.subheadline.weight(.semibold))
                                                        .lineLimit(1)
                                                    Text(host.endpointLabel)
                                                        .font(.caption)
                                                        .foregroundStyle(.secondary)
                                                        .lineLimit(1)
                                                }
                                                Spacer(minLength: 8)
                                                if !host.online {
                                                    Text("Offline")
                                                        .font(.caption2.weight(.medium))
                                                        .foregroundStyle(.tertiary)
                                                }
                                            }
                                            .padding(.horizontal, 14)
                                            .frame(minHeight: 56)
                                            .contentShape(Rectangle())
                                        }
                                        .buttonStyle(NanoPressButtonStyle(scale: 0.985))
                                        .disabled(!host.online)
                                        .opacity(host.online ? 1 : 0.5)
                                        .accessibilityLabel("\(host.displayName), \(host.endpointLabel), \(host.online ? "online" : "offline")")
                                        if host.id != model.discoveredHosts.last?.id {
                                            Divider()
                                                .overlay(.white.opacity(0.06))
                                                .padding(.leading, 14)
                                        }
                                    }
                                }
                                .glass(in: RoundedRectangle(cornerRadius: 22, style: .continuous), interactive: false)
                            }
                        }
                        .frame(maxWidth: 420)
                    }

                    if !visibleRecents.isEmpty {
                        VStack(alignment: .leading, spacing: 10) {
                            NanoSectionHeader("Recent")
                            VStack(spacing: 0) {
                                ForEach(visibleRecents, id: \.self) { host in
                                    Button { address = host; connect() } label: {
                                        HStack {
                                            Text(Self.label(host))
                                                .font(.subheadline.weight(.medium))
                                                .lineLimit(1)
                                            Spacer()
                                        }
                                        .padding(.horizontal, 14)
                                        .frame(minHeight: 48)
                                        .contentShape(Rectangle())
                                    }
                                    .buttonStyle(NanoPressButtonStyle(scale: 0.985))
                                    .contextMenu {
                                        Button("Forget", systemImage: "trash", role: .destructive) {
                                            desktop.forget(host)
                                        }
                                    }
                                    if host != visibleRecents.last {
                                        Divider()
                                            .overlay(.white.opacity(0.06))
                                            .padding(.leading, 14)
                                    }
                                }
                            }
                            .glass(in: RoundedRectangle(cornerRadius: 22, style: .continuous), interactive: false)
                        }
                        .frame(maxWidth: 420)
                    }

                    HStack {
                        Spacer()
                        Button {
                            NanoHaptics.selection()
                            showLogs = true
                        } label: {
                            Text("Logs")
                                .font(.caption.weight(.medium))
                                .frame(minWidth: 44, minHeight: 44, alignment: .trailing)
                                .contentShape(Rectangle())
                        }
                        .buttonStyle(NanoPressButtonStyle(scale: 0.94))
                        .foregroundStyle(.secondary)
                    }
                    .frame(maxWidth: 420)
                    .padding(.bottom, 10)
                }
                .padding(24)
                .frame(maxWidth: .infinity)
            }
            .scrollDismissesKeyboard(.interactively)
            .refreshable {
                focused = false
                desktop.refreshHosts(extraSeed: address)
            }
        }
        .sheet(isPresented: $showLogs) {
            DebugLogView()
        }
        .onAppear { desktop.refreshHosts() }
        .animation(.smooth(duration: 0.28), value: model.discoveredHosts)
        .animation(.smooth(duration: 0.28), value: model.discoveringHosts)
        .animation(.smooth(duration: 0.24), value: address.isEmpty)
    }

    private func connect() {
        focused = false
        NanoHaptics.impact(.medium)
        desktop.connect(address)
    }
}

// MARK: - Session

struct ConnectProgressView: View {
    let progress: ConnectProgress
    private let stages: [ConnectStage] = [.signaling, .networking, .media]

    var body: some View {
        VStack(spacing: 15) {
            HStack(spacing: 0) {
                ForEach(stages, id: \.self) { stage in
                    step(stage)
                    if stage != .media {
                        Capsule()
                            .fill(stage.rawValue < progress.stage.rawValue ? NanoTheme.success : Color.white.opacity(0.14))
                            .frame(width: 16, height: 2)
                            .padding(.bottom, 19)
                    }
                }
            }
            Text(progress.detail)
                .font(.subheadline.weight(.medium))
                .foregroundStyle(progress.failure == nil ? .secondary : NanoTheme.warning)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
                .id(progress.detail)
                .transition(.opacity)
            if let hint = progress.failureHint {
                Label(hint, systemImage: "lightbulb")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(NanoTheme.warning)
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .background(NanoTheme.warning.opacity(0.1), in: Capsule())
            }
        }
        .animation(.smooth(duration: 0.25), value: progress)
    }

    private func step(_ stage: ConnectStage) -> some View {
        let complete = progress.stage == .live || stage.rawValue < progress.stage.rawValue
        let current = stage.rawValue == progress.stage.rawValue
        let failed = current && progress.failure != nil
        let color: Color = complete ? NanoTheme.success : failed ? NanoTheme.warning : current ? NanoTheme.accent : Color.white.opacity(0.28)
        return VStack(spacing: 6) {
            ZStack {
                Circle()
                    .fill(color.opacity(current || complete ? 0.18 : 0.07))
                    .overlay {
                        Circle()
                            .strokeBorder(color.opacity(current || complete ? 0.85 : 0.35), lineWidth: current ? 1.6 : 1)
                    }
                Image(systemName: complete ? "checkmark" : failed ? "exclamationmark" : icon(stage))
                    .font(.system(size: 12, weight: .bold))
                    .foregroundStyle(color)
                    .contentTransition(.symbolEffect(.replace))
            }
            .frame(width: 31, height: 31)
            .scaleEffect(current && !failed ? 1.08 : 1)
            Text(stage.label)
                .font(.caption2.weight(current ? .semibold : .medium))
                .foregroundStyle(current || complete ? Color.white : Color.white.opacity(0.45))
        }
        .frame(width: 64)
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(stage.label), \(failed ? "failed" : complete ? "complete" : current ? "in progress" : "pending")")
    }

    private func icon(_ stage: ConnectStage) -> String {
        switch stage {
        case .signaling: return "antenna.radiowaves.left.and.right"
        case .networking: return "network"
        case .media: return "play.fill"
        case .live: return "checkmark"
        }
    }
}

/// Isolated so the once-per-second statistics text invalidates only this
/// label, not the session chrome or any open menu.
private struct StatsOverlay: View {
    let model: ViewerModel

    var body: some View {
        if model.showStats, !model.stats.isEmpty {
            Text(model.stats)
                .font(.caption.monospaced().weight(.medium))
                .multilineTextAlignment(.leading)
                .padding(.horizontal, 12)
                .padding(.vertical, 9)
                .glass(in: RoundedRectangle(cornerRadius: 16, style: .continuous), interactive: false)
                .shadow(color: .black.opacity(0.22), radius: 12, y: 5)
                .padding(14)
                .allowsHitTesting(false)
        }
    }
}

enum SessionOverlayMode: Equatable {
    case connecting
    case externalDisplay
    case live
}

/// The desktop fills the whole screen; controls live in one glass button
/// that expands on tap and gets out of the way otherwise.
struct SessionView: View {
    static func overlayMode(progress: ConnectProgress, external: Bool) -> SessionOverlayMode {
        if progress.stage != .live || progress.failure != nil { return .connecting }
        if external { return .externalDisplay }
        return .live
    }

    let desktop: Desktop
    @Environment(\.accessibilityVoiceOverEnabled) private var voiceOverEnabled
    @Environment(\.accessibilitySwitchControlEnabled) private var switchControlEnabled
    @State private var expanded = false
    @State private var showControllers = false
    @State private var showDebugLogs = false
    @State private var collapseTask: Task<Void, Never>?
    @Namespace private var glass

    var body: some View {
        let model = desktop.model
        ZStack {
            StageView(stage: desktop.stage)
                .ignoresSafeArea()

            switch Self.overlayMode(progress: model.connectProgress, external: model.external) {
            case .connecting:
                VStack(spacing: 18) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(model.hostName ?? "nanoctl")
                            .font(.headline)
                            .lineLimit(1)
                        HStack(spacing: 6) {
                            ProgressView()
                                .controlSize(.mini)
                            Text(model.connectProgress.failure == nil ? "Preparing your desktop" : "Retrying connection")
                                .font(.caption.weight(.medium))
                                .foregroundStyle(.secondary)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    ConnectProgressView(progress: model.connectProgress)
                    HStack(spacing: 10) {
                        Button {
                            NanoHaptics.selection()
                            desktop.session.stop()
                        } label: {
                            Text("Cancel")
                                .font(.subheadline.weight(.semibold))
                                .frame(minWidth: model.connectProgress.failure == nil ? 118 : 96)
                        }
                        .glassButton()
                        .controlSize(.large)

                        if model.connectProgress.failure != nil {
                            Button {
                                NanoHaptics.impact(.medium)
                                desktop.session.restart()
                            } label: {
                                Text("Retry now")
                                    .font(.subheadline.weight(.semibold))
                                    .frame(minWidth: 108)
                            }
                            .glassButton(prominent: true)
                            .controlSize(.large)
                            .tint(NanoTheme.accent)
                        }
                    }
                    if model.connectProgress.failure != nil {
                        Button {
                            NanoHaptics.selection()
                            showDebugLogs = true
                        } label: {
                            Label("Logs", systemImage: "doc.text")
                                .font(.caption.weight(.medium))
                                .frame(minHeight: 36)
                        }
                        .buttonStyle(NanoPressButtonStyle(scale: 0.94))
                        .foregroundStyle(.secondary)
                    }
                }
                .padding(24)
                .frame(maxWidth: 342)
                .glass(in: RoundedRectangle(cornerRadius: 34, style: .continuous), interactive: false)
                .shadow(color: .black.opacity(0.34), radius: 30, y: 14)
            case .externalDisplay:
                VStack(spacing: 8) {
                    Text("Showing on your TV")
                        .font(.headline)
                    Text("Use this screen as a trackpad.")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                .padding(28)
                .glass(in: RoundedRectangle(cornerRadius: 30, style: .continuous), interactive: false)
                .foregroundStyle(.white.opacity(0.82))
                .allowsHitTesting(false)
            case .live:
                EmptyView()
            }
        }
        .overlay(alignment: .bottomLeading) {
            StatsOverlay(model: model)
        }
        .overlay(alignment: .topTrailing) {
            chrome(model)
                .padding(.top, 14)
                .padding(.trailing, 14)
        }
        .statusBarHidden()
        .persistentSystemOverlays(.hidden)
        .defersSystemGestures(on: .all)
        .animation(.spring(response: 0.38, dampingFraction: 0.78), value: expanded)
        .sheet(isPresented: $showDebugLogs, onDismiss: {
            desktop.restoreInputFocus()
            poke()
        }) {
            DebugLogView()
        }
        .sheet(isPresented: $showControllers) {
            GamepadSheet(statuses: model.gamepads, notice: model.gamepadNotice) { slot, emulation in
                desktop.gamepad.setEmulation(emulation, slot: slot)
            }
        }
        .onDisappear { collapseTask?.cancel() }
    }

    @ViewBuilder
    private func chrome(_ model: ViewerModel) -> some View {
        let viewOnly = model.connectProgress.stage == .live && !model.inputReady
        GlassGroup(spacing: 8) {
            HStack(spacing: 8) {
                if expanded {
                    AirPlayButton()
                        .frame(width: 44, height: 44)
                        .glass(in: Circle())
                        .glassID("airplay", in: glass)
                        .accessibilityLabel("AirPlay")

                    ChromeButton(model.touchMode == .trackpad ? "Trackpad" : "Direct touch",
                                 systemImage: model.touchMode == .trackpad ? "rectangle.and.hand.point.up.left"
                                                                           : "hand.point.up.left") {
                        if viewOnly {
                            showViewOnlyNotice()
                        } else if model.external {
                            desktop.show("Trackpad input is required on an external display")
                        } else {
                            let next: TouchMode = model.touchMode == .trackpad ? .direct : .trackpad
                            desktop.setTouchMode(next)
                            desktop.show(next == .trackpad
                                         ? "Trackpad: drag to move, tap to click"
                                         : "Direct touch: tap where you want to click")
                        }
                        poke()
                    }
                    .accessibilityValue(viewOnly ? "View-only" : "")
                    .opacity(viewOnly ? 0.55 : 1)
                    .glassID("touch", in: glass)

                    ChromeButton(model.mouseMode == .game ? "Game mouse" : "Desktop mouse",
                                 systemImage: model.mouseMode == .game ? "scope" : "cursorarrow",
                                 active: model.mouseMode == .game) {
                        let next: MouseMode = model.mouseMode == .game ? .desktop : .game
                        desktop.setMouseMode(next)
                        desktop.show(desktop.model.mouseMode == .game
                                     ? "Game mouse: relative pointer locked"
                                     : "Desktop mouse: absolute pointer")
                        poke()
                    }
                    .glassID("mouse", in: glass)

                    ChromeButton(model.keyboardVisible ? "Hide keyboard" : "Keyboard",
                                 systemImage: model.keyboardVisible ? "keyboard.chevron.compact.down" : "keyboard",
                                 active: model.keyboardVisible) {
                        if viewOnly {
                            showViewOnlyNotice()
                        } else {
                            desktop.setKeyboardVisible(!model.keyboardVisible)
                        }
                        poke()
                    }
                    .accessibilityValue(viewOnly ? "View-only" : "")
                    .opacity(viewOnly ? 0.55 : (model.keyboardVisible ? 1 : 0.92))
                    .glassID("keyboard", in: glass)

                    ChromeButton("Controllers", systemImage: "gamecontroller.fill", active: !model.gamepads.isEmpty) {
                        desktop.releasePointerLock()
                        showControllers = true
                        poke()
                    }
                    .accessibilityHint(model.gamepads.isEmpty
                                       ? "Shows controller type, player slot, host device, and battery"
                                       : "\(model.gamepads.count) connected. Shows controller type, player slot, host device, and battery")
                    .glassID("controllers", in: glass)

                    Menu {
                        menu(model)
                            .onAppear {
                                desktop.releasePointerLock()
                                collapseTask?.cancel()
                            }
                            .onDisappear {
                                desktop.restoreInputFocus()
                                poke()
                            }
                    } label: {
                        Image(systemName: "ellipsis")
                            .font(.system(size: 17, weight: .semibold))
                            .frame(width: 44, height: 44)
                            .contentShape(Circle())
                    }
                    .glass(in: Circle())
                    .glassID("more", in: glass)
                    .accessibilityLabel("More")
                    .simultaneousGesture(TapGesture().onEnded {
                        desktop.releasePointerLock()
                    })
                }

                ChromeButton(expanded ? "Hide controls" : "Show controls",
                             systemImage: expanded ? "xmark" : "chevron.down") {
                    expanded.toggle()
                    poke()
                }
                .opacity(expanded ? 1 : 0.7)
                .glassID("toggle", in: glass)
            }
        }
        .foregroundStyle(.white)
    }

    @ViewBuilder
    private func menu(_ model: ViewerModel) -> some View {
        let currentPreset = StreamPreset.infer(maxFps: model.maxFps, maxBitrateKbps: model.maxBitrateKbps)
        Section {
            if model.audioAvailable {
                Toggle(isOn: Binding(get: { model.audioEnabled }, set: {
                    desktop.session.audioEnabled = $0
                    desktop.update()
                })) {
                    Label("Sound", systemImage: model.audioEnabled ? "speaker.wave.2" : "speaker.slash")
                }
            }
            if model.clipboard {
                Button("Paste to host", systemImage: "doc.on.clipboard") {
                    let result = desktop.session.sendClipboard()
                    switch result {
                    case .sent:
                        desktop.show(result.message, tone: .success)
                    case .empty, .tooLarge, .unavailable:
                        desktop.show(result.message, tone: .warning)
                    }
                }
            }
            Toggle(isOn: Binding(get: { model.showStats }, set: { model.showStats = $0 })) {
                Label("Show stats", systemImage: "gauge.with.dots.needle.67percent")
            }
        }

        Section {
            if model.displays.count > 1 {
                Menu {
                    Picker("Display", selection: Binding(
                        get: { model.selectedDisplayId ?? "" },
                        set: { displayId in
                            guard !displayId.isEmpty else { return }
                            if !desktop.session.selectDisplay(displayId) {
                                desktop.show("Could not switch the host display", tone: .warning)
                            }
                        }
                    )) {
                        ForEach(model.displays) { display in
                            Text("\(display.name)  \(display.width)×\(display.height)")
                                .tag(display.id)
                        }
                    }
                    .pickerStyle(.menu)
                } label: {
                    Label("Display", systemImage: "rectangle.on.rectangle")
                }
            }
            if !model.audioOutputs.isEmpty {
                Menu {
                    Picker("Host output", selection: Binding(get: { model.selectedAudioOutput ?? "" }, set: { output in
                        if !desktop.session.selectAudioOutput(output.isEmpty ? nil : output) {
                            desktop.show("Could not change the host audio output", tone: .warning)
                        }
                    })) {
                        Text("System default").tag("")
                        ForEach(model.audioOutputs) { output in
                            Text(output.isDefault == true ? "\(output.name) (default)" : output.name)
                                .tag(output.id)
                        }
                    }
                    .pickerStyle(.menu)
                } label: {
                    Label("Host output", systemImage: "hifispeaker")
                }
            }
            Menu {
                Picker("Mouse", selection: Binding(get: { model.mouseMode }, set: { desktop.setMouseMode($0) })) {
                    Label("Desktop (absolute)", systemImage: "cursorarrow").tag(MouseMode.desktop)
                    Label("Game (relative lock)", systemImage: "scope").tag(MouseMode.game)
                }
                .pickerStyle(.menu)
                Picker("Touch", selection: Binding(get: { model.touchMode }, set: { desktop.setTouchMode($0) })) {
                    Label("Trackpad", systemImage: "rectangle.and.hand.point.up.left").tag(TouchMode.trackpad)
                    Label("Direct touch", systemImage: "hand.point.up.left").tag(TouchMode.direct)
                }
                .pickerStyle(.menu)
                .disabled(model.external)
                Picker("Trackpad speed", selection: Binding(get: { model.pointerSensitivity }, set: {
                    desktop.setPointerSensitivity($0)
                })) {
                    ForEach([0.5, 0.75, 1.0, 1.25, 1.5], id: \.self) { value in
                        Text("\(Int(value * 100))%").tag(value)
                    }
                }
                .pickerStyle(.menu)
                Picker("Scroll speed", selection: Binding(get: { model.scrollSpeed }, set: {
                    desktop.setScrollSpeed($0)
                })) {
                    ForEach([0.5, 0.75, 1.0, 1.25, 1.5], id: \.self) { value in
                        Text("\(Int(value * 100))%").tag(value)
                    }
                }
                .pickerStyle(.menu)
            } label: {
                Label("Input feel", systemImage: "hand.draw")
            }

            Menu {
                Picker("Preset", selection: Binding(
                    get: { currentPreset },
                    set: { preset in
                        guard let caps = preset.caps else { return }
                        desktop.session.maxFps = caps.maxFps
                        desktop.session.maxBitrateKbps = caps.maxBitrateKbps
                        desktop.update()
                    }
                )) {
                    ForEach(StreamPreset.selectablePresets(current: currentPreset), id: \.self) {
                        Text($0.label).tag($0)
                    }
                }
                .pickerStyle(.menu)
                Picker("Frame rate", selection: Binding(get: { model.maxFps }, set: {
                    desktop.session.maxFps = $0
                    desktop.update()
                })) {
                    Text("Display maximum").tag(Int?.none)
                    ForEach(streamFrameRateOptions(displayMaximum: model.displayMaxFps), id: \.self) {
                        Text("\($0) fps").tag(Int?.some($0))
                    }
                }
                .pickerStyle(.menu)
                Picker("Bitrate", selection: Binding(get: { model.maxBitrateKbps }, set: {
                    desktop.session.maxBitrateKbps = $0
                    desktop.update()
                })) {
                    Text("Host maximum").tag(Int?.none)
                    ForEach([20_000, 10_000, 5_000], id: \.self) { Text("\($0 / 1000) Mbps").tag(Int?.some($0)) }
                }
                .pickerStyle(.menu)
                Picker("Codec", selection: Binding(get: { model.codec }, set: { desktop.setCodec($0) })) {
                    ForEach(CodecPreference.allCases, id: \.self) { Text($0.label).tag($0) }
                }
                .pickerStyle(.menu)
            } label: {
                Label("Stream", systemImage: "slider.horizontal.3")
            }
        }

        Button("Debug logs and flight recorder", systemImage: "doc.text.magnifyingglass") {
            desktop.releasePointerLock()
            collapseTask?.cancel()
            showDebugLogs = true
        }

        Section {
            Button("Disconnect", systemImage: "xmark.circle", role: .destructive) {
                expanded = false
                desktop.session.stop()
            }
        }
    }

    private func showViewOnlyNotice() {
        let message = "This session is view-only"
        desktop.show(message)
        AccessibilityNotification.Announcement(message).post()
    }

    /// Collapses the controls after a few idle seconds.
    private func poke() {
        collapseTask?.cancel()
        guard expanded, !voiceOverEnabled, !switchControlEnabled else { return }
        collapseTask = Task {
            try? await Task.sleep(for: .seconds(6))
            guard !Task.isCancelled else { return }
            expanded = false
        }
    }
}

struct ChromeButton: View {
    let title: String
    let systemImage: String
    let active: Bool
    let action: () -> Void

    init(_ title: String, systemImage: String, active: Bool = false, action: @escaping () -> Void) {
        self.title = title
        self.systemImage = systemImage
        self.active = active
        self.action = action
    }

    var body: some View {
        Button {
            NanoHaptics.selection()
            action()
        } label: {
            Image(systemName: systemImage)
                .font(.system(size: 17, weight: .semibold))
                .frame(width: 44, height: 44)
                .contentShape(Circle())
                .contentTransition(.symbolEffect(.replace))
        }
        .buttonStyle(NanoPressButtonStyle(scale: 0.9))
        .glass(in: Circle(), tint: active ? NanoTheme.accent : nil)
        .accessibilityLabel(title)
    }
}

struct AirPlayButton: UIViewRepresentable {
    func makeUIView(context: Context) -> AVRoutePickerView {
        let picker = AVRoutePickerView()
        picker.prioritizesVideoDevices = true
        picker.tintColor = .white
        picker.activeTintColor = .systemBlue
        return picker
    }

    func updateUIView(_ uiView: AVRoutePickerView, context: Context) {}
}

struct StageView: UIViewRepresentable {
    let stage: Stage

    func makeUIView(context: Context) -> Stage { stage }
    func updateUIView(_ uiView: Stage, context: Context) {}
}
