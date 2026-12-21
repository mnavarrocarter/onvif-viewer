import Foundation

/// Where a camera's RTSP URL comes from: the camera itself, over ONVIF.
enum StreamSource {
    struct Failure: Error, LocalizedError, Equatable {
        let message: String
        var errorDescription: String? { message }
    }

    /// `ONVIF_VIEWER_RTSP_URL` overrides every camera's stream URL (manual runs
    /// and local test sources that are not ONVIF cameras).
    static func config(
        for camera: Camera, password: String,
        environment: [String: String] = ProcessInfo.processInfo.environment,
        resolve: (Camera, String) async throws -> String = { try await StreamResolver.streamURL(for: $0, password: $1) }
    ) async throws -> StreamSession.Config {
        if camera.invalidAddress { throw Failure(message: "The saved camera address is not valid.") }
        if camera.needsCredentials { throw Failure(message: "The saved password is missing from the macOS Keychain.") }
        var override: String?
        #if DEBUG
        // Debug builds only: a release app never sends credentials to a URL from the environment.
        override = environment["ONVIF_VIEWER_RTSP_URL"].flatMap { $0.isEmpty ? nil : $0 }
        #endif
        let streamURL: String
        if let override { streamURL = override } else { streamURL = try await resolve(camera, password) }
        // The core does not put credentials in the URI: they go in the config.
        return StreamSession.Config(
            url: streamURL, username: camera.username.isEmpty ? nil : camera.username,
            password: camera.username.isEmpty ? nil : password)
    }
}
