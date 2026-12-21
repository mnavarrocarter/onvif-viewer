import Foundation

/// A profile the camera offers.
struct CameraProfile: Equatable {
    let token: String
    let name: String
    let width: Int
    let height: Int
    let codec: String?
    var audioCodec: String? = nil
}

/// A saved camera as the library lists it. The password is deliberately not
/// copied out of the core's list: the app only needs to know whether it is
/// missing.
struct Camera: Identifiable, Equatable {
    let id: UInt64
    let name: String
    let address: String
    let username: String
    let model: String
    let serial: String
    let selectedProfile: String?
    let profiles: [CameraProfile]
    /// The Keychain has no password for this camera.
    let needsCredentials: Bool
    /// The saved address no longer validates.
    let invalidAddress: Bool
}

/// What the user enters to add a camera.
struct NewCamera: Equatable {
    var name: String
    var address: String
    var username: String
    var password: String
    /// What the camera told when it was probed: saved with the camera. Nil saves none.
    var probed: ProbedCamera? = nil
}

/// What `viewer_camera_probe` learned about a camera.
struct ProbedCamera: Equatable {
    var model: String
    var serial: String
    var selectedProfile: String?
    var profiles: [CameraProfile]
}

/// The camera library of the core (`ViewerLibrary`), with passwords in the
/// Keychain. Calls are serialized by a lock, because the core's handle is not
/// thread safe; they block while the Keychain answers, so call them off the
/// main thread.
final class CameraLibrary: @unchecked Sendable {
    private let lock = NSLock()
    private var handle: OpaquePointer?
    /// Passwords the last `list()` read, by camera ID. The core's list reads every
    /// camera's password from the Keychain, so a stream start reuses these instead
    /// of listing (and reading the Keychain) again.
    private var passwords: [UInt64: String] = [:]

    /// Opens (creating if needed) the library in `directory`.
    init(directory: URL, secrets: KeychainSecretStore) throws {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        var table = secrets.makeTable()
        var opened: OpaquePointer?
        do {
            try ViewerError.check(viewer_library_open(directory.path, &table, &opened))
        } catch {
            // The core did not take the table, so it will not call `destroy`.
            table.destroy?(table.user_data)
            throw error
        }
        handle = opened
    }

    deinit {
        viewer_library_free(handle)
    }

    func list() throws -> [Camera] {
        lock.lock()
        defer { lock.unlock() }
        var list: OpaquePointer?
        try ViewerError.check(viewer_library_list(handle, &list))
        defer { viewer_camera_list_free(list) }
        var passwords: [UInt64: String] = [:]
        let cameras = (0..<viewer_camera_list_len(list)).compactMap { index -> Camera? in
            guard let camera = viewer_camera_list_get(list, index) else { return nil }
            passwords[camera.pointee.id] = string(camera.pointee.password)
            return Camera(camera.pointee)
        }
        self.passwords = passwords
        return cameras
    }

    /// Saves a new camera and returns its ID. An empty name becomes `Camera`.
    @discardableResult
    func add(_ camera: NewCamera) throws -> UInt64 {
        let name = camera.name.trimmingCharacters(in: .whitespacesAndNewlines)
        let address = camera.address.trimmingCharacters(in: .whitespacesAndNewlines)
        lock.lock()
        defer { lock.unlock() }
        var id: UInt64 = 0
        let probed = camera.probed
        try withViewerProfiles(probed?.profiles ?? []) { profiles in
            try (name.isEmpty ? "Camera" : name).withCString { name in
                try address.withCString { address in
                    try camera.username.withCString { username in
                        try camera.password.withCString { password in
                            try (probed?.model ?? "").withCString { model in
                                try (probed?.serial ?? "").withCString { serial in
                                    try withOptionalCString(probed?.selectedProfile) { selected in
                                        var record = ViewerCamera(
                                            id: 0, name: name, address: address, username: username,
                                            password: password, model: model, serial: serial,
                                            selected_profile: selected, profiles: profiles.baseAddress,
                                            profile_count: profiles.count, needs_credentials: 0, invalid_address: 0)
                                        try ViewerError.check(viewer_library_add(handle, &record, &id))
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        return id
    }

    /// Saves `token` as the camera's selected profile, keeping everything else (the
    /// password goes back as the list returned it).
    func selectProfile(id: UInt64, token: String) throws {
        lock.lock()
        defer { lock.unlock() }
        var list: OpaquePointer?
        try ViewerError.check(viewer_library_list(handle, &list))
        defer { viewer_camera_list_free(list) }
        for index in 0..<viewer_camera_list_len(list) {
            guard let camera = viewer_camera_list_get(list, index), camera.pointee.id == id else { continue }
            var record = camera.pointee
            try token.withCString { token in
                record.selected_profile = token
                try ViewerError.check(viewer_library_update(handle, &record))
            }
            return
        }
        throw ViewerError(status: -1, message: "The camera is no longer in the library.")
    }

    /// The saved password of a camera, for starting its stream. The `Camera`
    /// value does not carry it; the last `list()` kept it, so this does not touch
    /// the Keychain. A camera the app has not listed yet is looked up in a fresh list.
    func password(forCameraID id: UInt64) throws -> String {
        lock.lock()
        defer { lock.unlock() }
        if let password = passwords[id] { return password }
        var list: OpaquePointer?
        try ViewerError.check(viewer_library_list(handle, &list))
        defer { viewer_camera_list_free(list) }
        for index in 0..<viewer_camera_list_len(list) {
            if let camera = viewer_camera_list_get(list, index), camera.pointee.id == id {
                let password = string(camera.pointee.password)
                passwords[id] = password
                return password
            }
        }
        throw ViewerError(status: -1, message: "The camera is no longer in the library.")
    }

    /// Removes a camera and its password. A missing camera is not an error.
    func remove(id: UInt64) throws {
        lock.lock()
        defer { lock.unlock() }
        try ViewerError.check(viewer_library_remove(handle, id))
        passwords[id] = nil
    }
}

private func withOptionalCString<R>(_ string: String?, _ body: (UnsafePointer<CChar>?) throws -> R) rethrows -> R {
    guard let string else { return try body(nil) }
    return try string.withCString(body)
}

/// Fills a `ViewerProfile` array (strings copied for the duration of `body`).
private func withViewerProfiles<R>(_ profiles: [CameraProfile], _ body: (UnsafeBufferPointer<ViewerProfile>) throws -> R) rethrows -> R {
    var strings: [UnsafeMutablePointer<CChar>] = []
    func copy(_ string: String?) -> UnsafePointer<CChar>? {
        guard let string, let pointer = strdup(string) else { return nil }
        strings.append(pointer)
        return UnsafePointer(pointer)
    }
    defer { strings.forEach { free($0) } }
    let raw = profiles.map { profile in
        ViewerProfile(
            token: copy(profile.token)!, name: copy(profile.name)!,
            width: UInt32(clamping: profile.width), height: UInt32(clamping: profile.height),
            codec: copy(profile.codec), audio_codec: copy(profile.audioCodec))
    }
    return try raw.withUnsafeBufferPointer(body)
}

private func string(_ pointer: UnsafePointer<CChar>?) -> String {
    pointer.map { String(cString: $0) } ?? ""
}

extension Camera {
    init(_ raw: ViewerCamera) {
        let profiles = (0..<raw.profile_count).compactMap { index -> CameraProfile? in
            guard let base = raw.profiles else { return nil }
            let profile = base[index]
            return CameraProfile(
                token: string(profile.token), name: string(profile.name),
                width: Int(profile.width), height: Int(profile.height),
                codec: profile.codec.map { String(cString: $0) },
                audioCodec: profile.audio_codec.map { String(cString: $0) })
        }
        self.init(
            id: raw.id, name: string(raw.name), address: string(raw.address),
            username: string(raw.username), model: string(raw.model), serial: string(raw.serial),
            selectedProfile: raw.selected_profile.map { String(cString: $0) },
            profiles: profiles, needsCredentials: raw.needs_credentials != 0,
            invalidAddress: raw.invalid_address != 0)
    }
}
