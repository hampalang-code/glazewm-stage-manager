//! Live window capture for the Stage Manager side strip.
//!
//! Public facades over the Windows-only `platform_impl` implementation.
use crate::{platform_impl, PictureBitmap};

/// Whether Windows Graphics Capture is available on this OS (Windows 11 or
/// newer, build 22000+).
///
/// # Platform-specific
///
/// This function is only available on Windows.
#[must_use]
pub fn is_supported() -> bool {
  platform_impl::is_supported()
}

/// Requests borderless (yellow-border-free) window capture permission.
///
/// Requires COM to be initialized on the calling thread (e.g. via
/// `StripComInit` on the strip thread).
///
/// Returns whether borderless capture was allowed; a warning is logged
/// when it was not.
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
  /// # Errors
  ///
  /// Returns an error when capture cannot be started, including for
  /// windows with `WS_EX_TOOLWINDOW`/`WS_EX_NOACTIVATE` styles (WGC
  /// reports `0x8002802B` for those).
  pub fn start(
    hwnd: isize,
    device: &crate::StageD3DDevice,
    on_frame: Box<dyn Fn() + Send + Sync>,
  ) -> crate::Result<Self> {
    Ok(Self {
      inner: platform_impl::WindowCaptureSession::start(
        hwnd,
        &device.inner,
        on_frame,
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
/// Keeps the underlying capture frame (and its GPU texture and content
/// size) alive while in use; dropping it releases the frame back to the
/// capture pool.
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct CapturedFrame {
  /// Inner platform-specific captured frame.
  pub(crate) inner: platform_impl::CapturedFrame,
}

impl CapturedFrame {
  /// Gets the frame's content size, in physical pixels.
  #[must_use]
  pub fn content_size(&self) -> (u32, u32) {
    self.inner.content_size()
  }
}

/// A picture rendered from a [`CapturedFrame`], borrowing the frame.
///
/// The borrow keeps the captured frame (and its GPU surface) alive while
/// the picture exists, so the picture cannot outlive the frame it was
/// created from.
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct FramePicture<'a> {
  /// The picture rendered from the frame.
  picture: PictureBitmap,
  /// Borrows the captured frame backing the picture's GPU surface.
  _frame: std::marker::PhantomData<&'a CapturedFrame>,
}

impl std::ops::Deref for FramePicture<'_> {
  type Target = PictureBitmap;

  fn deref(&self) -> &PictureBitmap {
    &self.picture
  }
}

impl crate::StageCanvas {
  /// Renders a captured frame into a picture that borrows the frame
  /// (zero CPU copy).
  ///
  /// The returned picture must only be drawn while `frame` is alive.
  ///
  /// # Errors
  ///
  /// Returns an error when the frame surface cannot be wrapped for D2D
  /// drawing.
  pub fn picture_from_frame<'a>(
    &self,
    frame: &'a CapturedFrame,
  ) -> crate::Result<FramePicture<'a>> {
    let frame_picture = self.inner.picture_from_frame(&frame.inner)?;

    Ok(FramePicture {
      picture: PictureBitmap {
        inner: frame_picture.into_bitmap(),
      },
      _frame: std::marker::PhantomData,
    })
  }

  /// Fills a still picture (from `StageCanvas::create_still`) with the
  /// contents of a captured frame, scaling the frame to the still's size
  /// on the GPU.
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
  ) -> crate::Result<()> {
    self.inner.copy_frame_into_still(&frame.inner, &still.inner)
  }
}
