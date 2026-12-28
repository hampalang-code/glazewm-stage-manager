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

  /// Rest bounding box of the card, including its label.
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
  /// Slot model: each slot box is the card height
  /// ([`visuals::CARD_HEIGHT`]), and each box is followed by a gap of
  /// [`visuals::CARD_PITCH`]. The label of a card is drawn inside the
  /// first [`visuals::LABEL_HEIGHT`] pixels of that gap, directly below
  /// its card (the presenter is a child module of `stage_manager` and can
  /// use `visuals` directly), leaving `CARD_PITCH - LABEL_HEIGHT` px
  /// clear between boxes. A card's rest/hit rect includes its label zone,
  /// so clicking a label selects the card.
  ///
  /// Every length is scaled by the design unit (see
  /// [`super::design_unit`]), so the layout scales proportionally with
  /// `card_width` and the monitor's scale factor.
  ///
  /// Worked example for the default visuals at scale factor 1.0 on a
  /// 1050 px strip with 7 cards: slot box = 112 px, card pitch = 36 px,
  /// so the slot period is 148 px. 6 cards fit between the two 24 px
  /// margins: (1050 - 48 + 36) / 148 = 7.01 → 7, capped to the default
  /// `max_cards` of 6. The visible page is vertically centered: content
  /// height = 6 * 112 + 5 * 36 = 852 px, so the first slot starts at
  /// y = (1050 - 852) / 2 = 99 px; slot y positions are 99, 247, 395,
  /// 543, 691, 839. Each card rect spans from its slot y to
  /// y + 112 + 24 = 136 px, and is 176 px wide.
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
    let label_zone = scaled(visuals::LABEL_HEIGHT, unit);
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
          // The rest/hit rect spans the slot box plus the label zone
          // below it, so clicking a label selects the card.
          rect: Rect::from_xy(
            margin,
            y,
            card_width,
            slot_box + label_zone,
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

/// Height of a slot box: the card height, scaled by `unit`.
// LINT: Constant card height; the cast is bounded and safe.
#[allow(clippy::cast_precision_loss)]
fn slot_box(unit: f32) -> i32 {
  scaled(visuals::CARD_HEIGHT as f32, unit)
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

  /// Worked example (defaults, scale factor 1.0): slot box = 112 px (card
  /// height); card pitch = 36 px; edge margins = 24 px. On a 1050 px
  /// strip, (1050 - 48 + 36) / 148 = 7.01 → 7 fit, capped by the default
  /// `max_cards` of 6.
  #[test]
  fn capacity_limited_by_strip_height() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    assert_eq!(layout.capacity, 6);
  }

  /// A 352 px card is twice the default 176 px card, so at scale factor
  /// 1.0 the whole layout scales by 2: slot box = 112 * 2 = 224 px, card
  /// pitch = 36 * 2 = 72 px, edge margins = 48 px. On a 1050 px strip,
  /// capacity = (1050 - 96 + 72) / (224 + 72) = 1026 / 296 = 3.46 → 3;
  /// the page content is 3 * 224 + 2 * 72 = 816 px, so the first slot
  /// starts at y = (1050 - 816) / 2 = 117 px and the visible slot ys are
  /// 117, 413, 709. Each card rect spans 352 px wide and 224 + 48 = 272
  /// px tall.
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
    assert_eq!(ys, vec![117, 413, 709]);

    let first = &layout.cards[0].rect;
    assert_eq!(first, &Rect::from_xy(48, 117, 352, 224 + 48));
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
    // / 148 = 0.59 → 0, but at least one card must remain actionable.
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 100, 7, Scroll::start());

    assert_eq!(layout.capacity, 1);
  }

  /// Worked example (defaults, scale factor 1.0, 1050 px strip, 7
  /// cards): content height = 6 * 112 + 5 * 36 = 852 px, so the first
  /// slot starts at y = (1050 - 852) / 2 = 99 px and the slot period is
  /// 148 px.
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
    assert_eq!(ys, vec![99, 247, 395, 543, 691, 839]);

    // Every card's rest/hit box spans the slot box (112 px) plus the
    // label zone (24 px): edge margin 24 px, card width 176 px, box
    // height 112 px + 24 px = 136 px.
    let first = &layout.cards[0].rect;
    assert_eq!(first, &Rect::from_xy(24, 99, 176, 112 + 24));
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
  /// cards): card rects span x 24..200; slot 0 spans y 99..235, slot 3
  /// spans y 543..679, slot 4 starts at y 691. Between slots 3 and 4
  /// there is a 12 px clear zone (the pitch's 36 px minus the 24 px
  /// label zone).
  #[test]
  fn card_at_returns_card_under_point() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    assert_eq!(layout.card_at(100, 150), Some(0));
    assert_eq!(layout.card_at(100, 600), Some(3));

    // Above the first slot, between the edge margin and the page.
    assert_eq!(layout.card_at(100, 50), None);

    // In the 12 px clear zone between the boxes of cards 3 and 4
    // (y 679..691), no card is hit.
    assert_eq!(layout.card_at(100, 685), None);
  }

  #[test]
  fn card_at_ignores_invisible_cards() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    // Card 6's rect (y 987..1123) is beyond the capacity of 6.
    assert_eq!(layout.card_at(100, 1040), None);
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
