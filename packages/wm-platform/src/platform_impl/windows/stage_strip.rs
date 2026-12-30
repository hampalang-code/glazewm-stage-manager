use std::{
  collections::VecDeque,
  mem::ManuallyDrop,
  sync::{Arc, Mutex, Once, PoisonError},
};

#[cfg(not(feature = "test_utils"))]
use windows::Win32::UI::WindowsAndMessaging::SetWindowDisplayAffinity;
#[cfg(not(feature = "test_utils"))]
use windows::Win32::UI::WindowsAndMessaging::WDA_EXCLUDEFROMCAPTURE;
use windows::{
  core::{w, PCWSTR},
  Win32::{
    Foundation::{
      CloseHandle, BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
      WAIT_FAILED, WAIT_TIMEOUT, WPARAM,
    },
    Graphics::Gdi::{
      BeginPaint, ClientToScreen, CombineRgn, CreateRectRgn, DeleteObject,
      EndPaint, SetWindowRgn, PAINTSTRUCT, RGN_OR,
    },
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
      Input::KeyboardAndMouse::{
        GetAsyncKeyState, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
        VK_LBUTTON,
      },
      Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON},
      WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW,
        GetClassLongPtrW, GetCursorPos, GetForegroundWindow,
        GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow,
        LoadCursorW, MsgWaitForMultipleObjectsEx, PeekMessageW,
        PostMessageW, RegisterClassW, SendMessageTimeoutW,
        SetWindowLongPtrW, SetWindowPos, ShowWindow, TrackPopupMenuEx,
        TranslateMessage, GCLP_HICON, GWLP_USERDATA, HCURSOR, HICON,
        HMENU, HWND_TOPMOST, ICON_BIG, ICON_SMALL2, IDC_ARROW,
        MA_NOACTIVATE, MENU_ITEM_FLAGS, MF_GRAYED, MF_STRING, MSG,
        MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
        SEND_MESSAGE_TIMEOUT_FLAGS, SET_WINDOW_POS_FLAGS,
        SMTO_ABORTIFHUNG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE,
        TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_GETICON,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
        WM_NCDESTROY, WM_NULL, WM_PAINT, WM_QUIT, WM_RBUTTONUP, WNDCLASSW,
        WNDPROC, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
      },
    },
  },
};

use super::set_foreground_window;
use crate::{Rect, StripInput};

/// High bit of `GetAsyncKeyState`'s return value, set while the key is
/// down.
const KEY_DOWN_BIT: u16 = 0x8000;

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
  /// Hidden, activatable window that owns the context menu; see
  /// [`MenuOwner`].
  menu_owner: MenuOwner,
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
    ensure_strip_class()?;
    let menu_owner = MenuOwner::new()?;
    let hinstance = current_hinstance()?;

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
        hinstance,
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
    // `WM_NCDESTROY`. The return value is intentionally ignored: it is
    // the previous userdata (0 for a fresh window), and `GetLastError`
    // is not meaningful for a 0 result without clearing it first; failure
    // is not expected for a window created on this thread.
    unsafe {
      SetWindowLongPtrW(
        hwnd,
        GWLP_USERDATA,
        Arc::into_raw(window_reference) as isize,
      );
    }

    let window = Self {
      hwnd: hwnd.0,
      menu_owner,
      shared,
    };

    // Excluding the strip from captures is best-effort: failure leaves the
    // strip fully functional (it would merely appear in screenshots).
    // Test utilities capture the strip in screenshots, so the exclusion
    // is skipped when the `test_utils` feature is enabled.
    #[cfg(not(feature = "test_utils"))]
    // SAFETY: `hwnd` refers to the window created above.
    if let Err(err) =
      unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }
    {
      tracing::warn!(
        "Failed to exclude strip window from screen captures: {err}"
      );
    }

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

  /// Replaces the window's input region with the union of the given
  /// rectangles, in window-local physical pixels.
  ///
  /// `SetWindowRgn` clips drawing and input together: outside the region
  /// the window draws nothing and receives no input, so clicks there
  /// reach the window underneath (e.g. the desktop). An empty slice sets
  /// an empty region. The system owns the region once the call succeeds;
  /// on failure the previous region (if any) stays in place.
  pub(crate) fn set_input_region(
    &self,
    rects: &[Rect],
  ) -> crate::Result<()> {
    // SAFETY: `CreateRectRgn` creates a new empty region on success and
    // returns a null handle on failure.
    let region = unsafe { CreateRectRgn(0, 0, 0, 0) };
    if region.0 == 0 {
      return Err(crate::Error::Platform(
        "Creation of the strip window region failed.".to_string(),
      ));
    }

    for rect in rects {
      // SAFETY: `rect` is a valid rectangle; a null handle means failure.
      let piece = unsafe {
        CreateRectRgn(rect.left, rect.top, rect.right, rect.bottom)
      };
      if piece.0 == 0 {
        // SAFETY: `region` was created above and is not handed to the
        // system on the error path.
        unsafe {
          let _ = DeleteObject(region);
        }
        return Err(crate::Error::Platform(
          "Creation of a strip window region rectangle failed."
            .to_string(),
        ));
      }

      // SAFETY: Both regions are valid; `region` accumulates the union.
      let combined = unsafe { CombineRgn(region, region, piece, RGN_OR) };
      // SAFETY: `piece` was created above and is no longer needed;
      // `CombineRgn` does not take ownership of its source regions.
      unsafe {
        let _ = DeleteObject(piece);
      }

      // `CombineRgn` returns 0 (`ERROR`) on failure.
      if combined.0 == 0 {
        // SAFETY: `region` was created above and is not handed to the
        // system on the error path.
        unsafe {
          let _ = DeleteObject(region);
        }
        return Err(crate::Error::Platform(
          "Union of the strip window region failed.".to_string(),
        ));
      }
    }

    // SAFETY: `region` is a valid region; the window is owned by this
    // instance. On success the system owns the region and it must not be
    // deleted here.
    let result = unsafe {
      SetWindowRgn(HWND(self.hwnd), Some(&region), BOOL::from(true))
    };

    if result == 0 {
      // SAFETY: The call failed, so the region is still owned by this
      // function and is deleted.
      unsafe {
        let _ = DeleteObject(region);
      }
      return Err(crate::Error::Platform(
        "Failed to set the strip window region.".to_string(),
      ));
    }

    Ok(())
  }

  /// Removes the window's input region, so the whole window rectangle
  /// draws and receives input again.
  pub(crate) fn clear_input_region(&self) -> crate::Result<()> {
    // SAFETY: A null region resets the window to its full rectangle; the
    // call returns 0 on failure.
    let result =
      unsafe { SetWindowRgn(HWND(self.hwnd), None, BOOL::from(true)) };

    if result == 0 {
      return Err(crate::Error::Platform(
        "Failed to clear the strip window region.".to_string(),
      ));
    }

    Ok(())
  }

  /// Gets the raw window handle of the strip window.
  #[must_use]
  pub(crate) fn hwnd(&self) -> isize {
    self.hwnd
  }

  /// Dispatches all pending thread messages and then waits up to
  /// `timeout_ms` for the next message.
  ///
  /// Returns `false` once `WM_QUIT` was received (the strip thread should
  /// stop), and `true` otherwise.
  pub(crate) fn pump_messages(timeout_ms: u32) -> crate::Result<bool> {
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

  /// Shows a native popup menu at the given window-local point and
  /// returns the index of the item the user chose, if any.
  ///
  /// Blocks the calling thread in the menu's own modal loop until the
  /// user picks an item or dismisses the menu (Escape or a click outside
  /// closes it). The menu reports the choice through the return value
  /// (`TPM_RETURNCMD`) instead of a `WM_COMMAND` message (`TPM_NONOTIFY`).
  ///
  /// The menu is owned by the strip's hidden, activatable menu window
  /// (see [`MenuOwner`]), which is made the foreground window for the
  /// duration: a popup menu only receives keyboard input, and only closes
  /// cleanly, while its owner is the foreground window, and the strip
  /// window itself must never take the foreground. The window that was
  /// foreground before gets the foreground back afterwards.
  pub(crate) fn show_context_menu(
    &self,
    items: &[&str],
    enabled: &[bool],
    x: i32,
    y: i32,
  ) -> crate::Result<Option<usize>> {
    let menu = PopupMenu::create(items, enabled)?;
    let owner = self.menu_owner.hwnd();

    let mut point = POINT { x, y };

    // SAFETY: `hwnd` refers to a window owned by this instance and
    // `point` is a valid in/out coordinate pair.
    if !unsafe { ClientToScreen(HWND(self.hwnd), &raw mut point) }
      .as_bool()
    {
      return Err(crate::Error::Platform(
        "Failed to convert the menu position to screen coordinates."
          .to_string(),
      ));
    }

    // SAFETY: `GetForegroundWindow` has no preconditions.
    let previous_foreground = unsafe { GetForegroundWindow() };

    // A menu whose owner is not the foreground window receives no keyboard
    // input and leaves the thread in a broken menu mode; the menu still
    // opens for mouse input if this fails, but cannot be dismissed with
    // Escape.
    if let Err(err) = set_foreground_window(owner) {
      tracing::debug!(
        "Failed to make the menu owner the foreground window: {err}"
      );
    }

    // SAFETY: `menu` is a valid menu handle; the flags only select the
    // return-value and alignment behaviour and the position is a screen
    // point. With `TPM_RETURNCMD` the return value is the chosen item's
    // ID (0 when the menu was dismissed), not a success flag.
    let chosen = unsafe {
      TrackPopupMenuEx(
        menu.handle(),
        TPM_RETURNCMD.0
          | TPM_NONOTIFY.0
          | TPM_RIGHTBUTTON.0
          | TPM_LEFTALIGN.0,
        point.x,
        point.y,
        owner,
        None,
      )
    };

    // SAFETY: `owner` refers to a window owned by this instance. The
    // posted no-op message ends the menu mode Windows leaves the owner
    // in; the previous foreground window (if any, and not the owner
    // itself) gets the foreground back, which is allowed because this
    // process is the foreground process while it owns the menu.
    unsafe {
      let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
    }

    if previous_foreground.0 != 0 && previous_foreground != owner {
      if let Err(err) = set_foreground_window(previous_foreground) {
        tracing::debug!(
          "Failed to restore the foreground window after the context \
           menu: {err}"
        );
      }
    }

    let id = usize::try_from(chosen.0)?;

    Ok((id != 0).then(|| id - 1))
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
    // handle may already be invalid if the system destroyed it first
    // (`IsWindow` guards the call).
    unsafe {
      if IsWindow(HWND(self.hwnd)).as_bool() {
        let _ = DestroyWindow(HWND(self.hwnd));
      }
    }
  }
}

/// Wakes the strip window's message loop by posting a no-op message.
///
/// `pump_messages` returns promptly after the message has been dispatched,
/// so the owner can notice work queued by another thread (e.g. a new
/// snapshot or a capture frame arrival).
pub(crate) fn wake_strip_window(hwnd: isize) -> crate::Result<()> {
  // SAFETY: `PostMessageW` is safe for any handle; a destroyed window
  // simply fails the call, which is reported as an error.
  unsafe { PostMessageW(HWND(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) }
    .map_err(crate::Error::from)
}

/// Gets the current cursor position in physical screen pixels.
pub(crate) fn cursor_position() -> crate::Result<crate::Point> {
  let mut point = POINT::default();

  // SAFETY: `point` is a valid output for the query.
  unsafe { GetCursorPos(&raw mut point) }?;

  Ok(crate::Point {
    x: point.x,
    y: point.y,
  })
}

/// Whether the left mouse button is currently down.
///
/// Reads the asynchronous key state, which works regardless of which
/// window receives the mouse input.
pub(crate) fn is_left_button_down() -> bool {
  // SAFETY: Querying a key state has no side effects.
  #[allow(clippy::cast_sign_loss)]
  let state = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } as u16;

  state & KEY_DOWN_BIT != 0
}

/// A popup menu that is destroyed on drop.
struct PopupMenu {
  /// Raw menu handle.
  hmenu: HMENU,
}

impl PopupMenu {
  /// Creates a popup menu with one string item per entry, numbered from
  /// 1; disabled entries are grayed.
  fn create(items: &[&str], enabled: &[bool]) -> crate::Result<Self> {
    // SAFETY: Creating a menu has no preconditions; a null result is an
    // error.
    let hmenu = unsafe { CreatePopupMenu() }.map_err(|err| {
      crate::Error::Platform(format!(
        "Failed to create the stage card context menu: {err}"
      ))
    })?;

    let menu = Self { hmenu };

    for (index, (item, is_enabled)) in
      items.iter().zip(enabled.iter()).enumerate()
    {
      let text: Vec<u16> = item.encode_utf16().chain(Some(0)).collect();
      let flags = if *is_enabled {
        MF_STRING
      } else {
        MENU_ITEM_FLAGS(MF_STRING.0 | MF_GRAYED.0)
      };

      // SAFETY: `hmenu` is a valid menu, the text is null-terminated and
      // the item ID is a non-zero number.
      let appended = unsafe {
        AppendMenuW(hmenu, flags, index + 1, PCWSTR(text.as_ptr()))
      };

      if let Err(err) = appended {
        return Err(crate::Error::Platform(format!(
          "Failed to add the item '{item}' to the stage card context \
           menu: {err}"
        )));
      }
    }

    Ok(menu)
  }

  /// Raw menu handle.
  fn handle(&self) -> HMENU {
    self.hmenu
  }
}

impl Drop for PopupMenu {
  fn drop(&mut self) {
    // SAFETY: `hmenu` is a menu created for this instance.
    unsafe {
      let _ = DestroyMenu(self.hmenu);
    }
  }
}

/// Hidden, activatable window that owns a strip's context menu.
///
/// A popup menu only receives keyboard input (Escape, arrow keys), and
/// only ends its modal loop cleanly, while its owner is the foreground
/// window; the strip window itself is non-activating and must never take
/// the foreground. The menu is therefore tracked by this invisible
/// `WS_POPUP` window of the strip thread, which is made the foreground
/// window only for the duration of the menu (see
/// [`StripWindow::show_context_menu`]).
///
/// Created, used, and dropped on the strip thread only; the window is
/// destroyed when the [`StripWindow`] is dropped.
struct MenuOwner {
  /// Raw handle of the hidden owner window.
  hwnd: HWND,
}

impl MenuOwner {
  /// Creates the hidden owner window on the calling (strip) thread.
  fn new() -> crate::Result<Self> {
    ensure_menu_owner_class()?;
    let hinstance = current_hinstance()?;

    // SAFETY: The class was registered above; a `WS_POPUP` window with a
    // tool-window style and a null parent is a valid top-level window. It
    // is never shown, and it is deliberately activatable (no
    // `WS_EX_NOACTIVATE`) so it can be the foreground window while a menu
    // is tracked.
    let hwnd = unsafe {
      CreateWindowExW(
        WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0),
        w!("GlazeWMStageStripMenu"),
        w!("GlazeWMStageStripMenu"),
        WINDOW_STYLE(WS_POPUP.0),
        0,
        0,
        0,
        0,
        None,
        None,
        hinstance,
        None,
      )
    };

    if hwnd.0 == 0 {
      return Err(crate::Error::Platform(
        "Creation of the menu owner window failed.".to_string(),
      ));
    }

    Ok(Self { hwnd })
  }

  /// Raw handle of the hidden owner window.
  fn hwnd(&self) -> HWND {
    self.hwnd
  }
}

impl Drop for MenuOwner {
  fn drop(&mut self) {
    // SAFETY: `hwnd` refers to a window created by this instance on this
    // thread; `IsWindow` guards the call in case the system already
    // destroyed it.
    unsafe {
      if IsWindow(self.hwnd).as_bool() {
        let _ = DestroyWindow(self.hwnd);
      }
    }
  }
}

/// Registers the strip window class exactly once per process.
fn ensure_strip_class() -> crate::Result<()> {
  static REGISTER_CLASS: Once = Once::new();

  // Without a class cursor, Windows leaves the busy (Wait) cursor in place
  // while the strip is hovered.
  register_class(
    &REGISTER_CLASS,
    "GlazeWMStageStrip",
    Some(strip_window_proc),
    true,
  )
}

/// Registers the menu owner window class exactly once per process.
///
/// The windows of this class are never shown, so the class defines no
/// cursor.
fn ensure_menu_owner_class() -> crate::Result<()> {
  static REGISTER_CLASS: Once = Once::new();

  register_class(
    &REGISTER_CLASS,
    "GlazeWMStageStripMenu",
    Some(menu_owner_proc),
    false,
  )
}

/// Window procedure for the hidden menu owner window.
///
/// The window is never shown and receives no input; it only exists to own
/// and foreground-track the strip's context menu.
unsafe extern "system" fn menu_owner_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Registers a window class exactly once per process.
///
/// When `with_cursor` is `true` the class uses the system arrow cursor, so
/// hovering its windows does not leave the busy (Wait) cursor in place;
/// classes whose windows are never shown pass `false`.
fn register_class(
  once: &Once,
  class_name: &str,
  wnd_proc: WNDPROC,
  with_cursor: bool,
) -> crate::Result<()> {
  let mut result = Ok(());

  once.call_once(|| {
    result = (|| -> crate::Result<()> {
      let hinstance = current_hinstance()?;

      let cursor = if with_cursor {
        // SAFETY: `LoadCursorW` with a standard cursor id and a null
        // instance returns the shared system arrow cursor.
        unsafe { LoadCursorW(HINSTANCE::default(), IDC_ARROW) }.map_err(
          |_| {
            crate::Error::Platform(
              "Failed to load the cursor for the strip window."
                .to_string(),
            )
          },
        )?
      } else {
        HCURSOR::default()
      };

      let wide_name: Vec<u16> =
        class_name.encode_utf16().chain(Some(0)).collect();

      let wnd_class = WNDCLASSW {
        lpfnWndProc: wnd_proc,
        hInstance: hinstance,
        hCursor: cursor,
        lpszClassName: PCWSTR(wide_name.as_ptr()),
        ..Default::default()
      };

      // SAFETY: `wnd_class` outlives the call and holds a class name that
      // outlives it as well.
      let atom = unsafe { RegisterClassW(&raw const wnd_class) };

      if atom == 0 {
        return Err(crate::Error::Platform(format!(
          "Registration of the '{class_name}' window class failed."
        )));
      }

      Ok(())
    })();
  });

  result
}

/// Gets the module handle of the current process as an instance handle.
fn current_hinstance() -> crate::Result<HINSTANCE> {
  // SAFETY: Getting the module handle of the current executable always
  // succeeds for a running process.
  let module = unsafe { GetModuleHandleW(None) }.map_err(|_| {
    crate::Error::Platform(
      "Failed to get the module handle of the strip process.".to_string(),
    )
  })?;

  Ok(HINSTANCE(module.0))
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

    // Context menus open on the release of the right button, like
    // `WM_CONTEXTMENU`.
    WM_RBUTTONUP => {
      push_input(
        &shared,
        StripInput::RightButtonUp {
          x: lparam_x(lparam),
          y: lparam_y(lparam),
        },
      );
      LRESULT(0)
    }

    // Mouse wheel input is not handled here: raw input registration is a
    // per-process singleton and belongs to the event loop's
    // `MouseListener` (see `mouse_listener.rs`), which routes wheel deltas
    // to the strip regardless of the system wheel-routing setting.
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

/// Gets the `SHFILEINFOW` size, in bytes.
#[must_use]
#[allow(clippy::cast_possible_truncation)] // The struct size fits in
                                           // `u32`.
fn shfileinfo_size() -> u32 {
  std::mem::size_of::<SHFILEINFOW>() as u32
}

#[cfg(test)]
mod tests {
  use std::{mem::ManuallyDrop, sync::Arc};

  use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{
      GetClassLongPtrW, GetMenuItemCount, GetMenuItemInfoW, IsWindow,
      IsWindowVisible, SendMessageW, GCLP_HCURSOR, GWL_EXSTYLE, GWL_STYLE,
      MENUITEMINFOW, MF_GRAYED, MIIM_STATE, WM_LBUTTONDOWN, WM_NULL,
      WM_RBUTTONUP, WS_EX_NOACTIVATE, WS_POPUP,
    },
  };

  use super::{
    GetWindowLongPtrW, PopupMenu, StripWindow, StripWindowShared,
    GWLP_USERDATA,
  };
  use crate::StripInput;

  /// A window class without a cursor makes Windows show the busy (Wait)
  /// cursor while the strip is hovered, so the class must define one.
  #[test]
  fn window_class_defines_a_cursor() {
    let window = StripWindow::new(30, 30, 200, 120).expect("strip window");
    let hwnd = HWND(window.hwnd());

    // SAFETY: `hwnd` is a live window created on this thread; the query
    // reads a class attribute.
    let class_cursor = unsafe { GetClassLongPtrW(hwnd, GCLP_HCURSOR) };

    assert_ne!(class_cursor, 0, "strip window class must define a cursor");
  }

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

  /// A right button release is buffered with its window-local
  /// coordinates, like a left click.
  #[test]
  fn right_button_up_is_buffered_with_coordinates() {
    let window = StripWindow::new(30, 30, 200, 120).expect("strip window");
    let hwnd = HWND(window.hwnd());

    // SAFETY: `hwnd` is a live window on this thread.
    unsafe {
      SendMessageW(
        hwnd,
        WM_RBUTTONUP,
        WPARAM(0),
        LPARAM((7isize << 16) | 5),
      );
    }

    assert_eq!(
      window.take_input(),
      vec![StripInput::RightButtonUp { x: 5, y: 7 }]
    );
  }

  /// The popup menu has one item per entry, numbered from 1, and a
  /// disabled entry is grayed.
  #[test]
  fn popup_menu_items_follow_the_entries_and_gray_disabled_ones() {
    let menu =
      PopupMenu::create(&["Ungroup", "Close all windows"], &[false, true])
        .expect("popup menu");

    // SAFETY: `menu` is a live menu created above.
    let count = unsafe { GetMenuItemCount(menu.handle()) };
    assert_eq!(count, 2);

    // A grayed item carries the `MF_GRAYED` bit in its state.
    let is_grayed = |index: u32| {
      let mut info = MENUITEMINFOW {
        cbSize: u32::try_from(std::mem::size_of::<MENUITEMINFOW>())
          .unwrap(),
        fMask: MIIM_STATE,
        ..Default::default()
      };

      // SAFETY: `menu` is a live menu and `info` a valid output with its
      // size set.
      unsafe {
        GetMenuItemInfoW(menu.handle(), index, true, &raw mut info)
      }
      .expect("menu item info");

      info.fState.0 & MF_GRAYED.0 != 0
    };

    assert!(is_grayed(0), "Ungroup is disabled");
    assert!(!is_grayed(1), "Close all windows is enabled");
  }

  /// The context menu is owned by a second, hidden window of the strip
  /// thread: it is activatable (unlike the strip window, which never takes
  /// the foreground), is never shown, and is destroyed together with the
  /// strip window.
  #[test]
  fn menu_owner_is_hidden_activatable_and_destroyed_with_the_strip() {
    let window = StripWindow::new(30, 30, 200, 120).expect("strip window");
    let owner = window.menu_owner.hwnd();
    let strip = HWND(window.hwnd());

    assert_ne!(owner.0, 0, "the menu owner must exist");
    assert_ne!(
      owner.0, window.hwnd,
      "the menu owner is a window of its own"
    );

    // SAFETY: `owner` and `strip` are live windows created on this thread;
    // the queries read window attributes.
    let (owner_style, owner_ex_style, strip_ex_style, owner_visible) = unsafe {
      (
        GetWindowLongPtrW(owner, GWL_STYLE),
        GetWindowLongPtrW(owner, GWL_EXSTYLE),
        GetWindowLongPtrW(strip, GWL_EXSTYLE),
        IsWindowVisible(owner).as_bool(),
      )
    };

    assert!(
      owner_style & (WS_POPUP.0 as isize) != 0,
      "the menu owner must be a top-level popup window"
    );
    assert_eq!(
      owner_ex_style & (WS_EX_NOACTIVATE.0 as isize),
      0,
      "the menu owner must be activatable to receive the menu's keyboard input"
    );
    assert_ne!(
      strip_ex_style & (WS_EX_NOACTIVATE.0 as isize),
      0,
      "the strip window itself must stay non-activating"
    );
    assert!(!owner_visible, "the menu owner must never be shown");

    drop(window);

    // SAFETY: `owner` and `strip` were created by the dropped instance;
    // `IsWindow` only checks handle validity.
    unsafe {
      assert!(
        !IsWindow(owner).as_bool(),
        "the menu owner must be destroyed with the strip window"
      );
      assert!(
        !IsWindow(strip).as_bool(),
        "the strip window must be destroyed"
      );
    }
  }
}
