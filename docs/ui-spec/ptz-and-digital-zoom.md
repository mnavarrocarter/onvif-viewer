# PTZ toggle and digital zoom

Each tile, the expanded view and each feed window has one **PTZ toggle** button. When it is on, the surface captures keyboard and mouse input for two independent features:

- **Pan/tilt** (arrow keys): moves the real camera through ONVIF. Exists today.
- **Digital zoom** (mouse wheel, `+`, `-`, `0`, drag): magnifies the picture on screen. **New.** It is **video only**: it MUST NOT call the camera's PTZ API (no ONVIF zoom, no absolute or relative move, no preset) and MUST NOT change what is streamed or recorded.

The two never interfere: arrow keys never pan the zoomed picture and zoom inputs never move the camera.

## Toggle states

The toggle is a toggle button with a directional-arrows icon. Whether it can be switched on, and whether it captures the arrow keys once on, depends on the pan/tilt link state; digital zoom does not depend on it.

| Pan/tilt state | Toggle enabled | Arrow keys captured when on | Tooltip |
| --- | --- | --- | --- |
| Checking support | yes | no | `Checking pan/tilt support…` |
| Could not start the check | yes | no | `Could not check pan/tilt support` |
| Supported | yes | yes | `Enable arrow-key pan and tilt` |
| Not supported by this profile | yes | no | `Digital zoom (pan and tilt are not supported for this profile)` |
| Camera link lost, reconnecting | yes | no | `Lost the connection to the camera; reconnecting pan and tilt…` |
| Failed (a move was refused, or the pan/tilt worker ended) | yes | no | `Pan and tilt are unavailable after an error` |
| The pan/tilt worker could not start | yes | no | `Could not start the pan/tilt worker` |
| No profile to control | no | no | `Pan and tilt are not available for this camera` |

Support is checked with ONVIF, once per target (camera and profile), without blocking the UI. The tile's target is its lowest-resolution profile; the expanded view and feed windows use the profile they play.

**Changes from today.** The toggle is disabled today in every row above except Supported. That would leave cameras without PTZ, the ones that benefit most from digital zoom, with no way to zoom. So with this spec the toggle stays enabled in all those rows and only the arrow-key part is withheld; the tooltips of the rows other than Supported are the old texts, with `Digital zoom (...)` added for the unsupported case. Also, a refused move or lost link no longer turns the toggle off (see [Deactivation](#deactivation)).

Another viewer holding the camera (the lease, see below) is not a state: it only shows the toast or dialog `Another viewer controls this camera. Pan and tilt start once it stops.`; the toggle stays as it was and movement starts when the lease is free.

The toggle is off when a surface is created. Its state is not persisted.

## Exclusivity

- At most one tile's toggle is on at a time. Turning one on turns the others off.
- The expanded view and feed windows each have their own toggle, independent of tiles and of each other, but only the window that is active receives input, so effectively one is on.
- Across applications, the camera accepts one controller at a time. A lease per camera (today in the GTK app, shared with its LAN viewer) allows one controller at a time: if another viewer (another app instance or the LAN web viewer) holds the lease, the move waits and the user gets `Another viewer controls this camera. Pan and tilt start once it stops.` (toast on tiles, dialog elsewhere). This does not affect digital zoom.

## Deactivation

The toggle turns **off** (and any pan/tilt movement stops at once) when:

1. The window that holds the surface stops being the active window.
2. The keyboard focus leaves the surface's input area: a popover, menu, dialog or text field takes focus; or, on the main window, the focus moves to the sidebar. The input area is the surface's video and its toolbar buttons. (**New**: today the toggle also turns off when focus moves anywhere outside the grid, header buttons included, and feed windows have no focus rule, only window deactivation.) Clicking the video, moving focus between toolbar buttons or onto a slider, using a header-bar button, `F9` and the Full Screen toggle do not count as leaving. (A slider with focus keeps the toggle on but suspends key capture, see below.)
3. Another tile's toggle turns on, or the Grid page is hidden (this turns off every tile's toggle).
4. The camera is removed, or any saved change to it differs from before (rename included; the tile's control is reconfigured). The zoom is not reset by this unless the stream also reconnects (rule 2 of [Reset](#reset)).
5. Any expanded view or feed window opens (every tile's toggle turns off, not only its camera's). The new view's own toggle starts off.
6. The surface changes profile, or leaves/closes.
7. The user turns it off.

On "off", held direction keys are forgotten. A key released while the toggle was already off is ignored.

Turning the toggle off does **not** reset the zoom level or pan; see [Reset](#reset).

**Pan/tilt problems do not deactivate.** When pan/tilt is found unsupported, a move is refused, or the camera link is lost, the toggle stays as the user left it, movement stops at once, the row of [Toggle states](#toggle-states) applies, and arrow keys stop being captured (they keep their normal meaning). Digital zoom keeps working. (Today these cases turn the toggle off.)

## Keyboard capture

While the toggle is on and the surface's window is active and holds the keyboard focus inside the surface's input area (on the main window: the grid, not a popover, the sidebar or a dialog), the following keys are **captured**: they act and are not passed on to the app (for example, they do not move the focus between tiles).

| Key | Action |
| --- | --- |
| Left, Right, Up, Down | Pan/tilt (only when pan/tilt is supported and confirmed) |
| `+`, `=`, numpad `+` | Zoom in one step |
| `-`, numpad `-` | Zoom out one step |
| `0`, numpad `0` | Reset zoom to 1× |

`=` is accepted because it is the unshifted `+` key on common layouts. Key repeat applies to zoom (each repeat is one step). Keys match the character the layout produces, not the physical key (on AZERTY `0` needs Shift, and that is fine). A focused slider or text field keeps the arrow keys, `+`, `-` and `0` for itself while it has focus (key capture is suspended, the toggle stays on); a focused button does not keep them, but `Space` and `Enter` always activate the focused button. Other keys pass through. Modified keys (Ctrl, Alt, Cmd held; AltGr, which some systems report as Ctrl+Alt, does not count when it produces the character) pass through and do not zoom, so shortcuts such as `Ctrl+=` page zoom are never stolen. Shift is allowed (it is how `+` is typed on most layouts).

When the toggle is off, none of these keys is captured.

### Pan/tilt (current, unchanged)

- Pressing an arrow key starts movement; releasing it stops it. Opposite keys held together cancel each other on that axis; two perpendicular keys move diagonally.
- Normalised velocity is ±0.5 on each axis (the camera's scale; Right = +x, Up = +y).
- The app renews the movement every 500 ms while a key is held, and the stop request waits up to 3 s when leaving a camera. The ONVIF move carries a short timeout so a camera whose connection fails stops by itself; cameras must honour it.
- Pan/tilt uses the lowest-resolution profile on tiles and the viewed profile in the expanded view and feed windows.
- A move the camera refuses stops the camera, puts the toggle in the Failed state until its target changes, and reports the error. A network failure puts it in the link-lost state and reconnects the link in the background (backoff 1 s to 30 s), returning to Supported when the link is back. A held key at that moment is forgotten: the user must press it again.

## Digital zoom

### Model

Each surface has its own **zoom state**: a zoom factor `z` and a view centre `(cx, cy)` in normalised video coordinates (`0..1` on each axis of the *whole frame*; `(0.5, 0.5)` is the middle). The visible part of the frame is the rectangle of size `1/z × 1/z` of the frame centred on `(cx, cy)`. The state is in memory only: not saved with the camera, not shared between surfaces, not synced to the core.

- `z` ranges from **1.0** (fit; no zoom, the default) to **8.0**. It is clamped to the range after every change.
- The centre is clamped after every change so the visible rectangle stays inside the frame: `1/(2z) ≤ cx ≤ 1 − 1/(2z)` and the same for `cy`. At `z = 1` the centre is `(0.5, 0.5)`.
- **Snapping.** After a change, a `z` below 1.05 becomes exactly 1.0 and the centre `(0.5, 0.5)`.
- The magnified picture is clipped to the picture's own rectangle (the aspect-fit video area). The letterbox bars do not fill with zoomed picture, and the picture keeps its aspect ratio: zoom scales both axes equally.
- The zoomed picture is a display crop of the stream already being decoded. The stream, its profile, bitrate and the camera are not touched. Frontends SHOULD scale on the GPU from the decoded frame; they MUST NOT re-request a different profile to get a sharper zoom.

### Inputs (only while the toggle is on)

All zoom inputs require the toggle on, except `Reset Zoom`.

| Input | Effect |
| --- | --- |
| Mouse wheel / trackpad scroll over the picture area (not over toolbar controls, which take the wheel themselves) | Zoom in when scrolling up (away from the user), out when scrolling down, around the **pointer position** |
| `+` / `=` / numpad `+` | Zoom in around the **centre of the visible rectangle** |
| `-` / numpad `-` | Zoom out around the centre of the visible rectangle |
| `0` / numpad `0` | Reset: `z = 1`, centre `(0.5, 0.5)` |
| Primary-button drag over the video (while `z > 1`) | Pan the picture |
| Pinch (trackpad, touch), if the platform reports it | Zoom around the pinch centre by the gesture's scale factor; the 1–8 clamp and the 1.05 snap apply |
| Click on the zoom indicator | Reset (also works with the toggle off) |

Wheel input with a modifier key held (Ctrl, Alt, Cmd) and horizontal scrolling are ignored by zoom and pass through. The wheel over the zoom badge acts on the picture. Natural-scroll settings are the user's: "up" is the direction the platform reports as "scroll up" after its own inversion rules, as for any other scroll view.

**Step.** One step multiplies or divides `z` by **1.25**. The wheel uses the same step per notch: a *notch* is one discrete wheel click, or 40 logical pixels of smooth scrolling accumulated (frontends MAY expose finer smoothing, but one notch MUST equal one step so that all frontends reach the same levels from the same input). Smooth scrolling accumulates: the remainder below one notch carries over, is dropped when the direction reverses, and is dropped after 500 ms without input. From 1× a user reaches 8× after 10 notches (1.25¹⁰ ≈ 9.3, clamped to 8).

**Zoom around a point.** Let `p` be the anchor in normalised frame coordinates before the change (the pointer, or the visible rectangle's centre). The anchor `p = c + (u − 0.5) / z`, with `u` the pointer's position inside the picture rectangle from 0 to 1 per axis (clamped to it). The picture point under the anchor stays under the anchor: the new centre is `c' = p − (p − c) × (z / z')`, then the clamp applies. The picture rectangle is the aspect-fit area of the frame; when no frame exists (stopped, paused, connecting) it is the aspect-fit area of the camera's declared ratio (16:9 when unknown). When the pointer is over the letterbox bars, use the nearest point of the picture rectangle. When the pointer's position is unknown (a key press), use the centre.

**Drag pan.** Dragging by `(dx, dy)` screen pixels moves the centre by `(−dx, −dy) / (fit_size × z)` in normalised units per axis (`dx / (fit_w × z)`, `dy / (fit_h × z)`), where `fit_w`, `fit_h` are the aspect-fit picture rectangle's width and height in pixels at 1×, so the picture follows the pointer, then clamps. A press that moves by 4 or fewer logical pixels before release is a click, not a drag, and does nothing (see below). While panning the cursor SHOULD be a grabbing hand; while `z > 1` and the toggle is on it SHOULD be an open hand over the video. Releasing the button ends it. Losing the pointer grab (focus loss, window deactivation) ends it.

**At the limits.** Zooming in at 8× or out at 1× does nothing and gives no error. Wheel input at 1× while zooming out does not scroll the grid; the toggle owning the wheel is steady.

### Interaction with clicks

- On a tile whose toggle is **on**, a click on its video does **not** open the expanded view. Turn the toggle off or use the Expand button.
- On a tile whose toggle is **off**, nothing changed: a click opens the expanded view, the wheel scrolls the grid.
- In the expanded view and feed windows a click never does anything.

### Zoom indicator

While `z > 1` the surface shows a small badge button over the top right corner of the picture (on tiles too; tiles have no free slot in their control row), text `<z>×` with `z` rounded half up to one decimal (`1.3×` for 1.25, `2.5×`; no trailing `.0`: `2×`), tooltip and accessible label `Reset Zoom`. Pressing it resets (see below). It is also shown while the toggle is off and `z > 1`, so a zoomed picture is never "stuck" with no way back.

While the toggle is off and `z > 1`, wheel, `+`, `-`, `0` and drag are not captured (the grid scrolls, keys pass through), and the picture stays at its zoom and position.

### Reset

Zoom state returns to `z = 1`, centre `(0.5, 0.5)` on:

1. The user presses `0` (toggle on) or the zoom indicator.
2. The surface switches (profile change or any saved change to the camera, see [feed-window.md](feed-window.md#profile-menu-and-profile-changes)), or, for a tile, the camera is edited so that its stream reconnects. The frame may have a new size or aspect ratio, so the old crop no longer means anything.
3. The surface closes: the expanded view is left, a feed window closes, the tile is removed, or the app quits. A new surface never starts zoomed, and re-expanding the same camera starts at 1×.
4. The tile's camera is removed and re-added (a new tile).

Zoom state is **kept** when:

- The toggle turns off, for any reason (including the window going inactive), and later on again.
- The stream stops, is paused out of view, errors, or reconnects (the status text shows over the zoomed picture area; the zoom applies again to the next frame). A stopped tile can still be zoomed and panned and shows no picture.
- The window is resized, the sidebar is toggled, the grid is relaid out or the window is made OS-full-screen. The state is in normalised coordinates, so these only change the pixel size.
- An expanded view is opened or closed for the same camera. The tile's zoom and the expanded view's zoom are separate.

### Zoom and capture

Snapshots and recordings use the full stream, never the zoomed crop. The snapshot of a zoomed surface is the whole frame at stream resolution. No UI warns about this.

### Errors

Digital zoom has no failure modes visible to the user. Pan/tilt errors keep their current presentation: a toast on a tile, the dialog `Could not control camera` in the expanded view and feed windows.

## Edge cases checklist

For implementers and reviewers:

1. Wheel over a tile with toggle off: grid scrolls, no zoom.
2. Wheel over a tile with toggle on at `z = 1`, scrolling down: nothing happens, the grid does not scroll.
3. `+` with two tiles, only tile B's toggle on: only B zooms.
4. Toggle on, drag at `z = 1`: nothing (there is nothing to pan; the drag is not a click either).
5. Toggle on, `z = 3`, user presses Alt+Tab: toggle off, `z` stays 3, indicator `3×` visible, Reset works.
6. Camera without PTZ: toggle on, arrow keys pass through (tile focus moves as usual), zoom works.
7. Camera with PTZ and toggle on at `z = 2`: Left arrow pans the real camera, the picture stays at its crop; the video at the crop moves because the camera moved.
8. Profile switch in a feed window at `z = 4`: zoom resets, the toggle turns off.
9. Zoom, then Stop on the tile: the picture clears, zoom stays, Play shows the stream again zoomed.
10. Recording while zoomed: the file shows the whole picture.
11. Arrow keys while a volume slider has focus and the toggle is on: the slider moves, the camera does not.
12. Audible tile behind the expanded view: keeps playing; its toggle is off.
