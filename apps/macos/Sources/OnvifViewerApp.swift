import SwiftUI

@main
struct OnvifViewerApp: App {
    init() {
        // `--check-core` proves the app is linked to the Rust core and exits;
        // CI runs it on the built app.
        if CommandLine.arguments.contains("--check-core") {
            print("viewer-ffi \(CoreInfo.version) abi \(CoreInfo.abiVersion) header \(CoreInfo.headerAbiVersion)")
            exit(CoreInfo.abiMatches ? 0 : 1)
        }
    }

    var body: some Scene {
        Window("ONVIF Viewer", id: "main") {
            ContentView()
                .frame(minWidth: 640, minHeight: 400)
        }
        .defaultSize(width: 900, height: 600)
    }
}
