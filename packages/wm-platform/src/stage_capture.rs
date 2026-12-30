//! Live window capture for the Stage Manager side strip.
//!
//! Public facades over the Windows-only `platform_impl` implementation.
use crate::{platform_impl, PictureBitmap};

/// Whether Windows Graphics Capture is available on this OS (Windows 10
/// version 2004, build 19041, or newer).
///
/// # Platform-specific
///
/// This function is only available on Windows.
#[must_use]
pub fn is_supported() -> bool {
  platform_impl::is_supported()
}

/// Whether borderless (yellow-border-free) window capture exists on this
/// OS build.
///
/// Borderless capture (`GraphicsCaptureAccess` /
/// `SetIsBorderRequired`) requires build 20348 (Windows 10 version 2104,
/// i.e. Windows Server 2022 / Windows 11) or newer. Consumer Windows 10
/// (builds 19041–19045) has no such API, so a capture session there
/// always draws the yellow indicator border.
///
/// # Platform-specific
///
/// This function is only available on Windows.
#[must_use]
pub fn borderless_supported() -> bool {
  platform_impl::borderless_supported()
}

/// Requests borderless (yellow-border-free) window capture permission.
///
/// Requires COM to be initialized on the calling thread (e.g. via
/// `StripComInit` on the strip thread).
///
/// Returns whether borderless capture is available: `true` when the
/// request was granted; `false` when the OS has no borderless capture
/// (consumer Windows 10) or the user denied it. A warning is logged when
/// borderless capture is not available.
///
/// # Platform-specific
///
/// This function is only available on Windows.
pub fn request_borderless() -> crate::Result<bool> {
  platform_impl::request_borderless()
}

/// A live window capture session for a single window, backed by Windows
/// Graphics Capture.
///
/// Created, polled and closed on the owner thread (the strip thread). New
/// frames arrive on a WGC thread: the session immediately stores the
/// newest frame and invokes the caller's `on_frame` callback so the owner
/// can wake its own frame loop; `latest_frame` then hands the frame out
/// without blocking. Closing (`close` or `Drop`) removes the handler and
/// stops the session in bounded time.
///
/// Each session started with `borderless` disables the Windows Graphics
/// Capture indicator border with `SetIsBorderRequired(false)` before it
/// starts, after the once-per-process borderless capability request
/// (`request_borderless`); when disabling fails, a warning is logged
/// once and the session keeps capturing with the border visible. Without
/// borderless capture (consumer Windows 10) the caller only captures
/// cloaked live cards, whose indicator border is not visible on screen,
/// and passes `borderless = false` so the session does not attempt to
/// disable it.
///
/// Note: `Windows.Graphics.Capture` cannot capture windows with
/// `WS_EX_TOOLWINDOW` or `WS_EX_NOACTIVATE` styles;
/// `WindowCaptureSession::start` returns an error for those (callers
/// should show a placeholder instead).
///
/// No policy lives here: the caller decides which windows to capture.
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct WindowCaptureSession {
  /// Inner platform-specific capture session.
  inner: platform_impl::WindowCaptureSession,
  /// Marker to ensure not `Send`.
  _marker: std::marker::PhantomData<*const ()>,
}

impl WindowCaptureSession {
  /// Starts capturing the window with the given handle on the given canvas
  /// device (the canvas and the capture share one GPU device).
  ///
  /// `on_frame` is invoked on a WGC thread whenever a new frame is
  /// available; it should be cheap (e.g. post a message to the strip
  /// window) and must not call back into this session.
  ///
  /// When `borderless` is true the capture indicator border is disabled
  /// for the session before it starts; the borderless capability itself
  /// is requested once per process elsewhere. If disabling the border
  /// fails, a warning is logged once and capture continues with the
  /// border visible. When `borderless` is false (consumer Windows 10),
  /// the caller must only capture cloaked windows and the session leaves
  /// the border alone.
  ///
  /// # Errors
  ///
  /// Returns an error when capture cannot be started, including for
  /// windows with `WS_EX_TOOLWINDOW`/`WS_EX_NOACTIVATE` styles (WGC
  /// reports `0x8002802B` for those).
  pub fn start(
    hwnd: isize,
    device: &crate::StageD3DDevice,
    on_frame: Box<dyn Fn() + Send + Sync>,
    borderless: bool,
  ) -> crate::Result<Self> {
    Ok(Self {
      inner: platform_impl::WindowCaptureSession::start(
        hwnd,
        &device.inner,
        on_frame,
        borderless,
      )?,
      _marker: std::marker::PhantomData,
    })
  }

  /// Takes the newest captured frame, if any, without blocking.
  ///
  /// The returned `CapturedFrame` keeps the frame alive while it is used;
  /// drop it (e.g. after drawing) to release it back to the capture pool.
  #[must_use]
  pub fn latest_frame(&self) -> Option<CapturedFrame> {
    self
      .inner
      .latest_frame()
      .map(|inner| CapturedFrame { inner })
  }

  /// Stops the capture session and removes the frame handler.
  ///
  /// Bounded and safe to call twice (also runs on `Drop`).
  pub fn close(&self) {
    self.inner.close();
  }
}

/// The newest captured frame of a window, handed out by
/// `WindowCaptureSession::latest_frame`.
///
/// Keeps the underlying capture frame and its GPU texture alive while in
/// use; dropping it releases the frame back to the capture pool.
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct CapturedFrame {
  /// Inner platform-specific captured frame.
  pub(crate) inner: platform_impl::CapturedFrame,
}

impl crate::StageCanvas {
  /// Fills a still picture (from `StageCanvas::create_still`) with the
  /// contents of a captured frame, scaling the frame to the still's size
  /// on the GPU.
  ///
  /// The still is cleared to fully transparent and the frame is clipped
  /// to a rounded rect of the still's size with `corner_radius` (`0.0`
  /// draws a square frame), so the still carries transparent rounded
  /// corners that stay correct under a perspective transform.
  ///
  /// Must not be called while a drawing frame is open
  /// (`StageCanvas::begin`).
  ///
  /// # Errors
  ///
  /// Returns an error when `still` is not a fillable still picture or
  /// the GPU copy fails.
  pub fn copy_frame_into_still(
    &self,
    frame: &CapturedFrame,
    still: &PictureBitmap,
    corner_radius: f32,
  ) -> crate::Result<()> {
    self.inner.copy_frame_into_still(
      &frame.inner,
      &still.inner,
      corner_radius,
    )
  }
}
