use wm_common::StageManagerConfig;
use wm_platform::Rect;

use super::visuals;

/// Maximum number of piles shown in the strip when `max_cards` is unset
/// in the user config.
const DEFAULT_MAX_CARDS: u32 = 6;

/// Wheel delta (in wheel units) required to scroll by one pile.
///
/// Touchpads send small deltas, so deltas accumulate until a multiple of
/// this value is reached.
const WHEEL_STEP: i32 = 120;

/// Slot-based layout of the piles in a stage manager strip.
///
/// All coordinates are strip-local physical pixels, with the origin at
/// the top-left of the strip region (the screen-edge side of the strip).
/// Presenters mirror the layout for strips docked to the right side.
#[derive(Clone, Debug)]
pub struct StripLayout {
  /// Placement of each pile of the strip, in slot order.
  pub piles: Vec<PilePlacement>,
}

/// Placement of a single pile within the strip.
#[derive(Clone, Debug)]
pub struct PilePlacement {
  /// Index of the pile into `MonitorStrip.piles`.
  pub index: usize,

  /// Rest bounding box of the pile, including its stack and label.
  pub rect: Rect,

  /// Whether the pile is visible in the strip.
  pub visible: bool,

  /// Fade indicator (0..=1) for piles at a clipped edge of the strip.
  ///
  /// 1 only for the first and last visible piles when more piles exist
  /// beyond them, otherwise 0.
  pub edge_fade: f32,
}

/// Scroll position of the piles in a strip.
///
/// Tracks the scroll position in piles plus accumulated wheel deltas.
#[derive(Clone, Copy, Debug)]
pub struct Scroll {
  /// Number of piles the visible page is shifted by.
  offset: usize,

  /// Accumulated but unapplied wheel delta.
  wheel_delta: i32,
}

impl Scroll {
  pub const fn start() -> Self {
    Self {
      offset: 0,
      wheel_delta: 0,
    }
  }

  /// Applies a wheel delta to the scroll position.
  ///
  /// Wheel deltas accumulate; every 120 units moves the visible page by
  /// one pile. A positive delta scrolls towards earlier piles, a negative
  /// delta towards later piles, wrapping around cyclically. Returns
  /// whether the offset changed.
  ///
  /// The pile count is needed for the cyclic wrap and for clamping the
  /// offset when the pile count shrinks below it.
  // LINT: Pile counts and wheel steps are small; the signed casts here
  // are bounded and safe.
  #[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
  )]
  pub fn on_wheel(&mut self, delta: i32, pile_count: usize) -> bool {
    if pile_count <= 1 {
      return false;
    }

    self.offset = self.offset.min(pile_count - 1);
    self.wheel_delta += delta;

    let steps = self.wheel_delta / WHEEL_STEP;
    if steps == 0 {
      return false;
    }

    self.wheel_delta -= steps * WHEEL_STEP;
    self.offset = (self.offset as isize + steps as isize)
      .rem_euclid(pile_count as isize)
      .max(0) as usize;

    true
  }
}

impl StripLayout {
  /// Computes the layout of `pile_count` piles in a strip of the given
  /// height.
  ///
  /// Slot model: each slot box is the pile without decorations (stack of
  /// 2 * [`visuals::STACK_UP_PX`] plus [`visuals::CARD_HEIGHT`]), and
  /// each box is followed by a gap of [`visuals::PILE_PITCH`]. The label
  /// of a pile is drawn inside the first [`visuals::LABEL_HEIGHT`]
  /// pixels of that gap, directly below its box (the presenter is a
  /// child module of `stage_manager` and can use `visuals` directly),
  /// leaving `PILE_PITCH - LABEL_HEIGHT` px clear between boxes. A
  /// pile's rest/hit rect includes its label zone, so clicking a label
  /// selects the pile.
  ///
  /// Worked example for the default visuals at scale factor 1.0 on a
  /// 1050 px strip with 7 piles: slot box = 2 * 8 (stack) + 112 (card) =
  /// 128 px, pile pitch = 36 px, so the slot period is 164 px. 6 piles
  /// fit between the two 24 px margins: (1050 - 48 + 36) / 164 = 6.33 →
  /// capacity 6. The visible page is vertically centered: content height
  /// = 6 * 128 + 5 * 36 = 948 px, so the first slot starts at
  /// y = (1050 - 948) / 2 = 51 px; slot y positions are 51, 215, 379,
  /// 543, 707, 871. Each pile rect spans from its slot y to
  /// y + 128 + 24 = 152 px.
  // LINT: Pile counts, slot indices, and pixel values are small; the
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
    pile_count: usize,
    scroll: Scroll,
  ) -> Self {
    let slot_box = slot_box(scale_factor);
    let label_zone = scaled(visuals::LABEL_HEIGHT, scale_factor);
    let pitch = scaled(visuals::PILE_PITCH, scale_factor);
    let margin = scaled(visuals::EDGE_MARGIN, scale_factor);

    let fits = (strip_height - 2 * margin + pitch) / (slot_box + pitch);

    let capacity = fits
      .max(1)
      .min(config.max_cards.unwrap_or(DEFAULT_MAX_CARDS) as i32)
      as usize;

    // Scrolling is a no-op while all piles fit in the strip.
    let offset = if capacity >= pile_count {
      0
    } else {
      scroll.offset.min(pile_count - 1)
    };

    let visible = pile_count.min(capacity);

    // Vertically center the visible page between the two edge margins.
    let content_height =
      visible as i32 * slot_box + (visible as i32 - 1) * pitch;
    let first_slot_y = (strip_height - content_height) / 2;

    let pile_width = scaled(
      config.card_width as f32 + 2.0 * visuals::STACK_INWARD_PX,
      scale_factor,
    );

    let piles = (0..pile_count)
      .map(|slot| {
        // Pile `i` occupies slot `(i + offset) mod pile_count`; the pile
        // shown at a given slot is `(slot - offset) mod pile_count`.
        let index = (slot as isize - offset as isize)
          .rem_euclid(pile_count as isize) as usize;

        let y = first_slot_y + slot as i32 * (slot_box + pitch);

        PilePlacement {
          index,
          // The rest/hit rect spans the slot box plus the label zone
          // below it, so clicking a label selects the pile.
          rect: Rect::from_xy(
            margin,
            y,
            pile_width,
            slot_box + label_zone,
          ),
          visible: slot < visible,
          edge_fade: edge_fade(slot, visible, pile_count),
        }
      })
      .collect();

    Self { piles }
  }

  /// Pile index whose visible rect contains the given point, if any.
  pub fn pile_at(&self, x: i32, y: i32) -> Option<usize> {
    self
      .piles
      .iter()
      .find(|placement| {
        placement.visible
          && placement.rect.contains_point(&wm_platform::Point { x, y })
      })
      .map(|placement| placement.index)
  }
}

/// Height of a slot box: the pile without decorations (3 stacked layers
/// maximum, excluding the label zone).
// LINT: Constant card height; the cast is bounded and safe.
#[allow(clippy::cast_precision_loss)]
fn slot_box(scale_factor: f32) -> i32 {
  scaled(
    2.0 * visuals::STACK_UP_PX + visuals::CARD_HEIGHT as f32,
    scale_factor,
  )
}

/// Scales a logical pixel value and rounds to the nearest pixel.
// LINT: Rounded to the nearest pixel before truncating.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn scaled(value: f32, scale_factor: f32) -> i32 {
  (value * scale_factor).round() as i32
}

/// Fade indicator for the pile at the given slot.
///
/// 1 only for the first and last visible piles when more piles exist
/// beyond them, otherwise 0.
fn edge_fade(slot: usize, visible: usize, pile_count: usize) -> f32 {
  let has_hidden_piles = pile_count > visible;

  if has_hidden_piles && (slot == 0 || slot == visible - 1) {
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

  /// Number of piles the layout shows at once (its capacity).
  fn capacity(layout: &StripLayout) -> usize {
    layout
      .piles
      .iter()
      .filter(|placement| placement.visible)
      .count()
  }

  /// Worked example (defaults, scale factor 1.0): slot box = 2 * 8
  /// (stack) + 112 (card) = 128 px; pile pitch = 36 px; edge margins =
  /// 24 px. On a 1050 px strip, 6 piles fit between the margins:
  /// (1050 - 48 + 36) / 164 = 6.33 → 6.
  #[test]
  fn capacity_limited_by_strip_height() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    assert_eq!(capacity(&layout), 6);
  }

  #[test]
  fn capacity_limited_by_max_cards_config() {
    let config = StageManagerConfig {
      max_cards: Some(3),
      ..enabled_config()
    };

    let layout = StripLayout::new(&config, 1.0, 1050, 7, Scroll::start());

    // 6 piles would fit, but `max_cards` caps the capacity at 3.
    assert_eq!(capacity(&layout), 3);
  }

  #[test]
  fn capacity_is_at_least_one() {
    // A 100 px strip fits 0 piles between its margins: (100 - 48 + 36)
    // / 164 = 0.53 → 0, but at least one pile must remain actionable.
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 100, 7, Scroll::start());

    assert_eq!(capacity(&layout), 1);
  }

  /// Worked example (defaults, scale factor 1.0, 1050 px strip, 7
  /// piles): content height = 6 * 128 + 5 * 36 = 948 px, so the first
  /// slot starts at y = (1050 - 948) / 2 = 51 px and the slot period is
  /// 164 px.
  #[test]
  fn visible_page_is_vertically_centered() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    let ys: Vec<i32> = layout
      .piles
      .iter()
      .take(6)
      .map(|placement| placement.rect.y())
      .collect();
    assert_eq!(ys, vec![51, 215, 379, 543, 707, 871]);

    // Every pile's rest/hit box spans the slot box (128 px) plus the
    // label zone (24 px): edge margin 24 px, card width 176 px + 2 * 9
    // px (stack), box height 128 px + 24 px = 152 px.
    let first = &layout.piles[0].rect;
    assert_eq!(first, &Rect::from_xy(24, 51, 176 + 2 * 9, 128 + 24));
  }

  #[test]
  fn piles_beyond_capacity_are_invisible() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    let visibility: Vec<bool> = layout
      .piles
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
      .piles
      .iter()
      .map(|placement| placement.edge_fade)
      .collect();

    // One pile is hidden, so the cyclic strip has more content beyond
    // both the first visible pile (slot 0) and the last visible pile
    // (slot 5); the invisible slot 6 has no fade.
    assert_eq!(fades, vec![1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
  }

  /// Worked example (defaults, scale factor 1.0, 1050 px strip, 7
  /// piles): pile rects span x 24..218; pile 0 spans y 51..203, pile 3
  /// spans y 543..695, pile 4 spans y 707..859. Between piles there is
  /// a 12 px clear zone (the pitch's 36 px minus the 24 px label zone).
  #[test]
  fn pile_at_returns_pile_under_point() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    assert_eq!(layout.pile_at(100, 80), Some(0));
    assert_eq!(layout.pile_at(100, 600), Some(3));

    // Above the first slot, between the edge margin and the page.
    assert_eq!(layout.pile_at(100, 10), None);

    // In the 12 px clear zone between the boxes of piles 3 and 4
    // (y 695..707), no pile is hit.
    assert_eq!(layout.pile_at(100, 700), None);
  }

  #[test]
  fn pile_at_ignores_invisible_piles() {
    let layout =
      StripLayout::new(&enabled_config(), 1.0, 1050, 7, Scroll::start());

    // Pile 6's rect (y 1035..1187) is beyond the capacity of 6.
    assert_eq!(layout.pile_at(100, 1040), None);
  }

  #[test]
  fn negative_wheel_scrolls_to_later_piles() {
    let mut scroll = Scroll::start();

    assert!(scroll.on_wheel(-120, 7));

    let layout = StripLayout::new(&enabled_config(), 1.0, 1050, 7, scroll);

    // Scrolling towards later piles drops the earliest pile; the page
    // now shows piles 1 through 5.
    assert_eq!(layout.piles[0].index, 1);
    assert_eq!(layout.piles[4].index, 5);
  }

  #[test]
  fn positive_wheel_wraps_to_earlier_piles() {
    let mut scroll = Scroll::start();

    assert!(scroll.on_wheel(120, 7));

    let layout = StripLayout::new(&enabled_config(), 1.0, 1050, 7, scroll);

    // Scrolling towards earlier piles wraps around: the last pile moves
    // to the top slot.
    assert_eq!(layout.piles[0].index, 6);
  }

  #[test]
  fn wheel_accumulates_small_deltas() {
    let mut scroll = Scroll::start();

    // Touchpad deltas accumulate until a multiple of 120 is reached.
    assert!(!scroll.on_wheel(50, 7));
    assert!(!scroll.on_wheel(50, 7));
    assert!(scroll.on_wheel(50, 7));

    let layout = StripLayout::new(&enabled_config(), 1.0, 1050, 7, scroll);

    // One positive step: the page wraps to earlier piles.
    assert_eq!(layout.piles[0].index, 6);
  }

  #[test]
  fn wheel_is_noop_when_all_piles_fit() {
    let mut scroll = Scroll::start();

    scroll.on_wheel(-120, 5);
    scroll.on_wheel(-120, 5);

    let layout = StripLayout::new(&enabled_config(), 1.0, 1050, 5, scroll);

    // All 5 piles fit in the strip, so the page order is unchanged.
    let indices: Vec<usize> = layout
      .piles
      .iter()
      .map(|placement| placement.index)
      .collect();
    assert_eq!(indices, vec![0, 1, 2, 3, 4]);
  }

  #[test]
  fn offset_clamps_when_pile_count_shrinks() {
    let mut scroll = Scroll::start();

    // Scroll to offset 3 of 4 piles.
    scroll.on_wheel(120, 4);
    scroll.on_wheel(120, 4);
    scroll.on_wheel(120, 4);

    // The pile count shrinks to 3 on a 400 px strip (capacity 2). The
    // offset is clamped from 3 to 2, so slot 0 shows pile (0 - 2) mod 3
    // = 1.
    let layout = StripLayout::new(&enabled_config(), 1.0, 400, 3, scroll);

    assert_eq!(capacity(&layout), 2);
    assert_eq!(layout.piles[0].index, 1);
    assert_eq!(layout.piles[1].index, 2);
  }
}
