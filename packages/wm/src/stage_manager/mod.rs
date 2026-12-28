pub mod groups;
pub mod intent;
pub mod layout;
pub mod presenter;
#[cfg(target_os = "windows")]
mod runtime;
pub mod snapshot;
pub mod spring;

use std::{
  collections::{HashMap, HashSet},
  time::{Duration, Instant},
};

use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::{info, warn};
use uuid::Uuid;
use wm_common::{
  ParsedConfig, StageManagerConfig, StripSide, WindowState,
};
#[cfg(target_os = "windows")]
use wm_platform::stage_capture;
use wm_platform::Point;

use crate::{
  models::{Monitor, RootContainer},
  stage_manager::{
    groups::AppGroups,
    intent::StageIntent,
    snapshot::{build_snapshot, MinimizeOrder, StageSnapshot},
  },
  traits::{CommonGetters, WindowGetters},
};

/// Time after which a recorded stage-switch minimize that never happened
/// is forgotten.
const SWITCH_MINIMIZE_TIMEOUT: Duration = Duration::from_secs(10);

/// Width reserved by the stage manager strip on a monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StripReservation {
  /// Side of the monitor that the strip is docked to.
  pub side: StripSide,

  /// Reserved width in physical pixels.
  pub width: i32,
}

/// State of the stage manager.
///
/// Owns the window minimize order, the channel through which the strips
/// report user intents to the WM event loop, and (on Windows) the runtime
/// that drives one strip thread per monitor.
///
/// # Platform-specific
///
/// - **Windows**: Strips are rendered by the strip runtime on dedicated
///   threads.
/// - **macOS**: The stage manager is unsupported; reservations are never
///   applied and nothing is spawned.
pub struct StageManager {
  /// Most to least recently minimized windows.
  minimize_order: MinimizeOrder,

  /// Applications that share a card, held in memory until ungrouped,
  /// until an application is minimized on its own (see
  /// [`StageManager::window_minimized`]), or until an application has no
  /// window in the tree anymore.
  groups: AppGroups,

  /// Windows a stage switch is about to minimize, with the time they were
  /// recorded at. Their minimize keeps their applications in their
  /// groups.
  switch_minimized: HashMap<Uuid, Instant>,

  /// Sender kept alive by the stage manager so the receiver never
  /// closes; cloned into every strip thread.
  intent_tx: UnboundedSender<StageIntent>,

  /// Receiver of strip intents, handed out once to the WM event loop.
  intent_rx: Option<UnboundedReceiver<StageIntent>>,

  /// Strip threads of all monitors, when the stage manager is enabled.
  #[cfg(target_os = "windows")]
  runtime: Option<runtime::StageRuntime>,
}

impl Default for StageManager {
  fn default() -> Self {
    Self::new()
  }
}

impl StageManager {
  /// Creates the stage manager state with an empty minimize order and no
  /// app groups.
  pub fn new() -> Self {
    let (intent_tx, intent_rx) = mpsc::unbounded_channel();

    Self {
      minimize_order: MinimizeOrder::new(),
      groups: AppGroups::new(),
      switch_minimized: HashMap::new(),
      intent_tx,
      intent_rx: Some(intent_rx),
      #[cfg(target_os = "windows")]
      runtime: None,
    }
  }

  /// Records that a window became minimized, making it the most recently
  /// minimized window.
  pub fn record_minimized(&mut self, window_id: Uuid) {
    self.minimize_order.record(window_id);
  }

  /// Records the windows a stage switch is about to minimize
  /// (`SetMinimized` commands it planned for other applications' visible
  /// windows).
  ///
  /// A recorded window's minimize keeps its application in its group (see
  /// [`StageManager::window_minimized`]); recordings expire after
  /// [`SWITCH_MINIMIZE_TIMEOUT`] in [`StageManager::sync`].
  pub fn note_switch_minimized(&mut self, window_ids: &[Uuid]) {
    let now = Instant::now();

    for window_id in window_ids {
      self.switch_minimized.insert(*window_id, now);
    }
  }

  /// Handles a window that became minimized.
  ///
  /// A window recorded by [`StageManager::note_switch_minimized`] keeps
  /// its groups; its recording is consumed. Otherwise, when `detach` is
  /// true (another application of the window's group is shown with it,
  /// see `handle_window_minimized`), the window's application leaves its
  /// group — the whole application, not just the window — and a group
  /// left with fewer than two applications dissolves. Call right after
  /// [`StageManager::record_minimized`].
  pub fn window_minimized(
    &mut self,
    window_id: Uuid,
    app_key: &str,
    detach: bool,
  ) {
    if self.switch_minimized.remove(&window_id).is_some() {
      return;
    }

    if detach {
      self.groups.ungroup(&[app_key.to_string()]);
    }
  }

  /// Groups the applications of `a` and `b` into one card.
  ///
  /// Every existing group that contains any of the keys is merged into the
  /// new group as well. The group lives in memory until it is ungrouped,
  /// an application is minimized on its own, or one of its applications
  /// has no window in the tree anymore.
  pub fn group(&mut self, a: &[String], b: &[String]) {
    self.groups.group(a, b);
  }

  /// Ungroups the applications of a card: each key is removed from its
  /// group.
  pub fn ungroup(&mut self, keys: &[String]) {
    self.groups.ungroup(keys);
  }

  /// Group that contains `app_key`, sorted, or `None` when the
  /// application is not grouped.
  pub fn group_of(&self, app_key: &str) -> Option<&[String]> {
    self.groups.group_of(app_key)
  }

  /// Application groups, as used when building snapshots.
  ///
  /// Only for tests that build snapshots directly; the runtime is fed
  /// through [`StageManager::sync`].
  #[cfg(test)]
  pub fn groups(&self) -> &AppGroups {
    &self.groups
  }

  /// Minimize order of windows, as used when building snapshots.
  ///
  /// Only for tests that build snapshots directly; the runtime is fed
  /// through [`StageManager::sync`].
  #[cfg(test)]
  pub fn minimize_order(&self) -> &MinimizeOrder {
    &self.minimize_order
  }

  /// Moves the recorded time of every switch-minimized window id `age`
  /// into the past, so the expiry rule can be checked without waiting.
  #[cfg(test)]
  fn age_switch_minimized(&mut self, age: Duration) {
    let now = Instant::now();

    for recorded_at in self.switch_minimized.values_mut() {
      *recorded_at = now.checked_sub(age).unwrap_or(now);
    }
  }

  /// Hands out the receiver of the intents emitted by the strips.
  ///
  /// Returns `None` once the receiver was already handed out.
  pub fn take_intent_rx(
    &mut self,
  ) -> Option<UnboundedReceiver<StageIntent>> {
    self.intent_rx.take()
  }

  /// Reconciles the strip runtime with the user config.
  ///
  /// Call on startup and after every config reload. An unchanged stage
  /// manager config keeps the running strips; a changed one stops them
  /// and starts new ones on the next [`StageManager::sync`].
  ///
  /// # Platform-specific
  ///
  /// - **Windows**: Strips run when the stage manager is enabled and
  ///   window capture is supported (Windows 11 or newer).
  /// - **macOS**: A warning is logged when the stage manager is enabled.
  #[cfg_attr(not(target_os = "windows"), allow(clippy::unused_self))]
  pub fn apply_config(&mut self, config: &ParsedConfig) {
    #[cfg(target_os = "windows")]
    {
      let stage_manager = &config.stage_manager;

      if self
        .runtime
        .as_ref()
        .is_some_and(|runtime| runtime.config() == stage_manager)
      {
        return;
      }

      if let Some(runtime) = self.runtime.take() {
        info!("Stopping stage manager strips because the config changed.");
        runtime.shutdown();
      }

      if !stage_manager.enabled {
        return;
      }

      if !stage_capture::is_supported() {
        warn!(
          "The Stage Manager requires Windows 11 or newer; the strip is \
           disabled."
        );
        return;
      }

      info!("Starting stage manager strips.");
      self.runtime = Some(runtime::StageRuntime::new(
        stage_manager.clone(),
        self.intent_tx.clone(),
      ));
    }

    #[cfg(not(target_os = "windows"))]
    if config.stage_manager.enabled {
      warn!("The Stage Manager is only supported on Windows 11.");
    }
  }

  /// Prunes the minimize order of windows that are no longer minimized,
  /// prunes the app groups of applications without windows in the tree,
  /// and feeds the strips with a snapshot of the container tree while
  /// applying the strip reservations to the monitors.
  ///
  /// Call before any layout is computed (e.g. as the first statement of
  /// `platform_sync`) so the reservations affect the rects computed from
  /// the same tree state. Monitors with a visible strip reserve the strip
  /// width; all other monitors (hidden strip, failed strip, no strip at
  /// all) are unreserved so the layout gets the full working area.
  ///
  /// Returns whether any monitor's reserved working area changed, in
  /// which case every window has to be laid out again.
  pub fn sync(
    &mut self,
    root: &RootContainer,
    #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
    config: &StageManagerConfig,
  ) -> bool {
    let windows = || {
      root
        .descendants()
        .filter_map(|container| container.as_window_container().ok())
    };

    let minimized_window_ids: Vec<Uuid> = windows()
      .filter(|window| window.state() == WindowState::Minimized)
      .map(|window| window.id())
      .collect();

    self.minimize_order.prune(minimized_window_ids);

    // A switch minimize that never happened must not protect the window's
    // application from detaching forever.
    let now = Instant::now();
    self.switch_minimized.retain(|_, recorded_at| {
      now.saturating_duration_since(*recorded_at) < SWITCH_MINIMIZE_TIMEOUT
    });

    // An application is only kept in a group while it still has a window
    // in the tree.
    let live_apps: HashSet<String> = windows()
      .map(|window| window.native_properties().process_name)
      .collect();
    self.groups.prune(&live_apps);

    #[cfg(target_os = "windows")]
    {
      let order = &self.minimize_order;

      let Some(runtime) = &mut self.runtime else {
        return clear_reservations(root);
      };

      let snapshot = build_snapshot(root, order, &self.groups, config);
      runtime.update(&snapshot);

      apply_reservations(root, &snapshot, config, runtime)
    }

    #[cfg(not(target_os = "windows"))]
    clear_reservations(root)
  }

  /// Hides the strips while the WM is paused and shows them again on
  /// unpause.
  ///
  /// Strip reservations are left untouched.
  #[cfg_attr(
    not(target_os = "windows"),
    allow(unused_variables, clippy::unused_self)
  )]
  pub fn set_paused(&mut self, paused: bool) {
    #[cfg(target_os = "windows")]
    if let Some(runtime) = &mut self.runtime {
      runtime.set_paused(paused);
    }
  }

  /// Stops every strip thread and clears the reservations of all
  /// monitors.
  ///
  /// Call on WM exit before windows are restored, so that they are
  /// restored to their unreserved rects. Bounded by the runtime's
  /// shutdown budget; never blocks on a hung strip.
  #[cfg_attr(not(target_os = "windows"), allow(clippy::unused_self))]
  pub fn shutdown(&mut self, root: &RootContainer) {
    #[cfg(target_os = "windows")]
    if let Some(runtime) = self.runtime.take() {
      info!("Stopping stage manager strips.");
      runtime.shutdown();
    }

    clear_reservations(root);
  }

  /// Forwards a wheel event at the given screen position to the strips.
  ///
  /// Each strip applies the delta only when the position lies inside its
  /// own overlay window.
  #[cfg_attr(
    not(target_os = "windows"),
    allow(unused_variables, clippy::unused_self)
  )]
  pub fn forward_wheel(&mut self, position: &Point, delta: i32) {
    #[cfg(target_os = "windows")]
    if let Some(runtime) = &mut self.runtime {
      runtime.forward_wheel(position.x, position.y, delta);
    }
  }
}

/// Reserves the strip width on every monitor with a visible strip in the
/// snapshot, and clears the reservation of all other monitors. Monitors
/// whose strip failed are never reserved.
///
/// Returns whether any monitor's reserved working area changed.
#[cfg(target_os = "windows")]
fn apply_reservations(
  root: &RootContainer,
  snapshot: &StageSnapshot,
  config: &StageManagerConfig,
  runtime: &runtime::StageRuntime,
) -> bool {
  let mut changed = false;

  for monitor in root.monitors() {
    let device_name = monitor.native_properties().device_name;

    let reservation = (!runtime.has_failed(&device_name))
      .then(|| {
        snapshot
          .monitors
          .iter()
          .find(|strip| strip.device_name == device_name)
      })
      .flatten()
      .filter(|strip| strip.is_visible)
      .map(|strip| StripReservation {
        side: config.side,
        width: reserved_width(config, strip.scale_factor),
      });

    changed |= set_reservation(&monitor, reservation);
  }

  changed
}

/// Clears the strip reservation of every monitor.
///
/// Returns whether any monitor's reserved working area changed.
fn clear_reservations(root: &RootContainer) -> bool {
  let mut changed = false;

  for monitor in root.monitors() {
    changed |= set_reservation(&monitor, None);
  }

  changed
}

/// Sets the reservation of a monitor; returns whether its reserved
/// working area changed.
fn set_reservation(
  monitor: &Monitor,
  reservation: Option<StripReservation>,
) -> bool {
  let before = monitor.reserved_working_area();

  monitor.set_strip_reservation(reservation);

  before != monitor.reserved_working_area()
}

/// Visual constants of the stage manager strip, all in logical pixels and
/// degrees at the default `card_width` (`CARD_WIDTH`).
///
/// Every length is scaled by the design unit of the strip (see
/// [`design_unit`]) at usage sites, so the whole strip scales
/// proportionally with `card_width` and the monitor's scale factor.
mod visuals {
  /// Width of a card.
  pub const CARD_WIDTH: u32 = 176;

  /// Height of a card.
  pub const CARD_HEIGHT: u32 = 112;

  /// Height of a card relative to its width.
  // LINT: Card dimensions are small constants.
  #[allow(clippy::cast_precision_loss)]
  pub const CARD_ASPECT: f32 = CARD_HEIGHT as f32 / CARD_WIDTH as f32;

  /// 3D tilt of a card around its vertical axis, in degrees. The card
  /// rotates about its outer edge (the screen-edge side).
  pub const TILT_DEG: f32 = 32.0;

  /// Distance of the camera in the perspective projection.
  pub const PERSPECTIVE_DISTANCE: f32 = 640.0;

  /// Corner radius of a card.
  pub const CORNER_RADIUS: f32 = 8.0;

  /// Gap between the bounding boxes of adjacent cards in the strip.
  pub const CARD_PITCH: f32 = 36.0;

  /// Margin between the screen edge and the cards, and between the cards
  /// and tiled windows.
  pub const EDGE_MARGIN: f32 = 24.0;

  /// Tilt of a card while hovered, in degrees: hovering straightens the
  /// card upright.
  pub const HOVER_TILT_DEG: f32 = 0.0;

  /// Scale of a card while hovered.
  pub const HOVER_SCALE: f32 = 1.06;

  /// Movement of the cursor, in logical pixels, that turns a pressed card
  /// into a drag instead of a click.
  pub const DRAG_THRESHOLD: f32 = 8.0;

  /// Scale of a card while dragged (upright, like a hovered card).
  pub const DRAG_SCALE: f32 = 1.08;

  /// Width of the light-blue outline drawn around the stage while a
  /// dragged card's cursor is over it, in logical pixels at the default
  /// `card_width`.
  pub const STAGE_HIGHLIGHT_WIDTH: f32 = 2.0;

  /// Additional margin kept between the enlarged (hovered) card and
  /// tiled windows.
  pub const INNER_MARGIN: f32 = 24.0;

  /// Height of the label shown below a card.
  pub const LABEL_HEIGHT: f32 = 24.0;

  /// Font size of card labels.
  pub const LABEL_FONT_SIZE: f32 = 12.0;

  /// Size of a card's close button.
  pub const CLOSE_BUTTON_SIZE: f32 = 20.0;

  /// Inset of a card's close button from the card's corner.
  pub const CLOSE_BUTTON_INSET: f32 = 4.0;

  /// Opacity multiplier applied to edge-faded cards.
  pub const EDGE_FADE_OPACITY: f32 = 0.6;

  /// Scale a card starts at when it appears.
  pub const APPEAR_SCALE: f32 = 0.9;

  /// Size of a placeholder card's icon.
  pub const ICON_SIZE: f32 = 48.0;

  /// Size of the app icon shown at the bottom-left corner of every card.
  pub const APP_ICON_SIZE: f32 = 38.0;

  /// Fraction of the app icon's size that overhangs the card's left edge
  /// in left-docked strips.
  pub const APP_ICON_LEFT_OVERHANG: f32 = 0.22;

  /// Fraction of the app icon's size that hangs below the card's bottom
  /// edge.
  pub const APP_ICON_BOTTOM_OVERHANG: f32 = 0.30;

  /// Gap between the label text and the app icon's right edge.
  pub const APP_ICON_LABEL_GAP: f32 = 4.0;

  /// Fraction of an app icon's width that the next app icon of a group
  /// card overlaps it by, towards the stage.
  pub const APP_ICON_OVERLAP: f32 = 0.62;

  /// Maximum number of app icons drawn on a group card.
  pub const MAX_APP_ICONS: usize = 3;

  /// Vertical offset of each stacked layer behind the front layer,
  /// relative to the card height.
  pub const STACK_STEP_RATIO: f32 = 0.08;

  /// Horizontal offset of each stacked layer towards the stage (the
  /// screen edge the strip is docked to), in multiples of the stack step.
  pub const STACK_INWARD_FACTOR: f32 = 1.4;

  /// Size reduction of each stacked layer behind the front layer,
  /// relative to the card size.
  pub const STACK_SHRINK: f32 = 0.10;

  /// Maximum number of stacked layers drawn for a card.
  pub const MAX_CARD_LAYERS: usize = 3;

  /// Gaussian blur sigma of edge-faded cards.
  pub const BLUR_SIGMA: f32 = 6.0;

  /// Maximum number of cards shown in the strip when `max_cards` is
  /// unset in the user config.
  pub const DEFAULT_MAX_CARDS: u32 = 6;
}

/// Logical-to-physical scale of the strip.
///
/// The design unit is the monitor's scale factor multiplied by the
/// `card_width` ratio (`card_width / CARD_WIDTH`). Every length in
/// [`visuals`] is multiplied by it, so the whole strip scales
/// proportionally with `card_width` and the monitor's scale factor.
// LINT: Card widths are small values bounded by config validation.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn design_unit(
  config: &StageManagerConfig,
  scale_factor: f32,
) -> f32 {
  scale_factor * (config.card_width as f32 / visuals::CARD_WIDTH as f32)
}

/// Scales a logical pixel value by `unit` (a design unit, see
/// [`design_unit`]) and rounds to the nearest pixel.
// LINT: Rounded to the nearest pixel before truncating.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(crate) fn scaled(value: f32, unit: f32) -> i32 {
  (value * unit).round() as i32
}

/// Width reserved by the stage manager strip on a monitor, in physical
/// pixels.
///
/// The reserved width consists of the edge margin, the on-screen width of
/// a card in its hover state, and an inner margin, all scaled by the
/// design unit (`scale_factor * card_width / 176`) so that the reserved
/// width scales proportionally with `card_width` and the enlarged card
/// never touches tiled windows.
///
/// Returns 0 when the stage manager is disabled.
///
/// Worked example for the default config at scale factor 1.0:
///
/// 1. Hovered card width: 176 px * 1.06 = 186.56 px.
/// 2. The hovered card is upright (hover tilt 0°), so the perspective
///    projection leaves the width unchanged: 186.56 px.
/// 3. Reserved width: 24 (edge margin) + 186.56 + 24 (inner margin) =
///    234.56, rounded to the nearest pixel = 235 px.
///
/// At scale 2.0 (or `card_width: 352` at scale 1.0) the same arithmetic
/// scales by 2: 234.56 * 2 = 469.12 → 469 px.
// LINT: Rounded to the nearest pixel before truncating; card width is
// bounded by config validation.
#[allow(
  clippy::cast_precision_loss,
  clippy::cast_possible_truncation,
  clippy::cast_sign_loss
)]
pub fn reserved_width(
  config: &StageManagerConfig,
  scale_factor: f32,
) -> i32 {
  if !config.enabled {
    return 0;
  }

  let unit = design_unit(config, scale_factor);
  let card_width = config.card_width as f32 * scale_factor;
  let perspective_distance = visuals::PERSPECTIVE_DISTANCE * unit;

  let hovered_width = card_width * visuals::HOVER_SCALE;
  let half_width = hovered_width / 2.0;

  let tilt = visuals::HOVER_TILT_DEG.to_radians();
  let near_offset = half_width * tilt.sin();

  let near_factor =
    perspective_distance / (perspective_distance - near_offset);
  let far_factor =
    perspective_distance / (perspective_distance + near_offset);

  let projected_width = half_width * (near_factor + far_factor);

  let reserved = visuals::EDGE_MARGIN * unit
    + projected_width
    + visuals::INNER_MARGIN * unit;

  reserved.round() as i32
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use uuid::Uuid;
  use wm_common::{StageManagerConfig, WindowState};

  use crate::{
    commands::container::attach_container,
    models::{Monitor, NonTilingWindow, RootContainer, Workspace},
    stage_manager::{
      reserved_width,
      snapshot::{build_snapshot, CardSnapshot, CardWindowSnapshot},
      StageManager,
    },
    traits::{CommonGetters, WindowGetters},
  };

  /// Builds a key list from string literals.
  fn keys(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
  }

  /// Creates an enabled stage manager config with default visuals.
  fn enabled_config() -> StageManagerConfig {
    StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    }
  }

  /// Front-window titles of the cards of the first monitor's strip in a
  /// snapshot.
  fn card_titles(
    root: &RootContainer,
    state: &StageManager,
  ) -> Vec<String> {
    let snapshot = build_snapshot(
      root,
      state.minimize_order(),
      state.groups(),
      &enabled_config(),
    );

    snapshot.monitors[0]
      .cards
      .iter()
      .filter_map(|card| card.windows.first())
      .map(|window| window.title.clone())
      .collect()
  }

  #[test]
  fn reserved_width_is_zero_when_disabled() {
    let config = StageManagerConfig::default();

    assert_eq!(reserved_width(&config, 1.0), 0);
  }

  /// Worked example for the default config at scale factor 1.0; see the
  /// doc comment of `reserved_width` for the arithmetic.
  #[test]
  fn reserved_width_matches_worked_example_at_default_scale() {
    assert_eq!(reserved_width(&enabled_config(), 1.0), 235);
  }

  /// The projection ratio is invariant under scaling, so the reserved
  /// width doubles before rounding at scale factor 2.0: 2 * 234.56 =
  /// 469.12 → 469 px.
  #[test]
  fn reserved_width_scales_with_scale_factor() {
    assert_eq!(reserved_width(&enabled_config(), 2.0), 469);
  }

  /// A card width of 352 is twice the default 176, so at scale factor
  /// 1.0 the whole strip scales by 2 and the reserved width doubles
  /// before rounding: 2 * 234.56 = 469.12 → 469 px.
  #[test]
  fn reserved_width_scales_with_card_width() {
    let config = StageManagerConfig {
      enabled: true,
      card_width: 352,
      ..StageManagerConfig::default()
    };

    assert_eq!(reserved_width(&enabled_config(), 1.0) * 2, 470);
    assert_eq!(reserved_width(&config, 1.0), 469);
  }

  /// `sync` prunes windows that are no longer minimized from the minimize
  /// order, so a window that is minimized again without being recorded
  /// falls back to focus order behind recorded windows.
  #[test]
  fn sync_prunes_restored_windows_from_minimize_order() {
    let w1 = NonTilingWindow::mock()
      .title("w1".to_string())
      .process_name("app-w1".to_string())
      .state(WindowState::Minimized)
      .call();
    let w2 = NonTilingWindow::mock()
      .title("w2".to_string())
      .process_name("app-w2".to_string())
      .state(WindowState::Minimized)
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![w1.clone(), w2.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let config = enabled_config();
    let mut state = StageManager::new();

    // w2 was minimized most recently, so it comes first.
    state.record_minimized(w1.id());
    state.record_minimized(w2.id());
    state.sync(&root, &config);
    assert_eq!(card_titles(&root, &state), vec!["w2", "w1"]);

    // w2 is restored; `sync` prunes it from the minimize order.
    w2.set_state(WindowState::Tiling);
    state.sync(&root, &config);

    // w2 is minimized again without being recorded: being unrecorded, it
    // follows the still-recorded w1 in focus order.
    w2.set_state(WindowState::Minimized);
    assert_eq!(card_titles(&root, &state), vec!["w1", "w2"]);

    // Recording w2 again moves it back to the front.
    state.record_minimized(w2.id());
    assert_eq!(card_titles(&root, &state), vec!["w2", "w1"]);
  }

  /// A recorded minimize is reflected in the next snapshot's cards with
  /// the window's metadata.
  #[test]
  fn record_minimized_orders_cards_in_snapshot() {
    let w1 = NonTilingWindow::mock()
      .title("first".to_string())
      .process_name("app-first".to_string())
      .state(WindowState::Minimized)
      .call();
    let w2 = NonTilingWindow::mock()
      .title("second".to_string())
      .process_name("app-second".to_string())
      .state(WindowState::Minimized)
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![w1.clone(), w2.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let mut state = StageManager::new();
    state.record_minimized(w1.id());
    state.record_minimized(w2.id());
    state.sync(&root, &enabled_config());

    let snapshot = build_snapshot(
      &root,
      state.minimize_order(),
      state.groups(),
      &enabled_config(),
    );

    assert_eq!(
      snapshot.monitors[0].cards,
      vec![
        CardSnapshot {
          app_keys: vec!["app-second".to_string()],
          stage_app_keys: vec!["app-second".to_string()],
          windows: vec![CardWindowSnapshot {
            window_id: w2.id(),
            native_window_id: w2.native().id(),
            title: "second".to_string(),
            app_key: "app-second".to_string(),
          }],
        },
        CardSnapshot {
          app_keys: vec!["app-first".to_string()],
          stage_app_keys: vec!["app-first".to_string()],
          windows: vec![CardWindowSnapshot {
            window_id: w1.id(),
            native_window_id: w1.native().id(),
            title: "first".to_string(),
            app_key: "app-first".to_string(),
          }],
        },
      ]
    );
  }

  /// A recorded switch minimize does not detach an application from its
  /// group (see [`StageManager::window_minimized`]); the recording is
  /// consumed by the first minimize of that window, so a later minimize
  /// detaches the application.
  #[test]
  fn switch_minimize_keeps_the_group_and_is_consumed_once() {
    let mut state = StageManager::new();
    state.group(&keys(&["a"]), &keys(&["b"]));
    let minimized = Uuid::new_v4();
    state.note_switch_minimized(&[minimized]);

    state.window_minimized(minimized, "b", true);
    assert_eq!(
      state.groups().groups(),
      &[keys(&["a", "b"])],
      "a window minimized by a stage switch must not detach its app"
    );

    // The recording was consumed: the next minimize of the application
    // (even of the same window) detaches it.
    state.window_minimized(minimized, "b", true);
    assert_eq!(state.groups().groups(), &[] as &[Vec<String>]);
  }

  /// Minimizing a window of a grouped application that is shown together
  /// with another application of its group (`detach`) detaches the whole
  /// application from its group; a group left with fewer than two
  /// applications dissolves. Without another shown application, or for an
  /// ungrouped application, the groups stay unchanged.
  #[test]
  fn window_minimized_detaches_the_app_from_its_group() {
    let mut state = StageManager::new();
    state.group(&keys(&["a"]), &keys(&["b"]));
    state.group(&keys(&["c"]), &keys(&["d"]));

    state.window_minimized(Uuid::new_v4(), "a", true);
    assert_eq!(
      state.groups().groups(),
      &[keys(&["c", "d"])],
      "the whole application leaves its group"
    );

    state.window_minimized(Uuid::new_v4(), "c", false);
    assert_eq!(
      state.groups().groups(),
      &[keys(&["c", "d"])],
      "without another shown application the group is kept"
    );

    state.window_minimized(Uuid::new_v4(), "c", true);
    assert_eq!(
      state.groups().groups(),
      &[] as &[Vec<String>],
      "a group left with one application dissolves"
    );

    state.window_minimized(Uuid::new_v4(), "z", true);
    assert_eq!(state.groups().groups(), &[] as &[Vec<String>]);
  }

  /// A switch minimize recording expires after 10 s: the recorded
  /// window's minimize detaches its application again once the next
  /// `sync` has dropped the recording.
  #[test]
  fn switch_minimize_recordings_expire_after_ten_seconds() {
    let w1 = NonTilingWindow::mock()
      .title("w1".to_string())
      .process_name("app-w1".to_string())
      .state(WindowState::Minimized)
      .call();
    let w2 = NonTilingWindow::mock()
      .title("w2".to_string())
      .process_name("app-w2".to_string())
      .state(WindowState::Minimized)
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![w1.clone(), w2.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let config = enabled_config();
    let mut state = StageManager::new();
    state.group(&keys(&["app-w1"]), &keys(&["app-w2"]));

    // Nine seconds after the recording, the minimize still keeps the
    // group.
    let w1_id = w1.id();
    state.note_switch_minimized(&[w1_id]);
    state.age_switch_minimized(Duration::from_secs(9));
    state.sync(&root, &config);
    state.window_minimized(w1_id, "app-w1", true);
    assert_eq!(state.groups().groups(), &[keys(&["app-w1", "app-w2"])]);

    // Ten seconds after a recording, `sync` drops it.
    let w2_id = w2.id();
    state.note_switch_minimized(&[w2_id]);
    state.age_switch_minimized(Duration::from_secs(10));
    state.sync(&root, &config);
    state.window_minimized(w2_id, "app-w2", true);
    assert_eq!(state.groups().groups(), &[] as &[Vec<String>]);
  }

  /// `sync` drops an application from its group once it has no window in
  /// the tree anymore, and dissolves a group left with a single
  /// application. An application whose windows are all restored (but
  /// still exist) stays in its group.
  #[test]
  fn sync_prunes_groups_of_apps_without_windows() {
    let w1 = NonTilingWindow::mock()
      .title("w1".to_string())
      .process_name("app-w1".to_string())
      .state(WindowState::Minimized)
      .call();
    let w2 = NonTilingWindow::mock()
      .title("w2".to_string())
      .process_name("app-w2".to_string())
      .state(WindowState::Minimized)
      .call();
    let w3 = NonTilingWindow::mock()
      .title("w3".to_string())
      .process_name("app-w3".to_string())
      .state(WindowState::Minimized)
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .non_tiling_windows(vec![w1.clone(), w2.clone(), w3.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let config = enabled_config();
    let mut state = StageManager::new();
    state.group(&["app-w1".to_string()], &["app-w2".to_string()]);
    state.group(&["app-w2".to_string()], &["app-w3".to_string()]);
    state.sync(&root, &config);
    assert_eq!(
      state.groups().groups(),
      &[vec![
        "app-w1".to_string(),
        "app-w2".to_string(),
        "app-w3".to_string()
      ]]
    );

    // Restoring a window keeps its application in the group.
    w1.set_state(WindowState::Tiling);
    state.sync(&root, &config);
    assert_eq!(state.groups().groups().len(), 1);

    // A window that left the tree removes its application from the group.
    crate::commands::container::detach_container(w3.clone().into())
      .unwrap();
    state.sync(&root, &config);
    assert_eq!(
      state.groups().groups(),
      &[vec!["app-w1".to_string(), "app-w2".to_string()]]
    );

    // The last other application leaving dissolves the group.
    crate::commands::container::detach_container(w2.clone().into())
      .unwrap();
    state.sync(&root, &config);
    assert_eq!(state.groups().groups(), &[] as &[Vec<String>]);
  }
}
