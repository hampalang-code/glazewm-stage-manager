use std::{
  collections::VecDeque,
  mem::ManuallyDrop,
  sync::{Arc, Mutex, Once, PoisonError},
};

use windows::{
  core::{w, PCWSTR},
  Win32::{
    Foundation::{
      CloseHandle, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT,
      WAIT_FAILED, WAIT_TIMEOUT, WPARAM,
    },
    Graphics::Gdi::{BeginPaint, EndPaint, ScreenToClient, PAINTSTRUCT},
    Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
    System::{
      LibraryLoader::GetModuleHandleW,
      Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
      },
    },
    UI::{
      Controls::WM_MOUSELEAVE,
      Input::{
        GetRawInputData,
        KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT},
        RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
        RAWINPUTHEADER, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT,
        RIM_TYPEMOUSE,
      },
      Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON},
      WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow,
        DispatchMessageW, GetClassLongPtrW, GetClientRect, GetCursorPos,
        GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow,
        MsgWaitForMultipleObjectsEx, PeekMessageW, RegisterClassW,
        SendMessageTimeoutW, SetWindowDisplayAffinity, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, TranslateMessage, GCLP_HICON,
        GWLP_USERDATA, HICON, HWND_TOPMOST, ICON_BIG, ICON_SMALL2,
        MA_NOACTIVATE, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
        RI_MOUSE_WHEEL, SEND_MESSAGE_TIMEOUT_FLAGS, SET_WINDOW_POS_FLAGS,
        SMTO_ABORTIFHUNG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE,
        WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
        WM_GETICON, WM_INPUT, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY, WM_PAINT, WM_QUIT,
        WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
      },
    },
  },
};

use crate::StripInput;

/// State shared between the window procedure and [`StripWindow`].
///
/// The window's `GWLP_USERDATA` holds one strong `Arc` reference (released
/// when the window is destroyed), and the owner holds another, so both
/// sides can access the state independently while either is alive.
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
  ///
  /// Mouse wheel input is delivered via raw input
  /// (`RegisterRawInputDevices` with `RIDEV_INPUTSINK` targeting this
  /// window), which works regardless of the system wheel-routing setting.
  /// NOTE: raw input registration is a per-process singleton per device
  /// usage; registering the strip supersedes the event loop's own mouse
  /// registration (`MouseListener`) until the strip is dropped (which
  /// removes it; `MouseListener` must re-register afterwards).
  pub(crate) fn new(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
  ) -> crate::Result<Self> {
    ensure_window_class()?;

    // SAFETY: Getting the module handle of the current executable always
    // succeeds for a running process.
    let hinstance = unsafe { GetModuleHandleW(None) }.map_err(|_| {
      crate::Error::Platform(
        "Failed to get module handle for strip window.".to_string(),
      )
    })?;

    // SAFETY: A registered window class with a valid instance handle; all
    // parameters are valid for a `WS_POPUP` window.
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

    // The window procedure owns one strong reference, released when the
    // window is destroyed (`WM_NCDESTROY`).
    let window_reference = Arc::clone(&shared);

    // SAFETY: `hwnd` refers to the window created above; the raw pointer
    // is a strong `Arc<StripWindowShared>` reference (moved into the
    // userdata) that the window procedure releases when handling
    // `WM_NCDESTROY`.
    unsafe {
      SetWindowLongPtrW(
        hwnd,
        GWLP_USERDATA,
        Arc::into_raw(window_reference) as isize,
      );
    }

    let window = Self {
      hwnd: hwnd.0,
      shared,
    };

    // Excluding the strip from captures is best-effort: failure leaves the
    // strip fully functional (it would merely appear in screenshots).
    // SAFETY: `hwnd` refers to the window created above.
    if let Err(err) =
      unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }
    {
      tracing::warn!(
        "Failed to exclude strip window from screen captures: {err}"
      );
    }

    // Route mouse wheel input to the strip window via raw input.
    register_raw_input(hwnd.0, true)?;

    Ok(window)
  }

  /// Moves/resizes the window to the given rect, in physical pixels.
  pub(crate) fn set_window_rect(
    &self,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
  ) -> crate::Result<()> {
    // SAFETY: `hwnd` refers to a window owned by this instance; the
    // parameters describe a valid window position.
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
    // SAFETY: `hwnd` refers to a window owned by this instance and the
    // show command is valid for any window.
    unsafe {
      ShowWindow(HWND(self.hwnd), SW_SHOWNOACTIVATE);
    }

    // SAFETY: `hwnd` refers to a window owned by this instance; a
    // z-order-only reposition with all position/size flags suppressed.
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
    // SAFETY: `hwnd` refers to a window owned by this instance and the
    // hide command is valid for any window.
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
    // Remove the raw input registration before the target window dies so
    // the system is not left delivering `WM_INPUT` to an invalid handle.
    if let Err(err) = register_raw_input(self.hwnd, false) {
      tracing::warn!("Failed to unregister strip raw input: {err}");
    }

    // SAFETY: `hwnd` refers to a window created by this instance; the
    // handle may already be invalid if the system destroyed it first
    // (`IsWindow` guards the call).
    unsafe {
      if IsWindow(HWND(self.hwnd)).as_bool() {
        let _ = DestroyWindow(HWND(self.hwnd));
      }
    }
  }
}

/// Registers or removes the raw mouse input registration.
///
/// With `enabled`, raw mouse input is delivered as `WM_INPUT` to
/// `target_hwnd` even when it is not the foreground window
/// (`RIDEV_INPUTSINK`), which works regardless of the system
/// "scroll inactive windows" wheel-routing setting.
///
/// NOTE: registration is a per-process singleton per device usage; this
/// replaces any previous mouse registration (e.g. the event loop's own).
fn register_raw_input(
  target_hwnd: isize,
  enabled: bool,
) -> crate::Result<()> {
  let rid = RAWINPUTDEVICE {
    usUsagePage: 0x01, // `HID_USAGE_PAGE_GENERIC`.
    usUsage: 0x02,     // `HID_USAGE_GENERIC_MOUSE`.
    dwFlags: if enabled {
      RIDEV_INPUTSINK
    } else {
      RIDEV_REMOVE
    },
    hwndTarget: if enabled {
      HWND(target_hwnd)
    } else {
      HWND::default()
    },
  };

  // SAFETY: A single valid `RAWINPUTDEVICE` is passed with its size.
  unsafe {
    #[allow(clippy::cast_possible_truncation)]
    RegisterRawInputDevices(
      &[rid],
      std::mem::size_of::<RAWINPUTDEVICE>() as u32,
    )
  }
  .map_err(crate::Error::from)
}

/// Registers the strip window class exactly once per process.
fn ensure_window_class() -> crate::Result<()> {
  static REGISTER_CLASS: Once = Once::new();

  let mut result = Ok(());

  REGISTER_CLASS.call_once(|| {
    // SAFETY: Getting the module handle of the current executable always
    // succeeds for a running process.
    let registered = (|| -> crate::Result<()> {
      let hinstance = unsafe { GetModuleHandleW(None) }.map_err(|_| {
        crate::Error::Platform(
          "Failed to get module handle for strip window class."
            .to_string(),
        )
      })?;

      let wnd_class = WNDCLASSW {
        lpfnWndProc: Some(strip_window_proc),
        hInstance: hinstance.into(),
        lpszClassName: w!("GlazeWMStageStrip"),
        ..Default::default()
      };

      // SAFETY: `wnd_class` outlives the call and holds a static class
      // name.
      let atom = unsafe { RegisterClassW(&raw const wnd_class) };

      if atom == 0 {
        return Err(crate::Error::Platform(
          "Registration of strip window class failed.".to_string(),
        ));
      }

      Ok(())
    })();

    result = registered;
  });

  result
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
  // The userdata holds the strong `Arc<StripWindowShared>` reference moved
  // in at window creation. `ManuallyDrop` borrows it without touching the
  // reference count; `WM_NCDESTROY` takes ownership of the reference and
  // releases it.
  //
  // SAFETY: The userdata was set to a valid `Arc` pointer at window
  // creation and is nulled in `WM_NCDESTROY` before that reference is
  // released, so the pointer is never read again afterwards.
  let shared = unsafe {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);

    if ptr == 0 {
      return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    ManuallyDrop::new(Arc::from_raw(ptr as *const StripWindowShared))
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
        #[allow(clippy::cast_possible_truncation)] // The struct size fits in `u32`.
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

    // Mouse wheel events arrive via raw input (`WM_INPUT`);
    // `WM_MOUSEWHEEL` is deliberately not handled so a notch can never be
    // delivered twice.
    WM_INPUT => {
      if let Err(err) = handle_wm_input(hwnd, lparam, &shared) {
        tracing::warn!("Failed to handle WM_INPUT message: {err}");
      }

      // `DefWindowProc` must run for `WM_INPUT` so the system can clean up
      // the raw input buffer.
      DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    WM_NCDESTROY => {
      // Take ownership of the strong reference stored in the userdata and
      // release it, clearing the userdata first so the pointer is never
      // read again afterwards.
      //
      // SAFETY: `hwnd` is the window being destroyed; the userdata holds
      // the `Arc` pointer stored at window creation.
      unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);

        if ptr != 0 {
          drop(Arc::from_raw(ptr as *const StripWindowShared));
        }
      }
      LRESULT(0)
    }

    _ => DefWindowProcW(hwnd, msg, wparam, lparam),
  }
}

/// Handles a raw input message, buffering wheel events that happened with
/// the cursor inside the strip window.
///
/// Wheel delivery relies on raw input only: the `WM_MOUSEWHEEL` window
/// message is deliberately not handled (it depends on the system
/// wheel-routing setting and would double-deliver notches).
/// Kept fallible: `GetRawInputData` can fail.
#[allow(clippy::unnecessary_wraps)]
fn handle_wm_input(
  hwnd: HWND,
  lparam: LPARAM,
  shared: &StripWindowShared,
) -> crate::Result<()> {
  let mut raw_input: RAWINPUT = unsafe { std::mem::zeroed() };
  #[allow(clippy::cast_possible_truncation)]
  let mut raw_input_size = std::mem::size_of::<RAWINPUT>() as u32;

  // SAFETY: `raw_input` is a valid output buffer with its size; the
  // `WM_INPUT` `lparam` holds the raw input handle.
  let result_size = unsafe {
    GetRawInputData(
      HRAWINPUT(lparam.0),
      RID_INPUT,
      Some(std::ptr::from_mut(&mut raw_input).cast()),
      &raw mut raw_input_size,
      raw_input_header_size(),
    )
  };

  #[allow(clippy::cast_possible_truncation)]
  if result_size == 0
    || raw_input_size == u32::MAX
    || raw_input.header.dwType != RIM_TYPEMOUSE.0
  {
    return Ok(());
  }

  // SAFETY: The header type is `RIM_TYPEMOUSE`, so `data.mouse` is valid.
  let mouse = unsafe { &raw_input.data.mouse };
  let button_flags =
    u32::from(unsafe { mouse.Anonymous.Anonymous.usButtonFlags });

  // Vertical wheel only; horizontal touchpad deltas are ignored.
  if button_flags & RI_MOUSE_WHEEL == 0 {
    return Ok(());
  }

  // SAFETY: The `RAWMOUSE` union is accessed per its `usButtonFlags`
  // field, which is valid for wheel events.
  let delta = i32::from(unsafe {
    i16::from_ne_bytes(
      mouse.Anonymous.Anonymous.usButtonData.to_ne_bytes(),
    )
  });

  let Ok(cursor) = cursor_position() else {
    return Ok(());
  };

  let Some(local) = cursor_in_client(hwnd, cursor) else {
    return Ok(());
  };

  push_input(
    shared,
    StripInput::Wheel {
      delta,
      x: local.x,
      y: local.y,
    },
  );
  Ok(())
}

/// Gets the current cursor position in physical screen coordinates.
fn cursor_position() -> crate::Result<POINT> {
  let mut point = POINT { x: 0, y: 0 };
  // SAFETY: `point` is a valid output position.
  unsafe { GetCursorPos(&raw mut point) }.map_err(crate::Error::from)?;
  Ok(point)
}

/// Converts a screen position into `hwnd`-local coordinates, returning
/// `None` when the position lies outside the window's client area.
fn cursor_in_client(hwnd: HWND, screen: POINT) -> Option<POINT> {
  let mut local = screen;

  // SAFETY: `local` is a valid in/out point for the conversion.
  unsafe { ScreenToClient(hwnd, &raw mut local) };

  let mut client_rect = RECT::default();

  // SAFETY: `client_rect` is a valid output rect.
  unsafe {
    let _ = GetClientRect(hwnd, &raw mut client_rect);
  }

  if local.x < client_rect.left
    || local.x >= client_rect.right
    || local.y < client_rect.top
    || local.y >= client_rect.bottom
  {
    return None;
  }

  Some(local)
}

/// Buffers a single input event, tolerating a poisoned lock.
///
/// Consecutive `CursorMove` events are coalesced into the newest position
/// so the queue cannot grow without bound under pointer noise.
fn push_input(shared: &StripWindowShared, input: StripInput) {
  let mut queue =
    shared.input.lock().unwrap_or_else(PoisonError::into_inner);

  match (&input, queue.back_mut()) {
    (
      StripInput::CursorMove { x, y },
      Some(StripInput::CursorMove {
        x: last_x,
        y: last_y,
      }),
    ) => {
      *last_x = *x;
      *last_y = *y;
    }
    _ => queue.push_back(input),
  }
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

/// An `HICON` handle with ownership tracked.
///
/// Icons obtained from the shell (`SHGetFileInfoW`) are owned by the
/// `OwnedIcon` and destroyed on drop; icons obtained from a window
/// (`WM_GETICON`) or its class (`GetClassLongPtrW`) are borrowed by the
/// handle and are NOT destroyed on drop (the owning window/class keeps
/// them alive).
///
/// `Send`/`Sync` are safe: `HICON` is a shared handle usable from any
/// thread.
#[derive(Debug)]
pub(crate) struct OwnedIcon {
  hicon: isize,
  owned: bool,
}

// SAFETY: `HICON` is a process-wide GDI handle; using (and destroying, for
// owned icons) it from any thread is supported.
unsafe impl Send for OwnedIcon {}
unsafe impl Sync for OwnedIcon {}

impl OwnedIcon {
  /// Wraps a borrowed icon handle (dropping the wrapper does not destroy
  /// it).
  #[must_use]
  pub(crate) fn borrowed(hicon: isize) -> Self {
    Self {
      hicon,
      owned: false,
    }
  }

  /// Wraps an icon handle owned by the caller (destroyed on drop).
  #[must_use]
  pub(crate) fn owned(hicon: isize) -> Self {
    Self { hicon, owned: true }
  }

  /// Gets the raw `HICON` handle.
  #[must_use]
  pub(crate) fn handle(&self) -> isize {
    self.hicon
  }
}

impl Drop for OwnedIcon {
  fn drop(&mut self) {
    if !self.owned {
      return;
    }

    // SAFETY: `hicon` is an icon created for this caller (`SHGetFileInfoW`
    // results are documented as owned by the caller).
    unsafe {
      let _ = DestroyIcon(HICON(self.hicon));
    }
  }
}

/// Gets an `HICON` for a top-level window, for placeholder rendering.
///
/// Resolution order: the window's big icon (`WM_GETICON` + `ICON_BIG`),
/// then its small icon (`ICON_SMALL2`), then the class icon
/// (`GetClassLongPtrW(GCLP_HICON)`), then the owning process's executable
/// icon (`SHGetFileInfoW`). Window/class icons are borrowed (see
/// [`OwnedIcon`]); shell-derived icons are owned and destroyed on drop, so
/// repeated calls for the same window never leak handles.
///
/// `WM_GETICON` is sent with a hung-window timeout so a blocked target can
/// never stall the strip thread.
pub(crate) fn window_icon(hwnd: isize) -> crate::Result<OwnedIcon> {
  for icon_type in [ICON_BIG, ICON_SMALL2] {
    let mut result = 0usize;

    #[allow(clippy::useless_conversion)]
    // `ICON_*` is `u32`; `WPARAM` wants `usize`.
    let icon_type = icon_type as usize;

    // SAFETY: `hwnd` is a valid window handle and `result` a valid output
    // for the `WM_GETICON` query.
    unsafe {
      SendMessageTimeoutW(
        HWND(hwnd),
        WM_GETICON,
        WPARAM(icon_type),
        LPARAM(0),
        SEND_MESSAGE_TIMEOUT_FLAGS(SMTO_ABORTIFHUNG.0),
        200, // Milliseconds before an unresponsive target is abandoned.
        Some(&raw mut result),
      );
    }

    if result != 0 {
      #[allow(clippy::cast_possible_wrap)]
      // Valid icon handles fit in isize.
      return Ok(OwnedIcon::borrowed(result as isize));
    }
  }

  // SAFETY: `hwnd` is a valid window handle; the class-icon query is a
  // plain attribute read.
  let class_icon = unsafe { GetClassLongPtrW(HWND(hwnd), GCLP_HICON) };

  if class_icon != 0 {
    return Ok(OwnedIcon::borrowed(class_icon.cast_signed()));
  }

  executable_icon(hwnd)
}

/// Gets the executable's icon for the process owning `hwnd`.
fn executable_icon(hwnd: isize) -> crate::Result<OwnedIcon> {
  let mut process_id = 0u32;

  // SAFETY: `process_id` is a valid output for the query.
  unsafe {
    GetWindowThreadProcessId(HWND(hwnd), Some(&raw mut process_id));
  }

  if process_id == 0 {
    return Err(crate::Error::WindowNotFound);
  }

  // SAFETY: Querying the image path needs only limited information.
  let process = unsafe {
    OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
  }?;

  let get_path = || -> crate::Result<String> {
    let mut buffer = [0u16; 512];
    let mut length = u32::try_from(buffer.len())?;

    // SAFETY: `buffer`/`length` form a valid output string pair.
    unsafe {
      QueryFullProcessImageNameW(
        process,
        PROCESS_NAME_WIN32,
        windows::core::PWSTR(buffer.as_mut_ptr()),
        &raw mut length,
      )
    }?;

    #[allow(clippy::cast_sign_loss)]
    Ok(String::from_utf16_lossy(&buffer[..length as usize]))
  };

  let path_result = get_path();

  // SAFETY: The process handle is closed after the path query.
  unsafe { CloseHandle(process)? };

  let path = path_result?;
  let path_wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();

  let mut shell_file_info = SHFILEINFOW::default();

  // SAFETY: `path_wide` is a null-terminated path and `shell_file_info` a
  // valid output structure of exactly its size.
  let found = unsafe {
    SHGetFileInfoW(
      PCWSTR(path_wide.as_ptr()),
      FILE_ATTRIBUTE_NORMAL,
      Some(&raw mut shell_file_info),
      shfileinfo_size(),
      SHGFI_ICON | SHGFI_LARGEICON,
    )
  };

  if found == 0 || shell_file_info.hIcon.0 == 0 {
    return Err(crate::Error::Platform(
      "Failed to get an icon for the window's executable.".to_string(),
    ));
  }

  // The shell returns an icon handle owned by the caller.
  Ok(OwnedIcon::owned(shell_file_info.hIcon.0))
}

/// Waits until the next Desktop Window Manager composition refresh.
///
/// Thin wrapper over `DwmFlush` for the runtime's frame pacing; blocks the
/// calling thread until the next vblank-aligned DWM update.
///
/// Must NOT be called on the WM's main event-loop thread (it would stall
/// message pumping there); call it on the strip thread.
pub(crate) fn wait_for_vsync() -> crate::Result<()> {
  // SAFETY: `DwmFlush` has no side effects beyond the wait.
  unsafe { windows::Win32::Graphics::Dwm::DwmFlush() }
    .map_err(crate::Error::from)
}

/// Gets the `RAWINPUTHEADER` size, in bytes.
#[must_use]
fn raw_input_header_size() -> u32 {
  #[allow(clippy::cast_possible_truncation)]
  // The header size fits in `u32`.
  let size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
  size
}

/// Gets the `SHFILEINFOW` size, in bytes.
#[must_use]
fn shfileinfo_size() -> u32 {
  #[allow(clippy::cast_possible_truncation)]
  // The struct size fits in `u32`.
  let size = std::mem::size_of::<SHFILEINFOW>() as u32;
  size
}

#[cfg(test)]
mod tests {
  use std::{mem::ManuallyDrop, sync::Arc};

  use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{SendMessageW, WM_LBUTTONDOWN, WM_NULL},
  };

  use super::{
    GetWindowLongPtrW, StripWindow, StripWindowShared, GWLP_USERDATA,
  };
  use crate::StripInput;

  /// Reads the strong reference count of the shared state stored in the
  /// window's userdata without affecting ownership.
  fn strong_count(hwnd: HWND) -> usize {
    // SAFETY: `hwnd` refers to a live window created for this test.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    assert_ne!(ptr, 0, "userdata must hold the shared state pointer");

    // SAFETY: The userdata holds a valid `Arc<StripWindowShared>`; the
    // `ManuallyDrop` ensures this probe neither increments nor decrements
    // the reference count.
    let probe = ManuallyDrop::new(unsafe {
      Arc::from_raw(ptr as *const StripWindowShared)
    });
    Arc::strong_count(&probe)
  }

  #[test]
  fn wndproc_keeps_shared_state_alive() {
    let window = StripWindow::new(30, 30, 200, 120).expect("strip window");
    let hwnd = HWND(window.hwnd());

    // The owner holds one strong reference and the window userdata holds
    // another.
    assert_eq!(strong_count(hwnd), 2);

    // Dispatching messages must not drop the window's reference.
    // SAFETY: `hwnd` is a live window on this thread.
    unsafe {
      SendMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
      SendMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    }

    assert_eq!(
      strong_count(hwnd),
      2,
      "message dispatching must not release the shared state"
    );

    // Input must still work after the messages above: three clicks land
    // in the queue with their coordinates intact.
    for _ in 0..3 {
      let lparam = LPARAM((7isize << 16) | 5);
      // SAFETY: `hwnd` is a live window on this thread.
      unsafe { SendMessageW(hwnd, WM_LBUTTONDOWN, WPARAM(0), lparam) };
    }

    let events = window.take_input();
    assert_eq!(
      events.len(),
      3,
      "input events must survive message dispatch"
    );
    assert!(
      matches!(
        events.first(),
        Some(StripInput::LeftButtonDown { x: 5, y: 7 })
      ),
      "input integrity after dispatching messages"
    );
  }
}
