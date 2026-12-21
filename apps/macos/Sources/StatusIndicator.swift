import SwiftUI

/// The status dot of a camera in the sidebar (docs/ui-spec/window-and-navigation.md,
/// "Row indicators"). Colour is never the only signal: each dot has a label.
enum StatusIndicator: Equatable {
    case live, connecting, reconnecting, error, stopped, paused

    /// The dot for a stream state.
    init(_ state: PlaybackState) {
        switch state {
        case .live: self = .live
        case .connecting: self = .connecting
        case .reconnecting: self = .reconnecting
        case .error: self = .error
        case .stopped: self = .stopped
        case .pausedOutOfView: self = .paused
        }
    }

    /// The dot of `camera`. A camera whose tile shows `Invalid address` or
    /// `Password needed` is red whatever its stream does. While a view of the camera
    /// is open its tile is stopped by design, so the dot follows `viewState`.
    static func of(camera: Camera, tile: PlaybackState, viewState: PlaybackState?) -> StatusIndicator {
        if camera.invalidAddress || camera.needsCredentials { return .error }
        return StatusIndicator(viewState ?? tile)
    }

    var label: String {
        switch self {
        case .live: return "Live"
        case .connecting: return "Connecting"
        case .reconnecting: return "Reconnecting"
        case .error: return "Error"
        case .stopped: return "Stopped"
        case .paused: return "Paused"
        }
    }

    var color: Color {
        switch self {
        case .live: return .green
        case .connecting, .reconnecting: return .orange
        case .error: return .red
        case .stopped, .paused: return .gray
        }
    }
}
