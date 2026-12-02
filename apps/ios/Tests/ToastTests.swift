import XCTest
@testable import Nanoctl

final class ToastTests: XCTestCase {
    func testToastToneProvidesSemanticIcons() {
        XCTAssertEqual(ToastTone.info.symbolName, "info.circle.fill")
        XCTAssertEqual(ToastTone.success.symbolName, "checkmark.circle.fill")
        XCTAssertEqual(ToastTone.warning.symbolName, "exclamationmark.triangle.fill")
    }

    func testToastMessageDefaultsToInfoAndPreservesExplicitWarning() {
        let info = ToastMessage("Sound is playing on TV.")
        XCTAssertEqual(info.tone, .info)

        let warning = ToastMessage("Enter an HTTPS host address, optionally with a port.", tone: .warning)
        XCTAssertEqual(warning.tone, .warning)
        XCTAssertEqual(warning.text, "Enter an HTTPS host address, optionally with a port.")
    }
}
