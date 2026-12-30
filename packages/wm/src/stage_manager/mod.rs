pub mod card_order;
pub mod flight;
pub mod groups;
pub mod intent;
pub mod layout;
pub mod live_card;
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
use wm_platform::{Point, Rect};

use crate::{
  models::{Monitor, RootContainer, WindowContainer},
  stage_manager::{
    card_order::{CardKey, CardOrder},
    flight::{FlightKind, FlightRequest},
    groups::AppGroups,
    intent::{is_entering_window, StageIntent},
    snapshot::{build_snapshot, MinimizeOrder, StageSnapshot},
  },
  traits::{CommonGetters, WindowGetters},
};

/// Time after which a recorded stage-switch minimize that never happened
/// is forgotten.
const SWITCH_MINIMIZE_TIMEOUT: Duration = Duration::from_secs(10);

/// Time after marking an entering window at which the WM thread re-checks
/// whether the OS foreground moved to it without a foreground event (a
/// taskbar restore); see `intent::recheck_entering_windows`.
const ENTERING_RECHECK_DELAY: Duration = Duration::from_millis(150);

/// How long a held snapshot waits for the stage switch that releases it
/// when nothing releases it earlier (an entering window restored from a
/// card that never receives focus).
pub const SNAPSHOT_HOLD: Duration = Duration::from_millis(400);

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

  /// Slot order of the strip's cards (`card_order::CardOrder`):
  /// cards keep their slots; a stage switch swaps a card for the
  /// applications it minimizes, any other card is appended.
  card_order: CardOrder,

  /// Applications that share a card, held in memory until ungrouped,
  /// until an application is minimized on its own (see
  /// [`StageManager::window_minimized`]), or until an application has no
  /// window in the tree anymore.
  groups: AppGroups,

  /// Windows a stage switch is about to minimize, with the time they were
  /// recorded at. Their minimize keeps their applications in their
  /// groups.
  switch_minimized: HashMap<Uuid, Instant>,

  /// Windows that entered the stage and wait for a focus event to switch
  /// the stage to them.
  ///
  /// A mark is consumed by the focus event of its window
  /// ([`StageManager::take_entering`]) and dropped by
  /// [`StageManager::sync`] once the window is not a visible tiling or
  /// fullscreen window of a displayed workspace anymore (minimized,
  /// hidden, unmanaged or on another workspace).
  entering: HashSet<Uuid>,

  /// When to re-check the entering windows against the OS foreground
  /// (`intent::recheck_entering_windows`), `ENTERING_RECHECK_DELAY` after
  /// the latest mark.
  entering_recheck: Option<Instant>,

  /// While set and in the future, [`StageManager::sync`] keeps snapshots
  /// and flights into cards from the strips: a stage switch changes the
  /// cards (the card whose windows return to the stage leaves, the cards
  /// its minimizes create), and the strips show the result in one
  /// snapshot instead of the intermediate reshuffle. Released when the
  /// switch ends, at the latest at the deadline.
  snapshot_hold: Option<Instant>,

  /// Windows whose native restore is deferred until their flight from
  /// the card lands, mapped to the landing time (`flight::land_due`).
  in_flight: HashMap<Uuid, Instant>,

  /// Live cards: minimized windows that are natively restored and cloaked
  /// instead of natively minimized, so they keep rendering for their
  /// cards (`stage_manager::live_card`). Every other part of the WM
  /// treats them like any minimized window.
  live_cards: HashSet<Uuid>,

  /// Whether minimized windows become live cards: the stage manager is
  /// enabled and supported, and `stage_manager.live_cards` is set.
  live_cards_enabled: bool,

  /// Flights into a card waiting to be sent to the strip threads.
  ///
  /// They are forwarded at the end of [`StageManager::sync`], after the
  /// snapshot that creates the card, so a flight always finds its card.
  pending_flights: Vec<(String, FlightRequest)>,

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
      card_order: CardOrder::new(),
      groups: AppGroups::new(),
      switch_minimized: HashMap::new(),
      entering: HashSet::new(),
      entering_recheck: None,
      snapshot_hold: None,
      in_flight: HashMap::new(),
      live_cards: HashSet::new(),
      live_cards_enabled: false,
      pending_flights: Vec::new(),
      intent_tx,
      intent_rx: Some(intent_rx),
      #[cfg(target_os = "windows")]
      runtime: None,
    }
  }

  /// Whether strips are running, i.e. the stage manager is enabled and
  /// supported on this platform.
  #[cfg_attr(not(target_os = "windows"), allow(clippy::unused_self))]
  fn is_running(&self) -> bool {
    #[cfg(target_os = "windows")]
    {
      self.runtime.is_some()
    }

    #[cfg(not(target_os = "windows"))]
    false
  }

  /// Marks `window_id` as entering the stage: it just became visible on a
  /// displayed workspace and switches the stage to itself when it
  /// receives focus (`StageManager::take_entering`).
  ///
  /// Also schedules a re-check of the OS foreground
  /// (`ENTERING_RECHECK_DELAY` from now): the OS can activate the window
  /// without a foreground event reaching the WM.
  pub fn note_entering(&mut self, window_id: Uuid) {
    self.entering.insert(window_id);
    self.entering_recheck = Some(Instant::now() + ENTERING_RECHECK_DELAY);
  }

  /// IDs of the windows currently marked as entering.
  pub fn entering_windows(&self) -> impl Iterator<Item = Uuid> + '_ {
    self.entering.iter().copied()
  }

  /// Consumes the entering mark of `window_id`, returning whether it had
  /// one.
  pub fn take_entering(&mut self, window_id: Uuid) -> bool {
    self.entering.remove(&window_id)
  }

  /// Drops the entering marks of the given windows.
  pub fn drop_entering(&mut self, window_ids: &[Uuid]) {
    for window_id in window_ids {
      self.entering.remove(window_id);
    }
  }

  /// Deadline of the next foreground re-check of entering windows, or
  /// `None` while no window is marked.
  pub fn next_entering_recheck(&self) -> Option<Instant> {
    self.entering_recheck
  }

  /// Takes the pending re-check when it is due at `now`; a re-check that
  /// found nothing is rescheduled by the next mark.
  pub fn take_entering_recheck(&mut self, now: Instant) -> bool {
    match self.entering_recheck {
      Some(deadline) if deadline <= now => {
        self.entering_recheck = None;
        true
      }
      _ => false,
    }
  }

  /// Drops the pending re-check together with the last entering mark.
  pub(crate) fn drop_entering_recheck(&mut self) {
    if self.entering.is_empty() {
      self.entering_recheck = None;
    }
  }

  /// Reports a window's flight into its card: its frame `from_rect` (in
  /// screen pixels) is where the flight starts.
  ///
  /// The flight is sent to the monitor's strip after the next
  /// [`StageManager::sync`] forwarded the snapshot that creates the card.
  pub fn fly_to_card(
    &mut self,
    device_name: &str,
    window_id: Uuid,
    from_rect: Rect,
  ) {
    if !self.is_running() {
      return;
    }

    self.pending_flights.push((
      device_name.to_string(),
      FlightRequest {
        window_id,
        window_rect: from_rect,
        kind: FlightKind::IntoCard,
      },
    ));
  }

  /// Reports a window's flight out of its card: its picture lands on
  /// `to_rect` (in screen pixels).
  ///
  /// The flight is sent to the monitor's strip at once, before the next
  /// snapshot removes the card it starts from.
  pub fn fly_from_card(
    &mut self,
    #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
    device_name: &str,
    #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
    window_id: Uuid,
    #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
    to_rect: Rect,
  ) {
    if !self.is_running() {
      return;
    }

    #[cfg(target_os = "windows")]
    if let Some(runtime) = &self.runtime {
      runtime.flight(
        device_name,
        FlightRequest {
          window_id,
          window_rect: to_rect,
          kind: FlightKind::OutOfCard,
        },
      );
    }
  }

  /// Defers the native restore of `window_id` until its flight out of its
  /// card lands ([`flight::land_due`]), so the window appears at the end
  /// of the flight instead of when its WM state changes.
  pub fn defer_restore(&mut self, window_id: Uuid) {
    if !self.is_running() {
      return;
    }

    self
      .in_flight
      .insert(window_id, Instant::now() + flight::FLIGHT_DURATION);
  }

  /// Whether the native restore of `window_id` is deferred until its
  /// flight lands.
  pub fn is_in_flight(&self, window_id: Uuid) -> bool {
    self.in_flight.contains_key(&window_id)
  }

  /// Forgets the deferred restore of a window that stopped wanting to be
  /// visible (minimized again or unmanaged) before its flight landed.
  pub fn forget_flight(&mut self, window_id: Uuid) {
    self.in_flight.remove(&window_id);
  }

  /// Earliest landing time of a deferred restore, or `None` when no
  /// restore is in flight.
  pub fn next_landing(&self) -> Option<Instant> {
    self.in_flight.values().copied().min()
  }

  /// Removes and returns the windows whose deferred restore is due at
  /// `now`, earliest landing first.
  pub fn take_due_landings(&mut self, now: Instant) -> Vec<Uuid> {
    let mut due: Vec<(Uuid, Instant)> = self
      .in_flight
      .iter()
      .filter(|(_, landing)| **landing <= now)
      .map(|(window_id, landing)| (*window_id, *landing))
      .collect();

    due.sort_by_key(|(_, landing)| *landing);

    let due: Vec<Uuid> =
      due.into_iter().map(|(window_id, _)| window_id).collect();

    for window_id in &due {
      self.in_flight.remove(window_id);
    }

    due
  }

  /// Removes and returns every window whose deferred restore is still in
  /// flight, regardless of its landing time.
  pub fn take_all_in_flight(&mut self) -> Vec<Uuid> {
    self
      .in_flight
      .drain()
      .map(|(window_id, _)| window_id)
      .collect()
  }

  /// Whether minimized windows become live cards: set by
  /// [`StageManager::apply_config`] from `stage_manager.live_cards` while
  /// the strips are running.
  pub fn live_cards_enabled(&self) -> bool {
    self.live_cards_enabled
  }

  /// Enables or disables live cards; disabling drops every mark, so the
  /// caller converts the windows that were live cards first (see
  /// `live_card::minimize_live_cards`).
  pub(crate) fn enable_live_cards(&mut self, enabled: bool) {
    self.live_cards_enabled = enabled;

    if !enabled {
      self.live_cards.clear();
    }
  }

  /// Whether `window_id` is a live card: minimized in the WM, natively
  /// restored and cloaked.
  pub fn is_live_card(&self, window_id: Uuid) -> bool {
    self.live_cards.contains(&window_id)
  }

  /// IDs of the current live cards.
  pub fn live_cards(&self) -> impl Iterator<Item = Uuid> + '_ {
    self.live_cards.iter().copied()
  }

  /// Marks `window_id` as a live card, right after its window was cloaked
  /// and its WM state became `Minimized`.
  pub(crate) fn mark_live_card(&mut self, window_id: Uuid) {
    self.live_cards.insert(window_id);
  }

  /// Takes the live-card mark of `window_id`, returning whether it had
  /// one: the window is about to be visible again, and whatever uncloaks
  /// it is the caller's business (`stage_manager::live_card`).
  pub(crate) fn take_live_card(&mut self, window_id: Uuid) -> bool {
    self.live_cards.remove(&window_id)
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

  /// Application groups, for the tests of the grouping rules.
  #[cfg(test)]
  pub fn groups(&self) -> &AppGroups {
    &self.groups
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
  ///   window capture is supported (Windows 10 version 2004, build 19041,
  ///   or newer).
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
        // Entering marks, unsent flights and the cards' slots belong to
        // the stopped strips; deferred restores still land (see
        // `flight::land_due`).
        self.entering.clear();
        self.entering_recheck = None;
        self.pending_flights.clear();
        self.card_order = CardOrder::new();
        self.snapshot_hold = None;
      }

      if !stage_manager.enabled {
        self.enable_live_cards(false);
        return;
      }

      if !stage_capture::is_supported() {
        warn!(
          "The Stage Manager requires Windows 10 version 2004 (build \
           19041) or newer with Windows Graphics Capture; the strip is \
           disabled."
        );
        self.enable_live_cards(false);
        return;
      }

      info!("Starting stage manager strips.");

      // Consumer Windows 10 has no borderless capture: the strip only
      // captures cloaked live cards, so card previews require live cards.
      let borderless_supported = stage_capture::borderless_supported();

      if !stage_manager.live_cards && !borderless_supported {
        static FORCE_LIVE_CARDS_WARNED: std::sync::Once =
          std::sync::Once::new();

        FORCE_LIVE_CARDS_WARNED.call_once(|| {
          warn!(
            "stage_manager.live_cards is forced on: Windows 10 has no \
             borderless window capture, so previews require live cards."
          );
        });
      }

      self.enable_live_cards(effective_live_cards(
        stage_manager.live_cards,
        borderless_supported,
      ));
      self.runtime = Some(runtime::StageRuntime::new(
        stage_manager.clone(),
        self.intent_tx.clone(),
      ));
    }

    #[cfg(not(target_os = "windows"))]
    {
      self.enable_live_cards(false);

      if config.stage_manager.enabled {
        warn!(
          "The Stage Manager is only supported on Windows 10 version 2004 \
           or newer."
        );
      }
    }
  }

  /// Prunes the minimize order of windows that are no longer minimized,
  /// prunes the app groups of applications without windows in the tree,
  /// drops entering marks of windows that are not visible tiling or
  /// fullscreen windows of a displayed workspace anymore, and feeds the
  /// strips with a snapshot of the container tree while applying the strip
  /// reservations to the monitors. Flights into cards reported since the
  /// last sync are forwarded after the snapshot that creates their cards.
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

    let minimized_window_ids: HashSet<Uuid> = windows()
      .filter(|window| window.state() == WindowState::Minimized)
      .map(|window| window.id())
      .collect();

    self
      .minimize_order
      .prune(minimized_window_ids.iter().copied());

    // A live card is minimized by definition: a window that is visible
    // again (or gone) is no longer one. The restore paths uncloak the
    // window itself; this only keeps the bookkeeping honest.
    self
      .live_cards
      .retain(|window_id| minimized_window_ids.contains(window_id));

    // An entering window's mark survives only while the window is still a
    // visible tiling or fullscreen window of a displayed workspace; the
    // stage manager being disabled or paused drops every mark.
    if config.enabled {
      let entering: HashSet<Uuid> = windows()
        .filter(is_entering_window)
        .map(|window| window.id())
        .collect();

      self
        .entering
        .retain(|window_id| entering.contains(window_id));
      self.drop_entering_recheck();
    } else {
      self.entering.clear();
      self.entering_recheck = None;
    }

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
      let snapshot = self.snapshot_of(root, config);

      // While a stage switch is held, the strips keep showing the state
      // before it and receive the result — the final cards and the
      // flights into them — in one snapshot when the hold releases.
      let held = self
        .snapshot_hold
        .is_some_and(|deadline| Instant::now() < deadline);
      if !held {
        self.snapshot_hold = None;
      }

      let Some(runtime) = &mut self.runtime else {
        self.pending_flights.clear();
        return clear_reservations(root);
      };

      if !held {
        runtime.update(&snapshot);

        for (device_name, request) in self.pending_flights.drain(..) {
          runtime.flight(&device_name, request);
        }
      }

      apply_reservations(root, &snapshot, config, runtime)
    }

    #[cfg(not(target_os = "windows"))]
    {
      self.pending_flights.clear();
      clear_reservations(root)
    }
  }

  /// Builds the snapshot of all strips from `root`, bringing the card
  /// slots up to date ([`CardOrder::arrange`]).
  pub fn snapshot_of(
    &mut self,
    root: &RootContainer,
    config: &StageManagerConfig,
  ) -> StageSnapshot {
    build_snapshot(
      root,
      &self.minimize_order,
      &mut self.card_order,
      &self.groups,
      &self.live_cards,
      config,
    )
  }

  /// Key of the card an application's windows form: the sorted
  /// applications of its group, or the application alone
  /// (`snapshot::CardSnapshot::stage_app_keys`).
  #[must_use]
  pub fn card_key_of(&self, app_key: &str) -> CardKey {
    self
      .groups
      .group_of(app_key)
      .map_or_else(|| vec![app_key.to_string()], <[String]>::to_vec)
  }

  /// The strip (monitor device name) a window's card is shown on:
  /// `None` for a window without a monitor.
  #[must_use]
  pub fn strip_of(window: &WindowContainer) -> Option<String> {
    window
      .monitor()
      .map(|monitor| monitor.native_properties().device_name)
  }

  /// Records that the card of `key` on `strip` returns to the stage: the
  /// cards the stage switch that follows creates take its slot
  /// ([`StageManager::expect_card_swap`]).
  pub fn vacate_card_slot(&mut self, strip: &str, key: &CardKey) {
    self.card_order.vacate(strip, key, Instant::now());
  }

  /// [`StageManager::vacate_card_slot`] for the card of `window`'s
  /// application on `window`'s strip.
  pub fn vacate_window_card(&mut self, window: &WindowContainer) {
    let Some(strip) = Self::strip_of(window) else {
      return;
    };

    let key = self.card_key_of(&window.native_properties().process_name);
    self.vacate_card_slot(&strip, &key);
  }

  /// The cards a stage switch is about to create (one per application of
  /// `windows` that has no card yet) take the slot the switch vacated on
  /// the windows' strip ([`StageManager::vacate_card_slot`]); without one
  /// they are appended.
  pub fn expect_card_swap(&mut self, windows: &[WindowContainer]) {
    let Some(strip) = windows.first().and_then(Self::strip_of) else {
      return;
    };

    let keys: Vec<CardKey> = windows
      .iter()
      .map(|window| {
        self.card_key_of(&window.native_properties().process_name)
      })
      .collect();

    self.expect_card_keys(&strip, keys);
  }

  /// [`StageManager::expect_card_swap`] for cards known by their keys on
  /// `strip`; cards that already have a slot are left out.
  pub fn expect_card_keys(&mut self, strip: &str, keys: Vec<CardKey>) {
    let mut expected: Vec<CardKey> = Vec::new();

    for key in keys {
      if !self.card_order.contains(strip, &key) && !expected.contains(&key)
      {
        expected.push(key);
      }
    }

    self.card_order.expect(strip, expected, Instant::now());
  }

  /// Holds the snapshots and the flights into cards from the strips
  /// until [`StageManager::release_snapshots`] or [`SNAPSHOT_HOLD`]: a
  /// stage switch then shows its result in one snapshot instead of the
  /// intermediate reshuffle.
  pub fn hold_snapshots(&mut self) {
    self.snapshot_hold = Some(Instant::now() + SNAPSHOT_HOLD);
  }

  /// Lets the strips see the snapshot again: the next
  /// [`StageManager::sync`] forwards it with the flights held back, and
  /// the WM loop runs one when no switch does (`next_snapshot_release`
  /// becomes due at once).
  pub fn release_snapshots(&mut self) {
    self.snapshot_hold = Some(Instant::now());
  }

  /// When the snapshot hold ends if nothing releases it earlier.
  #[must_use]
  pub fn next_snapshot_release(&self) -> Option<Instant> {
    self.snapshot_hold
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

  /// Blank margin below a card's slot box that still belongs to the
  /// card's hit rect, in logical pixels: the first `HIT_MARGIN` pixels of
  /// the gap after a slot box select the card above them when clicked.
  pub const HIT_MARGIN: f32 = 24.0;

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

/// Whether live cards are enabled for a stage manager config: the config
/// value, except on systems without borderless capture, where the strip
/// only captures cloaked live cards and card previews require them.
fn effective_live_cards(
  config_live_cards: bool,
  borderless_supported: bool,
) -> bool {
  config_live_cards || !borderless_supported
}

#[cfg(test)]
mod tests {
  use std::{
    collections::HashSet,
    time::{Duration, Instant},
  };

  use uuid::Uuid;
  use wm_common::{StageManagerConfig, WindowState};

  use crate::{
    commands::container::attach_container,
    models::{
      Monitor, NonTilingWindow, RootContainer, TilingWindow, Workspace,
    },
    stage_manager::{
      effective_live_cards, reserved_width,
      snapshot::{CardSnapshot, CardWindowSnapshot},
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

  /// Application keys of the front windows of the cards of the first
  /// monitor's strip in a snapshot.
  fn card_front_apps(
    root: &RootContainer,
    state: &mut StageManager,
  ) -> Vec<String> {
    let snapshot = state.snapshot_of(root, &enabled_config());

    snapshot.monitors[0]
      .cards
      .iter()
      .filter_map(|card| card.windows.first())
      .map(|window| window.app_key.clone())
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

  /// `sync` keeps the cards in their slots: the order of the cards
  /// follows the order they were created in, not the minimize order, so a
  /// window restored and minimized again is a new card at the end, and
  /// recording a minimize moves no card.
  #[test]
  fn sync_keeps_the_cards_in_their_slots() {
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

    // w1 was minimized first, so its card comes first whatever the
    // minimize order says.
    state.record_minimized(w1.id());
    state.record_minimized(w2.id());
    state.sync(&root, &config);
    assert_eq!(
      card_front_apps(&root, &mut state),
      vec!["app-w1", "app-w2"]
    );

    // w2 is restored and minimized again: its card is new and appended.
    w2.set_state(WindowState::Tiling);
    state.sync(&root, &config);
    assert_eq!(card_front_apps(&root, &mut state), vec!["app-w1"]);

    w2.set_state(WindowState::Minimized);
    assert_eq!(
      card_front_apps(&root, &mut state),
      vec!["app-w1", "app-w2"]
    );

    // Recording w2's minimize again moves no card.
    state.record_minimized(w2.id());
    assert_eq!(
      card_front_apps(&root, &mut state),
      vec!["app-w1", "app-w2"]
    );
  }

  /// A recorded minimize is reflected in the next snapshot's cards with
  /// the window's metadata; the cards follow the order they were created
  /// in.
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

    // The cards follow the order they were created in: w1's first.
    let snapshot = state.snapshot_of(&root, &enabled_config());

    assert_eq!(
      snapshot.monitors[0].cards,
      vec![
        CardSnapshot {
          app_keys: vec!["app-first".to_string()],
          stage_app_keys: vec!["app-first".to_string()],
          windows: vec![CardWindowSnapshot {
            window_id: w1.id(),
            native_window_id: w1.native().id(),
            app_key: "app-first".to_string(),
          }],
        },
        CardSnapshot {
          app_keys: vec!["app-second".to_string()],
          stage_app_keys: vec!["app-second".to_string()],
          windows: vec![CardWindowSnapshot {
            window_id: w2.id(),
            native_window_id: w2.native().id(),
            app_key: "app-second".to_string(),
          }],
        },
      ]
    );
  }

  /// Marking an entering window schedules a re-check of the OS foreground
  /// shortly after: a taskbar restore activates the window without a
  /// foreground event reaching the WM, so the mark would otherwise wait
  /// forever. The re-check is due `ENTERING_RECHECK_DELAY` after the last
  /// mark, is taken once, and is dropped with the last mark.
  #[test]
  fn entering_mark_schedules_a_foreground_recheck() {
    let mut state = StageManager::new();
    let id = Uuid::new_v4();
    assert!(state.next_entering_recheck().is_none());

    state.note_entering(id);

    let deadline = state.next_entering_recheck().unwrap();
    let just_before =
      deadline.checked_sub(Duration::from_millis(1)).unwrap();
    assert!(!state.take_entering_recheck(just_before));
    assert!(state.take_entering_recheck(deadline));
    assert!(state.next_entering_recheck().is_none());
    assert!(
      state.entering.contains(&id),
      "the mark itself stays until it is consumed"
    );

    // Dropping the last mark drops the pending re-check with it.
    state.note_entering(id);
    assert!(state.next_entering_recheck().is_some());
    assert!(state.take_entering(id));
    state.drop_entering_recheck();
    assert!(state.next_entering_recheck().is_none());
  }

  /// A window's entering mark is consumed by the first
  /// `take_entering`; `sync` drops the marks of windows that are not
  /// visible tiling or fullscreen windows of a displayed workspace
  /// anymore (floating, minimized, on a stowed workspace or gone), and a
  /// disabled config drops every mark.
  #[test]
  fn entering_marks_are_consumed_once_and_dropped_by_sync() {
    let tiling = TilingWindow::mock()
      .title("tiling".to_string())
      .process_name("app-tiling".to_string())
      .call();
    let floating = NonTilingWindow::mock()
      .title("floating".to_string())
      .process_name("app-floating".to_string())
      .call();
    let minimized = TilingWindow::mock()
      .title("minimized".to_string())
      .process_name("app-minimized".to_string())
      .call();
    minimized.set_state(WindowState::Minimized);
    let stowed = TilingWindow::mock()
      .title("stowed".to_string())
      .process_name("app-stowed".to_string())
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![
        tiling.clone().into(),
        minimized.clone().into(),
      ])
      .non_tiling_windows(vec![floating.clone()])
      .call();
    let hidden = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![stowed.clone().into()])
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![displayed, hidden]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let config = enabled_config();
    let mut state = StageManager::new();

    let tiling_id = tiling.id();
    state.note_entering(tiling_id);
    state.note_entering(floating.id());
    state.note_entering(minimized.id());
    state.note_entering(stowed.id());
    state.sync(&root, &config);

    assert!(
      state.take_entering(tiling_id),
      "a tiling window of the displayed workspace keeps its mark"
    );
    assert!(
      !state.take_entering(tiling_id),
      "the mark is consumed by the first focus event"
    );
    assert!(
      !state.take_entering(floating.id()),
      "a floating window loses its mark"
    );
    assert!(
      !state.take_entering(minimized.id()),
      "a minimized window loses its mark"
    );
    assert!(
      !state.take_entering(stowed.id()),
      "a window of a hidden workspace loses its mark"
    );

    // A window minimized after its mark was set loses it on the next sync.
    state.note_entering(tiling_id);
    tiling.set_state(WindowState::Minimized);
    state.sync(&root, &config);
    assert!(!state.take_entering(tiling_id));

    // A window that left the tree loses its mark.
    let other = TilingWindow::mock()
      .title("other".to_string())
      .process_name("app-other".to_string())
      .call();
    let other_id = other.id();
    let displayed = root
      .monitors()
      .pop()
      .unwrap()
      .displayed_workspace()
      .unwrap();
    attach_container(
      &other.clone().into(),
      &displayed.clone().into(),
      None,
    )
    .unwrap();
    state.note_entering(other_id);
    crate::commands::container::detach_container(other.clone().into())
      .unwrap();
    state.sync(&root, &config);
    assert!(!state.take_entering(other_id));

    // A disabled stage manager drops every mark.
    attach_container(&other.clone().into(), &displayed.into(), None)
      .unwrap();
    state.note_entering(other_id);
    state.sync(&root, &StageManagerConfig::default());
    assert!(!state.take_entering(other_id));

    // `drop_entering` drops the marks of the given windows.
    state.note_entering(other_id);
    state.drop_entering(&[other_id]);
    assert!(!state.take_entering(other_id));
  }

  /// `take_due_landings` returns only the deferred restores whose landing
  /// time has come, earliest first by time, and removes them;
  /// `forget_flight` cancels one.
  #[test]
  fn deferred_restores_land_when_due() {
    let mut state = StageManager::new();
    let now = Instant::now();
    let (first, second, third) =
      (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    state.in_flight.insert(first, now);
    state
      .in_flight
      .insert(second, now + Duration::from_millis(50));
    state
      .in_flight
      .insert(third, now + Duration::from_millis(100));

    assert_eq!(state.next_landing(), Some(now));
    assert!(state.is_in_flight(second));
    assert_eq!(
      state.take_due_landings(now + Duration::from_millis(60)),
      vec![first, second]
    );
    assert!(!state.is_in_flight(first));
    assert!(state.is_in_flight(third));
    assert_eq!(
      state.next_landing(),
      Some(now + Duration::from_millis(100))
    );

    state.forget_flight(third);
    assert_eq!(state.next_landing(), None);
    assert_eq!(
      state.take_due_landings(now + Duration::from_secs(1)),
      Vec::<Uuid>::new()
    );
  }

  /// Without borderless capture (consumer Windows 10) live cards are
  /// forced on, because the strip only captures cloaked live cards and
  /// card previews require them; with borderless capture the config
  /// decides.
  #[test]
  fn live_cards_are_forced_on_without_borderless_capture() {
    assert!(effective_live_cards(false, false));
    assert!(effective_live_cards(true, false));
    assert!(!effective_live_cards(false, true));
    assert!(effective_live_cards(true, true));
  }

  /// A live card is tracked by the stage manager: the minimize that
  /// cloaked its window marks it, `is_live_card` reports it, `sync` prunes
  /// the marks of windows that are no longer minimized (restored, or gone
  /// from the tree), `take_live_card` hands a mark to the restore path
  /// once, and disabling live cards drops every mark.
  #[test]
  fn live_cards_are_tracked_pruned_and_cleared_when_disabled() {
    let w1 = NonTilingWindow::mock()
      .title("w1".to_string())
      .process_name("app-w1".to_string())
      .state(WindowState::Minimized)
      .call();
    let w2 = TilingWindow::mock()
      .title("w2".to_string())
      .process_name("app-w2".to_string())
      .call();
    w2.set_state(WindowState::Minimized);

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![w2.clone().into()])
      .non_tiling_windows(vec![w1.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![displayed]).call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    let config = enabled_config();
    let mut state = StageManager::new();
    assert!(
      !state.live_cards_enabled(),
      "live cards are off until the config enabled them"
    );

    state.enable_live_cards(true);
    assert!(state.live_cards_enabled());
    assert!(!state.is_live_card(w1.id()));

    state.mark_live_card(w1.id());
    state.mark_live_card(w2.id());
    state.sync(&root, &config);
    assert!(state.is_live_card(w1.id()));
    assert!(state.is_live_card(w2.id()));
    assert_eq!(
      state.live_cards().collect::<HashSet<_>>(),
      HashSet::from([w1.id(), w2.id()])
    );

    // A restored window is no longer a card: `sync` prunes its mark.
    w2.set_state(WindowState::Tiling);
    state.sync(&root, &config);
    assert!(!state.is_live_card(w2.id()));
    assert!(state.is_live_card(w1.id()));

    // The restore path takes the mark once.
    assert!(state.take_live_card(w1.id()));
    assert!(!state.take_live_card(w1.id()));

    // A window that left the tree is pruned as well.
    state.mark_live_card(w1.id());
    crate::commands::container::detach_container(w1.clone().into())
      .unwrap();
    state.sync(&root, &config);
    assert_eq!(state.live_cards().count(), 0);

    // Disabling live cards drops every mark.
    state.mark_live_card(Uuid::new_v4());
    state.enable_live_cards(false);
    assert!(!state.live_cards_enabled());
    assert_eq!(state.live_cards().count(), 0);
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
