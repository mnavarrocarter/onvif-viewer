import AVFoundation
import AppKit
import SwiftUI

/// Hosts the renderer's display layer inside a clipping layer of its own backing
/// layer. The layer belongs to one view at a time: a tile that moves to another row
/// gets a new view, and the old view's teardown must not take the layer away from it.
///
/// Digital zoom is done here, on the GPU: the display layer is scaled and moved
/// inside the clip, which is the picture rectangle, so no frame is copied. With
/// an `input`, the view also takes the wheel, pinch and drag while the surface's
/// PTZ toggle is on (docs/ui-spec/ptz-and-digital-zoom.md).
struct VideoSurface: NSViewRepresentable {
    let renderer: VideoRenderer
    var zoom = ZoomState.fit
    /// The picture's aspect ratio before a frame arrives (the camera's declared one).
    var declaredAspect = PictureGeometry.defaultAspect
    var input: SurfaceInput?
    /// Height of the control row over the video's bottom edge: it keeps the wheel.
    var controlsHeight: CGFloat = 0

    func makeNSView(context: Context) -> SurfaceView { SurfaceView(renderer.layer) }

    func updateNSView(_ view: SurfaceView, context: Context) {
        view.renderer = renderer
        view.input = input
        view.active = input?.isOn ?? false
        view.controlsHeight = controlsHeight
        view.declaredAspect = declaredAspect
        view.adopt(renderer.layer)
        view.zoom = zoom
    }

    static func dismantleNSView(_ view: SurfaceView, coordinator: ()) { view.release() }

    final class SurfaceView: NSView {
        private var video: CALayer
        private let clip = CALayer()
        var renderer: VideoRenderer? {
            didSet {
                guard oldValue !== renderer else { return }
                oldValue?.setPictureChangeHandler(nil)
                renderer?.setPictureChangeHandler { [weak self] in
                    DispatchQueue.main.async { self?.layoutVideo() }
                }
                layoutVideo()
            }
        }
        /// The toggle is on: over a zoomed picture the cursor is an open hand.
        var active = false {
            didSet { if oldValue != active { window?.invalidateCursorRects(for: self) } }
        }
        var input: SurfaceInput?
        var controlsHeight: CGFloat = 0
        var declaredAspect = PictureGeometry.defaultAspect { didSet { if oldValue != declaredAspect { layoutVideo() } } }
        var zoom = ZoomState.fit {
            didSet {
                guard oldValue != zoom else { return }
                layoutVideo()
                window?.invalidateCursorRects(for: self)
            }
        }
        private var monitor: Any?
        private var dragStart: CGPoint?
        private var dragLast: CGPoint?
        private var dragging = false
        private var pinchScale: Double?

        init(_ video: CALayer) {
            self.video = video
            super.init(frame: .zero)
            wantsLayer = true
            clip.masksToBounds = true
            layer?.addSublayer(clip)
            adopt(video)
        }

        required init?(coder: NSCoder) { fatalError() }

        deinit { removeMonitor() }

        func adopt(_ layer: CALayer) {
            // A new renderer (the view switched profile) brings its own layer.
            if layer !== video, video.superlayer === clip { video.removeFromSuperlayer() }
            video = layer
            guard layer.superlayer !== clip else { return }
            layer.removeFromSuperlayer()
            clip.addSublayer(layer)
            layoutVideo()
        }

        /// Only removes the layer if this view still holds it.
        func release() {
            removeMonitor()
            if video.superlayer === clip {
                video.removeFromSuperlayer()
                renderer?.setPictureChangeHandler(nil)
            }
        }

        override func layout() {
            super.layout()
            layoutVideo()
        }

        /// The picture rectangle: the aspect-fit area of the frame, or of the
        /// declared ratio while there is no frame.
        var pictureRect: CGRect {
            PictureGeometry.fit(aspect: renderer?.pictureAspect ?? declaredAspect, in: bounds.size)
        }

        private func layoutVideo() {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            if zoom.isZoomed {
                // Both in the view's bottom-up coordinates; the picture is centred, so
                // flipping y leaves its rectangle as it is.
                let picture = pictureRect
                let frame = PictureGeometry.zoomedFrame(zoom: zoom, picture: picture)
                clip.frame = picture
                video.frame = CGRect(
                    x: frame.minX - picture.minX, y: bounds.height - frame.maxY - picture.minY,
                    width: frame.width, height: frame.height)
            } else {
                clip.frame = bounds
                video.frame = clip.bounds
            }
            CATransaction.commit()
        }

        // MARK: Pointer input

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            removeMonitor()
            guard window != nil else { return }
            monitor = NSEvent.addLocalMonitorForEvents(
                matching: [.scrollWheel, .magnify, .leftMouseDown, .leftMouseDragged, .leftMouseUp]
            ) { [weak self] event in self?.handle(event) ?? event }
        }

        private func removeMonitor() {
            if let monitor { NSEvent.removeMonitor(monitor) }
            monitor = nil
        }

        override func resetCursorRects() {
            if active, zoom.isZoomed {
                addCursorRect(CGRect(x: 0, y: controlsHeight, width: bounds.width, height: max(bounds.height - controlsHeight, 0)), cursor: .openHand)
            }
        }

        /// The point of the event in this view, if it is over the video and not the
        /// control row.
        private func location(of event: NSEvent) -> CGPoint? {
            guard event.window === window else { return nil }
            let point = convert(event.locationInWindow, from: nil)
            let area = CGRect(x: 0, y: controlsHeight, width: bounds.width, height: max(bounds.height - controlsHeight, 0))
            return area.contains(point) ? point : nil
        }

        private func anchor(of point: CGPoint) -> CGPoint {
            // Top-down, like the frame coordinates.
            PictureGeometry.unit(of: CGPoint(x: point.x, y: bounds.height - point.y), in: pictureRect)
        }

        private func handle(_ event: NSEvent) -> NSEvent? {
            guard let input else { return event }
            let on = MainActor.assumeIsolated { input.isOn }
            switch event.type {
            case .leftMouseUp:
                let wasDragging = dragging
                dragStart = nil
                dragLast = nil
                dragging = false
                if wasDragging { NSCursor.openHand.set() }
                return event
            case .leftMouseDown:
                dragging = false
                guard on, let point = location(of: event) else { return event }
                dragStart = point
                dragLast = point
                return event
            case .leftMouseDragged:
                guard on, let start = dragStart, var last = dragLast else { return event }
                let point = convert(event.locationInWindow, from: nil)
                if !dragging {
                    // A press that moves 4 points or less is a click, not a drag.
                    guard hypot(point.x - start.x, point.y - start.y) > 4 else { return event }
                    guard zoom.isZoomed else { return event }
                    dragging = true
                    last = start
                    NSCursor.closedHand.set()
                }
                let fit = pictureRect.size
                MainActor.assumeIsolated {
                    input.drag(dx: Double(point.x - last.x), dy: Double(last.y - point.y), fit: fit)
                }
                dragLast = point
                return event
            case .scrollWheel:
                guard on, let point = location(of: event) else { return event }
                // Modified wheel input and horizontal scrolling pass through.
                if !event.modifierFlags.intersection([.command, .option, .control]).isEmpty { return event }
                if abs(event.scrollingDeltaX) > abs(event.scrollingDeltaY) { return event }
                // The wheel over the picture is the toggle's, momentum included.
                guard event.momentumPhase.isEmpty else { return nil }
                let anchor = anchor(of: point)
                let time = event.timestamp
                let used = MainActor.assumeIsolated {
                    input.scroll(
                        delta: Double(event.scrollingDeltaY), precise: event.hasPreciseScrollingDeltas,
                        anchor: anchor, at: time)
                }
                return used ? nil : event
            case .magnify:
                guard on, let point = location(of: event) else { return event }
                let anchor = anchor(of: point)
                // The scale of a gesture accumulates and applies to the zoom it began at, so
                // the snap near 1x only judges the result, not each small step.
                if event.phase.contains(.began) || pinchScale == nil {
                    pinchScale = 1
                    MainActor.assumeIsolated { input.beginPinch() }
                }
                pinchScale = (pinchScale ?? 1) * (1 + Double(event.magnification))
                let scale = pinchScale ?? 1
                MainActor.assumeIsolated { input.pinch(scale: scale, anchor: anchor) }
                if !event.phase.intersection([.ended, .cancelled]).isEmpty { pinchScale = nil }
                return nil
            default:
                return event
            }
        }
    }
}

/// The status text over the video, with Retry where the surface offers it.
struct StatusOverlay: View {
    let state: PlaybackState
    var retry: (() -> Void)?

    var body: some View {
        if let text = state.statusText {
            VStack(spacing: 10) {
                Text(text)
                    .multilineTextAlignment(.center)
                    .foregroundStyle(.white)
                    .shadow(radius: 2)
                if let retry, state.canRetry {
                    Button("Retry", action: retry).buttonStyle(.borderedProminent)
                }
            }
            .padding()
        }
    }
}

/// A camera's name over its video, with a status dot for the stream.
struct CameraNameLabel: View {
    let text: String
    var recording = false

    var body: some View {
        HStack(spacing: 6) {
            if recording { RecordingDot() }
            Text(text)
                .lineLimit(1)
                .truncationMode(.tail)
        }
        .foregroundStyle(.white)
        .shadow(radius: 2)
        .padding(10)
    }
}

/// The expanded view: one camera filling the content area, letterboxed. It
/// connects as soon as it opens and, as in a feed window, has no Play or Stop
/// button; leaving it stops its stream. It has its own PTZ toggle and zoom.
struct ExpandedView: View {
    @ObservedObject var player: PlayerModel
    @ObservedObject var input: SurfaceInput
    @ObservedObject var capture: SurfaceCapture
    @FocusState private var focus: SurfaceFocus?
    @State private var controlsHeight: CGFloat = 0

    init(player: PlayerModel, input: SurfaceInput) {
        self.player = player
        self.input = input
        self.capture = player.capture
    }

    var body: some View {
        ZStack {
            VideoSurface(
                renderer: player.renderer, zoom: input.zoom, declaredAspect: player.camera.viewRatio, input: input,
                controlsHeight: controlsHeight)
                .focusable()
                .focused($focus, equals: .video)
            StatusOverlay(state: player.state) { player.play() }
            ZoomBadge(input: input, renderer: player.renderer, declaredAspect: player.camera.viewRatio)
            VStack {
                Spacer()
                HStack {
                    Spacer()
                    PtzToggleButton(input: input) { focus = .video }
                    CaptureControls(capture: capture)
                }
                .buttonStyle(.borderless)
                .focused($focus, equals: .controls)
                .foregroundStyle(.white)
                .padding(.horizontal, 8)
                .padding(.vertical, 6)
                .background(.black.opacity(0.45))
                .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { controlsHeight = $0 }
            }
        }
        .background(.black)
        .overlay(alignment: .topLeading) {
            CameraNameLabel(text: CameraTitle.title(for: player.camera), recording: capture.isRecordingMarked)
        }
        .surfaceKeys(input)
        .onChange(of: focus) { _, focus in
            // The error dialog takes the focus; pan/tilt problems never turn the toggle off.
            if focus == nil, input.notice == nil { input.setOn(false) }
        }
        .alert(
            input.notice?.title ?? "", isPresented: Binding(get: { input.notice != nil }, set: { if !$0 { input.dismissNotice(input.notice?.id ?? 0) } })
        ) {
            Button("OK") {}
        } message: {
            Text(input.notice?.text ?? "")
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(player.camera.name)
    }
}
