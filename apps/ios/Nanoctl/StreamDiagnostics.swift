import Foundation

/// Compact, operator-oriented stream measurements shown in the stats overlay.
struct StreamDiagnostics: Equatable {
    var transport: String
    var codec: String? = nil
    var resolution: String? = nil
    var fps: Int? = nil
    var bitrateKbps: Int? = nil
    var rttMs: Double? = nil
    var path: String? = nil
    var lossPercent: Double? = nil
    var decoder: String? = nil
    var dropped: Int? = nil

    var overlayText: String {
        let video = [transport, codec, resolution, fps.map { "\($0)fps" }]
            .compactMap { $0 }.joined(separator: " · ")
        let network = [
            bitrateKbps.map { Self.bitrateLabel(kbps: $0) },
            rttMs.map { Self.rttLabel(ms: $0) },
            path,
            lossPercent.map { "loss \(String(format: "%.1f", $0))%" }
        ].compactMap { $0 }.joined(separator: " · ")
        let decode = [decoder, dropped.map { "drop \($0)" }]
            .compactMap { $0 }.joined(separator: " · ")
        return [video, network, decode].filter { !$0.isEmpty }.joined(separator: "\n")
    }

    static func pathLabel(localType: String?, remoteType: String?, networkType: String?, tailnet: Bool) -> String? {
        var parts: [String] = []
        if tailnet { parts.append("tailnet") }
        if let networkType, networkType != "unknown" { parts.append(networkType) }
        if let localType, let remoteType {
            let route = localType == "relay" || remoteType == "relay" ? "relay" : "direct"
            parts.append("\(route) \(localType)→\(remoteType)")
        }
        return parts.isEmpty ? nil : parts.joined(separator: " ")
    }

    static func rttLabel(ms: Double) -> String {
        ms < 1 ? "<1ms RTT" : "\(Int(ms.rounded()))ms RTT"
    }

    static func bitrateLabel(kbps: Int) -> String {
        if kbps >= 1000 {
            return "\(String(format: "%.1f", Double(kbps) / 1000)) Mbps"
        }
        return "\(kbps) kbps"
    }

}

/// Fixed-size aggregates for the current stats interval. Keep samples on the
/// owner's existing queue or under its lock, and format only at drain time.
struct SampleWindow {
    private(set) var count = 0
    private var total = 0
    private var maximum = 0

    mutating func add(_ value: Int) {
        count += 1
        total += value
        maximum = max(maximum, value)
    }

    var summary: String {
        count == 0 ? "n=0" : "n=\(count) avg=\(total / count) max=\(maximum)"
    }

    mutating func drain() -> SampleWindow {
        defer { self = SampleWindow() }
        return self
    }
}

struct GamepadSamples {
    private var payloadBytes = SampleWindow()
    private var full = 0
    private var repeats = 0
    private var failed = 0
    private var lastReport: GamepadMessage?
    private var sampleSequence: UInt8 = 0

    mutating func record(_ report: GamepadMessage, sequence: UInt8, bytes: Int, sparse: Bool, accepted: Bool) {
        guard accepted else {
            failed += 1
            return
        }
        payloadBytes.add(bytes)
        if !sparse { full += 1 }
        if report == lastReport {
            repeats += 1
        } else {
            lastReport = report
            sampleSequence = sequence
        }
    }

    var summary: String? {
        guard payloadBytes.count > 0 || failed > 0 else { return nil }
        var line = "gamepad payload_bytes \(payloadBytes.summary) full=\(full) unchanged=\(repeats) rejected=\(failed)"
        if let lastReport {
            line += " sample_seq=\(sampleSequence) [slot,buttons,lt,rt,lx,ly,rx,ry]=\(lastReport.pads)"
        }
        return line
    }

    mutating func flush() {
        guard let summary else { return }
        AppLog.shared.add(category: "input", level: "info", message: summary)
        // Counts only. A recording must show whether the phone saw the controller move.
        FlightRecorder.shared.record(cat: "input", event: "input.gamepad_window", fields: [
            "reports": payloadBytes.count, "unchanged": repeats, "rejected": failed,
        ])
        self = GamepadSamples()
    }
}
