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
of one application, shows up to three of them as stacked layers with the application icon
at its bottom-left corner, and carries the front window's title. Each window has a still
picture captured while it was displayed, so the user can see and restore a minimized
window (or all windows of an application) without leaving the keyboard-driven tiling
model.

- **Stage**: the workspace currently displayed on a monitor.
- **Card**: one application's minimized windows in a monitor's displayed workspace, shown
  in the strip. Keyed by the application's process name (`app_key`).
- **Layer**: one minimized window drawn inside a card. Up to three layers are drawn, back
  to front; layer 0 is the front layer (the most recently minimized window).
- **Minimize order**: the most-recently-minimized-first order of windows, kept in memory
  only.
- **Live window**: a non-minimized window of a monitor's displayed workspace whose
  capture session keeps its still picture fresh.
- **Strip**: the region reserved at a monitor's screen edge that shows the cards.
- **Snapshot**: the immutable description of what every strip shows, built on the WM
  thread from the container tree.
- **Intent**: a user action on a card (`RestoreWindows` or `CloseWindows`), sent back to
  the WM thread as commands.
- **Presenter**: the pure state machine (hover, scroll, animations) that turns
  snapshots, input and elapsed time into draw instructions and intents.
- **Still**: a card-sized GPU texture holding a window picture.

The feature is **opt-in** (`stage_manager.enabled`, default `false`) and **Windows 11
only** (build 22000 or newer). On Windows 10 and macOS the config is parsed but the
feature stays off, nothing is reserved, and a warning explains why.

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

Cards are applications: the minimized windows of a monitor's displayed workspace are
grouped by the cached native process name (`process_name`), so no configuration key
controls the grouping. Out-of-range values are rejected when the config file is read.
Unknown keys are ignored, as everywhere else in the config.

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
one `CardSnapshot { app_key, windows }`; `windows` keeps every minimized window of the
application, most recently minimized first, and the first window is the front layer.

**Order.** Most recently minimized first. The minimize order (`snapshot::MinimizeOrder`)
lives in memory only (`WmState.stage_manager`), is updated whenever a window becomes
minimized (`handle_window_minimized`), and is pruned on every sync to windows that are
still `WindowState::Minimized`. Windows never recorded (e.g. already minimized at WM
startup) come after recorded ones in focus order. After a restart the order falls back to
focus order. Cards are ordered by the most recently minimized window of each application
(first occurrence while walking the ordered minimized windows); windows inside a card
follow the same order.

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

**Live windows.** The displayed workspace's non-minimized windows, in focus order; the
runtime keeps a live capture session for each so its still is ready when the window is
minimized. Cards and live windows are the two halves of the displayed workspace's
windows.

**Strip visibility.** A monitor's strip is hidden while any window of its displayed
workspace is in `WindowState::Fullscreen` (which covers both maximized and true
fullscreen), and while the window manager is paused.

**Reservation.** While a monitor's strip is visible it reserves the same width,
regardless of how many cards are shown, so the tiling layout never shifts:

```
reserved = edge margin (24) + on-screen width of a hovered card + inner margin (24)
```

in logical pixels, scaled by the design unit `scale_factor * card_width / 176`
(`stage_manager::reserved_width`; the hovered card is upright at scale 1.06, so 24 +
176 × 1.06 + 24 = 234.56 → 235 px at the default size and scale 1.0; 469 px at
`card_width: 352` and scale 1.0, and at scale factor 2.0). A monitor whose strip is
hidden, disabled or failed reserves nothing and the layout gets the full working area
back. The reservation is stored on the monitor (`Monitor::set_strip_reservation`, type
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
| Card | 176 × 112, tilted 24° about the vertical axis through its outer edge (the screen-edge side; the inner edge recedes to 112 / (1 + 176 · sin 24° / 640) ≈ 101 px at rest, centred on the card), perspective distance 640, corner radius 8 |
| Stack layers | at most 3; each layer behind the front shrinks 10%, shifts up 8% of the card height (8.96 px) and towards the stage 1.4 × that step |
| Strip layout | slot box 130 px tall (112 + 2 × 8.96 = 129.92 → 130, room for the three-layer stack), 36 px gap whose first 24 px hold the label |
| Margins | 24 px from the screen edge, 24 px to tiled windows |
| Hover | upright (tilt 0°), scale 1.06 |
| Motion | shift spring 0.42 s with damping ratio 0.86; appear/leave 0.30 s critically damped, opacity 0 → 1, scale 0.9 → 1 |
| Edge fade | first and last visible card are blurred (sigma 6 px) at 0.6 opacity while more cards exist beyond them; the hovered card is never faded |
| App icon | 38 px at the bottom-left corner of the front layer; 22% of its size overhangs the card's left edge, 30% hangs below its bottom edge; never tilted, scales with the card's appear/hover scale; opacity follows the card (appear/leave and edge fade 0.6), never blurred |
| Label | 24 px tall below the stack; text is the front window's title, indented `(1 − 0.22) × 38 + 4 = 33.64 px` from the card's left edge so it starts right of the corner icon; single line, truncated with `…` |
| Placeholder | a layer without a still draws the strip's cached dark card surface (a still-sized picture with baked 8 px rounded corners, one per strip) with the same tilt about its outer edge; the front layer additionally shows the window icon centered at 48 px, tilted with the card |

With the default constants at scale factor 1.0, the slot box is 130 px and the slot
period is 166 px (130 + 36). On a 1050 px strip six cards fit: (1050 − 48 + 36) / 166 =
6.25 → 6; the centered page is 6 × 130 + 5 × 36 = 960 px tall, so the first slot starts
at y = 45 px and slot ys are 45, 211, 377, 543, 709, 875. Each slot rect is 176 × 154 px
(130 px slot box plus 24 px label zone); the front card of the first slot is 176 × 112 at
(24, 63), its label zone starts at y = 175 and its resting app icon is (16, 148, 38 × 38).

Every constant in the table (including margins, pitch, label zone, fonts, close button,
corner radius, blur sigma, icon sizes, stack geometry, and perspective distance) is
multiplied by the design unit `scale_factor * card_width / 176`, so the whole strip scales
proportionally with `card_width` and the monitor's scale factor. Rects are rounded to
whole physical pixels when constructed.

A spring's duration is its 2 % settling time.

**Interaction** (`presenter::Presenter`):

- Hovering a card straightens it upright (0°) and enlarges it (1.06) and shows a close
  button.
- A click is a press and release on the same card. On the close button it closes every
  window of the card (`CloseWindows`); elsewhere on the card it restores (unminimizes)
  every window and focuses the card's front window (`RestoreWindows`, which runs
  `ToggleMinimized` on each window back to front — least recently minimized first — and
  then `Focus` with the front window's container ID; restoring a window activates it, so
  restoring the front window last makes its foreground grab the final one). Windows beyond
  the three drawn layers are included.
- The wheel scrolls by one card per 120 units of delta, accumulating touchpad deltas and
  wrapping around; it is a no-op while every card fits. It never produces an intent.

No keybindings or `InvokeCommand` / `WmEvent` variants were added: keyboard workspace
switching keeps using `focus --workspace …`, and moving windows between workspaces keeps
using `move --workspace …`.

### 4. Components and ownership

| Crate / module | Responsibility | State it owns |
| --- | --- | --- |
| `wm-common::parsed_config` | `StageManagerConfig`, `StripSide`, validation | none |
| `wm::stage_manager::{snapshot, layout, spring, intent, presenter}` | Pure rules and geometry described above | none (the presenter holds only its own animation state) |
| `wm::stage_manager::StageManager` (on `WmState`) | Facade used by the WM thread: records minimizes, applies config, builds snapshots, applies reservations, hands out the intent receiver | Minimize order, intent channel, runtime handle |
| `wm::stage_manager::runtime` (Windows only) | `StageRuntime` on the WM thread owns one strip thread per monitor; each thread owns its overlay window, canvas, presenter, captures and stills | Threads; on each strip thread everything bound to it |
| `wm-platform::stage_strip` (Windows only) | `StripWindow` (overlay window and message pump), `StripWaker`, `StripComInit`, `StripInput`, `window_icon`, `wait_for_vsync` | Win32 window on its thread |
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
       prune minimize order
       build_snapshot
       reservations on monitors  ──────────────────►  Presenter::apply_snapshot
       StageRuntime::update (diff per monitor)           Presenter::frame(dt) → DrawOp list
                                                          live captures → stills → StageCanvas
StageIntent  ◄────────────────────────────────────── on_button_up
  → tokio::select! arm → to_commands → process_commands
```

- **WM thread.** `handle_window_minimized` records a window's minimize right after its
  state becomes `WindowState::Minimized`. `StageManager::sync` runs inside
  `platform_sync`. It builds one snapshot of the whole tree, applies the reservations,
  and forwards to each strip thread only the monitors whose `MonitorStrip` changed
  (`PartialEq`), so an idle window manager produces no work on the strip threads.
- **Strip thread.** Started by `StageRuntime` when a monitor first appears in a snapshot,
  keyed by the monitor's device name. Each iteration drains its commands and the overlay
  window's buffered input, polls the captures, reconciles the capture plan, renders when
  something changed or an animation is running, and then waits for the next vblank while
  animating or up to 500 ms for input otherwise. It is woken by `StripWaker` (a no-op
  window message) whenever the WM thread sends a command or a capture frame arrives.
- **Platform event-loop thread.** Owns the process-wide raw input registration through
  `MouseListener`. Wheel input is delivered there as `MouseEvent::Wheel` and forwarded by
  the WM thread with `StageManager::forward_wheel`; a strip applies it only when the
  cursor is inside its own window. The strip window never registers raw input itself,
  because the registration is a per-process singleton per device class.
- **WGC threads.** `FrameArrived` callbacks only wake the strip thread.

Intents travel over an unbounded tokio channel into the main `tokio::select!` loop, the
same way system-tray actions do, and are turned into commands with
`StageIntent::to_commands`; each command pair is processed in order (`RestoreWindows`
runs `ToggleMinimized` on every window of the card back to front, then `Focus` on the
front window's container ID; `CloseWindows` runs `Close` on every window of the card in
order).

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
  Borderless)`) on its own thread so the WM thread is never blocked. Each capture session
  then disables the Windows Graphics Capture yellow indicator border with
  `GraphicsCaptureSession::SetIsBorderRequired(false)` before `StartCapture`. If that
  call fails (for example because the capability is denied), a warning is logged once and
  the session keeps capturing with the border visible.
- **Live sessions** run for every live window of the displayed workspace
  (`MonitorStrip::live_windows`), i.e. every non-minimized window of that workspace. A
  session is started when the window enters `live_windows` and closed when it leaves
  (when the window is minimized, its workspace stops being displayed, or the window is
  destroyed); each of its frames refreshes the window's still. Minimized windows yield no
  capture frames (§8), so a card layer shows the still captured while its window was
  displayed. There are no one-shot or temporary still sessions. A session that fails to
  start backs off (1 s, doubling, capped at 30 s).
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
- **App icons**: the front window's icon (`window_icon`, resolved once per window with
  hung-window timeouts) is drawn as the untilted corner overlay of every card, and as
  the centered icon (48 px) of a placeholder front layer. Card layers besides the front
  never draw a centered icon. A missing icon is skipped.
- **Placeholders**: a layer without a still is drawn from the strip's cached **card
  surface** (`StageCanvas::create_card_surface`: a still-sized picture filled with the
  dark surface colour inside an 8 px rounded rect, fully transparent outside it). The
  surface is created lazily outside an open frame, once per still size, and dropped with
  the other pictures when the GPU device is rebuilt; it is drawn exactly like a still,
  so placeholder cards tilt about their outer edge too. The front layer additionally
  shows the window's icon centered (48 px) with the card's transform and no clip. This
  covers windows that cannot be captured (elevated, startup-minimized, or rejected by
  `CreateForWindow` because of their window styles) and windows whose capture has not
  produced a frame yet. Every card still gets the corner app icon overlay and its label.
- **Drawing ops**: per card the presenter emits every layer back to front
  (`DrawOp::Card`), then the corner app icon (`DrawOp::AppIcon`, front window ID, final
  axis-aligned strip-local physical-pixel rect, card opacity, no tilt/clip/blur), then
  the label (`DrawOp::Label`, front window title), then the close button while hovered.
  Layer ops share the card's tilt, scale, opacity and blur; edge-faded cards dim and blur
  all layers and dim the app icon, which stays sharp. The renderer scales each layer
  about its center, then draws its picture with the 4×4 perspective transform
  `CanvasTransform::y_rotation(tilt, outer_edge_x, center_y, 640 × unit)` (a rotation
  about the vertical axis through the midpoint of the outer edge: the left edge of a
  left-docked strip, the right edge of a right-docked one, where the presenter mirrors
  rects and negates the tilt) and **no clip** — the rounded corners are part of the
  pictures, and an axis-aligned clip would truncate the perspective quad (§8).
- **Labels** are drawn single-line: line breaks are flattened to spaces, word wrapping
  is disabled, and text wider than the indented label rect is trimmed at the character
  level with an ellipsis (`…`).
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
| Startup | `StageManager::apply_config` runs at the start of `WmState::populate`; strip threads start with the first `platform_sync`, once the initial windows are managed, and each overlay window is shown only after its first frame was rendered. |
| Config reload | `apply_config` compares the `stage_manager` section with the running one. Unchanged: strips keep running. Changed: every strip thread is stopped and new ones start on the next sync, followed by a full redraw. |
| Pause (`WmTogglePause`) | Strips hide; they reappear on resume. The reservations stay, because nothing is re-laid out while paused. |
| Display change | A strip follows its monitor's working area and scale factor (window moved, canvas resized, presenter geometry updated). A removed monitor's strip thread is stopped; a new monitor's is started. |
| Exit | `WindowManager::cleanup` calls `StageManager::shutdown`: every strip thread is stopped within the shutdown budget, then all reservations are cleared so windows are restored to their unreserved rects. The strip never changes window state itself, so there is nothing else to restore. |

### 8. Platform constraints the implementation must respect

These were established by hands-on probes on Windows 11 and are load-bearing:

- Cloaked windows keep producing capture frames; hidden (`SW_HIDE`), off-screen, fully
  occluded and minimized windows produce none.
- Minimized windows yield no `Windows.Graphics.Capture` frames; a card layer shows the
  still captured while its window was still a live window.
- The Windows Graphics Capture yellow indicator border is disabled per session with
  `SetIsBorderRequired(false)`; this only succeeds when the once-per-process borderless
  access request (`RequestAccessAsync(Borderless)`) was granted. If disabling fails, the
  session keeps capturing with the border visible and a warning is logged once.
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
- DirectComposition allows one target per window: a canvas whose device was lost must be
  released before a new one is created for the same window.
- A panic or a forced exit while Direct3D/WinRT capture objects are alive can hang process
  teardown. Platform wrappers return `Result` instead of panicking, and teardown follows
  the order sessions → canvas → window → COM.
- DirectWrite renders text on this machine with the `FontCache` service disabled; there is
  no GDI fallback. The bindings expose no `SetMaxLines`, so a single-line label is
  enforced with `DWRITE_WORD_WRAPPING_NO_WRAP`, character-level ellipsis trimming
  (`CreateEllipsisTrimmingSign` + `SetTrimming`) and a one-line-tall layout rect; line
  breaks are flattened to spaces.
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

### 9. Verification status

Verified on the reference machine (Windows 11 build 28000, single 1920×1080 monitor at
100 %): strip shown without stealing the foreground window; live sessions of the
displayed workspace's windows feed stills that minimized windows show on their cards,
including updates received while live; two minimized windows of the same application
(PowerShell) form one card whose layers follow the minimize order (both stills are kept
and shown as each window becomes the front layer); a window minimized from the start and
never captured is drawn as a dark placeholder card — its surface measures ≈ 107 px tall
in a column 20 % into the card and ≈ 101 px 12 px inside its inner edge, i.e. a
trapezoid, and a click on it emits `RestoreWindows` with its ID; clicking the PowerShell
card emits `RestoreWindows` with both window IDs in order and clicking its close button
emits `CloseWindows` with both IDs; pausing hides the strip and resuming shows it; and
shutdown is orderly (about 30–50 ms, well within the 2 s budget) with no helper process
or screenshots left behind (`stage_runtime_smoke`). Hover, wheel paging, edge fade,
stacking geometry, app icon placement and right-docked mirroring are covered by presenter
unit tests; the perspective transform's geometry (pivot edge fixed, inner edge receded,
mirrored for negative tilt) by `wm-platform` unit tests.

Not verified on real hardware: other Windows 11 builds (including stable 24H2/25H2),
multi-monitor behaviour, the GPU-device-loss recovery path, right-docked strips, the
capture border being disabled on a non-borderless-capable machine, and elevated windows
(shown as placeholders). Missing frames degrade to placeholders.

### 10. Commands and paths

| Item | Value |
| --- | --- |
| Sample config | `resources/assets/sample-config.yaml` (compiled into the binary) |
| User config | `%USERPROFILE%\.glzr\glazewm\config.yaml` (or `--config` / `GLAZEWM_CONFIG_PATH`) |
| Unit tests | `cargo test -p wm` |
| End-to-end smoke test (shows test windows on the primary monitor) | `cargo test -p wm -- --ignored stage_runtime_smoke --nocapture` |
| Lint | `cargo fmt --check` and `cargo clippy --all-targets --all-features -- -D warnings` |
