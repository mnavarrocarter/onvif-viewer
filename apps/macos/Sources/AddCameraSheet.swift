import SwiftUI

/// The Add Camera dialog. It saves the camera to the library; its password
/// goes to the Keychain through the core. Unlike the GTK dialog it does not
/// connect to the camera first, because the C ABI has no ONVIF probe yet, so
/// the saved camera has no model, serial or profiles.
struct AddCameraSheet: View {
    @ObservedObject var model: LibraryModel
    @Environment(\.dismiss) private var dismiss

    @State private var form = AddCameraForm()
    @State private var error: String?
    @State private var saving = false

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
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                    .disabled(saving)
                Button("Add", action: save)
                    .keyboardShortcut(.defaultAction)
                    .disabled(saving)
            }
        }
        .padding(20)
        .frame(width: 440)
    }

    private var status: String? {
        saving ? "Saving camera library…" : error
    }

    private func save() {
        if let problem = form.problem {
            error = problem
            return
        }
        error = nil
        saving = true
        Task {
            do {
                try await model.add(form.camera)
                dismiss()
            } catch {
                self.error = error.localizedDescription
                saving = false
            }
        }
    }
}
