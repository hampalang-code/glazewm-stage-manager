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

  /// Minimized windows of the displayed workspace grouped into one card
  /// per application, ordered by the most recently minimized window of
  /// each application.
  pub cards: Vec<CardSnapshot>,

  /// Non-minimized windows of the displayed workspace, in focus order,
  /// whose capture sessions keep their stills warm.
  pub live_windows: Vec<LiveWindowSnapshot>,
}

/// Snapshot of an application shown as a card in the strip.
///
/// A card groups every minimized window of the application in the
/// displayed workspace and draws up to three of them as stacked layers.
#[derive(Clone, Debug, PartialEq)]
pub struct CardSnapshot {
  /// Process name of the application (e.g. `chrome`); identifies the card
  /// across snapshots.
  pub app_key: String,

  /// Minimized windows of the application in the displayed workspace,
  /// most recently minimized first. The first window is the card's front
  /// layer and its title is the card's label.
  pub windows: Vec<CardWindowSnapshot>,
}

/// Snapshot of a minimized window of an application card.
#[derive(Clone, Debug, PartialEq)]
pub struct CardWindowSnapshot {
  /// ID of the window's container in the WM tree, used to restore or
  /// close it via a [`StageIntent`](crate::stage_manager::intent::StageIntent).
  pub window_id: Uuid,

  /// Native window handle ID.
  pub native_window_id: WindowId,

  /// Cached title of the window.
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

  let minimized: Vec<_> = windows
    .iter()
    .filter(|window| window.state() == WindowState::Minimized)
    .collect();

  let cards = cards_of(&minimized, order);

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

/// Groups minimized windows into one card per application.
///
/// Windows are ordered most recently minimized first (unrecorded windows
/// keep focus order behind recorded ones), and each application's card
/// keeps the position of its first (most recently minimized) window.
fn cards_of(
  minimized: &[&crate::models::WindowContainer],
  order: &MinimizeOrder,
) -> Vec<CardSnapshot> {
  let mut minimized = minimized.to_vec();
  minimized.sort_by_key(|window| {
    order.position_of(window.id()).unwrap_or(usize::MAX)
  });

  let mut cards: Vec<CardSnapshot> = Vec::new();

  for window in minimized {
    let properties = window.native_properties();
    let window_snapshot = CardWindowSnapshot {
      window_id: window.id(),
      native_window_id: window.native().id(),
      title: properties.title,
    };

    match cards
      .iter_mut()
      .find(|card| card.app_key == properties.process_name)
    {
      Some(card) => card.windows.push(window_snapshot),
      None => cards.push(CardSnapshot {
        app_key: properties.process_name,
        windows: vec![window_snapshot],
      }),
    }
  }

  cards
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

  /// Creates a minimized non-tiling window with the given title and
  /// process name.
  fn minimized_window_with_app(title: &str, app: &str) -> NonTilingWindow {
    NonTilingWindow::mock()
      .title(title.to_string())
      .process_name(app.to_string())
      .state(WindowState::Minimized)
      .call()
  }

  /// Creates a minimized non-tiling window with the given title and an
  /// empty process name.
  fn minimized_window(title: &str) -> NonTilingWindow {
    minimized_window_with_app(title, "")
  }

  /// Application keys of the cards of a monitor strip, in snapshot order.
  fn card_apps(strip: &super::MonitorStrip) -> Vec<String> {
    strip
      .cards
      .iter()
      .map(|card| card.app_key.clone())
      .collect()
  }

  /// Titles of the windows of a card, front window first.
  fn window_titles(card: &super::CardSnapshot) -> Vec<String> {
    card
      .windows
      .iter()
      .map(|window| window.title.clone())
      .collect()
  }

  /// Front-window titles of the cards of a monitor strip, in snapshot
  /// order.
  fn card_front_titles(strip: &super::MonitorStrip) -> Vec<String> {
    strip
      .cards
      .iter()
      .filter_map(|card| card.windows.first())
      .map(|window| window.title.clone())
      .collect()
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

  /// Cards group the minimized windows of the displayed workspace by
  /// application, whether tiling or non-tiling. Minimized windows of a
  /// stowed workspace are excluded, and non-minimized windows become live
  /// windows instead.
  #[test]
  fn cards_group_minimized_windows_of_displayed_workspace_only() {
    let live = TilingWindow::mock().title("live".to_string()).call();
    let minimized_tiling =
      TilingWindow::mock().title("tiling".to_string()).call();
    minimized_tiling.set_state(WindowState::Minimized);
    let minimized_floating = minimized_window_with_app("floating", "chat");

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![
        live.clone().into(),
        minimized_tiling.clone().into(),
      ])
      .non_tiling_windows(vec![minimized_floating.clone()])
      .call();
    let stowed_minimized = minimized_window_with_app("stowed", "tiling");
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

    // The minimized tiling window's process name is empty, so its card
    // comes first (focus order), followed by the floating window's card.
    assert_eq!(card_apps(strip), vec!["", "chat"]);
    assert_eq!(card_front_titles(strip), vec!["tiling", "floating"]);

    let card_ids: Vec<uuid::Uuid> = strip
      .cards
      .iter()
      .flat_map(|card| card.windows.iter().map(|window| window.window_id))
      .collect();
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

  /// Minimized windows of the same application form one card, and cards
  /// are ordered by the most recently minimized window of each
  /// application; windows inside a card are ordered most recently
  /// minimized first.
  ///
  /// The windows are attached (and thus focused) in the order a1, b1,
  /// a2, c1. Minimizing a1, then b1, then a2 puts a2 first, so app
  /// `alpha` (a2, a1) leads, followed by `beta` (b1) and `gamma` (c1,
  /// never recorded).
  #[test]
  fn cards_group_by_app_and_order_apps_by_most_recent_minimize() {
    let a1 = minimized_window_with_app("a1", "alpha");
    let b1 = minimized_window_with_app("b1", "beta");
    let a2 = minimized_window_with_app("a2", "alpha");
    let c1 = minimized_window_with_app("c1", "gamma");

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![
        a1.clone(),
        b1.clone(),
        a2.clone(),
        c1.clone(),
      ])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = root_with_monitor(&monitor);

    let mut order = MinimizeOrder::new();
    order.record(a1.id());
    order.record(b1.id());
    order.record(a2.id());

    let snapshot = build_snapshot(&root, &order, &enabled_config());
    let strip = &snapshot.monitors[0];

    assert_eq!(card_apps(strip), vec!["alpha", "beta", "gamma"]);
    assert_eq!(window_titles(&strip.cards[0]), vec!["a2", "a1"]);
    assert_eq!(window_titles(&strip.cards[1]), vec!["b1"]);
    assert_eq!(window_titles(&strip.cards[2]), vec!["c1"]);

    let alpha_ids: Vec<uuid::Uuid> = strip.cards[0]
      .windows
      .iter()
      .map(|window| window.window_id)
      .collect();
    assert_eq!(alpha_ids, vec![a2.id(), a1.id()]);
  }

  /// Windows inside an app card follow the minimize order (most recently
  /// minimized first); windows never recorded come after recorded ones in
  /// focus order. Recording a window again moves it back to the front.
  #[test]
  fn windows_inside_a_card_follow_minimize_order_then_focus_order() {
    let windows: Vec<NonTilingWindow> = ["w1", "w2", "w3", "w4"]
      .iter()
      .map(|title| minimized_window_with_app(title, "editor"))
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
    let strip = &snapshot.monitors[0];
    assert_eq!(card_apps(strip), vec!["editor"]);
    assert_eq!(
      window_titles(&strip.cards[0]),
      vec!["w3", "w2", "w1", "w4"]
    );
  }

  /// A card keeps every minimized window of its application; the
  /// presenter later draws only the first three as layers.
  #[test]
  fn card_keeps_more_than_three_windows() {
    let windows: Vec<NonTilingWindow> = ["w1", "w2", "w3", "w4", "w5"]
      .iter()
      .map(|title| minimized_window_with_app(title, "chrome"))
      .collect();
    let window_ids: Vec<uuid::Uuid> =
      windows.iter().map(CommonGetters::id).collect();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(windows)
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = root_with_monitor(&monitor);

    let snapshot =
      build_snapshot(&root, &MinimizeOrder::new(), &enabled_config());

    let strip = &snapshot.monitors[0];
    assert_eq!(card_apps(strip), vec!["chrome"]);

    let card = &strip.cards[0];
    assert_eq!(window_titles(card), vec!["w1", "w2", "w3", "w4", "w5"]);

    let card_ids: Vec<uuid::Uuid> =
      card.windows.iter().map(|window| window.window_id).collect();
    assert_eq!(card_ids, window_ids);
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
    let strip = &snapshot.monitors[0];
    assert_eq!(card_apps(strip), vec![""]);
    assert_eq!(window_titles(&strip.cards[0]), vec!["w1", "w2"]);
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
    assert_eq!(card_front_titles(strip), vec!["minimized"]);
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

    assert_eq!(card_front_titles(&snapshot.monitors[0]), vec!["first"]);
    assert_eq!(card_front_titles(&snapshot.monitors[1]), vec!["second"]);
  }

  #[test]
  fn cards_and_live_windows_carry_window_metadata() {
    let minimized = NonTilingWindow::mock()
      .title("Notepad".to_string())
      .process_name("notepad".to_string())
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
    assert_eq!(card.app_key, "notepad");

    let window = card.windows.first().expect("expected a card window");
    assert_eq!(window.window_id, minimized.id());
    assert_eq!(window.native_window_id, minimized_native_id);
    assert_eq!(window.title, "Notepad");

    let live_snapshot =
      strip.live_windows.first().expect("expected a live window");
    assert_eq!(live_snapshot.window_id, live.id());
    assert_eq!(live_snapshot.native_window_id, live_native_id);
  }
}
