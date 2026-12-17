import CoreVideo
import CoreImage
import Metal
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
    override class var layerClass: AnyClass { CAMetalLayer.self }
    private var metal: CAMetalLayer { layer as! CAMetalLayer }
    private let color = CGColorSpace(name: CGColorSpace.sRGB)!
    private let queue: MTLCommandQueue?
    private let context: CIContext?
    private let nv12Renderer: MetalNV12Renderer?
    private let nextDrawable: (CAMetalLayer) -> CAMetalDrawable?
    private let wakeup = DispatchSource.makeUserDataAddSource(queue: .main)
    private var busy = false
    private(set) var inBackground = false
    private static let maxDrawableRetries = 4
    private var drawableRetries = 0
    // Failed draws leave lastPixel unchanged, so track their frame number separately.
    private var retryPixel = -1
    private var pendingDrawableRetry: DispatchWorkItem?
    private var observers: [NSObjectProtocol] = []
    private var imageSize = CGSize.zero
    private var pixels: PixelMailbox?
    private(set) var lastPixel = -1
    private(set) var renderPath: VideoRenderPath = .none
    private var displayLink: CADisplayLink?
    #if DEBUG && targetEnvironment(simulator)
    weak var probe: LatencyProbe?
    weak var networkProbe: NetworkProbe?
    private var refresh: (target: CFTimeInterval, interval: CFTimeInterval)?
    #endif

    init(nextDrawable: @escaping (CAMetalLayer) -> CAMetalDrawable? = { $0.nextDrawable() }) {
        let device = MTLCreateSystemDefaultDevice()
        queue = device?.makeCommandQueue()
        context = device.map { CIContext(mtlDevice: $0, options: [.cacheIntermediates: false]) }
        nv12Renderer = device.flatMap { MetalNV12Renderer(device: $0) }
        self.nextDrawable = nextDrawable
        super.init(frame: .zero)
        metal.device = device
        metal.pixelFormat = .bgra8Unorm
        metal.colorspace = color
        metal.framebufferOnly = false
        metal.maximumDrawableCount = 2
        backgroundColor = .black
        inBackground = UIApplication.shared.applicationState == .background
        let center = NotificationCenter.default
        observers = [
            center.addObserver(forName: UIApplication.didEnterBackgroundNotification, object: nil, queue: .main) { [weak self] _ in
                self?.inBackground = true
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
        wakeup.setEventHandler { [weak self] in self?.drawFrame() }
        wakeup.activate()
    }

    required init?(coder: NSCoder) { nil }

    deinit {
        displayLink?.invalidate()
        pendingDrawableRetry?.cancel()
        observers.forEach { NotificationCenter.default.removeObserver($0) }
        wakeup.cancel()
    }

    private func handleForeground() {
        let wasBackground = inBackground
        inBackground = false
        updateLink()
        if wasBackground {
            resetDrawableRetries()
            wakeup.add(data: 1)
        }
    }

    func show(pixels source: PixelMailbox?) {
        guard pixels !== source else { return }
        resetDrawableRetries()
        retryPixel = -1
        pixels?.setWakeup(nil)
        pixels = source
        lastPixel = -1
        metal.opacity = pixels == nil ? 0 : 1
        source?.setWakeup(wakeup)
        updateLink()
        wakeup.add(data: 1)
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        resetDrawableRetries()
        updateLink()
        wakeup.add(data: 1)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        let scale = window?.windowScene?.screen.scale ?? traitCollection.displayScale
        let newSize = CGSize(width: (bounds.width * scale).rounded(), height: (bounds.height * scale).rounded())
        guard metal.drawableSize != newSize else { return }
        metal.drawableSize = newSize
        resetDrawableRetries()
        lastPixel = -1
        wakeup.add(data: 1)
    }

    private func fit(_ image: CGSize, in bounds: CGRect) -> CGRect {
        let scale = min(bounds.width / image.width, bounds.height / image.height)
        let size = CGSize(width: image.width * scale, height: image.height * scale)
        return CGRect(x: bounds.midX - size.width / 2, y: bounds.midY - size.height / 2,
                      width: size.width, height: size.height)
    }

    var inputArea: CGRect {
        imageSize.width > 0 && imageSize.height > 0 ? fit(imageSize, in: bounds) : bounds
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
        refresh = nil
        let needsProbeLink = probe != nil
        #else
        let needsProbeLink = false
        #endif
        guard !inBackground, pixels != nil, let screen = window?.windowScene?.screen,
              let range = Self.preferredFrameRateRange(
                  maxFramesPerSecond: screen.maximumFramesPerSecond,
                  requiresLink: needsProbeLink
              ) else { return }
        let link = screen.displayLink(withTarget: DisplayLinkProxy(owner: self), selector: #selector(DisplayLinkProxy.tick(_:)))
        link?.preferredFrameRateRange = range
        link?.add(to: .main, forMode: .common)
        displayLink = link
    }

    fileprivate func refreshTick(_ link: CADisplayLink) {
        #if DEBUG && targetEnvironment(simulator)
        refresh = (link.targetTimestamp, max(link.duration, 0.001))
        if probe?.vsyncBaseline == true { drawFrame(fromRefresh: true) }
        #endif
    }

    #if DEBUG && targetEnvironment(simulator)
    private func recordNetworkFrame(_ command: MTLCommandBuffer, width: Int, height: Int,
                                    transport: VideoTransport) {
        guard let networkProbe else { return }
        command.addCompletedHandler { [weak networkProbe] command in
            guard command.status == .completed else { return }
            let at = CACurrentMediaTime()
            DispatchQueue.main.async {
                networkProbe?.recordRender(at: at, width: width, height: height, transport: transport)
            }
        }
    }
    #endif

    private func drawFrame(fromRefresh: Bool = false) {
        #if DEBUG && targetEnvironment(simulator)
        if probe?.vsyncBaseline == true && !fromRefresh { return }
        let startedAt = CACurrentMediaTime()
        #endif
        guard !busy, !inBackground, UIApplication.shared.applicationState != .background,
              window != nil, !isHidden, !bounds.isEmpty, let context else { return }
        // Data-channel (VideoToolbox) path takes precedence over the RTP path.
        if let entry = pixels?.latest(after: lastPixel) {
            if retryPixel != entry.number {
                resetDrawableRetries()
                retryPixel = entry.number
            }
            let drawableStart = CACurrentMediaTime()
            guard let drawable = nextDrawable(metal) else {
                if FlightRecorder.isEnabled {
                    FlightRecorder.shared.record(cat: "video", event: "video.drawable_nil", fields: [
                        "mailbox_number": entry.number,
                        "retries": drawableRetries,
                    ])
                }
                scheduleDrawableRetry()
                return
            }
            let drawableWaitUs = Int64(max(0, (CACurrentMediaTime() - drawableStart) * 1_000_000))
            guard let command = queue?.makeCommandBuffer() else { return }
            let destination = CGRect(x: 0, y: 0, width: drawable.texture.width, height: drawable.texture.height)
            let renderStart = CACurrentMediaTime()
            var directRendered = false
            #if DEBUG && targetEnvironment(simulator)
            var pixelSample: (FrameMarker, Int, Int)?
            #endif
            if let buffer = entry.buffer {
                #if DEBUG && targetEnvironment(simulator)
                recordNetworkFrame(command, width: CVPixelBufferGetWidth(buffer),
                                   height: CVPixelBufferGetHeight(buffer), transport: .udp)
                #endif
                imageSize = CGSize(width: CVPixelBufferGetWidth(buffer), height: CVPixelBufferGetHeight(buffer))
                let rect = fit(imageSize, in: destination)
                directRendered = nv12Renderer?.render(buffer: buffer, to: drawable.texture,
                                                      commandBuffer: command, rect: rect) ?? false
                renderPath = directRendered ? .metalNV12 : .coreImageFallback
                if !directRendered {
                    let black = CIImage(color: .black).cropped(to: destination)
                    let image = CIImage(cvPixelBuffer: buffer)
                    let scale = rect.width / imageSize.width
                    let output = image.transformed(by: CGAffineTransform(scaleX: scale, y: scale))
                        .transformed(by: CGAffineTransform(translationX: rect.minX, y: rect.minY))
                        .composited(over: black)
                    context.render(output, to: drawable.texture, commandBuffer: command, bounds: destination, colorSpace: color)
                }
                #if DEBUG && targetEnvironment(simulator)
                if probe != nil, let marker = FrameMarker.read(buffer) {
                    pixelSample = (marker, CVPixelBufferGetWidth(buffer), CVPixelBufferGetHeight(buffer))
                }
                #endif
            } else {
                let black = CIImage(color: .black).cropped(to: destination)
                context.render(black, to: drawable.texture, commandBuffer: command, bounds: destination, colorSpace: color)
            }
            lastPixel = entry.number
            busy = true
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
                ])
            }
            #if DEBUG && targetEnvironment(simulator)
            if let probe, let (marker, width, height) = pixelSample, let refresh {
                let submittedAt = CACurrentMediaTime()
                let receivedAt = entry.receivedAt
                command.addCompletedHandler { [weak probe] command in
                    guard command.status == .completed else { return }
                    let completedAt = CACurrentMediaTime()
                    let ticks = ceil((completedAt - refresh.target) / refresh.interval)
                    let at = refresh.target + ticks * refresh.interval
                    let stages = LatencyProbe.Stages(rtp: 0, decoder: nil, mailbox: receivedAt,
                                                    renderStart: startedAt, submit: submittedAt, gpuEnd: completedAt)
                    DispatchQueue.main.async {
                        probe?.record(marker, at: at, width: width, height: height, stages: stages)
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
                DispatchQueue.main.async {
                    guard let self else { return }
                    self.busy = false
                    if self.pixels?.latest(after: self.lastPixel) != nil { self.wakeup.add(data: 1) }
                }
            }
            command.commit()
            resetDrawableRetries()
            return
        }
    }

    private func scheduleDrawableRetry() {
        guard pendingDrawableRetry == nil, drawableRetries < Self.maxDrawableRetries else { return }
        drawableRetries += 1
        let retry = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.pendingDrawableRetry = nil
            guard !self.inBackground, self.window != nil, !self.isHidden else { return }
            self.wakeup.add(data: 1)
        }
        pendingDrawableRetry = retry
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(16), execute: retry)
    }

    private func resetDrawableRetries() {
        pendingDrawableRetry?.cancel()
        pendingDrawableRetry = nil
        drawableRetries = 0
    }
}
