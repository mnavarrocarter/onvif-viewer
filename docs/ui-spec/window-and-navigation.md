# Window and navigation

## Main window

**Current.** One main window titled `ONVIF Viewer`, default size 900 × 600. A header bar has an **Add Camera** button on the left (visible only when the library has at least one camera, disabled while the library loads) and a main menu button on the right (`LAN Web Viewer` where the build includes it, `About ONVIF Viewer`).

**New.** The header bar also has a sidebar toggle button at its left edge, then (on the Expanded page) the Back button, then Add Camera, which stays visible on the Expanded page. The expanded view's packet-drop indicator sits at the right end of the camera view's toolbar row instead of the title bar (the title bar there keeps the main menu). While the expanded view is showing, the header title area shows the camera name and the profile subtitle as in the [feed window](feed-window.md#title-bar).

### Pages

The content area shows exactly one page.

| Page | When | Content |
| --- | --- | --- |
| Loading | While the library loads, and after a failed load | Label `Loading camera library…`. On failure the label shows the error and a **Retry** button is enabled; Retry reloads. All tiles, streams, PTZ and recordings are closed before this page shows. |
| Empty | Library loaded with no cameras | Status page `No Cameras` / `Add a camera to start viewing its video.` with an **Add Camera** button. |
| Grid | Library has cameras | The tile grid. |
| Expanded | **New.** The user expanded a camera | The expanded view of one camera. Only reachable from the Grid page. |

Toasts (transient messages) appear over the content area. Errors from PTZ on a tile and from library changes use toasts.

## Collapsible sidebar (New)

The sidebar lists the cameras and lets the user move between them without going back to the grid.

### Contents

1. A first row **All Cameras**. Selecting it shows the Grid page (leaving the expanded view if it is showing). It is highlighted while the Grid page is showing.
2. One row per camera, in library order. A row shows the camera name (truncated at the end with an ellipsis, full name in a tooltip) and, to its right, a status dot for the camera's tile and a recording dot (see [Row indicators](#row-indicators)). The row of the camera shown in the expanded view is highlighted.
3. Nothing else. Add Camera, settings and the menu stay in the header and on tiles.

The sidebar is hidden on the Loading and Empty pages and its toggle is disabled there. It appears again when the Grid page shows.

### Row behaviour

- **Activate a camera row** (click, tap, Enter or Space on a focused row): same as clicking that camera's tile. From the Grid page it opens the expanded view; from the expanded view it switches the expanded view to that camera. Activating the row of the camera already expanded does nothing, except that it still collapses an overlay sidebar.
- A row is a normal focusable list item. Up and Down move between rows when the sidebar has focus (arrow keys are only PTZ keys when a PTZ toggle is on and the focus is in the content area; see [PTZ keys](ptz-and-digital-zoom.md#keyboard-capture)).
- Right-click, long press or the context-menu key on a row MAY offer `Camera Settings`, opening the same dialog as the tile's settings button. If offered, it follows the same busy rule as the tile (`Wait for the camera change to finish.` toast).
- The sidebar has no drag-to-reorder, no search and no groups.

### Row indicators

The status dot maps the tile's state (see [tile states](tiles-and-states.md#states)):

| Tile (or open view) state | Dot |
| --- | --- |
| live | green |
| connecting, reconnecting | amber |
| error | red |
| stopped, paused out of view | grey (accessible labels `Stopped`, `Paused`) |

A tile showing `Invalid address` or `Password needed` (see [tiles](tiles-and-states.md#tile-title)) shows a red dot. A red recording dot is added while any surface of that camera is recording, starting or saving. While a view (expanded or feed window) of the camera is open its tile is stopped by design, so the dot follows that view's stream state instead (live, connecting, reconnecting, or error when it shows a failure that retrying cannot fix); with several views open the first-opened still-open view counts. A frontend MUST NOT rely on colour alone: each dot has an accessible label (`Live`, `Connecting`, `Reconnecting`, `Error`, `Stopped`, `Recording`).

### Showing and hiding

- The sidebar is **expanded** or **collapsed**. Collapsed means fully hidden (zero width); there is no icon rail.
- Expanded width is 240, fixed (no drag to resize). The content area takes the rest.
- Toggle with the header button, with `F9`, and with any extra platform-conventional shortcut the frontend wants (for example `⌃⌘S` on macOS). `F9` MUST work on every platform. The toggle button's tooltip is `Show Sidebar` or `Hide Sidebar` for the action it would do.
- The first launch shows the sidebar expanded. The choice is remembered between launches as a per-user UI preference stored by the frontend (not in the camera library, and not shared between frontends or machines).
- **Narrow windows.** When the window is narrower than 640, the sidebar does not push the content: it overlays the left edge of the content area on top of it, and the content area keeps the full window width. In this mode activating a camera row or All Cameras collapses the sidebar again, and clicking the content outside the sidebar or pressing `Esc` collapses it. Crossing the 640 threshold while resizing switches between pushing and overlay mode without changing whether the sidebar is expanded. A window that starts narrower than 640 starts in overlay mode and collapsed, whatever the saved preference.
- Auto-collapsing an overlay sidebar is not written to the saved preference. If the window is widened above 640 while the overlay is open, it stays expanded and becomes a pushing sidebar. `F9` does nothing on the Loading and Empty pages and while OS full screen hides the sidebar.
- When pushing, the grid layout (below) uses the content width, that is the window width minus the sidebar. Showing or hiding the sidebar relayouts the grid at once; running streams are not interrupted by relayout.
- Collapsing the sidebar while it holds the keyboard focus moves the focus to the content area.

## Tile grid

**Current.** A scrolling grid of tiles, one per camera. Cameras appear in library order, newest at the end.

### Layout

The layout is computed from the content area's size, the camera count and the *smallest* aspect ratio (width ÷ height) among all cameras, where each camera's ratio comes from its lowest-resolution profile and is 16:9 when the size is unknown. It is clamped to 0.0001–10000. Constants:

| Constant | Value |
| --- | --- |
| Grid margin (all sides) | 24 |
| Gap between tiles | 18 |
| Padding around each tile | 12 |
| Minimum tile width | 320 |
| Maximum columns | 4 |

Algorithm, per column count `c` from 1 to `min(count, 4)` (a count of 0 counts as 1):

1. `width = content width − 2×24`, `height = content height − 2×24` (each at least 1).
2. `rows = ceil(count / c)`.
3. `cell_w = (width − (c−1)×18) / c − 12`, `cell_h = (height − (rows−1)×18) / rows − 12`.
4. `tile_w = min(cell_w, cell_h × ratio)`.
5. `c` is a candidate when `tile_w ≥ 320`. Pick the candidate with the largest `tile_w` (the first wins a tie, so fewer columns).

If there is no candidate, use `columns = min(floor((width + 18) / (320 + 12 + 18)), 4)` with a minimum of 1, and let the grid scroll vertically.

The grid is centred horizontally. Each tile keeps its own camera's aspect ratio (16:9 default) and never distorts video: the picture is letterboxed inside its tile. A tile is never smaller than 320 × 180.

### Visibility

**Current.** A tile out of view (scrolled away, or the window minimized or suspended) is *hidden*. A playing hidden tile whose sound cannot be heard stops streaming after 10 seconds and shows `Paused while out of view`; it reconnects when it is seen again. See [tiles-and-states.md](tiles-and-states.md#paused-out-of-view). A tile counts as visible when its bounds cannot be measured.

**New.** A tile also counts as hidden while the Expanded page is showing, because the grid is not on screen. The same 10 second grace and audibility rule apply, so an audible tile keeps playing (and its sound keeps playing) behind the expanded view: this is intended. Every tile's PTZ toggle turns off when the Grid page is hidden. (A camera's own tile stream is already stopped while its expanded view is open; see below.)

### Mouse and keyboard

- **Click** on a tile's video area (today a plain release of the primary button; **New**: press and release moving no more than 4, so a drag is not a click): open the [expanded view](#expanded-view-new) for that camera. Clicks on the tile's control buttons never open it.
- **Changes from today.** Today the click opens a feed window, also while the PTZ toggle is on. **Exception (New).** While that tile's PTZ toggle is on, a click on its video does nothing: the toggle is used for digital zoom and pan there, and an accidental click must not drop the zoom. Use the Expand button (below) or turn the toggle off first. See [ptz-and-digital-zoom.md](ptz-and-digital-zoom.md#interaction-with-clicks).
- **New.** Each tile is a keyboard focus stop (today there is no keyboard way to open a feed). `Enter` or `Space` on the focused tile does what a click does (so nothing while its PTZ toggle is on; the Expand button still works). Tab order follows the grid order, then the tile's own buttons.
- Mouse wheel scrolls the grid, except over the video of a tile whose PTZ toggle is on, where it zooms that tile. Over the tile's control row the wheel belongs to the control under the pointer (the volume slider adjusts, other controls scroll the grid).

## Expanded view (New)

Clicking a tile (or activating its sidebar row, pressing Enter on it, or its Expand button) shows that camera in the **expanded view**: the camera view fills the whole content area (everything except header and sidebar). It is the "click a tile for full screen" behaviour. It is in-window: the application window is not made OS-full-screen by it.

### What it shows

It is a [camera view](feed-window.md): video with the selected profile, status overlay with Retry, packet-drop indicator, and the same toolbar as the feed window. Its header title and subtitle are the camera name and `Model • Profile`. In addition the toolbar has:

- **Full Screen** toggle (tooltip `Full Screen` / `Exit Full Screen`): makes the main window OS-full-screen; `F11` does the same (macOS: `⌃⌘F`). In OS full screen the header bar and sidebar are hidden, and the toolbar auto-hides after 3 seconds without pointer movement or key input and shows again on pointer movement or any key. Leaving OS full screen restores the previous sidebar and header state.
- **Open in New Window** (tooltip `Open in New Window`): opens a [feed window](feed-window.md) for the same camera and profile and leaves the expanded view (the Grid page shows again).
- **Back** (header, left; tooltip `Back to Grid`): leaves the expanded view.

### Rules

1. Only one camera can be expanded at a time. Opening another (through the sidebar) replaces it, as if the first had been left. If the expanded view is recording, the `Stop recording?` confirmation of rule 4 comes first, before anything opens or closes; Cancel opens nothing.
2. **Order.** When switching from one view to another (sidebar row, Open in New Window), the new view is opened *before* the old one is closed, so a camera that still has an open view never has its tile resume and stop again. The old camera's tile resumes only after its last view closes, and then it resumes as *hidden* while the Grid page is not showing: it reconnects only when the grid is next shown.
3. **Streams.** Opening the expanded view applies the same rule as opening a feed window: if this is the first open view of the camera (expanded or feed windows), the tile's stream is stopped, the tile remembers whether it was playing, and the tile's play button is disabled. Closing the last open view of the camera restores the tile's play button and resumes the stream if it was playing, unless the camera was removed or the app is shutting down. The expanded view then connects its own stream with the selected profile and starts it immediately, unmuted at full volume, like a feed window.
4. **Leaving.** Esc, Back, All Cameras in the sidebar, or the camera being removed leaves the expanded view. While the expanded view is recording, leaving by Esc, Back, All Cameras, a sidebar camera row or Open in New Window first asks for confirmation: a dialog titled `Stop recording?` with the text `Leaving stops the recording and saves the file.` and buttons `Stop Recording and Leave` and `Cancel`. Cancel stays. The camera being removed and the window closing do not ask. Leaving stops its stream, stops and finalizes its recording in the background (a failure is reported with the dialog `Could not record camera feed` over the main window), turns its PTZ toggle off (stopping movement), discards unsaved snapshot state and drops its [zoom state](ptz-and-digital-zoom.md#reset).
5. **Esc order.** `Esc` acts on the first thing that applies: close an open popover, menu or dialog; collapse an overlay sidebar; leave OS full screen; leave the expanded view. On the Grid page, in a feed window and anywhere else `Esc` closes only popovers, menus and dialogs. Leaving the expanded view by any other means (camera removed, reload, window close) also leaves OS full screen.
6. **Camera changes.** After any saved change to the camera (including a rename), the expanded view switches like a feed window does (see [feed-window.md](feed-window.md#profile-menu-and-profile-changes)). If the camera is removed, the expanded view closes and the Grid page shows, or the Empty page when it was the last camera.
7. **Library reload.** The Loading page shows only at startup and on Retry, when no view is open. A reload after a failed change shows no Loading page: the expanded view stays open if its camera still exists (and switches if the camera differs, per rule 6) and closes if the camera is gone.
8. The main window closing leaves the expanded view as in rule 4 (without confirmation) and then shuts the app down as today.

### Changes from today

Today clicking a tile opens a **feed window** and the grid stays on screen. With this spec, clicking a tile opens the expanded view, and a feed window opens only through **Open in New Window** (expanded view) or the tile's `Open in Window` item in its profile menu. Everything else about feed windows is unchanged.

## Keyboard shortcuts

| Keys | Where | Action |
| --- | --- | --- |
| `F9` | Main window | Toggle the sidebar (New) |
| `F11` | Main window, Expanded page | Toggle OS full screen (New) |
| `Esc` | Main window | See Esc order above (New) |
| `Enter`, `Space` | Focused tile (toggle off) or sidebar row | Open or switch the expanded view (New) |
| Arrow keys | Surface with its PTZ toggle on | Pan and tilt the camera. See [ptz-and-digital-zoom.md](ptz-and-digital-zoom.md) |
| `+`, `=`, `-`, `0` | Surface with its PTZ toggle on | Digital zoom in, out, reset (New) |

Shortcuts MUST NOT fire while a text field, dialog or popover has the keyboard focus, except `Esc`, which closes them.
