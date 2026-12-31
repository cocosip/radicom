//! Typed, band-addressable frame input (design §5.1-§5.4, P2).
//!
//! A `FrameReader` wraps exactly one frame buffer as returned by
//! `PixelData::get_frame` and reads it row band by row band. It never calls
//! `ByteBuffer::data()`: memory sources borrow, file sources fill a scratch
//! buffer.

use std::io::Write;
use std::ops::Range;

use crate::error::Error;
use crate::model::buffer::{FileWindow, MemoryBuffer, SharedBuffer};
use crate::model::dataset::Dataset;
use crate::model::vr::Vr;
use crate::pixel::bit_depth::BitDepth;
use crate::pixel::codec::{codec_registry, StreamHeader, StreamSink};
use crate::pixel::photometric::PhotometricInterpretation;
use crate::pixel::PixelDataRef;

use super::info::ImageInfo;
use super::{decode_render_frame, unsupported};

/// Byte layout of one frame.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameFormat {
    /// One grayscale sample per pixel.
    Mono,
    /// Three samples per pixel; `FrameLayout::planar` selects the layout.
    Rgb,
    /// Full-range YCbCr, three samples per pixel.
    YbrFull,
    /// Full-range YCbCr 4:2:2, interleaved.
    Ybr422,
    /// Studio-range YCbCr 4:2:2, interleaved.
    YbrPartial422,
    /// Studio-range YCbCr 4:2:0, stored as Y/Cb/Cr planes.
    Ybr420,
    /// One palette index per pixel.
    Palette,
}

/// Validated byte layout of a frame and its bands.
///
/// The band representation is native little-endian bytes, except that
/// `BitsAllocated == 1` samples are expanded to one byte per sample (0 or 1).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLayout {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Byte layout of the samples.
    pub format: FrameFormat,
    /// Bit packing of the stored samples.
    pub depth: BitDepth,
    /// Samples per pixel.
    pub samples: u16,
    /// Planar Configuration: `true` means colour-by-plane.
    pub planar: bool,
}

impl FrameLayout {
    /// Builds and validates a layout.
    ///
    /// `depth.stored == 0` is normalised to `BitsAllocated`; the other fields
    /// are validated against the format:
    ///
    /// - zero width or height;
    /// - `BitsAllocated` outside 1/8/16/32, or non-8/16-bit colour;
    /// - `Mono`/`Palette` with `samples != 1`;
    /// - `Rgb`/`YbrFull` with `samples != 3`;
    /// - `Ybr422`/`YbrPartial422` with `samples != 3`, planar or odd width;
    /// - `Ybr420` with `samples != 3`, non-planar or odd width;
    /// - planar `Mono`/`Palette`.
    pub fn new(
        width: u32,
        height: u32,
        format: FrameFormat,
        mut depth: BitDepth,
        samples: u16,
        planar: bool,
    ) -> Result<Self, Error> {
        if width == 0 || height == 0 {
            return Err(unsupported("frame has zero width or height"));
        }
        if !matches!(depth.allocated, 1 | 8 | 16 | 32) {
            if depth.allocated == 64 {
                return Err(unsupported(
                    "64-bit samples are not supported (supported: 1, 8, 16, 32)",
                ));
            }
            return Err(unsupported(&format!(
                "bits allocated {} is not rendered",
                depth.allocated
            )));
        }
        depth.stored = match depth.stored {
            0 => depth.allocated,
            stored => stored.min(depth.allocated),
        };
        match format {
            FrameFormat::Mono | FrameFormat::Palette => {
                if samples != 1 {
                    return Err(unsupported(
                        "single-sample format needs samples per pixel 1",
                    ));
                }
                if planar {
                    return Err(unsupported("single-sample format cannot be planar"));
                }
                if format == FrameFormat::Palette && !matches!(depth.allocated, 8 | 16) {
                    return Err(unsupported("PALETTE COLOR needs 8 or 16 bit samples"));
                }
            }
            FrameFormat::Rgb | FrameFormat::YbrFull => {
                if samples != 3 {
                    return Err(unsupported("three-sample format needs 3 samples per pixel"));
                }
                if !matches!(depth.allocated, 8 | 16) {
                    return Err(unsupported("colour needs 8 or 16 bit samples"));
                }
            }
            FrameFormat::Ybr422 | FrameFormat::YbrPartial422 => {
                if samples != 3 {
                    return Err(unsupported("4:2:2 needs samples per pixel 3"));
                }
                if planar {
                    return Err(unsupported(
                        "subsampled YBR must be interleaved (planar configuration 0)",
                    ));
                }
                if !matches!(depth.allocated, 8 | 16) {
                    return Err(unsupported("4:2:2 needs 8 or 16 bit samples"));
                }
                if !width.is_multiple_of(2) {
                    return Err(unsupported("4:2:2 requires an even number of columns"));
                }
            }
            FrameFormat::Ybr420 => {
                if samples != 3 {
                    return Err(unsupported("4:2:0 needs samples per pixel 3"));
                }
                if !planar {
                    return Err(unsupported("4:2:0 is stored as Y/Cb/Cr planes"));
                }
                if !matches!(depth.allocated, 8 | 16) {
                    return Err(unsupported("4:2:0 needs 8 or 16 bit samples"));
                }
                // The chroma plane has ceil(columns / 2) columns per row, so an
                // odd width leaves the shared luma column of the last pair
                // ambiguous: a band read and a rectangle read would slice the
                // planes differently. Reject it instead of guessing, like 4:2:2.
                if !width.is_multiple_of(2) {
                    return Err(unsupported("4:2:0 requires an even number of columns"));
                }
            }
        }
        Ok(FrameLayout {
            width,
            height,
            format,
            depth,
            samples,
            planar,
        })
    }

    /// Bytes per sample in storage (1-bit samples are expanded to one byte).
    fn sample_bytes(&self) -> usize {
        match self.depth.allocated {
            16 => 2,
            32 => 4,
            _ => 1,
        }
    }

    /// Bytes per row of one plane in the band representation.
    ///
    /// For planar and 4:2:0 layouts this is one plane's row; use
    /// [`Self::frame_len_bytes`] for the whole frame.
    pub fn band_row_bytes(&self) -> usize {
        let unit = self.sample_bytes();
        let width = self.width as usize;
        match self.format {
            FrameFormat::Mono | FrameFormat::Palette => width * unit,
            FrameFormat::Rgb | FrameFormat::YbrFull if self.planar => width * unit,
            FrameFormat::Rgb | FrameFormat::YbrFull => width * 3 * unit,
            FrameFormat::Ybr422 | FrameFormat::YbrPartial422 => (width / 2) * 4 * unit,
            FrameFormat::Ybr420 => width * unit,
        }
    }

    /// Bytes of one complete frame in the band representation.
    pub fn frame_len_bytes(&self) -> usize {
        let unit = self.sample_bytes();
        let width = self.width as usize;
        let height = self.height as usize;
        match self.format {
            FrameFormat::Mono | FrameFormat::Palette => width * height * unit,
            FrameFormat::Rgb | FrameFormat::YbrFull if self.planar => width * height * unit * 3,
            FrameFormat::Rgb | FrameFormat::YbrFull => width * height * 3 * unit,
            FrameFormat::Ybr422 | FrameFormat::YbrPartial422 => (width / 2) * 4 * unit * height,
            FrameFormat::Ybr420 => {
                let chroma = (width / 2) * height.div_ceil(2) * unit;
                width * height * unit + 2 * chroma
            }
        }
    }

    /// True when `row(y)` is a meaningful byte row for `FrameView`.
    fn is_row_addressable(&self) -> bool {
        match self.format {
            FrameFormat::Mono | FrameFormat::Palette => true,
            FrameFormat::Rgb | FrameFormat::YbrFull => !self.planar,
            FrameFormat::Ybr422 | FrameFormat::YbrPartial422 | FrameFormat::Ybr420 => false,
        }
    }
}

/// One band of source rows in a [`FrameReader`]'s band representation.
#[non_exhaustive]
#[derive(Debug)]
pub struct Band<'a> {
    /// The band's bytes: one contiguous range, or one range per plane.
    pub bytes: &'a [u8],
    /// Ranges of each plane inside `bytes`; one range for interleaved data.
    pub segments: Vec<Range<usize>>,
    /// Number of source rows in the band.
    pub rows: u32,
}

/// A rectangle. [`crate::render::DicomImage::render_region_into`] takes it in the
/// final output coordinate space (after transform and scale; design §6.4, P4),
/// where the whole frame is `(0, 0, width, height)`; [`FrameReader::read_rect`]
/// takes the same type in source pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    /// Left column.
    pub x: u32,
    /// Top row.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl PixelRect {
    /// Builds a rectangle.
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        PixelRect {
            x,
            y,
            width,
            height,
        }
    }
}

/// One source rectangle in a [`FrameReader`]'s normalised representation.
#[non_exhaustive]
#[derive(Debug)]
pub struct RectData<'a> {
    /// The rectangle's bytes: one contiguous range, or one range per plane.
    pub bytes: &'a [u8],
    /// Ranges of each plane inside `bytes`; one range for interleaved data.
    pub segments: Vec<Range<usize>>,
    /// Rectangle width in pixels.
    pub width: u32,
    /// Rectangle height in pixels.
    pub height: u32,
}

/// Reads one frame by row band, without materialising it.
#[derive(Debug)]
pub struct FrameReader {
    frame: SharedBuffer,
    layout: FrameLayout,
    single_bit_msb_first: bool,
    /// Bytes are already normalised (1-bit expanded), e.g. a `FrameView`.
    expanded: bool,
}

impl FrameReader {
    /// Wraps one frame buffer. `frame` must already be frame-scoped.
    pub fn new(frame: SharedBuffer, layout: FrameLayout) -> Self {
        FrameReader {
            frame,
            layout,
            single_bit_msb_first: false,
            expanded: false,
        }
    }

    /// Marks the buffer as already normalised, so 1-bit data is not unpacked
    /// twice. Used for views and rectangles produced by this module.
    pub(crate) fn with_expanded_1bit(mut self) -> Self {
        self.expanded = true;
        self
    }

    /// Overrides the bit order for externally supplied, non-DICOM buffers.
    /// Native DICOM Pixel Data always uses the default LSB-first order.
    pub fn with_single_bit_msb_first(mut self, msb_first: bool) -> Self {
        self.single_bit_msb_first = msb_first;
        self
    }

    /// The frame layout this reader was built for.
    pub fn layout(&self) -> &FrameLayout {
        &self.layout
    }

    /// Reads `rows` source rows starting at `y0`.
    ///
    /// Memory sources return borrowed slices; file sources fill `scratch`.
    /// 1-bit samples are expanded to one byte per sample in `scratch`.
    pub fn read_band<'a>(
        &'a self,
        y0: u32,
        rows: u32,
        scratch: &'a mut Vec<u8>,
    ) -> Result<Band<'a>, Error> {
        let height = self.layout.height;
        let end = y0
            .checked_add(rows)
            .ok_or_else(|| unsupported("band row range overflows"))?;
        if rows == 0 || end > height {
            return Err(unsupported(&format!(
                "band rows {y0}..{end} are outside a {height}-row frame"
            )));
        }
        scratch.clear();
        match self.layout.format {
            FrameFormat::Mono | FrameFormat::Palette => {
                if self.layout.depth.allocated == 1 && !self.expanded {
                    return self.read_single_bit_band(y0, rows, scratch);
                }
                let row_bytes = self.layout.band_row_bytes();
                let len = row_bytes * rows as usize;
                let offset = row_bytes as u64 * y0 as u64;
                self.read_contiguous_band(offset, len, rows, scratch)
            }
            FrameFormat::Rgb | FrameFormat::YbrFull if self.layout.planar => {
                let row_bytes = self.layout.band_row_bytes();
                let plane = row_bytes * self.layout.height as usize;
                let len = row_bytes * rows as usize;
                for plane_index in 0..3 {
                    let offset = plane as u64 * plane_index as u64 + row_bytes as u64 * y0 as u64;
                    self.read_segment(offset, len, scratch)?;
                }
                let mut segments = Vec::with_capacity(3);
                for index in 0..3 {
                    segments.push(index * len..(index + 1) * len);
                }
                Ok(Band {
                    bytes: &scratch[..],
                    segments,
                    rows,
                })
            }
            FrameFormat::Rgb
            | FrameFormat::YbrFull
            | FrameFormat::Ybr422
            | FrameFormat::YbrPartial422 => {
                let row_bytes = self.layout.band_row_bytes();
                let len = row_bytes * rows as usize;
                self.read_contiguous_band(row_bytes as u64 * y0 as u64, len, rows, scratch)
            }
            FrameFormat::Ybr420 => {
                let unit = self.layout.sample_bytes();
                let width = self.layout.width as usize;
                let chroma_columns = width / 2;
                let chroma_start = y0 as usize / 2;
                let chroma_rows = end.div_ceil(2) as usize - chroma_start;
                let luma = width * rows as usize * unit;
                let chroma = chroma_columns * chroma_rows * unit;
                // Luma plane rows y0..y0+rows.
                self.read_segment((width * y0 as usize * unit) as u64, luma, scratch)?;
                // Cb then Cr, each starting at chroma row y0/2.
                let plane = width * self.layout.height as usize * unit;
                let cb_offset = plane + chroma_columns * chroma_start * unit;
                self.read_segment(cb_offset as u64, chroma, scratch)?;
                let cr_offset =
                    cb_offset + chroma_columns * self.layout.height.div_ceil(2) as usize * unit;
                self.read_segment(cr_offset as u64, chroma, scratch)?;
                Ok(Band {
                    bytes: &scratch[..],
                    segments: vec![
                        0..luma,
                        luma..luma + chroma,
                        luma + chroma..luma + 2 * chroma,
                    ],
                    rows,
                })
            }
        }
    }

    /// Reads an arbitrary source rectangle into `scratch`.
    ///
    /// Bounded memory: for 90/270 degree rotation a file source is read column
    /// range by column range, row by row. 4:2:2 needs an even `x`/`width`;
    /// 4:2:0 needs an even `x`/`y`.
    pub fn read_rect<'a>(
        &'a self,
        rect: PixelRect,
        scratch: &'a mut Vec<u8>,
    ) -> Result<RectData<'a>, Error> {
        let layout = self.layout;
        if rect.width == 0 || rect.height == 0 {
            return Err(unsupported("rectangle is empty"));
        }
        let x_end = rect
            .x
            .checked_add(rect.width)
            .ok_or_else(|| unsupported("rectangle x range overflows"))?;
        let y_end = rect
            .y
            .checked_add(rect.height)
            .ok_or_else(|| unsupported("rectangle y range overflows"))?;
        if x_end > layout.width || y_end > layout.height {
            return Err(unsupported(&format!(
                "rectangle {}x{} at ({}, {}) exceeds the {}x{} frame",
                rect.width, rect.height, rect.x, rect.y, layout.width, layout.height
            )));
        }
        scratch.clear();
        if layout.depth.allocated == 1 && !self.expanded {
            return self.read_bit_rect(rect, scratch);
        }
        let unit = layout.sample_bytes() as u64;
        match layout.format {
            FrameFormat::Mono | FrameFormat::Palette => {
                self.read_rect_rows(0, layout.width as u64 * unit, rect, unit, scratch)?;
                Ok(rect_data(scratch, rect))
            }
            FrameFormat::Rgb | FrameFormat::YbrFull if layout.planar => {
                let plane = layout.width as u64 * layout.height as u64 * unit;
                let row_stride = layout.width as u64 * unit;
                let mut segments = Vec::with_capacity(3);
                let mut start = 0;
                for plane_index in 0..3u64 {
                    self.read_rect_rows(plane * plane_index, row_stride, rect, unit, scratch)?;
                    let end = scratch.len();
                    segments.push(start..end);
                    start = end;
                }
                Ok(RectData {
                    bytes: &scratch[..],
                    segments,
                    width: rect.width,
                    height: rect.height,
                })
            }
            FrameFormat::Rgb | FrameFormat::YbrFull => {
                let unit_three = unit * 3;
                self.read_rect_columns(
                    layout.width as u64 * unit_three,
                    rect.x as u64 * unit_three,
                    rect.y,
                    rect.height,
                    rect.width as u64 * unit_three,
                    scratch,
                )?;
                Ok(rect_data(scratch, rect))
            }
            FrameFormat::Ybr422 | FrameFormat::YbrPartial422 => {
                if !rect.x.is_multiple_of(2) || !rect.width.is_multiple_of(2) {
                    return Err(unsupported("4:2:2 rectangles require an even x and width"));
                }
                let pair = unit * 4;
                let row_stride = layout.width as u64 / 2 * pair;
                self.read_rect_columns(
                    row_stride,
                    (rect.x / 2) as u64 * pair,
                    rect.y,
                    rect.height,
                    (rect.width as u64 / 2) * pair,
                    scratch,
                )?;
                Ok(rect_data(scratch, rect))
            }
            FrameFormat::Ybr420 => {
                if !rect.x.is_multiple_of(2) || !rect.y.is_multiple_of(2) {
                    return Err(unsupported("4:2:0 rectangles require an even x and y"));
                }
                let width = layout.width as u64;
                self.read_rect_rows(0, width * unit, rect, unit, scratch)?;
                let luma_end = scratch.len();
                let chroma_width = layout.width.div_ceil(2) as u64;
                let chroma_height = layout.height.div_ceil(2) as u64;
                let luma = layout.width as u64 * layout.height as u64 * unit;
                let plane = chroma_width * chroma_height * unit;
                let chroma_rect = PixelRect::new(
                    rect.x / 2,
                    rect.y / 2,
                    rect.width.div_ceil(2),
                    rect.height.div_ceil(2),
                );
                self.read_rect_rows(luma, chroma_width * unit, chroma_rect, unit, scratch)?;
                let cb_end = scratch.len();
                self.read_rect_rows(
                    luma + plane,
                    chroma_width * unit,
                    chroma_rect,
                    unit,
                    scratch,
                )?;
                Ok(RectData {
                    bytes: &scratch[..],
                    segments: vec![0..luma_end, luma_end..cb_end, cb_end..scratch.len()],
                    width: rect.width,
                    height: rect.height,
                })
            }
        }
    }

    /// Reads full-width rectangle rows from one plane.
    fn read_rect_rows(
        &self,
        plane_base: u64,
        row_stride: u64,
        rect: PixelRect,
        unit: u64,
        scratch: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let len = rect.width as u64 * unit;
        for row in 0..rect.height as u64 {
            let offset = plane_base + (rect.y as u64 + row) * row_stride + rect.x as u64 * unit;
            self.read_segment(offset, len as usize, scratch)?;
        }
        Ok(())
    }

    /// Reads a column range from every rectangle row (interleaved formats).
    fn read_rect_columns(
        &self,
        row_stride: u64,
        x_offset: u64,
        y0: u32,
        rows: u32,
        len: u64,
        scratch: &mut Vec<u8>,
    ) -> Result<(), Error> {
        for row in 0..rows as u64 {
            let offset = (y0 as u64 + row) * row_stride + x_offset;
            self.read_segment(offset, len as usize, scratch)?;
        }
        Ok(())
    }

    /// Reads one packed 1-bit rectangle, expanded to one byte per sample.
    fn read_bit_rect<'a>(
        &'a self,
        rect: PixelRect,
        scratch: &'a mut Vec<u8>,
    ) -> Result<RectData<'a>, Error> {
        let width = self.layout.width as usize;
        let mut packed = Vec::new();
        for row in 0..rect.height as usize {
            let start_bit = (rect.y as usize + row) * width + rect.x as usize;
            let first_byte = start_bit / 8;
            let last_bit = start_bit + (rect.width as usize - 1);
            let last_byte = last_bit / 8;
            let packed_len = last_byte - first_byte + 1;
            packed.clear();
            match self.frame.borrowed_range(first_byte as u64, packed_len) {
                Some(bytes) => packed.extend_from_slice(bytes),
                None => {
                    self.check_size(first_byte as u64, packed_len)?;
                    packed.resize(packed_len, 0);
                    self.frame
                        .get_byte_range(first_byte as u64, &mut packed)
                        .map_err(Error::Io)?;
                }
            }
            for column in 0..rect.width as usize {
                let bit = start_bit + column;
                let byte = packed[bit / 8 - first_byte];
                let shift = if self.single_bit_msb_first {
                    7 - (bit % 8)
                } else {
                    bit % 8
                };
                scratch.push((byte >> shift) & 1);
            }
        }
        Ok(rect_data(scratch, rect))
    }

    /// Reads one packed 1-bit band and expands it to one byte per sample.
    fn read_single_bit_band<'a>(
        &'a self,
        y0: u32,
        rows: u32,
        scratch: &'a mut Vec<u8>,
    ) -> Result<Band<'a>, Error> {
        let width = self.layout.width as usize;
        let start_bit = y0 as usize * width;
        let end_bit = (y0 as usize + rows as usize) * width;
        let first_byte = start_bit / 8;
        let last_byte = end_bit.div_ceil(8);
        let packed_len = last_byte - first_byte;
        let packed: Vec<u8> = match self.frame.borrowed_range(first_byte as u64, packed_len) {
            Some(bytes) => bytes.to_vec(),
            None => {
                self.check_size(first_byte as u64, packed_len)?;
                let mut buffer = vec![0u8; packed_len];
                self.frame
                    .get_byte_range(first_byte as u64, &mut buffer)
                    .map_err(Error::Io)?;
                buffer
            }
        };
        scratch.resize(rows as usize * width, 0);
        for (index, slot) in scratch.iter_mut().enumerate() {
            let bit = start_bit + index;
            let byte = packed.get(bit / 8 - first_byte).copied().unwrap_or(0);
            let shift = if self.single_bit_msb_first {
                7 - (bit % 8)
            } else {
                bit % 8
            };
            *slot = (byte >> shift) & 1;
        }
        let len = scratch.len();
        Ok(Band {
            bytes: &scratch[..],
            segments: single_segment(len),
            rows,
        })
    }

    /// Appends `len` bytes from `offset` to `scratch`.
    fn read_segment(&self, offset: u64, len: usize, scratch: &mut Vec<u8>) -> Result<(), Error> {
        self.check_size(offset, len)?;
        if scratch.is_empty() {
            if let Some(bytes) = self.frame.borrowed_range(offset, len) {
                scratch.extend_from_slice(bytes);
                return Ok(());
            }
        }
        let start = scratch.len();
        scratch.resize(start + len, 0);
        self.frame
            .get_byte_range(offset, &mut scratch[start..])
            .map_err(Error::Io)
    }

    fn check_size(&self, offset: u64, len: usize) -> Result<(), Error> {
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| unsupported("band byte range overflows"))?;
        if end > self.frame.size() {
            return Err(unsupported(&format!(
                "band needs bytes {offset}..{end} but the frame holds {}",
                self.frame.size()
            )));
        }
        Ok(())
    }

    /// Reads one contiguous band, borrowing the source when it is in memory.
    fn read_contiguous_band<'a>(
        &'a self,
        offset: u64,
        len: usize,
        rows: u32,
        scratch: &'a mut Vec<u8>,
    ) -> Result<Band<'a>, Error> {
        self.check_size(offset, len)?;
        if let Some(bytes) = self.frame.borrowed_range(offset, len) {
            return Ok(Band {
                bytes,
                segments: single_segment(len),
                rows,
            });
        }
        scratch.resize(len, 0);
        self.frame
            .get_byte_range(offset, &mut scratch[..])
            .map_err(Error::Io)?;
        Ok(Band {
            bytes: &scratch[..],
            segments: single_segment(len),
            rows,
        })
    }
}

/// A frame decoded into a band reader plus its metadata.
#[derive(Debug)]
pub struct DecodedFrame {
    reader: FrameReader,
    info: ImageInfo,
}

impl DecodedFrame {
    /// Decodes `frame` into a native, band-addressable frame.
    ///
    /// Encapsulated frames are decoded through the registered codec first; the
    /// returned metadata then describes the **decoded** frame.
    pub fn decode(dataset: &Dataset, frame: u32) -> Result<Self, Error> {
        if dataset.transfer_syntax().is_encapsulated() {
            let source_frames = PixelDataRef::from_dataset(dataset)?.number_of_frames();
            if let Some(streamed) = Self::decode_streamed(dataset, frame)? {
                return Ok(streamed.with_source_position(frame, source_frames));
            }
            let (decoded, isolated) = decode_render_frame(dataset, frame)?;
            let decoded_frame = if isolated { 0 } else { frame };
            let decoded = Self::decode(&decoded, decoded_frame)?;
            return Ok(decoded.with_source_position(frame, source_frames));
        }
        let pixel = PixelDataRef::from_dataset(dataset)?;
        let layout = layout_of(&pixel)?;
        let buffer = pixel.get_frame(frame)?;
        if layout.depth.allocated != 1 && buffer.size() < layout.frame_len_bytes() as u64 {
            return Err(unsupported(
                "frame is shorter than rows×cols samples for its bit depth",
            ));
        }
        let reader = FrameReader::new(buffer, layout);
        let info = ImageInfo::from_dataset(dataset, frame)?;
        Ok(DecodedFrame { reader, info })
    }

    /// Restores the source frame index and series frame count after an
    /// isolated or cached decode, whose temporary dataset describes a single
    /// frame.
    pub(crate) fn with_source_position(mut self, frame: u32, frames: u32) -> Self {
        self.info.frame = frame;
        self.info.frames = frames;
        self
    }

    /// Tries a codec's streaming decode; `None` means the codec has no streaming
    /// support and the caller should fall back to a whole-frame decode.
    ///
    /// The frame bytes are spooled to a unique temporary file and read back
    /// through [`FileWindow`], so bands come from disk instead of RAM. The path
    /// is unlinked as soon as the window owns the handle (Windows deletes it on
    /// the last handle close), so a successful decode leaves no file.
    fn decode_streamed(dataset: &Dataset, frame: u32) -> Result<Option<Self>, Error> {
        let pixel = PixelDataRef::from_dataset(dataset)?;
        let codec = codec_registry().get_codec(&pixel.transfer_syntax())?;
        let mut sink = TempStreamSink::new();
        match codec.decode_frame_to(&pixel, frame, &mut sink) {
            // A codec without streaming support writes nothing, so no spool was
            // created; a failed decode leaves a partial spool that `Drop`
            // removes.
            None => Ok(None),
            Some(Err(error)) => Err(error),
            Some(Ok(())) => sink.finish().map(Some),
        }
    }

    /// The decoded frame's metadata.
    pub fn info(&self) -> &ImageInfo {
        &self.info
    }

    /// The band reader.
    pub fn reader(&self) -> &FrameReader {
        &self.reader
    }
}

/// Spools one streamed decoded frame to a private temporary file.
///
/// The spool is created on the first write, so probing a codec that answers
/// "no streaming" costs no file I/O, and `Drop` removes it on every path
/// (none / error / finish). The bytes are read back through the handle that
/// wrote them, so no path is ever reopened. The file is unlinked as soon as the
/// window is built, on every platform: the window keeps its own handle.
struct TempStreamSink {
    header: Option<StreamHeader>,
    spool: Option<(std::path::PathBuf, std::fs::File)>,
    written: u64,
}

impl TempStreamSink {
    fn new() -> Self {
        TempStreamSink {
            header: None,
            written: 0,
            spool: None,
        }
    }

    /// The spool file, created on first use.
    fn file(&mut self) -> Result<&mut std::fs::File, Error> {
        if self.spool.is_none() {
            let (path, file) = crate::io::temp::create_unique_file(
                &std::env::temp_dir(),
                "radicom-decode",
                "raw",
            )?;
            self.spool = Some((path, file));
        }
        Ok(&mut self.spool.as_mut().expect("created above").1)
    }

    fn finish(mut self) -> Result<DecodedFrame, Error> {
        let header = self
            .header
            .take()
            .ok_or_else(|| unsupported("a streamed codec produced no frame header"))?;
        let layout = layout_from_header(&header)?;
        let expected = frame_storage_len(&layout);
        if self.written != expected {
            return Err(unsupported(&format!(
                "streamed frame has {} bytes, expected {expected}",
                self.written
            )));
        }
        let Some((path, file)) = self.spool.take() else {
            return Err(unsupported("a streamed codec wrote no frame bytes"));
        };
        if let Err(error) = file.sync_all() {
            // The spool left `Drop`'s reach when it was taken, so the failure
            // path removes it here.
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(error.into());
        }
        let window = FileWindow::from_shared(std::sync::Arc::new(file), 0, self.written);
        // The window owns the handle now, so the path can go immediately; a
        // platform that cannot delete an open file leaves the same handle
        // serving the bytes and `Drop` is gone, so it is only a cleanup miss.
        let _ = std::fs::remove_file(&path);
        let buffer: SharedBuffer = std::sync::Arc::new(window);
        let reader = FrameReader::new(buffer, layout);

        let mut decoded = Dataset::new();
        decoded.insert_value(crate::Tag::ROWS, header.rows as u16);
        decoded.insert_value(crate::Tag::COLUMNS, header.columns as u16);
        decoded.insert_value(crate::Tag::SAMPLES_PER_PIXEL, header.samples_per_pixel);
        decoded.insert_value(crate::Tag::BITS_ALLOCATED, header.bits_allocated);
        decoded.insert_value(
            crate::Tag::BITS_STORED,
            if header.bits_stored == 0 {
                header.bits_allocated
            } else {
                header.bits_stored
            },
        );
        decoded.insert_value(crate::Tag::HIGH_BIT, header.high_bit);
        decoded.insert_value(
            crate::Tag::PIXEL_REPRESENTATION,
            header.pixel_representation,
        );
        decoded.insert_value(
            crate::Tag::PLANAR_CONFIGURATION,
            header.planar_configuration,
        );
        decoded.insert_str(
            crate::Tag::PHOTOMETRIC_INTERPRETATION,
            Vr::Cs,
            &header.photometric_interpretation,
        );
        decoded.insert_str(crate::Tag::NUMBER_OF_FRAMES, Vr::Is, "1");
        decoded.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        let info = ImageInfo::from_dataset(&decoded, 0)?;
        Ok(DecodedFrame { reader, info })
    }
}

impl StreamSink for TempStreamSink {
    fn begin(&mut self, header: &StreamHeader) -> Result<(), Error> {
        if self.header.is_some() {
            return Err(unsupported("a streamed frame was started twice"));
        }
        if header.rows == 0 || header.columns == 0 {
            return Err(unsupported("a streamed frame has zero dimensions"));
        }
        // Rows and Columns are US in DICOM; the decoded metadata carries them as
        // u16, so a larger streamed frame would be truncated there.
        if header.rows > u32::from(u16::MAX) || header.columns > u32::from(u16::MAX) {
            return Err(unsupported(
                "a streamed frame exceeds the DICOM Rows/Columns range",
            ));
        }
        self.header = Some(header.clone());
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if self.header.is_none() {
            return Err(unsupported("a streamed frame wrote before it started"));
        }
        self.file()?.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    fn end(&mut self) -> Result<(), Error> {
        if self.header.is_none() {
            return Err(unsupported("a streamed frame ended before it started"));
        }
        Ok(())
    }
}

impl Drop for TempStreamSink {
    fn drop(&mut self) {
        if let Some((path, _)) = self.spool.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Source byte length of a layout (`BitsAllocated = 1` is packed).
fn frame_storage_len(layout: &FrameLayout) -> u64 {
    if layout.depth.allocated == 1 {
        (layout.width as u64 * layout.height as u64).div_ceil(8)
    } else {
        layout.frame_len_bytes() as u64
    }
}

fn layout_from_header(header: &StreamHeader) -> Result<FrameLayout, Error> {
    let photometric = PhotometricInterpretation::parse(&header.photometric_interpretation);
    let format = frame_format(photometric)?;
    let bits = header.bits_allocated;
    let stored = match header.bits_stored {
        0 => bits,
        stored => stored.min(bits),
    };
    let depth = BitDepth::new(
        bits,
        stored,
        header.high_bit,
        header.pixel_representation != 0,
    );
    let planar = match format {
        FrameFormat::Mono | FrameFormat::Palette => false,
        FrameFormat::Ybr420 => true,
        _ => header.planar_configuration == 1,
    };
    FrameLayout::new(
        header.columns,
        header.rows,
        format,
        depth,
        header.samples_per_pixel,
        planar,
    )
}

/// Derives the validated layout of a dataset's pixel data.
fn layout_of(pixel: &PixelDataRef<'_>) -> Result<FrameLayout, Error> {
    let photometric = pixel
        .photometric_interpretation()
        .unwrap_or_else(|| PhotometricInterpretation::infer_from_dataset(pixel.dataset()));
    let format = frame_format(photometric)?;
    let bits = pixel.bits_allocated()?;
    let stored = match pixel.bits_stored() {
        0 => bits,
        stored => stored.min(bits),
    };
    let depth = BitDepth::new(
        bits,
        stored,
        pixel.high_bit(),
        pixel.pixel_representation() != 0,
    );
    let samples = pixel.samples_per_pixel();
    let planar = match format {
        FrameFormat::Mono | FrameFormat::Palette => false,
        FrameFormat::Ybr420 => true,
        _ => pixel.planar_configuration() == 1,
    };
    FrameLayout::new(
        pixel.width(),
        pixel.height(),
        format,
        depth,
        samples,
        planar,
    )
}

/// Maps a photometric interpretation to the frame's byte layout.
fn frame_format(photometric: PhotometricInterpretation) -> Result<FrameFormat, Error> {
    Ok(match photometric {
        PhotometricInterpretation::Monochrome1 | PhotometricInterpretation::Monochrome2 => {
            FrameFormat::Mono
        }
        PhotometricInterpretation::Rgb => FrameFormat::Rgb,
        PhotometricInterpretation::YbrFull => FrameFormat::YbrFull,
        PhotometricInterpretation::YbrFull422 => FrameFormat::Ybr422,
        PhotometricInterpretation::YbrPartial422 => FrameFormat::YbrPartial422,
        PhotometricInterpretation::YbrPartial420 => FrameFormat::Ybr420,
        PhotometricInterpretation::PaletteColor => FrameFormat::Palette,
        _ => {
            return Err(unsupported(
                "this photometric interpretation is not rendered yet",
            ))
        }
    })
}

/// A contiguous in-memory frame in the reader's band representation.
#[derive(Debug, Clone)]
pub struct FrameView<'a> {
    data: &'a [u8],
    layout: FrameLayout,
}

impl<'a> FrameView<'a> {
    /// Wraps one frame. `data` must be exactly [`FrameLayout::frame_len_bytes`]
    /// long.
    pub fn new(layout: FrameLayout, data: &'a [u8]) -> Result<Self, Error> {
        let expected = layout.frame_len_bytes();
        if data.len() != expected {
            return Err(unsupported(&format!(
                "frame view needs {expected} bytes, got {}",
                data.len()
            )));
        }
        Ok(FrameView { data, layout })
    }

    /// The frame layout.
    pub fn layout(&self) -> &FrameLayout {
        &self.layout
    }

    /// One row, for row-addressable layouts. Planar and 4:2:0 layouts return a
    /// typed error; use [`Self::raw`] there.
    pub fn row(&self, y: u32) -> Result<&'a [u8], Error> {
        if !self.layout.is_row_addressable() {
            return Err(unsupported(
                "this frame layout has no contiguous pixel rows",
            ));
        }
        if y >= self.layout.height {
            return Err(unsupported(&format!(
                "row {y} is outside a {}-row frame",
                self.layout.height
            )));
        }
        let row_bytes = self.layout.band_row_bytes();
        let start = y as usize * row_bytes;
        Ok(&self.data[start..start + row_bytes])
    }

    /// The whole frame in the band representation.
    pub fn raw(&self) -> &'a [u8] {
        self.data
    }
}

/// Wraps borrowed frame bytes in an owned buffer for the engine.
pub(crate) fn shared_from_slice(data: &[u8]) -> SharedBuffer {
    std::sync::Arc::new(MemoryBuffer::from(data.to_vec()))
}

/// A one-plane band segment list.
fn single_segment(len: usize) -> Vec<Range<usize>> {
    std::iter::once(0..len).collect()
}

/// Wraps a one-plane rectangle: contiguous bytes, one segment.
fn rect_data(scratch: &[u8], rect: PixelRect) -> RectData<'_> {
    RectData {
        bytes: scratch,
        segments: single_segment(scratch.len()),
        width: rect.width,
        height: rect.height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::model::transfer_syntax::TransferSyntax;
    use crate::pixel::codec::{
        lock_registry, reset_codec_registry, set_codec_registry, Codec, CodecParams, CodecRegistry,
        StreamHeader, StreamSink,
    };
    use crate::pixel::PixelData;

    fn shared(bytes: Vec<u8>) -> SharedBuffer {
        Arc::new(MemoryBuffer::from(bytes))
    }

    struct StreamingCodec {
        syntax: &'static TransferSyntax,
        rows: Vec<(u32, Vec<u8>)>,
    }

    impl Codec for StreamingCodec {
        fn name(&self) -> &str {
            "streaming test codec"
        }
        fn transfer_syntax(&self) -> &'static TransferSyntax {
            self.syntax
        }
        fn encode(
            &self,
            _src: &PixelDataRef<'_>,
            _dst: &mut PixelData<'_>,
            _params: &CodecParams,
        ) -> Result<(), Error> {
            Err(unsupported("the test codec cannot encode"))
        }
        fn decode(
            &self,
            _src: &PixelDataRef<'_>,
            _dst: &mut PixelData<'_>,
            _params: &CodecParams,
        ) -> Result<(), Error> {
            panic!("the streaming codec must not be decoded as a whole frame");
        }
        fn decode_frame_to(
            &self,
            _src: &PixelDataRef<'_>,
            _frame: u32,
            sink: &mut dyn StreamSink,
        ) -> Option<Result<(), Error>> {
            sink.begin(&StreamHeader {
                rows: 2,
                columns: 2,
                samples_per_pixel: 1,
                bits_allocated: 8,
                bits_stored: 8,
                high_bit: 7,
                pixel_representation: 0,
                planar_configuration: 0,
                photometric_interpretation: "MONOCHROME2".to_owned(),
            })
            .ok()?;
            for (_, row) in &self.rows {
                sink.write(row).ok()?;
            }
            sink.end().ok()?;
            Some(Ok(()))
        }
    }

    struct StreamingRegistry {
        syntax: &'static TransferSyntax,
        codec: Arc<dyn Codec>,
    }

    impl CodecRegistry for StreamingRegistry {
        fn has_codec(&self, syntax: &TransferSyntax) -> bool {
            syntax == self.syntax
        }
        fn can_transcode(&self, _from: &TransferSyntax, _to: &TransferSyntax) -> bool {
            true
        }
        fn get_codec(&self, syntax: &TransferSyntax) -> Result<Arc<dyn Codec>, Error> {
            if syntax == self.syntax {
                Ok(self.codec.clone())
            } else {
                Err(unsupported("the test registry has no codec"))
            }
        }
    }

    fn streamed_dataset() -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(crate::Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_value(crate::Tag::ROWS, 2u16);
        ds.insert_value(crate::Tag::COLUMNS, 2u16);
        ds.insert_value(crate::Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(crate::Tag::BITS_STORED, 8u16);
        ds.insert_value(crate::Tag::HIGH_BIT, 7u16);
        ds.insert_value(crate::Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(
            crate::Tag::PHOTOMETRIC_INTERPRETATION,
            Vr::Cs,
            "MONOCHROME2",
        );
        ds.insert_str(crate::Tag::NUMBER_OF_FRAMES, Vr::Is, "1");
        ds.set_transfer_syntax(crate::model::transfer_syntax::syntaxes::RLE_LOSSLESS.clone());
        let mut pixel = PixelData::create_new(&mut ds).unwrap();
        pixel.add_frame([0u8, 0]).unwrap();
        ds
    }

    #[test]
    fn a_streaming_codec_spools_a_frame_for_band_reads() {
        let _guard = lock_registry();
        let syntax: &'static TransferSyntax =
            &crate::model::transfer_syntax::syntaxes::RLE_LOSSLESS;
        let codec = StreamingCodec {
            syntax,
            rows: vec![(0, vec![10, 20]), (1, vec![30, 40])],
        };
        reset_codec_registry();
        set_codec_registry(Arc::new(StreamingRegistry {
            syntax,
            codec: Arc::new(codec),
        }));
        let ds = streamed_dataset();
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        assert_eq!(decoded.info().width, 2);
        assert_eq!(decoded.reader().layout().format, FrameFormat::Mono);
        let mut scratch = Vec::new();
        let band = decoded.reader().read_band(1, 1, &mut scratch).unwrap();
        assert_eq!(band.bytes, &[30, 40]);
        reset_codec_registry();
    }

    fn layout(
        width: u32,
        height: u32,
        format: FrameFormat,
        allocated: u16,
        samples: u16,
        planar: bool,
    ) -> FrameLayout {
        FrameLayout::new(
            width,
            height,
            format,
            BitDepth::new(allocated, allocated, allocated.saturating_sub(1), false),
            samples,
            planar,
        )
        .unwrap()
    }

    #[test]
    fn layout_rejects_invalid_combinations() {
        let depth = BitDepth::new(8, 8, 7, false);
        assert!(FrameLayout::new(0, 1, FrameFormat::Mono, depth, 1, false).is_err());
        assert!(FrameLayout::new(1, 1, FrameFormat::Mono, depth, 3, false).is_err());
        assert!(FrameLayout::new(1, 1, FrameFormat::Mono, depth, 1, true).is_err());
        assert!(FrameLayout::new(2, 1, FrameFormat::Ybr422, depth, 3, true).is_err());
        assert!(FrameLayout::new(2, 1, FrameFormat::Ybr420, depth, 3, false).is_err());
        assert!(FrameLayout::new(3, 1, FrameFormat::Ybr422, depth, 3, false).is_err());
        assert!(FrameLayout::new(
            1,
            1,
            FrameFormat::Palette,
            BitDepth::new(32, 32, 31, false),
            1,
            false
        )
        .is_err());
    }

    #[test]
    fn frame_and_row_sizes_follow_the_layout() {
        let mono = layout(3, 2, FrameFormat::Mono, 8, 1, false);
        assert_eq!(mono.band_row_bytes(), 3);
        assert_eq!(mono.frame_len_bytes(), 6);
        let planar = layout(2, 2, FrameFormat::Rgb, 8, 3, true);
        assert_eq!(planar.band_row_bytes(), 2);
        assert_eq!(planar.frame_len_bytes(), 12);
        let interleaved = layout(2, 2, FrameFormat::Rgb, 8, 3, false);
        assert_eq!(interleaved.band_row_bytes(), 6);
        assert_eq!(interleaved.frame_len_bytes(), 12);
        let ybr420 = layout(2, 2, FrameFormat::Ybr420, 8, 3, true);
        assert_eq!(ybr420.band_row_bytes(), 2);
        assert_eq!(ybr420.frame_len_bytes(), 6);
        let bit = layout(9, 2, FrameFormat::Mono, 1, 1, false);
        assert_eq!(bit.band_row_bytes(), 9);
        assert_eq!(bit.frame_len_bytes(), 18, "1-bit is expanded per sample");
    }

    #[test]
    fn mono_band_reads_rows() {
        let reader = FrameReader::new(
            shared(vec![1, 2, 3, 4, 5, 6]),
            layout(3, 2, FrameFormat::Mono, 8, 1, false),
        );
        let mut scratch = Vec::new();
        let band = reader.read_band(1, 1, &mut scratch).unwrap();
        assert_eq!(band.bytes, &[4, 5, 6]);
        assert_eq!(band.segments, vec![0..3]);
        assert_eq!(band.rows, 1);
    }

    #[test]
    fn planar_band_returns_one_segment_per_plane() {
        let data = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let reader = FrameReader::new(shared(data), layout(2, 2, FrameFormat::Rgb, 8, 3, true));
        let mut scratch = Vec::new();
        let band = reader.read_band(0, 1, &mut scratch).unwrap();
        assert_eq!(band.bytes, &[1, 2, 5, 6, 9, 10]);
        assert_eq!(band.segments, vec![0..2, 2..4, 4..6]);
    }

    #[test]
    fn ybr_420_band_segments_luma_and_chroma() {
        // 2x2: Y plane 4 samples, then one Cb and one Cr sample.
        let reader = FrameReader::new(
            shared(vec![1, 2, 3, 4, 5, 6]),
            layout(2, 2, FrameFormat::Ybr420, 8, 3, true),
        );
        let mut scratch = Vec::new();
        let band = reader.read_band(0, 2, &mut scratch).unwrap();
        assert_eq!(band.segments, vec![0..4, 4..5, 5..6]);
        assert_eq!(band.bytes, &[1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn single_bit_band_expands_lsb_first() {
        let reader = FrameReader::new(
            shared(vec![0b101]),
            layout(3, 1, FrameFormat::Mono, 1, 1, false),
        );
        let mut scratch = Vec::new();
        let band = reader.read_band(0, 1, &mut scratch).unwrap();
        assert_eq!(band.bytes, &[1, 0, 1]);
    }

    #[test]
    fn single_bit_band_expands_msb_first() {
        let reader = FrameReader::new(
            shared(vec![0b1010_0000]),
            layout(3, 1, FrameFormat::Mono, 1, 1, false),
        )
        .with_single_bit_msb_first(true);
        let mut scratch = Vec::new();
        let band = reader.read_band(0, 1, &mut scratch).unwrap();
        assert_eq!(band.bytes, &[1, 0, 1]);
    }

    #[test]
    fn single_bit_band_spans_packed_bytes() {
        // 10 pixels packed continuously across two bytes.
        let reader = FrameReader::new(
            shared(vec![0xFF, 0b0000_0011]),
            layout(10, 1, FrameFormat::Mono, 1, 1, false),
        );
        let mut scratch = Vec::new();
        let band = reader.read_band(0, 1, &mut scratch).unwrap();
        assert_eq!(band.bytes, &[1u8; 10]);
    }

    #[test]
    fn band_outside_the_frame_is_a_typed_error() {
        let reader = FrameReader::new(
            shared(vec![1, 2, 3, 4]),
            layout(2, 2, FrameFormat::Mono, 8, 1, false),
        );
        let mut scratch = Vec::new();
        assert!(reader.read_band(1, 2, &mut scratch).is_err());
        assert!(reader.read_band(0, 0, &mut scratch).is_err());
    }

    #[test]
    fn frame_view_validates_length_and_row_addressability() {
        let mono = layout(2, 1, FrameFormat::Mono, 8, 1, false);
        assert!(FrameView::new(mono, &[1, 2, 3]).is_err());
        let view = FrameView::new(mono, &[7, 9]).unwrap();
        assert_eq!(view.row(0).unwrap(), &[7, 9]);
        assert!(view.row(1).is_err());

        let planar = layout(2, 1, FrameFormat::Rgb, 8, 3, true);
        let view = FrameView::new(planar, &[0u8; 6]).unwrap();
        assert!(
            view.row(0).is_err(),
            "planar frames have no contiguous pixel rows"
        );
        assert_eq!(view.raw().len(), 6);
    }

    #[test]
    fn one_bit_frame_view_uses_expanded_bytes() {
        let layout = layout(3, 1, FrameFormat::Mono, 1, 1, false);
        let view = FrameView::new(layout, &[1, 0, 1]).unwrap();
        assert_eq!(view.row(0).unwrap(), &[1, 0, 1]);
    }

    #[test]
    fn rect_reads_mono_rows_and_columns() {
        let reader = FrameReader::new(
            shared((0u8..12).collect()),
            layout(4, 3, FrameFormat::Mono, 8, 1, false),
        );
        let mut scratch = Vec::new();
        let rect = reader
            .read_rect(PixelRect::new(1, 1, 2, 2), &mut scratch)
            .unwrap();
        assert_eq!(rect.bytes, &[5, 6, 9, 10]);
        assert_eq!(rect.segments, vec![0..4]);
        assert_eq!((rect.width, rect.height), (2, 2));
    }

    #[test]
    fn rect_reads_sixteen_bit_samples() {
        let samples: Vec<u8> = (0u16..12).flat_map(|value| value.to_ne_bytes()).collect();
        let reader = FrameReader::new(
            shared(samples),
            layout(4, 3, FrameFormat::Mono, 16, 1, false),
        );
        let mut scratch = Vec::new();
        let rect = reader
            .read_rect(PixelRect::new(2, 0, 2, 2), &mut scratch)
            .unwrap();
        let expected: Vec<u8> = [2u16, 3, 6, 7]
            .into_iter()
            .flat_map(|value| value.to_ne_bytes())
            .collect();
        assert_eq!(rect.bytes, expected.as_slice());
    }

    #[test]
    fn rect_reads_planar_planes_separately() {
        let reader = FrameReader::new(
            shared((0u8..12).collect()),
            layout(2, 2, FrameFormat::Rgb, 8, 3, true),
        );
        let mut scratch = Vec::new();
        let rect = reader
            .read_rect(PixelRect::new(1, 0, 1, 2), &mut scratch)
            .unwrap();
        assert_eq!(rect.bytes, &[1, 3, 5, 7, 9, 11]);
        assert_eq!(rect.segments, vec![0..2, 2..4, 4..6]);
    }

    #[test]
    fn rect_reads_one_bit_columns_outside_byte_boundaries() {
        // Row 0 [1,0,1], row 1 [0,1,0]; LSB-first packed byte 0b0001_0101.
        let reader = FrameReader::new(
            shared(vec![0b0001_0101]),
            layout(3, 2, FrameFormat::Mono, 1, 1, false),
        );
        let mut scratch = Vec::new();
        let rect = reader
            .read_rect(PixelRect::new(1, 0, 2, 2), &mut scratch)
            .unwrap();
        assert_eq!(rect.bytes, &[0, 1, 1, 0]);
    }

    #[test]
    fn rect_reads_interleaved_422_pairs() {
        let data = vec![10, 11, 128, 128, 12, 13, 128, 128];
        let reader = FrameReader::new(shared(data), layout(4, 1, FrameFormat::Ybr422, 8, 3, false));
        let mut scratch = Vec::new();
        let rect = reader
            .read_rect(PixelRect::new(2, 0, 2, 1), &mut scratch)
            .unwrap();
        assert_eq!(rect.bytes, &[12, 13, 128, 128]);
        assert!(reader
            .read_rect(PixelRect::new(1, 0, 2, 1), &mut scratch)
            .is_err());
    }

    #[test]
    fn rect_reads_420_luma_and_aligned_chroma() {
        // 4x4 luma 0..16, then 2x2 Cb = 100..104 and 2x2 Cr = 200..204.
        let mut data: Vec<u8> = (0u8..16).collect();
        data.extend(100u8..104);
        data.extend(200u8..204);
        let reader = FrameReader::new(shared(data), layout(4, 4, FrameFormat::Ybr420, 8, 3, true));
        let mut scratch = Vec::new();
        let rect = reader
            .read_rect(PixelRect::new(2, 0, 2, 2), &mut scratch)
            .unwrap();
        assert_eq!(rect.bytes, &[2, 3, 6, 7, 101, 201]);
        assert_eq!(rect.segments, vec![0..4, 4..5, 5..6]);
        assert!(reader
            .read_rect(PixelRect::new(1, 0, 2, 2), &mut scratch)
            .is_err());
    }

    #[test]
    fn rect_outside_the_frame_is_a_typed_error() {
        let reader = FrameReader::new(
            shared(vec![0u8; 8]),
            layout(2, 2, FrameFormat::Mono, 8, 1, false),
        );
        let mut scratch = Vec::new();
        assert!(reader
            .read_rect(PixelRect::new(1, 0, 2, 1), &mut scratch)
            .is_err());
        assert!(reader
            .read_rect(PixelRect::new(0, 0, 0, 1), &mut scratch)
            .is_err());
    }
}
