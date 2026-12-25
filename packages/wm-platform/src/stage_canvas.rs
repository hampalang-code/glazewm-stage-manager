//! GPU canvas for drawing the Stage Manager side strip.
//!
//! Public facades over the Windows-only `platform_impl` implementation.
use crate::platform_impl;

/// An RGBA color with straight (non-premultiplied) alpha components in the
/// range `0.0..=1.0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasColor {
  /// Red component.
  pub r: f32,
  /// Green component.
  pub g: f32,
  /// Blue component.
  pub b: f32,
  /// Alpha component.
  pub a: f32,
}

impl CanvasColor {
  /// Creates a color from straight-alpha RGBA components.
  #[must_use]
  pub fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
    Self { r, g, b, a }
  }
}

/// A rectangle in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasRect {
  /// X coordinate of the left edge.
  pub left: f32,
  /// Y coordinate of the top edge.
  pub top: f32,
  /// X coordinate of the right edge.
  pub right: f32,
  /// Y coordinate of the bottom edge.
  pub bottom: f32,
}

impl CanvasRect {
  /// Creates a rectangle from its edges.
  #[must_use]
  pub fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
    Self {
      left,
      top,
      right,
      bottom,
    }
  }

  /// Gets the width of the rectangle, in physical pixels.
  #[must_use]
  pub fn width(&self) -> f32 {
    self.right - self.left
  }

  /// Gets the height of the rectangle, in physical pixels.
  #[must_use]
  pub fn height(&self) -> f32 {
    self.bottom - self.top
  }
}

/// A rounded rectangle in physical pixels, with a uniform corner radius.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasRoundedRect {
  /// The rectangle bounds.
  pub rect: CanvasRect,
  /// The corner radius, in physical pixels.
  pub radius: f32,
}

impl CanvasRoundedRect {
  /// Creates a rounded rectangle from bounds and radius.
  #[must_use]
  pub fn new(rect: CanvasRect, radius: f32) -> Self {
    Self { rect, radius }
  }
}

/// A 4x4 row-major transform matrix for perspective drawing.
///
/// Used with `Canvas::draw_picture` for 3D card effects (e.g. tilting a
/// card about the vertical axis with perspective).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasTransform {
  /// Row 1, column 1.
  pub m11: f32,
  /// Row 1, column 2.
  pub m12: f32,
  /// Row 1, column 3.
  pub m13: f32,
  /// Row 1, column 4.
  pub m14: f32,
  /// Row 2, column 1.
  pub m21: f32,
  /// Row 2, column 2.
  pub m22: f32,
  /// Row 2, column 3.
  pub m23: f32,
  /// Row 2, column 4.
  pub m24: f32,
  /// Row 3, column 1.
  pub m31: f32,
  /// Row 3, column 2.
  pub m32: f32,
  /// Row 3, column 3.
  pub m33: f32,
  /// Row 3, column 4.
  pub m34: f32,
  /// Row 4, column 1.
  pub m41: f32,
  /// Row 4, column 2.
  pub m42: f32,
  /// Row 4, column 3.
  pub m43: f32,
  /// Row 4, column 4.
  pub m44: f32,
}

impl CanvasTransform {
  /// Creates the identity transform.
  #[must_use]
  pub fn identity() -> Self {
    Self {
      m11: 1.0,
      m12: 0.0,
      m13: 0.0,
      m14: 0.0,
      m21: 0.0,
      m22: 1.0,
      m23: 0.0,
      m24: 0.0,
      m31: 0.0,
      m32: 0.0,
      m33: 1.0,
      m34: 0.0,
      m41: 0.0,
      m42: 0.0,
      m43: 0.0,
      m44: 1.0,
    }
  }

  /// Creates a rotation of `degrees` about the vertical (Y) axis through
  /// `pivot_x`, with a perspective distance of `perspective` physical
  /// pixels.
  ///
  /// Smaller `perspective` values produce stronger foreshortening; values
  /// around 600-1200 work well for card-sized strips.
  #[must_use]
  pub fn y_rotation(degrees: f32, pivot_x: f32, perspective: f32) -> Self {
    #[allow(clippy::cast_precision_loss)]
    let radians = degrees * std::f32::consts::PI / 180.0;
    let (sin, cos) = radians.sin_cos();

    // Row-vector matrix: `T(-pivot) * RotY(perspective) * T(pivot)`.
    Self {
      m11: cos,
      m12: 0.0,
      m13: sin,
      m14: 0.0,
      m21: 0.0,
      m22: 1.0,
      m23: 0.0,
      m24: 0.0,
      m31: -sin,
      m32: 0.0,
      m33: cos,
      m34: -1.0 / perspective,
      m41: pivot_x * (1.0 - cos),
      m42: 0.0,
      m43: -pivot_x * sin,
      m44: 1.0,
    }
  }
}

/// Horizontal text alignment for `Canvas::draw_text`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CanvasTextAlign {
  /// Align text to the left edge of the rect.
  Left,
  /// Center text horizontally within the rect.
  Center,
  /// Align text to the right edge of the rect.
  Right,
}

/// A picture (image) that can be drawn on a [`Canvas`].
///
/// Created via `StageCanvas::create_still` (a fillable still texture),
/// `StageCanvas::picture_from_icon` (an `HICON`), or
/// `StageCanvas::picture_from_frame` (a live capture frame surface).
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct PictureBitmap {
  /// Inner platform-specific picture.
  pub(crate) inner: platform_impl::PictureBitmap,
}

/// Handle to the D3D device backing a [`StageCanvas`].
///
/// Passed to capture sessions (`WindowCaptureSession::start`) so captures
/// and the canvas share one device without copying frames on the CPU.
///
/// This type is `Send + Sync`: the device is created with multithread
/// protection enabled.
///
/// # Platform-specific
///
/// This type is only available on Windows.
#[derive(Clone)]
pub struct StageD3DDevice {
  /// Inner platform-specific device.
  #[allow(dead_code)]
  // Consumed by the capture module (`WindowCaptureSession::start`).
  pub(crate) inner: platform_impl::StageD3DDevice,
}

/// GPU canvas bound to a strip window.
///
/// Owns the D3D11 device, composition swap chain, D2D 1.1 device context,
/// `DirectComposition` target/visual, and `DirectWrite` factory used to
/// render the side strip.
///
/// This type is `!Send`: create, use, and drop it on a single thread (the
/// strip thread), which must have COM initialized via
/// `StripComInit`.
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct StageCanvas {
  /// Inner platform-specific canvas.
  pub(crate) inner: platform_impl::StageCanvas,
  /// Marker to ensure not `Send`.
  _marker: std::marker::PhantomData<*const ()>,
}

impl StageCanvas {
  /// Creates a canvas for the given window handle with the given size, in
  /// physical pixels.
  ///
  /// `dpi` is the display DPI the caller renders for; it is exposed via
  /// `dpi()`. Drawing itself uses physical pixels.
  ///
  /// # Errors
  ///
  /// Returns an error when the D3D/DXGI/D2D/DirectComposition stack cannot
  /// be created.
  pub fn new(
    hwnd: isize,
    width: u32,
    height: u32,
    dpi: f32,
  ) -> crate::Result<Self> {
    Ok(Self {
      inner: platform_impl::StageCanvas::new(hwnd, width, height, dpi)?,
      _marker: std::marker::PhantomData,
    })
  }

  /// Resizes the canvas backing buffers to the given size, in physical
  /// pixels.
  ///
  /// Must not be called while a frame is open.
  ///
  /// # Errors
  ///
  /// Returns [`crate::Error::DeviceLost`] when the GPU device was removed
  /// or reset; the caller should then rebuild the canvas.
  pub fn resize(&mut self, width: u32, height: u32) -> crate::Result<()> {
    self.inner.resize(width, height)
  }

  /// Starts a frame on the back buffer.
  ///
  /// Draw with the returned `Canvas` and finish it with
  /// `Canvas::end_and_present`.
  ///
  /// # Errors
  ///
  /// Returns an error when a frame is already open.
  pub fn begin(&mut self) -> crate::Result<Canvas<'_>> {
    Ok(Canvas {
      inner: self.inner.begin()?,
    })
  }

  /// Gets a handle to the canvas's D3D device, for capture sessions that
  /// must share the same device.
  #[must_use]
  pub fn d3d_device(&self) -> StageD3DDevice {
    StageD3DDevice {
      inner: self.inner.d3d_device(),
    }
  }

  /// Gets the DPI value the canvas was created with.
  #[must_use]
  pub fn dpi(&self) -> f32 {
    self.inner.dpi()
  }

  /// Creates a card-sized still picture backed by its own GPU texture.
  ///
  /// Fill it once with `copy_frame_into_still` to freeze a captured frame
  /// (e.g. for a placeholder card).
  ///
  /// # Errors
  ///
  /// Returns an error when the still texture or its D2D bitmap cannot be
  /// created.
  pub fn create_still(
    &self,
    width: u32,
    height: u32,
  ) -> crate::Result<PictureBitmap> {
    Ok(PictureBitmap {
      inner: self.inner.create_still(width, height)?,
    })
  }

  /// Creates a picture from an `HICON` handle (e.g. an app icon for a
  /// placeholder card).
  ///
  /// # Errors
  ///
  /// Returns an error when the icon cannot be decoded.
  pub fn picture_from_icon(
    &self,
    hicon: isize,
  ) -> crate::Result<PictureBitmap> {
    Ok(PictureBitmap {
      inner: self.inner.picture_from_icon(hicon)?,
    })
  }
}

/// An open drawing frame on a `StageCanvas`, started by
/// `StageCanvas::begin`.
///
/// All coordinates and sizes are in physical pixels. Drawing composites
/// premultiplied alpha onto a transparent back buffer.
///
/// # Platform-specific
///
/// This type is only available on Windows.
pub struct Canvas<'a> {
  /// Inner platform-specific frame.
  inner: platform_impl::StageCanvasFrame<'a>,
}

impl Canvas<'_> {
  /// Clears the back buffer to fully transparent.
  pub fn clear(&mut self) {
    self.inner.clear();
  }

  /// Fills a rounded rectangle with the given color.
  ///
  /// # Errors
  ///
  /// Returns an error when the brush cannot be created.
  pub fn fill_rounded_rect(
    &mut self,
    rect: &CanvasRoundedRect,
    color: CanvasColor,
  ) -> crate::Result<()> {
    self.inner.fill_rounded_rect(rect, color)
  }

  /// Draws a picture into `dest` with an optional 4x4 perspective
  /// `transform` (e.g. a 22-degree card tilt), `opacity`, and an optional
  /// rounded-rect `clip`.
  ///
  /// # Errors
  ///
  /// Returns an error when the clip geometry cannot be created.
  pub fn draw_picture(
    &mut self,
    picture: &PictureBitmap,
    dest: &CanvasRect,
    transform: Option<&CanvasTransform>,
    opacity: f32,
    clip: Option<&CanvasRoundedRect>,
  ) -> crate::Result<()> {
    self
      .inner
      .draw_picture(&picture.inner, dest, transform, opacity, clip)
  }

  /// Draws single-line text inside `rect` with the system UI font and the
  /// given font size, in physical pixels.
  ///
  /// DirectWrite applies per-run font fallback (including CJK glyphs). On
  /// machines where the Windows font cache service is disabled
  /// (DirectWrite glyph rendering would block indefinitely there), text is
  /// rendered via GDI instead.
  ///
  /// # Errors
  ///
  /// Returns an error when the text layout or brush cannot be created.
  pub fn draw_text(
    &mut self,
    text: &str,
    rect: &CanvasRect,
    font_size_px: f32,
    color: CanvasColor,
    alignment: CanvasTextAlign,
  ) -> crate::Result<()> {
    self
      .inner
      .draw_text(text, rect, font_size_px, color, alignment)
  }

  /// Draws a picture with a Gaussian blur at the given offset, in physical
  /// pixels.
  ///
  /// The picture is drawn at its native size; only the position can be
  /// set. Useful for blurred/faded edge piles.
  ///
  /// # Errors
  ///
  /// Returns an error when the blur effect cannot be created.
  pub fn draw_picture_blurred(
    &mut self,
    picture: &PictureBitmap,
    offset_x: f32,
    offset_y: f32,
    blur_sigma: f32,
  ) -> crate::Result<()> {
    self.inner.draw_picture_blurred(
      &picture.inner,
      offset_x,
      offset_y,
      blur_sigma,
    )
  }

  /// Ends the frame, commits the composition tree, and presents the back
  /// buffer.
  ///
  /// # Errors
  ///
  /// Returns [`crate::Error::DeviceLost`] when the GPU device was removed
  /// or reset; the caller should then rebuild the canvas.
  pub fn end_and_present(self) -> crate::Result<()> {
    self.inner.end_and_present()
  }
}

#[cfg(test)]
mod tests {
  use super::CanvasTransform;

  #[test]
  fn y_rotation_at_zero_degrees_is_identity_with_perspective() {
    let transform = CanvasTransform::y_rotation(0.0, 100.0, 900.0);
    let identity = CanvasTransform::identity();

    // At zero degrees only the perspective term remains.
    assert_eq!(
      CanvasTransform {
        m34: transform.m34,
        ..identity
      },
      transform
    );
    assert!((transform.m34 + 1.0 / 900.0).abs() < 1e-9);
  }

  #[test]
  fn y_rotation_at_ninety_degrees_matches_expected_rows() {
    let transform = CanvasTransform::y_rotation(90.0, 200.0, 900.0);

    // cos(90) == 0, sin(90) == 1.
    assert!((transform.m11 - 0.0).abs() < 1e-6);
    assert!((transform.m13 - 1.0).abs() < 1e-6);
    assert!((transform.m31 + 1.0).abs() < 1e-6);
    assert!((transform.m33 - 0.0).abs() < 1e-6);

    // Perspective row.
    assert!((transform.m34 + 1.0 / 900.0).abs() < 1e-9);

    // Pivot-preserving translation row.
    assert!((transform.m41 - 200.0).abs() < 1e-4);
    assert!((transform.m43 + 200.0).abs() < 1e-4);
    assert!((transform.m44 - 1.0).abs() < 1e-9);
  }
}
