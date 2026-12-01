import CoreVideo
import UIKit
import XCTest
@testable import Nanoctl

final class VideoViewTests: XCTestCase {
    private func makePixelBuffer(width: Int = 64, height: Int = 64) -> CVPixelBuffer {
        var buffer: CVPixelBuffer?
        let status = CVPixelBufferCreate(
            kCFAllocatorDefault,
            width,
            height,
            kCVPixelFormatType_32BGRA,
            [
                kCVPixelBufferMetalCompatibilityKey: true,
                kCVPixelBufferIOSurfacePropertiesKey: [:],
            ] as CFDictionary,
            &buffer
        )
        XCTAssertEqual(status, kCVReturnSuccess)
        return buffer!
    }

    private func drainMain(seconds: TimeInterval = 0.08) {
        RunLoop.main.run(until: Date().addingTimeInterval(seconds))
    }

    @MainActor
    func testShowSameMailboxDoesNotResetLastPixelOrReRender() {
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 320, height: 240))
        let view = VideoView()
        view.frame = window.bounds
        window.addSubview(view)
        window.isHidden = false
        view.layoutIfNeeded()

        let mailbox = PixelMailbox()
        view.show(pixels: mailbox)
        mailbox.put(makePixelBuffer())
        drainMain()

        let renderedNumber = view.lastPixel
        XCTAssertEqual(renderedNumber, 1)

        // Calling show(pixels:) with the same mailbox (as SwiftUI updateUIView does every second)
        // must be a no-op and preserve lastPixel.
        view.show(pixels: mailbox)
        XCTAssertEqual(view.lastPixel, renderedNumber)

        // Calling layoutSubviews with unchanged bounds must also preserve lastPixel.
        view.setNeedsLayout()
        view.layoutIfNeeded()
        XCTAssertEqual(view.lastPixel, renderedNumber)

        // Changing bounds must invalidate lastPixel so the frame redraws at the new drawable size.
        view.frame = CGRect(x: 0, y: 0, width: 400, height: 300)
        view.setNeedsLayout()
        view.layoutIfNeeded()
        drainMain()
        XCTAssertEqual(view.lastPixel, renderedNumber)

        // Switching to a different mailbox resets lastPixel and renders from the new mailbox.
        let secondMailbox = PixelMailbox()
        secondMailbox.put(makePixelBuffer())
        view.show(pixels: secondMailbox)
        drainMain()
        XCTAssertEqual(view.lastPixel, 1)
    }

    @MainActor
    func testBackgroundSuppressesMetalRenderUntilForeground() {
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 320, height: 240))
        let view = VideoView()
        view.frame = window.bounds
        window.addSubview(view)
        window.isHidden = false
        view.layoutIfNeeded()

        let mailbox = PixelMailbox()
        view.show(pixels: mailbox)
        mailbox.put(makePixelBuffer())
        drainMain()
        XCTAssertEqual(view.lastPixel, 1)

        NotificationCenter.default.post(name: UIApplication.didEnterBackgroundNotification, object: nil)
        drainMain(seconds: 0.02)
        XCTAssertTrue(view.inBackground)

        // New frames arriving while backgrounded must not be committed to Metal.
        mailbox.put(makePixelBuffer())
        drainMain()
        XCTAssertEqual(view.lastPixel, 1)

        // Returning to foreground immediately renders the latest buffered frame.
        NotificationCenter.default.post(name: UIApplication.willEnterForegroundNotification, object: nil)
        drainMain()
        XCTAssertFalse(view.inBackground)
        XCTAssertEqual(view.lastPixel, 2)
    }
}
