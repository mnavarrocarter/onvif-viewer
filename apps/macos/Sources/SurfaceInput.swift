import CoreGraphics
import Foundation

/// How a surface opens its pan/tilt connection for a camera profile. Events
/// arrive on the main actor. Throws `PtzSession.StartError` when the worker
/// cannot start; any other error means the check could not start.
typealias PtzOpen = @MainActor (
    _ camera: Camera, _ profile: String, _ onEvent: @escaping @Sendable @MainActor (PtzSession.Event) -> Void
) async throws -> PtzDriver

/// What a user sees after a pan/tilt problem: a toast on a tile, a dialog in the
/// expanded view.
struct SurfaceNotice: Equatable, Identifiable {
    let id: Int
    let title: String
    let text: String
}

/// The input state of one surface (a tile or the expanded view): its PTZ toggle,
/// the pan/tilt link and the digital zoom (docs/ui-spec/ptz-and-digital-zoom.md).
///
/// Digital zoom is only a display crop: nothing here reaches the camera. Arrow
/// keys only reach the camera (through the core's `viewer_ptz_set_arrow`), never
/// the zoomed picture.
@MainActor
final class SurfaceInput: ObservableObject {
    static let busyText = "Another viewer controls this camera. Pan and tilt start once it stops."

    @Published private(set) var isOn = false
    @Published private(set) var zoom = ZoomState.fit
    @Published private(set) var link: PtzLink
    @Published private(set) var notice: SurfaceNotice?

    /// Called when the toggle turns on: the owner turns the others off.
    var onTurnedOn: (() -> Void)?

    private var driver: PtzDriver?
    private var held: Set<PtzArrow> = []
    private var wheel = WheelNotches()
    private var noticeCount = 0
    private var connectTask: Task<Void, Never>?
    private var closed = false

    /// The profile pan/tilt controls: the one a surface plays, or the first the
    /// camera offers. Nil when there is none.
    static func target(of camera: Camera) -> String? {
        if let token = camera.selectedProfile, !token.isEmpty { return token }
        return camera.profiles.first?.token
    }

    /// Starts the support check for `camera`'s target at once, without blocking
    /// (`open` is asynchronous). Without `open` the link stays at `checking`.
    init(camera: Camera, open: PtzOpen?) {
        guard let profile = Self.target(of: camera) else {
            link = .noProfile
            return
        }
        link = .checking
        guard let open else { return }
        if camera.needsCredentials || camera.invalidAddress {
            link = .couldNotStartCheck
            return
        }
        connectTask = Task { [weak self] in
            do {
                let driver = try await open(camera, profile) { event in self?.apply(event) }
                guard let self, !self.closed else {
                    driver.close()
                    return
                }
                self.driver = driver
            } catch is PtzSession.StartError {
                self?.fail(.workerCouldNotStart)
            } catch {
                if !Task.isCancelled { self?.fail(.couldNotStartCheck) }
            }
        }
    }

    /// For tests: a surface with a ready driver.
    init(link: PtzLink, driver: PtzDriver?) {
        self.link = link
        self.driver = driver
    }

    private func fail(_ next: PtzLink) {
        guard !closed else { return }
        link = next
        releaseAll()
    }

    // MARK: Toggle

    func setOn(_ on: Bool) {
        guard on != isOn, !closed else { return }
        if on && !link.toggleEnabled { return }
        isOn = on
        if on { onTurnedOn?() } else { releaseAll() }
    }

    func toggle() { setOn(!isOn) }

    /// Turns the toggle on without the link check, so tests can reach "on".
    func setOnForTesting() {
        guard !isOn else { return }
        isOn = true
        onTurnedOn?()
    }

    /// Ends the surface: the toggle off, the connection closed, the zoom dropped.
    func shutdown() {
        setOn(false)
        closed = true
        connectTask?.cancel()
        connectTask = nil
        driver?.close()
        driver = nil
        zoom = .fit
        notice = nil
    }

    // MARK: Keys

    enum Phase { case down, `repeat`, up }

    /// Handles a key of the surface. True when the key is captured (acts and is
    /// not passed on).
    func key(_ action: SurfaceKeyAction, phase: Phase) -> Bool {
        guard isOn else { return false }
        switch action {
        case .passThrough:
            return false
        case .arrow(let arrow):
            guard link.capturesArrows else { return false }
            switch phase {
            case .down:
                if held.insert(arrow).inserted { driver?.setArrow(arrow, pressed: true) }
            case .repeat:
                // Auto-repeat never starts a movement: a key forgotten (link lost) must be pressed again.
                break
            case .up:
                // A release without a captured press is not ours.
                guard held.remove(arrow) != nil else { return false }
                driver?.setArrow(arrow, pressed: false)
            }
            return true
        case .zoomIn:
            if phase != .up { zoom = zoom.zoomedIn() }
            return true
        case .zoomOut:
            if phase != .up { zoom = zoom.zoomedOut() }
            return true
        case .resetZoom:
            if phase != .up { zoom = .fit }
            return true
        }
    }

    private func releaseAll() {
        guard !held.isEmpty else { return }
        held.removeAll()
        driver?.stop()
    }

    // MARK: Pointer

    /// Wheel or trackpad scroll over the picture: true when it was used for
    /// zoom (also at the limits, so the grid does not scroll).
    func scroll(delta: Double, precise: Bool, anchor: CGPoint, at time: TimeInterval) -> Bool {
        guard isOn else { return false }
        let notches = wheel.add(delta: delta, precise: precise, at: time)
        var next = zoom
        for _ in 0..<abs(notches) {
            next = notches > 0 ? next.zoomedIn(around: anchor) : next.zoomedOut(around: anchor)
        }
        zoom = next
        return true
    }

    private var pinchBase = ZoomState.fit

    /// A pinch begins: its scale applies to the zoom it began at.
    func beginPinch() { pinchBase = zoom }

    /// Pinch by the gesture's total `scale` since `beginPinch`.
    func pinch(scale: Double, anchor: CGPoint) {
        guard isOn, scale > 0 else { return }
        zoom = pinchBase.zoomed(by: scale, around: anchor)
    }

    /// Drag by pixels while zoomed, over a picture `fit` pixels at 1x.
    func drag(dx: Double, dy: Double, fit: CGSize) {
        guard isOn else { return }
        zoom = zoom.panned(dx: dx, dy: dy, fit: fit)
    }

    /// The zoom badge, and `0`. Works with the toggle off.
    func resetZoom() { zoom = .fit }

    // MARK: Worker events

    func apply(_ event: PtzSession.Event) {
        guard !closed else { return }
        switch event {
        case .link(let linkEvent):
            link = link.reduced(by: linkEvent)
            if !link.capturesArrows { releaseAll() }
        case .busy:
            post(title: "Camera in use", text: Self.busyText)
        case .error(let message):
            post(title: "Could not control camera", text: message)
        }
    }

    private func post(title: String, text: String) {
        noticeCount += 1
        notice = SurfaceNotice(id: noticeCount, title: title, text: text)
    }

    func dismissNotice(_ id: Int) {
        if notice?.id == id { notice = nil }
    }
}

extension Camera {
    /// The aspect ratio of the profile the expanded view plays, before a frame arrives.
    var viewRatio: Double {
        guard let profile = profiles.first(where: { $0.token == selectedProfile }), profile.width > 0, profile.height > 0
        else { return tileRatio }
        return Double(profile.width) / Double(profile.height)
    }
}
