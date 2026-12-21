import AppKit

/// Keeps the process alive until every recording is finalized: quitting while a file
/// is being written stops the recordings first (docs/ui-spec/tiles-and-states.md).
final class AppDelegate: NSObject, NSApplicationDelegate {
    /// Closes every stream, view and pan/tilt connection. Set by the window.
    nonisolated(unsafe) static var beforeTerminate: (@MainActor () -> Void)?

    func applicationWillTerminate(_ notification: Notification) {
        MainActor.assumeIsolated { Self.beforeTerminate?() }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard !RecordingRegistry.shared.isEmpty else { return .terminateNow }
        DispatchQueue.global(qos: .userInitiated).async {
            RecordingRegistry.shared.stopAll()
            DispatchQueue.main.async { NSApp.reply(toApplicationShouldTerminate: true) }
        }
        return .terminateLater
    }
}
