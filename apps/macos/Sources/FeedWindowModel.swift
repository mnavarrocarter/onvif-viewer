import Foundation

/// One feed window's camera view: its player, its PTZ toggle and zoom, and the
/// switch that follows a saved camera change (docs/ui-spec/feed-window.md). The
/// window itself (AppKit) lives in `FeedWindowController`.
@MainActor
final class FeedWindowModel: ObservableObject, Identifiable, CameraViewing {
    let viewID = UUID()
    nonisolated var id: UUID { viewID }
    private let makeConfigFor: (Camera) async throws -> StreamSession.Config
    private let openPtz: PtzOpen?

    @Published private(set) var camera: Camera
    @Published private(set) var player: PlayerModel
    @Published private(set) var input: SurfaceInput

    /// Called after the camera or the stream state changed (the title bar, the sidebar).
    var onChange: (() -> Void)?
    private(set) var isClosed = false

    init(camera: Camera, openPtz: PtzOpen?, makeConfig: @escaping (Camera) async throws -> StreamSession.Config) {
        self.camera = camera
        self.openPtz = openPtz
        self.makeConfigFor = makeConfig
        self.player = Self.makePlayer(camera, capture: nil, makeConfig: makeConfig)
        self.input = SurfaceInput(camera: camera, open: openPtz)
        wire(player)
    }

    var viewCameraID: UInt64 { camera.id }
    var viewState: PlaybackState { player.state }
    var viewIsRecording: Bool { player.capture.isRecordingMarked }
    var title: String { camera.name }
    var subtitle: String { camera.subtitle }

    private static func makePlayer(
        _ camera: Camera, capture: SurfaceCapture?, makeConfig: @escaping (Camera) async throws -> StreamSession.Config
    ) -> PlayerModel {
        PlayerModel(camera: camera, capture: capture) { try await makeConfig(camera) }
    }

    private func wire(_ player: PlayerModel) {
        player.onStateChange = { [weak self] _ in
            self?.objectWillChange.send()
            self?.onChange?()
        }
        player.capture.onChange = { [weak self] in self?.onChange?() }
    }

    /// A feed window connects as soon as it opens.
    func start() { player.play() }

    /// Retry: reconnects at once and resets the backoff.
    func retry() { player.play() }

    /// A saved change to the camera, a rename included, switches the view: PTZ off and
    /// movement stopped, a pending snapshot cancelled, the stream closed and the
    /// picture cleared, the zoom reset, the title updated, pan/tilt support checked
    /// again, and a new connection. A recording is not affected: it keeps its own
    /// connection and the capture carries over.
    func apply(_ next: Camera) {
        guard !isClosed, next != camera else { return }
        let oldPlayer = player
        let oldInput = input
        oldInput.shutdown()  // toggle off, movement stopped, zoom dropped
        oldPlayer.onStateChange = nil
        oldPlayer.stop()  // closes the stream, clears the picture, cancels a snapshot
        camera = next
        player = Self.makePlayer(next, capture: oldPlayer.capture, makeConfig: makeConfigFor)
        input = SurfaceInput(camera: next, open: openPtz)
        wire(player)
        player.play()
        onChange?()
    }

    /// The window closed: stream stopped, PTZ stopped and released, zoom dropped, a
    /// recording finalized in the background.
    func close() {
        guard !isClosed else { return }
        isClosed = true
        input.shutdown()
        player.onStateChange = nil
        player.close()
    }
}
