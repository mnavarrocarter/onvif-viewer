import AVFoundation
import AppKit
import SwiftUI

/// Hosts the renderer's display layer as a sublayer of its own backing layer. The
/// layer belongs to one view at a time: a tile that moves to another row gets a new
/// view, and the old view's teardown must not take the layer away from it.
struct VideoSurface: NSViewRepresentable {
    let renderer: VideoRenderer

    func makeNSView(context: Context) -> SurfaceView { SurfaceView(renderer.layer) }

    func updateNSView(_ view: SurfaceView, context: Context) { view.adopt(renderer.layer) }

    static func dismantleNSView(_ view: SurfaceView, coordinator: ()) { view.release() }

    final class SurfaceView: NSView {
        private let video: CALayer

        init(_ video: CALayer) {
            self.video = video
            super.init(frame: .zero)
            wantsLayer = true
            adopt(video)
        }

        required init?(coder: NSCoder) { fatalError() }

        func adopt(_ layer: CALayer) {
            guard layer.superlayer !== self.layer else { return }
            layer.removeFromSuperlayer()
            self.layer?.addSublayer(layer)
            layoutVideo()
        }

        /// Only removes the layer if this view still holds it.
        func release() {
            if video.superlayer === layer { video.removeFromSuperlayer() }
        }

        override func layout() {
            super.layout()
            layoutVideo()
        }

        private func layoutVideo() {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            video.frame = bounds
            CATransaction.commit()
        }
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
