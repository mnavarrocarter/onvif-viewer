import SwiftUI

/// Where the keyboard focus is inside a surface. Focus that leaves both (a popover,
/// the sidebar, a text field) turns the PTZ toggle off.
enum SurfaceFocus: Hashable {
    case video
    case controls
}

/// The PTZ toggle button of a surface. Its tooltip says what the pan/tilt link
/// allows; the toggle itself stays usable for digital zoom.
struct PtzToggleButton: View {
    @ObservedObject var input: SurfaceInput
    /// Called after the toggle turned on, to give the surface the keyboard focus.
    var activated: () -> Void = {}

    var body: some View {
        Button {
            input.toggle()
            if input.isOn { activated() }
        } label: {
            Image(systemName: "arrow.up.and.down.and.arrow.left.and.right")
                .padding(3)
                .background(input.isOn ? Color.accentColor : .clear, in: RoundedRectangle(cornerRadius: 4))
        }
        .help(input.link.tooltip)
        .accessibilityLabel("Pan, tilt and zoom")
        .accessibilityValue(input.isOn ? "On" : "Off")
        .accessibilityHint(input.link.tooltip)
        .accessibilityAddTraits(.isToggle)
        .disabled(!input.link.toggleEnabled)
    }
}

/// The zoom indicator: shown over the picture's top right corner while zoomed,
/// also with the toggle off, so a zoomed picture always has a way back.
struct ZoomBadge: View {
    @ObservedObject var input: SurfaceInput
    let renderer: VideoRenderer
    var declaredAspect: Double

    var body: some View {
        if input.zoom.isZoomed {
            GeometryReader { proxy in
                let picture = PictureGeometry.fit(aspect: renderer.pictureAspect ?? declaredAspect, in: proxy.size)
                Button { input.resetZoom() } label: {
                    Text(input.zoom.badge)
                        .font(.caption.monospacedDigit().weight(.semibold))
                        .foregroundStyle(.white)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(.black.opacity(0.6), in: Capsule())
                }
                .buttonStyle(.plain)
                .help("Reset Zoom")
                .accessibilityLabel("Reset Zoom")
                .position(x: picture.maxX - 8 - 22, y: picture.minY + 8 + 11)
            }
        }
    }
}

extension View {
    /// Captures the keys of the surface while its PTZ toggle is on
    /// (docs/ui-spec/ptz-and-digital-zoom.md, "Keyboard capture"). Keys the surface
    /// does not take keep their meaning.
    func surfaceKeys(_ input: SurfaceInput) -> some View {
        onKeyPress(phases: [.down, .repeat, .up]) { press in
            let key: SurfaceKeyAction.Input
            switch press.key {
            case .leftArrow: key = .arrow(.left)
            case .rightArrow: key = .arrow(.right)
            case .upArrow: key = .arrow(.up)
            case .downArrow: key = .arrow(.down)
            default: key = press.characters.isEmpty ? .other : .text(press.characters)
            }
            var modifiers = SurfaceKeyAction.Modifiers()
            if press.modifiers.contains(.command) { modifiers.insert(.command) }
            if press.modifiers.contains(.option) { modifiers.insert(.option) }
            if press.modifiers.contains(.control) { modifiers.insert(.control) }
            if press.modifiers.contains(.shift) { modifiers.insert(.shift) }
            let phase: SurfaceInput.Phase = switch press.phase {
            case .up: .up
            case .repeat: .repeat
            default: .down
            }
            return input.key(.map(key, modifiers: modifiers), phase: phase) ? .handled : .ignored
        }
    }
}

/// A transient message over a tile (a pan/tilt problem), dismissed after a few seconds.
struct SurfaceToast: View {
    @ObservedObject var input: SurfaceInput

    var body: some View {
        VStack {
            if let notice = input.notice {
                Text(notice.text)
                    .font(.caption)
                    .multilineTextAlignment(.center)
                    .foregroundStyle(.white)
                    .padding(8)
                    .background(.black.opacity(0.75), in: RoundedRectangle(cornerRadius: 6))
                    .padding(.top, 34)
                    .padding(.horizontal, 8)
                    .task(id: notice.id) {
                        try? await Task.sleep(for: .seconds(5))
                        input.dismissNotice(notice.id)
                    }
                    .accessibilityAddTraits(.updatesFrequently)
            }
            Spacer()
        }
        .allowsHitTesting(false)
    }
}

/// Reports whether the window is the active (key) one. A surface's toggle turns
/// off when it is not.
struct WindowActivity: NSViewRepresentable {
    let onChange: (Bool) -> Void

    func makeNSView(context: Context) -> Observer { Observer() }

    func updateNSView(_ view: Observer, context: Context) { view.onChange = onChange }

    final class Observer: NSView {
        var onChange: ((Bool) -> Void)?
        private var tokens: [NSObjectProtocol] = []

        override func viewDidMoveToWindow() {
            tokens.forEach(NotificationCenter.default.removeObserver)
            tokens = []
            guard let window else { return }
            for (name, active) in [(NSWindow.didBecomeKeyNotification, true), (NSWindow.didResignKeyNotification, false)] {
                tokens.append(NotificationCenter.default.addObserver(forName: name, object: window, queue: .main) { [weak self] _ in
                    self?.onChange?(active)
                })
            }
        }

        deinit { tokens.forEach(NotificationCenter.default.removeObserver) }
    }
}
