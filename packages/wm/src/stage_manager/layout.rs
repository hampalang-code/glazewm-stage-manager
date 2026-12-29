use wm_common::StageManagerConfig;
use wm_platform::Rect;

use super::{design_unit, scaled, visuals};

/// Wheel delta (in wheel units) required to scroll by one card.
///
/// Touchpads send small deltas, so deltas accumulate until a multiple of
/// this value is reached.
const WHEEL_STEP: i32 = 120;

/// Slot-based layout of the cards in a stage manager strip.
///
/// All coordinates are strip-local physical pixels, with the origin at
/// the top-left of the strip region (the screen-edge side of the strip).
/// Presenters mirror the layout for strips docked to the right side.
#[derive(Clone, Debug)]
pub struct StripLayout {
  /// Placement of each card of the strip, in slot order.
  pub cards: Vec<CardPlacement>,

  /// Maximum number of cards the strip can show at once (at least 1 and
  /// capped by `max_cards`).
  pub capacity: usize,
}

/// Placement of a single card within the strip.
#[derive(Clone, Debug)]
pub struct CardPlacement {
  /// Index of the card into `MonitorStrip.cards`.
  pub index: usize,

  /// Rest bounding box of the card stack: its hit rect, the slot box plus
  /// the [`visuals::HIT_MARGIN`] below it.
  pub rect: Rect,

  /// Whether the card is visible in the strip.
  pub visible: bool,

  /// Fade indicator (0..=1) for cards at a clipped edge of the strip.
  ///
  /// 1 only for the first and last visible cards when more cards exist
  /// beyond them, otherwise 0.
  pub edge_fade: f32,
}

/// Scroll position of the cards in a strip.
///
/// Tracks the scroll position in cards plus accumulated wheel deltas.
#[derive(Clone, Copy, Debug)]
pub struct Scroll {
  /// Number of cards the visible page is shifted by.
  offset: usize,

  /// Accumulated but unapplied wheel delta.
  wheel_delta: i32,
}

impl Scroll {
  /// Creates the scroll at the first card with no accumulated wheel
  /// delta.
  pub const fn start() -> Self {
    Self {
      offset: 0,
      wheel_delta: 0,
    }
  }

  /// Applies a wheel delta to the scroll position.
  ///
  /// Wheel deltas accumulate; every 120 units moves the visible page by
  /// one card. A positive delta scrolls towards earlier cards, a negative
  /// delta towards later cards, wrapping around cyclically. Returns
  /// whether the offset changed.
  ///
  /// The card count is needed for the cyclic wrap and for clamping the
  /// offset when the card count shrinks below it. Scrolling is a no-op
  /// while the capacity covers every card; the scroll position is then
  /// reset to the start so a stale offset cannot leak into a later
  /// overflow.
  // LINT: Card counts and wheel steps are small; the signed casts here
  // are bounded and safe.
  #[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
  )]
  pub fn on_wheel(
    &mut self,
    delta: i32,
    card_count: usize,
    capacity: usize,
  ) -> bool {
    if capacity >= card_count {
      *self = Self::start();
      return false;
    }

    if card_count <= 1 {
      return false;
    }

    self.offset = self.offset.min(card_count - 1);
    self.wheel_delta += delta;

    let steps = self.wheel_delta / WHEEL_STEP;
    if steps == 0 {
      return false;
    }

    self.wheel_delta -= steps * WHEEL_STEP;
    self.offset = (self.offset as isize + steps as isize)
      .rem_euclid(card_count as isize) as usize;

    true
  }
}

impl StripLayout {
  /// Computes the layout of `card_count` cards in a strip of the given
  /// height.
  ///
  /// Slot model: each slot box holds the three-layer stack, i.e. the card
  /// height plus two stack steps ([`visuals::CARD_HEIGHT`] * (1 + 2 *
  /// [`visuals::STACK_STEP_RATIO`])), and each box is followed by a gap of
  /// [`visuals::CARD_PITCH`]. The first [`visuals::HIT_MARGIN`] pixels of
  /// that gap, directly below the stack, are blank but still belong to the
  /// card above: a card's rest/hit rect is its slot box plus that margin,
  /// leaving `CARD_PITCH - HIT_MARGIN` px clear between the hit rects of
  /// adjacent cards. Clicking the blank margin therefore selects the card
  /// above it.
  ///
  /// Every length is scaled by the design unit (see
  /// [`super::design_unit`]), so the layout scales proportionally with
  /// `card_width` and the monitor's scale factor.
  ///
  /// Worked example for the default visuals at scale factor 1.0 on a
  /// 1050 px strip with 7 cards: slot box = 112 * 1.16 = 129.92 → 130 px,
  /// card pitch = 36 px, so the slot period is 166 px. 6 cards fit between
  /// the two 24 px margins: (1050 - 48 + 36) / 166 = 6.25 → 6, capped to
  /// the default `max_cards` of 6. The visible page is vertically
  /// centered: content height = 6 * 130 + 5 * 36 = 960 px, so the first
  /// slot starts at y = (1050 - 960) / 2 = 45 px; slot y positions are
  /// 45, 211, 377, 543, 709, 875. Each hit rect spans from its slot y to
  /// y + 130 + 24 = 154 px, and is 176 px wide.
  // LINT: Card counts, slot indices, and pixel values are small; the
  // casts here are bounded and safe.
  #[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
  )]
  pub fn new(
    config: &StageManagerConfig,
    scale_factor: f32,
    strip_height: i32,
    card_count: usize,
    scroll: Scroll,
  ) -> Self {
    let unit = design_unit(config, scale_factor);
    let slot_box = slot_box(unit);
    let hit_margin = scaled(visuals::HIT_MARGIN, unit);
    let pitch = scaled(visuals::CARD_PITCH, unit);
    let margin = scaled(visuals::EDGE_MARGIN, unit);

    let fits = (strip_height - 2 * margin + pitch) / (slot_box + pitch);

    let capacity = fits
      .max(1)
      .min(config.max_cards.unwrap_or(visuals::DEFAULT_MAX_CARDS) as i32)
      as usize;

    // Scrolling is a no-op while all cards fit in the strip.
    let offset = if capacity >= card_count {
      0
    } else {
      scroll.offset.min(card_count - 1)
    };

    let visible = card_count.min(capacity);

    // Vertically center the visible page between the two edge margins.
    let content_height =
      visible as i32 * slot_box + (visible as i32 - 1) * pitch;
    let first_slot_y = (strip_height - content_height) / 2;

    let card_width = scaled(visuals::CARD_WIDTH as f32, unit);

    let cards = (0..card_count)
      .map(|slot| {
        // Card `i` occupies slot `(i + offset) mod card_count`; the card
        // shown at a given slot is `(slot - offset) mod card_count`.
        let index = (slot as isize - offset as isize)
          .rem_euclid(card_count as isize) as usize;

        let y = first_slot_y + slot as i32 * (slot_box + pitch);

        CardPlacement {
          index,
          // The rest/hit rect spans the slot box plus the blank hit margin
          // below it, so clicking just below the stack selects the card.
          rect: Rect::from_xy(
            margin,
            y,
            card_width,
            slot_box + hit_margin,
          ),
          visible: slot < visible,
          edge_fade: edge_fade(slot, visible, card_count),
        }
      })
      .collect();

    Self { cards, capacity }
  }

  /// Card index whose visible rect contains the given point, if any.
  pub fn card_at(&self, x: i32, y: i32) -> Option<usize> {
    self
      .cards
      .iter()
      .find(|placement| {
        placement.visible
          && placement.rect.contains_point(&wm_platform::Point { x, y })
      })
      .map(|placement| placement.index)
  }
}

/// Height of a slot box: the card height plus room for the two stack
/// layers behind the front card, scaled by `unit`.
///
/// With the default constants: 112 * (1 + 2 * 0.08) = 129.92 → 130 px.
// LINT: Constant card height; the cast is bounded and safe.
#[allow(clippy::cast_precision_loss)]
fn slot_box(unit: f32) -> i32 {
  scaled(
    visuals::CARD_HEIGHT as f32 * (1.0 + 2.0 * visuals::STACK_STEP_RATIO),
    unit,
  )
}

/// Fade indicator for the card at the given slot.
///
/// 1 only for the first and last visible cards when more cards exist
/// beyond them, otherwise 0.
fn edge_fade(slot: usize, visible: usize, card_count: usize) -> f32 {
  let has_hidden_cards = card_count > visible;

  if has_hidden_cards && (slot == 0 || slot == visible - 1) {
    1.0
  } else {
    0.0
  }
}

#[cfg(test)]
mod tests {
  use wm_common::StageManagerConfig;
  use wm_platform::Rect;

  use crate::stage_manager::layout::{Scroll, StripLayout};

  /// Creates an enabled stage manager config with default visuals.
  fn enabled_config() -> StageManagerConfig {
    StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    }
  }

  /// Worked example (defaults, scale factor 1.0): slot box = 130 px
  /// (112 px card height plus room for two stack steps); card pitch =
  /// 36 px; edge margins = 24 px. On a 1050 px strip, (1050 - 48 + 36) /
  /// 166 = 6.25 → 6 fit, capped by the default `max_cards` of 6.
  #[test]
  fn capacity_limited_by_strip_height() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    assert_eq!(layout.capacity, 6);
  }

  /// A 352 px card is twice the default 176 px card, so at scale factor
  /// 1.0 the whole layout scales by 2: slot box = 129.92 * 2 = 259.84 →
  /// 260 px, card pitch = 36 * 2 = 72 px, edge margins = 48 px. On a
  /// 1050 px strip, capacity = (1050 - 96 + 72) / (260 + 72) = 1026 /
  /// 332 = 3.09 → 3; the page content is 3 * 260 + 2 * 72 = 924 px, so
  /// the first slot starts at y = (1050 - 924) / 2 = 63 px and the
  /// visible slot ys are 63, 395, 727. Each slot rect spans 352 px wide
  /// and 260 + 48 = 308 px tall.
  #[test]
  fn card_width_scales_layout_proportionally() {
    let config = StageManagerConfig {
      card_width: 352,
      ..enabled_config()
    };

    let layout = StripLayout::new(&config, 1.0, 1050, 7, Scroll::start());

    assert_eq!(layout.capacity, 3);

    let ys: Vec<i32> = layout
      .cards
      .iter()
      .take(3)
      .map(|placement| placement.rect.y())
      .collect();
    assert_eq!(ys, vec![63, 395, 727]);

    let first = &layout.cards[0].rect;
    assert_eq!(first, &Rect::from_xy(48, 63, 352, 260 + 48));
  }

  #[test]
  fn capacity_limited_by_max_cards_config() {
    let config = StageManagerConfig {
      max_cards: Some(3),
      ..enabled_config()
    };

    let layout = StripLayout::new(&config, 1.0, 1050, 7, Scroll::start());

    // 6 cards would fit, but `max_cards` caps the capacity at 3.
    assert_eq!(layout.capacity, 3);
  }

  #[test]
  fn capacity_is_at_least_one() {
    // A 100 px strip fits 0 cards between its margins: (100 - 48 + 36)
    // / 166 = 0.53 → 0, but at least one card must remain actionable.
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 100, 7, Scroll::start());

    assert_eq!(layout.capacity, 1);
  }

  /// Worked example (defaults, scale factor 1.0, 1050 px strip, 7
  /// cards): content height = 6 * 130 + 5 * 36 = 960 px, so the first
  /// slot starts at y = (1050 - 960) / 2 = 45 px and the slot period is
  /// 166 px.
  #[test]
  fn visible_page_is_vertically_centered() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    let ys: Vec<i32> = layout
      .cards
      .iter()
      .take(6)
      .map(|placement| placement.rect.y())
      .collect();
    assert_eq!(ys, vec![45, 211, 377, 543, 709, 875]);

    // A hit rect spans the three-layer stack's slot box (130 px) plus the
    // hit margin below it (24 px): edge margin 24 px, card width 176 px,
    // height 130 px + 24 px = 154 px.
    let first = &layout.cards[0].rect;
    assert_eq!(first, &Rect::from_xy(24, 45, 176, 130 + 24));
  }

  #[test]
  fn cards_beyond_capacity_are_invisible() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    let visibility: Vec<bool> = layout
      .cards
      .iter()
      .map(|placement| placement.visible)
      .collect();

    // Slots beyond the capacity of 6 are not visible.
    assert_eq!(
      visibility,
      vec![true, true, true, true, true, true, false]
    );
  }

  #[test]
  fn edge_fade_marks_clipped_edges() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    let fades: Vec<f32> = layout
      .cards
      .iter()
      .map(|placement| placement.edge_fade)
      .collect();

    // One card is hidden, so the cyclic strip has more content beyond
    // both the first visible card (slot 0) and the last visible card
    // (slot 5); the invisible slot 6 has no fade.
    assert_eq!(fades, vec![1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
  }

  /// Worked example (defaults, scale factor 1.0, 1050 px strip, 7
  /// cards): card hit rects span x 24..200; slot 0 spans y 45..199, slot 3
  /// spans y 543..697, slot 4 starts at y 709. Between slots 3 and 4
  /// there is a 12 px clear zone (the pitch's 36 px minus the 24 px hit
  /// margin).
  #[test]
  fn card_at_returns_card_under_point() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    assert_eq!(layout.card_at(100, 150), Some(0));
    assert_eq!(layout.card_at(100, 600), Some(3));

    // Above the first slot, between the edge margin and the page.
    assert_eq!(layout.card_at(100, 30), None);

    // In the 12 px clear zone between the boxes of cards 3 and 4
    // (y 697..709), no card is hit.
    assert_eq!(layout.card_at(100, 703), None);
  }

  #[test]
  fn card_at_ignores_invisible_cards() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    // Card 6's rect (y 1041..1195) is beyond the capacity of 6.
    assert_eq!(layout.card_at(100, 1100), None);
  }

  #[test]
  fn negative_wheel_scrolls_to_later_cards() {
    let mut scroll = Scroll::start();

    assert!(scroll.on_wheel(-120, 7, 6));

    let layout = StripLayout::new(&enabled_config(), 1.0, 1050, 7, scroll);

    // Scrolling towards later cards drops the earliest card; the page
    // now shows cards 1 through 5.
    assert_eq!(layout.cards[0].index, 1);
    assert_eq!(layout.cards[4].index, 5);
  }

  #[test]
  fn positive_wheel_wraps_to_earlier_cards() {
    let mut scroll = Scroll::start();

    assert!(scroll.on_wheel(120, 7, 6));

    let layout = StripLayout::new(&enabled_config(), 1.0, 1050, 7, scroll);

    // Scrolling towards earlier cards wraps around: the last card moves
    // to the top slot.
    assert_eq!(layout.cards[0].index, 6);
  }

  #[test]
  fn wheel_accumulates_small_deltas() {
    let mut scroll = Scroll::start();

    // Touchpad deltas accumulate until a multiple of 120 is reached.
    assert!(!scroll.on_wheel(50, 7, 6));
    assert!(!scroll.on_wheel(50, 7, 6));
    assert!(scroll.on_wheel(50, 7, 6));

    let layout = StripLayout::new(&enabled_config(), 1.0, 1050, 7, scroll);

    // One positive step: the page wraps to earlier cards.
    assert_eq!(layout.cards[0].index, 6);
  }

  #[test]
  fn wheel_is_noop_when_all_cards_fit() {
    let mut scroll = Scroll::start();

    // Five cards fit in the capacity of six, so wheeling twice leaves
    // the scroll at the start.
    scroll.on_wheel(-120, 5, 6);
    scroll.on_wheel(-120, 5, 6);

    // Adding a seventh card makes the strip overflow; the first visible
    // slot still holds card 0.
    let layout = StripLayout::new(&enabled_config(), 1.0, 1050, 7, scroll);

    assert_eq!(layout.cards[0].index, 0);
  }

  #[test]
  fn offset_clamps_when_card_count_shrinks() {
    let mut scroll = Scroll::start();

    // Scroll to offset 3 of 4 cards (capacity 2).
    scroll.on_wheel(120, 4, 2);
    scroll.on_wheel(120, 4, 2);
    scroll.on_wheel(120, 4, 2);

    // The card count shrinks to 3 on a 400 px strip (capacity 2). The
    // offset is clamped from 3 to 2, so slot 0 shows card (0 - 2) mod 3
    // = 1.
    let layout = StripLayout::new(&enabled_config(), 1.0, 400, 3, scroll);

    assert_eq!(layout.capacity, 2);
    assert_eq!(layout.cards[0].index, 1);
    assert_eq!(layout.cards[1].index, 2);
  }
}
