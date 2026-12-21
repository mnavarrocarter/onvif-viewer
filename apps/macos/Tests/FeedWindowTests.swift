import XCTest
@testable import ONVIFViewer

private func camera(
    _ id: UInt64, name: String = "Cam", model: String = "", profiles: [CameraProfile] = [], selected: String? = nil
) -> Camera {
    Camera(
        id: id, name: name, address: "camera.local", username: "", model: model, serial: "",
        selectedProfile: selected, profiles: profiles, needsCredentials: false, invalidAddress: false)
}

private func profile(_ token: String, _ width: Int = 1920, _ height: Int = 1080) -> CameraProfile {
    CameraProfile(token: token, name: token.capitalized, width: width, height: height, codec: "H264")
}

private func pendingConfig(_ camera: Camera) async throws -> StreamSession.Config {
    try await Task.sleep(for: .seconds(3600))
    throw CancellationError()
}

final class FeedWindowSizeTests: XCTestCase {
    func testUnknownOrZeroSizeIs896By504() {
        XCTAssertEqual(FeedWindowSize.videoArea(width: 0, height: 1080), CGSize(width: 896, height: 504))
        XCTAssertEqual(FeedWindowSize.videoArea(width: 1920, height: 0), CGSize(width: 896, height: 504))
        XCTAssertEqual(FeedWindowSize.videoArea(width: -1, height: -1), CGSize(width: 896, height: 504))
    }

    func testWholeMultiplesOfTheReducedRatio() {
        // 1920:1080 reduces to 16:9; min(900/16, 560/9) = 56 → 896 × 504.
        XCTAssertEqual(FeedWindowSize.videoArea(width: 1920, height: 1080), CGSize(width: 896, height: 504))
        // 640:480 reduces to 4:3; min(225, 186) = 186 → 744 × 558.
        XCTAssertEqual(FeedWindowSize.videoArea(width: 640, height: 480), CGSize(width: 744, height: 558))
        // 1:1 → min(900, 560) = 560.
        XCTAssertEqual(FeedWindowSize.videoArea(width: 1000, height: 1000), CGSize(width: 560, height: 560))
    }

    func testRatioThatDoesNotFitScalesToTheBox() {
        // 1921:1080 is already reduced and 1921 > 900: scale 0, width-limited (1921 × 560 ≥ 1080 × 900).
        XCTAssertEqual(FeedWindowSize.videoArea(width: 1921, height: 1080), CGSize(width: 900, height: 506))
        // A tall one: 1081:1920 is height-limited: 560 high, width round(1081 × 560 / 1920) = 315.
        XCTAssertEqual(FeedWindowSize.videoArea(width: 1081, height: 1920), CGSize(width: 315, height: 560))
        // Never below 1.
        XCTAssertEqual(FeedWindowSize.videoArea(width: 100_001, height: 3).height, 1)
        XCTAssertEqual(FeedWindowSize.videoArea(width: 3, height: 100_001).width, 1)
    }

    func testCameraUsesThePlayingProfile() {
        let c = camera(1, profiles: [profile("lo", 640, 480), profile("hi")], selected: "lo")
        XCTAssertEqual(c.feedWindowVideoArea, CGSize(width: 744, height: 558))
        XCTAssertEqual(camera(1).feedWindowVideoArea, CGSize(width: 896, height: 504))
    }
}

final class PlayingProfileTests: XCTestCase {
    func testSubtitleShowsTheProfileThatConnects() {
        let profiles = [profile("main"), profile("sub")]
        XCTAssertEqual(camera(1, model: "C100", profiles: profiles, selected: "sub").subtitle, "C100 • Sub")
        // No selection, or a selection that is gone: the first profile connects.
        XCTAssertEqual(camera(1, model: "C100", profiles: profiles, selected: nil).subtitle, "C100 • Main")
        XCTAssertEqual(camera(1, model: "C100", profiles: profiles, selected: "gone").subtitle, "C100 • Main")
        XCTAssertEqual(camera(1, model: "C100", profiles: profiles, selected: "gone").playingProfile?.token, "main")
    }

    func testEmptyPartsAreLeftOut() {
        XCTAssertEqual(camera(1, model: "", profiles: [profile("main")]).subtitle, "Main")
        XCTAssertEqual(camera(1, model: "C100").subtitle, "C100")
        XCTAssertEqual(camera(1).subtitle, "")
    }
}

final class OpenViewsTests: XCTestCase {
    func testFirstAndLastViewOfACamera() {
        var views = OpenViews()
        let a = UUID(), b = UUID(), c = UUID()
        XCTAssertTrue(views.open(camera: 1, view: a))
        XCTAssertFalse(views.open(camera: 1, view: b))
        XCTAssertTrue(views.open(camera: 2, view: c))
        XCTAssertEqual(views.count(camera: 1), 2)
        XCTAssertEqual(views.first(camera: 1), a)
        let closedA = views.close(view: a)
        XCTAssertEqual(closedA?.camera, 1)
        XCTAssertEqual(closedA?.last, false)
        // The first-opened view that is still open counts next.
        XCTAssertEqual(views.first(camera: 1), b)
        XCTAssertEqual(views.close(view: b)?.last, true)
        XCTAssertFalse(views.isOpen(camera: 1))
        XCTAssertTrue(views.isOpen(camera: 2))
        XCTAssertNil(views.close(view: a), "closing twice is harmless")
    }

    func testOpeningTheSameViewTwiceDoesNotCountTwice() {
        var views = OpenViews()
        let a = UUID()
        XCTAssertTrue(views.open(camera: 1, view: a))
        XCTAssertFalse(views.open(camera: 1, view: a))
        XCTAssertEqual(views.count(camera: 1), 1)
    }
}

@MainActor
final class FeedWindowGridTests: XCTestCase {
    private final class Presenter: FeedWindowPresenting {
        var presented: [FeedWindowModel] = []
        var dismissed: [FeedWindowModel] = []
        func present(_ model: FeedWindowModel) { presented.append(model) }
        func dismiss(_ model: FeedWindowModel) { dismissed.append(model) }
    }

    private func makeGrid(_ cameras: [Camera]) -> (GridModel, Presenter) {
        let grid = GridModel()
        let presenter = Presenter()
        grid.makeConfig = pendingConfig
        grid.presenter = presenter
        grid.sync(cameras: cameras)
        return (grid, presenter)
    }

    func testFeedWindowConnectsAtOnceAndStopsTheTile() throws {
        let (grid, presenter) = makeGrid([camera(1), camera(2)])
        let tile = try XCTUnwrap(grid.tile(for: 1))
        tile.play()
        grid.openFeedWindow(1)
        let window = try XCTUnwrap(grid.feedWindows.first)
        XCTAssertEqual(presenter.presented.count, 1)
        XCTAssertEqual(window.player.state, .connecting)
        XCTAssertTrue(tile.isCovered)
        XCTAssertEqual(tile.state, .stopped)
        XCTAssertEqual(grid.indicator(for: camera(1)), .connecting)

        grid.closeFeedWindow(window)
        XCTAssertEqual(presenter.dismissed.count, 1)
        XCTAssertFalse(tile.isCovered)
        XCTAssertEqual(tile.state, .connecting, "the tile resumes because it was playing")
        XCTAssertEqual(window.player.state, .stopped)
    }

    func testTileStaysCoveredUntilTheLastViewCloses() throws {
        let (grid, _) = makeGrid([camera(1)])
        let tile = try XCTUnwrap(grid.tile(for: 1))
        tile.play()
        grid.openFeedWindow(1)
        grid.openFeedWindow(1)
        grid.expand(1)
        XCTAssertEqual(grid.feedWindows.count, 2)
        let first = grid.feedWindows[0]
        let second = grid.feedWindows[1]
        grid.closeFeedWindow(first)
        XCTAssertTrue(tile.isCovered)
        grid.showGrid()
        XCTAssertTrue(tile.isCovered, "a feed window is still open")
        XCTAssertEqual(tile.state, .stopped)
        grid.closeFeedWindow(second)
        XCTAssertFalse(tile.isCovered)
        XCTAssertEqual(tile.state, .connecting)
    }

    func testTileThatWasNotPlayingStaysStoppedAfterTheLastWindow() throws {
        let (grid, _) = makeGrid([camera(1)])
        let tile = try XCTUnwrap(grid.tile(for: 1))
        grid.openFeedWindow(1)
        grid.closeFeedWindow(grid.feedWindows[0])
        XCTAssertEqual(tile.state, .stopped)
    }

    func testOpeningFromTheExpandedViewOpensTheWindowThenLeaves() throws {
        let (grid, presenter) = makeGrid([camera(1)])
        let tile = try XCTUnwrap(grid.tile(for: 1))
        tile.play()
        grid.expand(1)
        grid.openFeedWindow(1)
        XCTAssertEqual(grid.page, .grid)
        XCTAssertEqual(presenter.presented.count, 1)
        XCTAssertNil(grid.expandedPlayer)
        // The tile never resumed in between: the window still covers it.
        XCTAssertTrue(tile.isCovered)
        XCTAssertEqual(tile.state, .stopped)
        grid.closeFeedWindow(grid.feedWindows[0])
        XCTAssertEqual(tile.state, .connecting)
    }

    func testOpeningFromARecordingExpandedViewAsksFirst() throws {
        let (grid, presenter) = makeGrid([camera(1)])
        grid.expand(1)
        let capture = try XCTUnwrap(grid.expandedPlayer?.capture)
        capture.forceRecordingPhaseForTesting(.recording)
        grid.openFeedWindow(1)
        XCTAssertNotNil(grid.pendingLeave, "Stop recording? comes first")
        XCTAssertTrue(presenter.presented.isEmpty)
        XCTAssertEqual(grid.page, .expanded(1))
        grid.pendingLeave?.proceed()
        XCTAssertEqual(presenter.presented.count, 1)
        XCTAssertEqual(grid.page, .grid)
    }

    func testRemovingTheCameraClosesItsWindowsOnly() throws {
        let (grid, presenter) = makeGrid([camera(1), camera(2)])
        grid.openFeedWindow(1)
        grid.openFeedWindow(2)
        let keep = grid.feedWindows[1]
        grid.sync(cameras: [camera(2)])
        XCTAssertEqual(grid.feedWindows.count, 1)
        XCTAssertTrue(grid.feedWindows[0] === keep)
        XCTAssertEqual(presenter.dismissed.count, 1)
        XCTAssertEqual(keep.player.state, .connecting)
    }

    func testSavedChangeSwitchesTheWindowAndARenameDoesToo() throws {
        let profiles = [profile("a"), profile("b")]
        let (grid, _) = makeGrid([camera(1, profiles: profiles, selected: "a")])
        grid.openFeedWindow(1)
        let window = grid.feedWindows[0]
        let oldPlayer = window.player
        let oldInput = window.input
        grid.sync(cameras: [camera(1, profiles: profiles, selected: "a")])
        XCTAssertTrue(window.player === oldPlayer, "nothing changed: no switch")

        grid.sync(cameras: [camera(1, name: "Renamed", profiles: profiles, selected: "a")])
        XCTAssertFalse(window.player === oldPlayer, "even a rename switches")
        XCTAssertFalse(window.input === oldInput)
        XCTAssertEqual(window.title, "Renamed")
        XCTAssertEqual(oldPlayer.state, .stopped)
        XCTAssertEqual(window.player.state, .connecting)
        XCTAssertTrue(window.player.capture === oldPlayer.capture, "a recording carries over")

        grid.sync(cameras: [camera(1, name: "Renamed", model: "M", profiles: profiles, selected: "b")])
        XCTAssertEqual(window.subtitle, "M • B")
        XCTAssertEqual(window.input.zoom, .fit)
    }

    func testSwitchTurnsPtzOffAndResetsZoom() throws {
        let (grid, _) = makeGrid([camera(1, profiles: [profile("a")], selected: "a")])
        grid.openFeedWindow(1)
        let window = grid.feedWindows[0]
        let oldInput = window.input
        grid.sync(cameras: [camera(1, name: "New", profiles: [profile("a")], selected: "a")])
        XCTAssertFalse(oldInput.isOn)
        XCTAssertFalse(window.input.isOn)
        XCTAssertEqual(window.input.zoom, .fit)
    }

    func testClosingAllClosesWindowsAndTheExpandedView() throws {
        let (grid, presenter) = makeGrid([camera(1), camera(2)])
        grid.openFeedWindow(1)
        grid.openFeedWindow(2)
        grid.expand(1)
        grid.closeAll()
        XCTAssertTrue(grid.feedWindows.isEmpty)
        XCTAssertEqual(presenter.dismissed.count, 2)
        XCTAssertEqual(grid.page, .grid)
        XCTAssertFalse(try XCTUnwrap(grid.tile(for: 1)).isCovered)
        XCTAssertFalse(try XCTUnwrap(grid.tile(for: 2)).isCovered)
    }

    func testOpeningAWindowTurnsEveryTilesToggleOff() throws {
        let (grid, _) = makeGrid([camera(1), camera(2)])
        let other = try XCTUnwrap(grid.tile(for: 2))
        // A tile whose toggle is on (a ready driver, as the PTZ tests use).
        other.input.setOnForTesting()
        XCTAssertTrue(other.input.isOn)
        grid.openFeedWindow(1)
        XCTAssertFalse(other.input.isOn)
        XCTAssertFalse(grid.feedWindows[0].input.isOn, "a new view's toggle starts off")
    }

    func testClosingAllDoesNotReconnectAPlayingTile() throws {
        let (grid, _) = makeGrid([camera(1)])
        let tile = try XCTUnwrap(grid.tile(for: 1))
        tile.play()
        grid.openFeedWindow(1)
        grid.closeAll(shuttingDown: true)
        XCTAssertFalse(tile.isCovered)
        XCTAssertEqual(tile.state, .stopped, "no reconnect while shutting down")
    }

    func testClosingAFeedWindowClosesItsCaptureAndInput() throws {
        let (grid, _) = makeGrid([camera(1)])
        grid.openFeedWindow(1)
        let window = grid.feedWindows[0]
        window.player.capture.forceRecordingPhaseForTesting(.recording)
        grid.closeFeedWindow(window)
        grid.closeFeedWindow(window)  // a second close is harmless
        XCTAssertTrue(window.isClosed)
        XCTAssertEqual(window.player.capture.recording, .idle)
        XCTAssertEqual(window.input.zoom, .fit)
    }

    func testDotFollowsTheFirstOpenedView() throws {
        let (grid, _) = makeGrid([camera(1)])
        grid.openFeedWindow(1)
        grid.openFeedWindow(1)
        let first = grid.feedWindows[0]
        XCTAssertEqual(grid.indicator(for: camera(1)), .connecting)
        grid.closeFeedWindow(first)
        XCTAssertEqual(grid.indicator(for: camera(1)), .connecting, "the second window counts now")
        grid.closeFeedWindow(grid.feedWindows[0])
        XCTAssertEqual(grid.indicator(for: camera(1)), .stopped)
    }

    func testChoosingProfileSavesAndFailureShowsAToast() async throws {
        let (grid, _) = makeGrid([camera(1, profiles: [profile("a"), profile("b")], selected: "a")])
        var saved: [(UInt64, String)] = []
        grid.saveProfile = { id, token in saved.append((id, token)) }
        grid.chooseProfile(camera: 1, token: "b")
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertEqual(saved.count, 1)
        XCTAssertEqual(saved.first?.1, "b")
        XCTAssertNil(grid.toast)

        grid.saveProfile = { _, _ in throw ViewerError(status: -1, message: "disk full") }
        grid.chooseProfile(camera: 1, token: "a")
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertEqual(grid.toast, "disk full")
    }
}

@MainActor
final class FullScreenRulesTests: XCTestCase {
    func testToolbarHidesAfterTheDelayAndActivityShowsIt() async throws {
        let hide = ToolbarAutoHide(delay: .milliseconds(60))
        hide.enabled = true
        XCTAssertTrue(hide.visible)
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertFalse(hide.visible)
        hide.activity()
        XCTAssertTrue(hide.visible)
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertFalse(hide.visible)
    }

    func testActivityKeepsTheToolbarAndDisablingShowsIt() async throws {
        let hide = ToolbarAutoHide(delay: .milliseconds(120))
        hide.enabled = true
        try await Task.sleep(for: .milliseconds(70))
        hide.activity()
        try await Task.sleep(for: .milliseconds(70))
        XCTAssertTrue(hide.visible, "the countdown restarted")
        try await Task.sleep(for: .milliseconds(120))
        XCTAssertFalse(hide.visible)
        hide.enabled = false
        XCTAssertTrue(hide.visible)
        try await Task.sleep(for: .milliseconds(200))
        XCTAssertTrue(hide.visible, "outside full screen the toolbar stays")
    }

    func testAnOpenPopoverHoldsTheToolbar() async throws {
        let hide = ToolbarAutoHide(delay: .milliseconds(50))
        hide.enabled = true
        hide.activity()  // the click that opens the popover starts a countdown
        hide.held = true
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertTrue(hide.visible)
        hide.held = false
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertFalse(hide.visible)
    }
}
