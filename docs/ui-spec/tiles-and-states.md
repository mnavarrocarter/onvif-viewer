# Tiles and tile states

A tile is one camera's preview in the grid. This file also defines the stream states and recording states that every surface (tile, expanded view, feed window) goes through. Surfaces differ only where stated.

## Tile anatomy

**Current.** From back to front:

1. The video, aspect-fit (letterboxed, never stretched or cropped) in a tile of the camera's aspect ratio.
2. A status label centred over the video (see [states](#states)); hidden while the tile is live.
3. The camera name at the top left, over the video, ellipsized at the end. **New:** a red recording dot before the name while recording (see [recording marker](#recording)), and, at the top right, the [zoom badge](ptz-and-digital-zoom.md#zoom-indicator) while zoomed.
4. A control row along the bottom, always visible, left to right:

| Control | Tooltip | Behaviour |
| --- | --- | --- |
| Settings | `Camera Settings` | Opens the camera settings dialog. If a library change is still being saved, shows the toast `Wait for the camera change to finish.` instead. |
| Play / Stop | `Play` / `Stop` | Starts or stops the tile's stream. Shows the Stop icon while the user wants playback (including while connecting or reconnecting). Disabled while any expanded view or feed window of the camera is open. |
| PTZ toggle | see [PTZ tooltips](ptz-and-digital-zoom.md#toggle-states) | Turns arrow-key pan/tilt and digital zoom on for this tile. |
| Mute | `Unmute` / `Mute` | Toggle. A tile starts muted. |
| Volume | `Volume` | Slider 0–1 in steps of 0.01, starts at 1. Sound is heard only when unmuted and the volume is above 0. |
| Snapshot | `Take Snapshot` | See [snapshots](#snapshots). |
| Record | see [recording](#recording) | See [recording](#recording). |
| Profile menu | `Camera Window Profile` | Popover: heading `Camera Window Profile`, the text `Opening the camera shows this profile. Grid tiles always play the lowest resolution.`, then one row per profile (checkmark `✓` on the selected one) or `No profiles available`. Choosing a different profile saves it as the camera's selected profile; choosing the selected one does nothing. A failed save shows its error as a toast. |

**New.** Two additions:

- An **Expand** button (tooltip `Expand`) before the profile menu. It opens the [expanded view](window-and-navigation.md#expanded-view-new) and is the way to expand while the PTZ toggle is on.
- The profile menu gets a last entry `Open in Window`, which opens a [feed window](feed-window.md) for the camera. Its heading changes to `Camera View Profile` (the button tooltip to `Camera View Profile` too): the profile applies to both the expanded view and feed windows. The explanation text is unchanged.

The control row MUST remain reachable by keyboard and MUST NOT start or stop playback when merely focused.

### Tile title

The title is the camera's name, except:

- `<name> — Invalid address` when the saved address is not valid. Tooltip: `The saved camera address is not valid. Open Camera Settings to correct it or remove the camera.`
- `<name> — Password needed` when the saved password is missing from the platform credential store. Tooltip: `The saved password is missing from <the platform keyring>. Open Camera Settings to enter it or remove the camera.` Frontends name their own credential store (GNOME Keyring, macOS Keychain, Windows Credential Manager).

The tile otherwise behaves as normal (the user can still press Play and will see the resulting connection failure).

### Opening

See [window-and-navigation.md](window-and-navigation.md#mouse-and-keyboard). A click opens the expanded view; while the tile's PTZ toggle is on a click does nothing.

## States

A surface's stream is in exactly one **stream state**. Recording is a separate axis (see [Recording](#recording)); a live tile can also be recording.

| State | User wants playback? | Status text over the video | Play button shows |
| --- | --- | --- | --- |
| **stopped** | no | `Stopped` | Play |
| **connecting** | yes | `Connecting to camera…` | Stop |
| **live** | yes | none (status hidden) | Stop |
| **reconnecting** | yes | `<reason>` newline `Reconnecting in <n> s…` | Stop |
| **error** | no | the error message | Play |
| **paused out of view** | yes | `Paused while out of view` | Stop |

A new tile starts **stopped**. Nothing plays until the user presses Play (this spec does not add auto-play). Feed windows and the expanded view are the exception: they connect as soon as they open.

### Transitions

| From | Event | To |
| --- | --- | --- |
| stopped, error | User presses Play (tile) | connecting (backoff reset) |
| error, reconnecting | User presses Retry (feed window, expanded view) | connecting (backoff reset) |
| connecting | Camera connection and player started | live |
| connecting | Connection failed, or the stream URI or start failed in a way that may pass | reconnecting |
| connecting | Start failed in a way retrying cannot fix (decoder, sink or plugin unavailable; the connection worker cannot start) | error |
| live | Stream ends (EOS) or the player reports an error | reconnecting, with reason `The stream ended or could not be played.` |
| reconnecting | The delay passes and, for a tile, it is visible (views have no visibility gate) | connecting |
| reconnecting | User presses Stop | stopped |
| any playing state | User presses Stop | stopped |
| live, reconnecting, connecting | Tile hidden ≥ 10 s and not audible | paused out of view (stream closed) |
| paused out of view | Tile visible again | connecting |
| paused out of view | User presses Stop | stopped |
| live, connecting, reconnecting, paused out of view | Camera edited with a new address, username, password, or lowest-resolution profile (token or size) | connecting (backoff reset, immediately) |
| any | An expanded view or feed window of this camera opens (first one) | stopped, remembering whether the user wanted playback |
| stopped | Last open view of the camera closes, and the tile was playing before | connecting |

Notes:

- **error** is only entered for failures that retrying cannot fix. It turns the tile's play button back to Play and leaves the status text up until the user acts. Pressing Play tries again.
- **reconnecting** and **paused out of view** keep the user's intent to play, so the button shows Stop.
- Stopping, pausing, reconnecting and error all drop the picture (the video area is blank apart from the status text) and clear the tile's snapshot ability. A running recording is not affected (see below).
- Removing a camera, showing the Loading page and closing the window stop the tile and finalize its recording.

### Reconnect timing

Every surface uses the same backoff (today in the GTK app; see [README](README.md#conventions)):

- First delay 1 s; each further failure doubles it (1, 2, 4, 8, 16, 32, then 60 s).
- The base delay is capped at 60 s; the ±20 % jitter is applied after the cap, so a delay can reach 72 s.
- Each delay is randomised by up to ±20 % so many cameras do not reconnect together.
- The sequence restarts from 1 s after the stream played for at least 30 s before failing, when the user presses Play or Retry, and when the camera's connection details or profile change.
- The status text shows the delay rounded to whole seconds, at least 1: `Reconnecting in 3 s…`. The text is set when the delay starts and is not required to count down.

### Paused out of view

A playing tile that stays out of view for 10 s and is not audible (muted, or volume 0) closes its stream and shows `Paused while out of view`. An audible tile never pauses. When it becomes visible again it reconnects at once; the backoff is not reset by pausing or resuming. Out of view means: the tile is scrolled out of the visible grid area, the window is minimized or suspended by the compositor, or (New) the grid is not on screen because the expanded view is showing. A tile whose position cannot be measured counts as in view. Feed windows and the expanded view never pause.

## Audio

Mute and volume are per surface and are not persisted. A tile starts muted at volume 1; a feed window and the expanded view start unmuted at volume 1. The mute toggle changes its icon (muted speaker or speaker) and its tooltip (`Unmute` when muted, `Mute` when not) at once. Changing either applies to a running stream without reconnecting and applies to the next stream the surface starts.

## Snapshots

- The Snapshot button is enabled only while the surface is **live** and no snapshot is being encoded.
- It saves the current decoded frame as a JPEG at the stream's own resolution. This is the whole frame, never the zoomed part (see [digital zoom](ptz-and-digital-zoom.md#zoom-and-capture)). It may reflect buffering delay.
- A save dialog suggests a filename built from the camera name (made safe for filenames) and the local date and time.
- A pending snapshot (encoding, or its save dialog open) is cancelled when the stream stops, reconnects or the surface closes. Feed windows do this today; tiles today cancel only on close (**New**: tiles cancel on stop and reconnect too).
- The save dialog is titled `Save Snapshot`. Encoding failures show a dialog titled `Could not capture snapshot`; write failures and a dismissed destination show `Could not save snapshot`, each with the reason.

## Recording

Recording remuxes the stream to a `.mkv` without re-encoding. Each surface records its own stream: a tile records the lowest-resolution profile, the expanded view and feed window the selected one.

| Recording state | Record button icon | Tooltip | Enabled |
| --- | --- | --- | --- |
| idle | record (circle) | `Start Recording` | only while the surface is live |
| choosing | record | `Start Recording` | no, while the save dialog is open |
| starting | record | `Starting Recording…` | no |
| recording | stop | `Stop Recording` | yes |
| saving | stop | `Saving Recording…` | no |

The button is tinted red in starting, recording and saving.

- Pressing the button while idle opens a save dialog titled `Save Recording`, confirm label `Start Recording`, cancel label `Cancel`. The destination is chosen for each clip and is never stored with the camera.
- The destination is validated before recording starts. A bad destination, a missing stream or a start failure shows a dialog titled `Could not record camera feed` with the reason.
- starting becomes recording when the recorder reports its first data. A failure at any time ends the recording and shows the same dialog.
- Pressing Stop moves to saving until the file is finalized, then idle.
- **A recording is independent of the picture.** It continues when the tile is stopped, paused, or has its stream closed because an expanded view or feed window opened. It ends when the surface closes (tile removed, library reload, expanded view left, feed window closed, window closed) or on failure. On surface close the recording is stopped and finalized in the background; a failure is reported over the window the surface belonged to (the main window for a feed window).
- The process MUST stay alive until every recording being saved is finalized, even after all windows are closed (the GTK app holds the application open). Closing a window does not ask for confirmation.
- Clips start at the next usable keyframe and have no pre-event buffer.

**New: recording marker.** While a surface is in starting, recording or saving, the surface shows a small red dot beside the camera name (tile, expanded view and feed window), with the accessible label `Recording`. The sidebar row of the camera shows the same dot when any of its surfaces is recording. The record button keeps its red tint while recording, but the dot means a recording is visible even if the button is covered by something else.

## Re-reading the whole picture

For reviewers: a tile for one camera can be, at once, in one stream state, one recording state, with its PTZ toggle on or off and its zoom at some value. These axes are independent except where this spec ties them: the PTZ toggle turns off only for the events in its [deactivation](ptz-and-digital-zoom.md#deactivation) list (stopping, pausing or reconnecting the stream is not one of them); zoom resets only for the events in its [reset](ptz-and-digital-zoom.md#reset) list; recording survives stream state changes but not surface close.
