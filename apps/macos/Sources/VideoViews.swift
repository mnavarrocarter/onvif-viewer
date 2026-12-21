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

    func updateNSView(_ view: NSView, context: Context) {
        // The layer belongs to one view at a time (tiles come and go with the grid).
        if view.layer !== renderer.layer { view.layer = renderer.layer }
    }
}

/// The status text over the video, with Retry where the surface offers it.
struct StatusOverlay: View {
    let state: PlaybackState
    var retry: (() -> Void)?

    var body: some View {
        if let text = state.statusText {
            VStack(spacing: 10) {
                Text(text)
                    .multilineTextAlignment(.center)
                    .foregroundStyle(.white)
                    .shadow(radius: 2)
                if let retry, state.canRetry {
                    Button("Retry", action: retry).buttonStyle(.borderedProminent)
                }
            }
            .padding()
        }
    }
}

/// A camera's name over its video, with a status dot for the stream.
struct CameraNameLabel: View {
    let text: String

    var body: some View {
        Text(text)
            .lineLimit(1)
            .truncationMode(.tail)
            .foregroundStyle(.white)
            .shadow(radius: 2)
            .padding(10)
    }
}

/// The expanded view: one camera filling the content area, letterboxed. It
/// connects as soon as it opens and, as in a feed window, has no Play or Stop
/// button; leaving it stops its stream.
struct ExpandedView: View {
    @ObservedObject var player: PlayerModel

    var body: some View {
        ZStack {
            VideoSurface(renderer: player.renderer)
            StatusOverlay(state: player.state) { player.play() }
        }
        .background(.black)
        .overlay(alignment: .topLeading) { CameraNameLabel(text: CameraTitle.title(for: player.camera)) }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(player.camera.name)
    }
}
