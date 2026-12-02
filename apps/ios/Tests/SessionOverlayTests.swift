import XCTest
@testable import Nanoctl

final class SessionOverlayTests: XCTestCase {
    @MainActor
    func testConnectingTakesPrecedenceOverExternalDisplay() {
        for stage in [ConnectStage.signaling, .networking, .media] {
            let progress = ConnectProgress(stage: stage)
            XCTAssertEqual(SessionView.overlayMode(progress: progress, external: true), .connecting)
            XCTAssertEqual(SessionView.overlayMode(progress: progress, external: false), .connecting)
        }
    }

    @MainActor
    func testLiveShowsExternalOverlayOnlyWhenExternalDisplayAttached() {
        let progress = ConnectProgress(stage: .live)
        XCTAssertEqual(SessionView.overlayMode(progress: progress, external: true), .externalDisplay)
        XCTAssertEqual(SessionView.overlayMode(progress: progress, external: false), .live)
    }

    @MainActor
    func testFailedLiveSessionShowsConnectionOverlayDuringRetryBackoff() {
        var progress = ConnectProgress()
        progress.advance(to: .live, detail: "Connected")
        XCTAssertEqual(SessionView.overlayMode(progress: progress, external: true), .externalDisplay)

        progress.fail("Connection lost.")

        XCTAssertEqual(progress.stage, .live)
        XCTAssertEqual(SessionView.overlayMode(progress: progress, external: true), .connecting)
        XCTAssertEqual(SessionView.overlayMode(progress: progress, external: false), .connecting)
    }
}
