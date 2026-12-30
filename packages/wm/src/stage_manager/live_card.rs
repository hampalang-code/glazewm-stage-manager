//! Live cards: minimized windows that stay natively restored and cloaked.
//!
//! A natively minimized window stops rendering, so its card can only show
//! a still captured while it was displayed. A **live card** keeps the
//! window natively restored and hides it with the shell's cloak instead
//! (`NativeWindowWindowsExt::set_cloaked`): the window keeps compositing,
//! its capture session keeps delivering frames, and its card shows what
//! the window displays right now. The WM state of a live card is
//! `WindowState::Minimized` like for any other card; only the native side
//! differs, and only this module touches it. Apps that stop rendering
//! when cloaked simply keep their last picture.
//!
//! Three transitions involve the native side:
//!
//! - **Minimize.** A WM-initiated minimize (`SetMinimized`, a stage
//!   switch) cloaks the window and converts its WM state at once, since no
//!   OS minimize event will arrive ([`became_live_card`]); an OS-initiated
//!   minimize (title bar, taskbar button) is converted by its event as
//!   today and then cloaked and restored natively without activating it
//!   ([`cloak_minimized`]) — its activation would fire the foreground
//!   event that [`restore_activated`] answers, and the card would come
//!   back as a window at once. Windows already minimized when live cards
//!   start (WM start, config reload, unpause) are revived the same way
//!   ([`revive_minimized`]).
//! - **Restore.** A WM-initiated restore (card click, `toggle-minimized`,
//!   automatic switch) defers the native side until its flight lands:
//!   `flight::land_due` positions and uncloaks the window ([`uncloak`]).
//!   An OS-initiated restore (taskbar, Alt+Tab) uncloaks at once
//!   ([`restore_activated`]).
//! - **Exit.** On exit, pause, or when `stage_manager.live_cards` is
//!   turned off, every live card is uncloaked and natively minimized
//!   ([`minimize_live_cards`]), so the user gets exactly the minimized
//!   windows they expect. The window manager marks live cards with a
//!   window property (`NativeWindowWindowsExt::set_live_card_marker`) so
//!   the watcher process can do the same after a crash.
//!
//! Everything else in the window manager keeps treating a live card as a
//! minimized window; the paths that look at *native* minimization for a
//! `Minimized` window skip live cards (see `platform_sync`).
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use wm_common::WindowState;
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::Rect;

use crate::{
  commands::{general::window_frame_rect, window::update_window_state},
  events::window_became_minimized,
  models::{WindowContainer, Workspace},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Minimum time between two still refreshes of a live card that is not
/// hovered (about 15 fps); a hovered card refreshes on every frame.
pub const LIVE_CARD_FRAME_INTERVAL: Duration = Duration::from_millis(66);

/// How a minimize is carried out natively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MinimizePlan {
  /// The window is cloaked and its WM state converted at once: it becomes
  /// a live card, and no OS minimize event follows.
  LiveCard,

  /// The OS is asked to minimize the window; its event converts it.
  Native,
}

/// How a minimize of `window` is carried out natively.
///
/// A window becomes a live card when live cards are enabled
/// (`StageManager::live_cards_enabled`) and it is on a displayed
/// workspace, i.e. when it will be a card whose picture the strip shows.
/// Minimized windows of stowed workspaces are not cards and are minimized
/// natively like before.
pub fn plan_minimize(
  state: &WmState,
  window: &WindowContainer,
) -> MinimizePlan {
  let is_card = window
    .workspace()
    .is_some_and(|workspace| workspace.is_displayed());

  if state.stage_manager.live_cards_enabled() && is_card {
    MinimizePlan::LiveCard
  } else {
    MinimizePlan::Native
  }
}

/// Whether a captured frame of a live card should refresh its still now.
///
/// A hovered card is the one the user looks at, so it takes every frame;
/// every other card refreshes its still at most once per
/// [`LIVE_CARD_FRAME_INTERVAL`], so several live cards never drive the
/// strip's render loop faster than about 15 fps.
pub fn card_frame_due(
  last_refresh: Option<Instant>,
  now: Instant,
  hovered: bool,
) -> bool {
  hovered
    || last_refresh.is_none_or(|last| {
      now.saturating_duration_since(last) >= LIVE_CARD_FRAME_INTERVAL
    })
}

/// The windows to revive as live cards: minimized windows of displayed
/// workspaces that are not live cards yet. Empty while live cards are
/// disabled.
pub fn windows_to_revive(state: &WmState) -> Vec<WindowContainer> {
  if !state.stage_manager.live_cards_enabled() {
    return Vec::new();
  }

  state
    .windows()
    .into_iter()
    .filter(|window| window.state() == WindowState::Minimized)
    .filter(|window| {
      window
        .workspace()
        .is_some_and(|workspace| workspace.is_displayed())
    })
    .filter(|window| !state.stage_manager.is_live_card(window.id()))
    .collect()
}

/// The live cards that are still in the tree: the windows to turn back
/// into real minimizes on exit, pause, or when live cards are disabled.
pub fn live_cards_to_minimize(state: &WmState) -> Vec<WindowContainer> {
  state
    .stage_manager
    .live_cards()
    .filter_map(|window_id| state.container_by_id(window_id))
    .filter_map(|container| container.as_window_container().ok())
    .collect()
}

/// Cloaks `window` (which is natively visible) for its card and marks it
/// as a live card for the watcher; returns whether the shell cloaked it.
#[cfg(target_os = "windows")]
pub(crate) fn cloak(window: &WindowContainer) -> bool {
  let native = window.native();

  match native.set_cloaked(true) {
    Ok(()) => {
      native.set_live_card_marker(true);
      true
    }
    Err(err) => {
      warn!("Could not cloak {window} for a live card: {err}");
      false
    }
  }
}

/// Cloaks `window` (which is natively minimized), then restores it
/// natively without activating it, so nothing flashes: the window was
/// hidden as iconic and is hidden as cloaked in between. The restore
/// must not activate the window — that would make the still-cloaked
/// window the foreground window, and the foreground event it fires is
/// what `handle_window_focused` takes for an OS-initiated restore, so
/// the card would come right back as a window. Returns whether the
/// window is now a restored, cloaked live card; a failure leaves it
/// minimized as before.
#[cfg(target_os = "windows")]
pub(crate) fn cloak_minimized(window: &WindowContainer) -> bool {
  let native = window.native();

  if let Err(err) = native.set_cloaked(true) {
    debug!("Could not cloak minimized {window} for a live card: {err}");
    return false;
  }

  if let Err(err) = native.restore_without_activation() {
    warn!(
      "Could not restore cloaked {window} for a live card: {err}; it \
       stays minimized."
    );
    let _ = native.set_cloaked(false);
    return false;
  }

  native.set_live_card_marker(true);
  true
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn cloak(_window: &WindowContainer) -> bool {
  false
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn cloak_minimized(_window: &WindowContainer) -> bool {
  false
}

/// Uncloaks `window` and drops its live-card mark: the window is about to
/// be visible, or was minimized natively again. A window that is gone
/// needs neither.
#[cfg(target_os = "windows")]
pub(crate) fn uncloak(window: &WindowContainer) {
  let native = window.native();

  if !native.is_valid() {
    return;
  }

  native.set_live_card_marker(false);

  if let Err(err) = native.set_cloaked(false) {
    warn!("Could not uncloak live card {window}: {err}");
  }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn uncloak(_window: &WindowContainer) {}

/// Natively minimizes `window`; used when a live card becomes a real
/// minimize.
#[cfg(target_os = "windows")]
fn minimize(window: &WindowContainer) {
  if let Err(err) = window.native().minimize() {
    warn!("Could not minimize former live card {window}: {err}");
  }
}

#[cfg(not(target_os = "windows"))]
fn minimize(_window: &WindowContainer) {}

/// Records a window whose WM-initiated minimize became a live card: the
/// window was cloaked and its WM state already converted, so the
/// bookkeeping the OS minimize event would have done runs here instead.
/// `frame_rect` is the window's frame before the minimize, where its
/// flight into the card starts.
pub(crate) fn became_live_card(
  window: &WindowContainer,
  state: &mut WmState,
  frame_rect: Rect,
) {
  info!("Window is a live card: {window}");
  state.stage_manager.mark_live_card(window.id());

  window_became_minimized(
    window,
    state,
    flight_into_card(window, Some(frame_rect)),
  );
}

/// Screen rect and monitor of a window's flight into its card, when the
/// window is on a displayed workspace: `from_rect` is the window's frame
/// before it was minimized (the recorded rect of a pending minimize, or
/// the tree's rect for an OS-initiated minimize).
pub(crate) fn flight_into_card(
  window: &WindowContainer,
  from_rect: Option<Rect>,
) -> Option<(String, Rect)> {
  window.workspace().filter(Workspace::is_displayed)?;
  let from_rect = match from_rect {
    Some(rect) => rect,
    None => window_frame_rect(window).ok()?,
  };

  let device_name = window
    .monitor()
    .map(|monitor| monitor.native_properties().device_name)?;

  Some((device_name, from_rect))
}

/// Restores a live card the OS activated (taskbar button, Alt+Tab, or
/// the shell uncloaking it): it stops being a card, is uncloaked at once,
/// and takes its previous state again; the entering rule applies through
/// the state change like for any restored window. Its picture plays the
/// flight over the window that is already visible.
pub(crate) fn restore_activated(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if !state.stage_manager.take_live_card(window.id()) {
    return Ok(());
  }

  info!("Restoring activated live card: {window}");
  uncloak(window);

  let target_state = window
    .prev_state()
    .unwrap_or_else(|| WindowState::default_from_config(&config.value));

  update_window_state(window.clone(), target_state, state, config)?;

  Ok(())
}

/// Turns every live card back into a real minimize: uncloaks it and
/// natively minimizes it, so the user gets exactly the minimized windows
/// they expect. Call on exit and on pause.
pub fn minimize_live_cards(state: &mut WmState) {
  minimize_former_live_cards(state, live_cards_to_minimize(state));
}

/// Turns the given live cards back into real minimizes (see
/// [`minimize_live_cards`]); for a config reload that disables live cards,
/// which drops every mark before the windows can be converted.
pub fn minimize_former_live_cards(
  state: &mut WmState,
  windows: Vec<WindowContainer>,
) {
  for window in windows {
    state.stage_manager.take_live_card(window.id());
    uncloak(&window);

    if window.state() == WindowState::Minimized {
      minimize(&window);
    }
  }
}

/// Revives the minimized windows of displayed workspaces as live cards:
/// each is cloaked, then restored natively. Call when live cards start
/// (WM start, config reload, unpause), so every card behaves the same.
pub fn revive_minimized(state: &mut WmState) {
  for window in windows_to_revive(state) {
    if cloak_minimized(&window) {
      state.stage_manager.mark_live_card(window.id());
    }
  }
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use tokio::sync::mpsc;
  use wm_common::WindowState;
  use wm_platform::{Dispatcher, NativeWindow, NativeWindowWindowsExt};

  use super::{
    card_frame_due, live_cards_to_minimize, plan_minimize,
    restore_activated, windows_to_revive, MinimizePlan,
    LIVE_CARD_FRAME_INTERVAL,
  };
  use crate::{
    commands::container::attach_container,
    models::{
      Monitor, NonTilingWindow, RootContainer, TilingWindow, Workspace,
    },
    stage_manager::live_card::minimize_live_cards,
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// A WM state with one monitor displaying workspace "1", which holds
  /// the visible tiling window `a`, the minimized tiling window `b` and
  /// the minimized floating window `c`, and a stowed workspace "2" with
  /// the minimized window `d`.
  struct Tree {
    state: WmState,
    a: TilingWindow,
    b: TilingWindow,
    c: NonTilingWindow,
    d: TilingWindow,
  }

  fn tree() -> Tree {
    let a = TilingWindow::mock().title("a".to_string()).call();
    let b = TilingWindow::mock().title("b".to_string()).call();
    b.set_state(WindowState::Minimized);
    let c = NonTilingWindow::mock()
      .title("c".to_string())
      .state(WindowState::Minimized)
      .native(NativeWindow::from_handle(7))
      .call();
    let d = TilingWindow::mock().title("d".to_string()).call();
    d.set_state(WindowState::Minimized);

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![a.clone().into(), b.clone().into()])
      .non_tiling_windows(vec![c.clone()])
      .call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![d.clone().into()])
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    state.root_container = root;

    Tree { state, a, b, c, d }
  }

  /// With live cards on, a minimize of a window of a displayed workspace
  /// is carried out as a live card (cloak, convert at once) while a window
  /// of a stowed workspace is still minimized natively; with live cards
  /// off, everything is minimized natively like before.
  #[test]
  fn minimize_plan_prefers_live_cards_for_displayed_windows() {
    let mut tree = tree();
    tree.state.stage_manager.enable_live_cards(true);

    assert_eq!(
      plan_minimize(&tree.state, &tree.a.clone().into()),
      MinimizePlan::LiveCard
    );
    assert_eq!(
      plan_minimize(&tree.state, &tree.c.clone().into()),
      MinimizePlan::LiveCard,
      "a floating window of the displayed workspace is a card too"
    );
    assert_eq!(
      plan_minimize(&tree.state, &tree.d.clone().into()),
      MinimizePlan::Native,
      "a window of a stowed workspace is no card and is minimized"
    );

    tree.state.stage_manager.enable_live_cards(false);
    assert_eq!(
      plan_minimize(&tree.state, &tree.a.clone().into()),
      MinimizePlan::Native
    );
  }

  /// A hovered live card takes every frame; any other card's still
  /// refreshes at most once per `LIVE_CARD_FRAME_INTERVAL`, the first
  /// frame at once.
  #[test]
  fn card_frames_are_throttled_unless_hovered() {
    let start = Instant::now();
    let just_before = (start + LIVE_CARD_FRAME_INTERVAL)
      .checked_sub(Duration::from_millis(1))
      .unwrap();

    assert!(card_frame_due(None, start, false), "the first frame");
    assert!(card_frame_due(
      Some(start),
      start + Duration::from_millis(1),
      true
    ));
    assert!(card_frame_due(
      Some(start),
      start + LIVE_CARD_FRAME_INTERVAL * 10,
      true
    ));

    assert!(!card_frame_due(Some(start), start, false));
    assert!(!card_frame_due(Some(start), just_before, false));
    assert!(card_frame_due(
      Some(start),
      start + LIVE_CARD_FRAME_INTERVAL,
      false
    ));
  }

  /// The windows to revive are the minimized windows of displayed
  /// workspaces that are not live cards yet: a visible window, a window of
  /// a stowed workspace and an existing live card are left alone, and
  /// nothing is revived while live cards are disabled.
  #[test]
  fn revive_targets_minimized_windows_of_displayed_workspaces() {
    let mut tree = tree();
    tree.state.stage_manager.enable_live_cards(true);

    let titles = |state: &WmState| {
      let mut titles: Vec<String> = windows_to_revive(state)
        .into_iter()
        .map(|window| window.native_properties().title)
        .collect();
      titles.sort();
      titles
    };

    assert_eq!(
      titles(&tree.state),
      vec!["b".to_string(), "c".to_string()]
    );

    let b_id = tree.b.id();
    tree.state.stage_manager.mark_live_card(b_id);
    assert_eq!(titles(&tree.state), vec!["c".to_string()]);

    tree.state.stage_manager.enable_live_cards(false);
    assert_eq!(titles(&tree.state), Vec::<String>::new());
  }

  /// On exit or pause, exactly the live cards still in the tree are
  /// minimized again; `minimize_live_cards` drops their marks, so nothing
  /// is left to convert afterwards.
  #[test]
  fn exit_minimizes_exactly_the_live_cards() {
    let mut tree = tree();
    tree.state.stage_manager.enable_live_cards(true);
    let (b_id, c_id) = (tree.b.id(), tree.c.id());
    tree.state.stage_manager.mark_live_card(b_id);
    tree.state.stage_manager.mark_live_card(c_id);
    tree
      .state
      .stage_manager
      .mark_live_card(uuid::Uuid::new_v4());

    let titles = |state: &WmState| {
      let mut titles: Vec<String> = live_cards_to_minimize(state)
        .into_iter()
        .map(|window| window.native_properties().title)
        .collect();
      titles.sort();
      titles
    };

    assert_eq!(
      titles(&tree.state),
      vec!["b".to_string(), "c".to_string()]
    );

    minimize_live_cards(&mut tree.state);

    assert_eq!(titles(&tree.state), Vec::<String>::new());
    assert!(
      !tree.state.stage_manager.is_live_card(b_id)
        && !tree.state.stage_manager.is_live_card(c_id),
      "the converted cards are no longer live cards"
    );
    assert_eq!(
      tree.b.state(),
      WindowState::Minimized,
      "the WM state of a converted card is untouched"
    );
  }

  /// Activating a live card restores it and replaces its container: the
  /// focus handler must look the window up again by its native handle,
  /// because the old minimized container is detached and has no workspace
  /// (using it made the handler fail with "No workspace" and opened the
  /// blocking error dialog).
  #[test]
  fn restore_activated_replaces_the_container_with_a_window_in_the_workspace(
  ) {
    let mut tree = tree();
    let c_id = tree.c.id();
    tree.state.stage_manager.enable_live_cards(true);
    tree.state.stage_manager.mark_live_card(c_id);

    let config_path = std::env::temp_dir().join(format!(
      "glazewm-live-card-test-{}.yaml",
      uuid::Uuid::new_v4()
    ));
    std::fs::write(&config_path, "stage_manager:\n  enabled: true\n")
      .unwrap();
    let config = UserConfig::new(Some(config_path.clone())).unwrap();
    let _ = std::fs::remove_file(&config_path);

    restore_activated(&tree.c.clone().into(), &mut tree.state, &config)
      .unwrap();

    assert!(!tree.state.stage_manager.is_live_card(c_id));
    let restored = tree
      .state
      .container_by_id(c_id)
      .unwrap()
      .as_window_container()
      .unwrap();
    assert_eq!(restored.state(), WindowState::Tiling);
    assert!(
      restored.workspace().is_some(),
      "the restored container still has its workspace"
    );
    assert!(
      tree.c.workspace().is_none(),
      "the replaced container is detached; handlers must not use it"
    );

    // The refreshed lookup the focus handler now performs yields the
    // restored window.
    let refreshed = tree
      .state
      .window_from_native(&tree.c.native())
      .expect("window found by native handle");
    assert_eq!(refreshed.id(), c_id);
    assert_eq!(refreshed.state(), WindowState::Tiling);
  }
}
