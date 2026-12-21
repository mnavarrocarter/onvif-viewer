import CoreVideo
import ImageIO
import XCTest
@testable import ONVIFViewer

final class CaptureNamingTests: XCTestCase {
    private let utc = TimeZone(identifier: "UTC")!
    // 2026-12-21 13:04:05.123 UTC
    private var date: Date {
        var parts = DateComponents(year: 2026, month: 12, day: 21, hour: 13, minute: 4, second: 5, nanosecond: 123_000_000)
        parts.timeZone = utc
        return Calendar(identifier: .gregorian).date(from: parts)!
    }

    func testSnapshotName() {
        XCTAssertEqual(
            CaptureNaming.filename(camera: "Front door", kind: .snapshot, date: date, timeZone: utc),
            "Front-door-snapshot-2026-12-21_13-04-05.123.jpg")
    }

    func testRecordingName() {
        XCTAssertEqual(
            CaptureNaming.filename(camera: "Garage_2", kind: .recording, date: date, timeZone: utc),
            "Garage_2-recording-2026-12-21_13-04-05.123.mkv")
    }

    func testUnsafeCharactersBecomeDashesAndLettersStay() {
        XCTAssertEqual(CaptureNaming.stem(for: "a/b:c*d?e\\f"), "a-b-c-d-e-f")
        XCTAssertEqual(CaptureNaming.stem(for: "Cámara 日本"), "Cámara-日本")
        XCTAssertEqual(CaptureNaming.stem(for: "../x"), "---x")
    }

    func testEmptyNameFallsBackToCamera() {
        XCTAssertEqual(CaptureNaming.stem(for: ""), "camera")
    }

    func testTimeFollowsTheTimeZone() {
        let name = CaptureNaming.filename(
            camera: "c", kind: .snapshot, date: date, timeZone: TimeZone(secondsFromGMT: 3600)!)
        XCTAssertEqual(name, "c-snapshot-2026-12-21_14-04-05.123.jpg")
    }
}

final class RecordingPhaseTests: XCTestCase {
    private func run(_ events: [RecordingPhase.Event], from start: RecordingPhase = .idle) -> RecordingPhase {
        events.reduce(start) { $0.reduced(by: $1) }
    }

    func testHappyPath() {
        XCTAssertEqual(run([.choose]), .choosing)
        XCTAssertEqual(run([.choose, .destinationChosen]), .starting)
        XCTAssertEqual(run([.choose, .destinationChosen, .firstData]), .recording)
        XCTAssertEqual(run([.choose, .destinationChosen, .firstData, .stop]), .saving)
        XCTAssertEqual(run([.choose, .destinationChosen, .firstData, .stop, .finalized]), .idle)
    }

    func testCancellingTheDialogReturnsToIdle() {
        XCTAssertEqual(run([.choose, .chooseCancelled]), .idle)
    }

    func testStartFailureReturnsToIdle() {
        XCTAssertEqual(run([.choose, .destinationChosen, .startFailed]), .idle)
    }

    func testFailureAtAnyTimeEndsTheRecording() {
        XCTAssertEqual(run([.failed], from: .starting), .idle)
        XCTAssertEqual(run([.failed], from: .recording), .idle)
        XCTAssertEqual(run([.ended], from: .recording), .idle)
        XCTAssertEqual(run([.ended], from: .starting), .idle)
    }

    func testEventsThatDoNotApplyChangeNothing() {
        XCTAssertEqual(run([.stop], from: .idle), .idle)
        XCTAssertEqual(run([.firstData], from: .idle), .idle)
        XCTAssertEqual(run([.choose], from: .recording), .recording)
        XCTAssertEqual(run([.stop], from: .starting), .starting, "Stop is disabled while starting")
        // While saving, the stop reports the outcome: a stray event does not end it early.
        XCTAssertEqual(run([.failed], from: .saving), .saving)
        XCTAssertEqual(run([.firstData], from: .recording), .recording)
    }

    func testButtonPerSpecTable() {
        let table: [(RecordingPhase, String, Bool, Bool)] = [
            // phase, tooltip, tinted, enabled while live
            (.idle, "Start Recording", false, true),
            (.choosing, "Start Recording", false, false),
            (.starting, "Starting Recording…", true, false),
            (.recording, "Stop Recording", true, true),
            (.saving, "Saving Recording…", true, false),
        ]
        for (phase, tooltip, tinted, enabled) in table {
            XCTAssertEqual(phase.tooltip, tooltip)
            XCTAssertEqual(phase.isTinted, tinted, "\(phase)")
            XCTAssertEqual(phase.isEnabled(live: true), enabled, "\(phase)")
            XCTAssertEqual(phase.showsMarker, tinted, "the dot shows in starting, recording and saving")
        }
        XCTAssertEqual(RecordingPhase.idle.symbol, "record.circle")
        XCTAssertEqual(RecordingPhase.recording.symbol, "stop.circle.fill")
        XCTAssertEqual(RecordingPhase.saving.symbol, "stop.circle.fill")
    }

    func testStartNeedsLiveButStopDoesNot() {
        XCTAssertFalse(RecordingPhase.idle.isEnabled(live: false))
        XCTAssertTrue(RecordingPhase.recording.isEnabled(live: false), "a recording is independent of the picture")
    }

    func testOnlyStartingAndRecordingAskBeforeLeaving() {
        XCTAssertTrue(RecordingPhase.starting.needsLeaveConfirmation)
        XCTAssertTrue(RecordingPhase.recording.needsLeaveConfirmation)
        for phase in [RecordingPhase.idle, .choosing, .saving] { XCTAssertFalse(phase.needsLeaveConfirmation) }
    }
}

final class SnapshotPhaseTests: XCTestCase {
    func testEnabledOnlyWhileLiveAndIdle() {
        XCTAssertTrue(SnapshotPhase.idle.isEnabled(live: true))
        XCTAssertFalse(SnapshotPhase.idle.isEnabled(live: false))
        for phase in [SnapshotPhase.encoding, .choosing, .saving] {
            XCTAssertFalse(phase.isEnabled(live: true))
            XCTAssertTrue(phase.isBusy)
        }
    }
}

final class RecorderEventTests: XCTestCase {
    private func event(_ state: Int32, _ message: String? = nil) -> RecorderEvent? {
        RecorderEvent(state: state, message: message)
    }

    func testMapsCoreStates() {
        XCTAssertEqual(event(Int32(VIEWER_RECORDING_STATE_RECORDING.rawValue)), .firstData)
        XCTAssertEqual(event(Int32(VIEWER_RECORDING_STATE_FILE_FINISHED.rawValue)), .fileFinished)
        XCTAssertEqual(event(Int32(VIEWER_RECORDING_STATE_STOPPED.rawValue)), .ended)
        XCTAssertEqual(event(Int32(VIEWER_RECORDING_STATE_FAILED.rawValue), "Disk full"), .failed("Disk full"))
        XCTAssertEqual(event(Int32(VIEWER_RECORDING_STATE_FAILED.rawValue)), .failed(RecorderEvent.defaultFailure))
        XCTAssertEqual(event(Int32(VIEWER_RECORDING_STATE_FAILED.rawValue), ""), .failed(RecorderEvent.defaultFailure))
    }

    func testWaitingAndIdleSayNothingNew() {
        XCTAssertNil(event(Int32(VIEWER_RECORDING_STATE_WAITING.rawValue)))
        XCTAssertNil(event(Int32(VIEWER_RECORDING_STATE_IDLE.rawValue)))
    }

    func testPhaseEvents() {
        XCTAssertEqual(RecorderEvent.firstData.phaseEvent, .firstData)
        XCTAssertNil(RecorderEvent.fileFinished.phaseEvent, "recording goes on in the next file")
        XCTAssertEqual(RecorderEvent.failed("x").phaseEvent, .failed)
        XCTAssertEqual(RecorderEvent.ended.phaseEvent, .ended)
    }

    func testConnectionFailureEndsTheRecording() {
        XCTAssertEqual(RecorderEvent.connectionFailed("Unauthorized"), .failed("Unauthorized"))
        XCTAssertEqual(RecorderEvent.connectionFailed(nil), .failed("The camera stream failed."))
    }
}

final class SnapshotEncoderTests: XCTestCase {
    private func pixelBuffer(width: Int, height: Int) throws -> CVPixelBuffer {
        var buffer: CVPixelBuffer?
        XCTAssertEqual(
            CVPixelBufferCreate(
                nil, width, height, kCVPixelFormatType_32BGRA,
                [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &buffer), kCVReturnSuccess)
        let pixels = try XCTUnwrap(buffer)
        CVPixelBufferLockBaseAddress(pixels, [])
        defer { CVPixelBufferUnlockBaseAddress(pixels, []) }
        let base = try XCTUnwrap(CVPixelBufferGetBaseAddress(pixels)).assumingMemoryBound(to: UInt8.self)
        let stride = CVPixelBufferGetBytesPerRow(pixels)
        for y in 0..<height {
            for x in 0..<width {
                let p = base + y * stride + x * 4
                // Left half red, right half blue (BGRA).
                p[0] = x < width / 2 ? 0 : 255
                p[1] = 0
                p[2] = x < width / 2 ? 255 : 0
                p[3] = 255
            }
        }
        return pixels
    }

    func testEncodesTheWholeFrameAtItsOwnResolutionAsJPEG() throws {
        let data = try SnapshotEncoder.jpeg(from: try pixelBuffer(width: 128, height: 72))
        XCTAssertEqual(Array(data.prefix(3)), [0xFF, 0xD8, 0xFF], "JPEG signature")
        let source = try XCTUnwrap(CGImageSourceCreateWithData(data as CFData, nil))
        let image = try XCTUnwrap(CGImageSourceCreateImageAtIndex(source, 0, nil))
        XCTAssertEqual(image.width, 128)
        XCTAssertEqual(image.height, 72)
        // Left red, right blue survive the encoding.
        let pixel: (Int, Int) -> [UInt8] = { x, y in
            var rgba = [UInt8](repeating: 0, count: 4)
            let context = CGContext(
                data: &rgba, width: 1, height: 1, bitsPerComponent: 8, bytesPerRow: 4,
                space: CGColorSpace(name: CGColorSpace.sRGB)!,
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
            context.draw(image, in: CGRect(x: -x, y: -(image.height - 1 - y), width: image.width, height: image.height))
            return rgba
        }
        let left = pixel(10, 36), right = pixel(118, 36)
        XCTAssertGreaterThan(left[0], 200)
        XCTAssertLessThan(left[2], 60)
        XCTAssertGreaterThan(right[2], 200)
        XCTAssertLessThan(right[0], 60)
    }

    func testRendererKeepsOnlyTheLatestShownPicture() throws {
        let renderer = VideoRenderer()
        XCTAssertNil(renderer.latestPicture)
        let buffer = try pixelBuffer(width: 16, height: 16)
        renderer.show(buffer) { true }
        let shown = expectation(description: "picture kept")
        DispatchQueue.global().asyncAfter(deadline: .now() + 0.3) { shown.fulfill() }
        wait(for: [shown], timeout: 2)
        XCTAssertNotNil(renderer.latestPicture, "a snapshot needs the last shown picture")
        renderer.clear()
        let drained = expectation(description: "renderer queue drained")
        DispatchQueue.global().asyncAfter(deadline: .now() + 0.3) { drained.fulfill() }
        wait(for: [drained], timeout: 2)
        XCTAssertNil(renderer.latestPicture, "clearing drops the picture: no snapshot while not live")
    }

    func testDetachedSessionPicturesAreNotKept() throws {
        let renderer = VideoRenderer()
        renderer.show(try pixelBuffer(width: 16, height: 16)) { false }
        let drained = expectation(description: "renderer queue drained")
        DispatchQueue.global().asyncAfter(deadline: .now() + 0.3) { drained.fulfill() }
        wait(for: [drained], timeout: 2)
        XCTAssertNil(renderer.latestPicture)
    }
}

final class RecordingDestinationTests: XCTestCase {
    private var folder: URL!

    override func setUpWithError() throws {
        folder = FileManager.default.temporaryDirectory.appendingPathComponent("capture-tests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws { try? FileManager.default.removeItem(at: folder) }

    func testFreshFileInExistingFolderIsAccepted() throws {
        try RecordingDestination.prepare(folder.appendingPathComponent("a.mkv"))
    }

    func testMissingFolderIsRejectedWithTheReason() {
        let url = folder.appendingPathComponent("nope/a.mkv")
        XCTAssertThrowsError(try RecordingDestination.prepare(url)) {
            XCTAssertTrue($0.localizedDescription.contains("does not exist"), "\($0)")
        }
    }

    func testFolderAsFileIsRejected() throws {
        let sub = folder.appendingPathComponent("dir.mkv")
        try FileManager.default.createDirectory(at: sub, withIntermediateDirectories: false)
        XCTAssertThrowsError(try RecordingDestination.prepare(sub))
    }

    func testExistingFileThePanelAgreedToReplaceIsKeptInTheTrash() throws {
        let url = folder.appendingPathComponent("a.mkv")
        try Data("old".utf8).write(to: url)
        try RecordingDestination.prepare(url)
        XCTAssertFalse(FileManager.default.fileExists(atPath: url.path), "the core never overwrites: the path is free")
    }
}

/// The real core: a recording session on a camera that never answers.
final class RecordingSessionTests: XCTestCase {
    private var folder: URL!
    private let config = StreamSession.Config(url: "rtsp://127.0.0.1:9/none", username: nil, password: nil)

    override func setUpWithError() throws {
        folder = FileManager.default.temporaryDirectory.appendingPathComponent("recording-tests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws { try? FileManager.default.removeItem(at: folder) }

    func testFileExistsWhileWaitingAndIsRemovedWhenNothingWasWritten() throws {
        let path = folder.appendingPathComponent("a.mkv").path
        let session = try RecordingSession(config: config, path: path) { _ in }
        XCTAssertTrue(FileManager.default.fileExists(atPath: path), "the destination is created at the start")
        let outcome = session.stop()
        guard case .saved = outcome else { return XCTFail("\(outcome)") }
        XCTAssertFalse(FileManager.default.fileExists(atPath: path), "no keyframe, no file")
        XCTAssertEqual(session.stop(), outcome, "stopping twice returns the first outcome")
    }

    func testExistingFileIsNeverOverwritten() throws {
        let url = folder.appendingPathComponent("a.mkv")
        try Data("keep".utf8).write(to: url)
        XCTAssertThrowsError(try RecordingSession(config: config, path: url.path) { _ in })
        XCTAssertEqual(try Data(contentsOf: url), Data("keep".utf8))
    }

    func testMissingFolderFailsTheStartWithAMessage() {
        let path = folder.appendingPathComponent("missing/a.mkv").path
        XCTAssertThrowsError(try RecordingSession(config: config, path: path) { _ in }) {
            XCTAssertFalse($0.localizedDescription.isEmpty)
        }
    }

    func testRegistryFinalizesEverySession() throws {
        let session = try RecordingSession(config: config, path: folder.appendingPathComponent("b.mkv").path) { _ in }
        RecordingRegistry.shared.add(session)
        XCTAssertFalse(RecordingRegistry.shared.isEmpty)
        RecordingRegistry.shared.stopAll()
        XCTAssertTrue(RecordingRegistry.shared.isEmpty)
    }

    /// Records a real RTSP source through the core. Skipped unless
    /// `ONVIF_VIEWER_TEST_RTSP_URL` is set (CI has no camera); `ONVIF_VIEWER_TEST_RECORDING_PATH`
    /// keeps the file for a look with ffprobe.
    func testRecordsARealSource() throws {
        let environment = ProcessInfo.processInfo.environment
        let url = environment["ONVIF_VIEWER_TEST_RTSP_URL"] ?? ""
        try XCTSkipIf(url.isEmpty, "set ONVIF_VIEWER_TEST_RTSP_URL to run")
        let path = environment["ONVIF_VIEWER_TEST_RECORDING_PATH"] ?? folder.appendingPathComponent("real.mkv").path
        let events = EventLog()
        let session = try RecordingSession(config: .init(url: url, username: nil, password: nil), path: path) {
            events.add($0)
        }
        let deadline = Date().addingTimeInterval(20)
        while !events.contains(.firstData) && Date() < deadline { Thread.sleep(forTimeInterval: 0.1) }
        XCTAssertTrue(events.contains(.firstData), "no first picture: \(events.all)")
        Thread.sleep(forTimeInterval: 3)
        let outcome = session.stop()
        XCTAssertEqual(outcome, .saved(path: path))
        let size = (try FileManager.default.attributesOfItem(atPath: path)[.size] as? Int) ?? 0
        XCTAssertGreaterThan(size, 10_000)
    }

    private final class EventLog: @unchecked Sendable {
        private let lock = NSLock()
        private var items: [RecorderEvent] = []
        func add(_ item: RecorderEvent) { lock.lock(); items.append(item); lock.unlock() }
        func contains(_ item: RecorderEvent) -> Bool { lock.lock(); defer { lock.unlock() }; return items.contains(item) }
        var all: [RecorderEvent] { lock.lock(); defer { lock.unlock() }; return items }
    }
}

final class RecordingDestinationOrderTests: XCTestCase {
    func testValidateLeavesAnExistingFileAlone() throws {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent("order-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        let url = folder.appendingPathComponent("a.mkv")
        try Data("old".utf8).write(to: url)
        try RecordingDestination.validate(url)
        XCTAssertTrue(FileManager.default.fileExists(atPath: url.path), "nothing is trashed before the camera answered")
    }
}
