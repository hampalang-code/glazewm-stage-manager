use std::{
  sync::{Arc, Mutex, Once},
  time::{Duration, Instant},
};

use windows::{
  core::{ComInterface, IInspectable, RuntimeName, HSTRING},
  Foundation::{AsyncStatus, EventRegistrationToken, TypedEventHandler},
  Graphics::{
    Capture::{
      Direct3D11CaptureFrame, Direct3D11CaptureFramePool,
      GraphicsCaptureAccess, GraphicsCaptureAccessKind,
      GraphicsCaptureItem, GraphicsCaptureSession,
    },
    DirectX::DirectXPixelFormat,
    SizeInt32,
  },
  Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus,
  Win32::{
    Foundation::HWND,
    Graphics::Direct3D11::ID3D11Texture2D,
    System::{
      Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ},
      WinRT::{
        Graphics::Capture::IGraphicsCaptureItemInterop,
        RoGetActivationFactory,
      },
    },
  },
};

use super::stage_canvas::{
  bitmap_properties, PictureBitmap, StageD3DDevice,
};
use crate::Error;

/// The oldest Windows build the strip supports: Windows 10 version 2004
/// (19041), the first build with `WDA_EXCLUDEFROMCAPTURE`. Windows
/// Graphics Capture itself exists since Windows 10 1803 (17134); its
/// availability is checked at runtime too
/// (`GraphicsCaptureSession::IsSupported`).
const MINIMUM_CAPTURE_BUILD: u32 = 19041;

/// The first Windows build with borderless window capture
/// (`GraphicsCaptureAccess` / `SetIsBorderRequired`): 20348 (Windows 10
/// version 2104, i.e. Windows Server 2022 / Windows 11). Consumer
/// Windows 10 (19041–19045) has no `IGraphicsCaptureSession3`, so its
/// capture indicator border cannot be disabled.
const MINIMUM_BORDERLESS_BUILD: u32 = 20348;

/// Whether the OS build number is supported by the strip
/// ([`MINIMUM_CAPTURE_BUILD`]).
pub(crate) fn is_supported_build(build_number: u32) -> bool {
  build_number >= MINIMUM_CAPTURE_BUILD
}

/// Whether the OS build number has borderless window capture
/// ([`MINIMUM_BORDERLESS_BUILD`]).
pub(crate) fn borderless_supported_build(build_number: u32) -> bool {
  build_number >= MINIMUM_BORDERLESS_BUILD
}

/// The registry path holding the real OS build number.
const CURRENT_VERSION_KEY: &str =
  "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";

/// Reads the real OS build number from the registry.
fn current_build_number() -> Option<u32> {
  let mut build = [0u16; 16];
  #[allow(clippy::cast_possible_truncation)] // The buffer size is tiny.
  let mut build_size = (build.len() * std::mem::size_of::<u16>()) as u32;

  // SAFETY: Output buffer and size pointer are correctly initialized; the
  // value is a null-terminated REG_SZ copied into `build`.
  let result = unsafe {
    RegGetValueW(
      HKEY_LOCAL_MACHINE,
      &HSTRING::from(CURRENT_VERSION_KEY),
      &HSTRING::from("CurrentBuildNumber"),
      RRF_RT_REG_SZ,
      None,
      Some(build.as_mut_ptr().cast()),
      Some(&raw mut build_size),
    )
  };

  if result.is_err() {
    tracing::warn!("Failed to read the Windows build number: {result:?}");
    return None;
  }

  #[allow(clippy::cast_possible_truncation)] // The size fits in `usize`.
  let len =
    (build_size as usize / std::mem::size_of::<u16>()).saturating_sub(1);

  String::from_utf16(&build[..len])
    .map_err(|err| tracing::warn!("Invalid build number string: {err}"))
    .and_then(|build| {
      build
        .trim()
        .parse::<u32>()
        .map_err(|err| tracing::warn!("Invalid build number: {err}"))
    })
    .ok()
}

/// Whether Windows Graphics Capture is available on this OS: Windows 10
/// version 2004 (build 19041) or newer, and the OS reports capture as
/// supported (`GraphicsCaptureSession::IsSupported`).
///
/// The build number is read from the registry: the version APIs report
/// faked values to binaries without an OS-version manifest.
/// `IsSupported` needs `WinRT` on the calling thread; where it cannot be
/// queried (the WM thread has no COM apartment), the build number alone
/// decides.
///
/// # Platform-specific
///
/// This function is only available on Windows.
pub(crate) fn is_supported() -> bool {
  current_build_number().is_some_and(is_supported_build)
    && GraphicsCaptureSession::IsSupported().unwrap_or(true)
}

/// Whether borderless window capture exists on this OS build: Windows 10
/// version 2104 (build 20348) / Windows 11 or newer. Consumer Windows 10
/// (19041–19045) has no borderless capture API and always draws the
/// yellow capture indicator border.
///
/// # Platform-specific
///
/// This function is only available on Windows.
pub(crate) fn borderless_supported() -> bool {
  current_build_number().is_some_and(borderless_supported_build)
}

/// Requests borderless (yellow-border-free) window capture permission.
///
/// Resolves the asynchronous `GraphicsCaptureAccess::RequestAccessAsync`
/// request by polling its status, which cannot deadlock the caller's COM
/// apartment (the operation completes on a system thread pool). Requires
/// COM to be initialized on the calling thread (e.g. via `StripComInit` on
/// the strip thread).
///
/// Returns whether borderless capture is available (`true` when the
/// request was granted; `false` when the OS has no borderless capture,
/// e.g. consumer Windows 10, or the user denied it). A warning is logged
/// when borderless capture is not available.
///
/// # Platform-specific
///
/// This function is only available on Windows.
pub(crate) fn request_borderless() -> crate::Result<bool> {
  let operation = match GraphicsCaptureAccess::RequestAccessAsync(
    GraphicsCaptureAccessKind::Borderless,
  ) {
    Ok(operation) => operation,
    Err(err) => {
      tracing::warn!(
        "Borderless window capture is not available on this Windows \
         build (it requires build 20348 or newer); only cloaked live \
         cards are captured: {err}"
      );
      return Ok(false);
    }
  };

  // Poll the (agile) async operation instead of blocking on a completion
  // event so this is safe from any apartment, with a bounded wait.
  let deadline = Instant::now() + Duration::from_secs(2);

  let status = loop {
    let status = operation.Status()?;

    if status != AsyncStatus::Started {
      break status;
    }

    if Instant::now() >= deadline {
      return Err(crate::Error::Platform(
        "Timed out waiting for the capture access request.".to_string(),
      ));
    }

    std::thread::sleep(Duration::from_millis(10));
  };

  let allowed = status == AsyncStatus::Completed
    && operation.GetResults()? == AppCapabilityAccessStatus::Allowed;

  if !allowed {
    tracing::warn!(
      "Borderless window capture was not allowed ({status:?}); only \
       cloaked live cards are captured."
    );
  }

  Ok(allowed)
}

/// The newest captured frame of a window, handed out by
/// [`WindowCaptureSession::latest_frame`].
///
/// Keeps the underlying capture frame and its GPU texture alive while in
/// use; dropping it releases the frame back to the capture pool.
pub(crate) struct CapturedFrame {
  /// The `WinRT` frame; kept alive (never read) so the texture stays
  /// valid.
  #[allow(dead_code)]
  frame: Direct3D11CaptureFrame,
  /// The frame's GPU texture (BGRA), on the canvas device.
  texture: ID3D11Texture2D,
}

// SAFETY: The frame comes from a free-threaded (`CreateFreeThreaded`)
// capture frame pool, and the texture belongs to the multithread-protected
// D3D11 device shared with the canvas; both the WinRT object and the D3D
// interface are free-threaded, so handing the frame from the WGC callback
// thread to the owner thread (and back) is safe.
unsafe impl Send for CapturedFrame {}
unsafe impl Sync for CapturedFrame {}

impl CapturedFrame {
  /// Creates a D2D picture wrapping the frame's GPU surface (zero CPU
  /// copy).
  ///
  /// SAFETY (callers): the returned picture must only be used while `self`
  /// is alive, since it references the frame's surface.
  pub(crate) fn create_bitmap(
    &self,
    context: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
  ) -> crate::Result<PictureBitmap> {
    // SAFETY: The frame texture supports D2D interop
    // (`BIND_SHADER_RESOURCE` on the WGC side) and stays alive as long as
    // this frame is not dropped.
    let surface: windows::Win32::Graphics::Dxgi::IDXGISurface =
      self.texture.cast().map_err(|_| {
        Error::Platform(
          "Failed to cast the captured frame texture to `IDXGISurface`."
            .to_string(),
        )
      })?;

    let properties = bitmap_properties(
      windows::Win32::Graphics::Direct2D::D2D1_BITMAP_OPTIONS_NONE,
    );

    // SAFETY: `surface` is a valid DXGI surface and `properties` outlives
    // the call.
    let bitmap = unsafe {
      context.CreateBitmapFromDxgiSurface(
        &surface,
        Some(std::ptr::from_ref(&properties)),
      )
    }?;

    Ok(PictureBitmap::new(bitmap.cast()?, None))
  }
}

/// A live window capture session backed by Windows Graphics Capture.
///
/// Created, polled and closed on the owner thread (the strip thread). New
/// frames arrive on a WGC thread: the `FrameArrived` handler immediately
/// retrieves the newest frame into an internal slot and invokes the
/// caller-provided `on_frame` callback so the owner can wake its own frame
/// loop; `latest_frame` then hands the frame out without blocking.
///
/// The frame pool is created free-threaded with one BGRA buffer. Window
/// resizes are delivered automatically through the frames' content size
/// (the pool is deliberately not recreated, which would hang on this OS
/// build while a handler is registered).
///
/// Each session started with `borderless` disables the Windows Graphics
/// Capture indicator border with `SetIsBorderRequired(false)` before it
/// starts (the borderless capability itself is requested once per
/// process by `request_borderless`). If disabling fails, a warning is
/// logged once and the session keeps capturing with the border visible.
/// Without borderless capture (consumer Windows 10) the caller only
/// captures cloaked live cards, whose border is not visible on screen,
/// and passes `borderless = false` so the session does not attempt to
/// disable it.
///
/// No policy lives here: the caller decides which windows to capture.
pub(crate) struct WindowCaptureSession {
  pool: Direct3D11CaptureFramePool,
  session: GraphicsCaptureSession,
  token: Mutex<Option<EventRegistrationToken>>,
  /// The newest frame, stored by the WGC callback thread and taken by the
  /// owner via `latest_frame`.
  slot: Arc<Mutex<Option<CapturedFrame>>>,
}

impl WindowCaptureSession {
  /// Starts capturing `hwnd` on the given canvas device.
  ///
  /// `on_frame` is invoked on a WGC thread whenever a new frame is
  /// available; it should be cheap (e.g. post a message to the strip
  /// window) and must not call back into this session.
  pub(crate) fn start(
    hwnd: isize,
    device: &StageD3DDevice,
    on_frame: Box<dyn Fn() + Send + Sync>,
    borderless: bool,
  ) -> crate::Result<Self> {
    // `GraphicsCaptureItem` cannot be created for windows with
    // `WS_EX_TOOLWINDOW`/`WS_EX_NOACTIVATE` on this OS build
    // (`0x8002802B Element not found`); surface that as an error.
    // SAFETY: The class name is a valid WinRT class name for the interop
    // factory and COM is initialized on the calling thread.
    let interop: IGraphicsCaptureItemInterop = unsafe {
      RoGetActivationFactory::<IGraphicsCaptureItemInterop>(
        &HSTRING::from(GraphicsCaptureItem::NAME),
      )
    }
    .map_err(|err| {
      Error::Platform(format!(
        "Failed to activate the capture item interop factory: {err}",
      ))
    })?;

    // SAFETY: `hwnd` is a valid window handle and `interop` a valid
    // factory.
    let item: GraphicsCaptureItem =
      unsafe { interop.CreateForWindow(HWND(hwnd)) }.map_err(|err| {
        Error::Platform(format!(
          "Failed to create a capture item for the window: {err}",
        ))
      })?;

    let size = item.Size()?;
    let size = SizeInt32 {
      Width: size.Width.max(1),
      Height: size.Height.max(1),
    };

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
      device.winrt_device(),
      DirectXPixelFormat::B8G8R8A8UIntNormalized,
      1,
      size,
    )?;

    let slot: Arc<Mutex<Option<CapturedFrame>>> =
      Arc::new(Mutex::new(None));
    let slot_for_handler = Arc::clone(&slot);

    let handler = TypedEventHandler::new(
      move |pool: &Option<Direct3D11CaptureFramePool>,
            _args: &Option<IInspectable>| {
        let Some(pool) = pool.as_ref() else {
          return Ok(());
        };

        // One `TryGetNextFrame` per `FrameArrived` event: on this OS build
        // it blocks when the pool is empty, so a drain loop would
        // deadlock.
        let frame = match pool.TryGetNextFrame() {
          Ok(frame) => frame,
          Err(err) => {
            tracing::debug!("Strip capture TryGetNextFrame failed: {err}");
            return Ok(());
          }
        };

        let surface = match frame.Surface() {
          Ok(surface) => surface,
          Err(err) => {
            tracing::warn!("Strip capture Surface failed: {err}");
            return Ok(());
          }
        };

        let texture = match frame_texture(&surface) {
          Ok(texture) => texture,
          Err(err) => {
            tracing::warn!("Strip capture frame texture failed: {err}");
            return Ok(());
          }
        };

        let captured = CapturedFrame { frame, texture };

        // Replace the newest frame; dropping the previous frame releases
        // it back to the pool. The lock is never held across `on_frame`.
        if let Ok(mut latest) = slot_for_handler.lock() {
          *latest = Some(captured);
        }

        // SAFETY: `on_frame` is a plain caller closure; no locks are held.
        // The `TypedEventHandler` thunk invokes the closure without unwind
        // protection; a panic in the caller's closure would unwind across
        // the `extern "system"` boundary and abort the process. Contain it
        // here instead.
        if let Err(panic) =
          std::panic::catch_unwind(std::panic::AssertUnwindSafe(&on_frame))
        {
          tracing::error!(
            "The stage strip capture wake callback panicked: {panic:?}"
          );
        }

        Ok(())
      },
    );

    let token = pool.FrameArrived(&handler)?;
    let session = pool.CreateCaptureSession(&item)?;

    // Disable the yellow capture indicator border per session. The
    // process-wide borderless capability is requested once by the caller
    // (`request_borderless`); when the capability is denied or the
    // property is unsupported, capture still works and the border stays.
    // Without borderless capture the caller only captures cloaked live
    // cards, whose border is not visible on screen, so there is nothing
    // to disable.
    if borderless {
      if let Err(err) = session.SetIsBorderRequired(false) {
        static BORDER_WARNED: Once = Once::new();

        BORDER_WARNED.call_once(|| {
          tracing::warn!(
            "Could not disable the Windows Graphics Capture border; the \
             capture indicator border stays visible: {err}"
          );
        });
      }
    }

    session.StartCapture()?;

    Ok(Self {
      pool,
      session,
      token: Mutex::new(Some(token)),
      slot,
    })
  }

  /// Takes the newest captured frame, if any, without blocking.
  ///
  /// The returned [`CapturedFrame`] keeps the frame alive while in use;
  /// drop it (e.g. after drawing) to release it back to the capture pool.
  #[must_use]
  pub(crate) fn latest_frame(&self) -> Option<CapturedFrame> {
    self.slot.lock().ok()?.take()
  }

  /// Stops the capture session and removes the frame handler.
  ///
  /// Bounded and safe to call twice (also runs on `Drop`).
  pub(crate) fn close(&self) {
    // Stop deliveries first so the pool can be closed while no new handler
    // invocations are scheduled; the removal waits for an in-flight
    // handler (bounded, as the handler never blocks).
    let _ = self.session.Close();

    if let Some(token) = self.token.lock().ok().and_then(|mut t| t.take())
    {
      let _ = self.pool.RemoveFrameArrived(token);
    }

    let _ = self.pool.Close();
  }
}

impl Drop for WindowCaptureSession {
  fn drop(&mut self) {
    self.close();
  }
}

/// Gets the D3D11 texture behind a captured frame surface.
fn frame_texture(
  surface: &windows::Graphics::DirectX::Direct3D11::IDirect3DSurface,
) -> windows::core::Result<ID3D11Texture2D> {
  let access: windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess =
    surface.cast()?;

  // SAFETY: `access` is a valid interop interface wrapping the surface.
  unsafe { access.GetInterface::<ID3D11Texture2D>() }
}

#[cfg(test)]
mod tests {
  use super::{borderless_supported_build, is_supported_build};

  /// The strip supports Windows 10 version 2004 (build 19041) and newer,
  /// including Windows 11.
  #[test]
  fn supported_builds_start_at_windows_10_2004() {
    assert!(!is_supported_build(18362));
    assert!(!is_supported_build(19040));
    assert!(is_supported_build(19041));
    assert!(is_supported_build(22000));
    assert!(is_supported_build(28000));
  }

  /// Borderless capture exists from build 20348 (Windows 10 version 2104,
  /// i.e. Windows Server 2022 / Windows 11) on; consumer Windows 10
  /// (builds 19041–19045) has no borderless capture API.
  #[test]
  fn borderless_capture_starts_at_build_20348() {
    assert!(!borderless_supported_build(19041));
    assert!(!borderless_supported_build(19045));
    assert!(!borderless_supported_build(20347));
    assert!(borderless_supported_build(20348));
    assert!(borderless_supported_build(22000));
    assert!(borderless_supported_build(28000));
  }
}
