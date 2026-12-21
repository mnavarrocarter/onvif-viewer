# Shared UI behaviour spec

This spec describes how every ONVIF Viewer frontend (GTK on Linux, macOS, Windows) behaves, so that the three native apps feel and act the same on the shared Rust core. It covers behaviour, not look: widgets, icons, fonts and animation follow each platform's conventions unless a file says otherwise.

It is part of the migration tracked in [#47](https://github.com/mnavarrocarter/onvif-viewer/issues/47) and is the deliverable of [#49](https://github.com/mnavarrocarter/onvif-viewer/issues/49).

## Files

| File | Covers |
| --- | --- |
| [window-and-navigation.md](window-and-navigation.md) | Main window, library pages, the collapsible sidebar, the tile grid and its layout, the expanded (full-screen) camera view, keyboard shortcuts |
| [tiles-and-states.md](tiles-and-states.md) | Grid tile controls, tile states (stopped, connecting, live, reconnecting, error, paused), recording and snapshot state, reconnect rules |
| [feed-window.md](feed-window.md) | The feed window and the camera view parts it shares with the expanded view: toolbar, profile, audio, status, packet-drop indicator, sizing |
| [ptz-and-digital-zoom.md](ptz-and-digital-zoom.md) | The PTZ toggle, arrow-key pan/tilt, and the new video-only digital zoom: inputs, limits, pan, reset |

## Conventions

- **MUST**, **SHOULD** and **MAY** have their RFC 2119 meaning. A frontend that breaks a MUST is wrong; a SHOULD needs a documented reason to skip.
- Text with no label describes current behaviour, like text marked **Current**. Text marked **Current** describes what the GTK app (`apps/gtk`) does today. Every frontend MUST match it, including the GTK app after the redesign, unless a **New** item replaces it.
- Text marked **New** is target behaviour that does not exist yet (sidebar, expanded view, digital zoom, a few state additions). Where a New item changes Current behaviour, it says so under **Changes from today**.
- Strings in `code font` are the exact status and tooltip texts the GTK app uses today, or, where the text is marked New, the texts new controls must use. Native apps MUST use the same wording for status text (translations aside) so support and documentation stay uniform. Icon and tooltip wording for new controls is given where it matters.
- Sizes are in logical pixels (points on macOS, device-independent pixels on Windows, GTK logical pixels on Linux).
- "The core" means the shared Rust crates. Frontends MUST NOT reimplement what the core provides (ONVIF calls, RTSP, recording remux). They own presentation, input handling and the per-view state defined here. Several rules below (reconnect backoff, PTZ lease and renewal, the hidden-tile grace period, grid layout math) are specified here as exact behaviour but today live in the GTK app, not in the shared crates. Until they move into the core, every frontend MUST reproduce them exactly as written.

## Vocabulary

| Term | Meaning |
| --- | --- |
| Camera | One saved library entry (name, address, credentials, selected profile). |
| Profile | An ONVIF media profile of a camera. |
| Tile | A camera's preview in the grid. It always plays the **lowest-resolution profile**: the one with the fewest pixels, or the first profile when none has a known size. |
| Expanded view | **New.** One camera filling the main window's content area, playing the camera's **selected profile**. |
| Feed window | A separate window showing one camera's selected profile. Several can be open for one camera. |
| Camera view | The shared parts of the expanded view and the feed window: video, status, toolbar. |
| Surface | A tile, the expanded view or a feed window. Each surface has its own stream, mute/volume, snapshot, recording, PTZ toggle and zoom state. |
| Selected profile | The profile saved with the camera (`selected_profile`). A camera view plays it while the camera still offers it, else the first profile that describes its video (codec or size), else the first profile. |
| PTZ toggle | The per-surface toggle that turns on arrow-key pan/tilt and digital zoom. See [ptz-and-digital-zoom.md](ptz-and-digital-zoom.md). |

## Summary of changes from today

Every New item that replaces current GTK behaviour, in one place:

| Today | With this spec |
| --- | --- |
| Clicking a tile opens a feed window (even while its PTZ toggle is on) | Clicking opens the in-window expanded view; with the PTZ toggle on, a click does nothing. A feed window opens via `Open in New Window` / `Open in Window` |
| Header: Add Camera and menu only; no sidebar | Sidebar toggle in the header, sidebar with All Cameras and one row per camera, `F9` |
| The PTZ toggle is disabled for cameras without pan/tilt, after a refused move and while the link reconnects, and turns off on those events | The toggle stays enabled; only arrow-key capture is withheld in those states; the events no longer turn it off |
| No digital zoom | Wheel, `+`, `-`, `0`, drag and pinch zoom the picture while the PTZ toggle is on |
| Profile menu and its tooltip read `Camera Window Profile` | Renamed `Camera View Profile`, adds `Open in Window`; the profile applies to the expanded view and feed windows; tiles get an `Expand` button |
| A click on a tile has no movement threshold; tiles cannot be opened from the keyboard | A drag over 4 is not a click; `Enter`/`Space` on a focused tile open it |
| The PTZ toggle turns off when focus leaves the grid (header buttons included); feed windows only on window deactivation | Focus rules in [ptz-and-digital-zoom.md](ptz-and-digital-zoom.md#deactivation): header buttons, sliders, `F9` and Full Screen do not turn it off; moving focus to the sidebar does; every tile's toggle turns off when the Grid page is hidden |
| Any saved camera change turns the tile's PTZ toggle off and reconfigures it | Unchanged; zoom resets only when the tile's stream reconnects |
| Tile snapshots are not cancelled when the stream stops | They are cancelled like in feed windows |
| Recording is shown only by the record button | A red recording dot is also shown beside the name and in the sidebar row |
| Tiles count as in view whenever the grid exists | Tiles count as hidden while the expanded view covers the grid |
| Leaving a view while recording finalizes silently | Leaving the expanded view while recording asks for confirmation |

## What is out of scope

The add-camera and camera-settings dialogs, the LAN web viewer settings dialog, the About dialog, storage, credential stores and the web viewer's own page are not specified here. They keep their current behaviour. This spec only says where the sidebar and menus reach them.
