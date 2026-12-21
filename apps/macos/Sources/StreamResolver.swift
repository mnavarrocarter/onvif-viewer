import Foundation

/// Asks a camera, through the core's ONVIF calls, for the RTSP URL of its
/// stream. Both calls (`viewer_stream_uri_resolve`, `viewer_camera_probe`)
/// return a request handle at once and report on a library thread.
///
/// Request lifetime (crates/ffi/README.md): keep the handle until `on_done`
/// ran, free it afterwards but never from `on_done`, and free it to cancel. The
/// handle is therefore freed by the awaiting side, after the result arrived.
enum StreamResolver {
    /// The RTSP URL for `camera`'s selected profile. A camera saved without a
    /// profile (saved before the add sheet probed, or with the one it found
    /// gone) is probed first, and the first profile it offers is used; nothing is saved.
    static func streamURL(for camera: Camera, password: String) async throws -> String {
        var token = camera.selectedProfile ?? ""
        if token.isEmpty {
            token = try await firstProfileToken(of: camera, password: password)
        }
        try Task.checkCancellation()
        return try await resolve(camera, password: password, profile: token)
    }

    // MARK: - Calls

    private static func resolve(_ camera: Camera, password: String, profile: String) async throws -> String {
        try await run { pending in
            withViewerCamera(camera, password: password, profile: profile) { record in
                var callbacks = ViewerStreamUriCallbacks(
                    user_data: pending.retain(),
                    on_done: { user, status, uri, message in
                        let pending = Unmanaged<Pending<String>>.fromOpaque(user!).takeUnretainedValue()
                        if status == Int32(VIEWER_STATUS_OK.rawValue), let uri {
                            let value = String(cString: uri)
                            viewer_string_free(uri)
                            pending.finish(.success(value))
                        } else {
                            pending.finish(.failure(failure(message, "The camera did not give a stream address.")))
                        }
                    },
                    destroy: { user in Unmanaged<Pending<String>>.fromOpaque(user!).release() })
                var request: OpaquePointer?
                let status = profile.withCString { viewer_stream_uri_resolve(&record, $0, &callbacks, &request) }
                return (status, request)
            }
        }
    }

    /// Asks the camera at `address` for its model, serial and profiles. Nothing is saved.
    static func probe(address: String, username: String, password: String) async throws -> ProbedCamera {
        try await run { pending in
            address.withCString { address in
                username.withCString { username in
                    password.withCString { password in
                        var callbacks = ViewerProbeCallbacks(
                            user_data: pending.retain(),
                            on_done: { user, status, list, message in
                                let pending = Unmanaged<Pending<ProbedCamera>>.fromOpaque(user!).takeUnretainedValue()
                                defer { viewer_camera_list_free(list) }
                                if status == Int32(VIEWER_STATUS_OK.rawValue), let list, viewer_camera_list_len(list) > 0,
                                   let raw = viewer_camera_list_get(list, 0) {
                                    let camera = Camera(raw.pointee)
                                    pending.finish(.success(ProbedCamera(
                                        model: camera.model, serial: camera.serial,
                                        selectedProfile: camera.selectedProfile, profiles: camera.profiles)))
                                } else {
                                    pending.finish(.failure(failure(message, "The camera did not answer.")))
                                }
                            },
                            destroy: { user in Unmanaged<Pending<ProbedCamera>>.fromOpaque(user!).release() })
                        var request: OpaquePointer?
                        let status = viewer_camera_probe(address, username, password, &callbacks, &request)
                        return (status, request)
                    }
                }
            }
        }
    }

    private static func firstProfileToken(of camera: Camera, password: String) async throws -> String {
        let probed = try await probe(address: camera.address, username: camera.username, password: password)
        if let token = probed.selectedProfile ?? probed.profiles.first?.token, !token.isEmpty { return token }
        throw failure(nil, "The camera offers no video profile.")
    }

    // MARK: - One request

    /// Starts a request with `start`, which returns the call's status and the
    /// request handle, and waits for its result. Cancelling the task cancels the request.
    private static func run<T: Sendable>(
        _ start: (Pending<T>) throws -> (Int32, OpaquePointer?)
    ) async throws -> T {
        let pending = Pending<T>()
        defer { pending.release() }
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                pending.begin(continuation)
                // Cancelled before it began: do not contact the camera at all.
                guard !pending.isFinished else { return }
                do {
                    let (status, request) = try start(pending)
                    if status != Int32(VIEWER_STATUS_OK.rawValue) {
                        // The core did not keep `user_data` or call `destroy`.
                        pending.unretain()
                        do { try ViewerError.check(status) } catch { pending.finish(.failure(error)) }
                    } else {
                        pending.attach(request)
                    }
                } catch {
                    pending.unretain()
                    pending.finish(.failure(error))
                }
            }
        } onCancel: {
            pending.finish(.failure(CancellationError()))
        }
    }

    /// The state of one request, shared with the library's thread.
    fileprivate final class Pending<T: Sendable>: @unchecked Sendable {
        private let lock = NSLock()
        private var continuation: CheckedContinuation<T, Error>?
        private var finished: Result<T, Error>?
        private var request: OpaquePointer?
        private var retained = false
        private var released = false

        /// The `user_data` for the core: a reference the core's `destroy` drops.
        func retain() -> UnsafeMutableRawPointer {
            retained = true
            return Unmanaged.passRetained(self).toOpaque()
        }

        /// Drops that reference when the start call failed.
        func unretain() {
            guard retained else { return }
            retained = false
            Unmanaged.passUnretained(self).release()
        }

        func begin(_ continuation: CheckedContinuation<T, Error>) {
            lock.lock()
            if let finished {
                lock.unlock()
                continuation.resume(with: finished)
                return
            }
            self.continuation = continuation
            lock.unlock()
        }

        /// Keeps the first result; `on_done` can run before the start call returns.
        func finish(_ result: Result<T, Error>) {
            lock.lock()
            guard finished == nil else { lock.unlock(); return }
            finished = result
            let continuation = self.continuation
            self.continuation = nil
            lock.unlock()
            continuation?.resume(with: result)
        }

        var isFinished: Bool {
            lock.lock()
            defer { lock.unlock() }
            return finished != nil
        }

        func attach(_ request: OpaquePointer?) {
            lock.lock()
            // `on_done` can run before this, and the awaiting side may already have
            // released: then nobody else will free the handle. (Not in a callback.)
            if released {
                lock.unlock()
                viewer_request_free(request)
                return
            }
            self.request = request
            lock.unlock()
        }

        /// Frees the request (cancelling it if unfinished), which calls the
        /// core's `destroy`. Runs on the awaiting side, never in a callback.
        func release() {
            lock.lock()
            let request = self.request
            self.request = nil
            released = true
            lock.unlock()
            viewer_request_free(request)
        }
    }
}

private func failure(_ message: UnsafePointer<CChar>?, _ fallback: String) -> ViewerError {
    ViewerError(status: Int32(VIEWER_STATUS_FAILED.rawValue), message: message.map { String(cString: $0) } ?? fallback)
}

/// Fills a `ViewerCamera` the way `viewer_library_add` expects (every string
/// non-NULL) for the duration of `body`.
private func withViewerCamera<R>(
    _ camera: Camera, password: String, profile: String,
    _ body: (inout ViewerCamera) -> R
) -> R {
    camera.address.withCString { address in
        camera.username.withCString { username in
            password.withCString { password in
                camera.name.withCString { name in
                    "".withCString { empty in
                        var record = ViewerCamera(
                            id: camera.id, name: name, address: address, username: username,
                            password: password, model: empty, serial: empty,
                            selected_profile: nil, profiles: nil, profile_count: 0,
                            needs_credentials: 0, invalid_address: 0)
                        return body(&record)
                    }
                }
            }
        }
    }
}
