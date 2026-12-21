import AppKit
import SwiftUI

/// Reports whether the window is on screen: not minimized and not fully
/// covered or hidden. Tiles count a hidden window as out of view.
struct WindowVisibility: NSViewRepresentable {
    let onChange: (Bool) -> Void
    var onClose: () -> Void = {}

    func makeNSView(context: Context) -> Observer {
        let view = Observer()
        view.onChange = onChange
        view.onClose = onClose
        return view
    }

    func updateNSView(_ view: Observer, context: Context) {
        view.onChange = onChange
        view.onClose = onClose
    }

    final class Observer: NSView {
        var onChange: ((Bool) -> Void)?
        var onClose: (() -> Void)?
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
            tokens.append(NotificationCenter.default.addObserver(
                forName: NSWindow.willCloseNotification, object: window, queue: .main) { [weak self] _ in
                    self?.onClose?()
                })
            report()
        }

        deinit { tokens.forEach(NotificationCenter.default.removeObserver) }

        private func report() {
            guard let window else { return }
            onChange?(window.occlusionState.contains(.visible) && !window.isMiniaturized)
        }
    }
}
