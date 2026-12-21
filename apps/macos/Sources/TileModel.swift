import Foundation

/// One camera's tile in the grid: its player plus the rules of the UI spec
/// (docs/ui-spec/tiles-and-states.md) for playing only while seen and for
/// stepping aside while a view of the camera is open.
@MainActor
final class TileModel: ObservableObject, Identifiable {
    /// A playing tile that stays out of view this long closes its stream.
    nonisolated static let pauseDelay: Duration = .seconds(10)

    let player: PlayerModel
    /// The tile's PTZ toggle, pan/tilt link and digital zoom.
    let input: SurfaceInput
    nonisolated let id: UInt64
    private(set) var camera: Camera

    /// An expanded view of this camera is open: the tile's stream is stopped and its
    /// Play button disabled.
    @Published private(set) var isCovered = false
    /// Whether the user wanted playback when the view opened.
    private(set) var wasPlaying = false

    private let pauseDelay: Duration
    private var gridShowing = true
    private var inViewport = true
    private var pauseTask: Task<Void, Never>?
    /// Forwards every state change (the sidebar follows it).
    var onChange: (() -> Void)?

    init(camera: Camera, pauseDelay: Duration = TileModel.pauseDelay,
         player: PlayerModel? = nil, openPtz: PtzOpen? = nil, capture: SurfaceCapture? = nil,
         makeConfig: @escaping (Camera) async throws -> StreamSession.Config) {
        self.camera = camera
        self.id = camera.id
        self.pauseDelay = pauseDelay
        let tileCamera = camera.forTile
        self.player = player ?? PlayerModel(camera: tileCamera, capture: capture) { try await makeConfig(tileCamera) }
        // Pan/tilt of a tile uses the lowest-resolution profile, the one it plays.
        self.input = SurfaceInput(camera: tileCamera, open: openPtz)
        self.player.onStateChange = { [weak self] _ in
            self?.refreshPauseTimer()
            self?.onChange?()
        }
    }

    var state: PlaybackState { player.state }

    /// A tile counts as out of view while the grid is not on screen or the tile is scrolled away.
    var isHidden: Bool { !gridShowing || !inViewport }

    // MARK: User actions

    func play() {
        guard !isCovered else { return }
        player.play()
    }

    func stop() {
        pauseTask?.cancel()
        player.stop()
    }

    // MARK: Visibility

    func setGridShowing(_ showing: Bool) {
        guard gridShowing != showing else { return }
        gridShowing = showing
        visibilityChanged()
    }

    func setInViewport(_ visible: Bool) {
        guard inViewport != visible else { return }
        inViewport = visible
        visibilityChanged()
    }

    private func visibilityChanged() {
        if isHidden {
            refreshPauseTimer()
        } else {
            pauseTask?.cancel()
            pauseTask = nil
            // Seen again: reconnect at once.
            if !isCovered { player.resumeFromPause() }
        }
    }

    /// Starts the grace period when a playing, silent tile is hidden. The app has no
    /// audio yet, so no tile is audible and every hidden tile pauses.
    private func refreshPauseTimer() {
        let shouldRun = isHidden && player.state.wantsPlayback && player.state != .pausedOutOfView
        if !shouldRun {
            pauseTask?.cancel()
            pauseTask = nil
            return
        }
        guard pauseTask == nil else { return }
        pauseTask = Task { [weak self, pauseDelay] in
            try? await Task.sleep(for: pauseDelay)
            guard !Task.isCancelled, let self else { return }
            self.pauseTask = nil
            if self.isHidden { self.player.pauseOutOfView() }
        }
    }

    // MARK: Views of the camera

    /// The first view of this camera opened: stop the tile and remember whether it
    /// was playing.
    func cover() {
        guard !isCovered else { return }
        wasPlaying = player.state.wantsPlayback
        isCovered = true
        stop()
        onChange?()
    }

    /// The last view of this camera closed: resume if it was playing. While the grid is
    /// not on screen it resumes as hidden and reconnects only when the grid is shown.
    func uncover(resume allowed: Bool = true) {
        guard isCovered else { return }
        isCovered = false
        let resume = wasPlaying && allowed
        wasPlaying = false
        if resume {
            if isHidden { player.holdOutOfView() } else { player.play() }
        }
        onChange?()
    }

    /// Takes a saved change the stream does not depend on, without restarting it.
    func adopt(_ camera: Camera) {
        self.camera = camera
        // A saved change turns the toggle off; the zoom stays (the stream did not reconnect).
        input.setOn(false)
        player.capture.rename(camera.name)
        objectWillChange.send()
    }

    /// Carries a wish to play over to a replacement tile whose view is still open.
    func markWasPlaying() { wasPlaying = true }

    /// The tile goes away. Its recording is finalized unless a replacement tile takes
    /// the capture over (a saved camera change keeps a recording going).
    func shutdown(keepingCapture: Bool = false) {
        pauseTask?.cancel()
        pauseTask = nil
        player.onStateChange = nil
        onChange = nil
        input.shutdown()
        if keepingCapture { player.stop() } else { player.close() }
    }

    /// The surface closes while the tile stays: the Loading page or the window closing.
    func closeSurface() {
        pauseTask?.cancel()
        pauseTask = nil
        player.close()
    }
}
