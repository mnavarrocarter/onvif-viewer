# ONVIF Viewer for macOS

A SwiftUI app that calls the shared Rust core through the C ABI of
[`crates/ffi`](../../crates/ffi/README.md). Dependencies flow one way: the app
links `viewer-ffi`; nothing in `crates/` knows about it.

## Requirements

- macOS 14 or later, Xcode 26 or later
- Rust through [rustup](https://rustup.rs), plus `rustup target add x86_64-apple-darwin`
  for Release (universal) builds
- [XcodeGen](https://github.com/yonaskolb/XcodeGen) 2.49.1 (`brew install xcodegen`;
  CI downloads that exact release)

## Build

The Xcode project is generated from `project.yml` and is not checked in.

```sh
cd apps/macos
xcodegen generate
xcodebuild -project ONVIFViewer.xcodeproj -scheme ONVIFViewer \
  -configuration Debug -destination 'platform=macOS' \
  -derivedDataPath build CODE_SIGNING_ALLOWED=NO build
build/Build/Products/Debug/ONVIF\ Viewer.app/Contents/MacOS/ONVIF\ Viewer --check-core
```

Or `xcodegen generate && open ONVIFViewer.xcodeproj` and run from Xcode.

A build phase (`scripts/build-rust.sh`) runs
`cargo build --package viewer-ffi --locked` for each architecture being built
and links the resulting static library. Debug builds use cargo's dev profile
and the active architecture; Release builds use `--release` and produce a
universal (arm64 and x86_64) binary. Build Release with
`-configuration Release -destination 'generic/platform=macOS'`.

`--check-core` makes the app print the core and ABI versions and exit, which
proves the library is linked and matches `viewer.h`. Signing is not set up here;
the release workflow owns it.
