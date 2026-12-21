import AVFoundation
import AppKit
import SwiftUI

/// Hosts the renderer's display layer.
struct VideoSurface: NSViewRepresentable {
    let renderer: VideoRenderer

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        view.wantsLayer = true
        view.layer = renderer.layer
        return view
    }

    func updateNSView(_ view: NSView, context: Context) {}
}

/// A camera's live video with its name and status (docs/ui-spec/tiles-and-states.md).
struct PlayerView: View {
    @StateObject private var model: PlayerModel
    let onClose: () -> Void

    init(model: @autoclosure @escaping () -> PlayerModel, onClose: @escaping () -> Void) {
        _model = StateObject(wrappedValue: model())
        self.onClose = onClose
    }

    var body: some View {
        ZStack {
            VideoSurface(renderer: model.renderer)
            if let text = model.state.statusText {
                VStack(spacing: 10) {
                    Text(text)
                        .multilineTextAlignment(.center)
                        .foregroundStyle(.white)
                        .shadow(radius: 2)
                    if model.state.canRetry {
                        Button("Retry") { model.play() }.buttonStyle(.borderedProminent)
                    }
                }
                .padding()
            }
        }
        .background(.black)
        .overlay(alignment: .topLeading) {
            Text(model.camera.name)
                .lineLimit(1)
                .truncationMode(.tail)
                .foregroundStyle(.white)
                .shadow(radius: 2)
                .padding(10)
        }
        .toolbar {
            ToolbarItem(placement: .navigation) {
                Button("Cameras", systemImage: "chevron.left", action: onClose)
            }
            ToolbarItem(placement: .primaryAction) {
                if model.state.wantsPlayback {
                    Button("Stop", systemImage: "stop.fill") { model.stop() }.help("Stop")
                } else {
                    Button("Play", systemImage: "play.fill") { model.play() }.help("Play")
                }
            }
        }
        .navigationTitle(model.camera.name)
        // A view connects as soon as it opens and closes its stream with it.
        .onAppear { model.play() }
        .onDisappear { model.stop() }
    }
}
