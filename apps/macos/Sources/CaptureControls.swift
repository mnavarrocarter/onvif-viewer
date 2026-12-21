import SwiftUI

/// The red dot beside a camera's name while it records, starts or saves a recording
/// (docs/ui-spec/tiles-and-states.md, "recording marker").
struct RecordingDot: View {
    var body: some View {
        Circle()
            .fill(.red)
            .frame(width: 8, height: 8)
            .accessibilityLabel("Recording")
    }
}

/// The Snapshot and Record buttons of a surface's control row.
struct CaptureControls: View {
    @ObservedObject var capture: SurfaceCapture

    var body: some View {
        Button { capture.takeSnapshot() } label: { Image(systemName: "camera") }
            .help("Take Snapshot")
            .accessibilityLabel("Take Snapshot")
            .disabled(!capture.snapshot.isEnabled(live: capture.isLive))
        Button { capture.toggleRecording() } label: {
            Image(systemName: capture.recording.symbol)
                .foregroundStyle(capture.recording.isTinted ? Color.red : Color.white)
        }
        .help(capture.recording.tooltip)
        .accessibilityLabel(capture.recording.tooltip)
        .disabled(!capture.recording.isEnabled(live: capture.isLive))
    }
}
