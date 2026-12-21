# Feed window and the camera view

A **feed window** is a separate, non-modal window showing one camera. The expanded view in [window-and-navigation.md](window-and-navigation.md#expanded-view-new) is the same camera view embedded in the main window. Everything in this file applies to both unless it says "feed window only".

## Opening and lifetime

**Current.**

- A feed window belongs to the main window as its parent and is destroyed with it. It is not modal, so the main window stays usable.
- Several feed windows can be open for one camera, and for several cameras.
- It connects to the camera as soon as it opens (the expanded view does too). It plays the camera's selected profile and starts unmuted at full volume.
- While at least one feed window of a camera is open (**New**: or its expanded view), the camera's tile does not stream and its Play button is disabled. When the last one closes the tile resumes if it was playing before they opened. See [stream rules](window-and-navigation.md#rules).
- Closing the window stops its stream, finalizes its recording in the background, stops pan/tilt and drops the window's zoom state.
- Removing the camera or closing the main window closes its feed windows. The Loading page (startup or Retry) only shows while no view is open. A reload after a failed change is silent: views of cameras that still exist stay open and switch if the camera differs; views of removed cameras close.

**New.** Feed windows are opened from the expanded view's **Open in New Window** and the tile's `Open in Window` menu item (a plain click on a tile now opens the expanded view). Opening a feed window while the camera is expanded opens the feed window and then leaves the expanded view (see the order rule in [window-and-navigation.md](window-and-navigation.md#rules)).

## Title bar

- Title: the camera name. Subtitle: the camera's model and the playing profile's name joined by ` • `, leaving out an empty part (`Model • Main Stream`, `Main Stream`, or nothing).
- The subtitle shows the profile that was actually connected, which can differ from the saved selection (see [selected profile](README.md#vocabulary)).
- The packet-drop indicator sits at the right end of the title bar (see below).

## Size

A new feed window sizes its video area to the profile's aspect ratio within a 900 × 560 box, exactly:

1. If either dimension is unknown or zero: 896 × 504.
2. Otherwise reduce `width:height` by their greatest common divisor to `rw:rh`, let `scale = min(900 div rw, 560 div rh)` (integer division). When `scale > 0` the video area is `rw×scale` by `rh×scale`.
3. When `scale` is 0 (the reduced ratio does not fit as whole multiples), scale to fit the box: if `width × 560 ≥ height × 900` the width is 900 and the height `round(height × 900 / width)` (minimum 1); otherwise the height is 560 and the width `round(width × 560 / height)` (minimum 1).
4. The window's default height is that plus the title bar height.

Windows are freely resizable afterwards. Video stays undistorted and is letterboxed; a frontend cannot always lock the window to the ratio (Wayland compositors decide), so it MUST NOT try to distort or crop to fill. The expanded view fills its content area the same way and letterboxes.

## Toolbar

An always-visible control row along the bottom of the video, left to right:

| Control | Tooltip | Notes |
| --- | --- | --- |
| Mute | `Mute` / `Unmute` | Toggle; starts unmuted; tooltip names the action. |
| Volume | `Volume` | Slider 0–1, step 0.01, starts at 1, expands to fill the free width. |
| PTZ toggle | see [PTZ tooltips](ptz-and-digital-zoom.md#toggle-states) | Right after the volume slider. |
| Snapshot | `Take Snapshot` | As on tiles. |
| Record | as on tiles | As on tiles; records the surface's stream. |
| Profile menu | `Select Profile` | Popover with one row per profile, a `✓` on the playing one, or `No profiles available`. |
| (Zoom indicator) | `Reset Zoom` | New. Not in the toolbar: a badge at the top right of the video. See [ptz-and-digital-zoom.md](ptz-and-digital-zoom.md#zoom-indicator). Shown only while zoomed. |

The expanded view adds Full Screen, Open in New Window and Back as described in [window-and-navigation.md](window-and-navigation.md#what-it-shows).

There is no Play/Stop button: closing the window is how a feed window stops.

## Profile menu and profile changes

- Choosing a profile closes the menu. Choosing the one already playing does nothing.
- A different choice is saved as the camera's selected profile (a save error shows as a toast on the main window). Saving changes the library, and the library's change notification reaches **every** open feed window and expanded view of that camera, so they all switch.
- A switching view does the following, in this order: turn PTZ off and stop movement, cancel any pending snapshot, close the stream, reset backoff, clear the picture, [reset zoom](ptz-and-digital-zoom.md#reset), update the title and the subtitle, re-check pan/tilt support for the new profile, and show `Connecting to camera…`. An active recording is **not** affected: it has its own connection to the camera, keeps the profile and credentials it started with, and continues until the user stops it or it fails.
- The tile's lowest-resolution stream is unaffected by profile choice.

The same switch happens after **any** saved change to the camera, even a rename: the GTK app re-applies the saved camera to every open view (so zoom resets and the PTZ toggle turns off). Frontends MUST do the same until a later spec revision narrows it.

## Status overlay

Centred over the video, a status label and, in two cases, a **Retry** button (pill style).

| Situation | Status text | Retry |
| --- | --- | --- |
| Connecting | `Connecting to camera…` | hidden |
| Live | hidden | hidden |
| Failed, will retry | `<reason>` newline `Reconnecting in <n> s…` | shown |
| Failed, cannot be fixed by retrying | the message | shown |
| Connection worker could not start | `Could not start the camera connection worker.` | shown |

**Retry** reconnects at once and resets the backoff. Feed windows and the expanded view otherwise follow the stream states and the reconnect timing in [tiles-and-states.md](tiles-and-states.md#states); they never enter *stopped* by themselves and never pause for being out of view.

## Packet-drop indicator

**Current.** A label at the right of the title bar, hidden by default, with the tooltip `RTP packets reported dropped by the jitter buffer; this does not measure camera delay.`

- It shows `Packets dropped: <n>` where `n` is the running total of packets the jitter buffer reported late or dropped for latency since the stream started.
- It is shown from the first report and hidden 5 s after the last one. Hiding it resets the total to 0.
- It is hidden whenever the stream is not live (reconnecting, connecting, closed) and the total resets when the stream stops.
- The count can be lower than the real number because reports are rate limited. It is not a measure of camera delay.
- Tiles do not show it.

Native pipelines that do not use a jitter buffer MAY report their own late or dropped frame count under the same label and rules, or omit the indicator; they MUST NOT show a different measure under this label.

## Errors from pan/tilt

In a feed window and the expanded view a pan/tilt failure shows a dialog titled `Could not control camera` with the reason and a `Close` response. On tiles the same text shows as a toast. See [ptz-and-digital-zoom.md](ptz-and-digital-zoom.md#errors).

## Keyboard

Arrow keys, `+`, `-`, `0` act on the surface's own PTZ toggle when it is on. A feed window receives these keys while it is the active window. The window deactivates its PTZ toggle when it stops being the active window.
