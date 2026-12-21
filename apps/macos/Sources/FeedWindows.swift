import AppKit
import Combine
import SwiftUI

/// Opens the feed windows of `GridModel` as AppKit windows (docs/ui-spec/feed-window.md).
///
/// A feed window belongs to the main window (it closes with it, see `closeAll`) but is
/// a window of its own: not a child window, so it can sit behind the main window and
/// does not move with it. Title: the camera name; subtitle: `Model • Profile`. It sizes
/// its video area to the profile's aspect ratio, and closing it stops its stream, its
/// PTZ and (in the background) its recording.
@MainActor
final class FeedWindowPresenter: NSObject, FeedWindowPresenting, NSWindowDelegate {
    private weak var grid: GridModel?
    private var windows: [UUID: Entry] = [:]
    private var cascadePoint = NSPoint.zero

    /// What the app owns of one window.
    private struct Entry {
        let window: NSWindow
        let model: FeedWindowModel
        let titles: AnyCancellable
    }

    init(grid: GridModel) { self.grid = grid }

    func present(_ model: FeedWindowModel) {
        guard let grid else { return }
        let size = model.camera.feedWindowVideoArea
        let host = NSHostingController(
            rootView: FeedWindowView(model: model, chooseProfile: { [weak grid] camera, token in
                grid?.chooseProfile(camera: camera, token: token)
            }))
        let window = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        window.contentViewController = host
        window.setContentSize(size)
        window.contentMinSize = NSSize(width: 320, height: 180)
        window.isReleasedWhenClosed = false
        window.delegate = self
        window.collectionBehavior.formUnion([.fullScreenPrimary, .fullScreenAuxiliary])
        update(window, from: model)
        // The title follows saved changes to the camera. `$camera` fires before the
        // value is set, so read it a turn later.
        let titles = model.$camera.dropFirst().receive(on: DispatchQueue.main).sink { [weak self, weak window, weak model] _ in
            guard let self, let window, let model else { return }
            MainActor.assumeIsolated { self.update(window, from: model) }
        }
        windows[model.viewID] = Entry(window: window, model: model, titles: titles)
        window.identifier = NSUserInterfaceItemIdentifier("feed-\(model.viewID.uuidString)")
        if cascadePoint == .zero { window.center() }
        cascadePoint = window.cascadeTopLeft(from: cascadePoint)
        window.makeKeyAndOrderFront(nil)
    }

    private func update(_ window: NSWindow, from model: FeedWindowModel) {
        window.title = model.title
        window.subtitle = model.subtitle
    }

    func dismiss(_ model: FeedWindowModel) {
        guard let entry = windows.removeValue(forKey: model.viewID) else { return }
        entry.window.delegate = nil
        entry.window.close()
    }

    // MARK: NSWindowDelegate

    func windowWillClose(_ notification: Notification) {
        guard let window = notification.object as? NSWindow,
            let entry = windows.values.first(where: { $0.window === window })
        else { return }
        windows[entry.model.viewID] = nil
        window.delegate = nil
        grid?.closeFeedWindow(entry.model)
    }

    /// A window that is not the active one receives no input: its toggle turns off.
    func windowDidResignKey(_ notification: Notification) {
        guard let window = notification.object as? NSWindow,
            let entry = windows.values.first(where: { $0.window === window })
        else { return }
        entry.model.input.setOn(false)
    }
}
