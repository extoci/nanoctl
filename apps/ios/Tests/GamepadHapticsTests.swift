import XCTest
@testable import Nanoctl

final class GamepadHapticsTests: XCTestCase {
    func testHapticEngineStateRecoversAfterBackgroundStopOrReset() {
        var state = HapticEngineState()
        XCTAssertTrue(state.needsStart)
        XCTAssertFalse(state.hasPlayer)

        state.started()
        state.playerCreated()
        XCTAssertFalse(state.needsStart)
        XCTAssertTrue(state.hasPlayer)

        // App backgrounding or audio interruption stops/resets CHHapticEngine;
        // both the engine and active continuous player must be marked for rebuild.
        state.stoppedOrReset()
        XCTAssertTrue(state.needsStart)
        XCTAssertFalse(state.hasPlayer)

        // Subsequent rumble restarts the engine and recreates the player.
        state.started()
        state.playerCreated()
        XCTAssertFalse(state.needsStart)
        XCTAssertTrue(state.hasPlayer)

        // Stopping rumble keeps the engine running while releasing the player.
        state.clearedPlayer()
        XCTAssertFalse(state.needsStart)
        XCTAssertFalse(state.hasPlayer)
    }
}
