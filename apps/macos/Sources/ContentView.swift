import SwiftUI

/// The main window: the loading page, the empty state, the camera grid or the
/// expanded view of one camera, with a collapsible sidebar next to the last two
/// (docs/ui-spec/window-and-navigation.md).
///
/// The sidebar is custom instead of `NavigationSplitView`: the spec fixes its
/// width at 240, hides it completely (no rail) and, below 640 points, floats it
/// over a content area that keeps the full window width. `NavigationSplitView`
/// has a user-resizable column and adapts on its own terms, so it cannot meet
/// those rules. The rows are a native sidebar-style `List`, the toggle a
/// toolbar button.
struct ContentView: View {
    @StateObject private var model = LibraryModel()
    @StateObject private var grid = GridModel()
    @StateObject private var sidebar = SidebarModel()
    @State private var adding = false

    /// `F9` is the key every platform gets for the sidebar.
    private static let f9 = KeyEquivalent(Character(UnicodeScalar(0xF70C)!))

    var body: some View {
        GeometryReader { proxy in
            ZStack(alignment: .leading) {
                HStack(spacing: 0) {
                    if sidebarShown && !sidebar.isNarrow {
                        sidebarView.frame(width: SidebarModel.width)
                        Divider()
                    }
                    page
                }
                if sidebarShown && sidebar.isNarrow {
                    // Clicking the content outside the overlay collapses it.
                    Color.clear
                        .contentShape(Rectangle())
                        .onTapGesture { sidebar.collapseOverlay() }
                    sidebarView
                        .frame(width: SidebarModel.width)
                        .background(.regularMaterial)
                        .shadow(radius: 8)
                        .transition(.move(edge: .leading))
                }
            }
            .onChange(of: proxy.size.width, initial: true) { _, width in sidebar.windowWidthChanged(width) }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .navigationTitle(title)
        .navigationSubtitle(subtitle)
        .toolbar {
            ToolbarItemGroup(placement: .navigation) {
                Button(sidebar.isExpanded ? "Hide Sidebar" : "Show Sidebar", systemImage: "sidebar.leading") {
                    toggleSidebar()
                }
                .help(sidebar.isExpanded ? "Hide Sidebar" : "Show Sidebar")
                .keyboardShortcut("s", modifiers: [.control, .command])
                .disabled(!sidebarAvailable)
                if expandedCamera != nil {
                    Button("Back to Grid", systemImage: "chevron.left") { grid.showGrid() }
                        .help("Back to Grid")
                }
                // Shown only when the library has cameras; the empty page has its own button.
                if !model.cameras.isEmpty {
                    Button("Add Camera", systemImage: "plus") { adding = true }
                        .disabled(model.phase != .loaded)
                }
            }
        }
        .background {
            // Shortcuts without a toolbar button: F9 and Esc.
            Group {
                Button("Toggle Sidebar", action: toggleSidebar)
                    .keyboardShortcut(Self.f9, modifiers: [])
                Button("Escape", action: escape)
                    .keyboardShortcut(.cancelAction)
            }
            .frame(width: 0, height: 0)
            .opacity(0)
            .accessibilityHidden(true)
        }
        .background(WindowVisibility(onChange: { grid.setWindowVisible($0) }, onClose: { grid.closeAll() }))
        .background(WindowActivity { grid.windowActiveChanged($0) })
        .sheet(isPresented: $adding) { AddCameraSheet(model: model) }
        .alert(
            "Stop recording?",
            isPresented: Binding(get: { grid.pendingLeave != nil }, set: { if !$0 { grid.pendingLeave = nil } }),
            presenting: grid.pendingLeave
        ) { pending in
            Button("Stop Recording and Leave", role: .destructive) {
                grid.pendingLeave = nil
                pending.proceed()
            }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("Leaving stops the recording and saves the file.")
        }
        .task {
            grid.makeConfig = { [model] camera in try await model.streamConfig(for: camera) }
            grid.openPtz = { [model] camera, profile, onEvent in
                try await model.openPtz(camera: camera, profile: profile, onEvent: onEvent)
            }
            await model.load()
        }
        .onChange(of: model.cameras, initial: true) { _, cameras in grid.sync(cameras: cameras) }
        .onChange(of: model.phase) { _, phase in
            // The Loading page shows with every stream and view closed.
            if phase != .loaded { grid.closeAll() }
        }
    }

    // MARK: Pages

    private var sidebarAvailable: Bool { model.phase == .loaded && !model.cameras.isEmpty }
    private var sidebarShown: Bool { sidebarAvailable && sidebar.isExpanded }
    private var expandedCamera: Camera? { sidebarAvailable ? grid.expandedCamera : nil }
    private var title: String { expandedCamera?.name ?? "ONVIF Viewer" }
    private var subtitle: String { expandedCamera?.subtitle ?? "" }

    private var sidebarView: some View {
        SidebarView(
            grid: grid, cameras: model.cameras,
            activateAll: {
                grid.showGrid()
                if grid.pendingLeave == nil { sidebar.activated() }
            },
            activate: { camera in
                grid.expand(camera.id)
                if grid.pendingLeave == nil { sidebar.activated() }
            })
    }

    @ViewBuilder
    private var page: some View {
        switch model.phase {
        case .loading:
            VStack(spacing: 12) {
                ProgressView()
                Text("Loading camera library…").foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .failed(let message):
            VStack(spacing: 12) {
                Text(message).foregroundStyle(.red).multilineTextAlignment(.center)
                Button("Retry") { Task { await model.load() } }
            }
            .padding()
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .loaded where model.cameras.isEmpty:
            ContentUnavailableView {
                Label("No Cameras", systemImage: "video.slash")
            } description: {
                Text("Add a camera to start viewing its video.")
            } actions: {
                Button("Add Camera") { adding = true }
                    .buttonStyle(.borderedProminent)
            }
        case .loaded:
            if let player = grid.expandedPlayer, let input = grid.expandedInput {
                ExpandedView(player: player, input: input).id(player.camera.id)
            } else {
                GridView(grid: grid)
            }
        }
    }

    // MARK: Actions

    /// F9 and the toggle do nothing on the Loading and Empty pages.
    private func toggleSidebar() {
        guard sidebarAvailable else { return }
        sidebar.toggle()
    }

    /// Esc acts on the first thing that applies: collapse an overlay sidebar, then
    /// leave the expanded view. Popovers and dialogs take Esc before it gets here.
    private func escape() {
        if sidebarAvailable && sidebar.collapseOverlay() { return }
        if grid.expandedCamera != nil { grid.showGrid() }
    }
}
