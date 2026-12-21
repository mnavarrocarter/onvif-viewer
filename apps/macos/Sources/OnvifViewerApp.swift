import SwiftUI

@main
struct OnvifViewerApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate

    init() {
        // `--check-core` proves the app is linked to the Rust core and exits;
        // CI runs it on the built app.
        if CommandLine.arguments.contains("--check-core") {
            print("viewer-ffi \(CoreInfo.version) abi \(CoreInfo.abiVersion) header \(CoreInfo.headerAbiVersion)")
            exit(CoreInfo.abiMatches ? 0 : 1)
        }
    }

    private static let isUnderTest = ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil

    var body: some Scene {
        Window("ONVIF Viewer", id: "main") {
            Group {
                if Self.isUnderTest {
                    // The unit tests host themselves in the app; keep the real library closed.
                    EmptyView()
                } else if CoreInfo.abiMatches {
                    ContentView()
                } else {
                    Text("The core library does not match this app (ABI \(CoreInfo.abiVersion), expected \(CoreInfo.headerAbiVersion)).")
                        .foregroundStyle(.red)
                        .padding()
                }
            }
            .frame(minWidth: 420, minHeight: 400)
        }
        .defaultSize(width: 900, height: 600)
    }
}
