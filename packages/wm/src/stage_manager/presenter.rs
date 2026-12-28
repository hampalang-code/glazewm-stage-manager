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

/// Identity of a card: the sorted application keys shown by the card.
type CardKey = Vec<String>;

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

/// Moves every rectangle of the ops by (`dx`, `dy`) pixels.
fn translate_ops(ops: &mut [DrawOp], dx: i32, dy: i32) {
  let translate = |rect: &mut Rect| {
    *rect = Rect::from_xy(
      rect.x() + dx,
      rect.y() + dy,
      rect.width(),
      rect.height(),
    );
  };

  for op in ops.iter_mut() {
    match op {
      DrawOp::Card { rect, .. }
      | DrawOp::AppIcon { rect, .. }
      | DrawOp::Label { rect, .. }
      | DrawOp::CloseButton { rect, .. } => translate(rect),
      // The stage outline is never part of a card's ops.
      DrawOp::StageHighlight { .. } => {}
    }
  }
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

/// A left button press on a card that may turn into a drag.
#[derive(Debug)]
struct Pressed {
  /// Card under the cursor when the button went down.
  card: CardKey,

  /// Cursor position (strip-local) when the button went down.
  position: (i32, i32),
}

/// A card dragged with the left button held down.
#[derive(Debug)]
struct Drag {
  /// Dragged card.
  card: CardKey,

  /// Offset from the card's front rect origin to the grab point, in
  /// left-docked space.
  offset: (i32, i32),
}

/// How a card is posed in a frame.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pose {
  /// At rest or hovered: the hover spring drives tilt and scale.
  Rest,

  /// Dragged: upright and enlarged, regardless of the hover spring.
  Dragged,
}

/// Physical pixel geometry of a monitor's strip.
///
/// All coordinates emitted by [`Presenter`] are strip-local physical
/// pixels: the origin is the top-left corner of the strip rect (the
/// reserved strip at the screen edge), whatever the overlay window's own
/// rect is. The working area is given in the same coordinates, so it
/// extends to negative x for right-docked strips.
#[derive(Clone, Debug)]
pub struct StripGeometry {
  /// Width of the strip (the reserved width) in physical pixels.
  pub width: i32,

  /// Height of the strip in physical pixels.
  pub height: i32,

  /// DPI scale factor of the monitor.
  pub scale_factor: f32,

  /// Monitor working area (the stage plus the strip) in strip-local
  /// physical pixels.
  pub working_area: Rect,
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

  /// The outline around the stage (the monitor's working area minus the
  /// strip) while a dragged card's cursor is over it. Drawn first, behind
  /// every card.
  StageHighlight {
    /// Center path of the 2 px outline, in strip-local physical pixels:
    /// the stage rect inset by half the outline width, so the outline
    /// lies inside the stage.
    rect: Rect,
  },

  /// The app icon overlay at the bottom-left corner of a card's front
  /// layer, drawn untilted and unblurred. A group card emits one per
  /// application, overlapped towards the stage.
  AppIcon {
    /// ID of the window whose application icon is drawn: the front
    /// window of the application.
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
/// Cards are keyed by their applications (`CardSnapshot::app_keys`), so a
/// card keeps its animation state while the minimized windows of its
/// applications change.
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
  hovered: Option<CardKey>,
  cursor: Option<(i32, i32)>,
  pressed: Option<Pressed>,
  dragging: Option<Drag>,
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
      dragging: None,
      scroll: Scroll::start(),
      pictures: HashSet::new(),
    }
  }

  /// Reconciles the strip's cards with the given snapshot.
  ///
  /// Cards are keyed by their application keys: new cards appear at their
  /// slot, missing cards fade out and are then dropped, and cards that
  /// stay keep their animation state and shift to their new slot if it
  /// changed.
  pub fn apply_snapshot(&mut self, strip: MonitorStrip) {
    self.visible = strip.is_visible;

    // A hidden strip cannot be interacted with; a press or drag ends.
    if !self.visible {
      self.cancel_drag();
    }

    let mut previous = std::mem::take(&mut self.cards);
    let mut next = Vec::with_capacity(strip.cards.len());

    for snapshot in strip.cards {
      let state = match Self::take_card(&mut previous, &snapshot.app_keys)
        .or_else(|| Self::take_card(&mut self.leaving, &snapshot.app_keys))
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

    // A press or drag on a card that is gone ends with the card.
    let is_present = |key: &CardKey| {
      self.cards.iter().any(|card| &card.data.app_keys == key)
    };

    if self
      .pressed
      .as_ref()
      .is_some_and(|pressed| !is_present(&pressed.card))
    {
      self.pressed = None;
    }

    if self
      .dragging
      .as_ref()
      .is_some_and(|drag| !is_present(&drag.card))
    {
      self.dragging = None;
    }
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

  /// Removes the card with the given application keys from the list,
  /// returning it.
  fn take_card(
    cards: &mut Vec<CardState>,
    app_keys: &[String],
  ) -> Option<CardState> {
    let position = cards
      .iter()
      .position(|card| card.data.app_keys == app_keys)?;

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
  ///
  /// While the left button is held down on a card, moving the cursor by
  /// at least [`visuals::DRAG_THRESHOLD`] logical pixels starts dragging
  /// that card; from then on the cursor position only drives the dragged
  /// card and the stage outline, and no card is hovered. Coordinates
  /// anywhere on the monitor (including negative x for right-docked
  /// strips) are accepted, since the runtime enlarges the overlay window
  /// to the working area and polls the cursor while a drag is in progress.
  pub fn on_cursor_move(&mut self, x: i32, y: i32) {
    self.cursor = Some((x, y));

    if self.dragging.is_some() {
      return;
    }

    if self.start_drag() {
      // Hover of other cards is suppressed while dragging.
      let hovered = self.hovered.take();
      self.retarget_hover(hovered.as_deref(), 0.0);
      return;
    }

    let (x, y) = self.local_point(x, y);
    let hovered = self
      .layout
      .card_at(x, y)
      .and_then(|index| self.cards.get(index))
      .map(|card| card.data.app_keys.clone());

    if hovered != self.hovered {
      let previous = self.hovered.clone();
      self.retarget_hover(previous.as_deref(), 0.0);
      self.retarget_hover(hovered.as_deref(), 1.0);
      self.hovered = hovered;
    }
  }

  /// Clears the cursor, un-hovering the hovered card.
  ///
  /// Ignored while a card is dragged: the runtime keeps polling the
  /// cursor then, and the drag ends on the button release.
  pub fn on_cursor_leave(&mut self) {
    if self.dragging.is_some() {
      return;
    }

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
  /// first card. Wheel input is ignored while a card is dragged.
  pub fn on_wheel(&mut self, delta: i32) {
    if self.dragging.is_some() {
      return;
    }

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

  /// Strip-local front layer rectangle of the card that shows the window,
  /// if a visible card does: the flight target of a window minimized into
  /// the card, and the flight source of a window restored from it.
  pub fn card_front_rect(&self, window_id: Uuid) -> Option<Rect> {
    let card = self.cards.iter().find(|card| {
      card.visible
        && card
          .data
          .windows
          .iter()
          .any(|window| window.window_id == window_id)
    })?;

    Some(self.mirrored(self.layer_rect(card, 0)))
  }

  /// Card-sized rectangle centred on the midpoint of the strip's inner
  /// edge (the edge facing the stage), in strip-local physical pixels.
  ///
  /// Flights of windows that have no card land on (or leave from) this
  /// rectangle and fade.
  pub fn inner_edge_rect(&self) -> Rect {
    let (card_width, card_height) = self.card_size();
    #[allow(clippy::cast_precision_loss)]
    let inner_x = if self.is_right_docked() {
      0.0
    } else {
      self.geometry.width as f32
    };
    #[allow(clippy::cast_precision_loss)]
    let center_y = self.geometry.height as f32 / 2.0;

    rounded_rect(
      inner_x - card_width / 2.0,
      center_y - card_height / 2.0,
      card_width,
      card_height,
    )
  }

  /// Whether a card is currently dragged with the left button.
  ///
  /// While dragging, the runtime enlarges the overlay window to the
  /// monitor's working area and polls the cursor position and the left
  /// button state.
  pub fn is_dragging(&self) -> bool {
    self.dragging.is_some()
  }

  /// Whether a card is pressed with the left button, whether or not the
  /// press has turned into a drag yet.
  ///
  /// A press has to be polled as well: when the cursor leaves the overlay
  /// window quickly, Windows coalesces the intermediate moves into one
  /// that lies outside the window and is never delivered, so the drag
  /// could not start from window input alone.
  pub fn is_pressed(&self) -> bool {
    self.pressed.is_some() || self.dragging.is_some()
  }

  /// Ends a press or drag in progress without producing an intent, so a
  /// later release yields none.
  ///
  /// Used when the strip is hidden: the strip is paused or its workspace
  /// shows a fullscreen window.
  pub fn cancel_drag(&mut self) {
    self.dragging = None;
    self.pressed = None;
  }

  /// Records a left button press on the hovered card, at the current
  /// cursor position.
  pub fn on_button_down(&mut self) {
    self.pressed = self
      .hovered
      .clone()
      .zip(self.cursor)
      .map(|(card, position)| Pressed { card, position });
  }

  /// Ends a left button press, returning the intent it produced.
  ///
  /// Releasing a dragged card drops it: dropped over the stage (outside
  /// the strip rect but inside the working area), the card is added to
  /// the stage (`AddToStage` with the card's stage applications and all
  /// of its windows, front window first); dropped inside the strip rect
  /// or outside the working area, nothing happens.
  ///
  /// Otherwise the release is a click, i.e. a press and release on the
  /// same card: releasing on the close button of the hovered card closes
  /// all of its windows, releasing elsewhere on the card switches to the
  /// card's stage (restores all of its windows, minimizes the other
  /// applications' visible windows, and focuses the card's front
  /// window), and releasing anywhere else yields no intent. Window IDs
  /// are ordered front window first, as in the card snapshot.
  ///
  /// Releasing twice yields no second intent.
  pub fn on_button_up(&mut self) -> Option<StageIntent> {
    if let Some(drag) = self.dragging.take() {
      self.pressed = None;
      return self.drop_intent(&drag);
    }

    let pressed = self.pressed.take()?;
    let Pressed { card, .. } = pressed;

    if self.hovered != Some(card.clone()) {
      return None;
    }

    let card = self
      .cards
      .iter()
      .find(|state| state.data.app_keys == card)?;

    let window_ids: Vec<Uuid> = card
      .data
      .windows
      .iter()
      .map(|window| window.window_id)
      .collect();

    if self.is_cursor_on_close_button(card) {
      return Some(StageIntent::CloseWindows { window_ids });
    }

    Some(StageIntent::SwitchToCard {
      app_keys: card.data.stage_app_keys.clone(),
      window_ids,
    })
  }

  /// The card under the given strip-local point, for a context menu:
  /// the application keys of its stage and the IDs of its windows, front
  /// window first.
  ///
  /// Uses the same hit test as hovering, and `None` outside every card.
  pub fn context_menu_target(
    &self,
    x: i32,
    y: i32,
  ) -> Option<(CardKey, Vec<Uuid>)> {
    let (x, y) = self.local_point(x, y);
    let card = self
      .layout
      .card_at(x, y)
      .and_then(|index| self.cards.get(index))?;

    let window_ids = card
      .data
      .windows
      .iter()
      .map(|window| window.window_id)
      .collect();

    Some((card.data.stage_app_keys.clone(), window_ids))
  }

  /// Starts dragging the pressed card if the cursor moved at least
  /// [`visuals::DRAG_THRESHOLD`] logical pixels since the press; returns
  /// whether a drag started.
  fn start_drag(&mut self) -> bool {
    let Some(pressed) = &self.pressed else {
      return false;
    };

    let Some((cursor_x, cursor_y)) = self.cursor else {
      return false;
    };

    let (cursor_x, cursor_y) = self.local_point(cursor_x, cursor_y);
    let (press_x, press_y) =
      self.local_point(pressed.position.0, pressed.position.1);
    let threshold = scaled(visuals::DRAG_THRESHOLD, self.unit());

    if (cursor_x - press_x).abs().max((cursor_y - press_y).abs())
      < threshold
    {
      return false;
    }

    let card = pressed.card.clone();

    let Some(front) = self
      .cards
      .iter()
      .find(|state| state.data.app_keys == card)
      .map(|state| self.card_rect(state))
    else {
      self.pressed = None;
      return false;
    };

    self.dragging = Some(Drag {
      card,
      offset: (press_x - front.x(), press_y - front.y()),
    });

    true
  }

  /// Intent of dropping a dragged card at the current cursor position:
  /// `AddToStage` when the cursor is over the stage (outside the strip
  /// rect but inside the working area), otherwise `None`.
  fn drop_intent(&self, drag: &Drag) -> Option<StageIntent> {
    if !self.cursor_is_over_stage() {
      return None;
    }

    let card = self
      .cards
      .iter()
      .find(|state| state.data.app_keys == drag.card)?;

    let window_ids: Vec<Uuid> = card
      .data
      .windows
      .iter()
      .map(|window| window.window_id)
      .collect();

    Some(StageIntent::AddToStage {
      app_keys: card.data.stage_app_keys.clone(),
      window_ids,
    })
  }

  /// Whether the cursor is over the stage: outside the strip rect (a
  /// half-open rect, so the strip's inner edge already belongs to the
  /// stage) and inside the monitor's working area.
  fn cursor_is_over_stage(&self) -> bool {
    let Some((x, y)) = self.cursor else {
      return false;
    };

    let inside_strip = x >= 0
      && x < self.geometry.width
      && y >= 0
      && y < self.geometry.height;

    !inside_strip
      && self.geometry.working_area.contains_point(&Point { x, y })
  }

  /// Center path of the stage outline in strip-local coordinates: the
  /// working area minus the strip rect, inset by half the outline width
  /// so the outline lies inside the stage.
  fn stage_highlight_rect(&self) -> Rect {
    let inset = scaled(visuals::STAGE_HIGHLIGHT_WIDTH, self.unit()) / 2;
    let area = &self.geometry.working_area;
    let stage = if self.is_right_docked() {
      Rect::from_xy(area.left, area.top, -area.left, area.height())
    } else {
      Rect::from_xy(
        self.geometry.width,
        area.top,
        area.right - self.geometry.width,
        area.height(),
      )
    };

    Rect::from_xy(
      stage.left + inset,
      stage.top + inset,
      stage.width() - 2 * inset,
      stage.height() - 2 * inset,
    )
  }

  /// Translation of the dragged card in strip-local space, so that its
  /// front rect keeps the grab offset under the cursor.
  fn drag_delta(&self) -> Option<(i32, i32)> {
    let drag = self.dragging.as_ref()?;
    let (cursor_x, cursor_y) = self.cursor?;
    let (cursor_x, cursor_y) = self.local_point(cursor_x, cursor_y);

    let card = self
      .cards
      .iter()
      .find(|state| state.data.app_keys == drag.card)?;
    let front = self.card_rect(card);

    let dx = cursor_x - drag.offset.0 - front.x();
    let dy = cursor_y - drag.offset.1 - front.y();

    Some(if self.is_right_docked() {
      (-dx, dy)
    } else {
      (dx, dy)
    })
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

  /// Starts the hover spring of the card with the given application keys
  /// towards `to`, if such a card exists.
  fn retarget_hover(&mut self, app_keys: Option<&[String]>, to: f32) {
    let Some(app_keys) = app_keys else {
      return;
    };

    if let Some(card) = self
      .cards
      .iter_mut()
      .find(|card| card.data.app_keys == app_keys)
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
    let hovered_visible = self.hovered.as_ref().is_some_and(|app_keys| {
      self
        .cards
        .iter()
        .any(|card| &card.data.app_keys == app_keys && card.visible)
    });
    if !hovered_visible {
      self.hovered = None;
    }

    self.layout = layout;
  }

  /// Collects the ops of one frame in draw order.
  ///
  /// While a dragged card's cursor is over the stage, the stage outline is
  /// drawn first, behind everything. Leaving cards are drawn next
  /// (underneath the remaining content), then cards from the bottom slot
  /// up, the hovered card last, and a dragged card on top of everything,
  /// translated so that it follows the cursor.
  fn build_ops(&self) -> Vec<DrawOp> {
    let dragged_key = self.dragging.as_ref().map(|drag| &drag.card);

    let mut order: Vec<&CardState> =
      self.cards.iter().filter(|card| card.visible).collect();
    order.sort_by_key(|card| Reverse(card.slot));

    if let Some(position) = order.iter().position(|card| {
      self.hovered.as_deref() == Some(card.data.app_keys.as_slice())
    }) {
      let hovered = order.remove(position);
      order.push(hovered);
    }

    // The dragged card is drawn last, on top of everything.
    if let Some(position) = order
      .iter()
      .position(|card| Some(&card.data.app_keys) == dragged_key)
    {
      let dragged = order.remove(position);
      order.push(dragged);
    }

    let mut ops: Vec<DrawOp> = Vec::new();

    if self.dragging.is_some() && self.cursor_is_over_stage() {
      ops.push(DrawOp::StageHighlight {
        rect: self.stage_highlight_rect(),
      });
    }

    ops.extend(
      self
        .leaving
        .iter()
        .flat_map(|card| self.card_ops(card, Pose::Rest)),
    );

    // The dragged card (moved to the end above) is drawn separately,
    // translated to the cursor.
    let dragged = order
      .last()
      .filter(|card| Some(&card.data.app_keys) == dragged_key)
      .copied();
    let rest = match dragged {
      Some(_) => &order[..order.len() - 1],
      None => &order[..],
    };

    for card in rest {
      ops.extend(self.card_ops(card, Pose::Rest));
    }

    if let Some(card) = dragged {
      let mut dragged_ops = self.card_ops(card, Pose::Dragged);

      if let Some((dx, dy)) = self.drag_delta() {
        translate_ops(&mut dragged_ops, dx, dy);
      }

      ops.extend(dragged_ops);
    }

    ops
  }

  /// Drawing instructions of a single card.
  ///
  /// Emits the card's layers from the back layer to the front layer,
  /// then the app icon overlays (one per application, the first one on
  /// top), the label, and (while hovered) the close button. Cards at a
  /// clipped edge of the strip are blurred and dimmed, except the hovered
  /// card; the app icons follow the opacity but are never blurred.
  ///
  /// A dragged card is drawn in the drag pose: upright and scaled by
  /// [`visuals::DRAG_SCALE`], without a close button.
  fn card_ops(&self, card: &CardState, pose: Pose) -> Vec<DrawOp> {
    let Some(front_window) = card.data.windows.first() else {
      return Vec::new();
    };

    let is_hovered = pose == Pose::Rest
      && self.hovered.as_deref() == Some(card.data.app_keys.as_slice());
    // LINT: `edge_fade` is exactly 0 or 1 from the layout, so an exact
    // comparison is intentional.
    #[allow(clippy::float_cmp)]
    let faded = card.edge_fade == 1.0 && !is_hovered && pose == Pose::Rest;
    let opacity = if faded {
      card.appear.value * visuals::EDGE_FADE_OPACITY
    } else {
      card.appear.value
    };
    let (tilt, scale) = match pose {
      Pose::Rest => (card.tilt(), card.scale()),
      Pose::Dragged => (visuals::HOVER_TILT_DEG, visuals::DRAG_SCALE),
    };
    let tilt_deg = if self.is_right_docked() { -tilt } else { tilt };

    let layer_count =
      card.data.windows.len().min(visuals::MAX_CARD_LAYERS);
    let mut ops = Vec::with_capacity(layer_count + 4);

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

    // The front windows of the card's applications, in card order (the
    // order of their windows); only applications with a window in the
    // card get an icon.
    let icon_windows: Vec<Uuid> = {
      let mut seen: Vec<&str> = Vec::new();

      card
        .data
        .windows
        .iter()
        .filter(|window| {
          if seen.contains(&window.app_key.as_str()) {
            return false;
          }

          seen.push(&window.app_key);
          true
        })
        .map(|window| window.window_id)
        .take(visuals::MAX_APP_ICONS)
        .collect()
    };

    // Drawn back to front, so the first application's icon is on top.
    for (index, window_id) in icon_windows.iter().enumerate().rev() {
      ops.push(DrawOp::AppIcon {
        window_id: *window_id,
        rect: self.mirrored(self.app_icon_rect(card, scale, index)),
        opacity,
      });
    }

    ops.push(DrawOp::Label {
      text: front_window.title.clone(),
      rect: self.mirrored(self.label_rect(card, icon_windows.len())),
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
  /// The label is indented by the part of the app icons that overlaps the
  /// label zone plus a small gap, so the text starts to the right of the
  /// icons: the first icon overhangs the card's left edge by
  /// `APP_ICON_LEFT_OVERHANG`, and each further icon of a group card
  /// (`icon_count` in total) extends the row by the non-overlapping part
  /// of its width.
  // LINT: Pixel values are bounded; rounding happens once per rect.
  #[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
  )]
  fn label_rect(&self, card: &CardState, icon_count: usize) -> Rect {
    let unit = self.unit();
    let label_height = scaled(visuals::LABEL_HEIGHT, unit);
    let icon_size = visuals::APP_ICON_SIZE * unit;
    let indent = (1.0 - visuals::APP_ICON_LEFT_OVERHANG) * icon_size
      + icon_count.saturating_sub(1) as f32
        * (1.0 - visuals::APP_ICON_OVERLAP)
        * icon_size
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

  /// Rectangle of the app icon `index` of a card in left-docked space.
  ///
  /// The first icon (index 0) is anchored to the outer bottom-left corner
  /// of the card's scaled front rect: it overhangs the left edge and
  /// hangs below the bottom edge by fixed fractions of the icon size. Each
  /// further icon of a group card is placed towards the stage (right in
  /// left-docked space), overlapping the previous one by
  /// `APP_ICON_OVERLAP` of the icon width. The icons scale with the
  /// card's current scale and are never tilted.
  // LINT: Pixel values are bounded; rounding happens once per rect.
  #[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
  )]
  fn app_icon_rect(
    &self,
    card: &CardState,
    scale: f32,
    index: usize,
  ) -> Rect {
    let card_rect = self.card_rect(card);

    let center_x =
      f32::midpoint(card_rect.left as f32, card_rect.right as f32);
    let center_y =
      f32::midpoint(card_rect.top as f32, card_rect.bottom as f32);
    let scaled_left = center_x - card_rect.width() as f32 * scale / 2.0;
    let scaled_bottom = center_y + card_rect.height() as f32 * scale / 2.0;

    let size = visuals::APP_ICON_SIZE * self.unit() * scale;
    let step = index as f32 * (1.0 - visuals::APP_ICON_OVERLAP) * size;
    let left = scaled_left - visuals::APP_ICON_LEFT_OVERHANG * size + step;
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
      working_area: Rect::from_xy(0, 0, 1920, 1030),
    }
  }

  /// Creates a card window snapshot for the given window.
  fn window(window_id: Uuid, title: &str) -> CardWindowSnapshot {
    CardWindowSnapshot {
      window_id,
      native_window_id: wm_platform::WindowId(1),
      title: title.to_string(),
      app_key: String::new(),
    }
  }

  /// Creates a single-app card snapshot with the given windows, front
  /// first; every window gets the card's application key.
  fn card(
    app_key: &str,
    mut windows: Vec<CardWindowSnapshot>,
  ) -> CardSnapshot {
    for window in &mut windows {
      window.app_key = app_key.to_string();
    }

    CardSnapshot {
      app_keys: vec![app_key.to_string()],
      stage_app_keys: vec![app_key.to_string()],
      windows,
    }
  }

  /// Creates a group card snapshot of the given applications, with
  /// windows front first; each window keeps the `app_key` set on it.
  fn group_card(
    app_keys: &[&str],
    windows: Vec<CardWindowSnapshot>,
  ) -> CardSnapshot {
    let keys: Vec<String> =
      app_keys.iter().map(ToString::to_string).collect();
    CardSnapshot {
      app_keys: keys.clone(),
      stage_app_keys: keys,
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
          ..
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

  /// The front layer rect of the card showing a window (the flight
  /// target into the card and the flight source out of it), and `None`
  /// for a window without a visible card.
  ///
  /// Two-card page at height 1030: content 2 * 130 + 36 = 296, first slot
  /// y = (1030 - 296) / 2 = 367; a front layer sits at slot y + 130 - 112
  /// = slot y + 18.
  #[test]
  fn card_front_rect_finds_the_visible_card_of_a_window() {
    let w1 = Uuid::new_v4();
    let w2 = Uuid::new_v4();
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![
      single_card("app-1", w1, "1"),
      single_card("app-2", w2, "2"),
    ]));

    assert_eq!(
      presenter.card_front_rect(w1),
      Some(Rect::from_xy(24, 385, 176, 112))
    );
    assert_eq!(
      presenter.card_front_rect(w2),
      Some(Rect::from_xy(24, 551, 176, 112))
    );
    assert_eq!(presenter.card_front_rect(Uuid::new_v4()), None);
  }

  /// The flight fallback without a card: the card-sized rectangle
  /// centred on the midpoint of the strip's inner edge (x = 235, y =
  /// 515 at the 1030 px strip), mirrored for a right-docked strip.
  #[test]
  fn inner_edge_rect_is_centred_on_the_strip_inner_edge() {
    let left = Presenter::new(config(), geometry());
    // 235 - 176 / 2 = 147; 515 - 112 / 2 = 459.
    assert_eq!(left.inner_edge_rect(), Rect::from_xy(147, 459, 176, 112));

    let right_config = StageManagerConfig {
      side: StripSide::Right,
      ..config()
    };
    let right = Presenter::new(right_config, geometry());
    assert_eq!(
      right.inner_edge_rect(),
      Rect::from_xy(-88, 459, 176, 112),
      "a right-docked strip's inner edge is at x = 0"
    );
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
  /// restores 32 deg and scale 1.0.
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
    assert_eq!(neighbour_tilt, 32.0);
    assert_eq!(neighbour_scale, 1.0);

    presenter.on_cursor_leave();
    settle(&mut presenter);

    let restored = presenter.frame(0.0);
    let (tilt, scale) = tilt_scale(&restored, ids[0]);
    assert_eq!(tilt, 32.0);
    assert_eq!(scale, 1.0);
  }

  /// Clicking (press + release on the same card) switches to the card:
  /// the intent carries every window of the card, front window first,
  /// including windows beyond the three drawn layers, and the card's
  /// applications.
  #[test]
  fn click_on_card_switches_to_the_card_with_all_windows() {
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
      Some(StageIntent::SwitchToCard {
        app_keys: vec!["chrome".to_string()],
        window_ids: windows,
      })
    );
  }

  /// A group card whose other application has only visible windows still
  /// switches to the whole group: the intent carries every application of
  /// the group, not just the ones that have minimized windows.
  #[test]
  fn click_on_group_card_carries_the_whole_group_when_an_app_is_visible() {
    let front = Uuid::new_v4();
    let mut window = window(front, "front");
    window.app_key = "beta".to_string();
    let grouped = CardSnapshot {
      app_keys: vec!["beta".to_string()],
      stage_app_keys: vec!["alpha".to_string(), "beta".to_string()],
      windows: vec![window],
    };

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![grouped]));
    settle(&mut presenter);

    // The single card is centered: slot rect (24, 450, 176 x 154).
    presenter.on_cursor_move(112, 527);
    presenter.on_button_down();

    assert_eq!(
      presenter.on_button_up(),
      Some(StageIntent::SwitchToCard {
        app_keys: vec!["alpha".to_string(), "beta".to_string()],
        window_ids: vec![front],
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

  /// Pressing on one card and releasing on another card drags it there
  /// (see the drag tests); releasing outside every card yields no intent.
  #[test]
  fn press_and_release_outside_every_card_yields_no_intent() {
    let (cards, _) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    // Press on card 0 (center of slot 0), release outside every card.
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
        working_area: Rect::from_xy(0, 0, 1920, 1050),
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
    assert_eq!(front_layer.tilt_deg, 32.0);
    assert_eq!(front_layer.scale, 1.0);
    assert_eq!(front_layer.opacity, 1.0);
    assert!(!front_layer.blur);

    let middle_layer = layer(&frame, middle);
    assert_eq!(middle_layer.rect, Rect::from_xy(45, 50, 158, 101));
    assert!(!middle_layer.is_front);
    assert_eq!(middle_layer.tilt_deg, 32.0);
    assert_eq!(middle_layer.scale, 1.0);
    assert_eq!(middle_layer.opacity, 1.0);
    assert!(!middle_layer.blur);

    let back_layer = layer(&frame, back);
    assert_eq!(back_layer.rect, Rect::from_xy(67, 46, 141, 90));
    assert!(!back_layer.is_front);
    assert_eq!(back_layer.tilt_deg, 32.0);
    assert_eq!(back_layer.scale, 1.0);
    assert_eq!(back_layer.opacity, 1.0);
    assert!(!back_layer.blur);

    let (label_rect, _, _) = label(&frame, "front-title");
    assert_eq!(label_rect, Rect::from_xy(58, 165, 142, 24));

    let (icon_rect, _) = app_icon(&frame, front);
    assert_eq!(icon_rect, Rect::from_xy(16, 138, 38, 38));

    // All other cards are drawn before the chrome card at slot 0.
  }

  /// A group card stacks the windows of all its applications in the order
  /// they were minimized, shows the front window's title and draws an app
  /// icon for the front window.
  #[test]
  fn group_card_draws_all_windows_with_front_title() {
    let a1 = Uuid::new_v4();
    let a2 = Uuid::new_v4();
    let b1 = Uuid::new_v4();
    let mut alpha1 = window(a1, "a1");
    alpha1.app_key = "alpha".to_string();
    let mut alpha2 = window(a2, "a2");
    alpha2.app_key = "alpha".to_string();
    let mut beta1 = window(b1, "b1");
    beta1.app_key = "beta".to_string();

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![group_card(
      &["alpha", "beta"],
      vec![alpha2, beta1, alpha1],
    )]));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    assert_eq!(layer_order(&frame), vec![a1, b1, a2]);
    let front_layer = layer(&frame, a2);
    assert!(front_layer.is_front);
    assert_eq!(front_layer.rect, Rect::from_xy(24, 468, 176, 112));

    let (label_rect, _, _) = label(&frame, "a2");
    // Two app icons indent the label by 33.64 + 14.44 = 48.08 px.
    assert_eq!(label_rect, Rect::from_xy(72, 580, 128, 24));

    let (icon_rect, _) = app_icon(&frame, a2);
    assert_eq!(icon_rect, Rect::from_xy(16, 553, 38, 38));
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

  /// Window IDs of the app icon ops in draw order.
  fn app_icon_order(frame: &Frame) -> Vec<Uuid> {
    frame
      .ops
      .iter()
      .filter_map(|op| match op {
        DrawOp::AppIcon { window_id, .. } => Some(*window_id),
        _ => None,
      })
      .collect()
  }

  /// App icon rects of the given window's card, in draw order.
  fn app_icon_rects(frame: &Frame, window_id: Uuid) -> Vec<Rect> {
    frame
      .ops
      .iter()
      .filter_map(|op| match op {
        DrawOp::AppIcon {
          window_id: id,
          rect,
          ..
        } if *id == window_id => Some(rect.clone()),
        _ => None,
      })
      .collect()
  }

  /// Whether the frame outlines the stage.
  fn stage_highlighted(frame: &Frame) -> bool {
    frame
      .ops
      .iter()
      .any(|op| matches!(op, DrawOp::StageHighlight { .. }))
  }

  /// Bounds of the stage outline of the frame.
  fn stage_highlight_rect(frame: &Frame) -> Rect {
    frame
      .ops
      .iter()
      .find_map(|op| match op {
        DrawOp::StageHighlight { rect } => Some(rect.clone()),
        _ => None,
      })
      .unwrap_or_else(|| panic!("expected a stage highlight op"))
  }

  /// Presses on the card under the given point, moves the cursor by
  /// (`dx`, `dy`) and releases it.
  fn press_move_release(
    presenter: &mut Presenter,
    x: i32,
    y: i32,
    dx: i32,
    dy: i32,
  ) -> Option<StageIntent> {
    presenter.on_cursor_move(x, y);
    presenter.on_button_down();
    presenter.on_cursor_move(x + dx, y + dy);
    presenter.on_button_up()
  }

  /// A release after moving less than the drag threshold (8 logical px)
  /// is still a click on the card: it switches to the card and never
  /// reports a drag.
  #[test]
  fn movement_below_threshold_stays_a_click() {
    let (cards, ids) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    presenter.on_cursor_move(112, 112);
    presenter.on_button_down();
    presenter.on_cursor_move(119, 112);
    assert!(!presenter.is_dragging());

    assert_eq!(
      presenter.on_button_up(),
      Some(StageIntent::SwitchToCard {
        app_keys: vec!["app-1".to_string()],
        window_ids: vec![ids[0]],
      })
    );
  }

  /// Moving 8 px with the button down starts a drag: the dragged card is
  /// drawn upright at scale 1.08 with its grab offset under the cursor,
  /// the other cards lose their hover, and the dragged card is emitted
  /// last.
  ///
  /// Worked example (6 cards, slot 0 at y 35, front card (24, 53)): the
  /// grab point is (112, 112), i.e. 88 px right of and 59 px below the
  /// card's origin. Moving 8 px right translates the card to (32, 53);
  /// moving on to (60, 300) puts its origin at (60 - 88, 300 - 59) =
  /// (-28, 241), its label and app icon move by the same delta.
  #[test]
  fn dragging_moves_the_card_under_the_cursor_in_hover_pose() {
    let (cards, ids) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    presenter.on_cursor_move(112, 112);
    presenter.on_button_down();
    presenter.on_cursor_move(120, 112);

    assert!(presenter.is_dragging());

    let frame = presenter.frame(0.0);

    let dragged = layer(&frame, ids[0]);
    assert_eq!(dragged.rect, Rect::from_xy(32, 53, 176, 112));
    assert_eq!(dragged.tilt_deg, 0.0);
    assert_eq!(dragged.scale, 1.08);

    // No other card is hovered.
    let (tilt, scale) = tilt_scale(&frame, ids[1]);
    assert_eq!((tilt, scale), (32.0, 1.0));
    assert!(
      !frame
        .ops
        .iter()
        .any(|op| matches!(op, DrawOp::CloseButton { .. })),
      "no close button while dragging"
    );

    // The dragged card is drawn last, on top.
    assert_eq!(layer_order(&frame).last(), Some(&ids[0]));

    // Moving on keeps the grab offset under the cursor.
    presenter.on_cursor_move(60, 300);
    let frame = presenter.frame(0.0);

    assert_eq!(
      card_rect(&frame, ids[0]),
      Rect::from_xy(-28, 241, 176, 112)
    );
    let (label_rect, _, _) = label(&frame, "1");
    // Resting label (58, 165) shifted by (-52, 188).
    assert_eq!(label_rect, Rect::from_xy(6, 353, 142, 24));
    let (icon_rect, _) = app_icon(&frame, ids[0]);
    // The icon scales with the drag pose (1.08): untranslated it is
    // (8, 141, 41 x 41) instead of the resting (16, 138, 38 x 38); shifted
    // by (-52, 188).
    assert_eq!(icon_rect, Rect::from_xy(-44, 329, 41, 41));
  }

  /// The dragged card follows the cursor wherever it goes on the monitor:
  /// beyond the strip's width the card keeps its grab offset under the
  /// cursor, keeps its label and icon, and the frame outlines the stage
  /// (the working area minus the strip rect) behind everything; back over
  /// the strip the outline disappears.
  ///
  /// Worked example (6 cards, slot 0 at y 35, front card (24, 53), grab
  /// point (112, 112)): moving to (700, 300) puts the card at (700 - 88,
  /// 300 - 59) = (612, 241), its label at (58 + 588, 165 + 188) and its
  /// icon at (8 + 588, 141 + 188). The stage is the 1920 x 1030 working
  /// area minus the 235 px strip, inset by half the 2 px outline: (236, 1,
  /// 1683 x 1028).
  #[test]
  fn dragging_beyond_the_strip_follows_the_cursor_and_highlights_the_stage(
  ) {
    let (cards, ids) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    presenter.on_cursor_move(112, 112);
    presenter.on_button_down();
    presenter.on_cursor_move(120, 112);
    assert!(
      !stage_highlighted(&presenter.frame(0.0)),
      "no outline while the cursor is over the strip"
    );

    presenter.on_cursor_move(700, 300);
    let frame = presenter.frame(0.0);

    assert_eq!(
      card_rect(&frame, ids[0]),
      Rect::from_xy(612, 241, 176, 112)
    );
    let (label_rect, _, _) = label(&frame, "1");
    assert_eq!(label_rect, Rect::from_xy(646, 353, 142, 24));
    let (icon_rect, _) = app_icon(&frame, ids[0]);
    assert_eq!(icon_rect, Rect::from_xy(596, 329, 41, 41));
    assert!(stage_highlighted(&frame));
    assert_eq!(
      stage_highlight_rect(&frame),
      Rect::from_xy(236, 1, 1683, 1028)
    );
    assert!(
      matches!(frame.ops.first(), Some(DrawOp::StageHighlight { .. })),
      "the outline is drawn first, behind every card"
    );
    assert_eq!(layer_order(&frame).last(), Some(&ids[0]));

    // Back over the strip the outline disappears and the card follows.
    presenter.on_cursor_move(100, 300);
    let frame = presenter.frame(0.0);

    assert!(!stage_highlighted(&frame));
    assert_eq!(
      card_rect(&frame, ids[0]),
      Rect::from_xy(12, 241, 176, 112)
    );
  }

  /// Releasing a dragged card over the stage adds it to the stage with its
  /// stage applications and all of its windows, front window first.
  /// Releasing it inside the strip rect — on empty strip area or on
  /// another card — and releasing it outside the working area cancel. The
  /// outline ends with the drag, and a second release yields no second
  /// intent.
  ///
  /// With 6 cards, card 0's center is (112, 112) and card 1 spans
  /// (24, 201, 176 x 154); the working area is (0, 0, 1920 x 1030).
  #[test]
  fn releasing_over_the_stage_adds_the_card_and_inside_the_strip_cancels()
  {
    let (cards, ids) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    // On another card (112, 278): cancelled.
    assert_eq!(press_move_release(&mut presenter, 112, 112, 0, 166), None);
    assert!(!presenter.is_dragging());

    // On empty strip area, left of the 24 px edge margin: cancelled.
    assert_eq!(
      press_move_release(&mut presenter, 112, 112, -102, 388),
      None
    );

    // Outside the working area: below it, right of it, and above it.
    for (dx, dy) in [(0, 1000), (1900, 0), (0, -112)] {
      assert_eq!(
        press_move_release(&mut presenter, 112, 112, dx, dy),
        None,
        "a release at ({dx}, {dy}) from the card center is outside the \
         working area"
      );
    }

    // On the strip's inner edge (x = 235 is already outside the strip):
    // adds the card to the stage.
    assert_eq!(
      press_move_release(&mut presenter, 112, 112, 123, 0),
      Some(StageIntent::AddToStage {
        app_keys: vec!["app-1".to_string()],
        window_ids: vec![ids[0]],
      })
    );
    assert!(!stage_highlighted(&presenter.frame(0.0)));
    assert_eq!(presenter.on_button_up(), None, "no second intent");

    // Well over the stage: adds the card to the stage.
    assert_eq!(
      press_move_release(&mut presenter, 112, 112, 500, 0),
      Some(StageIntent::AddToStage {
        app_keys: vec!["app-1".to_string()],
        window_ids: vec![ids[0]],
      })
    );
  }

  /// A group card dragged onto the stage carries the whole group: its
  /// stage applications (including an application whose windows are all
  /// visible) and every window of the card, front window first.
  #[test]
  fn dragging_a_group_card_to_the_stage_carries_the_whole_group() {
    let front = Uuid::new_v4();
    let back = Uuid::new_v4();
    let mut front_window = window(front, "front");
    front_window.app_key = "beta".to_string();
    let mut back_window = window(back, "back");
    back_window.app_key = "beta".to_string();
    let grouped = CardSnapshot {
      app_keys: vec!["beta".to_string()],
      stage_app_keys: vec!["alpha".to_string(), "beta".to_string()],
      windows: vec![front_window, back_window],
    };

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![grouped]));
    settle(&mut presenter);

    // The single card is centered: slot rect (24, 450, 176 x 154).
    assert_eq!(
      press_move_release(&mut presenter, 112, 527, 500, 0),
      Some(StageIntent::AddToStage {
        app_keys: vec!["alpha".to_string(), "beta".to_string()],
        window_ids: vec![front, back],
      })
    );
  }

  /// While dragging, the cursor leaving the window is ignored and wheel
  /// input does not scroll the strip.
  #[test]
  fn cursor_leave_and_wheel_are_ignored_while_dragging() {
    let (cards, ids) = cards_with_titles(7);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    presenter.on_cursor_move(112, 112);
    presenter.on_button_down();
    presenter.on_cursor_move(130, 112);
    presenter.on_cursor_leave();
    settle(&mut presenter);

    assert!(presenter.is_dragging());
    let before = presenter.frame(0.0);
    assert_eq!(
      card_rect(&before, ids[0]),
      Rect::from_xy(42, 53, 176, 112)
    );

    // With 7 cards on a capacity of 6 a wheel step would scroll; during
    // a drag it does not.
    presenter.on_wheel(120);
    let after = presenter.frame(0.016);

    assert!(!after.is_animating);
    assert_eq!(card_rect(&after, ids[0]), card_rect(&before, ids[0]));
    assert_eq!(card_rect(&after, ids[1]).y(), 219);
  }

  /// A card that leaves the snapshot during a drag ends the drag, and a
  /// release afterwards yields no intent.
  #[test]
  fn dragged_card_leaving_the_snapshot_cancels_the_drag() {
    let (cards, ids) = cards_with_titles(2);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    presenter.on_cursor_move(112, 450);
    presenter.on_button_down();
    presenter.on_cursor_move(140, 450);
    assert!(presenter.is_dragging());

    presenter
      .apply_snapshot(strip(vec![single_card("app-2", ids[1], "2")]));

    assert!(!presenter.is_dragging());
    assert_eq!(presenter.on_button_up(), None);
  }

  /// A group card draws up to three app icons, one per application that
  /// has minimized windows, at the front window of each application: the
  /// first application's icon at the corner and each following one
  /// overlapped by 62% towards the stage, with the later ones drawn first
  /// so the first application is on top. The label is indented past the
  /// icons.
  ///
  /// Worked example (single card, slot y 450, front card (24, 468), rest
  /// icon size 38): the corner icon is (16, 553); each next icon steps
  /// 0.38 * 38 = 14.44 px right: (30, 553), (45, 553). The label indent
  /// is 33.64 + 2 * 14.44 = 62.52 → the label starts at x = 86.52 → 87.
  #[test]
  fn group_card_draws_up_to_three_overlapping_app_icons() {
    let ids: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
    let apps = ["a", "b", "c", "d"];
    let windows: Vec<CardWindowSnapshot> = ids
      .iter()
      .enumerate()
      .map(|(index, id)| CardWindowSnapshot {
        app_key: apps[index].to_string(),
        ..window(*id, &format!("w{index}"))
      })
      .collect();

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![group_card(&apps, windows)]));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    assert_eq!(app_icon_order(&frame), vec![ids[2], ids[1], ids[0]]);
    assert_eq!(
      app_icon_rects(&frame, ids[0]),
      vec![Rect::from_xy(16, 553, 38, 38)]
    );
    assert_eq!(
      app_icon_rects(&frame, ids[1]),
      vec![Rect::from_xy(30, 553, 38, 38)]
    );
    assert_eq!(
      app_icon_rects(&frame, ids[2]),
      vec![Rect::from_xy(45, 553, 38, 38)]
    );

    let (label_rect, _, _) = label(&frame, "w0");
    assert_eq!(label_rect, Rect::from_xy(87, 580, 113, 24));
  }

  /// A group card draws icons only for the applications that have
  /// minimized windows, in the order of their front windows in the card:
  /// the front window's application sits at the corner and is drawn on
  /// top.
  #[test]
  fn group_card_draws_icons_in_front_window_order() {
    let a1 = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let mut alpha = window(a1, "a1");
    alpha.app_key = "alpha".to_string();
    let mut gamma = window(c1, "c1");
    gamma.app_key = "gamma".to_string();

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![group_card(
      &["alpha", "gamma"],
      vec![gamma, alpha],
    )]));
    settle(&mut presenter);

    let frame = presenter.frame(0.0);

    assert_eq!(app_icon_order(&frame), vec![a1, c1]);
    assert_eq!(
      app_icon_rects(&frame, c1),
      vec![Rect::from_xy(16, 553, 38, 38)]
    );
    assert_eq!(
      app_icon_rects(&frame, a1),
      vec![Rect::from_xy(30, 553, 38, 38)]
    );
  }

  /// The context menu target is the card under the point (same hit test
  /// as hovering), carrying its applications and all of its windows.
  #[test]
  fn context_menu_target_is_the_card_under_the_point() {
    let (cards, ids) = cards_with_titles(6);
    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    assert_eq!(
      presenter.context_menu_target(112, 112),
      Some((vec!["app-1".to_string()], vec![ids[0]]))
    );
    // The label zone below the stack belongs to the card.
    assert_eq!(
      presenter.context_menu_target(112, 178),
      Some((vec!["app-1".to_string()], vec![ids[0]]))
    );
    assert_eq!(presenter.context_menu_target(10, 500), None);
    assert_eq!(presenter.context_menu_target(112, 190), None);
  }

  /// The context menu of a group card targets the whole group's
  /// applications, even when only some of them have minimized windows.
  #[test]
  fn context_menu_target_of_group_card_returns_the_whole_group() {
    let front = Uuid::new_v4();
    let mut window = window(front, "front");
    window.app_key = "beta".to_string();
    let grouped = CardSnapshot {
      app_keys: vec!["beta".to_string()],
      stage_app_keys: vec!["alpha".to_string(), "beta".to_string()],
      windows: vec![window],
    };

    let mut presenter = Presenter::new(config(), geometry());
    presenter.apply_snapshot(strip(vec![grouped]));
    settle(&mut presenter);

    assert_eq!(
      presenter.context_menu_target(112, 527),
      Some((vec!["alpha".to_string(), "beta".to_string()], vec![front]))
    );
  }

  /// A right-docked strip drags into the stage on its left: the
  /// strip-local cursor turns negative, the stage outline covers the
  /// negative-x stage, the dragged card is drawn under the cursor beyond
  /// the strip's width, and releasing there adds the card to the stage.
  ///
  /// Worked example (235 px strip on a 1920 px working area, card 0's
  /// front rect mirrored to (35, 53, 176 x 112)): pressing at strip x 123
  /// (left-docked local 112) and moving to strip x 113 (local 122) drags
  /// the card 10 px towards the screen edge: its front rect is (25, 53).
  /// Moving on to strip x -600 (local 235 + 600 = 835) translates the card
  /// by -(835 - 88 - 24) = -723: (35 - 723, 53) = (-688, 53). The stage is
  /// the 1685 px left of the strip, in strip-local coordinates
  /// (-1685, 0, 1685 x 1030), inset by half the 2 px outline: (-1684, 1,
  /// 1683 x 1028).
  #[test]
  fn right_docked_strip_drags_into_the_stage_with_negative_x() {
    let config = StageManagerConfig {
      side: StripSide::Right,
      ..config()
    };
    let geometry = StripGeometry {
      width: 235,
      height: 1030,
      scale_factor: 1.0,
      working_area: Rect::from_xy(-1685, 0, 1920, 1030),
    };
    let (cards, ids) = cards_with_titles(6);
    let mut presenter = Presenter::new(config, geometry);
    presenter.apply_snapshot(strip(cards));
    settle(&mut presenter);

    presenter.on_cursor_move(123, 112);
    presenter.on_button_down();
    presenter.on_cursor_move(113, 112);

    assert!(presenter.is_dragging());

    let frame = presenter.frame(0.0);
    assert_eq!(card_rect(&frame, ids[0]), Rect::from_xy(25, 53, 176, 112));
    assert_eq!(tilt_scale(&frame, ids[0]).0, 0.0);
    assert!(
      !stage_highlighted(&frame),
      "strip x 113 is still inside the strip"
    );

    presenter.on_cursor_move(-600, 112);
    let frame = presenter.frame(0.0);

    assert_eq!(
      card_rect(&frame, ids[0]),
      Rect::from_xy(-688, 53, 176, 112)
    );
    assert!(stage_highlighted(&frame));
    assert_eq!(
      stage_highlight_rect(&frame),
      Rect::from_xy(-1684, 1, 1683, 1028)
    );

    assert_eq!(
      presenter.on_button_up(),
      Some(StageIntent::AddToStage {
        app_keys: vec!["app-1".to_string()],
        window_ids: vec![ids[0]],
      })
    );
    assert!(!stage_highlighted(&presenter.frame(0.0)));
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
  /// card 0 (24, 53, 176 x 112) mirrors to (35, 53) with tilt -32 deg,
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
    assert_eq!(tilt, -32.0);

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
      working_area: Rect::from_xy(0, 0, 1920, 1230),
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
