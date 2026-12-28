use std::{cell::Cell, mem::ManuallyDrop};

use windows::{
  core::{w, ComInterface, IInspectable},
  Foundation::Numerics::Matrix3x2,
  Graphics::DirectX::Direct3D11::IDirect3DDevice,
  Win32::{
    Foundation::{D2DERR_RECREATE_TARGET, HWND},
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
        DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING,
        DWRITE_TRIMMING_GRANULARITY_CHARACTER,
        DWRITE_WORD_WRAPPING_NO_WRAP,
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
      Imaging::IWICImagingFactory,
    },
    System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice,
    UI::WindowsAndMessaging::HICON,
  },
};

use super::stage_strip::OwnedIcon;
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
  winrt_device: IDirect3DDevice,
}

// SAFETY: `IDirect3DDevice` is an agile WinRT wrapper over a D3D11 device
// created with `SetMultithreadProtected(true)`; both interfaces are
// free-threaded by design.
unsafe impl Send for StageD3DDevice {}
unsafe impl Sync for StageD3DDevice {}

impl StageD3DDevice {
  /// Gets the `WinRT` device wrapper used by Windows Graphics Capture
  /// frame pools.
  #[must_use]
  pub(crate) fn winrt_device(&self) -> &IDirect3DDevice {
    &self.winrt_device
  }
}

/// A picture that can be drawn on a [`StageCanvasFrame`].
///
/// Backed by either a still GPU texture (`create_still`) or a WIC-decoded
/// icon (`picture_from_icon`).
pub(crate) struct PictureBitmap {
  bitmap: ID2D1Bitmap,
  /// Set when this picture owns a D3D texture fillable via
  /// `copy_frame_into_still`.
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
/// strip thread), which must have COM initialized (see
/// `wm_platform::StripComInit`). The canvas must be dropped before the
/// window it is bound to.
pub(crate) struct StageCanvas {
  dpi: f32,
  width: u32,
  height: u32,
  in_frame: bool,

  /// Set when a resize or device failure left the canvas unusable;
  /// `begin` then fails with [`crate::Error::DeviceLost`] so the caller
  /// rebuilds.
  failed: bool,

  // Fields are declared in release order (Rust drops fields in
  // declaration order): composition/D2D resources are released before the
  // swap chain and the D3D device they depend on. `Drop` additionally
  // unbinds the context target and the composition tree before the fields
  // drop. The target is never read but must be kept alive (dropping it
  // unbinds the composition content from the window); the visual is also
  // read in `Drop` to unbind the composition tree.
  dcomp_visual: IDCompositionVisual,
  #[allow(dead_code)]
  dcomp_target: IDCompositionTarget,
  dcomp_device: IDCompositionDevice,
  target_bitmap: Option<ID2D1Bitmap1>,
  layer: ID2D1Layer,
  d2d_context: ID2D1DeviceContext,
  d2d_factory: ID2D1Factory1,
  swap_chain: IDXGISwapChain1,
  winrt_device: IDirect3DDevice,
  d3d_context: ID3D11DeviceContext,
  d3d_device: ID3D11Device,

  dwrite_factory: IDWriteFactory,
  /// `IDWriteTextFormat` cache, keyed by font size in pixels.
  text_formats: Vec<(f32, IDWriteTextFormat)>,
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
      // SAFETY: `dxgi_device` is a valid device; the call only wraps it
      // for WinRT interop.
      let inspectable: IInspectable =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }?;

      inspectable.cast().map_err(|_| {
        crate::Error::Platform(
          "Failed to cast the WinRT wrapper for the canvas device."
            .to_string(),
        )
      })?
    };

    // SAFETY: Creating a DXGI factory has no invalid parameters.
    let dxgi_factory: IDXGIFactory2 = unsafe { CreateDXGIFactory1() }
      .map_err(|_| {
        crate::Error::Platform(
          "Failed to create DXGI factory for the strip canvas."
            .to_string(),
        )
      })?;

    // SAFETY: `swap_chain_desc` describes a valid composition swap chain
    // and `d3d_device` is a valid device.
    let swap_chain = unsafe {
      dxgi_factory.CreateSwapChainForComposition(
        &d3d_device,
        &swap_chain_desc(width, height),
        None,
      )
    }?;

    // SAFETY: `dxgi_device` is a valid device for
    // `DCompositionCreateDevice`.
    let dcomp_device: IDCompositionDevice =
      unsafe { DCompositionCreateDevice(&dxgi_device) }?;
    // SAFETY: `hwnd` is a valid top-level window and `dcomp_device` a
    // valid device; a window can host exactly one `DCompositionTarget` and
    // this is its first.
    let dcomp_target =
      unsafe { dcomp_device.CreateTargetForHwnd(HWND(hwnd), true) }?;
    // SAFETY: `dcomp_device` is a valid device; visual creation has no
    // failure-worthy parameters.
    let dcomp_visual = unsafe { dcomp_device.CreateVisual() }?;

    // SAFETY: All interfaces were created above and are used in dependency
    // order (content, root, commit).
    unsafe {
      dcomp_visual.SetContent(&swap_chain)?;
      dcomp_target.SetRoot(&dcomp_visual)?;
      dcomp_device.Commit()?;
    }

    // SAFETY: Creating a single-threaded D2D factory has no invalid
    // parameters; all D2D use is on this thread.
    let d2d_factory: ID2D1Factory1 = unsafe {
      D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
    }?;
    // SAFETY: `dxgi_device` is a valid DXGI device for the D2D device.
    let d2d_device = unsafe { d2d_factory.CreateDevice(&dxgi_device) }?;
    // SAFETY: `d2d_device` is a valid D2D device; the options value is a
    // valid "no options" value.
    let d2d_context = unsafe {
      d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
    }?;

    // Physical-pixel drawing: with a DPI of 96, one D2D DIP is one
    // physical pixel.
    // SAFETY: `d2d_context` is a valid device context and the DPI values
    // are positive and finite.
    unsafe { d2d_context.SetDpi(96.0, 96.0) };

    let target_bitmap = create_target_bitmap(&d2d_context, &swap_chain)?;

    let target_image: ID2D1Image = target_bitmap.cast().map_err(|_| {
      crate::Error::Platform(
        "Failed to cast the canvas target bitmap for drawing.".to_string(),
      )
    })?;

    // SAFETY: `target_bitmap` wraps the swap chain's back buffer.
    unsafe {
      d2d_context.SetTarget(&target_image);
    }

    // SAFETY: Layer creation has no failure-worthy parameters.
    let layer = unsafe { d2d_context.CreateLayer(None) }?;

    // SAFETY: Creating a shared DirectWrite factory has no invalid
    // parameters.
    let dwrite_factory: IDWriteFactory =
      unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }?;

    let canvas = Self {
      dpi,
      width,
      height,
      in_frame: false,
      failed: false,
      dcomp_visual,
      dcomp_target,
      dcomp_device,
      target_bitmap: Some(target_bitmap),
      layer,
      d2d_context,
      d2d_factory,
      swap_chain,
      winrt_device,
      d3d_context,
      d3d_device,
      dwrite_factory,
      text_formats: Vec::new(),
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

    // Release every reference to the back buffers before resizing: the
    // canvas's target bitmap AND the device context's bound target
    // (otherwise `ResizeBuffers` fails with `DXGI_ERROR_INVALID_CALL`).
    self.target_bitmap = None;

    // SAFETY: Releasing the context's target is valid outside a frame.
    unsafe { self.d2d_context.SetTarget(Option::<&ID2D1Image>::None) };

    // SAFETY: No frames are open and no bitmap holds a buffer reference.
    if let Err(err) = unsafe {
      self.swap_chain.ResizeBuffers(
        0,
        width,
        height,
        DXGI_FORMAT_UNKNOWN,
        0,
      )
    } {
      // The context has no bound target now; the canvas cannot render
      // until it is rebuilt.
      self.failed = true;
      return Err(map_device_lost(err));
    }

    let target_bitmap =
      match create_target_bitmap(&self.d2d_context, &self.swap_chain) {
        Ok(bitmap) => bitmap,
        Err(err) => {
          self.failed = true;
          return Err(err);
        }
      };

    let target_image: ID2D1Image =
      target_bitmap.cast().inspect_err(|_| {
        self.failed = true;
      })?;

    // SAFETY: `target_bitmap` wraps the swap chain's new back buffer.
    unsafe { self.d2d_context.SetTarget(&target_image) };
    self.target_bitmap = Some(target_bitmap);
    self.width = width;
    self.height = height;

    // SAFETY: `dcomp_device` is a valid composition device and no frame
    // is open.
    unsafe { self.dcomp_device.Commit() }.map_err(map_device_lost)?;
    Ok(())
  }

  /// Starts a frame on the back buffer.
  ///
  /// All drawing happens on the returned `StageCanvasFrame`; finish it
  /// with `end_and_present`. Dropping the frame without finishing ends the
  /// D2D batch (the drawn operations are submitted) without presenting.
  ///
  /// # Errors
  ///
  /// Returns [`crate::Error::DeviceLost`] when a previous resize failed or
  /// the GPU device was removed; returns an error when a frame is already
  /// open.
  pub(crate) fn begin(&mut self) -> crate::Result<StageCanvasFrame<'_>> {
    if self.failed {
      return Err(crate::Error::DeviceLost);
    }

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

    // SAFETY: The out-parameter is correctly initialized.
    unsafe {
      self.d3d_device.CreateTexture2D(
        std::ptr::from_ref(&desc),
        None,
        Some(std::ptr::from_mut(&mut texture)),
      )
    }
    .map_err(map_device_lost)?;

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

    let properties = bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET);

    // SAFETY: `surface` is a valid DXGI surface and `properties` outlives
    // the call.
    let bitmap = unsafe {
      self.d2d_context.CreateBitmapFromDxgiSurface(
        &surface,
        Some(std::ptr::from_ref(&properties)),
      )
    }
    .map_err(map_device_lost)?;

    Ok(PictureBitmap::new(bitmap.cast()?, Some(texture)))
  }

  /// Creates a picture from an icon handle (e.g. an app icon for a
  /// placeholder card).
  pub(crate) fn picture_from_icon(
    &self,
    icon: &OwnedIcon,
  ) -> crate::Result<PictureBitmap> {
    // SAFETY: An in-proc WIC factory with a valid class identifier; the
    // strip thread has COM initialized.
    let wic_factory: IWICImagingFactory = unsafe {
      windows::Win32::System::Com::CoCreateInstance(
        &windows::Win32::Graphics::Imaging::CLSID_WICImagingFactory,
        None,
        windows::Win32::System::Com::CLSCTX_INPROC_SERVER,
      )
    }?;

    // SAFETY: `icon` is a caller-provided icon handle.
    let wic_bitmap =
      unsafe { wic_factory.CreateBitmapFromHICON(HICON(icon.handle())) }?;

    // SAFETY: `wic_bitmap` is a valid WIC bitmap and the properties
    // outlive the call.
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
    }
    .map_err(map_device_lost)?;

    Ok(PictureBitmap::new(bitmap, None))
  }

  /// Fills a still picture with the contents of a captured frame, scaling
  /// the frame to the still's size on the GPU.
  ///
  /// The still is cleared to fully transparent and the frame is clipped to
  /// a rounded rect of the still's size with `corner_radius` (`0.0` draws
  /// a square frame), so the still carries transparent rounded corners.
  ///
  /// Must not be called while a frame is open (`begin`).
  pub(crate) fn copy_frame_into_still(
    &self,
    frame: &super::stage_capture::CapturedFrame,
    still: &PictureBitmap,
    corner_radius: f32,
  ) -> crate::Result<()> {
    // SAFETY: The frame stays alive for the duration of this call, and the
    // wrapping bitmap is dropped before this function returns.
    let frame_bitmap = frame.create_bitmap(&self.d2d_context)?;

    self.draw_into_still(still, corner_radius, |context, bounds| {
      let dest_rect = to_d2d_rect(&bounds);

      // SAFETY: Valid while the still's draw is open; the frame bitmap
      // lives until `draw_into_still` returns.
      unsafe {
        context.DrawBitmap(
          frame_bitmap.bitmap(),
          Some(std::ptr::from_ref(&dest_rect)),
          1.0,
          D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
          None,
        );
      }

      Ok(())
    })
  }

  /// Creates a card-sized picture filled with `color` inside a rounded
  /// rect of `corner_radius`, fully transparent outside it (`0.0` fills a
  /// square).
  ///
  /// The picture is backed by its own still texture, so it can be drawn
  /// with a perspective transform without an axis-aligned clip (e.g. as
  /// the cached surface of placeholder card layers).
  pub(crate) fn create_card_surface(
    &self,
    width: u32,
    height: u32,
    corner_radius: f32,
    color: CanvasColor,
  ) -> crate::Result<PictureBitmap> {
    let surface = self.create_still(width, height)?;

    self.draw_into_still(&surface, corner_radius, |context, bounds| {
      // SAFETY: A solid color brush with no extra properties is always
      // valid; the brush and bounds are used while the still's draw is
      // open.
      unsafe {
        let brush =
          context.CreateSolidColorBrush(&to_d2d_color(color), None)?;
        context.FillRectangle(&to_d2d_rect(&bounds), &brush);
      }

      Ok(())
    })?;

    Ok(surface)
  }

  /// Draws into a still picture outside of a canvas frame.
  ///
  /// Clears the still to fully transparent, clips to a rounded rect of the
  /// still's size with `corner_radius` (`0.0` clips nothing), runs `draw`
  /// on the device context with the still's bounds, and restores the
  /// canvas target.
  ///
  /// Must not be called while a frame is open (`begin`).
  fn draw_into_still(
    &self,
    still: &PictureBitmap,
    corner_radius: f32,
    draw: impl FnOnce(&ID2D1DeviceContext, CanvasRect) -> crate::Result<()>,
  ) -> crate::Result<()> {
    let Some(texture) = still.still_texture() else {
      return Err(crate::Error::Platform(
        "Cannot draw into a picture that is not a still.".to_string(),
      ));
    };

    if self.in_frame {
      return Err(crate::Error::Platform(
        "Cannot draw into a still while a canvas frame is open."
          .to_string(),
      ));
    }

    let mut texture_desc = D3D11_TEXTURE2D_DESC::default();

    // SAFETY: `texture_desc` is a valid output structure.
    unsafe { texture.GetDesc(&raw mut texture_desc) };

    #[allow(clippy::cast_precision_loss)]
    // Texture sizes fit well within `f32` precision.
    let bounds = CanvasRect::new(
      0.0,
      0.0,
      texture_desc.Width as f32,
      texture_desc.Height as f32,
    );

    let still_image: ID2D1Image = still.bitmap().cast().map_err(|_| {
      crate::Error::Platform(
        "Failed to cast the still picture for drawing.".to_string(),
      )
    })?;

    let previous_target = self.target_bitmap.clone();

    // SAFETY: `still_image` is a render-target-capable bitmap (still
    // textures are created with `BIND_RENDER_TARGET`), and the original
    // target is restored below.
    unsafe {
      self.d2d_context.SetTarget(&still_image);
      self.d2d_context.BeginDraw();
      self.d2d_context.Clear(Some(&transparent_color()));
    }

    let draw_result = (|| {
      let _clip = if corner_radius > 0.0 {
        Some(ClipLayer::push(
          self,
          &CanvasRoundedRect::new(bounds, corner_radius),
        )?)
      } else {
        None
      };

      draw(&self.d2d_context, bounds)
    })();

    // SAFETY: Balances the `BeginDraw` above; the error and rect pointers
    // are null.
    let end_result = unsafe { self.d2d_context.EndDraw(None, None) };

    if let Some(previous) = previous_target.as_ref() {
      let previous_image: ID2D1Image = previous.cast().map_err(|_| {
        crate::Error::Platform(
          "Failed to restore the canvas target after drawing into a still."
            .to_string(),
        )
      })?;

      // SAFETY: `previous_image` wraps the canvas back buffer.
      unsafe { self.d2d_context.SetTarget(&previous_image) };
    }

    draw_result?;
    end_result.map_err(map_device_lost)?;
    Ok(())
  }

  /// Commits `DirectComposition` state and presents the back buffer.
  fn present(&self) -> crate::Result<()> {
    // SAFETY: `dcomp_device` is a valid composition device.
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

    // SAFETY: `dcomp_device` is a valid composition device; the D2D
    // batch was ended above.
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

    // SAFETY: `dwrite_factory` is a valid factory and the string literals
    // are null-terminated.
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
}

impl Drop for StageCanvas {
  fn drop(&mut self) {
    if self.in_frame {
      self.in_frame = false;

      // SAFETY: Balances the open `BeginDraw` so the batch is submitted
      // before the context is torn down.
      unsafe {
        let _ = self.d2d_context.EndDraw(None, None);
      }
    }

    // Release the device context's target binding first so the swap chain
    // buffers can be freed cleanly.
    //
    // SAFETY: Setting no target is valid outside a frame.
    unsafe {
      self.d2d_context.SetTarget(Option::<&ID2D1Image>::None);
    }

    // Unbind the composition tree from the window and apply the empty
    // tree.
    //
    // SAFETY: `dcomp_visual`/`dcomp_device` are the valid objects created
    // in `new`; clearing content and committing an empty tree is valid on
    // an open (non-frame) composition device.
    unsafe {
      let _ = self
        .dcomp_visual
        .SetContent(Option::<&windows::core::IUnknown>::None);
      let _ = self.dcomp_device.Commit();
    }

    // Unbind all GPU state before the device is released. The fields then
    // drop in declaration order (see the struct): composition resources
    // first, the D3D device last.
    //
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
    // SAFETY: Valid while a frame is open.
    unsafe {
      self
        .canvas
        .d2d_context
        .Clear(Some(std::ptr::from_ref(&transparent_color())));
    }
  }

  /// Fills a rounded rectangle with the given RGBA color (straight alpha).
  pub(crate) fn fill_rounded_rect(
    &mut self,
    rect: &CanvasRoundedRect,
    color: CanvasColor,
  ) -> crate::Result<()> {
    // SAFETY: A solid color brush with no extra properties is always
    // valid.
    let brush = unsafe {
      self
        .canvas
        .d2d_context
        .CreateSolidColorBrush(&to_d2d_color(color), None)
    }?;

    // SAFETY: Valid while a frame is open; the brush was created above.
    unsafe {
      self
        .canvas
        .d2d_context
        .FillRoundedRectangle(&to_d2d_rounded_rect(rect), &brush);
    }

    Ok(())
  }

  /// Strokes a rounded rectangle outline with the given RGBA color
  /// (straight alpha).
  ///
  /// `stroke_width` is in physical pixels; the outline is centered on the
  /// rounded rectangle's path, with the default solid stroke style.
  pub(crate) fn stroke_rounded_rect(
    &mut self,
    rect: &CanvasRoundedRect,
    stroke_width: f32,
    color: CanvasColor,
  ) -> crate::Result<()> {
    // SAFETY: A solid color brush with no extra properties is always
    // valid.
    let brush = unsafe {
      self
        .canvas
        .d2d_context
        .CreateSolidColorBrush(&to_d2d_color(color), None)
    }?;

    // SAFETY: Valid while a frame is open; the brush was created above and
    // a null stroke style selects the default solid stroke.
    unsafe {
      self.canvas.d2d_context.DrawRoundedRectangle(
        &to_d2d_rounded_rect(rect),
        &brush,
        stroke_width,
        None,
      );
    }

    Ok(())
  }

  /// Draws a picture into `dest` with an optional 4x4 perspective
  /// `transform` (e.g. a card tilted about its outer edge), `opacity`, an
  /// optional rounded-rect `clip`, and an optional Gaussian `blur` sigma.
  ///
  /// A `clip` is axis-aligned in un-transformed space and truncates the
  /// perspective quad of a tilted picture.
  pub(crate) fn draw_picture(
    &mut self,
    picture: &PictureBitmap,
    dest: &CanvasRect,
    transform: Option<&CanvasTransform>,
    opacity: f32,
    clip: Option<&CanvasRoundedRect>,
    blur: Option<f32>,
  ) -> crate::Result<()> {
    // SAFETY: The clip layer is popped by its `Drop` before this function
    // returns.
    let _clip = clip
      .map(|rect| ClipLayer::push(&*self.canvas, rect))
      .transpose()?;

    // A blurred picture is rendered through the Gaussian blur effect into
    // an intermediate bitmap first (`DrawImage` cannot apply the 4x4
    // perspective transform), then drawn like an unblurred picture.
    let source: ID2D1Bitmap = match blur {
      Some(sigma) => self.render_blurred(picture, sigma)?,
      None => picture.bitmap().clone(),
    };

    let transform4 = transform.map(to_d2d_matrix);
    let dest_rect = to_d2d_rect(dest);

    // SAFETY: Valid while a frame is open; the source bitmap stays alive
    // for the duration of the call.
    unsafe {
      self.canvas.d2d_context.DrawBitmap2(
        &source,
        Some(std::ptr::from_ref(&dest_rect)),
        opacity,
        D2D1_INTERPOLATION_MODE_LINEAR,
        None,
        transform4.as_ref().map(std::ptr::from_ref),
      );
    }

    Ok(())
  }

  /// Renders a Gaussian-blurred copy of `picture` into an intermediate
  /// bitmap of the picture's pixel size and returns it.
  ///
  /// Must be called while a frame is open: the intermediate render
  /// switches the device context target and restores it before returning.
  fn render_blurred(
    &self,
    picture: &PictureBitmap,
    blur_sigma: f32,
  ) -> crate::Result<ID2D1Bitmap> {
    // SAFETY: The Gaussian blur class identifier is a valid D2D effect.
    let effect: ID2D1Effect = unsafe {
      self
        .canvas
        .d2d_context
        .CreateEffect(&CLSID_D2D1GaussianBlur)
    }?;

    let sigma_bytes = blur_sigma.to_ne_bytes();

    // SAFETY: `effect` is a valid Gaussian blur effect; the property
    // index and type match the float bytes.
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

    // SAFETY: `effect` is a valid effect whose input was set above.
    let output_image: ID2D1Image =
      unsafe { effect.GetOutput() }.map_err(|_| {
        crate::Error::Platform(
          "Failed to get the blur effect output image.".to_string(),
        )
      })?;

    // SAFETY: Plain pixel-size query on a valid bitmap.
    let pixel_size = unsafe { picture.bitmap().GetPixelSize() };

    // The intermediate carries `TARGET` (we render into it) but not
    // `CANNOT_DRAW` (we draw from it afterwards).
    let properties = bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET);

    // SAFETY: `properties` describes a valid premultiplied format with the
    // `TARGET` option; no source data is passed (pitch is unused).
    let intermediate: ID2D1Bitmap1 = unsafe {
      self.canvas.d2d_context.CreateBitmap2(
        D2D_SIZE_U {
          width: pixel_size.width,
          height: pixel_size.height,
        },
        None,
        0, // Pitch is unused without source data.
        std::ptr::from_ref(&properties),
      )
    }
    .map_err(map_device_lost)?;

    let intermediate_image: ID2D1Image =
      intermediate.cast().map_err(|_| {
        crate::Error::Platform(
          "Failed to cast the blur intermediate bitmap.".to_string(),
        )
      })?;

    let previous_target = self.canvas.target_bitmap.clone();

    // SAFETY: The intermediate is a render-target-capable bitmap and the
    // original target is restored before returning.
    unsafe {
      self.canvas.d2d_context.SetTarget(&intermediate_image);
      self.canvas.d2d_context.Clear(Some(&transparent_color()));
      self.canvas.d2d_context.DrawImage(
        &output_image,
        None,
        None,
        D2D1_INTERPOLATION_MODE_LINEAR,
        D2D1_COMPOSITE_MODE_SOURCE_OVER,
      );

      if let Some(previous) = previous_target.as_ref() {
        let previous_image: ID2D1Image =
          previous.cast().map_err(|_| {
            crate::Error::Platform(
              "Failed to restore the canvas target after blurring."
                .to_string(),
            )
          })?;
        self.canvas.d2d_context.SetTarget(&previous_image);
      }
    }

    let bitmap: ID2D1Bitmap = intermediate.cast()?;
    Ok(bitmap)
  }

  /// Draws single-line text inside `rect` with the system UI font
  /// (DirectWrite applies per-run font fallback, including CJK glyphs).
  ///
  /// The text never wraps: line breaks are flattened to spaces, and text
  /// wider than `rect` is trimmed at the character level with an ellipsis
  /// (`…`). `rect` is expected to be one line tall.
  pub(crate) fn draw_text(
    &mut self,
    text: &str,
    rect: &CanvasRect,
    font_size_px: f32,
    color: CanvasColor,
    alignment: CanvasTextAlign,
  ) -> crate::Result<()> {
    let format = self.canvas.text_format(font_size_px)?;
    let single_line: String = text
      .chars()
      .map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c })
      .collect();
    let utf16: Vec<u16> = single_line.encode_utf16().collect();

    // SAFETY: `format` is a valid text format; `utf16` is a valid UTF-16
    // string of the given length.
    let layout: IDWriteTextLayout = unsafe {
      self.canvas.dwrite_factory.CreateTextLayout(
        &utf16,
        &format,
        rect.width(),
        rect.height(),
      )
    }?;

    // SAFETY: `layout` is a valid text layout; the trimming options
    // outlive the call and the ellipsis sign is a valid inline object.
    let trimming_sign = unsafe {
      self
        .canvas
        .dwrite_factory
        .CreateEllipsisTrimmingSign(&format)
    }?;
    let trimming = DWRITE_TRIMMING {
      granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
      delimiter: 0,
      delimiterCount: 0,
    };

    // SAFETY: `layout` is a valid text layout.
    unsafe {
      layout.SetTextAlignment(to_dwrite_alignment(alignment))?;
      layout.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
      layout.SetTrimming(&raw const trimming, &trimming_sign)?;
    }

    // SAFETY: A solid color brush with no extra properties is always
    // valid.
    let brush = unsafe {
      self
        .canvas
        .d2d_context
        .CreateSolidColorBrush(&to_d2d_color(color), None)
    }?;

    // SAFETY: Valid while a frame is open; layout and brush were created
    // above.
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

      // SAFETY: Balances the open `BeginDraw`; the drawn operations are
      // submitted to the device context without presenting.
      unsafe {
        let _ = self.canvas.d2d_context.EndDraw(None, None);
      }
    }
  }
}

/// Pushes a rounded-rect clip layer on construction and pops it on drop.
struct ClipLayer<'a> {
  canvas: &'a StageCanvas,
  /// Keeps the clip geometry alive while the layer is pushed.
  _geometry: ID2D1Geometry,
}

impl<'a> ClipLayer<'a> {
  /// Pushes a clip layer bounded by the given rounded rect.
  fn push(
    canvas: &'a StageCanvas,
    rect: &CanvasRoundedRect,
  ) -> crate::Result<Self> {
    // SAFETY: `to_d2d_rounded_rect` always produces a valid geometry
    // description.
    let geometry: ID2D1RoundedRectangleGeometry = unsafe {
      canvas
        .d2d_factory
        .CreateRoundedRectangleGeometry(&to_d2d_rounded_rect(rect))
    }?;

    // SAFETY: `geometry` is a valid geometry; the cast yields an owned
    // `ID2D1Geometry` reference kept in `Self` for the layer's lifetime.
    let mask: ID2D1Geometry = geometry.cast().map_err(|_| {
      crate::Error::Platform(
        "Failed to cast the clip geometry for the canvas layer."
          .to_string(),
      )
    })?;

    let mut parameters = D2D1_LAYER_PARAMETERS {
      contentBounds: D2D_RECT_F {
        left: -1_000_000.0,
        top: -1_000_000.0,
        right: 1_000_000.0,
        bottom: 1_000_000.0,
      },
      geometricMask: ManuallyDrop::new(Some(mask.clone())),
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

    // SAFETY: `parameters` is a valid layer description whose geometric
    // mask stays alive in `Self` until `Drop` pops the layer.
    // `PushLayer` only reads the parameters during the call; Direct2D
    // keeps its own reference to the mask for the pushed layer, so the
    // extra reference held by the parameters field is released right
    // after the call.
    unsafe {
      canvas
        .d2d_context
        .PushLayer(std::ptr::from_ref(&parameters), &canvas.layer);
      ManuallyDrop::drop(&mut parameters.geometricMask);
    }

    Ok(Self {
      canvas,
      _geometry: mask,
    })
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

  // SAFETY: The out-parameters are correctly initialized; the feature
  // levels and flags are valid constants.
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
  // SAFETY: Buffer index 0 always exists for a flip-sequential chain.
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
  }
  .map_err(map_device_lost)?;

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

/// Fully transparent D2D color.
#[must_use]
fn transparent_color() -> D2D1_COLOR_F {
  D2D1_COLOR_F {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 0.0,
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
