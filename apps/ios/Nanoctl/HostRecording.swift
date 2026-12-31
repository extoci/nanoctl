import Foundation
import UIKit

private let recordingLog = AppLogger(subsystem: "ai.nanoctl.viewer", category: "recording")

/// The phone half of a recording that the host started. The host says when
/// recording starts and stops. Afterwards the phone sends its events, and the
/// host saves both sides in one file.
@MainActor
final class HostRecording {
    private var id: UInt64?
    var isActive: Bool { id != nil }

    func begin(_ id: UInt64, host: HostInfo?) {
        FlightRecorder.shared.setEnabled(true)
        // A reconnect repeats the start message. Keep using the same file.
        guard self.id != id else { return }
        self.id = id
        FlightRecorder.shared.startNewFile()
        FlightRecorder.recordPowerState()
        // The hello came before this file, so repeat what it said about the host.
        if let host {
            FlightRecorder.shared.record(cat: "session", event: "session.host", fields: host.logFields)
        }
        recordingLog.info("host recording started")
    }

    /// Uploading waits until recording ends, so it cannot slow down the stream
    /// it measured.
    func end(base: URL?, network: URLSession) {
        guard let id else { return }
        self.id = nil
        guard let base else { return }
        let background = BackgroundWork(name: "Send recording to host")
        Task {
            do {
                try await Self.upload(id: id, to: base, network: network)
                recordingLog.info("recording sent to the host")
            } catch {
                recordingLog.error("could not send the recording: \(error.localizedDescription)")
            }
            background.finish()
        }
    }

    private nonisolated static func upload(id: UInt64, to base: URL, network: URLSession) async throws {
        let url = base.appending(path: "v1/diagnostics/client-log")
        let files = await FlightRecorder.shared.currentFiles()
        let offset = try await clockOffset(url: url, network: network)
        var chunks = LineChunks(files: files)
        while let chunk = try chunks.next() {
            try await send(header(id: id, offset: offset, done: false) + chunk, to: url, network: network)
        }
        try await send(header(id: id, offset: offset, done: true), to: url, network: network)
    }

    nonisolated static func header(id: UInt64, offset: Int64, done: Bool) -> Data {
        Data("{\"recording\":\(id),\"offset_ms\":\(offset),\"done\":\(done)}\n".utf8)
    }

    /// Host time minus phone time. The fastest of a few round trips has the
    /// smallest error, at most half its duration.
    private nonisolated static func clockOffset(url: URL, network: URLSession) async throws -> Int64 {
        struct HostClock: Decodable { let epochMs: Int64 }
        var best: (roundTrip: Int64, offset: Int64)?
        for _ in 0..<5 {
            let sent = FlightRecorder.shared.epochMsNow()
            let data = try await send(Data(), to: url, network: network)
            let received = FlightRecorder.shared.epochMsNow()
            let host = try JSONDecoder().decode(HostClock.self, from: data).epochMs
            let roundTrip = received - sent
            if best == nil || roundTrip < best!.roundTrip {
                best = (roundTrip, host - (sent + received) / 2)
            }
        }
        return best?.offset ?? 0
    }

    @discardableResult
    private nonisolated static func send(_ body: Data, to url: URL, network: URLSession) async throws -> Data {
        var request = URLRequest(url: url, timeoutInterval: 15)
        request.httpMethod = "POST"
        request.setValue("text/plain; charset=utf-8", forHTTPHeaderField: "Content-Type")
        var attempt = 0
        while true {
            attempt += 1
            do {
                let (data, response) = try await network.upload(for: request, from: body)
                let status = (response as? HTTPURLResponse)?.statusCode ?? 0
                guard status == 200 else { throw ViewerError("The host answered HTTP \(status).") }
                return data
            } catch let error as URLError where attempt < 3 && error.code != .cancelled {
                try await Task.sleep(for: .seconds(attempt))
            }
        }
    }
}

/// A finished recording on the host, with both sides in it.
struct SavedRecording: Decodable, Identifiable, Equatable {
    let id: UInt64
    let name: String
    let bytes: Int64

    var started: Date { Date(timeIntervalSince1970: Double(id) / 1_000) }
    /// Built here, so the host cannot choose where the file goes.
    var fileName: String { "nanoctl-dump-\(id).jsonl" + (name.hasSuffix(".gz") ? ".gz" : "") }
}

struct SavedRecordings: Decodable, Equatable {
    /// The host is still writing the newest one.
    let saving: Bool
    let recordings: [SavedRecording]

    static func list(base: URL, network: URLSession) async throws -> SavedRecordings {
        try JSONDecoder().decode(SavedRecordings.self, from: try await get("", base: base, network: network))
    }

    /// Comes in parts, so a dropout costs one part and not the whole file.
    static func download(_ recording: SavedRecording, base: URL, network: URLSession,
                         progress: @escaping @MainActor (Double) -> Void) async throws -> URL {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let url = folder.appending(path: recording.fileName)
        try Data().write(to: url, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        let file = try FileHandle(forWritingTo: url)
        do {
            var received: Int64 = 0
            while true {
                let part = try await get("/\(recording.id)/\(received)", base: base, network: network)
                if part.isEmpty { break }
                try file.write(contentsOf: part)
                received += Int64(part.count)
                await progress(min(1, Double(received) / Double(max(1, recording.bytes))))
            }
            try file.close()
            guard received == recording.bytes else { throw ViewerError("The recording is incomplete.") }
            return url
        } catch {
            try? file.close()
            remove(url)
            throw error
        }
    }

    static func remove(_ url: URL) {
        guard url.deletingLastPathComponent().lastPathComponent == folder.lastPathComponent else { return }
        try? FileManager.default.removeItem(at: url)
    }

    private static var folder: URL {
        FileManager.default.temporaryDirectory.appending(path: "NanoctlRecordings", directoryHint: .isDirectory)
    }

    private static func get(_ path: String, base: URL, network: URLSession) async throws -> Data {
        let request = URLRequest(url: base.appending(path: "v1/diagnostics/recordings\(path)"), timeoutInterval: 30)
        var attempt = 0
        while true {
            attempt += 1
            do {
                let (data, response) = try await network.data(for: request)
                let status = (response as? HTTPURLResponse)?.statusCode ?? 0
                guard status == 200 else { throw ViewerError("The host answered HTTP \(status).") }
                return data
            } catch let error as URLError where attempt < 5 && error.code != .cancelled {
                try await Task.sleep(for: .seconds(attempt))
            }
        }
    }
}

/// Reads log files in pieces that end at a line break and fit one request.
struct LineChunks {
    private var files: ArraySlice<URL>
    private var handle: FileHandle?
    private var pending = Data()
    private let size: Int

    init(files: [URL], size: Int = 512 * 1024) {
        self.files = files[...]
        self.size = size
    }

    mutating func next() throws -> Data? {
        while true {
            if pending.count >= size, let end = pending.lastIndex(of: 0x0A) {
                return take(through: end)
            }
            if handle == nil {
                guard let file = files.popFirst() else {
                    guard let end = pending.lastIndex(of: 0x0A) else { return nil }
                    return take(through: end)
                }
                handle = try FileHandle(forReadingFrom: file)
            }
            if let data = try handle?.read(upToCount: size / 2), !data.isEmpty {
                pending.append(data)
            } else {
                try handle?.close()
                handle = nil
            }
        }
    }

    private mutating func take(through end: Data.Index) -> Data {
        let chunk = Data(pending[...end])
        pending = Data(pending[(end + 1)...])
        return chunk
    }
}

@MainActor
private final class BackgroundWork {
    private var identifier = UIBackgroundTaskIdentifier.invalid

    init(name: String) {
        identifier = UIApplication.shared.beginBackgroundTask(withName: name) { [weak self] in
            Task { @MainActor in self?.finish() }
        }
    }

    func finish() {
        guard identifier != .invalid else { return }
        UIApplication.shared.endBackgroundTask(identifier)
        identifier = .invalid
    }
}
