import Foundation
import SwiftUI

/// Plays one camera: owns the stream session and the renderer, and turns the
/// session's events into a `PlaybackState`.
@MainActor
final class PlayerModel: ObservableObject, CameraViewing {
    /// Identifies this player as a view of its camera when it is the expanded view's.
    let viewID = UUID()
    var viewCameraID: UInt64 { camera.id }
    var viewState: PlaybackState { state }
    var viewIsRecording: Bool { capture.isRecordingMarked }

    @Published private(set) var state = PlaybackState.stopped {
        // Snapshots and recordings follow the stream: a snapshot in progress is
        // cancelled when it stops being live.
        didSet { capture.setLive(state == .live) }
    }
    let camera: Camera
    /// This surface's snapshot and recording. A view that replaces another after a
    /// saved camera change takes over its capture, so a recording goes on.
    let capture: SurfaceCapture
    /// Called on the main actor after every change of `state`.
    var onStateChange: ((PlaybackState) -> Void)?
    let renderer = VideoRenderer()

    private let makeConfig: () async throws -> StreamSession.Config
    nonisolated(unsafe) private var session: StreamSession?
    /// Identifies the current play request; events of older ones are ignored.
    private var generation = 0
    /// The pending address lookup and session start of the current play request.
    private var playTask: Task<Void, Never>?

    init(camera: Camera, capture: SurfaceCapture? = nil,
         makeConfig: @escaping () async throws -> StreamSession.Config) {
        self.camera = camera
        self.makeConfig = makeConfig
        self.capture = capture ?? SurfaceCapture()
        let renderer = self.renderer
        self.capture.bind(
            SurfaceCapture.Source(
                name: camera.name, makeConfig: makeConfig, picture: { renderer.latestPicture }))
    }

    /// Starts (or restarts, resetting the backoff) playback.
    func play() {
        closeSession()
        generation += 1
        playTask?.cancel()
        let generation = generation
        transition(.play)
        playTask = Task { [weak self] in
            guard let self else { return }
            do {
                let config = try await makeConfig()
                guard generation == self.generation else { return }
                let handlers = StreamSession.Handlers(
                    onStatus: { [weak self] event in
                        Self.onMain { self?.apply(.stream(event), generation: generation) }
                    },
                    onFirstPicture: { [weak self] in
                        Self.onMain { self?.apply(.firstPicture, generation: generation) }
                    },
                    onDecoderUnavailable: { [weak self] message in
                        Self.onMain { self?.apply(.decoderUnavailable(message), generation: generation) }
                    })
                session = try StreamSession(config: config, renderer: renderer, handlers: handlers)
            } catch {
                guard generation == self.generation else { return }
                state = .error(error.localizedDescription)
                onStateChange?(state)
            }
        }
    }

    /// Events keep the order they were sent in: a main-queue block, unlike a
    /// `Task`, runs in FIFO order.
    private nonisolated static func onMain(_ body: @escaping @MainActor () -> Void) {
        DispatchQueue.main.async { MainActor.assumeIsolated(body) }
    }

    deinit {
        // Never block the main thread on the stream's stop.
        guard let session else { return }
        session.detach()
        DispatchQueue.global(qos: .userInitiated).async { session.stop() }
    }

    func stop() {
        generation += 1
        playTask?.cancel()
        playTask = nil
        closeSession()
        transition(.stop)
    }

    /// The surface closes for good: stops the stream and finalizes its recording in
    /// the background (a plain `stop()` leaves a recording running).
    func close() {
        stop()
        capture.close()
    }

    /// Closes the stream of a playing tile that stayed out of view. The user's
    /// wish to play stays (the button shows Stop); `resumeFromPause` reconnects.
    func pauseOutOfView() {
        guard state.wantsPlayback, state != .pausedOutOfView else { return }
        generation += 1
        playTask?.cancel()
        playTask = nil
        closeSession()
        transition(.pauseOutOfView)
    }

    /// Reconnects a tile that was paused out of view.
    func resumeFromPause() {
        if state == .pausedOutOfView { play() }
    }

    /// A tile whose view closed while the grid is not on screen: it wants to play
    /// but connects only when it is seen again.
    func holdOutOfView() {
        guard state == .stopped else { return }
        transition(.holdOutOfView)
    }

    private func apply(_ event: PlaybackState.Event, generation: Int) {
        guard generation == self.generation else { return }
        transition(event)
        if case .error = state { closeSession() }
    }

    private func transition(_ event: PlaybackState.Event) {
        let previous = state
        let next = previous.reduced(by: event)
        if next != previous {
            state = next
            onStateChange?(next)
        }
        // Every state but live drops the picture.
        if previous == .live && next != .live { renderer.clear() }
    }

    /// Detaches the session from the view at once, then stops it off the main
    /// thread: `viewer_stream_stop` waits for a running callback.
    private func closeSession() {
        guard let session else { return }
        self.session = nil
        session.detach()
        renderer.clear()
        DispatchQueue.global(qos: .userInitiated).async { session.stop() }
    }
}
