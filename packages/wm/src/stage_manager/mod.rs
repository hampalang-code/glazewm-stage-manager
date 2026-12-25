// LINT: `dead_code` must be deleted entirely once the strip presenter
// and event loop (later units) consume this API. Until then, items
// without a production consumer (e.g. `StageIntent`, `reserved_width`)
// are pinned by tests and would otherwise be flagged as dead code.
#![allow(dead_code)]

pub mod intent;
pub mod layout;
pub mod presenter;
pub mod snapshot;
pub mod spring;

use snapshot::ActivationHistory;
use uuid::Uuid;
use wm_common::{StageManagerConfig, StripSide};

/// Width reserved by the stage manager strip on a monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StripReservation {
  /// Side of the monitor that the strip is docked to.
  pub side: StripSide,

  /// Reserved width in physical pixels.
  pub width: i32,
}

/// State of the stage manager.
#[derive(Debug, Default)]
pub struct StageManager {
  activation_history: ActivationHistory,
}

impl StageManager {
  /// Creates the stage manager state with an empty activation history.
  pub fn new() -> Self {
    Self::default()
  }

  /// Records a workspace activation, making it the most recently
  /// activated workspace.
  pub fn record_activation(&mut self, workspace_id: Uuid) {
    self.activation_history.record(workspace_id);
  }

  /// Activation history of workspaces, used when building snapshots.
  pub fn activation_history(&self) -> &ActivationHistory {
    &self.activation_history
  }
}

/// Visual constants of the stage manager strip, all in logical pixels and
/// degrees (scaled by the monitor's scale factor at usage sites).
mod visuals {
  /// Size of a pile card (the front layer of a pile).
  pub const CARD_WIDTH: u32 = 176;
  pub const CARD_HEIGHT: u32 = 112;

  /// 3D tilt of a pile around its vertical axis, in degrees.
  pub const TILT_DEG: f32 = 22.0;

  /// Distance of the camera in the perspective projection.
  pub const PERSPECTIVE_DISTANCE: f32 = 340.0;

  /// Corner radius of a pile card.
  pub const CORNER_RADIUS: f32 = 8.0;

  /// Offset of each extra stacked layer, moving inward (i.e. towards the
  /// screen center) per extra layer.
  pub const STACK_INWARD_PX: f32 = 9.0;

  /// Vertical offset of each extra stacked layer, per extra layer.
  pub const STACK_UP_PX: f32 = 8.0;

  /// Size reduction of each extra stacked layer, per extra layer (e.g.
  /// the second layer is 7% smaller than the front card).
  pub const STACK_SHRINK: f32 = 0.07;

  /// Gap between the bounding boxes of adjacent piles in the strip.
  pub const PILE_PITCH: f32 = 36.0;

  /// Margin between the screen edge and the piles, and between the piles
  /// and tiled windows.
  pub const EDGE_MARGIN: f32 = 24.0;

  /// Tilt of a pile while hovered, in degrees.
  pub const HOVER_TILT_DEG: f32 = 7.0;

  /// Scale of a pile while hovered.
  pub const HOVER_SCALE: f32 = 1.06;

  /// Additional margin kept between the enlarged (hovered) pile and
  /// tiled windows.
  pub const INNER_MARGIN: f32 = 24.0;

  /// Height of the label shown below a pile.
  pub const LABEL_HEIGHT: f32 = 24.0;
}

/// Width reserved by the stage manager strip on a monitor, in physical
/// pixels.
///
/// The reserved width consists of the edge margin, the on-screen width of
/// a pile in its hover state, and an inner margin so that the enlarged
/// pile never touches tiled windows.
///
/// Returns 0 when the stage manager is disabled.
///
/// Worked example for the default config at scale factor 1.0:
///
/// 1. Hovered card width: 176 px * 1.06 = 186.56 px.
/// 2. The card is tilted by 7° around its vertical axis and
///    perspective-projected with camera distance 340: with half width
///    93.28 px, the near half edge is magnified by 340 / (340 - 93.28 *
///    sin 7°) = 340 / 328.632 = 1.034585 and the far half edge is minified
///    by 340 / (340 + 11.368) = 340 / 351.368 = 0.96765.
/// 3. Projected on-screen width: 93.28 * (1.034585 + 0.96765) = 186.77 px.
/// 4. Reserved width: 24 (edge margin) + 186.77 + 24 (inner margin) =
///    234.77, rounded to the nearest pixel = 235 px.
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

  let card_width = config.card_width as f32 * scale_factor;
  let perspective_distance = visuals::PERSPECTIVE_DISTANCE * scale_factor;

  let hovered_width = card_width * visuals::HOVER_SCALE;
  let half_width = hovered_width / 2.0;

  let tilt = visuals::HOVER_TILT_DEG.to_radians();
  let near_offset = half_width * tilt.sin();

  let near_factor =
    perspective_distance / (perspective_distance - near_offset);
  let far_factor =
    perspective_distance / (perspective_distance + near_offset);

  let projected_width = half_width * (near_factor + far_factor);

  let reserved = visuals::EDGE_MARGIN * scale_factor
    + projected_width
    + visuals::INNER_MARGIN * scale_factor;

  reserved.round() as i32
}

#[cfg(test)]
mod tests {
  use wm_common::StageManagerConfig;

  use crate::stage_manager::reserved_width;

  /// Creates an enabled stage manager config with default visuals.
  fn enabled_config() -> StageManagerConfig {
    StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    }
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
  /// width doubles at scale factor 2.0: 2 * 234.77 = 469.54 → 470 px.
  #[test]
  fn reserved_width_scales_with_scale_factor() {
    assert_eq!(reserved_width(&enabled_config(), 2.0), 470);
  }
}
