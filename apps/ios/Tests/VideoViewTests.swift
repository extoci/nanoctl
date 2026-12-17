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

    private func makeNV12PixelBuffer(width: Int = 64, height: Int = 64) -> CVPixelBuffer {
        var buffer: CVPixelBuffer?
        let status = CVPixelBufferCreate(
            kCFAllocatorDefault,
            width,
            height,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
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
    private func waitForRender(_ view: VideoView) {
        // A resized Metal layer can need multiple drawable retries on the simulator.
        let deadline = ProcessInfo.processInfo.systemUptime + 2
        while view.lastPixel == -1 && ProcessInfo.processInfo.systemUptime < deadline {
            drainMain(seconds: 0.01)
        }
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
        waitForRender(view)

        let renderedNumber = view.lastPixel
        XCTAssertEqual(renderedNumber, 1)
        XCTAssertEqual(view.renderPath, .coreImageFallback)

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
        waitForRender(view)
        XCTAssertEqual(view.lastPixel, renderedNumber)

        // Switching to a different mailbox resets lastPixel and renders from the new mailbox.
        let secondMailbox = PixelMailbox()
        secondMailbox.put(makePixelBuffer())
        view.show(pixels: secondMailbox)
        waitForRender(view)
        XCTAssertEqual(view.lastPixel, 1)
    }

    @MainActor
    func testNV12FrameUsesDirectMetalRenderPath() {
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 320, height: 240))
        let view = VideoView()
        view.frame = window.bounds
        window.addSubview(view)
        window.isHidden = false
        view.layoutIfNeeded()

        let mailbox = PixelMailbox()
        view.show(pixels: mailbox)
        mailbox.put(makeNV12PixelBuffer())
        drainMain()

        XCTAssertEqual(view.lastPixel, 1)
        XCTAssertEqual(view.renderPath, .metalNV12)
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
        waitForRender(view)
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
        let deadline = ProcessInfo.processInfo.systemUptime + 2
        while view.lastPixel != 2 && ProcessInfo.processInfo.systemUptime < deadline {
            drainMain(seconds: 0.01)
        }
        XCTAssertFalse(view.inBackground)
        XCTAssertEqual(view.lastPixel, 2)
    }

    @MainActor
    func testDrawableRetriesStopAfterExhaustionAndRecoverWithANewFrame() {
        var attempts = 0
        var drawableUnavailable = true
        let view = VideoView(nextDrawable: { layer in
            attempts += 1
            return drawableUnavailable ? nil : layer.nextDrawable()
        })
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 320, height: 240))
        view.frame = window.bounds
        window.addSubview(view)
        window.isHidden = false
        view.layoutIfNeeded()

        let mailbox = PixelMailbox()
        view.show(pixels: mailbox)
        mailbox.put(makePixelBuffer())
        drainMain(seconds: 0.25)

        // One initial attempt and four automatic retries, without consuming the frame.
        XCTAssertEqual(attempts, 5)
        XCTAssertEqual(view.lastPixel, -1)
        drainMain()
        XCTAssertEqual(attempts, 5)

        // A new frame gets its own retry budget even though no frame has rendered yet.
        mailbox.put(makePixelBuffer())
        drainMain(seconds: 0.25)
        XCTAssertEqual(attempts, 10)
        XCTAssertEqual(view.lastPixel, -1)
        drainMain()
        XCTAssertEqual(attempts, 10)

        drawableUnavailable = false
        mailbox.put(makePixelBuffer())
        drainMain()
        XCTAssertGreaterThan(attempts, 10)
        XCTAssertEqual(view.lastPixel, 3)
    }

    @MainActor
    func testExhaustedDrawableRetriesResumeAfterLayoutForegroundAndMailboxChanges() {
        var attempts = 0
        let view = VideoView(nextDrawable: { _ in
            attempts += 1
            return nil
        })
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 320, height: 240))
        view.frame = window.bounds
        window.addSubview(view)
        window.isHidden = false
        view.layoutIfNeeded()

        let mailbox = PixelMailbox()
        mailbox.put(makePixelBuffer())
        view.show(pixels: mailbox)
        drainMain(seconds: 0.25)
        XCTAssertEqual(attempts, 5)

        // Unchanged layout and mailbox must not restart exhausted retries.
        view.show(pixels: mailbox)
        view.setNeedsLayout()
        view.layoutIfNeeded()
        drainMain()
        XCTAssertEqual(attempts, 5)

        view.frame.size = CGSize(width: 400, height: 300)
        view.setNeedsLayout()
        view.layoutIfNeeded()
        drainMain(seconds: 0.25)
        XCTAssertEqual(attempts, 10)

        NotificationCenter.default.post(name: UIApplication.didEnterBackgroundNotification, object: nil)
        drainMain()
        XCTAssertEqual(attempts, 10)
        NotificationCenter.default.post(name: UIApplication.willEnterForegroundNotification, object: nil)
        drainMain(seconds: 0.25)
        XCTAssertEqual(attempts, 15)

        view.removeFromSuperview()
        drainMain()
        XCTAssertEqual(attempts, 15)
        window.addSubview(view)
        drainMain(seconds: 0.25)
        XCTAssertEqual(attempts, 20)

        // A different mailbox can have the same frame number as the exhausted one.
        let replacement = PixelMailbox()
        replacement.put(makePixelBuffer())
        view.show(pixels: replacement)
        drainMain(seconds: 0.25)
        XCTAssertEqual(attempts, 25)
        XCTAssertEqual(view.lastPixel, -1)
    }

    func testPreferredFrameRateRangeRequests120HzOnProMotionOnly() {
        XCTAssertNil(VideoView.preferredFrameRateRange(maxFramesPerSecond: 60))
        let probe60 = VideoView.preferredFrameRateRange(maxFramesPerSecond: 60, requiresLink: true)
        XCTAssertEqual(probe60?.minimum, 60)
        XCTAssertEqual(probe60?.maximum, 60)
        XCTAssertEqual(probe60?.preferred, 60)

        let proMotion = VideoView.preferredFrameRateRange(maxFramesPerSecond: 120)
        XCTAssertEqual(proMotion?.minimum, 120)
        XCTAssertEqual(proMotion?.maximum, 120)
        XCTAssertEqual(proMotion?.preferred, 120)
    }
}
