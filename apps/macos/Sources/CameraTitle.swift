import Foundation

/// The title and tooltip texts of a camera, shared by every frontend
/// (docs/ui-spec/tiles-and-states.md, "Tile title").
enum CameraTitle {
    static func title(for camera: Camera) -> String {
        if camera.invalidAddress { return "\(camera.name) — Invalid address" }
        if camera.needsCredentials { return "\(camera.name) — Password needed" }
        return camera.name
    }

    static func help(for camera: Camera) -> String? {
        if camera.invalidAddress {
            return "The saved camera address is not valid. Open Camera Settings to correct it or remove the camera."
        }
        if camera.needsCredentials {
            return "The saved password is missing from the macOS Keychain. Open Camera Settings to enter it or remove the camera."
        }
        return nil
    }
}
