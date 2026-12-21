import SwiftUI

/// The main window: the loading page, the empty state or the camera list.
struct ContentView: View {
    @StateObject private var model = LibraryModel()
    @State private var adding = false
    @State private var playing: Camera?

    var body: some View {
        content
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .toolbar {
                // Shown only when the library has cameras; the empty page has
                // its own button.
                ToolbarItem(placement: .primaryAction) {
                    if !model.cameras.isEmpty && playing == nil {
                        Button("Add Camera", systemImage: "plus") { adding = true }
                            .disabled(model.phase != .loaded)
                    }
                }
            }
            .sheet(isPresented: $adding) { AddCameraSheet(model: model) }
            .task { await model.load() }
    }

    @ViewBuilder
    private var content: some View {
        switch model.phase {
        case .loading:
            VStack(spacing: 12) {
                ProgressView()
                Text("Loading camera library…").foregroundStyle(.secondary)
            }
        case .failed(let message):
            VStack(spacing: 12) {
                Text(message).foregroundStyle(.red).multilineTextAlignment(.center)
                Button("Retry") { Task { await model.load() } }
            }
            .padding()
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
            if let camera = playing {
                PlayerView(
                    model: PlayerModel(camera: camera) { try await model.streamConfig(for: camera) },
                    onClose: { playing = nil })
                    .id(camera.id)
            } else {
                CameraListView(cameras: model.cameras) { playing = $0 }
            }
        }
    }
}
