use std::{collections::HashSet, time::Instant};

use uuid::Uuid;
use wm_common::{StageManagerConfig, WindowState};
use wm_platform::{Rect, WindowId};

use crate::{
  models::RootContainer,
  stage_manager::groups::AppGroups,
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
  pub fn position_of(&self, window_id: Uuid) -> Option<usize> {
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

  /// Minimized windows of the displayed workspace grouped into cards,
  /// in the strip's slot order (see [`super::card_order::CardOrder`]).
  pub cards: Vec<CardSnapshot>,

  /// Non-minimized windows of the displayed workspace, in focus order,
  /// plus its live cards (minimized windows that keep rendering), whose
  /// capture sessions keep their stills warm.
  pub live_windows: Vec<LiveWindowSnapshot>,
}

/// Snapshot of a card in the strip.
///
/// A card shows the minimized windows of one application, or of a group of
/// applications that share a card, and draws up to three of them as
/// stacked layers.
#[derive(Clone, Debug, PartialEq)]
pub struct CardSnapshot {
  /// Applications of the card that have minimized windows in the
  /// displayed workspace, sorted; the presenter keys a card across
  /// snapshots by this list.
  ///
  /// A card without groups has a single entry (its application's process
  /// name); a group card lists every application of the group that
  /// currently has minimized windows.
  pub app_keys: Vec<String>,

  /// Applications of the card's stage, sorted: the whole group of a
  /// group card — including applications whose windows are all visible —
  /// or the single application of a card that is not in a group.
  ///
  /// A stage switch keeps the visible windows of these applications and
  /// minimizes the others; the card menu offers `Ungroup` while there are
  /// at least two. The card's slot is keyed by this list
  /// ([`super::card_order::CardKey`]), so a group card keeps it while its
  /// `app_keys` change.
  pub stage_app_keys: Vec<String>,

  /// Minimized windows of the card in the displayed workspace, most
  /// recently minimized first, regardless of their application. The first
  /// window is the card's front layer.
  pub windows: Vec<CardWindowSnapshot>,
}

/// Snapshot of a minimized window of a card.
#[derive(Clone, Debug, PartialEq)]
pub struct CardWindowSnapshot {
  /// ID of the window's container in the WM tree, used to restore or
  /// close it via a [`StageIntent`](crate::stage_manager::intent::StageIntent).
  pub window_id: Uuid,

  /// Native window handle ID.
  pub native_window_id: WindowId,

  /// Process name of the window's application (e.g. `chrome`).
  pub app_key: String,
}

/// Snapshot of a window of the displayed workspace whose capture session
/// runs: a non-minimized window, or a live card.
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
/// Minimized windows are grouped into cards: applications that share a
/// group in `groups` form one card together, all other applications form a
/// card of their own. A minimized window in `live_cards` is a live card:
/// it stays in `live_windows` too, so its capture session keeps its still
/// updating.
///
/// The cards of a strip are ordered by `card_order` (the slots the cards
/// keep; see [`super::card_order::CardOrder`]), which is brought up to
/// date here.
///
/// Returns a snapshot without monitors if the stage manager is disabled.
pub fn build_snapshot(
  root: &RootContainer,
  order: &MinimizeOrder,
  card_order: &mut super::card_order::CardOrder,
  groups: &AppGroups,
  live_cards: &HashSet<Uuid>,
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
      monitor_strip(monitor, order, card_order, groups, live_cards)
    })
    .collect();

  StageSnapshot { monitors }
}

/// Builds the snapshot of a single monitor's strip from the windows of
/// the monitor's displayed workspace.
fn monitor_strip(
  monitor: &crate::models::Monitor,
  order: &MinimizeOrder,
  card_order: &mut super::card_order::CardOrder,
  groups: &AppGroups,
  live_cards: &HashSet<Uuid>,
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
    .filter(|window| {
      window.state() != WindowState::Minimized
        || live_cards.contains(&window.id())
    })
    .map(|window| LiveWindowSnapshot {
      window_id: window.id(),
      native_window_id: window.native().id(),
    })
    .collect();

  let minimized: Vec<_> = windows
    .iter()
    .filter(|window| window.state() == WindowState::Minimized)
    .collect();

  let mut cards = cards_of(&minimized, order, groups);
  card_order.arrange(
    &native_properties.device_name,
    &mut cards,
    order,
    Instant::now(),
  );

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

/// Groups minimized windows into cards.
///
/// Windows are ordered most recently minimized first (unrecorded windows
/// keep focus order behind recorded ones). Applications that share a group
/// form one card together, all other applications form a card of their
/// own; the cards come out in that minimize order and `app_keys` lists
/// only the applications that currently have minimized windows in them.
/// [`super::card_order::CardOrder::arrange`] then puts them in slot order.
fn cards_of(
  minimized: &[&crate::models::WindowContainer],
  order: &MinimizeOrder,
  groups: &AppGroups,
) -> Vec<CardSnapshot> {
  let mut minimized = minimized.to_vec();
  minimized.sort_by_key(|window| {
    order.position_of(window.id()).unwrap_or(usize::MAX)
  });

  let mut cards: Vec<CardSnapshot> = Vec::new();

  for window in minimized {
    let properties = window.native_properties();
    let app_key = properties.process_name;
    let stage_app_keys = groups
      .group_of(&app_key)
      .map_or_else(|| vec![app_key.clone()], <[String]>::to_vec);
    let window_snapshot = CardWindowSnapshot {
      window_id: window.id(),
      native_window_id: window.native().id(),
      app_key,
    };

    match cards
      .iter_mut()
      .find(|card| card.app_keys == stage_app_keys)
    {
      Some(card) => card.windows.push(window_snapshot),
      None => cards.push(CardSnapshot {
        app_keys: stage_app_keys.clone(),
        stage_app_keys,
        windows: vec![window_snapshot],
      }),
    }
  }

  // A group card only lists the applications that currently have
  // minimized windows; the group itself is kept by the stage manager.
  for card in &mut cards {
    card.app_keys.retain(|key| {
      card.windows.iter().any(|window| &window.app_key == key)
    });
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
  use std::collections::HashSet;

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
    stage_manager::groups::AppGroups,
    traits::{CommonGetters, WindowGetters},
  };

  /// Creates a stage manager config that is enabled.
  fn enabled_config() -> StageManagerConfig {
    StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    }
  }

  /// Builds a snapshot without any app groups, from fresh card slots.
  fn snapshot_of(
    root: &RootContainer,
    order: &MinimizeOrder,
  ) -> super::StageSnapshot {
    build_snapshot(
      root,
      order,
      &mut crate::stage_manager::card_order::CardOrder::new(),
      &AppGroups::new(),
      &HashSet::new(),
      &enabled_config(),
    )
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

  /// Application keys of all cards of a monitor strip, in card order.
  fn card_apps(strip: &super::MonitorStrip) -> Vec<String> {
    strip
      .cards
      .iter()
      .flat_map(|card| card.app_keys.iter().cloned())
      .collect()
  }

  /// IDs of the windows of a card, front window first.
  fn window_ids(card: &super::CardSnapshot) -> Vec<uuid::Uuid> {
    card.windows.iter().map(|window| window.window_id).collect()
  }

  /// IDs of the front windows of the cards of a monitor strip, in
  /// snapshot order.
  fn front_window_ids(strip: &super::MonitorStrip) -> Vec<uuid::Uuid> {
    strip
      .cards
      .iter()
      .filter_map(|card| card.windows.first())
      .map(|window| window.window_id)
      .collect()
  }

  #[test]
  fn disabled_config_yields_empty_snapshot() {
    let root = RootContainer::new();
    let order = MinimizeOrder::new();
    let config = StageManagerConfig::default();

    let snapshot = build_snapshot(
      &root,
      &order,
      &mut crate::stage_manager::card_order::CardOrder::new(),
      &AppGroups::new(),
      &HashSet::new(),
      &config,
    );

    assert!(
      snapshot.monitors.is_empty(),
      "expected no monitors for a disabled stage manager"
    );
  }

  /// Snapshots of an unchanged tree are equal, so the strip thread can
  /// use snapshot equality to skip redraws. Changing a card window's
  /// application makes the next snapshot differ.
  #[test]
  fn snapshots_are_equal_until_a_card_window_app_changes() {
    let window = minimized_window_with_app("w1", "app");
    let window_handle = window.clone();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![window])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = root_with_monitor(&monitor);

    let order = MinimizeOrder::new();

    let first = snapshot_of(&root, &order);
    let second = snapshot_of(&root, &order);

    assert_eq!(first, second);

    window_handle.update_native_properties(|properties| {
      properties.process_name = "changed".to_string();
    });

    let third = snapshot_of(&root, &order);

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

    let snapshot = snapshot_of(&root, &order);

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

    let snapshot = snapshot_of(&root, &MinimizeOrder::new());

    let strip = &snapshot.monitors[0];

    // The minimized tiling window's process name is empty, so its card
    // comes first (focus order), followed by the floating window's card.
    assert_eq!(card_apps(strip), vec!["", "chat"]);
    assert_eq!(
      front_window_ids(strip),
      vec![minimized_tiling.id(), minimized_floating.id()]
    );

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

  /// Minimized windows of the same application form one card; new cards
  /// are appended in the order they were created in (windows minimized
  /// before anything was recorded first, in focus order), and the windows
  /// inside a card are ordered most recently minimized first.
  ///
  /// The windows are attached (and thus focused) in the order a1, b1,
  /// a2, c1. Minimizing a1, then b1, then a2 creates `alpha` before
  /// `beta`; `gamma` (c1, never recorded) is the oldest. So `gamma` (c1)
  /// leads, followed by `alpha` (a2, a1) and `beta` (b1).
  #[test]
  fn cards_group_by_app_in_creation_order_with_layers_in_minimize_order() {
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

    let snapshot = snapshot_of(&root, &order);
    let strip = &snapshot.monitors[0];

    assert_eq!(card_apps(strip), vec!["gamma", "alpha", "beta"]);
    assert_eq!(window_ids(&strip.cards[0]), vec![c1.id()]);
    assert_eq!(window_ids(&strip.cards[1]), vec![a2.id(), a1.id()]);
    assert_eq!(window_ids(&strip.cards[2]), vec![b1.id()]);
  }

  /// Applications that share a group form one card: the card lists their
  /// keys sorted and keeps their windows in minimize order regardless of
  /// application; the cards are appended in creation order. Applications
  /// outside the group keep their own card.
  ///
  /// The windows are attached in the order a1, b1, a2, c1. Minimizing a1,
  /// then b1, then a2 creates the `alpha`+`beta` group card (a2, b1, a1)
  /// after `gamma` (c1, never recorded, hence the oldest).
  #[test]
  fn grouped_apps_form_one_card_in_minimize_order() {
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

    let mut groups = AppGroups::new();
    groups.group(&["alpha".to_string()], &["beta".to_string()]);

    let snapshot = build_snapshot(
      &root,
      &order,
      &mut crate::stage_manager::card_order::CardOrder::new(),
      &groups,
      &HashSet::new(),
      &enabled_config(),
    );
    let strip = &snapshot.monitors[0];

    assert_eq!(strip.cards.len(), 2);
    assert_eq!(strip.cards[0].app_keys, vec!["gamma".to_string()]);
    assert_eq!(window_ids(&strip.cards[0]), vec![c1.id()]);

    assert_eq!(
      strip.cards[1].app_keys,
      vec!["alpha".to_string(), "beta".to_string()]
    );
    assert_eq!(
      window_ids(&strip.cards[1]),
      vec![a2.id(), b1.id(), a1.id()]
    );
    let group_window_apps: Vec<String> = strip.cards[1]
      .windows
      .iter()
      .map(|window| window.app_key.clone())
      .collect();
    assert_eq!(group_window_apps, vec!["alpha", "beta", "alpha"]);
  }

  /// A group card lists only the applications of the group that currently
  /// have minimized windows: with one application's windows all visible,
  /// the card looks like a single-app card while the group is kept.
  #[test]
  fn group_card_shows_only_apps_with_minimized_windows() {
    let a1 = minimized_window_with_app("a1", "alpha");
    let b1 = TilingWindow::mock()
      .title("b1".to_string())
      .process_name("beta".to_string())
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![b1.clone().into()])
      .non_tiling_windows(vec![a1.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = root_with_monitor(&monitor);

    let mut groups = AppGroups::new();
    groups.group(&["alpha".to_string()], &["beta".to_string()]);

    let snapshot = build_snapshot(
      &root,
      &MinimizeOrder::new(),
      &mut crate::stage_manager::card_order::CardOrder::new(),
      &groups,
      &HashSet::new(),
      &enabled_config(),
    );
    let strip = &snapshot.monitors[0];

    assert_eq!(strip.cards.len(), 1);
    assert_eq!(strip.cards[0].app_keys, vec!["alpha".to_string()]);
    assert_eq!(
      strip.cards[0].stage_app_keys,
      vec!["alpha".to_string(), "beta".to_string()]
    );
    assert_eq!(window_ids(&strip.cards[0]), vec![a1.id()]);

    // The group itself is untouched.
    assert_eq!(
      groups.groups(),
      &[vec!["alpha".to_string(), "beta".to_string()]]
    );
  }

  /// Windows inside a card follow the minimize order (most recently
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

    let snapshot = snapshot_of(&root, &order);

    // w3 was minimized most recently, then w2; w1 and w4 were never
    // recorded and keep their focus (attach) order after them.
    let strip = &snapshot.monitors[0];
    assert_eq!(card_apps(strip), vec!["editor"]);
    assert_eq!(
      window_ids(&strip.cards[0]),
      vec![
        windows[2].id(),
        windows[1].id(),
        windows[0].id(),
        windows[3].id()
      ]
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

    let snapshot = snapshot_of(&root, &MinimizeOrder::new());

    let strip = &snapshot.monitors[0];
    assert_eq!(card_apps(strip), vec!["chrome"]);

    let card = &strip.cards[0];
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

    let snapshot = snapshot_of(&root, &order);

    // Only w1 remains recorded, so it comes before the now-unrecorded
    // w2 despite w2 having been recorded more recently.
    let strip = &snapshot.monitors[0];
    assert_eq!(card_apps(strip), vec![""]);
    assert_eq!(window_ids(&strip.cards[0]), vec![w1.id(), w2.id()]);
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
      .non_tiling_windows(vec![minimized.clone(), floating.clone()])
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

    let snapshot = snapshot_of(&root, &MinimizeOrder::new());

    let strip = &snapshot.monitors[0];
    let live_ids: Vec<uuid::Uuid> = strip
      .live_windows
      .iter()
      .map(|window| window.window_id)
      .collect();

    assert_eq!(live_ids, vec![tiling.id(), floating.id()]);
    assert_eq!(front_window_ids(strip), vec![minimized.id()]);
  }

  /// A live card is both a card and a live window: it keeps its layer in
  /// the card like any minimized window, and is listed in `live_windows`
  /// after the non-minimized windows (focus order) so its capture session
  /// keeps its still updating. A minimized window that is not a live card
  /// is a card only, and a live card of a stowed workspace is neither.
  #[test]
  fn live_cards_are_cards_and_live_windows() {
    let tiling = TilingWindow::mock().title("tiling".to_string()).call();
    let live_card = minimized_window_with_app("live", "editor");
    let card = minimized_window_with_app("card", "editor");
    let stowed_card = minimized_window_with_app("stowed", "editor");

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![tiling.clone().into()])
      .non_tiling_windows(vec![live_card.clone(), card.clone()])
      .call();
    let stowed = Workspace::mock()
      .name("2".to_string())
      .non_tiling_windows(vec![stowed_card.clone()])
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![displayed, stowed]).call();
    let root = root_with_monitor(&monitor);

    let live_cards: HashSet<uuid::Uuid> =
      HashSet::from([live_card.id(), stowed_card.id()]);
    let snapshot = build_snapshot(
      &root,
      &MinimizeOrder::new(),
      &mut crate::stage_manager::card_order::CardOrder::new(),
      &AppGroups::new(),
      &live_cards,
      &enabled_config(),
    );

    let strip = &snapshot.monitors[0];
    let live_ids: Vec<uuid::Uuid> = strip
      .live_windows
      .iter()
      .map(|window| window.window_id)
      .collect();
    assert_eq!(live_ids, vec![tiling.id(), live_card.id()]);

    assert_eq!(card_apps(strip), vec!["editor"]);
    assert_eq!(
      window_ids(&strip.cards[0]),
      vec![live_card.id(), card.id()],
      "the live card keeps its layer in the card"
    );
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

    let snapshot = snapshot_of(&root, &MinimizeOrder::new());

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

    let snapshot = snapshot_of(&root, &MinimizeOrder::new());

    let strip = &snapshot.monitors[0];
    assert!(strip.is_visible);
    assert_eq!(strip.cards.len(), 0);
  }

  /// Each monitor's strip only shows cards of the workspace displayed on
  /// that monitor.
  #[test]
  fn each_monitor_shows_only_its_displayed_workspace() {
    let first_window = minimized_window("first");
    let second_window = minimized_window("second");
    let first_workspace = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![first_window.clone()])
      .call();
    let second_workspace = Workspace::mock()
      .name("2".to_string())
      .non_tiling_windows(vec![second_window.clone()])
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

    let snapshot = snapshot_of(&root, &MinimizeOrder::new());

    assert_eq!(
      front_window_ids(&snapshot.monitors[0]),
      vec![first_window.id()]
    );
    assert_eq!(
      front_window_ids(&snapshot.monitors[1]),
      vec![second_window.id()]
    );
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

    let snapshot = snapshot_of(&root, &MinimizeOrder::new());

    let strip = &snapshot.monitors[0];

    let card = strip.cards.first().expect("expected a card");
    assert_eq!(card.app_keys, vec!["notepad".to_string()]);

    let window = card.windows.first().expect("expected a card window");
    assert_eq!(window.window_id, minimized.id());
    assert_eq!(window.native_window_id, minimized_native_id);
    assert_eq!(window.app_key, "notepad");

    let live_snapshot =
      strip.live_windows.first().expect("expected a live window");
    assert_eq!(live_snapshot.window_id, live.id());
    assert_eq!(live_snapshot.native_window_id, live_native_id);
  }
}
