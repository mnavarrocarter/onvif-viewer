import XCTest
@testable import ONVIFViewer

/// Drives the wrappers against the real core and the real Keychain, using a
/// throwaway library directory and a throwaway Keychain service that each test
/// removes again.
final class CameraLibraryTests: XCTestCase {
    private var directory: URL!
    private var service: String!
    private var secrets: KeychainSecretStore!

    override func setUpWithError() throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("onvif-viewer-tests-\(UUID().uuidString)", isDirectory: true)
        service = "com.mnavarrocarter.onvif-viewer.tests.\(UUID().uuidString)"
        secrets = KeychainSecretStore(service: service)
    }

    override func tearDownWithError() throws {
        // Remove anything still in the throwaway Keychain service (also when the
        // library cannot be read), then the files.
        for account in (try? keychainAccounts()) ?? [] { try? secrets.delete(account) }
        try? FileManager.default.removeItem(at: directory)
    }

    func testAddListAndRemove() throws {
        let library = try CameraLibrary(directory: directory, secrets: secrets)
        XCTAssertEqual(try library.list(), [])

        let id = try library.add(NewCamera(name: " Porch ", address: " 192.168.1.10:8080 ", username: "admin", password: "s3cret-pass"))
        let cameras = try library.list()
        XCTAssertEqual(cameras.count, 1)
        XCTAssertEqual(cameras[0].id, id)
        XCTAssertEqual(cameras[0].name, "Porch")
        XCTAssertEqual(cameras[0].address, "192.168.1.10:8080")
        XCTAssertEqual(cameras[0].username, "admin")
        XCTAssertFalse(cameras[0].needsCredentials)
        XCTAssertFalse(cameras[0].invalidAddress)

        try library.remove(id: id)
        XCTAssertEqual(try library.list(), [])
        try library.remove(id: id) // removing a missing camera succeeds
    }

    func testEmptyNameBecomesCamera() throws {
        let library = try CameraLibrary(directory: directory, secrets: secrets)
        try library.add(NewCamera(name: "  ", address: "camera.local", username: "", password: ""))
        XCTAssertEqual(try library.list().first?.name, "Camera")
    }

    func testProbedModelSerialAndProfilesAreSaved() throws {
        let library = try CameraLibrary(directory: directory, secrets: secrets)
        let profiles = [
            CameraProfile(token: "main", name: "Main Stream", width: 1920, height: 1080, codec: "H264", audioCodec: "AAC"),
            CameraProfile(token: "sub", name: "Sub Stream", width: 640, height: 360, codec: "H265"),
        ]
        try library.add(NewCamera(
            name: "Porch", address: "camera.local", username: "", password: "",
            probed: ProbedCamera(model: "C100", serial: "SN1", selectedProfile: "main", profiles: profiles)))
        let camera = try XCTUnwrap(try library.list().first)
        XCTAssertEqual(camera.model, "C100")
        XCTAssertEqual(camera.serial, "SN1")
        XCTAssertEqual(camera.selectedProfile, "main")
        XCTAssertEqual(camera.profiles, profiles)
        XCTAssertEqual(camera.subtitle, "C100 • Main Stream")
        XCTAssertEqual(camera.lowestResolutionProfile?.token, "sub")
    }

    func testPasswordComesFromTheLastListNotAFreshKeychainRead() throws {
        let library = try CameraLibrary(directory: directory, secrets: secrets)
        let id = try library.add(NewCamera(name: "Door", address: "camera.local", username: "admin", password: "pw-cached"))
        _ = try library.list()
        // Without the cache this would list again and find the camera's password missing.
        for key in try keychainAccounts() { try secrets.delete(key) }
        XCTAssertEqual(try library.password(forCameraID: id), "pw-cached")
        try library.remove(id: id)
        XCTAssertThrowsError(try library.password(forCameraID: id))
    }

    func testPasswordIsInTheKeychainAndNotOnDisk() throws {
        let password = "pw-\(UUID().uuidString)"
        let library = try CameraLibrary(directory: directory, secrets: secrets)
        try library.add(NewCamera(name: "Door", address: "camera.local", username: "admin", password: password))

        // The Keychain holds exactly this password under the test service.
        let stored = try keychainPasswords()
        XCTAssertEqual(stored, [password])

        // No file of the library contains it.
        let files = try FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)
        XCTAssertFalse(files.isEmpty)
        for file in files {
            let bytes = try Data(contentsOf: file)
            XCTAssertNil(bytes.range(of: Data(password.utf8)), "\(file.lastPathComponent) contains the password")
        }

        // A new handle on the same directory still finds the camera, with its password present.
        let reopened = try CameraLibrary(directory: directory, secrets: secrets)
        XCTAssertEqual(try reopened.list().map(\.needsCredentials), [false])

        // Removing the camera removes the Keychain item.
        try reopened.remove(id: try reopened.list()[0].id)
        XCTAssertEqual(try keychainPasswords(), [])
    }

    func testMissingPasswordIsReported() throws {
        let library = try CameraLibrary(directory: directory, secrets: secrets)
        let id = try library.add(NewCamera(name: "Gate", address: "camera.local", username: "admin", password: "pw"))
        for key in try keychainAccounts() { try secrets.delete(key) }
        let cameras = try library.list()
        XCTAssertEqual(cameras.map(\.id), [id])
        XCTAssertTrue(cameras[0].needsCredentials)
        XCTAssertEqual(CameraTitle.title(for: cameras[0]), "Gate — Password needed")
    }

    func testCoreErrorsCarryTheMessage() throws {
        let library = try CameraLibrary(directory: directory, secrets: secrets)
        XCTAssertThrowsError(try library.add(NewCamera(name: "", address: "http://u:p@host", username: "", password: ""))) { error in
            let error = error as? ViewerError
            XCTAssertNotNil(error)
            XCTAssertNotEqual(error?.status, 0)
            XCTAssertTrue(error?.message.contains("credentials") ?? false, error?.message ?? "")
        }
        XCTAssertEqual(try library.list(), [])
    }

    func testKeychainStoreRoundTrip() throws {
        XCTAssertNil(try secrets.get("k"))
        try secrets.set("k", "one")
        try secrets.set("k", "two")
        XCTAssertEqual(try secrets.get("k"), "two")
        try secrets.delete("k")
        try secrets.delete("k")
        XCTAssertNil(try secrets.get("k"))
    }

    func testLibraryLocationOverrides() {
        XCTAssertEqual(LibraryLocation.service(environment: [:]), LibraryLocation.defaultService)
        XCTAssertEqual(LibraryLocation.service(environment: ["ONVIF_VIEWER_KEYCHAIN_SERVICE": "x"]), "x")
        XCTAssertEqual(LibraryLocation.directory(environment: ["ONVIF_VIEWER_LIBRARY_DIR": "/tmp/lib"]).path, "/tmp/lib")
        XCTAssertTrue(LibraryLocation.directory(environment: [:]).path.hasSuffix("ONVIF Viewer/library"))
    }

    func testAddCameraFormChecks() {
        var form = AddCameraForm()
        XCTAssertEqual(form.problem, AddCameraForm.addressRequired)
        form.address = "   "
        XCTAssertEqual(form.problem, AddCameraForm.addressRequired)
        form.address = "camera.local"
        XCTAssertNil(form.problem)
    }

    @MainActor
    func testModelLoadsAndAdds() async throws {
        let (directory, secrets) = (self.directory!, self.secrets!)
        let model = LibraryModel(open: { try CameraLibrary(directory: directory, secrets: secrets) })
        XCTAssertEqual(model.phase, .loading)
        await model.load()
        XCTAssertEqual(model.phase, .loaded)
        XCTAssertTrue(model.cameras.isEmpty)
        try await model.add(NewCamera(name: "Yard", address: "camera.local", username: "", password: ""))
        XCTAssertEqual(model.cameras.map(\.name), ["Yard"])
    }

    @MainActor
    func testModelReportsAFailedOpen() async {
        let model = LibraryModel(open: { throw ViewerError(status: 4, message: "keychain is locked") })
        await model.load()
        XCTAssertEqual(model.phase, .failed("keychain is locked"))
    }

    // MARK: Keychain helpers

    private func keychainAccounts() throws -> [String] {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service!,
            kSecReturnAttributes as String: true,
            kSecMatchLimit as String: kSecMatchLimitAll,
        ]
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecItemNotFound { return [] }
        XCTAssertEqual(status, errSecSuccess)
        return (result as? [[String: Any]] ?? []).compactMap { $0[kSecAttrAccount as String] as? String }
    }

    private func keychainPasswords() throws -> [String] {
        try keychainAccounts().compactMap { try secrets.get($0) }
    }
}
