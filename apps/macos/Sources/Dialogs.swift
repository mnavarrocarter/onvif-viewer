import AppKit
import UniformTypeIdentifiers

/// The dialogs of snapshots and recordings: save panels and error alerts, over the
/// main window as sheets.
@MainActor
enum Dialogs {
    /// The window dialogs belong to: the main window, also when a recording that
    /// outlived its surface reports a failure.
    private static var host: NSWindow? {
        guard var window = NSApp.mainWindow ?? NSApp.keyWindow ?? NSApp.windows.first(where: { $0.isVisible })
        else { return nil }
        // A sheet already open on it takes the next one.
        while let sheet = window.attachedSheet { window = sheet }
        return window
    }

    static func present(_ panel: NSSavePanel, completion: @escaping (NSApplication.ModalResponse) -> Void) {
        if let host {
            panel.beginSheetModal(for: host, completionHandler: completion)
        } else {
            panel.begin(completionHandler: completion)
        }
    }

    /// An error dialog titled `title`, with a Close button.
    static func error(_ title: String, _ message: String) {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = title
        alert.informativeText = message
        alert.addButton(withTitle: "Close")
        if let host {
            alert.beginSheetModal(for: host)
        } else {
            alert.runModal()
        }
    }

    /// `Save Snapshot`: where to put the JPEG. Starts in Pictures.
    static func snapshotPanel(suggesting name: String) -> NSSavePanel {
        let panel = NSSavePanel()
        panel.title = "Save Snapshot"
        panel.prompt = "Save"
        panel.allowedContentTypes = [.jpeg]
        panel.canCreateDirectories = true
        panel.nameFieldStringValue = name
        panel.directoryURL = FileManager.default.urls(for: .picturesDirectory, in: .userDomainMask).first
        return panel
    }

    /// `Save Recording`: where to put the `.mkv`. Starts in Movies.
    static func recordingPanel(suggesting name: String) -> NSSavePanel {
        let panel = NSSavePanel()
        panel.title = "Save Recording"
        panel.prompt = "Start Recording"
        panel.allowedContentTypes = [UTType(filenameExtension: "mkv") ?? .movie]
        panel.canCreateDirectories = true
        panel.nameFieldStringValue = name
        panel.directoryURL = FileManager.default.urls(for: .moviesDirectory, in: .userDomainMask).first
        return panel
    }
}

/// What can be wrong with a recording's destination, checked before the stream
/// is touched.
enum RecordingDestination {
    struct Invalid: Error, LocalizedError, Equatable {
        let message: String
        var errorDescription: String? { message }
    }

    /// Makes `url` ready for the core, which never overwrites a file: the save panel
    /// already asked the user to replace an existing file, so that file goes to the
    /// Trash (recoverable) rather than being destroyed.
    static func prepare(_ url: URL, fileManager: FileManager = .default) throws {
        try validate(url, fileManager: fileManager)
        try clearExisting(url, fileManager: fileManager)
    }

    /// Checks the folder without touching anything.
    static func validate(_ url: URL, fileManager: FileManager = .default) throws {
        guard url.isFileURL, !url.lastPathComponent.isEmpty else {
            throw Invalid(message: "No destination was selected.")
        }
        let folder = url.deletingLastPathComponent()
        var isFolder: ObjCBool = false
        guard fileManager.fileExists(atPath: folder.path, isDirectory: &isFolder), isFolder.boolValue else {
            throw Invalid(message: "The folder \(folder.path) does not exist.")
        }
        guard fileManager.isWritableFile(atPath: folder.path) else {
            throw Invalid(message: "The folder \(folder.path) cannot be written to.")
        }
    }

    /// Moves a file the user agreed to replace to the Trash. Do it only once the
    /// camera answered, so a failed start loses nothing.
    static func clearExisting(_ url: URL, fileManager: FileManager = .default) throws {
        var isDirectory: ObjCBool = false
        if fileManager.fileExists(atPath: url.path, isDirectory: &isDirectory) {
            guard !isDirectory.boolValue else { throw Invalid(message: "\(url.path) is a folder.") }
            do {
                try fileManager.trashItem(at: url, resultingItemURL: nil)
            } catch {
                throw Invalid(message: "The existing file \(url.lastPathComponent) could not be replaced: \(error.localizedDescription)")
            }
        }
    }
}
