import Foundation

/// The recording axis of a surface (docs/ui-spec/tiles-and-states.md, "Recording").
/// It is independent of the stream state: a recording goes on while the picture
/// stops, and ends only when the user stops it, it fails, or the surface closes.
enum RecordingPhase: Equatable {
    case idle
    /// The save dialog is open.
    case choosing
    /// The file exists; waiting for the recorder's first picture.
    case starting
    case recording
    /// Stopped; waiting for the file to be finalized.
    case saving

    enum Event: Equatable {
        case choose
        case chooseCancelled
        case destinationChosen
        case startFailed
        case firstData
        case stop
        case finalized
        /// The recorder failed. The dialog is the caller's business.
        case failed
        /// The session ended while recording.
        case ended
    }

    func reduced(by event: Event) -> RecordingPhase {
        switch (self, event) {
        case (.idle, .choose): return .choosing
        case (.choosing, .chooseCancelled): return .idle
        case (.choosing, .destinationChosen): return .starting
        case (.starting, .startFailed): return .idle
        case (.starting, .firstData): return .recording
        case (.recording, .firstData): return .recording
        case (.recording, .stop): return .saving
        case (.saving, .finalized): return .idle
        case (.starting, .failed), (.recording, .failed), (.starting, .ended), (.recording, .ended): return .idle
        // A failure that arrives while the file is being finalized is reported by the stop.
        default: return self
        }
    }

    /// The button's tooltip.
    var tooltip: String {
        switch self {
        case .idle, .choosing: return "Start Recording"
        case .starting: return "Starting Recording…"
        case .recording: return "Stop Recording"
        case .saving: return "Saving Recording…"
        }
    }

    /// The SF Symbol of the record button: a circle, or a stop square.
    var symbol: String {
        switch self {
        case .idle, .choosing, .starting: return "record.circle"
        case .recording, .saving: return "stop.circle.fill"
        }
    }

    /// Red in starting, recording and saving.
    var isTinted: Bool { self == .starting || self == .recording || self == .saving }

    /// The red dot beside the camera name and in the sidebar row.
    var showsMarker: Bool { isTinted }

    /// Whether leaving the expanded view must ask first.
    var needsLeaveConfirmation: Bool { self == .starting || self == .recording }

    /// Start needs a live picture and a free recorder; Stop is enabled while recording.
    func isEnabled(live: Bool) -> Bool {
        switch self {
        case .idle: return live
        case .recording: return true
        case .choosing, .starting, .saving: return false
        }
    }
}

/// The snapshot axis: one at a time, from the button to the file.
enum SnapshotPhase: Equatable {
    case idle
    /// The decoded frame is being turned into a JPEG.
    case encoding
    /// The save dialog is open.
    case choosing
    /// The file is being written.
    case saving

    var isBusy: Bool { self != .idle }

    /// Enabled only while live and with no snapshot in progress.
    func isEnabled(live: Bool) -> Bool { live && self == .idle }
}

/// What the core's recorder reports, in Swift terms (`ViewerRecordingStatus`, plus
/// the camera connection the recording runs on).
enum RecorderEvent: Equatable {
    /// The first picture was written.
    case firstData
    /// A change of codec parameters finished a file; recording goes on in the next.
    case fileFinished
    case failed(String)
    /// The session ended while recording; the file is complete.
    case ended

    static let defaultFailure = "The recording failed."

    /// Maps a recorder status. Waiting and idle say nothing new: the file is
    /// created before they are reported.
    init?(state: Int32, message: String?) {
        switch state {
        case Int32(VIEWER_RECORDING_STATE_RECORDING.rawValue): self = .firstData
        case Int32(VIEWER_RECORDING_STATE_FILE_FINISHED.rawValue): self = .fileFinished
        case Int32(VIEWER_RECORDING_STATE_STOPPED.rawValue): self = .ended
        case Int32(VIEWER_RECORDING_STATE_FAILED.rawValue):
            self = .failed(message?.isEmpty == false ? message! : Self.defaultFailure)
        default: return nil
        }
    }

    /// The camera connection of a recording failed for good (`error` stream state):
    /// no file can be written on it.
    static func connectionFailed(_ message: String?) -> RecorderEvent {
        .failed(message?.isEmpty == false ? message! : "The camera stream failed.")
    }

    /// The phase event this report causes, if any.
    var phaseEvent: RecordingPhase.Event? {
        switch self {
        case .firstData: return .firstData
        case .fileFinished: return nil
        case .failed: return .failed
        case .ended: return .ended
        }
    }
}
