import Foundation

enum ConnectStage: Int, CaseIterable {
    case signaling = 0
    case networking = 1
    case media = 2
    case live = 3

    var label: String {
        switch self {
        case .signaling: return "Signaling"
        case .networking: return "Networking"
        case .media: return "Media"
        case .live: return "Live"
        }
    }
}

/// User-facing connection progress. Unlike the historical free-form status,
/// the failing stage is preserved while a retry is scheduled so the UI can
/// explain what broke instead of restarting a vague spinner.
struct ConnectProgress: Equatable {
    var stage = ConnectStage.signaling
    var detail = "Contacting host…"
    var failure: String?
    var failureHint: String?

    mutating func advance(to stage: ConnectStage, detail: String) {
        guard stage.rawValue >= self.stage.rawValue else { return }
        self.stage = stage
        self.detail = detail
        failure = nil
        failureHint = nil
    }

    mutating func fail(_ reason: String, httpStatus: Int? = nil) {
        failure = reason
        failureHint = Self.hint(for: reason, httpStatus: httpStatus)
        detail = reason
    }

    static func hint(for reason: String, httpStatus: Int? = nil) -> String {
        let text = reason.lowercased()
        if httpStatus == 401 || httpStatus == 403
            || text.contains("http 401") || text.contains("http 403")
            || text.contains("forbidden") || text.contains("unauthorized")
            || text.contains("not allowed") || text.contains("access denied") {
            return "Sign both devices into the same Tailscale network and check your tailnet ACLs."
        }
        if text.contains("protocol") {
            return "Update nanoctl on both this device and the host."
        }
        if text == "update the host to a version that supports native udp streaming." {
            return "Update the host to a newer nanoctl build that supports native UDP streaming."
        }
        if text.contains("decoder") {
            return "The app will retry with a more compatible codec automatically."
        }
        if text.contains("host shut down") || text.contains("host ended") {
            return "Start the host agent again, then reconnect."
        }
        if text.contains("certificate") || text.contains("ssl") || text.contains("tls")
            || text.contains("secure connection") {
            return "Verify the host's HTTPS certificate and Tailscale MagicDNS address."
        }
        if text.contains("hostname could not be found") || text.contains("cannot find host")
            || text.contains("specified hostname") || text.contains("dns") {
            return "Check the host address and make sure Tailscale is connected on this device."
        }
        if text.contains("internet connection appears to be offline") || text.contains("not connected to the internet")
            || text.contains("timed out") {
            return "Check Wi-Fi or cellular data and make sure Tailscale is connected."
        }
        if text.contains("did not establish") {
            return "Check that the host is online, nanoctl is running, and Tailscale is connected."
        }
        if text.contains("could not connect") {
            return "Check that the host is online and nanoctl is running, then try again."
        }
        if text.contains("connection lost") || text.contains("network connection was lost") {
            return "The network path dropped. If this repeats, check Wi-Fi and Tailscale or lower the stream bitrate."
        }
        return "If this repeats, copy the debug log and compare versions on both sides."
    }
}
