import CoreGraphics
import Foundation

/// The tile grid's layout (docs/ui-spec/window-and-navigation.md, "Layout").
struct GridLayout: Equatable {
    static let margin: CGFloat = 24
    static let gap: CGFloat = 18
    static let tilePadding: CGFloat = 12
    static let minTileWidth: CGFloat = 320
    static let minTileHeight: CGFloat = 180
    static let maxColumns = 4
    static let defaultRatio = 16.0 / 9.0

    let columns: Int
    /// The video width of a tile (the padding around it is not included).
    let tileWidth: CGFloat

    /// `content` is the content area's size, `ratio` the smallest aspect ratio of
    /// the cameras.
    static func compute(content: CGSize, count: Int, ratio: Double) -> GridLayout {
        let ratio = CGFloat(min(max(ratio, 0.0001), 10000))
        let width = max(1, content.width - 2 * margin)
        let height = max(1, content.height - 2 * margin)
        let items = max(count, 1)
        var best: (columns: Int, width: CGFloat)?
        for columns in 1...min(items, maxColumns) {
            let rows = (items + columns - 1) / columns
            let cellWidth = (width - CGFloat(columns - 1) * gap) / CGFloat(columns) - tilePadding
            let cellHeight = (height - CGFloat(rows - 1) * gap) / CGFloat(rows) - tilePadding
            let tileWidth = min(cellWidth, cellHeight * ratio)
            // The first wins a tie, so fewer columns.
            if tileWidth >= minTileWidth, tileWidth > (best?.width ?? 0) { best = (columns, tileWidth) }
        }
        if let best { return GridLayout(columns: best.columns, tileWidth: best.width) }
        // No candidate: as many columns as fit at the minimum width, scrolling vertically.
        let fit = Int(((width + gap) / (minTileWidth + tilePadding + gap)).rounded(.down))
        let columns = max(1, min(fit, maxColumns))
        let cellWidth = (width - CGFloat(columns - 1) * gap) / CGFloat(columns) - tilePadding
        return GridLayout(columns: columns, tileWidth: max(minTileWidth, cellWidth))
    }

    /// The smallest aspect ratio among the cameras, 16:9 when none is known.
    static func smallestRatio(of cameras: [Camera]) -> Double {
        cameras.map(\.tileRatio).min() ?? defaultRatio
    }

    /// A tile's height for its own aspect ratio, never below 180.
    static func tileHeight(width: CGFloat, ratio: Double) -> CGFloat {
        max(minTileHeight, width / CGFloat(min(max(ratio, 0.0001), 10000)))
    }

    /// The cameras in rows of `columns`, in library order.
    static func rows<T>(_ items: [T], columns: Int) -> [[T]] {
        let columns = max(columns, 1)
        return stride(from: 0, to: items.count, by: columns).map { Array(items[$0..<min($0 + columns, items.count)]) }
    }
}

/// Whether a tile counts as in view.
enum TileVisibility {
    /// `frame` is the tile's frame in the scroll view's coordinate space and
    /// `viewport` the scroll view's visible area. Any overlap counts.
    static func isVisible(frame: CGRect, in viewport: CGRect) -> Bool {
        frame.intersection(viewport).width > 0 && frame.intersection(viewport).height > 0
    }
}

extension Camera {
    /// The profile grid tiles play: the lowest resolution one whose size is
    /// known. Nil when no profile has a known size.
    var lowestResolutionProfile: CameraProfile? {
        profiles.filter { $0.width > 0 && $0.height > 0 }
            .min { $0.width * $0.height < $1.width * $1.height }
    }

    /// The aspect ratio of a tile: the lowest-resolution profile's, 16:9 when unknown.
    var tileRatio: Double {
        guard let profile = lowestResolutionProfile else { return GridLayout.defaultRatio }
        return Double(profile.width) / Double(profile.height)
    }

    /// The camera as a grid tile plays it: its lowest-resolution profile selected.
    var forTile: Camera {
        guard let token = lowestResolutionProfile?.token else { return self }
        return Camera(
            id: id, name: name, address: address, username: username, model: model, serial: serial,
            selectedProfile: token, profiles: profiles, needsCredentials: needsCredentials,
            invalidAddress: invalidAddress)
    }

    /// `Model • Profile` for the header: the selected profile's name, either part
    /// left out when empty.
    var subtitle: String {
        let profile = profiles.first { $0.token == selectedProfile }?.name ?? ""
        return [model, profile].filter { !$0.isEmpty }.joined(separator: " • ")
    }
}

extension Camera {
    /// Whether a tile's stream is the same for `other`: the address, user name and
    /// the lowest-resolution profile (docs/ui-spec/tiles-and-states.md, transitions).
    func sameStream(as other: Camera) -> Bool {
        address == other.address && username == other.username && invalidAddress == other.invalidAddress
            && needsCredentials == other.needsCredentials
            && lowestResolutionProfile?.token == other.lowestResolutionProfile?.token
            && lowestResolutionProfile?.width == other.lowestResolutionProfile?.width
            && lowestResolutionProfile?.height == other.lowestResolutionProfile?.height
    }
}
