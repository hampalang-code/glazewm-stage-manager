use std::time::Instant;

use ambassador::delegatable_trait;
use wm_platform::Rect;

use crate::{models::TilingContainer, traits::WindowGetters};

#[delegatable_trait]
pub trait PositionGetters {
  fn to_rect(&self) -> anyhow::Result<Rect>;
}

/// Whether a tiling container takes part in the layout of its parent's
/// children.
///
/// A window whose minimize is pending does not: it keeps its last rect
/// until the OS minimizes it, and its siblings take its space at once (see
/// `PendingMinimize`). A split container always does.
pub(crate) fn is_laid_out(
  container: &TilingContainer,
  now: Instant,
) -> bool {
  match container {
    TilingContainer::TilingWindow(window) => {
      !window.is_minimize_pending(now)
    }
    TilingContainer::Split(_) => true,
  }
}

/// Implements the `PositionGetters` trait for tiling containers that can
/// be resized. This is used by `SplitContainer` and `TilingWindow`.
///
/// The parent rect is split among the container and its laid-out siblings
/// (see [`is_laid_out`]) by their relative tiling sizes, normalized over
/// the sizes that take part, with the inner gap between each of them.
///
/// Expects that the struct has a wrapping `RefCell` containing a struct
/// with an `id` and a `parent` field.
#[macro_export]
macro_rules! impl_position_getters_as_resizable {
  ($struct_name:ident) => {
    impl PositionGetters for $struct_name {
      fn to_rect(&self) -> anyhow::Result<Rect> {
        let parent = self
          .parent()
          .and_then(|parent| parent.as_direction_container().ok())
          .context("Parent does not have a tiling direction.")?;

        let parent_rect = parent.to_rect()?;

        let (horizontal_gap, vertical_gap) = self.inner_gaps()?;
        let inner_gap = match parent.tiling_direction() {
          TilingDirection::Vertical => vertical_gap,
          TilingDirection::Horizontal => horizontal_gap,
        };

        // This container always takes part in its own rect, so a window
        // whose minimize is pending still has one; its siblings take part
        // unless their own minimize is pending.
        let now = std::time::Instant::now();
        let mut has_pending_sibling = false;
        let laid_out_siblings: Vec<TilingContainer> = self
          .tiling_siblings()
          .filter(|sibling| {
            let is_laid_out = $crate::traits::is_laid_out(sibling, now);
            has_pending_sibling |= !is_laid_out;
            is_laid_out
          })
          .collect();

        // Share of the available space: without a pending sibling the
        // sizes already sum to 1 and are used as they are; otherwise they
        // are normalized over the sizes that take part.
        let size_fraction = if has_pending_sibling {
          let total_size = laid_out_siblings
            .iter()
            .map(|sibling| sibling.tiling_size())
            .sum::<f32>()
            + self.tiling_size();

          self.tiling_size() / total_size
        } else {
          self.tiling_size()
        };

        #[allow(
          clippy::cast_precision_loss,
          clippy::cast_possible_truncation,
          clippy::cast_possible_wrap
        )]
        let (width, height) = match parent.tiling_direction() {
          TilingDirection::Vertical => {
            let available_height = parent_rect.height()
              - inner_gap * laid_out_siblings.len() as i32;

            let height = (size_fraction * available_height as f32) as i32;

            (parent_rect.width(), height)
          }
          TilingDirection::Horizontal => {
            let available_width = parent_rect.width()
              - inner_gap * laid_out_siblings.len() as i32;

            let width =
              (available_width as f32 * size_fraction).round() as i32;

            (width, parent_rect.height())
          }
        };

        // The container follows its previous sibling that takes part in
        // the layout, or the parent's origin.
        let (x, y) = {
          let mut prev_siblings = self
            .prev_siblings()
            .filter_map(|sibling| sibling.as_tiling_container().ok())
            .filter(|sibling| $crate::traits::is_laid_out(sibling, now));

          match prev_siblings.next() {
            None => (parent_rect.x(), parent_rect.y()),
            Some(sibling) => {
              let sibling_rect = sibling.to_rect()?;

              match parent.tiling_direction() {
                TilingDirection::Vertical => (
                  parent_rect.x(),
                  sibling_rect.y() + sibling_rect.height() + inner_gap,
                ),
                TilingDirection::Horizontal => (
                  sibling_rect.x() + sibling_rect.width() + inner_gap,
                  parent_rect.y(),
                ),
              }
            }
          }
        };

        Ok(Rect::from_xy(x, y, width, height))
      }
    }
  };
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use wm_common::{GapsConfig, TilingDirection};
  use wm_platform::{LengthValue, Rect};

  use crate::{
    commands::container::attach_container,
    models::{
      Monitor, RootContainer, SplitContainer, TilingWindow, Workspace,
    },
    traits::{PositionGetters, TilingSizeGetters, WindowGetters},
  };

  /// A displayed workspace with a split of three tiling windows `a`
  /// (size 0.25), `b` (0.5) and `c` (0.25) with 10 px inner gaps, on the
  /// 1680 × 1000 mock working area.
  fn three_windows(
    direction: TilingDirection,
  ) -> (TilingWindow, TilingWindow, TilingWindow) {
    let gaps = GapsConfig {
      inner_gap: LengthValue::from_px(10),
      ..GapsConfig::default()
    };
    let a = TilingWindow::mock().gaps_config(gaps.clone()).call();
    let b = TilingWindow::mock().gaps_config(gaps.clone()).call();
    let c = TilingWindow::mock().gaps_config(gaps).call();

    let split = SplitContainer::mock()
      .tiling_direction(direction)
      .tiling_containers(vec![
        a.clone().into(),
        b.clone().into(),
        c.clone().into(),
      ])
      .call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![split.into()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![workspace]).call();
    let root = RootContainer::new();
    attach_container(&monitor.into(), &root.into(), None).unwrap();

    // Attaching the windows resized them; give them their weights back.
    a.set_tiling_size(0.25);
    b.set_tiling_size(0.5);
    c.set_tiling_size(0.25);

    (a, b, c)
  }

  /// Marks `window`'s minimize as requested at `requested_at`.
  fn request_minimize(window: &TilingWindow, requested_at: Instant) {
    window.update_native_properties(|properties| {
      properties.note_minimize_requested(
        requested_at,
        Rect::from_xy(0, 0, 100, 100),
      );
    });
  }

  /// A horizontal split of three windows lays them out by their weights;
  /// while the middle window's minimize is pending its siblings take its
  /// space at once (half each, with the gap counted only between them),
  /// the pending window still has a rect of its own, and after the timeout
  /// it takes part in the layout again.
  #[test]
  fn pending_minimize_is_excluded_from_a_horizontal_layout() {
    let (a, b, c) = three_windows(TilingDirection::Horizontal);

    // Baseline: 1660 px for the three windows (two 10 px gaps).
    assert_eq!(a.to_rect().unwrap(), Rect::from_xy(0, 0, 415, 1000));
    assert_eq!(b.to_rect().unwrap(), Rect::from_xy(425, 0, 830, 1000));
    assert_eq!(c.to_rect().unwrap(), Rect::from_xy(1265, 0, 415, 1000));

    // `b`'s minimize is pending: `a` and `c` share the 1670 px left by
    // the single gap between them.
    request_minimize(&b, Instant::now());
    assert_eq!(
      a.to_rect().unwrap(),
      Rect::from_xy(0, 0, 835, 1000),
      "the sibling before a pending window takes its space"
    );
    assert_eq!(
      c.to_rect().unwrap(),
      Rect::from_xy(845, 0, 835, 1000),
      "the sibling after a pending window follows the gap only once"
    );
    assert!(
      b.to_rect().is_ok(),
      "a pending window still has a rect of its own"
    );

    // The timeout has passed: `b` is laid out again.
    let expired =
      Instant::now().checked_sub(Duration::from_secs(10)).unwrap();
    request_minimize(&b, expired);
    assert_eq!(a.to_rect().unwrap(), Rect::from_xy(0, 0, 415, 1000));
    assert_eq!(c.to_rect().unwrap(), Rect::from_xy(1265, 0, 415, 1000));
  }

  /// The same in a vertical split: the excluded window's height goes to
  /// its siblings, with one gap between them.
  #[test]
  fn pending_minimize_is_excluded_from_a_vertical_layout() {
    let (a, b, c) = three_windows(TilingDirection::Vertical);

    assert_eq!(b.to_rect().unwrap(), Rect::from_xy(0, 255, 1680, 490));

    request_minimize(&b, Instant::now());
    assert_eq!(a.to_rect().unwrap(), Rect::from_xy(0, 0, 1680, 495));
    assert_eq!(c.to_rect().unwrap(), Rect::from_xy(0, 505, 1680, 495));
  }
}
