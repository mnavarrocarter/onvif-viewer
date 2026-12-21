import CoreMedia
import VideoToolbox
import XCTest
@testable import ONVIFViewer

final class AnnexBTests: XCTestCase {
    func testSplitsThreeAndFourByteStartCodes() {
        let bytes: [UInt8] = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9]
        let units = AnnexB.nalRanges(bytes).map { Array(bytes[$0]) }
        XCTAssertEqual(units, [[0x67, 1, 2], [0x68, 3], [0x65, 9, 9]])
    }

    func testNoStartCodeYieldsNothing() {
        XCTAssertEqual(AnnexB.nalRanges([1, 2, 3, 4]), [])
        XCTAssertEqual(AnnexB.nalRanges([]), [])
    }

    func testH264PictureIsLengthPrefixedAndParameterSetsAreExtracted() throws {
        let bytes: [UInt8] = [0, 0, 0, 1, 0x09, 0xF0,  // AUD, dropped
                              0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3,
                              0, 0, 0, 1, 0x65, 9, 8, 7]
        let picture = try XCTUnwrap(AnnexB.toLengthPrefixed(bytes, codec: .h264))
        XCTAssertEqual(Array(picture.sample), [0, 0, 0, 4, 0x65, 9, 8, 7])
        XCTAssertEqual(picture.sps, Data([0x67, 1, 2]))
        XCTAssertEqual(picture.pps, Data([0x68, 3]))
        XCTAssertNil(picture.vps)
        XCTAssertTrue(picture.hasRandomAccessSlice)
    }

    func testH264NonKeyPictureAndSEIKept() throws {
        let bytes: [UInt8] = [0, 0, 1, 0x06, 5, 0, 0, 1, 0x41, 1, 2]
        let picture = try XCTUnwrap(AnnexB.toLengthPrefixed(bytes, codec: .h264))
        XCTAssertEqual(Array(picture.sample), [0, 0, 0, 2, 0x06, 5, 0, 0, 0, 3, 0x41, 1, 2])
        XCTAssertFalse(picture.hasRandomAccessSlice)
    }

    func testH265ParameterSetsAndIRAP() throws {
        // VPS 32 -> 0x40, SPS 33 -> 0x42, PPS 34 -> 0x44, IDR_W_RADL 19 -> 0x26.
        let bytes: [UInt8] = [0, 0, 0, 1, 0x40, 1, 0xA, 0, 0, 0, 1, 0x42, 1, 0xB, 0, 0, 0, 1, 0x44, 1, 0xC,
                              0, 0, 0, 1, 0x26, 1, 0xD, 0xE]
        let picture = try XCTUnwrap(AnnexB.toLengthPrefixed(bytes, codec: .h265))
        XCTAssertEqual(picture.vps, Data([0x40, 1, 0xA]))
        XCTAssertEqual(picture.sps, Data([0x42, 1, 0xB]))
        XCTAssertEqual(picture.pps, Data([0x44, 1, 0xC]))
        XCTAssertEqual(Array(picture.sample), [0, 0, 0, 4, 0x26, 1, 0xD, 0xE])
        XCTAssertTrue(picture.hasRandomAccessSlice)
    }

    func testPictureWithOnlyParameterSetsHasNoSample() {
        XCTAssertNil(AnnexB.toLengthPrefixed([0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2], codec: .h264))
    }

    func testFormatDescriptionNeedsEverySet() {
        XCTAssertThrowsError(try ParameterSets(codec: .h264, vps: nil, sps: Data(), pps: Data([1])).makeFormatDescription())
        XCTAssertThrowsError(try ParameterSets(codec: .h265, vps: nil, sps: Data([1]), pps: Data([1])).makeFormatDescription())
    }
}

final class PlaybackStateTests: XCTestCase {
    func testHappyPath() {
        var state = PlaybackState.stopped
        state = state.reduced(by: .play)
        XCTAssertEqual(state, .connecting)
        XCTAssertEqual(state.statusText, "Connecting to camera…")
        state = state.reduced(by: .stream(.streaming))
        XCTAssertEqual(state, .connecting, "live only once a picture is shown")
        state = state.reduced(by: .firstPicture)
        XCTAssertEqual(state, .live)
        XCTAssertNil(state.statusText)
        XCTAssertTrue(state.wantsPlayback)
    }

    func testReconnectingShowsReasonAndRoundedDelay() {
        let state = PlaybackState.live.reduced(by: .stream(.reconnecting(attempt: 1, delayMs: 2600, message: "Network down")))
        XCTAssertEqual(state.statusText, "Network down\nReconnecting in 3 s…")
        XCTAssertTrue(state.wantsPlayback)
        XCTAssertEqual(PlaybackState.reconnecting(reason: "x", delayMs: 100).statusText, "x\nReconnecting in 1 s…")
        let defaulted = PlaybackState.connecting.reduced(by: .stream(.reconnecting(attempt: 1, delayMs: 1000, message: nil)))
        XCTAssertEqual(defaulted, .reconnecting(reason: PlaybackState.defaultReason, delayMs: 1000))
    }

    func testReconnectReturnsToLiveOnNextPicture() {
        var state = PlaybackState.reconnecting(reason: "r", delayMs: 1000)
        state = state.reduced(by: .stream(.connecting(attempt: 1)))
        state = state.reduced(by: .stream(.streaming))
        state = state.reduced(by: .firstPicture)
        XCTAssertEqual(state, .live)
    }

    func testPictureWhileNotConnectingIsIgnored() {
        let state = PlaybackState.reconnecting(reason: "r", delayMs: 1000)
        XCTAssertEqual(state.reduced(by: .firstPicture), state)
    }

    func testErrorIsFinalAndShowsPlay() {
        var state = PlaybackState.connecting.reduced(by: .stream(.error(message: "Rejected credentials")))
        XCTAssertEqual(state, .error("Rejected credentials"))
        XCTAssertFalse(state.wantsPlayback)
        XCTAssertTrue(state.canRetry)
        state = state.reduced(by: .stream(.stopped))
        XCTAssertEqual(state, .error("Rejected credentials"))
        XCTAssertEqual(state.reduced(by: .stream(.connecting(attempt: 0))), state, "stale events are ignored")
        XCTAssertEqual(state.reduced(by: .play), .connecting)
    }

    func testStopWinsOverLateEvents() {
        var state = PlaybackState.live.reduced(by: .stop)
        XCTAssertEqual(state, .stopped)
        XCTAssertEqual(state.statusText, "Stopped")
        state = state.reduced(by: .stream(.reconnecting(attempt: 1, delayMs: 1000, message: nil)))
        XCTAssertEqual(state, .stopped)
        state = state.reduced(by: .firstPicture)
        XCTAssertEqual(state, .stopped)
    }

    func testDecoderUnavailableIsAnError() {
        XCTAssertEqual(PlaybackState.connecting.reduced(by: .decoderUnavailable("No decoder")), .error("No decoder"))
        XCTAssertEqual(PlaybackState.stopped.reduced(by: .decoderUnavailable("No decoder")), .stopped)
    }

    func testPlayRestartsFromAnyState() {
        XCTAssertEqual(PlaybackState.live.reduced(by: .play), .connecting)
        XCTAssertEqual(PlaybackState.reconnecting(reason: "r", delayMs: 9000).reduced(by: .play), .connecting)
    }

    func testStreamSourceResolvesTheURLAndKeepsCredentialsOutOfIt() async throws {
        let camera = Camera(
            id: 1, name: "C", address: "10.0.0.1", username: "admin", model: "", serial: "",
            selectedProfile: nil, profiles: [], needsCredentials: false, invalidAddress: false)
        let config = try await StreamSource.config(for: camera, password: "p", environment: [:]) { _, _ in "rtsp://10.0.0.1/s" }
        XCTAssertEqual(config, StreamSession.Config(url: "rtsp://10.0.0.1/s", username: "admin", password: "p"))
        let overridden = try await StreamSource.config(
            for: camera, password: "p", environment: ["ONVIF_VIEWER_RTSP_URL": "rtsp://h/s"]) { _, _ in XCTFail("not asked"); return "" }
        XCTAssertEqual(overridden.url, "rtsp://h/s")
        let anonymous = Camera(
            id: 2, name: "C", address: "10.0.0.1", username: "", model: "", serial: "",
            selectedProfile: "p1", profiles: [], needsCredentials: false, invalidAddress: false)
        let none = try await StreamSource.config(for: anonymous, password: "", environment: [:]) { _, _ in "rtsp://x/y" }
        XCTAssertNil(none.username)
        XCTAssertNil(none.password)
    }

    func testStreamSourceRefusesBrokenCameras() async {
        func camera(credentials: Bool, invalid: Bool) -> Camera {
            Camera(id: 1, name: "C", address: "a", username: "u", model: "", serial: "", selectedProfile: nil,
                   profiles: [], needsCredentials: credentials, invalidAddress: invalid)
        }
        for broken in [camera(credentials: true, invalid: false), camera(credentials: false, invalid: true)] {
            do {
                _ = try await StreamSource.config(for: broken, password: "", environment: [:]) { _, _ in "rtsp://x" }
                XCTFail("should fail")
            } catch {}
        }
    }

    func testResolveFailureIsReported() async {
        struct Boom: Error, LocalizedError { var errorDescription: String? { "The camera could not be reached." } }
        let camera = Camera(
            id: 1, name: "C", address: "a", username: "u", model: "", serial: "", selectedProfile: nil,
            profiles: [], needsCredentials: false, invalidAddress: false)
        do {
            _ = try await StreamSource.config(for: camera, password: "", environment: [:]) { _, _ in throw Boom() }
            XCTFail("should fail")
        } catch {
            XCTAssertEqual(error.localizedDescription, "The camera could not be reached.")
        }
    }
}

/// Encodes synthetic pictures with VideoToolbox into Annex-B, feeds them through
/// `VideoDecoder` and checks that IOSurface-backed pictures come out.
final class VideoDecoderRoundTripTests: XCTestCase {
    func testH264() throws { try roundTrip(.h264, width: 320, height: 240) }
    func testH264ResolutionChange() throws {
        try roundTrip(.h264, width: 320, height: 240, thenWidth: 640, thenHeight: 480)
    }
    func testH265() throws { try roundTrip(.h265, width: 320, height: 240) }

    func testWaitsForKeyframeAndAfterDiscontinuity() throws {
        let stream = try TestEncoder.encode(.h264, width: 320, height: 240, frames: 6)
        let decoder = collector()
        decoder.0.setParameters(stream.parameters)
        // A delta picture before any keyframe is dropped.
        decoder.0.decode(annexB: stream.pictures[1].bytes, pts: 1, keyframe: false, discontinuity: false)
        decoder.0.invalidate()
        XCTAssertEqual(decoder.1.count, 0)

        let second = collector()
        second.0.setParameters(stream.parameters)
        second.0.decode(annexB: stream.pictures[0].bytes, pts: 0, keyframe: true, discontinuity: false)
        second.0.decode(annexB: stream.pictures[1].bytes, pts: 1, keyframe: false, discontinuity: false)
        // Lost data: delta pictures are dropped until the next keyframe.
        second.0.decode(annexB: stream.pictures[2].bytes, pts: 2, keyframe: false, discontinuity: true)
        second.0.decode(annexB: stream.pictures[3].bytes, pts: 3, keyframe: false, discontinuity: false)
        second.0.invalidate()
        XCTAssertEqual(second.1.count, 2)
    }

    private func collector() -> (VideoDecoder, Counter) {
        let counter = Counter()
        let decoder = VideoDecoder(onFrame: { buffer, _ in counter.add(buffer) }, onFailure: { _ in })
        return (decoder, counter)
    }

    private func roundTrip(_ codec: VideoCodec, width: Int, height: Int, thenWidth: Int? = nil, thenHeight: Int? = nil) throws {
        var sizes: [(Int, Int)] = [(width, height)]
        if let thenWidth, let thenHeight { sizes.append((thenWidth, thenHeight)) }
        let (decoder, counter) = collector()
        var expected = 0
        for (w, h) in sizes {
            let stream = try TestEncoder.encode(codec, width: w, height: h, frames: 5)
            decoder.setParameters(stream.parameters)
            for (index, picture) in stream.pictures.enumerated() {
                decoder.decode(annexB: picture.bytes, pts: Int64(index) * 33_000, keyframe: picture.keyframe, discontinuity: index == 0)
            }
            expected += stream.pictures.count
        }
        decoder.invalidate()
        XCTAssertEqual(counter.count, expected)
        let first = try XCTUnwrap(counter.buffers.first)
        XCTAssertEqual(CVPixelBufferGetWidth(first), width)
        XCTAssertNotNil(CVPixelBufferGetIOSurface(first), "decoded pictures stay on the GPU side")
        if let last = counter.buffers.last, let (w, h) = sizes.last {
            XCTAssertEqual(CVPixelBufferGetWidth(last), w)
            XCTAssertEqual(CVPixelBufferGetHeight(last), h)
        }
        print("decoder hardware accelerated (\(codec)): \(String(describing: decoder.usingHardwareDecoder))")
    }
}

private final class Counter: @unchecked Sendable {
    private let lock = NSLock()
    private(set) var buffers: [CVPixelBuffer] = []
    var count: Int { lock.lock(); defer { lock.unlock() }; return buffers.count }
    func add(_ buffer: CVPixelBuffer) { lock.lock(); buffers.append(buffer); lock.unlock() }
}

/// A VideoToolbox encoder that produces Annex-B pictures and their parameter sets.
private final class TestEncoder {
    struct Picture { var bytes: [UInt8]; var keyframe: Bool }
    struct Stream { var parameters: ParameterSets; var pictures: [Picture] }

    static func encode(_ codec: VideoCodec, width: Int, height: Int, frames: Int) throws -> Stream {
        let collected = Collected()
        var session: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: nil, width: Int32(width), height: Int32(height),
            codecType: codec == .h264 ? kCMVideoCodecType_H264 : kCMVideoCodecType_HEVC,
            encoderSpecification: nil, imageBufferAttributes: nil, compressedDataAllocator: nil,
            outputCallback: nil, refcon: nil, compressionSessionOut: &session)
        guard status == noErr, let session else { throw XCTSkip("no \(codec) encoder (\(status))") }
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTCompressionSessionPrepareToEncodeFrames(session)
        for index in 0..<frames {
            var pixels: CVPixelBuffer?
            CVPixelBufferCreate(nil, width, height, kCVPixelFormatType_32BGRA, nil, &pixels)
            guard let pixels else { throw XCTSkip("no pixel buffer") }
            CVPixelBufferLockBaseAddress(pixels, [])
            memset(CVPixelBufferGetBaseAddress(pixels), Int32((index * 40) % 256), CVPixelBufferGetDataSize(pixels))
            CVPixelBufferUnlockBaseAddress(pixels, [])
            VTCompressionSessionEncodeFrame(
                session, imageBuffer: pixels, presentationTimeStamp: CMTime(value: Int64(index), timescale: 30),
                duration: .invalid, frameProperties: nil, infoFlagsOut: nil
            ) { status, _, sample in
                if status == noErr, let sample { collected.add(sample, codec: codec) }
            }
        }
        VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
        VTCompressionSessionInvalidate(session)
        guard let parameters = collected.parameters, !collected.pictures.isEmpty else { throw XCTSkip("encoder produced nothing") }
        return Stream(parameters: parameters, pictures: collected.pictures)
    }

    private final class Collected: @unchecked Sendable {
        let lock = NSLock()
        var parameters: ParameterSets?
        var pictures: [Picture] = []

        func add(_ sample: CMSampleBuffer, codec: VideoCodec) {
            guard let format = CMSampleBufferGetFormatDescription(sample),
                  let block = CMSampleBufferGetDataBuffer(sample) else { return }
            let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]]
            let keyframe = !(attachments?.first?[kCMSampleAttachmentKey_NotSync] as? Bool ?? false)
            var sets: [Data] = []
            var count = 0
            var headerLength: Int32 = 0
            func set(_ i: Int) -> Data? {
                var pointer: UnsafePointer<UInt8>?
                var size = 0
                let status: OSStatus = codec == .h264
                    ? CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, parameterSetIndex: i, parameterSetPointerOut: &pointer, parameterSetSizeOut: &size, parameterSetCountOut: &count, nalUnitHeaderLengthOut: &headerLength)
                    : CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, parameterSetIndex: i, parameterSetPointerOut: &pointer, parameterSetSizeOut: &size, parameterSetCountOut: &count, nalUnitHeaderLengthOut: &headerLength)
                return status == noErr && pointer != nil ? Data(bytes: pointer!, count: size) : nil
            }
            _ = set(0)
            for i in 0..<count { if let s = set(i) { sets.append(s) } }
            var annexB: [UInt8] = []
            if keyframe {
                for s in sets { annexB += [0, 0, 0, 1] + [UInt8](s) }
            }
            var total = 0
            var pointer: UnsafeMutablePointer<CChar>?
            CMBlockBufferGetDataPointer(block, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &total, dataPointerOut: &pointer)
            guard let pointer else { return }
            let raw = UnsafeBufferPointer(start: UnsafeRawPointer(pointer).assumingMemoryBound(to: UInt8.self), count: total)
            var offset = 0
            while offset + 4 <= total {
                let length = Int(raw[offset]) << 24 | Int(raw[offset + 1]) << 16 | Int(raw[offset + 2]) << 8 | Int(raw[offset + 3])
                offset += 4
                annexB += [0, 0, 0, 1] + raw[offset..<min(offset + length, total)]
                offset += length
            }
            lock.lock()
            if parameters == nil {
                switch codec {
                case .h264 where sets.count >= 2: parameters = ParameterSets(codec: .h264, vps: nil, sps: sets[0], pps: sets[1])
                case .h265 where sets.count >= 3: parameters = ParameterSets(codec: .h265, vps: sets[0], sps: sets[1], pps: sets[2])
                default: break
                }
            }
            pictures.append(Picture(bytes: annexB, keyframe: keyframe))
            lock.unlock()
        }
    }
}

/// Plays a real RTSP source through the core, the decoder and the renderer.
/// Skipped unless `ONVIF_VIEWER_TEST_RTSP_URL` is set (CI has no camera).
final class LiveStreamTests: XCTestCase {
    private final class Log: @unchecked Sendable {
        private let lock = NSLock()
        private var items: [String] = []
        func add(_ item: String) { lock.lock(); items.append(item); lock.unlock() }
        func contains(_ prefix: String) -> Bool { lock.lock(); defer { lock.unlock() }; return items.contains { $0.hasPrefix(prefix) } }
        var all: [String] { lock.lock(); defer { lock.unlock() }; return items }
    }

    func testPlaysARealSource() throws {
        let value = ProcessInfo.processInfo.environment["ONVIF_VIEWER_TEST_RTSP_URL"] ?? ""
        try XCTSkipIf(value.isEmpty, "set ONVIF_VIEWER_TEST_RTSP_URL to run")
        let url = value
        let log = Log()
        let handlers = StreamSession.Handlers(
            onStatus: { log.add("status \($0)") }, onFirstPicture: { log.add("picture") },
            onDecoderUnavailable: { log.add("unavailable \($0)") })
        let session = try StreamSession(config: .init(url: url, username: nil, password: nil), renderer: VideoRenderer(), handlers: handlers)
        let deadline = Date().addingTimeInterval(20)
        while !log.contains("picture") && Date() < deadline { Thread.sleep(forTimeInterval: 0.1) }
        // Keep playing a little, then stop: nothing may call back afterwards.
        let hold = ProcessInfo.processInfo.environment["ONVIF_VIEWER_TEST_HOLD_SECONDS"].flatMap(Double.init) ?? 2
        Thread.sleep(forTimeInterval: hold)
        session.stop()
        let afterStop = log.all.count
        Thread.sleep(forTimeInterval: 1)
        XCTAssertEqual(log.all.count, afterStop, "no callback after stop")
        XCTAssertTrue(log.contains("picture"), "no picture: \(log.all)")
        print("live log: \(log.all)")
    }
}

/// The request handles of the ONVIF calls, against an address nothing listens on.
final class StreamResolverTests: XCTestCase {
    private let camera = Camera(
        id: 1, name: "C", address: "127.0.0.1:1", username: "u", model: "", serial: "", selectedProfile: "p1",
        profiles: [], needsCredentials: false, invalidAddress: false)

    func testUnreachableCameraFailsWithAMessage() async {
        do {
            _ = try await StreamResolver.streamURL(for: camera, password: "x")
            XCTFail("should fail")
        } catch {
            XCTAssertFalse(error.localizedDescription.isEmpty)
        }
    }

    func testProbeFirstWhenNoProfileIsSaved() async {
        var unprofiled = camera
        unprofiled = Camera(
            id: 1, name: "C", address: "127.0.0.1:1", username: "u", model: "", serial: "", selectedProfile: nil,
            profiles: [], needsCredentials: false, invalidAddress: false)
        do {
            _ = try await StreamResolver.streamURL(for: unprofiled, password: "x")
            XCTFail("should fail")
        } catch {
            XCTAssertFalse(error.localizedDescription.isEmpty)
        }
    }

    func testCancellingFreesTheRequest() async {
        let camera = self.camera
        let task = Task { try await StreamResolver.streamURL(for: camera, password: "x") }
        task.cancel()
        do {
            _ = try await task.value
            XCTFail("should fail")
        } catch {}
    }
}

/// A camera that does not answer is reported, not saved by the add sheet.
final class ProbeFailureTests: XCTestCase {
    func testProbeOfAClosedPortFails() async {
        do {
            _ = try await StreamResolver.probe(address: "127.0.0.1:1", username: "", password: "")
            XCTFail("a closed port has no camera")
        } catch {
            XCTAssertFalse(error.localizedDescription.isEmpty)
        }
    }

    func testProbeCancelledBeforeItStartsDoesNotContactTheCamera() async {
        let task = Task { try await StreamResolver.probe(address: "127.0.0.1:1", username: "", password: "") }
        task.cancel()
        do {
            _ = try await task.value
            XCTFail("cancelled")
        } catch {}
    }
}

/// The ONVIF calls against a camera that answers. Skipped unless
/// `ONVIF_VIEWER_TEST_ONVIF_ADDRESS` names one (host:port).
final class StreamResolverCameraTests: XCTestCase {
    func testProbesThenResolvesTheStreamURL() async throws {
        let address = ProcessInfo.processInfo.environment["ONVIF_VIEWER_TEST_ONVIF_ADDRESS"] ?? ""
        try XCTSkipIf(address.isEmpty, "set ONVIF_VIEWER_TEST_ONVIF_ADDRESS to run")
        let unprofiled = Camera(
            id: 1, name: "C", address: address, username: "admin", model: "", serial: "", selectedProfile: nil,
            profiles: [], needsCredentials: false, invalidAddress: false)
        let probed = try await StreamResolver.probe(address: address, username: "admin", password: "pw")
        XCTAssertFalse(probed.profiles.isEmpty)
        XCTAssertNotNil(probed.selectedProfile)
        let url = try await StreamResolver.streamURL(for: unprofiled, password: "pw")
        XCTAssertTrue(url.hasSuffix("/main"), "the first profile is used: \(url)")
        var sub = unprofiled
        sub = Camera(
            id: 1, name: "C", address: address, username: "admin", model: "", serial: "", selectedProfile: "sub",
            profiles: [], needsCredentials: false, invalidAddress: false)
        let subURL = try await StreamResolver.streamURL(for: sub, password: "pw")
        XCTAssertTrue(subURL.hasSuffix("/sub"), subURL)
    }
}
