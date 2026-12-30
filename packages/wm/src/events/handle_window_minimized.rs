use std::time::Instant;

use tracing::info;
use wm_common::{try_warn, WindowState};
use wm_platform::{NativeWindow, Rect};

use crate::{
  commands::{
    container::set_focused_descendant, window::update_window_state,
  },
  models::WindowContainer,
  stage_manager::{live_card, StageManager},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Handles the OS minimize event of a managed window.
///
/// The OS minimized the window natively, so its WM state becomes
/// `Minimized` and the minimize is recorded
/// ([`window_became_minimized`]). With live cards enabled the window then
/// becomes one: it is cloaked and restored natively without being
/// activated, so it keeps rendering for its card while staying hidden
/// (`live_card::cloak_minimized`).
pub fn handle_window_minimized(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  // Update the window's state to be minimized.
  if let Some(window) = found_window {
    let is_minimized = try_warn!(window.native().is_minimized());
    let is_newly_minimized =
      is_minimized && window.state() != WindowState::Minimized;

    // The minimize event arrives after the OS minimized the window
    // natively, so its frame is only still known to the tree (or, for a
    // minimize the WM requested, recorded when it was requested): capture
    // it before the state changes, for the flight of the window's picture
    // into its card.
    let flight = is_newly_minimized
      .then(|| live_card::flight_into_card(&window, None))
      .flatten();

    // The OS has decided: the cached flag follows it and a minimize the
    // WM requested is no longer pending.
    window.update_native_properties(|properties| {
      properties.set_minimized(is_minimized);
    });

    if is_newly_minimized {
      info!("Window minimized: {window}");

      let window = update_window_state(
        window.clone(),
        WindowState::Minimized,
        state,
        config,
      )?;

      window_became_minimized(&window, state, flight);

      // A live card keeps its window rendering: cloak it, then restore it
      // natively without activating it, so nothing flashes between the two
      // states and the foreground window stays where it is.
      if live_card::plan_minimize(state, &window)
        == live_card::MinimizePlan::LiveCard
        && live_card::cloak_minimized(&window)
      {
        state.stage_manager.mark_live_card(window.id());
      }
    }
  }

  Ok(())
}

/// Records a window that just became `WindowState::Minimized` (its
/// container is already converted), whichever path converted it: the OS
/// minimize event, or the synchronous conversion of a WM-initiated
/// minimize that became a live card (`live_card::became_live_card`).
///
/// Ends a deferred restore of the window, makes it the most recently
/// minimized window, applies the group detach rule
/// ([`is_shown_with_other_group_app`]), flies its picture into its card
/// from `flight` (the window's frame before the minimize, when it is on a
/// displayed workspace), clears a drag in progress, and reassigns focus
/// when the window had it.
pub(crate) fn window_became_minimized(
  window: &WindowContainer,
  state: &mut WmState,
  flight: Option<(String, Rect)>,
) {
  // A window minimized again before its deferred restore landed must
  // stay minimized.
  state.stage_manager.forget_flight(window.id());

  state.stage_manager.record_minimized(window.id());

  let app_key = window.native_properties().process_name;
  let detach = is_shown_with_other_group_app(state, window, &app_key);

  if detach {
    // The group card splits in place: the cards of the applications that
    // still have minimized windows take its slot.
    let group_key = state.stage_manager.card_key_of(&app_key);
    state.stage_manager.vacate_window_card(window);

    let split: Vec<Vec<String>> = group_key
      .iter()
      .filter(|member| has_minimized_window(state, member))
      .map(|member| vec![member.clone()])
      .collect();

    if let Some(strip) = StageManager::strip_of(window) {
      state.stage_manager.expect_card_keys(&strip, split);
    }
  }

  state
    .stage_manager
    .window_minimized(window.id(), &app_key, detach);

  // The window's picture flies from the window's frame into its card
  // (across the next snapshot, which creates the card).
  if let Some((device_name, from_rect)) = flight {
    state
      .stage_manager
      .fly_to_card(&device_name, window.id(), from_rect);
  }

  // Clear the drag state, as a window can be minimized while
  // being dragged (e.g. via `toggle-minimized`).
  // TODO: Investigate other code paths where the drag state should be
  // cleared (e.g. most commands that call `update_window_state`).
  window.set_active_drag(None);

  // Focus should be reassigned after a window has been minimized.
  if let Some(focus_target) = state.focus_target_after_removal(window) {
    set_focused_descendant(&focus_target, None);
    state.pending_sync.queue_focus_change().queue_cursor_jump();
    state.unmanaged_or_minimized_timestamp = Some(Instant::now());
  }
}

/// Whether an application has a minimized window on a displayed
/// workspace, i.e. a card.
fn has_minimized_window(state: &WmState, app_key: &str) -> bool {
  state.windows().into_iter().any(|window| {
    window.state() == WindowState::Minimized
      && window.native_properties().process_name == app_key
      && window
        .workspace()
        .is_some_and(|workspace| workspace.is_displayed())
  })
}

/// Whether the group of `app_key` is shown together with `window`:
/// another application of the group has a non-minimized window in the
/// window's workspace. A user minimize of `window` then splits its
/// application off the group; without such an application (e.g. a window
/// restored from the taskbar and minimized again while the rest of its
/// group is minimized) the group is kept.
fn is_shown_with_other_group_app(
  state: &WmState,
  window: &WindowContainer,
  app_key: &str,
) -> bool {
  let Some(group) = state.stage_manager.group_of(app_key) else {
    return false;
  };

  let Some(workspace) = window.workspace() else {
    return false;
  };

  state
    .windows()
    .into_iter()
    .filter(|other| other.id() != window.id())
    .filter(|other| other.state() != WindowState::Minimized)
    .filter_map(|other| {
      other
        .workspace()
        .map(|other_workspace| (other, other_workspace))
    })
    .any(|(other, other_workspace)| {
      other_workspace.id() == workspace.id()
        && other.native_properties().process_name != app_key
        && group.contains(&other.native_properties().process_name)
    })
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use tokio::sync::mpsc;
  use wm_common::WindowState;
  use wm_platform::{
    Dispatcher, NativeWindow, NativeWindowWindowsExt, Rect,
  };

  use super::{
    handle_window_minimized, is_shown_with_other_group_app,
    window_became_minimized,
  };
  use crate::{
    commands::container::attach_container,
    events::handle_window_minimize_ended::handle_window_minimize_ended,
    models::{Monitor, RootContainer, TilingWindow, Workspace},
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// A user config with the stage manager enabled.
  fn enabled_config() -> UserConfig {
    let config_path = std::env::temp_dir().join(format!(
      "glazewm-minimize-events-test-{}.yaml",
      uuid::Uuid::new_v4()
    ));
    std::fs::write(&config_path, "stage_manager:\n  enabled: true\n")
      .unwrap();
    let config = UserConfig::new(Some(config_path.clone())).unwrap();
    let _ = std::fs::remove_file(&config_path);
    config
  }

  /// A displayed workspace with one visible tiling window (native handle
  /// 42), in a WM state.
  fn single_window_tree() -> (WmState, TilingWindow) {
    let window = TilingWindow::mock()
      .native(NativeWindow::from_handle(42))
      .call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![window.clone().into()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![workspace]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    state.root_container = root;

    (state, window)
  }

  /// A window's minimize events refresh the cached minimize flag from the
  /// OS and drop a pending minimize request: the OS has decided, so the
  /// window takes part in the layout again when it was not minimized after
  /// all (a mock handle is never iconic).
  #[test]
  fn minimize_events_drop_a_pending_request() {
    let (mut state, window) = single_window_tree();
    let native = NativeWindow::from_handle(42);
    let config = enabled_config();

    for is_minimize_start in [true, false] {
      window.update_native_properties(|properties| {
        properties.note_minimize_requested(
          Instant::now(),
          Rect::from_xy(0, 0, 1, 1),
        );
      });
      assert!(window.is_minimize_pending(Instant::now()));

      if is_minimize_start {
        handle_window_minimized(&native, &mut state, &config).unwrap();
      } else {
        handle_window_minimize_ended(&native, &mut state, &config)
          .unwrap();
      }

      assert!(
        !window.is_minimize_pending(Instant::now()),
        "the event drops the pending request"
      );
      assert!(!window.native_properties().is_minimized);
      assert_eq!(window.state(), WindowState::Tiling);
    }
  }

  /// Windows of the mock tree: `a1` (`alpha`, minimized on the displayed
  /// workspace), `b1` (`beta`, visible on the displayed workspace) and
  /// `b2` (`beta`, minimized on a stowed workspace).
  struct Tree {
    /// The WM state holding the tree, with `alpha` and `beta` grouped.
    state: WmState,

    /// Minimized `alpha` window of the displayed workspace.
    a1: TilingWindow,

    /// Visible `beta` window of the displayed workspace.
    b1: TilingWindow,

    /// `beta` window of the stowed workspace.
    b2: TilingWindow,
  }

  /// Builds the tree with `alpha` and `beta` grouped.
  fn tree() -> Tree {
    let a1 = TilingWindow::mock()
      .title("a1".to_string())
      .process_name("alpha".to_string())
      .call();
    a1.set_state(WindowState::Minimized);
    let b1 = TilingWindow::mock()
      .title("b1".to_string())
      .process_name("beta".to_string())
      .call();
    let b2 = TilingWindow::mock()
      .title("b2".to_string())
      .process_name("beta".to_string())
      .call();
    b2.set_state(WindowState::Minimized);

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![a1.clone().into(), b1.clone().into()])
      .call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![b2.clone().into()])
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
    state
      .stage_manager
      .group(&["alpha".to_string()], &["beta".to_string()]);

    Tree { state, a1, b1, b2 }
  }

  /// While another application of the group is visible in the same
  /// workspace, minimizing a window splits its application off.
  #[test]
  fn group_shown_with_another_visible_app_splits_on_minimize() {
    let tree = tree();

    assert!(is_shown_with_other_group_app(
      &tree.state,
      &tree.a1.clone().into(),
      "alpha"
    ));
  }

  /// Without another application of the group visible in the workspace —
  /// it is minimized, or visible only on another workspace — the group is
  /// kept; an ungrouped application never splits.
  #[test]
  fn group_without_another_visible_app_in_the_workspace_is_kept() {
    let tree = tree();

    // `beta` is only visible on the stowed workspace.
    tree.b1.set_state(WindowState::Minimized);
    tree.b2.set_state(WindowState::Tiling);
    assert!(!is_shown_with_other_group_app(
      &tree.state,
      &tree.a1.clone().into(),
      "alpha"
    ));

    // `gamma` is in no group.
    tree.b2.set_state(WindowState::Minimized);
    tree.b1.set_state(WindowState::Tiling);
    assert!(!is_shown_with_other_group_app(
      &tree.state,
      &tree.b1.clone().into(),
      "gamma"
    ));

    // The minimized window's own application does not count as the other
    // application, even when it has a visible window.
    tree.b1.set_state(WindowState::Minimized);
    tree.a1.set_state(WindowState::Tiling);
    assert!(!is_shown_with_other_group_app(
      &tree.state,
      &tree.a1.clone().into(),
      "alpha"
    ));
  }

  /// A user minimize that splits an application off its group splits the
  /// group card in place: the applications' cards take the group card's
  /// slot (those with a card, oldest minimize first) instead of being
  /// appended, and the other cards keep their slots.
  #[test]
  fn detaching_minimize_splits_the_group_card_in_place() {
    let mut tree = tree();
    let config = enabled_config();
    let displayed = tree.a1.workspace().unwrap();

    // A second `alpha` window, visible, to minimize.
    let a3 = TilingWindow::mock()
      .title("a3".to_string())
      .process_name("alpha".to_string())
      .call();
    // A card before the group card.
    let delta = TilingWindow::mock()
      .title("delta".to_string())
      .process_name("delta".to_string())
      .call();
    // A card after the group card.
    let epsilon = TilingWindow::mock()
      .title("epsilon".to_string())
      .process_name("epsilon".to_string())
      .call();
    for window in [&delta, &epsilon, &a3] {
      attach_container(
        &window.clone().into(),
        &displayed.clone().into(),
        None,
      )
      .unwrap();
    }

    let root = tree.state.root_container.clone();
    let stage_config = &config.value.stage_manager;
    tree.state.stage_manager.record_minimized(tree.a1.id());
    tree.state.stage_manager.sync(&root, stage_config);
    delta.set_state(WindowState::Minimized);
    tree.state.stage_manager.record_minimized(delta.id());
    tree.state.stage_manager.sync(&root, stage_config);
    epsilon.set_state(WindowState::Minimized);
    tree.state.stage_manager.record_minimized(epsilon.id());
    tree.state.stage_manager.sync(&root, stage_config);

    let slots = |state: &mut WmState| -> Vec<String> {
      state
        .stage_manager
        .snapshot_of(&state.root_container, stage_config)
        .monitors[0]
        .cards
        .iter()
        .map(|card| card.stage_app_keys.join("+"))
        .collect()
    };
    assert_eq!(
      slots(&mut tree.state),
      vec!["alpha+beta", "delta", "epsilon"]
    );

    // `a3` is minimized while `beta` (b1) is visible: `alpha` leaves the
    // group. `beta` has no card (b2 is stowed), so only `alpha`'s card
    // takes the group card's slot.
    a3.set_state(WindowState::Minimized);
    window_became_minimized(&a3.clone().into(), &mut tree.state, None);
    tree.state.stage_manager.sync(&root, stage_config);

    assert_eq!(
      slots(&mut tree.state),
      vec!["alpha", "delta", "epsilon"],
      "the split card keeps the group card's slot"
    );
  }
}
