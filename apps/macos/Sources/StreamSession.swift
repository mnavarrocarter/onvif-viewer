import CoreVideo
import Foundation

/// One run of the core's stream session (`ViewerStream`): connects, decodes
/// with VideoToolbox and hands pictures to a renderer.
///
/// The C callbacks run on a thread the library owns. Their `user_data` is a
/// retained `Box` that outlives the session: it is released only after
/// `viewer_stream_stop` returned, when the core guarantees that no callback
/// runs again, so a callback never touches freed memory.
final class StreamSession: @unchecked Sendable {
    struct Config: Equatable {
        var url: String
        var username: String?
        var password: String?
    }

    /// Called on the library's thread (status) or a VideoToolbox thread (picture).
    struct Handlers: @unchecked Sendable {
        var onStatus: @Sendable (StreamEvent) -> Void
        var onFirstPicture: @Sendable () -> Void
        var onDecoderUnavailable: @Sendable (String) -> Void
    }

    private final class Box {
        let decoder: VideoDecoder
        let handlers: Handlers
        let first: FirstPicture
        init(decoder: VideoDecoder, handlers: Handlers, first: FirstPicture) {
            self.decoder = decoder
            self.handlers = handlers
            self.first = first
        }
    }

    private let lock = NSLock()
    private var handle: OpaquePointer?
    private var box: Unmanaged<Box>?
    private let decoder: VideoDecoder
    private let gate = Gate()

    /// Starts the session. Throws the core's message when the config is invalid.
    init(config: Config, renderer: VideoRenderer, handlers: Handlers) throws {
        let first = FirstPicture(handlers.onFirstPicture)
        let gate = self.gate
        decoder = VideoDecoder(
            onFrame: { buffer, _ in
                // After `detach` a picture of this session must not reach the view.
                guard gate.isOpen else { return }
                renderer.show(buffer) { gate.isOpen }
                first.fire()
            },
            onFailure: { failure in
                if case .unsupported(let message) = failure { handlers.onDecoderUnavailable(message) }
            })
        let box = Unmanaged.passRetained(Box(decoder: decoder, handlers: handlers, first: first))
        var callbacks = ViewerStreamCallbacks(
            user_data: box.toOpaque(),
            on_parameters: { user, parameters in
                guard let user, let parameters else { return }
                let box = Unmanaged<Box>.fromOpaque(user).takeUnretainedValue()
                if let sets = ParameterSets(parameters.pointee) {
                    box.decoder.setParameters(sets)
                } else {
                    box.handlers.onDecoderUnavailable("This camera's video format is not supported.")
                }
            },
            on_frame: { user, frame in
                guard let user, let frame, let data = frame.pointee.data else { return }
                let box = Unmanaged<Box>.fromOpaque(user).takeUnretainedValue()
                let bytes = Array(UnsafeBufferPointer(start: data, count: frame.pointee.len))
                box.decoder.decode(
                    annexB: bytes, pts: frame.pointee.pts_us, keyframe: frame.pointee.keyframe,
                    discontinuity: frame.pointee.discontinuity)
            },
            on_status: { user, status in
                guard let user, let status else { return }
                let box = Unmanaged<Box>.fromOpaque(user).takeUnretainedValue()
                let event = StreamEvent(status.pointee)
                // The next picture is the first of this connection.
                if event == .streaming { box.first.rearm() }
                box.handlers.onStatus(event)
            })
        var started: OpaquePointer?
        let result: Int32 = config.url.withCString { url in
            withOptionalCString(config.username) { username in
                withOptionalCString(config.password) { password in
                    var native = ViewerStreamConfig(url: url, username: username, password: password)
                    return viewer_stream_start(&native, &callbacks, &started)
                }
            }
        }
        do {
            try ViewerError.check(result)
        } catch {
            box.release()  // the core kept no reference
            decoder.invalidate()
            throw error
        }
        handle = started
        self.box = box
    }

    deinit { stop() }

    /// Stops pictures of this session reaching the renderer, at once and
    /// without waiting. Call it before `clear()` on the renderer.
    func detach() { gate.close() }

    /// Stops the session and waits for it: after this returns no callback runs.
    /// Never call it from one of the session's own callbacks; call it off the
    /// main thread when the UI could be waiting on it.
    func stop() {
        gate.close()
        lock.lock()
        let handle = self.handle
        let box = self.box
        self.handle = nil
        self.box = nil
        lock.unlock()
        guard let handle else { return }
        viewer_stream_stop(handle)
        viewer_stream_free(handle)
        decoder.invalidate()
        box?.release()
    }
}

private final class Gate: @unchecked Sendable {
    private let lock = NSLock()
    private var open = true
    var isOpen: Bool { lock.lock(); defer { lock.unlock() }; return open }
    func close() { lock.lock(); open = false; lock.unlock() }
}

/// Fires its closure once per `rearm`, at the first `fire` after it.
private final class FirstPicture: @unchecked Sendable {
    private let lock = NSLock()
    private var fired = false
    func rearm() { lock.lock(); fired = false; lock.unlock() }
    private let action: @Sendable () -> Void
    init(_ action: @escaping @Sendable () -> Void) { self.action = action }
    func fire() {
        lock.lock()
        let first = !fired
        fired = true
        lock.unlock()
        if first { action() }
    }
}

private func withOptionalCString<R>(_ string: String?, _ body: (UnsafePointer<CChar>?) -> R) -> R {
    guard let string else { return body(nil) }
    return string.withCString(body)
}

extension ParameterSets {
    init?(_ raw: ViewerCodecParameters) {
        func copy(_ pointer: UnsafePointer<UInt8>?, _ length: Int) -> Data? {
            pointer.map { Data(bytes: $0, count: length) }
        }
        guard let sps = copy(raw.sps, raw.sps_len), let pps = copy(raw.pps, raw.pps_len) else { return nil }
        switch raw.codec {
        case ViewerCodec(VIEWER_CODEC_H264.rawValue):
            self.init(codec: .h264, vps: nil, sps: sps, pps: pps)
        case ViewerCodec(VIEWER_CODEC_H265.rawValue):
            self.init(codec: .h265, vps: copy(raw.vps, raw.vps_len), sps: sps, pps: pps)
        default:
            return nil
        }
    }
}

extension StreamEvent {
    init(_ raw: ViewerStreamStatus) {
        let message = raw.message.map { String(cString: $0) }
        switch raw.state {
        case ViewerStreamState(VIEWER_STREAM_STATE_CONNECTING.rawValue): self = .connecting(attempt: raw.attempt)
        case ViewerStreamState(VIEWER_STREAM_STATE_STREAMING.rawValue): self = .streaming
        case ViewerStreamState(VIEWER_STREAM_STATE_RECONNECTING.rawValue):
            self = .reconnecting(attempt: raw.attempt, delayMs: raw.delay_ms, message: message)
        case ViewerStreamState(VIEWER_STREAM_STATE_ERROR.rawValue): self = .error(message: message)
        default: self = .stopped
        }
    }
}
