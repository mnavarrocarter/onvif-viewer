import SwiftUI

/// One camera's tile: video letterboxed in a tile of the camera's aspect ratio,
/// status text, name and a control row (docs/ui-spec/tiles-and-states.md).
struct TileView: View {
    @ObservedObject var tile: TileModel
    @ObservedObject var player: PlayerModel
    @ObservedObject var input: SurfaceInput
    @ObservedObject var capture: SurfaceCapture
    let width: CGFloat
    let height: CGFloat
    let expand: () -> Void
    let chooseProfile: (String) -> Void
    let openInWindow: () -> Void
    @FocusState private var focus: SurfaceFocus?
    @State private var controlsHeight: CGFloat = 0
    @State private var profileOpen = false

    init(
        tile: TileModel, width: CGFloat, height: CGFloat, expand: @escaping () -> Void,
        chooseProfile: @escaping (String) -> Void, openInWindow: @escaping () -> Void
    ) {
        self.tile = tile
        self.player = tile.player
        self.input = tile.input
        self.capture = tile.player.capture
        self.width = width
        self.height = height
        self.expand = expand
        self.chooseProfile = chooseProfile
        self.openInWindow = openInWindow
    }

    var body: some View {
        ZStack {
            VideoArea(tile: tile, player: player, input: input, capture: capture, controlsHeight: controlsHeight, focus: $focus, expand: expand)
            ZoomBadge(input: input, renderer: player.renderer, declaredAspect: tile.camera.tileRatio)
            SurfaceToast(input: input)
            VStack {
                Spacer()
                controls
                    .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { controlsHeight = $0 }
            }
        }
        .surfaceKeys(input)
        // The toggle turns off when the focus leaves the tile's video and buttons.
        .onChange(of: focus) { _, focus in
            if focus == nil { input.setOn(false) }
        }
        .frame(width: width, height: height)
        .background(.black)
        .clipShape(RoundedRectangle(cornerRadius: 8))
        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(.separator))
    }

    private var controls: some View {
        HStack(spacing: 4) {
            if player.state.wantsPlayback {
                Button { tile.stop() } label: { Image(systemName: "stop.fill") }
                    .help("Stop")
                    .accessibilityLabel("Stop")
                    .disabled(tile.isCovered)
            } else {
                Button { tile.play() } label: { Image(systemName: "play.fill") }
                    .help("Play")
                    .accessibilityLabel("Play")
                    .disabled(tile.isCovered)
            }
            Spacer()
            PtzToggleButton(input: input) { focus = .video }
            CaptureControls(capture: capture)
            ProfileMenuButton(
                profiles: tile.camera.profiles, current: tile.camera.selectedProfile, tooltip: "Camera View Profile",
                heading: "Camera View Profile",
                explanation: "Opening the camera shows this profile. Grid tiles always play the lowest resolution.",
                openInWindow: openInWindow, select: chooseProfile, isOpen: $profileOpen)
            Button(action: expand) { Image(systemName: "arrow.up.left.and.arrow.down.right") }
                .help("Expand")
                .accessibilityLabel("Expand")
        }
        .buttonStyle(.borderless)
        .focused($focus, equals: .controls)
        .controlSize(.small)
        .foregroundStyle(.white)
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(.black.opacity(0.45))
    }
}

/// The video area of a tile. A click opens the expanded view; a press that moves
/// more than 4 points is a drag, not a click. It is a keyboard focus stop where
/// Return or Space does what a click does. While the tile's PTZ toggle is on a
/// click does nothing: the toggle is for digital zoom and pan there.
private struct VideoArea: View {
    @ObservedObject var tile: TileModel
    @ObservedObject var player: PlayerModel
    @ObservedObject var input: SurfaceInput
    @ObservedObject var capture: SurfaceCapture
    let controlsHeight: CGFloat
    var focus: FocusState<SurfaceFocus?>.Binding
    let expand: () -> Void

    var body: some View {
        ZStack {
            VideoSurface(
                renderer: player.renderer, zoom: input.zoom, declaredAspect: tile.camera.tileRatio, input: input,
                controlsHeight: controlsHeight)
            StatusOverlay(state: player.state)
        }
        .overlay(alignment: .topLeading) { CameraNameLabel(text: CameraTitle.title(for: tile.camera), recording: capture.isRecordingMarked) }
        .contentShape(Rectangle())
        .gesture(
            DragGesture(minimumDistance: 0).onEnded { drag in
                if !input.isOn, hypot(drag.translation.width, drag.translation.height) <= 4 { expand() }
            })
        .focusable()
        .focused(focus, equals: .video)
        .onKeyPress(keys: [.return, .space]) { _ in
            if input.isOn { return .ignored }
            expand()
            return .handled
        }
        .help(CameraTitle.help(for: tile.camera) ?? tile.camera.name)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(CameraTitle.title(for: tile.camera))
        .accessibilityValue(StatusIndicator(player.state).label)
        .accessibilityAddTraits(.isButton)
        .accessibilityAction { if !input.isOn { expand() } }
    }
}

/// The scrolling tile grid (docs/ui-spec/window-and-navigation.md, "Tile grid").
struct GridView: View {
    @ObservedObject var grid: GridModel

    private static let space = "tile-grid"

    var body: some View {
        GeometryReader { proxy in
            let cameras = grid.tiles.map(\.camera)
            let layout = GridLayout.compute(
                content: proxy.size, count: cameras.count, ratio: GridLayout.smallestRatio(of: cameras))
            let viewport = CGRect(origin: .zero, size: proxy.size)
            ScrollView {
                VStack(spacing: GridLayout.gap) {
                    ForEach(Array(GridLayout.rows(grid.tiles, columns: layout.columns).enumerated()), id: \.offset) { _, row in
                        HStack(spacing: GridLayout.gap) {
                            ForEach(row) { tile in
                                TileView(
                                    tile: tile, width: layout.tileWidth,
                                    height: GridLayout.tileHeight(width: layout.tileWidth, ratio: tile.camera.tileRatio),
                                    expand: { grid.expand(tile.id) },
                                    chooseProfile: { grid.chooseProfile(camera: tile.id, token: $0) },
                                    openInWindow: { grid.openFeedWindow(tile.id) })
                                    .padding(GridLayout.tilePadding / 2)
                                    .onGeometryChange(for: Bool.self) {
                                        TileVisibility.isVisible(frame: $0.frame(in: .named(Self.space)), in: viewport)
                                    } action: { tile.setInViewport($0) }
                            }
                        }
                    }
                }
                .padding(GridLayout.margin)
                .frame(maxWidth: .infinity)
            }
            .coordinateSpace(name: Self.space)
        }
    }
}
