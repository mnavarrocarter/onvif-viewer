import AppKit
import CoreVideo
import Foundation

/// The snapshot and recording of one surface (a tile or the expanded view): the
/// steps from the button to the file (docs/ui-spec/tiles-and-states.md, "Snapshots"
/// and "Recording"). It outlives the stream's changes and is shared by the views
/// that replace one another after a saved camera change.
@MainActor
final class SurfaceCapture: ObservableObject {
    /// What the surface offers: its camera's name for file names, the connection a
    /// recording makes (the surface's own profile) and the latest decoded picture.
    struct Source {
        var name: String
        var makeConfig: () async throws -> StreamSession.Config
        var picture: () -> CVPixelBuffer?
    }

    @Published private(set) var snapshot = SnapshotPhase.idle { didSet { onChange?() } }
    @Published private(set) var recording = RecordingPhase.idle { didSet { onChange?() } }
    private(set) var isLive = false

    /// Called after every change, for views that show a recording marker (the sidebar).
    var onChange: (() -> Void)?

    private var source: Source?
    /// Changes when a snapshot is cancelled, so its late steps are ignored.
    private var snapshotGeneration = 0
    private var snapshotPanel: NSSavePanel?
    /// Changes when the surface closes or a recording ends, so late steps are ignored.
    private var recordingGeneration = 0
    private var recordingPanel: NSSavePanel?
    private var session: RecordingSession?

    init() {}

    /// Points the capture at a surface. A running recording keeps the connection it
    /// started with, so this is also how a camera change reaches a recording's
    /// successors without touching it.
    func bind(_ source: Source) { self.source = source }

    /// The camera was renamed: later file names use the new name.
    func rename(_ name: String) { source?.name = name }

    var isRecordingMarked: Bool { recording.showsMarker }

    /// Puts the recording axis in `phase` without a recorder, so tests can reach the
    /// states the leave confirmation depends on.
    func forceRecordingPhaseForTesting(_ phase: RecordingPhase) { recording = phase }

    // MARK: Stream state

    /// The surface's stream became live or stopped being live. A snapshot in progress
    /// is cancelled when the stream stops or reconnects.
    func setLive(_ live: Bool) {
        guard live != isLive else { return }
        isLive = live
        if !live { cancelSnapshot() }
        objectWillChange.send()
        onChange?()
    }

    // MARK: Snapshot

    func takeSnapshot() {
        guard snapshot.isEnabled(live: isLive), let source else { return }
        guard let buffer = source.picture() else {
            Dialogs.error("Could not capture snapshot", "No picture is available yet.")
            return
        }
        snapshot = .encoding
        let generation = snapshotGeneration
        let name = source.name
        let picture = SendablePicture(buffer)
        Task { [weak self] in
            let result = await Task.detached(priority: .userInitiated) {
                Result { try SnapshotEncoder.jpeg(from: picture.buffer) }
            }.value
            guard let self, generation == self.snapshotGeneration else { return }
            switch result {
            case .success(let data): self.chooseSnapshotDestination(data, camera: name, generation: generation)
            case .failure(let error):
                self.snapshot = .idle
                Dialogs.error("Could not capture snapshot", error.localizedDescription)
            }
        }
    }

    private func chooseSnapshotDestination(_ data: Data, camera: String, generation: Int) {
        let panel = Dialogs.snapshotPanel(suggesting: CaptureNaming.filename(camera: camera, kind: .snapshot))
        snapshotPanel = panel
        snapshot = .choosing
        Dialogs.present(panel) { [weak self, weak panel] response in
            MainActor.assumeIsolated {
                guard let self, generation == self.snapshotGeneration else { return }
                self.snapshotPanel = nil
                // A dismissed dialog is the user's choice, not a failure.
                guard response == .OK else {
                    self.snapshot = .idle
                    return
                }
                guard let url = panel?.url else {
                    self.snapshot = .idle
                    Dialogs.error("Could not save snapshot", "No destination was selected.")
                    return
                }
                self.writeSnapshot(data, to: url, generation: generation)
            }
        }
    }

    private func writeSnapshot(_ data: Data, to url: URL, generation: Int) {
        snapshot = .saving
        Task { [weak self] in
            let result = await Task.detached(priority: .userInitiated) {
                Result { try data.write(to: url, options: .atomic) }
            }.value
            guard let self, generation == self.snapshotGeneration else { return }
            self.snapshot = .idle
            if case .failure(let error) = result {
                Dialogs.error("Could not save snapshot", error.localizedDescription)
            }
        }
    }

    /// Abandons a snapshot being encoded, chosen or saved.
    private func cancelSnapshot() {
        // A file already being written is not abandoned: its failure still shows.
        guard snapshot == .encoding || snapshot == .choosing else { return }
        snapshotGeneration += 1
        snapshot = .idle
        let panel = snapshotPanel
        snapshotPanel = nil
        panel?.cancel(nil)
    }

    // MARK: Recording

    /// The record button: opens the save dialog, or stops the recording.
    func toggleRecording() {
        switch recording {
        case .idle: chooseRecordingDestination()
        case .recording: stopRecording()
        case .choosing, .starting, .saving: break
        }
    }

    private func chooseRecordingDestination() {
        guard recording.isEnabled(live: isLive), let source else { return }
        let panel = Dialogs.recordingPanel(suggesting: CaptureNaming.filename(camera: source.name, kind: .recording))
        recordingPanel = panel
        recording = recording.reduced(by: .choose)
        let generation = recordingGeneration
        Dialogs.present(panel) { [weak self, weak panel] response in
            MainActor.assumeIsolated {
                guard let self, generation == self.recordingGeneration else { return }
                self.recordingPanel = nil
                guard response == .OK else {
                    self.recording = self.recording.reduced(by: .chooseCancelled)
                    return
                }
                guard let url = panel?.url else {
                    self.recording = self.recording.reduced(by: .chooseCancelled)
                    Dialogs.error("Could not record camera feed", "No destination was selected.")
                    return
                }
                self.startRecording(at: url, source: source, generation: generation)
            }
        }
    }

    private func startRecording(at url: URL, source: Source, generation: Int) {
        recording = recording.reduced(by: .destinationChosen)
        Task { [weak self] in
            let session: RecordingSession
            do {
                try RecordingDestination.validate(url)
                let config = try await source.makeConfig()
                guard let self, generation == self.recordingGeneration else { return }
                let sink = Sink(capture: self, generation: generation)
                session = try await Task.detached(priority: .userInitiated) {
                    // Only now, with the camera known, does the replaced file go to the Trash.
                    try RecordingDestination.clearExisting(url)
                    return try RecordingSession(config: config, path: url.path) { sink.deliver($0) }
                }.value
            } catch {
                guard let self, generation == self.recordingGeneration else { return }
                self.recording = self.recording.reduced(by: .startFailed)
                Dialogs.error("Could not record camera feed", error.localizedDescription)
                return
            }
            RecordingRegistry.shared.add(session)
            guard let self, generation == self.recordingGeneration else {
                // The surface closed, or the recording already failed, while it started.
                RecordingRegistry.shared.finalize(session)
                return
            }
            self.session = session
        }
    }

    /// Hands a recorder event, which arrives on the library's thread, to the main
    /// actor, in order, and drops it if its recording is over.
    private struct Sink: @unchecked Sendable {
        weak var capture: SurfaceCapture?
        let generation: Int

        nonisolated func deliver(_ event: RecorderEvent) {
            DispatchQueue.main.async { [capture, generation] in
                MainActor.assumeIsolated { capture?.handle(event, generation: generation) }
            }
        }
    }

    private func handle(_ event: RecorderEvent, generation: Int) {
        guard generation == recordingGeneration else { return }
        // While the file is being finalized the stop reports how it ended.
        guard recording != .saving else { return }
        if let phaseEvent = event.phaseEvent { recording = recording.reduced(by: phaseEvent) }
        switch event {
        case .firstData, .fileFinished: break
        case .failed(let message):
            endRecording()
            Dialogs.error("Could not record camera feed", message)
        case .ended:
            endRecording()
        }
    }

    /// The recorder is over: release its connection in the background.
    private func endRecording() {
        recordingGeneration += 1
        recording = .idle
        if let session {
            self.session = nil
            RecordingRegistry.shared.finalize(session)
        }
    }

    private func stopRecording() {
        guard let session else { return }
        let generation = recordingGeneration
        recording = recording.reduced(by: .stop)
        self.session = nil
        RecordingRegistry.shared.finalize(session) { [weak self] outcome in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    // The generation moved on if the surface closed meanwhile: then there
                    // is no state to reset, but a failure is still reported.
                    if let self, generation == self.recordingGeneration {
                        self.recordingGeneration += 1
                        self.recording = self.recording.reduced(by: .finalized)
                    }
                    if case .failed(let message) = outcome {
                        Dialogs.error("Could not record camera feed", message)
                    }
                }
            }
        }
    }

    // MARK: Closing

    /// The surface closed (tile removed, library reloaded, expanded view left, window
    /// closed): drop the snapshot and stop and finalize the recording in the
    /// background. A failure is reported over the main window.
    func close() {
        cancelSnapshot()
        recordingGeneration += 1
        recordingPanel?.cancel(nil)
        recordingPanel = nil
        recording = .idle
        guard let session else { return }
        self.session = nil
        RecordingRegistry.shared.finalize(session) { outcome in
            guard case .failed(let message) = outcome else { return }
            DispatchQueue.main.async {
                MainActor.assumeIsolated { Dialogs.error("Could not record camera feed", message) }
            }
        }
    }

    deinit {
        // The last reference is gone: finalize whatever still records.
        if let session { RecordingRegistry.shared.finalize(session) }
    }
}

/// A decoded picture handed to an encoder thread. The renderer never changes a
/// buffer it has shown, and the encoder only reads it.
private struct SendablePicture: @unchecked Sendable {
    let buffer: CVPixelBuffer
    init(_ buffer: CVPixelBuffer) { self.buffer = buffer }
}
