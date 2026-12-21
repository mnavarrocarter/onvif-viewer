import CoreGraphics
import Foundation

/// The collapsible sidebar's state and rules (docs/ui-spec/window-and-navigation.md,
/// "Showing and hiding"). Pure logic, so it is tested without a window.
@MainActor
final class SidebarModel: ObservableObject {
    /// Expanded width, fixed.
    static let width: CGFloat = 240
    /// Below this window width the sidebar overlays the content instead of pushing it.
    static let narrowThreshold: CGFloat = 640
    static let preferenceKey = "sidebarExpanded"

    @Published private(set) var isExpanded: Bool
    @Published private(set) var windowWidth: CGFloat?

    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        // The first launch shows the sidebar expanded.
        isExpanded = defaults.object(forKey: Self.preferenceKey) as? Bool ?? true
    }

    /// The saved per-user choice. Auto-collapsing an overlay is never written to it.
    var savedPreference: Bool { defaults.object(forKey: Self.preferenceKey) as? Bool ?? true }

    /// Narrower than 640: the sidebar overlays the content.
    var isNarrow: Bool { (windowWidth ?? Self.narrowThreshold) < Self.narrowThreshold }

    /// Width taken from the content area: nothing in overlay mode or when collapsed.
    var pushedWidth: CGFloat { isExpanded && !isNarrow ? Self.width : 0 }

    /// The window's width changed. A window that starts narrower than 640 starts
    /// in overlay mode and collapsed, whatever the saved preference. Crossing the
    /// threshold later changes the mode but never whether the sidebar is expanded.
    func windowWidthChanged(_ width: CGFloat) {
        let first = windowWidth == nil
        windowWidth = width
        if first && isNarrow { isExpanded = false }
    }

    /// The toggle button, `F9` or the menu shortcut: remembered between launches.
    func toggle() {
        isExpanded.toggle()
        defaults.set(isExpanded, forKey: Self.preferenceKey)
    }

    /// A camera row or All Cameras was activated: an overlay collapses again.
    func activated() { collapseOverlay() }

    /// Clicking the content outside an overlay sidebar, or `Esc`. Returns whether
    /// it collapsed something. Not written to the saved preference.
    @discardableResult
    func collapseOverlay() -> Bool {
        guard isNarrow, isExpanded else { return false }
        isExpanded = false
        return true
    }
}
