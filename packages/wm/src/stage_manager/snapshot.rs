use std::collections::HashSet;

use uuid::Uuid;
use wm_common::StageManagerConfig;
use wm_platform::{Rect, WindowId};

use crate::{
  models::RootContainer,
  traits::{CommonGetters, WindowGetters},
};

/// Activation history of workspaces.
///
/// Ordered from most to least recently activated; the front of the list
/// is the most recently activated workspace.
#[derive(Debug, Default)]
pub struct ActivationHistory {
  workspace_ids: Vec<Uuid>,
}

impl ActivationHistory {
  /// Creates an empty activation history.
  pub fn new() -> Self {
    Self {
      workspace_ids: Vec::new(),
    }
  }

  /// Records a workspace activation, making it the most recently
  /// activated workspace.
  pub fn record(&mut self, workspace_id: Uuid) {
    self.workspace_ids.retain(|id| *id != workspace_id);
    self.workspace_ids.insert(0, workspace_id);
  }

  /// Forgets workspaces that are not in `live_workspace_ids`, so the
  /// history does not grow forever as workspaces are destroyed.
  pub fn prune(
    &mut self,
    live_workspace_ids: impl IntoIterator<Item = Uuid>,
  ) {
    let live: HashSet<Uuid> = live_workspace_ids.into_iter().collect();

    self.workspace_ids.retain(|id| live.contains(id));
  }

  /// Position of the workspace in the activation history.
  ///
  /// Returns `None` if the workspace has never been activated.
  fn position_of(&self, workspace_id: Uuid) -> Option<usize> {
    self.workspace_ids.iter().position(|id| *id == workspace_id)
  }
}

/// Snapshot of the stage manager strips for all monitors.
#[derive(Clone, Debug, PartialEq)]
pub struct StageSnapshot {
  /// One strip per monitor.
  pub monitors: Vec<MonitorStrip>,
}

/// Snapshot of the stage manager strip for a single monitor.
#[derive(Clone, Debug, PartialEq)]
pub struct MonitorStrip {
  /// Name of the monitor's display device (e.g. `\\.\DISPLAY1`).
  pub device_name: String,

  /// Full bounds of the monitor in physical pixels.
  pub bounds: Rect,

  /// Working area of the monitor (bounds minus taskbar) in physical
  /// pixels.
  pub working_area: Rect,

  /// DPI scale factor of the monitor, used to scale the strip's logical
  /// pixels.
  pub scale_factor: f32,

  /// Whether the strip is visible. The strip is hidden while the
  /// displayed workspace has a fullscreen window.
  pub is_visible: bool,

  /// Stowed workspaces that can be activated on this monitor, ordered
  /// from most to least recently activated.
  pub piles: Vec<PileSnapshot>,
}

/// Snapshot of a stowed workspace (i.e. a pile).
#[derive(Clone, Debug, PartialEq)]
pub struct PileSnapshot {
  /// ID of the stowed workspace.
  pub workspace_id: Uuid,

  /// Name of the stowed workspace, used to focus it via
  /// `StageIntent::FocusWorkspace`.
  pub workspace_name: String,

  /// User-facing label of the pile. Uses the workspace's display name if
  /// set and non-empty, otherwise its name.
  pub label: String,

  /// Up to 3 window pictures of the workspace, ordered from most to
  /// least recently focused.
  pub layers: Vec<LayerSnapshot>,

  /// Number of non-minimized windows of the workspace that are not shown
  /// as layers.
  pub hidden_window_count: u32,
}

/// Snapshot of a window shown as a layer of a pile.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerSnapshot {
  /// ID of the window's container in the WM tree, used to close it via
  /// `StageIntent::CloseWindow`.
  pub window_id: Uuid,

  /// Native window handle ID, used by the presenter to capture a window
  /// picture.
  pub native_window_id: WindowId,

  /// Cached title of the window.
  pub title: String,

  /// Cached process name of the window.
  pub process_name: String,
}

/// Builds a snapshot of the stage manager strips for all monitors.
///
/// Returns a snapshot without monitors if the stage manager is disabled.
pub fn build_snapshot(
  root: &RootContainer,
  history: &ActivationHistory,
  config: &StageManagerConfig,
) -> StageSnapshot {
  if !config.enabled {
    return StageSnapshot {
      monitors: Vec::new(),
    };
  }

  let monitors = root
    .monitors()
    .iter()
    .map(|monitor| {
      let native_properties = monitor.native_properties();

      MonitorStrip {
        device_name: native_properties.device_name.clone(),
        bounds: native_properties.bounds.clone(),
        working_area: native_properties.working_area.clone(),
        scale_factor: native_properties.scale_factor,
        is_visible: is_strip_visible(monitor),
        piles: piles_for_monitor(root, monitor, history),
      }
    })
    .collect();

  StageSnapshot { monitors }
}

/// Whether the strip of the given monitor should be visible.
///
/// The strip is hidden while any window of the monitor's displayed
/// workspace is fullscreen (this covers both maximized and true
/// fullscreen windows).
fn is_strip_visible(monitor: &crate::models::Monitor) -> bool {
  let Some(workspace) = monitor.displayed_workspace() else {
    return true;
  };

  !windows_of(&workspace).iter().any(|window| {
    matches!(window.state(), wm_common::WindowState::Fullscreen(_))
  })
}

/// Stowed workspaces that can be activated on the given monitor, ordered
/// from most to least recently activated.
///
/// A pile exists for every workspace that is not displayed, has at least
/// one window, and can be activated on this monitor (i.e. its
/// `bind_to_monitor` config is unset or matches this monitor's index).
/// Workspaces never activated come after activated ones, keeping their
/// attach order.
fn piles_for_monitor(
  root: &RootContainer,
  monitor: &crate::models::Monitor,
  history: &ActivationHistory,
) -> Vec<PileSnapshot> {
  let monitor_index = monitor.index();

  let stowed_workspaces: Vec<_> = root
    .descendants()
    .filter_map(|container| container.as_workspace().cloned())
    .filter(|workspace| {
      !workspace.is_displayed()
        && !windows_of(workspace).is_empty()
        && workspace
          .config()
          .bind_to_monitor
          .is_none_or(|index| index as usize == monitor_index)
    })
    .collect();

  let mut stowed_workspaces = stowed_workspaces;
  stowed_workspaces.sort_by_key(|workspace| {
    history.position_of(workspace.id()).unwrap_or(usize::MAX)
  });

  stowed_workspaces.iter().map(pile_snapshot).collect()
}

/// Snapshot of a single stowed workspace.
fn pile_snapshot(workspace: &crate::models::Workspace) -> PileSnapshot {
  let config = workspace.config();

  let non_minimized: Vec<_> = windows_of(workspace)
    .into_iter()
    .filter(|window| window.state() != wm_common::WindowState::Minimized)
    .collect();

  // At most 3 windows are shown as layers. If every window is minimized,
  // the single layer is the first window in focus order.
  let layers: Vec<_> = if non_minimized.is_empty() {
    windows_of(workspace).into_iter().take(1).collect()
  } else {
    non_minimized.iter().take(3).cloned().collect()
  };

  let hidden_window_count =
    u32::try_from(non_minimized.len().saturating_sub(layers.len()))
      .unwrap_or(0);

  let layers = layers
    .iter()
    .map(|window| LayerSnapshot {
      window_id: window.id(),
      native_window_id: window.native().id(),
      title: window.native_properties().title.clone(),
      process_name: window.native_properties().process_name.clone(),
    })
    .collect();

  PileSnapshot {
    workspace_id: workspace.id(),
    workspace_name: config.name.clone(),
    label: pile_label(&config.name, config.display_name.as_deref()),
    layers,
    hidden_window_count,
  }
}

/// User-facing label of a pile.
///
/// Uses the display name if it is set and non-empty, otherwise the
/// workspace name.
fn pile_label(workspace_name: &str, display_name: Option<&str>) -> String {
  display_name
    .filter(|display_name| !display_name.is_empty())
    .unwrap_or(workspace_name)
    .to_string()
}

/// Windows of the given workspace in focus order (most recently focused
/// first).
fn windows_of(
  workspace: &crate::models::Workspace,
) -> Vec<crate::models::WindowContainer> {
  workspace
    .descendant_focus_order()
    .filter_map(|container| container.as_window_container().ok())
    .collect()
}

#[cfg(test)]
mod tests {
  use wm_common::{
    FullscreenStateConfig, StageManagerConfig, WindowState,
  };
  use wm_platform::Rect;

  use super::{build_snapshot, ActivationHistory};
  use crate::{
    commands::container::{attach_container, set_focused_descendant},
    models::{
      Monitor, NonTilingWindow, RootContainer, TilingWindow, Workspace,
    },
    traits::{CommonGetters, WindowGetters},
  };

  /// Creates a stage manager config that is enabled.
  fn enabled_config() -> StageManagerConfig {
    StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    }
  }

  /// Creates a root container with the given monitor attached.
  fn root_with_monitor(monitor: &Monitor) -> RootContainer {
    let root = RootContainer::new();

    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    root
  }

  #[test]
  fn disabled_config_yields_empty_snapshot() {
    let root = RootContainer::new();
    let history = ActivationHistory::new();
    let config = StageManagerConfig::default();

    let snapshot = build_snapshot(&root, &history, &config);

    assert!(
      snapshot.monitors.is_empty(),
      "expected no monitors for a disabled stage manager"
    );
  }

  /// Snapshots of an unchanged tree are equal, so the strip thread can
  /// use snapshot equality to skip redraws. Changing a pile window's
  /// title makes the next snapshot differ.
  #[test]
  fn snapshots_are_equal_until_a_pile_window_title_changes() {
    let window = TilingWindow::mock().title("w1".to_string()).call();
    let window_handle = window.clone();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![window.into()])
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let history = ActivationHistory::new();

    let first = build_snapshot(&root, &history, &enabled_config());
    let second = build_snapshot(&root, &history, &enabled_config());

    assert_eq!(first, second);

    window_handle.update_native_properties(|properties| {
      properties.title = "Changed".to_string();
    });

    let third = build_snapshot(&root, &history, &enabled_config());

    assert_ne!(third, second);
  }

  #[test]
  fn monitor_strip_copies_native_properties() {
    let monitor = Monitor::mock()
      .device_name("DISPLAY1".to_string())
      .bounds(Rect::from_xy(0, 0, 1680, 1050))
      .working_area(Rect::from_xy(0, 0, 1680, 1000))
      .scale_factor(1.5)
      .call();

    let root = root_with_monitor(&monitor);
    let history = ActivationHistory::new();

    let snapshot = build_snapshot(&root, &history, &enabled_config());

    let strip = &snapshot.monitors[0];
    assert_eq!(strip.device_name, "DISPLAY1");
    assert_eq!(strip.bounds, Rect::from_xy(0, 0, 1680, 1050));
    assert_eq!(strip.working_area, Rect::from_xy(0, 0, 1680, 1000));
    assert_eq!(strip.scale_factor, 1.5);
    assert!(strip.is_visible);
    assert!(
      strip.piles.is_empty(),
      "expected no piles on a monitor without stowed workspaces"
    );
  }

  #[test]
  fn stowed_workspace_with_window_becomes_a_pile() {
    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    let piles = &snapshot.monitors[0].piles;
    assert_eq!(piles.len(), 1);
    assert_eq!(piles[0].workspace_name, "2");
    assert_eq!(piles[0].label, "2");
  }

  #[test]
  fn empty_stowed_workspace_is_not_a_pile() {
    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let stowed = Workspace::mock().name("2".to_string()).call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    assert!(
      snapshot.monitors[0].piles.is_empty(),
      "expected no pile for an empty stowed workspace"
    );
  }

  #[test]
  fn fullscreen_window_on_displayed_workspace_hides_strip() {
    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![NonTilingWindow::mock()
        .state(WindowState::Fullscreen(FullscreenStateConfig::default()))
        .call()])
      .call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    let strip = &snapshot.monitors[0];
    assert!(!strip.is_visible);
    assert_eq!(strip.piles.len(), 1);
  }

  #[test]
  fn workspace_bound_to_monitor_shows_only_on_that_monitor() {
    let displayed_on_first = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let displayed_on_second = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let bound_to_second = Workspace::mock()
      .name("3".to_string())
      .bind_to_monitor(1u32)
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();

    let first_monitor =
      Monitor::mock().workspaces(vec![displayed_on_first]).call();
    let second_monitor = Monitor::mock()
      .workspaces(vec![displayed_on_second, bound_to_second])
      .call();

    let root = RootContainer::new();
    attach_container(
      &first_monitor.clone().into(),
      &root.clone().into(),
      None,
    )
    .unwrap();
    attach_container(
      &second_monitor.clone().into(),
      &root.clone().into(),
      None,
    )
    .unwrap();

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    // `bind_to_monitor: 1` is only activatable on the second monitor
    // (index 1).
    assert!(
      snapshot.monitors[0].piles.is_empty(),
      "expected no pile on the unbound monitor"
    );
    assert_eq!(snapshot.monitors[1].piles.len(), 1);
    assert_eq!(snapshot.monitors[1].piles[0].workspace_name, "3");
  }

  #[test]
  fn unbound_stowed_workspace_appears_on_every_monitor() {
    let displayed_on_first = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let displayed_on_second = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let stowed_on_second = Workspace::mock()
      .name("3".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();

    let first_monitor =
      Monitor::mock().workspaces(vec![displayed_on_first]).call();
    let second_monitor = Monitor::mock()
      .workspaces(vec![displayed_on_second, stowed_on_second])
      .call();

    let root = RootContainer::new();
    attach_container(
      &first_monitor.clone().into(),
      &root.clone().into(),
      None,
    )
    .unwrap();
    attach_container(
      &second_monitor.clone().into(),
      &root.clone().into(),
      None,
    )
    .unwrap();

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    // Unbound workspaces can be activated on any monitor, so the stowed
    // workspace shows up in both strips.
    assert_eq!(snapshot.monitors[0].piles[0].workspace_name, "3");
    assert_eq!(snapshot.monitors[1].piles[0].workspace_name, "3");
  }

  #[test]
  fn pile_order_follows_activation_history() {
    let displayed = Workspace::mock()
      .name("0".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let stowed1 = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let stowed2 = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let stowed3 = Workspace::mock()
      .name("3".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();

    let id2 = stowed2.id();
    let id3 = stowed3.id();

    // Workspace "3" activated first, then "2"; "1" never activated.
    let mut history = ActivationHistory::new();
    history.record(id3);
    history.record(id2);

    let monitor = Monitor::mock()
      .workspaces(vec![displayed, stowed1, stowed2, stowed3])
      .call();
    let root = root_with_monitor(&monitor);

    let snapshot = build_snapshot(&root, &history, &enabled_config());

    let pile_names: Vec<String> = snapshot.monitors[0]
      .piles
      .iter()
      .map(|pile| pile.workspace_name.clone())
      .collect();

    // Most recently activated first, then never-activated workspaces in
    // attach order.
    assert_eq!(
      pile_names,
      vec!["2".to_string(), "3".to_string(), "1".to_string()]
    );
  }

  #[test]
  fn pile_layers_are_three_most_recent_windows() {
    let window1 = TilingWindow::mock().title("w1".to_string()).call();
    let window2 = TilingWindow::mock().title("w2".to_string()).call();
    let window3 = TilingWindow::mock().title("w3".to_string()).call();
    let window4 = TilingWindow::mock().title("w4".to_string()).call();

    let stowed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![
        window1.into(),
        window2.clone().into(),
        window3.into(),
        window4.into(),
      ])
      .call();

    // Focus `w2` so it is the most recently focused window of the
    // workspace.
    set_focused_descendant(&window2.into(), None);

    // The displayed workspace must exist so the other workspace is
    // stowed.
    let displayed = Workspace::mock().name("0".to_string()).call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    let pile = &snapshot.monitors[0].piles[0];
    let layer_titles: Vec<String> = pile
      .layers
      .iter()
      .map(|layer| layer.title.clone())
      .collect();

    // Focus order first: `w2`, then the rest in focus order, up to 3.
    assert_eq!(
      layer_titles,
      vec!["w2".to_string(), "w1".to_string(), "w3".to_string()]
    );
    assert_eq!(pile.hidden_window_count, 1);
  }

  #[test]
  fn minimized_windows_are_not_pile_layers() {
    let window1 = TilingWindow::mock().title("w1".to_string()).call();
    let window2 = TilingWindow::mock().title("w2".to_string()).call();
    let minimized = NonTilingWindow::mock()
      .title("w3".to_string())
      .state(WindowState::Minimized)
      .call();

    let stowed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![window1.into(), window2.into()])
      .non_tiling_windows(vec![minimized])
      .call();

    let displayed = Workspace::mock().name("0".to_string()).call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    let pile = &snapshot.monitors[0].piles[0];
    let layer_titles: Vec<String> = pile
      .layers
      .iter()
      .map(|layer| layer.title.clone())
      .collect();

    // The minimized window is neither a layer nor counted as hidden.
    assert_eq!(layer_titles, vec!["w1".to_string(), "w2".to_string()]);
    assert_eq!(pile.hidden_window_count, 0);
  }

  #[test]
  fn all_minimized_pile_shows_first_focused_window() {
    let minimized1 = NonTilingWindow::mock()
      .title("w1".to_string())
      .state(WindowState::Minimized)
      .call();
    let minimized2 = NonTilingWindow::mock()
      .title("w2".to_string())
      .state(WindowState::Minimized)
      .call();

    let stowed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![minimized1, minimized2])
      .call();

    let displayed = Workspace::mock().name("0".to_string()).call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    let pile = &snapshot.monitors[0].piles[0];
    assert_eq!(pile.layers.len(), 1);
    assert_eq!(pile.layers[0].title, "w1");
    assert_eq!(pile.hidden_window_count, 0);
  }

  #[test]
  fn pile_label_prefers_non_empty_display_name() {
    let named = Workspace::mock()
      .name("1".to_string())
      .display_name("Work".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();
    let empty_display_name = Workspace::mock()
      .name("2".to_string())
      .display_name(String::new())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();

    let displayed = Workspace::mock().name("0".to_string()).call();

    let monitor = Monitor::mock()
      .workspaces(vec![displayed, named, empty_display_name])
      .call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    let piles = &snapshot.monitors[0].piles;
    assert_eq!(piles[0].label, "Work");
    assert_eq!(piles[0].workspace_name, "1");

    // An empty display name falls back to the workspace name.
    assert_eq!(piles[1].label, "2");
    assert_eq!(piles[1].workspace_name, "2");
  }

  #[test]
  fn pile_layers_carry_window_metadata() {
    let window = TilingWindow::mock()
      .title("Notepad".to_string())
      .process_name("notepad".to_string())
      .call();

    let native_window_id = window.native().id();

    let stowed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![window.into()])
      .call();
    let displayed = Workspace::mock().name("0".to_string()).call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &ActivationHistory::new(), &enabled_config());

    let layer = &snapshot.monitors[0].piles[0].layers[0];
    assert_eq!(layer.process_name, "notepad");
    assert_eq!(layer.native_window_id, native_window_id);
  }
}
