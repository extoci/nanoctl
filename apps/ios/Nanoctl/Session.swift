import AVFAudio
import Foundation
import Network
import os
import OSLog
import UIKit
import VideoToolbox

/// Thread-safe holder for the currently active direct-UDP transport so
/// off-MainActor input bridges (e.g. `.userInteractive` `GCMouse` callbacks)
/// always observe reconnects, control-WS recovery pauses, and disconnects.
final class DirectUdpTransportSlot: @unchecked Sendable {
    private struct State {
        var udp: UdpTransport?
        var directWheel = false
        var gamepadAllowed = false
        var gamepadExtended = false
        var gamepadSequence: UInt8 = 0

        mutating func reserveSequence() -> UInt8 {
            defer { gamepadSequence &+= 1 }
            return gamepadSequence
        }
    }

    private let lock = OSAllocatedUnfairLock(initialState: State())

    var current: UdpTransport? {
        lock.withLock { $0.udp }
    }

    var relativeWheelTransport: UdpTransport? {
        lock.withLock { $0.directWheel ? $0.udp : nil }
    }

    func set(_ udp: UdpTransport?, directWheel: Bool = false, gamepadAllowed: Bool = false, gamepadExtended: Bool = false) {
        lock.withLock {
            $0.udp = udp
            $0.directWheel = directWheel
            $0.gamepadAllowed = gamepadAllowed
            $0.gamepadExtended = gamepadExtended
        }
    }

    func resetGamepadSequence() {
        lock.withLock { $0.gamepadSequence = 0 }
    }

    /// Atomically reserves and advances the shared monotonic gamepad sequence
    /// number so MainActor full/fallback sends and off-main sparse UDP sends
    /// can never assign the same sequence to two reports.
    func reserveGamepadSequence() -> UInt8 {
        lock.withLock { $0.reserveSequence() }
    }

    private let samples = OSAllocatedUnfairLock(initialState: GamepadSamples())

    func recordGamepad(_ report: GamepadMessage, sequence: UInt8, bytes: Int, sparse: Bool, accepted: Bool) {
        samples.withLock { $0.record(report, sequence: sequence, bytes: bytes, sparse: sparse, accepted: accepted) }
    }

    func flushGamepadSamples() {
        var window = samples.withLock { samples in
            defer { samples = GamepadSamples() }
            return samples
        }
        window.flush()
    }

    func sendSparseGamepad(_ report: GamepadMessage) -> Bool {
        guard !report.pads.isEmpty, report.pads.count <= 4 else { return false }
        let target: (UdpTransport, UInt8)? = lock.withLock { state in
            guard state.gamepadAllowed, let udp = state.udp else { return nil }
            return (udp, state.reserveSequence())
        }
        guard let (udp, sequence) = target else { return false }
        let bytes = udp.sendSparseGamepad(report, sequence: sequence)
        recordGamepad(report, sequence: sequence, bytes: bytes ?? 0, sparse: true, accepted: bytes != nil)
        return bytes != nil
    }

    /// Sends a DualSense/DualShock IMU sample straight over UDP from a
    /// `.userInteractive` controller queue without hopping to `MainActor`.
    func sendGamepadMotion(slot: UInt8, sensor: GamepadSensor,
                           timestampUs: UInt32, x: Float, y: Float, z: Float) -> Bool {
        guard GamepadExtendedWire.validSlot(slot), x.isFinite, y.isFinite, z.isFinite else {
            return false
        }
        let udp: UdpTransport? = lock.withLock { state in
            guard state.gamepadAllowed, state.gamepadExtended else { return nil }
            return state.udp
        }
        guard let udp else { return false }
        udp.sendGamepadMotion(slot: slot, sensor: sensor, timestampUs: timestampUs, x: x, y: y, z: z)
        return true
    }
}

private let sessionLog = AppLogger(subsystem: "ai.nanoctl.viewer", category: "session")

enum CodecPreference: String, CaseIterable {
    /// Best efficient hardware-decoded codec first, falling back through H.264
    /// and then software-decoded choices, matching the browser viewer.
    case auto
    case hevc
    case h264
    case av1

    var label: String {
        switch self {
        case .auto: return "Auto"
        case .hevc: return "HEVC"
        case .h264: return "H264"
        case .av1: return "AV1"
        }
    }

    /// Whether this preference can use the Annex-B data-channel video path.

    var wireName: String? {
        switch self {
        case .auto: return nil
        case .hevc: return "hevc"
        case .h264: return "h264"
        case .av1: return "av1"
        }
    }

    /// Highest compression efficiency first. Devices without a real AV1
    /// decoder still fall through to HEVC/H.264 because the hardware ordering
    /// below probes decoder creation rather than trusting the support query.
    static let efficiency = ["av1", "hevc", "h264"]

    /// Orders codecs by what both sides support, preferring hardware decode in
    /// auto mode.
    static func orderedCodecs(
        preference: CodecPreference,
        hostCodecs: [String],
        hardwareDecode: (String) -> Bool = hardwareDecodes
    ) -> [String] {
        var host = Set(hostCodecs.map { $0.lowercased() })
        host.insert("h264") // The agent's software H.264 fallback is always available.
        let offered = efficiency.filter { codec in
            host.contains(codec) && (codec != "av1" || hardwareDecode(codec))
        }
        guard !offered.isEmpty else { return [] }
        if preference == .h264 { return ["h264"] }
        if let explicit = preference.wireName, offered.contains(explicit) {
            return [explicit] + offered.filter { $0 != explicit }
        }
        let hardware = offered.filter { hardwareDecode($0) }
        return hardware
            + (offered.contains("h264") && !hardware.contains("h264") ? ["h264"] : [])
            + offered.filter { !hardware.contains($0) && $0 != "h264" }
    }

    static func hardwareDecodes(_ codec: String) -> Bool {
        switch codec {
        case "av1":
            if #available(iOS 26.2, *) {
                VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_AV1)
            }
            return VTAV1CoreDecoder.videoToolboxAvailable
        case "hevc": return VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC)
        case "h264": return VTIsHardwareDecodeSupported(kCMVideoCodecType_H264)
        default: return false
        }
    }
}

enum ClipboardSendResult: Equatable {
    case sent
    case empty
    case tooLarge
    case unavailable

    var message: String {
        switch self {
        case .sent: return "Sent clipboard to host"
        case .empty: return "Clipboard is empty"
        case .tooLarge: return "Clipboard is too large to send"
        case .unavailable: return "Could not send clipboard to host"
        }
    }
}

enum VideoTransport {
    case udp
}

struct CriticalInputRetryQueue {
    private var entries: [(packet: Data, remainingWaves: Int)] = []

    var isEmpty: Bool { entries.isEmpty }

    mutating func push(_ packet: Data, waves: Int, capacity: Int = 16) {
        guard entries.count < capacity else { return }
        entries.append((packet, waves))
    }

    mutating func wave() -> [Data] {
        var out: [Data] = []
        for _ in 0..<entries.count {
            let entry = entries.removeFirst()
            out.append(entry.packet)
            if entry.remainingWaves > 1 {
                entries.append((entry.packet, entry.remainingWaves - 1))
            }
        }
        return out
    }

    mutating func removeAll() {
        entries.removeAll()
    }
}

@MainActor
final class Session {
    private let network: URLSession
    private let hostRecording = HostRecording()
    private var connection: Connection? {
        didSet { syncDirectUdpSlot() }
    }
    nonisolated let directUdpSlot = DirectUdpTransportSlot()
    private var task: Task<Void, Never>?
    private var timeout: Task<Void, Never>?
    private var reconnectTask: Task<Void, Never>?
    // Same numeric schema as the desktop viewer. Kept after disconnect.
    private var recentSamples: [String] = []
    private var sampleStart: TimeInterval = 0
    private var statsTask: Task<Void, Never>?
    private var pathMonitor: NWPathMonitor?
    private var pathMonitorGeneration = UUID()
    private var pathDebounceTask: Task<Void, Never>?
    private let pathMonitorQueue = DispatchQueue(label: "nanoctl.session.pathmonitor", qos: .utility)
    private var roamDetector = NetworkRoamDetector()
    private(set) var endpoint: HostEndpoint?
    /// The user wants a session (connecting, live or retrying).
    private(set) var wantsConnection = false
    private var reconnectAttempts = 0
    /// Session-local codec degradation. A persistent HEVC decode fault must not
    /// leave the app black or permanently overwrite the user's codec preference.
    private var udpRecovery = UdpVideoRecovery()
    private var udpRecoveryCodecs: [String]?
    private var restoringStreamSettings = false

    private(set) var state = "Disconnected"
    private(set) var connectProgress = ConnectProgress()
    private(set) var transport: VideoTransport = .udp
    private(set) var codec: String?
    private(set) var audioOutputs: [AudioOutput] = []
    private(set) var selectedAudioOutput: String?
    private(set) var selectedDisplayId: String?
    private(set) var statsLine = ""
    let pixelMailbox = PixelMailbox()

    var codecPreference: CodecPreference = {
        CodecPreference(rawValue: UserDefaults.standard.string(forKey: "codec") ?? "") ?? .auto
    }() {
        didSet {
            guard !restoringStreamSettings else { return }
            persistStreamSettings()
        }
    }
    var audioEnabled = true {
        didSet {
            connection?.opusPlayer?.setEnabled(audioEnabled)
            _ = sendControlBytesFree([9, audioEnabled ? 1 : 0])
        }
    }
    private var viewportWidth: Int?
    private var viewportHeight: Int?
    private var lastSentDisplayMaxFps: Int?
    private var sceneObservers: [NSObjectProtocol] = []
    private var criticalInputSequencer = CriticalInputSequencer()
    private var criticalInputRetries = CriticalInputRetryQueue()
    private var criticalInputRetryTask: Task<Void, Never>?
    /// Viewer caps below the host's maximums; nil means the maximum.
    var maxFps: Int? {
        didSet {
            guard !restoringStreamSettings else { return }
            persistStreamSettings()
            _ = setQuality(maxFps: maxFps, maxBitrateKbps: maxBitrateKbps)
        }
    }
    var maxBitrateKbps: Int? {
        didSet {
            guard !restoringStreamSettings else { return }
            persistStreamSettings()
            _ = setQuality(maxFps: maxFps, maxBitrateKbps: maxBitrateKbps)
        }
    }
    var onChange: (() -> Void)?
    var onClipboard: ((String) -> Void)?
    var onWarning: ((String) -> Void)?
    var onGamepadFeedback: ((GamepadFeedbackMessage) -> Void)?
    var onGamepadHaptics: ((GamepadHapticsFrame) -> Void)?
    var onControlClosed: (() -> Void)?
    var onInputReset: (() -> Void)?

    var host: HostInfo? { connection?.host }
    var hasVideo: Bool { connection?.udpConnected == true }
    struct DisplaySceneInfo: Equatable {
        let isExternal: Bool
        let isForeground: Bool
        let maxFps: Int
    }

    static func activeDisplayMaxFps(scenes: [DisplaySceneInfo]) -> Int {
        // When an external display scene (AirPlay/HDMI) is connected, video renders
        // exclusively there rather than on the internal display.
        let valid = scenes.filter { $0.maxFps > 0 }
        if let external = valid.filter(\.isExternal).map(\.maxFps).max() {
            return external
        }
        if let foreground = valid.filter(\.isForeground).map(\.maxFps).max() {
            return foreground
        }
        return valid.map(\.maxFps).max() ?? 60
    }

    var displayMaxFps: Int {
        let scenes = UIApplication.shared.connectedScenes.compactMap { scene -> DisplaySceneInfo? in
            guard let windowScene = scene as? UIWindowScene else { return nil }
            let isExternal = windowScene.session.role != .windowApplication
            let state = windowScene.activationState
            let isForeground = state == .foregroundActive || state == .foregroundInactive
            return DisplaySceneInfo(
                isExternal: isExternal,
                isForeground: isForeground,
                maxFps: windowScene.screen.maximumFramesPerSecond
            )
        }
        return Self.activeDisplayMaxFps(scenes: scenes)
    }
    var takesFineScroll: Bool { connection?.host?.platform == "windows" }
    var gamepadAllowed: Bool { connection?.host?.capabilities.gamepad == true }
    var gamepadNotice: String? {
        guard let host = connection?.host else { return "Connect to a host to use this controller." }
        guard host.canControl else { return "Remote input is unavailable for this session." }
        guard host.capabilities.gamepad == true else {
            return host.platform == "windows"
                ? "Windows gamepad support is unavailable. Check ViGEmBus on the host."
                : "This host does not support gamepad forwarding."
        }
        return nil
    }
    private var readyConnection: Connection? {
        guard let current = connection,
              !current.resumePolicy.isRecovering,
              current.host?.canControl == true,
              current.udpConnected else { return nil }
        return current
    }

    var inputReady: Bool {
        readyConnection != nil
    }

    #if DEBUG && targetEnvironment(simulator)
    func diagnostics() -> SessionDiagnostics {
        let dc = connection?.dcVideo?.statusSnapshot()
        return SessionDiagnostics(
            state: state,
            transport: "UDP",
            codec: dc?.codec?.rawValue ?? codec,
            inputReady: inputReady,
            viewportWidth: viewportWidth,
            viewportHeight: viewportHeight,
            dcMessages: dc?.stats.msgs ?? 0,
            dcFed: dc?.stats.fed ?? 0,
            dcDecoded: dc?.decoded ?? 0,
            dcDropped: dc?.dropped ?? 0,
            dcGaps: dc?.stats.gaps ?? 0,
            dcKeyframeRequests: dc?.stats.kfRequests ?? 0,
            dcFaulted: dc?.faulted ?? false,
            dcKeys: dc?.stats.keys ?? 0,
            dcExpectedSeq: dc?.expectedSeq,
            dcWaitingForKey: dc?.waitingForKey ?? true,
            dcReordered: dc?.reorderedCount ?? 0,
            dcPending: dc?.pendingCount ?? 0
        )
    }

    func receiverStats() async -> ReceiverStats? {
        guard let status = connection?.dcVideo?.statusSnapshot() else { return nil }
        return ReceiverStats([
            "decoderImplementation": "VideoToolbox" as NSString,
            "framesDecoded": NSNumber(value: status.decoded),
            "framesDropped": NSNumber(value: status.dropped)
        ])
    }
    #endif

    init() {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.timeoutIntervalForRequest = 15
        configuration.requestCachePolicy = .reloadIgnoringLocalCacheData
        configuration.networkServiceType = .responsiveData
        network = URLSession(configuration: configuration, delegate: NoRedirects(), delegateQueue: nil)
        FlightRecorder.installLifecycleObserversOnce()
        let center = NotificationCenter.default
        let names: [Notification.Name] = [
            UIScene.willConnectNotification,
            UIScene.didDisconnectNotification,
            UIScene.didActivateNotification,
        ]
        sceneObservers = names.map { name in
            center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.refreshDisplayMaxFpsIfNeeded()
                }
            }
        }
    }

    deinit {
        pathDebounceTask?.cancel()
        pathMonitor?.cancel()
        for observer in sceneObservers {
            NotificationCenter.default.removeObserver(observer)
        }
    }

    private func refreshDisplayMaxFpsIfNeeded() {
        guard connection?.udpConnected == true, displayMaxFps != lastSentDisplayMaxFps else { return }
        _ = setQuality(maxFps: maxFps, maxBitrateKbps: maxBitrateKbps)
    }

    private func restoreStreamSettings(for endpoint: HostEndpoint) {
        let stored = StreamSettingsStore().settings(for: endpoint.base.absoluteString)
        let fallbackCodec = CodecPreference(rawValue: UserDefaults.standard.string(forKey: "codec") ?? "") ?? .auto
        restoringStreamSettings = true
        codecPreference = stored.flatMap { CodecPreference(rawValue: $0.codec) } ?? fallbackCodec
        maxFps = stored?.maxFps
        maxBitrateKbps = stored?.maxBitrateKbps
        restoringStreamSettings = false
        if stored == nil {
            // Freeze the inherited defaults for this host at first use. Later
            // changes made for another machine must not silently alter an
            // existing host merely because the user never opened its settings.
            persistStreamSettings()
        }
    }

    private func persistStreamSettings() {
        guard let endpoint else { return }
        StreamSettingsStore().save(HostStreamSettings(codec: codecPreference.rawValue,
                                                      maxFps: maxFps,
                                                      maxBitrateKbps: maxBitrateKbps),
                                   for: endpoint.base.absoluteString)
    }

    /// The last endpoint survives disconnect. Fetch only on explicit export.
    func debugReport(controllers: [GamepadStatus]) async -> DebugReport {
        directUdpSlot.flushGamepadSamples()
        let devices = controllers.map {
            "Controller \($0.slot) \($0.recognition) → \($0.hostDevice) · \($0.batteryLabel) · \($0.capabilities.joined(separator: ", "))"
        }
        let client = ([BuildInfo.versionLine, state] + devices + recentSamples + [AppLog.shared.text()]).joined(separator: "\n")
        return await DebugReport.collect(client: client, base: endpoint?.base, network: network)
    }

    /// The recordings that the last host has, or `nil` when it cannot be asked.
    func savedRecordings() async -> SavedRecordings? {
        guard let base = endpoint?.base else { return nil }
        return try? await SavedRecordings.list(base: base, network: network)
    }

    func downloadRecording(_ recording: SavedRecording,
                           progress: @escaping @MainActor (Double) -> Void) async throws -> URL {
        guard let base = endpoint?.base else { throw ViewerError("Connect to the computer first.") }
        return try await SavedRecordings.download(recording, base: base, network: network, progress: progress)
    }

    func start(_ endpoint: HostEndpoint) {
        self.endpoint = endpoint
        restoreStreamSettings(for: endpoint)
        wantsConnection = true
        reconnectAttempts = 0
        udpRecovery = UdpVideoRecovery()
        udpRecoveryCodecs = nil
        startPathMonitor()
        connect(endpoint)
    }

    private func startPathMonitor() {
        guard pathMonitor == nil else { return }
        roamDetector = NetworkRoamDetector()
        let monitor = NWPathMonitor()
        let generation = UUID()
        pathMonitorGeneration = generation
        monitor.pathUpdateHandler = { [weak self] path in
            let snapshot = NetworkPathSnapshot(nwPath: path)
            let nowMs = UdpTransport.monotonicNowMs()
            Task { @MainActor [weak self] in
                guard let self, self.pathMonitorGeneration == generation, self.wantsConnection else { return }
                self.handleNetworkPath(snapshot, nowMs: nowMs)
            }
        }
        monitor.start(queue: pathMonitorQueue)
        pathMonitor = monitor
    }

    private func stopPathMonitor() {
        pathMonitorGeneration = UUID()
        pathDebounceTask?.cancel()
        pathDebounceTask = nil
        pathMonitor?.pathUpdateHandler = nil
        pathMonitor?.cancel()
        pathMonitor = nil
        roamDetector = NetworkRoamDetector()
    }

    /// Handles `NWPathMonitor` transitions immediately (Wi-Fi ↔ 5G, interface swap,
    /// or connectivity return) instead of waiting for the 8–12 s silence timeouts.
    func handleNetworkPath(_ snapshot: NetworkPathSnapshot, nowMs: UInt64 = UdpTransport.monotonicNowMs()) {
        let action = roamDetector.observe(snapshot, nowMs: nowMs)
        schedulePendingPathUpdate()
        handleRoamAction(action)
    }

    private func schedulePendingPathUpdate() {
        pathDebounceTask?.cancel()
        pathDebounceTask = nil
        guard let dueAtMs = roamDetector.pendingUpdateAtMs else { return }
        let nowMs = UdpTransport.monotonicNowMs()
        let delayMs = dueAtMs > nowMs ? dueAtMs - nowMs : 0
        pathDebounceTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(delayMs))
            guard !Task.isCancelled, let self else { return }
            self.pathDebounceTask = nil
            let action = self.roamDetector.flushPending(nowMs: UdpTransport.monotonicNowMs())
            self.schedulePendingPathUpdate()
            self.handleRoamAction(action)
        }
    }

    private func handleRoamAction(_ action: NetworkRoamDetector.Action) {
        switch action {
        case .none:
            return
        case .networkLost:
            sessionLog.notice("network path unsatisfied; awaiting interface recovery")
        case .rebind(let reason):
            guard wantsConnection, let endpoint else { return }
            if let current = connection, current.udpConnected, let udp = current.udp {
                sessionLog.notice("network path changed (\(reason)); rebinding UDP and resuming control without media teardown")
                current.videoSilentSeconds = 0
                udp.rebind(reason: reason)
                current.direct?.networkChanged()
                watchRoute(current)
                resumeControlSocket(current, endpoint: endpoint, reason: reason)
            } else if reconnectTask != nil {
                sessionLog.notice("network path changed (\(reason)); cancelling reconnect backoff")
                reconnectTask?.cancel()
                reconnectTask = nil
                reconnectAttempts = 0
                connect(endpoint)
            } else if connection != nil {
                sessionLog.notice("network path changed (\(reason)) while connecting; restarting attempt immediately")
                connect(endpoint)
            }
        }
    }

    private func connect(_ endpoint: HostEndpoint) {
        teardown()
        var request = URLRequest(url: endpoint.socket)
        request.setValue(endpoint.origin, forHTTPHeaderField: "Origin")
        let socket = network.webSocketTask(with: request)
        socket.maximumMessageSize = 1_100_000
        let current = Connection(socket: socket)
        connection = current
        sessionLog.info("connecting to \(endpoint.socket.absoluteString)")
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "session", event: "session.connect",
                fields: ["host": endpoint.base.host ?? "unknown"])
        }
        prepareFreshConnection(current)
        // Signaling runs detached from the main actor: reconnects previously
        // inherited main-actor isolation, so while the UI thread was still
        // busy tearing the old session down the new connection could not even
        // start — codec switches visibly stalled for about a second before
        // the first byte moved, on loopback and on real networks alike.
        task = Task.detached { [weak self] in
            guard let self else { return }
            do {
                // The WebSocket hello already carries the complete HostInfo
                // payload. Fetching /v1/info first cost one full TCP/TLS round
                // trip before signaling could even start; Moonlight-style fast
                // attach starts the only required channel immediately.
                socket.resume()
                while !Task.isCancelled {
                    let message = try await socket.receive()
                    guard case .string(let json) = message else { throw ViewerError("Expected JSON from host.") }
                    let decoded = try JSONDecoder().decode(ServerMessage.self, from: Data(json.utf8))
                    try await self.receive(decoded, current, socket: socket)
                }
            } catch {
                await self.handleSocketDrop(error.localizedDescription, socket: socket, current: current)
            }
        }
    }

    private func prepareFreshConnection(_ current: Connection) {
        state = "Connecting…"
        connectProgress = ConnectProgress()
        transport = .udp
        sessionLog.notice("video transport: UDP")
        codec = nil
        audioOutputs = []
        selectedAudioOutput = nil
        selectedDisplayId = nil
        lastSentDisplayMaxFps = nil
        directUdpSlot.resetGamepadSequence()
        criticalInputSequencer = CriticalInputSequencer()
        statsLine = ""
        onChange?()
        timeout?.cancel()
        timeout = Task { [weak self, weak current] in
            // Progress-driven watchdog: poll at 500 ms so stalled attempts fail
            // promptly without stranding the user for 12–14 s on a dead route.
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(500))
                guard !Task.isCancelled, let self, let current, self.connection === current else { return }
                if Date().timeIntervalSince(current.lastProgress) > 8 {
                    sessionLog.error("no connection progress for 8s; abandoning attempt")
                    self.fail("The host did not establish a connection.", current)
                    return
                }
            }
        }
    }

    /// Reattaches the WebSocket control channel with `?resume=<token>` while
    /// keeping the live UDP media transport, decoder, and audio player intact.
    private func resumeControlSocket(_ current: Connection, endpoint: HostEndpoint, reason: String) {
        guard connection === current, wantsConnection, current.udpConnected,
              let token = current.udpTokenHex, !token.isEmpty,
              current.resumeSocket == nil, current.resumeRetryTask == nil else { return }
        let nowMs = UdpTransport.monotonicNowMs()
        if !current.resumePolicy.isRecovering {
            current.resumePolicy.begin(nowMs: nowMs)
            syncDirectUdpSlot()
            // Retire the old receiver before the host can send `end: replaced`.
            // The receive guard also rejects callbacks already queued on MainActor.
            task?.cancel()
            task = nil
            current.socket.cancel(with: .goingAway, reason: nil)
            onChange?()
            current.resumeDeadlineTask = Task { [weak self, weak current] in
                try? await Task.sleep(for: .milliseconds(ControlResumePolicy.deadlineMs))
                guard !Task.isCancelled, let self, let current,
                      self.connection === current, current.resumePolicy.isRecovering else { return }
                self.fallbackFromControlResume(current)
            }
        }
        guard current.resumePolicy.startAttempt(nowMs: nowMs) else {
            fallbackFromControlResume(current)
            return
        }
        var request = URLRequest(url: endpoint.socketURL(resumeToken: token))
        request.setValue(endpoint.origin, forHTTPHeaderField: "Origin")
        let newSocket = network.webSocketTask(with: request)
        newSocket.maximumMessageSize = 1_100_000
        current.resumeSocket = newSocket
        sessionLog.info("resuming control WebSocket (\(reason)), attempt \(current.resumePolicy.attempts)")
        current.resumeTask = Task.detached { [weak self] in
            var acceptedConnection: Connection?
            do {
                newSocket.resume()
                let first = try await newSocket.receive()
                guard case .string(let json) = first else { throw ViewerError("Expected JSON from host.") }
                let decoded = try JSONDecoder().decode(ServerMessage.self, from: Data(json.utf8))
                guard let accepted = try await self?.completeControlResume(decoded, newSocket: newSocket, current: current) else { return }
                acceptedConnection = accepted
                while !Task.isCancelled {
                    let message = try await newSocket.receive()
                    guard case .string(let json) = message else { throw ViewerError("Expected JSON from host.") }
                    let next = try JSONDecoder().decode(ServerMessage.self, from: Data(json.utf8))
                    try await self?.receive(next, accepted, socket: newSocket)
                }
            } catch {
                if let acceptedConnection {
                    await self?.handleSocketDrop(error.localizedDescription, socket: newSocket, current: acceptedConnection)
                } else {
                    await self?.handleResumeFailure(error.localizedDescription, newSocket: newSocket, current: current)
                }
            }
        }
    }

    private func completeControlResume(
        _ message: ServerMessage,
        newSocket: URLSessionWebSocketTask,
        current: Connection
    ) async throws -> Connection {
        try requireCurrent(current)
        guard current.resumeSocket === newSocket else { throw CancellationError() }
        if message.type == "udp-resumed" {
            // Input remains blocked until local held state is cleared and the
            // accepted socket has sent release-all. Lost key/button-up events
            // on the retired socket must not leave host input held.
            let release = current.supportsInputRecovery
                ? criticalInputSequencer.recoveryMarker() : Data([7])
            try await current.acceptControlResume(newSocket, releasePayload: release, resetHeldInput: {
                onInputReset?()
                onControlClosed?()
            })
            try requireCurrent(current)
            task = current.resumeTask
            current.resumeTask = nil
            current.lastProgress = Date()
            current.sentDisplayQualityCap = false
            onControlOpen(current)
            syncDirectUdpSlot()
            onChange?()
            sessionLog.notice("control WebSocket resumed without media teardown")
            return current
        }
        // A rejected/expired token can yield a fresh hello. Keep the accepted
        // socket but use the same new Connection, UI reset and watchdog as connect().
        guard message.type == "hello" else { throw ViewerError("Expected a resume acknowledgement or host hello.") }
        let acceptedTask = current.resumeTask
        current.resumeTask = nil
        current.resumeSocket = nil
        teardown()
        let fresh = Connection(socket: newSocket)
        connection = fresh
        task = acceptedTask
        prepareFreshConnection(fresh)
        do {
            try await receive(message, fresh, socket: newSocket)
        } catch {
            failIfCurrent(error.localizedDescription, fresh)
            throw error
        }
        return fresh
    }

    private func handleSocketDrop(_ reason: String, socket: URLSessionWebSocketTask, current: Connection) {
        guard connection === current, current.acceptsControlMessages(from: socket) else { return }
        if wantsConnection, current.udpConnected, current.udpTokenHex != nil, let endpoint {
            sessionLog.notice("control WebSocket dropped while UDP live (\(reason)); attempting resume")
            resumeControlSocket(current, endpoint: endpoint, reason: "control-socket-dropped")
            return
        }
        let httpStatus = (socket.response as? HTTPURLResponse)?.statusCode
        fail(reason, current, httpStatus: httpStatus)
    }

    private func handleResumeFailure(_ reason: String, newSocket: URLSessionWebSocketTask, current: Connection) {
        guard connection === current, current.resumeSocket === newSocket else { return }
        current.resumeSocket = nil
        current.resumeTask = nil
        newSocket.cancel(with: .goingAway, reason: nil)
        sessionLog.error("control WebSocket resume failed: \(reason)")
        guard wantsConnection, current.udpConnected,
              let delayMs = current.resumePolicy.retryDelayMilliseconds(nowMs: UdpTransport.monotonicNowMs()) else {
            fallbackFromControlResume(current)
            return
        }
        current.resumeRetryTask = Task { [weak self, weak current] in
            try? await Task.sleep(for: .milliseconds(delayMs))
            guard !Task.isCancelled, let self, let current,
                  self.connection === current, self.wantsConnection, let endpoint = self.endpoint else { return }
            current.resumeRetryTask = nil
            self.resumeControlSocket(current, endpoint: endpoint, reason: "retry")
        }
    }

    private func fallbackFromControlResume(_ current: Connection) {
        guard connection === current, wantsConnection, let endpoint else { return }
        sessionLog.notice("control resume exhausted its retry budget; opening a fresh session")
        connect(endpoint)
    }

    /// from the background.
    func restart() {
        if let endpoint { start(endpoint) }
    }

    /// Stops the connection and cancels auto-reconnect (user-initiated).
    func stop(_ status: String = "Disconnected") {
        sessionLog.info("stopped (\(status))")
        wantsConnection = false
        stopPathMonitor()
        teardown()
        // The PC may stop recording after this phone has left.
        hostRecording.end(base: endpoint?.base, network: network)
        if !FlightRecorderSettings.isEnabled { FlightRecorder.shared.setEnabled(false) }
        state = status
        onChange?()
    }

    /// Connection dropped or failed; schedules a retry while the user still
    /// wants the session.
    private func failIfCurrent(_ reason: String, _ current: Connection) {
        if connection === current { fail(reason, current) }
    }

    private func fail(_ reason: String, _ current: Connection, httpStatus: Int? = nil) {
        guard connection === current else { return }
        sessionLog.error("connection failed: \(reason)")
        teardown()
        state = reason
        connectProgress.fail(reason, httpStatus: httpStatus)
        onChange?()
        guard wantsConnection else { return }
        reconnectAttempts += 1
        let delayMs = ReconnectBackoff.delayMilliseconds(attempt: reconnectAttempts)
        let delayLabel = delayMs < 1_000 ? "\(delayMs)ms" : "\(delayMs / 1_000)s"
        state = "\(reason) Reconnecting in \(delayLabel)…"
        connectProgress.detail = state
        onChange?()
        reconnectTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(delayMs))
            guard !Task.isCancelled, let self, self.wantsConnection, let endpoint = self.endpoint else { return }
            self.connect(endpoint)
        }
    }

    private func teardown() {
        directUdpSlot.flushGamepadSamples()
        criticalInputRetryTask?.cancel()
        criticalInputRetryTask = nil
        criticalInputRetries.removeAll()
        reconnectTask?.cancel()
        reconnectTask = nil
        let old = connection
        connection = nil
        onInputReset?()
        if old?.udp != nil { onControlClosed?() }
        task?.cancel()
        task = nil
        timeout?.cancel()
        timeout = nil
        statsTask?.cancel()
        statsTask = nil
        old?.dcVideo?.stop()
        old?.direct?.stop()
        old?.routeTask?.cancel()
        old?.udp?.stop()
        old?.opusPlayer?.stop()
        old?.gamepadProbeTask?.cancel()
        old?.resumeTask?.cancel()
        old?.resumeRetryTask?.cancel()
        old?.resumeDeadlineTask?.cancel()
        old?.resumeSocket?.cancel(with: .goingAway, reason: nil)
        old?.resumeSocket = nil
        old?.socket.cancel(with: .normalClosure, reason: nil)
        if old != nil && FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "session", event: "session.teardown")
            FlightRecorder.shared.setSessionId(nil)
            Task { await FlightRecorder.shared.flush() }
        }
        statsLine = ""
        pixelMailbox.put(nil)
    }

    var canSendGamepadNow: Bool {
        gamepadAllowed && inputReady
    }

    @discardableResult
    func sendGamepad(_ report: GamepadMessage, sparse: Bool = false, sequence preReserved: UInt8? = nil) -> Bool {
        // Sparse reports self-repair individual slots and use the bounded-loss
        // gamepad lane. Full reports are the sparse baseline, so they stay
        // reliable even when they carry pads.
        guard gamepadAllowed else {
            if !report.pads.isEmpty { refreshGamepadAvailability() }
            return false
        }
        guard inputReady else { return false }
        let sequence = preReserved ?? directUdpSlot.reserveGamepadSequence()
        if sparse, !report.pads.isEmpty, let udp = readyConnection?.udp {
            guard let payloadBytes = udp.sendSparseGamepad(report, sequence: sequence) else {
                return false
            }
            directUdpSlot.recordGamepad(report, sequence: sequence, bytes: payloadBytes, sparse: true, accepted: true)
            return true
        }
        let wire = sparse ? report.sparseBinary(sequence: sequence) : report.binary(sequence: sequence)
        guard let data = wire else { return false }
        let accepted = send(data, pointer: false, gamepad: sparse && !report.pads.isEmpty)
        directUdpSlot.recordGamepad(report, sequence: sequence, bytes: data.count, sparse: sparse, accepted: accepted)
        return accepted
    }

    /// A locally paired controller can precede host driver readiness. Retry
    /// only that unavailable state, without replacing the live media session.
    private func refreshGamepadAvailability() {
        guard inputReady, let current = connection, current.host?.platform == "windows",
              current.gamepadProbeTask == nil, let endpoint,
              Date().timeIntervalSince(current.gamepadProbeAt ?? .distantPast) >= 2 else { return }
        current.gamepadProbeAt = Date()
        current.gamepadProbeTask = Task { [weak self, weak current] in
            guard let self, let current else { return }
            defer { current.gamepadProbeTask = nil }
            do {
                let (data, response) = try await self.network.data(from: endpoint.base.appendingPathComponent("v1/info"))
                guard !Task.isCancelled, self.connection === current,
                      (response as? HTTPURLResponse)?.statusCode == 200 else { return }
                let host = try JSONDecoder().decode(HostInfo.self, from: data)
                guard host.capabilities.gamepad == true else { return }
                current.host = host
                self.syncDirectUdpSlot()
                sessionLog.info("host gamepad forwarding is now available")
                self.onChange?()
            } catch {
                // The live control and video transports supervise connection
                // health. A failed readiness probe must not reconnect them.
            }
        }
    }

    @discardableResult
    func sendGamepadExtended(_ message: GamepadExtendedInput) -> Bool {
        guard gamepadAllowed, connection?.host?.capabilities.gamepadExtended == true else { return false }
        if case let .motion(slot, sensor, timestampUs, x, y, z) = message {
            guard GamepadExtendedWire.validSlot(slot), x.isFinite, y.isFinite, z.isFinite else { return false }
            if inputReady, let udp = connection?.udp, connection?.udpConnected == true {
                udp.sendGamepadMotion(slot: slot, sensor: sensor, timestampUs: timestampUs, x: x, y: y, z: z)
                return true
            }
        }
        if case let .touch(slot, pointer, .move, x, y) = message {
            guard GamepadExtendedWire.validSlot(slot), pointer <= 1 else { return false }
            if inputReady, let udp = connection?.udp, connection?.udpConnected == true {
                udp.sendGamepadTouchMove(slot: slot, pointer: pointer, x: x, y: y)
                return true
            }
        }
        guard let data = GamepadExtendedWire.encodeInput(message) else { return false }
        let lossy: Bool
        switch message {
        case .touch(_, _, .move, _, _): lossy = true
        case .touch: lossy = false
        case .motion: lossy = true
        default: lossy = false
        }
        return send(data, gamepad: lossy)
    }

    private func appendPosition(_ data: inout Data, x: Double, y: Double) {
        let xu = UInt16((min(1, max(0, x)) * 65535).rounded())
        let yu = UInt16((min(1, max(0, y)) * 65535).rounded())
        data.append(UInt8(xu & 0xff))
        data.append(UInt8(xu >> 8))
        data.append(UInt8(yu & 0xff))
        data.append(UInt8(yu >> 8))
    }

    @discardableResult
    func sendKey(_ down: Bool, key: RemoteKey, repeating: Bool = false) -> Bool {
        guard let data = key.binary(down: down, repeating: repeating) else { return false }
        return send(data)
    }

    @discardableResult
    func sendSpaceKey(_ down: Bool) -> Bool {
        guard let space = RemoteKey.special("Space") else { return false }
        return sendKey(down, key: space)
    }

    @discardableResult
    func sendText(_ text: String) -> Bool {
        let bytes = Array(text.utf8)
        guard bytes.count <= 65535 else { return false }
        FlightRecorder.recordInput(kind: "text", opcode: 6, byteLen: bytes.count, redacted: true)
        var data = Data([6, UInt8(bytes.count & 0xff), UInt8(bytes.count >> 8)])
        data.append(contentsOf: bytes)
        return send(data)
    }

    @discardableResult
    func sendRelease() -> Bool {
        send(Data([7]))
    }

    var activeUdpTransport: UdpTransport? {
        guard inputReady, connection?.udpConnected == true else { return nil }
        return connection?.udp
    }

    private func syncDirectUdpSlot() {
        directUdpSlot.set(
            activeUdpTransport,
            directWheel: usesDirectRelativeUdpWheel,
            gamepadAllowed: gamepadAllowed,
            gamepadExtended: connection?.host?.capabilities.gamepadExtended == true
        )
    }

    func sendRelativePointerMove(dx: Int, dy: Int) {
        guard let udp = readyConnection?.udp else { return }
        let clampedX = Int16(min(Int(Int16.max), max(Int(Int16.min), dx)))
        let clampedY = Int16(min(Int(Int16.max), max(Int(Int16.min), dy)))
        guard clampedX != 0 || clampedY != 0 else { return }
        udp.sendRelativeMove(dx: clampedX, dy: clampedY)
    }

    nonisolated static func usesDirectUdpWheel(relative: Bool, sequencedWheelInput: Bool) -> Bool {
        !(relative && sequencedWheelInput)
    }

    private var usesDirectRelativeUdpWheel: Bool {
        Self.usesDirectUdpWheel(
            relative: true,
            sequencedWheelInput: connection?.host?.capabilities.sequencedWheelInput == true
        )
    }

    func sendPointer(x: Double, y: Double, action: String, button: Int = 0,
                     deltaX: Double = 0, deltaY: Double = 0, relative: Bool = false) {
        guard let current = readyConnection else { return }
        if action == "move" {
            if let udp = current.udp {
                udp.sendPointerMove(x: x, y: y)
            }
            return
        }
        if action == "wheel" {
            let directUdp = Self.usesDirectUdpWheel(
                relative: relative,
                sequencedWheelInput: current.host?.capabilities.sequencedWheelInput == true
            )
            if directUdp {
                if let udp = current.udp {
                    udp.sendWheel(x: x, y: y, deltaX: deltaX, deltaY: deltaY, relative: relative)
                }
                return
            }
            let data = MouseInput.encodeWheel(x: x, y: y, deltaX: deltaX, deltaY: deltaY, relative: relative)
            _ = send(data, pointer: false)
            return
        }
        // Older hosts refuse the back and forward buttons.
        guard button <= 2 || current.host?.capabilities.mouseSideButtons == true else { return }
        guard action == "down" || action == "up",
              let data = MouseInput.encodeButton(down: action == "down", button: button,
                                                 x: x, y: y, relative: relative) else { return }
        _ = send(data, pointer: false)
    }

    static func defaultDisplayId(in displays: [DisplayInfo]) -> String? {
        displays.first(where: { $0.primary == true })?.id ?? displays.first?.id
    }

    @discardableResult
    func selectDisplay(_ displayId: String) -> Bool {
        let bytes = Array(displayId.utf8)
        guard !bytes.isEmpty, bytes.count <= 128 else { return false }
        var data = [UInt8]()
        data.reserveCapacity(bytes.count + 2)
        data.append(10)
        data.append(UInt8(bytes.count))
        data.append(contentsOf: bytes)
        // Display switching is view-only safe on the host; do not gate on input admission.
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "session", event: "session.display_switch", fields: [
                "display_id": displayId,
            ])
        }
        if connection?.host?.capabilities.displaySelection == true {
            return sendUdpMessage(["type": "select-display", "displayId": displayId])
        }
        let sent = sendControlBytesFree(data)
        if sent {
            // Older hosts cannot confirm the capture target after a request.
            selectedDisplayId = nil
            onChange?()
        }
        return sent
    }

    func applyDisplaySelection(_ message: ServerMessage) {
        guard message.type == "display", let selectedId = message.selectedId, !selectedId.isEmpty,
              let requestedId = message.requestedId, !requestedId.isEmpty,
              let accepted = message.accepted,
              !accepted || selectedId == requestedId else { return }
        selectedDisplayId = selectedId
        onChange?()
        if !accepted {
            onWarning?("The host could not switch displays.")
        }
    }

    /// Even physical pixels covered by a view, for the host's encoder.
    static func viewportPixels(_ points: CGSize, scale: CGFloat) -> (width: Int, height: Int) {
        func even(_ length: CGFloat) -> Int {
            max(2, Int((length * scale / 2).rounded(.up)) * 2)
        }
        return (even(points.width), even(points.height))
    }

    /// Reports the physical pixels available to the rendered video. Nil restores
    /// the host's configured dimensions while zoomed or using external output.
    func setViewportSize(width: Int?, height: Int?) {
        guard width != viewportWidth || height != viewportHeight || displayMaxFps != lastSentDisplayMaxFps else { return }
        viewportWidth = width
        viewportHeight = height
        _ = setQuality(maxFps: maxFps, maxBitrateKbps: maxBitrateKbps)
    }

    static func effectiveMaxFps(requested: Int?, displayMaxFps: Int) -> Int {
        let ceiling = max(1, displayMaxFps)
        if let requested { return min(max(1, requested), ceiling) }
        return ceiling
    }

    static func qualityPayload(
        maxFps: Int?,
        displayMaxFps: Int,
        maxBitrateKbps: Int?,
        viewportWidth: Int?,
        viewportHeight: Int?
    ) -> [String: Any] {
        var value: [String: Any] = [
            "type": "quality",
            "maxFps": effectiveMaxFps(requested: maxFps, displayMaxFps: displayMaxFps),
        ]
        if let maxBitrateKbps { value["maxBitrateKbps"] = maxBitrateKbps }
        if let viewportWidth { value["maxWidth"] = viewportWidth }
        if let viewportHeight { value["maxHeight"] = viewportHeight }
        return value
    }

    @discardableResult
    func setQuality(maxFps: Int?, maxBitrateKbps: Int?) -> Bool {
        let currentDisplayMaxFps = displayMaxFps
        let value = Self.qualityPayload(
            maxFps: maxFps,
            displayMaxFps: currentDisplayMaxFps,
            maxBitrateKbps: maxBitrateKbps,
            viewportWidth: viewportWidth,
            viewportHeight: viewportHeight
        )
        // Viewer quality limits are view-only safe on the host; they must not
        // depend on input admission.
        if FlightRecorder.isEnabled {
            var fields: [String: Any] = [
                "effective_max_fps": Self.effectiveMaxFps(requested: maxFps, displayMaxFps: currentDisplayMaxFps),
            ]
            if let maxBitrateKbps { fields["max_bitrate_kbps"] = maxBitrateKbps }
            if let viewportWidth { fields["viewport_w"] = viewportWidth }
            if let viewportHeight { fields["viewport_h"] = viewportHeight }
            FlightRecorder.shared.record(cat: "session", event: "session.quality_update", fields: fields)
        }
        let sent = sendControlFree(value)
        if sent { lastSentDisplayMaxFps = currentDisplayMaxFps }
        return sent
    }

    static func validateClipboardPayload(_ text: String?) -> ClipboardSendResult? {
        guard let text, !text.isEmpty else { return .empty }
        guard let data = try? JSONSerialization.data(withJSONObject: ["type": "clipboard", "text": text]),
              data.count < 64 * 1024 else { return .tooLarge }
        return nil
    }

    @discardableResult
    func sendClipboard() -> ClipboardSendResult {
        let text = UIPasteboard.general.string
        if let invalid = Self.validateClipboardPayload(text) { return invalid }
        guard let text,
              connection?.host?.canControl == true,
              connection?.host?.capabilities.clipboard == true,
              connection?.udpConnected == true else { return .unavailable }
        return sendClipboardText(text) ? .sent : .unavailable
    }

    private func sendUdpReliableControl(_ data: Data) -> Bool {
        guard let current = connection, current.udpConnected, !current.resumePolicy.isRecovering else { return false }
        guard current.host?.capabilities.binaryWebSocketInput == true else {
            return sendUdpMessage(["type": "udp-control", "base64": data.base64EncodedString()])
        }
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "session", event: "session.ws_tx",
                fields: ["msg_type": "udp-control", "bytes": data.count, "redacted": false])
        }
        let socket = current.socket
        socket.send(.data(data)) { [weak self, weak current] error in
            guard let error else { return }
            Task { @MainActor in
                guard let self, let current, self.connection === current else { return }
                self.handleSocketDrop(error.localizedDescription, socket: socket, current: current)
            }
        }
        return true
    }

    private func sendUdpMessage(_ message: [String: Any]) -> Bool {
        guard let current = connection, current.udpConnected, !current.resumePolicy.isRecovering,
              let json = try? JSONSerialization.data(withJSONObject: message),
              json.count < 64 * 1024 else { return false }
        if FlightRecorder.isEnabled {
            let kind = message["type"] as? String ?? "unknown"
            FlightRecorder.shared.record(cat: "session", event: "session.ws_tx",
                fields: ["msg_type": kind, "bytes": json.count, "redacted": kind == "clipboard"])
        }
        let socket = current.socket
        socket.send(.string(String(decoding: json, as: UTF8.self))) { [weak self, weak current] error in
            guard let error else { return }
            Task { @MainActor in
                guard let self, let current, self.connection === current else { return }
                self.handleSocketDrop(error.localizedDescription, socket: socket, current: current)
            }
        }
        return true
    }

    private func sendClipboardText(_ text: String) -> Bool {
        FlightRecorder.recordInput(kind: "clipboard", byteLen: text.utf8.count, redacted: true)
        if connection?.udpConnected == true {
            return sendUdpMessage(["type": "clipboard", "text": text])
        }
        return false
    }

    @discardableResult
    func selectAudioOutput(_ outputId: String?) -> Bool {
        guard let current = connection, !current.resumePolicy.isRecovering else { return false }
        let socket = current.socket
        var message: [String: Any] = ["type": "select-audio-output"]
        message["outputId"] = outputId ?? NSNull()
        guard let data = try? JSONSerialization.data(withJSONObject: message) else { return false }
        socket.send(.string(String(decoding: data, as: UTF8.self))) { _ in }
        selectedAudioOutput = outputId
        onChange?()
        return true
    }

    private func send(_ data: Data, pointer: Bool = false, gamepad: Bool = false) -> Bool {
        guard let current = readyConnection, let udp = current.udp else { return false }
        if pointer || gamepad {
            udp.sendInput(data)
            return true
        }
        let capabilities = current.host?.capabilities
        let packet = criticalInputSequencer.prepare(
            data,
            enabled: current.supportsInputRecovery,
            critical: SequencedInputWire.isCritical(
                data,
                allowText: capabilities?.sequencedTextInput == true,
                allowWheel: capabilities?.sequencedWheelInput == true
            )
        )
        if let sequenced = packet.speculative {
            // Send a best-effort second copy of this same sequence.
            // Host deduplication prevents repeat application.
            udp.sendInputDuplicate(sequenced)
        }
        // Keep the reliable copy sequenced even when text disables speculation.
        let sent = sendUdpReliableControl(packet.reliable)
        if let sequenced = packet.speculative {
            let waves = current.dcVideo?.hasRecentLoss() == true ? 4 : 1
            scheduleCriticalInputRetry(sequenced, current: current, waves: waves)
        }
        return sent
    }

    /// Sends delayed copies of pending sequenced input. Lossless links get one
    /// 5 ms copy; once video ordering observes loss, later 10 ms waves add more
    /// copies. At most 16 packets share one task. Retries do not change the
    /// immediate UDP or reliable copies.
    private func scheduleCriticalInputRetry(_ packet: Data, current: Connection, waves: Int) {
        criticalInputRetries.push(packet, waves: waves)
        guard criticalInputRetryTask == nil else { return }
        criticalInputRetryTask = Task { [weak self, weak current] in
            var firstWave = true
            while true {
                try? await Task.sleep(for: .milliseconds(firstWave ? 5 : 10))
                firstWave = false
                guard !Task.isCancelled, let self, let current,
                      self.connection === current else {
                    self?.criticalInputRetries.removeAll()
                    self?.criticalInputRetryTask = nil
                    return
                }
                guard current.udpConnected, let udp = current.udp else {
                    self.criticalInputRetryTask = nil
                    return
                }
                for packet in self.criticalInputRetries.wave() {
                    udp.sendInput(packet)
                }
                if self.criticalInputRetries.isEmpty {
                    self.criticalInputRetryTask = nil
                    return
                }
            }
        }
    }

    /// Control-channel send that does not require input admission (used for
    /// ping, which is view-only safe).
    private func sendControlFree(_ value: [String: Any]) -> Bool {
        guard let data = try? JSONSerialization.data(withJSONObject: value) else { return false }
        if connection?.udpConnected == true {
            return sendUdpReliableControl(data)
        }
        return false
    }

    /// Binary control-channel send that does not require input admission.
    private func sendControlBytesFree(_ bytes: [UInt8]) -> Bool {
        if connection?.udpConnected == true {
            return sendUdpReliableControl(Data(bytes))
        }
        return false
    }

    private func requireCurrent(_ current: Connection) throws {
        if connection !== current || Task.isCancelled { throw CancellationError() }
    }

    private func hostEnded(_ reason: String?, _ current: Connection) {
        switch reason {
        case "replaced":
            stop("Another viewer took over.")
        case "viewer-ended":
            stop("Session ended.")
        default:
            // A service restart or host-side media/transport failure is not a
            // user intent to give up. Treat the server-sent terminal message as
            // a recoverable drop and use the same bounded backoff as network loss.
            let text = reason == "shutdown" ? "Host shut down." : "Host ended the session\(reason.map { " (\($0))" } ?? "")."
            fail(text, current)
        }
    }

    private nonisolated static func checkHost(_ host: HostInfo) throws {
        guard host.capabilities.protocolVersion == 2 else {
            throw ViewerError("This viewer requires agent protocol 2.")
        }
    }

    private func receive(_ message: ServerMessage, _ current: Connection, socket: URLSessionWebSocketTask) async throws {
        try requireCurrent(current)
        guard current.acceptsControlMessages(from: socket) else { return }
        if FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "session", event: "session.ws_rx", fields: ["msg_type": message.type])
        }
        switch message.type {
        case "hello":
            guard current.id == nil, let id = message.sessionId, !id.isEmpty, let host = message.host else {
                throw ViewerError("Invalid host hello.")
            }
            try Self.checkHost(host)
            current.lastProgress = Date()
            current.id = id
            recentSamples.removeAll(keepingCapacity: true)
            sampleStart = ProcessInfo.processInfo.systemUptime
            current.host = host
            FlightRecorder.shared.setSessionId(id)
            if FlightRecorder.isEnabled {
                FlightRecorder.shared.record(cat: "session", event: "session.hello", fields: [
                    "host_name": host.hostName,
                    "audio_available": host.audioAvailable,
                    "udp_transport": host.udpTransport == true,
                    "can_control": host.canControl,
                ].merging(host.logFields) { old, _ in old })
            }
            sessionLog.info("host hello: \(host.hostName) codecs=\(host.capabilities.codecs?.joined(separator: ",") ?? "?") audio=\(host.audioAvailable) udp=\(host.udpTransport == true) gamepad=\(host.capabilities.gamepad == true) control=\(host.canControl)")
            if host.capabilities.liveRecording == true {
                sendRecording(FlightRecorderSettings.isEnabled ? true : nil, on: current)
            }
            connectProgress.advance(to: .signaling, detail: "Host answered. Negotiating stream…")
            audioOutputs = host.capabilities.audioOutputs ?? []
            selectedDisplayId = Self.defaultDisplayId(in: host.displayList)
            if audioOutputs.isEmpty == false { _ = selectAudioOutput(nil) }
            guard host.udpTransport == true else {
                throw ViewerError("Update the host to a version that supports native UDP streaming.")
            }
            try startUdpSession(current, host: host)
        case "udp-ready":
            guard current.host?.udpTransport == true, current.udp == nil else {
                throw ViewerError("Unexpected UDP transport configuration.")
            }
            current.lastProgress = Date()
            try activateUdpTransport(message, current)
        case "direct-answer":
            current.direct?.receive(message)
        case "route":
            guard let label = message.routeLabel, label != current.routeLabel else { return }
            current.routeLabel = label
            sessionLog.info("route: \(label)")
        case "udp-feedback":
            guard current.udp != nil, let encoded = message.base64,
                  let data = Data(base64Encoded: encoded),
                  let feedback = GamepadExtendedWire.decodeFeedback(data) else { return }
            onGamepadFeedback?(feedback)
        case "clipboard":
            guard current.udp != nil, current.host?.canControl == true,
                  current.host?.capabilities.clipboard == true, let text = message.text else { return }
            UIPasteboard.general.string = text
            onClipboard?(text)
        case "display":
            applyDisplaySelection(message)
        case "audio-outputs":
            audioOutputs = message.outputs ?? []
            selectedAudioOutput = message.selectedId
            onChange?()
        case "recording":
            if message.enabled == true, let id = message.recordingId {
                hostRecording.begin(id, host: current.host)
            } else if message.enabled == false, hostRecording.isActive {
                // The host can report "off" just before it handles our request.
                // Only a recording that was running can stop.
                FlightRecorderSettings.isEnabled = false
                FlightRecorder.shared.setEnabled(false)
                hostRecording.end(base: endpoint?.base, network: network)
            }
        case "end":
            hostEnded(message.reason, current)
        default:
            throw ViewerError("Unexpected host message.")
        }
    }

    /// Records this phone, and the PC too when it supports live recording.
    func setRecording(_ enabled: Bool) {
        FlightRecorderSettings.isEnabled = enabled
        FlightRecorder.shared.setEnabled(enabled)
        if let current = connection, current.host?.capabilities.liveRecording == true {
            sendRecording(enabled, on: current)
        }
    }

    /// `nil` only asks the host to report when it starts or stops recording.
    private func sendRecording(_ enabled: Bool?, on current: Connection) {
        var message: [String: Any] = ["type": "recording"]
        if let enabled { message["enabled"] = enabled }
        guard let data = try? JSONSerialization.data(withJSONObject: message) else { return }
        current.socket.send(.string(String(decoding: data, as: UTF8.self))) { _ in }
    }

    /// Only the host can ask Tailscale how it reaches this phone. Tailscale
    /// often starts on a relay and finds a better route within seconds.
    private func watchRoute(_ current: Connection) {
        current.routeTask?.cancel()
        current.routeLabel = nil
        guard current.host?.capabilities.route == true else { return }
        current.routeTask = Task { [weak self, weak current] in
            var wait = 3.0
            while true {
                try? await Task.sleep(for: .seconds(wait))
                guard !Task.isCancelled, let self, let current, self.connection === current else { return }
                _ = self.sendUdpMessage(["type": "route"])
                wait = 30
            }
        }
    }

    private func preferredUdpCodecs() -> [String] {
        UdpVideoRecovery.offer(compatible: compatibleUdpCodecs(), retrying: udpRecoveryCodecs)
    }

    private func compatibleUdpCodecs() -> [String] {
        CodecPreference.orderedCodecs(preference: codecPreference,
                                      hostCodecs: connection?.host?.capabilities.codecs ?? CodecPreference.efficiency)
            .filter { !udpRecovery.failedCodecs.contains($0) }
    }

    private func startUdpSession(_ current: Connection, host: HostInfo) throws {
        let message: [String: Any] = [
            "type": "udp-start",
            "codecs": preferredUdpCodecs(),
            "audio": host.audioAvailable,
        ]
        let data = try JSONSerialization.data(withJSONObject: message)
        current.socket.send(.string(String(decoding: data, as: UTF8.self))) { _ in }
        sessionLog.info("requested direct UDP session: codecs=\(self.preferredUdpCodecs().joined(separator: ","))")
    }

    private func activateUdpTransport(_ message: ServerMessage, _ current: Connection) throws {
        guard let port = message.port, let token = message.token,
              let hostAddr = message.address, !hostAddr.isEmpty,
              let negotiatedCodec = message.codec, preferredUdpCodecs().contains(negotiatedCodec),
              let udp = UdpTransport(host: hostAddr, port: port, tokenHex: token) else {
            throw ViewerError("Invalid UDP transport configuration from host.")
        }
        codec = negotiatedCodec
        udpRecovery.beginAttempt()
        let receiver = DCVideoReceiver(codec: VTDecoder.Codec(rawValue: negotiatedCodec))
        receiver.requestKeyframe = { [weak udp] in
            udp?.sendKeyframeRequest()
        }
        current.udpRepairEnabled = message.videoRepair == true
        if current.udpRepairEnabled {
            receiver.requestRepair = { [weak udp] sequence, missing in
                udp?.sendVideoRepair(sequence: sequence, missingParts: missing)
            }
        }
        receiver.onBuffer = { [weak self, weak current] buffer in
            self?.pixelMailbox.put(buffer)
            Task { @MainActor in
                guard let self, let current, self.connection === current else { return }
                self.markMediaLive(current, decodedFrames: 1)
            }
        }
        receiver.onPersistentFault = { [weak self, weak current] in
            Task { @MainActor in
                guard let self, let current, self.connection === current else { return }
                self.recoverUdpVideo(current, event: .decoderFault)
            }
        }
        receiver.onUnsupported = { [weak self, weak current] in
            Task { @MainActor in
                guard let self, let current, self.connection === current else { return }
                self.recoverUdpVideo(current, event: .unsupportedCodec)
            }
        }
        current.dcVideo = receiver
        current.udp = udp
        current.udpTokenHex = token

        let opusPlayer: OpusAudioPlayer? = (message.audio == true) ? OpusAudioPlayer() : nil
        current.opusPlayer = opusPlayer

        udp.onVideo = { [weak receiver] data in
            receiver?.receive(data)
        }
        udp.onRttUpdate = { [weak receiver] rttMs in
            receiver?.updateRttMs(rttMs)
        }
        udp.onAudio = { [weak opusPlayer] opus in
            opusPlayer?.receive(packet: opus)
        }
        udp.onGamepadFeedback = { [weak self, weak current] feedback in
            guard let self, let current, self.connection === current else { return }
            self.onGamepadFeedback?(feedback)
        }
        udp.onGamepadHaptics = { [weak self, weak current] frame in
            guard let self, let current, self.connection === current else { return }
            self.onGamepadHaptics?(frame)
        }
        udp.onConnected = { [weak self, weak current] in
            guard let self, let current, self.connection === current else { return }
            current.udpConnected = true
            self.syncDirectUdpSlot()
            self.timeout?.cancel()
            self.reconnectAttempts = 0
            self.transport = .udp
            current.udpMediaStartedAt = ProcessInfo.processInfo.systemUptime
            self.connectProgress.advance(to: .media, detail: "Direct UDP connected. Waiting for first frame…")
            sessionLog.info("direct UDP active: codec=\(negotiatedCodec) audio=\(message.audio == true) repair=\(current.udpRepairEnabled)")
            receiver.begin()
            opusPlayer?.start(enabled: self.audioEnabled)
            self.onControlOpen(current)
            self.watchRoute(current)
            if current.host?.offersDirectConnection == true {
                current.direct = DirectConnector(udp: udp) { [weak self, weak current] message in
                    guard let self, let current, self.connection === current else { return false }
                    return self.sendUdpMessage(message)
                }
                current.direct?.start()
            }
            self.onChange?()
        }
        udp.onRebound = { [weak self, weak current] in
            guard let self, let current, self.connection === current else { return }
            current.videoSilentSeconds = 0
            sessionLog.notice("UDP transport roamed seamlessly onto new interface")
            self.onChange?()
        }
        udp.onDisconnected = { [weak self, weak current] reason in
            guard let self, let current, self.connection === current else { return }
            sessionLog.error("direct UDP failed: \(reason)")
            self.recoverUdpVideo(current, event: .transportFailed)
        }
        udp.start()
    }

    func resetCodecFallback() {
        udpRecovery = UdpVideoRecovery()
        udpRecoveryCodecs = nil
    }

    private func recoverUdpVideo(_ current: Connection, event: UdpVideoRecovery.Event) {
        guard connection === current, current.udp != nil, let codec else { return }
        let action = udpRecovery.handle(event, codec: codec, candidates: compatibleUdpCodecs(),
                                        now: ProcessInfo.processInfo.systemUptime)
        switch action {
        case .keepStreaming:
            return
        case .retryUdp(let codecs):
            udpRecoveryCodecs = codecs
            sessionLog.notice("recovering UDP video: previous codec=\(codec) offered=\(self.preferredUdpCodecs().joined(separator: ","))")
            state = "Recovering video…"
            if let endpoint { connect(endpoint) }
        case .reconnect:
            fail("UDP connection lost.", current)
        case .stop:
            stop("Video could not recover. Reconnect or select another codec.")
        }
    }

    private func onControlOpen(_ current: Connection) {
        guard current.udpConnected else { return }
        _ = sendControlBytesFree([9, audioEnabled ? 1 : 0])
        if !current.sentDisplayQualityCap {
            current.sentDisplayQualityCap = true
            _ = setQuality(maxFps: maxFps, maxBitrateKbps: maxBitrateKbps)
        }
        guard statsTask == nil else { return }
        current.dcStatsAt = ProcessInfo.processInfo.systemUptime
        statsTask = Task { [weak self, weak current] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(500))
                guard !Task.isCancelled, let self, let current, self.connection === current else { return }
                await self.collectStats(current)
            }
        }
    }

    private func markMediaLive(_ current: Connection, decodedFrames: Int) {
        guard connection === current, decodedFrames > 0, connectProgress.stage != .live else { return }
        connectProgress.advance(to: .live, detail: "Live")
        state = "Live · \(current.host?.hostName ?? "nanoctl")"
        onChange?()
    }

    /// Reports real UDP reception to the host without changing the codec for loss.
    private func collectStats(_ current: Connection) async {
        guard connection === current, let receiver = current.dcVideo, let udp = current.udp else { return }
        let now = ProcessInfo.processInfo.systemUptime
        let elapsed = now - current.dcStatsAt
        // Keep the frame loss and decoder watchdog windows at one second.
        guard elapsed >= 1 else {
            udp.sendRttReport()
            return
        }
        // Controller callbacks also run on the main actor. Suspend while the
        // video queue drains reassembly, FEC and decoder work.
        let (status, link) = await receiver.collectStats()
        guard !Task.isCancelled, connection === current, current.dcVideo === receiver else { return }
        recoverUdpVideo(current, event: .decodedFrames(status.decoded))
        markMediaLive(current, decodedFrames: status.decoded)
        let wire = status.stats
        let (loss, _, frames, lost) = link
        udp.sendLinkStats(received: UInt32(clamping: frames), lost: UInt32(clamping: lost))
        let bitrateKbps = Int((Double(wire.bytes - current.dcStatsBytes) * 8 / elapsed / 1000).rounded())
        let fps = Int((Double(frames) / elapsed).rounded())
        current.dcStatsAt = now
        current.dcStatsBytes = wire.bytes
        var diagnostics = StreamDiagnostics(transport: "UDP", codec: status.codec?.rawValue ?? codec,
                                            fps: fps, bitrateKbps: bitrateKbps, rttMs: udp.rttMs,
                                            path: current.direct?.isActive == true ? "direct, outside tailnet"
                                                : endpoint?.usesTailnetMediaPath == true
                                                ? current.routeLabel ?? "tailnet" : "direct",
                                            lossPercent: loss * 100, decoder: "VideoToolbox", dropped: status.dropped)
        if status.width > 0, status.height > 0 { diagnostics.resolution = "\(status.width)×\(status.height)" }
        let prefix = current.id?.split(separator: "-").first
        let session = prefix.flatMap { $0.count == 8 ? UInt32($0, radix: 16) : nil }
        let metrics: [String: Int] = [
            "fed": Int(wire.fed), "decoded": Int(status.decoded),
            "keyframe_requests": Int(wire.kfRequests), "kbps": bitrateKbps,
            "width": Int(status.width), "height": Int(status.height),
            "lost_in_window": Int(lost), "fec_recovered": Int(wire.fecRecovered),
        ].merging(ProcessUsage.metrics()) { value, _ in value }
        var row: [String: Any] = [
            "schema": 1, "event": "viewer.video", "metrics": metrics,
            "epoch_ms": Int(Date().timeIntervalSince1970 * 1000),
            "elapsed_ms": Int((now - sampleStart) * 1000),
        ]
        row["session"] = session
        if let data = try? JSONSerialization.data(withJSONObject: row) {
            if recentSamples.count == 60 { recentSamples.removeFirst() }
            recentSamples.append(String(decoding: data, as: UTF8.self))
        }
        FlightRecorder.shared.record(cat: "session", event: "session.sample", fields: ["sample": row])
        statsLine = diagnostics.overlayText
        onChange?()
        directUdpSlot.flushGamepadSamples()
        let stream = statsLine.replacingOccurrences(of: "\n", with: " · ")
        AppLog.shared.add(category: "video", level: "info", message:
            "\(stream) window_ms=\(Int(elapsed * 1000)) lost=\(lost) gaps=\(wire.gaps) kf=\(wire.kfRequests) " +
            "fec_recovered=\(wire.fecRecovered) fed=\(wire.fed) decoded=\(status.decoded) decode_us \(status.decodeTimes.summary)")
        let messagesDelta = wire.msgs - current.lastVideoMessages
        let fedDelta = wire.fed - current.lastVideoFed
        let decodedDelta = status.decoded - current.lastVideoDecoded
        current.lastVideoMessages = wire.msgs
        current.lastVideoFed = wire.fed
        current.lastVideoDecoded = status.decoded
        current.videoSilentSeconds = messagesDelta == 0 ? current.videoSilentSeconds + elapsed : 0
        let receivingVideo = fedDelta > 0 || Double(messagesDelta) > 20 * elapsed
        current.decoderStallSeconds = decodedDelta == 0 && receivingVideo
            ? current.decoderStallSeconds + elapsed : 0
        if current.videoSilentSeconds >= 8.0 {
            recoverUdpVideo(current, event: .mediaStalled)
        } else if udpRecovery.awaitingDecoderRecovery {
            recoverUdpVideo(current, event: .decoderFault)
        } else if current.decoderStallSeconds >= 8.0
            || (status.decoded == 0 && current.udpMediaStartedAt.map {
                now - $0 >= 8
            } == true) {
            recoverUdpVideo(current, event: .mediaStalled)
        }
    }

}

private final class NoRedirects: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}

@MainActor
final class Connection {
    var socket: URLSessionWebSocketTask
    var id: String?
    var host: HostInfo?
    var dcVideo: DCVideoReceiver?
    var udp: UdpTransport?
    var direct: DirectConnector?
    var routeLabel: String?
    var routeTask: Task<Void, Never>?
    var udpTokenHex: String?
    var udpConnected = false
    var udpRepairEnabled = false
    var resumePolicy = ControlResumePolicy()
    var resumeSocket: URLSessionWebSocketTask?
    var resumeRetryTask: Task<Void, Never>?
    var resumeDeadlineTask: Task<Void, Never>?
    var resumeTask: Task<Void, Never>?
    var gamepadProbeTask: Task<Void, Never>?
    var gamepadProbeAt: Date?
    var opusPlayer: OpusAudioPlayer?
    var udpMediaStartedAt: TimeInterval?
    var sentDisplayQualityCap = false
    var lastVideoMessages = 0
    var lastVideoFed = 0
    var lastVideoDecoded = 0
    var dcStatsAt = ProcessInfo.processInfo.systemUptime
    var dcStatsBytes = 0
    var videoSilentSeconds: TimeInterval = 0
    var decoderStallSeconds: TimeInterval = 0
    var lastProgress = Date()
    var supportsInputRecovery: Bool {
        host?.capabilities.sequencedInput == true && host?.capabilities.sequencedInputRecovery == true
    }
    /// Both receive callbacks and send failures use this gate. A retiring
    /// socket cannot end a session while its replacement is being accepted.
    func acceptsControlMessages(from socket: URLSessionWebSocketTask) -> Bool {
        self.socket === socket && !resumePolicy.isRecovering
    }

    func acceptControlResume(
        _ newSocket: URLSessionWebSocketTask,
        releasePayload: Data = Data([7]),
        resetHeldInput: () -> Void,
        sendRelease: (URLSessionWebSocketTask, Data) async throws -> Void = { socket, payload in
            let release = try JSONSerialization.data(withJSONObject: [
                "type": "udp-control", "base64": payload.base64EncodedString(),
            ])
            try await socket.send(.string(String(decoding: release, as: UTF8.self)))
        }
    ) async throws {
        guard resumeSocket === newSocket, resumePolicy.isRecovering else { throw CancellationError() }
        resetHeldInput()
        try await sendRelease(newSocket, releasePayload)
        try Task.checkCancellation()
        // Stop, reconnect, or the overall resume deadline can win during send.
        guard resumeSocket === newSocket else { throw CancellationError() }
        socket = newSocket
        resumeSocket = nil
        resumeDeadlineTask?.cancel()
        resumeDeadlineTask = nil
        resumePolicy = ControlResumePolicy()
    }

    init(socket: URLSessionWebSocketTask) { self.socket = socket }
}
