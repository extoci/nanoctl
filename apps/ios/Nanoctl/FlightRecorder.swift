import AVFoundation
import Foundation
import Darwin
import SwiftUI
import UIKit
import os

/// Opt-in, high-volume, zero-hot-path-stall JSONL flight recorder for iOS sessions.
///
/// Captures structured metadata for every non-frame event and per-frame timing/metadata
/// record (never raw video/audio payloads, pixels, compressed bitstreams, PCM samples,
/// or typed text/clipboard contents).
///
/// Architecture:
/// - Hot paths check `FlightRecorder.isEnabled` (an atomic read) and return
///   immediately when disabled.
/// - When enabled, producers append lightweight records into a bounded ring buffer under
///   a try-lock (zero disk I/O, zero JSON serialization) and coalesce
///   wakeups via `DispatchSourceUserDataAdd`.
/// - If disk I/O falls behind, excess records increment the drop counter rather than
///   stalling decode, Metal render, UDP, audio, or input threads.
final class FlightRecorder: @unchecked Sendable {
    static let schemaVersion = 1
    static let defaultMaxBytes: UInt64 = 1024 * 1024 * 1024 // 1024 MiB
    static let defaultMaxSegments = 8
    static let defaultRingCapacity = 8_192

    struct Config: Sendable {
        let directory: URL
        let maxTotalBytes: UInt64
        let maxSegments: Int
        let ringCapacity: Int
        let flushIntervalSeconds: TimeInterval

        init(
            directory: URL = FlightRecorder.defaultDirectory(),
            maxTotalBytes: UInt64 = FlightRecorder.defaultMaxBytes,
            maxSegments: Int = FlightRecorder.defaultMaxSegments,
            ringCapacity: Int = FlightRecorder.defaultRingCapacity,
            flushIntervalSeconds: TimeInterval = 0.5
        ) {
            self.directory = directory
            self.maxTotalBytes = max(maxTotalBytes, 8 * 1024)
            self.maxSegments = max(maxSegments, 1)
            self.ringCapacity = max(ringCapacity, 4)
            self.flushIntervalSeconds = max(flushIntervalSeconds, 0.02)
        }

        var segmentBytes: UInt64 {
            max(maxTotalBytes / UInt64(maxSegments), 4 * 1024)
        }
    }

    struct Snapshot: Sendable {
        let enabled: Bool
        let activeFileURL: URL?
        let allFileURLs: [URL]
        let totalBytes: UInt64
        let droppedCount: UInt64
    }

    private final class RecordBuffer {
        var records: [Record?]
        var count = 0

        init(capacity: Int) {
            records = Array(repeating: nil, count: capacity)
        }
    }

    private struct Record {
        let seq: UInt64
        let monoUs: UInt64
        let sessionId: String
        let cat: String
        let event: String
        let frameId: UInt32?
        let fields: [String: Any]
    }

    static let shared = FlightRecorder(
        config: Config(),
        initiallyEnabled: FlightRecorderSettings.isEnabled
    )

    static var isEnabled: Bool {
        shared.fastEnabled
    }

    static func defaultDirectory() -> URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        return docs.appendingPathComponent("FlightRecorder", isDirectory: true)
    }

    private let config: Config
    private let bootUptimeNs: UInt64
    private let anchorEpochUs: UInt64

    // Lock-protected hot-path ring buffer and counters (never held across disk I/O).
    private var lock = os_unfair_lock_s()
    // OSAtomic supports the iOS 17 deployment target without a package dependency.
    // These values are accessed only through atomic operations after initialization.
    private var enabledFlag: Int32 = 0
    private var sessionId: String = "ios"
    private var sequence: UInt64 = 0
    // Events after this sequence number belong in a new file.
    private var newFileAfter: UInt64?
    private var ring: RecordBuffer
    private var spare: RecordBuffer
    private var totalDropped: Int64 = 0

    // Background writer state (accessed exclusively on `writerQueue`).
    private let writerQueue: DispatchQueue
    private let drainSignal: DispatchSourceUserDataAdd
    private var activeURL: URL?
    private var fileHandle: FileHandle?
    private var currentSegmentBytes: UInt64 = 0
    private var segmentIndex: UInt64 = 0
    private var writeBuffer = Data()
    private let queueKey = DispatchSpecificKey<Bool>()
    private var flushTimer: DispatchSourceTimer?
    private var reportedDropped: UInt64 = 0
    private let bufferFlushThreshold = 128 * 1024

    init(config: Config, initiallyEnabled: Bool = false) {
        self.config = config
        self.bootUptimeNs = DispatchTime.now().uptimeNanoseconds
        self.anchorEpochUs = UInt64(Date().timeIntervalSince1970 * 1_000_000)
        self.ring = RecordBuffer(capacity: config.ringCapacity)
        self.spare = RecordBuffer(capacity: config.ringCapacity)
        self.writerQueue = DispatchQueue(
            label: "ai.nanoctl.flight-recorder.writer",
            qos: .utility
        )
        self.drainSignal = DispatchSource.makeUserDataAddSource(queue: writerQueue)
        self.writeBuffer.reserveCapacity(bufferFlushThreshold)
        self.writerQueue.setSpecific(key: queueKey, value: true)

        drainSignal.setEventHandler { [weak self] in
            self?.drainOnWriterQueue()
        }
        drainSignal.resume()

        writerQueue.async { [weak self] in
            self?.enforceTotalBudgetOnWriter()
            self?.cleanOldExportsOnWriter()
        }
        if initiallyEnabled { setEnabled(true) }
    }

    deinit {
        drainSignal.cancel()
        let close = {
            self.flushTimer?.cancel()
            self.flushTimer = nil
            self.drainOnWriterQueue()
            self.flushBufferLocked()
            try? self.fileHandle?.close()
            self.fileHandle = nil
        }
        if DispatchQueue.getSpecific(key: queueKey) == true {
            close()
        } else {
            writerQueue.sync(execute: close)
        }
    }

    var fastEnabled: Bool {
        OSAtomicAdd32Barrier(0, &enabledFlag) != 0
    }

    var droppedCount: UInt64 {
        UInt64(bitPattern: OSAtomicAdd64Barrier(0, &totalDropped))
    }

    func monoUs() -> UInt64 {
        let now = DispatchTime.now().uptimeNanoseconds
        return now >= bootUptimeNs ? (now - bootUptimeNs) / 1_000 : 0
    }

    func setEnabled(_ enabled: Bool) {
        guard OSAtomicCompareAndSwap32Barrier(enabled ? 0 : 1, enabled ? 1 : 0, &enabledFlag) else { return }
        writerQueue.async { [weak self] in
            guard let self else { return }
            self.ensureWriterOpen()
            self.drainOnWriterQueue()
            let now = self.monoUs()
            self.appendJSONLine([
                "schema_version": Self.schemaVersion, "role": "ios",
                "cat": "flight", "event": enabled ? "flight.enabled" : "flight.disabled",
                "mono_us": now, "epoch_ms": self.epochMs(forMonoUs: now),
                "max_total_bytes": self.config.maxTotalBytes, "max_segments": self.config.maxSegments,
            ])
            if enabled { self.armFlushTimerOnWriter() } else { self.flushBufferLocked() }
        }
    }

    func setSessionId(_ id: String?) {
        let value = (id?.isEmpty == false) ? id! : "ios"
        os_unfair_lock_lock(&lock)
        sessionId = value
        os_unfair_lock_unlock(&lock)
    }

    /// Enqueues a structured metadata event without blocking or touching disk.
    func record(
        cat: String,
        event: String,
        frameId: UInt32? = nil,
        fields: [String: Any] = [:]
    ) {
        guard fastEnabled else { return }
        guard os_unfair_lock_trylock(&lock) else {
            OSAtomicIncrement64Barrier(&totalDropped)
            drainSignal.add(data: 1)
            return
        }
        guard fastEnabled else {
            os_unfair_lock_unlock(&lock)
            return
        }
        sequence &+= 1
        guard ring.count < ring.records.count else {
            OSAtomicIncrement64Barrier(&totalDropped)
            os_unfair_lock_unlock(&lock)
            drainSignal.add(data: 1)
            return
        }
        ring.records[ring.count] = Record(
            seq: sequence, monoUs: monoUs(), sessionId: sessionId,
            cat: cat, event: event, frameId: frameId, fields: fields
        )
        ring.count += 1
        os_unfair_lock_unlock(&lock)
        drainSignal.add(data: 1)
    }

    private func onWriter<T>(_ operation: @escaping (FlightRecorder) -> T) async -> T {
        await withCheckedContinuation { continuation in
            writerQueue.async {
                continuation.resume(returning: operation(self))
            }
        }
    }

    func flush() async {
        await onWriter {
            $0.drainOnWriterQueue()
            $0.flushBufferLocked()
        }
    }

    func snapshot() async -> Snapshot {
        await onWriter {
            $0.drainOnWriterQueue()
            $0.flushBufferLocked()
            return $0.snapshotOnWriter()
        }
    }

    private func snapshotOnWriter() -> Snapshot {
        let files = recorderFilesOnWriter()
        let total = files.reduce(UInt64(0)) { $0 + fileSize($1) }
        return Snapshot(enabled: fastEnabled, activeFileURL: activeURL ?? files.last,
                        allFileURLs: files, totalBytes: total, droppedCount: droppedCount)
    }

    /// Later events go to a new file, so one recording can be sent on its own.
    func startNewFile() {
        os_unfair_lock_lock(&lock)
        newFileAfter = sequence
        os_unfair_lock_unlock(&lock)
        writerQueue.async { [weak self] in self?.drainOnWriterQueue() }
    }

    private func switchFileOnWriter() {
        flushBufferLocked()
        try? fileHandle?.close()
        fileHandle = nil
        activeURL = nil
        writeBuffer.removeAll(keepingCapacity: true)
        currentSegmentBytes = 0
        segmentIndex = 0
        ensureWriterOpen()
    }

    /// The segments of the current file, oldest first.
    func currentFiles() async -> [URL] {
        await onWriter { recorder in
            recorder.drainOnWriterQueue()
            recorder.flushBufferLocked()
            guard let name = recorder.activeURL?.lastPathComponent else { return [] }
            return recorder.recorderFilesOnWriter().filter { $0.lastPathComponent.hasPrefix(name) }
        }
    }

    /// The clock that stamps `epoch_ms`. It does not follow later wall clock changes.
    func epochMsNow() -> Int64 {
        Int64(epochMs(forMonoUs: monoUs()))
    }

    func clearRecordings() async {
        await onWriter { recorder in
            recorder.drainOnWriterQueue()
            recorder.flushBufferLocked()
            try? recorder.fileHandle?.close()
            recorder.fileHandle = nil
            recorder.activeURL = nil
            recorder.currentSegmentBytes = 0
            recorder.segmentIndex = 0
            for file in recorder.recorderFilesOnWriter() {
                try? FileManager.default.removeItem(at: file)
            }
            if recorder.fastEnabled { recorder.ensureWriterOpen() }
        }
    }

    /// Copies complete retained segments on the writer queue. Later writes and
    /// rotations cannot change the file used by the share sheet.
    func prepareExport() async throws -> URL {
        let result: Result<URL, Error> = await onWriter { recorder in
            Result { try recorder.prepareExportOnWriter() }
        }
        return try result.get()
    }

    func removeExport(_ url: URL) async {
        await onWriter { recorder in
            guard url.deletingLastPathComponent() == recorder.exportDirectory,
                  url.lastPathComponent.hasPrefix("flight-export-") else { return }
            try? FileManager.default.removeItem(at: url)
        }
    }

    private var exportDirectory: URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("NanoctlFlightExports", isDirectory: true)
    }

    private func cleanOldExportsOnWriter() {
        let fm = FileManager.default
        let files = (try? fm.contentsOfDirectory(at: exportDirectory,
            includingPropertiesForKeys: [.contentModificationDateKey])) ?? []
        let cutoff = Date().addingTimeInterval(-24 * 60 * 60)
        for file in files where file.lastPathComponent.hasPrefix("flight-export-") {
            let date = try? file.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate
            if let date, date < cutoff { try? fm.removeItem(at: file) }
        }
    }

    private func prepareExportOnWriter() throws -> URL {
        drainOnWriterQueue()
        flushBufferLocked()
        cleanOldExportsOnWriter()
        let fm = FileManager.default
        try fm.createDirectory(at: exportDirectory, withIntermediateDirectories: true)
        let destination = exportDirectory.appendingPathComponent("flight-export-\(UUID().uuidString).jsonl")
        fm.createFile(atPath: destination.path, contents: nil)
        do {
            let output = try FileHandle(forWritingTo: destination)
            defer { try? output.close() }
            for source in recorderFilesOnWriter() {
                let input = try FileHandle(forReadingFrom: source)
                defer { try? input.close() }
                while let data = try input.read(upToCount: 128 * 1024), !data.isEmpty {
                    try output.write(contentsOf: data)
                }
            }
            return destination
        } catch {
            try? fm.removeItem(at: destination)
            throw error
        }
    }

    // MARK: - Writer Queue

    private func drainOnWriterQueue() {
        // Both buffers have fixed capacity. Only their references move under the
        // lock. Serialization and releasing record fields happen after unlocking.
        os_unfair_lock_lock(&lock)
        swap(&ring, &spare)
        let sid = sessionId
        var fileEnd = newFileAfter
        newFileAfter = nil
        os_unfair_lock_unlock(&lock)
        let batch = spare
        let totalDrop = droppedCount
        let dropped = totalDrop &- reportedDropped
        reportedDropped = totalDrop
        guard batch.count > 0 || dropped > 0 || fileEnd != nil else { return }
        ensureWriterOpen()
        defer {
            for index in 0..<batch.count { batch.records[index] = nil }
            batch.count = 0
        }
        guard fileHandle != nil else { return }

        if dropped > 0 {
            let nowMonoUs = monoUs()
            let dropObj: [String: Any] = [
                "schema_version": Self.schemaVersion,
                "role": "ios",
                "session_id": sid,
                "mono_us": nowMonoUs,
                "epoch_ms": epochMs(forMonoUs: nowMonoUs),
                "cat": "telemetry",
                "event": "telemetry.dropped",
                "dropped_count": dropped,
                "total_dropped": totalDrop,
            ]
            appendJSONLine(dropObj)
        }

        for index in 0..<batch.count {
            guard let record = batch.records[index] else { continue }
            if let end = fileEnd, record.seq > end {
                switchFileOnWriter()
                fileEnd = nil
            }
            var obj = record.fields
            obj["schema_version"] = Self.schemaVersion
            obj["role"] = "ios"
            obj["session_id"] = record.sessionId
            obj["seq"] = record.seq
            obj["mono_us"] = record.monoUs
            obj["epoch_ms"] = epochMs(forMonoUs: record.monoUs)
            obj["cat"] = record.cat
            obj["event"] = record.event
            if let frameId = record.frameId {
                obj["frame_id"] = frameId
            }
            appendJSONLine(obj)
        }
        if fileEnd != nil { switchFileOnWriter() }

        if writeBuffer.count >= bufferFlushThreshold {
            flushBufferLocked()
        } else {
            armFlushTimerOnWriter()
        }
    }

    private func armFlushTimerOnWriter() {
        guard flushTimer == nil, !writeBuffer.isEmpty else { return }
        let timer = DispatchSource.makeTimerSource(queue: writerQueue)
        timer.schedule(deadline: .now() + config.flushIntervalSeconds, leeway: .milliseconds(10))
        timer.setEventHandler { [weak self] in
            guard let self else { return }
            self.drainOnWriterQueue()
            self.flushBufferLocked()
        }
        flushTimer = timer
        timer.resume()
    }

    private func epochMs(forMonoUs monoUs: UInt64) -> UInt64 {
        (anchorEpochUs &+ monoUs) / 1_000
    }

    private func ensureWriterOpen() {
        if fileHandle != nil { return }
        let fm = FileManager.default
        do {
            try fm.createDirectory(at: config.directory, withIntermediateDirectories: true)
            let url = activeURL ?? config.directory.appendingPathComponent(
                "flight-ios-\(anchorEpochUs &+ monoUs())-\(UUID().uuidString).jsonl"
            )
            activeURL = url
            if !fm.fileExists(atPath: url.path) {
                fm.createFile(atPath: url.path, contents: nil)
            }
            let handle = try FileHandle(forWritingTo: url)
            try handle.seekToEnd()
            let size = try handle.offset()
            fileHandle = handle
            currentSegmentBytes = size
            if size == 0 {
                writeHeaderLocked()
            }
            enforceTotalBudgetOnWriter()
            armFlushTimerOnWriter()
        } catch {
            fileHandle = nil
        }
    }

    private static func deviceModel() -> String {
        var size = 0
        guard sysctlbyname("hw.machine", nil, &size, nil, 0) == 0, size > 0 else { return "unknown" }
        var model = [CChar](repeating: 0, count: size)
        guard sysctlbyname("hw.machine", &model, &size, nil, 0) == 0 else { return "unknown" }
        return String(cString: model)
    }

    private func writeHeaderLocked() {
        let nowMonoUs = monoUs()
        let header: [String: Any] = [
            "schema_version": Self.schemaVersion,
            "role": "ios",
            "cat": "flight",
            "event": "flight.header",
            "mono_us": nowMonoUs,
            "epoch_ms": epochMs(forMonoUs: nowMonoUs),
            "segment": segmentIndex,
            "clock_anchor": [
                "epoch_ms": anchorEpochUs / 1_000,
                "epoch_us": anchorEpochUs,
                "mono_us": 0,
            ],
            "build": [
                "version": BuildInfo.version ?? "dev",
                "commit": BuildInfo.commit,
                "built_at": BuildInfo.builtAt,
                "os": "iOS",
                "os_version": ProcessInfo.processInfo.operatingSystemVersionString,
                "device_model": Self.deviceModel(),
            ],
            "config": [
                "max_total_bytes": config.maxTotalBytes,
                "segment_bytes": config.segmentBytes,
                "max_segments": config.maxSegments,
            ],
        ]
        appendJSONLine(header, allowRotate: false)
    }

    private func appendJSONLine(_ object: [String: Any], allowRotate: Bool = true) {
        let lineData: Data
        if JSONSerialization.isValidJSONObject(object),
           let encoded = try? JSONSerialization.data(withJSONObject: object, options: []) {
            lineData = encoded
        } else {
            lineData = Data("{\"event\":\"flight.serialization_error\"}".utf8)
        }
        let lineSize = UInt64(lineData.count + 1)
        if allowRotate && lineSize > config.segmentBytes / 2 {
            OSAtomicIncrement64Barrier(&totalDropped)
            return
        }
        if allowRotate && currentSegmentBytes + UInt64(writeBuffer.count) > 0
            && currentSegmentBytes + UInt64(writeBuffer.count) + lineSize > config.segmentBytes {
            rotateLocked()
        }
        writeBuffer.append(lineData)
        writeBuffer.append(0x0A) // '\n'
    }

    private func flushBufferLocked() {
        flushTimer?.cancel()
        flushTimer = nil
        guard !writeBuffer.isEmpty, let handle = fileHandle else { return }
        do {
            try handle.write(contentsOf: writeBuffer)
            currentSegmentBytes += UInt64(writeBuffer.count)
        } catch {
            // Never crash or block real-time paths on disk error.
        }
        writeBuffer.removeAll(keepingCapacity: true)
        enforceTotalBudgetOnWriter()
    }

    private func rotatedURL(base: URL, generation: Int) -> URL {
        if generation == 0 { return base }
        return URL(fileURLWithPath: base.path + ".\(generation)")
    }

    private func rotateLocked() {
        flushBufferLocked()
        guard let base = activeURL else { return }
        try? fileHandle?.close()
        fileHandle = nil

        let fm = FileManager.default
        let keepRotated = max(config.maxSegments - 1, 0)
        if keepRotated == 0 {
            try? fm.removeItem(at: base)
        } else {
            let oldest = rotatedURL(base: base, generation: keepRotated)
            if fm.fileExists(atPath: oldest.path) {
                try? fm.removeItem(at: oldest)
            }
            if keepRotated > 1 {
                for generation in stride(from: keepRotated - 1, through: 1, by: -1) {
                    let from = rotatedURL(base: base, generation: generation)
                    let to = rotatedURL(base: base, generation: generation + 1)
                    if fm.fileExists(atPath: from.path) {
                        try? fm.moveItem(at: from, to: to)
                    }
                }
            }
            if fm.fileExists(atPath: base.path) {
                try? fm.moveItem(at: base, to: rotatedURL(base: base, generation: 1))
            }
        }

        fm.createFile(atPath: base.path, contents: nil)
        if let handle = try? FileHandle(forWritingTo: base) {
            fileHandle = handle
            currentSegmentBytes = 0
            segmentIndex &+= 1
            writeHeaderLocked()
            enforceTotalBudgetOnWriter()
            armFlushTimerOnWriter()
        }
    }

    private func fileSize(_ url: URL) -> UInt64 {
        let size = (try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
        return UInt64(max(0, size))
    }

    /// Launch names sort chronologically; within a launch, larger rotation
    /// numbers are older. This also handles files from earlier app versions.
    private func recorderFilesOnWriter() -> [URL] {
        let files = (try? FileManager.default.contentsOfDirectory(at: config.directory,
            includingPropertiesForKeys: [.fileSizeKey, .isRegularFileKey])) ?? []
        func parts(_ url: URL) -> (String, Int) {
            let name = url.lastPathComponent
            if url.pathExtension == "jsonl" { return (name, 0) }
            return ((name as NSString).deletingPathExtension, Int(url.pathExtension) ?? 0)
        }
        return files.filter {
            let name = $0.lastPathComponent
            let valid = name.hasSuffix(".jsonl") ||
                ((name as NSString).deletingPathExtension.hasSuffix(".jsonl") && Int($0.pathExtension) != nil)
            return name.hasPrefix("flight-ios-") && valid &&
                ((try? $0.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true)
        }.sorted {
            let lhs = parts($0), rhs = parts($1)
            return lhs.0 == rhs.0 ? lhs.1 > rhs.1 : lhs.0 < rhs.0
        }
    }

    private func enforceTotalBudgetOnWriter() {
        let files = recorderFilesOnWriter()
        var total = files.reduce(UInt64(writeBuffer.count)) { $0 + fileSize($1) }
        for file in files where total > config.maxTotalBytes && file != activeURL {
            let size = fileSize(file)
            do {
                try FileManager.default.removeItem(at: file)
                total -= size
            } catch { continue }
        }
    }
}

// MARK: - Redaction & lifecycle helpers

extension FlightRecorder {
    private static let lifecycleLock = NSLock()
    private static var lifecycleInstalled = false

    private static func thermalState() -> String {
        switch ProcessInfo.processInfo.thermalState {
        case .nominal: return "nominal"
        case .fair: return "fair"
        case .serious: return "serious"
        case .critical: return "critical"
        @unknown default: return "unknown"
        }
    }

    /// Low Power Mode caps the screen at 60 Hz, so a recording must say when it
    /// was on.
    static func powerFields(lowPower: Bool, battery: Float, state: UIDevice.BatteryState) -> [String: Any] {
        var fields: [String: Any] = [
            "low_power_mode": lowPower,
            "charging": state == .charging || state == .full,
            "thermal_state": thermalState(),
        ]
        // The simulator and a device without monitoring report -1.
        if battery >= 0 { fields["battery_percent"] = Int((battery * 100).rounded()) }
        return fields
    }

    @MainActor
    static func recordPowerState() {
        guard isEnabled else { return }
        let device = UIDevice.current
        if !device.isBatteryMonitoringEnabled { device.isBatteryMonitoringEnabled = true }
        shared.record(cat: "system", event: "system.power", fields: powerFields(
            lowPower: ProcessInfo.processInfo.isLowPowerModeEnabled,
            battery: device.batteryLevel,
            state: device.batteryState
        ))
    }

    static func installLifecycleObserversOnce() {
        lifecycleLock.lock()
        guard !lifecycleInstalled else {
            lifecycleLock.unlock()
            return
        }
        lifecycleInstalled = true
        lifecycleLock.unlock()

        let center = NotificationCenter.default
        let names: [(Notification.Name, String)] = [
            (UIApplication.didEnterBackgroundNotification, "system.app_background"),
            (UIApplication.willEnterForegroundNotification, "system.app_foreground"),
            (UIApplication.didBecomeActiveNotification, "system.app_active"),
            (UIApplication.willResignActiveNotification, "system.app_resign_active"),
            (UIApplication.didReceiveMemoryWarningNotification, "system.memory_warning"),
        ]
        for (name, event) in names {
            center.addObserver(forName: name, object: nil, queue: .main) { _ in
                guard FlightRecorder.isEnabled else { return }
                FlightRecorder.shared.record(cat: "system", event: event)
                if name == UIApplication.didEnterBackgroundNotification {
                    MainActor.assumeIsolated {
                        let task = RecorderBackgroundFlush()
                        task.start()
                        Task { @MainActor in
                            await FlightRecorder.shared.flush()
                            task.finish()
                        }
                    }
                }
            }
        }
        center.addObserver(
            forName: ProcessInfo.thermalStateDidChangeNotification,
            object: nil,
            queue: nil
        ) { _ in
            guard FlightRecorder.isEnabled else { return }
            FlightRecorder.shared.record(cat: "system", event: "system.thermal_state", fields: [
                "thermal_state": thermalState(),
            ])
        }
        for name in [
            Notification.Name.NSProcessInfoPowerStateDidChange,
            UIDevice.batteryStateDidChangeNotification,
            UIDevice.batteryLevelDidChangeNotification,
        ] {
            center.addObserver(forName: name, object: nil, queue: .main) { _ in
                MainActor.assumeIsolated { recordPowerState() }
            }
        }
        center.addObserver(
            forName: AVAudioSession.routeChangeNotification,
            object: nil,
            queue: nil
        ) { note in
            guard FlightRecorder.isEnabled else { return }
            let reason = (note.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt) ?? 0
            let session = AVAudioSession.sharedInstance()
            FlightRecorder.shared.record(cat: "audio", event: "audio.route_change", fields: [
                "reason": reason,
                "sample_rate": session.sampleRate,
                "io_buffer_duration_ms": session.ioBufferDuration * 1000.0,
                "outputs": session.currentRoute.outputs.map { $0.portType.rawValue },
            ])
        }
        center.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: nil,
            queue: nil
        ) { note in
            guard FlightRecorder.isEnabled else { return }
            let type = (note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt) ?? 0
            FlightRecorder.shared.record(cat: "audio", event: "audio.interruption", fields: [
                "type": type,
            ])
        }
    }

    static func recordInput(
        kind: String,
        opcode: UInt8? = nil,
        byteLen: Int,
        redacted: Bool = false,
        extra: [String: Any] = [:]
    ) {
        guard isEnabled else { return }
        var fields = extra
        fields["input_kind"] = kind
        fields["byte_len"] = byteLen
        fields["redacted"] = redacted
        if let opcode {
            fields["opcode"] = opcode
        }
        shared.record(cat: "input", event: "input.event", fields: fields)
    }
}

/// Holds the UIKit background-task token on the main actor while disk work
/// runs on the writer queue. Expiration and completion can both finish safely.
@MainActor
private final class RecorderBackgroundFlush {
    private var identifier = UIBackgroundTaskIdentifier.invalid

    func start() {
        identifier = UIApplication.shared.beginBackgroundTask(withName: "Flight recorder flush") { [weak self] in
            Task { @MainActor in self?.finish() }
        }
    }

    func finish() {
        guard identifier != .invalid else { return }
        UIApplication.shared.endBackgroundTask(identifier)
        identifier = .invalid
    }
}

// MARK: - SwiftUI Settings & Export Section

@MainActor
struct FlightRecorderControlSection: View {
    let session: Session
    @State private var enabled = FlightRecorderSettings.isEnabled
    @State private var snapshot: FlightRecorder.Snapshot?
    @State private var busy = false
    @State private var export: RecorderExport?
    @State private var exportError: String?
    @State private var saved: SavedRecordings?
    @State private var download: Task<Void, Never>?
    @State private var downloaded = 0.0

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Toggle("Log everything", isOn: $enabled)
                .onChange(of: enabled) { _, value in
                    guard value != FlightRecorderSettings.isEnabled else { return }
                    session.setRecording(value)
                    Task { @MainActor in snapshot = await FlightRecorder.shared.snapshot() }
                }
                .disabled(busy)

            Text("While connected, this also records the PC. Turn it off to save both logs in one file on the PC.")
                .font(.caption)
                .foregroundStyle(.secondary)
            HStack(spacing: 12) {
                Text(statusSummary)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                if let snapshot, !snapshot.allFileURLs.isEmpty {
                    Button {
                        busy = true
                        Task { @MainActor in
                            defer { busy = false }
                            do {
                                export = RecorderExport(url: try await FlightRecorder.shared.prepareExport())
                                self.snapshot = await FlightRecorder.shared.snapshot()
                            } catch {
                                exportError = "Could not export the recording. Try again."
                            }
                        }
                    } label: {
                        Label("Export JSONL", systemImage: "square.and.arrow.up")
                    }
                    Button("Clear", role: .destructive) {
                        busy = true
                        Task { @MainActor in
                            await FlightRecorder.shared.clearRecordings()
                            self.snapshot = await FlightRecorder.shared.snapshot()
                            busy = false
                        }
                    }
                }
            }
            .font(.caption.weight(.medium))
            .disabled(busy)
            if busy { ProgressView().controlSize(.small) }
            hostRecordings
        }
        .padding(.horizontal)
        .padding(.vertical, 10)
        .task {
            enabled = FlightRecorderSettings.isEnabled
            snapshot = await FlightRecorder.shared.snapshot()
        }
        // A recording appears once the PC has both halves of it.
        .task(id: enabled) {
            while !enabled, !Task.isCancelled {
                saved = await session.savedRecordings()
                try? await Task.sleep(for: .seconds(3))
            }
        }
        .onDisappear { download?.cancel() }
        .sheet(item: $export) { item in
            DiagnosticsShareSheet(item: item.url)
                .onDisappear {
                    SavedRecordings.remove(item.url)
                    Task { await FlightRecorder.shared.removeExport(item.url) }
                }
        }
        .alert("Export failed", isPresented: Binding(
            get: { exportError != nil }, set: { if !$0 { exportError = nil } }
        )) {
            Button("OK", role: .cancel) { exportError = nil }
        } message: {
            Text(exportError ?? "")
        }
    }

    @ViewBuilder
    private var hostRecordings: some View {
        if download != nil {
            HStack(spacing: 12) {
                ProgressView(value: downloaded).accessibilityLabel("Downloading recording")
                Button("Cancel") { download?.cancel() }
            }
            .font(.caption.weight(.medium))
        } else if !enabled, let saved, saved.saving || !saved.recordings.isEmpty {
            HStack(spacing: 12) {
                Text(saved.saving ? "Saving on the PC…" : "Saved on the PC")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                if saved.saving {
                    ProgressView().controlSize(.small)
                } else {
                    Menu {
                        ForEach(saved.recordings) { recording in
                            Button {
                                get(recording)
                            } label: {
                                Text(recording.started.formatted(date: .abbreviated, time: .shortened))
                                Text(ByteCountFormatter.string(fromByteCount: recording.bytes, countStyle: .file))
                            }
                        }
                    } label: {
                        Label("Get recording", systemImage: "arrow.down.circle")
                    }
                    .font(.caption.weight(.medium))
                }
            }
        }
    }

    private func get(_ recording: SavedRecording) {
        downloaded = 0
        download = Task { @MainActor in
            defer { download = nil }
            do {
                let url = try await session.downloadRecording(recording) { downloaded = $0 }
                export = RecorderExport(url: url)
            } catch {
                guard !Task.isCancelled else { return }
                exportError = "Could not download the recording. Try again."
            }
        }
    }

    private var statusSummary: String {
        guard let snapshot else { return "Loading recordings…" }
        let size = ByteCountFormatter.string(fromByteCount: Int64(snapshot.totalBytes), countStyle: .file)
        let count = snapshot.allFileURLs.count
        let files = count == 1 ? "1 file" : "\(count) files"
        if snapshot.droppedCount > 0 {
            return "\(size) · \(files) · \(snapshot.droppedCount) dropped"
        }
        return "\(size) · \(files)"
    }
}

private struct RecorderExport: Identifiable {
    let url: URL
    var id: URL { url }
}

struct DiagnosticsShareSheet: UIViewControllerRepresentable {
    let item: Any

    func makeUIViewController(context: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: [item], applicationActivities: nil)
    }

    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}
