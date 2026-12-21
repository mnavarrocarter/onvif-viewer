import Foundation

/// Where the camera library lives and which Keychain service holds its
/// passwords. `ONVIF_VIEWER_LIBRARY_DIR` and `ONVIF_VIEWER_KEYCHAIN_SERVICE`
/// override them, so tests and manual runs can use a throwaway library.
enum LibraryLocation {
    static let defaultService = "com.mnavarrocarter.onvif-viewer"

    static func directory(environment: [String: String] = ProcessInfo.processInfo.environment) -> URL {
        if let path = environment["ONVIF_VIEWER_LIBRARY_DIR"], !path.isEmpty {
            return URL(fileURLWithPath: path, isDirectory: true)
        }
        let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        return support.appendingPathComponent("ONVIF Viewer/library", isDirectory: true)
    }

    static func service(environment: [String: String] = ProcessInfo.processInfo.environment) -> String {
        if let service = environment["ONVIF_VIEWER_KEYCHAIN_SERVICE"], !service.isEmpty { return service }
        return defaultService
    }
}

/// What the main window shows: the loading page, a failed load, or the library.
@MainActor
final class LibraryModel: ObservableObject {
    enum Phase: Equatable {
        case loading
        case failed(String)
        case loaded
    }

    @Published private(set) var phase = Phase.loading
    @Published private(set) var cameras: [Camera] = []

    private let open: @Sendable () throws -> CameraLibrary
    private var library: CameraLibrary?

    init(open: @escaping @Sendable () throws -> CameraLibrary = {
        try CameraLibrary(
            directory: LibraryLocation.directory(),
            secrets: KeychainSecretStore(service: LibraryLocation.service()))
    }) {
        self.open = open
    }

    /// Opens the library on first use and reads the cameras. The Keychain can
    /// block while it asks the user, so this runs off the main thread.
    func load() async {
        phase = .loading
        do {
            let open = self.open
            let existing = library
            let (library, cameras) = try await Task.detached {
                let library = try existing ?? open()
                return (library, try library.list())
            }.value
            self.library = library
            self.cameras = cameras
            phase = .loaded
        } catch {
            phase = .failed(error.localizedDescription)
        }
    }

    /// What a player needs to start `camera`'s stream. Reads the Keychain, so
    /// it runs off the main thread.
    func streamConfig(for camera: Camera) async throws -> StreamSession.Config {
        guard let library else { throw ViewerError(status: -1, message: "The camera library is not open.") }
        let password = camera.needsCredentials ? "" : try await Task.detached { try library.password(forCameraID: camera.id) }.value
        return try await StreamSource.config(for: camera, password: password)
    }

    /// Opens pan/tilt for a camera profile. Reads the Keychain, so the password
    /// comes off the main thread; the worker itself runs in the core.
    func openPtz(
        camera: Camera, profile: String, onEvent: @escaping @Sendable @MainActor (PtzSession.Event) -> Void
    ) async throws -> PtzDriver {
        guard let library else { throw ViewerError(status: -1, message: "The camera library is not open.") }
        let id = camera.id
        let password = try await Task.detached { try library.password(forCameraID: id) }.value
        return try PtzSession(camera: camera, password: password, profile: profile, onEvent: onEvent)
    }

    /// Saves a profile as the camera's selected one and reads the library again, which
    /// reaches every view of the camera through `cameras`. Throws the core's message when
    /// the save fails; the main window shows it as a toast.
    func selectProfile(cameraID: UInt64, token: String) async throws {
        guard let library else { throw ViewerError(status: -1, message: "The camera library is not open.") }
        cameras = try await Task.detached {
            try library.selectProfile(id: cameraID, token: token)
            return try library.list()
        }.value
    }

    /// Saves a camera and shows the library again. Throws the core's message
    /// when the save fails; the sheet shows it. Once the camera is saved the
    /// call succeeds even if reading the library back fails, so the user
    /// cannot add the same camera twice; the window then shows the failure
    /// with Retry.
    func add(_ camera: NewCamera) async throws {
        guard let library else { throw ViewerError(status: -1, message: "The camera library is not open.") }
        _ = try await Task.detached { try library.add(camera) }.value
        do {
            cameras = try await Task.detached { try library.list() }.value
        } catch {
            phase = .failed(error.localizedDescription)
        }
    }
}
