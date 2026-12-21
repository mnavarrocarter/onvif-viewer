import AppKit
import SwiftUI

/// The main window's OS full screen (docs/ui-spec/window-and-navigation.md, "Expanded
/// view"). It follows the window, so the green button and the View menu count too.
@MainActor
final class FullScreenModel: ObservableObject {
    @Published private(set) var isFullScreen = false
    /// Whether the expanded view was showing when full screen began: leaving the
    /// expanded view then also leaves full screen.
    private(set) var enteredOnExpanded = false
    /// Whether the expanded view is showing. Set by the window.
    var isExpanded: () -> Bool = { false }

    weak var window: NSWindow? {
        didSet {
            guard window !== oldValue else { return }
            observers.forEach(NotificationCenter.default.removeObserver)
            observers = []
            guard let window else { return }
            isFullScreen = window.styleMask.contains(.fullScreen)
            observers.append(NotificationCenter.default.addObserver(
                forName: NSWindow.didEnterFullScreenNotification, object: window, queue: .main) { [weak self] _ in
                    MainActor.assumeIsolated { self?.changed(true) }
                })
            observers.append(NotificationCenter.default.addObserver(
                forName: NSWindow.didExitFullScreenNotification, object: window, queue: .main) { [weak self] _ in
                    MainActor.assumeIsolated { self?.changed(false) }
                })
        }
    }

    private var observers: [NSObjectProtocol] = []

    deinit { observers.forEach(NotificationCenter.default.removeObserver) }

    private func changed(_ full: Bool) {
        isFullScreen = full
        enteredOnExpanded = full && isExpanded()
    }

    func toggle() { window?.toggleFullScreen(nil) }

    /// Esc, or leaving the expanded view by any means.
    func exit() {
        guard isFullScreen else { return }
        window?.toggleFullScreen(nil)
    }

    /// The expanded view was left: full screen entered from it ends too.
    func expandedViewLeft() {
        if enteredOnExpanded { exit() }
        enteredOnExpanded = false
    }
}

/// Hides the expanded view's toolbar in full screen after 3 seconds without pointer
/// movement or key input; any of them shows it again. A popover held open keeps it.
@MainActor
final class ToolbarAutoHide: ObservableObject {
    nonisolated static let delay: Duration = .seconds(3)

    @Published private(set) var visible = true
    private let delay: Duration
    private var task: Task<Void, Never>?

    /// Only full screen hides the toolbar.
    var enabled = false {
        didSet {
            guard enabled != oldValue else { return }
            activity()
        }
    }

    /// A popover of the toolbar is open: the toolbar stays.
    var held = false {
        didSet {
            guard held != oldValue else { return }
            // Opening a popover cancels a countdown already running.
            if held { task?.cancel(); task = nil; visible = true } else { activity() }
        }
    }

    init(delay: Duration = ToolbarAutoHide.delay) { self.delay = delay }

    /// Pointer movement or a key: show the toolbar and start the countdown again.
    func activity() {
        task?.cancel()
        task = nil
        visible = true
        guard enabled, !held else { return }
        task = Task { [weak self, delay] in
            try? await Task.sleep(for: delay)
            guard !Task.isCancelled, let self, !self.held else { return }
            self.visible = false
        }
    }
}

/// Reports pointer movement and key input in the window.
struct ActivityMonitor: NSViewRepresentable {
    let onActivity: @MainActor () -> Void

    func makeNSView(context: Context) -> Monitor { Monitor() }
    func updateNSView(_ view: Monitor, context: Context) { view.onActivity = onActivity }

    final class Monitor: NSView {
        var onActivity: (@MainActor () -> Void)?
        private var monitor: Any?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            if let monitor { NSEvent.removeMonitor(monitor) }
            monitor = nil
            guard let window else { return }
            window.acceptsMouseMovedEvents = true
            monitor = NSEvent.addLocalMonitorForEvents(
                matching: [.mouseMoved, .keyDown, .leftMouseDown, .scrollWheel]
            ) { [weak self] event in
                if event.window === window { MainActor.assumeIsolated { self?.onActivity?() } }
                return event
            }
        }

        deinit { if let monitor { NSEvent.removeMonitor(monitor) } }
    }
}

/// Hands the hosting window to `onWindow`.
struct WindowReader: NSViewRepresentable {
    let onWindow: (NSWindow?) -> Void

    func makeNSView(context: Context) -> Reader { Reader() }
    func updateNSView(_ view: Reader, context: Context) { view.onWindow = onWindow }

    final class Reader: NSView {
        var onWindow: ((NSWindow?) -> Void)?
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            let window = window
            DispatchQueue.main.async { [weak self] in self?.onWindow?(window) }
        }
    }
}
