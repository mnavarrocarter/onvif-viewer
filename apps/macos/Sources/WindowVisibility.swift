import AppKit
import SwiftUI

/// Reports whether the window is on screen: not minimized and not fully
/// covered or hidden. Tiles count a hidden window as out of view.
struct WindowVisibility: NSViewRepresentable {
    let onChange: (Bool) -> Void

    func makeNSView(context: Context) -> Observer {
        let view = Observer()
        view.onChange = onChange
        return view
    }

    func updateNSView(_ view: Observer, context: Context) { view.onChange = onChange }

    final class Observer: NSView {
        var onChange: ((Bool) -> Void)?
        private var tokens: [NSObjectProtocol] = []

        override func viewDidMoveToWindow() {
            tokens.forEach(NotificationCenter.default.removeObserver)
            tokens = []
            guard let window else { return }
            let names: [Notification.Name] = [
                NSWindow.didChangeOcclusionStateNotification, NSWindow.didMiniaturizeNotification,
                NSWindow.didDeminiaturizeNotification,
            ]
            tokens = names.map { name in
                NotificationCenter.default.addObserver(forName: name, object: window, queue: .main) { [weak self] _ in
                    self?.report()
                }
            }
            report()
        }

        deinit { tokens.forEach(NotificationCenter.default.removeObserver) }

        private func report() {
            guard let window else { return }
            onChange?(window.occlusionState.contains(.visible) && !window.isMiniaturized)
        }
    }
}
