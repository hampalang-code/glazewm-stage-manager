# Architecture

> **Scope.** This document is the living specification for the parts of GlazeWM it
> describes. It currently covers the **Stage Manager** only; it was introduced together
> with that feature and is deliberately not a description of the whole window manager.
> When a change alters anything described here, update the affected section in the same
> commit. Names, defaults, limits and paths below must match the implementation and
> `resources/assets/sample-config.yaml`.

## Stage Manager

### 1. Purpose

The Stage Manager shows the *minimized* windows of the workspace currently displayed on
each monitor as a strip of app cards at a screen edge. A card groups all minimized windows
of one application — or of several applications the user grouped by dragging a card onto
the stage — shows up to three of them as stacked layers with the application icon at its
bottom-left corner. Each window has a still picture captured while it was displayed, so
the user can see and restore a minimized window (or all windows of a card) without
leaving the keyboard-driven tiling model.

- **Stage**: the workspace currently displayed on a monitor.
- **Card**: the minimized windows of one application, or of a **group** of applications, in
  a monitor's displayed workspace, shown in the strip. Keyed by its sorted application
  keys (`app_keys`: one entry for a single application, several for a group).
- **Group**: a set of at least two applications that share one card. Groups live only in
  memory (`AppGroups`), are created by dragging a card onto the stage, and lose an
  application when the user minimizes one of its windows (a stage switch's minimizes do
  not count). A group is removed by ungrouping or when one of its applications has no
  window in the tree anymore.
- **Layer**: one minimized window drawn inside a card. Up to three layers are drawn, back
  to front; layer 0 is the front layer (the most recently minimized window).
- **Minimize order**: the most-recently-minimized-first order of windows, kept in memory
  only. It orders the layers inside a card and the order in which several new
  cards are created, not the cards themselves.
- **Card slots**: the order of the cards in a strip, kept in memory per monitor
  (`StageManager.card_order`, `stage_manager::card_order`). A card keeps its
  slot: a stage switch exchanges a card with the stage (the cards it creates
  take the vacated slot), any other new card is appended, and a card that leaves
  without a successor is removed with the following cards moving up.
- **Live window**: a non-minimized window of a monitor's displayed workspace
  whose capture session keeps its still picture fresh — or a **live card**.
- **Live card**: a minimized window of a displayed workspace that is
  **cloaked** (hidden by the shell's cloak) instead of natively minimized,
  so it keeps rendering and its card updates live. Its WM state is
  `Minimized` like any card's; only the native side differs. Tracked by
  `StageManager` (`live_cards`), created by `stage_manager::live_card`.
- **Strip**: the region reserved at a monitor's screen edge that shows the cards.
  Only the visible cards' hit rectangles receive mouse input; every other point of
  the strip's overlay window passes clicks through to the window underneath (§4,
  *Input region*).
- **Snapshot**: the immutable description of what every strip shows, built on the WM
  thread from the container tree.
- **Intent**: a user action on a card (`SwitchToCard`, `CloseWindows`, `AddToStage` or
  `UngroupCard`), sent back to the WM thread where `apply_intent` runs it.
- **Presenter**: the pure state machine (hover, scroll, drag, animations) that turns
  snapshots, input and elapsed time into draw instructions and intents.
- **Still**: a card-sized GPU texture holding a window picture.
- **Entering window**: a `Tiling` or `Fullscreen` window that becomes visible on its
  monitor's displayed workspace from outside the stage (newly managed, restored from
  minimized, restored by a `focus`/`toggle-minimized` command). When it is managed or
  restored while already focused or in the OS foreground, the stage switches to it at
  once; otherwise it switches when the window receives focus (§3, *Automatic stage
  switch*).
- **Pending minimize**: a minimize the WM requested from the OS whose event has not
  arrived yet (at most 2 s). The window takes no part in the tiling layout and keeps
  its rect until the OS minimizes it, so a stage switch never shows the outgoing and
  the incoming windows sharing the screen (§3, *Stage switch*; §5).
- **Flight**: the picture of a window travelling for 220 ms between the window's
  frame on the stage and its card: into the card when the window is minimized, out
  of the card when it is restored (§3, *Flights*).

The feature is **opt-in** (`stage_manager.enabled`, default `false`) and requires
**Windows 10 version 2004 (build 19041) or newer** (Windows 10 and Windows 11). On
older Windows builds and on macOS the config is parsed but the feature stays off,
nothing is reserved, and a warning explains why. The gate is
`stage_capture::is_supported`: the registry build number (`CurrentBuildNumber`) must
be 19041 or newer and, where WinRT is available on the calling thread,
`GraphicsCaptureSession::IsSupported` must agree (it cannot be queried on the WM
thread, which has no COM apartment, so the build number alone decides there).
Windows Graphics Capture itself exists since Windows 10 1803;
`WDA_EXCLUDEFROMCAPTURE` since build 19041. Borderless capture
(`GraphicsCaptureAccess` / `SetIsBorderRequired`) exists only from build 20348
(Windows 10 version 2104, i.e. Windows Server 2022 / Windows 11): consumer
Windows 10 (builds 19041–19045) cannot disable the yellow capture indicator
border, so there the strip captures only cloaked live cards (whose border is not
visible) and forces `live_cards` on (§6, §8). Verified by hand on Windows 10 22H2
build 19045.6466: live cards keep updating while cloaked and show no border at
their original position.

Besides showing the minimized windows, the stage manager makes the stage follow the
user: a window that enters the stage becomes it (the other applications' windows are
minimized into their cards), and windows fly between the stage and their cards
instead of playing the OS minimize/restore animation.

### 2. Configuration

Top-level section of the user config (`ParsedConfig.stage_manager`), defined in
`packages/wm-common/src/parsed_config.rs` and documented in
`resources/assets/sample-config.yaml`:

| Key | Type | Default | Valid range | Meaning |
| --- | --- | --- | --- | --- |
| `enabled` | bool | `false` | — | Turns the Stage Manager on. |
| `side` | `left` \| `right` | `left` | — | Screen edge the strip is docked to. |
| `card_width` | int | `176` | 64–1024 | Width of a card in logical pixels; all other dimensions scale with it. |
| `max_cards` | int | unset | 1–20 | Maximum number of visible cards. When unset, as many cards as fit, at most 6. |
| `live_cards` | bool | `true` | — | Minimized windows become live cards (cloaked, still rendering) instead of being minimized natively. `false` keeps everything as it is without live cards. On Windows 10 (no borderless capture) this is forced on, because card previews require live cards. |

Cards are applications: the minimized windows of a monitor's displayed workspace are
grouped by the cached native process name (`process_name`). The only exception is a
**group** the user created by dragging a card onto the stage (§3); groups live in memory
only, so no configuration key controls the grouping. Out-of-range values are rejected
when the config file is read. Unknown keys are ignored, as everywhere else in the config.

### 3. Behaviour

All rules below are pure functions in `packages/wm/src/stage_manager/` and are covered by
unit tests at the module's interfaces.

**Which windows become cards** (`snapshot::build_snapshot`), per monitor:

- windows of the monitor's `displayed_workspace()` (tiling or non-tiling, found via
  `descendant_focus_order`), and
- whose `WindowState` is `Minimized`, regardless of the source (command, titlebar or
  taskbar button, floating window, startup-minimized window).

Minimized windows are grouped by application (`process_name` of the window's cached
native properties). All minimized windows of the same application in the workspace form
one card, unless the application belongs to a **group** (see below): then every minimized
window of all the group's applications forms one card together, regardless of their
application. Each card is a `CardSnapshot { app_keys, stage_app_keys, windows }`:
`app_keys` is the sorted list of the card's applications (one entry, the `process_name`,
for a single application; the applications of the group that currently have minimized
windows for a group card) and identifies the card for the presenter across snapshots;
`stage_app_keys` is
the sorted list of the card's stage — the whole group of a group card, including
applications whose windows are all visible, or the single application of a card that is
not in a group — and identifies the card's slot (*Order*); `windows` keeps every
minimized window of the card, most recently
minimized first, and the first window is the front layer. Every `CardWindowSnapshot`
carries the `app_key` of its own window.

**Groups.** Groups are kept in memory by `StageManager` (`groups::AppGroups`: a list of
sorted, pairwise disjoint application-key sets with at least two entries). A group is
created by dragging a card onto the stage (`AddToStage`, see below): the card's
`stage_app_keys` are grouped with every application that has a visible window in the
card's workspace, computed before the restores run (existing groups that contain any of
the applications are merged into it, so grouping is idempotent). An application **leaves
its group when the user minimizes one of its windows while another application of the
group has a non-minimized window in the same workspace** — the whole application, not just
the window, so the window's card is a plain single-app card again, and the group card
splits in place (the cards of its applications that have minimized windows take its
slot, *Order*); without such an
application (e.g. a window restored from the taskbar and minimized again while the rest
of its group is minimized) the group is kept. A minimize that belongs to a stage switch
never detaches: the windows a switch minimizes are recorded beforehand
(`StageManager::note_switch_minimized`, from the planned `SetMinimized` subjects) and the
first minimize of a recorded window keeps the groups (`StageManager::window_minimized`
consumes the recording; recordings expire after 10 s). A group is removed by ungrouping a
card (`UngroupCard`) or on the next `StageManager::sync` once one of its applications has
no window in the container tree anymore (`prune`). An application whose windows are all
visible **stays** in its group and rejoins the group card the next time one of its windows
is minimized; a group card only lists the applications of its group that currently have
minimized windows in `app_keys` (so the presenter treats a card whose application set
changed as a new card). Groups are not persisted: after a restart every card is a single
application again. There is no card-on-card grouping and no reordering.

**Order.** Cards keep their slots (`card_order::CardOrder`, per monitor, keyed by the
card's `stage_app_keys` so a group card keeps its slot while its `app_keys`
change):

- **Swap.** A stage switch that exchanges a card with the stage — a card click, or
  an OS-initiated restore of a card's window that switches the stage — hands the
  card's slot to the cards the switch creates for the applications it minimizes:
  the first one (in the order the switch minimizes them) into the slot, the others
  right after it, the following cards moving down. The vacated slot is recorded
  when the card's last minimized window returns to the stage
  (`StageManager::vacate_window_card`, before the card leaves) and filled as the
  new cards appear (`StageManager::expect_card_swap`; it stops waiting after
  `CARD_SWAP_TIMEOUT`, 2 s). A group card that splits — ungrouped from the menu,
  or an application minimized on its own (see *Groups*) — hands its slot to the
  cards it splits into the same way; so does a card grouped by a drag to the
  stage (the group card takes the dragged card's slot).
- **Append.** Any other new card (a manual minimize, the switch of a newly opened
  window) is appended at the end. Several cards created by one switch are
  appended or inserted oldest minimize first, i.e. in the order the switch
  minimized them; windows never recorded (e.g. already minimized at WM start) are
  the oldest and keep the focus order.
- **Compact.** A card that leaves without a successor (restored from the taskbar,
  Alt+Tab or `toggle-minimized`, or all its windows closed) is removed and the
  following cards move up.

The minimize order (`snapshot::MinimizeOrder`) lives in memory only
(`WmState.stage_manager`), is updated whenever a window becomes minimized
(`handle_window_minimized`), and is pruned on every sync to windows that are
still `WindowState::Minimized`; it orders the layers inside a card (most
recently minimized first; never-recorded windows after recorded ones in focus
order). The card slots live in memory only too: after a restart every card is
new again and the cards are appended in the tree's focus order.

**Card layers.** The presenter draws at most three layers per card (windows beyond the
first three stay in the snapshot and count for restore/close, but produce no drawing
ops). Depth `k` (0 = front, 1, 2) has:

- width and height `1 − 0.10·k` of the card size,
- centre shifted `k` stack steps upward, where a stack step is `0.08 × card height`
  (8.96 logical px at the default size),
- centre shifted `k × 1.4` stack steps towards the stage (left-docked: +x; mirrored for
  right-docked strips).

The front layer sits at the bottom of the slot box: `(slot.x, slot.y + slot_box −
card_height, card_width, card_height)`. Layers are emitted back to front (index 2, 1, 0),
each carrying its own window's `has_picture` and a `is_front` flag (true only for depth
0). Every layer is drawn with the card's tilt about its **own outer edge**, so a stack
fans out towards the stage.

**Group cards.** A group card is drawn like any other card from its windows: up to three
stacked layers in minimize order (whatever application they belong to), and one app icon
per application of the card that has minimized windows — at most three, at the front
window of each application, the front window's
application at the corner and every following one 62 % of an icon width further towards
the stage, drawn back to front so the first application's icon is on top. Its close
button and `Close all windows` close every window of every application of the card; a
click on it restores every window of the group and keeps the visible windows of every
application of the group (see *Stage switch*).

**Live windows.** The displayed workspace's non-minimized windows, in focus
order, plus its live cards (after the non-minimized windows); the runtime
keeps a live capture session for each so its still is ready when a window is
minimized and, for a live card, keeps its card updating. Cards and live
windows are the two halves of the displayed workspace's windows (a live card
is both).

**Live cards** (`stage_manager::live_card`, on while
`stage_manager.live_cards` is set and the strips run). A window minimized
into the strip keeps rendering: instead of being minimized natively it is
natively restored and **cloaked** (`NativeWindowWindowsExt::set_cloaked`),
so it is hidden but still composited and its capture session keeps
delivering frames. Everything else treats it as a minimized window: it is a
card layer, excluded from the tiling layout, in the minimize order, a
`focus_target_after_removal` candidate and so on.

- *Which minimizes become cloaks.* A WM-initiated minimize of a window of a
  displayed workspace (`SetMinimized` / `ToggleMinimized`, a stage switch):
  `update_window_state` cloaks the window, records the pending minimize
  (frame rect, sibling redraw) as before and converts the WM state to
  `Minimized` **at once**, because no OS minimize event will arrive; the
  bookkeeping the event would have done (`window_became_minimized`: minimize
  order, group detach rule, flight from the recorded frame rect, focus
  reassignment) runs synchronously. An OS-initiated minimize (title bar or
  taskbar button): `handle_window_minimized` converts the window through its
  event as before, then cloaks it and restores it natively **without
  activating it** (`NativeWindowWindowsExt::restore_without_activation`,
  `SW_SHOWNOACTIVATE`; cloak first, so nothing flashes). The restore must
  not activate the window: an activation made the still-cloaked window the
  OS foreground window, and the foreground event it fired is what
  `handle_window_focused` takes for an OS-initiated restore — on the real
  desktop the card came back as a window about 12 ms after the minimize
  (§8). Windows already minimized when live cards start (WM
  start, a config reload enabling them, unpause) are revived the same way,
  so every card behaves the same. Minimized windows of stowed workspaces are
  no cards and are minimized natively as before. When the shell cannot cloak
  a window, the WM falls back to the native minimize.
- *Restore and uncloak.* The WM state change to `Tiling` is as before.
  A WM-initiated restore (card click, `toggle-minimized`, automatic switch)
  defers the native side until the flight lands (`defer_restore`): the
  window stays cloaked while it flies, nothing repositions or shows it
  (`reposition_window` skips the visibility of an in-flight window), and
  `flight::land_due` moves it to its layout rect and uncloaks it — real
  content appears at the final rect the moment the flight ends. An
  OS-initiated restore uncloaks at once: a focus event on a live card
  (`handle_window_focused`: taskbar button, Alt+Tab) or the shell uncloaking
  it (`handle_window_shown`, which restores a live card only once its cloak
  is actually gone — a show event for a still-cloaked card, e.g. from the
  card's own conversion, is not an uncloak) takes the mark, uncloaks, and
  converts the window to its previous state (`live_card::restore_activated`);
  the
  entering rule then applies through the state change as for any restored
  window, and the flight plays over the visible window. The conversion
  replaces the minimized container, so `handle_window_focused` looks the
  window and the focused container up again by the native handle afterwards
  (the stale container is detached and has no workspace).
- *Guards.* A live card is never minimized, repositioned, brought to front
  or focused by the WM: `windows_to_update` and
  `windows_to_bring_to_front` skip it, `reposition_window` keeps a
  `Minimized` window minimized only when it is natively iconic,
  `needs_native_restore` is false for the `Minimized` state, `sync_focus`
  never activates a live card (a minimized window can be the focus container
  when everything is minimized; activating the cloaked window would restore
  it), and the
  window's move/resize, minimize-end and cloak (`Hidden`) events are
  ignored (`handle_window_moved_or_resized`, `handle_window_minimize_ended`,
  `handle_window_hidden`). An uncloaked live card is an OS-initiated
  restore, not a shown window to redraw.
- *Taskbar and Alt+Tab.* Live cards keep their taskbar button (no
  `set_taskbar_visibility(false)`), like minimized windows. On the
  reference machine cloaked windows also appear in Alt+Tab, with a live
  thumbnail (§8); activating one restores it as above.
- *Apps that stop rendering when cloaked* simply keep their last picture;
  there is no detection — cloaking every card is safe: live when possible,
  static otherwise. Chromium/Electron windows (`Chrome_WidgetWin_1`) kept
  delivering frames while cloaked on the reference machine (§8).
- *Exit, pause, reload.* On exit (`cleanup` and `WmState::drop`), on pause
  and when a config reload turns `live_cards` (or the stage manager) off,
  every live card is uncloaked and natively minimized
  (`live_card::minimize_live_cards` / `minimize_former_live_cards`), so the
  user gets exactly the minimized windows they expect. The WM marks live
  cards with a window property (`set_live_card_marker`) that the watcher
  reads after a crash. Unpause and a reload turning `live_cards` on revive
  the minimized windows of displayed workspaces again
  (`live_card::revive_minimized`).

**Strip visibility.** A monitor's strip is hidden while any window of its displayed
workspace is in `WindowState::Fullscreen` (which covers both maximized and true
fullscreen), and while the window manager is paused. The overlay window itself is
also hidden — and its input region cleared — while there is nothing to draw: no
cards (including cards fading out), no flight and no dragged card. An empty strip
therefore never stands in front of the desktop; the reservation stays unchanged.

**Input region.** The overlay window is shaped with `SetWindowRgn`
(`StripWindow::set_input_region` / `clear_input_region`): points outside the region
are neither drawn nor hit-tested, and clicks there reach the window underneath —
usually the desktop (icons, wallpaper context menu), or a floating window lying
over the strip. On every rendered frame `StripState::render_frame` applies the
region before the frame is committed (the region clips drawing as well as input):
it is the union of the frame's drawn bounds — each `DrawOp::Card` scaled about its
center, `DrawOp::AppIcon`, `DrawOp::CloseButton`, including a flying card — and the
visible cards' hit rectangles (`Presenter::interactive_rects`: the same slots as
hover and click, with the `HIT_MARGIN`, mirrored for right-docked strips;
`runtime::input_region_rects`), translated to window-local coordinates and padded
by 1 px for anti-aliased edges. Left, right and middle clicks outside every card
hit rectangle — the side margins, the gaps between cards, the blank strip above
and below the page, the whole strip when it is empty, and the rest of the working
area while the window is enlarged for a flight — therefore pass through. While a
card is dragged the region is cleared, so the enlarged window stays interactive
everywhere (the release is seen by the cursor poll either way, §5). The hit test
(`layout::StripLayout::card_at`) is unchanged: the few pixels by which a hovered
card (scale 1.06) or the app icon extend beyond the hit rectangle stay inside the
region (so the drawing is not clipped) but do not select the card. A failed
`SetWindowRgn` is warned and leaves the previous region (worst case the whole
window blocks input, as before). The wheel is not affected: raw-input wheel events
are routed to the strip by the cursor position (§5), not by the region.

**Reservation.** While a monitor's strip is visible it reserves the same width,
regardless of how many cards are shown (a strip with no cards keeps its reservation
even though its overlay window is hidden), so the tiling layout never shifts:

```
reserved = edge margin (24) + on-screen width of a hovered card + inner margin (24)
```

in logical pixels, scaled by the design unit `scale_factor * card_width / 176`
(`stage_manager::reserved_width`; the hovered card is upright at scale 1.06, so 24 +
176 × 1.06 + 24 = 234.56 → 235 px at the default size and scale 1.0; 469 px at
`card_width: 352` and scale 1.0, and at scale factor 2.0). A monitor whose strip is
hidden (fullscreen or paused), disabled or failed reserves nothing and the layout gets
the full working area back. The reservation is stored on the monitor (`Monitor::set_strip_reservation`, type
`StripReservation`) and subtracted from the monitor's working area in exactly one place
(`Monitor::reserved_working_area`), which both `Workspace::to_rect` and
`Workspace::max_workspace_rect` derive from.

`StageManager::sync` applies the reservations as the first step of `platform_sync`, before
any rect is computed, and reports whether a reservation changed; in that case
`platform_sync` queues a redraw of the whole tree.

**Visual constants** (logical pixels at the default `card_width` of 176; one table in
`stage_manager::visuals`):

| Item | Value |
| --- | --- |
| Card | 176 × 112, tilted 32° about the vertical axis through its outer edge (the screen-edge side; the inner edge recedes to 112 / (1 + 176 · sin 32° / 640) ≈ 98 px at rest, centred on the card), perspective distance 640, corner radius 8 |
| Stack layers | at most 3; each layer behind the front shrinks 10%, shifts up 8% of the card height (8.96 px) and towards the stage 1.4 × that step |
| Strip layout | slot box 130 px tall (112 + 2 × 8.96 = 129.92 → 130, room for the three-layer stack), 36 px gap; a card's rest/hit rect is its slot box plus a 24 px `HIT_MARGIN` of blank space into that gap below it (clicking the blank margin selects the card above), leaving 12 px clear between adjacent hit rects; the strip draws no text |
| Margins | 24 px from the screen edge, 24 px to tiled windows |
| Hover | upright (tilt 0°), scale 1.06 |
| Drag | starts after 8 logical px of movement with the left button down; dragged card upright at scale 1.08, drawn last under the cursor, anywhere on the monitor (§5) |
| Stage highlight | while a dragged card's cursor is outside the strip rect and inside the working area, a 2 px light-blue outline (`STAGE_HIGHLIGHT_WIDTH`, colour `rgba(0.40, 0.64, 1.0, 0.95)`) is stroked around the stage (the working area minus the strip rect), with corner radius 8, inset by half its width so it lies inside the stage; drawn first, behind every card |
| Motion | shift spring 0.42 s with damping ratio 0.86; appear/leave 0.30 s critically damped, opacity 0 → 1, scale 0.9 → 1 |
| Edge fade | first and last visible card are blurred (sigma 6 px) at 0.6 opacity while more cards exist beyond them; the hovered card is never faded |
| App icon | 38 px at the bottom-left corner of the front layer; 22% of its size overhangs the card's left edge, 30% hangs below its bottom edge; never tilted, scales with the card's appear/hover/drag scale; opacity follows the card (appear/leave and edge fade 0.6), never blurred. A group card draws one per application with minimized windows (at most 3), each following one overlapped by 62 % of the icon width towards the stage, the first application's on top |
| Placeholder | a layer without a still draws the strip's cached dark card surface (a still-sized picture with baked 8 px rounded corners, one per strip) with the same tilt about its outer edge; the front layer additionally shows the window icon centered at 48 px, tilted with the card |

With the default constants at scale factor 1.0, the slot box is 130 px and the slot
period is 166 px (130 + 36). On a 1050 px strip six cards fit: (1050 − 48 + 36) / 166 =
6.25 → 6; the centered page is 6 × 130 + 5 × 36 = 960 px tall, so the first slot starts
at y = 45 px and slot ys are 45, 211, 377, 543, 709, 875. Each card's hit rect (slot
rect) is 176 × 154 px (130 px slot box plus the 24 px hit margin below it, which is
drawn blank); the front card of the first slot is 176 × 112 at (24, 63) and its resting
app icon is (16, 148, 38 × 38).

Every constant in the table (including margins, pitch, hit margin, close button,
corner radius, blur sigma, icon sizes, stack geometry, and perspective distance) is
multiplied by the design unit `scale_factor * card_width / 176`, so the whole strip scales
proportionally with `card_width` and the monitor's scale factor. Rects are rounded to
whole physical pixels when constructed.

A spring's duration is its 2 % settling time.

**Interaction** (`presenter::Presenter`):

- A click outside every card's hit rectangle is not consumed by the strip: the
  window region excludes it, so the click reaches the window underneath (the
  desktop), see *Input region*.
- Hovering a card straightens it upright (0°) and enlarges it (1.06) and shows a close
  button.
- A click is a press and release on the same card without moving the cursor by 8 logical
  px or more. On the close button it closes every window of the card (`CloseWindows`);
  elsewhere on the card it **switches stage** (`SwitchToCard`), see below. Windows beyond
  the three drawn layers are included.
- **Stage switch.** `intent::commands_for` plans a `SwitchToCard` as: `SetMinimized` on
  every window of the card's workspace (the workspace of its front window still in the
  tree) whose state is not `Minimized` and whose `process_name` is none of the card's
  `stage_app_keys`, in focus order; then `ToggleMinimized` on the card's windows back to
  front (least recently minimized first), so the front window's native restore is the last
  foreground grab; then `Focus` on the front window. The minimizes come first so that the
  switch never shows an intermediate layout in which the outgoing and the incoming windows
  share the screen: a minimize is asynchronous — the window's WM state becomes `Minimized`
  only when its OS event arrives (`handle_window_minimized`) — but from the moment the WM
  requests it (`update_window_state`, after `ShowWindowAsync(SW_MINIMIZE)` succeeded) the
  minimize is **pending** (`PendingMinimize` on the window's cached native properties:
  the request time and the frame rect the window had then), and a pending window takes no
  part in the tiling layout (its siblings take its space at once, see §5), is never
  repositioned by a redraw and keeps its rect until the OS minimizes it. (With live
  cards on, the minimize completes right there instead — the window is cloaked and
  its state converted at once, §3 *Live cards* — with the same pending recording
  for the frame rect.) The pending
  state also guards every path that would show the window again before its event arrives:
  `reposition_window` does not restore it (`needs_native_restore` — the sibling redraw
  that another window's minimize queues would otherwise restore it), and
  `windows_to_bring_to_front` skips it (`set_z_order` shows the windows it reorders,
  `SWP_SHOWWINDOW`). The explicit restore paths (`set_tiling`, `set_non_tiling` to a
  visible state) clear the pending state again, and so do `handle_window_minimized` and
  `handle_window_minimize_ended`, which refresh the cached flag from the OS. Windows of
  the card's stage applications that are already visible stay visible; windows of other
  applications on other workspaces are untouched; card windows that left the tree are
  skipped, and a card whose windows are all gone yields no command. Before running the
  commands, `apply_intent` records the subjects of the planned `SetMinimized` commands
  (`StageManager::note_switch_minimized`), so their minimize events do not detach their
  applications from the card's group (§3, *Groups*). It runs the commands in order — each
  followed by a `platform_sync`, whose layout already excludes the pending windows, so
  the restored windows are laid out at their final rects at once — and then restarts the
  focus override (`WmState::unmanaged_or_minimized_timestamp = now`), so that for 100 ms
  the OS focus changes caused by the minimizes are reassigned to the WM's focus container
  (`handle_window_focused::should_override_focus`). Foreground events are delivered
  asynchronously and can queue up behind the restores, so on Windows
  `handle_window_focused` also ignores an event whose window is no longer the foreground
  window (`Dispatcher::focused_window`): a stale activation of a restored back window
  must not be taken as a manual focus change. Card clicks and drag-to-stage
  restore the card's windows as the stage itself: `apply_intent` drops their
  entering marks (see *Automatic stage switch*), so their focus events never
  switch stages a second time. (The minimizes used to come last, to keep a
  redraw from re-showing the windows about to be minimized; the pending state
  closed that gap, so they can now come first.) The clicked card's slot goes to
  the cards the switch creates (*Order*): `run_commands` records it before the
  first command runs (`vacate_card_slot`) and the cards the planned `SetMinimized`
  commands create fill it (`expect_card_swap`). While the switch runs, the
  strips' snapshots and the flights into cards are held
  (`StageManager::hold_snapshots`, released at the end of the switch or at the
  latest `SNAPSHOT_HOLD`, 400 ms, later — the WM loop waits for that deadline),
  so the strips show the exchange in one snapshot instead of the new card
  appearing above the clicked card before it leaves; a flight out of the clicked
  card is still sent at once.
- **Automatic stage switch.** A window **enters the stage** when it becomes
  visible on its monitor's displayed workspace from outside the stage:
  (a) it is newly managed (`manage_window`, after its window rules decided
  its state), (b) it is restored from `Minimized` on a displayed workspace
  (`handle_window_minimize_ended`, or a WM state change `Minimized → visible`
  in `update_window_state`, which covers `toggle-minimized` and `focus`
  commands), or (c) the OS restores it. An entering window is a `Tiling` or
  `Fullscreen` window (`intent::is_entering`); floating windows (dialogs,
  rule-based floats) never enter, neither do windows managed during startup
  (`has_initialized == false`: the windows visible when the stage manager
  starts or the config reloads form the initial stage), windows restored on
  a hidden workspace, or anything while the WM is paused. Focus changes
  between windows already on the stage, workspace switches (the activated
  workspace's windows are shown as they are) and windows moved between
  workspaces never enter, because none of them goes through those paths.
  A newly managed window that already is the WM's focused container or holds
  the OS foreground switches the stage right inside `manage_window`
  (`intent::window_managed`), before the event's `platform_sync`: the other
  applications' windows get their pending minimize first, so the new window's
  very first layout is the final one instead of shared and then final.
  `manage_window` makes every new window the focused container for its
  window rules, so in practice every new entering window switches this way;
  the entering mark remains for a window whose rules moved the focus
  elsewhere. Otherwise `StageManager` keeps the entering windows as marks;
  when such a window **receives focus** — an OS focus event accepted by
  `handle_window_focused` (not an override, not while paused) — the mark is
  consumed and the stage switches to it (`intent::switch_stage_to_entering`):
  every other visible window of that workspace (tiling, fullscreen and
  floating) whose `process_name` is neither the entering window's own
  application nor in its group (`StageManager::group_of`) is minimized with
  `SetMinimized` semantics — the windows are recorded beforehand
  (`note_switch_minimized`, so their minimize keeps the groups), windows
  whose minimize is already pending, minimized and hidden windows are
  skipped, and the focus override is restarted like for a card click
  (`intent::windows_to_minimize_for` plans it). Focus stays on the entering
  window. An OS-initiated restore (taskbar, Alt+Tab) activates the window
  without a foreground event necessarily reaching the WM (a taskbar restore
  was observed to deliver only its `MinimizeEnded` event, and at that moment
  the activation may not even have happened yet). `intent::window_restored`
  therefore switches the stage right away when the restored window already
  is the focused container or holds the OS foreground (taking the WM focus
  in the latter case, `focus_activated_window`; the decision is shared with
  the manage-time switch, `intent::enter_stage`), and otherwise stores the
  mark together with a re-check deadline (`ENTERING_RECHECK_DELAY`, 150 ms).
  The WM loop runs `intent::recheck_entering_windows` at that deadline:
  every marked window that then is the focused container or the OS
  foreground takes the focus and switches the stage, exactly like a focus
  event would have. A mark is dropped by `StageManager::sync` once its
  window is not a visible tiling or fullscreen window of a displayed
  workspace anymore (minimized, hidden, unmanaged, on another workspace, or
  the stage manager disabled), so a stale mark can never fire later. An
  OS-initiated restore (taskbar, Alt+Tab) shows the window at its old rect
  and the WM moves it to its final rect at once — the layout excludes the
  pending minimizes from the start, and the flight overlay masks the move.
  Consequently Alt+Tab to a minimized window, a taskbar click on a card's
  application and a newly opened window all switch stages; Alt+Tab or clicks
  between windows of the current stage do nothing extra. The cards the switch
  creates take the slot of the card the entering window came from (*Order*):
  `window_restored` vacates it when the window enters and its card leaves with
  it, and `switch_stage_to_entering` expects the cards of the windows it
  minimizes in that slot; a newly opened window's switch appends them. Like a
  card click, the switch holds the strips' snapshots while it runs (from the
  restore when the window was a card, released when the switch ends or at the
  latest `SNAPSHOT_HOLD` later).
- **Flights.** Windows fly between the stage and their cards; the OS plays
  no transition of its own because every managed window gets
  `DWMWA_TRANSITIONS_FORCEDISABLED` (`NativeWindowWindowsExt::disable_transitions`,
  called from `manage_window` on Windows). A flight lasts 220 ms along an
  ease-out curve (`1 − (1 − t)³`, `stage_manager::flight`), interpolating the
  rectangle and the tilt (0° upright on the stage, 32° at rest on the card,
  tilted about the picture's outer edge with the cards' perspective
  transform); the picture is the window's still, or the placeholder surface
  with its centered icon when there is none.
  - **Into the card** — every minimize of a window of a displayed
    workspace, WM- or OS-initiated: `handle_window_minimized` takes the
    window's last frame rect before the state changes (the OS already
    minimized the window natively, so its native rect is gone) and reports
    the flight (`StageManager::fly_to_card`). For a minimize the WM
    requested that is the frame rect recorded when the request was made
    (`window_frame_rect` while the minimize is pending): by the time the
    event arrives the layout has moved on without the window, and with
    several windows minimized at once each one still flies from where it
    was. For an OS-initiated minimize it is the tree's rect. A minimize that
    becomes a live card reports the flight from the same recorded rect right
    in its synchronous conversion (`live_card::became_live_card`). The
    flight is forwarded to the strip **after** the snapshot that creates
    the card (at the end of `StageManager::sync`), so it always finds its
    card; a window without a card on the page flies to a card-sized rect at
    the midpoint of the strip's inner edge and fades out.
  - **Out of the card** — every restore of a window of a displayed
    workspace (`intent::window_restored`, called by `update_window_state`
    for a `Minimized → visible` change, which covers `handle_window_minimize_ended`
    and WM-initiated restores alike): the flight starts at the card's front
    layer rect (or the inner edge, fading in, without a card) and lands on
    the window's layout rect; it is forwarded at once, before the snapshot
    that removes the card.
  - **Fly first, show at landing** (WM-initiated restores: card click,
    drag-to-stage, `toggle-minimized`/`focus` commands): the window is still
    hidden when its WM state changes — natively minimized, or restored but
    cloaked as a live card — so its native side is deferred until the flight
    lands — `StageManager::defer_restore` records it in flight for 220 ms,
    `needs_native_restore` returns false for in-flight windows (the window
    stays iconic through any redraw) and `reposition_window` leaves its
    visibility alone (a live card stays cloaked), and `sync_focus` skips
    the native focus of an in-flight focused window. The WM event loop
    waits for the earliest landing (`StageManager::next_landing`, a
    `tokio::select!` arm in `main.rs`) and `flight::land_due` restores the
    window to its current layout rect, uncloaks it, focuses it if it is
    still the focused container, and queues its redraw;
    `handle_window_minimize_ended` for that delayed restore is a no-op (the
    WM state is already visible). OS-initiated restores (taskbar, Alt+Tab)
    find the window already visible (or, for a live card, uncloak it at
    once, §3 *Live cards*) and only play the flight over the visible
    window. `WindowManager::cleanup` lands every in-flight restore
    (`flight::land_all`) so no window is left minimized on exit.
  - While any flight is active the overlay window covers the working area
    like during a drag — but unlike a drag its input region covers only the
    drawn cards and the flying card, so the rest of the working area passes
    clicks through (§4, *Input region*) — and the strip renders at vblank
    until every flight landed; several flights can run concurrently (a stage
    switch minimizes several windows). Wheel and hover behaviour are
    unchanged. The existing card appear/leave animations are unchanged.
- **Drag to stage.** Moving the cursor 8 logical px or more while the left button is
  down on a card starts dragging it (`is_dragging`). The dragged card follows the cursor
  in its hover pose (upright, scale 1.08, no close button) keeping the grab offset, drawn
  last on top of everything, anywhere on the monitor (§5); no other card is hovered, wheel
  input and the cursor leaving the window are ignored. While the cursor is outside the
  strip rect and inside the monitor's working area, the stage is outlined (*Stage
  highlight* above); the outline disappears when the cursor returns to the strip.
  Releasing **outside the strip rect but inside the working area** adds the card to the
  stage: it emits `AddToStage { app_keys, window_ids }` with the card's `stage_app_keys`
  (the whole group of a group card) and all of its windows (front window first), and
  `apply_intent` groups those applications with every application that has a visible
  window in the card's workspace (`intent::stage_group_keys`, taken from the tree before
  the restores run), restores the card's windows back to front, focuses the front window,
  minimizes nothing, and then runs `platform_sync` so the strips rebuild even when no
  command ran; the resulting group card takes the dragged card's slot (*Order*).
  Releasing inside the strip rect — on empty strip area or on another card —
  emits nothing; releasing outside the working area (taskbar, another monitor) emits
  nothing. A card that leaves the snapshot during the drag, or the strip being hidden or
  paused, ends the drag without an intent (`Presenter::cancel_drag`). There is no
  card-on-card grouping and no reordering.
- **Context menu.** A right button release on a card (`StripInput::RightButtonUp`,
  `presenter::context_menu_target`: same hit test as hovering) opens a native popup menu
  on the strip thread with `Ungroup` (enabled only while the card's `stage_app_keys` has
  at least two entries, i.e. the card belongs to a group) and `Close all windows`.
  Choosing an item reports `UngroupCard { app_keys }` with the card's `stage_app_keys`
  (every application of the group leaves it, so the group dissolves; the group card
  splits in place, each application's card taking a slot at its position) or `CloseWindows {
  window_ids }`; Escape or a click outside dismisses the menu without an intent. The menu
  runs on a hidden, activatable owner window (§5).
- The wheel scrolls by one card per 120 units of delta, accumulating touchpad deltas and
  wrapping around; it is a no-op while every card fits. It never produces an intent.

No keybindings or `InvokeCommand` / `WmEvent` variants were added: keyboard workspace
switching keeps using `focus --workspace …`, and moving windows between workspaces keeps
using `move --workspace …`.

### 4. Components and ownership

| Crate / module | Responsibility | State it owns |
| --- | --- | --- |
| `wm-common::parsed_config` | `StageManagerConfig`, `StripSide`, validation | none |
| `wm::stage_manager::{snapshot, groups, layout, spring, intent, presenter, flight}` | Pure rules and geometry described above: snapshots and groups, intent planning (`commands_for`), the entering predicate and the automatic switch plan (`is_entering`, `windows_to_minimize_for`), flight motion (`flight::pose`, `FLIGHT_DURATION`), drag/hover state machine | none (the presenter holds only its own animation and drag state) |
| `wm::stage_manager::live_card` | Live-card rules and transitions: the minimize plan (`plan_minimize`: cloak or native minimize), the still refresh throttle (`card_frame_due`, `LIVE_CARD_FRAME_INTERVAL`), the windows to revive or to minimize again (`windows_to_revive`, `live_cards_to_minimize`); the native side of live cards (cloak, cloak + restore without activation, uncloak, minimize, the marker property) and the conversions between the WM state and the native side (`became_live_card`, `restore_activated`, `revive_minimized`, `minimize_live_cards`) | none |
| `wm::stage_manager::StageManager` (on `WmState`) | Facade used by the WM thread: records minimizes (`record_minimized`) and the windows a stage switch minimizes (`note_switch_minimized`), keeps the entering marks (`note_entering` with the foreground re-check deadline `next_entering_recheck` / `take_entering_recheck`, consumed by `take_entering`, dropped by `sync`), detaches minimized applications from their groups (`window_minimized`), keeps the app groups (`group` / `ungroup`, pruned and recordings expired on `sync`), keeps the live cards (`is_live_card` / `live_cards`, marked by the live-card paths, taken by the restore path, pruned by `sync`; enabled by `apply_config` from `live_cards`), reports flights (`fly_to_card`, forwarded after the next snapshot; `fly_from_card`, forwarded at once), defers native restores (`defer_restore`, `is_in_flight`, `next_landing`, `take_due_landings`), keeps the card slots (`card_order::CardOrder` per strip; `vacate_card_slot` / `vacate_window_card` record the slot a stage switch vacates, `expect_card_swap` / `expect_card_keys` the cards that fill it), holds the strips' snapshots while a stage switch runs (`hold_snapshots`, `release_snapshots`, `next_snapshot_release`), applies config, builds snapshots (`snapshot_of`), applies reservations, hands out the intent receiver | Minimize order, card slots, app groups, switch-minimize recordings, entering marks, live cards, snapshot hold, in-flight restores, unsent flights, intent channel, runtime handle |
| `wm::stage_manager::card_order` | `CardOrder`: the slot order of every strip's cards, keyed by the monitor's device name, and the slot a stage switch vacated (`vacate`, `expect`, consumed by `arrange` as the expected cards appear, expired after `CARD_SWAP_TIMEOUT`); cards keyed by `CardKey` (`CardSnapshot::stage_app_keys`); new cards in creation order (oldest minimize first, never-recorded windows first in focus order) take the vacated slot or are appended; cards that left are removed (`arrange`, called from `build_snapshot`) | Card slots per strip, pending swaps |
| `wm::stage_manager::flight` (WM thread part) | `land_due` / `land_all`: restore, uncloak, focus and redraw the windows whose deferred restore landed | none |
| `wm::stage_manager::runtime` (Windows only) | `StageRuntime` on the WM thread owns one strip thread per monitor and forwards flights (`StripCommand::Flight`); each thread owns its overlay window, canvas, presenter, captures and stills, draws the active flights above everything, enlarges the overlay window to the working area while a card is dragged or a window flies, applies the window's input region (`input_region_rects`: the frame's drawn bounds ∪ the visible cards' hit rectangles, cleared while dragging) before committing each frame so the blank strip passes clicks through, hides the overlay window when it has nothing to draw, polls the cursor while a card is dragged, and shows the card context menu | Threads; on each strip thread everything bound to it, including the active flights |
| `wm-platform::native_window` (Windows) | `NativeWindowWindowsExt`: `set_cloaked` / `is_cloaked`, the live-card marker (`set_live_card_marker` / `is_live_card_marked`, a window property the watcher reads after a crash), minimize, restore (`restore`, and `restore_without_activation` — `SW_SHOWNOACTIVATE` — for a live card's native restore, which must not activate the window), z-order, taskbar visibility, effects | none |
| `wm-watcher` (Windows only, bin) | After a WM crash, uncloaks every managed window; a marked live card is minimized instead of shown, so the user gets the minimized windows they expect; taskbar visibility and effects are reset | managed handles (from `window_managed` / `window_unmanaged` events) |
| `wm-platform::stage_strip` (Windows only) | `StripWindow` (overlay window and message pump, input region via `SetWindowRgn` — `set_input_region` / `clear_input_region` — hidden menu owner window), `StripWaker`, `StripComInit`, `StripInput`, `window_icon`, `cursor_position`, `is_left_button_down`, `wait_for_vsync` | Win32 windows on their thread |
| `wm-platform::stage_canvas` (Windows only) | `StageCanvas`, `Canvas`, `PictureBitmap`, `StageD3DDevice`: Direct3D11, Direct2D 1.1, DirectComposition, DirectWrite | GPU and COM objects on the strip thread |
| `wm-platform::stage_capture` (Windows only) | `is_supported`, `request_borderless`, `WindowCaptureSession`, `CapturedFrame`: `Windows.Graphics.Capture` | Session on the strip thread |

`wm-platform` contains no Stage Manager policy: it does not know what a card is, never
decides what to capture or when to animate, and only wraps platform calls.

### 5. Threading and data flow

Four kinds of threads are involved. The container tree (`Rc<RefCell<…>>`) is only ever
touched on the WM thread; platform objects are only touched on the strip thread that
created them.

```
WM thread (tokio)                                   strip thread (one per monitor)
──────────────────                                  ───────────────────────────────
window event / command
  → handlers mutate the tree
  → platform_sync
  → StageManager::sync
       prune minimize order, app groups, recordings, entering marks
       build_snapshot (cards_of → CardOrder::arrange: slots updated, cards ordered)
       reservations on monitors  ──────────────────►  (always applied)
       StageRuntime::update (diff per monitor)  ──►  Presenter::apply_snapshot
       forward flights into cards                  ──►  Flight { window, card rect, started }
                                                        (both skipped while a stage switch
                                                        holds the snapshots; released with
                                                        the switch or at SNAPSHOT_HOLD)
                                                        Presenter::frame(dt) → DrawOp list
                                                        live captures → stills → StageCanvas
                                                    StripWindow::take_input → Presenter
                                                    poll cursor + left button while dragging
                                                    input region (SetWindowRgn) before commit
                                                    overlay window = working area while dragging or flying
StageIntent  ◄────────────────────────────────────── on_button_up / drop / context menu
  → tokio::select! arm → intent::apply_intent
       commands_for → process_commands (switch, close, add to stage)
       switch: vacate the clicked card's slot, expect the switch's cards,
       hold the snapshots; SetMinimized the other apps' windows first (pending
       at once, siblings redrawn without them), then ToggleMinimized back to
       front, Focus; release the snapshots → platform_sync
       or StageManager::group / ungroup (the group card takes the dragged
       card's slot / splits in place) → platform_sync
window minimize requested (SetMinimized / toggle-minimized command, switch)
  → update_window_state: ShowWindowAsync(SW_MINIMIZE), PendingMinimize
       recorded (request time, last frame rect), siblings queued for redraw
  → platform_sync: layout without the pending windows; they are not repositioned
window minimized (OS event)
  → handle_window_minimized: flight from the recorded frame rect, request dropped,
       state Minimized, record, fly_to_card; with live cards: cloak, then
       restore natively (a live card keeps rendering)
window minimized into the strip with live cards on (WM-initiated)
  → update_window_state: cloak, PendingMinimize recorded, state Minimized
       at once; live_card::became_live_card: record, fly_to_card from the
       recorded rect, focus reassigned — no OS event follows
  → platform_sync: the live card is a card (not laid out, not repositioned)
window restored
  → update_window_state → intent::window_restored
       mark entering (or switch at once when focused / OS foreground);
       when the window enters and its card leaves with it: vacate the card's
       slot and hold the snapshots (the switch that follows fills the slot);
       fly_from_card (before the snapshot); defer the native side when the
       window is still natively minimized or still cloaked (live card)
  → tokio::select! arm at next_landing → flight::land_due
       native restore to the layout rect (uncloak for a live card), focus,
       redraw → platform_sync
live card activated by the OS (taskbar button, Alt+Tab, shell uncloak)
  → handle_window_focused / handle_window_shown → live_card::restore_activated:
       uncloak, state → previous state; entering rule; flight over the window
       (a focus event within the 100 ms focus override window after a minimize
       is the WM's own — a stage switch focuses its windows — and is overridden
       like any other, see §8)
snapshot hold released by a switch, or expired
  → tokio::select! arm at next_snapshot_release (SNAPSHOT_HOLD at the latest)
       release_snapshots → platform_sync forwards the held snapshot and flights
new window managed
  → manage_window → intent::window_managed: focused or OS foreground →
       switch_stage_to_entering (the others' minimizes pending before the first layout)
  → platform_sync lays the new window out at its final rect
entering window focused
  → handle_window_focused: take_entering → switch_stage_to_entering
entering window marked, no focus event (taskbar restore without one)
  → tokio::select! arm at next_entering_recheck (150 ms after the mark)
  → intent::recheck_entering_windows: window is the OS foreground →
       take_entering, focus_activated_window, switch_stage_to_entering
       note_switch_minimized, SetMinimized the other applications' windows
  → platform_sync
pending minimize expired without an OS event (hung window)
  → tokio::select! arm at pending_minimize_expiry (2 s after the request)
  → forget_expired_pending_minimizes: request and flag cleared, siblings
       queued for redraw → platform_sync lays the window out again
```

- **Pending minimizes and the layout.** A WM-initiated minimize is
  asynchronous: `update_window_state` asks the OS (`ShowWindowAsync(SW_MINIMIZE)`)
  and the window's WM state only becomes `Minimized` when its OS event arrives
  (`handle_window_minimized`, typically 30–80 ms later). From the request on, the
  window carries a `PendingMinimize` (request time and the frame rect it had
  then) and **takes no part in the tiling layout**: the rect computation
  (`impl_position_getters_as_resizable`) splits the parent among the container
  and its siblings whose minimize is not pending, normalizing their tiling
  sizes over the ones that take part and counting the inner gap only between
  them, and each container follows its previous sibling that takes part — so
  the siblings take the pending window's space at once (a tiling window's
  minimize request queues its siblings for a redraw). The pending window
  itself still has a rect (a container always takes part in its own) but no
  redraw repositions it or brings it to front: it keeps its last rect until
  the OS minimizes it, so the outgoing and the incoming windows of a stage
  switch never share the screen. `tiling_children()` / `tiling_siblings()`
  keep their meaning (every tiling child); the exclusion lives in the rect
  computation and in `redraw_containers` only. The request ends when
  `handle_window_minimized` / `handle_window_minimize_ended` refresh the
  cached flag from the OS, or when an explicit restore shows the window again.
  A minimize that becomes a live card never waits for an event: its
  conversion ends the pending phase at once (the window is `Minimized`, hence
  out of the layout), so the safety valve never applies to it.
  **Safety valve:** a request the OS did not complete within
  `PENDING_MINIMIZE_TIMEOUT` (2 s) is no longer pending; the WM loop's timer
  arm at `WmState::pending_minimize_expiry` runs
  `forget_expired_pending_minimizes`, which clears the request and flag of a
  window the OS did not minimize and queues its siblings for a redraw, so a
  hung window is laid out again instead of being excluded forever (a window
  the OS minimized after all only loses the request; its event still converts
  it).
- **WM thread.** `handle_window_minimized` records a window's minimize right after its
  state becomes `WindowState::Minimized` and reports it to
  `StageManager::window_minimized`, which detaches the window's application from its
  group unless the minimize was recorded by a stage switch; it also reports the
  window's flight into its card from the frame rect it had before the state
  changed — the one recorded when a WM-requested minimize was pending, otherwise
  the one the tree still knows at that moment. (Both steps live in
  `window_became_minimized`, which the synchronous conversion of a live card
  runs as well, §3 *Live cards*.) A window restored from minimized
  (`update_window_state`) is marked entering when it qualifies and flies out of
  its card; a WM-initiated restore (the window is still natively minimized, or
  still cloaked as a live card)
  additionally defers the native restore until the flight lands, and the WM event
  loop lands it (`flight::land_due`) when the earliest landing time elapses. A
  newly managed entering window that already is the focused container or the OS
  foreground switches the stage inside `manage_window`, before its first
  `platform_sync`; an entering window's accepted focus event switches the stage
  to it; when the OS activated it without a foreground event, the loop's timer
  arm (`next_entering_recheck`, 150 ms after the mark) runs
  `intent::recheck_entering_windows`, which switches for a marked window that is
  the OS foreground. `StageManager::sync` runs
  inside `platform_sync`, which only runs while `PendingSync` has changes. Events that
  change the snapshot without a redraw or focus change therefore request one explicitly
  (`PendingSync::queue_stage_sync`): a window leaving the tree (`unmanage_window`, e.g. a
  minimized window closed from its card). `sync` prunes the minimize order and the app
  groups, expires switch-minimize recordings older than 10 s, drops entering marks whose
  window stopped qualifying, builds one snapshot of the whole tree, forwards the
  snapshots, then the flights into cards that were reported since the last sync, and
  applies the reservations; it forwards to each strip thread only the monitors whose
  `MonitorStrip` changed (`PartialEq`), so an idle window manager produces no work on the
  strip threads.
- **Intents.** Every intent is applied on the WM thread by `intent::apply_intent`, which
  turns a `SwitchToCard` or `CloseWindows` into the commands planned by `commands_for`
  (each processed in order, each followed by a `platform_sync`; a switch first
  records its `SetMinimized` subjects with `StageManager::note_switch_minimized`
  and minimizes them before restoring, so the layout the restores produce already
  excludes them), an `AddToStage` into a change of the stage manager's groups
  (`stage_group_keys`), its commands, and `platform_sync`, and an `UngroupCard`
  into a change of the groups followed by `platform_sync`, which rebuilds the
  snapshots. A switch or an add-to-stage drops the entering marks of the windows it
  restored (they are the stage, not entering it). A switch additionally restarts the
  focus override (§3).
- **Strip thread.** Started by `StageRuntime` when a monitor first appears in a snapshot,
  keyed by the monitor's device name. Each iteration drains its commands and the overlay
  window's buffered input, follows a drag by polling the cursor position and the left
  button state, matches the overlay window's rect to the drag and flight state, polls
  the captures, reconciles the capture plan, renders when something changed or an
  animation or flight is running — applying the input region before the frame is
  committed and showing the window only while it has something to draw — and then waits
  for the next vblank while animating, flying or dragging and up to 500 ms for input
  otherwise. It is woken by `StripWaker`
  (a no-op window message) whenever the WM thread sends a command or a capture frame
  arrives. Frames of live cards drive the render loop: a hovered live card
  refreshes its still on every frame, any other live card at most once per
  `LIVE_CARD_FRAME_INTERVAL` (66 ms, about 15 fps; `live_card::card_frame_due`),
  and each refreshed still marks the frame dirty — so several live cards keep
  the strip at about 15 fps and a hovered one at vblank, while a strip without
  live cards renders only when something else changes.
- **Drag tracking by polling.** The overlay window never activates (`WS_EX_NOACTIVATE`,
  `MA_NOACTIVATE`), so it receives no mouse input once the cursor leaves it, and mouse
  capture cannot help (capture only redirects input the capturing window is already
  entitled to). While the presenter reports a press (`is_pressed`: a card is pressed
  with the left button, whether or not it is a drag yet), the strip thread therefore
  polls `stage_strip::cursor_position` (`GetCursorPos`) and `is_left_button_down`
  (`GetAsyncKeyState`) every iteration and feeds the cursor to the presenter, so a drag
  can start from a polled position too — Windows coalesces a quick movement out of the
  235 px window into one move that is never delivered; a release ends the press or drag
  and emits the intent. The polled cursor is in screen coordinates and is converted by
  the strip rect's origin (`strip_local_cursor`), not by the overlay window's input
  offset: that offset is zero for a left-docked strip even on a monitor above or left of
  the primary one, and with it every press on such a monitor looked like a drag far
  outside the strip, so clicks on its cards never switched the stage.
- **Overlay window during a drag or a flight.** While the presenter reports a drag,
  or while at least one flight is active (`StripState::sync_window_rect`), the strip
  thread resizes the overlay window and its canvas to the monitor's whole working area
  (`StripWindow::set_window_rect`, then `StageCanvas::resize`, outside any open frame,
  followed by a fresh frame in the same iteration), so the dragged card or the flying
  picture can be drawn anywhere on the monitor. The presenter
  keeps working in **strip-local** coordinates (origin: the strip rect's top-left;
  `StripGeometry` keeps the strip's reserved size, so layout and right-docked mirroring
  never depend on the enlarged window). The renderer translates the whole frame by
  `strip_rect.origin − window_rect.origin` (`FramePainter::offset`: zero while the
  window is the strip and for a left-docked enlarged window, since the strip sits at the
  working area's left edge; the strip's offset inside the working area for a right-docked
  one, whose window grows leftwards, so strip-local x is negative over the stage).
  Window-local input and the polled cursor position are converted to strip-local by
  subtracting the same offset (`StripState::strip_offset`, computed from the window's
  current rect). The input region follows the enlargement: while a card is dragged the
  window has none (the whole working area is interactive); while only flights are
  active it covers the drawn cards and the flying card, so the blank working area
  around them passes clicks through to the window underneath (§4, *Input region*).
  The window shrinks back to the strip rect when the drag ends — through
  the input path (a `LeftButtonUp` inside the enlarged window, i.e. inside the working
  area) or the poll path (a release outside it: the taskbar or another monitor) — and
  when the drag is cancelled by a pause, a hidden strip, a geometry change or a rebuilt
  canvas; `on_button_up` yields the intent at most once, so both paths are idempotent.
  It shrinks back likewise on the iteration after the last flight landed (and a rebuilt
  canvas starts at the strip rect again, dropping the flights in progress).
- **Flights on the strip thread.** `StripCommand::Flight` carries the window's screen
  rect and the direction; the strip thread converts the rect to strip-local, resolves
  the card-side rect from the presenter (`Presenter::card_front_rect`: the front layer
  rect of the visible card showing the window; `Presenter::inner_edge_rect` when there
  is none) at the moment the command is processed — which is why flights into a card
  are forwarded after the snapshot that creates it and flights out of a card before
  the snapshot that removes it — and keeps the flight with its start time. Each frame,
  the active flights are turned into `DrawOp::Card` ops (`flight::pose`: interpolated
  rect and tilt about the picture's outer edge, opacity 1 with a card and fading
  without one, the window's still or the placeholder surface with its centered icon)
  that are appended after the presenter's ops, so they draw above every card and above
  a dragged card; the presenter itself knows nothing about flights. Flights that
  landed are dropped before the frame is built; the strip keeps rendering at vblank
  while any flight is active.
- **Context menu.** A `RightButtonUp` on a card makes the strip thread call
  `StripWindow::show_context_menu`, which blocks that thread in the menu's own modal loop
  (no frames are rendered meanwhile; the WM thread is never blocked). The menu is tracked
  from the strip's **hidden, activatable owner window** (`MenuOwner`, class
  `GlazeWMStageStripMenu`, never shown), which is made the foreground window for the
  duration and hands the foreground back to the previous window afterwards (§8). The
  chosen item (if any) is reported as an intent.
- **Platform event-loop thread.** Owns the process-wide raw input registration through
  `MouseListener`. Wheel input is delivered there as `MouseEvent::Wheel` and forwarded by
  the WM thread with `StageManager::forward_wheel`; a strip applies it only when the
  cursor is inside its strip rect (independent of the input region). The strip window
  never registers raw input itself,
  because the registration is a per-process singleton per device class.
- **WGC threads.** `FrameArrived` callbacks only wake the strip thread.

Intents travel over an unbounded tokio channel into the main `tokio::select!` loop, the
same way system-tray actions do, and are applied with `intent::apply_intent`
(`SwitchToCard`: `ToggleMinimized` on every window of the card back to front, `Focus` on
the front window's container ID, then `SetMinimized` on the other applications' visible
windows, recorded beforehand; `CloseWindows`: `Close` on every window of the card in
order; `AddToStage`: group with the workspace's visible applications, the same restores
and `Focus` without any minimize, then `platform_sync`; `UngroupCard`: groups changed and
strips resynced).

**Failure containment.** A strip thread runs its loop under `catch_unwind`, with all
platform objects owned outside the loop so they are still released in the verified order
(sessions, stills, canvas, window, COM) after a panic. A thread that fails to start or
exits on its own disables the strip of its monitor until the config is reloaded; the WM
thread notices it on the next sync and releases that monitor's reservation. Nothing on a
strip thread can block the WM thread: joining a thread is bounded (500 ms for a removed
monitor, 2 s in total on shutdown; a thread that does not finish is logged and left to
exit on its own).

### 6. Pictures: capture, stills and placeholders

Pictures come from `Windows.Graphics.Capture` on the same Direct3D11 device as the
canvas. Every arriving frame is copied on the GPU into the window's **still** (a
card-sized texture) and released immediately; cards always draw stills, never a held
frame. With a single-buffer frame pool, holding a frame stops the delivery of further
frames, so nothing holds one.

- **Borderless capture.** Once per process, the first strip thread to start calls
  `stage_capture::request_borderless` (`GraphicsCaptureAccess::RequestAccessAsync(
  Borderless)`) on its own thread so the WM thread is never blocked. It returns
  whether borderless capture is available: `true` when granted; `false` when the
  OS has no borderless capture (consumer Windows 10, builds 19041–19045) or the
  user denied it. With borderless capture, each capture session disables the
  Windows Graphics Capture yellow indicator border with
  `GraphicsCaptureSession::SetIsBorderRequired(false)` before `StartCapture`; if
  that call fails (for example because the capability is denied), a warning is
  logged once and the session keeps capturing with the border visible. Without
  borderless capture, the strip captures only live cards (cloaked windows): a
  visible window's session would draw the yellow border around it, while a
  cloaked live card's session draws no visible border. On consumer Windows 10
  `live_cards` is forced on (§7, *Lifecycle*), because card previews require
  live cards; on a system where the borderless request is denied, previews
  require `live_cards` on.
- **Live sessions** run for every live window of the displayed workspace
  (`MonitorStrip::live_windows`), i.e. every non-minimized window of that
  workspace and every live card — except on systems without borderless capture,
  where only live cards are captured (§ above). A
  session is started when the window enters the captured set and closed when it
  leaves it (when the window is minimized natively, its workspace stops being
  displayed, the window is destroyed, or — without borderless capture — it is
  restored and becomes visible); each of its frames refreshes the window's still.
  A live card keeps its session across its minimize (it stays in
  `live_windows`), so its card shows what the window displays right now,
  throttled to about 15 fps unless hovered (§5, *Strip thread*); a window
  minimized natively yields no capture frames (§8), so its card layer shows the
  still captured while its window was displayed. There are no one-shot or
  temporary still sessions. A session that fails to start backs off (1 s,
  doubling, capped at 30 s). Without borderless capture, the first flight into a
  card may start with a placeholder and pick up the cloaked session's first frame
  while it flies; a flight out of a card closes the window's session before the
  window is uncloaked, so no yellow border flashes around the restored window.
- **Stills** are kept for every window referenced by a snapshot's card windows (all
  layers, including windows beyond the third) or `live_windows` and forgotten (together
  with the window's icon, backoff and picture availability) when it is in neither list.
  At most 64 stills are kept; a still referenced by any current card window is never
  evicted, and least recently used non-card stills are evicted and recaptured at the
  slowest retry rate. Picture availability is tracked per window
  (`Presenter::set_picture_available`), so each layer carries its own `has_picture`.
  Every still carries **baked rounded corners**: `StageCanvas::copy_frame_into_still`
  clears the still to transparent and clips the copied frame to an 8 px rounded rect of
  the still's size, so the corners stay correct under the card's perspective transform.
- **App icons**: each card window's icon (`window_icon`, resolved once per window with
  hung-window timeouts) is drawn as the untilted corner overlay of every card, and as the
  centered icon (48 px) of a placeholder front layer. A card resolves icons for its front
  window and, on a group card, for the front window of each of its other applications with
  minimized windows (the corner overlays); card layers besides the front never draw a
  centered icon. A missing icon is skipped.
- **Placeholders**: a layer without a still is drawn from the strip's cached **card
  surface** (`StageCanvas::create_card_surface`: a still-sized picture filled with the
  dark surface colour inside an 8 px rounded rect, fully transparent outside it). The
  surface is created lazily outside an open frame, once per still size, and dropped with
  the other pictures when the GPU device is rebuilt; it is drawn exactly like a still,
  so placeholder cards tilt about their outer edge too. The front layer additionally
  shows the window's icon centered (48 px) with the card's transform and no clip. This
  covers windows that cannot be captured (elevated, startup-minimized, or rejected by
  `CreateForWindow` because of their window styles) and windows whose capture has not
  produced a frame yet. Every card still gets the corner app icon overlay.
- **Drawing ops**: while a dragged card's cursor is over the stage, the presenter emits
  the stage outline first (`DrawOp::StageHighlight`: the stage rect inset by half the
  outline width, stroked by the renderer with `Canvas::stroke_rounded_rect` in the
  highlight colour `rgba(0.40, 0.64, 1.0, 0.95)`, corner radius 8, behind everything).
  Per card it then emits every layer back to front (`DrawOp::Card`), then the corner app
  icons (`DrawOp::AppIcon`, one per application of the card with minimized windows, front
  window ID, final axis-aligned strip-local physical-pixel rect, card opacity, no
  tilt/clip/blur, drawn back to front so the first application's is on top), then the
  close button while hovered. Layer
  ops share the card's tilt, scale, opacity and blur; edge-faded cards dim and blur all
  layers and dim the app icons, which stay sharp. The renderer scales each layer about
  its center, then draws its picture with the 4×4 perspective transform
  `CanvasTransform::y_rotation(tilt, outer_edge_x, center_y, 640 × unit)` (a rotation
  about the vertical axis through the midpoint of the outer edge: the left edge of a
  left-docked strip, the right edge of a right-docked one, where the presenter mirrors
  rects and negates the tilt) and **no clip** — the rounded corners are part of the
  pictures, and an axis-aligned clip would truncate the perspective quad (§8). A dragged
  card's ops are translated by the drag delta after they are built, so layers and icons
  follow the cursor together; the whole frame is then translated into the overlay
  window by the drag offset of §5. Window flights are appended after these ops as
  further `DrawOp::Card` ops (§5, *Flights on the strip thread*): the window's still or
  the placeholder surface — with its centered icon, since a flight is drawn like a front
  layer — into the interpolated rectangle with the interpolated tilt and the flight's
  opacity, drawn last, above everything.
- **No strip text**: the strip draws no text of its own; the 24 px hit margin below a
  card is blank (it only extends the card's hit rect). The only glyph the renderer draws
  is the hovered card's close button `×` (`Canvas::draw_text`).
- When the GPU device is lost (`Error::DeviceLost`), the strip closes its sessions,
  releases the canvas, creates a new one for the same window, and lets the capture plan
  rebuild every picture.

Measured on the reference machine (Windows 11 build 28000, GTX 1080, 1080p): six
concurrent 1080p capture sessions add 24 MB of GPU memory and keep rendering at 60 fps
(p95 frame time 17.7 ms). The budget is 256 MB of additional GPU memory for six sessions;
**it is a target, not enforced**: no fallback to fewer live sessions is implemented.

### 7. Lifecycle

| Event | Behaviour |
| --- | --- |
| Startup | `StageManager::apply_config` runs at the start of `WmState::populate`; windows that start minimized on displayed workspaces are revived as live cards (`live_card::revive_minimized`) before the first sync; strip threads start with the first `platform_sync`, once the initial windows are managed, and each overlay window is shown only after its first frame was rendered — and only while there is something to draw (a card, a card fading out, a flight or a drag): an empty strip hides its window. |
| Config reload | `apply_config` compares the `stage_manager` section with the running one. Unchanged: strips keep running. Changed: every strip thread is stopped and new ones start on the next sync, followed by a full redraw. `live_cards` turning off (or the stage manager being disabled) turns the cards that were live into natively minimized windows; turning it on revives the minimized windows of displayed workspaces as live cards. On Windows 10 (no borderless capture) `live_cards` is forced on, because the strip only captures cloaked live cards and previews require them. |
| Pause (`WmTogglePause`) | Strips hide and a drag in progress ends without an intent (the overlay window shrinks back to the strip rect); every live card is uncloaked and natively minimized (the user sees ordinary minimized windows while the WM is paused). They reappear on resume, which revives the minimized windows of displayed workspaces as live cards again. The reservations stay, because nothing is re-laid out while paused. |
| Display change | A strip follows its monitor's working area and scale factor (window moved, canvas resized, presenter geometry updated). A removed monitor's strip thread is stopped; a new monitor's is started. |
| Exit | `WindowManager::cleanup` first lands every deferred restore (`flight::land_all`: windows whose flight out of a card had not landed yet are restored natively), then turns every live card into a natively minimized window (`live_card::minimize_live_cards`: uncloak, then minimize; `WmState::drop` does the same for a drop without cleanup), then calls `StageManager::shutdown`: every strip thread is stopped within the shutdown budget (dropping its overlay window and the hidden menu owner window), then all reservations are cleared so windows are restored to their unreserved rects. The strip never changes window state itself, so there is nothing else to restore. After a crash, the watcher (`wm-watcher`) uncloaks every managed window — this also shows the windows that were cloaked on stowed workspaces, which stayed invisible before — and minimizes the ones marked as live cards (`is_live_card_marked`) instead of showing them. |

### 8. Platform constraints the implementation must respect

These were established by hands-on probes on Windows 11 and are load-bearing:

- **Windows versions.** The gate accepts build 19041 (Windows 10 version 2004) and
  newer (§2). Windows Graphics Capture exists since Windows 10 1803;
  `WDA_EXCLUDEFROMCAPTURE` since 19041. Borderless capture
  (`GraphicsCaptureAccess::RequestAccessAsync`, `SetIsBorderRequired`) exists only
  from build 20348 (Windows 10 version 2104, i.e. Windows Server 2022 / Windows
  11): consumer Windows 10 (builds 19041–19045) cannot disable the yellow capture
  indicator border. There the strip captures only cloaked live cards, whose border
  is not visible, and gives visible windows no capture session; `live_cards` is
  forced on. When `SetWindowDisplayAffinity` fails it is warned once and the strip
  merely shows in screenshots. The Windows 11-only DWM attributes
  (`DWMWA_WINDOW_CORNER_PREFERENCE`, `DWMWA_BORDER_COLOR`) fail on Windows 10 and
  their errors are discarded (`_ =`); `DWMWA_TRANSITIONS_FORCEDISABLED`, the shell
  cloak (`IApplicationView::SetCloak`), DirectComposition and Direct2D exist on
  Windows 10. Verified by hand on Windows 10 22H2 build 19045.6466: live cards
  keep updating while cloaked and show no border at their original position; the
  yellow border seen there is the one around visible windows, which the Windows 10
  mode stops capturing.
- Cloaked windows keep producing capture frames; hidden (`SW_HIDE`), off-screen, fully
  occluded and minimized windows produce none. Measured with a `Windows.Graphics.Capture`
  session per window (3 s before and 3 s while cloaked, frames delivered to
  `FrameArrived`): ZCode (`Chrome_WidgetWin_1`, Electron) 20.3 → 13.3 frames/s,
  quark (`Chrome_WidgetWin_1`, Chromium) 12.7 → 12.7 frames/s, Notepad
  (`Notepad`, a static document with a blinking caret) 0.3 → 0.7 frames/s —
  Chromium/Electron windows kept rendering while cloaked, so no
  occlusion-tracking special case is needed; a static window simply
  delivers few frames either way. (light-wings, RustyFiles and openidea
  were natively minimized at the time and could not be measured without
  restoring them; see §9.)
- Natively minimized windows yield no `Windows.Graphics.Capture` frames; a card
  layer shows the still captured while its window was still a live window. A
  live card (cloaked, natively restored) keeps its frames flowing.
- `NativeWindow::is_visible` is `IsWindowVisible && !DWMWA_CLOAKED`, i.e. false for a
  cloaked window, and the shell's cloak arrives as `EVENT_OBJECT_CLOAKED` →
  `WindowEvent::Hidden` (its removal as `EVENT_OBJECT_UNCLOAKED` → `Shown`).
  `handle_window_hidden` therefore ignores live cards: before live cards
  existed it unmanaged a cloaked window of a displayed workspace (observed
  on the real machine — the window was re-managed on uncloak and switched
  the stage), which would destroy every live card the moment it was
  created. `handle_window_shown` treats the uncloak of a live card as an
  OS-initiated restore.
- A window cloaked while iconic and then restored natively stays cloaked and
  keeps rendering: the shell's cloak is independent of the minimize state
  (`stage_runtime_smoke`, window B's OS-initiated minimize).
- `ShowWindowAsync(SW_RESTORE)` restores a minimized window **and activates
  it**: the window becomes the OS foreground window and
  `EVENT_SYSTEM_FOREGROUND` follows. The live card conversion used it for
  the cloaked, natively minimized window, so every OS-initiated minimize —
  and every window revived at WM start — fired a focus event for its own
  live card, which `handle_window_focused` took for an OS-initiated restore;
  the focus override cannot catch it (the live-card check runs before it,
  and the event is not stale: the cloaked window really was the foreground).
  Observed on the real desktop: `Focused` 12.5 ms after the minimize event,
  `Restoring activated live card` 10–14 ms after `Window minimized`, the
  window back as a `Tiling` window. `ShowWindowAsync(SW_SHOWNOACTIVATE)`
  restores the window without activating it (measured on a minimized form:
  `IsIconic` false, foreground unchanged; and on the real desktop: no
  `Focused` event after the minimize), so the conversion uses it
  (`NativeWindowWindowsExt::restore_without_activation`). With the smoke
  test's helper, which pumps messages every 40 ms, the OS did not activate
  the cloaked window even for `SW_RESTORE` — presumably the shell's cloak
  had landed by then and a cloaked window is not activated — so the smoke
  test's activation check is not red for an activating restore; the
  real-desktop repro is (§9).
- Cloaked windows appear in Alt+Tab on the reference machine (Windows 11 build
  28000) with a live thumbnail, and keep their taskbar button; activating one
  from either is an OS-initiated restore (§3, *Live cards*).
- The window manager's own cloak outlives the process: a cloaked window stays
  invisible after the WM exits or crashes. The exit paths uncloak (and
  minimize) live cards themselves; for a crash, the WM marks live cards
  with a window property (`SetPropW`, `GlazeWM.StageLiveCard`) that the
  watcher reads to minimize exactly those windows and show everything else.
- The Windows Graphics Capture yellow indicator border is disabled per session with
  `SetIsBorderRequired(false)`; this only succeeds when the once-per-process borderless
  access request (`RequestAccessAsync(Borderless)`) was granted. If disabling fails, the
  session keeps capturing with the border visible and a warning is logged once. On
  consumer Windows 10 (builds 19041–19045) the borderless API does not exist, so the
  strip does not capture visible windows there: only cloaked live cards are captured,
  whose indicator border is not visible on screen, and `live_cards` is forced on.
- `FrameArrived` is the only safe moment to call `TryGetNextFrame`; with an empty pool the
  call blocks. `FramePool.Recreate` hangs while a handler is registered and is not needed:
  frame sizes follow window resizes automatically.
- A capture frame must be released promptly: with a single-buffer pool, a held frame stops
  delivery. Textures handed to Direct2D need `D3D11_BIND_SHADER_RESOURCE`, otherwise bitmap
  creation blocks forever.
- Raw input registration is a per-process singleton per device class and belongs to the
  event loop's `MouseListener`.
- `Windows.Graphics.Capture` rejects windows with `WS_EX_TOOLWINDOW` or `WS_EX_NOACTIVATE`.
  The strip's own window has both styles and is additionally excluded from capture with
  `WDA_EXCLUDEFROMCAPTURE` (not in builds with the `test_utils` feature, so tests can take
  screenshots of it).
- The strip window is `WS_POPUP` with `WS_EX_TOOLWINDOW | WS_EX_TOPMOST |
  WS_EX_NOREDIRECTIONBITMAP | WS_EX_NOACTIVATE`; it never becomes the foreground window.
- A `WS_EX_NOREDIRECTIONBITMAP` window composed through DirectComposition hit-tests
  its whole rectangle uniformly, and neither `WS_EX_TRANSPARENT` nor `HTTRANSPARENT`
  (documented to pass through only to windows of the same thread; the desktop is
  explorer.exe) produces click-through on it — measured: the same click signed a
  logon screen in with such an overlay moved aside and did nothing with it in place,
  while `WindowFromPoint` reported pass-through (a hit test is not evidence here, a
  real click is). The mechanism that does work is a window region (`SetWindowRgn`): it
  clips the composed content and the input together, so outside the region the window
  neither draws nor receives clicks (they reach the window underneath across
  processes) and inside it both happen, even where pixels are transparent. The region
  is therefore the frame's drawn bounds ∪ the card hit rectangles, applied before the
  frame is committed and 1 px oversized for anti-aliased edges; while a card is
  dragged it is cleared so the enlarged window is interactive everywhere (§4,
  *Input region*). A failed `SetWindowRgn` is warned and leaves the previous region.
- DirectComposition allows one target per window: a canvas whose device was lost must be
  released before a new one is created for the same window.
- A panic or a forced exit while Direct3D/WinRT capture objects are alive can hang process
  teardown. Platform wrappers return `Result` instead of panicking, and teardown follows
  the order sessions → canvas → window → COM.
- DirectWrite renders the close button's `×` on this machine with the `FontCache` service
  disabled; there is no GDI fallback. `Canvas::draw_text` keeps its text single-line
  (`DWRITE_WORD_WRAPPING_NO_WRAP`, character-level ellipsis trimming via
  `CreateEllipsisTrimmingSign` + `SetTrimming`, a one-line-tall layout rect, line breaks
  flattened to spaces) because the bindings expose no `SetMaxLines`; the `×` never needs
  the trimming.
- The corner app icon overlay is drawn in strip space, not in a card's 3D transform: it is
  never tilted, perspective-transformed, clipped or blurred; only its position and size
  follow the card's appear/hover scale.
- Direct2D's `DrawBitmap` perspective transform multiplies the row vector `(x, y, 0, 1)`
  (the bitmap lies in the plane `z = 0`) and divides by
  `w = x · m14 + y · m24 + z · m34 + m44`. A perspective term placed only in `m34`
  therefore does nothing: the rotated depth must reach `w` through `m14`, which is what
  `CanvasTransform::y_rotation` does (translation and vertical pivot are weighted by `w`
  so they survive the division). Measured on the reference machine: the old matrix drew
  every card column exactly 112 px tall; the current one 112 px at the outer edge and
  ≈ 101 px at the inner edge.
- An axis-aligned clip layer (`PushLayer` with a rounded-rect mask) is applied in
  un-transformed device space and truncates the perspective quad of a bitmap drawn with
  a 4×4 transform. Rounded corners are baked into stills and the card surface instead of
  being clipped at draw time.
- A non-activating window gets no mouse input outside its own window, and `SetCapture`
  does not change that: capture only redirects input the capturing window is already
  entitled to. A drag that may leave the strip is therefore tracked by polling
  `GetCursorPos` and `GetAsyncKeyState(VK_LBUTTON)` on the strip thread instead of relying
  on window messages. During a drag the overlay window is additionally enlarged to the
  whole working area (§5), so the dragged card can be drawn anywhere on the monitor and
  releases inside the working area arrive as input; releases outside it are only seen by
  the poll. The enlarged window keeps `WS_EX_NOACTIVATE`, `MA_NOACTIVATE` and its topmost
  band — it never becomes the foreground window — and covers the whole working area
  (topmost, but transparent except for the drawn cards and outline) for the duration of
  the drag only. Its swap chain is resized with it (`StripWindow::set_window_rect`, then
  `StageCanvas::resize` outside any open frame), and a frame is rendered in the same
  iteration so the enlarged or restored window never shows stale content for long.
- A popup menu needs a foreground owner. Tracked from the non-activating strip window it
  opened, but received no keyboard input (Escape did nothing), ended in a menu mode that
  swallowed the following click, and left the foreground window NULL. The menu is
  therefore tracked from a hidden, activatable `WS_POPUP` window of the strip thread,
  which is made the foreground window first (allowed because the process received the last
  input event — the right click — with the `SendInput` bypass as a fallback), followed by
  a posted `WM_NULL` to end the menu mode and `SetForegroundWindow` back to the window
  that was foreground before. The strip window itself keeps `WS_EX_NOACTIVATE` and
  `MA_NOACTIVATE` and never takes the foreground. The owner window is created, used and
  destroyed on the strip thread only (destroyed with `StripWindow`).
- The minimizes of a stage switch change the OS focus asynchronously and can make the OS
  pick a window the WM did not choose. `apply_intent` therefore restarts the existing
  focus override (`unmanaged_or_minimized_timestamp`) after the switch: for 100 ms
  `handle_window_focused` reassesses focus events against the WM's focus container.
  The automatic switch of an entering window restarts it the same way.
- The WM's own focus sync fires foreground events too, and they arrive late. Observed
  on the real desktop (two applications on the stage, ZCode holding the foreground,
  clicking another application's card): the first minimize's `platform_sync`
  re-focused the WM's focus container (`Setting focus to window: ZCode`), the next
  command minimized ZCode into a live card, and the foreground event the re-focus
  had queued reached `handle_window_focused` 8 ms later — a live card was the
  foreground window, which the handler took for an OS-initiated restore: ZCode came
  back, its entering switch minimized the just-restored card's windows again, and the
  click was undone. The live-card restore therefore runs **after** the focus
  override check: within the 100 ms after a minimize a foreground event is the
  WM's own and is overridden like any other; the OS-initiated restore of a live
  card (taskbar, Alt+Tab) comes later and is unaffected
  (`focus_event_for_a_live_card_within_the_override_window_keeps_it`).
- The card slots are kept per monitor. A single list for all strips broke with two
  displays: each monitor's `arrange` removed the cards that were not in *its*
  snapshot, so the second monitor's snapshot forgot the first monitor's slots
  (observed on the reference machine: `Card slots of \\.\DISPLAY1` then a
  `\\.\DISPLAY2` list without them). A vacated slot is looked up on the window's
  own strip (`StageManager::strip_of`).
- The OS minimize/restore animation is a DWM transition. Setting
  `DWMWA_TRANSITIONS_FORCEDISABLED` to `TRUE` on the window (`DwmSetWindowAttribute`,
  `NativeWindowWindowsExt::disable_transitions`, from `manage_window`) turns it off,
  so the strip's flight is the only animation the user sees; the attribute is
  harmless on windows that are never minimized.
- A minimize is asynchronous: `ShowWindowAsync(SW_MINIMIZE)` returns at once, the
  window's `EVENT_SYSTEM_MINIMIZESTART` arrives later, and by then `IsIconic` is
  already true and the native frame rect is the minimized placement. The WM state
  becomes `Minimized` only in `handle_window_minimized`; the rect a flight starts from
  is therefore not the native window's: for a WM-requested minimize it is the frame
  rect recorded when the request was made (`window_frame_rect` while the minimize is
  pending), for an OS-initiated one the tree's rect (the layout rect with the border
  delta) before the state changes. Because the window stays visible and in the tree
  until the event arrives, a redraw in that window would lay it out as a visible
  window (and restore it natively) — the pending request is what excludes it from
  the layout and from redraws (§5, *Pending minimizes and the layout*). A window
  whose thread never processes the minimize would stay excluded forever; the
  safety valve (`PENDING_MINIMIZE_TIMEOUT`, 2 s) forgets the request and lays the
  window out again.
- A restore is asynchronous in the other direction: `SetWindowPlacement(SW_RESTORE,
  WPF_ASYNCWINDOWPLACEMENT)` (`NativeWindowWindowsExt::restore(Some(&rect))`) returns
  before the window is visible, and `SetForegroundWindow` on an iconic window
  activates it without restoring it. The WM therefore owns the whole restore of a
  WM-initiated flight: `needs_native_restore` is false while the window is in flight
  (the window stays iconic through the redraw that positions it), `sync_focus` skips
  the native focus of an in-flight window, and the landing restores it to its layout
  rect and focuses it; the `EVENT_SYSTEM_MINIMIZEEND` the restore produces finds the
  WM state already visible and changes nothing.

### 9. Verification status

Verified on the reference machine (Windows 11 build 28000, single 1920×1080 monitor at
100 %, 42 px taskbar) by `stage_runtime_smoke`: strip shown without stealing the
foreground window; live sessions of the displayed workspace's windows feed stills that
minimized windows show on their cards, including updates received while live; two
minimized windows of the same application (PowerShell) form one card whose layers follow
the minimize order; a window minimized from the start and never captured is drawn as a
dark placeholder card — its surface measures ≈ 107 px tall in a column 20 % into the
card and ≈ 101 px 12 px inside its inner edge, i.e. a trapezoid. Clicking a card emits
`SwitchToCard` with its applications and every window ID front-first and clicking its
close button emits `CloseWindows`. A drag released inside the strip (empty strip area)
and a drag released on the taskbar (outside the working area, seen only by the cursor
poll) emit nothing and leave the overlay window at the strip rect (235 × 1038). While
the PowerShell card is dragged out of the strip and held over the stage, the overlay
window's rect is the whole working area (1920 × 1038) and every pixel of a 2 × 40 sample
at the stage's inner edge (working area left + 235) has the outline colour (fraction
1.00); the release emits `AddToStage { app_keys: ["powershell"], window_ids: [A, B] }`
and the window is back at 235 × 1038. Applying it like `apply_intent` (the visible
application is the placeholder application; restore both windows) and minimizing window
A again shows one group card with windows A and C on the centered one-card page whose
click emits `SwitchToCard` with both applications and both windows: the group survived
being added to the stage. Right-clicking the grouped card opens the native menu (a
visible `#32768` window of the WM process; the screenshot area at the click point is
100 % changed while it is open); Escape dismisses it with the foreground window
unchanged, no intent and no swallowed click (the next left click emits `SwitchToCard`
again); clicking `Ungroup` emits `UngroupCard`, and applying it splits the card back into
the PowerShell card and the dark placeholder card; clicking `Close all windows` emits
`CloseWindows` with both windows; each item click also leaves the foreground window
unchanged. Pausing hides the strip and resuming shows it; shutdown is orderly (about
31 ms, well within the 2 s budget) with no helper process or screenshots left behind.
Flights: a flight of window A's still from its frame (267,120)–(429,252) into the
grouped card (24,472)–(200,584) enlarges the overlay window to the working area
(1920 × 1038, sampled every 4 ms by a helper) and leaves it back at the strip rect
(235 × 1038) afterwards; a screenshot taken 60–75 ms into the flight differs from a
baseline of the 20 px band right of the strip in 22–24 % of its pixels (the picture
crossing the band) and a screenshot after the flight in 0.00 % (the desktop again).
A WM-initiated restore of a natively minimized helper window (`update_window_state`
→ Tiling) keeps the window iconic through a `flight::land_due` before the landing
time and through the 450 ms the probe observes (overlay 1920 wide during the flight,
235 after it), and the landing restores it; its `handle_window_minimize_ended` leaves
the WM state unchanged. A new helper window shown and managed with the stage manager
enabled switches the stage inside `manage_window` (the new window is the WM's
focused container, so no entering mark is left): the window of the application
outside the entering window's own application and group gets its pending minimize
at once (WM state still `Tiling`, request time and its frame rect 1077–1498
recorded, no native minimize yet), then becomes iconic; its minimize event ends the
request, reports a flight starting from exactly that recorded rect (overlay 1920
wide, 235 after it) and makes it `Minimized` in the tree, while the windows of the
entering window's own application and of its group were never marked and stay
visible and natively shown; the strip then shows the flight application's card
first (a captured still, brightness 214, ahead of the group card).
Live cards: a WM-initiated minimize of window B through `update_window_state`
(recorded like a stage switch's minimize, so the group is kept) cloaks the
window and converts it at once — WM state `Minimized`, a live card, no pending
OS minimize, `DWMWA_CLOAKED` set and the window not iconic, a flight queued from
the window's frame rect, and the snapshot lists it both as a card layer and as
a live window; after the flight landed, the helper turns the cloaked window
green and the group card's front layer shows green (fraction 1.00). A
WM-initiated restore of that card defers the native side: `land_due` before
the landing time changes nothing (the window stays cloaked), the landing
uncloaks it, visible and not iconic, and the WM's sync that the landing runs
neither repositions nor shows it early. The automatic switch's minimize
becomes a live card inside `manage_window` (cloaked, `Minimized` at once, a
later minimize event changes nothing, flight from the on-stage frame rect),
and the strip shows its live card first (brightness 214).
An OS-initiated minimize of window B (minimized natively with
`ShowWindowAsync(SW_MINIMIZE)`, then `handle_window_minimized` like the
WM's event loop runs it) cloaks it and restores it natively without
activating it: a live card, WM state `Minimized`, `DWMWA_CLOAKED` set, not
iconic, the foreground window unchanged, and the events the conversion
produces (`handle_window_minimize_ended`, `handle_window_hidden`, and a
`handle_window_shown` while the card is still cloaked) leave it a live
card — the last check fails with an unconditional restore in
`handle_window_shown`. The phase runs after the automatic switch because a
user minimize detaches its application from its group. The foreground
sample (every 5 ms for 600 ms) did not catch an activating restore with
`SW_RESTORE` in this environment (§8), so the Focused path was verified on
the real desktop instead: a title-bar minimize (`WM_SYSCOMMAND`,
`SC_MINIMIZE`) of a WinForms window restored the card 10–14 ms after
`Window minimized` with `SW_RESTORE` (3 of 3 runs: cloaked and iconic at
+22 ms, back as a visible, focused `Tiling` window at +40 ms), while with
`SW_SHOWNOACTIVATE` the window stays a cloaked, unfocused live card with
WM state `Minimized` (3 of 3; the WM log shows no `Focused` event after the
minimize), and a WM start with minimized windows on the displayed workspace
revives them without restoring any (no `Restoring activated live card` in
the log, where the first revived window used to be restored).
Card slots (`-v` logs `Card slots of <device>` on every change): in the smoke test the
placeholder card (minimized from the start) takes the first slot and the PowerShell card
is appended when its windows are minimized (`[placeholder-app]` →
`[placeholder-app, powershell]`); grouping merges them in place, ungrouping splits the
group card in place (`[placeholder-app, powershell]`), the automatic switch appends the
flight card, and the OS-initiated minimize that detaches `powershell` from the group
splits the card in place (`[placeholder-app, powershell, flight-app]`). On the real
desktop, restoring a card's window through `toggle-minimized` compacted the strip
(`[light-wings, rustyfiles, ZCode]` → `[light-wings, rustyfiles]`); clicking the
first card with another application on the stage put the minimized application's
card into the clicked slot while the clicked card was still there
(`[ZCode, light-wings, rustyfiles, Weixin]`) and left it there once the card left
(`[ZCode, rustyfiles, Weixin]`), with light-wings on the stage and no
`Restoring activated live card` — before the focus override came first, that click
undid itself through the late foreground event (§8). The manual-minimize repro and
the windows it spawned were appended (`…, [light-wings], [WindowsTerminal],
[powershell]`) and compacted again when they closed. Both displays kept their own
slot lists.
The smoke test raises its own strip above the machine's before every simulated
click: a window manager running on the same machine with the Stage Manager on
docks a topmost strip at the same edge. One built with the `ui_access` feature
keeps it in the UIAccess band, which no window of a normal process can rise
above — the smoke test then has to be built with `--features ui_access` as
well (as on the reference machine, where the running WM has `uiAccess`).
Run the smoke test with no window manager running on the machine and the
strip area clear (exit the window manager first: its live cards become
minimized windows, and the desktop behind the strip shows through where the
strip is transparent, which the placeholder card's measurements rely on).
A window manager running on the machine manages the test windows too and
interferes: with the Stage Manager on it switches stages for them (the
automatic switch phase then sees its windows minimized natively), and with
live cards on it converts their OS-initiated minimizes itself before the
test does.
The menu owner pattern was first confirmed with a throwaway Win32 harness (hidden
`WS_POPUP` owner: Escape returns 0, item clicks return the item ID, the foreground is
restored, the next click is delivered). Hover, wheel paging, edge fade, stacking
geometry, the hit rect (slot box plus the 24 px blank hit margin below it, which selects
the card), app icon placement (including group card icons), the drag state machine
(threshold, follow beyond the strip width, stage outline on/off, drop rules — stage,
strip, outside the working area —, cancel cases, wheel ignored, right-docked mirroring
with negative x), `commands_for` (switch, close, add to stage), the grouping rule
(`stage_group_keys`) and the group rules including the switch-minimize recordings
(kept, consumed once, expired after 10 s), the entering predicate (`is_entering`: tiling
and fullscreen windows of a displayed workspace, not floats, minimized, stowed,
startup or paused windows), the automatic switch plan (`windows_to_minimize_for`: own
application and group kept, floats of other applications included, minimized, hidden,
pending and stowed windows skipped), the entering marks (consumed once, dropped by
`sync` when the window stops qualifying or the stage manager is disabled),
the live cards (`StageManager` bookkeeping: marked, pruned by `sync` once
not minimized, taken once by the restore path, dropped when disabled;
`plan_minimize` preferring live cards for displayed workspaces only and
falling back to the native minimize, also when the shell cannot cloak the
window; `card_frame_due` throttling to `LIVE_CARD_FRAME_INTERVAL` unless
hovered; `windows_to_revive` and `live_cards_to_minimize` /
`minimize_live_cards`; live cards as cards and live windows in
`build_snapshot`; `windows_to_update` and `windows_to_bring_to_front`
skipping live cards and `needs_native_restore` false for `Minimized`; the
live-card window property marker in `wm-platform`),
the manage-time switch (`enter_stage`: foreground or focused window switches at once,
otherwise the mark is stored), the switch command order (`commands_for`: other
applications minimized first, card restored back to front, front window focused),
the pending minimize (the rect computation excluding a pending sibling with
normalized sizes and gaps only between the laid-out containers in horizontal and
vertical splits, the pending window's own rect, the re-inclusion after the timeout;
`mark_minimize_pending` recording the request with the window's frame rect and
queuing its siblings; the redraw skipping pending windows and bringing none of them
to front; `window_frame_rect` returning the recorded rect; `needs_native_restore`
with a pending and with an expired request; the minimize events ending the request;
the safety valve `forget_expired_pending_minimizes` with `pending_minimize_expiry`),
the deferred
landings (`take_due_landings`, `next_landing`, `forget_flight`), `needs_native_restore`
with an in-flight window, the flight motion (`flight::pose` at 0, half and full
duration with worked rectangles and tilts, the inner-edge fallback and its fades, the
right-docked tilt sign, the 220 ms end time) and the presenter's flight targets
(`card_front_rect`, `inner_edge_rect`) are covered by unit tests; the perspective
transform's geometry by `wm-platform` unit tests, as is the menu owner window (hidden,
activatable, destroyed with the strip). The input region rule
(`runtime::input_region_rects`, `Presenter::interactive_rects`) is covered by unit
tests: drawn card bounds (scaled about the center), app icons, close buttons, the
visible cards' hit rectangles, right-docked mirroring, the window-local translation and
1 px padding, ignoring the stage highlight, and an empty frame having no region; the
smoke test's `verify_input_region` phase probes the live window (`GetWindowRgnBox`
region box smaller than the strip rect, `WindowFromPoint` over the blank strip not
returning the strip window while a card still does, and no region while a drag is held).

Not verified on real hardware: the automatic switch triggered by a real OS focus event
(the smoke test manages the new window and the switch runs inside `manage_window`;
`handle_window_focused` compares against the real foreground window, which the test
must not take), live cards against real applications (a taskbar or Alt+Tab activation
of a live card through `handle_window_focused` / `handle_window_shown`, the
OS-initiated minimize through a physical click on a title-bar minimize button
(its `WM_SYSCOMMAND`/`SC_MINIMIZE` message is verified, see above), pause and
exit turning live cards into minimized windows, the watcher's crash cleanup, and
whether Tauri/WebView2 (light-wings, openidea) and GPUI (RustyFiles) windows keep
rendering while cloaked — they were minimized and could not be measured), the stage
switch against real applications (the
minimize → restore → focus sequence with the 100 ms focus override, in particular with
slow or foreground-locking apps; in particular whether the outgoing windows really
keep their rects until they vanish and the restored ones appear at their final rects),
the hung-window safety valve against a real hung window, the landing's native focus against real applications,
the detach-on-minimize rule against real minimize
events, `AddToStage` applied by the real WM thread (the smoke test applies it in a mock),
the flight deferral with several concurrent flights (a real card click restores several
windows and minimizes others at once), the OS's own minimize/restore animation being
really suppressed by `DWMWA_TRANSITIONS_FORCEDISABLED` on real applications,
real desktop clicks through the blank strip (left-clicking desktop icons and
right-clicking the wallpaper menu through the strip at rest and during a 220 ms flight;
the region rule and probe are unit-tested and in the smoke test as above, but a real
click through the strip onto the desktop has not been tried by hand yet),
visual flicker of the overlay window when it is enlarged and shrunk around a drag or a
flight, other
Windows 10 22H2 (build 19045.6466) is accepted by the gate and its live-card/capture
behaviour was verified by hand (live cards update, no border at the cloaked window's
original position), but every automated smoke run was on Windows 11 build 28000; the
Windows 10 mode on other Windows 10 builds, Windows 11 builds (including stable
24H2/25H2), multi-monitor behaviour (a release on
another monitor), the GPU-device-loss recovery path, right-docked strips (the enlarged
window's leftward growth and the negative-x translation are covered by unit tests only),
elevated windows
(shown as placeholders), the blank hit margin below a card and the absence of any card
text on real hardware (no `DrawOp` exists for either; only the hit test is unit-tested),
and the outline and menu item hit positions at scale factors other than 100 %. Missing
frames degrade to placeholders.

### 10. Commands and paths

| Item | Value |
| --- | --- |
| Sample config | `resources/assets/sample-config.yaml` (compiled into the binary) |
| User config | `%USERPROFILE%\.glzr\glazewm\config.yaml` (or `--config` / `GLAZEWM_CONFIG_PATH`) |
| Unit tests | `cargo test -p wm` |
| End-to-end smoke test (shows test windows on the primary monitor) | `cargo test -p wm -- --ignored stage_runtime_smoke --nocapture`; add `--features ui_access` when a window manager built with `ui_access` (UIAccess) is running on the machine (§9). Run it with no window manager running and the strip area clear (§9) |
| Lint | `cargo fmt --check` and `cargo clippy --all-targets --all-features -- -D warnings` |
