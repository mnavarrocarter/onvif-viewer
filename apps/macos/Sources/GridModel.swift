import Foundation

/// The camera pages of the main window: the tile grid and the expanded view of
/// one camera (docs/ui-spec/window-and-navigation.md). It owns every tile and the
/// expanded view's player, and applies the stream rules between them.
@MainActor
final class GridModel: ObservableObject {
    enum Page: Equatable {
        case grid
        case expanded(UInt64)
    }

    @Published private(set) var page = Page.grid
    @Published private(set) var expandedPlayer: PlayerModel?
    /// The expanded view's PTZ toggle, pan/tilt link and digital zoom.
    @Published private(set) var expandedInput: SurfaceInput?
    /// Tiles in library order.
    @Published private(set) var tiles: [TileModel] = []

    /// What a stream needs to start, for a camera. Set by the window.
    var makeConfig: (Camera) async throws -> StreamSession.Config = { _ in
        throw ViewerError(status: -1, message: "The camera library is not open.")
    }

    /// How a surface opens its pan/tilt connection. Set by the window.
    var openPtz: PtzOpen?

    private var windowVisible = true
    private var cameras: [Camera] = []

    private var gridShowing: Bool {
        if case .grid = page { return windowVisible }
        return false
    }

    var expandedCamera: Camera? {
        if case .expanded(let id) = page { return cameras.first { $0.id == id } }
        return nil
    }

    func tile(for id: UInt64) -> TileModel? { tiles.first { $0.id == id } }

    /// The dot of a camera's sidebar row.
    func indicator(for camera: Camera) -> StatusIndicator {
        let viewState: PlaybackState?
        if case .expanded(camera.id) = page { viewState = expandedPlayer?.state } else { viewState = nil }
        return StatusIndicator.of(camera: camera, tile: tile(for: camera.id)?.state ?? .stopped, viewState: viewState)
    }

    /// Whether any surface of the camera is starting, recording or saving a recording:
    /// the red dot of its sidebar row.
    func isRecording(_ camera: Camera) -> Bool {
        if tile(for: camera.id)?.player.capture.isRecordingMarked == true { return true }
        if case .expanded(camera.id) = page { return expandedPlayer?.capture.isRecordingMarked == true }
        return false
    }

    /// A request to leave the expanded view that waits for the user's answer to
    /// `Stop recording?`.
    struct PendingLeave: Identifiable {
        let id = UUID()
        let proceed: () -> Void
    }

    @Published var pendingLeave: PendingLeave?

    /// Runs `action`, which leaves the expanded view, after asking when it records.
    private func leavingExpanded(_ action: @escaping () -> Void) {
        if expandedPlayer?.capture.recording.needsLeaveConfirmation == true {
            pendingLeave = PendingLeave(proceed: action)
        } else {
            action()
        }
    }

    // MARK: Library

    /// Follows the library: new cameras get a tile, removed ones lose it (and
    /// their expanded view closes). A camera saved with changes restarts what played.
    func sync(cameras new: [Camera]) {
        cameras = new
        pendingLeave = nil
        var next: [TileModel] = []
        for camera in new {
            if let existing = tile(for: camera.id) {
                if existing.camera == camera {
                    next.append(existing)
                } else if existing.camera.sameStream(as: camera) {
                    // A rename or other detail the tile's stream does not depend on.
                    existing.adopt(camera)
                    next.append(existing)
                } else {
                    next.append(replace(existing, with: camera))
                }
            } else {
                next.append(makeTile(camera))
            }
        }
        let kept = Set(next.map(\.id))
        for tile in tiles where !kept.contains(tile.id) { tile.shutdown() }
        tiles = next

        if case .expanded(let id) = page {
            if let camera = new.first(where: { $0.id == id }) {
                // Saved with changes: the view switches like a new one.
                if expandedPlayer?.camera != camera { openExpanded(camera, replacing: true) }
            } else {
                leaveExpanded()
            }
        }
    }

    private func ptzOpener() -> PtzOpen {
        { [weak self] camera, profile, onEvent in
            guard let open = self?.openPtz else { throw CancellationError() }
            return try await open(camera, profile, onEvent)
        }
    }

    private static func config(_ model: GridModel?, for camera: Camera) async throws -> StreamSession.Config {
        guard let model else { throw CancellationError() }
        return try await model.makeConfig(camera)
    }

    private func makeTile(_ camera: Camera, capture: SurfaceCapture? = nil) -> TileModel {
        let tile = TileModel(camera: camera, openPtz: ptzOpener(), capture: capture, makeConfig: { [weak self] in try await Self.config(self, for: $0) })
        tile.onChange = { [weak self] in self?.objectWillChange.send() }
        tile.player.capture.onChange = { [weak self] in self?.objectWillChange.send() }
        // At most one tile's toggle is on.
        tile.input.onTurnedOn = { [weak self, id = tile.id] in
            self?.tiles.filter { $0.id != id }.forEach { $0.input.setOn(false) }
        }
        tile.setGridShowing(gridShowing)
        return tile
    }

    private func replace(_ old: TileModel, with camera: Camera) -> TileModel {
        let wasPlaying = old.isCovered ? old.wasPlaying : old.state.wantsPlayback
        let covered = old.isCovered
        old.shutdown(keepingCapture: true)
        let tile = makeTile(camera, capture: old.player.capture)
        if covered {
            tile.cover()
            // The old tile's wish carries over to when the view closes.
            if wasPlaying { tile.markWasPlaying() }
        } else if wasPlaying {
            tile.play()
        }
        return tile
    }

    // MARK: Pages

    /// Shows the expanded view of a camera, or switches it to another one. The new
    /// view opens before the old one closes, so a camera that still has a view never
    /// has its tile resume and stop again.
    func expand(_ id: UInt64) {
        guard let camera = cameras.first(where: { $0.id == id }) else { return }
        if case .expanded(id) = page { return }
        if case .expanded = page {
            leavingExpanded { [weak self] in
                // The camera may have changed or gone while the question was open.
                guard let self, let camera = self.cameras.first(where: { $0.id == id }) else { return }
                self.openExpanded(camera, replacing: false)
            }
        } else {
            openExpanded(camera, replacing: false)
        }
    }

    private func openExpanded(_ camera: Camera, replacing sameCamera: Bool) {
        let previousID: UInt64? = { if case .expanded(let id) = page { return id } else { return nil } }()
        let previousPlayer = expandedPlayer
        // A saved camera change takes the view's capture over, so a recording goes on.
        let player = PlayerModel(camera: camera, capture: sameCamera ? previousPlayer?.capture : nil) {
            [weak self] in try await Self.config(self, for: camera)
        }
        player.onStateChange = { [weak self] _ in self?.objectWillChange.send() }
        // Any view opening turns every tile's toggle off; the new view's starts off.
        for tile in tiles { tile.input.setOn(false) }
        let previousInput = expandedInput
        expandedInput = SurfaceInput(camera: camera, open: ptzOpener())
        player.capture.onChange = { [weak self] in self?.objectWillChange.send() }
        // Open the new view first.
        tile(for: camera.id)?.cover()
        player.play()
        expandedPlayer = player
        page = .expanded(camera.id)
        setGrid(showing: false)
        // Then close the old one.
        previousPlayer?.onStateChange = nil
        if sameCamera { previousPlayer?.stop() } else { previousPlayer?.close() }
        previousInput?.shutdown()
        if let previousID, !sameCamera || previousID != camera.id {
            tile(for: previousID)?.uncover()
        }
    }

    /// Back to the grid (also All Cameras, Esc, or the camera being removed).
    func showGrid() { leavingExpanded { [weak self] in self?.leaveExpanded() } }

    private func leaveExpanded() {
        pendingLeave = nil
        guard case .expanded(let id) = page else { return }
        let player = expandedPlayer
        player?.onStateChange = nil
        player?.close()
        expandedPlayer = nil
        expandedInput?.shutdown()
        expandedInput = nil
        page = .grid
        tile(for: id)?.uncover()
        setGrid(showing: gridShowing)
    }

    /// The Loading page replaces everything: close all streams and views.
    func closeAll() {
        leaveExpanded()
        for tile in tiles { tile.closeSurface() }
    }

    func setWindowVisible(_ visible: Bool) {
        guard windowVisible != visible else { return }
        windowVisible = visible
        setGrid(showing: gridShowing)
    }

    private func setGrid(showing: Bool) {
        for tile in tiles {
            tile.setGridShowing(showing)
            // Hiding the grid turns every tile's toggle off.
            if !showing { tile.input.setOn(false) }
        }
    }

    /// A window that is not the active one receives no input: every toggle turns off.
    func windowActiveChanged(_ active: Bool) {
        guard !active else { return }
        for tile in tiles { tile.input.setOn(false) }
        expandedInput?.setOn(false)
    }
}
