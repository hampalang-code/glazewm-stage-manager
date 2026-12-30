//! Overlay strip window for the Stage Manager side strip.
//!
//! Public facades over the Windows-only `platform_impl` implementation.
use crate::{
  models::{Point, Rect},
  platform_impl,
};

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
  /// The right mouse button was released (the moment a context menu
  /// opens).
  RightButtonUp {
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
  /// Marks the guard as not `Send`: `CoUninitialize` must run on the
  /// thread that called `CoInitializeEx`.
  _inner: platform_impl::ComMta,
  /// Marker to ensure not `Send`.
  _marker: std::marker::PhantomData<*const ()>,
}

impl StripComInit {
  /// Initializes COM (MTA) on the current thread.
  pub fn new() -> crate::Result<Self> {
    Ok(Self {
      _inner: platform_impl::ComMta::new()?,
      _marker: std::marker::PhantomData,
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

  /// Replaces the window's input region with the union of the given
  /// rectangles, in window-local physical pixels.
  ///
  /// On Windows the region (`SetWindowRgn`) clips drawing and input
  /// together: points outside it are neither drawn nor hit-tested, and
  /// clicks there reach the window underneath (e.g. the desktop). An
  /// empty slice sets an empty region that draws and receives nothing;
  /// call [`StripWindow::clear_input_region`] to restore the full window
  /// rectangle.
  pub fn set_input_region(&self, rects: &[Rect]) -> crate::Result<()> {
    self.inner.set_input_region(rects)
  }

  /// Removes the window's input region, so the whole window rectangle
  /// receives input and clips nothing again.
  pub fn clear_input_region(&self) -> crate::Result<()> {
    self.inner.clear_input_region()
  }

  /// Gets the raw window handle (`HWND`) of the strip window.
  #[must_use]
  pub fn hwnd(&self) -> isize {
    self.inner.hwnd()
  }

  /// Pumps messages for the caller's frame loop.
  ///
  /// Dispatches all pending thread messages and then waits up to
  /// `timeout_ms` for the next message.
  ///
  /// Returns `false` once `WM_QUIT` was received (e.g. after
  /// `PostQuitMessage`/`PostThreadMessageW(WM_QUIT)` on this thread),
  /// signaling that the strip thread should stop; `true` otherwise.
  pub fn pump_messages(timeout_ms: u32) -> crate::Result<bool> {
    platform_impl::StripWindow::pump_messages(timeout_ms)
  }

  /// Removes and returns all buffered input events, in arrival order.
  ///
  /// Coordinates are in window-local physical pixels.
  #[must_use]
  pub fn take_input(&self) -> Vec<StripInput> {
    self.inner.take_input()
  }

  /// Creates a `Send + Sync` handle that wakes the window's message loop.
  ///
  /// The handle is safe to call from any thread (e.g. a capture callback)
  /// and is a no-op once the window has been destroyed.
  #[must_use]
  pub fn waker(&self) -> StripWaker {
    StripWaker { hwnd: self.hwnd() }
  }

  /// Shows a native popup menu with the given items at the window-local
  /// point (`x`, `y`), and returns the index of the item the user chose,
  /// or `None` when the menu was dismissed.
  ///
  /// Disabled items (where `enabled` is `false`) are grayed. The menu is
  /// left-aligned at the point and opens on either mouse button.
  ///
  /// **Blocks the calling thread** in the menu's own modal loop until the
  /// user picks an item or dismisses the menu (Escape or a click outside):
  /// no frames are rendered and no other input is processed meanwhile.
  ///
  /// The menu is owned by a hidden, activatable window of the strip thread
  /// (the strip window itself never activates), which is made the
  /// foreground window while the menu is open so the menu receives its
  /// keyboard input, and hands the foreground back to the window that had
  /// it before. The choice is reported through the return value rather
  /// than a window message.
  ///
  /// # Errors
  ///
  /// Returns an error when the menu cannot be created or shown.
  pub fn show_context_menu(
    &self,
    items: &[&str],
    enabled: &[bool],
    x: i32,
    y: i32,
  ) -> crate::Result<Option<usize>> {
    self.inner.show_context_menu(items, enabled, x, y)
  }
}

/// Gets the current cursor position in physical screen pixels.
///
/// Used to follow the cursor while a card is dragged: the strip window
/// never activates and would not receive mouse input once the cursor
/// leaves it.
///
/// # Errors
///
/// Returns an error when the position cannot be queried (e.g. on a
/// secure desktop such as an elevated UAC prompt).
///
/// # Platform-specific
///
/// This function is only available on Windows.
pub fn cursor_position() -> crate::Result<Point> {
  platform_impl::cursor_position()
}

/// Whether the left mouse button is currently down.
///
/// Polled by the strip runtime to detect the end of a drag, which can
/// happen anywhere on the screen.
///
/// # Platform-specific
///
/// This function is only available on Windows.
#[must_use]
pub fn is_left_button_down() -> bool {
  platform_impl::is_left_button_down()
}

/// A `Send + Sync` handle that wakes a [`StripWindow`]'s message loop.
///
/// Waking posts a no-op message so a thread blocked in
/// `StripWindow::pump_messages` returns promptly and can process work
/// queued by another thread (a new snapshot, a captured frame, a wheel
/// delta or shutdown).
#[derive(Clone, Copy, Debug)]
pub struct StripWaker {
  /// Raw window handle of the strip window.
  hwnd: isize,
}

impl StripWaker {
  /// Wakes the strip window's message loop.
  ///
  /// # Errors
  ///
  /// Returns an error when the window has already been destroyed.
  pub fn wake(&self) -> crate::Result<()> {
    platform_impl::wake_strip_window(self.hwnd)
  }
}

/// Waits until the next Desktop Window Manager composition refresh.
///
/// Thin wrapper over `DwmFlush` for the runtime's frame pacing while
/// animating; blocks the calling thread until the next vblank-aligned
/// DWM update.
///
/// Must NOT be called on the WM's main event-loop thread (it would
/// stall message pumping there); call it on the strip thread.
///
/// # Platform-specific
///
/// This function is only available on Windows.
pub fn wait_for_vsync() -> crate::Result<()> {
  platform_impl::wait_for_vsync()
}

/// An `HICON` handle with ownership tracked.
///
/// Icons obtained from the shell are owned by the `OwnedIcon` and the
/// underlying icon is destroyed on drop; icons obtained from a window or
/// its window class are borrowed by the handle and are NOT destroyed on
/// drop (the owning window/class keeps them alive). Create the
/// `PictureBitmap` from the icon promptly: a borrowed handle may be
/// destroyed by the owning application at any time.
///
/// `Send`/`Sync`: `HICON` is a process-wide handle usable from any
/// thread.
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct OwnedIcon {
  /// Inner platform-specific icon handle.
  pub(crate) inner: platform_impl::OwnedIcon,
}

/// Gets an `HICON` for a top-level window, for placeholder rendering
/// (icon + title cards).
///
/// Resolution order: the window's big icon (`WM_GETICON` + `ICON_BIG`),
/// its small icon (`ICON_SMALL2`), the class icon
/// (`GetClassLongPtrW(GCLP_HICON)`), then the owning process's
/// executable icon (`SHGetFileInfoW`). Window/class icons are borrowed;
/// shell-derived icons are owned and destroyed on drop, so repeated
/// calls for the same window never leak handles.
///
/// `WM_GETICON` is sent with a hung-window timeout, so a blocked target
/// window can never stall the strip thread.
///
/// # Errors
///
/// Returns an error when the window has no icon and its executable icon
/// cannot be resolved.
///
/// # Platform-specific
///
/// This function is only available on Windows.
pub fn window_icon(hwnd: isize) -> crate::Result<OwnedIcon> {
  Ok(OwnedIcon {
    inner: platform_impl::window_icon(hwnd)?,
  })
}
