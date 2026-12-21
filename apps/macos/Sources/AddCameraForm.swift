import Foundation

/// The add-camera sheet's input and its checks. The core validates the
/// address in full when it saves (a host or an HTTP(S) URL without
/// credentials, query or fragment) and its message is shown as is; the form
/// only catches what needs no round trip.
struct AddCameraForm: Equatable {
    var name = ""
    var address = ""
    var username = ""
    var password = ""

    static let addressRequired = "Enter the camera’s device service address."

    /// The reason the form cannot be saved yet, if any.
    var problem: String? {
        if address.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return Self.addressRequired }
        return nil
    }

    var camera: NewCamera {
        NewCamera(name: name, address: address, username: username, password: password)
    }
}
