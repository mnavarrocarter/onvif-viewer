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
    /// Tiles in library order.
    @Published private(set) var tiles: [TileModel] = []

    /// What a stream needs to start, for a camera. Set by the window.
    var makeConfig: (Camera) async throws -> StreamSession.Config = { _ in
        throw ViewerError(status: -1, message: "The camera library is not open.")
    }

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

    // MARK: Library

    /// Follows the library: new cameras get a tile, removed ones lose it (and
    /// their expanded view closes). A camera saved with changes restarts what played.
    func sync(cameras new: [Camera]) {
        cameras = new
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

    private static func config(_ model: GridModel?, for camera: Camera) async throws -> StreamSession.Config {
        guard let model else { throw CancellationError() }
        return try await model.makeConfig(camera)
    }

    private func makeTile(_ camera: Camera) -> TileModel {
        let tile = TileModel(camera: camera) { [weak self] in try await Self.config(self, for: $0) }
        tile.onChange = { [weak self] in self?.objectWillChange.send() }
        tile.setGridShowing(gridShowing)
        return tile
    }

    private func replace(_ old: TileModel, with camera: Camera) -> TileModel {
        let wasPlaying = old.isCovered ? old.wasPlaying : old.state.wantsPlayback
        let covered = old.isCovered
        old.shutdown()
        let tile = makeTile(camera)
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
        openExpanded(camera, replacing: false)
    }

    private func openExpanded(_ camera: Camera, replacing sameCamera: Bool) {
        let previousID: UInt64? = { if case .expanded(let id) = page { return id } else { return nil } }()
        let previousPlayer = expandedPlayer
        let player = PlayerModel(camera: camera) { [weak self] in try await Self.config(self, for: camera) }
        player.onStateChange = { [weak self] _ in self?.objectWillChange.send() }
        // Open the new view first.
        tile(for: camera.id)?.cover()
        player.play()
        expandedPlayer = player
        page = .expanded(camera.id)
        setGrid(showing: false)
        // Then close the old one.
        previousPlayer?.onStateChange = nil
        previousPlayer?.stop()
        if let previousID, !sameCamera || previousID != camera.id {
            tile(for: previousID)?.uncover()
        }
    }

    /// Back to the grid (also All Cameras, Esc, or the camera being removed).
    func showGrid() { leaveExpanded() }

    private func leaveExpanded() {
        guard case .expanded(let id) = page else { return }
        let player = expandedPlayer
        player?.onStateChange = nil
        player?.stop()
        expandedPlayer = nil
        page = .grid
        tile(for: id)?.uncover()
        setGrid(showing: gridShowing)
    }

    /// The Loading page replaces everything: close all streams and views.
    func closeAll() {
        leaveExpanded()
        for tile in tiles { tile.stop() }
    }

    func setWindowVisible(_ visible: Bool) {
        guard windowVisible != visible else { return }
        windowVisible = visible
        setGrid(showing: gridShowing)
    }

    private func setGrid(showing: Bool) {
        for tile in tiles { tile.setGridShowing(showing) }
    }
}
