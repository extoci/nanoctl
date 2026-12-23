import XCTest
import UIKit
@testable import Nanoctl

final class SessionPolicyTests: XCTestCase {
    @MainActor
    func testPortraitViewportSettlesOnOneSizeAfterTheHostRoundsIt() {
        // The same rounding as `fit_dimensions` on the host, for a 1080p screen.
        func encoded(for request: (width: Int, height: Int)) -> CGSize {
            let cap = (width: min(request.width, 1920), height: min(request.height, 1080))
            let scale = min(Double(cap.width) / 1920, Double(cap.height) / 1080, 1)
            return CGSize(width: Int(1920 * scale) & ~1, height: Int(1080 * scale) & ~1)
        }
        for (view, expected) in [
            (CGSize(width: 440, height: 956), CGSize(width: 1320, height: 742)),
            (CGSize(width: 402, height: 874), CGSize(width: 1206, height: 678)),
            (CGSize(width: 956, height: 440), CGSize(width: 1920, height: 1080)),
        ] {
            XCTAssertEqual(encoded(for: Session.viewportPixels(view, scale: 3)), expected)
        }
        // The request no longer depends on the decoded picture. It used to, and
        // a 1320x742 picture asked for a different size than a 1318x742 one.
        let odd = Session.viewportPixels(CGSize(width: 440.1, height: 247.5), scale: 3)
        XCTAssertEqual(odd.width, 1322)
        XCTAssertEqual(odd.height, 744)
    }

    func testEffectiveMaxFpsPreservesDisplayCeilingWhenUnset() {
        XCTAssertEqual(Session.effectiveMaxFps(requested: nil, displayMaxFps: 60), 60)
        XCTAssertEqual(Session.effectiveMaxFps(requested: nil, displayMaxFps: 120), 120)
    }

    @MainActor
    func testEffectiveMaxFpsClampsUserPreferenceToDisplayCeiling() {
        XCTAssertEqual(Session.effectiveMaxFps(requested: 30, displayMaxFps: 60), 30)
        XCTAssertEqual(Session.effectiveMaxFps(requested: 120, displayMaxFps: 60), 60)
        XCTAssertEqual(Session.effectiveMaxFps(requested: 60, displayMaxFps: 120), 60)
    }

    @MainActor
    func testQualityPayloadAlwaysIncludesEffectiveMaxFpsAcrossViewportAndBitrateUpdates() {
        // Simulates viewport update (rotation/zoom/AirPlay) when user has no explicit maxFps
        // but has a bitrate cap: maxFps must still carry displayMaxFps so the host does not
        // clear the display refresh cap.
        let payload = Session.qualityPayload(
            maxFps: nil,
            displayMaxFps: 60,
            maxBitrateKbps: 15_000,
            viewportWidth: 1206,
            viewportHeight: 904
        )
        XCTAssertEqual(payload["type"] as? String, "quality")
        XCTAssertEqual(payload["maxFps"] as? Int, 60)
        XCTAssertEqual(payload["maxBitrateKbps"] as? Int, 15_000)
        XCTAssertEqual(payload["maxWidth"] as? Int, 1206)
        XCTAssertEqual(payload["maxHeight"] as? Int, 904)
    }

    @MainActor
    func testQualityPayloadOmitsOptionalBitrateAndViewportWhenNil() {
        let payload = Session.qualityPayload(
            maxFps: 30,
            displayMaxFps: 120,
            maxBitrateKbps: nil,
            viewportWidth: nil,
            viewportHeight: nil
        )
        XCTAssertEqual(payload["maxFps"] as? Int, 30)
        XCTAssertNil(payload["maxBitrateKbps"])
        XCTAssertNil(payload["maxWidth"])
        XCTAssertNil(payload["maxHeight"])
    }

    @MainActor
    func testActiveDisplayMaxFpsPrefersExternalScreenOverInternalProMotion() {
        let scenes = [
            Session.DisplaySceneInfo(isExternal: false, isForeground: true, maxFps: 120),
            Session.DisplaySceneInfo(isExternal: true, isForeground: true, maxFps: 60),
        ]
        XCTAssertEqual(Session.activeDisplayMaxFps(scenes: scenes), 60)
    }

    @MainActor
    func testActiveDisplayMaxFpsPrefersForegroundApplicationSceneWhenNoExternal() {
        let scenes = [
            Session.DisplaySceneInfo(isExternal: false, isForeground: false, maxFps: 120),
            Session.DisplaySceneInfo(isExternal: false, isForeground: true, maxFps: 60),
        ]
        XCTAssertEqual(Session.activeDisplayMaxFps(scenes: scenes), 60)
    }

    @MainActor
    func testActiveDisplayMaxFpsFallsBackTo60WhenScenesAreEmptyOrInvalid() {
        XCTAssertEqual(Session.activeDisplayMaxFps(scenes: []), 60)
        XCTAssertEqual(
            Session.activeDisplayMaxFps(scenes: [
                Session.DisplaySceneInfo(isExternal: true, isForeground: true, maxFps: 0)
            ]),
            60
        )
    }

    @MainActor
    func testDefaultDisplayIdPrefersPrimaryThenFirst() {
        let secondary = DisplayInfo(id: "d2", name: "Side", width: 1920, height: 1080, scaleFactor: 1, primary: false)
        let primary = DisplayInfo(id: "d1", name: "Main", width: 2560, height: 1440, scaleFactor: 2, primary: true)
        XCTAssertEqual(Session.defaultDisplayId(in: [secondary, primary]), "d1")
        XCTAssertEqual(Session.defaultDisplayId(in: [secondary]), "d2")
        XCTAssertNil(Session.defaultDisplayId(in: []))
    }

    @MainActor
    func testDisplaySelectionCommitsHostConfirmationAndRetainsSelectionOnRejection() throws {
        let session = Session()
        var warnings: [String] = []
        session.onWarning = { warnings.append($0) }
        @MainActor func receive(_ json: String) throws {
            session.applyDisplaySelection(try JSONDecoder().decode(ServerMessage.self, from: Data(json.utf8)))
        }

        try receive(#"{"type":"display","requestedId":"d1","selectedId":"d1","accepted":true}"#)
        XCTAssertEqual(session.selectedDisplayId, "d1")
        try receive(#"{"type":"display","requestedId":"removed","selectedId":"d1","accepted":false}"#)
        XCTAssertEqual(session.selectedDisplayId, "d1")
        XCTAssertEqual(warnings, ["The host could not switch displays."])
        try receive(#"{"type":"display","requestedId":"d2","selectedId":"d2","accepted":true}"#)
        XCTAssertEqual(session.selectedDisplayId, "d2")
        XCTAssertEqual(warnings.count, 1)
    }

    @MainActor
    func testDisplaySelectionIgnoresUnconfirmedOrInconsistentMessages() throws {
        let session = Session()
        for json in [
            #"{"type":"display","selectedId":"d2"}"#,
            #"{"type":"display","requestedId":"d2","selectedId":"d1","accepted":true}"#,
        ] {
            session.applyDisplaySelection(try JSONDecoder().decode(ServerMessage.self, from: Data(json.utf8)))
        }
        XCTAssertNil(session.selectedDisplayId)
        XCTAssertFalse(session.selectDisplay("d2"))
        XCTAssertNil(session.selectedDisplayId)
    }

    @MainActor
    func testClipboardValidationDistinguishesEmptyOversizedAndValid() {
        XCTAssertEqual(Session.validateClipboardPayload(nil), .empty)
        XCTAssertEqual(Session.validateClipboardPayload(""), .empty)
        XCTAssertNil(Session.validateClipboardPayload("hello"))
        XCTAssertEqual(Session.validateClipboardPayload(String(repeating: "a", count: 70_000)), .tooLarge)
        XCTAssertEqual(ClipboardSendResult.sent.message, "Sent clipboard to host")
        XCTAssertEqual(ClipboardSendResult.tooLarge.message, "Clipboard is too large to send")
    }

    @MainActor
    func testClipboardValidationAcceptsWhitespace() {
        for text in [" ", "\n\t\r", "  clipboard text \n"] {
            XCTAssertNil(Session.validateClipboardPayload(text))
        }
    }

    @MainActor
    func testClipboardValidationUsesEncodedUtf8SizeBoundary() throws {
        let limit = 64 * 1024
        let samples = [
            String(repeating: "🙂", count: 16_000),
            String(repeating: "\"\\\n\t", count: 8_000),
        ]
        for sample in samples {
            let encoded = try JSONSerialization.data(withJSONObject: ["type": "clipboard", "text": sample])
            let text = sample + String(repeating: "a", count: limit - 1 - encoded.count)
            let payload = try JSONSerialization.data(withJSONObject: ["type": "clipboard", "text": text])
            XCTAssertEqual(payload.count, limit - 1)
            XCTAssertNil(Session.validateClipboardPayload(text))
            XCTAssertEqual(Session.validateClipboardPayload(text + "a"), .tooLarge)
        }
    }

    @MainActor
    func testClipboardSendWithoutConnectionPreservesWhitespaceAndReportsUnavailable() {
        let pasteboard = UIPasteboard.general
        let previousItems = pasteboard.items
        defer { pasteboard.items = previousItems }
        let text = "  clipboard text \n\t"
        pasteboard.string = text

        XCTAssertEqual(Session().sendClipboard(), .unavailable)
        XCTAssertEqual(pasteboard.string, text)
    }
}
