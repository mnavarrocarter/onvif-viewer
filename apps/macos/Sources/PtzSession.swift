import Foundation

/// What a surface needs from a pan/tilt connection. The real one is a
/// `PtzSession`; tests use a fake.
protocol PtzDriver: AnyObject {
    func setArrow(_ arrow: PtzArrow, pressed: Bool)
    /// Stops the camera at once and forgets held arrows.
    func stop()
    /// Ends the connection. Never blocks the caller.
    func close()
}

/// One pan/tilt connection (`ViewerPtz`) to a camera profile. The core runs its
/// own worker thread: events arrive on it, so they are handed to the main queue
/// without waiting (crates/ffi/README.md, "PTZ"), and the handle is freed off
/// the main thread, because freeing waits up to 3 s for a moving camera to
/// acknowledge the stop.
final class PtzSession: PtzDriver, @unchecked Sendable {
    enum Event: Equatable {
        case link(PtzLink.Event)
        /// Another viewer holds the camera; movement starts when it stops.
        case busy
        /// The camera refused or failed; the message is for the user.
        case error(String)
    }

    /// The core could not start the worker (or refused the arguments).
    struct StartError: Error, LocalizedError, Equatable {
        let message: String
        var errorDescription: String? { message }
    }

    /// The state the core's callbacks reach. It is retained for the C side until
    /// `destroy`, which runs after the last event.
    private final class Box {
        let deliver: @Sendable (Event) -> Void
        init(deliver: @escaping @Sendable (Event) -> Void) { self.deliver = deliver }
    }

    private let lock = NSLock()
    private var handle: OpaquePointer?

    /// Connects (the check starts at once). `onEvent` runs on the main queue.
    init(camera: Camera, password: String, profile: String, onEvent: @escaping @Sendable @MainActor (Event) -> Void) throws {
        let box = Box { event in DispatchQueue.main.async { MainActor.assumeIsolated { onEvent(event) } } }
        let retained = Unmanaged.passRetained(box).toOpaque()
        var callbacks = ViewerPtzCallbacks(
            user_data: retained,
            on_event: { user, kind, message in
                guard let user else { return }
                let box = Unmanaged<Box>.fromOpaque(user).takeUnretainedValue()
                let text = message.map { String(cString: $0) }
                switch kind {
                case Int32(VIEWER_PTZ_EVENT_PAN_TILT_SUPPORTED): box.deliver(.link(.supported))
                case Int32(VIEWER_PTZ_EVENT_PAN_TILT_UNSUPPORTED): box.deliver(.link(.unsupported))
                case Int32(VIEWER_PTZ_EVENT_RECONNECTING): box.deliver(.link(.reconnecting))
                case Int32(VIEWER_PTZ_EVENT_BUSY): box.deliver(.busy)
                case Int32(VIEWER_PTZ_EVENT_ERROR):
                    box.deliver(.link(.failed))
                    box.deliver(.error(text ?? "The camera refused the movement."))
                default: break // a kind added later
                }
            },
            destroy: { user in if let user { Unmanaged<Box>.fromOpaque(user).release() } })
        var opened: OpaquePointer?
        let status = withViewerCamera(camera, password: password, profile: profile) { record in
            profile.withCString { viewer_ptz_new(&record, $0, &callbacks, &opened) }
        }
        do {
            try ViewerError.check(status)
        } catch {
            // The core did not keep `user_data` or call `destroy`.
            Unmanaged<Box>.fromOpaque(retained).release()
            throw StartError(message: error.localizedDescription)
        }
        handle = opened
    }

    deinit { close() }

    func setArrow(_ arrow: PtzArrow, pressed: Bool) {
        lock.lock()
        defer { lock.unlock() }
        guard let handle else { return }
        _ = viewer_ptz_set_arrow(handle, arrow.rawValue, pressed ? 1 : 0)
    }

    func stop() {
        lock.lock()
        defer { lock.unlock() }
        guard let handle else { return }
        _ = viewer_ptz_stop(handle)
    }

    func close() {
        lock.lock()
        let handle = self.handle
        self.handle = nil
        lock.unlock()
        guard let handle else { return }
        // Ask the camera to stop now, then wait for the worker off the main thread.
        _ = viewer_ptz_stop(handle)
        let pointer = UInt(bitPattern: handle)
        DispatchQueue.global(qos: .userInitiated).async {
            viewer_ptz_free(OpaquePointer(bitPattern: pointer))
        }
    }
}
