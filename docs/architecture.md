# Architecture

> **Scope.** This document is the living specification for the parts of GlazeWM it
> describes. It currently covers the **Stage Manager** only; it was introduced together
> with that feature and is deliberately not a description of the whole window manager.
> When a change alters anything described here, update the affected section in the same
> commit. Names, defaults, limits and paths below must match the implementation and
> `resources/assets/sample-config.yaml`.

## Stage Manager

### 1. Purpose

The Stage Manager shows the workspaces that are *stowed* (not displayed on any monitor)
as a strip of piles at a screen edge. Each pile carries pictures of its workspace's most
recently used windows, so the user can see and switch to another workspace without
leaving the keyboard-driven tiling model.

- **Stage**: the workspace currently displayed on a monitor.
- **Stowed workspace**: a non-empty workspace that is not displayed on any monitor.
- **Pile**: the card of one stowed workspace in the strip.
- **Layer**: one window picture inside a pile. A pile shows at most 3 layers, most
  recently focused in front.
- **Strip**: the region reserved at a monitor's screen edge that shows the piles.
- **Snapshot**: the immutable description of what every strip shows, built on the WM
  thread from the container tree.
- **Intent**: a user action on a strip (`FocusWorkspace` or `CloseWindow`), sent back to
  the WM thread as a command.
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
| `card_width` | int | `176` | 64–1024 | Width of a pile card in logical pixels; all other dimensions scale with it. |
| `max_cards` | int | unset | 1–20 | Maximum number of visible piles. When unset, as many piles as fit, at most 6. |

Out-of-range values are rejected when the config file is read. Unknown keys are ignored,
as everywhere else in the config.

Window pictures exist only with the default hide method: stowed windows must be
**cloaked** to keep producing frames. With `general.hide_method: hide` or
`place_in_corner` the piles are shown as placeholders and a warning is logged at startup
and on config reload (`StageManagerConfig::hide_method_warning`).

### 3. Behaviour

All rules below are pure functions in `packages/wm/src/stage_manager/` and are covered by
unit tests at the module's interfaces.

**Which workspaces get a pile** (`snapshot::build_snapshot`), per monitor:

- not displayed on any monitor, and
- holding at least one window, and
- activatable on this monitor: `bind_to_monitor` is unset or equals the monitor's index.

Unbound stowed workspaces therefore appear on every monitor's strip.

**Order.** Most recently activated workspace first; workspaces never activated in this
session follow in config/attach order. The activation history
(`snapshot::ActivationHistory`) lives in memory only (`WmState.stage_manager`), is updated
whenever a monitor's displayed workspace changes (on every sync, not only on
`focus --workspace`), and is pruned of workspaces that no longer exist on every sync.
After a restart the order falls back to config order.

**Layers.** The workspace's non-minimized windows in focus order, at most 3;
`hidden_window_count` counts the rest (drawn as `+N`). If every window is minimized, the
single layer is the first window in focus order.

**Strip visibility.** A monitor's strip is hidden while any window of its displayed
workspace is in `WindowState::Fullscreen` (which covers both maximized and true
fullscreen), and while the window manager is paused.

**Reservation.** While a monitor's strip is visible it reserves the same width,
regardless of how many piles are shown, so the tiling layout never shifts:

```
reserved = edge margin (24) + on-screen width of a hovered pile + inner margin (24)
```

in logical pixels, scaled by the design unit `scale_factor * card_width / 176`
(`stage_manager::reserved_width`; 235 px at the default size and scale 1.0, 470 px at
`card_width: 352` and scale 1.0). A monitor whose strip is hidden, disabled or
failed reserves nothing and the layout gets the full working area back. The reservation
is stored on the monitor (`Monitor::set_strip_reservation`, type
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
| Card | 176 × 112, tilted 22° about the vertical axis, perspective distance 340, corner radius 8 |
| Stacked layers | each extra layer 9 px inward, 8 px up, 7% smaller |
| Strip layout | slot box 128 px tall (card plus two stacked layers), 36 px gap whose first 24 px hold the label |
| Margins | 24 px from the screen edge, 24 px to tiled windows |
| Hover | tilt 7°, scale 1.06 |
| Motion | shift spring 0.42 s with damping ratio 0.86; appear/leave 0.30 s critically damped, opacity 0 → 1, scale 0.9 → 1 |
| Edge fade | first and last visible pile are blurred (sigma 6 px) at 0.6 opacity while more piles exist beyond them; the hovered pile is never faded |

Every constant in the table (including margins, pitch, label zone, fonts, badge, close
button, corner radius, blur sigma, and perspective distance) is multiplied by the design
unit `scale_factor * card_width / 176`, so the whole strip scales proportionally with
`card_width` and the monitor's scale factor.

A spring's duration is its 2 % settling time.

**Interaction** (`presenter::Presenter`):

- Hovering a pile straightens and enlarges the whole pile and shows a close button.
- A click is a press and release on the same pile. On the close button it closes the
  pile's front window (`CloseWindow`); elsewhere on the pile it activates the workspace
  (`FocusWorkspace`), whose most recently focused window then receives focus.
- The wheel scrolls by one pile per 120 units of delta, accumulating touchpad deltas and
  wrapping around; it is a no-op while every pile fits. It never produces an intent.

No keybindings, `InvokeCommand` variants or `WmEvent` variants were added: keyboard
switching keeps using `focus --workspace …`, and moving windows between stages keeps using
`move --workspace …`.

### 4. Components and ownership

| Crate / module | Responsibility | State it owns |
| --- | --- | --- |
| `wm-common::parsed_config` | `StageManagerConfig`, `StripSide`, validation, hide-method warning | none |
| `wm::stage_manager::{snapshot, layout, spring, intent, presenter}` | Pure rules and geometry described above | none (the presenter holds only its own animation state) |
| `wm::stage_manager::StageManager` (on `WmState`) | Facade used by the WM thread: records activations, applies config, builds snapshots, applies reservations, drains nothing but hands out the intent receiver | Activation history, intent channel, runtime handle |
| `wm::stage_manager::runtime` (Windows only) | `StageRuntime` on the WM thread owns one strip thread per monitor; each thread owns its overlay window, canvas, presenter, captures and stills | Threads; on each strip thread everything bound to it |
| `wm-platform::stage_strip` (Windows only) | `StripWindow` (overlay window and message pump), `StripWaker`, `StripComInit`, `StripInput`, `window_icon`, `wait_for_vsync` | Win32 window on its thread |
| `wm-platform::stage_canvas` (Windows only) | `StageCanvas`, `Canvas`, `PictureBitmap`, `StageD3DDevice`: Direct3D11, Direct2D 1.1, DirectComposition, DirectWrite | GPU and COM objects on the strip thread |
| `wm-platform::stage_capture` (Windows only) | `is_supported`, `request_borderless`, `WindowCaptureSession`, `CapturedFrame`: `Windows.Graphics.Capture` | Session on the strip thread |

`wm-platform` contains no Stage Manager policy: it does not know what a pile is, never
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
       prune activation history
       build_snapshot
       reservations on monitors  ──────────────────►  Presenter::apply_snapshot
       StageRuntime::update (diff per monitor)           Presenter::frame(dt) → DrawOp list
                                                          captures → stills → StageCanvas
StageIntent  ◄────────────────────────────────────── on_button_up
  → tokio::select! arm → process_commands
```

- **WM thread.** `StageManager::sync` runs inside `platform_sync`. It builds one snapshot
  of the whole tree, applies the reservations, and forwards to each strip thread only the
  monitors whose `MonitorStrip` changed (`PartialEq`), so an idle window manager produces
  no work on the strip threads.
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
`StageIntent::to_command`.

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
card-sized texture) and released immediately; layers always draw stills, never a held
frame. With a single-buffer frame pool, holding a frame stops the delivery of further
frames, so nothing holds one. Only layers of **visible** piles are captured; layers of
piles scrolled out of view (or while the strip is hidden) are captured when they come
into view, and their cached stills are kept while hidden.

- **Live sessions** run only for the front layers of visible piles
  (`Presenter::front_layer_windows`), so live sessions never exceed `max_cards`; each of
  their frames refreshes the window's still.
- **Stills of the other layers of visible piles** come from a temporary capture session
  started when the window comes into view: its first frame is frozen into the still and
  the session is closed. At most one temporary still session runs at a time, so at most
  `max_cards + 1` capture sessions exist momentarily. A session that yields no frame
  within 100 ms is closed and retried with backoff (1 s, doubling, capped at 30 s).
  Nothing is captured on the WM thread and nothing is captured before a workspace is
  stowed, so switching workspaces never waits for a picture.
- **Placeholders**: a layer without a still is drawn as a dark rounded card; only the
  front layer shows the window's icon (48 px, `window_icon`, resolved once with
  hung-window timeouts) and its title, while back placeholder layers are just dark
  cards. This covers windows that cannot be captured (minimized, hung, elevated, or
  rejected by `CreateForWindow` because of their window styles) and the non-cloak hide
  methods.
- At most 64 stills are kept; the least recently used ones are evicted and recaptured at
  the slowest retry rate.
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
| Config reload | `apply_config` compares the `stage_manager` section with the running one. Unchanged: strips keep running. Changed: every strip thread is stopped and new ones start on the next sync, followed by a full redraw. The hide-method warning is re-evaluated. |
| Pause (`WmTogglePause`) | Strips hide; they reappear on resume. The reservations stay, because nothing is re-laid out while paused. |
| Display change | A strip follows its monitor's working area and scale factor (window moved, canvas resized, presenter geometry updated). A removed monitor's strip thread is stopped; a new monitor's is started. |
| Exit | `WindowManager::cleanup` calls `StageManager::shutdown`: every strip thread is stopped within the shutdown budget, then all reservations are cleared so windows are restored to their unreserved rects. The strip never changes window state itself, so there is nothing else to restore. |

### 8. Platform constraints the implementation must respect

These were established by hands-on probes on Windows 11 and are load-bearing:

- Cloaked windows keep producing capture frames; hidden (`SW_HIDE`), off-screen, fully
  occluded and minimized windows produce none.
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
  no GDI fallback.

### 9. Verification status

Verified on the reference machine (Windows 11 build 28000, single 1920×1080 monitor at
100 %): strip shown without stealing the foreground window; pictures of cloaked windows
update live; hover and click on a pile, wheel paging and pause/resume through the real
runtime (`stage_runtime_smoke`); orderly shutdown in about 30 ms. Clicking the close
button is covered by presenter unit tests only.

Not verified on real hardware: other Windows 11 builds (including stable 24H2/25H2),
multi-monitor behaviour, the GPU-device-loss recovery path, right-docked strips, and
elevated windows (shown as placeholders). Missing frames degrade to placeholders.

### 10. Commands and paths

| Item | Value |
| --- | --- |
| Sample config | `resources/assets/sample-config.yaml` (compiled into the binary) |
| User config | `%USERPROFILE%\.glzr\glazewm\config.yaml` (or `--config` / `GLAZEWM_CONFIG_PATH`) |
| Unit tests | `cargo test -p wm` |
| End-to-end smoke test (shows test windows on the primary monitor) | `cargo test -p wm -- --ignored stage_runtime_smoke --nocapture` |
| Lint | `cargo fmt --check` and `cargo clippy --all-targets --all-features -- -D warnings` |
