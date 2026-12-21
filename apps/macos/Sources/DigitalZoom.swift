import CoreGraphics
import Foundation

/// The zoom state of one surface (docs/ui-spec/ptz-and-digital-zoom.md, "Digital
/// zoom"): a factor and the centre of the visible part, in normalised
/// coordinates of the whole frame (0...1, y downwards). It is video only: it
/// never reaches the camera or the stream. Pure, so the rules can be tested.
struct ZoomState: Equatable {
    static let minimum = 1.0
    static let maximum = 8.0
    /// One step, and so one wheel notch.
    static let step = 1.25
    /// A factor below this snaps back to fit.
    static let snapBelow = 1.05

    private(set) var factor = 1.0
    private(set) var centerX = 0.5
    private(set) var centerY = 0.5

    static let fit = ZoomState()

    var isZoomed: Bool { factor > Self.minimum }

    init() {}

    /// A state with the rules applied (clamp, snap, centre clamp).
    init(factor: Double, centerX: Double = 0.5, centerY: Double = 0.5) {
        self.factor = factor
        self.centerX = centerX
        self.centerY = centerY
        normalize()
    }

    private mutating func normalize() {
        factor = min(max(factor, Self.minimum), Self.maximum)
        if factor < Self.snapBelow { factor = Self.minimum }
        if factor == Self.minimum {
            centerX = 0.5
            centerY = 0.5
        } else {
            let half = 1 / (2 * factor)
            centerX = min(max(centerX, half), 1 - half)
            centerY = min(max(centerY, half), 1 - half)
        }
    }

    /// Zooms by `ratio` around the picture point at `anchor` (0...1 inside the
    /// picture rectangle, nil for the centre of the visible part). The picture
    /// point under the anchor stays under it. At a limit nothing changes.
    func zoomed(by ratio: Double, around anchor: CGPoint? = nil) -> ZoomState {
        let target = min(max(factor * ratio, Self.minimum), Self.maximum)
        guard target != factor else { return self }
        let u = anchor.map { (min(max(Double($0.x), 0), 1), min(max(Double($0.y), 0), 1)) } ?? (0.5, 0.5)
        // The anchor in frame coordinates before the change.
        let px = centerX + (u.0 - 0.5) / factor
        let py = centerY + (u.1 - 0.5) / factor
        var next = self
        next.factor = target
        next.centerX = px - (px - centerX) * (factor / target)
        next.centerY = py - (py - centerY) * (factor / target)
        next.normalize()
        return next
    }

    func zoomedIn(around anchor: CGPoint? = nil) -> ZoomState { zoomed(by: Self.step, around: anchor) }
    func zoomedOut(around anchor: CGPoint? = nil) -> ZoomState { zoomed(by: 1 / Self.step, around: anchor) }

    /// Pans by a drag of `(dx, dy)` pixels over a picture that is `fit` pixels
    /// at 1x: the picture follows the pointer. Nothing to pan at 1x.
    func panned(dx: Double, dy: Double, fit: CGSize) -> ZoomState {
        guard isZoomed, fit.width > 0, fit.height > 0 else { return self }
        var next = self
        next.centerX -= dx / (Double(fit.width) * factor)
        next.centerY -= dy / (Double(fit.height) * factor)
        next.normalize()
        return next
    }

    /// The badge text: `1.3×` (1.25 rounds half up), `2×`, `2.5×`.
    var badge: String {
        let tenths = ((factor * 10) + 0.5 + 1e-9).rounded(.down)
        let whole = Int(tenths) / 10
        let fraction = Int(tenths) % 10
        return (fraction == 0 ? "\(whole)" : "\(whole).\(fraction)") + "×"
    }
}

/// Where the picture is inside a view: the aspect-fit rectangle.
enum PictureGeometry {
    static let defaultAspect = 16.0 / 9.0

    /// The largest rectangle of `aspect` (width / height) centred in `size`.
    static func fit(aspect: Double, in size: CGSize) -> CGRect {
        guard size.width > 0, size.height > 0 else { return .zero }
        let aspect = aspect.isFinite && aspect > 0 ? aspect : defaultAspect
        let width = min(size.width, size.height * aspect)
        let height = width / aspect
        return CGRect(x: (size.width - width) / 2, y: (size.height - height) / 2, width: width, height: height)
    }

    /// The position of a view point inside the picture rectangle, 0...1 on each
    /// axis, clamped (the nearest point of the rectangle over the letterbox bars).
    static func unit(of point: CGPoint, in picture: CGRect) -> CGPoint {
        guard picture.width > 0, picture.height > 0 else { return CGPoint(x: 0.5, y: 0.5) }
        return CGPoint(
            x: min(max((point.x - picture.minX) / picture.width, 0), 1),
            y: min(max((point.y - picture.minY) / picture.height, 0), 1))
    }

    /// The frame of the whole (zoomed) video, in the coordinates of the view with
    /// a top-left origin: the aspect-fit rectangle scaled by the factor, placed so
    /// the zoom centre sits at the centre of the picture rectangle. The display
    /// layer fills it, and the picture rectangle clips it.
    static func zoomedFrame(zoom: ZoomState, picture: CGRect) -> CGRect {
        let width = picture.width * zoom.factor
        let height = picture.height * zoom.factor
        return CGRect(
            x: picture.midX - zoom.centerX * width, y: picture.midY - zoom.centerY * height,
            width: width, height: height)
    }
}

/// Turns wheel input into zoom steps: one notch is one step, a discrete wheel
/// click or 40 points of smooth scrolling. The remainder below a notch carries
/// over, is dropped when the direction reverses, and after 500 ms of silence.
struct WheelNotches {
    static let pointsPerNotch = 40.0
    static let resetAfter: TimeInterval = 0.5

    private var remainder = 0.0
    private var lastInput: TimeInterval?

    /// Whole notches `delta` adds: positive zooms in (scrolling up), negative out.
    /// `precise` is smooth scrolling (points); otherwise each event is one click.
    mutating func add(delta: Double, precise: Bool, at time: TimeInterval) -> Int {
        guard delta != 0 else { return 0 }
        if let lastInput, time - lastInput > Self.resetAfter { remainder = 0 }
        lastInput = time
        guard precise else {
            remainder = 0
            return delta > 0 ? 1 : -1
        }
        if remainder != 0, (remainder > 0) != (delta > 0) { remainder = 0 }
        remainder += delta
        let notches = (remainder / Self.pointsPerNotch).rounded(.towardZero)
        remainder -= notches * Self.pointsPerNotch
        return Int(notches)
    }
}
