use std::{cell::Cell, mem::ManuallyDrop};

use windows::{
  core::{w, ComInterface, IInspectable},
  Foundation::Numerics::Matrix3x2,
  Graphics::DirectX::Direct3D11::IDirect3DDevice,
  Win32::{
    Foundation::{COLORREF, D2DERR_RECREATE_TARGET, HWND, RECT},
    Graphics::{
      Direct2D::{
        CLSID_D2D1GaussianBlur,
        Common::{
          D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
          D2D1_COMPOSITE_MODE_SOURCE_OVER, D2D1_PIXEL_FORMAT,
          D2D_MATRIX_4X4_F, D2D_MATRIX_4X4_F_0, D2D_POINT_2F, D2D_RECT_F,
          D2D_SIZE_U,
        },
        D2D1CreateFactory, ID2D1Bitmap, ID2D1Bitmap1, ID2D1DeviceContext,
        ID2D1Effect, ID2D1Factory1, ID2D1Geometry, ID2D1Image, ID2D1Layer,
        ID2D1RoundedRectangleGeometry, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_OPTIONS,
        D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET,
        D2D1_BITMAP_PROPERTIES, D2D1_BITMAP_PROPERTIES1,
        D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_NONE,
        D2D1_FACTORY_TYPE_SINGLE_THREADED,
        D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION,
        D2D1_INTERPOLATION_MODE_LINEAR, D2D1_LAYER_OPTIONS_NONE,
        D2D1_LAYER_PARAMETERS, D2D1_PROPERTY_TYPE_FLOAT,
        D2D1_ROUNDED_RECT,
      },
      Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_11_1,
      },
      Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
        ID3D11Multithread, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
        D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT,
      },
      DirectComposition::{
        DCompositionCreateDevice, IDCompositionDevice,
        IDCompositionTarget, IDCompositionVisual,
      },
      DirectWrite::{
        DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
        IDWriteTextLayout, DWRITE_FACTORY_TYPE_SHARED,
        DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT,
        DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_TEXT_ALIGNMENT_TRAILING,
      },
      Dxgi::{
        Common::{
          DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM,
          DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
        },
        CreateDXGIFactory1, IDXGIDevice, IDXGIFactory2, IDXGISurface,
        IDXGISwapChain1, DXGI_ERROR_DEVICE_REMOVED,
        DXGI_ERROR_DEVICE_RESET, DXGI_SCALING_STRETCH,
        DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        DXGI_USAGE_RENDER_TARGET_OUTPUT,
      },
      Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC,
        DeleteObject, DrawTextW, GdiFlush, SelectObject, SetBkMode,
        SetTextColor, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, DEFAULT_CHARSET, DIB_RGB_COLORS, DRAW_TEXT_FORMAT,
        DT_CENTER, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, HBITMAP,
        HFONT, HGDIOBJ, TRANSPARENT,
      },
      Imaging::{CLSID_WICImagingFactory, IWICImagingFactory},
    },
    System::{
      Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
      Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW,
        QueryServiceStatusEx, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS_PROCESS,
      },
      WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice,
    },
    UI::WindowsAndMessaging::HICON,
  },
};

use super::{com::ComMta, stage_capture::CapturedFrame};
use crate::{
  CanvasColor, CanvasRect, CanvasRoundedRect, CanvasTextAlign,
  CanvasTransform,
};

/// Direct3D 11 device shared between the canvas and capture sessions.
///
/// `Send`/`Sync` are safe: the device is created with multithread
/// protection enabled, and D3D11 interfaces are free-threaded by design.
#[derive(Clone)]
pub(crate) struct StageD3DDevice {
  // The accessors are consumed by the capture module
  // (`WindowCaptureSession`).
  #[allow(dead_code)]
  d3d_device: ID3D11Device,
  #[allow(dead_code)]
  winrt_device: IDirect3DDevice,
}

// SAFETY: `ID3D11Device` is free-threaded and created with
// `SetMultithreadProtected(true)`; `IDirect3DDevice` is an agile `WinRT`
// wrapper over the same device.
unsafe impl Send for StageD3DDevice {}
unsafe impl Sync for StageD3DDevice {}

impl StageD3DDevice {
  /// Gets the underlying D3D11 device.
  #[must_use]
  #[allow(dead_code)] // Used by the capture module.
  pub(crate) fn d3d_device(&self) -> &ID3D11Device {
    &self.d3d_device
  }

  /// Gets the `WinRT` device wrapper used by Windows Graphics Capture
  /// frame pools.
  #[must_use]
  #[allow(dead_code)] // Used by the capture module.
  pub(crate) fn winrt_device(&self) -> &IDirect3DDevice {
    &self.winrt_device
  }
}

/// A picture that can be drawn on a [`StageCanvasFrame`].
///
/// Backed by either a still GPU texture (`create_still`), a WIC-decoded
/// icon (`picture_from_icon`), or a live capture frame surface (see the
/// capture methods on `wm_platform::StageCanvas`).
pub(crate) struct PictureBitmap {
  bitmap: ID2D1Bitmap,
  /// Set when this picture owns a D3D texture fillable via
  /// `copy_frame_into_still`.
  #[allow(dead_code)] // Read via `still_texture` by the capture module.
  still_texture: Option<ID3D11Texture2D>,
}

impl PictureBitmap {
  /// Creates a picture from a D2D bitmap with an optional backing texture.
  #[must_use]
  pub(crate) fn new(
    bitmap: ID2D1Bitmap,
    still_texture: Option<ID3D11Texture2D>,
  ) -> Self {
    Self {
      bitmap,
      still_texture,
    }
  }

  /// Gets the underlying D2D bitmap.
  #[must_use]
  pub(crate) fn bitmap(&self) -> &ID2D1Bitmap {
    &self.bitmap
  }

  /// Gets the backing D3D texture for still pictures.
  #[must_use]
  #[allow(dead_code)] // Used by the capture module.
  pub(crate) fn still_texture(&self) -> Option<&ID3D11Texture2D> {
    self.still_texture.as_ref()
  }
}

/// GPU canvas bound to a strip window.
///
/// Owns a D3D11 device (BGRA support, multithread protection), a
/// premultiplied-alpha flip-sequential composition swap chain, a D2D 1.1
/// device context, a `DirectComposition` device/target/visual, and a
/// `DirectWrite` factory.
///
/// All methods must be called on the thread that created the canvas (the
/// strip thread), with COM initialized (see `wm_platform::StripComInit`).
pub(crate) struct StageCanvas {
  dpi: f32,
  width: u32,
  height: u32,
  in_frame: bool,

  d3d_device: ID3D11Device,
  d3d_context: ID3D11DeviceContext,
  winrt_device: IDirect3DDevice,
  swap_chain: IDXGISwapChain1,
  dcomp_device: IDCompositionDevice,
  // The target and visual are never read, but they must be kept alive:
  // dropping them unbinds the composition content from the window.
  #[allow(dead_code)]
  dcomp_target: IDCompositionTarget,
  #[allow(dead_code)]
  dcomp_visual: IDCompositionVisual,
  d2d_factory: ID2D1Factory1,
  d2d_context: ID2D1DeviceContext,
  target_bitmap: Option<ID2D1Bitmap1>,
  layer: ID2D1Layer,
  dwrite_factory: IDWriteFactory,
  /// `IDWriteTextFormat` cache, keyed by font size in pixels.
  text_formats: Vec<(f32, IDWriteTextFormat)>,
  /// Backend used by `draw_text` (see `TextBackend`).
  text_backend: TextBackend,
}

/// How `draw_text` renders glyphs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextBackend {
  /// DirectWrite (system UI font with per-run fallback, including CJK).
  DirectWrite,
  /// GDI fallback for machines where DirectWrite glyph rendering blocks
  /// (the font cache service is disabled and cannot be demand-started).
  Gdi,
}

impl StageCanvas {
  /// Creates a canvas for the given window handle with the given size, in
  /// physical pixels.
  ///
  /// `dpi` is exposed to the caller via `dpi()`; drawing itself is in
  /// physical pixels (the D2D context DPI is fixed at 96 so DIPs match
  /// physical pixels).
  pub(crate) fn new(
    hwnd: isize,
    width: u32,
    height: u32,
    dpi: f32,
  ) -> crate::Result<Self> {
    // The caller normally holds a `ComMta` (via `StripComInit`) on this
    // thread already; this is a cheap no-op in that case.
    let _com_scope = ComMta::new()?;

    let (d3d_device, d3d_context) = create_d3d_device()?;

    // The same device later backs capture frame pools, so it must be
    // usable from the WGC callback thread.
    let multithread: ID3D11Multithread =
      d3d_device.cast().map_err(|_| {
        crate::Error::Platform(
          "Failed to query `ID3D11Multithread` on the canvas device."
            .to_string(),
        )
      })?;

    // SAFETY: `multithread` is a valid interface queried above.
    unsafe { multithread.SetMultithreadProtected(true) };

    let dxgi_device: IDXGIDevice = d3d_device.cast().map_err(|_| {
      crate::Error::Platform(
        "Failed to cast canvas device to `IDXGIDevice`.".to_string(),
      )
    })?;

    let winrt_device: IDirect3DDevice = {
      let inspectable: IInspectable =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }?;

      inspectable.cast().map_err(|_| {
        crate::Error::Platform(
          "Failed to cast the WinRT wrapper for the canvas device."
            .to_string(),
        )
      })?
    };

    let dxgi_factory: IDXGIFactory2 = unsafe { CreateDXGIFactory1() }
      .map_err(|_| {
        crate::Error::Platform(
          "Failed to create DXGI factory for the strip canvas."
            .to_string(),
        )
      })?;

    let swap_chain = unsafe {
      dxgi_factory.CreateSwapChainForComposition(
        &d3d_device,
        &swap_chain_desc(width, height),
        None,
      )
    }?;

    let dcomp_device: IDCompositionDevice =
      unsafe { DCompositionCreateDevice(&dxgi_device) }?;
    let dcomp_target =
      unsafe { dcomp_device.CreateTargetForHwnd(HWND(hwnd), true) }?;
    let dcomp_visual = unsafe { dcomp_device.CreateVisual() }?;

    // SAFETY: All interfaces were created above and are used in dependency
    // order (content, root, commit).
    unsafe {
      dcomp_visual.SetContent(&swap_chain)?;
      dcomp_target.SetRoot(&dcomp_visual)?;
      dcomp_device.Commit()?;
    }

    let d2d_factory: ID2D1Factory1 = unsafe {
      D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
    }?;
    let d2d_device = unsafe { d2d_factory.CreateDevice(&dxgi_device) }?;
    let d2d_context = unsafe {
      d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
    }?;

    // Physical-pixel drawing: with a DPI of 96, one D2D DIP is one
    // physical pixel.
    unsafe { d2d_context.SetDpi(96.0, 96.0) };

    let target_bitmap = create_target_bitmap(&d2d_context, &swap_chain)?;

    let target_image: ID2D1Image = target_bitmap.cast().map_err(|_| {
      crate::Error::Platform(
        "Failed to cast the canvas target bitmap for drawing.".to_string(),
      )
    })?;

    // SAFETY: `target_bitmap` wraps the swap chain's back buffer.
    unsafe { d2d_context.SetTarget(&target_image) };

    let layer = unsafe { d2d_context.CreateLayer(None) }?;

    let dwrite_factory: IDWriteFactory =
      unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }?;

    let canvas = Self {
      dpi,
      width,
      height,
      in_frame: false,
      d3d_device,
      d3d_context,
      winrt_device,
      swap_chain,
      dcomp_device,
      dcomp_target,
      dcomp_visual,
      d2d_factory,
      d2d_context,
      target_bitmap: Some(target_bitmap),
      layer,
      dwrite_factory,
      text_formats: Vec::new(),
      text_backend: select_text_backend(),
    };

    // Present once so the window shows transparent content instead of an
    // undefined buffer before the first frame.
    canvas.present()?;
    Ok(canvas)
  }

  /// Resizes the canvas backing buffers to the given size, in physical
  /// pixels.
  ///
  /// Must not be called while a frame is open (`begin`).
  ///
  /// # Errors
  ///
  /// Returns [`crate::Error::DeviceLost`] when the GPU device was removed
  /// or reset; the caller should then rebuild the canvas.
  pub(crate) fn resize(
    &mut self,
    width: u32,
    height: u32,
  ) -> crate::Result<()> {
    if width == self.width && height == self.height {
      return Ok(());
    }

    if self.in_frame {
      return Err(crate::Error::Platform(
        "Cannot resize the strip canvas while a frame is open."
          .to_string(),
      ));
    }

    // Release the back buffer reference before resizing the swap chain.
    self.target_bitmap = None;

    // SAFETY: No frames are open and no bitmap holds a buffer reference.
    unsafe {
      self.swap_chain.ResizeBuffers(
        0,
        width,
        height,
        DXGI_FORMAT_UNKNOWN,
        0,
      )
    }
    .map_err(map_device_lost)?;

    let target_bitmap =
      create_target_bitmap(&self.d2d_context, &self.swap_chain)?;

    let target_image: ID2D1Image = target_bitmap.cast().map_err(|_| {
      crate::Error::Platform(
        "Failed to cast the canvas target bitmap for drawing.".to_string(),
      )
    })?;

    // SAFETY: `target_bitmap` wraps the swap chain's new back buffer.
    unsafe { self.d2d_context.SetTarget(&target_image) };
    self.target_bitmap = Some(target_bitmap);
    self.width = width;
    self.height = height;

    unsafe { self.dcomp_device.Commit() }.map_err(map_device_lost)?;
    Ok(())
  }

  /// Starts a frame on the back buffer.
  ///
  /// All drawing happens on the returned `StageCanvasFrame`; finish it
  /// with `end_and_present`. Dropping the frame without finishing abandons
  /// the drawing operations.
  pub(crate) fn begin(&mut self) -> crate::Result<StageCanvasFrame<'_>> {
    if self.in_frame {
      return Err(crate::Error::Platform(
        "The strip canvas already has an open frame.".to_string(),
      ));
    }

    self.in_frame = true;
    // SAFETY: Marks the D2D context as mid-frame; balanced by `EndDraw` in
    // `end_and_present` or by this frame's `Drop`.
    unsafe { self.d2d_context.BeginDraw() };

    Ok(StageCanvasFrame {
      canvas: self,
      ended: Cell::new(false),
    })
  }

  /// Gets a handle to the canvas's D3D device, for capture sessions that
  /// must share it.
  #[must_use]
  pub(crate) fn d3d_device(&self) -> StageD3DDevice {
    StageD3DDevice {
      d3d_device: self.d3d_device.clone(),
      winrt_device: self.winrt_device.clone(),
    }
  }

  /// Gets the DPI value the canvas was created with.
  #[must_use]
  pub(crate) fn dpi(&self) -> f32 {
    self.dpi
  }

  /// Creates a card-sized still picture backed by its own GPU texture
  /// (`BIND_SHADER_RESOURCE | BIND_RENDER_TARGET`).
  ///
  /// The caller fills it once with `copy_frame_into_still`.
  pub(crate) fn create_still(
    &self,
    width: u32,
    height: u32,
  ) -> crate::Result<PictureBitmap> {
    let desc = D3D11_TEXTURE2D_DESC {
      Width: width,
      Height: height,
      MipLevels: 1,
      ArraySize: 1,
      Format: DXGI_FORMAT_B8G8R8A8_UNORM,
      SampleDesc: DXGI_SAMPLE_DESC {
        Count: 1,
        Quality: 0,
      },
      Usage: D3D11_USAGE_DEFAULT,
      // `BIND_SHADER_RESOURCE` is required for D2D interop with this
      // texture; without it `CreateBitmapFromDxgiSurface` can block.
      BindFlags: (D3D11_BIND_SHADER_RESOURCE.0
        | D3D11_BIND_RENDER_TARGET.0) as u32,
      CPUAccessFlags: 0,
      MiscFlags: 0,
    };

    let mut texture: Option<ID3D11Texture2D> = None;

    // SAFETY: Out-parameters are correctly initialized.
    unsafe {
      self.d3d_device.CreateTexture2D(
        std::ptr::from_ref(&desc),
        None,
        Some(std::ptr::from_mut(&mut texture)),
      )
    }?;

    let texture = texture.ok_or_else(|| {
      crate::Error::Platform(
        "The canvas device returned no still texture.".to_string(),
      )
    })?;

    let surface: IDXGISurface = texture.cast().map_err(|_| {
      crate::Error::Platform(
        "Failed to cast the still texture to `IDXGISurface`.".to_string(),
      )
    })?;

    // `TARGET` only: the still is drawn to in `copy_frame_into_still` and
    // drawn from in `draw_picture` (`CANNOT_DRAW` would forbid the
    // latter).
    let properties = bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET);

    let bitmap = unsafe {
      self.d2d_context.CreateBitmapFromDxgiSurface(
        &surface,
        Some(std::ptr::from_ref(&properties)),
      )
    }?;

    Ok(PictureBitmap::new(bitmap.cast()?, Some(texture)))
  }

  /// Creates a picture from an `HICON` handle (e.g. an app icon for a
  /// placeholder card).
  pub(crate) fn picture_from_icon(
    &self,
    hicon: isize,
  ) -> crate::Result<PictureBitmap> {
    let wic_factory: IWICImagingFactory = unsafe {
      CoCreateInstance(
        &CLSID_WICImagingFactory,
        None,
        CLSCTX_INPROC_SERVER,
      )
    }?;

    // SAFETY: `hicon` is a caller-provided icon handle.
    let wic_bitmap =
      unsafe { wic_factory.CreateBitmapFromHICON(HICON(hicon)) }?;

    let bitmap = unsafe {
      self.d2d_context.CreateBitmapFromWicBitmap(
        &wic_bitmap,
        Some(&D2D1_BITMAP_PROPERTIES {
          pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
          },
          dpiX: 96.0,
          dpiY: 96.0,
        }),
      )
    }?;

    Ok(PictureBitmap::new(bitmap, None))
  }

  /// Commits `DirectComposition` state and presents the back buffer.
  fn present(&self) -> crate::Result<()> {
    unsafe { self.dcomp_device.Commit() }.map_err(map_device_lost)?;

    // SAFETY: Presenting the composition swap chain bound above.
    unsafe { self.swap_chain.Present(1, 0) }
      .ok()
      .map_err(map_device_lost)
  }

  /// Ends the current frame and presents it.
  fn end_frame(&mut self) -> crate::Result<()> {
    self.in_frame = false;

    // SAFETY: Balances `BeginDraw` from `begin`.
    unsafe { self.d2d_context.EndDraw(None, None) }
      .map_err(map_device_lost)?;

    unsafe { self.dcomp_device.Commit() }.map_err(map_device_lost)?;

    // SAFETY: Presenting the composition swap chain bound above.
    unsafe { self.swap_chain.Present(1, 0) }
      .ok()
      .map_err(map_device_lost)
  }

  /// Gets a cached `IDWriteTextFormat` for the given font size, creating
  /// it on first use.
  fn text_format(
    &mut self,
    font_size_px: f32,
  ) -> crate::Result<IDWriteTextFormat> {
    // Exact equality is intended: the cache is keyed by the exact font
    // size value passed by the caller.
    #[allow(clippy::float_cmp)]
    if let Some((_, format)) = self
      .text_formats
      .iter()
      .find(|(size, _)| *size == font_size_px)
    {
      return Ok(format.clone());
    }

    let format = unsafe {
      self.dwrite_factory.CreateTextFormat(
        w!("Segoe UI"),
        None,
        DWRITE_FONT_WEIGHT_NORMAL,
        DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL,
        font_size_px,
        w!("en-US"),
      )
    }?;

    self.text_formats.push((font_size_px, format.clone()));
    Ok(format)
  }

  /// Creates a picture directly from a captured frame's GPU surface (zero
  /// CPU copy).
  ///
  /// The returned picture must only be used while `frame` is alive.
  pub(crate) fn picture_from_frame(
    &self,
    frame: &CapturedFrame,
  ) -> crate::Result<PictureBitmap> {
    frame.create_bitmap(&self.d2d_context)
  }

  /// Fills a still picture with the contents of a captured frame, scaling
  /// the frame to the still's size on the GPU.
  ///
  /// Must not be called while a frame is open (`begin`).
  pub(crate) fn copy_frame_into_still(
    &self,
    frame: &CapturedFrame,
    still: &PictureBitmap,
  ) -> crate::Result<()> {
    let Some(texture) = still.still_texture() else {
      return Err(crate::Error::Platform(
        "Cannot copy a frame into a picture that is not a still."
          .to_string(),
      ));
    };

    if self.in_frame {
      return Err(crate::Error::Platform(
        "Cannot copy a frame into a still while a canvas frame is open."
          .to_string(),
      ));
    }

    let mut texture_desc = D3D11_TEXTURE2D_DESC::default();

    // SAFETY: `texture_desc` is a valid output structure.
    unsafe { texture.GetDesc(&raw mut texture_desc) };

    // SAFETY: The frame stays alive for the duration of this call, and the
    // wrapping bitmap is dropped before this function returns.
    let frame_bitmap = frame.create_bitmap(&self.d2d_context)?;

    let still_image: ID2D1Image = still.bitmap().cast().map_err(|_| {
      crate::Error::Platform(
        "Failed to cast the still picture for the frame copy.".to_string(),
      )
    })?;

    let dest_rect = D2D_RECT_F {
      left: 0.0,
      top: 0.0,
      #[allow(clippy::cast_precision_loss)] // Texture sizes fit well within `f32` precision.
      right: texture_desc.Width as f32,
      #[allow(clippy::cast_precision_loss)] // Texture sizes fit well within `f32` precision.
      bottom: texture_desc.Height as f32,
    };

    // SAFETY: `still_image` is a render-target-capable bitmap (still
    // textures are created with `BIND_RENDER_TARGET`), and the original
    // target is restored below.
    unsafe {
      self.d2d_context.SetTarget(&still_image);
      self.d2d_context.BeginDraw();
      self.d2d_context.DrawBitmap(
        frame_bitmap.bitmap(),
        Some(std::ptr::from_ref(&dest_rect)),
        1.0,
        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
        None,
      );
    }

    let end_result = unsafe { self.d2d_context.EndDraw(None, None) };

    if let Some(previous) = self.target_bitmap.as_ref() {
      let previous_image: ID2D1Image = previous.cast().map_err(|_| {
        crate::Error::Platform(
          "Failed to restore the canvas target after the frame copy."
            .to_string(),
        )
      })?;

      // SAFETY: `previous_image` wraps the canvas back buffer.
      unsafe { self.d2d_context.SetTarget(&previous_image) };
    }

    end_result.map_err(map_device_lost)?;
    Ok(())
  }
}

impl Drop for StageCanvas {
  fn drop(&mut self) {
    if self.in_frame {
      self.in_frame = false;

      // SAFETY: Abandons the open frame so the device context is not left
      // mid-draw when the canvas is destroyed.
      unsafe {
        let _ = self.d2d_context.EndDraw(None, None);
      }
    }

    // Unbind all GPU state before the device is released.
    // SAFETY: Clearing the immediate context's state is always valid.
    unsafe { self.d3d_context.ClearState() };
  }
}

/// An open drawing frame on a [`StageCanvas`], started by
/// `StageCanvas::begin`.
///
/// All coordinates and sizes are in physical pixels, with premultiplied
/// alpha compositing onto a transparent back buffer.
pub(crate) struct StageCanvasFrame<'a> {
  canvas: &'a mut StageCanvas,
  ended: Cell<bool>,
}

impl StageCanvasFrame<'_> {
  /// Clears the back buffer to fully transparent.
  pub(crate) fn clear(&mut self) {
    let transparent = D2D1_COLOR_F {
      r: 0.0,
      g: 0.0,
      b: 0.0,
      a: 0.0,
    };

    // SAFETY: Valid while a frame is open.
    unsafe {
      self
        .canvas
        .d2d_context
        .Clear(Some(std::ptr::from_ref(&transparent)));
    }
  }

  /// Fills a rounded rectangle with the given RGBA color (straight alpha).
  pub(crate) fn fill_rounded_rect(
    &mut self,
    rect: &CanvasRoundedRect,
    color: CanvasColor,
  ) -> crate::Result<()> {
    let brush = unsafe {
      self
        .canvas
        .d2d_context
        .CreateSolidColorBrush(&to_d2d_color(color), None)
    }?;

    // SAFETY: Valid while a frame is open.
    unsafe {
      self
        .canvas
        .d2d_context
        .FillRoundedRectangle(&to_d2d_rounded_rect(rect), &brush);
    }

    Ok(())
  }

  /// Draws a picture into `dest` with an optional 4x4 perspective
  /// `transform` (e.g. the 22-degree card tilt), `opacity`, and an
  /// optional rounded-rect `clip`.
  pub(crate) fn draw_picture(
    &mut self,
    picture: &PictureBitmap,
    dest: &CanvasRect,
    transform: Option<&CanvasTransform>,
    opacity: f32,
    clip: Option<&CanvasRoundedRect>,
  ) -> crate::Result<()> {
    // SAFETY: The clip layer is popped by its `Drop` before this function
    // returns.
    let _clip = clip
      .map(|rect| ClipLayer::push(&*self.canvas, rect))
      .transpose()?;

    let transform4 = transform.map(to_d2d_matrix);
    let dest_rect = to_d2d_rect(dest);

    // SAFETY: Valid while a frame is open; the picture bitmap stays alive
    // for the duration of the call.
    unsafe {
      self.canvas.d2d_context.DrawBitmap2(
        picture.bitmap(),
        Some(std::ptr::from_ref(&dest_rect)),
        opacity,
        D2D1_INTERPOLATION_MODE_LINEAR,
        None,
        transform4.as_ref().map(std::ptr::from_ref),
      );
    }

    Ok(())
  }

  /// Draws single-line text inside `rect` with the system UI font
  /// (DirectWrite applies per-run font fallback, including CJK glyphs).
  pub(crate) fn draw_text(
    &mut self,
    text: &str,
    rect: &CanvasRect,
    font_size_px: f32,
    color: CanvasColor,
    alignment: CanvasTextAlign,
  ) -> crate::Result<()> {
    match self.canvas.text_backend {
      TextBackend::DirectWrite => self.draw_text_direct_write(
        text,
        rect,
        font_size_px,
        color,
        alignment,
      ),
      TextBackend::Gdi => draw_text_gdi(
        &self.canvas.d2d_context,
        text,
        rect,
        font_size_px,
        color,
        alignment,
      ),
    }
  }

  /// Renders text via DirectWrite.
  fn draw_text_direct_write(
    &mut self,
    text: &str,
    rect: &CanvasRect,
    font_size_px: f32,
    color: CanvasColor,
    alignment: CanvasTextAlign,
  ) -> crate::Result<()> {
    let format = self.canvas.text_format(font_size_px)?;
    let utf16: Vec<u16> = text.encode_utf16().collect();

    let layout: IDWriteTextLayout = unsafe {
      self.canvas.dwrite_factory.CreateTextLayout(
        &utf16,
        &format,
        rect.width(),
        rect.height(),
      )
    }?;

    unsafe { layout.SetTextAlignment(to_dwrite_alignment(alignment))? };

    let brush = unsafe {
      self
        .canvas
        .d2d_context
        .CreateSolidColorBrush(&to_d2d_color(color), None)
    }?;

    // SAFETY: Valid while a frame is open.
    unsafe {
      self.canvas.d2d_context.DrawTextLayout(
        D2D_POINT_2F {
          x: rect.left,
          y: rect.top,
        },
        &layout,
        &brush,
        D2D1_DRAW_TEXT_OPTIONS_NONE,
      );
    }

    Ok(())
  }

  /// Draws a picture with a Gaussian blur (e.g. for faded edge piles) at
  /// the given offset, in physical pixels.
  ///
  /// The picture is drawn at its native size; only the position can be
  /// set.
  pub(crate) fn draw_picture_blurred(
    &mut self,
    picture: &PictureBitmap,
    offset_x: f32,
    offset_y: f32,
    blur_sigma: f32,
  ) -> crate::Result<()> {
    let effect: ID2D1Effect = unsafe {
      self
        .canvas
        .d2d_context
        .CreateEffect(&CLSID_D2D1GaussianBlur)
    }?;

    let sigma_bytes = blur_sigma.to_ne_bytes();

    unsafe {
      effect.SetValue(
        D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
        D2D1_PROPERTY_TYPE_FLOAT,
        &sigma_bytes,
      )?;
    }

    let input_image: ID2D1Image =
      picture.bitmap().cast().map_err(|_| {
        crate::Error::Platform(
          "Failed to cast the picture for the blur effect.".to_string(),
        )
      })?;

    // SAFETY: `input_image` is a valid image reference.
    unsafe { effect.SetInput(0, &input_image, true) };

    let output_image: ID2D1Image =
      unsafe { effect.GetOutput() }.map_err(|_| {
        crate::Error::Platform(
          "Failed to get the blur effect output image.".to_string(),
        )
      })?;

    let offset = D2D_POINT_2F {
      x: offset_x,
      y: offset_y,
    };

    // SAFETY: Valid while a frame is open.
    unsafe {
      self.canvas.d2d_context.DrawImage(
        &output_image,
        Some(std::ptr::from_ref(&offset)),
        None,
        D2D1_INTERPOLATION_MODE_LINEAR,
        D2D1_COMPOSITE_MODE_SOURCE_OVER,
      );
    }

    Ok(())
  }

  /// Ends the frame, commits the `DirectComposition` tree, and presents
  /// the back buffer.
  ///
  /// # Errors
  ///
  /// Returns [`crate::Error::DeviceLost`] when the GPU device was removed
  /// or reset; the caller should then rebuild the canvas.
  pub(crate) fn end_and_present(self) -> crate::Result<()> {
    let result = self.canvas.end_frame();
    self.ended.set(true);
    result
  }
}

impl Drop for StageCanvasFrame<'_> {
  fn drop(&mut self) {
    if !self.ended.get() {
      self.canvas.in_frame = false;

      // SAFETY: Abandons the open frame so the device context is not left
      // mid-draw.
      unsafe {
        let _ = self.canvas.d2d_context.EndDraw(None, None);
      }
    }
  }
}

/// Pushes a rounded-rect clip layer on construction and pops it on drop.
struct ClipLayer<'a> {
  canvas: &'a StageCanvas,
}

impl<'a> ClipLayer<'a> {
  /// Pushes a clip layer bounded by the given rounded rect.
  fn push(
    canvas: &'a StageCanvas,
    rect: &CanvasRoundedRect,
  ) -> crate::Result<Self> {
    let geometry: ID2D1RoundedRectangleGeometry = unsafe {
      canvas
        .d2d_factory
        .CreateRoundedRectangleGeometry(&to_d2d_rounded_rect(rect))
    }?;

    let parameters = D2D1_LAYER_PARAMETERS {
      contentBounds: D2D_RECT_F {
        left: -1_000_000.0,
        top: -1_000_000.0,
        right: 1_000_000.0,
        bottom: 1_000_000.0,
      },
      geometricMask: ManuallyDrop::new(Some(
        geometry.cast::<ID2D1Geometry>().map_err(|_| {
          crate::Error::Platform(
            "Failed to cast the clip geometry for the canvas layer."
              .to_string(),
          )
        })?,
      )),
      maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
      maskTransform: Matrix3x2 {
        M11: 1.0,
        M12: 0.0,
        M21: 0.0,
        M22: 1.0,
        M31: 0.0,
        M32: 0.0,
      },
      opacity: 1.0,
      opacityBrush: ManuallyDrop::new(None),
      layerOptions: D2D1_LAYER_OPTIONS_NONE,
    };

    // SAFETY: `parameters` outlives the push/pop pair and `canvas.layer`
    // is reused only for balanced pushes.
    unsafe {
      canvas
        .d2d_context
        .PushLayer(std::ptr::from_ref(&parameters), &canvas.layer);
    }

    Ok(Self { canvas })
  }
}

impl Drop for ClipLayer<'_> {
  fn drop(&mut self) {
    // SAFETY: Balances `PushLayer` from `push`.
    unsafe { self.canvas.d2d_context.PopLayer() };
  }
}

/// Creates the D3D11 device used by the canvas (hardware, BGRA support)
/// with its immediate context.
fn create_d3d_device() -> crate::Result<(ID3D11Device, ID3D11DeviceContext)>
{
  let mut device: Option<ID3D11Device> = None;
  let mut context: Option<ID3D11DeviceContext> = None;

  // SAFETY: Out-parameters are correctly initialized.
  unsafe {
    D3D11CreateDevice(
      None,
      D3D_DRIVER_TYPE_HARDWARE,
      None,
      D3D11_CREATE_DEVICE_FLAG(D3D11_CREATE_DEVICE_BGRA_SUPPORT.0),
      Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
      D3D11_SDK_VERSION,
      Some(std::ptr::from_mut(&mut device)),
      None,
      Some(std::ptr::from_mut(&mut context)),
    )
  }?;

  let device = device.ok_or_else(|| {
    crate::Error::Platform(
      "Failed to create the canvas D3D device.".to_string(),
    )
  })?;

  let context = context.ok_or_else(|| {
    crate::Error::Platform(
      "Failed to create the canvas D3D device context.".to_string(),
    )
  })?;

  Ok((device, context))
}

/// Creates a D2D bitmap wrapping the swap chain's back buffer.
fn create_target_bitmap(
  context: &ID2D1DeviceContext,
  swap_chain: &IDXGISwapChain1,
) -> crate::Result<ID2D1Bitmap1> {
  let buffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0) }?;
  let surface: IDXGISurface = buffer.cast().map_err(|_| {
    crate::Error::Platform(
      "Failed to cast the canvas back buffer to `IDXGISurface`."
        .to_string(),
    )
  })?;

  let properties = bitmap_properties(
    D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
  );

  // SAFETY: `surface` is a valid DXGI surface and `properties` outlives
  // the call.
  let bitmap = unsafe {
    context.CreateBitmapFromDxgiSurface(
      &surface,
      Some(std::ptr::from_ref(&properties)),
    )
  }?;

  Ok(bitmap)
}

/// Builds the composition swap chain description for the given size.
#[must_use]
fn swap_chain_desc(width: u32, height: u32) -> DXGI_SWAP_CHAIN_DESC1 {
  DXGI_SWAP_CHAIN_DESC1 {
    Width: width,
    Height: height,
    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
    Stereo: false.into(),
    SampleDesc: DXGI_SAMPLE_DESC {
      Count: 1,
      Quality: 0,
    },
    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
    BufferCount: 2,
    Scaling: DXGI_SCALING_STRETCH,
    SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
    Flags: 0,
  }
}

/// Builds D2D bitmap properties for an interop surface, in physical
/// pixels.
#[must_use]
pub(crate) fn bitmap_properties(
  options: D2D1_BITMAP_OPTIONS,
) -> D2D1_BITMAP_PROPERTIES1 {
  D2D1_BITMAP_PROPERTIES1 {
    pixelFormat: D2D1_PIXEL_FORMAT {
      format: DXGI_FORMAT_B8G8R8A8_UNORM,
      alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
    },
    dpiX: 96.0,
    dpiY: 96.0,
    bitmapOptions: options,
    colorContext: ManuallyDrop::new(None),
  }
}

/// Converts a [`CanvasColor`] (straight alpha) to a D2D color.
#[must_use]
fn to_d2d_color(color: CanvasColor) -> D2D1_COLOR_F {
  D2D1_COLOR_F {
    r: color.r,
    g: color.g,
    b: color.b,
    a: color.a,
  }
}

/// Converts a [`CanvasRect`] to a D2D rect.
#[must_use]
fn to_d2d_rect(rect: &CanvasRect) -> D2D_RECT_F {
  D2D_RECT_F {
    left: rect.left,
    top: rect.top,
    right: rect.right,
    bottom: rect.bottom,
  }
}

/// Converts a [`CanvasRoundedRect`] to a D2D rounded rect.
#[must_use]
fn to_d2d_rounded_rect(rect: &CanvasRoundedRect) -> D2D1_ROUNDED_RECT {
  D2D1_ROUNDED_RECT {
    rect: to_d2d_rect(&rect.rect),
    radiusX: rect.radius,
    radiusY: rect.radius,
  }
}

/// Converts a [`CanvasTransform`] to a D2D 4x4 matrix.
#[must_use]
fn to_d2d_matrix(transform: &CanvasTransform) -> D2D_MATRIX_4X4_F {
  D2D_MATRIX_4X4_F {
    Anonymous: D2D_MATRIX_4X4_F_0 {
      m: [
        transform.m11,
        transform.m12,
        transform.m13,
        transform.m14,
        transform.m21,
        transform.m22,
        transform.m23,
        transform.m24,
        transform.m31,
        transform.m32,
        transform.m33,
        transform.m34,
        transform.m41,
        transform.m42,
        transform.m43,
        transform.m44,
      ],
    },
  }
}

/// Converts a [`CanvasTextAlign`] to a DirectWrite alignment.
#[must_use]
fn to_dwrite_alignment(
  alignment: CanvasTextAlign,
) -> DWRITE_TEXT_ALIGNMENT {
  match alignment {
    CanvasTextAlign::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
    CanvasTextAlign::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
    CanvasTextAlign::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
  }
}

/// Picks the text backend for a new canvas.
fn select_text_backend() -> TextBackend {
  if is_font_cache_running() {
    TextBackend::DirectWrite
  } else {
    tracing::warn!(
      "The Windows font cache service is not running; DirectWrite glyph \
       rendering would block. Falling back to GDI-rendered text."
    );
    TextBackend::Gdi
  }
}

/// Whether the Windows font cache service is running.
///
/// DirectWrite glyph rendering connects to the font cache service and
/// blocks indefinitely when the service is disabled and cannot be
/// demand-started (seen on hardened configurations); callers should fall
/// back to GDI text in that case.
fn is_font_cache_running() -> bool {
  // SAFETY: Read-only service control manager queries without side
  // effects.
  unsafe {
    // If the service control manager cannot be queried, assume the default
    // (DirectWrite) backend works.
    let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
      return true;
    };

    let service = OpenServiceW(scm, w!("FontCache"), SERVICE_QUERY_STATUS);

    let Ok(service) = service else {
      // Service not installed: DirectWrite does not require it.
      let _ = CloseServiceHandle(scm);
      return true;
    };

    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut bytes_needed = 0u32;

    // SAFETY: `status` is a POD structure reinterpreted as its byte
    // representation for the query, and fully initialized either way.
    let result = QueryServiceStatusEx(
      service,
      SC_STATUS_PROCESS_INFO,
      Some(std::slice::from_raw_parts_mut(
        std::ptr::from_mut(&mut status).cast::<u8>(),
        std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
      )),
      &raw mut bytes_needed,
    );

    let _ = CloseServiceHandle(service);
    let _ = CloseServiceHandle(scm);

    result.is_ok() && status.dwCurrentState == SERVICE_RUNNING
  }
}

/// Renders `text` via GDI into a cleared 32bpp DIB and returns the
/// premultiplied BGRA pixels, their stride, and the DIB size, in pixels.
///
/// Fallback for machines where DirectWrite glyph rendering is unavailable
/// (see `is_font_cache_running`): GDI renders through win32k and does not
/// depend on the font cache service. Anti-aliased white text is drawn onto
/// the cleared DIB, and the coverage in the red channel is converted into
/// premultiplied alpha with the requested color and opacity.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn render_text_gdi(
  text: &str,
  font_size_px: f32,
  color: CanvasColor,
  alignment: CanvasTextAlign,
  width_px: i32,
  height_px: i32,
) -> crate::Result<(Vec<u8>, u32)> {
  // SAFETY: Scratch font released via `DeleteObject` below.
  let font: HFONT = unsafe {
    CreateFontW(
      #[allow(clippy::cast_possible_wrap)] // Font sizes fit in `i32`.
      -(font_size_px.round() as i32),
      0,
      0,
      0,
      400, // `FW_NORMAL`.
      0,
      0,
      0,
      u32::from(DEFAULT_CHARSET.0),
      0, // `OUT_DEFAULT_PRECIS`.
      0, // `CLIP_DEFAULT_PRECIS`.
      u32::from(ANTIALIASED_QUALITY.0),
      0, // `DEFAULT_PITCH | FF_DONTCARE`.
      w!("Segoe UI"),
    )
  };

  let mut bi = BITMAPINFO::default();
  bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
  bi.bmiHeader.biWidth = width_px;
  bi.bmiHeader.biHeight = -height_px; // top-down rows
  bi.bmiHeader.biPlanes = 1;
  bi.bmiHeader.biBitCount = 32;
  bi.bmiHeader.biCompression = BI_RGB.0;

  let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();

  // SAFETY: `bits` receives the DIB pixel buffer, released via
  // `DeleteObject` below.
  let dib: HBITMAP = unsafe {
    CreateDIBSection(
      None,
      std::ptr::from_ref(&bi),
      DIB_RGB_COLORS,
      std::ptr::from_mut(&mut bits),
      None,
      0,
    )
  }?;

  if bits.is_null() {
    // SAFETY: `dib` was created above.
    unsafe {
      let _ = DeleteObject(dib);
    }
    return Err(crate::Error::Platform(
      "Failed to allocate the GDI text bitmap.".to_string(),
    ));
  }

  // SAFETY: Memory DC released via `DeleteDC` below.
  let mem_dc = unsafe { CreateCompatibleDC(None) };
  let prev_bitmap = unsafe { SelectObject(mem_dc, HGDIOBJ(dib.0)) };
  let prev_font = unsafe { SelectObject(mem_dc, HGDIOBJ(font.0)) };

  // SAFETY: All handles are valid scratch GDI objects.
  unsafe {
    let _ = SetBkMode(mem_dc, TRANSPARENT);
    // White text on the cleared (black) DIB: the rendered intensity is the
    // glyph coverage, extracted during post-processing below.
    let _ = SetTextColor(mem_dc, COLORREF(0x00FF_FFFF));

    let mut text_rect = RECT {
      left: 0,
      top: 0,
      right: width_px,
      bottom: height_px,
    };
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    let _ = DrawTextW(
      mem_dc,
      &mut utf16,
      &raw mut text_rect,
      DRAW_TEXT_FORMAT(
        (DT_SINGLELINE.0 | DT_NOPREFIX.0)
          | match alignment {
            CanvasTextAlign::Left => DT_LEFT.0,
            CanvasTextAlign::Center => DT_CENTER.0,
            CanvasTextAlign::Right => DT_RIGHT.0,
          },
      ),
    );
    let _ = GdiFlush();
  }

  let stride = (width_px as usize * 4 + 3) & !3;
  let mut pixels = vec![0u8; stride * height_px as usize];

  // SAFETY: `bits` points at the DIB's pixel buffer of exactly
  // `stride * height_px` bytes.
  unsafe {
    std::ptr::copy_nonoverlapping(
      bits as *const u8,
      pixels.as_mut_ptr(),
      stride * height_px as usize,
    );
  }

  // SAFETY: All scratch handles are released in pairs below.
  unsafe {
    SelectObject(mem_dc, prev_bitmap);
    SelectObject(mem_dc, prev_font);
    let _ = DeleteObject(font);
    let _ = DeleteObject(dib);
    let _ = DeleteDC(mem_dc);
  }

  // Convert the white-on-black coverage into premultiplied BGRA with the
  // requested color and opacity; the coverage lives in the red channel
  // (byte 2) of the BGRA DIB.
  let color_opacity = color.a;
  for pixel in pixels.as_chunks_mut::<4>().0 {
    let coverage = f32::from(pixel[2]) / 255.0;
    let alpha = color_opacity * coverage;
    pixel[0] = (color.b * 255.0 * alpha).round() as u8;
    pixel[1] = (color.g * 255.0 * alpha).round() as u8;
    pixel[2] = (color.r * 255.0 * alpha).round() as u8;
    pixel[3] = (255.0 * alpha).round() as u8;
  }

  Ok((pixels, stride as u32))
}

/// Draws `text` at `rect` by rendering it via GDI (see `render_text_gdi`)
/// and drawing the resulting bitmap.
fn draw_text_gdi(
  context: &ID2D1DeviceContext,
  text: &str,
  rect: &CanvasRect,
  font_size_px: f32,
  color: CanvasColor,
  alignment: CanvasTextAlign,
) -> crate::Result<()> {
  #[allow(clippy::cast_possible_truncation)] // Bitmap sizes fit in `i32`.
  let (width_px, height_px) =
    (rect.width().ceil() as i32, rect.height().ceil() as i32);
  let (width_px, height_px) = (width_px.max(1), height_px.max(1));

  let (pixels, stride) = render_text_gdi(
    text,
    font_size_px,
    color,
    alignment,
    width_px,
    height_px,
  )?;

  let properties = D2D1_BITMAP_PROPERTIES {
    pixelFormat: D2D1_PIXEL_FORMAT {
      format: DXGI_FORMAT_B8G8R8A8_UNORM,
      alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
    },
    dpiX: 96.0,
    dpiY: 96.0,
  };

  let dest_rect = to_d2d_rect(rect);

  // SAFETY: `pixels` holds `stride * height_px` premultiplied BGRA bytes;
  // the bitmap is consumed by `DrawBitmap` before this function returns.
  let bitmap: ID2D1Bitmap = unsafe {
    context.CreateBitmap(
      D2D_SIZE_U {
        width: width_px.cast_unsigned(),
        height: height_px.cast_unsigned(),
      },
      Some(pixels.as_ptr().cast()),
      stride,
      std::ptr::from_ref(&properties),
    )
  }?;

  // SAFETY: Valid while a frame is open.
  unsafe {
    context.DrawBitmap(
      &bitmap,
      Some(std::ptr::from_ref(&dest_rect)),
      1.0,
      D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
      None,
    );
  }

  Ok(())
}

/// Maps D3D/D2D device-removal errors to a distinguishable error.
fn map_device_lost(err: windows::core::Error) -> crate::Error {
  let code = err.code();

  if code == DXGI_ERROR_DEVICE_REMOVED
    || code == DXGI_ERROR_DEVICE_RESET
    || code == D2DERR_RECREATE_TARGET
  {
    crate::Error::DeviceLost
  } else {
    err.into()
  }
}
