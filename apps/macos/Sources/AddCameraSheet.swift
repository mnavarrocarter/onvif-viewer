import SwiftUI

/// The Add Camera dialog. It asks the camera over ONVIF (`viewer_camera_probe`)
/// for its model, serial and profiles, then saves the camera with them; its
/// password goes to the Keychain through the core. A camera that does not
/// answer is not saved.
struct AddCameraSheet: View {
    @ObservedObject var model: LibraryModel
    @Environment(\.dismiss) private var dismiss

    @State private var form = AddCameraForm()
    @State private var error: String?
    @State private var saving = false
    @State private var connecting = false
    @State private var task: Task<Void, Never>?

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("Add Camera").font(.headline)
            Text("Enter the camera’s ONVIF device service address, including its port.")
                .font(.callout)
                .foregroundStyle(.secondary)
            Form {
                TextField("Name (Optional)", text: $form.name)
                TextField("Device Service Address", text: $form.address)
                TextField("Username", text: $form.username)
                SecureField("Password", text: $form.password)
            }
            .disabled(saving)
            HStack(spacing: 8) {
                if saving { ProgressView().controlSize(.small) }
                if let status {
                    Text(status)
                        .font(.callout)
                        .foregroundStyle(error == nil ? Color.secondary : Color.red)
                        .fixedSize(horizontal: false, vertical: true)
                        .accessibilityIdentifier("add-camera-status")
                }
                Spacer()
                Button("Cancel", role: .cancel) {
                    // Leaving while the camera is being asked cancels the request.
                    task?.cancel()
                    dismiss()
                }
                .keyboardShortcut(.cancelAction)
                .disabled(saving && !connecting)
                Button("Add", action: save)
                    .keyboardShortcut(.defaultAction)
                    .disabled(saving)
            }
        }
        .padding(20)
        .frame(width: 440)
    }

    private var status: String? {
        connecting ? "Connecting to camera…" : saving ? "Saving camera library…" : error
    }

    private func save() {
        if let problem = form.problem {
            error = problem
            return
        }
        error = nil
        saving = true
        connecting = true
        task = Task {
            do {
                var camera = form.camera
                camera.probed = try await StreamResolver.probe(
                    address: camera.address.trimmingCharacters(in: .whitespacesAndNewlines),
                    username: camera.username, password: camera.password)
                connecting = false
                try await model.add(camera)
                dismiss()
            } catch {
                self.error = error.localizedDescription
                connecting = false
                saving = false
            }
        }
    }
}
