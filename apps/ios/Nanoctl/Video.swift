import CoreVideo
import CoreImage
import Metal
import os
import UIKit

/// Latest decoded frame, shared by the internal and external displays.
final class PixelMailbox {
    struct Entry {
        let buffer: CVPixelBuffer?
        let number: Int
        let receivedAt: CFTimeInterval
    }

    private let lock = NSLock()
    private var entry = Entry(buffer: nil, number: 0, receivedAt: 0)
    private var lastReadNumber = 0
    private var overwrittenCount = 0
    private var wakeup: DispatchSourceUserDataAdd?

    func put(_ buffer: CVPixelBuffer?) {
        let now = CACurrentMediaTime()
        lock.lock()
        let overwritten = buffer != nil && entry.buffer != nil && entry.number > lastReadNumber
        if overwritten { overwrittenCount += 1 }
        let totalOverwritten = overwrittenCount
        let nextNumber = entry.number + 1
        entry = Entry(buffer: buffer, number: nextNumber, receivedAt: now)
        let source = wakeup
        lock.unlock()
        if overwritten && FlightRecorder.isEnabled {
            FlightRecorder.shared.record(cat: "video", event: "video.mailbox_overwrite", fields: [
                "mailbox_number": nextNumber,
                "overwritten_count": totalOverwritten,
            ])
        }
        source?.add(data: 1)
    }

    func setWakeup(_ source: DispatchSourceUserDataAdd?) {
        lock.lock()
        wakeup = source
        lock.unlock()
    }

    func latest(after previous: Int) -> Entry? {
        lock.lock()
        defer { lock.unlock() }
        guard entry.number != previous else { return nil }
        lastReadNumber = entry.number
        return entry
    }
}

enum VideoRenderPath: Equatable {
    case none
    case metalNV12
    case coreImageFallback
}

private final class DisplayLinkProxy: NSObject {
    weak var owner: VideoView?

    init(owner: VideoView) {
        self.owner = owner
    }

    @objc func tick(_ link: CADisplayLink) {
        owner?.refreshTick(link)
    }
}

final class VideoView: UIView {
    private struct RenderState {
        // Frame numbers are local to a mailbox. Invalidate in-flight draws
        // when the source, drawable size or visibility changes.
        var generation: UInt64 = 0
        var canRender = false
        var pixels: PixelMailbox?
        var lastPixel = -1
        var renderPath: VideoRenderPath = .none
        var imageSize = CGSize.zero
        var busy = false
        var drawableRetries = 0
        // Failed draws leave lastPixel unchanged, so track their frame number separately.
        var retryPixel = -1
        var pendingDrawableRetry: DispatchWorkItem?
        #if DEBUG && targetEnvironment(simulator)
        var refresh: (target: CFTimeInterval, interval: CFTimeInterval)?
        weak var networkProbe: NetworkProbe?
        #endif
    }

    override class var layerClass: AnyClass { CAMetalLayer.self }
    private var metal: CAMetalLayer { layer as! CAMetalLayer }
    private let color = CGColorSpace(name: CGColorSpace.sRGB)!
    private let queue: MTLCommandQueue?
    private let context: CIContext?
    // Only renderQueue accesses the renderer's mutable texture cache and pass descriptor.
    nonisolated(unsafe) private let nv12Renderer: MetalNV12Renderer?
    private let nextDrawable: @Sendable (CAMetalLayer) -> CAMetalDrawable?
    let renderQueue = DispatchQueue(label: "nanoctl.video.render", qos: .userInteractive)
    private let wakeup: DispatchSourceUserDataAdd
    private let renderState = OSAllocatedUnfairLock(initialState: RenderState())
    private(set) var inBackground = false
    nonisolated private static let maxDrawableRetries = 4
    nonisolated static let drawableRetryDelayMs = 4
    private var observers: [NSObjectProtocol] = []
    private var displayLink: CADisplayLink?
    private var loggedRefreshHz = 0
    var lastPixel: Int { renderState.withLock { $0.lastPixel } }
    var renderPath: VideoRenderPath { renderState.withLock { $0.renderPath } }
    #if DEBUG && targetEnvironment(simulator)
    weak var probe: LatencyProbe?
    private let latencyEnabled = LatencyProbe.enabled
    private let renderOnVsync = LatencyProbe.enabled && ProcessInfo.processInfo.environment["NANOCTL_RENDER_ON_VSYNC"] == "1"
    var networkProbe: NetworkProbe? {
        get { renderState.withLock { $0.networkProbe } }
        set { renderState.withLock { $0.networkProbe = newValue } }
    }
    #endif

    init(nextDrawable: @escaping @Sendable (CAMetalLayer) -> CAMetalDrawable? = { $0.nextDrawable() }) {
        let device = MTLCreateSystemDefaultDevice()
        queue = device?.makeCommandQueue()
        context = device.map { CIContext(mtlDevice: $0, options: [.cacheIntermediates: false]) }
        nv12Renderer = device.flatMap { MetalNV12Renderer(device: $0) }
        self.nextDrawable = nextDrawable
        wakeup = DispatchSource.makeUserDataAddSource(queue: renderQueue)
        super.init(frame: .zero)
        let activeLayer = metal
        activeLayer.device = device
        activeLayer.pixelFormat = .bgra8Unorm
        activeLayer.colorspace = color
        activeLayer.framebufferOnly = false
        // With two, the next draw waits for the screen to give one back, which
        // holds a 120 Hz iPhone to 60 frames a second.
        activeLayer.maximumDrawableCount = 3
        backgroundColor = .black
        inBackground = UIApplication.shared.applicationState == .background
        syncCanRender()
        let center = NotificationCenter.default
        observers = [
            center.addObserver(forName: UIApplication.didEnterBackgroundNotification, object: nil, queue: .main) { [weak self] _ in
                self?.inBackground = true
                self?.syncCanRender()
                self?.resetDrawableRetries()
                self?.updateLink()
            },
            center.addObserver(forName: UIApplication.willEnterForegroundNotification, object: nil, queue: .main) { [weak self] _ in
                self?.handleForeground()
            },
            center.addObserver(forName: UIApplication.didBecomeActiveNotification, object: nil, queue: .main) { [weak self] _ in
                self?.handleForeground()
            },
        ]
        wakeup.setEventHandler { [weak self] in
            self?.drawFrameOnRenderQueue(layer: activeLayer)
        }
        wakeup.activate()
    }

    required init?(coder: NSCoder) { nil }

    deinit {
        displayLink?.invalidate()
        renderState.withLock {
            $0.pendingDrawableRetry?.cancel()
            $0.pendingDrawableRetry = nil
        }
        observers.forEach { NotificationCenter.default.removeObserver($0) }
        wakeup.cancel()
    }

    override var isHidden: Bool {
        didSet {
            syncCanRender()
            if !isHidden { wakeup.add(data: 1) }
        }
    }

    private func syncCanRender() {
        let ready = !inBackground &&
            UIApplication.shared.applicationState != .background &&
            window != nil &&
            !isHidden &&
            !bounds.isEmpty
        renderState.withLock {
            if $0.canRender != ready {
                $0.generation &+= 1
                $0.pendingDrawableRetry?.cancel()
                $0.pendingDrawableRetry = nil
                $0.drawableRetries = 0
            }
            $0.canRender = ready
        }
    }

    private func handleForeground() {
        let wasBackground = inBackground
        inBackground = false
        updateLink()
        syncCanRender()
        if wasBackground {
            resetDrawableRetries()
            wakeup.add(data: 1)
        }
    }

    func show(pixels source: PixelMailbox?) {
        let previous = renderState.withLock { $0.pixels }
        guard previous !== source else { return }
        resetDrawableRetries()
        previous?.setWakeup(nil)
        renderState.withLock {
            $0.retryPixel = -1
            $0.generation &+= 1
            $0.pixels = source
            $0.lastPixel = -1
        }
        metal.opacity = source == nil ? 0 : 1
        source?.setWakeup(wakeup)
        updateLink()
        wakeup.add(data: 1)
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        syncCanRender()
        resetDrawableRetries()
        updateLink()
        wakeup.add(data: 1)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        syncCanRender()
        let scale = window?.windowScene?.screen.scale ?? traitCollection.displayScale
        let newSize = CGSize(width: (bounds.width * scale).rounded(), height: (bounds.height * scale).rounded())
        guard metal.drawableSize != newSize else { return }
        metal.drawableSize = newSize
        resetDrawableRetries()
        renderState.withLock {
            $0.generation &+= 1
            $0.lastPixel = -1
        }
        wakeup.add(data: 1)
    }

    private nonisolated func fit(_ image: CGSize, in bounds: CGRect) -> CGRect {
        let scale = min(bounds.width / image.width, bounds.height / image.height)
        let size = CGSize(width: image.width * scale, height: image.height * scale)
        return CGRect(x: bounds.midX - size.width / 2, y: bounds.midY - size.height / 2,
                      width: size.width, height: size.height)
    }

    var inputArea: CGRect {
        let size = renderState.withLock { $0.imageSize }
        return size.width > 0 && size.height > 0 ? fit(size, in: bounds) : bounds
    }

    /// Requests the panel's peak ProMotion refresh rate (e.g. 120 Hz) while
    /// streaming so iOS Core Animation does not downclock to 60 Hz (+8.3 ms
    /// scanout latency) on raw `CAMetalLayer` presentation.
    static func preferredFrameRateRange(maxFramesPerSecond: Int, requiresLink: Bool = false) -> CAFrameRateRange? {
        guard maxFramesPerSecond > 60 || requiresLink else { return nil }
        let maxRate = Float(max(60, maxFramesPerSecond))
        let minRate: Float = maxFramesPerSecond > 60 ? maxRate : min(60, maxRate)
        return CAFrameRateRange(minimum: minRate, maximum: maxRate, preferred: maxRate)
    }

    private func updateLink() {
        displayLink?.invalidate()
        displayLink = nil
        #if DEBUG && targetEnvironment(simulator)
        renderState.withLock { $0.refresh = nil }
        let needsProbeLink = probe != nil
        #else
        let needsProbeLink = false
        #endif
        let hasPixels = renderState.withLock { $0.pixels != nil }
        guard !inBackground, hasPixels, let screen = window?.windowScene?.screen,
              let range = Self.preferredFrameRateRange(
                  maxFramesPerSecond: screen.maximumFramesPerSecond,
                  requiresLink: needsProbeLink
              ) else { return }
        let link = screen.displayLink(withTarget: DisplayLinkProxy(owner: self), selector: #selector(DisplayLinkProxy.tick(_:)))
        link?.preferredFrameRateRange = range
        link?.add(to: .main, forMode: .common)
        displayLink = link
    }

    /// The refresh rate iOS actually runs, not the one the app asked for.
    private func recordRefreshRate(_ link: CADisplayLink) {
        guard FlightRecorder.isEnabled else {
            loggedRefreshHz = 0
            return
        }
        let interval = link.targetTimestamp - link.timestamp
        guard interval > 0 else { return }
        let hz = Int((1 / interval).rounded())
        // Ignore timer noise around the same rate.
        guard abs(hz - loggedRefreshHz) > 5 else { return }
        loggedRefreshHz = hz
        FlightRecorder.shared.record(cat: "video", event: "video.refresh_rate", fields: ["hz": hz])
    }

    fileprivate func refreshTick(_ link: CADisplayLink) {
        recordRefreshRate(link)
        #if DEBUG && targetEnvironment(simulator)
        renderState.withLock { $0.refresh = (link.targetTimestamp, max(link.duration, 0.001)) }
        if probe?.vsyncBaseline == true {
            let activeLayer = metal
            renderQueue.async { [weak self] in
                self?.drawFrameOnRenderQueue(layer: activeLayer, fromRefresh: true)
            }
        }
        #endif
    }

    #if DEBUG && targetEnvironment(simulator)
    private nonisolated func recordNetworkFrame(_ command: MTLCommandBuffer, width: Int, height: Int,
                                                transport: VideoTransport, probe: NetworkProbe?) {
        guard let probe else { return }
        command.addCompletedHandler { [weak probe] command in
            guard command.status == .completed else { return }
            let at = CACurrentMediaTime()
            DispatchQueue.main.async {
                probe?.recordRender(at: at, width: width, height: height, transport: transport)
            }
        }
    }
    #endif

    private nonisolated func drawFrameOnRenderQueue(layer activeLayer: CAMetalLayer, fromRefresh: Bool = false) {
        dispatchPrecondition(condition: .onQueue(renderQueue))
        #if DEBUG && targetEnvironment(simulator)
        if renderOnVsync && !fromRefresh {
            return
        }
        let startedAt = CACurrentMediaTime()
        #endif
        guard let context else { return }
        let frame: (PixelMailbox.Entry, UInt64)? = renderState.withLock { state in
            guard state.canRender, !state.busy, let pixels = state.pixels else { return nil }
            guard let next = pixels.latest(after: state.lastPixel) else { return nil }
            if next.number == 0 && next.buffer == nil { return nil }
            if state.retryPixel != next.number {
                state.pendingDrawableRetry?.cancel()
                state.pendingDrawableRetry = nil
                state.drawableRetries = 0
                state.retryPixel = next.number
            }
            return (next, state.generation)
        }
        guard let (waiting, generation) = frame else { return }

        let drawableStart = CACurrentMediaTime()
        guard let drawable = nextDrawable(activeLayer) else {
            if FlightRecorder.isEnabled {
                let retries = renderState.withLock { $0.drawableRetries }
                FlightRecorder.shared.record(cat: "video", event: "video.drawable_nil", fields: [
                    "mailbox_number": waiting.number,
                    "retries": retries,
                ])
            }
            scheduleDrawableRetryOnRenderQueue(generation: generation)
            return
        }
        let drawableWaitUs = Int64(max(0, (CACurrentMediaTime() - drawableStart) * 1_000_000))
        // The wait for a drawable can last a whole refresh. Draw what arrived
        // meanwhile instead of a frame that is already old.
        let newest: PixelMailbox.Entry? = renderState.withLock { state in
            guard state.generation == generation else { return nil }
            return state.pixels?.latest(after: waiting.number)
        }
        let entry = newest ?? waiting
        guard let command = queue?.makeCommandBuffer() else { return }
        let destination = CGRect(x: 0, y: 0, width: drawable.texture.width, height: drawable.texture.height)
        let renderStart = CACurrentMediaTime()
        var directRendered = false
        let nextRenderPath: VideoRenderPath
        let nextImageSize: CGSize?
        #if DEBUG && targetEnvironment(simulator)
        var pixelSample: (FrameMarker, Int, Int)?
        #endif
        if let buffer = entry.buffer {
            let size = CGSize(width: CVPixelBufferGetWidth(buffer), height: CVPixelBufferGetHeight(buffer))
            nextImageSize = size
            let rect = fit(size, in: destination)
            directRendered = nv12Renderer?.render(buffer: buffer, to: drawable.texture,
                                                  commandBuffer: command, rect: rect) ?? false
            nextRenderPath = directRendered ? .metalNV12 : .coreImageFallback
            if !directRendered {
                let black = CIImage(color: .black).cropped(to: destination)
                let image = CIImage(cvPixelBuffer: buffer)
                let scale = rect.width / size.width
                let output = image.transformed(by: CGAffineTransform(scaleX: scale, y: scale))
                    .transformed(by: CGAffineTransform(translationX: rect.minX, y: rect.minY))
                    .composited(over: black)
                context.render(output, to: drawable.texture, commandBuffer: command, bounds: destination, colorSpace: color)
            }
            #if DEBUG && targetEnvironment(simulator)
            recordNetworkFrame(command, width: CVPixelBufferGetWidth(buffer), height: CVPixelBufferGetHeight(buffer),
                               transport: .udp, probe: renderState.withLock { $0.networkProbe })
            if latencyEnabled, let marker = FrameMarker.read(buffer) {
                pixelSample = (marker, CVPixelBufferGetWidth(buffer), CVPixelBufferGetHeight(buffer))
            }
            #endif
        } else {
            nextRenderPath = .none
            nextImageSize = nil
            let black = CIImage(color: .black).cropped(to: destination)
            context.render(black, to: drawable.texture, commandBuffer: command, bounds: destination, colorSpace: color)
        }
        let current = renderState.withLock { state in
            guard state.generation == generation else { return false }
            if let nextImageSize { state.imageSize = nextImageSize }
            if nextRenderPath != .none { state.renderPath = nextRenderPath }
            state.lastPixel = entry.number
            state.busy = true
            state.pendingDrawableRetry?.cancel()
            state.pendingDrawableRetry = nil
            state.drawableRetries = 0
            return true
        }
        guard current else { return }
        if let buffer = entry.buffer {
            GamingProbe.shared.observe(drawable, buffer: buffer, received: entry.receivedAt, render: renderStart)
        }
        command.present(drawable)
        let commitAt = CACurrentMediaTime()
        if FlightRecorder.isEnabled {
            let mailboxLatencyUs = Int64(max(0, (renderStart - entry.receivedAt) * 1_000_000))
            let encodeUs = Int64(max(0, (commitAt - renderStart) * 1_000_000))
            FlightRecorder.shared.record(cat: "video", event: "video.render_commit", fields: [
                "mailbox_number": entry.number,
                "drawable_wait_us": drawableWaitUs,
                "mailbox_latency_us": mailboxLatencyUs,
                "render_encode_us": encodeUs,
                "direct_nv12": directRendered,
                "pixel_format": VTDecoderOutput.name(entry.buffer.map(CVPixelBufferGetPixelFormatType) ?? 0),
            ])
        }
        #if DEBUG && targetEnvironment(simulator)
        if let (marker, width, height) = pixelSample, let refresh = renderState.withLock({ $0.refresh }) {
            let submittedAt = CACurrentMediaTime()
            let receivedAt = entry.receivedAt
            command.addCompletedHandler { [weak self] command in
                guard command.status == .completed else { return }
                let completedAt = CACurrentMediaTime()
                let ticks = ceil((completedAt - refresh.target) / refresh.interval)
                let at = refresh.target + ticks * refresh.interval
                let stages = LatencyProbe.Stages(rtp: 0, decoder: nil, mailbox: receivedAt,
                                                 renderStart: startedAt, submit: submittedAt, gpuEnd: completedAt)
                DispatchQueue.main.async {
                    self?.probe?.record(marker, at: at, width: width, height: height, stages: stages)
                }
            }
        }
        #endif
        let entryReceivedAt = entry.receivedAt
        let entryNumber = entry.number
        command.addCompletedHandler { [weak self] _ in
            if FlightRecorder.isEnabled {
                let done = CACurrentMediaTime()
                let gpuUs = Int64(max(0, (done - commitAt) * 1_000_000))
                let presentLatencyUs = Int64(max(0, (done - entryReceivedAt) * 1_000_000))
                FlightRecorder.shared.record(cat: "video", event: "video.render_complete", fields: [
                    "mailbox_number": entryNumber,
                    "gpu_us": gpuUs,
                    "present_latency_us": presentLatencyUs,
                ])
            }
            guard let self else { return }
            let hasNewer = self.renderState.withLock { state -> Bool in
                state.busy = false
                return state.pixels?.latest(after: state.lastPixel) != nil
            }
            if hasNewer { self.wakeup.add(data: 1) }
        }
        command.commit()
    }

    private nonisolated func scheduleDrawableRetryOnRenderQueue(generation: UInt64) {
        let retry: DispatchWorkItem? = renderState.withLock { state in
            guard state.generation == generation else { return nil }
            guard state.pendingDrawableRetry == nil, state.drawableRetries < Self.maxDrawableRetries else {
                return nil
            }
            state.drawableRetries += 1
            let item = DispatchWorkItem { [weak self] in
                guard let self else { return }
                let ready = self.renderState.withLock { state -> Bool in
                    guard state.generation == generation else { return false }
                    state.pendingDrawableRetry = nil
                    return state.canRender
                }
                guard ready else { return }
                self.wakeup.add(data: 1)
            }
            state.pendingDrawableRetry = item
            return item
        }
        guard let retry else { return }
        renderQueue.asyncAfter(deadline: .now() + .milliseconds(Self.drawableRetryDelayMs), execute: retry)
    }

    private func resetDrawableRetries() {
        renderState.withLock {
            $0.pendingDrawableRetry?.cancel()
            $0.pendingDrawableRetry = nil
            $0.drawableRetries = 0
        }
    }
}
