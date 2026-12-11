//! `image` crate adapters for radicom's rendered output (design §13 F7).
//!
//! The core crate stays free of an image dependency; this crate is the only
//! bridge. 8-bit conversions use the renderer's BGRA rows; 16-bit conversions
//! read `DicomImage::render16` (Gray16/Rgba16 little-endian).
//!
//! Three entry points cover the ways this is used: [`RgbaSink`] is an
//! [`ImageSink`] that renders straight into an `image::RgbaImage` without
//! materialising a [`RawImage`] first, the
//! [`rotate`]/[`resize`]/[`crop`] helpers wrap `image::imageops` for any pixel
//! depth, and the `encode*_with_format` functions encode to memory.
//!
//! # Examples
//!
//! ```
//! use image::ImageFormat;
//! use radicom::render::DicomImage;
//! use radicom_image::{encode_with_format, from_rgba8, render_rgba8};
//! # use radicom::model::dataset::Dataset;
//! # use radicom::model::vr::Vr;
//! # use radicom::Tag;
//! # fn sample() -> Dataset {
//! #     let mut dataset = Dataset::new();
//! #     dataset.insert_value(Tag::ROWS, 2u16);
//! #     dataset.insert_value(Tag::COLUMNS, 2u16);
//! #     dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
//! #     dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
//! #     dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
//! #     dataset.insert_value(Tag::BITS_STORED, 8u16);
//! #     dataset.insert_value(Tag::HIGH_BIT, 7u16);
//! #     dataset.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
//! #     dataset.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
//! #     dataset.set_transfer_syntax(
//! #         radicom::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
//! #     );
//! #     radicom::pixel::PixelData::create_new(&mut dataset)
//! #         .unwrap()
//! #         .add_frame([10u8, 40, 70, 100])
//! #         .unwrap();
//! #     dataset
//! # }
//! # fn demo() -> Result<(), radicom::Error> {
//! let image = DicomImage::from_dataset(&sample())?;
//!
//! // Render into an `image` buffer.
//! let rgba = render_rgba8(&image)?;
//! assert_eq!((rgba.width(), rgba.height()), (2, 2));
//!
//! // Encode from memory in any format `image` supports (PNG/JPEG/TIFF/WebP).
//! let png = encode_with_format(&from_rgba8(&rgba), ImageFormat::Png)?;
//! assert_eq!(&png[..4], b"\x89PNG");
//! # Ok(())
//! # }
//! # demo().unwrap();
//! ```

use std::io::Cursor;

use image::imageops::FilterType;
use image::{
    DynamicImage, GenericImageView, GrayImage, ImageBuffer, Luma, Pixel, Rgb, RgbImage, Rgba,
    RgbaImage,
};

use radicom::error::Error;
use radicom::render::{
    DicomImage, ImageInfo, ImageLayout, ImageSink, RawImage, RenderedImage16, RowFormat,
};

/// Converts a rendered BGRA image to an 8-bit RGBA image.
pub fn to_rgba8(image: &RawImage) -> RgbaImage {
    let mut out = RgbaImage::new(image.width(), image.height());
    for (target, source) in out.pixels_mut().zip(image.as_bytes().as_chunks::<4>().0) {
        *target = Rgba([source[2], source[1], source[0], source[3]]);
    }
    out
}

/// Converts a rendered BGRA image to an 8-bit RGB image (alpha dropped).
pub fn to_rgb8(image: &RawImage) -> RgbImage {
    let mut out = RgbImage::new(image.width(), image.height());
    for (target, source) in out.pixels_mut().zip(image.as_bytes().as_chunks::<4>().0) {
        *target = Rgb([source[2], source[1], source[0]]);
    }
    out
}

/// Converts a rendered BGRA image to an 8-bit grayscale image (blue channel,
/// matching the renderer's gray output).
pub fn to_gray8(image: &RawImage) -> GrayImage {
    let mut out = GrayImage::new(image.width(), image.height());
    for (target, source) in out.pixels_mut().zip(image.as_bytes().as_chunks::<4>().0) {
        *target = Luma([source[0]]);
    }
    out
}

/// Converts an 8-bit RGBA image to the renderer's BGRA layout.
///
/// # Panics
///
/// Panics when `image` has a zero width or height: [`RawImage`] has no
/// zero-sized form.
pub fn from_rgba8(image: &RgbaImage) -> RawImage {
    let mut bytes = Vec::with_capacity(image.len() * 4);
    for pixel in image.pixels() {
        bytes.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    RawImage::new(image.width(), image.height(), bytes)
}

/// Converts an 8-bit RGB image to the renderer's BGRA layout (opaque).
///
/// # Panics
///
/// Panics when `image` has a zero width or height: [`RawImage`] has no
/// zero-sized form.
pub fn from_rgb8(image: &RgbImage) -> RawImage {
    let mut bytes = Vec::with_capacity(image.len() * 4);
    for pixel in image.pixels() {
        bytes.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0xFF]);
    }
    RawImage::new(image.width(), image.height(), bytes)
}

/// Converts an 8-bit grayscale image to the renderer's BGRA layout (opaque).
///
/// # Panics
///
/// Panics when `image` has a zero width or height: [`RawImage`] has no
/// zero-sized form.
pub fn from_gray8(image: &GrayImage) -> RawImage {
    let mut bytes = Vec::with_capacity(image.len() * 4);
    for pixel in image.pixels() {
        bytes.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 0xFF]);
    }
    RawImage::new(image.width(), image.height(), bytes)
}

/// Renders `image` and converts the current frame to RGBA8.
pub fn render_rgba8(image: &DicomImage) -> Result<RgbaImage, Error> {
    image.render().map(|rendered| to_rgba8(&rendered))
}

/// Renders `image` and converts the current frame to RGB8.
pub fn render_rgb8(image: &DicomImage) -> Result<RgbImage, Error> {
    image.render().map(|rendered| to_rgb8(&rendered))
}

/// Renders `image` and converts the current frame to grayscale8.
pub fn render_gray8(image: &DicomImage) -> Result<GrayImage, Error> {
    image.render().map(|rendered| to_gray8(&rendered))
}

/// Converts a Gray16 render to an `image` 16-bit luma image.
pub fn gray16_image(rendered: &RenderedImage16) -> Result<ImageBuffer<Luma<u16>, Vec<u16>>, Error> {
    if rendered.format != RowFormat::Gray16 {
        return Err(Error::other("gray16_image needs a Gray16 render"));
    }
    let samples: Vec<u16> = rendered
        .bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    ImageBuffer::from_raw(rendered.width, rendered.height, samples)
        .ok_or_else(|| Error::other("the Gray16 render size does not match its buffer"))
}

/// Converts an Rgba16 render to an `image` 16-bit RGBA image.
pub fn rgba16_image(rendered: &RenderedImage16) -> Result<ImageBuffer<Rgba<u16>, Vec<u16>>, Error> {
    if rendered.format != RowFormat::Rgba16 {
        return Err(Error::other("rgba16_image needs an Rgba16 render"));
    }
    let samples: Vec<u16> = rendered
        .bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    ImageBuffer::from_raw(rendered.width, rendered.height, samples)
        .ok_or_else(|| Error::other("the Rgba16 render size does not match its buffer"))
}

/// Renders `image` at 16-bit grayscale precision.
pub fn render16_gray(image: &DicomImage) -> Result<ImageBuffer<Luma<u16>, Vec<u16>>, Error> {
    let rendered = image.render16(RowFormat::Gray16)?;
    gray16_image(&rendered)
}

/// Renders `image` at 16-bit RGBA precision (display-range expansion).
pub fn render16_rgba(image: &DicomImage) -> Result<ImageBuffer<Rgba<u16>, Vec<u16>>, Error> {
    let rendered = image.render16(RowFormat::Rgba16)?;
    rgba16_image(&rendered)
}

/// Encodes `image` with an `image` encoder (PNG/JPEG/WebP/TIFF features are on).
pub fn save_with_format(
    image: &RawImage,
    path: impl AsRef<std::path::Path>,
    format: image::ImageFormat,
) -> Result<(), Error> {
    to_rgba8(image)
        .save_with_format(path, format)
        .map_err(|error| Error::other(format!("image encoding failed: {error}")))
}

/// Encodes `image` as RGB, for formats without alpha such as JPEG.
pub fn save_rgb_with_format(
    image: &RawImage,
    path: impl AsRef<std::path::Path>,
    format: image::ImageFormat,
) -> Result<(), Error> {
    to_rgb8(image)
        .save_with_format(path, format)
        .map_err(|error| Error::other(format!("image encoding failed: {error}")))
}

/// A rendered BGRA row stream written straight into an `image::RgbaImage`
/// (design §13 F7).
///
/// A sink built with [`RgbaSink::new`] allocates its buffer in
/// [`ImageSink::begin`] from the layout the engine reports, so the output size
/// after transform and scale never has to be guessed. One built with
/// [`RgbaSink::with_image`] writes into an existing buffer and `begin` rejects a
/// region that does not fit it.
///
/// Rows arrive in BGRA order. They are written directly into the buffer and
/// converted to RGBA in place by [`ImageSink::end`], so a whole frame costs one
/// channel swap and no per-row copy. A render that aborts before `end` leaves
/// its rows in BGRA order; [`RgbaSink::into_image`] and [`RgbaSink::take_image`]
/// finish a pending conversion.
pub struct RgbaSink {
    image: Option<RgbaImage>,
    width: u32,
    height: u32,
    origin: (u32, u32),
    format: RowFormat,
    started: bool,
    pending: bool,
}

impl Default for RgbaSink {
    fn default() -> Self {
        Self::new()
    }
}

impl RgbaSink {
    /// A sink that allocates its RGBA buffer when [`ImageSink::begin`] reports
    /// the output layout. The buffer spans the region's origin plus its size,
    /// which is exactly the output size for a whole-frame render.
    pub fn new() -> Self {
        RgbaSink {
            image: None,
            width: 0,
            height: 0,
            origin: (0, 0),
            format: RowFormat::Bgra8,
            started: false,
            pending: false,
        }
    }

    /// A sink writing into `image`; [`ImageSink::begin`] rejects a region that
    /// does not fit it.
    pub fn with_image(image: RgbaImage) -> Self {
        RgbaSink {
            image: Some(image),
            ..Self::new()
        }
    }

    /// The image the sink holds, after finishing a pending channel swap.
    pub fn image(&mut self) -> Option<&RgbaImage> {
        self.finish();
        self.image.as_ref()
    }

    /// Consumes the sink and returns its image, if a render began or an image
    /// was supplied.
    pub fn into_image(mut self) -> Option<RgbaImage> {
        self.finish();
        self.image
    }

    /// Takes the image out of the sink, leaving it empty so the next `begin`
    /// allocates a fresh buffer.
    pub fn take_image(&mut self) -> Option<RgbaImage> {
        self.finish();
        self.started = false;
        self.image.take()
    }

    /// Swaps the pending BGRA rows to RGBA in place, once.
    fn finish(&mut self) {
        if !self.pending {
            return;
        }
        self.pending = false;
        if let Some(image) = self.image.as_mut() {
            let stride = image.width() as usize * 4;
            let start_x = self.origin.0 as usize * 4;
            let row_bytes = self.width as usize * 4;
            let bytes: &mut [u8] = image;
            for row in 0..self.height as usize {
                let start = (self.origin.1 as usize + row) * stride + start_x;
                if let Some(pixels) = bytes.get_mut(start..start + row_bytes) {
                    for pixel in pixels.as_chunks_mut::<4>().0 {
                        pixel.swap(0, 2);
                    }
                }
            }
        }
    }
}

impl ImageSink for RgbaSink {
    fn begin(&mut self, _info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
        self.finish();
        if layout.format != RowFormat::Bgra8 {
            return Err(Error::other(format!(
                "RgbaSink needs BGRA8 rows, the layout has {:?}",
                layout.format
            )));
        }
        if layout.width == 0 || layout.height == 0 {
            return Err(Error::other("the output region is empty"));
        }
        let Some((right, bottom)) = layout
            .origin
            .0
            .checked_add(layout.width)
            .zip(layout.origin.1.checked_add(layout.height))
        else {
            return Err(Error::other("the output region overflows its origin"));
        };
        if let Some(image) = self.image.as_ref() {
            if right > image.width() || bottom > image.height() {
                return Err(Error::other(format!(
                    "{}x{} output at ({}, {}) does not fit a {}x{} image",
                    layout.width,
                    layout.height,
                    layout.origin.0,
                    layout.origin.1,
                    image.width(),
                    image.height()
                )));
            }
        } else {
            if (right as usize)
                .checked_mul(bottom as usize)
                .and_then(|pixels| pixels.checked_mul(4))
                .is_none()
            {
                return Err(Error::other(format!(
                    "a {right}x{bottom} RGBA buffer overflows usize"
                )));
            }
            self.image = Some(RgbaImage::new(right, bottom));
        }
        self.width = layout.width;
        self.height = layout.height;
        self.origin = layout.origin;
        self.format = layout.format;
        self.started = true;
        self.pending = true;
        Ok(())
    }

    fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error> {
        let image = match self.image.as_mut() {
            Some(image) if self.started => image,
            _ => return Err(Error::other("row before begin or after end")),
        };
        if y >= self.height {
            return Err(Error::other(format!(
                "row {y} is outside a {}-row region",
                self.height
            )));
        }
        let row_bytes = self.width as usize * self.format.bytes_per_pixel();
        if row.len() != row_bytes {
            return Err(Error::other(format!(
                "row {y} has {} bytes, expected {row_bytes}",
                row.len()
            )));
        }
        let stride = image.width() as usize * 4;
        let start = (self.origin.1 as usize + y as usize) * stride + self.origin.0 as usize * 4;
        let bytes: &mut [u8] = image;
        match bytes.get_mut(start..start + row_bytes) {
            Some(target) => {
                target.copy_from_slice(row);
                Ok(())
            }
            None => Err(Error::other("the row falls outside the RGBA buffer")),
        }
    }

    fn band_target(&mut self, y0: u32, rows: u32) -> Option<(&mut [u8], usize)> {
        let image = self.image.as_mut()?;
        if !self.started {
            return None;
        }
        let end = y0.checked_add(rows)?;
        if rows == 0 || end > self.height {
            return None;
        }
        let stride = image.width() as usize * 4;
        let start = (self.origin.1 as usize + y0 as usize) * stride + self.origin.0 as usize * 4;
        let len = (rows as usize - 1) * stride + self.width as usize * 4;
        let bytes: &mut [u8] = image;
        bytes
            .get_mut(start..start + len)
            .map(|target| (target, stride))
    }

    fn end(&mut self) -> Result<(), Error> {
        if !self.started {
            return Err(Error::other("end without begin"));
        }
        self.finish();
        self.started = false;
        Ok(())
    }
}

/// Renders `image` into an [`RgbaSink`] and returns the RGBA image.
///
/// The sink sizes its buffer from the layout reported in [`ImageSink::begin`],
/// so a transform or scale needs no up-front size.
pub fn render_rgba_sink(image: &DicomImage) -> Result<RgbaImage, Error> {
    let mut sink = RgbaSink::new();
    image.render_into(&mut sink)?;
    sink.into_image()
        .ok_or_else(|| Error::other("the render never opened the RGBA sink"))
}

/// An owned `image` buffer in the source image's pixel type.
pub type OwnedImage<P> = ImageBuffer<P, Vec<<P as Pixel>::Subpixel>>;

/// Rotates `image` clockwise by `degrees`.
///
/// Only 90, 180 and 270 degrees are applied; `degrees` is normalised modulo 360
/// like radicom's `SpatialTransform::rotation`. Any other angle returns an
/// unchanged copy, matching `SpatialTransform::apply_to`, which honours right
/// angles only. Works over any `image::GenericImageView`, so 8-bit and 16-bit
/// (e.g. `Luma<u16>`) buffers both go through it.
pub fn rotate<I>(image: &I, degrees: i32) -> OwnedImage<I::Pixel>
where
    I: GenericImageView,
    I::Pixel: 'static,
{
    match degrees.rem_euclid(360) {
        90 => image::imageops::rotate90(image),
        180 => image::imageops::rotate180(image),
        270 => image::imageops::rotate270(image),
        _ => clone_image(image),
    }
}

/// Resizes `image` to `width` x `height` with the `image` resampling `filter`.
pub fn resize<I>(image: &I, width: u32, height: u32, filter: FilterType) -> OwnedImage<I::Pixel>
where
    I: GenericImageView,
    I::Pixel: 'static,
{
    image::imageops::resize(image, width, height, filter)
}

/// Copies the `width` x `height` rectangle at (`x`, `y`) out of `image`.
///
/// An empty rectangle or one that leaves the image is an error, not a panic or
/// a silently clamped result.
pub fn crop<I>(
    image: &I,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> Result<OwnedImage<I::Pixel>, Error>
where
    I: GenericImageView + 'static,
{
    if width == 0 || height == 0 {
        return Err(Error::other("a crop needs a non-zero width and height"));
    }
    let right = x.checked_add(width);
    let bottom = y.checked_add(height);
    if right.is_none_or(|right| right > image.width())
        || bottom.is_none_or(|bottom| bottom > image.height())
    {
        return Err(Error::other(format!(
            "crop {width}x{height} at ({x}, {y}) exceeds the {}x{} image",
            image.width(),
            image.height()
        )));
    }
    Ok(image::imageops::crop_imm(image, x, y, width, height).to_image())
}

/// Copies a generic image into an owned buffer with the same pixel type.
fn clone_image<I>(image: &I) -> OwnedImage<I::Pixel>
where
    I: GenericImageView,
{
    let mut out = ImageBuffer::new(image.width(), image.height());
    for (x, y, pixel) in image.pixels() {
        out.put_pixel(x, y, pixel);
    }
    out
}

/// Encodes `image` as RGBA into memory with an `image` encoder.
///
/// A format without an alpha channel (JPEG) needs [`encode_rgb_with_format`].
pub fn encode_with_format(image: &RawImage, format: image::ImageFormat) -> Result<Vec<u8>, Error> {
    let rgba = to_rgba8(image);
    let mut cursor = Cursor::new(Vec::new());
    rgba.write_to(&mut cursor, format)
        .map_err(|error| Error::other(format!("image encoding failed: {error}")))?;
    Ok(cursor.into_inner())
}

/// Encodes `image` as RGB into memory, for alpha-less formats such as JPEG.
pub fn encode_rgb_with_format(
    image: &RawImage,
    format: image::ImageFormat,
) -> Result<Vec<u8>, Error> {
    let rgb = to_rgb8(image);
    let mut cursor = Cursor::new(Vec::new());
    rgb.write_to(&mut cursor, format)
        .map_err(|error| Error::other(format!("image encoding failed: {error}")))?;
    Ok(cursor.into_inner())
}

/// Encodes a 16-bit render into memory: `Gray16` as luma, `Rgba16` as RGBA.
///
/// `F32` has no 16-bit `image` container, so it is an error. A format whose
/// encoder only stores 8-bit samples (e.g. JPEG) still encodes, with the
/// precision reduction the `image` crate applies for that format.
pub fn encode16_with_format(
    rendered: &RenderedImage16,
    format: image::ImageFormat,
) -> Result<Vec<u8>, Error> {
    let dynamic = match rendered.format {
        RowFormat::Gray16 => DynamicImage::ImageLuma16(gray16_image(rendered)?),
        RowFormat::Rgba16 => DynamicImage::ImageRgba16(rgba16_image(rendered)?),
        _ => {
            return Err(Error::other(
                "16-bit encoding needs a Gray16 or Rgba16 render",
            ))
        }
    };
    let mut cursor = Cursor::new(Vec::new());
    dynamic
        .write_to(&mut cursor, format)
        .map_err(|error| Error::other(format!("image encoding failed: {error}")))?;
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use radicom::model::dataset::Dataset;
    use radicom::model::vr::Vr;
    use radicom::pixel::PixelData;
    use radicom::render::PixelRect;
    use radicom::Tag;

    /// Records the layout the engine reports in `begin`, so a test can drive an
    /// [`RgbaSink`] directly: [`ImageLayout`] is `#[non_exhaustive]` and cannot
    /// be built outside the core crate.
    struct LayoutCapture {
        info: Option<ImageInfo>,
        layout: Option<ImageLayout>,
    }

    impl LayoutCapture {
        fn new() -> Self {
            LayoutCapture {
                info: None,
                layout: None,
            }
        }

        fn take(&mut self) -> (ImageInfo, ImageLayout) {
            (
                self.info.take().expect("begin reports the info"),
                self.layout.take().expect("begin reports the layout"),
            )
        }
    }

    impl ImageSink for LayoutCapture {
        fn begin(&mut self, info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
            self.info = Some(info.clone());
            self.layout = Some(layout);
            Ok(())
        }

        fn row(&mut self, _y: u32, _row: &[u8]) -> Result<(), Error> {
            Ok(())
        }

        fn end(&mut self) -> Result<(), Error> {
            Ok(())
        }
    }

    /// The layout the engine reports for `rect` of the 2x2 gray fixture.
    fn region_layout(rect: PixelRect) -> (ImageInfo, ImageLayout) {
        let ds = gray_dataset();
        let image = DicomImage::from_dataset(&ds).unwrap();
        let mut capture = LayoutCapture::new();
        image.render_region_into(rect, &mut capture).unwrap();
        capture.take()
    }

    /// A two-pixel BGRA image with distinct channels.
    fn two_pixel_raw() -> RawImage {
        let mut raw = RawImage::new(2, 1, vec![0; 8]);
        raw.as_bytes_mut()
            .copy_from_slice(&[1, 2, 3, 255, 4, 5, 6, 255]);
        raw
    }

    fn gray_dataset() -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, 2u16);
        ds.insert_value(Tag::COLUMNS, 2u16);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
        let mut pixel = PixelData::create_new(&mut ds).unwrap();
        pixel.add_frame([10u8, 20, 30, 40]).unwrap();
        ds
    }

    #[test]
    fn bgra_round_trips_through_rgba8() {
        let mut raw = RawImage::new(2, 1, vec![0; 8]);
        raw.as_bytes_mut()
            .copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let rgba = to_rgba8(&raw);
        assert_eq!(rgba.get_pixel(0, 0), &Rgba([3, 2, 1, 4]));
        assert_eq!(from_rgba8(&rgba).as_bytes(), raw.as_bytes());
    }

    #[test]
    fn rendering_uses_the_display_pipeline() {
        let ds = gray_dataset();
        let image = DicomImage::from_dataset(&ds).unwrap();
        let rgba = render_rgba8(&image).unwrap();
        assert_eq!(rgba.dimensions(), (2, 2));
        // Window centre 128 / width 256 maps the stored values straight through.
        assert_eq!(rgba.get_pixel(0, 0).0, [10, 10, 10, 255]);
        let gray = render_gray8(&image).unwrap();
        assert_eq!(gray.get_pixel(1, 1).0, [40]);
    }

    #[test]
    fn gray16_becomes_a_16_bit_image() {
        let ds = gray_dataset();
        let image = DicomImage::from_dataset(&ds).unwrap();
        let gray = render16_gray(&image).unwrap();
        assert_eq!(gray.dimensions(), (2, 2));
        assert!(gray.get_pixel(0, 0).0[0] > 0);
    }

    #[test]
    fn rgb_and_gray_conversions_cover_every_channel() {
        let mut raw = RawImage::new(2, 1, vec![0; 8]);
        raw.as_bytes_mut()
            .copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let rgb = to_rgb8(&raw);
        assert_eq!(rgb.get_pixel(0, 0), &Rgb([3, 2, 1]));
        assert_eq!(rgb.get_pixel(1, 0), &Rgb([7, 6, 5]));
        let gray = to_gray8(&raw);
        assert_eq!(gray.get_pixel(0, 0).0, [1]);
        assert_eq!(gray.get_pixel(1, 0).0, [5]);

        let mut rgb_image = RgbImage::new(1, 1);
        rgb_image.put_pixel(0, 0, Rgb([9, 8, 7]));
        assert_eq!(from_rgb8(&rgb_image).as_bytes(), &[7, 8, 9, 255]);
        let mut gray_image = GrayImage::new(1, 1);
        gray_image.put_pixel(0, 0, Luma([6]));
        assert_eq!(from_gray8(&gray_image).as_bytes(), &[6, 6, 6, 255]);
    }

    #[test]
    fn rgb_render_and_16_bit_rgba_are_converted() {
        let ds = gray_dataset();
        let image = DicomImage::from_dataset(&ds).unwrap();
        let rgb = render_rgb8(&image).unwrap();
        assert_eq!(rgb.dimensions(), (2, 2));
        let rgba = render16_rgba(&image).unwrap();
        assert_eq!(rgba.dimensions(), (2, 2));
        assert!(rgba.get_pixel(0, 0).0[0] > 0);

        let gray = image.render16(RowFormat::Gray16).unwrap();
        assert!(rgba16_image(&gray).is_err());
        let colour = image.render16(RowFormat::Rgba16).unwrap();
        assert!(gray16_image(&colour).is_err());
    }

    #[test]
    fn encoded_formats_round_trip() {
        let mut raw = RawImage::new(2, 1, vec![0; 8]);
        raw.as_bytes_mut()
            .copy_from_slice(&[1, 2, 3, 255, 4, 5, 6, 255]);
        let stem = std::env::temp_dir().join(format!(
            "radicom-image-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let png = stem.with_extension("png");
        save_with_format(&raw, &png, image::ImageFormat::Png).unwrap();
        let decoded = image::open(&png).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0), &Rgba([3, 2, 1, 255]));
        std::fs::remove_file(&png).ok();

        let jpeg = stem.with_extension("jpg");
        save_rgb_with_format(&raw, &jpeg, image::ImageFormat::Jpeg).unwrap();
        assert!(image::open(&jpeg).is_ok());
        std::fs::remove_file(&jpeg).ok();
    }

    #[test]
    fn rgba_sink_renders_into_an_owned_image() {
        let ds = gray_dataset();
        let image = DicomImage::from_dataset(&ds).unwrap();
        let mut sink = RgbaSink::new();
        image.render_into(&mut sink).unwrap();
        let rgba = sink.into_image().unwrap();
        assert_eq!(rgba.dimensions(), (2, 2));
        assert_eq!(rgba.get_pixel(0, 0).0, [10, 10, 10, 255]);
        assert_eq!(rgba.get_pixel(1, 0).0, [20, 20, 20, 255]);
        assert_eq!(rgba.get_pixel(0, 1).0, [30, 30, 30, 255]);
        assert_eq!(rgba.get_pixel(1, 1).0, [40, 40, 40, 255]);
    }

    #[test]
    fn render_rgba_sink_sizes_itself_from_the_layout() {
        let ds = gray_dataset();
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        image.set_scale(2.0);
        let rgba = render_rgba_sink(&image).unwrap();
        assert_eq!(rgba.dimensions(), (4, 4));
        assert_eq!(rgba.get_pixel(0, 0).0, [10, 10, 10, 255]);
        assert_eq!(rgba.get_pixel(3, 3).0, [40, 40, 40, 255]);
    }

    #[test]
    fn rgba_sink_writes_rows_at_the_layout_origin() {
        let (info, layout) = region_layout(PixelRect::new(1, 0, 1, 2));
        assert_eq!(layout.origin, (1, 0));
        let mut sink = RgbaSink::with_image(RgbaImage::new(2, 2));
        sink.begin(&info, layout).unwrap();
        assert!(
            sink.row(0, &[0u8; 3]).is_err(),
            "a row shorter than the negotiated format is an error"
        );
        sink.row(0, &[1, 2, 3, 4]).unwrap();
        sink.row(1, &[5, 6, 7, 8]).unwrap();
        assert!(sink.row(2, &[0u8; 4]).is_err(), "the region has two rows");
        sink.end().unwrap();
        assert!(sink.row(0, &[0u8; 4]).is_err(), "the render has ended");
        assert!(sink.image().is_some());
        let rgba = sink.take_image().unwrap();
        assert!(sink.image().is_none());
        assert_eq!(rgba.get_pixel(1, 0).0, [3, 2, 1, 4]);
        assert_eq!(rgba.get_pixel(1, 1).0, [7, 6, 5, 8]);
        assert_eq!(rgba.get_pixel(0, 0).0, [0, 0, 0, 0]);
        assert_eq!(rgba.get_pixel(0, 1).0, [0, 0, 0, 0]);
    }

    #[test]
    fn rgba_sink_band_target_writes_only_the_region_rows() {
        let (info, layout) = region_layout(PixelRect::new(1, 1, 1, 1));
        assert_eq!(layout.origin, (1, 1));
        let mut sink = RgbaSink::with_image(RgbaImage::new(2, 2));
        sink.begin(&info, layout).unwrap();
        let (target, stride) = sink.band_target(0, 1).unwrap();
        assert_eq!(stride, 8);
        target.copy_from_slice(&[1, 2, 3, 4]);
        assert!(sink.band_target(1, 1).is_none(), "the region has one row");
        sink.end().unwrap();
        let rgba = sink.into_image().unwrap();
        assert_eq!(rgba.get_pixel(1, 1).0, [3, 2, 1, 4]);
        assert_eq!(rgba.get_pixel(0, 1).0, [0, 0, 0, 0]);
    }

    #[test]
    fn rgba_sink_rejects_invalid_layouts() {
        let (info, layout) = region_layout(PixelRect::new(1, 1, 1, 1));
        let mut sink = RgbaSink::with_image(RgbaImage::new(2, 2));

        let mut wrong_format = layout;
        wrong_format.format = RowFormat::Gray16;
        assert!(sink.begin(&info, wrong_format).is_err());

        let mut empty = layout;
        empty.width = 0;
        assert!(sink.begin(&info, empty).is_err());

        let mut overflow = layout;
        overflow.origin = (u32::MAX, 0);
        assert!(sink.begin(&info, overflow).is_err());

        let mut too_small = RgbaSink::with_image(RgbaImage::new(1, 1));
        assert!(too_small.begin(&info, layout).is_err());
    }

    #[test]
    fn rgba_sink_rejects_use_before_begin() {
        let mut sink = RgbaSink::default();
        assert!(sink.row(0, &[0u8; 4]).is_err());
        assert!(sink.band_target(0, 1).is_none());
        assert!(sink.end().is_err());
        assert!(sink.take_image().is_none());
        assert!(sink.into_image().is_none());
    }

    #[test]
    fn imageops_rotate_resize_and_crop_preserve_16_bit_values() {
        let image: ImageBuffer<Luma<u16>, Vec<u16>> =
            ImageBuffer::from_raw(2, 2, vec![1, 2, 3, 4]).unwrap();

        let rotated = rotate(&image, 90);
        assert_eq!(rotated.get_pixel(0, 0).0, [3]);
        assert_eq!(rotated.get_pixel(1, 1).0, [2]);
        assert_eq!(rotate(&image, 180).get_pixel(0, 0).0, [4]);
        assert_eq!(rotate(&image, 270).get_pixel(0, 0).0, [2]);
        assert_eq!(
            rotate(&image, 45).get_pixel(1, 0).0,
            [2],
            "a non-right angle returns the image unchanged"
        );

        let resized = resize(&image, 4, 4, FilterType::Nearest);
        assert_eq!(resized.dimensions(), (4, 4));
        assert_eq!(resized.get_pixel(0, 0).0, [1]);
        assert_eq!(resized.get_pixel(3, 3).0, [4]);

        let cropped = crop(&image, 1, 1, 1, 1).unwrap();
        assert_eq!(cropped.get_pixel(0, 0).0, [4]);
        assert!(crop(&image, 1, 1, 2, 1).is_err(), "out of bounds");
        assert!(crop(&image, 0, 0, 0, 1).is_err(), "empty");
    }

    #[test]
    fn imageops_work_for_eight_bit_colour() {
        let image = RgbaImage::from_raw(
            2,
            2,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        )
        .unwrap();
        assert_eq!(rotate(&image, 180).get_pixel(1, 1).0, [1, 2, 3, 4]);
        assert_eq!(rotate(&image, 90).dimensions(), (2, 2));
        assert_eq!(
            resize(&image, 1, 1, FilterType::Triangle).dimensions(),
            (1, 1)
        );
        let cropped = crop(&image, 0, 1, 2, 1).unwrap();
        assert_eq!(cropped.get_pixel(0, 0).0, [9, 10, 11, 12]);
        assert_eq!(cropped.get_pixel(1, 0).0, [13, 14, 15, 16]);
    }

    #[test]
    fn memory_encoders_round_trip_lossless_formats() {
        let raw = two_pixel_raw();
        for format in [image::ImageFormat::Png, image::ImageFormat::Tiff] {
            let bytes = encode_with_format(&raw, format).unwrap();
            let decoded = image::load_from_memory(&bytes).unwrap().to_rgba8();
            assert_eq!(
                decoded.get_pixel(0, 0),
                &Rgba([3, 2, 1, 255]),
                "{format:?} lost a pixel"
            );
            assert_eq!(decoded.get_pixel(1, 0), &Rgba([6, 5, 4, 255]));
        }

        let bytes = encode_rgb_with_format(&raw, image::ImageFormat::Png).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert_eq!(decoded.get_pixel(0, 0), &Rgb([3, 2, 1]));
        assert_eq!(decoded.get_pixel(1, 0), &Rgb([6, 5, 4]));
    }

    #[test]
    fn lossy_memory_encoders_produce_decodable_bytes() {
        let raw = two_pixel_raw();
        for format in [image::ImageFormat::Jpeg, image::ImageFormat::WebP] {
            let bytes = encode_rgb_with_format(&raw, format).unwrap();
            assert!(
                image::load_from_memory(&bytes).is_ok(),
                "{format:?} did not decode"
            );
        }
    }

    #[test]
    fn sixteen_bit_encoder_preserves_samples() {
        let ds = gray_dataset();
        let image = DicomImage::from_dataset(&ds).unwrap();

        let gray = image.render16(RowFormat::Gray16).unwrap();
        let source = gray16_image(&gray).unwrap();
        for format in [image::ImageFormat::Png, image::ImageFormat::Tiff] {
            let bytes = encode16_with_format(&gray, format).unwrap();
            assert_eq!(
                image::load_from_memory(&bytes).unwrap().into_luma16(),
                source,
                "{format:?} lost the Gray16 samples"
            );
        }

        let rgba = image.render16(RowFormat::Rgba16).unwrap();
        let source = rgba16_image(&rgba).unwrap();
        let bytes = encode16_with_format(&rgba, image::ImageFormat::Png).unwrap();
        assert_eq!(
            image::load_from_memory(&bytes).unwrap().into_rgba16(),
            source
        );

        let float = image.render16(RowFormat::F32).unwrap();
        assert!(encode16_with_format(&float, image::ImageFormat::Png).is_err());
    }
}
