import Foundation

/// What the Rust core says about itself, through the C ABI of `viewer-ffi`.
enum CoreInfo {
    /// The package version of the core library, for display.
    static var version: String { String(cString: viewer_version()) }

    /// The ABI version the library was built with.
    static var abiVersion: UInt32 { viewer_abi_version() }

    /// The ABI version of the `viewer.h` this app was compiled against.
    static let headerAbiVersion = UInt32(VIEWER_ABI_VERSION)

    /// The library and the header must agree before anything else is called
    /// (see crates/ffi/README.md).
    static var abiMatches: Bool { abiVersion == headerAbiVersion }
}
