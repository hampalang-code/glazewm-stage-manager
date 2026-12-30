//! The slot order of the strips' cards.
//!
//! A card keeps its slot: the order of the cards is kept here instead of
//! being derived from the windows' minimize times, and changes only in
//! three ways.
//!
//! - **Swap.** A stage switch that exchanges a card with the stage — the
//!   card's windows come back to the stage and the stage's other
//!   applications are minimized — puts the cards it creates into the slot
//!   the card vacated: the first one into the slot, the others right after
//!   it, and the following cards move down. A group card that splits
//!   (ungrouped, or an application minimized on its own) hands its slot to
//!   the cards it splits into the same way.
//! - **Append.** Any other new card (a manual minimize, a stage switch
//!   that minimizes without a card leaving) is appended at the end.
//! - **Compact.** A card that leaves without a successor (restored from
//!   the taskbar, closed) is removed and the following cards move up.
//!
//! The minimize order still decides the layers inside a card and the
//! order in which several new cards are appended or inserted: the oldest
//! minimize first, i.e. the order the switch created them in.
//!
//! Cards are keyed by their stage applications
//! (`CardSnapshot::stage_app_keys`), so a group card keeps its slot when
//! the set of its applications with minimized windows changes. Every
//! strip (monitor) has its own order. The order lives in memory only:
//! after a restart every card is new again and the cards are appended in
//! the tree's focus order.
use std::{
  collections::HashMap,
  time::{Duration, Instant},
};

use tracing::debug;

use super::snapshot::{CardSnapshot, MinimizeOrder};

/// A card's identity across snapshots: its sorted stage applications
/// (`CardSnapshot::stage_app_keys`).
pub type CardKey = Vec<String>;

/// How long a vacated slot waits for the cards the stage switch creates;
/// a switch that minimizes natively delivers its cards through OS events
/// a few tens of milliseconds later.
pub const CARD_SWAP_TIMEOUT: Duration = Duration::from_secs(2);

/// The slot order of every strip's cards, by monitor, and the slot a
/// stage switch vacated for the cards it creates.
#[derive(Debug, Default)]
pub struct CardOrder {
  /// One order per strip, keyed by the monitor's device name.
  strips: HashMap<String, StripOrder>,
}

/// The cards of one strip in slot order, and the slot a stage switch
/// vacated for the cards it creates.
#[derive(Debug, Default)]
struct StripOrder {
  /// Cards in slot order.
  slots: Vec<CardKey>,

  /// The slot a stage switch vacated for the cards it creates.
  swap: Option<CardSwap>,
}

/// A vacated slot waiting for the cards of a stage switch.
#[derive(Debug)]
struct CardSwap {
  /// Slot the card had; the next card of the switch is inserted here.
  index: usize,

  /// Cards the switch creates, in the order it minimizes them; the swap
  /// ends once each of them has a slot.
  expected: Vec<CardKey>,

  /// When the slot stops waiting.
  deadline: Instant,
}

impl CardOrder {
  /// Creates an empty card order.
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Whether the card `key` has a slot on `strip`.
  #[must_use]
  pub fn contains(&self, strip: &str, key: &CardKey) -> bool {
    self
      .strips
      .get(strip)
      .is_some_and(|order| order.slots.contains(key))
  }

  /// Records that the card `leaving` of `strip` returns to the stage:
  /// the cards the stage switch that follows creates take its slot
  /// ([`CardOrder::expect`]). A card without a slot hands nothing on; a
  /// swap still pending is replaced.
  pub fn vacate(&mut self, strip: &str, leaving: &CardKey, now: Instant) {
    let order = self.strips.entry(strip.to_string()).or_default();

    order.swap =
      order
        .slots
        .iter()
        .position(|key| key == leaving)
        .map(|index| CardSwap {
          index,
          expected: Vec::new(),
          deadline: now + CARD_SWAP_TIMEOUT,
        });

    if order.swap.is_none() {
      debug!("No slot to hand on for the card {leaving:?} on {strip}");
    }
  }

  /// The cards a stage switch on `strip` is about to create (`expected`,
  /// in the order the switch minimizes them) take the vacated slot;
  /// without a vacated slot, an expired one or no card to create, nothing
  /// is swapped and the new cards are appended.
  pub fn expect(
    &mut self,
    strip: &str,
    expected: Vec<CardKey>,
    now: Instant,
  ) {
    let Some(order) = self.strips.get_mut(strip) else {
      return;
    };

    if order.swap.as_ref().is_some_and(|swap| now >= swap.deadline) {
      order.swap = None;
    }

    let Some(swap) = &mut order.swap else {
      return;
    };

    if expected.is_empty() {
      order.swap = None;
      return;
    }

    swap.expected = expected;
  }

  /// Orders the `cards` of `strip` — as grouped, most recently minimized
  /// window first — into slot order and brings the slots up to date:
  /// cards that left give their slot up, new cards take the vacated slot
  /// when the switch expects them and are appended otherwise, oldest
  /// minimize first.
  pub fn arrange(
    &mut self,
    strip: &str,
    cards: &mut Vec<CardSnapshot>,
    order: &MinimizeOrder,
    now: Instant,
  ) {
    let order_of = self.strips.entry(strip.to_string()).or_default();

    if order_of
      .swap
      .as_ref()
      .is_some_and(|swap| now >= swap.deadline)
    {
      order_of.swap = None;
    }

    let before = order_of.slots.clone();

    order_of
      .slots
      .retain(|key| cards.iter().any(|card| &card.stage_app_keys == key));

    let mut new: Vec<CardKey> = cards
      .iter()
      .filter(|card| !order_of.slots.contains(&card.stage_app_keys))
      .map(|card| card.stage_app_keys.clone())
      .collect();

    // Oldest minimize first: the order the cards were created in (a card
    // is created with its oldest window). Windows never recorded were
    // minimized before any recording (e.g. at WM start), so they are the
    // oldest; among them the focus order stands.
    new.sort_by_key(|key| {
      let position = cards
        .iter()
        .find(|card| &card.stage_app_keys == key)
        .into_iter()
        .flat_map(|card| card.windows.iter())
        .filter_map(|window| order.position_of(window.window_id))
        .max()
        .unwrap_or(usize::MAX);
      (position != usize::MAX, usize::MAX - position)
    });

    for key in new {
      let takes_slot = order_of
        .swap
        .as_ref()
        .is_some_and(|swap| swap.expected.contains(&key));

      if takes_slot {
        let swap = order_of.swap.as_mut().expect("checked above");
        let index = swap.index.min(order_of.slots.len());
        order_of.slots.insert(index, key.clone());
        swap.index = index + 1;
      } else {
        order_of.slots.push(key);
      }
    }

    // The swap ends once every expected card has its slot.
    if order_of.swap.as_ref().is_some_and(|swap| {
      !swap.expected.is_empty()
        && swap.expected.iter().all(|key| order_of.slots.contains(key))
    }) {
      order_of.swap = None;
    }

    // Cards in slot order; a card without a slot (none at this point)
    // keeps its place at the end.
    let mut ordered = Vec::with_capacity(cards.len());
    for key in &order_of.slots {
      if let Some(index) =
        cards.iter().position(|card| &card.stage_app_keys == key)
      {
        ordered.push(cards.remove(index));
      }
    }
    ordered.append(cards);
    *cards = ordered;

    if order_of.slots != before {
      debug!("Card slots of {strip}: {:?}", order_of.slots);
    }
  }
}

#[cfg(test)]
mod tests {
  use std::{
    collections::HashSet,
    time::{Duration, Instant},
  };

  use wm_common::{StageManagerConfig, WindowState};

  use super::{CardKey, CardOrder, CARD_SWAP_TIMEOUT};
  use crate::{
    commands::container::attach_container,
    models::{Monitor, RootContainer, TilingWindow, Workspace},
    stage_manager::{groups::AppGroups, snapshot::build_snapshot},
    traits::{CommonGetters, WindowGetters},
  };

  /// The tree's monitor.
  const STRIP: &str = "DISPLAY1";

  /// A displayed workspace with one tiling window per application
  /// (`w-<app>`); minimizing one puts its application's card in the strip.
  struct Tree {
    root: RootContainer,
    order: crate::stage_manager::snapshot::MinimizeOrder,
    card_order: CardOrder,
    groups: AppGroups,
    windows: Vec<TilingWindow>,
  }

  fn tree(apps: &[&str]) -> Tree {
    let windows: Vec<TilingWindow> = apps
      .iter()
      .map(|app| {
        TilingWindow::mock()
          .title(format!("w-{app}"))
          .process_name(app.to_string())
          .call()
      })
      .collect();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(windows.iter().cloned().map(Into::into).collect())
      .call();
    let monitor = Monitor::mock()
      .device_name(STRIP.to_string())
      .workspaces(vec![displayed])
      .call();
    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    Tree {
      root,
      order: crate::stage_manager::snapshot::MinimizeOrder::new(),
      card_order: CardOrder::new(),
      groups: AppGroups::new(),
      windows,
    }
  }

  fn key(app: &str) -> CardKey {
    vec![app.to_string()]
  }

  fn window_of(tree: &Tree, app: &str) -> TilingWindow {
    tree
      .windows
      .iter()
      .find(|window| window.native_properties().process_name == app)
      .cloned()
      .expect("window")
  }

  /// Minimizes the window of `app` like a WM-initiated minimize does:
  /// the state changes and the minimize is the most recent one.
  fn minimize(tree: &mut Tree, app: &str) {
    let window = window_of(tree, app);
    window.set_state(WindowState::Minimized);
    tree.order.record(window.id());
  }

  fn restore(tree: &mut Tree, app: &str) {
    window_of(tree, app).set_state(WindowState::Tiling);
  }

  /// The cards' stage applications in slot order (`a+b` for a group
  /// card).
  fn apps(tree: &mut Tree) -> Vec<String> {
    let snapshot = build_snapshot(
      &tree.root,
      &tree.order,
      &mut tree.card_order,
      &tree.groups,
      &HashSet::new(),
      &StageManagerConfig {
        enabled: true,
        ..StageManagerConfig::default()
      },
    );

    snapshot.monitors[0]
      .cards
      .iter()
      .map(|card| card.stage_app_keys.join("+"))
      .collect()
  }

  /// New cards are appended at the end in the order they were created,
  /// whatever the minimize order says; a card that leaves compacts.
  #[test]
  fn new_cards_are_appended_and_leaving_cards_compact() {
    let mut tree = tree(&["a", "b", "c"]);

    minimize(&mut tree, "c");
    assert_eq!(apps(&mut tree), vec!["c"]);

    minimize(&mut tree, "a");
    assert_eq!(
      apps(&mut tree),
      vec!["c", "a"],
      "appended, not most recent first"
    );

    minimize(&mut tree, "b");
    assert_eq!(apps(&mut tree), vec!["c", "a", "b"]);

    restore(&mut tree, "a");
    assert_eq!(
      apps(&mut tree),
      vec!["c", "b"],
      "the following card moves up"
    );

    minimize(&mut tree, "a");
    assert_eq!(
      apps(&mut tree),
      vec!["c", "b", "a"],
      "a returning card is new again"
    );
  }

  /// Several cards created by one switch are appended oldest minimize
  /// first (the order the switch minimizes them in), whatever the order
  /// the snapshot groups them in.
  #[test]
  fn several_new_cards_are_appended_in_creation_order() {
    let mut tree = tree(&["a", "b"]);
    minimize(&mut tree, "a");
    minimize(&mut tree, "b");
    assert_eq!(apps(&mut tree), vec!["a", "b"]);
  }

  /// A window minimized before anything was recorded (e.g. at WM start)
  /// is the oldest: in one sync its card comes before cards created by
  /// recorded minimizes, and such cards keep the focus order.
  #[test]
  fn unrecorded_cards_come_first_in_focus_order() {
    let mut tree = tree(&["a", "b", "c"]);

    // `b` and `c` were minimized before the order existed, `a` just now.
    window_of(&tree, "b").set_state(WindowState::Minimized);
    window_of(&tree, "c").set_state(WindowState::Minimized);
    minimize(&mut tree, "a");
    assert_eq!(apps(&mut tree), vec!["b", "c", "a"]);
  }

  /// A stage swap puts the minimized applications' cards into the slot
  /// of the card that returned to the stage: the first one into the
  /// slot, the others right after it, the following cards unchanged.
  #[test]
  fn swap_puts_the_new_cards_into_the_vacated_slot() {
    let mut tree = tree(&["a", "b", "c", "d", "e"]);
    minimize(&mut tree, "d");
    minimize(&mut tree, "c");
    minimize(&mut tree, "e");
    assert_eq!(apps(&mut tree), vec!["d", "c", "e"]);

    // Card `c` is clicked: `a` and `b` are on the stage.
    tree.card_order.vacate(STRIP, &key("c"), Instant::now());
    tree.card_order.expect(
      STRIP,
      vec![key("a"), key("b")],
      Instant::now(),
    );
    minimize(&mut tree, "a");
    assert_eq!(
      apps(&mut tree),
      vec!["d", "a", "c", "e"],
      "the clicked card is still there until its windows are restored"
    );
    minimize(&mut tree, "b");
    assert_eq!(
      apps(&mut tree),
      vec!["d", "a", "b", "c", "e"],
      "the second card right after the first"
    );
    restore(&mut tree, "c");
    assert_eq!(apps(&mut tree), vec!["d", "a", "b", "e"]);

    // The swap is over: the next card is appended again.
    minimize(&mut tree, "c");
    assert_eq!(apps(&mut tree), vec!["d", "a", "b", "e", "c"]);
  }

  /// An OS-initiated restore removes the card before the switch runs:
  /// the vacated slot is remembered, and the switch's cards take it once
  /// they appear.
  #[test]
  fn swap_survives_the_card_leaving_before_the_switch() {
    let mut tree = tree(&["a", "b", "c", "d"]);
    minimize(&mut tree, "b");
    minimize(&mut tree, "a");
    assert_eq!(apps(&mut tree), vec!["b", "a"]);

    tree.card_order.vacate(STRIP, &key("b"), Instant::now());
    restore(&mut tree, "b");
    assert_eq!(
      apps(&mut tree),
      vec!["a"],
      "compacted while the slot waits"
    );

    tree.card_order.expect(
      STRIP,
      vec![key("c"), key("d")],
      Instant::now(),
    );
    minimize(&mut tree, "c");
    assert_eq!(
      apps(&mut tree),
      vec!["c", "a"],
      "the first card takes the slot"
    );
    minimize(&mut tree, "d");
    assert_eq!(
      apps(&mut tree),
      vec!["c", "d", "a"],
      "the second card right after the first"
    );

    minimize(&mut tree, "b");
    assert_eq!(
      apps(&mut tree),
      vec!["c", "d", "a", "b"],
      "the swap is over"
    );
  }

  /// A vacated slot that no switch fills is released: cards appearing
  /// after the timeout are appended, not inserted.
  #[test]
  fn an_unfilled_swap_expires() {
    let mut tree = tree(&["a", "b", "c"]);
    minimize(&mut tree, "a");
    minimize(&mut tree, "b");
    assert_eq!(apps(&mut tree), vec!["a", "b"]);

    // Vacated a while ago: the slot's wait is already over.
    let past = Instant::now()
      .checked_sub(CARD_SWAP_TIMEOUT + Duration::from_millis(1))
      .unwrap();
    tree.card_order.vacate(STRIP, &key("a"), past);
    tree.card_order.expect(STRIP, vec![key("c")], past);
    restore(&mut tree, "a");

    minimize(&mut tree, "c");
    assert_eq!(
      apps(&mut tree),
      vec!["b", "c"],
      "the slot stopped waiting, so the card is appended"
    );
  }

  /// A vacated slot still waits when the switch's card appears.
  #[test]
  fn a_pending_swap_still_inserts() {
    let mut tree = tree(&["a", "b", "c"]);
    minimize(&mut tree, "a");
    minimize(&mut tree, "b");
    assert_eq!(apps(&mut tree), vec!["a", "b"]);

    tree.card_order.vacate(STRIP, &key("a"), Instant::now());
    tree
      .card_order
      .expect(STRIP, vec![key("c")], Instant::now());
    restore(&mut tree, "a");

    minimize(&mut tree, "c");
    assert_eq!(
      apps(&mut tree),
      vec!["c", "b"],
      "the slot was still waiting, so the card is inserted"
    );
  }

  /// Vacating a card without a slot (or a card whose key is not a card)
  /// hands nothing on: the switch's cards are appended.
  #[test]
  fn vacating_a_card_without_a_slot_swaps_nothing() {
    let mut tree = tree(&["a", "b", "c"]);
    minimize(&mut tree, "a");
    assert_eq!(apps(&mut tree), vec!["a"]);

    tree.card_order.vacate(STRIP, &key("b"), Instant::now());
    tree
      .card_order
      .expect(STRIP, vec![key("c")], Instant::now());
    minimize(&mut tree, "c");
    assert_eq!(apps(&mut tree), vec!["a", "c"]);
  }

  /// A card the switch does not expect is appended even while a swap is
  /// pending.
  #[test]
  fn only_expected_cards_take_the_vacated_slot() {
    let mut tree = tree(&["a", "b", "c", "d"]);
    minimize(&mut tree, "a");
    minimize(&mut tree, "b");
    assert_eq!(apps(&mut tree), vec!["a", "b"]);

    tree.card_order.vacate(STRIP, &key("a"), Instant::now());
    tree
      .card_order
      .expect(STRIP, vec![key("c")], Instant::now());
    restore(&mut tree, "a");

    minimize(&mut tree, "d");
    assert_eq!(apps(&mut tree), vec!["b", "d"], "not the switch's card");
    minimize(&mut tree, "c");
    assert_eq!(
      apps(&mut tree),
      vec!["c", "b", "d"],
      "the switch's card takes the slot"
    );
  }

  /// A group card keeps its slot when the set of its applications with
  /// minimized windows changes: its `app_keys` change, its
  /// `stage_app_keys` identify the slot.
  #[test]
  fn group_card_keeps_its_slot_when_its_apps_change() {
    let mut tree = tree(&["a", "b", "c"]);
    tree.groups.group(&["a".to_string()], &["b".to_string()]);
    minimize(&mut tree, "a");
    minimize(&mut tree, "b");
    minimize(&mut tree, "c");
    assert_eq!(apps(&mut tree), vec!["a+b", "c"]);

    restore(&mut tree, "a");
    assert_eq!(apps(&mut tree), vec!["a+b", "c"], "one window left");

    restore(&mut tree, "b");
    assert_eq!(apps(&mut tree), vec!["c"], "the group card left");
  }

  /// Every strip has its own order: a vacated slot of another strip is
  /// not found, and cards of other strips do not disturb this one's.
  #[test]
  fn strips_have_independent_orders() {
    let mut order = CardOrder::new();
    order.vacate("DISPLAY2", &key("a"), Instant::now());
    assert!(!order.contains("DISPLAY2", &key("a")));

    let mut tree = tree(&["a", "b"]);
    minimize(&mut tree, "a");
    minimize(&mut tree, "b");
    assert_eq!(apps(&mut tree), vec!["a", "b"]);
    assert!(tree.card_order.contains(STRIP, &key("a")));

    // The same key on another strip is not this card.
    assert!(!tree.card_order.contains("DISPLAY2", &key("a")));
    tree
      .card_order
      .expect("DISPLAY2", vec![key("b")], Instant::now());
    restore(&mut tree, "a");
    assert_eq!(apps(&mut tree), vec!["b"]);
    minimize(&mut tree, "a");
    assert_eq!(
      apps(&mut tree),
      vec!["b", "a"],
      "nothing was vacated on this strip"
    );
  }
}
