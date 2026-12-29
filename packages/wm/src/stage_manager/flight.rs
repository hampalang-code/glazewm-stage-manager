//! Window flights between the stage and the cards of the strip.
//!
//! A flight is the picture of one window travelling along an ease-out
//! curve for [`FLIGHT_DURATION`]: into its card when the window is
//! minimized, or out of its card when it is restored. The motion math
//! ([`pose`]) is pure; the strip runtime resolves the card-side rectangle
//! and draws the flight, and the WM thread lands the deferred native
//! restore of a window that flew out ([`land_due`]).
use std::time::{Duration, Instant};

use tracing::warn;
use uuid::Uuid;
use wm_common::{DisplayState, StripSide, WindowState};
use wm_platform::Rect;

use super::visuals;
use crate::{
  commands::general::{platform_sync, window_frame_rect},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Duration of one flight.
pub const FLIGHT_DURATION: Duration = Duration::from_millis(220);

/// Direction of a window's flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlightKind {
  /// The window was minimized: its picture flies from the window to its
  /// card (or to the strip's inner edge and fades out when it has no
  /// card).
  IntoCard,

  /// The window was restored: its picture flies from its card (or from
  /// the strip's inner edge, fading in, when the window was not on a
  /// card) to the window.
  OutOfCard,
}

/// Request sent from the WM thread to a monitor's strip thread to animate
/// one window's flight.
///
/// Rectangle are in physical screen pixels; the strip thread converts them
/// to strip-local coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct FlightRequest {
  /// ID of the flying window's container in the WM tree.
  pub window_id: Uuid,

  /// Screen rectangle of the window: its frame before it was minimized
  /// (into the card) or the rectangle it is restored to (out of the
  /// card).
  pub window_rect: Rect,

  /// Direction of the flight.
  pub kind: FlightKind,
}

/// Pose of a flying window picture at one instant, in strip-local
/// physical pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct FlightPose {
  /// Rectangle the picture is drawn into.
  pub rect: Rect,

  /// Signed tilt around the vertical axis in degrees, already negated for
  /// a right-docked strip (the renderer tilts about the rectangle's outer
  /// edge, like a card).
  pub tilt_deg: f32,

  /// Opacity (0..=1).
  pub opacity: f32,
}

/// Progress (0..=1) of a flight after `elapsed`, linear in time.
///
/// The flight ends at [`FLIGHT_DURATION`]; later times stay at 1.
pub fn progress(elapsed: Duration) -> f32 {
  let total = FLIGHT_DURATION.as_secs_f32();

  (elapsed.as_secs_f32() / total).clamp(0.0, 1.0)
}

/// Ease-out curve of a flight: `1 - (1 - t)^3`.
///
/// Starts fast and settles gently into the target, so the picture leaves
/// the window with speed and lands softly on the card.
pub fn ease_out(t: f32) -> f32 {
  let remaining = 1.0 - t.clamp(0.0, 1.0);

  1.0 - remaining * remaining * remaining
}

/// Whether a flight started `elapsed` ago has landed.
pub fn is_finished(elapsed: Duration) -> bool {
  elapsed >= FLIGHT_DURATION
}

/// Linearly interpolates between two rectangles at `factor` (0..=1),
/// rounding to whole pixels.
///
/// At 0 the result is `from` exactly and at 1 it is `to` exactly.
// LINT: Pixel coordinates fit `f32` precision; the result is rounded to
// whole pixels before truncating.
#[allow(
  clippy::cast_precision_loss,
  clippy::cast_possible_truncation,
  clippy::cast_sign_loss
)]
fn lerp_rect(from: &Rect, to: &Rect, factor: f32) -> Rect {
  let lerp = |a: i32, b: i32| -> i32 {
    (a as f32 + (b as f32 - a as f32) * factor).round() as i32
  };

  Rect::from_ltrb(
    lerp(from.left, to.left),
    lerp(from.top, to.top),
    lerp(from.right, to.right),
    lerp(from.bottom, to.bottom),
  )
}

/// Pose of a flight's picture after `elapsed`, in strip-local coordinates.
///
/// The picture starts at `window_rect` (the window's frame on the stage)
/// and lands on the card's front layer rect (`card_rect`), both in
/// strip-local physical pixels. Without a card, it flies to `edge_rect` —
/// the card-sized rectangle centred on the midpoint of the strip's inner
/// edge — and fades out (into the card) or in (out of the card). The
/// tilt goes from 0° (upright) to [`visuals::TILT_DEG`] while flying into
/// the card and back the other way while flying out; the renderer tilts
/// about the drawn rectangle's outer edge, which is the card's outer edge
/// when the flight lands. `side` mirrors the tilt sign for strips docked
/// to the right.
pub fn pose(
  kind: FlightKind,
  window_rect: &Rect,
  card_rect: Option<&Rect>,
  edge_rect: &Rect,
  side: StripSide,
  elapsed: Duration,
) -> FlightPose {
  let eased = ease_out(progress(elapsed));
  let target = card_rect.unwrap_or(edge_rect);

  let (rect, tilt_fraction) = match kind {
    FlightKind::IntoCard => (lerp_rect(window_rect, target, eased), eased),
    FlightKind::OutOfCard => {
      (lerp_rect(target, window_rect, eased), 1.0 - eased)
    }
  };

  let opacity = if card_rect.is_some() {
    1.0
  } else {
    match kind {
      FlightKind::IntoCard => 1.0 - eased,
      FlightKind::OutOfCard => eased,
    }
  };

  let tilt = visuals::TILT_DEG * tilt_fraction;
  let tilt_deg = if side == StripSide::Right {
    -tilt
  } else {
    tilt
  };

  FlightPose {
    rect,
    tilt_deg,
    opacity,
  }
}

/// Lands the deferred native restores that are due at `now` on the WM
/// thread: every window whose flight out of its card has landed is
/// restored to its layout rectangle (the window stayed natively minimized
/// while it flew, or restored but cloaked as a live card) and uncloaked,
/// focused if it is the WM's focused container, and queued for a redraw;
/// then the WM is synced.
///
/// Call from the WM event loop when
/// [`StageManager::next_landing`](crate::stage_manager::StageManager::next_landing)
/// elapses. A window that should be hidden again (minimized or hidden on
/// a hidden workspace) or that left the tree is skipped and left
/// minimized.
pub fn land_due(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let due = state.stage_manager.take_due_landings(Instant::now());

  land(state, config, due)
}

/// Lands every deferred restore at once, whether its flight has finished
/// or not.
///
/// Call on WM exit so that no window is left minimized.
pub fn land_all(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let in_flight = state.stage_manager.take_all_in_flight();

  land(state, config, in_flight)
}

/// Native-restores and redraws the given windows, then syncs the WM.
fn land(
  state: &mut WmState,
  config: &UserConfig,
  window_ids: Vec<Uuid>,
) -> anyhow::Result<()> {
  if window_ids.is_empty() {
    return Ok(());
  }

  for window_id in window_ids {
    let Some(window) = state
      .container_by_id(window_id)
      .and_then(|container| container.as_window_container().ok())
    else {
      continue;
    };

    // The window may have been minimized or hidden again before its
    // flight landed; leave it minimized.
    if window.state() == WindowState::Minimized
      || window.display_state() == DisplayState::Hidden
    {
      continue;
    }

    let rect = match window_frame_rect(&window) {
      Ok(rect) => rect,
      Err(err) => {
        warn!(
          "Could not compute the landing rectangle of {window}: {err}"
        );
        continue;
      }
    };

    #[cfg(target_os = "windows")]
    {
      use wm_platform::NativeWindowWindowsExt;

      // Position and show the window at its final rect. A live card is
      // natively restored but cloaked: the restore only moves it, and the
      // uncloak shows it — at the rect it lands on, the moment the flight
      // ends. For a natively minimized window the uncloak is a no-op.
      if let Err(err) = window.native().restore(Some(&rect)) {
        warn!("Failed to restore {window} after its flight landed: {err}");
      }

      super::live_card::uncloak(&window);

      // The native focus was deferred with the restore (`sync_focus`
      // skips in-flight windows); focus the window now that it is visible.
      if state.focused_container() == Some(window.clone().into()) {
        if let Err(err) = window.native().focus() {
          warn!("Failed to focus {window} after landing: {err}");
        }
      }
    }

    #[cfg(not(target_os = "windows"))]
    let _ = rect;

    // Position, z-order and display state of the now visible window.
    state.pending_sync.queue_container_to_redraw(window);
  }

  platform_sync(state, config)
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use wm_common::StripSide;
  use wm_platform::Rect;

  use super::{
    ease_out, is_finished, pose, progress, FlightKind, FLIGHT_DURATION,
  };

  /// The window frame on the stage: 400 x 300 at (600, 200).
  fn window_rect() -> Rect {
    Rect::from_xy(600, 200, 400, 300)
  }

  /// A card's front layer rect in a left-docked strip: 176 x 112 at
  /// (24, 555).
  fn card_rect() -> Rect {
    Rect::from_xy(24, 555, 176, 112)
  }

  /// The card-sized rectangle at the midpoint of a left-docked strip's
  /// inner edge (x = 235, y = 519): 176 x 112 at (147, 463).
  fn edge_rect() -> Rect {
    Rect::from_xy(147, 463, 176, 112)
  }

  /// The flight lasts 220 ms; progress is linear and clamps at both ends.
  #[test]
  fn progress_runs_from_zero_to_one_in_220_ms() {
    assert_eq!(FLIGHT_DURATION, Duration::from_millis(220));
    assert_eq!(progress(Duration::ZERO), 0.0);
    assert_eq!(progress(Duration::from_millis(110)), 0.5);
    assert_eq!(progress(FLIGHT_DURATION), 1.0);
    assert_eq!(progress(Duration::from_secs(1)), 1.0);
    assert!(is_finished(FLIGHT_DURATION));
    assert!(!is_finished(Duration::from_millis(219)));
  }

  /// Ease-out `1 - (1 - t)^3`: 0 at the start, 0.875 at half time, 1 at
  /// the end.
  #[test]
  fn ease_out_settles_gently() {
    assert_eq!(ease_out(0.0), 0.0);
    assert!((ease_out(0.5) - 0.875).abs() < 1e-6);
    assert!((ease_out(1.0) - 1.0).abs() < 1e-6);
    // Clamped outside 0..=1.
    assert_eq!(ease_out(-1.0), 0.0);
    assert!((ease_out(2.0) - 1.0).abs() < 1e-6);
  }

  /// A flight into a card starts upright on the window, is 87.5 % of the
  /// way to the card at half time (eased), and lands exactly on the
  /// card's front layer with the rest tilt of 32°.
  #[test]
  fn into_card_starts_on_the_window_and_lands_on_the_card() {
    let start = pose(
      FlightKind::IntoCard,
      &window_rect(),
      Some(&card_rect()),
      &edge_rect(),
      StripSide::Left,
      Duration::ZERO,
    );
    assert_eq!(start.rect, window_rect());
    assert_eq!(start.tilt_deg, 0.0);
    assert_eq!(start.opacity, 1.0);

    // t = 0.5 -> eased 0.875:
    //   x: 600 + (24 - 600) * 0.875 = 96
    //   y: 200 + (555 - 200) * 0.875 = 510.625 -> 511
    //   w: 400 + (176 - 400) * 0.875 = 204
    //   h: 300 + (112 - 300) * 0.875 = 135.5 -> 136
    let middle = pose(
      FlightKind::IntoCard,
      &window_rect(),
      Some(&card_rect()),
      &edge_rect(),
      StripSide::Left,
      Duration::from_millis(110),
    );
    assert_eq!(middle.rect, Rect::from_xy(96, 511, 204, 135));
    assert!((middle.tilt_deg - 28.0).abs() < 1e-4);
    assert_eq!(middle.opacity, 1.0);

    let end = pose(
      FlightKind::IntoCard,
      &window_rect(),
      Some(&card_rect()),
      &edge_rect(),
      StripSide::Left,
      FLIGHT_DURATION,
    );
    assert_eq!(end.rect, card_rect());
    assert!((end.tilt_deg - 32.0).abs() < 1e-4);
    assert_eq!(end.opacity, 1.0);
  }

  /// A flight out of a card reverses the motion: it starts on the card
  /// tilted at 32° and lands upright on the window.
  #[test]
  fn out_of_card_starts_tilted_on_the_card_and_lands_upright_on_the_window(
  ) {
    let start = pose(
      FlightKind::OutOfCard,
      &window_rect(),
      Some(&card_rect()),
      &edge_rect(),
      StripSide::Left,
      Duration::ZERO,
    );
    assert_eq!(start.rect, card_rect());
    assert!((start.tilt_deg - 32.0).abs() < 1e-4);
    assert_eq!(start.opacity, 1.0);

    let middle = pose(
      FlightKind::OutOfCard,
      &window_rect(),
      Some(&card_rect()),
      &edge_rect(),
      StripSide::Left,
      Duration::from_millis(110),
    );
    assert_eq!(middle.rect, Rect::from_xy(528, 244, 372, 277));
    assert!((middle.tilt_deg - 4.0).abs() < 1e-4);

    let end = pose(
      FlightKind::OutOfCard,
      &window_rect(),
      Some(&card_rect()),
      &edge_rect(),
      StripSide::Left,
      FLIGHT_DURATION,
    );
    assert_eq!(end.rect, window_rect());
    assert_eq!(end.tilt_deg, 0.0);
    assert_eq!(end.opacity, 1.0);
  }

  /// Without a card the flight goes to the card-sized rectangle at the
  /// midpoint of the strip's inner edge and fades out (into the card) or
  /// in (out of the card).
  #[test]
  fn flights_without_a_card_fly_to_the_inner_edge_and_fade() {
    let into_start = pose(
      FlightKind::IntoCard,
      &window_rect(),
      None,
      &edge_rect(),
      StripSide::Left,
      Duration::ZERO,
    );
    assert_eq!(into_start.rect, window_rect());
    assert_eq!(into_start.opacity, 1.0);

    let into_end = pose(
      FlightKind::IntoCard,
      &window_rect(),
      None,
      &edge_rect(),
      StripSide::Left,
      FLIGHT_DURATION,
    );
    assert_eq!(into_end.rect, edge_rect());
    assert_eq!(into_end.opacity, 0.0);
    assert!((into_end.tilt_deg - 32.0).abs() < 1e-4);

    let out_start = pose(
      FlightKind::OutOfCard,
      &window_rect(),
      None,
      &edge_rect(),
      StripSide::Left,
      Duration::ZERO,
    );
    assert_eq!(out_start.rect, edge_rect());
    assert_eq!(out_start.opacity, 0.0);

    let out_end = pose(
      FlightKind::OutOfCard,
      &window_rect(),
      None,
      &edge_rect(),
      StripSide::Left,
      FLIGHT_DURATION,
    );
    assert_eq!(out_end.rect, window_rect());
    assert_eq!(out_end.opacity, 1.0);
    assert_eq!(out_end.tilt_deg, 0.0);
  }

  /// A right-docked strip mirrors the tilt sign, so the picture recedes
  /// towards the stage like the cards of that strip.
  #[test]
  fn right_docked_flights_negate_the_tilt() {
    let end = pose(
      FlightKind::IntoCard,
      &window_rect(),
      Some(&card_rect()),
      &edge_rect(),
      StripSide::Right,
      FLIGHT_DURATION,
    );

    assert!((end.tilt_deg + 32.0).abs() < 1e-4);
    assert_eq!(end.rect, card_rect());
  }
}
