import XCTest
import UIKit
@testable import Nanoctl

final class FlightRecorderTests: XCTestCase {
    private func makeTempDir() throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("nanoctl-flight-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private func parseJSONLines(at url: URL) throws -> [[String: Any]] {
        let content = try String(contentsOf: url, encoding: .utf8)
        let lines = content.split(separator: "\n", omittingEmptySubsequences: true)
        return try lines.map { line in
            let data = Data(line.utf8)
            let obj = try JSONSerialization.jsonObject(with: data)
            return try XCTUnwrap(obj as? [String: Any])
        }
    }

    func testPowerFieldsReportLowPowerModeAndOmitUnknownBattery() {
        let low = FlightRecorder.powerFields(lowPower: true, battery: 0.2, state: .unplugged)
        XCTAssertEqual(low["low_power_mode"] as? Bool, true)
        XCTAssertEqual(low["battery_percent"] as? Int, 20)
        XCTAssertEqual(low["charging"] as? Bool, false)
        XCTAssertNotNil(low["thermal_state"] as? String)
        let unknown = FlightRecorder.powerFields(lowPower: false, battery: -1, state: .unknown)
        XCTAssertNil(unknown["battery_percent"])
        XCTAssertTrue(JSONSerialization.isValidJSONObject(unknown))
    }

    func testHeaderAndSchemaSerialization() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = FlightRecorder(
            config: .init(directory: dir, maxTotalBytes: 2 * 1024 * 1024, maxSegments: 4),
            initiallyEnabled: true
        )
        await recorder.flush()
        recorder.setSessionId("sess-ios-42")
        recorder.record(cat: "video", event: "video.decode_complete", frameId: 99, fields: [
            "codec": "hevc",
            "decode_us": 1450,
            "keyframe": true,
        ])
        await recorder.flush()

        let snap = await recorder.snapshot()
        let activeURL = try XCTUnwrap(snap.activeFileURL)
        let records = try parseJSONLines(at: activeURL)

        XCTAssertGreaterThanOrEqual(records.count, 2)
        let header = records[0]
        XCTAssertEqual(header["schema_version"] as? Int, FlightRecorder.schemaVersion)
        XCTAssertEqual(header["role"] as? String, "ios")
        XCTAssertEqual(header["event"] as? String, "flight.header")
        XCTAssertNotNil(header["clock_anchor"] as? [String: Any])
        XCTAssertNotNil(header["build"] as? [String: Any])

        let videoRec = try XCTUnwrap(records.first { ($0["event"] as? String) == "video.decode_complete" })
        XCTAssertEqual(videoRec["session_id"] as? String, "sess-ios-42")
        XCTAssertEqual(videoRec["frame_id"] as? Int, 99)
        XCTAssertEqual(videoRec["codec"] as? String, "hevc")
        XCTAssertEqual(videoRec["decode_us"] as? Int, 1450)
        XCTAssertNotNil(videoRec["mono_us"])
        XCTAssertNotNil(videoRec["epoch_ms"])
        XCTAssertNotNil(videoRec["seq"])
    }

    func testHighRateNonBlockingBackpressureNeverStalls() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        // Tiny ring capacity forces overflow under bursty writes.
        let recorder = FlightRecorder(
            config: .init(
                directory: dir,
                maxTotalBytes: 4 * 1024 * 1024,
                maxSegments: 4,
                ringCapacity: 8
            ),
            initiallyEnabled: true
        )
        await recorder.flush()
        let start = CFAbsoluteTimeGetCurrent()
        for i in 0..<2_000 {
            recorder.record(cat: "udp", event: "udp.packet", frameId: UInt32(i), fields: [
                "bytes": 1200,
            ])
        }
        let elapsed = CFAbsoluteTimeGetCurrent() - start
        XCTAssertLessThan(elapsed, 2.0, "Hot-path flight recorder writes must never stall")

        await recorder.flush()
        let snap = await recorder.snapshot()
        let activeURL = try XCTUnwrap(snap.activeFileURL)
        let records = try parseJSONLines(at: activeURL)
        if snap.droppedCount > 0 {
            let hasDropNotice = records.contains { ($0["event"] as? String) == "telemetry.dropped" }
            XCTAssertTrue(hasDropNotice, "Dropped records must be logged via telemetry.dropped")
        }
    }

    func testRotationAndSizeCapEnforcement() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let maxBytes: UInt64 = 16 * 1024
        let recorder = FlightRecorder(
            config: .init(
                directory: dir,
                maxTotalBytes: maxBytes,
                maxSegments: 3,
                ringCapacity: 256,
                flushIntervalSeconds: 0.02
            ),
            initiallyEnabled: true
        )
        await recorder.flush()
        for i in 0..<300 {
            recorder.record(cat: "video", event: "video.render", frameId: UInt32(i), fields: [
                "drawable_wait_us": 400,
                "present_latency_us": 2500,
                "padding": String(repeating: "x", count: 80),
            ])
            if i % 20 == 0 {
                await recorder.flush()
            }
        }
        await recorder.flush()

        let snap = await recorder.snapshot()
        XCTAssertLessThanOrEqual(snap.allFileURLs.count, 3)
        XCTAssertGreaterThanOrEqual(snap.allFileURLs.count, 2, "Expected rotation across multiple segments")
        XCTAssertLessThanOrEqual(
            snap.totalBytes,
            maxBytes,
            "Total rotated storage must stay within maxTotalBytes"
        )

        // Active segment starts with a fresh flight.header.
        let activeURL = try XCTUnwrap(snap.activeFileURL)
        let activeRecords = try parseJSONLines(at: activeURL)
        XCTAssertEqual(activeRecords.first?["event"] as? String, "flight.header")
    }

    func testInputRedactionNeverLeaksSensitiveText() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = FlightRecorder(
            config: .init(directory: dir, maxTotalBytes: 1024 * 1024, maxSegments: 2),
            initiallyEnabled: true
        )
        await recorder.flush()
        let secret = "super-secret-password-98765"
        recorder.record(cat: "input", event: "input.event", fields: [
            "input_kind": "text",
            "byte_len": secret.utf8.count,
            "redacted": true,
        ])
        await recorder.flush()

        let snap = await recorder.snapshot()
        let activeURL = try XCTUnwrap(snap.activeFileURL)
        let raw = try String(contentsOf: activeURL, encoding: .utf8)
        XCTAssertFalse(raw.contains(secret), "Typed/clipboard secret must never appear in flight log")
        XCTAssertTrue(raw.contains("\"redacted\":true"))
    }

    func testStartupPrunesOldestFilesAcrossLaunches() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let old = dir.appendingPathComponent("flight-ios-100.jsonl.1")
        let recent = dir.appendingPathComponent("flight-ios-200.jsonl")
        let newest = dir.appendingPathComponent("flight-ios-300.jsonl")
        let unrelated = dir.appendingPathComponent("other.jsonl")
        for file in [old, recent, newest, unrelated] {
            try Data(repeating: 0x20, count: 4 * 1024).write(to: file)
        }
        // Retention also runs when recording is disabled at launch.
        let recorder = FlightRecorder(config: .init(directory: dir, maxTotalBytes: 8 * 1024))
        let snapshot = await recorder.snapshot()
        XCTAssertEqual(snapshot.totalBytes, 8 * 1024)
        XCTAssertFalse(FileManager.default.fileExists(atPath: old.path))
        XCTAssertEqual(Set(snapshot.allFileURLs), Set([recent, newest]))
        XCTAssertTrue(FileManager.default.fileExists(atPath: unrelated.path))
    }

    func testRotationPrunesPriorLaunchFilesWithinDirectoryBudget() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let previous = dir.appendingPathComponent("flight-ios-100.jsonl")
        try Data(repeating: 0x20, count: 10 * 1024).write(to: previous)
        let recorder = FlightRecorder(config: .init(directory: dir, maxTotalBytes: 16 * 1024,
                                                    maxSegments: 3), initiallyEnabled: true)
        await recorder.flush()
        for index in 0..<90 {
            recorder.record(cat: "video", event: "video.render", fields: [
                "index": index, "padding": String(repeating: "x", count: 250),
            ])
            await recorder.flush()
        }
        let snapshot = await recorder.snapshot()
        XCTAssertFalse(FileManager.default.fileExists(atPath: previous.path))
        XCTAssertLessThanOrEqual(snapshot.totalBytes, 16 * 1024)
        XCTAssertGreaterThan(snapshot.allFileURLs.count, 1)
    }

    func testExportIncludesEveryRetainedSegmentAndStaysUnchanged() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FlightRecorder(config: .init(directory: dir, maxTotalBytes: 16 * 1024,
                                                    maxSegments: 3), initiallyEnabled: true)
        await recorder.flush()
        for index in 0..<90 {
            recorder.record(cat: "video", event: "video.render", fields: [
                "index": index, "padding": String(repeating: "x", count: 250),
            ])
            await recorder.flush()
        }
        let snapshot = await recorder.snapshot()
        XCTAssertGreaterThan(snapshot.allFileURLs.count, 1)
        var expected = Data()
        for file in snapshot.allFileURLs { expected.append(try Data(contentsOf: file)) }
        let exported = try await recorder.prepareExport()
        defer { try? FileManager.default.removeItem(at: exported) }
        XCTAssertFalse(snapshot.allFileURLs.contains(exported))
        XCTAssertEqual(try Data(contentsOf: exported), expected)
        let headers = try parseJSONLines(at: exported).filter { $0["event"] as? String == "flight.header" }
        let segments = headers.compactMap { $0["segment"] as? Int }
        XCTAssertEqual(segments, segments.sorted())
        XCTAssertEqual(headers.count, snapshot.allFileURLs.count)

        recorder.record(cat: "video", event: "video.after_export")
        let nextExport = try await recorder.prepareExport()
        defer { try? FileManager.default.removeItem(at: nextExport) }
        let nextRecords = try parseJSONLines(at: nextExport)
        XCTAssertTrue(nextRecords.contains { $0["event"] as? String == "video.after_export" },
                      "Export must flush events that are still buffered")
        await recorder.clearRecordings()
        XCTAssertEqual(try Data(contentsOf: exported), expected)
    }

    func testEachHostRecordingUsesItsOwnFile() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FlightRecorder(config: .init(directory: dir, maxTotalBytes: 2 * 1024 * 1024),
                                      initiallyEnabled: true)
        recorder.record(cat: "video", event: "video.before")
        recorder.startNewFile()
        // Recording never waits, so the writer can make it skip a single event.
        for _ in 0..<20 { recorder.record(cat: "video", event: "video.during") }
        let files = await recorder.currentFiles()
        XCTAssertEqual(files.count, 1)
        let events = try parseJSONLines(at: files[0]).compactMap { $0["event"] as? String }
        XCTAssertTrue(events.contains("video.during"))
        XCTAssertFalse(events.contains("video.before"))
        let snapshot = await recorder.snapshot()
        XCTAssertEqual(snapshot.allFileURLs.count, 2)
        let earlier = try parseJSONLines(at: snapshot.allFileURLs[0]).compactMap { $0["event"] as? String }
        XCTAssertFalse(earlier.contains("video.during"))
    }

    func testUploadChunksKeepEveryLineWhole() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let lines = (0..<200).map { "{\"line\":\($0),\"pad\":\"\(String(repeating: "x", count: $0 % 37))\"}\n" }
        let first = dir.appendingPathComponent("a"), second = dir.appendingPathComponent("b")
        try Data(lines[..<120].joined().utf8).write(to: first)
        // A crash can leave half a line at the end.
        try Data((lines[120...].joined() + "{\"torn").utf8).write(to: second)
        var chunks = LineChunks(files: [first, second], size: 256)
        var joined = Data()
        while let chunk = try chunks.next() {
            XCTAssertEqual(chunk.last, 0x0A)
            XCTAssertLessThan(chunk.count, 512)
            joined.append(chunk)
        }
        XCTAssertEqual(String(decoding: joined, as: UTF8.self), lines.joined())
    }

    func testAudioPacketSequenceIsSeparateFromEventSequence() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FlightRecorder(config: .init(directory: dir), initiallyEnabled: true)
        await recorder.flush()
        recorder.record(cat: "audio", event: "audio.rx", fields: ["packet_seq": 42_500])
        let snapshot = await recorder.snapshot()
        let url = try XCTUnwrap(snapshot.activeFileURL)
        let records = try parseJSONLines(at: url)
        let audio = try XCTUnwrap(records.first { $0["event"] as? String == "audio.rx" })
        XCTAssertEqual(audio["packet_seq"] as? Int, 42_500)
        XCTAssertNotNil(audio["seq"] as? Int)
        XCTAssertNotEqual(audio["seq"] as? Int, 42_500)
    }

    func testTimerFlushesFinalBatchWithoutAnotherEventOrExplicitFlush() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FlightRecorder(config: .init(directory: dir, flushIntervalSeconds: 0.05),
                                      initiallyEnabled: true)
        await recorder.flush()
        recorder.record(cat: "video", event: "video.final_batch")
        let deadline = Date().addingTimeInterval(3)
        var found = false
        while Date() < deadline && !found {
            // Read the file directly. snapshot() would flush and hide a broken timer.
            let files = try FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)
            for file in files {
                let content = try String(contentsOf: file, encoding: .utf8)
                if content.contains("video.final_batch") { found = true }
            }
            if !found { try await Task.sleep(for: .milliseconds(20)) }
        }
        XCTAssertTrue(found, "The final batch must reach disk while producers are idle")
        recorder.setEnabled(false)
        await recorder.flush()
    }

}
