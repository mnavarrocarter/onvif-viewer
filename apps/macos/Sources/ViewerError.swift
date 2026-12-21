import Foundation

/// A failed call into the Rust core: the `ViewerStatus` it returned and the
/// message from `viewer_last_error()` (see crates/ffi/README.md).
struct ViewerError: Error, LocalizedError, Equatable {
    let status: Int32
    let message: String

    var errorDescription: String? { message }

    /// Throws when `status` is not `VIEWER_STATUS_OK`. Call it right after the
    /// FFI call: the message is kept per thread and replaced by the next call.
    static func check(_ status: Int32) throws {
        guard status != Int32(VIEWER_STATUS_OK.rawValue) else { return }
        let text = viewer_last_error().map { String(cString: $0) }
        throw ViewerError(status: status, message: text ?? "The core reported an error (status \(status)).")
    }
}
