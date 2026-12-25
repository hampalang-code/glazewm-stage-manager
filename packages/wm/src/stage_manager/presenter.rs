use std::{cmp::Reverse, collections::HashSet};

use uuid::Uuid;
use wm_common::{StageManagerConfig, StripSide};
use wm_platform::{Point, Rect};

use super::{
  intent::StageIntent,
  layout::{Scroll, StripLayout},
  snapshot::{MonitorStrip, PileSnapshot},
  spring::{
    Spring, APPEAR_DURATION_SECS, APPEAR_ZETA, SHIFT_DURATION_SECS,
    SHIFT_ZETA,
  },
  visuals,
};

/// Scale a pile starts at when it appears.
const APPEAR_SCALE: f32 = 0.9;

/// Size of a pile's close button, in logical pixels.
const CLOSE_BUTTON_SIZE: f32 = 20.0;

/// Inset of a pile's close button from the front card's corner, in
/// logical pixels.
const CLOSE_BUTTON_INSET: f32 = 4.0;

/// Size of a pile's badge, in logical pixels.
const BADGE_SIZE: (f32, f32) = (24.0, 16.0);

/// Inset of a pile's badge from the front card's corner, in logical
/// pixels.
const BADGE_INSET: f32 = 8.0;

/// Font size of pile labels, in logical pixels.
pub const LABEL_FONT_SIZE: f32 = 12.0;

/// Font size of pile badges, in logical pixels.
pub const BADGE_FONT_SIZE: f32 = 11.0;

/// Opacity multiplier applied to edge-faded piles.
const EDGE_FADE_OPACITY: f32 = 0.6;

/// Scales a logical pixel value and rounds to the nearest pixel.
// LINT: Rounded to the nearest pixel before truncating.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn scaled(value: f32, scale_factor: f32) -> i32 {
  (value * scale_factor).round() as i32
}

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

/// State of one pile in the strip.
#[derive(Debug)]
struct PileState {
  /// Latest snapshot data of the pile.
  data: PileSnapshot,

  /// Slot the pile is laid out in.
  slot: usize,

  /// Whether the pile is visible in the strip (slot within capacity).
  visible: bool,

  /// Fade indicator (0..=1) of the pile's slot; 1 at a clipped edge of
  /// the strip.
  edge_fade: f32,

  /// Rest bounding box of the pile in the strip, including its stack
  /// and label zone. Its top edge is animated via `y`.
  slot_rect: Rect,

  /// Animated top edge of the pile, in pixels.
  y: Anim,

  /// Appear progress (0 hidden, 1 shown), driving opacity and scale.
  appear: Anim,

  /// Hover progress (0 at rest, 1 hovered), driving tilt and scale.
  hover: Anim,

  /// Whether the pile was removed from the snapshot and is fading out.
  leaving: bool,
}

impl PileState {
  /// Creates a new pile from its snapshot, not yet laid out.
  fn new(data: PileSnapshot) -> Self {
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

  /// Current tilt of the pile in degrees (positive tilts the right edge
  /// away from the viewer).
  fn tilt(&self) -> f32 {
    visuals::TILT_DEG
      + (visuals::HOVER_TILT_DEG - visuals::TILT_DEG) * self.hover.value
  }

  /// Current scale of the pile, combining the appear and hover springs.
  fn scale(&self) -> f32 {
    let appear_scale =
      APPEAR_SCALE + (1.0 - APPEAR_SCALE) * self.appear.value;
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

  /// Whether any pile is still animating.
  pub is_animating: bool,
}

/// A drawing instruction for the strip renderer.
#[derive(Debug)]
pub enum DrawOp {
  /// A window picture layer of a pile.
  Layer {
    /// ID of the window shown in the layer.
    window_id: Uuid,

    /// Un-transformed card rectangle; tilt, perspective, and scale are
    /// applied about its center by the renderer.
    rect: Rect,

    /// Signed tilt around the vertical axis in degrees; positive means
    /// the card's right edge is farther from the viewer.
    tilt_deg: f32,

    /// Scale factor applied about the rectangle's center.
    scale: f32,

    /// Opacity (0..=1).
    opacity: f32,

    /// Whether a live picture is available for the window; layers
    /// without one are drawn as a placeholder.
    has_picture: bool,

    /// Whether this is the pile's front layer.
    is_front: bool,

    /// Whether the layer should be blurred (edge fade).
    blur: bool,
  },

  /// The label below a pile.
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

  /// The `+N` badge of a pile with hidden windows.
  Badge {
    /// Text of the badge (e.g. `+2`).
    text: String,

    /// Rectangle to draw the badge in.
    rect: Rect,

    /// Opacity (0..=1).
    opacity: f32,
  },

  /// The close button of a hovered pile.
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
/// All emitted rectangles are computed in floating-point physical
/// pixels in a canonical left-docked space, rounded to the nearest
/// integer pixel, and mirrored for strips docked to the right side.
pub struct Presenter {
  config: StageManagerConfig,
  geometry: StripGeometry,
  visible: bool,
  layout: StripLayout,
  piles: Vec<PileState>,
  leaving: Vec<PileState>,
  hovered: Option<Uuid>,
  cursor: Option<(i32, i32)>,
  pressed: Option<Uuid>,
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
      piles: Vec::new(),
      leaving: Vec::new(),
      hovered: None,
      cursor: None,
      pressed: None,
      scroll: Scroll::start(),
      pictures: HashSet::new(),
    }
  }

  /// Reconciles the strip's piles with the given snapshot.
  ///
  /// Piles are keyed by `workspace_id`: new piles appear at their slot,
  /// missing piles fade out and are then dropped, and piles that stay
  /// keep their animation state and shift to their new slot if it
  /// changed.
  pub fn apply_snapshot(&mut self, strip: MonitorStrip) {
    self.visible = strip.is_visible;

    let mut previous = std::mem::take(&mut self.piles);
    let mut next = Vec::with_capacity(strip.piles.len());

    for snapshot in strip.piles {
      let state =
        match Self::take_pile(&mut previous, snapshot.workspace_id)
          .or_else(|| {
            Self::take_pile(&mut self.leaving, snapshot.workspace_id)
          }) {
          Some(mut pile) => {
            pile.data = snapshot;
            pile.leaving = false;
            pile.appear.retarget(1.0, APPEAR_DURATION_SECS, APPEAR_ZETA);
            pile
          }
          None => PileState::new(snapshot),
        };

      next.push(state);
    }

    // Piles missing from the snapshot fade out at their last position.
    for mut pile in previous {
      if pile.visible {
        pile.leaving = true;
        pile.appear.retarget(0.0, APPEAR_DURATION_SECS, APPEAR_ZETA);
        self.leaving.push(pile);
      }
    }

    self.piles = next;
    self.relayout();
  }

  /// Forgets picture availability for windows that are no longer in any
  /// pile (including leaving ones), so a returning window starts as a
  /// placeholder again.
  fn forget_stale_pictures(&mut self) {
    let live: HashSet<Uuid> = self
      .piles
      .iter()
      .chain(self.leaving.iter())
      .flat_map(|pile| pile.data.layers.iter())
      .map(|layer| layer.window_id)
      .collect();

    self.pictures.retain(|window_id| live.contains(window_id));
  }

  /// Removes the pile with the given workspace ID from the list,
  /// returning it.
  fn take_pile(
    piles: &mut Vec<PileState>,
    workspace_id: Uuid,
  ) -> Option<PileState> {
    let position = piles
      .iter()
      .position(|pile| pile.data.workspace_id == workspace_id)?;

    Some(piles.remove(position))
  }

  /// Advances the strip by `dt_seconds` and returns the drawing
  /// instructions for the new time.
  ///
  /// While the strip is not visible, no time advances and the frame is
  /// empty.
  pub fn frame(&mut self, dt_seconds: f32) -> Frame {
    if !self.visible || (self.piles.is_empty() && self.leaving.is_empty())
    {
      return Frame {
        ops: Vec::new(),
        is_animating: false,
      };
    }

    let dt = dt_seconds.max(0.0);

    for pile in self.piles.iter_mut().chain(self.leaving.iter_mut()) {
      pile.y.advance(dt);
      pile.appear.advance(dt);
      pile.hover.advance(dt);
    }

    // Leaving piles are dropped once their fade has settled; their
    // windows may then no longer be in any pile.
    self.leaving.retain(|pile| pile.appear.is_animating());
    self.forget_stale_pictures();

    let ops = self.build_ops();
    let is_animating =
      self.piles.iter().chain(self.leaving.iter()).any(|pile| {
        pile.leaving
          || pile.y.is_animating()
          || pile.appear.is_animating()
          || pile.hover.is_animating()
      });

    Frame { ops, is_animating }
  }

  /// Moves the cursor to the given strip-local position, updating the
  /// hovered pile.
  pub fn on_cursor_move(&mut self, x: i32, y: i32) {
    self.cursor = Some((x, y));

    let (x, y) = self.local_point(x, y);
    let hovered = self
      .layout
      .pile_at(x, y)
      .and_then(|index| self.piles.get(index))
      .map(|pile| pile.data.workspace_id);

    if hovered != self.hovered {
      self.retarget_hover(self.hovered, 0.0);
      self.retarget_hover(hovered, 1.0);
      self.hovered = hovered;
    }
  }

  /// Clears the cursor, un-hovering the hovered pile.
  pub fn on_cursor_leave(&mut self) {
    self.cursor = None;

    let hovered = self.hovered.take();
    self.retarget_hover(hovered, 0.0);
  }

  /// Updates the overlay geometry, re-laying out the strip.
  ///
  /// Piles whose slot changed slide to it with the shift spring; their
  /// animation state is otherwise kept.
  pub fn set_geometry(&mut self, geometry: StripGeometry) {
    self.geometry = geometry;
    self.relayout();
  }

  /// Applies a wheel delta, scrolling the strip once the piles overflow
  /// the capacity.
  ///
  /// Wheel deltas accumulate; every 120 units moves the visible page by
  /// one pile.
  pub fn on_wheel(&mut self, delta: i32) {
    let pile_count = self.piles.len();

    if self.scroll.on_wheel(delta, pile_count) {
      self.relayout();
    }
  }

  /// Reports whether a live picture is available for the given window.
  ///
  /// Layers of windows without a reported picture are drawn as a
  /// placeholder by the renderer.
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

  /// Window IDs that should get a live capture session: the front
  /// layers of the piles currently visible in the strip, in slot order.
  ///
  /// Returns nothing while the strip is not visible.
  pub fn front_layer_windows(&self) -> Vec<Uuid> {
    if !self.visible {
      return Vec::new();
    }

    let mut visible: Vec<&PileState> =
      self.piles.iter().filter(|pile| pile.visible).collect();
    visible.sort_by_key(|pile| pile.slot);

    visible
      .iter()
      .filter_map(|pile| pile.data.layers.first())
      .map(|layer| layer.window_id)
      .collect()
  }

  /// Whether the strip is currently shown.
  pub fn is_strip_visible(&self) -> bool {
    self.visible
  }

  /// Records a left button press at the current cursor position.
  pub fn on_button_down(&mut self) {
    self.pressed = self.hovered;
  }

  /// Ends a left button press, returning the intent the click produced.
  ///
  /// A click is a press and release on the same pile: releasing on the
  /// close button of the hovered pile closes its front layer window,
  /// releasing elsewhere on the pile focuses its workspace, and
  /// releasing anywhere else yields no intent.
  pub fn on_button_up(&mut self) -> Option<StageIntent> {
    let pressed = self.pressed.take()?;

    if Some(pressed) != self.hovered {
      return None;
    }

    let pile = self
      .piles
      .iter()
      .find(|pile| pile.data.workspace_id == pressed)?;

    if self.is_cursor_on_close_button(pile) {
      let front = pile.data.layers.first()?;

      return Some(StageIntent::CloseWindow {
        window_id: front.window_id,
      });
    }

    Some(StageIntent::FocusWorkspace {
      name: pile.data.workspace_name.clone(),
    })
  }

  /// Whether the current cursor is on the pile's close button.
  fn is_cursor_on_close_button(&self, pile: &PileState) -> bool {
    self.cursor.is_some_and(|(x, y)| {
      let (x, y) = self.local_point(x, y);

      self.close_button_rect(pile).contains_point(&Point { x, y })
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

  /// Rectangle of the pile's close button, in left-docked space.
  ///
  /// The button is 20 x 20 logical px, inset 4 px at the top-right
  /// corner of the front card.
  fn close_button_rect(&self, pile: &PileState) -> Rect {
    let scale_factor = self.geometry.scale_factor;
    let size = scaled(CLOSE_BUTTON_SIZE, scale_factor);
    let inset = scaled(CLOSE_BUTTON_INSET, scale_factor);
    let card = self.layer_rect(pile, 0);

    Rect::from_xy(card.right - inset - size, card.top + inset, size, size)
  }

  /// Starts the hover spring of the pile with the given workspace ID
  /// towards `to`, if such a pile exists.
  fn retarget_hover(&mut self, workspace_id: Option<Uuid>, to: f32) {
    let Some(workspace_id) = workspace_id else {
      return;
    };

    if let Some(pile) = self
      .piles
      .iter_mut()
      .find(|pile| pile.data.workspace_id == workspace_id)
    {
      pile.hover.retarget(to, SHIFT_DURATION_SECS, SHIFT_ZETA);
    }
  }

  /// Recomputes the strip layout and updates each pile's slot.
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
      self.piles.len(),
      self.scroll,
    );

    for (slot, placement) in layout.piles.iter().enumerate() {
      let pile = &mut self.piles[placement.index];

      pile.slot = slot;
      pile.slot_rect = placement.rect.clone();
      pile.edge_fade = placement.edge_fade;

      let slot_y = placement.rect.y() as f32;
      // LINT: Slot positions are integer-derived, so an exact
      // comparison is intentional.
      #[allow(clippy::float_cmp)]
      let slot_changed = slot_y != pile.y.target;

      if placement.visible {
        if !pile.visible {
          // First appearance: snap to the slot and fade in.
          pile.y.snap(slot_y);
          pile.appear =
            Anim::spring(0.0, 1.0, APPEAR_DURATION_SECS, APPEAR_ZETA);
        } else if slot_changed {
          // The pile moved to another slot; slide with the shift
          // spring.
          pile.y.retarget(slot_y, SHIFT_DURATION_SECS, SHIFT_ZETA);
        }

        pile.visible = true;
      } else {
        // Off-page piles sit at rest at their slot; they cannot be
        // hovered.
        pile.y.snap(slot_y);
        pile.hover.snap(0.0);
        pile.visible = false;
      }
    }

    // The hovered pile must exist and be visible.
    let hovered_visible = self.hovered.is_some_and(|id| {
      self
        .piles
        .iter()
        .any(|pile| pile.data.workspace_id == id && pile.visible)
    });
    if !hovered_visible {
      self.hovered = None;
    }

    self.layout = layout;
  }

  /// Collects the ops of one frame in draw order.
  ///
  /// Leaving piles are drawn first (underneath the remaining content),
  /// piles are drawn from the bottom slot up, and the hovered pile is
  /// drawn last, on top of everything.
  fn build_ops(&self) -> Vec<DrawOp> {
    let mut order: Vec<&PileState> =
      self.piles.iter().filter(|pile| pile.visible).collect();
    order.sort_by_key(|pile| Reverse(pile.slot));

    if let Some(position) = order
      .iter()
      .position(|pile| Some(pile.data.workspace_id) == self.hovered)
    {
      let hovered = order.remove(position);
      order.push(hovered);
    }

    let mut ops: Vec<DrawOp> = self
      .leaving
      .iter()
      .flat_map(|pile| self.pile_ops(pile))
      .collect();

    ops.extend(order.iter().flat_map(|pile| self.pile_ops(pile)));

    ops
  }

  /// Drawing instructions of a single pile.
  ///
  /// Layers are emitted back-to-front, followed by the label, the badge,
  /// and (while hovered) the close button. Piles at a clipped edge of
  /// the strip are blurred and dimmed, except the hovered pile.
  fn pile_ops(&self, pile: &PileState) -> Vec<DrawOp> {
    let is_hovered = Some(pile.data.workspace_id) == self.hovered;
    // LINT: `edge_fade` is exactly 0 or 1 from the layout, so an exact
    // comparison is intentional.
    #[allow(clippy::float_cmp)]
    let faded = pile.edge_fade == 1.0 && !is_hovered;
    let opacity = if faded {
      pile.appear.value * EDGE_FADE_OPACITY
    } else {
      pile.appear.value
    };

    let mut ops = Vec::new();

    for (depth, layer) in pile.data.layers.iter().enumerate().rev() {
      ops.push(DrawOp::Layer {
        window_id: layer.window_id,
        rect: self.mirrored(self.layer_rect(pile, depth)),
        tilt_deg: if self.is_right_docked() {
          -pile.tilt()
        } else {
          pile.tilt()
        },
        scale: pile.scale(),
        opacity,
        has_picture: self.pictures.contains(&layer.window_id),
        is_front: depth == 0,
        blur: faded,
      });
    }

    ops.push(DrawOp::Label {
      text: pile.data.label.clone(),
      rect: self.mirrored(self.label_rect(pile)),
      opacity,
      align_right: self.is_right_docked(),
    });

    if pile.data.hidden_window_count > 0 {
      ops.push(DrawOp::Badge {
        text: format!("+{}", pile.data.hidden_window_count),
        rect: self.mirrored(self.badge_rect(pile)),
        opacity,
      });
    }

    if is_hovered {
      ops.push(DrawOp::CloseButton {
        rect: self.mirrored(self.close_button_rect(pile)),
        opacity,
      });
    }

    ops
  }

  /// Rectangle of the pile's label zone, below the slot box.
  // LINT: Rounded to the nearest pixel before truncating.
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
  fn label_rect(&self, pile: &PileState) -> Rect {
    let scale_factor = self.geometry.scale_factor;
    let box_height = pile.slot_rect.height()
      - scaled(visuals::LABEL_HEIGHT, scale_factor);

    Rect::from_xy(
      pile.slot_rect.x(),
      pile.y.value.round() as i32 + box_height,
      pile.slot_rect.width(),
      scaled(visuals::LABEL_HEIGHT, scale_factor),
    )
  }

  /// Rectangle of the pile's badge, near the bottom-right corner of the
  /// front card, in left-docked space.
  fn badge_rect(&self, pile: &PileState) -> Rect {
    let scale_factor = self.geometry.scale_factor;
    let inset = scaled(BADGE_INSET, scale_factor);
    let width = scaled(BADGE_SIZE.0, scale_factor);
    let height = scaled(BADGE_SIZE.1, scale_factor);
    let card = self.layer_rect(pile, 0);

    Rect::from_xy(
      card.right - inset - width,
      card.bottom - inset - height,
      width,
      height,
    )
  }

  /// Rectangle of the layer at the given depth of a pile (0 = front).
  ///
  /// Extra layers move up and inward per depth and shrink about the
  /// front card's center.
  // LINT: Pixel values are bounded; rounding happens once per rect.
  #[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
  )]
  fn layer_rect(&self, pile: &PileState, depth: usize) -> Rect {
    let scale_factor = self.geometry.scale_factor;
    let box_height = pile.slot_rect.height()
      - scaled(visuals::LABEL_HEIGHT, scale_factor);
    let card_width = self.config.card_width as f32 * scale_factor;
    let card_height = card_width * visuals::CARD_HEIGHT as f32
      / visuals::CARD_WIDTH as f32;
    let pile_left = pile.slot_rect.x() as f32;
    let pile_top = pile.y.value;
    let pile_width = pile.slot_rect.width() as f32;

    let front_x = pile_left + (pile_width - card_width) / 2.0;
    let front_y = pile_top + box_height as f32 - card_height;

    if depth == 0 {
      return rounded_rect(front_x, front_y, card_width, card_height);
    }

    let depth = depth as f32;
    let shrink = 1.0 - depth * visuals::STACK_SHRINK;
    let width = card_width * shrink;
    let height = card_height * shrink;
    let center_x = front_x
      + card_width / 2.0
      + depth * visuals::STACK_INWARD_PX * scale_factor;
    let center_y = front_y + card_height / 2.0
      - depth * visuals::STACK_UP_PX * scale_factor;

    rounded_rect(
      center_x - width / 2.0,
      center_y - height / 2.0,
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
    snapshot::{LayerSnapshot, MonitorStrip, PileSnapshot},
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

  /// Creates a layer snapshot for the given window.
  fn layer(window_id: Uuid) -> LayerSnapshot {
    LayerSnapshot {
      window_id,
      native_window_id: wm_platform::WindowId(1),
      title: "window".to_string(),
      process_name: "app".to_string(),
    }
  }

  /// Creates a pile snapshot with the given layers.
  fn pile(
    workspace_name: &str,
    layers: Vec<LayerSnapshot>,
  ) -> PileSnapshot {
    PileSnapshot {
      workspace_id: Uuid::new_v4(),
      workspace_name: workspace_name.to_string(),
      label: workspace_name.to_string(),
      layers,
      hidden_window_count: 0,
    }
  }

  /// Creates a visible strip with the given piles.
  fn strip(piles: Vec<PileSnapshot>) -> MonitorStrip {
    MonitorStrip {
      device_name: "DISPLAY1".to_string(),
      bounds: Rect::from_xy(0, 0, 1920, 1080),
      working_area: Rect::from_xy(0, 0, 1920, 1030),
      scale_factor: 1.0,
      is_visible: true,
      piles,
    }
  }

  /// Creates `count` piles with one layer each, along with their front
  /// layer window IDs.
  ///
  /// Piles are named "1" to "n" in snapshot order.
  fn piles_with_layers(count: usize) -> (Vec<PileSnapshot>, Vec<Uuid>) {
    let ids: Vec<Uuid> = (0..count).map(|_| Uuid::new_v4()).collect();
    let piles = ids
      .iter()
      .enumerate()
      .map(|(index, id)| pile(&(index + 1).to_string(), vec![layer(*id)]))
      .collect();

    (piles, ids)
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

  #[test]
  fn idle_presenter_is_not_animating() {
    let mut presenter = Presenter::new(config(), geometry());

    let frame = presenter.frame(0.016);

    assert!(!frame.is_animating);
  }

  /// A new pile starts the appear spring at opacity 0 and scale 0.9 and
  /// comes to rest (opacity 1, scale 1, not animating) once the spring
  /// has settled.
  #[test]
  fn appearing_pile_fades_in_from_scaled_down_to_rest() {
    let window_id = Uuid::new_v4();
    let mut presenter = Presenter::new(config(), geometry());
    presenter
      .apply_snapshot(strip(vec![pile("2", vec![layer(window_id)])]));

    let first = presenter.frame(0.0);

    let Some(DrawOp::Layer { opacity, scale, .. }) = first
      .ops
      .iter()
      .find(|op| matches!(op, DrawOp::Layer { window_id: id, .. } if *id == window_id))
    else {
      panic!("expected a layer op for the appearing pile");
    };
    assert_eq!(*opacity, 0.0);
    assert_eq!(*scale, 0.9);
    assert!(first.is_animating);

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    let Some(DrawOp::Layer { opacity, scale, .. }) = settled
      .ops
      .iter()
      .find(|op| matches!(op, DrawOp::Layer { window_id: id, .. } if *id == window_id))
    else {
      panic!("expected a layer op for the settled pile");
    };
    assert_eq!(*opacity, 1.0);
    assert_eq!(*scale, 1.0);
    assert!(!settled.is_animating);
  }

  /// A pile removed from the snapshot fades out with the appear spring
  /// and is dropped from the ops once faded.
  #[test]
  fn removed_pile_fades_out_then_produces_no_ops() {
    let staying_id = Uuid::new_v4();
    let removed_id = Uuid::new_v4();
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![
      pile("1", vec![layer(staying_id)]),
      pile("2", vec![layer(removed_id)]),
    ]));
    settle(&mut presenter);

    presenter
      .apply_snapshot(strip(vec![pile("1", vec![layer(staying_id)])]));
    let fading = presenter.frame(0.016);

    let Some(DrawOp::Layer { opacity, .. }) = fading
      .ops
      .iter()
      .find(|op| matches!(op, DrawOp::Layer { window_id: id, .. } if *id == removed_id))
    else {
      panic!("expected a layer op for the fading pile");
    };
    assert!(*opacity < 1.0);
    assert!(fading.is_animating);

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    assert!(
      !settled
        .ops
        .iter()
        .any(|op| matches!(op, DrawOp::Layer { window_id: id, .. } if *id == removed_id)),
      "expected no ops for the removed pile after the fade"
    );
  }

  /// A pile whose position in the snapshot changed slides to its new
  /// slot with the shift spring and settles exactly on its slot.
  ///
  /// Uses 6 piles so the visible page fills the capacity: slot y
  /// positions are 41 and 205, giving front card tops of 57 and 221.
  #[test]
  fn reordered_pile_slides_to_new_slot_and_settles_exactly() {
    let (piles, ids) = piles_with_layers(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles.clone()));
    settle(&mut presenter);

    // Swap the first two piles: the pile on slot 1 slides from front
    // card top y = 221 to front card top y = 57.
    let mut reordered = piles.clone();
    reordered.swap(0, 1);
    presenter.apply_snapshot(strip(reordered));
    let sliding = presenter.frame(0.05);

    assert!(sliding.is_animating);

    let Some(DrawOp::Layer { rect, .. }) = sliding
      .ops
      .iter()
      .find(|op| matches!(op, DrawOp::Layer { window_id: id, .. } if *id == ids[1]))
    else {
      panic!("expected a layer op for the sliding pile");
    };
    assert!(
      rect.y() > 57 && rect.y() < 221,
      "expected the pile to be mid-slide, got y = {}",
      rect.y()
    );

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    let Some(DrawOp::Layer { rect, .. }) = settled
      .ops
      .iter()
      .find(|op| matches!(op, DrawOp::Layer { window_id: id, .. } if *id == ids[1]))
    else {
      panic!("expected a layer op for the settled pile");
    };
    assert_eq!(rect.y(), 57);
    assert!(!settled.is_animating);
  }

  /// Tilt and scale of the front layer op showing the given window.
  fn tilt_scale(frame: &Frame, window_id: Uuid) -> (f32, f32) {
    frame
      .ops
      .iter()
      .find_map(|op| match op {
        DrawOp::Layer {
          window_id: id,
          tilt_deg,
          scale,
          is_front: true,
          ..
        } if *id == window_id => Some((*tilt_deg, *scale)),
        _ => None,
      })
      .unwrap_or_else(|| panic!("expected a front layer op"))
  }

  /// Hovering a pile straightens it to 7 deg and scales it to 1.06
  /// while its neighbour keeps its rest tilt; leaving the cursor
  /// restores 22 deg and scale 1.0.
  #[test]
  fn hovering_straightens_pile_and_leaving_restores_tilt() {
    let (piles, ids) = piles_with_layers(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    // Center of pile 0's hit box (24, 41, 194 x 152).
    presenter.on_cursor_move(121, 117);
    settle(&mut presenter);

    let hovered = presenter.frame(0.0);
    let (tilt, scale) = tilt_scale(&hovered, ids[0]);
    assert_eq!(tilt, 7.0);
    assert_eq!(scale, 1.06);

    // The neighbour keeps its rest tilt and scale.
    let (neighbour_tilt, neighbour_scale) = tilt_scale(&hovered, ids[1]);
    assert_eq!(neighbour_tilt, 22.0);
    assert_eq!(neighbour_scale, 1.0);

    presenter.on_cursor_leave();
    settle(&mut presenter);

    let restored = presenter.frame(0.0);
    let (tilt, scale) = tilt_scale(&restored, ids[0]);
    assert_eq!(tilt, 22.0);
    assert_eq!(scale, 1.0);
  }

  /// Clicking (press + release on the same pile) focuses the pile's
  /// workspace.
  #[test]
  fn click_on_pile_focuses_workspace() {
    let (piles, _) = piles_with_layers(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    // Center of pile 0's hit box.
    presenter.on_cursor_move(121, 117);
    presenter.on_button_down();

    assert_eq!(
      presenter.on_button_up(),
      Some(StageIntent::FocusWorkspace {
        name: "1".to_string()
      })
    );
  }

  /// Releasing on the close button of the hovered pile closes the
  /// pile's front layer window.
  ///
  /// The close button is 20 x 20 logical px, inset 4 px at the
  /// top-right corner of the front card: with the front card at (33,
  /// 57, 176 x 112), the button spans (185, 61, 20 x 20).
  #[test]
  fn click_on_close_button_closes_front_layer_window() {
    let (piles, ids) = piles_with_layers(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    presenter.on_cursor_move(195, 71);
    presenter.on_button_down();

    assert_eq!(
      presenter.on_button_up(),
      Some(StageIntent::CloseWindow { window_id: ids[0] })
    );
  }

  /// Pressing on one pile and releasing on another pile or outside the
  /// piles yields no intent.
  #[test]
  fn press_and_release_on_different_piles_yields_no_intent() {
    let (piles, _) = piles_with_layers(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    // Press on pile 0, release on pile 1 (centers of their hit boxes).
    presenter.on_cursor_move(121, 117);
    presenter.on_button_down();
    presenter.on_cursor_move(121, 281);

    assert_eq!(presenter.on_button_up(), None);

    // Press on pile 0, release outside every pile.
    presenter.on_cursor_move(121, 117);
    presenter.on_button_down();
    presenter.on_cursor_move(10, 500);

    assert_eq!(presenter.on_button_up(), None);
  }

  /// Rectangle of the front layer op showing the given window.
  fn front_rect(frame: &Frame, window_id: Uuid) -> Rect {
    frame
      .ops
      .iter()
      .find_map(|op| match op {
        DrawOp::Layer {
          window_id: id,
          rect,
          is_front: true,
          ..
        } if *id == window_id => Some(rect.clone()),
        _ => None,
      })
      .unwrap_or_else(|| panic!("expected a front layer op"))
  }

  /// Scrolling with the wheel only moves piles once they overflow the
  /// strip's capacity, and piles animate to their new slots.
  ///
  /// Two piles fit into the capacity of 6, so a wheel step changes
  /// nothing. With 7 piles (one more than the capacity), a wheel step
  /// moves every pile one slot down: pile 0's front card slides from
  /// top y 57 to y 221.
  #[test]
  fn wheel_scrolls_only_when_piles_overflow_capacity() {
    let (piles, ids) = piles_with_layers(2);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    presenter.on_wheel(-120);
    let unchanged = presenter.frame(0.016);

    assert!(!unchanged.is_animating);
    // The visible page of 2 piles is vertically centered: slot 0 starts
    // at y 369, so pile 0's front card top stays at 369 + 128 - 112.
    assert_eq!(front_rect(&unchanged, ids[0]).y(), 385);

    let (piles, ids) = piles_with_layers(7);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    // A positive wheel step scrolls towards earlier piles, wrapping the
    // last pile in at the top and moving pile 0 down one slot.
    presenter.on_wheel(120);
    let sliding = presenter.frame(0.05);

    assert!(sliding.is_animating);

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    assert_eq!(front_rect(&settled, ids[0]).y(), 221);
  }

  /// A pile's layers are emitted back-to-front, with each extra layer
  /// moved up 8 px, inward 9 px, and shrunk by 7% about the front
  /// card's center.
  ///
  /// Worked example (defaults, scale factor 1.0, pile 0 on slot y 41):
  /// the front card is (33, 57, 176 x 112); one layer behind is
  /// (48, 53, 164 x 104) after rounding to the nearest pixel.
  #[test]
  fn layers_are_emitted_back_to_front_with_stacked_offsets() {
    let front_id = Uuid::new_v4();
    let back_id = Uuid::new_v4();
    let (mut piles, _) = piles_with_layers(6);
    piles[0] = pile("1", vec![layer(front_id), layer(back_id)]);

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    let layer_ops: Vec<(Rect, bool)> = frame
      .ops
      .iter()
      .filter_map(|op| match op {
        DrawOp::Layer {
          window_id,
          rect,
          is_front,
          ..
        } if *window_id == front_id || *window_id == back_id => {
          Some((rect.clone(), *is_front))
        }
        _ => None,
      })
      .collect();

    assert_eq!(
      layer_ops,
      vec![
        (Rect::from_xy(48, 53, 164, 104), false),
        (Rect::from_xy(33, 57, 176, 112), true),
      ]
    );
  }

  /// The label fills the label zone below the slot box and a `+N` badge
  /// sits near the bottom-right corner of the front card; no badge is
  /// emitted when no windows are hidden.
  ///
  /// Worked example (defaults, scale factor 1.0, pile 0 on slot y 41):
  /// the label zone is (24, 169, 194 x 24); with the front card at (33,
  /// 57, 176 x 112), a 24 x 16 badge inset by 8 px sits at (177, 145).
  #[test]
  fn label_and_badge_rects_match_worked_example() {
    let (mut piles, _) = piles_with_layers(6);
    piles[0] = PileSnapshot {
      label: "Work".to_string(),
      hidden_window_count: 2,
      ..piles[0].clone()
    };

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    let Some(DrawOp::Label { rect, .. }) = frame.ops.iter().find(
      |op| matches!(op, DrawOp::Label { text, .. } if text == "Work"),
    ) else {
      panic!("expected a label op for pile 0");
    };
    assert_eq!(*rect, Rect::from_xy(24, 169, 194, 24));

    let badges: Vec<_> = frame
      .ops
      .iter()
      .filter_map(|op| match op {
        DrawOp::Badge { text, rect, .. } => {
          Some((text.clone(), rect.clone()))
        }
        _ => None,
      })
      .collect();

    // Only pile 0 hides windows, so exactly one badge is emitted.
    assert_eq!(
      badges,
      vec![("+2".to_string(), Rect::from_xy(177, 145, 24, 16))]
    );
  }

  /// A hidden strip produces an empty, non-animating frame and no live
  /// capture sessions.
  #[test]
  fn hidden_strip_emits_nothing() {
    let (piles, _) = piles_with_layers(2);
    let mut presenter = Presenter::new(config(), geometry());
    let mut hidden = strip(piles);
    hidden.is_visible = false;
    presenter.apply_snapshot(hidden);

    let frame = presenter.frame(0.016);

    assert!(frame.ops.is_empty());
    assert!(!frame.is_animating);
    assert_eq!(presenter.front_layer_windows(), Vec::<Uuid>::new());
  }

  /// Whether the layer op showing the given window expects a picture.
  fn has_picture(frame: &Frame, window_id: Uuid) -> bool {
    frame
      .ops
      .iter()
      .find_map(|op| match op {
        DrawOp::Layer {
          window_id: id,
          has_picture,
          ..
        } if *id == window_id => Some(*has_picture),
        _ => None,
      })
      .unwrap_or_else(|| panic!("expected a layer op"))
  }

  /// Layers start with `has_picture == false` and flip once the runtime
  /// reports the window's picture as available.
  #[test]
  fn layers_start_without_picture_until_reported_available() {
    let (piles, ids) = piles_with_layers(1);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));

    let first = presenter.frame(0.0);

    assert!(!has_picture(&first, ids[0]));

    presenter.set_picture_available(ids[0], true);
    let second = presenter.frame(0.0);

    assert!(has_picture(&second, ids[0]));
  }

  /// Opacity and blur of the front layer op showing the given window.
  fn opacity_blur(frame: &Frame, window_id: Uuid) -> (f32, bool) {
    frame
      .ops
      .iter()
      .find_map(|op| match op {
        DrawOp::Layer {
          window_id: id,
          opacity,
          blur,
          is_front: true,
          ..
        } if *id == window_id => Some((*opacity, *blur)),
        _ => None,
      })
      .unwrap_or_else(|| panic!("expected a front layer op"))
  }

  /// Piles at a clipped edge of the strip are emitted blurred with 0.6
  /// opacity, and the hovered pile is never faded.
  ///
  /// With 7 piles on a capacity of 6, the first and last visible slots
  /// are edge-faded.
  #[test]
  fn edge_faded_pile_blurs_and_hovered_pile_never_fades() {
    let (piles, ids) = piles_with_layers(7);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);
    let (opacity, blur) = opacity_blur(&frame, ids[0]);
    assert_eq!(opacity, 0.6);
    assert!(blur);

    // Hover pile 0: it loses the fade while slot 5's pile keeps it.
    presenter.on_cursor_move(121, 117);
    settle(&mut presenter);
    let hovered = presenter.frame(0.0);

    let (hover_opacity, hover_blur) = opacity_blur(&hovered, ids[0]);
    assert_eq!(hover_opacity, 1.0);
    assert!(!hover_blur);

    let (last_opacity, last_blur) = opacity_blur(&hovered, ids[5]);
    assert_eq!(last_opacity, 0.6);
    assert!(last_blur);
  }

  /// The close button is emitted only while its pile is hovered, inset
  /// 4 px at the top-right corner of the front card.
  #[test]
  fn close_button_is_emitted_only_while_hovered() {
    let (piles, _) = piles_with_layers(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    let resting = presenter.frame(0.0);
    assert!(
      !resting
        .ops
        .iter()
        .any(|op| matches!(op, DrawOp::CloseButton { .. })),
      "expected no close button while not hovered"
    );

    presenter.on_cursor_move(121, 117);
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

    // The front card spans (33, 57, 176 x 112), so the 20 x 20 button
    // is at (185, 61).
    assert_eq!(buttons, vec![Rect::from_xy(185, 61, 20, 20)]);
  }

  /// A right-docked strip mirrors every rectangle horizontally (x' =
  /// width - x - w), negates the tilt sign, and right-aligns labels.
  ///
  /// Worked example (defaults, scale factor 1.0, 235 px strip): the
  /// front card (33, 57, 176 x 112) mirrors to (26, 57) with tilt
  /// -22 deg, and the label zone (24, 169, 194 x 24) mirrors to
  /// (17, 169).
  #[test]
  fn right_docked_strip_mirrors_x_and_negates_tilt() {
    let config = StageManagerConfig {
      side: StripSide::Right,
      ..config()
    };
    let (piles, ids) = piles_with_layers(6);
    let mut presenter = Presenter::new(config, geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    assert_eq!(
      front_rect(&frame, ids[0]),
      Rect::from_xy(26, 57, 176, 112)
    );

    let (tilt, _) = tilt_scale(&frame, ids[0]);
    assert_eq!(tilt, -22.0);

    let Some(DrawOp::Label {
      rect, align_right, ..
    }) = frame
      .ops
      .iter()
      .find(|op| matches!(op, DrawOp::Label { text, .. } if text == "1"))
    else {
      panic!("expected a label op for pile 0");
    };
    assert_eq!(*rect, Rect::from_xy(17, 169, 194, 24));
    assert!(*align_right);
  }

  /// Live capture sessions cover only the visible piles' front layers,
  /// in slot order; piles beyond the capacity get none.
  ///
  /// With 7 piles on a capacity of 6, the first 6 piles are visible.
  #[test]
  fn front_layer_windows_lists_visible_piles_in_slot_order() {
    let (piles, ids) = piles_with_layers(7);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    assert_eq!(presenter.front_layer_windows(), ids[..6]);
  }

  /// Picture availability is forgotten for windows that are no longer
  /// in any pile, so a returning window starts as a placeholder again.
  #[test]
  fn availability_is_forgotten_when_window_leaves_all_piles() {
    let (piles, ids) = piles_with_layers(1);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    presenter.set_picture_available(ids[0], true);
    settle(&mut presenter);

    presenter.apply_snapshot(strip(Vec::new()));
    settle(&mut presenter);

    // The same window returns in a new pile.
    presenter.apply_snapshot(strip(vec![pile("1", vec![layer(ids[0])])]));

    let frame = presenter.frame(0.0);

    assert!(!has_picture(&frame, ids[0]));
  }

  /// Changing the overlay geometry re-lays out the strip: piles whose
  /// slot moved slide to it with the shift spring, and their animation
  /// state is otherwise kept (no appear restart).
  ///
  /// A 1230 px strip re-centers the 2-pile page: slot 0 moves from y
  /// 369 to 469, so pile 0's front card slides from 385 to 485.
  #[test]
  fn set_geometry_relayouts_piles_to_new_slots() {
    let (piles, ids) = piles_with_layers(2);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    presenter.set_geometry(StripGeometry {
      width: 235,
      height: 1230,
      scale_factor: 1.0,
    });
    let sliding = presenter.frame(0.05);

    assert!(sliding.is_animating);

    let mid_y = front_rect(&sliding, ids[0]).y();
    assert!(
      mid_y > 385 && mid_y < 485,
      "expected the pile to be mid-slide, got y = {mid_y}"
    );

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    assert_eq!(front_rect(&settled, ids[0]).y(), 485);
    assert!(!settled.is_animating);

    // The pile did not re-appear.
    let (opacity, _) = opacity_blur(&settled, ids[0]);
    assert_eq!(opacity, 1.0);
  }

  /// A pile brought back before its fade has settled fades back in and
  /// comes to rest; it is not treated as leaving.
  #[test]
  fn returning_pile_fades_back_in_and_settles() {
    let (piles, ids) = piles_with_layers(1);
    let workspace_id = piles[0].workspace_id;
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(piles));
    settle(&mut presenter);

    presenter.apply_snapshot(strip(Vec::new()));
    presenter.frame(0.05);

    // The same workspace returns before its fade has settled.
    let returning = PileSnapshot {
      workspace_id,
      ..pile("1", vec![layer(ids[0])])
    };
    presenter.apply_snapshot(strip(vec![returning]));

    settle(&mut presenter);
    let settled = presenter.frame(0.0);

    assert!(!settled.is_animating);

    let (opacity, _) = opacity_blur(&settled, ids[0]);
    assert_eq!(opacity, 1.0);
  }
}
