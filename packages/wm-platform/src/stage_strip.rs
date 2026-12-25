//! Overlay strip window for the Stage Manager side strip.
//!
//! Public facades over the Windows-only `platform_impl` implementation.
use crate::platform_impl;

/// Input events delivered to a [`StripWindow`], in window-local physical
/// pixels.
///
/// Events are buffered by the window and drained by the caller via
/// `StripWindow::take_input`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripInput {
  /// The cursor moved within the window.
  CursorMove {
    /// X coordinate, in physical pixels from the window's left edge.
    x: i32,
    /// Y coordinate, in physical pixels from the window's top edge.
    y: i32,
  },
  /// The cursor left the window.
  CursorLeave,
  /// The left mouse button was pressed.
  LeftButtonDown {
    /// X coordinate, in physical pixels from the window's left edge.
    x: i32,
    /// Y coordinate, in physical pixels from the window's top edge.
    y: i32,
  },
  /// The left mouse button was released.
  LeftButtonUp {
    /// X coordinate, in physical pixels from the window's left edge.
    x: i32,
    /// Y coordinate, in physical pixels from the window's top edge.
    y: i32,
  },
  /// The mouse wheel was scrolled.
  Wheel {
    /// Wheel delta, a multiple of 120 (positive scrolls up).
    delta: i32,
    /// X coordinate, in physical pixels from the window's left edge.
    x: i32,
    /// Y coordinate, in physical pixels from the window's top edge.
    y: i32,
  },
}

/// Initializes COM (multithreaded apartment) on the current thread.
///
/// Call this once at the start of the strip thread, before creating a
/// [`StripWindow`] or [`StageCanvas`](crate::StageCanvas). Unlike the
/// main-thread event loop COM initialization (apartment-threaded), an MTA
/// never requires message pumping, so blocking waits
/// (`StripWindow::pump_messages`) and Windows Graphics Capture's
/// free-threaded frame pools work without an STA pump.
///
/// Fails if the thread is already initialized with the conflicting
/// apartment model.
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct StripComInit {
  /// Inner platform-specific COM initialization.
  _inner: platform_impl::ComMta,
}

impl StripComInit {
  /// Initializes COM (MTA) on the current thread.
  pub fn new() -> crate::Result<Self> {
    Ok(Self {
      _inner: platform_impl::ComMta::new()?,
    })
  }
}

/// Topmost, non-activating overlay strip window for the Stage Manager side
/// strip.
///
/// The window is created hidden with `WS_POPUP` +
/// `WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP |
/// WS_EX_NOACTIVATE`, shown with `SW_SHOWNOACTIVATE`, never becomes
/// foreground (`WM_MOUSEACTIVATE` returns `MA_NOACTIVATE`), and is
/// excluded from screenshots, screen sharing, and its own captures via
/// `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`.
///
/// This type is `!Send`: create, use, and drop it on a single thread (the
/// strip thread), which must have COM initialized via [`StripComInit`].
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct StripWindow {
  /// Inner platform-specific strip window.
  inner: platform_impl::StripWindow,
  /// Marker to ensure not `Send`.
  _marker: std::marker::PhantomData<*const ()>,
}

impl StripWindow {
  /// Creates the overlay window at the given position and size, in
  /// physical pixels.
  ///
  /// The window starts hidden; call [`StripWindow::show`] to make it
  /// visible.
  pub fn new(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
  ) -> crate::Result<Self> {
    Ok(Self {
      inner: platform_impl::StripWindow::new(x, y, width, height)?,
      _marker: std::marker::PhantomData,
    })
  }

  /// Moves/resizes the window to the given rect, in physical pixels,
  /// without activating it.
  pub fn set_window_rect(
    &self,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
  ) -> crate::Result<()> {
    self.inner.set_window_rect(x, y, width, height)
  }

  /// Shows the window without activating it and raises it into the topmost
  /// z-order band.
  pub fn show(&self) -> crate::Result<()> {
    self.inner.show()
  }

  /// Hides the window.
  pub fn hide(&self) {
    self.inner.hide();
  }

  /// Gets the raw window handle (`HWND`) of the strip window.
  #[must_use]
  pub fn hwnd(&self) -> isize {
    self.inner.hwnd()
  }

  /// Pumps messages for the caller's frame loop.
  ///
  /// Dispatches all pending window messages and then waits up to
  /// `timeout_ms` for the next message.
  ///
  /// Returns `false` once `WM_QUIT` was received (e.g. after
  /// `PostQuitMessage`/`PostThreadMessageW(WM_QUIT)` on this thread),
  /// signaling that the strip thread should stop; `true` otherwise.
  pub fn pump_messages(&self, timeout_ms: u32) -> crate::Result<bool> {
    self.inner.pump_messages(timeout_ms)
  }

  /// Removes and returns all buffered input events, in arrival order.
  ///
  /// Coordinates are in window-local physical pixels.
  #[must_use]
  pub fn take_input(&self) -> Vec<StripInput> {
    self.inner.take_input()
  }
}
