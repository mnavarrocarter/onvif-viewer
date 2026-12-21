import SwiftUI

/// The camera view shared by the expanded view and the feed window
/// (docs/ui-spec/feed-window.md): video with the selected profile, the status
/// overlay with Retry, the camera name, the zoom badge and the toolbar with the PTZ
/// toggle, snapshot, record and profile menu. `trailing` adds the controls only the
/// expanded view has. There is no Play or Stop button: leaving or closing stops it.
///
/// The app has no audio yet (see the README), so the toolbar has no Mute or Volume.
struct CameraView<Trailing: View>: View {
    @ObservedObject var player: PlayerModel
    @ObservedObject var input: SurfaceInput
    @ObservedObject var capture: SurfaceCapture
    /// Chooses a profile: saved as the camera's selected profile.
    let chooseProfile: (String) -> Void
    /// The toolbar hides itself (full screen).
    var toolbarHidden = false
    /// A popover of the toolbar is open: the toolbar must stay.
    @Binding var profileOpen: Bool
    let trailing: Trailing
    @FocusState private var focus: SurfaceFocus?
    @State private var controlsHeight: CGFloat = 0

    init(
        player: PlayerModel, input: SurfaceInput, chooseProfile: @escaping (String) -> Void,
        toolbarHidden: Bool = false, profileOpen: Binding<Bool>, @ViewBuilder trailing: () -> Trailing
    ) {
        self.player = player
        self.input = input
        self.capture = player.capture
        self.chooseProfile = chooseProfile
        self.toolbarHidden = toolbarHidden
        self._profileOpen = profileOpen
        self.trailing = trailing()
    }

    var body: some View {
        ZStack {
            VideoSurface(
                renderer: player.renderer, zoom: input.zoom, declaredAspect: player.camera.viewRatio, input: input,
                controlsHeight: toolbarHidden ? 0 : controlsHeight)
                .focusable()
                .focused($focus, equals: .video)
            StatusOverlay(state: player.state) { player.play() }
            ZoomBadge(input: input, renderer: player.renderer, declaredAspect: player.camera.viewRatio)
            // Hidden, not removed: a focused button keeps the focus (and the PTZ toggle stays on).
            VStack {
                Spacer()
                toolbar
                    .opacity(toolbarHidden ? 0 : 1)
                    .allowsHitTesting(!toolbarHidden)
            }
        }
        .background(.black)
        .overlay(alignment: .topLeading) {
            CameraNameLabel(text: CameraTitle.title(for: player.camera), recording: capture.isRecordingMarked)
        }
        .surfaceKeys(input)
        .onChange(of: focus) { _, focus in
            // The error dialog takes the focus; pan/tilt problems never turn the toggle off.
            if focus == nil, input.notice == nil { input.setOn(false) }
        }
        .alert(
            input.notice?.title ?? "", isPresented: Binding(get: { input.notice != nil }, set: { if !$0 { input.dismissNotice(input.notice?.id ?? 0) } })
        ) {
            Button("Close") {}
        } message: {
            Text(input.notice?.text ?? "")
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(player.camera.name)
    }

    private var toolbar: some View {
        HStack {
            Spacer()
            PtzToggleButton(input: input) { focus = .video }
            CaptureControls(capture: capture)
            ProfileMenuButton(
                profiles: player.camera.profiles, current: player.camera.playingProfile?.token,
                tooltip: "Select Profile", select: chooseProfile, isOpen: $profileOpen)
            trailing
        }
        .buttonStyle(.borderless)
        .focused($focus, equals: .controls)
        .foregroundStyle(.white)
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(.black.opacity(0.45))
        .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { controlsHeight = $0 }
    }
}

/// The expanded view: one camera filling the content area, letterboxed. It
/// connects as soon as it opens; leaving it stops its stream. It has its own PTZ
/// toggle and zoom, and adds Full Screen and Open in New Window to the toolbar.
struct ExpandedView: View {
    @ObservedObject var player: PlayerModel
    @ObservedObject var input: SurfaceInput
    @ObservedObject var fullScreen: FullScreenModel
    @ObservedObject var autoHide: ToolbarAutoHide
    let chooseProfile: (String) -> Void
    let openInNewWindow: () -> Void
    @State private var profileOpen = false

    var body: some View {
        CameraView(
            player: player, input: input, chooseProfile: chooseProfile,
            toolbarHidden: fullScreen.isFullScreen && !autoHide.visible, profileOpen: $profileOpen
        ) {
            Button { fullScreen.toggle() } label: {
                Image(systemName: fullScreen.isFullScreen
                    ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right")
            }
            .help(fullScreen.isFullScreen ? "Exit Full Screen" : "Full Screen")
            .accessibilityLabel(fullScreen.isFullScreen ? "Exit Full Screen" : "Full Screen")
            Button(action: openInNewWindow) { Image(systemName: "macwindow.badge.plus") }
                .help("Open in New Window")
                .accessibilityLabel("Open in New Window")
        }
        .background(ActivityMonitor { autoHide.activity() })
        .onChange(of: profileOpen) { _, open in autoHide.held = open }
    }
}

/// The content of a feed window.
struct FeedWindowView: View {
    @ObservedObject var model: FeedWindowModel
    let chooseProfile: (UInt64, String) -> Void
    @State private var profileOpen = false

    var body: some View {
        CameraView(
            player: model.player, input: model.input,
            chooseProfile: { chooseProfile(model.camera.id, $0) }, profileOpen: $profileOpen
        ) {}
    }
}
