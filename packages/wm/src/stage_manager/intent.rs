use std::time::Instant;

use anyhow::Result;
use uuid::Uuid;
use wm_common::{InvokeCommand, InvokeFocusCommand, WindowState};

use crate::{
  commands::general::platform_sync,
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm::WindowManager,
  wm_state::WmState,
};

/// An interaction with a card in the stage manager strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageIntent {
  /// Switch the monitor's displayed workspace to the card's stage:
  /// restore all windows of the card, minimize the visible windows of
  /// every other application, and focus the card's front window.
  SwitchToCard {
    /// Applications of the card; their visible windows stay visible.
    app_keys: Vec<String>,

    /// IDs of the card's windows, front window first; the front window
    /// is focused after all windows are restored.
    window_ids: Vec<Uuid>,
  },

  /// Close all windows of a card.
  CloseWindows {
    /// IDs of the card's windows, front window first.
    window_ids: Vec<Uuid>,
  },

  /// Group the applications of two cards into one card.
  GroupCards {
    /// Applications of the dragged card.
    source: Vec<String>,

    /// Applications of the card it was dropped on.
    target: Vec<String>,
  },

  /// Ungroup the applications of a card, giving each its own card again.
  UngroupCard {
    /// Applications of the card.
    app_keys: Vec<String>,
  },
}

/// Plans the commands an intent runs on the WM thread, in order: each
/// command paired with the subject container ID it applies to (if any).
///
/// `SwitchToCard` unminimizes the card's windows back to front
/// (`ToggleMinimized`), so that the front window's native restore is the
/// last foreground grab, focuses the front window, and finally minimizes
/// every visible window of the card's workspace that belongs to another
/// application (`SetMinimized`). The minimizes come last because a
/// minimize is asynchronous: the window's WM state only becomes
/// `Minimized` when its OS event arrives, and any redraw of the
/// workspace before that (the restores queue one) would see the window
/// as visible and restore it again. The card's workspace is the workspace
/// of its first window that is still in the tree; windows that are gone
/// are skipped, and an intent whose windows are all gone yields no
/// commands. `CloseWindows` closes every window that is still in the
/// tree, in order. Grouping intents change no window and yield no
/// commands.
pub fn commands_for(
  state: &WmState,
  intent: &StageIntent,
) -> Vec<(InvokeCommand, Option<Uuid>)> {
  match intent {
    StageIntent::SwitchToCard {
      app_keys,
      window_ids,
    } => switch_commands(state, app_keys, window_ids),
    StageIntent::CloseWindows { window_ids } => window_ids
      .iter()
      .filter(|window_id| state.container_by_id(**window_id).is_some())
      .map(|window_id| (InvokeCommand::Close, Some(*window_id)))
      .collect(),
    StageIntent::GroupCards { .. } | StageIntent::UngroupCard { .. } => {
      Vec::new()
    }
  }
}

/// Plans a stage switch to the card with the given applications and
/// windows (front window first).
///
/// The card's workspace is the workspace of its first window that is
/// still in the tree; without such a window nothing happens. The card's
/// windows are unminimized back to front, the first window still in the
/// tree (the front window, normally) is focused, and last every other
/// visible window of the workspace whose application is not one of the
/// card's is minimized.
fn switch_commands(
  state: &WmState,
  app_keys: &[String],
  window_ids: &[Uuid],
) -> Vec<(InvokeCommand, Option<Uuid>)> {
  let card_windows: Vec<WindowContainer> = window_ids
    .iter()
    .filter_map(|window_id| state.container_by_id(*window_id))
    .filter_map(|container| container.as_window_container().ok())
    .collect();

  let Some(front) = card_windows.first() else {
    return Vec::new();
  };

  let Some(workspace) = front.workspace() else {
    return Vec::new();
  };

  let mut commands: Vec<(InvokeCommand, Option<Uuid>)> = card_windows
    .iter()
    .rev()
    .map(|window| (InvokeCommand::ToggleMinimized, Some(window.id())))
    .collect();

  commands.push((
    InvokeCommand::Focus(InvokeFocusCommand {
      container_id: Some(front.id()),
      ..InvokeFocusCommand::default()
    }),
    None,
  ));

  commands.extend(
    workspace
      .descendant_focus_order()
      .filter_map(|container| container.as_window_container().ok())
      .filter(|window| window.state() != WindowState::Minimized)
      .filter(|window| {
        !app_keys.contains(&window.native_properties().process_name)
      })
      .map(|window| (InvokeCommand::SetMinimized, Some(window.id()))),
  );

  commands
}

/// Runs a strip intent on the WM thread.
///
/// Switching and closing run the commands planned by [`commands_for`]
/// one after another; a switch first records the windows it minimizes, so
/// their minimize keeps their applications in their groups. Grouping
/// changes the stage manager's groups and syncs the strips with the new
/// snapshot.
///
/// After a stage switch, the focus override window is restarted: the
/// minimizes change the OS focus asynchronously, and within the next
/// 100 ms those focus events are reassigned to the WM's focus container
/// (see `handle_window_focused::should_override_focus`).
pub fn apply_intent(
  intent: &StageIntent,
  wm: &mut WindowManager,
  config: &mut UserConfig,
) -> Result<()> {
  match intent {
    StageIntent::GroupCards { source, target } => {
      wm.state.stage_manager.group(source, target);
      sync_strips(wm, config)
    }
    StageIntent::UngroupCard { app_keys } => {
      wm.state.stage_manager.ungroup(app_keys);
      sync_strips(wm, config)
    }
    StageIntent::SwitchToCard { .. }
    | StageIntent::CloseWindows { .. } => run_commands(intent, wm, config),
  }
}

/// Runs the commands planned for a stage switch or a close, one after
/// another.
///
/// A switch first records the windows its planned `SetMinimized`
/// commands will minimize, so their minimize events do not detach their
/// applications from their groups (see
/// `StageManager::window_minimized`), and afterwards restarts the focus
/// override.
fn run_commands(
  intent: &StageIntent,
  wm: &mut WindowManager,
  config: &mut UserConfig,
) -> Result<()> {
  let commands = commands_for(&wm.state, intent);
  let is_switch = matches!(intent, StageIntent::SwitchToCard { .. });

  if is_switch {
    let minimized: Vec<Uuid> = commands
      .iter()
      .filter(|(command, _)| {
        matches!(command, InvokeCommand::SetMinimized)
      })
      .filter_map(|(_, subject_container_id)| *subject_container_id)
      .collect();

    wm.state.stage_manager.note_switch_minimized(&minimized);
  }

  for (command, subject_container_id) in commands {
    wm.process_commands(&vec![command], subject_container_id, config)?;
  }

  if is_switch {
    wm.state.unmanaged_or_minimized_timestamp = Some(Instant::now());
  }

  Ok(())
}

/// Rebuilds the strip snapshots after the groups changed.
fn sync_strips(
  wm: &mut WindowManager,
  config: &mut UserConfig,
) -> Result<()> {
  platform_sync(&mut wm.state, config)
}

#[cfg(test)]
mod tests {
  use tokio::sync::mpsc;
  use uuid::Uuid;
  use wm_common::{InvokeCommand, InvokeFocusCommand, WindowState};
  use wm_platform::Dispatcher;

  use crate::{
    commands::container::attach_container,
    models::{
      Monitor, NonTilingWindow, RootContainer, TilingWindow, Workspace,
    },
    stage_manager::intent::{commands_for, StageIntent},
    traits::{CommonGetters, WindowGetters},
    wm_state::WmState,
  };

  /// Windows of the mock tree, see [`tree`].
  struct Tree {
    /// The WM state holding the tree.
    state: WmState,

    /// Minimized window of `alpha` (back layer of the card).
    a1: Uuid,

    /// Visible tiling window of `beta`.
    b1: Uuid,

    /// Minimized window of `alpha` (front layer of the card).
    a2: Uuid,

    /// Visible floating window of `gamma`.
    c1: Uuid,

    /// Visible tiling window of `beta` on another (stowed) workspace.
    b2: Uuid,
  }

  /// Builds a WM state with one monitor displaying workspace "1", which
  /// holds the `alpha` card (a1 and a2 minimized, a2 in front) next to
  /// the visible windows b1 (`beta`, tiling) and c1 (`gamma`, floating),
  /// and a stowed workspace "2" with b2 (`beta`, tiling).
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
    let a2 = TilingWindow::mock()
      .title("a2".to_string())
      .process_name("alpha".to_string())
      .call();
    a2.set_state(WindowState::Minimized);
    let c1 = NonTilingWindow::mock()
      .title("c1".to_string())
      .process_name("gamma".to_string())
      .call();
    let b2 = TilingWindow::mock()
      .title("b2".to_string())
      .process_name("beta".to_string())
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![
        a1.clone().into(),
        b1.clone().into(),
        a2.clone().into(),
      ])
      .non_tiling_windows(vec![c1.clone()])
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

    Tree {
      state,
      a1: a1.id(),
      b1: b1.id(),
      a2: a2.id(),
      c1: c1.id(),
      b2: b2.id(),
    }
  }

  fn keys(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
  }

  /// Switching to the card restores the card's windows back to front,
  /// focuses the front window, and then minimizes exactly the visible
  /// windows of the other applications in the card's workspace (in focus
  /// order). Windows of other applications elsewhere are untouched.
  #[test]
  fn switch_to_card_restores_and_focuses_then_minimizes_other_apps() {
    let tree = tree();

    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha"]),
        window_ids: vec![tree.a2, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::ToggleMinimized, Some(tree.a1)),
        (InvokeCommand::ToggleMinimized, Some(tree.a2)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a2),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
        (InvokeCommand::SetMinimized, Some(tree.b1)),
        (InvokeCommand::SetMinimized, Some(tree.c1)),
      ]
    );
  }

  /// A grouped card keeps the visible windows of all its applications:
  /// only the applications outside the card are minimized.
  #[test]
  fn switch_to_group_card_keeps_visible_windows_of_its_apps() {
    let tree = tree();

    // A visible `alpha` window joins the displayed workspace.
    let a3 = TilingWindow::mock()
      .title("a3".to_string())
      .process_name("alpha".to_string())
      .call();
    let displayed = tree
      .state
      .root_container
      .monitors()
      .pop()
      .unwrap()
      .displayed_workspace()
      .unwrap();
    attach_container(
      &a3.clone().into(),
      &displayed.clone().into(),
      Some(displayed.child_count()),
    )
    .unwrap();

    // b1 belongs to the group as well, so it stays visible.
    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha", "beta"]),
        window_ids: vec![tree.a2, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::ToggleMinimized, Some(tree.a1)),
        (InvokeCommand::ToggleMinimized, Some(tree.a2)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a2),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
        (InvokeCommand::SetMinimized, Some(tree.c1)),
      ]
    );

    // Neither the visible `alpha` window nor `beta`'s window on the
    // stowed workspace is touched.
    for untouched in [a3.id(), tree.b2] {
      assert!(
        !commands
          .iter()
          .any(|(_, subject)| *subject == Some(untouched)),
        "window {untouched} must not be touched by the switch"
      );
    }
  }

  /// Card windows that are gone from the tree are skipped; when every
  /// window is gone the card has no workspace and nothing happens.
  #[test]
  fn switch_to_card_skips_missing_card_windows() {
    let tree = tree();
    let gone = Uuid::new_v4();

    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha"]),
        window_ids: vec![gone, tree.a2],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::ToggleMinimized, Some(tree.a2)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a2),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
        (InvokeCommand::SetMinimized, Some(tree.b1)),
        (InvokeCommand::SetMinimized, Some(tree.c1)),
      ]
    );

    // With the front window gone, the first window still in the tree
    // (a1) is restored and focused.
    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha"]),
        window_ids: vec![gone, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::ToggleMinimized, Some(tree.a1)),
        (
          InvokeCommand::Focus(InvokeFocusCommand {
            container_id: Some(tree.a1),
            ..InvokeFocusCommand::default()
          }),
          None,
        ),
        (InvokeCommand::SetMinimized, Some(tree.b1)),
        (InvokeCommand::SetMinimized, Some(tree.c1)),
      ]
    );

    let commands = commands_for(
      &tree.state,
      &StageIntent::SwitchToCard {
        app_keys: keys(&["alpha"]),
        window_ids: vec![gone],
      },
    );

    assert_eq!(commands, Vec::new());
  }

  /// Closing skips windows that are gone from the tree.
  #[test]
  fn close_windows_skips_missing_windows() {
    let tree = tree();
    let gone = Uuid::new_v4();

    let commands = commands_for(
      &tree.state,
      &StageIntent::CloseWindows {
        window_ids: vec![tree.a2, gone, tree.a1],
      },
    );

    assert_eq!(
      commands,
      vec![
        (InvokeCommand::Close, Some(tree.a2)),
        (InvokeCommand::Close, Some(tree.a1)),
      ]
    );
  }

  /// Grouping intents change no window and run no command.
  #[test]
  fn group_intents_yield_no_commands() {
    let tree = tree();

    assert_eq!(
      commands_for(
        &tree.state,
        &StageIntent::GroupCards {
          source: keys(&["alpha"]),
          target: keys(&["beta"]),
        }
      ),
      Vec::new()
    );
    assert_eq!(
      commands_for(
        &tree.state,
        &StageIntent::UngroupCard {
          app_keys: keys(&["alpha", "beta"]),
        }
      ),
      Vec::new()
    );
  }
}
