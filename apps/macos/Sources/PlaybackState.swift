import Foundation

/// What the core's stream session reports, in Swift terms.
enum StreamEvent: Equatable {
    case connecting(attempt: UInt32)
    case streaming
    case reconnecting(attempt: UInt32, delayMs: UInt64, message: String?)
    case error(message: String?)
    case stopped
}

/// The stream state of a viewing surface (docs/ui-spec/tiles-and-states.md,
/// "States"). The app has no tile grid yet, so "paused out of view" is absent.
enum PlaybackState: Equatable {
    case stopped
    case connecting
    case live
    case reconnecting(reason: String, delayMs: UInt64)
    case error(String)

    static let defaultReason = "The stream ended or could not be played."

    /// The status text over the video; nil while live.
    var statusText: String? {
        switch self {
        case .stopped: return "Stopped"
        case .connecting: return "Connecting to camera…"
        case .live: return nil
        case .reconnecting(let reason, let delayMs):
            // Whole seconds, at least 1.
            let seconds = max(1, Int((Double(delayMs) / 1000).rounded()))
            return "\(reason)\nReconnecting in \(seconds) s…"
        case .error(let message): return message
        }
    }

    /// Whether the user wants playback: the button shows Stop.
    var wantsPlayback: Bool {
        switch self {
        case .connecting, .live, .reconnecting: return true
        case .stopped, .error: return false
        }
    }

    /// Retry is offered while reconnecting or failed.
    var canRetry: Bool {
        switch self {
        case .reconnecting, .error: return true
        default: return false
        }
    }

    enum Event: Equatable {
        case play
        case stop
        case stream(StreamEvent)
        /// The first decoded picture of a connection reached the renderer.
        case firstPicture
        /// No decoder can play this stream; retrying cannot fix it.
        case decoderUnavailable(String)
    }

    func reduced(by event: Event) -> PlaybackState {
        switch event {
        case .play:
            // Also Retry while reconnecting: connecting at once.
            return .connecting
        case .stop:
            return .stopped
        case .firstPicture:
            return self == .connecting ? .live : self
        case .decoderUnavailable(let message):
            return wantsPlayback ? .error(message) : self
        case .stream(let stream):
            // Events of a session the user stopped, or that already failed for
            // good, do not change what is shown.
            guard wantsPlayback else { return self }
            switch stream {
            case .connecting: return .connecting
            case .streaming: return self == .live ? self : .connecting  // live at the first picture
            case .reconnecting(_, let delayMs, let message):
                let reason = (message?.isEmpty == false ? message : nil) ?? Self.defaultReason
                return .reconnecting(reason: reason, delayMs: delayMs)
            case .error(let message):
                return .error(message?.isEmpty == false ? message! : "The camera stream failed.")
            case .stopped: return self
            }
        }
    }
}
