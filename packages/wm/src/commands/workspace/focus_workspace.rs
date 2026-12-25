use anyhow::Context;
use tracing::info;

use super::activate_workspace;
use crate::{
  commands::{
    container::set_focused_descendant, workspace::deactivate_workspace,
  },
  models::WorkspaceTarget,
  traits::CommonGetters,
  user_config::UserConfig,
  wm_state::WmState,
};

/// Focuses a workspace by a given target.
///
/// This target can be a workspace name, the most recently focused
/// workspace, the next workspace, the previous workspace, or the workspace
/// in a given direction from the currently focused workspace.
///
/// The workspace will be activated if it isn't already active.
pub fn focus_workspace(
  target: WorkspaceTarget,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let focused_workspace = state
    .focused_container()
    .and_then(|focused| focused.workspace())
    .context("No workspace is currently focused.")?;

  let (target_workspace_name, target_workspace) =
    state.workspace_by_target(&focused_workspace, target, config)?;

  // Retrieve or activate the target workspace by its name.
  let target_workspace = match target_workspace {
    Some(_) => anyhow::Ok(target_workspace),
    _ => match target_workspace_name {
      Some(name) => {
        activate_workspace(Some(&name), None, state, config)?;

        Ok(state.workspace_by_name(&name))
      }
      _ => Ok(None),
    },
  }?;

  if let Some(target_workspace) = target_workspace {
    info!("Focusing workspace: {target_workspace}");

    // Get the currently displayed workspace on the same monitor that the
    // workspace to focus is on.
    let displayed_workspace = target_workspace
      .monitor()
      .and_then(|monitor| monitor.displayed_workspace())
      .context("No workspace is currently displayed.")?;

    // Set focus to whichever window last had focus in workspace. If the
    // workspace has no windows, then set focus to the workspace itself.
    let container_to_focus = target_workspace
      .descendant_focus_order()
      .next()
      .unwrap_or_else(|| target_workspace.clone().into());

    set_focused_descendant(&container_to_focus, None);
    state.pending_sync.queue_focus_change();

    // Display the workspace to switch focus to.
    state
      .pending_sync
      .queue_container_to_redraw(displayed_workspace)
      .queue_container_to_redraw(target_workspace);

    // Get empty workspace to destroy (if one is found). Cannot destroy
    // empty workspaces if they're the only workspace on the monitor.
    let workspace_to_destroy =
      state.workspaces().into_iter().find(|workspace| {
        !workspace.config().keep_alive
          && !workspace.has_children()
          && !workspace.is_displayed()
      });

    if let Some(workspace) = workspace_to_destroy {
      deactivate_workspace(workspace, state)?;
    }

    // Save the currently focused workspace as recent.
    state.recent_workspace_name = Some(focused_workspace.config().name);

    state.pending_sync.queue_cursor_jump();
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use tokio::sync::mpsc;
  use wm_common::StageManagerConfig;
  use wm_platform::Dispatcher;

  use crate::{
    commands::{
      container::{focus_container_by_id, set_focused_descendant},
      workspace::focus_workspace,
    },
    models::{
      Monitor, RootContainer, TilingWindow, Workspace, WorkspaceTarget,
    },
    stage_manager::snapshot::build_snapshot,
    traits::CommonGetters,
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// Creates an enabled stage manager config with default visuals.
  fn stage_manager_config() -> StageManagerConfig {
    StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    }
  }

  #[test]
  fn focusing_workspaces_reorders_piles_in_snapshot() {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();

    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    let config = UserConfig::mock().call();
    let stage_manager_config = stage_manager_config();

    // Three workspaces with one window each; workspace "1" is displayed.
    let workspace1 = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![TilingWindow::mock()
        .title("w1".to_string())
        .call()
        .into()])
      .call();
    let workspace2 = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![TilingWindow::mock()
        .title("w2".to_string())
        .call()
        .into()])
      .call();
    let workspace3 = Workspace::mock()
      .name("3".to_string())
      .tiling_containers(vec![TilingWindow::mock()
        .title("w3".to_string())
        .call()
        .into()])
      .call();

    let monitor = Monitor::mock()
      .workspaces(vec![workspace1, workspace2, workspace3])
      .call();

    let root = RootContainer::new();
    crate::commands::container::attach_container(
      &monitor.clone().into(),
      &root.clone().into(),
      None,
    )
    .unwrap();

    state.root_container = root;

    // Focus workspace "1" initially and sync, as the WM does after every
    // command.
    let focused_workspace = state.workspace_by_name("1").unwrap();
    set_focused_descendant(&focused_workspace.clone().into(), None);
    state
      .stage_manager
      .sync(&state.root_container, &stage_manager_config);

    // Focus workspace "2", then "3"; each command is followed by a sync
    // that records the monitor's new displayed workspace.
    focus_workspace(
      WorkspaceTarget::Name("2".to_string()),
      &mut state,
      &config,
    )
    .unwrap();
    state
      .stage_manager
      .sync(&state.root_container, &stage_manager_config);
    focus_workspace(
      WorkspaceTarget::Name("3".to_string()),
      &mut state,
      &config,
    )
    .unwrap();
    state
      .stage_manager
      .sync(&state.root_container, &stage_manager_config);

    // With workspace "3" displayed, workspaces "1" and "2" are stowed.
    // "2" was focused most recently, so it comes before the
    // never-activated workspace "1".
    let snapshot = build_snapshot(
      &state.root_container,
      state.stage_manager.activation_history(),
      &stage_manager_config,
    );

    let pile_names: Vec<String> = snapshot.monitors[0]
      .piles
      .iter()
      .map(|pile| pile.workspace_name.clone())
      .collect();

    assert_eq!(pile_names, vec!["2".to_string(), "1".to_string()]);
  }

  #[test]
  fn changing_displayed_workspace_without_focus_workspace_reorders_piles()
  {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();

    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    let stage_manager_config = stage_manager_config();

    let window1 = TilingWindow::mock().title("w1".to_string()).call();
    let window2 = TilingWindow::mock().title("w2".to_string()).call();
    let window3 = TilingWindow::mock().title("w3".to_string()).call();

    let workspace1 = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![window1.into()])
      .call();
    let workspace2 = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![window2.clone().into()])
      .call();
    let workspace3 = Workspace::mock()
      .name("3".to_string())
      .tiling_containers(vec![window3.clone().into()])
      .call();

    let monitor = Monitor::mock()
      .workspaces(vec![workspace1, workspace2, workspace3])
      .call();
    let root = RootContainer::new();
    crate::commands::container::attach_container(
      &monitor.clone().into(),
      &root.clone().into(),
      None,
    )
    .unwrap();
    state.root_container = root;

    // Workspace "1" is displayed initially.
    let workspace1 = state.workspace_by_name("1").unwrap();
    set_focused_descendant(&workspace1.clone().into(), None);
    state
      .stage_manager
      .sync(&state.root_container, &stage_manager_config);

    // Change the displayed workspace without `focus_workspace`: focus a
    // window of workspace "2", then one of workspace "3", syncing after
    // each change.
    focus_container_by_id(&window2.id(), &mut state).unwrap();
    state
      .stage_manager
      .sync(&state.root_container, &stage_manager_config);
    focus_container_by_id(&window3.id(), &mut state).unwrap();
    state
      .stage_manager
      .sync(&state.root_container, &stage_manager_config);

    // With workspace "3" displayed, "2" was activated more recently than
    // "1", so it comes first.
    let snapshot = build_snapshot(
      &state.root_container,
      state.stage_manager.activation_history(),
      &stage_manager_config,
    );

    let pile_names: Vec<String> = snapshot.monitors[0]
      .piles
      .iter()
      .map(|pile| pile.workspace_name.clone())
      .collect();

    assert_eq!(pile_names, vec!["2".to_string(), "1".to_string()]);
  }
}
