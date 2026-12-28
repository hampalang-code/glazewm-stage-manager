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
  /// the point (`pivot_x`, `pivot_y`), with a perspective distance of
  /// `perspective` physical pixels.
  ///
  /// Points at `x > pivot_x` recede for positive `degrees` (and points at
  /// `x < pivot_x` for negative ones): a card tilted about its outer edge
  /// is drawn as a trapezoid whose inner edge is shorter, centred on
  /// `pivot_y`. The pivot edge itself keeps its position and size.
  ///
  /// Smaller `perspective` values produce stronger foreshortening; values
  /// around 600-1200 work well for card-sized strips.
  #[must_use]
  pub fn y_rotation(
    degrees: f32,
    pivot_x: f32,
    pivot_y: f32,
    perspective: f32,
  ) -> Self {
    let radians = degrees * std::f32::consts::PI / 180.0;
    let (sin, cos) = radians.sin_cos();

    // Depth weight per pixel right of the pivot: a point at rotated depth
    // `z = (x - pivot_x) · sin` is scaled by `w = 1 + z / perspective`.
    let depth = sin / perspective;

    // Row-vector matrix (`[x y z 1] · M`) for `T(pivot) · P · RotY ·
    // T(-pivot)`, with `P` the perspective divide by `w`. Direct2D
    // divides the transformed `x` and `y` by `w = x · m14 + m44`, so the
    // depth enters through column 4; the translations and the vertical
    // pivot are weighted by `w` so that they survive the division. The
    // third row carries the rotated depth for consistency; Direct2D only
    // uses the projected `x` and `y`.
    Self {
      m11: cos + pivot_x * depth,
      m12: pivot_y * depth,
      m13: sin,
      m14: depth,
      m21: 0.0,
      m22: 1.0,
      m23: 0.0,
      m24: 0.0,
      m31: sin,
      m32: 0.0,
      m33: cos,
      m34: 0.0,
      m41: pivot_x * (1.0 - cos - pivot_x * depth),
      m42: -pivot_x * pivot_y * depth,
      m43: -pivot_x * sin,
      m44: 1.0 - pivot_x * depth,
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
/// `StageCanvas::create_card_surface` (a filled rounded surface), or
/// `StageCanvas::picture_from_icon` (an `HICON`).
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

  /// Creates a card-sized picture filled with `color` inside a rounded
  /// rect of `corner_radius`, fully transparent outside it (`0.0` fills a
  /// square).
  ///
  /// Used as the cached surface of placeholder card layers: the rounded
  /// corners are baked into the picture, so it can be drawn with a
  /// perspective transform without an axis-aligned clip.
  ///
  /// # Errors
  ///
  /// Returns an error when the surface texture, its D2D bitmap, or the
  /// solid color brush cannot be created.
  pub fn create_card_surface(
    &self,
    width: u32,
    height: u32,
    corner_radius: f32,
    color: CanvasColor,
  ) -> crate::Result<PictureBitmap> {
    Ok(PictureBitmap {
      inner: self.inner.create_card_surface(
        width,
        height,
        corner_radius,
        color,
      )?,
    })
  }

  /// Creates a picture from an icon handle (e.g. an app icon for a
  /// placeholder card).
  ///
  /// # Errors
  ///
  /// Returns an error when the icon cannot be decoded.
  pub fn picture_from_icon(
    &self,
    icon: &crate::OwnedIcon,
  ) -> crate::Result<PictureBitmap> {
    Ok(PictureBitmap {
      inner: self.inner.picture_from_icon(&icon.inner)?,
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

  /// Strokes a rounded rectangle outline with the given color.
  ///
  /// `stroke_width` is the width of the outline in physical pixels. The
  /// outline is centered on the rounded rectangle's path and uses the
  /// default solid stroke style.
  ///
  /// # Errors
  ///
  /// Returns an error when the brush cannot be created.
  pub fn stroke_rounded_rect(
    &mut self,
    rect: &CanvasRoundedRect,
    stroke_width: f32,
    color: CanvasColor,
  ) -> crate::Result<()> {
    self.inner.stroke_rounded_rect(rect, stroke_width, color)
  }

  /// Draws a picture into `dest` with an optional 4x4 perspective
  /// `transform` (e.g. a card tilted about its outer edge), `opacity`, an
  /// optional rounded-rect `clip`, and an optional Gaussian `blur` sigma
  /// in physical pixels (for blurred/faded edge piles; the transform, clip
  /// and opacity apply to the blurred result).
  ///
  /// A `clip` is axis-aligned in un-transformed space, so it truncates
  /// the perspective quad of a tilted picture; bake rounded corners into
  /// the picture (see `StageCanvas::create_card_surface`) and pass `None`
  /// instead.
  ///
  /// # Errors
  ///
  /// Returns an error when the clip geometry, blur effect, or blur
  /// intermediate bitmap cannot be created.
  pub fn draw_picture(
    &mut self,
    picture: &PictureBitmap,
    dest: &CanvasRect,
    transform: Option<&CanvasTransform>,
    opacity: f32,
    clip: Option<&CanvasRoundedRect>,
    blur: Option<f32>,
  ) -> crate::Result<()> {
    self.inner.draw_picture(
      &picture.inner,
      dest,
      transform,
      opacity,
      clip,
      blur,
    )
  }

  /// Draws single-line text inside `rect` with the system UI font and the
  /// given font size, in physical pixels.
  ///
  /// Text never wraps: line breaks are flattened to spaces, and text that
  /// does not fit on one line is truncated with an ellipsis (`…`).
  /// DirectWrite applies per-run font fallback (including CJK glyphs).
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

  /// Projects a point through a transform the way Direct2D does: the row
  /// vector `(x, y, 0, 1)` multiplied by the matrix, divided by the
  /// resulting `w`.
  fn project(transform: &CanvasTransform, x: f32, y: f32) -> (f32, f32) {
    let w = x * transform.m14 + transform.m44;

    (
      (x * transform.m11 + y * transform.m21 + transform.m41) / w,
      (x * transform.m12 + y * transform.m22 + transform.m42) / w,
    )
  }

  #[test]
  fn y_rotation_at_zero_degrees_is_identity() {
    assert_eq!(
      CanvasTransform::y_rotation(0.0, 100.0, 50.0, 900.0),
      CanvasTransform::identity()
    );
  }

  /// Worked example: a 176 x 112 card at (24, 555) tilted 24° about its
  /// left edge with a perspective distance of 640. The pivot edge keeps
  /// its position and size; the right edge recedes to a depth of
  /// `1 + 176 · sin 24° / 640 = 1.1118`, so it is drawn at
  /// `24 + 176 · cos 24° / 1.1118 = 168.6` and shrinks to
  /// `112 / 1.1118 = 100.7` px, centred on the card's vertical centre
  /// (611): 560.6 to 661.4.
  #[test]
  fn y_rotation_about_the_outer_edge_recedes_the_inner_edge() {
    let transform = CanvasTransform::y_rotation(24.0, 24.0, 611.0, 640.0);

    let (x, top) = project(&transform, 24.0, 555.0);
    assert!((x - 24.0).abs() < 0.1, "pivot x = {x}");
    assert!((top - 555.0).abs() < 0.1, "pivot top = {top}");

    let (x, bottom) = project(&transform, 24.0, 667.0);
    assert!((x - 24.0).abs() < 0.1, "pivot x = {x}");
    assert!((bottom - 667.0).abs() < 0.1, "pivot bottom = {bottom}");

    let (x, top) = project(&transform, 200.0, 555.0);
    assert!((x - 168.6).abs() < 0.1, "inner edge x = {x}");
    assert!((top - 560.6).abs() < 0.1, "inner edge top = {top}");

    let (_, bottom) = project(&transform, 200.0, 667.0);
    assert!((bottom - 661.4).abs() < 0.1, "inner edge bottom = {bottom}");
  }

  /// A negative tilt moves the recession to the left of the pivot, so a
  /// right-docked card tilted about its right edge (212) also recedes
  /// towards the stage: its left edge x = 36 is drawn at
  /// `212 − 144.6 = 67.4` and shrinks to the same 100.7 px.
  #[test]
  fn negative_y_rotation_recedes_the_left_of_the_pivot() {
    let transform =
      CanvasTransform::y_rotation(-24.0, 212.0, 611.0, 640.0);

    let (x, top) = project(&transform, 36.0, 555.0);
    assert!((x - 67.4).abs() < 0.1, "inner edge x = {x}");
    assert!((top - 560.6).abs() < 0.1, "inner edge top = {top}");

    let (x, y) = project(&transform, 212.0, 555.0);
    assert!((x - 212.0).abs() < 0.1 && (y - 555.0).abs() < 0.1);
  }

  /// The pivot point is invariant under any tilt and perspective.
  #[test]
  fn y_rotation_keeps_the_pivot_in_place() {
    let transform = CanvasTransform::y_rotation(37.0, 40.0, 80.0, 500.0);

    let (x, y) = project(&transform, 40.0, 80.0);

    assert!((x - 40.0).abs() < 1e-3, "pivot x = {x}");
    assert!((y - 80.0).abs() < 1e-3, "pivot y = {y}");
  }
}
