import XCTest
@testable import Nanoctl

final class StreamDiagnosticsTests: XCTestCase {
    func testLogPreservesSessionContextAcrossMultipleWraps() {
        let log = AppLog()
        log.add(category: "session", level: "info", message: "connected")
        log.add(category: "udp", level: "warning", message: "repair")
        log.add(category: "decoder", level: "error", message: "fault")
        for index in 0..<4_025 {
            log.add(category: "video", level: "info", message: String(index))
        }
        let recent = (2_025..<4_025).map { String($0) }
        XCTAssertEqual(log.entries().map(\.message), ["connected", "repair", "fault"] + recent)
    }

    func testLogBoundsOlderEventsAndNeverDuplicatesRecentOnes() {
        let log = AppLog()
        for index in 0..<2_200 {
            log.add(category: "udp", level: "warning", message: String(index))
        }
        XCTAssertEqual(log.entries().map(\.message), (72..<2_200).map { String($0) })
    }

    func testOverlaySeparatesVideoNetworkAndDecoderFacts() {
        let diagnostics = StreamDiagnostics(
            transport: "DC",
            codec: "hevc",
            resolution: "2560×1440",
            fps: 60,
            bitrateKbps: 24_500,
            rttMs: 8,
            path: "tailnet vpn direct host→host",
            lossPercent: 0.5,
            decoder: "VideoToolbox",
            dropped: 2
        )
        XCTAssertEqual(diagnostics.overlayText, """
        DC · hevc · 2560×1440 · 60fps
        24.5 Mbps · 8ms RTT · tailnet vpn direct host→host · loss 0.5%
        VideoToolbox · drop 2
        """)
    }

    func testPathLabelsRelayAndOmitsUnknownNetworkType() {
        XCTAssertEqual(
            StreamDiagnostics.pathLabel(localType: "relay", remoteType: "host", networkType: "unknown", tailnet: true),
            "tailnet relay relay→host"
        )
        XCTAssertEqual(
            StreamDiagnostics.pathLabel(localType: "host", remoteType: "host", networkType: "vpn", tailnet: false),
            "vpn direct host→host"
        )
        XCTAssertNil(StreamDiagnostics.pathLabel(localType: nil, remoteType: nil, networkType: nil, tailnet: false))
    }

    func testRttLabelPreservesSubMillisecondEvidence() {
        XCTAssertEqual(StreamDiagnostics.rttLabel(ms: 0.4), "<1ms RTT")
        XCTAssertEqual(StreamDiagnostics.rttLabel(ms: 8.4), "8ms RTT")
    }

    func testBitrateLabelUsesMbpsAboveOneMegabit() {
        XCTAssertEqual(StreamDiagnostics.bitrateLabel(kbps: 999), "999 kbps")
        XCTAssertEqual(StreamDiagnostics.bitrateLabel(kbps: 1000), "1.0 Mbps")
    }

    func testGamepadWindowSamplesLatestChangeAndCountsUnchangedAndRejectedReports() throws {
        var samples = GamepadSamples()
        let held = GamepadMessage(pads: [[0, 4096, 1, 2, 3, 4, 5, 6]])
        let release = GamepadMessage(pads: [[0, 0, 0, 0, 0, 0, 0, 0]])
        XCTAssertNil(samples.summary)
        samples.record(held, sequence: 254, bytes: 16, sparse: false, accepted: true)
        samples.record(release, sequence: 255, bytes: 4, sparse: true, accepted: true)
        samples.record(release, sequence: 0, bytes: 4, sparse: true, accepted: true)
        samples.record(held, sequence: 1, bytes: 15, sparse: true, accepted: false)
        let line = try XCTUnwrap(samples.summary)
        XCTAssertTrue(line.contains("n=3 avg=8 max=16 full=1 unchanged=1 rejected=1"))
        XCTAssertTrue(line.contains("sample_seq=255"))
        XCTAssertTrue(line.contains("\(release.pads)"))
    }

    func testDebugExportIncludesHostAndPreservesClientWhenAccessIsDenied() async {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [DebugHostStub.self]
        let network = URLSession(configuration: configuration)
        defer { network.invalidateAndCancel() }
        let combined = await DebugReport.collect(client: "phone data", base: URL(string: "https://host.test"), network: network)
        XCTAssertNil(combined.failure)
        XCTAssertTrue(combined.text.contains("phone data"))
        XCTAssertTrue(combined.text.contains("host data"))

        let denied = await DebugReport.collect(client: "phone data", base: URL(string: "https://denied.test"), network: network)
        XCTAssertTrue(denied.text.contains("phone data"))
        XCTAssertTrue(denied.text.contains("HTTP 403"))
        XCTAssertFalse(denied.text.contains("host data"))

        let local = await DebugReport.collect(client: "phone data", base: nil, network: network)
        XCTAssertTrue(local.text.contains("phone data"))
        XCTAssertTrue(local.text.contains("no recent connection"))
    }
}

private final class DebugHostStub: URLProtocol {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        guard let url = request.url, url.path == "/v1/debug", request.httpMethod == "GET",
              let response = HTTPURLResponse(url: url, statusCode: url.host == "host.test" ? 200 : 403,
                                             httpVersion: nil, headerFields: nil) else {
            client?.urlProtocol(self, didFailWithError: URLError(.badURL))
            return
        }
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data("# nanoctl debug report\nhost data".utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}
