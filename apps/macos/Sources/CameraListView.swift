import SwiftUI

/// The saved cameras, one row each in library order.
struct CameraListView: View {
    let cameras: [Camera]
    /// Called when the user opens a camera (double click, or Return).
    var onOpen: (Camera) -> Void = { _ in }

    var body: some View {
        List(cameras) { camera in
            CameraRow(camera: camera)
                .contentShape(Rectangle())
                .onTapGesture(count: 2) { onOpen(camera) }
                .contextMenu { Button("Open") { onOpen(camera) } }
                .accessibilityAddTraits(.isButton)
                .accessibilityAction(named: "Open") { onOpen(camera) }
        }
    }
}

struct CameraRow: View {
    let camera: Camera

    /// The title and tooltip texts are shared by every frontend
    /// (docs/ui-spec/tiles-and-states.md, "Tile title").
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

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(Self.title(for: camera))
                .lineLimit(1)
                .truncationMode(.tail)
            Text(camera.address)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .padding(.vertical, 2)
        .help(Self.help(for: camera) ?? camera.name)
        .accessibilityElement(children: .combine)
    }
}
