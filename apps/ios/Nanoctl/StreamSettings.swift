import Foundation

struct HostStreamSettings: Codable, Equatable {
    var codec: String
    var maxFps: Int?
    var maxBitrateKbps: Int?
}

/// Frame-rate choices worth exposing for a display. Sixty and thirty remain
/// useful even on ProMotion hardware; the display maximum is added exactly
/// once so a 120Hz device gets an explicit 120fps choice.
func streamFrameRateOptions(displayMaximum: Int) -> [Int] {
    Array(Set([30, 60, displayMaximum])).sorted(by: >)
}

enum StreamPreset: String, CaseIterable {
    case quality
    case balanced
    case custom

    var label: String {
        switch self {
        case .quality: return "Quality"
        case .balanced: return "Balanced · 60 fps"
        case .custom: return "Custom"
        }
    }

    var maxFps: Int? {
        self == .balanced ? 60 : nil
    }

    static func infer(maxFps: Int?, maxBitrateKbps: Int?) -> StreamPreset {
        guard maxBitrateKbps == nil else { return .custom }
        return allCases.first { $0 != .custom && $0.maxFps == maxFps } ?? .custom
    }

    static func selectablePresets(current: StreamPreset) -> [StreamPreset] {
        allCases.filter { $0 != .custom || current == .custom }
    }
}

/// Per-host stream preferences. Hosts differ too much for one global cap to
/// be the right answer: a desktop on the same tailnet can use high bitrate
/// while a remote or thermally constrained machine needs a lower ceiling.
struct StreamSettingsStore {
    private static let storageKey = "hostStreamSettings"

    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

    func settings(for hostKey: String) -> HostStreamSettings? {
        all()[hostKey]
    }

    func save(_ settings: HostStreamSettings, for hostKey: String) {
        var stored = all()
        stored[hostKey] = settings
        guard let data = try? JSONEncoder().encode(stored) else { return }
        defaults.set(data, forKey: Self.storageKey)
    }

    private func all() -> [String: HostStreamSettings] {
        guard let data = defaults.data(forKey: Self.storageKey),
              let stored = try? JSONDecoder().decode([String: HostStreamSettings].self, from: data) else {
            return [:]
        }
        return stored
    }
}

/// Persisted opt-in toggle for the full-session JSONL flight recorder.
enum FlightRecorderSettings {
    private static let enabledKey = "flightRecorderEnabled"

    static var isEnabled: Bool {
        get { UserDefaults.standard.bool(forKey: enabledKey) }
        set { UserDefaults.standard.set(newValue, forKey: enabledKey) }
    }
}
