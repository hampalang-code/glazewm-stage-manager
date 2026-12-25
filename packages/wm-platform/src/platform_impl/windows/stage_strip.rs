use std::{
  collections::VecDeque,
  sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, PoisonError,
  },
};

use windows::{
  core::w,
  Win32::{
    Foundation::{
      HINSTANCE, HWND, LPARAM, LRESULT, POINT, WAIT_FAILED, WAIT_TIMEOUT,
      WPARAM,
    },
    Graphics::Gdi::{BeginPaint, EndPaint, ScreenToClient, PAINTSTRUCT},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
      Controls::WM_MOUSELEAVE,
      Input::KeyboardAndMouse::{
        TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
      },
      WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetWindowLongPtrW, IsWindow, MsgWaitForMultipleObjectsEx,
        PeekMessageW, RegisterClassW, SetWindowDisplayAffinity,
        SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
        GWLP_USERDATA, HWND_TOPMOST, MA_NOACTIVATE, MSG,
        MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, SET_WINDOW_POS_FLAGS,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE,
        WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
        WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_QUIT, WNDCLASSW,
        WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
      },
    },
  },
};

use crate::StripInput;

/// State shared between the window procedure and [`StripWindow`].
///
/// Kept alive by both the window (via `GWLP_USERDATA`) and the owner, so a
/// window destroyed by the system leaves no dangling pointers, and the
/// owner can still drain buffered input after the window is gone.
struct StripWindowShared {
  /// Buffered input events, drained by the owner via `take_input`.
  input: Mutex<VecDeque<StripInput>>,
}

/// Topmost, non-activating overlay strip window.
///
/// Created, used and destroyed on a single thread (the caller's strip
/// thread). Excluded from screen captures and screen sharing via
/// `WDA_EXCLUDEFROMCAPTURE`.
pub(crate) struct StripWindow {
  hwnd: isize,
  shared: Arc<StripWindowShared>,
}

impl StripWindow {
  /// Creates the overlay window at the given position and size, in
  /// physical pixels.
  ///
  /// The window is created hidden; call `show` to make it visible. It
  /// never takes focus (`WM_MOUSEACTIVATE` returns `MA_NOACTIVATE`), is
  /// excluded from screen captures, and buffers user input for later
  /// draining via `take_input`.
  pub(crate) fn new(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
  ) -> crate::Result<Self> {
    ensure_window_class()?;

    let hinstance = unsafe { GetModuleHandleW(None) }.map_err(|_| {
      crate::Error::Platform(
        "Failed to get module handle for strip window.".to_string(),
      )
    })?;

    let hwnd = unsafe {
      CreateWindowExW(
        WINDOW_EX_STYLE(
          WS_EX_TOOLWINDOW.0
            | WS_EX_TOPMOST.0
            | WS_EX_NOREDIRECTIONBITMAP.0
            | WS_EX_NOACTIVATE.0,
        ),
        w!("GlazeWMStageStrip"),
        w!("GlazeWMStageStrip"),
        WINDOW_STYLE(WS_POPUP.0),
        x,
        y,
        width,
        height,
        None,
        None,
        HINSTANCE(hinstance.0),
        None,
      )
    };

    if hwnd.0 == 0 {
      return Err(crate::Error::Platform(
        "Creation of strip window failed.".to_string(),
      ));
    }

    let shared = Arc::new(StripWindowShared {
      input: Mutex::new(VecDeque::new()),
    });

    // SAFETY: `hwnd` refers to the window created above, and the raw
    // pointer is a strong `Arc<StripWindowShared>` reference that the
    // window procedure releases when handling `WM_NCDESTROY`.
    unsafe {
      SetWindowLongPtrW(
        hwnd,
        GWLP_USERDATA,
        Arc::as_ptr(&shared) as isize,
      );
    }

    // SAFETY: `hwnd` refers to the window created above.
    unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }
      .map_err(|_| {
        crate::Error::Platform(
          "Failed to exclude strip window from screen captures."
            .to_string(),
        )
      })?;

    Ok(Self {
      hwnd: hwnd.0,
      shared,
    })
  }

  /// Moves/resizes the window to the given rect, in physical pixels.
  pub(crate) fn set_window_rect(
    &self,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
  ) -> crate::Result<()> {
    // SAFETY: `hwnd` refers to a window owned by this instance.
    unsafe {
      SetWindowPos(
        HWND(self.hwnd),
        None,
        x,
        y,
        width,
        height,
        SET_WINDOW_POS_FLAGS(SWP_NOACTIVATE.0 | SWP_NOZORDER.0),
      )
    }
    .map_err(|_| {
      crate::Error::Platform(
        "Failed to set strip window rect.".to_string(),
      )
    })
  }

  /// Shows the window without activating it and raises it into the topmost
  /// z-order band.
  pub(crate) fn show(&self) -> crate::Result<()> {
    // SAFETY: `hwnd` refers to a window owned by this instance.
    unsafe {
      ShowWindow(HWND(self.hwnd), SW_SHOWNOACTIVATE);
    }

    // SAFETY: `hwnd` refers to a window owned by this instance.
    unsafe {
      SetWindowPos(
        HWND(self.hwnd),
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SET_WINDOW_POS_FLAGS(
          SWP_NOMOVE.0
            | SWP_NOSIZE.0
            | SWP_NOACTIVATE.0
            | SWP_SHOWWINDOW.0,
        ),
      )
    }
    .map_err(|_| {
      crate::Error::Platform("Failed to show strip window.".to_string())
    })
  }

  /// Hides the window.
  pub(crate) fn hide(&self) {
    // SAFETY: `hwnd` refers to a window owned by this instance.
    unsafe {
      ShowWindow(HWND(self.hwnd), SW_HIDE);
    }
  }

  /// Gets the raw window handle of the strip window.
  #[must_use]
  pub(crate) fn hwnd(&self) -> isize {
    self.hwnd
  }

  /// Dispatches all pending window messages and then waits up to
  /// `timeout_ms` for the next message.
  ///
  /// Returns `false` once `WM_QUIT` was received (the strip thread should
  /// stop), and `true` otherwise.
  // Kept as an instance method for API coherence with the strip window.
  #[allow(clippy::unused_self)]
  pub(crate) fn pump_messages(
    &self,
    timeout_ms: u32,
  ) -> crate::Result<bool> {
    let mut msg = MSG::default();

    if !Self::drain_messages(&mut msg)? {
      return Ok(false);
    }

    // SAFETY: No synchronization objects are passed; this only waits on
    // the thread's message queue.
    let wait = unsafe {
      MsgWaitForMultipleObjectsEx(
        None,
        timeout_ms,
        QS_ALLINPUT,
        MWMO_INPUTAVAILABLE,
      )
    };

    if wait == WAIT_TIMEOUT {
      return Ok(true);
    }

    if wait == WAIT_FAILED {
      return Err(crate::Error::Platform(
        "MsgWaitForMultipleObjectsEx failed.".to_string(),
      ));
    }

    Self::drain_messages(&mut msg)
  }

  /// Removes and returns all buffered input events, in arrival order, with
  /// coordinates in window-local physical pixels.
  #[must_use]
  pub(crate) fn take_input(&self) -> Vec<StripInput> {
    self
      .shared
      .input
      // A poisoned lock only occurs if a panic happened while pushing an
      // event; recovering the queue keeps the window usable.
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .drain(..)
      .collect()
  }

  /// Pumps and dispatches all currently queued messages.
  ///
  /// Returns `false` when `WM_QUIT` was received.
  fn drain_messages(msg: &mut MSG) -> crate::Result<bool> {
    loop {
      // SAFETY: `msg` is a valid message buffer; passing `None` pumps the
      // whole thread queue, so thread messages (like `WM_QUIT`) are also
      // received.
      if !unsafe { PeekMessageW(msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        return Ok(true);
      }

      if msg.message == WM_QUIT {
        return Ok(false);
      }

      // SAFETY: `msg` holds a message retrieved by `PeekMessageW`.
      unsafe {
        let _ = TranslateMessage(msg);
        DispatchMessageW(msg);
      }
    }
  }
}

impl Drop for StripWindow {
  fn drop(&mut self) {
    // SAFETY: `hwnd` refers to a window created by this instance; the
    // handle may already be invalid if the system destroyed it first.
    unsafe {
      if IsWindow(HWND(self.hwnd)).as_bool() {
        let _ = DestroyWindow(HWND(self.hwnd));
      }
    }
  }
}

/// Registers the strip window class exactly once per process.
fn ensure_window_class() -> crate::Result<()> {
  static REGISTERED: AtomicBool = AtomicBool::new(false);

  if REGISTERED.load(Ordering::Acquire) {
    return Ok(());
  }

  let hinstance = unsafe { GetModuleHandleW(None) }.map_err(|_| {
    crate::Error::Platform(
      "Failed to get module handle for strip window class.".to_string(),
    )
  })?;

  let wnd_class = WNDCLASSW {
    lpfnWndProc: Some(strip_window_proc),
    hInstance: hinstance.into(),
    lpszClassName: w!("GlazeWMStageStrip"),
    ..Default::default()
  };

  // SAFETY: `wnd_class` outlives the call and holds a static class name.
  let atom = unsafe { RegisterClassW(&raw const wnd_class) };

  if atom == 0 {
    return Err(crate::Error::Platform(
      "Registration of strip window class failed.".to_string(),
    ));
  }

  REGISTERED.store(true, Ordering::Release);
  Ok(())
}

/// Window procedure for strip windows.
///
/// Buffers input events for the owner and never activates the window.
/// Never panics: no GPU/COM objects are touched here and the input lock is
/// poison-tolerant.
unsafe extern "system" fn strip_window_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  // SAFETY: The userdata was set to a strong `Arc<StripWindowShared>`
  // reference at window creation; `Arc::from_raw` + `drop` below restores
  // the reference count. `WM_NCDESTROY` nulls the userdata first when the
  // window dies so the pointer is never read again afterwards.
  let shared = unsafe {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);

    if ptr == 0 {
      return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    Arc::from_raw(ptr as *const StripWindowShared)
  };

  match msg {
    // The strip window must never steal focus from the focused window.
    WM_MOUSEACTIVATE => {
      #[allow(clippy::cast_possible_wrap)]
      // `MA_NOACTIVATE` is a small positive constant.
      LRESULT(MA_NOACTIVATE as isize)
    }

    // Ignore close requests; the strip window is owned by its owner.
    WM_CLOSE => LRESULT(0),

    WM_PAINT => {
      // Validate the paint region; drawing happens through the GPU canvas.
      let mut paint = PAINTSTRUCT::default();
      // SAFETY: `hwnd` is the window being painted, and `paint` outlives
      // the `BeginPaint`/`EndPaint` pair.
      let hdc = unsafe { BeginPaint(hwnd, &raw mut paint) };
      // SAFETY: `paint` is the `PAINTSTRUCT` filled in by `BeginPaint`.
      unsafe {
        let _ = EndPaint(hwnd, &raw const paint);
      }
      let _ = hdc;
      LRESULT(0)
    }

    WM_MOUSEMOVE => {
      push_input(
        &shared,
        StripInput::CursorMove {
          x: lparam_x(lparam),
          y: lparam_y(lparam),
        },
      );

      // Request a `WM_MOUSELEAVE` delivery; re-arming is a no-op while a
      // tracking request is already pending.
      let mut track = TRACKMOUSEEVENT {
        #[allow(clippy::cast_possible_truncation)] // The struct size fits easily in `u32`.
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
      };

      // SAFETY: `track` is a valid tracking request for `hwnd`.
      unsafe {
        let _ = TrackMouseEvent(std::ptr::from_mut(&mut track));
      }
      LRESULT(0)
    }

    WM_MOUSELEAVE => {
      push_input(&shared, StripInput::CursorLeave);
      LRESULT(0)
    }

    WM_LBUTTONDOWN => {
      push_input(
        &shared,
        StripInput::LeftButtonDown {
          x: lparam_x(lparam),
          y: lparam_y(lparam),
        },
      );
      LRESULT(0)
    }

    WM_LBUTTONUP => {
      push_input(
        &shared,
        StripInput::LeftButtonUp {
          x: lparam_x(lparam),
          y: lparam_y(lparam),
        },
      );
      LRESULT(0)
    }

    WM_MOUSEWHEEL => {
      // `WM_MOUSEWHEEL` reports screen coordinates in `lparam`.
      let mut point = POINT {
        x: lparam_x(lparam),
        y: lparam_y(lparam),
      };

      // SAFETY: `point` is a valid output point for the conversion.
      unsafe {
        ScreenToClient(hwnd, &raw mut point);
      }

      push_input(
        &shared,
        StripInput::Wheel {
          delta: wparam_wheel_delta(wparam),
          x: point.x,
          y: point.y,
        },
      );
      LRESULT(0)
    }

    WM_NCDESTROY => {
      // Release the strong reference held by the window and clear the
      // userdata so the pointer is never read again.
      // SAFETY: `hwnd` is the window being destroyed, and the userdata
      // holds the `Arc` reference restored above.
      unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
      }
      drop(shared);
      LRESULT(0)
    }

    _ => DefWindowProcW(hwnd, msg, wparam, lparam),
  }
}

/// Buffers a single input event, tolerating a poisoned lock.
fn push_input(shared: &StripWindowShared, input: StripInput) {
  shared
    .input
    .lock()
    .unwrap_or_else(PoisonError::into_inner)
    .push_back(input);
}

/// Gets the signed X coordinate stored in the low word of `lparam`.
#[must_use]
#[allow(
  clippy::cast_sign_loss,
  clippy::cast_possible_truncation // Window message coordinates are bit-packed words.
)]
fn lparam_x(lparam: LPARAM) -> i32 {
  i32::from((lparam.0 as u16).cast_signed())
}

/// Gets the signed Y coordinate stored in the high word of `lparam`.
#[must_use]
#[allow(
  clippy::cast_sign_loss,
  clippy::cast_possible_truncation // Window message coordinates are bit-packed words.
)]
fn lparam_y(lparam: LPARAM) -> i32 {
  i32::from(((lparam.0 >> 16) as u16).cast_signed())
}

/// Gets the wheel delta stored in the high word of `wparam`.
///
/// A single wheel notch is 120 (e.g. -120 when scrolling down).
#[must_use]
#[allow(
  clippy::cast_sign_loss,
  clippy::cast_possible_truncation // Window message coordinates are bit-packed words.
)]
fn wparam_wheel_delta(wparam: WPARAM) -> i32 {
  i32::from(((wparam.0 >> 16) as u16).cast_signed())
}

#[cfg(test)]
mod tests {
  use windows::Win32::Foundation::{LPARAM, WPARAM};

  use super::{lparam_x, lparam_y, wparam_wheel_delta};

  #[test]
  fn unpacks_signed_coordinates() {
    // -1 in the low word, 7 in the high word.
    let lparam = LPARAM(0xFFFF | (7 << 16));
    assert_eq!(lparam_x(lparam), -1);
    assert_eq!(lparam_y(lparam), 7);
  }

  #[test]
  #[allow(clippy::cast_sign_loss)] // Bit patterns of signed message
                                   // values.
  fn unpacks_wheel_delta() {
    // One notch down.
    let wparam = WPARAM(((-120i16) as u16 as usize) << 16);
    assert_eq!(wparam_wheel_delta(wparam), -120);

    // One notch up.
    let wparam = WPARAM((120i16 as u16 as usize) << 16);
    assert_eq!(wparam_wheel_delta(wparam), 120);
  }
}
