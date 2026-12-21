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

The Add Camera sheet asks the camera over ONVIF first (`viewer_camera_probe`) and
saves it with the model, serial and profiles it reported; a camera that does not
answer is not saved. The library keeps each password from its last listing in memory, so
starting a stream does not read the Keychain again.

Debug builds are ad-hoc signed and the signature changes with every build, so
macOS may ask for your login password the first time a new build reads a
Keychain item that an earlier build created.

## The grid, the sidebar and the expanded view

The window follows `docs/ui-spec/window-and-navigation.md` and `tiles-and-states.md`:
Loading, Empty, Grid and Expanded pages; a sidebar with All Cameras and one row per
camera (status dot, tooltip with the full name); `⌃⌘S` or `F9` toggles it, and the
choice is remembered per user (`UserDefaults`, key `sidebarExpanded`). The sidebar is
custom, not `NavigationSplitView`, because the spec wants a fixed 240 width, no icon
rail, and, below 640 points, an overlay over a content area that keeps the full window
width (`Esc` or a click outside collapses it). `SidebarModel.swift` holds those rules,
`GridLayout.swift` the tile layout, `GridModel.swift` the pages and the stream rules
between tiles and the expanded view, `TileModel.swift` one tile.

Tiles play the camera's lowest-resolution profile and start stopped. A playing tile
that is out of view (scrolled away, grid covered by the expanded view, window minimized
or hidden) for 10 seconds closes its stream and shows `Paused while out of view`; it
reconnects when seen again. The expanded view plays the camera's selected profile and
connects when it opens; while a view of a camera is open its tile is stopped.

Open a camera by clicking its tile (or press Return/Space on it),
its Expand button, or its sidebar row.

## Full screen and feed windows

The expanded view has Full Screen (toolbar button, `F11`, `⌃⌘F`, the green button or the
View menu are all the main window's OS full screen) and Open in New Window. In full screen
the header and sidebar are hidden and the toolbar hides after 3 seconds without pointer
movement or key input. `Esc` leaves full screen first and the expanded view next.

A feed window (`FeedWindows.swift`, `FeedWindowModel.swift`) is a separate AppKit window
per camera view, opened from Open in New Window or from `Open in Window` in a tile's
`Camera View Profile` menu. It connects at once, sizes its video area to the profile's
aspect ratio (`FeedWindowSize`), titles itself `name` and `Model • Profile`, and has its
own PTZ toggle, zoom, snapshot, recording and profile menu. Choosing a profile saves it
(`viewer_library_update`), and the library's change reaches every view of the camera. It is
not an AppKit child window, so it neither moves with the main window nor stays above it;
closing the main window closes it. `GridModel` keeps `OpenViews`: a camera's tile stays
stopped while any view of it is open and resumes when the last closes.

There is no Mute or Volume yet: the core exposes no audio. The packet-drop indicator is
omitted too (there is no jitter buffer; the spec allows that).

## Playing a camera

Opening a camera asks it for its RTSP address over ONVIF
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
  reconnecting, error, stopped, paused out of view) with its status texts; the core does
  the reconnecting.

- `SurfaceInput.swift` is the input state of a tile or the expanded view: the PTZ toggle, the
  pan/tilt link (`PtzLink.swift`, the toggle states of the UI spec) and the digital zoom
  (`DigitalZoom.swift`: factor 1–8x, centre, wheel notches, drag). `PtzSession.swift` wraps
  `viewer_ptz_*`: its events arrive on the core's thread and hop to the main queue, and the
  handle is freed off the main thread. Digital zoom is only a display crop: `VideoViews.swift`
  scales and moves the display layer inside a clipping layer on the GPU, and never calls the
  camera. `SurfaceControls.swift` has the toggle button, the zoom badge and the key capture.

Stopping is safe against the C callbacks: the session's `user_data` is released only after
`viewer_stream_stop` returned, and pictures of a stopped session are cut off at once.

Manual checks without a camera: `ONVIF_VIEWER_RTSP_URL` (Debug builds only) replaces the address asked of the
camera, and the tests `LiveStreamTests` and `StreamResolverCameraTests` run against a
local RTSP server or fake ONVIF camera when `ONVIF_VIEWER_TEST_RTSP_URL` or
`ONVIF_VIEWER_TEST_ONVIF_ADDRESS` is set (with `xcodebuild`, prefix the variable with
`TEST_RUNNER_`). They are skipped otherwise.

## Snapshots and recording

Each tile and the expanded view has a Take Snapshot and a Record button
(`docs/ui-spec/tiles-and-states.md`, "Snapshots" and "Recording"). The logic lives in
`SurfaceCapture.swift` (one per surface), with the pure parts in `CaptureState.swift`
(recording and snapshot phases, recorder events) and `CaptureNaming.swift`.

- **Snapshot.** Enabled only while the surface is live and no snapshot is in progress.
  The renderer keeps the last decoded `CVPixelBuffer`; `SnapshotEncoder.swift` turns it into
  a JPEG (sRGB, quality 0.9) at the stream's own resolution, off the main thread. A
  `Save Snapshot` panel (starting in Pictures) suggests
  `<camera>-snapshot-<yyyy-MM-dd_HH-mm-ss.SSS>.jpg`, the GTK app's naming. The snapshot is
  cancelled, panel included, when the stream stops, reconnects or the surface closes. A
  panel the user cancels is silent.
- **Recording.** A `Save Recording` panel (starting in Movies) suggests
  `<camera>-recording-<timestamp>.mkv`. The recording has its **own connection** to the
  camera (`RecordingSession.swift`: a `ViewerStream` with no decoder plus
  `viewer_stream_start_recording`), so it goes on while the tile stops, pauses or hides
  behind the expanded view, as the spec asks; the core remuxes without transcoding. A file
  the user agreed to replace in the panel is moved to the Trash first, because the core never
  overwrites. Failures show `Could not record camera feed`.
- **Closing.** Leaving the expanded view while it records asks `Stop recording?`; the tile
  and expanded view finalize their recording in the background when removed, when the
  Loading page shows and when the window closes. A saved camera change hands the surface's
  capture to its replacement, so a recording is not interrupted. Quitting waits for every
  recording to be finalized (`AppDelegate.swift`, `RecordingRegistry`).
- **Marker.** A red dot beside the camera name and in the sidebar row while a recording is
  starting, running or saving.

Manual check without a camera: run a local RTSP server (mediamtx), publish with ffmpeg, and
set `ONVIF_VIEWER_TEST_RTSP_URL` (and optionally `ONVIF_VIEWER_TEST_RECORDING_PATH`) for
`RecordingSessionTests.testRecordsARealSource`.
