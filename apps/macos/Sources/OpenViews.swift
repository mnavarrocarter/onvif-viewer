import CoreGraphics
import Foundation

/// A view of one camera other than its tile: the expanded view or a feed window
/// (docs/ui-spec/feed-window.md).
@MainActor
protocol CameraViewing: AnyObject {
    var viewID: UUID { get }
    var viewCameraID: UInt64 { get }
    var viewState: PlaybackState { get }
    /// Starting, recording or saving a recording.
    var viewIsRecording: Bool { get }
}

/// Which views of which cameras are open, in the order they opened. A camera's tile
/// steps aside while it has at least one (`open` says when it is the first, `close`
/// when it was the last), and the sidebar dot follows the first-opened one
/// (docs/ui-spec/window-and-navigation.md, "Row indicators"). Pure logic.
struct OpenViews: Equatable {
    private var entries: [(camera: UInt64, view: UUID)] = []

    static func == (lhs: OpenViews, rhs: OpenViews) -> Bool {
        lhs.entries.map(\.view) == rhs.entries.map(\.view) && lhs.entries.map(\.camera) == rhs.entries.map(\.camera)
    }

    /// Adds a view. True when it is the camera's first.
    @discardableResult
    mutating func open(camera: UInt64, view: UUID) -> Bool {
        guard !entries.contains(where: { $0.view == view }) else { return false }
        let first = count(camera: camera) == 0
        entries.append((camera, view))
        return first
    }

    /// Removes a view. Returns its camera and whether it was that camera's last, or
    /// nil when the view was not open.
    @discardableResult
    mutating func close(view: UUID) -> (camera: UInt64, last: Bool)? {
        guard let index = entries.firstIndex(where: { $0.view == view }) else { return nil }
        let camera = entries.remove(at: index).camera
        return (camera, count(camera: camera) == 0)
    }

    func count(camera: UInt64) -> Int { entries.filter { $0.camera == camera }.count }

    func isOpen(camera: UInt64) -> Bool { count(camera: camera) > 0 }

    /// The camera's first-opened view that is still open.
    func first(camera: UInt64) -> UUID? { entries.first { $0.camera == camera }?.view }

    func views(of camera: UInt64) -> [UUID] { entries.filter { $0.camera == camera }.map(\.view) }
}

/// The default size of a new feed window (docs/ui-spec/feed-window.md, "Size").
enum FeedWindowSize {
    static let box = CGSize(width: 900, height: 560)
    static let unknown = CGSize(width: 896, height: 504)

    /// The video area for a profile of `width` × `height`, within the 900 × 560 box.
    static func videoArea(width: Int, height: Int) -> CGSize {
        guard width > 0, height > 0 else { return unknown }
        let divisor = gcd(width, height)
        let rw = width / divisor
        let rh = height / divisor
        let boxW = Int(box.width)
        let boxH = Int(box.height)
        let scale = min(boxW / rw, boxH / rh)
        if scale > 0 { return CGSize(width: rw * scale, height: rh * scale) }
        // The reduced ratio does not fit as whole multiples: fit the box.
        if width * boxH >= height * boxW {
            return CGSize(width: boxW, height: max(1, Int((Double(height * boxW) / Double(width)).rounded())))
        }
        return CGSize(width: max(1, Int((Double(width * boxH) / Double(height)).rounded())), height: boxH)
    }

    private static func gcd(_ a: Int, _ b: Int) -> Int { b == 0 ? a : gcd(b, a % b) }
}

extension Camera {
    /// The profile a view of the camera connects to: the selected one, or the first
    /// the camera offers when none is selected or the selection is gone (what the
    /// stream resolver falls back to).
    var playingProfile: CameraProfile? {
        profiles.first { $0.token == selectedProfile } ?? profiles.first
    }

    /// The video area of a new feed window for the profile the camera plays.
    var feedWindowVideoArea: CGSize {
        FeedWindowSize.videoArea(width: playingProfile?.width ?? 0, height: playingProfile?.height ?? 0)
    }
}
