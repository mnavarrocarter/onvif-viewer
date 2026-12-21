import Foundation

/// File names suggested for snapshots and recordings. The wording matches the GTK
/// app (`<camera>-<kind>-<local date and time>.<extension>`), so the same camera
/// yields the same names on every frontend (docs/ui-spec/tiles-and-states.md).
enum CaptureNaming {
    /// The camera name made safe for a file name: letters, digits, `-` and `_` stay,
    /// anything else becomes `-`. An empty name is `camera`.
    static func stem(for cameraName: String) -> String {
        let stem = String(cameraName.map { $0.isLetter || $0.isNumber || $0 == "-" || $0 == "_" ? $0 : "-" })
        return stem.isEmpty ? "camera" : stem
    }

    /// `Front-door-snapshot-2026-12-21_13-04-05.123.jpg`, in the local time zone.
    static func filename(
        camera: String, kind: Kind, date: Date = Date(), timeZone: TimeZone = .current
    ) -> String {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = timeZone
        formatter.dateFormat = "yyyy-MM-dd_HH-mm-ss.SSS"
        return "\(stem(for: camera))-\(kind.label)-\(formatter.string(from: date)).\(kind.fileExtension)"
    }

    enum Kind {
        case snapshot, recording

        var label: String {
            switch self {
            case .snapshot: return "snapshot"
            case .recording: return "recording"
            }
        }

        var fileExtension: String {
            switch self {
            case .snapshot: return "jpg"
            case .recording: return "mkv"
            }
        }
    }
}
