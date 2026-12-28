use std::collections::HashSet;

use uuid::Uuid;
use wm_common::{StageManagerConfig, WindowState};
use wm_platform::{Rect, WindowId};

use crate::{
  models::RootContainer,
  traits::{CommonGetters, WindowGetters},
};

/// Minimize order of windows.
///
/// Ordered from most to least recently minimized; the front of the list
/// is the most recently minimized window.
#[derive(Debug, Default)]
pub struct MinimizeOrder {
  window_ids: Vec<Uuid>,
}

impl MinimizeOrder {
  /// Creates an empty minimize order.
  pub fn new() -> Self {
    Self {
      window_ids: Vec::new(),
    }
  }

  /// Records a window minimize, making it the most recently minimized
  /// window.
  pub fn record(&mut self, window_id: Uuid) {
    self.window_ids.retain(|id| *id != window_id);
    self.window_ids.insert(0, window_id);
  }

  /// Forgets windows that are not in `live_window_ids`, so the order does
  /// not grow forever as windows are restored or destroyed.
  pub fn prune(
    &mut self,
    live_window_ids: impl IntoIterator<Item = Uuid>,
  ) {
    let live: HashSet<Uuid> = live_window_ids.into_iter().collect();

    self.window_ids.retain(|id| live.contains(id));
  }

  /// Position of the window in the minimize order.
  ///
  /// Returns `None` if the window has never been recorded.
  fn position_of(&self, window_id: Uuid) -> Option<usize> {
    self.window_ids.iter().position(|id| *id == window_id)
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

  /// Minimized windows of the displayed workspace, most recently
  /// minimized first.
  pub cards: Vec<CardSnapshot>,

  /// Non-minimized windows of the displayed workspace, in focus order,
  /// whose capture sessions keep their stills warm.
  pub live_windows: Vec<LiveWindowSnapshot>,
}

/// Snapshot of a minimized window shown as a card in the strip.
#[derive(Clone, Debug, PartialEq)]
pub struct CardSnapshot {
  /// ID of the window's container in the WM tree, used to restore or
  /// close it via a [`StageIntent`](crate::stage_manager::intent::StageIntent).
  pub window_id: Uuid,

  /// Native window handle ID.
  pub native_window_id: WindowId,

  /// Cached title of the window, shown as the card's label.
  pub title: String,
}

/// Snapshot of a non-minimized window of the displayed workspace.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveWindowSnapshot {
  /// ID of the window's container in the WM tree.
  pub window_id: Uuid,

  /// Native window handle ID, used by the runtime to start a live
  /// capture session.
  pub native_window_id: WindowId,
}

/// Builds a snapshot of the stage manager strips for all monitors.
///
/// Returns a snapshot without monitors if the stage manager is disabled.
pub fn build_snapshot(
  root: &RootContainer,
  order: &MinimizeOrder,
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
    .map(|monitor| monitor_strip(monitor, order))
    .collect();

  StageSnapshot { monitors }
}

/// Builds the snapshot of a single monitor's strip from the windows of
/// the monitor's displayed workspace.
fn monitor_strip(
  monitor: &crate::models::Monitor,
  order: &MinimizeOrder,
) -> MonitorStrip {
  let native_properties = monitor.native_properties();

  let windows = monitor
    .displayed_workspace()
    .map_or_default(|workspace| windows_of(&workspace));

  let is_visible = !windows
    .iter()
    .any(|window| matches!(window.state(), WindowState::Fullscreen(_)));

  let live_windows = windows
    .iter()
    .filter(|window| window.state() != WindowState::Minimized)
    .map(|window| LiveWindowSnapshot {
      window_id: window.id(),
      native_window_id: window.native().id(),
    })
    .collect();

  let mut minimized: Vec<_> = windows
    .iter()
    .filter(|window| window.state() == WindowState::Minimized)
    .collect();

  minimized.sort_by_key(|window| {
    order.position_of(window.id()).unwrap_or(usize::MAX)
  });

  let cards = minimized
    .into_iter()
    .map(|window| CardSnapshot {
      window_id: window.id(),
      native_window_id: window.native().id(),
      title: window.native_properties().title,
    })
    .collect();

  MonitorStrip {
    device_name: native_properties.device_name,
    bounds: native_properties.bounds,
    working_area: native_properties.working_area,
    scale_factor: native_properties.scale_factor,
    is_visible,
    cards,
    live_windows,
  }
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

  use super::{build_snapshot, MinimizeOrder};
  use crate::{
    commands::container::attach_container,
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

  /// Creates a minimized non-tiling window with the given title.
  fn minimized_window(title: &str) -> NonTilingWindow {
    NonTilingWindow::mock()
      .title(title.to_string())
      .state(WindowState::Minimized)
      .call()
  }

  /// Titles of the cards of a monitor strip, in snapshot order.
  fn card_titles(strip: &super::MonitorStrip) -> Vec<String> {
    strip.cards.iter().map(|card| card.title.clone()).collect()
  }

  #[test]
  fn disabled_config_yields_empty_snapshot() {
    let root = RootContainer::new();
    let order = MinimizeOrder::new();
    let config = StageManagerConfig::default();

    let snapshot = build_snapshot(&root, &order, &config);

    assert!(
      snapshot.monitors.is_empty(),
      "expected no monitors for a disabled stage manager"
    );
  }

  /// Snapshots of an unchanged tree are equal, so the strip thread can
  /// use snapshot equality to skip redraws. Changing a card window's title
  /// makes the next snapshot differ.
  #[test]
  fn snapshots_are_equal_until_a_card_window_title_changes() {
    let window = minimized_window("w1");
    let window_handle = window.clone();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![window])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = root_with_monitor(&monitor);

    let order = MinimizeOrder::new();

    let first = build_snapshot(&root, &order, &enabled_config());
    let second = build_snapshot(&root, &order, &enabled_config());

    assert_eq!(first, second);

    window_handle.update_native_properties(|properties| {
      properties.title = "Changed".to_string();
    });

    let third = build_snapshot(&root, &order, &enabled_config());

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
    let order = MinimizeOrder::new();

    let snapshot = build_snapshot(&root, &order, &enabled_config());

    let strip = &snapshot.monitors[0];
    assert_eq!(strip.device_name, "DISPLAY1");
    assert_eq!(strip.bounds, Rect::from_xy(0, 0, 1680, 1050));
    assert_eq!(strip.working_area, Rect::from_xy(0, 0, 1680, 1000));
    assert_eq!(strip.scale_factor, 1.5);
    assert!(strip.is_visible);
    assert!(
      strip.cards.is_empty(),
      "expected no cards on a monitor without windows"
    );
    assert!(
      strip.live_windows.is_empty(),
      "expected no live windows on a monitor without windows"
    );
  }

  /// Cards are the minimized windows of the displayed workspace, whether
  /// tiling or non-tiling. Minimized windows of a stowed workspace are
  /// excluded, and non-minimized windows become live windows instead.
  #[test]
  fn cards_are_minimized_windows_of_displayed_workspace_only() {
    let live = TilingWindow::mock().title("live".to_string()).call();
    let minimized_tiling =
      TilingWindow::mock().title("tiling".to_string()).call();
    minimized_tiling.set_state(WindowState::Minimized);
    let minimized_floating = minimized_window("floating");

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![
        live.clone().into(),
        minimized_tiling.clone().into(),
      ])
      .non_tiling_windows(vec![minimized_floating.clone()])
      .call();
    let stowed_minimized = minimized_window("stowed");
    let stowed = Workspace::mock()
      .name("2".to_string())
      .non_tiling_windows(vec![stowed_minimized])
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &MinimizeOrder::new(), &enabled_config());

    let strip = &snapshot.monitors[0];
    assert_eq!(card_titles(strip), vec!["tiling", "floating"]);

    let card_ids: Vec<uuid::Uuid> =
      strip.cards.iter().map(|card| card.window_id).collect();
    assert_eq!(
      card_ids,
      vec![minimized_tiling.id(), minimized_floating.id()]
    );

    let live_ids: Vec<uuid::Uuid> = strip
      .live_windows
      .iter()
      .map(|window| window.window_id)
      .collect();
    assert_eq!(live_ids, vec![live.id()]);
  }

  /// Cards follow the minimize order (most recently minimized first);
  /// windows never recorded come after recorded ones in focus order.
  /// Recording a window again moves it back to the front.
  #[test]
  fn cards_follow_minimize_order_then_focus_order() {
    let windows: Vec<NonTilingWindow> = ["w1", "w2", "w3", "w4"]
      .iter()
      .map(|title| minimized_window(title))
      .collect();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(windows.clone())
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = root_with_monitor(&monitor);

    let mut order = MinimizeOrder::new();
    order.record(windows[2].id());
    order.record(windows[1].id());
    order.record(windows[2].id());

    let snapshot = build_snapshot(&root, &order, &enabled_config());

    // w3 was minimized most recently, then w2; w1 and w4 were never
    // recorded and keep their focus (attach) order after them.
    assert_eq!(
      card_titles(&snapshot.monitors[0]),
      vec!["w3", "w2", "w1", "w4"]
    );
  }

  #[test]
  fn minimize_order_prune_drops_windows_not_listed() {
    let w1 = minimized_window("w1");
    let w2 = minimized_window("w2");

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![w1.clone(), w2.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = root_with_monitor(&monitor);

    let mut order = MinimizeOrder::new();
    order.record(w1.id());
    order.record(w2.id());
    order.prune([w1.id()]);

    let snapshot = build_snapshot(&root, &order, &enabled_config());

    // Only w1 remains recorded, so it comes before the now-unrecorded
    // w2 despite w2 having been recorded more recently.
    assert_eq!(card_titles(&snapshot.monitors[0]), vec!["w1", "w2"]);
  }

  /// Live windows are the non-minimized windows of the displayed
  /// workspace in focus order; minimized and stowed windows are excluded.
  #[test]
  fn live_windows_are_non_minimized_windows_of_displayed_workspace() {
    let tiling = TilingWindow::mock().title("tiling".to_string()).call();
    let minimized = minimized_window("minimized");
    let floating =
      NonTilingWindow::mock().title("floating".to_string()).call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![tiling.clone().into()])
      .non_tiling_windows(vec![minimized, floating.clone()])
      .call();
    let stowed_window =
      TilingWindow::mock().title("stowed".to_string()).call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![stowed_window.into()])
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &MinimizeOrder::new(), &enabled_config());

    let strip = &snapshot.monitors[0];
    let live_ids: Vec<uuid::Uuid> = strip
      .live_windows
      .iter()
      .map(|window| window.window_id)
      .collect();

    assert_eq!(live_ids, vec![tiling.id(), floating.id()]);
    assert_eq!(card_titles(strip), vec!["minimized"]);
  }

  #[test]
  fn fullscreen_window_on_displayed_workspace_hides_strip() {
    let fullscreen = NonTilingWindow::mock()
      .state(WindowState::Fullscreen(FullscreenStateConfig::default()))
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![fullscreen, minimized_window("w1")])
      .call();

    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &MinimizeOrder::new(), &enabled_config());

    let strip = &snapshot.monitors[0];
    assert!(!strip.is_visible);
    assert_eq!(strip.cards.len(), 1);
  }

  /// A fullscreen window in a stowed workspace does not hide the strip,
  /// and that workspace's minimized windows are not cards.
  #[test]
  fn fullscreen_and_minimized_windows_in_stowed_workspace_are_ignored() {
    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![TilingWindow::mock().call().into()])
      .call();

    let fullscreen = NonTilingWindow::mock()
      .state(WindowState::Fullscreen(FullscreenStateConfig::default()))
      .call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .non_tiling_windows(vec![fullscreen, minimized_window("w2")])
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &MinimizeOrder::new(), &enabled_config());

    let strip = &snapshot.monitors[0];
    assert!(strip.is_visible);
    assert_eq!(strip.cards.len(), 0);
  }

  /// Each monitor's strip only shows cards of the workspace displayed on
  /// that monitor.
  #[test]
  fn each_monitor_shows_only_its_displayed_workspace() {
    let first_workspace = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![minimized_window("first")])
      .call();
    let second_workspace = Workspace::mock()
      .name("2".to_string())
      .non_tiling_windows(vec![minimized_window("second")])
      .call();

    let first_monitor =
      Monitor::mock().workspaces(vec![first_workspace]).call();
    let second_monitor =
      Monitor::mock().workspaces(vec![second_workspace]).call();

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
      build_snapshot(&root, &MinimizeOrder::new(), &enabled_config());

    assert_eq!(card_titles(&snapshot.monitors[0]), vec!["first"]);
    assert_eq!(card_titles(&snapshot.monitors[1]), vec!["second"]);
  }

  #[test]
  fn cards_and_live_windows_carry_window_metadata() {
    let minimized = NonTilingWindow::mock()
      .title("Notepad".to_string())
      .state(WindowState::Minimized)
      .call();
    let live = TilingWindow::mock().title("Terminal".to_string()).call();

    let minimized_native_id = minimized.native().id();
    let live_native_id = live.native().id();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![live.clone().into()])
      .non_tiling_windows(vec![minimized.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &MinimizeOrder::new(), &enabled_config());

    let strip = &snapshot.monitors[0];

    let card = strip.cards.first().expect("expected a card");
    assert_eq!(card.window_id, minimized.id());
    assert_eq!(card.native_window_id, minimized_native_id);
    assert_eq!(card.title, "Notepad");

    let live_snapshot =
      strip.live_windows.first().expect("expected a live window");
    assert_eq!(live_snapshot.window_id, live.id());
    assert_eq!(live_snapshot.native_window_id, live_native_id);
  }
}
