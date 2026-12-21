import Foundation
import OSLog
import SwiftUI
import UIKit

/// In-memory ring buffer mirroring everything the app logs, so a user can
/// read or export debug logs on-device without a Mac attached. Entries cover
/// the current process run and survive host disconnects/reconnects.
final class AppLog: @unchecked Sendable {
    struct Entry: Sendable {
        let date: Date
        let category: String
        let level: String
        let message: String

        var line: String {
            let stamp = Self.formatter.string(from: date)
            return "\(stamp) [\(category)] \(level): \(message)"
        }

        private static let formatter: DateFormatter = {
            let formatter = DateFormatter()
            formatter.dateFormat = "HH:mm:ss.SSS"
            return formatter
        }()
    }

    static let shared = AppLog()

    private let lock = NSLock()
    private var ring: [Entry] = []
    private var oldest = 0
    private let capacity = 2_000
    // Keep a small history of important events once periodic samples push
    // them out of the recent log. Every entry here predates the whole ring.
    private var earlierEvents: [Entry] = []
    private let eventCapacity = 128

    func add(category: String, level: String, message: String) {
        lock.lock()
        defer { lock.unlock() }
        let entry = Entry(date: Date(), category: category, level: level, message: message)
        guard ring.count == capacity else {
            ring.append(entry)
            return
        }
        let evicted = ring[oldest]
        if evicted.category == "session" || evicted.level == "warning" || evicted.level == "error" {
            if earlierEvents.count == eventCapacity { earlierEvents.removeFirst() }
            earlierEvents.append(evicted)
        }
        ring[oldest] = entry
        oldest = (oldest + 1) % capacity
    }

    func entries() -> [Entry] {
        lock.lock()
        defer { lock.unlock() }
        var snapshot = earlierEvents
        snapshot.reserveCapacity(earlierEvents.count + ring.count)
        snapshot.append(contentsOf: ring[oldest...])
        snapshot.append(contentsOf: ring[..<oldest])
        return snapshot
    }

    func text() -> String {
        entries().map(\.line).joined(separator: "\n")
    }
}

/// Drop-in replacement for `Logger` mirroring every message into `AppLog`.
/// Messages are plain strings: Swift only allows os_log privacy interpolation
/// in direct Logger calls, and this app's log content carries no secrets.
struct AppLogger: Sendable {
    let category: String
    private let logger: Logger

    init(subsystem: String, category: String) {
        self.category = category
        logger = Logger(subsystem: subsystem, category: category)
    }

    private func forward(_ level: OSLogType, _ name: String, _ message: String) {
        AppLog.shared.add(category: category, level: name, message: message)
        if (name == "warning" || name == "error") && FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "log", event: "log.\(name)", fields: [
                "category": category,
                "message": message,
            ])
        }
        logger.log(level: level, "\(message, privacy: .public)")
    }

    func debug(_ message: String) { forward(.debug, "debug", message) }
    func info(_ message: String) { forward(.info, "info", message) }
    func notice(_ message: String) { forward(.default, "notice", message) }
    func warning(_ message: String) { forward(.error, "warning", message) }
    func error(_ message: String) { forward(.error, "error", message) }
}

struct DebugReport: Identifiable {
    let id = UUID()
    let client: String
    let host: String
    var failure: String? = nil

    var text: String {
        "# nanoctl iOS client\n\(client)\n\n# Host\n\(failure ?? host)\n"
    }

    static func collect(client: String, base: URL?, network: URLSession) async -> DebugReport {
        func unavailable(_ reason: String) -> DebugReport {
            DebugReport(client: client, host: "", failure: "Host unavailable (\(reason))")
        }
        guard let base else { return unavailable("no recent connection") }
        let request = URLRequest(url: base.appending(path: "v1/debug"), timeoutInterval: 5)
        do {
            let (data, response) = try await network.data(for: request)
            guard let http = response as? HTTPURLResponse else { return unavailable("invalid response") }
            guard http.statusCode == 200 else { return unavailable("HTTP \(http.statusCode)") }
            guard let host = String(data: data, encoding: .utf8), host.hasPrefix("# nanoctl debug report") else {
                return unavailable("invalid report")
            }
            return DebugReport(client: client, host: host)
        } catch {
            return unavailable((error as? URLError)?.code == .timedOut ? "timeout" : "connection failed")
        }
    }
}

// MARK: - Viewer

struct DebugLogView: View {
    let desktop: Desktop
    @State private var text = ""
    @State private var exportTask: Task<Void, Never>?
    @State private var share: DebugReport?
    @State private var result: String?
    @State private var copied = false
    @State private var resetCopyTask: Task<Void, Never>?
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                FlightRecorderControlSection(session: desktop.session)
                Text(result ?? "Copy or share iOS and host logs together. Reports may include names and IP addresses.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .padding(.horizontal)
                    .padding(.bottom, 8)
                Divider()
                ScrollView {
                    VStack(alignment: .leading, spacing: 10) {
                        Text(BuildInfo.versionLine)
                            .font(.system(.caption, design: .monospaced).weight(.semibold))
                            .foregroundStyle(.secondary)
                            .textSelection(.enabled)
                        Text(text.isEmpty ? "No log entries yet." : text)
                            .font(.system(.caption2, design: .monospaced))
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .padding()
                }
                .defaultScrollAnchor(.bottom)
            }
            .navigationTitle("Debug logs")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button("Done") {
                        NanoHaptics.selection()
                        dismiss()
                    }
                }
                ToolbarItemGroup(placement: .topBarTrailing) {
                    if exportTask != nil {
                        ProgressView().accessibilityLabel("Collecting debug logs")
                    } else {
                        Button { export(copy: true) } label: {
                            Image(systemName: copied ? "checkmark" : "doc.on.doc")
                                .contentTransition(.symbolEffect(.replace))
                        }
                        .accessibilityLabel(copied ? "Copied debug logs" : "Copy debug logs")
                        Button { export(copy: false) } label: {
                            Image(systemName: "square.and.arrow.up")
                        }
                        .accessibilityLabel("Share debug logs")
                    }
                }
            }
        }
        .presentationDragIndicator(.visible)
        .sheet(item: $share) { DiagnosticsShareSheet(item: $0.text) }
        .onAppear { text = AppLog.shared.text() }
        .onDisappear {
            exportTask?.cancel()
            resetCopyTask?.cancel()
        }
    }

    private func export(copy: Bool) {
        resetCopyTask?.cancel()
        copied = false
        result = "Collecting iOS and host logs…"
        exportTask = Task {
            defer { exportTask = nil }
            let report = await desktop.session.debugReport(controllers: desktop.gamepad.statuses)
            guard !Task.isCancelled else { return }
            let contents = report.failure.map { "iOS logs only. \($0)" } ?? "iOS and host logs"
            if copy {
                UIPasteboard.general.string = report.text
                NanoHaptics.notify(.success)
                copied = true
                result = "Copied \(contents)"
            } else {
                result = contents
                share = report
            }
            resetCopyTask = Task {
                try? await Task.sleep(for: .seconds(4))
                guard !Task.isCancelled else { return }
                copied = false
                result = nil
            }
        }
    }
}
