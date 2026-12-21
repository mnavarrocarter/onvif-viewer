import XCTest
@testable import ONVIFViewer

private func camera(
    _ id: UInt64, name: String = "Cam", profiles: [CameraProfile] = [], selected: String? = nil,
    model: String = "", needsCredentials: Bool = false, invalidAddress: Bool = false
) -> Camera {
    Camera(
        id: id, name: name, address: "camera.local", username: "", model: model, serial: "",
        selectedProfile: selected, profiles: profiles, needsCredentials: needsCredentials,
        invalidAddress: invalidAddress)
}

private func profile(_ token: String, _ width: Int, _ height: Int) -> CameraProfile {
    CameraProfile(token: token, name: token.capitalized, width: width, height: height, codec: "H264")
}

@MainActor
final class SidebarModelTests: XCTestCase {
    private var defaults: UserDefaults!
    private var suite: String!

    override func setUp() {
        suite = "sidebar-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)
    }

    override func tearDown() {
        defaults.removePersistentDomain(forName: suite)
    }

    func testFirstLaunchIsExpanded() {
        let sidebar = SidebarModel(defaults: defaults)
        sidebar.windowWidthChanged(900)
        XCTAssertTrue(sidebar.isExpanded)
        XCTAssertEqual(sidebar.pushedWidth, 240)
        XCTAssertFalse(sidebar.isNarrow)
    }

    func testToggleIsRememberedBetweenLaunches() {
        let first = SidebarModel(defaults: defaults)
        first.windowWidthChanged(900)
        first.toggle()
        XCTAssertFalse(first.isExpanded)
        XCTAssertEqual(first.pushedWidth, 0)

        let second = SidebarModel(defaults: defaults)
        second.windowWidthChanged(900)
        XCTAssertFalse(second.isExpanded)
        second.toggle()
        XCTAssertTrue(SidebarModel(defaults: defaults).isExpanded)
    }

    func testNarrowWindowStartsCollapsedWhateverThePreference() {
        let sidebar = SidebarModel(defaults: defaults)
        XCTAssertTrue(sidebar.savedPreference)
        sidebar.windowWidthChanged(639)
        XCTAssertTrue(sidebar.isNarrow)
        XCTAssertFalse(sidebar.isExpanded)
        // The preference itself is untouched.
        XCTAssertTrue(sidebar.savedPreference)
        XCTAssertTrue(SidebarModel(defaults: defaults).isExpanded)
    }

    func testThresholdIs640() {
        let sidebar = SidebarModel(defaults: defaults)
        sidebar.windowWidthChanged(640)
        XCTAssertFalse(sidebar.isNarrow)
        sidebar.windowWidthChanged(639.5)
        XCTAssertTrue(sidebar.isNarrow)
    }

    func testOverlayDoesNotPushTheContent() {
        let sidebar = SidebarModel(defaults: defaults)
        sidebar.windowWidthChanged(900)
        XCTAssertEqual(sidebar.pushedWidth, 240)
        sidebar.windowWidthChanged(500)  // crossing keeps it expanded, now as an overlay
        XCTAssertTrue(sidebar.isExpanded)
        XCTAssertTrue(sidebar.isNarrow)
        XCTAssertEqual(sidebar.pushedWidth, 0)
        sidebar.windowWidthChanged(900)  // widened while open: a pushing sidebar again
        XCTAssertTrue(sidebar.isExpanded)
        XCTAssertEqual(sidebar.pushedWidth, 240)
    }

    func testOverlayCollapsesOnActivationAndEscWithoutChangingThePreference() {
        let sidebar = SidebarModel(defaults: defaults)
        sidebar.windowWidthChanged(900)
        sidebar.windowWidthChanged(500)
        XCTAssertTrue(sidebar.collapseOverlay())
        XCTAssertFalse(sidebar.isExpanded)
        XCTAssertTrue(sidebar.savedPreference, "auto-collapse is not remembered")

        sidebar.toggle()  // open the overlay by hand
        XCTAssertTrue(sidebar.isExpanded)
        sidebar.activated()
        XCTAssertFalse(sidebar.isExpanded)
        XCTAssertFalse(sidebar.collapseOverlay(), "nothing left to collapse")
    }

    func testPushingSidebarIgnoresActivationAndEsc() {
        let sidebar = SidebarModel(defaults: defaults)
        sidebar.windowWidthChanged(900)
        sidebar.activated()
        XCTAssertFalse(sidebar.collapseOverlay())
        XCTAssertTrue(sidebar.isExpanded)
    }
}

final class GridLayoutTests: XCTestCase {
    func testSingleCameraFillsTheContent() {
        // 1000 × 700 content, one 16:9 camera: width 952, height 652 → cell 940 × 640; the width limits: min(940, 640·16/9).
        let layout = GridLayout.compute(content: CGSize(width: 1000, height: 700), count: 1, ratio: 16.0 / 9.0)
        XCTAssertEqual(layout.columns, 1)
        XCTAssertEqual(layout.tileWidth, 940, accuracy: 0.001)
    }

    func testPicksTheColumnCountWithTheLargestTiles() {
        // 4 cameras in 1400 × 900: two columns beat one and four.
        let layout = GridLayout.compute(content: CGSize(width: 1400, height: 900), count: 4, ratio: 16.0 / 9.0)
        XCTAssertEqual(layout.columns, 2)
        // width 1352, height 852; two rows → cell_h = (852 − 18)/2 − 12 = 405; cell_w = (1352 − 18)/2 − 12 = 655.
        XCTAssertEqual(layout.tileWidth, min(655, 405 * 16.0 / 9.0), accuracy: 0.001)
    }

    func testNoCandidateScrollsWithTheColumnsThatFit() {
        // Too small for a 320 wide tile in any arrangement of six cameras.
        let layout = GridLayout.compute(content: CGSize(width: 700, height: 400), count: 6, ratio: 16.0 / 9.0)
        // width 652 → floor((652 + 18) / 350) = 1.
        XCTAssertEqual(layout.columns, 1)
        XCTAssertGreaterThanOrEqual(layout.tileWidth, 320)
    }

    func testNeverMoreThanFourColumns() {
        let layout = GridLayout.compute(content: CGSize(width: 5000, height: 400), count: 12, ratio: 16.0 / 9.0)
        XCTAssertLessThanOrEqual(layout.columns, 4)
    }

    func testZeroCamerasCountsAsOne() {
        let layout = GridLayout.compute(content: CGSize(width: 1000, height: 700), count: 0, ratio: 16.0 / 9.0)
        XCTAssertEqual(layout.columns, 1)
    }

    func testSmallestRatioAndProfileSelection() {
        let wide = camera(1, profiles: [profile("hi", 1920, 1080), profile("lo", 640, 360)])
        let square = camera(2, profiles: [profile("only", 800, 800)])
        let unknown = camera(3)
        XCTAssertEqual(wide.lowestResolutionProfile?.token, "lo")
        XCTAssertEqual(wide.tileRatio, 16.0 / 9.0, accuracy: 0.0001)
        XCTAssertEqual(unknown.tileRatio, 16.0 / 9.0, accuracy: 0.0001)
        XCTAssertEqual(GridLayout.smallestRatio(of: [wide, square, unknown]), 1, accuracy: 0.0001)
        XCTAssertEqual(GridLayout.smallestRatio(of: []), 16.0 / 9.0, accuracy: 0.0001)
        // Profiles of unknown size are never "lowest".
        XCTAssertEqual(camera(4, profiles: [profile("zero", 0, 0), profile("hi", 1280, 720)]).lowestResolutionProfile?.token, "hi")
    }

    func testTilesPlayTheLowestProfile() {
        let wide = camera(1, profiles: [profile("hi", 1920, 1080), profile("lo", 640, 360)], selected: "hi")
        XCTAssertEqual(wide.forTile.selectedProfile, "lo")
        XCTAssertEqual(wide.selectedProfile, "hi")
        let bare = camera(2, selected: "x")
        XCTAssertEqual(bare.forTile.selectedProfile, "x")
    }

    func testTileHeightNeverBelow180() {
        XCTAssertEqual(GridLayout.tileHeight(width: 320, ratio: 16.0 / 9.0), 180, accuracy: 0.001)
        XCTAssertEqual(GridLayout.tileHeight(width: 320, ratio: 4), 180)
        XCTAssertEqual(GridLayout.tileHeight(width: 400, ratio: 1), 400)
    }

    func testRows() {
        XCTAssertEqual(GridLayout.rows([1, 2, 3, 4, 5], columns: 2), [[1, 2], [3, 4], [5]])
        XCTAssertEqual(GridLayout.rows([Int](), columns: 3), [])
    }

    func testVisibility() {
        let viewport = CGRect(x: 0, y: 0, width: 800, height: 600)
        XCTAssertTrue(TileVisibility.isVisible(frame: CGRect(x: 10, y: 10, width: 300, height: 200), in: viewport))
        XCTAssertTrue(TileVisibility.isVisible(frame: CGRect(x: 10, y: 550, width: 300, height: 200), in: viewport), "partly in view")
        XCTAssertFalse(TileVisibility.isVisible(frame: CGRect(x: 10, y: 600, width: 300, height: 200), in: viewport))
        XCTAssertFalse(TileVisibility.isVisible(frame: CGRect(x: 10, y: -300, width: 300, height: 200), in: viewport))
    }
}

final class StatusIndicatorTests: XCTestCase {
    func testStateToDot() {
        XCTAssertEqual(StatusIndicator(.live), .live)
        XCTAssertEqual(StatusIndicator(.connecting), .connecting)
        XCTAssertEqual(StatusIndicator(.reconnecting(reason: "r", delayMs: 1000)), .reconnecting)
        XCTAssertEqual(StatusIndicator(.error("x")), .error)
        XCTAssertEqual(StatusIndicator(.stopped), .stopped)
        XCTAssertEqual(StatusIndicator(.pausedOutOfView), .paused)
    }

    func testColoursAndLabels() {
        XCTAssertEqual(StatusIndicator.live.color, .green)
        XCTAssertEqual(StatusIndicator.connecting.color, .orange)
        XCTAssertEqual(StatusIndicator.reconnecting.color, .orange)
        XCTAssertEqual(StatusIndicator.error.color, .red)
        XCTAssertEqual(StatusIndicator.stopped.color, .gray)
        XCTAssertEqual(StatusIndicator.paused.color, .gray)
        XCTAssertEqual(
            [StatusIndicator.live, .connecting, .reconnecting, .error, .stopped, .paused].map(\.label),
            ["Live", "Connecting", "Reconnecting", "Error", "Stopped", "Paused"])
    }

    func testBrokenCamerasAreRedWhateverTheStream() {
        XCTAssertEqual(StatusIndicator.of(camera: camera(1, invalidAddress: true), tile: .stopped, viewState: nil), .error)
        XCTAssertEqual(StatusIndicator.of(camera: camera(1, needsCredentials: true), tile: .live, viewState: .live), .error)
    }

    func testAnOpenViewWinsOverItsStoppedTile() {
        XCTAssertEqual(StatusIndicator.of(camera: camera(1), tile: .stopped, viewState: .live), .live)
        XCTAssertEqual(StatusIndicator.of(camera: camera(1), tile: .live, viewState: nil), .live)
        XCTAssertEqual(StatusIndicator.of(camera: camera(1), tile: .stopped, viewState: .connecting), .connecting)
    }

    func testPausedOutOfViewState() {
        let paused = PlaybackState.stopped.reduced(by: .play).reduced(by: .pauseOutOfView)
        XCTAssertEqual(paused, .pausedOutOfView)
        XCTAssertEqual(paused.statusText, "Paused while out of view")
        XCTAssertTrue(paused.wantsPlayback, "the button shows Stop")
        // A stopped tile does not pause; a paused tile ignores late stream events.
        XCTAssertEqual(PlaybackState.stopped.reduced(by: .pauseOutOfView), .stopped)
        XCTAssertEqual(paused.reduced(by: .stream(.streaming)), .pausedOutOfView)
        XCTAssertEqual(paused.reduced(by: .firstPicture), .pausedOutOfView)
        XCTAssertEqual(paused.reduced(by: .stop), .stopped)
        XCTAssertEqual(paused.reduced(by: .play), .connecting)
        XCTAssertEqual(PlaybackState.stopped.reduced(by: .holdOutOfView), .pausedOutOfView)
    }
}

/// A config that never arrives, so a started player stays "connecting" without a network.
private func pendingConfig(_ camera: Camera) async throws -> StreamSession.Config {
    try await Task.sleep(for: .seconds(60))
    return StreamSession.Config(url: "rtsp://127.0.0.1:1/none")
}

@MainActor
final class TileModelTests: XCTestCase {
    func testHiddenPlayingTilePausesAfterTheGraceAndResumesWhenSeen() async throws {
        let tile = TileModel(camera: camera(1), pauseDelay: .milliseconds(60), makeConfig: pendingConfig)
        tile.play()
        XCTAssertEqual(tile.state, .connecting)

        tile.setInViewport(false)
        try await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(tile.state, .connecting, "the grace period has not passed")
        try await Task.sleep(for: .milliseconds(120))
        XCTAssertEqual(tile.state, .pausedOutOfView)

        tile.setInViewport(true)
        XCTAssertEqual(tile.state, .connecting)
        tile.shutdown()
    }

    func testSeenAgainWithinTheGraceKeepsPlaying() async throws {
        let tile = TileModel(camera: camera(1), pauseDelay: .milliseconds(60), makeConfig: pendingConfig)
        tile.play()
        tile.setInViewport(false)
        try await Task.sleep(for: .milliseconds(20))
        tile.setInViewport(true)
        try await Task.sleep(for: .milliseconds(120))
        XCTAssertEqual(tile.state, .connecting)
        tile.shutdown()
    }

    func testStoppedTileNeverPauses() async throws {
        let tile = TileModel(camera: camera(1), pauseDelay: .milliseconds(30), makeConfig: pendingConfig)
        tile.setInViewport(false)
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(tile.state, .stopped)
    }

    func testCoveredTileStopsAndResumesAsHiddenWhileTheGridIsAway() {
        let tile = TileModel(camera: camera(1), pauseDelay: .seconds(60), makeConfig: pendingConfig)
        tile.play()
        tile.cover()
        XCTAssertEqual(tile.state, .stopped)
        XCTAssertTrue(tile.isCovered)
        tile.play()  // the Play button is disabled
        XCTAssertEqual(tile.state, .stopped)

        tile.setGridShowing(false)
        tile.uncover()
        XCTAssertEqual(tile.state, .pausedOutOfView, "reconnects only when the grid is shown again")
        tile.setGridShowing(true)
        XCTAssertEqual(tile.state, .connecting)
        tile.shutdown()
    }

    func testTileThatWasNotPlayingStaysStoppedAfterTheView() {
        let tile = TileModel(camera: camera(1), pauseDelay: .seconds(60), makeConfig: pendingConfig)
        tile.cover()
        tile.uncover()
        XCTAssertEqual(tile.state, .stopped)
    }
}

@MainActor
final class GridModelTests: XCTestCase {
    private func makeGrid(_ cameras: [Camera]) -> GridModel {
        let grid = GridModel()
        grid.makeConfig = pendingConfig
        grid.sync(cameras: cameras)
        return grid
    }

    func testExpandingStopsTheTileAndLeavingResumesIt() throws {
        let grid = makeGrid([camera(1), camera(2)])
        let tile = try XCTUnwrap(grid.tile(for: 1))
        tile.play()
        grid.expand(1)
        XCTAssertEqual(grid.page, .expanded(1))
        XCTAssertEqual(tile.state, .stopped)
        XCTAssertTrue(tile.isCovered)
        XCTAssertEqual(grid.expandedPlayer?.state, .connecting)
        // The dot follows the view while it is open.
        XCTAssertEqual(grid.indicator(for: camera(1)), .connecting)

        grid.showGrid()
        XCTAssertEqual(grid.page, .grid)
        XCTAssertNil(grid.expandedPlayer)
        XCTAssertFalse(tile.isCovered)
        XCTAssertEqual(tile.state, .connecting)
    }

    func testSwitchingResumesTheOldTileAsHiddenAndCoversTheNewOne() throws {
        let grid = makeGrid([camera(1), camera(2)])
        let first = try XCTUnwrap(grid.tile(for: 1))
        let second = try XCTUnwrap(grid.tile(for: 2))
        first.play()
        second.play()
        grid.expand(1)
        grid.expand(2)
        XCTAssertEqual(grid.page, .expanded(2))
        XCTAssertTrue(second.isCovered)
        XCTAssertEqual(second.state, .stopped)
        XCTAssertFalse(first.isCovered)
        XCTAssertEqual(first.state, .pausedOutOfView, "the grid is not on screen")
        grid.expand(2)  // already expanded: nothing changes
        XCTAssertEqual(grid.page, .expanded(2))
        grid.showGrid()
        XCTAssertEqual(first.state, .connecting)
        XCTAssertEqual(second.state, .connecting)
    }

    func testTilesOtherThanTheExpandedOnePauseAfterTheGrace() async throws {
        let grid = makeGrid([camera(1), camera(2)])
        let other = try XCTUnwrap(grid.tile(for: 2))
        other.play()
        grid.expand(1)
        XCTAssertTrue(other.isHidden)
        XCTAssertEqual(other.state, .connecting, "the 10 s grace has not passed")
    }

    func testRemovingTheExpandedCameraReturnsToTheGrid() throws {
        let grid = makeGrid([camera(1), camera(2)])
        grid.expand(1)
        grid.sync(cameras: [camera(2)])
        XCTAssertEqual(grid.page, .grid)
        XCTAssertNil(grid.expandedPlayer)
        XCTAssertEqual(grid.tiles.map(\.id), [2])
    }

    func testClosingEverythingForTheLoadingPage() throws {
        let grid = makeGrid([camera(1), camera(2)])
        try XCTUnwrap(grid.tile(for: 2)).play()
        grid.expand(1)
        grid.closeAll()
        XCTAssertEqual(grid.page, .grid)
        XCTAssertEqual(grid.tiles.map(\.state), [.stopped, .stopped])
    }

    func testWindowOutOfViewHidesTheTiles() throws {
        let grid = makeGrid([camera(1)])
        let tile = try XCTUnwrap(grid.tile(for: 1))
        XCTAssertFalse(tile.isHidden)
        grid.setWindowVisible(false)
        XCTAssertTrue(tile.isHidden)
        grid.setWindowVisible(true)
        XCTAssertFalse(tile.isHidden)
    }

    func testStreamChangeRestartsAPlayingTileButARenameDoesNot() throws {
        let grid = makeGrid([camera(1, name: "Old")])
        let old = try XCTUnwrap(grid.tile(for: 1))
        old.play()
        grid.sync(cameras: [camera(1, name: "New")])
        XCTAssertTrue(old === grid.tile(for: 1), "a rename keeps the stream")
        XCTAssertEqual(old.camera.name, "New")
        XCTAssertEqual(old.state, .connecting)

        var moved = camera(1, name: "New")
        moved = Camera(id: 1, name: "New", address: "other.local", username: "", model: "", serial: "",
                       selectedProfile: nil, profiles: [], needsCredentials: false, invalidAddress: false)
        grid.sync(cameras: [moved])
        let new = try XCTUnwrap(grid.tile(for: 1))
        XCTAssertFalse(old === new)
        XCTAssertEqual(new.state, .connecting)
        XCTAssertEqual(old.state, .stopped)
    }
}

final class SameStreamTests: XCTestCase {
    func testRenameKeepsTheStreamButANewLowestProfileDoesNot() {
        let a = camera(1, name: "A", profiles: [profile("lo", 640, 360), profile("hi", 1920, 1080)])
        XCTAssertTrue(a.sameStream(as: camera(1, name: "B", profiles: [profile("lo", 640, 360), profile("hi", 1920, 1080)])))
        XCTAssertFalse(a.sameStream(as: camera(1, name: "A", profiles: [profile("lo2", 320, 180), profile("hi", 1920, 1080)])))
    }
}
