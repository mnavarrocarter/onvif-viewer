import XCTest
@testable import ONVIFViewer

final class ZoomStateTests: XCTestCase {
    func testStartsFit() {
        XCTAssertEqual(ZoomState.fit.factor, 1)
        XCTAssertEqual(ZoomState.fit.centerX, 0.5)
        XCTAssertFalse(ZoomState.fit.isZoomed)
    }

    func testStepIsOnePointTwoFive() {
        XCTAssertEqual(ZoomState.fit.zoomedIn().factor, 1.25, accuracy: 1e-12)
        XCTAssertEqual(ZoomState.fit.zoomedIn().zoomedIn().factor, 1.5625, accuracy: 1e-12)
    }

    func testTenNotchesReachTheMaximum() {
        var zoom = ZoomState.fit
        for _ in 0..<9 { zoom = zoom.zoomedIn() }
        XCTAssertEqual(zoom.factor, pow(1.25, 9), accuracy: 1e-9)
        zoom = zoom.zoomedIn()
        XCTAssertEqual(zoom.factor, 8)
    }

    func testLimitsDoNothing() {
        XCTAssertEqual(ZoomState.fit.zoomedOut(), .fit)
        let max = ZoomState(factor: 8, centerX: 0.3, centerY: 0.6)
        XCTAssertEqual(max.zoomedIn(around: CGPoint(x: 0.9, y: 0.1)), max)
    }

    func testSnapsBelowOnePointZeroFive() {
        XCTAssertEqual(ZoomState(factor: 1.04, centerX: 0.2, centerY: 0.2), .fit)
        XCTAssertEqual(ZoomState(factor: 1.05).factor, 1.05)
        // 1.25 / 1.25 lands exactly on 1.
        XCTAssertEqual(ZoomState.fit.zoomedIn().zoomedOut(), .fit)
    }

    func testCentreIsClampedInsideTheFrame() {
        let zoom = ZoomState(factor: 2, centerX: 0, centerY: 5)
        XCTAssertEqual(zoom.centerX, 0.25)
        XCTAssertEqual(zoom.centerY, 0.75)
    }

    func testZoomKeepsThePointUnderTheAnchor() {
        // Anchor at the picture's top-left quarter point.
        let anchor = CGPoint(x: 0.25, y: 0.25)
        let before = ZoomState.fit
        let after = before.zoomed(by: 2, around: anchor)
        // The frame point under the anchor before: 0.25. After: c + (u - 0.5) / z.
        let underAnchor = after.centerX + (0.25 - 0.5) / after.factor
        XCTAssertEqual(underAnchor, 0.25, accuracy: 1e-12)
        XCTAssertEqual(after.centerX, 0.375, accuracy: 1e-12)
    }

    func testZoomAroundThePointerWhenAlreadyZoomed() {
        let start = ZoomState(factor: 2, centerX: 0.4, centerY: 0.6)
        let anchor = CGPoint(x: 0.8, y: 0.2)
        let before = (start.centerX + (0.8 - 0.5) / 2, start.centerY + (0.2 - 0.5) / 2)
        let after = start.zoomed(by: 1.25, around: anchor)
        XCTAssertEqual(after.centerX + (0.8 - 0.5) / after.factor, before.0, accuracy: 1e-12)
        XCTAssertEqual(after.centerY + (0.2 - 0.5) / after.factor, before.1, accuracy: 1e-12)
    }

    func testKeyboardZoomsAroundTheCentreOfTheVisiblePart() {
        let start = ZoomState(factor: 2, centerX: 0.3, centerY: 0.7)
        let after = start.zoomedIn()
        XCTAssertEqual(after.centerX, 0.3, accuracy: 1e-12)
        XCTAssertEqual(after.centerY, 0.7, accuracy: 1e-12)
    }

    func testZoomingOutToFitRecentres() {
        let zoomed = ZoomState(factor: 1.25, centerX: 0.6, centerY: 0.4)
        XCTAssertEqual(zoomed.zoomedOut(around: CGPoint(x: 0, y: 0)), .fit)
    }

    func testAnchorOutsideThePictureIsClamped() {
        XCTAssertEqual(
            ZoomState.fit.zoomed(by: 2, around: CGPoint(x: -3, y: 9)),
            ZoomState.fit.zoomed(by: 2, around: CGPoint(x: 0, y: 1)))
    }

    func testDragMovesTheCentreSoThePictureFollowsThePointer() {
        let zoom = ZoomState(factor: 2, centerX: 0.5, centerY: 0.5)
        // fit 400x200 at 1x; 2x: 800x400 on screen. Dragging 80 px right shows 0.1 more to the left.
        let panned = zoom.panned(dx: 80, dy: -40, fit: CGSize(width: 400, height: 200))
        XCTAssertEqual(panned.centerX, 0.4, accuracy: 1e-12)
        XCTAssertEqual(panned.centerY, 0.6, accuracy: 1e-12)
    }

    func testDragIsClampedAndDoesNothingAtFit() {
        let fit = CGSize(width: 400, height: 200)
        XCTAssertEqual(ZoomState.fit.panned(dx: 50, dy: 50, fit: fit), .fit)
        let zoom = ZoomState(factor: 2).panned(dx: 100_000, dy: 100_000, fit: fit)
        XCTAssertEqual(zoom.centerX, 0.25)
        XCTAssertEqual(zoom.centerY, 0.25)
    }

    func testBadgeRoundsHalfUpToOneDecimal() {
        XCTAssertEqual(ZoomState(factor: 1.25).badge, "1.3×")
        XCTAssertEqual(ZoomState(factor: 2).badge, "2×")
        XCTAssertEqual(ZoomState(factor: 2.5).badge, "2.5×")
        XCTAssertEqual(ZoomState(factor: 1.5625).badge, "1.6×")
        XCTAssertEqual(ZoomState(factor: 8).badge, "8×")
        XCTAssertEqual(ZoomState(factor: 1.05).badge, "1.1×")
    }
}

final class PictureGeometryTests: XCTestCase {
    func testFitLetterboxes() {
        let wide = PictureGeometry.fit(aspect: 16.0 / 9, in: CGSize(width: 400, height: 400))
        XCTAssertEqual(wide, CGRect(x: 0, y: 87.5, width: 400, height: 225))
        let tall = PictureGeometry.fit(aspect: 1, in: CGSize(width: 400, height: 200))
        XCTAssertEqual(tall, CGRect(x: 100, y: 0, width: 200, height: 200))
    }

    func testUnknownAspectIsSixteenNine() {
        XCTAssertEqual(
            PictureGeometry.fit(aspect: 0, in: CGSize(width: 160, height: 90)),
            CGRect(x: 0, y: 0, width: 160, height: 90))
    }

    func testPointerOverTheBarsUsesTheNearestPoint() {
        let picture = CGRect(x: 0, y: 87.5, width: 400, height: 225)
        XCTAssertEqual(PictureGeometry.unit(of: CGPoint(x: 400, y: 0), in: picture), CGPoint(x: 1, y: 0))
        XCTAssertEqual(PictureGeometry.unit(of: CGPoint(x: 200, y: 200), in: picture).x, 0.5)
    }

    func testZoomedFrameKeepsTheCentreAtThePictureCentre() {
        let picture = CGRect(x: 0, y: 50, width: 400, height: 200)
        let fit = PictureGeometry.zoomedFrame(zoom: .fit, picture: picture)
        XCTAssertEqual(fit, picture)
        let zoom = ZoomState(factor: 2, centerX: 0.25, centerY: 0.25)
        let frame = PictureGeometry.zoomedFrame(zoom: zoom, picture: picture)
        XCTAssertEqual(frame.size, CGSize(width: 800, height: 400))
        // The frame point (0.25, 0.25) is at the picture's centre.
        XCTAssertEqual(frame.minX + 0.25 * frame.width, picture.midX, accuracy: 1e-9)
        XCTAssertEqual(frame.minY + 0.25 * frame.height, picture.midY, accuracy: 1e-9)
        // The visible rectangle stays inside the frame: no empty edge.
        XCTAssertLessThanOrEqual(frame.minX, picture.minX)
        XCTAssertGreaterThanOrEqual(frame.maxX, picture.maxX)
        XCTAssertLessThanOrEqual(frame.minY, picture.minY)
        XCTAssertGreaterThanOrEqual(frame.maxY, picture.maxY)
    }
}

final class WheelNotchesTests: XCTestCase {
    func testEachDiscreteClickIsOneNotch() {
        var wheel = WheelNotches()
        XCTAssertEqual(wheel.add(delta: 3, precise: false, at: 0), 1)
        XCTAssertEqual(wheel.add(delta: -9, precise: false, at: 0.1), -1)
    }

    func testSmoothScrollAccumulatesFortyPointsPerNotch() {
        var wheel = WheelNotches()
        XCTAssertEqual(wheel.add(delta: 15, precise: true, at: 0), 0)
        XCTAssertEqual(wheel.add(delta: 15, precise: true, at: 0.1), 0)
        XCTAssertEqual(wheel.add(delta: 15, precise: true, at: 0.2), 1)
        // 5 points carried over.
        XCTAssertEqual(wheel.add(delta: 35, precise: true, at: 0.3), 1)
    }

    func testRemainderIsDroppedOnReversal() {
        var wheel = WheelNotches()
        XCTAssertEqual(wheel.add(delta: 30, precise: true, at: 0), 0)
        XCTAssertEqual(wheel.add(delta: -30, precise: true, at: 0.1), 0)
        XCTAssertEqual(wheel.add(delta: -10, precise: true, at: 0.2), -1)
    }

    func testRemainderIsDroppedAfterHalfASecond() {
        var wheel = WheelNotches()
        XCTAssertEqual(wheel.add(delta: 30, precise: true, at: 0), 0)
        XCTAssertEqual(wheel.add(delta: 30, precise: true, at: 0.6), 0)
        XCTAssertEqual(wheel.add(delta: 30, precise: true, at: 1.0), 1)
    }

    func testFastSmoothScrollGivesSeveralNotches() {
        var wheel = WheelNotches()
        XCTAssertEqual(wheel.add(delta: -125, precise: true, at: 0), -3)
    }
}

final class SurfaceKeyActionTests: XCTestCase {
    func testArrows() {
        XCTAssertEqual(SurfaceKeyAction.map(.arrow(.left), modifiers: []), .arrow(.left))
        XCTAssertEqual(SurfaceKeyAction.map(.arrow(.down), modifiers: [.shift]), .arrow(.down))
    }

    func testZoomCharacters() {
        for plus in ["+", "="] { XCTAssertEqual(SurfaceKeyAction.map(.text(plus), modifiers: []), .zoomIn) }
        XCTAssertEqual(SurfaceKeyAction.map(.text("+"), modifiers: [.shift]), .zoomIn)
        XCTAssertEqual(SurfaceKeyAction.map(.text("-"), modifiers: []), .zoomOut)
        XCTAssertEqual(SurfaceKeyAction.map(.text("0"), modifiers: []), .resetZoom)
    }

    func testOtherKeysPassThrough() {
        XCTAssertEqual(SurfaceKeyAction.map(.text("a"), modifiers: []), .passThrough)
        XCTAssertEqual(SurfaceKeyAction.map(.text("_"), modifiers: [.shift]), .passThrough)
        XCTAssertEqual(SurfaceKeyAction.map(.other, modifiers: []), .passThrough)
    }

    func testModifiedKeysPassThrough() {
        for modifier in [SurfaceKeyAction.Modifiers.command, .option, .control] {
            XCTAssertEqual(SurfaceKeyAction.map(.text("="), modifiers: [modifier]), .passThrough)
            XCTAssertEqual(SurfaceKeyAction.map(.arrow(.up), modifiers: [modifier]), .passThrough)
        }
    }
}

final class PtzLinkTests: XCTestCase {
    func testToggleIsEnabledExceptWithoutAProfile() {
        for link in [PtzLink.checking, .couldNotStartCheck, .supported, .unsupported, .reconnecting, .failed, .workerCouldNotStart] {
            XCTAssertTrue(link.toggleEnabled, "\(link)")
        }
        XCTAssertFalse(PtzLink.noProfile.toggleEnabled)
    }

    func testOnlySupportedCapturesArrows() {
        XCTAssertTrue(PtzLink.supported.capturesArrows)
        for link in [PtzLink.checking, .couldNotStartCheck, .unsupported, .reconnecting, .failed, .workerCouldNotStart, .noProfile] {
            XCTAssertFalse(link.capturesArrows, "\(link)")
        }
    }

    func testTooltips() {
        XCTAssertEqual(PtzLink.checking.tooltip, "Checking pan/tilt support…")
        XCTAssertEqual(PtzLink.couldNotStartCheck.tooltip, "Could not check pan/tilt support")
        XCTAssertEqual(PtzLink.supported.tooltip, "Enable arrow-key pan and tilt")
        XCTAssertEqual(PtzLink.unsupported.tooltip, "Digital zoom (pan and tilt are not supported for this profile)")
        XCTAssertEqual(PtzLink.reconnecting.tooltip, "Lost the connection to the camera; reconnecting pan and tilt…")
        XCTAssertEqual(PtzLink.failed.tooltip, "Pan and tilt are unavailable after an error")
        XCTAssertEqual(PtzLink.workerCouldNotStart.tooltip, "Could not start the pan/tilt worker")
        XCTAssertEqual(PtzLink.noProfile.tooltip, "Pan and tilt are not available for this camera")
    }

    func testEvents() {
        XCTAssertEqual(PtzLink.checking.reduced(by: .supported), .supported)
        XCTAssertEqual(PtzLink.checking.reduced(by: .unsupported), .unsupported)
        XCTAssertEqual(PtzLink.supported.reduced(by: .reconnecting), .reconnecting)
        XCTAssertEqual(PtzLink.reconnecting.reduced(by: .supported), .supported)
        XCTAssertEqual(PtzLink.supported.reduced(by: .failed), .failed)
    }

    func testFailedStaysUntilTheTargetChanges() {
        for event in [PtzLink.Event.supported, .unsupported, .reconnecting] {
            XCTAssertEqual(PtzLink.failed.reduced(by: event), .failed)
        }
    }

    func testReconnectingWhileCheckingKeepsChecking() {
        XCTAssertEqual(PtzLink.checking.reduced(by: .reconnecting), .checking)
        XCTAssertEqual(PtzLink.unsupported.reduced(by: .reconnecting), .unsupported)
    }
}

private final class FakeDriver: PtzDriver {
    var calls: [String] = []
    func setArrow(_ arrow: PtzArrow, pressed: Bool) { calls.append("\(arrow)\(pressed ? "+" : "-")") }
    func stop() { calls.append("stop") }
    func close() { calls.append("close") }
}

@MainActor
final class SurfaceInputTests: XCTestCase {
    private func make(_ link: PtzLink = .supported) -> (SurfaceInput, FakeDriver) {
        let driver = FakeDriver()
        return (SurfaceInput(link: link, driver: driver), driver)
    }

    func testStartsOffAndKeysAreNotCaptured() {
        let (input, driver) = make()
        XCTAssertFalse(input.isOn)
        XCTAssertFalse(input.key(.arrow(.left), phase: .down))
        XCTAssertFalse(input.key(.zoomIn, phase: .down))
        XCTAssertEqual(input.zoom, .fit)
        XCTAssertEqual(driver.calls, [])
    }

    func testArrowsPanTheCameraAndReleaseStopsIt() {
        let (input, driver) = make()
        input.setOn(true)
        XCTAssertTrue(input.key(.arrow(.left), phase: .down))
        XCTAssertTrue(input.key(.arrow(.left), phase: .repeat))
        XCTAssertTrue(input.key(.arrow(.up), phase: .down))
        XCTAssertTrue(input.key(.arrow(.left), phase: .up))
        XCTAssertEqual(driver.calls, ["left+", "up+", "left-"])
        // Zoom is untouched by arrows.
        XCTAssertEqual(input.zoom, .fit)
    }

    func testArrowsAreNotCapturedWithoutConfirmedPanTilt() {
        for link in [PtzLink.checking, .unsupported, .reconnecting, .failed, .couldNotStartCheck] {
            let (input, driver) = make(link)
            input.setOn(true)
            XCTAssertTrue(input.isOn)
            XCTAssertFalse(input.key(.arrow(.left), phase: .down), "\(link)")
            XCTAssertEqual(driver.calls, [])
            // Zoom still works.
            XCTAssertTrue(input.key(.zoomIn, phase: .down))
            XCTAssertTrue(input.zoom.isZoomed)
        }
    }

    func testTurningOffStopsMovementAndForgetsKeys() {
        let (input, driver) = make()
        input.setOn(true)
        _ = input.key(.arrow(.right), phase: .down)
        input.setOn(false)
        XCTAssertEqual(driver.calls, ["right+", "stop"])
        // The release of a key pressed before is ignored.
        XCTAssertFalse(input.key(.arrow(.right), phase: .up))
        input.setOn(true)
        XCTAssertFalse(input.key(.arrow(.right), phase: .up))
        XCTAssertEqual(driver.calls, ["right+", "stop"])
    }

    func testAutoRepeatOfAForgottenKeyDoesNotRestartTheCamera() {
        let (input, driver) = make()
        input.setOn(true)
        _ = input.key(.arrow(.up), phase: .down)
        input.apply(.link(.reconnecting))
        input.apply(.link(.supported))
        XCTAssertTrue(input.key(.arrow(.up), phase: .repeat))
        XCTAssertEqual(driver.calls, ["up+", "stop"])
    }

    func testLosingTheLinkStopsMovementAndReleasesTheArrows() {
        let (input, driver) = make()
        input.setOn(true)
        _ = input.key(.arrow(.up), phase: .down)
        input.apply(.link(.reconnecting))
        XCTAssertEqual(input.link, .reconnecting)
        XCTAssertTrue(input.isOn)
        XCTAssertEqual(driver.calls, ["up+", "stop"])
        // A held key is forgotten: the user presses it again after the link is back.
        XCTAssertFalse(input.key(.arrow(.up), phase: .up))
        input.apply(.link(.supported))
        XCTAssertTrue(input.key(.arrow(.up), phase: .down))
        XCTAssertEqual(driver.calls, ["up+", "stop", "up+"])
    }

    func testRefusedMoveFailsTheLinkWithoutTurningTheToggleOff() {
        let (input, _) = make()
        input.setOn(true)
        input.apply(.link(.failed))
        input.apply(.error("refused"))
        XCTAssertTrue(input.isOn)
        XCTAssertEqual(input.link, .failed)
        XCTAssertEqual(input.notice?.title, "Could not control camera")
        XCTAssertEqual(input.notice?.text, "refused")
    }

    func testAnotherViewerShowsTheNoticeOnly() {
        let (input, _) = make()
        input.setOn(true)
        input.apply(.busy)
        XCTAssertEqual(input.notice?.text, "Another viewer controls this camera. Pan and tilt start once it stops.")
        XCTAssertEqual(input.link, .supported)
        XCTAssertTrue(input.isOn)
    }

    func testNoProfileCannotBeSwitchedOn() {
        let (input, _) = make(.noProfile)
        input.setOn(true)
        XCTAssertFalse(input.isOn)
    }

    func testKeyboardZoomAndReset() {
        let (input, _) = make(.unsupported)
        input.setOn(true)
        _ = input.key(.zoomIn, phase: .down)
        _ = input.key(.zoomIn, phase: .repeat)
        XCTAssertEqual(input.zoom.factor, 1.5625, accuracy: 1e-12)
        _ = input.key(.zoomOut, phase: .down)
        XCTAssertEqual(input.zoom.factor, 1.25, accuracy: 1e-12)
        _ = input.key(.resetZoom, phase: .down)
        XCTAssertEqual(input.zoom, .fit)
    }

    func testZoomSurvivesTheToggleAndBadgeResetsWithTheToggleOff() {
        let (input, _) = make()
        input.setOn(true)
        _ = input.key(.zoomIn, phase: .down)
        input.setOn(false)
        XCTAssertTrue(input.zoom.isZoomed)
        // With the toggle off, wheel, drag and keys are not used.
        XCTAssertFalse(input.scroll(delta: 1, precise: false, anchor: .zero, at: 0))
        input.drag(dx: 10, dy: 10, fit: CGSize(width: 100, height: 100))
        XCTAssertEqual(input.zoom.factor, 1.25, accuracy: 1e-12)
        input.resetZoom()
        XCTAssertEqual(input.zoom, .fit)
    }

    func testWheelZoomsAroundThePointerAndIsOwnedAtOneTimes() {
        let (input, _) = make()
        input.setOn(true)
        // Scrolling out at 1x does nothing but is still the toggle's.
        XCTAssertTrue(input.scroll(delta: -1, precise: false, anchor: CGPoint(x: 0.5, y: 0.5), at: 0))
        XCTAssertEqual(input.zoom, .fit)
        XCTAssertTrue(input.scroll(delta: 1, precise: false, anchor: CGPoint(x: 0.25, y: 0.25), at: 1))
        XCTAssertEqual(input.zoom.factor, 1.25, accuracy: 1e-12)
        XCTAssertLessThan(input.zoom.centerX, 0.5)
    }

    func testZoomDoesNotTouchTheCamera() {
        let (input, driver) = make()
        input.setOn(true)
        _ = input.key(.zoomIn, phase: .down)
        _ = input.scroll(delta: 1, precise: false, anchor: .zero, at: 0)
        input.beginPinch()
        input.pinch(scale: 1.5, anchor: .zero)
        input.drag(dx: 5, dy: 5, fit: CGSize(width: 100, height: 100))
        XCTAssertEqual(driver.calls, [])
    }

    func testPinchZoomsByTheScale() {
        let (input, _) = make(.unsupported)
        input.setOn(true)
        input.beginPinch()
        input.pinch(scale: 2, anchor: CGPoint(x: 0.5, y: 0.5))
        XCTAssertEqual(input.zoom.factor, 2, accuracy: 1e-12)
        input.pinch(scale: 0.5, anchor: CGPoint(x: 0.5, y: 0.5))
        XCTAssertEqual(input.zoom, .fit)
        // Small steps from fit add up: only the result is snapped.
        input.beginPinch()
        var scale = 1.0
        for _ in 0..<10 { scale *= 1.02; input.pinch(scale: scale, anchor: CGPoint(x: 0.5, y: 0.5)) }
        XCTAssertEqual(input.zoom.factor, pow(1.02, 10), accuracy: 1e-12)
    }

    func testToggleOnNotifiesTheOwner() {
        let (input, _) = make()
        var notified = 0
        input.onTurnedOn = { notified += 1 }
        input.setOn(true)
        input.setOn(true)
        input.setOn(false)
        XCTAssertEqual(notified, 1)
    }

    func testShutdownTurnsOffClosesAndResets() {
        let (input, driver) = make()
        input.setOn(true)
        _ = input.key(.zoomIn, phase: .down)
        _ = input.key(.arrow(.left), phase: .down)
        input.shutdown()
        XCTAssertFalse(input.isOn)
        XCTAssertEqual(input.zoom, .fit)
        XCTAssertEqual(driver.calls, ["left+", "stop", "close"])
        input.apply(.link(.supported))
        XCTAssertFalse(input.isOn)
    }

    func testTargetIsTheSelectedOrFirstProfile() {
        func camera(selected: String?, tokens: [String]) -> Camera {
            Camera(
                id: 1, name: "C", address: "a", username: "", model: "", serial: "", selectedProfile: selected,
                profiles: tokens.map { CameraProfile(token: $0, name: $0, width: 1, height: 1, codec: nil) },
                needsCredentials: false, invalidAddress: false)
        }
        XCTAssertEqual(SurfaceInput.target(of: camera(selected: "b", tokens: ["a", "b"])), "b")
        XCTAssertEqual(SurfaceInput.target(of: camera(selected: nil, tokens: ["a", "b"])), "a")
        XCTAssertEqual(SurfaceInput.target(of: camera(selected: "", tokens: ["a"])), "a")
        XCTAssertNil(SurfaceInput.target(of: camera(selected: nil, tokens: [])))
        XCTAssertEqual(SurfaceInput(camera: camera(selected: nil, tokens: []), open: nil).link, .noProfile)
        XCTAssertEqual(SurfaceInput(camera: camera(selected: "a", tokens: ["a"]), open: nil).link, .checking)
    }

    func testOpeningFailuresMapToLinkStates() async throws {
        let camera = Camera(
            id: 1, name: "C", address: "a", username: "", model: "", serial: "", selectedProfile: "p",
            profiles: [], needsCredentials: false, invalidAddress: false)
        let worker = SurfaceInput(camera: camera) { _, _, _ in throw PtzSession.StartError(message: "no thread") }
        let check = SurfaceInput(camera: camera) { _, _, _ in throw ViewerError(status: -1, message: "no keychain") }
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(worker.link, .workerCouldNotStart)
        XCTAssertEqual(check.link, .couldNotStartCheck)
    }

    func testEventsOfTheOpenedDriverReachTheSurface() async throws {
        let camera = Camera(
            id: 1, name: "C", address: "a", username: "", model: "", serial: "", selectedProfile: "p",
            profiles: [], needsCredentials: false, invalidAddress: false)
        let driver = FakeDriver()
        let input = SurfaceInput(camera: camera) { _, profile, onEvent in
            XCTAssertEqual(profile, "p")
            onEvent(.link(.supported))
            return driver
        }
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(input.link, .supported)
        input.setOn(true)
        XCTAssertTrue(input.key(.arrow(.left), phase: .down))
        XCTAssertEqual(driver.calls, ["left+"])
        input.shutdown()
    }

    func testADriverOpenedAfterShutdownIsClosed() async throws {
        let camera = Camera(
            id: 1, name: "C", address: "a", username: "", model: "", serial: "", selectedProfile: "p",
            profiles: [], needsCredentials: false, invalidAddress: false)
        let driver = FakeDriver()
        let input = SurfaceInput(camera: camera) { _, _, _ in
            // The open call finishes although the surface was shut down meanwhile.
            try? await Task.sleep(for: .milliseconds(50))
            return driver
        }
        input.shutdown()
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertEqual(driver.calls, ["close"])
    }
}
