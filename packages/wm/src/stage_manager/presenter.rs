use std::{cmp::Reverse, collections::HashSet};

use uuid::Uuid;
use wm_common::{StageManagerConfig, StripSide};
use wm_platform::{Point, Rect};

use super::{
  design_unit,
  intent::StageIntent,
  layout::{Scroll, StripLayout},
  scaled,
  snapshot::{CardSnapshot, MonitorStrip},
  spring::{
    Spring, APPEAR_DURATION_SECS, APPEAR_ZETA, SHIFT_DURATION_SECS,
    SHIFT_ZETA,
  },
  visuals,
};

/// Rounds a rectangle computed in floating-point pixels to whole pixels.
// LINT: Rounded to the nearest pixel before truncating.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn rounded_rect(x: f32, y: f32, width: f32, height: f32) -> Rect {
  Rect::from_xy(
    x.round() as i32,
    y.round() as i32,
    width.round() as i32,
    height.round() as i32,
  )
}

/// A single animated scalar driven by a spring.
///
/// While a spring is running, the value tracks the spring; once the
/// spring is settled, the value snaps to its target exactly.
#[derive(Debug)]
struct Anim {
  value: f32,
  target: f32,
  spring: Option<(Spring, f32)>,
}

impl Anim {
  /// Creates an anim at rest at the given value.
  fn settled(value: f32) -> Self {
    Self {
      value,
      target: value,
      spring: None,
    }
  }

  /// Creates an anim with a spring running from `from` to `to`.
  fn spring(from: f32, to: f32, duration: f32, zeta: f32) -> Self {
    Self {
      value: from,
      target: to,
      spring: Some((Spring::new(from, to, duration, zeta), 0.0)),
    }
  }

  /// Starts a spring from the current value to `to` unless already
  /// heading there.
  // LINT: Targets are assigned exactly (integer pixel values or
  // constants), so an exact comparison is intentional.
  #[allow(clippy::float_cmp)]
  fn retarget(&mut self, to: f32, duration: f32, zeta: f32) {
    if self.target == to {
      return;
    }

    self.spring = Some((Spring::new(self.value, to, duration, zeta), 0.0));
    self.target = to;
  }

  /// Jumps to `to` without animating.
  fn snap(&mut self, to: f32) {
    self.value = to;
    self.target = to;
    self.spring = None;
  }

  /// Advances the spring by `dt` seconds, snapping to the target once
  /// settled.
  fn advance(&mut self, dt: f32) {
    let Some((spring, elapsed)) = &mut self.spring else {
      return;
    };

    *elapsed += dt;

    if spring.is_settled(*elapsed) {
      self.snap(self.target);
    } else {
      self.value = spring.value_at(*elapsed);
    }
  }

  /// Whether a spring is still running.
  fn is_animating(&self) -> bool {
    self.spring.is_some()
  }
}

/// State of one card in the strip.
#[derive(Debug)]
struct CardState {
  /// Latest snapshot data of the card.
  data: CardSnapshot,

  /// Slot the card is laid out in.
  slot: usize,

  /// Whether the card is visible in the strip (slot within capacity).
  visible: bool,

  /// Fade indicator (0..=1) of the card's slot; 1 at a clipped edge of
  /// the strip.
  edge_fade: f32,

  /// Rest bounding box of the card in the strip, including its label
  /// zone. Its top edge is animated via `y`.
  slot_rect: Rect,

  /// Animated top edge of the card, in pixels.
  y: Anim,

  /// Appear progress (0 hidden, 1 shown), driving opacity and scale.
  appear: Anim,

  /// Hover progress (0 at rest, 1 hovered), driving tilt and scale.
  hover: Anim,

  /// Whether the card was removed from the snapshot and is fading out.
  leaving: bool,
}

impl CardState {
  /// Creates a new card from its snapshot, not yet laid out.
  fn new(data: CardSnapshot) -> Self {
    Self {
      data,
      slot: 0,
      visible: false,
      edge_fade: 0.0,
      slot_rect: Rect::from_ltrb(0, 0, 0, 0),
      y: Anim::settled(0.0),
      appear: Anim::settled(0.0),
      hover: Anim::settled(0.0),
      leaving: false,
    }
  }

  /// Current tilt of the card in degrees (positive tilts the right edge
  /// away from the viewer).
  fn tilt(&self) -> f32 {
    visuals::TILT_DEG
      + (visuals::HOVER_TILT_DEG - visuals::TILT_DEG) * self.hover.value
  }

  /// Current scale of the card, combining the appear and hover springs.
  fn scale(&self) -> f32 {
    let appear_scale = visuals::APPEAR_SCALE
      + (1.0 - visuals::APPEAR_SCALE) * self.appear.value;
    let hover_scale =
      1.0 + (visuals::HOVER_SCALE - 1.0) * self.hover.value;

    appear_scale * hover_scale
  }
}

/// Physical pixel geometry of a monitor's stage manager overlay window.
///
/// All coordinates emitted by [`Presenter`] are strip-local physical
/// pixels with the origin at the top-left of this overlay window.
#[derive(Clone, Copy, Debug)]
pub struct StripGeometry {
  /// Width of the overlay window in physical pixels.
  pub width: i32,

  /// Height of the overlay window in physical pixels.
  pub height: i32,

  /// DPI scale factor of the monitor.
  pub scale_factor: f32,
}

/// Draw instructions for one frame of a monitor's stage manager strip.
#[derive(Debug)]
pub struct Frame {
  /// Drawing instructions in back-to-front draw order.
  pub ops: Vec<DrawOp>,

  /// Whether any card is still animating.
  pub is_animating: bool,
}

/// A drawing instruction for the strip renderer.
#[derive(Debug)]
pub enum DrawOp {
  /// One layer of a card, showing a minimized window of the card's
  /// application.
  Card {
    /// ID of the window shown in this layer.
    window_id: Uuid,

    /// Un-transformed layer rectangle; scale is applied about its center
    /// and tilt/perspective about its outer edge (the screen-edge side)
    /// by the renderer.
    rect: Rect,

    /// Signed tilt around the vertical axis in degrees; positive means
    /// the layer's right edge is farther from the viewer.
    tilt_deg: f32,

    /// Scale factor applied about the rectangle's center.
    scale: f32,

    /// Opacity (0..=1).
    opacity: f32,

    /// Whether a still picture is available for the layer's window; a
    /// layer without one is drawn as a placeholder.
    has_picture: bool,

    /// Whether the layer should be blurred (edge fade).
    blur: bool,

    /// Whether this is the card's front layer (its most recently
    /// minimized window). Only the front layer draws a placeholder's
    /// centered icon.
    is_front: bool,
  },

  /// The app icon overlay at the bottom-left corner of a card's front
  /// layer, drawn untilted and unblurred.
  AppIcon {
    /// ID of the card's front window, whose application icon is drawn.
    window_id: Uuid,

    /// Final axis-aligned rectangle in strip-local physical pixels.
    rect: Rect,

    /// Opacity (0..=1), following the card's appear/leave and edge fade.
    opacity: f32,
  },

  /// The label below a card, showing the front window's title.
  Label {
    /// Text of the label.
    text: String,

    /// Rectangle to draw the label in.
    rect: Rect,

    /// Opacity (0..=1).
    opacity: f32,

    /// Whether to right-align the text (strips docked to the right).
    align_right: bool,
  },

  /// The close button of a hovered card.
  CloseButton {
    /// Rectangle to draw the button in.
    rect: Rect,

    /// Opacity (0..=1).
    opacity: f32,
  },
}

/// Pure UI state machine of one monitor's stage manager strip.
///
/// The presenter owns hover, scroll, and animation state and turns
/// snapshots, user input, and elapsed time into [`DrawOp`] lists and
/// [`StageIntent`]s. It performs no rendering, no platform calls, and
/// keeps no clocks: time is passed in via [`Presenter::frame`].
///
/// Cards are keyed by their application (`CardSnapshot::app_key`), so a
/// card keeps its animation state while the minimized windows of the
/// application change.
///
/// All emitted rectangles are computed in floating-point physical
/// pixels in a canonical left-docked space, rounded to the nearest
/// integer pixel, and mirrored for strips docked to the right side.
pub struct Presenter {
  config: StageManagerConfig,
  geometry: StripGeometry,
  visible: bool,
  layout: StripLayout,
  cards: Vec<CardState>,
  leaving: Vec<CardState>,
  hovered: Option<String>,
  cursor: Option<(i32, i32)>,
  pressed: Option<String>,
  scroll: Scroll,
  pictures: HashSet<Uuid>,
}

impl Presenter {
  /// Creates a presenter for a monitor strip with the given config and
  /// overlay geometry.
  pub fn new(config: StageManagerConfig, geometry: StripGeometry) -> Self {
    let layout = StripLayout::new(
      &config,
      geometry.scale_factor,
      geometry.height,
      0,
      Scroll::start(),
    );

    Self {
      config,
      geometry,
      visible: false,
      layout,
      cards: Vec::new(),
      leaving: Vec::new(),
      hovered: None,
      cursor: None,
      pressed: None,
      scroll: Scroll::start(),
      pictures: HashSet::new(),
    }
  }

  /// Reconciles the strip's cards with the given snapshot.
  ///
  /// Cards are keyed by `app_key`: new cards appear at their slot,
  /// missing cards fade out and are then dropped, and cards that stay
  /// keep their animation state and shift to their new slot if it
  /// changed.
  pub fn apply_snapshot(&mut self, strip: MonitorStrip) {
    self.visible = strip.is_visible;

    let mut previous = std::mem::take(&mut self.cards);
    let mut next = Vec::with_capacity(strip.cards.len());

    for snapshot in strip.cards {
      let state = match Self::take_card(&mut previous, &snapshot.app_key)
        .or_else(|| Self::take_card(&mut self.leaving, &snapshot.app_key))
      {
        Some(mut card) => {
          card.data = snapshot;
          card.leaving = false;
          card.appear.retarget(1.0, APPEAR_DURATION_SECS, APPEAR_ZETA);
          card
        }
        None => CardState::new(snapshot),
      };

      next.push(state);
    }

    // Cards missing from the snapshot fade out at their last position.
    for mut card in previous {
      if card.visible {
        card.leaving = true;
        card.appear.retarget(0.0, APPEAR_DURATION_SECS, APPEAR_ZETA);
        self.leaving.push(card);
      }
    }

    self.cards = next;
    self.relayout();
  }

  /// Forgets picture availability for windows that are no longer in any
  /// card (including leaving ones), so a returning window starts as a
  /// placeholder again.
  fn forget_stale_pictures(&mut self) {
    let live: HashSet<Uuid> = self
      .cards
      .iter()
      .chain(self.leaving.iter())
      .flat_map(|card| {
        card.data.windows.iter().map(|window| window.window_id)
      })
      .collect();

    self.pictures.retain(|window_id| live.contains(window_id));
  }

  /// Removes the card with the given application key from the list,
  /// returning it.
  fn take_card(
    cards: &mut Vec<CardState>,
    app_key: &str,
  ) -> Option<CardState> {
    let position =
      cards.iter().position(|card| card.data.app_key == app_key)?;

    Some(cards.remove(position))
  }

  /// Advances the strip by `dt_seconds` and returns the drawing
  /// instructions for the new time.
  ///
  /// While the strip is not visible, no time advances and the frame is
  /// empty.
  pub fn frame(&mut self, dt_seconds: f32) -> Frame {
    if !self.visible || (self.cards.is_empty() && self.leaving.is_empty())
    {
      return Frame {
        ops: Vec::new(),
        is_animating: false,
      };
    }

    let dt = dt_seconds.max(0.0);

    for card in self.cards.iter_mut().chain(self.leaving.iter_mut()) {
      card.y.advance(dt);
      card.appear.advance(dt);
      card.hover.advance(dt);
    }

    // Leaving cards are dropped once their fade has settled; their
    // windows may then no longer be in any card.
    self.leaving.retain(|card| card.appear.is_animating());
    self.forget_stale_pictures();

    let ops = self.build_ops();
    let is_animating =
      self.cards.iter().chain(self.leaving.iter()).any(|card| {
        card.y.is_animating()
          || card.appear.is_animating()
          || card.hover.is_animating()
      });

    Frame { ops, is_animating }
  }

  /// Moves the cursor to the given strip-local position, updating the
  /// hovered card.
  pub fn on_cursor_move(&mut self, x: i32, y: i32) {
    self.cursor = Some((x, y));

    let (x, y) = self.local_point(x, y);
    let hovered = self
      .layout
      .card_at(x, y)
      .and_then(|index| self.cards.get(index))
      .map(|card| card.data.app_key.clone());

    if hovered != self.hovered {
      let previous = self.hovered.clone();
      self.retarget_hover(previous.as_deref(), 0.0);
      self.retarget_hover(hovered.as_deref(), 1.0);
      self.hovered = hovered;
    }
  }

  /// Clears the cursor, un-hovering the hovered card.
  pub fn on_cursor_leave(&mut self) {
    self.cursor = None;

    let hovered = self.hovered.take();
    self.retarget_hover(hovered.as_deref(), 0.0);
  }

  /// Updates the overlay geometry, re-laying out the strip.
  ///
  /// Cards whose slot changed slide to it with the shift spring; their
  /// animation state is otherwise kept.
  pub fn set_geometry(&mut self, geometry: StripGeometry) {
    self.geometry = geometry;
    self.relayout();
  }

  /// Applies a wheel delta, scrolling the strip only when the cards
  /// overflow the layout's capacity.
  ///
  /// Wheel deltas accumulate; every 120 units moves the visible page by
  /// one card. While every card fits, wheel input is dropped and the
  /// scroll position is reset, so a later overflowing card starts at the
  /// first card.
  pub fn on_wheel(&mut self, delta: i32) {
    let card_count = self.cards.len();

    if self.layout.capacity >= card_count {
      self.scroll = Scroll::start();
      return;
    }

    if self
      .scroll
      .on_wheel(delta, card_count, self.layout.capacity)
    {
      self.relayout();
    }
  }

  /// Reports whether a still picture is available for the given window.
  ///
  /// Card layers of windows without a reported picture are drawn as
  /// placeholders by the renderer.
  pub fn set_picture_available(
    &mut self,
    window_id: Uuid,
    available: bool,
  ) {
    if available {
      self.pictures.insert(window_id);
    } else {
      self.pictures.remove(&window_id);
    }
  }

  /// Whether the strip is currently shown.
  pub fn is_strip_visible(&self) -> bool {
    self.visible
  }

  /// Records a left button press at the current cursor position.
  pub fn on_button_down(&mut self) {
    self.pressed = self.hovered.clone();
  }

  /// Ends a left button press, returning the intent the click produced.
  ///
  /// A click is a press and release on the same card: releasing on the
  /// close button of the hovered card closes all of its windows,
  /// releasing elsewhere on the card restores and focuses all of its
  /// windows, and releasing anywhere else yields no intent. Window IDs
  /// are ordered front window first, as in the card snapshot.
  pub fn on_button_up(&mut self) -> Option<StageIntent> {
    let pressed = self.pressed.take()?;

    if self.hovered.as_deref() != Some(pressed.as_str()) {
      return None;
    }

    let card = self
      .cards
      .iter()
      .find(|card| card.data.app_key == pressed)?;

    let window_ids: Vec<Uuid> = card
      .data
      .windows
      .iter()
      .map(|window| window.window_id)
      .collect();

    if self.is_cursor_on_close_button(card) {
      return Some(StageIntent::CloseWindows { window_ids });
    }

    Some(StageIntent::RestoreWindows { window_ids })
  }

  /// Whether the current cursor is on the card's close button.
  fn is_cursor_on_close_button(&self, card: &CardState) -> bool {
    self.cursor.is_some_and(|(x, y)| {
      let (x, y) = self.local_point(x, y);

      self.close_button_rect(card).contains_point(&Point { x, y })
    })
  }

  /// Converts a strip-local point to left-docked space, mirroring the x
  /// coordinate for strips docked to the right.
  fn local_point(&self, x: i32, y: i32) -> (i32, i32) {
    if self.is_right_docked() {
      (self.geometry.width - x, y)
    } else {
      (x, y)
    }
  }

  /// Mirrors a left-docked rectangle into strip-local space for strips
  /// docked to the right (`x' = width - x - w`).
  fn mirrored(&self, rect: Rect) -> Rect {
    if self.is_right_docked() {
      Rect::from_xy(
        self.geometry.width - rect.right,
        rect.top,
        rect.width(),
        rect.height(),
      )
    } else {
      rect
    }
  }

  /// Whether the strip is docked to the right side of the screen.
  fn is_right_docked(&self) -> bool {
    self.config.side == StripSide::Right
  }

  /// Design unit of the strip: the monitor's scale factor multiplied by
  /// the `card_width` ratio (see [`design_unit`]).
  fn unit(&self) -> f32 {
    design_unit(&self.config, self.geometry.scale_factor)
  }

  /// Rectangle of the card's close button, in left-docked space.
  ///
  /// The button is 20 x 20 logical px, inset 4 px at the top-right
  /// corner of the card.
  fn close_button_rect(&self, card: &CardState) -> Rect {
    let unit = self.unit();
    let size = scaled(visuals::CLOSE_BUTTON_SIZE, unit);
    let inset = scaled(visuals::CLOSE_BUTTON_INSET, unit);
    let card_rect = self.card_rect(card);

    Rect::from_xy(
      card_rect.right - inset - size,
      card_rect.top + inset,
      size,
      size,
    )
  }

  /// Starts the hover spring of the card with the given application key
  /// towards `to`, if such a card exists.
  fn retarget_hover(&mut self, app_key: Option<&str>, to: f32) {
    let Some(app_key) = app_key else {
      return;
    };

    if let Some(card) = self
      .cards
      .iter_mut()
      .find(|card| card.data.app_key == app_key)
    {
      card.hover.retarget(to, SHIFT_DURATION_SECS, SHIFT_ZETA);
    }
  }

  /// Recomputes the strip layout and updates each card's slot.
  // LINT: Slot positions are small pixel values; the casts are bounded
  // and safe.
  #[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
  )]
  fn relayout(&mut self) {
    let layout = StripLayout::new(
      &self.config,
      self.geometry.scale_factor,
      self.geometry.height,
      self.cards.len(),
      self.scroll,
    );

    for (slot, placement) in layout.cards.iter().enumerate() {
      let card = &mut self.cards[placement.index];

      card.slot = slot;
      card.slot_rect = placement.rect.clone();
      card.edge_fade = placement.edge_fade;

      let slot_y = placement.rect.y() as f32;
      // LINT: Slot positions are integer-derived, so an exact
      // comparison is intentional.
      #[allow(clippy::float_cmp)]
      let slot_changed = slot_y != card.y.target;

      if placement.visible {
        if !card.visible {
          // First appearance: snap to the slot and fade in.
          card.y.snap(slot_y);
          card.appear =
            Anim::spring(0.0, 1.0, APPEAR_DURATION_SECS, APPEAR_ZETA);
        } else if slot_changed {
          // The card moved to another slot; slide with the shift
          // spring.
          card.y.retarget(slot_y, SHIFT_DURATION_SECS, SHIFT_ZETA);
        }

        card.visible = true;
      } else {
        // Off-page cards sit at rest at their slot; they cannot be
        // hovered.
        card.y.snap(slot_y);
        card.hover.snap(0.0);
        card.visible = false;
      }
    }

    // The hovered card must exist and be visible.
    let hovered_visible = self.hovered.as_ref().is_some_and(|app_key| {
      self
        .cards
        .iter()
        .any(|card| &card.data.app_key == app_key && card.visible)
    });
    if !hovered_visible {
      self.hovered = None;
    }

    self.layout = layout;
  }

  /// Collects the ops of one frame in draw order.
  ///
  /// Leaving cards are drawn first (underneath the remaining content),
  /// cards are drawn from the bottom slot up, and the hovered card is
  /// drawn last, on top of everything.
  fn build_ops(&self) -> Vec<DrawOp> {
    let mut order: Vec<&CardState> =
      self.cards.iter().filter(|card| card.visible).collect();
    order.sort_by_key(|card| Reverse(card.slot));

    if let Some(position) = order.iter().position(|card| {
      self.hovered.as_deref() == Some(card.data.app_key.as_str())
    }) {
      let hovered = order.remove(position);
      order.push(hovered);
    }

    let mut ops: Vec<DrawOp> = self
      .leaving
      .iter()
      .flat_map(|card| self.card_ops(card))
      .collect();

    ops.extend(order.iter().flat_map(|card| self.card_ops(card)));

    ops
  }

  /// Drawing instructions of a single card.
  ///
  /// Emits the card's layers from the back layer to the front layer,
  /// then the app icon overlay, the label, and (while hovered) the close
  /// button. Cards at a clipped edge of the strip are blurred and dimmed,
  /// except the hovered card; the app icon follows the opacity but is
  /// never blurred.
  fn card_ops(&self, card: &CardState) -> Vec<DrawOp> {
    let Some(front_window) = card.data.windows.first() else {
      return Vec::new();
    };

    let is_hovered =
      self.hovered.as_deref() == Some(card.data.app_key.as_str());
    // LINT: `edge_fade` is exactly 0 or 1 from the layout, so an exact
    // comparison is intentional.
    #[allow(clippy::float_cmp)]
    let faded = card.edge_fade == 1.0 && !is_hovered;
    let opacity = if faded {
      card.appear.value * visuals::EDGE_FADE_OPACITY
    } else {
      card.appear.value
    };
    let tilt_deg = if self.is_right_docked() {
      -card.tilt()
    } else {
      card.tilt()
    };
    let scale = card.scale();

    let layer_count =
      card.data.windows.len().min(visuals::MAX_CARD_LAYERS);
    let mut ops = Vec::with_capacity(layer_count + 3);

    for depth in (0..layer_count).rev() {
      let window = &card.data.windows[depth];

      ops.push(DrawOp::Card {
        window_id: window.window_id,
        rect: self.mirrored(self.layer_rect(card, depth)),
        tilt_deg,
        scale,
        opacity,
        has_picture: self.pictures.contains(&window.window_id),
        blur: faded,
        is_front: depth == 0,
      });
    }

    ops.push(DrawOp::AppIcon {
      window_id: front_window.window_id,
      rect: self.mirrored(self.app_icon_rect(card)),
      opacity,
    });

    ops.push(DrawOp::Label {
      text: front_window.title.clone(),
      rect: self.mirrored(self.label_rect(card)),
      opacity,
      align_right: self.is_right_docked(),
    });

    if is_hovered {
      ops.push(DrawOp::CloseButton {
        rect: self.mirrored(self.close_button_rect(card)),
        opacity,
      });
    }

    ops
  }

  /// Height of the card's slot box (its slot rect minus the label zone).
  fn box_height(&self, card: &CardState) -> i32 {
    card.slot_rect.height() - scaled(visuals::LABEL_HEIGHT, self.unit())
  }

  /// Width and height of a card at rest, in physical pixels.
  // LINT: Card sizes are bounded by config validation.
  #[allow(clippy::cast_precision_loss)]
  fn card_size(&self) -> (f32, f32) {
    let width = self.config.card_width as f32 * self.geometry.scale_factor;

    (width, width * visuals::CARD_ASPECT)
  }

  /// Rectangle of the card's label zone, below the slot box.
  ///
  /// The label is indented by the part of the app icon that overlaps the
  /// label zone plus a small gap, so the text starts to the right of the
  /// corner icon.
  // LINT: Pixel values are bounded; rounding happens once per rect.
  #[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
  )]
  fn label_rect(&self, card: &CardState) -> Rect {
    let unit = self.unit();
    let label_height = scaled(visuals::LABEL_HEIGHT, unit);
    let indent = (1.0 - visuals::APP_ICON_LEFT_OVERHANG)
      * visuals::APP_ICON_SIZE
      * unit
      + visuals::APP_ICON_LABEL_GAP * unit;
    let (card_width, _) = self.card_size();

    let top = card.y.value + self.box_height(card) as f32;

    rounded_rect(
      card.slot_rect.x() as f32 + indent,
      top,
      card_width - indent,
      label_height as f32,
    )
  }

  /// Rectangle of the app icon of a card in left-docked space.
  ///
  /// The icon is anchored to the outer bottom-left corner of the card's
  /// scaled front rect: it overhangs the left edge and hangs below the
  /// bottom edge by fixed fractions of the icon size. The icon scales
  /// with the card's current appear and hover scale, and is never
  /// tilted.
  // LINT: Pixel values are bounded; rounding happens once per rect.
  #[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
  )]
  fn app_icon_rect(&self, card: &CardState) -> Rect {
    let card_rect = self.card_rect(card);
    let scale = card.scale();

    let center_x =
      f32::midpoint(card_rect.left as f32, card_rect.right as f32);
    let center_y =
      f32::midpoint(card_rect.top as f32, card_rect.bottom as f32);
    let scaled_left = center_x - card_rect.width() as f32 * scale / 2.0;
    let scaled_bottom = center_y + card_rect.height() as f32 * scale / 2.0;

    let size = visuals::APP_ICON_SIZE * self.unit() * scale;
    let left = scaled_left - visuals::APP_ICON_LEFT_OVERHANG * size;
    let top =
      scaled_bottom - (1.0 - visuals::APP_ICON_BOTTOM_OVERHANG) * size;

    rounded_rect(left, top, size, size)
  }

  /// Rectangle of the front layer of a card in left-docked space.
  fn card_rect(&self, card: &CardState) -> Rect {
    self.layer_rect(card, 0)
  }

  /// Rectangle of a card layer in left-docked space.
  ///
  /// Depth 0 is the front layer, sitting at the bottom of the slot box
  /// with the card's configured dimensions. Each layer behind it (depth
  /// `k`) shrinks by `STACK_SHRINK` per depth, shifts up by `k` stack
  /// steps and towards the stage by `STACK_INWARD_FACTOR` stack steps,
  /// where a stack step is `STACK_STEP_RATIO` of the card height.
  // LINT: Pixel values are bounded; rounding happens once per rect.
  #[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
  )]
  fn layer_rect(&self, card: &CardState, depth: usize) -> Rect {
    let (card_width, card_height) = self.card_size();
    let front_left = card.slot_rect.x() as f32;
    let front_top =
      card.y.value + self.box_height(card) as f32 - card_height;
    let center_x = front_left + card_width / 2.0;
    let center_y = front_top + card_height / 2.0;

    let step = visuals::STACK_STEP_RATIO * card_height;
    let depth_f = depth as f32;
    let shrink = 1.0 - visuals::STACK_SHRINK * depth_f;
    let width = card_width * shrink;
    let height = card_height * shrink;
    let offset = depth_f * step;
    let layer_center_x = center_x + visuals::STACK_INWARD_FACTOR * offset;
    let layer_center_y = center_y - offset;

    rounded_rect(
      layer_center_x - width / 2.0,
      layer_center_y - height / 2.0,
      width,
      height,
    )
  }
}

#[cfg(test)]
mod tests {
  use uuid::Uuid;
  use wm_common::{StageManagerConfig, StripSide};
  use wm_platform::Rect;

  use crate::stage_manager::{
    intent::StageIntent,
    presenter::{DrawOp, Frame, Presenter, StripGeometry},
    snapshot::{CardSnapshot, CardWindowSnapshot, MonitorStrip},
  };

  /// Creates an enabled stage manager config with default visuals.
  fn config() -> StageManagerConfig {
    StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    }
  }

  /// Strip geometry for the reserved width worked example (defaults,
  /// scale factor 1.0, 1080p minus a 50 px taskbar).
  fn geometry() -> StripGeometry {
    StripGeometry {
      width: 235,
      height: 1030,
      scale_factor: 1.0,
    }
  }

  /// Creates a card window snapshot for the given window.
  fn window(window_id: Uuid, title: &str) -> CardWindowSnapshot {
    CardWindowSnapshot {
      window_id,
      native_window_id: wm_platform::WindowId(1),
      title: title.to_string(),
    }
  }

  /// Creates an app card snapshot with the given windows, front first.
  fn card(
    app_key: &str,
    windows: Vec<CardWindowSnapshot>,
  ) -> CardSnapshot {
    CardSnapshot {
      app_key: app_key.to_string(),
      windows,
    }
  }

  /// Creates a single-window app card titled `title`.
  fn single_card(
    app_key: &str,
    window_id: Uuid,
    title: &str,
  ) -> CardSnapshot {
    card(app_key, vec![window(window_id, title)])
  }

  /// Creates a visible strip with the given cards.
  fn strip(cards: Vec<CardSnapshot>) -> MonitorStrip {
    MonitorStrip {
      device_name: "DISPLAY1".to_string(),
      bounds: Rect::from_xy(0, 0, 1920, 1080),
      working_area: Rect::from_xy(0, 0, 1920, 1030),
      scale_factor: 1.0,
      is_visible: true,
      cards,
      live_windows: Vec::new(),
    }
  }

  /// Creates `count` single-window cards titled "1" to "n" in snapshot
  /// order, along with their window IDs.
  fn cards_with_titles(count: usize) -> (Vec<CardSnapshot>, Vec<Uuid>) {
    let ids: Vec<Uuid> = (0..count).map(|_| Uuid::new_v4()).collect();
    let cards = ids
      .iter()
      .enumerate()
      .map(|(index, id)| {
        single_card(
          &format!("app-{}", index + 1),
          *id,
          &(index + 1).to_string(),
        )
      })
      .collect();

    (cards, ids)
  }

  /// Advances the presenter one frame at a time until it stops
  /// animating (bounded so a broken animation cannot loop forever).
  fn settle(presenter: &mut Presenter) {
    for _ in 0..40 {
      if !presenter.frame(0.05).is_animating {
        return;
      }
    }
  }

  /// Accessors of a card layer op.
  struct LayerOp {
    /// Un-transformed layer rectangle.
    rect: Rect,
    /// Signed tilt in degrees.
    tilt_deg: f32,
    /// Scale about the center.
    scale: f32,
    /// Opacity.
    opacity: f32,
    /// Whether the layer has a picture.
    has_picture: bool,
    /// Whether the layer is blurred.
    blur: bool,
    /// Whether the layer is the card's front layer.
    is_front: bool,
  }

  /// Finds the card layer op showing the given window.
  fn layer(frame: &Frame, window_id: Uuid) -> LayerOp {
    frame
      .ops
      .iter()
      .find_map(|op| match op {
        DrawOp::Card {
          window_id: id,
          rect,
          tilt_deg,
          scale,
          opacity,
          has_picture,
          blur,
          is_front,
        } if *id == window_id => Some(LayerOp {
          rect: rect.clone(),
          tilt_deg: *tilt_deg,
          scale: *scale,
          opacity: *opacity,
          has_picture: *has_picture,
          blur: *blur,
          is_front: *is_front,
        }),
        _ => None,
      })
      .unwrap_or_else(|| panic!("expected a card op"))
  }

  /// Window IDs of the card layer ops in draw order.
  fn layer_order(frame: &Frame) -> Vec<Uuid> {
    frame
      .ops
      .iter()
      .filter_map(|op| match op {
        DrawOp::Card { window_id, .. } => Some(*window_id),
        _ => None,
      })
      .collect()
  }

  /// Rectangle of the card layer op showing the given window.
  fn card_rect(frame: &Frame, window_id: Uuid) -> Rect {
    layer(frame, window_id).rect
  }

  /// Tilt and scale of the card layer op showing the given window.
  fn tilt_scale(frame: &Frame, window_id: Uuid) -> (f32, f32) {
    let layer = layer(frame, window_id);

    (layer.tilt_deg, layer.scale)
  }

  /// Whether the card layer op showing the given window expects a
  /// picture.
  fn has_picture(frame: &Frame, window_id: Uuid) -> bool {
    layer(frame, window_id).has_picture
  }

  /// Opacity and blur of the card layer op showing the given window.
  fn opacity_blur(frame: &Frame, window_id: Uuid) -> (f32, bool) {
    let layer = layer(frame, window_id);

    (layer.opacity, layer.blur)
  }

  /// Finds the app icon op of the card whose front window is the given
  /// window, returning its rect and opacity.
  fn app_icon(frame: &Frame, window_id: Uuid) -> (Rect, f32) {
    frame
      .ops
      .iter()
      .find_map(|op| match op {
        DrawOp::AppIcon {
          window_id: id,
          rect,
          opacity,
        } if *id == window_id => Some((rect.clone(), *opacity)),
        _ => None,
      })
      .unwrap_or_else(|| panic!("expected an app icon op"))
  }

  /// Finds the label op showing the given text.
  fn label(frame: &Frame, text: &str) -> (Rect, f32, bool) {
    frame
      .ops
      .iter()
      .find_map(|op| match op {
        DrawOp::Label {
          text: label_text,
          rect,
          opacity,
          align_right,
        } if label_text == text => {
          Some((rect.clone(), *opacity, *align_right))
        }
        _ => None,
      })
      .unwrap_or_else(|| panic!("expected a label op"))
  }

  #[test]
  fn idle_presenter_is_not_animating() {
    let mut presenter = Presenter::new(config(), geometry());

    let frame = presenter.frame(0.016);

    assert!(!frame.is_animating);
  }

  /// A new card starts the appear spring at opacity 0 and scale 0.9 and
  /// comes to rest (opacity 1, scale 1, not animating) once the spring
  /// has settled.
  #[test]
  fn appearing_card_fades_in_from_scaled_down_to_rest() {
    let window_id = Uuid::new_v4();
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![single_card(
      "app", window_id, "window",
    )]));

    let first = presenter.frame(0.0);

    let appearing = layer(&first, window_id);
    assert_eq!(appearing.opacity, 0.0);
    assert_eq!(appearing.scale, 0.9);
    assert!(first.is_animating);

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    let resting = layer(&settled, window_id);
    assert_eq!(resting.opacity, 1.0);
    assert_eq!(resting.scale, 1.0);
    assert!(!settled.is_animating);
  }

  /// A card removed from the snapshot fades out with the appear spring
  /// and is dropped from the ops once faded.
  #[test]
  fn removed_card_fades_out_then_produces_no_ops() {
    let staying_id = Uuid::new_v4();
    let removed_id = Uuid::new_v4();
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![
      single_card("staying", staying_id, "1"),
      single_card("removed", removed_id, "2"),
    ]));
    settle(&mut presenter);

    presenter.apply_snapshot(strip(vec![single_card(
      "staying", staying_id, "1",
    )]));
    let fading = presenter.frame(0.016);

    let fading_layer = layer(&fading, removed_id);
    assert!(fading_layer.opacity < 1.0);
    assert!(fading.is_animating);

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    assert!(
      !settled
        .ops
        .iter()
        .any(|op| matches!(op, DrawOp::Card { window_id, .. } if *window_id == removed_id)),
      "expected no ops for the removed card after the fade"
    );
  }

  /// A card whose position in the snapshot changed slides to its new slot
  /// with the shift spring and settles exactly on its slot.
  ///
  /// Uses 6 cards so the visible page fills the capacity: slot ys are 35
  /// and 201, and the front card sits 18 px above the slot box bottom,
  /// so the card tops are 53 and 219.
  #[test]
  fn reordered_card_slides_to_new_slot_and_settles_exactly() {
    let (cards, ids) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards.clone()));
    settle(&mut presenter);

    // Swap the first two cards: the card on slot 1 slides from card top
    // y = 219 to card top y = 53.
    let mut reordered = cards.clone();
    reordered.swap(0, 1);
    presenter.apply_snapshot(strip(reordered));
    let sliding = presenter.frame(0.05);

    assert!(sliding.is_animating);

    let sliding_rect = card_rect(&sliding, ids[1]);
    assert!(
      sliding_rect.y() > 53 && sliding_rect.y() < 219,
      "expected the card to be mid-slide, got y = {}",
      sliding_rect.y()
    );

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    assert_eq!(card_rect(&settled, ids[1]).y(), 53);
    assert!(!settled.is_animating);
  }

  /// Hovering a card straightens it upright (0 deg) and scales it to 1.06
  /// while its neighbour keeps its rest tilt; leaving the cursor
  /// restores 24 deg and scale 1.0.
  #[test]
  fn hovering_straightens_card_and_leaving_restores_tilt() {
    let (cards, ids) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    // Center of card 0's hit box (24, 35, 176 x 154).
    presenter.on_cursor_move(112, 112);
    settle(&mut presenter);

    let hovered = presenter.frame(0.0);
    let (tilt, scale) = tilt_scale(&hovered, ids[0]);
    assert_eq!(tilt, 0.0);
    assert_eq!(scale, 1.06);

    // The neighbour keeps its rest tilt and scale.
    let (neighbour_tilt, neighbour_scale) = tilt_scale(&hovered, ids[1]);
    assert_eq!(neighbour_tilt, 24.0);
    assert_eq!(neighbour_scale, 1.0);

    presenter.on_cursor_leave();
    settle(&mut presenter);

    let restored = presenter.frame(0.0);
    let (tilt, scale) = tilt_scale(&restored, ids[0]);
    assert_eq!(tilt, 24.0);
    assert_eq!(scale, 1.0);
  }

  /// Clicking (press + release on the same card) restores and focuses
  /// every window of the card, front window first, including windows
  /// beyond the three drawn layers.
  #[test]
  fn click_on_card_restores_all_windows_of_card() {
    let windows: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
    let card_windows: Vec<CardWindowSnapshot> = windows
      .iter()
      .enumerate()
      .map(|(index, id)| window(*id, &format!("w{index}")))
      .collect();

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![card("chrome", card_windows)]));
    settle(&mut presenter);

    // The single card is centered: slot rect (24, 450, 176 x 154).
    presenter.on_cursor_move(112, 527);
    presenter.on_button_down();

    assert_eq!(
      presenter.on_button_up(),
      Some(StageIntent::RestoreWindows {
        window_ids: windows
      })
    );
  }

  /// Releasing on the close button of the hovered card closes every
  /// window of the card, front window first.
  ///
  /// The close button is 20 x 20 logical px, inset 4 px at the top-right
  /// corner of the front card: with card 0 at (24, 53, 176 x 112), the
  /// button spans (176, 57, 20 x 20).
  #[test]
  fn click_on_close_button_closes_all_windows_of_card() {
    let front = Uuid::new_v4();
    let back = Uuid::new_v4();
    let (mut cards, _) = cards_with_titles(5);
    cards.insert(
      0,
      card("chrome", vec![window(front, "front"), window(back, "back")]),
    );

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    presenter.on_cursor_move(186, 67);
    presenter.on_button_down();

    assert_eq!(
      presenter.on_button_up(),
      Some(StageIntent::CloseWindows {
        window_ids: vec![front, back]
      })
    );
  }

  /// Pressing on one card and releasing on another card or outside the
  /// cards yields no intent.
  #[test]
  fn press_and_release_on_different_cards_yields_no_intent() {
    let (cards, _) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    // Press on card 0 (center of slot 0), release on card 1 (center of
    // slot 1 at y 201..355).
    presenter.on_cursor_move(112, 112);
    presenter.on_button_down();
    presenter.on_cursor_move(112, 278);

    assert_eq!(presenter.on_button_up(), None);

    // Press on card 0, release outside every card.
    presenter.on_cursor_move(112, 112);
    presenter.on_button_down();
    presenter.on_cursor_move(10, 500);

    assert_eq!(presenter.on_button_up(), None);
  }

  /// Scrolling with the wheel only moves cards once they overflow the
  /// strip's capacity, and cards animate to their new slots.
  ///
  /// Two cards fit into the capacity of 6, so a wheel step changes
  /// nothing; the 2-card page is centered with slot 0 at y = (1030 -
  /// 296) / 2 = 367 and its front card at y = 385. With 7 cards (one
  /// more than the capacity), a wheel step moves every card one slot
  /// down: card 0's front card slides from top y 53 to y 219.
  #[test]
  fn wheel_scrolls_only_when_cards_overflow_capacity() {
    let (cards, ids) = cards_with_titles(2);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    presenter.on_wheel(-120);
    let unchanged = presenter.frame(0.016);

    assert!(!unchanged.is_animating);
    assert_eq!(card_rect(&unchanged, ids[0]).y(), 385);

    let (cards, ids) = cards_with_titles(7);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    // A positive wheel step scrolls towards earlier cards, wrapping the
    // last card in at the top and moving card 0 down one slot.
    presenter.on_wheel(120);
    let sliding = presenter.frame(0.05);

    assert!(sliding.is_animating);

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    assert_eq!(card_rect(&settled, ids[0]).y(), 219);
  }

  /// A card width of 352 is twice the default 176: with a scale factor
  /// of 1.0 the design unit is 2, so the slot box is 260 px tall and the
  /// card pitch is 72 px. On a 1050 px strip three cards fit (capacity),
  /// with slot ys 63, 395, 727. The front card is 352 x 224 and sits at
  /// the bottom of the slot box: (48, 99, 352 x 224).
  ///
  /// The label is indented past the app icon and scales with the same
  /// unit: (115, 323, 285 x 48). The close button is 40 x 40, inset 8 px
  /// at (352, 107). The hovered app icon is (20, 273, 81 x 81).
  #[test]
  fn card_width_scales_presenter_proportionally() {
    let (mut cards, ids) = cards_with_titles(4);
    cards[0] = single_card("work", ids[0], "Work");

    let config = StageManagerConfig {
      card_width: 352,
      ..config()
    };
    let mut presenter = Presenter::new(
      config,
      StripGeometry {
        width: 470,
        height: 1050,
        scale_factor: 1.0,
      },
    );
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    // Hover card 0 (slot rect 48, 63, 352 x 308).
    presenter.on_cursor_move(224, 217);
    settle(&mut presenter);
    let frame = presenter.frame(0.0);

    let front = card_rect(&frame, ids[0]);
    assert_eq!(front, Rect::from_xy(48, 99, 352, 224));
    assert_eq!(front.bottom, 99 + 224);
    assert!(front.bottom <= 395);

    let (label_rect, label_opacity, label_align) = label(&frame, "Work");
    assert_eq!(label_rect, Rect::from_xy(115, 323, 285, 48));
    assert_eq!(label_opacity, 1.0);
    assert!(!label_align);

    let buttons: Vec<Rect> = frame
      .ops
      .iter()
      .filter_map(|op| match op {
        DrawOp::CloseButton { rect, .. } => Some(rect.clone()),
        _ => None,
      })
      .collect();
    assert_eq!(buttons, vec![Rect::from_xy(352, 107, 40, 40)]);

    let (icon_rect, icon_opacity) = app_icon(&frame, ids[0]);
    assert_eq!(icon_rect, Rect::from_xy(20, 273, 81, 81));
    assert_eq!(icon_opacity, 1.0);
  }

  /// Wheeling while every card fits leaves the frame identical, and
  /// adding cards afterwards starts the overflowing page at card 0.
  ///
  /// With 5 cards fitting into the capacity of 6, two wheel steps leave
  /// the frame unchanged. After adding two more cards (7 > capacity 6),
  /// the first visible slot still holds card 0, whose front card top is
  /// at y 53.
  #[test]
  fn wheel_while_all_cards_fit_does_not_leak_into_a_later_overflow() {
    let (mut cards, ids) = cards_with_titles(5);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards.clone()));
    settle(&mut presenter);
    let before = presenter.frame(0.0);
    presenter.on_wheel(-120);
    presenter.on_wheel(-120);
    let after = presenter.frame(0.016);

    assert!(!after.is_animating);
    for id in &ids {
      assert_eq!(card_rect(&before, *id), card_rect(&after, *id));
    }

    let extra_a = Uuid::new_v4();
    let extra_b = Uuid::new_v4();
    cards.push(single_card("extra-a", extra_a, "6"));
    cards.push(single_card("extra-b", extra_b, "7"));
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);
    assert_eq!(card_rect(&frame, ids[0]).y(), 53);
  }

  /// Cards are emitted in draw order: bottom slot first, hovered card
  /// last.
  #[test]
  fn cards_are_emitted_with_bottom_slot_first() {
    let (cards, ids) = cards_with_titles(3);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);
    assert_eq!(layer_order(&frame), vec![ids[2], ids[1], ids[0]]);

    // Hovering card 2 (slot 2 at y 616..770) moves it last, on top of
    // the others.
    presenter.on_cursor_move(112, 693);
    settle(&mut presenter);
    let hovered = presenter.frame(0.0);
    assert_eq!(layer_order(&hovered), vec![ids[1], ids[0], ids[2]]);
  }

  /// The front card sits at the bottom of its slot box and the label is
  /// indented past the app icon, directly below the stack.
  ///
  /// Worked example (defaults, scale factor 1.0, card 0 on slot y 35):
  /// the slot box is 130 px tall, so the front card is (24, 53, 176 x
  /// 112). The label zone starts at y = 165; the app icon indents the
  /// label by 0.78 * 38 + 4 = 33.64 px, so the label is (58, 165, 142 x
  /// 24). The resting app icon overhangs the card's bottom-left corner:
  /// (16, 138, 38 x 38).
  #[test]
  fn card_rect_and_label_match_worked_example() {
    let (mut cards, ids) = cards_with_titles(6);
    cards[0] = single_card("work", ids[0], "Work");

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    assert_eq!(card_rect(&frame, ids[0]), Rect::from_xy(24, 53, 176, 112));

    let (label_rect, label_opacity, align_right) = label(&frame, "Work");
    assert_eq!(label_rect, Rect::from_xy(58, 165, 142, 24));
    assert_eq!(label_opacity, 1.0);
    assert!(!align_right);

    let (icon_rect, icon_opacity) = app_icon(&frame, ids[0]);
    assert_eq!(icon_rect, Rect::from_xy(16, 138, 38, 38));
    assert_eq!(icon_opacity, 1.0);
  }

  /// A card's windows are drawn as stacked layers from the back layer to
  /// the front layer with the reference geometry: depth 1 shrinks by 10%
  /// and shifts up by one 8.96 px step and towards the stage by 1.4
  /// steps; depth 2 shifts by two steps and shrinks by 20%.
  ///
  /// Worked example (defaults, scale factor 1.0, slot 0, front card (24,
  /// 53, 176 x 112), centre (112, 109)):
  /// - depth 1: (45, 50, 158 x 101) [(124.544 - 79.2, 100.04 - 50.4)]
  /// - depth 2: (67, 46, 141 x 90) [(137.088 - 70.4, 91.08 - 44.8)]
  ///
  /// The label shows the front window's title; the app icon uses the
  /// front window's ID.
  #[test]
  fn stacked_layers_are_drawn_back_to_front_with_reference_geometry() {
    let front = Uuid::new_v4();
    let middle = Uuid::new_v4();
    let back = Uuid::new_v4();
    let (mut cards, other_ids) = cards_with_titles(5);
    cards.insert(
      0,
      card(
        "chrome",
        vec![
          window(front, "front-title"),
          window(middle, "middle-title"),
          window(back, "back-title"),
        ],
      ),
    );

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    assert_eq!(
      layer_order(&frame),
      vec![
        other_ids[4],
        other_ids[3],
        other_ids[2],
        other_ids[1],
        other_ids[0],
        back,
        middle,
        front
      ]
    );

    let front_layer = layer(&frame, front);
    assert_eq!(front_layer.rect, Rect::from_xy(24, 53, 176, 112));
    assert!(front_layer.is_front);
    assert_eq!(front_layer.tilt_deg, 24.0);
    assert_eq!(front_layer.scale, 1.0);
    assert_eq!(front_layer.opacity, 1.0);
    assert!(!front_layer.blur);

    let middle_layer = layer(&frame, middle);
    assert_eq!(middle_layer.rect, Rect::from_xy(45, 50, 158, 101));
    assert!(!middle_layer.is_front);
    assert_eq!(middle_layer.tilt_deg, 24.0);
    assert_eq!(middle_layer.scale, 1.0);
    assert_eq!(middle_layer.opacity, 1.0);
    assert!(!middle_layer.blur);

    let back_layer = layer(&frame, back);
    assert_eq!(back_layer.rect, Rect::from_xy(67, 46, 141, 90));
    assert!(!back_layer.is_front);
    assert_eq!(back_layer.tilt_deg, 24.0);
    assert_eq!(back_layer.scale, 1.0);
    assert_eq!(back_layer.opacity, 1.0);
    assert!(!back_layer.blur);

    let (label_rect, _, _) = label(&frame, "front-title");
    assert_eq!(label_rect, Rect::from_xy(58, 165, 142, 24));

    let (icon_rect, _) = app_icon(&frame, front);
    assert_eq!(icon_rect, Rect::from_xy(16, 138, 38, 38));

    // All other cards are drawn before the chrome card at slot 0.
  }

  /// A card draws at most three layers; windows beyond the front three
  /// produce no ops, and the label and app icon still use the front
  /// window.
  #[test]
  fn card_draws_at_most_three_layers() {
    let ids: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
    let windows: Vec<CardWindowSnapshot> = ids
      .iter()
      .enumerate()
      .map(|(index, id)| window(*id, &format!("title-{index}")))
      .collect();

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![card("chrome", windows)]));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    assert_eq!(layer_order(&frame), vec![ids[2], ids[1], ids[0]]);

    let front_layer = layer(&frame, ids[0]);
    assert!(front_layer.is_front);
    let (icon_rect, _) = app_icon(&frame, ids[0]);
    assert_eq!(icon_rect, Rect::from_xy(16, 553, 38, 38));

    let (label_rect, _, _) = label(&frame, "title-0");
    // The single card is centered: slot y 450, label top 450 + 130.
    assert_eq!(label_rect, Rect::from_xy(58, 580, 142, 24));
  }

  /// The resting app icon overhangs the front card's bottom-left corner
  /// by 22% of its size on the left and 30% below; hovering scales the
  /// icon and its offset with the card's 1.06 hover scale.
  ///
  /// Worked example (defaults, scale factor 1.0, slot 0, front card (24,
  /// 53, 176 x 112)):
  /// - rest (scale 1): size 38, left 24 - 8.36 = 15.64 → 16, top 165 -
  ///   26.6 = 138.4 → 138 → (16, 138, 38 x 38).
  /// - hover (scale 1.06): scaled card spans x 18.72..205.28 and y
  ///   49.64..168.36; size 40.28; left 18.72 - 8.8616 = 9.8584 → 10, top
  ///   168.36 - 28.196 = 140.164 → 140 → (10, 140, 40 x 40).
  #[test]
  fn app_icon_rest_and_hover_rects_follow_card_scale() {
    let (cards, ids) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    let resting = presenter.frame(0.0);
    let (rect, opacity) = app_icon(&resting, ids[0]);
    assert_eq!(rect, Rect::from_xy(16, 138, 38, 38));
    assert_eq!(opacity, 1.0);

    presenter.on_cursor_move(112, 112);
    settle(&mut presenter);

    let hovered = presenter.frame(0.0);
    let (rect, opacity) = app_icon(&hovered, ids[0]);
    assert_eq!(rect, Rect::from_xy(10, 140, 40, 40));
    assert_eq!(opacity, 1.0);
  }

  /// A hidden strip produces an empty, non-animating frame.
  #[test]
  fn hidden_strip_emits_nothing() {
    let (cards, _) = cards_with_titles(2);
    let mut presenter = Presenter::new(config(), geometry());
    let mut hidden = strip(cards);
    hidden.is_visible = false;
    presenter.apply_snapshot(hidden);

    let frame = presenter.frame(0.016);

    assert!(frame.ops.is_empty());
    assert!(!frame.is_animating);
  }

  /// Card layers start with `has_picture == false` and flip once the
  /// runtime reports the window's picture as available.
  #[test]
  fn cards_start_without_picture_until_reported_available() {
    let (cards, ids) = cards_with_titles(1);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));

    let first = presenter.frame(0.0);

    assert!(!has_picture(&first, ids[0]));

    presenter.set_picture_available(ids[0], true);
    let second = presenter.frame(0.0);

    assert!(has_picture(&second, ids[0]));
  }

  /// Picture availability is tracked per window, so the layers of one
  /// card carry their own `has_picture` flag.
  #[test]
  fn availability_is_tracked_per_layer() {
    let front = Uuid::new_v4();
    let back = Uuid::new_v4();
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![card(
      "chrome",
      vec![window(front, "front"), window(back, "back")],
    )]));

    let initial = presenter.frame(0.0);
    assert!(!has_picture(&initial, front));
    assert!(!has_picture(&initial, back));

    presenter.set_picture_available(front, true);
    let front_only = presenter.frame(0.0);
    assert!(has_picture(&front_only, front));
    assert!(!has_picture(&front_only, back));

    presenter.set_picture_available(back, true);
    let both = presenter.frame(0.0);
    assert!(has_picture(&both, front));
    assert!(has_picture(&both, back));

    presenter.set_picture_available(front, false);
    let back_only = presenter.frame(0.0);
    assert!(!has_picture(&back_only, front));
    assert!(has_picture(&back_only, back));
  }

  /// Cards at a clipped edge of the strip are emitted blurred with 0.6
  /// opacity (layers and app icon; labels too), and the hovered card is
  /// never faded.
  ///
  /// With 7 cards on a capacity of 6, the first and last visible slots
  /// are edge-faded.
  #[test]
  fn edge_faded_card_blurs_and_hovered_card_never_fades() {
    let (cards, ids) = cards_with_titles(7);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);
    let (opacity, blur) = opacity_blur(&frame, ids[0]);
    assert_eq!(opacity, 0.6);
    assert!(blur);

    let (_, icon_opacity) = app_icon(&frame, ids[0]);
    assert_eq!(icon_opacity, 0.6);

    // Hover card 0: it loses the fade while slot 5's card keeps it.
    presenter.on_cursor_move(112, 112);
    settle(&mut presenter);
    let hovered = presenter.frame(0.0);

    let (hover_opacity, hover_blur) = opacity_blur(&hovered, ids[0]);
    assert_eq!(hover_opacity, 1.0);
    assert!(!hover_blur);

    let (_, hover_icon_opacity) = app_icon(&hovered, ids[0]);
    assert_eq!(hover_icon_opacity, 1.0);

    let (last_opacity, last_blur) = opacity_blur(&hovered, ids[5]);
    assert_eq!(last_opacity, 0.6);
    assert!(last_blur);

    let (_, last_icon_opacity) = app_icon(&hovered, ids[5]);
    assert_eq!(last_icon_opacity, 0.6);
  }

  /// The close button is emitted only while its card is hovered, inset
  /// 4 px at the top-right corner of the front card.
  #[test]
  fn close_button_is_emitted_only_while_hovered() {
    let (cards, _) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    let resting = presenter.frame(0.0);
    assert!(
      !resting
        .ops
        .iter()
        .any(|op| matches!(op, DrawOp::CloseButton { .. })),
      "expected no close button while not hovered"
    );

    presenter.on_cursor_move(112, 112);
    settle(&mut presenter);
    let hovered = presenter.frame(0.0);

    let buttons: Vec<Rect> = hovered
      .ops
      .iter()
      .filter_map(|op| match op {
        DrawOp::CloseButton { rect, .. } => Some(rect.clone()),
        _ => None,
      })
      .collect();

    // Front card 0 spans (24, 53, 176 x 112), so the 20 x 20 button is
    // at (176, 57).
    assert_eq!(buttons, vec![Rect::from_xy(176, 57, 20, 20)]);
  }

  /// A right-docked strip mirrors every rectangle horizontally (x' =
  /// width - x - w), negates the tilt sign, and right-aligns labels.
  ///
  /// Worked example (defaults, scale factor 1.0, 235 px strip): front
  /// card 0 (24, 53, 176 x 112) mirrors to (35, 53) with tilt -24 deg,
  /// the indented label zone (58, 165, 142 x 24) mirrors to (35, 165),
  /// and the app icon (16, 138, 38 x 38) mirrors to (181, 138).
  #[test]
  fn right_docked_strip_mirrors_x_and_negates_tilt() {
    let config = StageManagerConfig {
      side: StripSide::Right,
      ..config()
    };
    let (mut cards, ids) = cards_with_titles(6);
    cards[0] = single_card("work", ids[0], "Work");
    let mut presenter = Presenter::new(config, geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    assert_eq!(card_rect(&frame, ids[0]), Rect::from_xy(35, 53, 176, 112));

    let (tilt, _) = tilt_scale(&frame, ids[0]);
    assert_eq!(tilt, -24.0);

    let (label_rect, _, align_right) = label(&frame, "Work");
    assert_eq!(label_rect, Rect::from_xy(35, 165, 142, 24));
    assert!(align_right);

    let (icon_rect, icon_opacity) = app_icon(&frame, ids[0]);
    assert_eq!(icon_rect, Rect::from_xy(181, 138, 38, 38));
    assert_eq!(icon_opacity, 1.0);
  }

  /// Picture availability is forgotten for windows that are no longer
  /// in any card, so a returning window starts as a placeholder again.
  #[test]
  fn availability_is_forgotten_when_window_leaves_all_cards() {
    let window_id = Uuid::new_v4();
    let mut presenter = Presenter::new(config(), geometry());
    presenter
      .apply_snapshot(strip(vec![single_card("app", window_id, "1")]));
    presenter.set_picture_available(window_id, true);
    settle(&mut presenter);

    presenter.apply_snapshot(strip(Vec::new()));
    settle(&mut presenter);

    // The same window returns in a new card.
    presenter
      .apply_snapshot(strip(vec![single_card("app", window_id, "1")]));

    let frame = presenter.frame(0.0);

    assert!(!has_picture(&frame, window_id));
  }

  /// Changing the overlay geometry re-lays out the strip: cards whose
  /// slot moved slide to it with the shift spring, and their animation
  /// state is otherwise kept (no appear restart).
  ///
  /// A 1230 px strip re-centers the 2-card page: slot 0 moves from y 367
  /// to y 467, so the front card moves from y 385 to y 485.
  #[test]
  fn set_geometry_relayouts_cards_to_new_slots() {
    let (cards, ids) = cards_with_titles(2);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    presenter.set_geometry(StripGeometry {
      width: 235,
      height: 1230,
      scale_factor: 1.0,
    });
    let sliding = presenter.frame(0.05);

    assert!(sliding.is_animating);

    let mid_y = card_rect(&sliding, ids[0]).y();
    assert!(
      mid_y > 385 && mid_y < 485,
      "expected the card to be mid-slide, got y = {mid_y}"
    );

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    assert_eq!(card_rect(&settled, ids[0]).y(), 485);
    assert!(!settled.is_animating);

    // The card did not re-appear.
    let (opacity, _) = opacity_blur(&settled, ids[0]);
    assert_eq!(opacity, 1.0);
  }

  /// A card brought back before its fade has settled fades back in and
  /// comes to rest; it is not treated as leaving.
  #[test]
  fn returning_card_fades_back_in_and_settles() {
    let window_id = Uuid::new_v4();
    let mut presenter = Presenter::new(config(), geometry());
    presenter
      .apply_snapshot(strip(vec![single_card("app", window_id, "1")]));
    settle(&mut presenter);

    presenter.apply_snapshot(strip(Vec::new()));
    presenter.frame(0.05);

    // The same app returns before its fade has settled.
    presenter
      .apply_snapshot(strip(vec![single_card("app", window_id, "1")]));

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    assert!(!settled.is_animating);

    let (opacity, _) = opacity_blur(&settled, window_id);
    assert_eq!(opacity, 1.0);
  }
}
