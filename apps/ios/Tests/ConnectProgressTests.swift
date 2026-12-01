import XCTest
@testable import Nanoctl

final class ConnectProgressTests: XCTestCase {
    func testProgressAdvancesWithoutRegressingAndClearsFailure() {
        var progress = ConnectProgress()
        progress.advance(to: .networking, detail: "Checking network paths…")
        progress.fail("Connection lost.")
        XCTAssertEqual(progress.stage, .networking)
        XCTAssertEqual(progress.failure, "Connection lost.")
        XCTAssertNotNil(progress.failureHint)

        progress.advance(to: .signaling, detail: "Stale")
        XCTAssertEqual(progress.detail, "Connection lost.")
        progress.advance(to: .media, detail: "Waiting for video…")
        XCTAssertEqual(progress.stage, .media)
        XCTAssertEqual(progress.detail, "Waiting for video…")
        XCTAssertNil(progress.failure)
        XCTAssertNil(progress.failureHint)
    }

    func testFailureHintsAreActionable() {
        XCTAssertEqual(
            ConnectProgress.hint(for: "The host did not establish a connection."),
            "Check that the host is online, nanoctl is running, and Tailscale is connected."
        )
        XCTAssertEqual(
            ConnectProgress.hint(for: "This viewer requires agent protocol 2."),
            "Update nanoctl on both this device and the host."
        )
        XCTAssertEqual(
            ConnectProgress.hint(for: "Could not connect to the server."),
            "Check that the host is online and nanoctl is running, then try again."
        )
        XCTAssertTrue(ConnectProgress.hint(for: "Connection lost.").contains("network path"))
    }

    func testFailureHintsCoverTailscaleDnsTlsAuthOfflineAndUdpUpgrade() {
        XCTAssertTrue(
            ConnectProgress.hint(for: "A server with the specified hostname could not be found.")
                .contains("Tailscale is connected")
        )
        XCTAssertTrue(
            ConnectProgress.hint(for: "An SSL error has occurred and a secure connection to the server cannot be made.")
                .contains("HTTPS certificate")
        )
        XCTAssertTrue(
            ConnectProgress.hint(for: "The Internet connection appears to be offline.")
                .contains("Wi-Fi or cellular")
        )
        XCTAssertTrue(
            ConnectProgress.hint(for: "The request timed out.")
                .contains("Wi-Fi or cellular")
        )
        XCTAssertTrue(
            ConnectProgress.hint(for: "HTTP 403 Forbidden")
                .contains("tailnet ACLs")
        )
        XCTAssertTrue(
            ConnectProgress.hint(for: "Update the host to a version that supports native UDP streaming.")
                .contains("native UDP")
        )
        XCTAssertTrue(
            ConnectProgress.hint(for: "The network connection was lost.")
                .contains("network path")
        )
    }
}
