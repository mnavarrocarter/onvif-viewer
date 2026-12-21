import Foundation

/// The pan/tilt link state of a surface and what it means for the PTZ toggle
/// (docs/ui-spec/ptz-and-digital-zoom.md, "Toggle states"). Digital zoom does not
/// depend on it: the toggle stays enabled everywhere but without a profile, and
/// only the arrow keys are withheld.
enum PtzLink: Equatable {
    case checking
    case couldNotStartCheck
    case supported
    case unsupported
    case reconnecting
    /// A move was refused, or the worker ended. Stays until the target changes.
    case failed
    case workerCouldNotStart
    case noProfile

    /// What the camera (or the worker) reported.
    enum Event: Equatable {
        case supported, unsupported, reconnecting, failed
    }

    var toggleEnabled: Bool { self != .noProfile }

    /// Arrow keys are captured only once pan/tilt is confirmed.
    var capturesArrows: Bool { self == .supported }

    var tooltip: String {
        switch self {
        case .checking: "Checking pan/tilt support…"
        case .couldNotStartCheck: "Could not check pan/tilt support"
        case .supported: "Enable arrow-key pan and tilt"
        case .unsupported: "Digital zoom (pan and tilt are not supported for this profile)"
        case .reconnecting: "Lost the connection to the camera; reconnecting pan and tilt…"
        case .failed: "Pan and tilt are unavailable after an error"
        case .workerCouldNotStart: "Could not start the pan/tilt worker"
        case .noProfile: "Pan and tilt are not available for this camera"
        }
    }

    /// The next state for an event of the worker. A failed link stays failed
    /// (the worker ended); a profile-less one hears nothing.
    func reduced(by event: Event) -> PtzLink {
        switch self {
        case .failed, .noProfile, .workerCouldNotStart, .couldNotStartCheck: return self
        default: break
        }
        switch event {
        case .supported: return .supported
        case .unsupported: return .unsupported
        case .failed: return .failed
        // Only a link that had answered "supported" is lost; while still
        // checking, the check goes on and the link stays in that state.
        case .reconnecting: return self == .supported ? .reconnecting : self
        }
    }
}

/// An arrow key and the order the core's `VIEWER_PTZ_ARROW_*` values use.
enum PtzArrow: Int32, CaseIterable {
    case left = 0, right = 1, up = 2, down = 3
}

/// What a key does on a surface whose PTZ toggle is on
/// (docs/ui-spec/ptz-and-digital-zoom.md, "Keyboard capture").
enum SurfaceKeyAction: Equatable {
    case arrow(PtzArrow)
    case zoomIn, zoomOut, resetZoom
    /// Not a key of the surface: it keeps its normal meaning.
    case passThrough

    /// What a pressed key is, for `SurfaceKeyAction.map`.
    enum Input: Equatable {
        case arrow(PtzArrow)
        /// The characters the layout produced (not the physical key).
        case text(String)
        case other
    }

    struct Modifiers: OptionSet {
        let rawValue: Int
        static let command = Modifiers(rawValue: 1)
        static let option = Modifiers(rawValue: 2)
        static let control = Modifiers(rawValue: 4)
        static let shift = Modifiers(rawValue: 8)
    }

    /// Modified keys (Cmd, Option, Control) pass through so shortcuts are never
    /// stolen; Shift is how `+` is typed on most layouts.
    static func map(_ input: Input, modifiers: Modifiers) -> SurfaceKeyAction {
        guard modifiers.isDisjoint(with: [.command, .option, .control]) else { return .passThrough }
        switch input {
        case .arrow(let arrow): return .arrow(arrow)
        case .text(let text):
            switch text {
            case "+", "=": return .zoomIn
            case "-": return .zoomOut
            case "0": return .resetZoom
            default: return .passThrough
            }
        case .other: return .passThrough
        }
    }
}
