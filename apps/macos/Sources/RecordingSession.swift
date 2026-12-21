import Foundation

/// One recording: its own connection to the camera (a `ViewerStream` with no
/// decoder) that the core remuxes into a Matroska file without transcoding. It has
/// its own connection so the recording is independent of the picture, as the UI spec
/// asks: it goes on while the surface's stream stops, pauses or switches profile.
///
/// The callbacks run on a thread the library owns. Their `user_data` is a retained
/// `Box` released only after `viewer_stream_stop` returned, when no callback runs again.
final class RecordingSession: @unchecked Sendable {
    enum Outcome: Equatable {
        /// The file is complete (nil when nothing was ever written and no file is left).
        case saved(path: String?)
        case failed(String)
    }

    private final class Box {
        let onEvent: @Sendable (RecorderEvent) -> Void
        init(_ onEvent: @escaping @Sendable (RecorderEvent) -> Void) { self.onEvent = onEvent }
    }

    let path: String
    private let lock = NSLock()
    private var handle: OpaquePointer?
    private var box: Unmanaged<Box>?
    private var outcome: Outcome?

    /// Connects and creates the file now, so a path that cannot be used fails here.
    /// The first picture is written at the camera's next keyframe, which can be some
    /// seconds away: `onEvent` (on the library's thread) reports it.
    init(config: StreamSession.Config, path: String, onEvent: @escaping @Sendable (RecorderEvent) -> Void) throws {
        self.path = path
        let box = Unmanaged.passRetained(Box(onEvent))
        var callbacks = ViewerStreamCallbacks(
            user_data: box.toOpaque(),
            on_parameters: nil,
            on_frame: nil,
            on_status: { user, status in
                guard let user, let status else { return }
                // The stream gave up for good (for example, wrong credentials): no file can be written.
                guard case .error(let message) = StreamEvent(status.pointee) else { return }
                Unmanaged<Box>.fromOpaque(user).takeUnretainedValue().onEvent(.connectionFailed(message))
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
            throw error
        }
        guard let started else {
            box.release()
            throw ViewerError(status: -1, message: "The camera connection could not be started.")
        }
        let recordingResult: Int32 = path.withCString { path in
            var recording = ViewerRecordingConfig(
                path: path, user_data: box.toOpaque(),
                on_status: { user, status in
                    guard let user, let status else { return }
                    let box = Unmanaged<Box>.fromOpaque(user).takeUnretainedValue()
                    let message = status.pointee.message.map { String(cString: $0) }
                    if let event = RecorderEvent(state: status.pointee.state, message: message) {
                        box.onEvent(event)
                    }
                })
            return viewer_stream_start_recording(started, &recording)
        }
        do {
            try ViewerError.check(recordingResult)
        } catch {
            viewer_stream_stop(started)
            viewer_stream_free(started)
            box.release()
            throw error
        }
        handle = started
        self.box = box
    }

    deinit { _ = stop() }

    /// Stops the recording and waits until the file is complete. Never call it from
    /// the main thread's critical path (it waits for the camera and the disk) or from
    /// a callback. Calling it again returns the first outcome.
    @discardableResult
    func stop() -> Outcome {
        lock.lock()
        defer { lock.unlock() }
        if let outcome { return outcome }
        guard let handle else { return .saved(path: nil) }
        var status = ViewerRecordingStatus()
        let result = viewer_stream_stop_recording(handle, &status)
        let outcome: Outcome
        if result == Int32(VIEWER_STATUS_OK.rawValue) {
            if status.state == ViewerRecordingState(VIEWER_RECORDING_STATE_FAILED.rawValue) {
                let message = status.message.map { String(cString: $0) }
                outcome = .failed(message ?? RecorderEvent.defaultFailure)
            } else {
                outcome = .saved(path: status.path.map { String(cString: $0) })
            }
        } else {
            let text = viewer_last_error().map { String(cString: $0) }
            outcome = .failed(text ?? "The recording could not be saved.")
        }
        viewer_stream_stop(handle)
        viewer_stream_free(handle)
        box?.release()
        self.handle = nil
        self.box = nil
        self.outcome = outcome
        return outcome
    }
}

/// Every recording in progress, so that quitting the app can finalize all of them
/// (docs/ui-spec/tiles-and-states.md: the process stays alive until every recording
/// being saved is finalized).
final class RecordingRegistry: @unchecked Sendable {
    static let shared = RecordingRegistry()

    private let lock = NSLock()
    private var sessions: [ObjectIdentifier: RecordingSession] = [:]

    func add(_ session: RecordingSession) {
        lock.lock(); sessions[ObjectIdentifier(session)] = session; lock.unlock()
    }

    func remove(_ session: RecordingSession) {
        lock.lock(); sessions[ObjectIdentifier(session)] = nil; lock.unlock()
    }

    var isEmpty: Bool { lock.lock(); defer { lock.unlock() }; return sessions.isEmpty }

    /// Finalizes `session` in the background, whoever else is stopping it, and
    /// calls `done` (on a background thread) with the outcome.
    func finalize(_ session: RecordingSession, done: (@Sendable (RecordingSession.Outcome) -> Void)? = nil) {
        DispatchQueue.global(qos: .userInitiated).async { [self] in
            let outcome = session.stop()
            remove(session)
            done?(outcome)
        }
    }

    /// Blocks until every recording is complete. Call it off the main thread.
    func stopAll() {
        lock.lock()
        let all = Array(sessions.values)
        lock.unlock()
        for session in all {
            session.stop()
            remove(session)
        }
    }
}
