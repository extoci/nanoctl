import XCTest
@testable import Nanoctl

final class SessionOverlayTests: XCTestCase {
    @MainActor
    func testConnectingTakesPrecedenceOverExternalDisplay() {
        for stage in [ConnectStage.signaling, .networking, .media] {
            XCTAssertEqual(SessionView.overlayMode(stage: stage, external: true), .connecting)
            XCTAssertEqual(SessionView.overlayMode(stage: stage, external: false), .connecting)
        }
    }

    @MainActor
    func testLiveShowsExternalOverlayOnlyWhenExternalDisplayAttached() {
        XCTAssertEqual(SessionView.overlayMode(stage: .live, external: true), .externalDisplay)
        XCTAssertEqual(SessionView.overlayMode(stage: .live, external: false), .live)
    }
}
