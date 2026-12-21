import Foundation
import Security

/// The macOS Keychain as the core's secret store (`ViewerSecretStore`).
///
/// Passwords are generic-password items: the service is `service` and the
/// account is the key the core chooses. The core never writes them to disk.
final class KeychainSecretStore {
    let service: String

    init(service: String) {
        self.service = service
    }

    // MARK: Keychain operations

    private func query(_ key: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: key,
        ]
    }

    /// The secret under `key`, or nil when there is none.
    func get(_ key: String) throws -> String? {
        var attributes = query(key)
        attributes[kSecReturnData as String] = true
        attributes[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        let status = SecItemCopyMatching(attributes as CFDictionary, &result)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess else { throw KeychainError(status: status) }
        guard let data = result as? Data, let value = String(data: data, encoding: .utf8) else {
            throw KeychainError(message: "The Keychain item is not valid text.")
        }
        return value
    }

    func set(_ key: String, _ secret: String) throws {
        let data = Data(secret.utf8)
        let status = SecItemUpdate(query(key) as CFDictionary, [kSecValueData as String: data] as CFDictionary)
        if status == errSecSuccess { return }
        guard status == errSecItemNotFound else { throw KeychainError(status: status) }
        var attributes = query(key)
        attributes[kSecValueData as String] = data
        let added = SecItemAdd(attributes as CFDictionary, nil)
        guard added == errSecSuccess else { throw KeychainError(status: added) }
    }

    /// Removes the secret; a missing one counts as removed.
    func delete(_ key: String) throws {
        let status = SecItemDelete(query(key) as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw KeychainError(status: status)
        }
    }

    // MARK: C table

    /// The callback table for `viewer_library_open`. The table holds one
    /// retained reference to `self` as `user_data`, released by `destroy` when
    /// the library handle is freed. The callbacks are C-convention functions
    /// that capture nothing.
    func makeTable() -> ViewerSecretStore {
        ViewerSecretStore(
            user_data: Unmanaged.passRetained(self).toOpaque(),
            get_secret: { userData, key, reply in
                KeychainSecretStore.run(userData, reply) { store in
                    guard let value = try store.get(String(cString: key!)) else {
                        return Int32(VIEWER_SECRET_NOT_FOUND)
                    }
                    return viewer_secret_reply_value(reply, value) == Int32(VIEWER_STATUS_OK.rawValue)
                        ? Int32(VIEWER_SECRET_OK) : Int32(VIEWER_SECRET_FAILED)
                }
            },
            set_secret: { userData, key, secret, reply in
                KeychainSecretStore.run(userData, reply) { store in
                    try store.set(String(cString: key!), String(cString: secret!))
                    return Int32(VIEWER_SECRET_OK)
                }
            },
            delete_secret: { userData, key, reply in
                KeychainSecretStore.run(userData, reply) { store in
                    try store.delete(String(cString: key!))
                    return Int32(VIEWER_SECRET_OK)
                }
            },
            destroy: { userData in
                if let userData { Unmanaged<KeychainSecretStore>.fromOpaque(userData).release() }
            }
        )
    }

    /// Runs one callback body, turning a throw into `VIEWER_SECRET_FAILED`
    /// with the reason for `viewer_last_error()`. Never put a secret in it.
    private static func run(
        _ userData: UnsafeMutableRawPointer?,
        _ reply: OpaquePointer?,
        _ body: (KeychainSecretStore) throws -> Int32
    ) -> Int32 {
        guard let userData else { return Int32(VIEWER_SECRET_FAILED) }
        let store = Unmanaged<KeychainSecretStore>.fromOpaque(userData).takeUnretainedValue()
        do {
            return try body(store)
        } catch {
            _ = viewer_secret_reply_error(reply, error.localizedDescription)
            return Int32(VIEWER_SECRET_FAILED)
        }
    }
}

struct KeychainError: Error, LocalizedError {
    let message: String

    init(message: String) { self.message = message }

    init(status: OSStatus) {
        let text = SecCopyErrorMessageString(status, nil) as String? ?? "status \(status)"
        self.message = "Cannot access the macOS Keychain: \(text)"
    }

    var errorDescription: String? { message }
}
