import Foundation

private let directLog = AppLogger(subsystem: "ai.nanoctl.viewer", category: "direct")

/// Decides when to look for a direct path, and moves the session onto it only
/// when it is faster than Tailscale. Runs only when the host has the
/// `direct-connection` Lab on.
@MainActor
final class DirectConnector {
    static let lab = "direct-connection"
    /// Tailscale often starts on a relay and finds its own path within seconds.
    private static let firstDelay = 4.0
    private static let answerTimeout = 8.0
    private static let maxLosses = 3

    private let udp: UdpTransport
    private let token: UInt64
    private let send: ([String: Any]) -> Bool
    private var task: Task<Void, Never>?
    private var path: DirectPath?
    private var attempt: UInt64 = 0
    private var failures = 0
    private var losses = 0
    private var rechecked = false
    private var tailscaleRtts: [Double] = []
    private(set) var isActive = false

    init?(udp: UdpTransport, send: @escaping ([String: Any]) -> Bool) {
        guard let token = UInt64(udp.tokenHex, radix: 16) else { return nil }
        self.udp = udp
        self.token = token
        self.send = send
        udp.onDirectLost = { [weak self] in self?.lost() }
    }

    func start() { schedule(after: Self.firstDelay) }

    /// Addresses from the old network are useless. The transport is already
    /// back on Tailscale.
    func networkChanged() {
        reset()
        failures = 0
        losses = 0
        rechecked = false
        schedule(after: Self.firstDelay)
    }

    func stop() {
        reset()
        udp.onDirectLost = nil
    }

    private func reset() {
        task?.cancel()
        task = nil
        path?.stop()
        path = nil
        isActive = false
        // Late answers and events belong to the attempt that just ended.
        attempt += 1
    }

    private func schedule(after seconds: Double) {
        task?.cancel()
        task = Task { [weak self] in
            try? await Task.sleep(for: .seconds(seconds))
            guard !Task.isCancelled else { return }
            await self?.run()
        }
    }

    private func run() async {
        attempt += 1
        let current = attempt
        tailscaleRtts = []
        var message: [String: Any] = ["type": "direct-start", "id": current]
        // Some networks reach different servers from different addresses. Ask
        // the second provider only after the first was not enough.
        if failures > 0 { message["fallback"] = true }
        guard send(message) else { return schedule(after: 2) }
        directLog.info("looking for a direct path (attempt \(failures + 1))")
        let deadline = Date().addingTimeInterval(Self.answerTimeout)
        while !Task.isCancelled, attempt == current, !isActive {
            if let rtt = udp.rttMs { tailscaleRtts.append(rtt) }
            if path == nil, Date() > deadline { return failed("the PC did not answer") }
            try? await Task.sleep(for: .milliseconds(250))
        }
    }

    func receive(_ message: ServerMessage) {
        guard message.id == attempt, path == nil, !isActive else { return }
        if let reason = message.reason {
            guard reason == "already-direct" else { return failed(reason) }
            reset()
            directLog.info("Tailscale already has a direct path")
            // It can still fall back to a relay soon after connecting.
            if !rechecked {
                rechecked = true
                schedule(after: 30)
            }
            return
        }
        let current = attempt
        let ask = failures > 0
            ? (DirectPath.Server.cloudflare + DirectPath.Server.google, [])
            : (DirectPath.Server.cloudflare, DirectPath.Server.google)
        guard let key = message.key.flatMap({ Data(base64Encoded: $0) }),
              let path = DirectPath(token: token, key: key,
                                    hosts: (message.addresses ?? []).compactMap { DirectAddress($0) },
                                    servers: ask.0, fallbackServers: ask.1,
                                    onEvent: { [weak self] event in self?.handle(event, attempt: current) })
        else { return failed("invalid answer") }
        self.path = path
        path.start()
    }

    private func handle(_ event: DirectPath.Event, attempt: UInt64) {
        guard attempt == self.attempt, path != nil else { return }
        switch event {
        case .addresses(let addresses):
            _ = send(["type": "direct-addresses", "id": attempt, "addresses": addresses])
        case .failed(let reason):
            isActive ? lost() : failed(reason)
        case .ready(let port, let rttMs):
            let tailscale = Self.median(tailscaleRtts)
            let label = tailscale.map { "\(Int($0)) ms" } ?? "unknown"
            guard Self.isWorthMoving(directMs: rttMs, tailscaleMs: tailscale) else {
                reset()
                directLog.notice("staying on Tailscale: direct \(Int(rttMs)) ms, Tailscale \(label)")
                return
            }
            directLog.notice("moving to the direct path: direct \(Int(rttMs)) ms, Tailscale \(label)")
            isActive = true
            udp.rebind(reason: "direct-path", via: port)
        }
    }

    private func failed(_ reason: String) {
        reset()
        failures += 1
        directLog.notice("no direct path: \(reason)")
        if failures < 2 { schedule(after: 1) }
    }

    private func lost() {
        guard path != nil else { return }
        reset()
        failures = 0
        losses += 1
        directLog.notice("direct path lost; back on Tailscale")
        if losses <= Self.maxLosses { schedule(after: 5 * Double(losses)) }
    }

    nonisolated static func median(_ values: [Double]) -> Double? {
        values.isEmpty ? nil : values.sorted()[values.count / 2]
    }

    /// A small gain is not worth the brief picture refresh of a move.
    nonisolated static func isWorthMoving(directMs: Double, tailscaleMs: Double?) -> Bool {
        guard let tailscaleMs else { return true }
        return directMs < tailscaleMs * 0.9
    }
}
