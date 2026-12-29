use std::time::Instant;

use anyhow::Context;
use tracing::{info, warn};
use wm_common::WindowState;
use wm_platform::Rect;

use crate::{
  commands::{
    container::{
      move_container_within_tree, replace_container,
      resize_tiling_container,
    },
    general::window_frame_rect,
  },
  models::{Container, InsertionTarget, WindowContainer},
  stage_manager::{intent, live_card},
  traits::{CommonGetters, TilingSizeGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Updates the state of a window.
///
/// Adds the window for redraw if there is a state change.
///
/// A WM-initiated minimize of a window of a displayed workspace becomes a
/// **live card** when live cards are enabled: the window is cloaked
/// instead of natively minimized and its state is converted at once, since
/// no OS minimize event follows (`live_card::became_live_card`).
///
/// Returns the window after the state change.
pub fn update_window_state(
  window: WindowContainer,
  target_state: WindowState,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  if window.state() == target_state {
    return Ok(window);
  }

  info!("Updating window state: {:?}", target_state);

  let was_minimized = window.state() == WindowState::Minimized;

  let (updated, live_card_frame_rect) = match target_state {
    WindowState::Tiling => (set_tiling(&window, state, config)?, None),
    _ => set_non_tiling(window, target_state, state)?,
  };

  // A window restored from `Minimized` enters the stage (when it is a
  // tiling or fullscreen window of a displayed workspace) and flies out
  // of its card; a WM-initiated restore stays natively minimized (or, for
  // a live card, cloaked) until the flight lands.
  if was_minimized {
    intent::window_restored(&updated, state, config);
  } else if let Some(frame_rect) = live_card_frame_rect {
    // The minimize became a live card: no OS event will record it.
    live_card::became_live_card(&updated, state, frame_rect);
  }

  Ok(updated)
}

/// Updates the state of a window to be `WindowState::Tiling`.
fn set_tiling(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let window = window
    .as_non_tiling_window()
    .context("Invalid window state.")?
    .clone();

  let workspace =
    window.workspace().context("Window has no workspace.")?;

  // Check whether insertion target is still valid.
  let insertion_target =
    window.insertion_target().filter(|insertion_target| {
      insertion_target
        .target_parent
        .workspace()
        .is_some_and(|workspace| workspace.is_displayed())
    });

  // Get the position in the tree to insert the new tiling window. This
  // will be the window's previous tiling position if it has one, or
  // instead beside the last focused tiling window in the workspace.
  let (target_parent, target_index) = insertion_target
    .as_ref()
    .map(|insertion_target| {
      (
        insertion_target.target_parent.clone(),
        insertion_target.target_index,
      )
    })
    // Fallback to the last focused tiling window within the workspace.
    .or_else(|| {
      let focused_window = workspace
        .descendant_focus_order()
        .find(Container::is_tiling_window)?;

      Some((focused_window.parent()?, focused_window.index() + 1))
    })
    // Default to inserting at the end of the workspace.
    .unwrap_or((workspace.clone().into(), workspace.child_count()));

  let tiling_window = window.to_tiling(config.value.gaps.clone());

  // A tiling window is visible: drop a pending minimize (set when the WM
  // asked the OS to minimize it) so the redraw may restore it natively.
  tiling_window.update_native_properties(|properties| {
    properties.set_minimized(false);
  });

  // Replace the original window with the created tiling window.
  replace_container(
    &tiling_window.clone().into(),
    &window.parent().context("No parent.")?,
    window.index(),
  )?;

  move_container_within_tree(
    &tiling_window.clone().into(),
    &target_parent,
    target_index,
    state,
  )?;

  #[allow(clippy::cast_precision_loss)]
  if let Some(insertion_target) = &insertion_target {
    let size_scale = (insertion_target.prev_sibling_count + 1) as f32
      / (tiling_window.tiling_siblings().count() + 1) as f32;

    // Scale the window's previous size based on the current number of
    // siblings. E.g. if the window was 0.5 with 1 sibling, and now has 2
    // siblings, scale to 0.5 * (2/3) to maintain proportional sizing.
    let target_size = insertion_target.prev_tiling_size * size_scale;
    resize_tiling_container(&tiling_window.clone().into(), target_size);
  }

  state
    .pending_sync
    .queue_containers_to_redraw(target_parent.tiling_children())
    .queue_workspace_to_reorder(workspace);

  Ok(tiling_window.into())
}

/// Updates the state of a window to be either `WindowState::Floating`,
/// `WindowState::Fullscreen`, or `WindowState::Minimized`.
///
/// Returns the updated window and, when the window became a live card,
/// its frame rect before the minimize (where its flight into the card
/// starts).
fn set_non_tiling(
  window: WindowContainer,
  target_state: WindowState,
  state: &mut WmState,
) -> anyhow::Result<(WindowContainer, Option<Rect>)> {
  // A window can only be updated to a minimized state if it is
  // natively minimized.
  // TODO: Consider doing the same for maximized and fullscreen states.
  let mut live_card_frame_rect = None;

  if target_state == WindowState::Minimized
    && !window.native_properties().is_minimized
  {
    // A live card is cloaked instead of minimized and converted right
    // away: no OS minimize event will arrive for it. Cloaking the window
    // keeps it compositing, so its card keeps updating. When the shell
    // cannot cloak the window, it is minimized natively like before.
    let is_live_card = live_card::plan_minimize(state, &window)
      == live_card::MinimizePlan::LiveCard
      && live_card::cloak(&window);

    if !is_live_card {
      info!("No window state update. Minimizing window.");

      // TODO: Instead of doing the platform call directly here, instead
      // add a `queue_state_change` method to `PendingSync`.
      //
      // The result is bound first: `native()` lends a `Ref` that lives for
      // the whole `match`, and the cached properties below need a mutable
      // borrow.
      let minimized = window.native().minimize();

      match minimized {
        // The OS minimize is asynchronous: mark it pending now, so that
        // the window leaves the layout at once and nothing (e.g. a z-order
        // update, which shows the window) restores it before its event.
        Ok(()) => {
          mark_minimize_pending(&window, state);
        }
        Err(err) => warn!("Failed to minimize window: {}", err),
      }

      return Ok((window, None));
    }

    info!("Cloaking window for a live card.");
    // The conversion below ends the pending minimize, so the flight's
    // frame rect is taken from the recording now.
    live_card_frame_rect = Some(mark_minimize_pending(&window, state));
  }

  let workspace = window.workspace().context("No workspace.")?;

  let updated = match window {
    WindowContainer::NonTilingWindow(window) => {
      let current_state = window.state();

      // Update the window's previous state if the discriminant changes.
      // TODO: Move out handling of active drag. Can then simplify calls to
      // `set_active_drag` in `handle_window_moved_or_resized_end`.
      if !current_state.is_same_state(&target_state)
        && window.active_drag().is_none()
      {
        window.set_prev_state(current_state);
        state.pending_sync.queue_workspace_to_reorder(workspace);
      }

      // The window is about to be visible again (never minimized here):
      // drop the pending minimize so the redraw may restore it natively.
      window.update_native_properties(|properties| {
        properties.set_minimized(false);
      });

      window.set_state(target_state);
      state.pending_sync.queue_container_to_redraw(window.clone());

      window.into()
    }
    WindowContainer::TilingWindow(window) => {
      let parent = window.parent().context("No parent")?;

      // Reached for `Minimized` only when the minimize was already
      // requested or confirmed: no minimize is pending anymore either
      // way, and for every other target the window is about to be
      // visible, so the redraw may restore it natively.
      if target_state == WindowState::Minimized {
        window.update_native_properties(|properties| {
          properties.set_minimized(true);
        });
      } else {
        window.update_native_properties(|properties| {
          properties.set_minimized(false);
        });
      }

      let non_tiling_window = window.to_non_tiling(
        target_state.clone(),
        Some(InsertionTarget {
          target_parent: parent.clone(),
          target_index: window.index(),
          prev_tiling_size: window.tiling_size(),
          prev_sibling_count: window.tiling_siblings().count(),
        }),
      );

      // Non-tiling windows should always be direct children of the
      // workspace.
      if parent != workspace.clone().into() {
        move_container_within_tree(
          &window.clone().into(),
          &workspace.clone().into(),
          workspace.child_count(),
          state,
        )?;
      }

      replace_container(
        &non_tiling_window.clone().into(),
        &workspace.clone().into(),
        window.index(),
      )?;

      state
        .pending_sync
        .queue_container_to_redraw(non_tiling_window.clone())
        .queue_containers_to_redraw(workspace.tiling_children())
        .queue_workspace_to_reorder(workspace);

      non_tiling_window.into()
    }
  };

  Ok((updated, live_card_frame_rect))
}

/// Marks a minimize the OS accepted as pending
/// ([`PendingMinimize`](crate::models::PendingMinimize)): the window's WM
/// state only becomes `Minimized` once its OS event arrives, and until
/// then it takes no part in the tiling layout and is never repositioned.
///
/// Its last frame rect is recorded — the flight into its card starts from
/// it, since the native rect is gone once the OS minimized the window —
/// and the tiling siblings of a tiling window are queued for a redraw, so
/// they take its space at once instead of after the event. Returns the
/// recorded frame rect.
pub(crate) fn mark_minimize_pending(
  window: &WindowContainer,
  state: &mut WmState,
) -> Rect {
  let frame_rect = window_frame_rect(window).unwrap_or_else(|err| {
    warn!("Could not record the frame rect of {window}: {err}");
    window.native_properties().frame
  });

  window.update_native_properties(|properties| {
    properties.note_minimize_requested(Instant::now(), frame_rect.clone());
  });

  // A floating or fullscreen window leaves the tiling layout unchanged.
  if window.as_tiling_container().is_ok() {
    if let Some(parent) = window.parent() {
      state
        .pending_sync
        .queue_containers_to_redraw(parent.tiling_children());
    }
  }

  frame_rect
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use tokio::sync::mpsc;
  use wm_common::WindowState;
  use wm_platform::{Dispatcher, Rect};

  use super::{mark_minimize_pending, update_window_state};
  use crate::{
    commands::container::attach_container,
    models::{
      Monitor, RootContainer, TilingWindow, WindowContainer, Workspace,
    },
    stage_manager::live_card,
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// A WM state with a displayed workspace of three tiling windows `a`,
  /// `b` and `c` of equal size, and a user config with the stage manager
  /// enabled.
  #[allow(clippy::type_complexity)]
  fn tiling_tree() -> (WmState, TilingWindow, TilingWindow, UserConfig) {
    let a = TilingWindow::mock().title("a".to_string()).call();
    let b = TilingWindow::mock().title("b".to_string()).call();
    let c = TilingWindow::mock().title("c".to_string()).call();

    let workspace = Workspace::mock()
      .tiling_containers(vec![
        a.clone().into(),
        b.clone().into(),
        c.clone().into(),
      ])
      .call();
    let monitor = Monitor::mock().workspaces(vec![workspace]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    state.root_container = root;

    let config_path = std::env::temp_dir().join(format!(
      "glazewm-pending-minimize-test-{}.yaml",
      uuid::Uuid::new_v4()
    ));
    std::fs::write(&config_path, "stage_manager:\n  enabled: true\n")
      .unwrap();
    let config = UserConfig::new(Some(config_path.clone())).unwrap();
    let _ = std::fs::remove_file(&config_path);

    (state, b, c, config)
  }

  /// Sorted titles of the windows queued for a redraw.
  fn redraw_titles(state: &WmState) -> Vec<String> {
    let mut titles: Vec<String> = state
      .windows_to_redraw()
      .iter()
      .map(|window| window.native_properties().title)
      .collect();
    titles.sort();
    titles
  }

  /// A minimize the OS accepted is pending at once: the window keeps its
  /// WM state and its last frame rect (the flight into its card starts
  /// from it), and its siblings are queued for a redraw so they take its
  /// space before the OS minimized it.
  #[test]
  fn accepted_minimize_is_marked_pending_and_redraws_the_siblings() {
    let (mut state, b, _c, _config) = tiling_tree();
    let now = Instant::now();
    assert!(!b.is_minimize_pending(now));

    mark_minimize_pending(&b.clone().into(), &mut state);

    assert!(
      b.is_minimize_pending(now),
      "the minimize is pending before its OS event"
    );
    assert!(b.native_properties().is_minimized);
    assert_eq!(
      b.state(),
      WindowState::Tiling,
      "the WM state only changes once the OS event arrives"
    );
    assert_eq!(
      b.pending_minimize().unwrap().frame_rect,
      Rect::from_xy(560, 0, 560, 1000),
      "the middle window of three keeps its last frame rect"
    );
    assert_eq!(redraw_titles(&state), vec!["a", "b", "c"]);
  }

  /// A minimize the OS refused (a window that cannot be minimized) leaves
  /// no pending marker and queues no redraw: nothing is pending.
  #[test]
  fn refused_minimize_leaves_nothing_pending() {
    let (mut state, b, _c, config) = tiling_tree();

    let window = update_window_state(
      b.clone().into(),
      WindowState::Minimized,
      &mut state,
      &config,
    )
    .unwrap();

    assert!(!window.is_minimize_pending(Instant::now()));
    assert!(!window.native_properties().is_minimized);
    assert_eq!(window.state(), WindowState::Tiling);
    assert_eq!(redraw_titles(&state), Vec::<String>::new());
  }

  /// With live cards on, a window of the displayed workspace is planned as
  /// a live card; when the shell cannot cloak it (here: a mock handle),
  /// the WM falls back to the native minimize of before, and when the OS
  /// refuses that too, nothing is pending and no live card is recorded.
  #[test]
  fn uncloakable_window_falls_back_to_the_native_minimize() {
    let (mut state, b, _c, config) = tiling_tree();
    state.stage_manager.enable_live_cards(true);

    let window: WindowContainer = b.clone().into();
    assert_eq!(
      live_card::plan_minimize(&state, &window),
      live_card::MinimizePlan::LiveCard
    );

    let window = update_window_state(
      window,
      WindowState::Minimized,
      &mut state,
      &config,
    )
    .unwrap();

    assert!(
      !state.stage_manager.is_live_card(window.id()),
      "a window that could not be cloaked is no live card"
    );
    assert!(!window.is_minimize_pending(Instant::now()));
    assert!(!window.native_properties().is_minimized);
    assert_eq!(window.state(), WindowState::Tiling);
    assert_eq!(redraw_titles(&state), Vec::<String>::new());
  }
}
