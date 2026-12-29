use std::time::{Duration, Instant};

use wm_platform::{NativeWindow, Rect};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindowWindowsExt, RectDelta};

/// Time after which a minimize the WM requested, and that the OS never
/// completed, is forgotten: the window is laid out again instead of being
/// excluded from the tiling layout forever (see [`PendingMinimize`]).
pub const PENDING_MINIMIZE_TIMEOUT: Duration = Duration::from_secs(2);

/// A minimize the WM requested from the OS that the OS has not completed
/// yet: the window is still natively visible and its `Minimized` event has
/// not arrived.
///
/// While a minimize is pending the window takes no part in the tiling
/// layout: its siblings take its space at once, it is never repositioned
/// and keeps `frame_rect` until the OS minimizes it, so that a stage
/// switch never shows an intermediate layout in which the outgoing and
/// incoming windows share the screen. A request the OS did not complete
/// within [`PENDING_MINIMIZE_TIMEOUT`] is no longer pending
/// ([`PendingMinimize::is_pending_at`]): a hung window is laid out again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingMinimize {
  /// When the WM requested the minimize.
  pub requested_at: Instant,

  /// Outer frame rect the window had at that moment; the flight into its
  /// card starts from it once the OS minimized the window.
  pub frame_rect: Rect,
}

impl PendingMinimize {
  /// Whether the minimize is still pending at `now`: true until
  /// [`PENDING_MINIMIZE_TIMEOUT`] after it was requested.
  #[must_use]
  pub fn is_pending_at(&self, now: Instant) -> bool {
    now.saturating_duration_since(self.requested_at)
      < PENDING_MINIMIZE_TIMEOUT
  }
}

#[derive(Debug, Clone)]
pub struct NativeWindowProperties {
  pub title: String,
  #[cfg(target_os = "windows")]
  pub class_name: String,
  pub process_name: String,
  pub frame: Rect,
  pub is_minimized: bool,
  pub is_maximized: bool,
  pub is_resizable: bool,
  #[cfg(target_os = "windows")]
  pub shadow_borders: RectDelta,
  /// The minimize the WM requested and the OS has not completed yet, if
  /// any. Set together with `is_minimized` by
  /// [`NativeWindowProperties::note_minimize_requested`].
  pub pending_minimize: Option<PendingMinimize>,
}

impl NativeWindowProperties {
  /// Records a minimize the WM just requested from the OS: the cached
  /// `is_minimized` flag is set at once (the OS minimize is asynchronous
  /// and the window's `Minimized` event only arrives later) and the window
  /// keeps `frame_rect` until then ([`PendingMinimize`]).
  pub fn note_minimize_requested(
    &mut self,
    requested_at: Instant,
    frame_rect: Rect,
  ) {
    self.is_minimized = true;
    self.pending_minimize = Some(PendingMinimize {
      requested_at,
      frame_rect,
    });
  }

  /// Refreshes the cached minimize flag: from the OS when its `Minimized`
  /// or `MinimizeEnded` event arrived, or to `false` when the window is
  /// about to be visible again. A pending minimize request is dropped.
  pub fn set_minimized(&mut self, is_minimized: bool) {
    self.is_minimized = is_minimized;
    self.pending_minimize = None;
  }
}

impl TryFrom<&NativeWindow> for NativeWindowProperties {
  type Error = anyhow::Error;

  fn try_from(native_window: &NativeWindow) -> Result<Self, Self::Error> {
    Ok(Self {
      title: native_window.title()?,
      #[cfg(target_os = "windows")]
      class_name: native_window.class_name()?,
      process_name: native_window.process_name()?,
      frame: native_window.frame()?,
      is_minimized: native_window.is_minimized()?,
      is_maximized: native_window.is_maximized()?,
      is_resizable: native_window.is_resizable()?,
      #[cfg(target_os = "windows")]
      shadow_borders: native_window.shadow_borders()?,
      pending_minimize: None,
    })
  }
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use wm_platform::Rect;

  use super::{PendingMinimize, PENDING_MINIMIZE_TIMEOUT};

  /// A requested minimize is pending until `PENDING_MINIMIZE_TIMEOUT`
  /// after the request, and no longer afterwards.
  #[test]
  fn pending_minimize_expires_after_the_timeout() {
    let now = Instant::now();
    let pending = PendingMinimize {
      requested_at: now,
      frame_rect: Rect::from_xy(0, 0, 10, 10),
    };

    assert!(pending.is_pending_at(now));
    assert!(pending.is_pending_at(
      (now + PENDING_MINIMIZE_TIMEOUT)
        .checked_sub(Duration::from_millis(1))
        .unwrap()
    ));
    assert!(!pending.is_pending_at(now + PENDING_MINIMIZE_TIMEOUT));
    assert!(!pending.is_pending_at(now + Duration::from_secs(10)));
  }
}
