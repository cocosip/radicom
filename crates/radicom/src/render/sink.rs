//! Row-oriented render output (design §7.1, P2).

use crate::error::Error;

use super::info::ImageInfo;
use super::RawImage;

/// Byte format of one output row.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowFormat {
    /// Four bytes per pixel: blue, green, red, alpha.
    Bgra8,
    /// One little-endian `u16` per pixel: 16-bit display luminance.
    Gray16,
    /// Four little-endian `u16` per pixel: red, green, blue, alpha.
    Rgba16,
    /// Four little-endian `f32` per pixel: red, green, blue, alpha in 0..=1.
    F32,
}

impl RowFormat {
    /// Bytes per pixel in this format.
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            RowFormat::Bgra8 => 4,
            RowFormat::Gray16 => 2,
            RowFormat::Rgba16 => 8,
            RowFormat::F32 => 16,
        }
    }
}

/// Geometry and format of the output the engine is about to write.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageLayout {
    /// Output region width in pixels.
    pub width: u32,
    /// Output region height in pixels.
    pub height: u32,
    /// Region origin in the final output image; `(0, 0)` for a whole frame.
    pub origin: (u32, u32),
    /// Row byte format.
    pub format: RowFormat,
    /// Whether the output pixels are colour: palette/RGB/YBR, an output
    /// colormap, or any overlay composited on this frame.
    pub color: bool,
}

/// Streaming render output.
///
/// Rows are written in order. An error from any method aborts the render: the
/// engine stops calling the sink and does not call `end`.
pub trait ImageSink {
    /// The row format this sink wants. The engine negotiates through this
    /// method; the default is 8-bit BGRA.
    fn preferred_format(&self) -> RowFormat {
        RowFormat::Bgra8
    }

    /// Starts a render. `layout` describes the output region.
    fn begin(&mut self, info: &ImageInfo, layout: ImageLayout) -> Result<(), Error>;
    /// Writes one output row (`y` is region-local).
    fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error>;
    /// Finishes the render (container trailer).
    fn end(&mut self) -> Result<(), Error>;

    /// Starts one frame of a sequence, before [`Self::begin`].
    ///
    /// Only [`DicomImage::render_sequence_into`](crate::render::DicomImage::render_sequence_into)
    /// calls it; single-frame renders go straight to [`Self::begin`]. A sink
    /// that assembles a sequence (e.g. APNG) uses it to delimit frames.
    fn frame_begin(&mut self, _info: &ImageInfo, _layout: ImageLayout) -> Result<(), Error> {
        Ok(())
    }

    /// Ends one frame of a sequence, after [`Self::end`].
    fn frame_end(&mut self) -> Result<(), Error> {
        Ok(())
    }

    /// Optional zero-copy target for an output row band: `(row slice, row
    /// stride in bytes)`. Bands are disjoint; when `Some`, the engine writes
    /// directly instead of calling [`Self::row`].
    fn band_target(&mut self, _y0: u32, _rows: u32) -> Option<(&mut [u8], usize)> {
        None
    }
}

/// An [`ImageSink`] writing into a whole [`RawImage`] or a region of one.
pub struct RawImageSink<'a> {
    image: &'a mut RawImage,
    origin: (u32, u32),
    width: u32,
    height: u32,
}

impl<'a> RawImageSink<'a> {
    /// Writes a whole frame.
    pub fn new(image: &'a mut RawImage) -> Self {
        RawImageSink {
            image,
            origin: (0, 0),
            width: 0,
            height: 0,
        }
    }

    /// Writes an output region whose top-left pixel is `origin`.
    pub fn with_origin(image: &'a mut RawImage, origin: (u32, u32)) -> Self {
        RawImageSink {
            image,
            origin,
            width: 0,
            height: 0,
        }
    }
}

impl ImageSink for RawImageSink<'_> {
    fn begin(&mut self, _info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
        let right = self.origin.0.checked_add(layout.width);
        let bottom = self.origin.1.checked_add(layout.height);
        if right.is_none_or(|right| right > self.image.width())
            || bottom.is_none_or(|bottom| bottom > self.image.height())
        {
            return Err(Error::other(format!(
                "{}x{} output at ({}, {}) does not fit a {}x{} image",
                layout.width,
                layout.height,
                self.origin.0,
                self.origin.1,
                self.image.width(),
                self.image.height()
            )));
        }
        self.width = layout.width;
        self.height = layout.height;
        Ok(())
    }

    fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error> {
        if y >= self.height {
            return Err(Error::other(format!(
                "row {y} is outside a {}-row output",
                self.height
            )));
        }
        let row_bytes = self.width as usize * 4;
        if row.len() != row_bytes {
            return Err(Error::other(format!(
                "row {y} has {} bytes, expected {row_bytes}",
                row.len()
            )));
        }
        let stride = self.image.width() as usize * 4;
        let start = (self.origin.1 as usize + y as usize) * stride + self.origin.0 as usize * 4;
        self.image.as_bytes_mut()[start..start + row_bytes].copy_from_slice(row);
        Ok(())
    }

    fn band_target(&mut self, y0: u32, rows: u32) -> Option<(&mut [u8], usize)> {
        let end = y0.checked_add(rows)?;
        if rows == 0 || end > self.height {
            return None;
        }
        let stride = self.image.width() as usize * 4;
        let start = (self.origin.1 as usize + y0 as usize) * stride + self.origin.0 as usize * 4;
        let len = (rows as usize - 1) * stride + self.width as usize * 4;
        let bytes = self.image.as_bytes_mut();
        bytes
            .get_mut(start..start + len)
            .map(|target| (target, stride))
    }

    fn end(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// A row destination for backends that do not want to implement [`ImageSink`]
/// directly, such as a GPU texture upload (design §13 F8).
pub trait RowTarget {
    /// Called once before the first row.
    fn begin(&mut self, format: RowFormat, width: u32, height: u32) -> Result<(), Error>;
    /// Uploads one row in `format`, top to bottom.
    fn upload_row(&mut self, y: u32, row: &[u8]) -> Result<(), Error>;
    /// Called once after the last row.
    fn finish(&mut self) -> Result<(), Error>;
}

/// Adapts a [`RowTarget`] to [`ImageSink`]; nothing is buffered.
#[derive(Debug, Clone)]
pub struct RowSink<T> {
    target: T,
}

impl<T> RowSink<T> {
    /// Wraps `target`.
    pub fn new(target: T) -> Self {
        RowSink { target }
    }

    /// Returns the wrapped target when the render is finished.
    pub fn into_inner(self) -> T {
        self.target
    }
}

impl<T: RowTarget> ImageSink for RowSink<T> {
    fn begin(&mut self, _info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
        self.target
            .begin(layout.format, layout.width, layout.height)
    }

    fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error> {
        self.target.upload_row(y, row)
    }

    fn end(&mut self) -> Result<(), Error> {
        self.target.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::info::ImageInfo;

    fn image(width: u32, height: u32) -> RawImage {
        RawImage::new(
            width,
            height,
            vec![0u8; width as usize * height as usize * 4],
        )
    }

    #[test]
    fn band_target_writes_only_disjoint_rows() {
        let mut image = image(4, 3);
        {
            let mut sink = RawImageSink::new(&mut image);
            let layout = ImageLayout {
                width: 4,
                height: 3,
                origin: (0, 0),
                format: RowFormat::Bgra8,
                color: false,
            };
            sink.begin(&info(), layout).unwrap();
            let (target, stride) = sink.band_target(1, 1).unwrap();
            assert_eq!(stride, 16);
            assert_eq!(target.len(), 16);
            target.fill(7);
            sink.end().unwrap();
        }
        assert_eq!(&image.as_bytes()[16..32], &[7u8; 16]);
        assert_eq!(image.as_bytes()[0], 0);
    }

    fn info() -> ImageInfo {
        let mut ds = crate::model::dataset::Dataset::new();
        ds.insert_value(crate::model::tag::Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_value(crate::model::tag::Tag::ROWS, 1u16);
        ds.insert_value(crate::model::tag::Tag::COLUMNS, 1u16);
        ds.insert_value(crate::model::tag::Tag::BITS_ALLOCATED, 8u16);
        ds.insert_str(
            crate::model::tag::Tag::PHOTOMETRIC_INTERPRETATION,
            crate::model::vr::Vr::Cs,
            "MONOCHROME2",
        );
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                crate::model::tag::Tag::PIXEL_DATA,
                crate::model::vr::Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![0u8])),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ImageInfo::from_dataset(&ds, 0).unwrap()
    }
}
