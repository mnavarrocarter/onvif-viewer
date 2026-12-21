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

Run the unit tests with the same arguments and `test` instead of `build`. They run
inside the app against the real core and Keychain, using a throwaway library
directory and Keychain service that each test removes.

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

## Camera library

The app keeps its cameras in the core's camera library at
`~/Library/Application Support/ONVIF Viewer/library`. Passwords never go in
that directory: the app hands the core a secret store backed by the macOS
Keychain (generic passwords, service `com.mnavarrocarter.onvif-viewer`, one
account per camera). To try the app without touching your own library, set
`ONVIF_VIEWER_LIBRARY_DIR` and `ONVIF_VIEWER_KEYCHAIN_SERVICE` when launching it.

The Add Camera sheet saves a camera without contacting it, because the C ABI has
no ONVIF probe yet: the saved camera has no model, serial or profiles.

Debug builds are ad-hoc signed and the signature changes with every build, so
macOS may ask for your login password the first time a new build reads a
Keychain item that an earlier build created.

## Playing a camera

Double-click a camera in the list (or choose Open) to see its live video; the Cameras
button goes back. Opening asks the camera for its RTSP address over ONVIF
(`viewer_stream_uri_resolve`; a camera saved without a profile is probed first and its
first profile used, nothing is saved), then starts the core's stream session
(`viewer_stream_start`). The core delivers encoded H.264/H.265 pictures to callbacks on
its own thread. The app does the rest:

- `AnnexB.swift` splits Annex-B pictures, takes the parameter sets out and re-frames the
  rest with 4-byte lengths, which is what VideoToolbox decodes.
- `VideoDecoder.swift` builds the format description from the parameter sets and decodes
  with a `VTDecompressionSession` (hardware decoder when the Mac has one) into
  IOSurface-backed `CVPixelBuffer`s. It waits for a keyframe at the start, after lost data
  and after a decode error, and starts a new session when the parameter sets or the
  resolution change.
- `VideoRenderer.swift` shows those pixel buffers in an `AVSampleBufferDisplayLayer`:
  the GPU composites the decoder's surface, with no CPU copy and no shader code.
  Letterboxed, never stretched.
- `PlaybackState.swift` is the stream state of the UI spec (connecting, live,
  reconnecting, error, stopped) with its status texts; the core does the reconnecting.

Stopping is safe against the C callbacks: the session's `user_data` is released only after
`viewer_stream_stop` returned, and pictures of a stopped session are cut off at once.

Manual checks without a camera: `ONVIF_VIEWER_RTSP_URL` (Debug builds only) replaces the address asked of the
camera, and the tests `LiveStreamTests` and `StreamResolverCameraTests` run against a
local RTSP server or fake ONVIF camera when `ONVIF_VIEWER_TEST_RTSP_URL` or
`ONVIF_VIEWER_TEST_ONVIF_ADDRESS` is set (with `xcodebuild`, prefix the variable with
`TEST_RUNNER_`). They are skipped otherwise.
