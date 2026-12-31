//! DICOM image rendering: a band engine behind a pull API, a push (sink) API and
//! an output-region API.
//!
//! The pipeline is modality rescale → VOI (window) LUT → palette/colour
//! conversion → composited overlays → transform (rotation, flips, pan) → scale,
//! all fused into one band loop. A band partitions **output** rows, so a region
//! reads only the source rectangle it maps to and peak memory stays at one band
//! instead of a whole frame.
//!
//! # Entry points
//!
//! | Want | Call |
//! |---|---|
//! | one frame as a whole [`RawImage`] (`4N` bytes) | [`DicomImage::render`], [`render_frame`] |
//! | the same plus the window that was applied | [`DicomImage::render_with_info`] |
//! | stream rows without materialising the frame | [`DicomImage::render_into`], [`DicomImage::save`] |
//! | one tile of the final output | [`DicomImage::render_region_into`] |
//! | every frame of a series into one sink | [`DicomImage::frames`], [`DicomImage::render_sequence_into`] |
//! | 16-bit or float samples | [`DicomImage::render16`], [`RowFormat`] |
//! | raw samples preprocessed by the caller | [`FrameReader`], [`FrameView`], [`render_frame_view`] |
//!
//! Metadata comes from [`ImageInfo`] ([`WindowSource`] says where the window came
//! from) and never reads pixels; a push render reports the applied window,
//! rescale, invert and LUT through [`ImageInfo`] plus [`ImageLayout`] (output
//! size, region origin, row format, colour). [`CachePolicy`] caches decoded
//! encapsulated frames. [`RowTarget`] + [`RowSink`] adapt the row stream to a
//! platform or GPU backend without adding a backend here; the `radicom-image`
//! crate adds `image`-crate types and encoders on top of this module.
//!
//! `render()` is the one entry point that materialises a whole display frame by
//! contract; sinks, regions and sequences keep peak memory at one band.
//!
//! # Examples
//!
//! ```
//! use radicom::render::{DicomImage, PixelRect, RawImage, RawImageSink};
//! # use radicom::model::dataset::Dataset;
//! # use radicom::model::vr::Vr;
//! # use radicom::Tag;
//! #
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
//! #
//! # fn demo() -> Result<(), radicom::Error> {
//! let image = DicomImage::from_dataset(&sample())?;
//!
//! // Pull: the whole frame (4N) plus the window that was applied.
//! let rendered = image.render_with_info()?;
//! assert_eq!((rendered.width(), rendered.height()), (2, 2));
//!
//! // Region: one tile of the final output, at its own position.
//! let mut tile = RawImage::new(1, 1, vec![0; 4]);
//! image.render_region_into(
//!     PixelRect::new(1, 1, 1, 1),
//!     &mut RawImageSink::new(&mut tile),
//! )?;
//! assert_eq!(tile.width(), 1);
//! # Ok(())
//! # }
//! # demo().unwrap();
//! ```

use std::sync::Arc;

use crate::error::{DataError, Error};
use crate::model::dataset::Dataset;
use crate::model::element::DicomElement;
use crate::model::item::DicomItem;
use crate::model::tag::Tag;
use crate::model::vr::Vr;
use crate::pixel::overlay::OverlayData;
use crate::pixel::photometric::PhotometricInterpretation;
use crate::pixel::PixelDataRef;

/// `BitDepth` lives in `pixel` (the normalisation rule is shared with `media`);
/// `render::BitDepth` and `render::bit_depth` keep working through this
/// re-export.
pub use crate::pixel::bit_depth;
pub mod bmp;
pub mod color_table;
pub mod engine;
pub mod frame;
mod fused;
pub mod geometry;
pub mod icc;
pub mod icon;
pub mod info;
pub mod interpolation;
pub mod math;
pub mod png;
pub mod reconstruction;
pub mod sink;
pub mod spatial;
pub mod tiled;

pub use bit_depth::BitDepth;
pub use bmp::BmpSink;
pub use color_table::ColorTable;
pub use engine::{
    display_size, render_frame_into, render_frame_into_with_control, render_frame_view,
    render_region_into, render_to_image, RenderControl, RenderOverlay, RenderParams,
    RenderProgress,
};
pub use frame::{
    Band, DecodedFrame, FrameFormat, FrameLayout, FrameReader, FrameView, PixelRect, RectData,
};
use geometry::FunctionalGroupValues;
pub use geometry::{
    can_draw_localizer, intersection_localizer, projection_localizer, FrameGeometry,
    FrameGeometryType, FrameOrientation,
};
pub use icc::{IccSink, IccTransform};
pub use icon::IconImage;
pub use info::{ImageInfo, WindowSource};
pub use interpolation::{
    bilinear_bgra32, bilinear_color24, bilinear_grayscale, nearest_bgra32, nearest_grayscale,
};
pub use math::{
    BitList, Histogram, Interval, Line3, Matrix, MovingAverage, Orientation3, Plane3, Point2,
    Point3, Rect, Segment3, Slice3, Vector3,
};
pub use png::PngSink;
pub use reconstruction::{DicomGenerator, ImageData, Slice, Stack, StackType, VolumeData};
pub use sink::{ImageLayout, ImageSink, RawImageSink, RowFormat, RowSink, RowTarget};
pub use spatial::SpatialTransform;
pub use tiled::{Tile, TiledImage};

/// Default overlay colour: magenta `0xFF_FF00FF` (docs).
pub const DEFAULT_OVERLAY_COLOR: crate::pixel::Color32 =
    crate::pixel::Color32::new(0xFF, 0x00, 0xFF);

/// A parsed LUT table shared by the VOI (`(0028,3010)`) and modality
/// (`(0028,3000)`) LUT sequences (PS3.3 C.11.2.1.1 / C.11.2.1.2): a descriptor
/// `(0028,3002)` plus data `(0028,3006)`, mapping an input value to the entry at
/// `value - first_mapped`, clamped to the table's ends.
#[derive(Debug, Clone)]
pub struct LutTable {
    first_mapped: i32,
    entries: Vec<i32>,
    /// Bits per output entry (PS3.3 C.11.2.1.1 third Value: 8 or 16). It defines
    /// the unsigned output range `0..2^bits-1`.
    bits: u16,
}

impl LutTable {
    /// Builds from a LUT-sequence item's `(0028,3002)` descriptor and
    /// `(0028,3006)` data. Returns `None` when either is missing, malformed or
    /// unreadable.
    pub fn from_item(item: &Dataset) -> Option<LutTable> {
        let descriptor = item.get_element(Tag::LUT_DESCRIPTOR).ok()?;
        let data = item.get_element(Tag::LUT_DATA).ok()?;
        Self::from_elements(descriptor, data)
    }

    fn from_elements(descriptor: &DicomElement, data: &DicomElement) -> Option<LutTable> {
        let desc = descriptor.value().as_buffer()?.data().ok()?;
        // The buffer is host order in memory (docs), so `ne` bytes.
        // PS3.3 C.11.2.1.1 Note 1: the first and third Values are always
        // interpreted as unsigned, whatever the descriptor's VR; the second
        // Value's VR is US or SS and follows the input's signedness.
        let words = crate::pixel::lut_descriptor::parse_lut_descriptor(&desc)?;
        let entries = u16::try_from(words.count).unwrap_or(0);
        let first_mapped = crate::pixel::lut_descriptor::first_mapped_i32(&words, descriptor.vr());
        let bits = words.bits;
        if !matches!(bits, 8 | 16) {
            return None;
        }
        let data_vr = data.vr();
        let data = data.value().as_buffer()?.data().ok()?;

        // PS3.3 C.11.2.1.1: a count of 0 means 65536 entries. The unsigned
        // reading is the standard one; a nonconformant writer that stored a
        // two's-complement count is tolerated only when the unsigned count cannot
        // cover the data it actually wrote (fo-dicom compatibility).
        let fits = |count: usize| {
            if bits == 8 {
                data.len() >= count
            } else {
                data.len() >= count.saturating_mul(2)
            }
        };
        let unsigned_count = if entries == 0 {
            65536usize
        } else {
            entries as usize
        };
        let signed_count = if entries == 0 {
            65536usize
        } else {
            (entries as i16).unsigned_abs() as usize
        };
        let count = if fits(unsigned_count) || !fits(signed_count) {
            unsigned_count
        } else {
            signed_count
        };

        let mut out = Vec::with_capacity(count);
        if bits == 8 {
            // 8-bit entries: one byte per entry; `count + 1` bytes are legal when
            // the odd count needs one even-length padding byte (C.11.2.1.1
            // Note 2). A table whose 8-bit entries sit in 16-bit words is
            // tolerated by taking the low byte.
            if data.len() >= count && data.len() <= count + 1 {
                out.extend(data[..count].iter().map(|b| *b as i32));
            } else if data.len() >= count * 2 {
                for i in 0..count {
                    let word = u16::from_ne_bytes([data[i * 2], data[i * 2 + 1]]);
                    out.push((word & 0xFF) as i32);
                }
            } else {
                return None;
            }
        } else {
            // 16-bit entries (US/OW/SS); an SS table keeps its sign.
            if data.len() < count * 2 {
                // fo-dicom: "Number of entries in VOI LUT Sequence do not match"
                return None;
            }
            for i in 0..count {
                let pair = [data[i * 2], data[i * 2 + 1]];
                let v = if data_vr == Vr::Ss {
                    i16::from_ne_bytes(pair) as i32
                } else {
                    u16::from_ne_bytes(pair) as i32
                };
                out.push(v);
            }
        }
        Some(LutTable {
            first_mapped,
            entries: out,
            bits,
        })
    }

    /// The entry for `value`, clamped to the table's ends; `None` when empty.
    fn at(&self, value: f64) -> Option<i32> {
        if self.entries.is_empty() {
            return None;
        }
        // Truncate toward zero, matching fo-dicom `VOISequenceLUT` and pydicom
        // `apply_voi`, which cast `(int)(value - first_mapped)` (PR-05).
        let index = value.trunc() as i64 - self.first_mapped as i64;
        let clamped = index.clamp(0, self.entries.len() as i64 - 1) as usize;
        Some(self.entries[clamped])
    }

    /// Maps an input value to an 8-bit display byte through the LUT's declared
    /// output range. PS3.3 C.11.2.1.1: "The output range is from 0 to 2^n-1
    /// where n is the third Value of LUT Descriptor. This range is always
    /// unsigned." With no following Presentation LUT that range is implicitly
    /// scaled to the full display range, so an `n`-bit table maps its entries
    /// by `v * 255 / (2^n - 1)`; out-of-range entries clamp at both ends.
    pub fn map_byte(&self, value: f64) -> u8 {
        let Some(v) = self.at(value) else {
            return 0;
        };
        let max = ((1u32 << self.bits) - 1) as f64;
        ((v.max(0) as f64) * 255.0 / max).clamp(0.0, 255.0) as u8
    }

    /// Maps an input value to its raw table value (modality form).
    pub fn map_value(&self, value: f64) -> f64 {
        self.at(value).map(|v| v as f64).unwrap_or(0.0)
    }

    /// The first and last output entries, i.e. the LUT's output range
    /// (fo-dicom `ILUT.MinimumOutputValue`/`MaximumOutputValue` for a sequence
    /// LUT). `None` when the table is empty.
    pub fn output_bounds(&self) -> Option<(i32, i32)> {
        let first = *self.entries.first()?;
        let last = *self.entries.last()?;
        Some((first, last))
    }
}

/// A parsed VOI LUT (`(0028,3010)` item): maps rescaled input values to an
/// 8-bit output byte.
#[derive(Debug, Clone)]
pub struct VoiLut {
    table: LutTable,
}

impl VoiLut {
    /// Parses one (0028,3010) VOI LUT sequence item, if it is usable.
    pub fn from_item(item: &Dataset) -> Option<VoiLut> {
        LutTable::from_item(item).map(|table| VoiLut { table })
    }

    /// Maps a rescaled input value to an output byte; out-of-range clamps to the
    /// nearest endpoint (PS3.3 C.11.2.1.1).
    pub fn map(&self, value: f64) -> u8 {
        self.table.map_byte(value)
    }
}

/// A parsed modality LUT (`(0028,3000)` item): maps a stored pixel value to a
/// modality-transformed value before the VOI stage.
#[derive(Debug, Clone)]
pub struct ModalityLut {
    table: LutTable,
}

impl ModalityLut {
    /// Parses one (0028,3000) modality LUT sequence item, if it is usable.
    pub fn from_item(item: &Dataset) -> Option<ModalityLut> {
        LutTable::from_item(item).map(|table| ModalityLut { table })
    }

    /// Maps a stored value to the modality-transformed value (raw table entry).
    pub fn map(&self, stored: f64) -> f64 {
        self.table.map_value(stored)
    }

    /// The minimum/maximum output of this LUT (its first/last entry, matching
    /// fo-dicom `ModalitySequenceLUT`), `None` when the table is empty.
    pub fn output_bounds(&self) -> Option<(f64, f64)> {
        self.table
            .output_bounds()
            .map(|(first, last)| (first as f64, last as f64))
    }
}

/// VOI LUT function selector (docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiFunction {
    /// DICOM C.11.2.1.3.1 — `((v - (c - 0.5)) / (w - 1) + 0.5) * 255`.
    Linear,
    /// C.11.2.1.3.2 — linear without the −0.5/−1 adjustments.
    LinearExact,
    /// `255 / (1 + e^(−4·((v − c)/w)))`.
    Sigmoid,
}

/// Grayscale render settings for one frame (REND-04, docs).
#[derive(Debug, Clone)]
pub struct GrayscaleRenderOptions {
    /// (0028,1053) Rescale Slope, applied at the modality stage.
    pub rescale_slope: f64,
    /// (0028,1052) Rescale Intercept, applied at the modality stage.
    pub rescale_intercept: f64,
    /// (0028,1056) VOILUTFunction selecting the window formula.
    pub voi_lut_function: VoiFunction,
    /// (0028,1050) Window Center, in modality-transformed units.
    pub window_center: f64,
    /// (0028,1051) Window Width; a width below 1 renders through LINEAR_EXACT.
    pub window_width: f64,
    /// Invert the output, as MONOCHROME1 photometric interpretation does.
    pub invert: bool,
    /// Gates the VOI LUT stage (fo-dicom `UseVOILUT`): clearing it renders
    /// through the window function without discarding the parsed table.
    pub use_voi_lut: bool,
    /// Parsed first VOI LUT item, applied in place of the window function when
    /// `use_voi_lut` is set (PS3.3 C.11.2.1.1). Shared behind `Arc` so a
    /// `DicomImage` parses it once and reuses it across frames.
    pub voi_lut: Option<Arc<VoiLut>>,
    /// Parsed first modality LUT item `(0028,3000)`; when present it replaces the
    /// rescale slope/intercept at the modality stage (docs).
    pub modality_lut: Option<Arc<ModalityLut>>,
}

impl GrayscaleRenderOptions {
    /// Resolves options from a dataset (docs factory chain) for frame 0.
    pub fn from_dataset(dataset: &Dataset) -> Result<Self, Error> {
        Self::from_dataset_frame(dataset, 0)
    }

    /// Resolves options from a dataset for a specific frame (docs chain).
    ///
    /// Priority: a `(0028,3010)` VOI LUT Sequence (else WindowCenter/Width, else
    /// a per-frame functional-group window `(0028,9132)`, else
    /// Smallest/LargestImagePixelValue, else decoded pixel min/max). Rescale comes
    /// from a `(0028,3000)` modality LUT Sequence when present, else
    /// `(0028,1053)`/`(0028,1052)`.
    pub fn from_dataset_frame(dataset: &Dataset, frame: u32) -> Result<Self, Error> {
        let voi_lut = parse_voi_lut(dataset);
        let modality_lut = parse_modality_lut(dataset);
        let (mut options, window_source) =
            Self::from_dataset_frame_parts(dataset, frame, voi_lut, modality_lut);
        if window_source == WindowSource::Auto {
            let range = Self::from_min_max(dataset, frame)?;
            options.window_center = range.window_center;
            options.window_width = range.window_width;
        }
        Ok(options)
    }

    /// Builds options for `frame` from already-parsed LUT tables. `DicomImage`
    /// parses `voi_lut`/`modality_lut` once at construction and passes them here
    /// per frame, so a multi-frame render never re-parses the LUT. The
    /// window is still resolved per frame. The flag requests a window from the
    /// stored sample range when the metadata supplies none.
    fn from_dataset_frame_parts(
        dataset: &Dataset,
        frame: u32,
        voi_lut: Option<Arc<VoiLut>>,
        modality_lut: Option<Arc<ModalityLut>>,
    ) -> (Self, WindowSource) {
        // fo-dicom resolves rescale and VOILUTFunction from the flattened
        // functional groups when the top level omits them (H4,
        // GrayscaleRenderOptions.cs:225-232,295-302): enhanced MR/CT/PET carry
        // them in the per-frame Pixel Value Transformation Sequence (0028,9145).
        let functional = FunctionalGroupValues::new(dataset, frame);
        // Fall back to a per-frame (0028,9132) VOI LUT when no top-level
        // (0028,3010) table was supplied (enhanced multi-frame, PR-NV-1).
        let voi_lut = voi_lut.or_else(|| functional_voi_lut(&functional));
        let (rescale_slope, rescale_intercept) = frame_rescale(dataset, frame);

        // A VOI LUT Sequence takes precedence over WindowCenter/Width (docs):
        // when its first item is usable, no window is required. The provenance
        // is kept for `ImageInfo`, so the snapshot and the renderer cannot
        // disagree about where the window came from.
        let (window, window_source) = if voi_lut.is_some() {
            (Some((0.0, 0.0)), WindowSource::VoiLut)
        } else if let Some(window) = window_from_window_level(dataset) {
            (Some(window), WindowSource::Dataset)
        } else if let Some(window) = window_from_functional(&functional) {
            (Some(window), WindowSource::FunctionalGroup)
        } else if let Some(window) =
            window_from_pixel_value_range(dataset, rescale_slope, rescale_intercept)
        {
            (Some(window), WindowSource::ImagePixelValue)
        } else {
            (None, WindowSource::Auto)
        };
        let (window_center, window_width) = window.unwrap_or((0.0, 0.0));

        // (0028,1056) VOILUTFunction selects the window formula; LINEAR by default.
        // LINEAR with width < 1 still falls back to LINEAR_EXACT at map time (#1905).
        // A per-frame value wins over the top level (fo-dicom checks the
        // functional group first).
        let voi_lut_function = functional
            .element(Tag::VOILUT_FUNCTION)
            .and_then(element_text)
            .and_then(parse_voi_function)
            .or_else(|| voi_function_from_dataset(dataset))
            .unwrap_or(VoiFunction::Linear);

        let use_voi_lut = voi_lut.is_some();
        let invert = PhotometricInterpretation::from_dataset(dataset)
            .is_some_and(|pi| pi == PhotometricInterpretation::Monochrome1);

        // A modality LUT Sequence (0028,3000) replaces the rescale slope/intercept
        // at the modality stage (docs: the sequence LUT takes over). XA/XRF
        // display follows Clunie guidance: the modality LUT is *not* applied.
        let (rescale_slope, rescale_intercept) = if modality_lut.is_some() {
            (1.0, 0.0)
        } else {
            (rescale_slope, rescale_intercept)
        };

        let options = GrayscaleRenderOptions {
            rescale_slope,
            rescale_intercept,
            voi_lut_function,
            window_center,
            window_width,
            invert,
            use_voi_lut,
            voi_lut,
            modality_lut,
        };
        (options, window_source)
    }

    /// Options whose window covers the central `percent` of the frame's stored
    /// value histogram (REND-04 `from_histogram`, docs). Decodes native 8/16-bit
    /// frame samples to build the histogram; the modality rescale and PI inversion
    /// follow the same rules as `from_dataset`.
    pub fn from_histogram(dataset: &Dataset, frame: u32, percent: i32) -> Result<Self, Error> {
        // Two streaming passes over the sample buffer: one for the bin range, one
        // to fill the histogram. Never materialises the frame as a `Vec`.
        // Padding is excluded from the bin range (and cleared below) so a large
        // 0x0000/0xFFFF spike cannot stretch or dominate the derived window.
        let pad = padding_range(dataset);
        let mut range: Option<(f64, f64)> = None;
        visit_frame_stored_values(dataset, frame, |v| {
            if is_padding(v, pad) {
                return;
            }
            range = Some(match range {
                Some((lo, hi)) => (lo.min(v), hi.max(v)),
                None => (v, v),
            });
        })
        .map_err(|_| unsupported("histogram window needs native 8/16-bit samples"))?;
        let (min, max) = match range {
            Some((lo, hi)) => (lo.round() as i32, hi.round() as i32),
            None => return Err(unsupported("frame has no samples for a histogram")),
        };
        // A 32-bit-stored value domain has no representable bin array. The
        // histogram holds MAX_BINS bins, so a wider range is refused here rather
        // than truncated inside Histogram::new (which silently clipped the
        // window and blew out the high end of the image).
        if (max as i64 - min as i64) >= Histogram::MAX_BINS as i64 {
            return Err(unsupported("histogram window range is too wide to bin"));
        }
        let mut histogram = Histogram::new(min, max);
        visit_frame_stored_values(dataset, frame, |v| histogram.add(v.round() as i32))
            .map_err(|_| unsupported("histogram window needs native 8/16-bit samples"))?;
        // fo-dicom clears the padding bin before choosing the window
        // (GrayscaleRenderOptions.cs:505 `histogram.Clear(padding)`); the whole
        // padding range is cleared, not just its first value.
        if let Some((low, high)) = pad {
            let low = (low.round() as i32).max(min);
            let high = (high.round() as i32).min(max);
            if low <= high {
                for value in low..=high {
                    histogram.clear(value);
                }
            }
        }
        histogram.apply_window_percent(percent.clamp(1, 100));

        let start = histogram.window_start() as f64;
        let end = histogram.window_end() as f64;

        // The histogram lives in the stored-value domain, but the window is
        // applied after rescale/modality LUT in `map`. Map both bounds through
        // the same modality stage before deriving center/width (PR-03; matches
        // fo-dicom `FromHistogram`, which scales WindowStart/End by slope).
        let mut base = GrayscaleRenderOptions::from_window_level(0.0, 1.0);
        base.apply_dataset_modality_and_invert_for_frame(dataset, frame);
        let (min, max) = match &base.modality_lut {
            Some(lut) => (lut.map(start), lut.map(end)),
            None => (
                start * base.rescale_slope + base.rescale_intercept,
                end * base.rescale_slope + base.rescale_intercept,
            ),
        };
        base.window_center = (min + max) / 2.0;
        base.window_width = (max - min).abs().max(1.0);
        Ok(base)
    }

    /// Options whose window is the frame's min/max of non-padding pixels
    /// (REND-04 `from_min_max`, docs priority 4). Pixels in the
    /// `PixelPaddingValue`/`PixelPaddingRangeLimit` range are filtered; values
    /// are mapped through the modality LUT first.
    pub fn from_min_max(dataset: &Dataset, frame: u32) -> Result<Self, Error> {
        let mut base = GrayscaleRenderOptions::from_window_level(0.0, 1.0);
        base.apply_dataset_modality_and_invert_for_frame(dataset, frame);

        let (buffer, depth, width, height) = frame_sample_buffer(dataset, frame)?;
        let raw = buffer.data()?;
        let pad = padding_range(dataset);
        let mut range = None;
        visit_stored_samples(&raw, depth, width * height, |value| {
            extend_non_padding_range(&mut range, value, pad);
        });
        (base.window_center, base.window_width) = base.window_from_sample_range(range, &depth)?;
        Ok(base)
    }

    /// [`from_min_max`](Self::from_min_max) over a [`FrameReader`], so the
    /// automatic window never materializes a lazy frame.
    pub(crate) fn from_min_max_reader(
        dataset: &Dataset,
        frame: u32,
        reader: &FrameReader,
    ) -> Result<Self, Error> {
        if reader.layout().samples != 1 {
            return Err(unsupported(
                "an automatic window needs a single-sample frame",
            ));
        }
        let mut base = GrayscaleRenderOptions::from_window_level(0.0, 1.0);
        base.apply_dataset_modality_and_invert_for_frame(dataset, frame);
        let pad = padding_range(dataset);
        let depth = reader.layout().depth;
        let mut range = None;
        let mut scratch = Vec::new();
        let row_bytes = reader.layout().band_row_bytes().max(1);
        let rows_per_band =
            ((1usize << 20) / row_bytes).clamp(1, reader.layout().height as usize) as u32;
        let mut y = 0;
        while y < reader.layout().height {
            let rows = rows_per_band.min(reader.layout().height - y);
            let band = reader.read_band(y, rows, &mut scratch)?;
            for segment in &band.segments {
                let raw = &band.bytes[segment.clone()];
                if depth.allocated == 1 {
                    for &byte in raw {
                        extend_non_padding_range(
                            &mut range,
                            stored_value(depth.normalize(byte as u16), depth),
                            pad,
                        );
                    }
                } else if depth.allocated == 32 {
                    for bytes in raw.as_chunks::<4>().0 {
                        extend_non_padding_range(
                            &mut range,
                            sample32_value(u32::from_ne_bytes(*bytes), depth),
                            pad,
                        );
                    }
                } else {
                    visit_normalized_samples(raw, depth, |value| {
                        extend_non_padding_range(&mut range, stored_value(value, depth), pad);
                    });
                }
            }
            y += rows;
        }
        (base.window_center, base.window_width) = base.window_from_sample_range(range, &depth)?;
        Ok(base)
    }

    fn window_from_sample_range(
        &self,
        range: Option<(f64, f64)>,
        depth: &BitDepth,
    ) -> Result<(f64, f64), Error> {
        let (min, max) = range.ok_or_else(|| unsupported("frame has no non-padding samples"))?;
        // Clamp to the declared stored-value range before rescaling (fo-dicom
        // `FromMinMax` clamps to BitDepth.Minimum/MaximumValue; PR-07).
        let (min, max) = clamp_min_max_to_depth(min, max, depth);
        let (min, max) = match &self.modality_lut {
            Some(lut) => (lut.map(min), lut.map(max)),
            None => (
                min * self.rescale_slope + self.rescale_intercept,
                max * self.rescale_slope + self.rescale_intercept,
            ),
        };
        Ok(((min + max) / 2.0, (max - min).abs().max(1.0)))
    }

    /// Options from the Smallest/LargestImagePixelValue tags `(0028,0106)`/
    /// `(0028,0107)` (REND-04 `from_image_pixel_value_tags`, docs priority 3).
    /// Errors when either tag is absent.
    pub fn from_image_pixel_value_tags(dataset: &Dataset) -> Result<Self, Error> {
        Self::from_image_pixel_value_tags_for_frame(dataset, 0)
    }

    /// Frame-specific variant of [`Self::from_image_pixel_value_tags`]: the
    /// rescale slope/intercept comes from the frame's functional group when the
    /// top level omits it.
    pub fn from_image_pixel_value_tags_for_frame(
        dataset: &Dataset,
        frame: u32,
    ) -> Result<Self, Error> {
        let (smallest, largest) = match (
            first_number(dataset, Tag::SMALLEST_IMAGE_PIXEL_VALUE),
            first_number(dataset, Tag::LARGEST_IMAGE_PIXEL_VALUE),
        ) {
            (Some(lo), Some(hi)) => (lo, hi),
            _ => return Err(unsupported("no Smallest/LargestImagePixelValue tags")),
        };
        // The tags are stored values, so build the window in the physical units the
        // map stage uses; a non-increasing range is not a usable window (PR-C-05).
        if smallest >= largest {
            return Err(unsupported(
                "SmallestImagePixelValue is not less than LargestImagePixelValue",
            ));
        }
        let (low, high) = match parse_modality_lut(dataset) {
            Some(lut) => (lut.map(smallest), lut.map(largest)),
            None => {
                let (slope, intercept) = frame_rescale(dataset, frame);
                (smallest * slope + intercept, largest * slope + intercept)
            }
        };
        let mut base = GrayscaleRenderOptions::from_window_level(
            (low + high) / 2.0,
            (high - low).abs().max(1.0),
        );
        base.apply_dataset_modality_and_invert_for_frame(dataset, frame);
        Ok(base)
    }

    /// Options covering the full stored bit range (REND-04 `from_bit_range`,
    /// docs): a window over the bit range converted to physical values, i.e.
    /// through a modality LUT's output range when present, else through the
    /// rescale slope/intercept (fo-dicom `FromBitRange`,
    /// `GrayscaleRenderOptions.cs:446-472`).
    pub fn from_bit_range(dataset: &Dataset) -> Result<Self, Error> {
        let pixel = PixelDataRef::from_dataset(dataset)?;
        let bits = match pixel.bits_stored() {
            0 => pixel.bits_allocated()?,
            b => b,
        };
        if bits == 0 || bits > 32 {
            return Err(unsupported("stored bit depth is not renderable"));
        }
        let signed = pixel.pixel_representation() != 0;
        let depth = BitDepth::new(pixel.bits_allocated()?, bits, pixel.high_bit(), signed);
        let (min, max) = match parse_modality_lut(dataset).and_then(|lut| lut.output_bounds()) {
            // a modality LUT replaces the rescale and defines its own output range
            Some((first, last)) => (first, last),
            None => {
                let slope = first_number(dataset, Tag::RESCALE_SLOPE).unwrap_or(1.0);
                let intercept = first_number(dataset, Tag::RESCALE_INTERCEPT).unwrap_or(0.0);
                (
                    depth.min_value() as f64 * slope + intercept,
                    depth.max_value() as f64 * slope + intercept,
                )
            }
        };
        let mut base = GrayscaleRenderOptions::from_window_level(
            (min + max) / 2.0,
            (max - min).abs().max(1.0),
        );
        base.apply_dataset_modality_and_invert(dataset);
        Ok(base)
    }

    /// A per-frame functional-group window (REND-04 priority 2, docs):
    /// flattens enhanced-multiframe functional groups for `frame` (DS-06) and
    /// reads WindowCenter/Width from them, so the `(0028,9132)` FrameVOILUTSequence
    /// item and a direct functional-group window are both found. Errors when absent.
    pub fn from_functional_window_level(
        dataset: &Dataset,
        frame: u32,
    ) -> Result<(f64, f64), Error> {
        window_from_functional(&FunctionalGroupValues::new(dataset, frame))
            .ok_or_else(|| unsupported("no functional-group window for this frame"))
    }

    /// Applies the rescale/modality-LUT and inversion rules shared by the
    /// dataset-driven factories (docs).
    fn apply_dataset_modality_and_invert(&mut self, dataset: &Dataset) {
        self.apply_dataset_modality_and_invert_for_frame(dataset, 0);
    }

    /// Frame-aware form: rescale slope/intercept fall back to the frame's
    /// Pixel Value Transformation Sequence (0028,9145) when absent at the top
    /// level, matching fo-dicom's flattened functional groups.
    fn apply_dataset_modality_and_invert_for_frame(&mut self, dataset: &Dataset, frame: u32) {
        // Numeric-first like the rest of the factory chain (docs): a rescale
        // stored in a binary attribute must not be read as lossy text.
        let (slope, intercept) = frame_rescale(dataset, frame);
        self.rescale_slope = slope;
        self.rescale_intercept = intercept;
        self.modality_lut = parse_modality_lut(dataset);
        if self.modality_lut.is_some() {
            self.rescale_slope = 1.0;
            self.rescale_intercept = 0.0;
        }
        self.invert = PhotometricInterpretation::from_dataset(dataset)
            .is_some_and(|pi| pi == PhotometricInterpretation::Monochrome1);
        self.voi_lut_function = voi_function_from_dataset(dataset).unwrap_or(VoiFunction::Linear);
    }

    /// Options from an explicit window (REND-04 `from_window_level`).
    pub fn from_window_level(center: f64, width: f64) -> Self {
        GrayscaleRenderOptions {
            rescale_slope: 1.0,
            rescale_intercept: 0.0,
            voi_lut_function: VoiFunction::Linear,
            window_center: center,
            window_width: width,
            invert: false,
            use_voi_lut: false,
            voi_lut: None,
            modality_lut: None,
        }
    }

    /// Maps a stored pixel value to an 8-bit display value through the full
    /// chain: modality (LUT sequence or rescale) → VOI (LUT or window).
    pub fn map(&self, stored: f64) -> u8 {
        let value = match &self.modality_lut {
            // a present modality LUT replaces the rescale slope/intercept
            Some(lut) => lut.map(stored),
            None => stored * self.rescale_slope + self.rescale_intercept,
        };
        self.map_rescaled(value)
    }

    /// Applies only the VOI stage to an already-rescaled value.
    ///
    /// The final byte truncates, matching fo-dicom's `PrecalculatedLUT`, which
    /// stores `(int)_lut[i]` rather than rounding.
    pub fn map_rescaled(&self, value: f64) -> u8 {
        // A present VOI LUT Sequence overrides the window function (docs);
        // `use_voi_lut` is the switch that turns that stage off, like fo-dicom's
        // `UseVOILUT` property.
        if let Some(lut) = self.voi_lut.as_ref().filter(|_| self.use_voi_lut) {
            let mut out = lut.map(value) as f64;
            if self.invert {
                out = 255.0 - out;
            }
            return out.clamp(0.0, 255.0) as u8;
        }
        let mut out = match self.voi_lut_function {
            // width < 1 is treated as <= 1 to avoid a divide-by-zero (docs)
            VoiFunction::Linear => {
                let w = self.window_width;
                if w == 1.0 {
                    // PS3.3 C.11.2.1.2.1: a width of exactly one is a threshold
                    // at the centre — `x <= c - 0.5` is the minimum output.
                    if value <= self.window_center - 0.5 {
                        0.0
                    } else {
                        255.0
                    }
                } else if w < 1.0 {
                    return self.map_rescaled_exact(value);
                } else {
                    ((value - (self.window_center - 0.5)) / (w - 1.0) + 0.5) * 255.0
                }
            }
            VoiFunction::LinearExact => linear_exact(value, self.window_center, self.window_width),
            VoiFunction::Sigmoid => {
                let w = if self.window_width == 0.0 {
                    1.0
                } else {
                    self.window_width
                };
                255.0 / (1.0 + (-4.0 * ((value - self.window_center) / w)).exp())
            }
        };
        if self.invert {
            out = 255.0 - out;
        }
        out.clamp(0.0, 255.0) as u8
    }

    /// [`Self::map`] at 16-bit precision.
    ///
    /// LINEAR and SIGMOID are computed in floating point and scaled to
    /// `0..=65535`; a VOI LUT Sequence (8-bit by definition in the current
    /// tables) and LINEAR_EXACT are 8-bit values scaled by 257.
    pub fn map16(&self, stored: f64) -> u16 {
        let value = match &self.modality_lut {
            Some(lut) => lut.map(stored),
            None => stored * self.rescale_slope + self.rescale_intercept,
        };
        self.map_rescaled16(value)
    }

    /// Applies only the VOI stage to an already-rescaled value at 16-bit
    /// precision.
    pub fn map_rescaled16(&self, value: f64) -> u16 {
        if let Some(lut) = self.voi_lut.as_ref().filter(|_| self.use_voi_lut) {
            let out = f64::from(lut.map(value)) * 257.0;
            let out = if self.invert { 65535.0 - out } else { out };
            return out.clamp(0.0, 65535.0) as u16;
        }
        let mut out = match self.voi_lut_function {
            VoiFunction::Linear => {
                let w = self.window_width;
                if w == 1.0 {
                    if value <= self.window_center - 0.5 {
                        0.0
                    } else {
                        65535.0
                    }
                } else if w < 1.0 {
                    let out = linear_exact(value, self.window_center, self.window_width) * 257.0;
                    let out = if self.invert { 65535.0 - out } else { out };
                    return out.clamp(0.0, 65535.0) as u16;
                } else {
                    ((value - (self.window_center - 0.5)) / (w - 1.0) + 0.5) * 65535.0
                }
            }
            VoiFunction::LinearExact => {
                linear_exact(value, self.window_center, self.window_width) * 257.0
            }
            VoiFunction::Sigmoid => {
                let w = if self.window_width == 0.0 {
                    1.0
                } else {
                    self.window_width
                };
                65535.0 / (1.0 + (-4.0 * ((value - self.window_center) / w)).exp())
            }
        };
        if self.invert {
            out = 65535.0 - out;
        }
        out.clamp(0.0, 65535.0) as u16
    }

    fn map_rescaled_exact(&self, value: f64) -> u8 {
        let out = linear_exact(value, self.window_center, self.window_width);
        let out = if self.invert { 255.0 - out } else { out };
        out.clamp(0.0, 255.0) as u8
    }
}

impl Default for GrayscaleRenderOptions {
    /// Identity display settings: unit rescale, no window, no LUTs.
    fn default() -> Self {
        GrayscaleRenderOptions {
            rescale_slope: 1.0,
            rescale_intercept: 0.0,
            voi_lut_function: VoiFunction::Linear,
            window_center: 0.0,
            window_width: 0.0,
            invert: false,
            use_voi_lut: false,
            voi_lut: None,
            modality_lut: None,
        }
    }
}

/// Parses a per-frame `(0028,9132)` Frame VOI LUT Sequence item from the
/// flattened functional groups (enhanced multi-frame). Each item carries its own
/// `(0028,3002)` LUT Descriptor + `(0028,3006)` LUT Data.
///
/// The group view expands the frame item one level, so a nested
/// `(0028,3010)` VOI LUT Sequence lands at the top of the flattened set; a bare
/// descriptor/data pair is read from the set itself.
fn functional_voi_lut(groups: &FunctionalGroupValues<'_>) -> Option<Arc<VoiLut>> {
    if let Some(DicomItem::Sequence(sequence)) = groups.item(Tag::VOILUT_SEQUENCE) {
        if let Some(lut) = sequence.items().first().and_then(VoiLut::from_item) {
            return Some(Arc::new(lut));
        }
    }
    let descriptor = groups.element(Tag::LUT_DESCRIPTOR)?;
    let data = groups.element(Tag::LUT_DATA)?;
    let table = LutTable::from_elements(descriptor, data)?;
    Some(Arc::new(VoiLut { table }))
}

/// Window center/width read from an already-flattened functional-group set
/// (`(0028,9132)` FrameVOILUTSequence item or a direct window element).
fn window_from_functional(groups: &FunctionalGroupValues<'_>) -> Option<(f64, f64)> {
    let center = first_number_from_element(groups.element(Tag::WINDOW_CENTER)?)?;
    let width = first_number_from_element(groups.element(Tag::WINDOW_WIDTH)?)?;
    Some((center, width))
}

/// Parses the first `(0028,3010)` VOI LUT item into a shared table, if usable.
fn parse_voi_lut(dataset: &Dataset) -> Option<Arc<VoiLut>> {
    dataset
        .try_get_sequence(Tag::VOILUT_SEQUENCE)
        .and_then(|seq| seq.items().first())
        .and_then(VoiLut::from_item)
        .map(Arc::new)
}

/// Parses the first `(0028,3000)` modality LUT item, honouring the XA/XRF
/// rule that display omits it (Clunie guidance, docs).
fn parse_modality_lut(dataset: &Dataset) -> Option<Arc<ModalityLut>> {
    if is_xa_xrf(dataset) {
        return None;
    }
    dataset
        .try_get_sequence(Tag::MODALITY_LUT_SEQUENCE)
        .and_then(|seq| seq.items().first())
        .and_then(ModalityLut::from_item)
        .map(Arc::new)
}

/// The `(0028,1056)` VOILUTFunction selector (CS), or `None` when absent.
/// fo-dicom `DicomImage.VOILUTFunction` mapping: SIGMOID / LINEAR_EXACT / LINEAR;
/// an unknown non-empty value reads as LINEAR.
fn voi_function_from_dataset(dataset: &Dataset) -> Option<VoiFunction> {
    parse_voi_function(dataset.try_get_str_ref(Tag::VOILUT_FUNCTION)?)
}

fn parse_voi_function(text: &str) -> Option<VoiFunction> {
    match text.trim() {
        v if v.eq_ignore_ascii_case("SIGMOID") => Some(VoiFunction::Sigmoid),
        v if v.eq_ignore_ascii_case("LINEAR_EXACT") => Some(VoiFunction::LinearExact),
        // #1891: an empty value is ignored, not a selector
        "" => None,
        _ => Some(VoiFunction::Linear),
    }
}

fn linear_exact(value: f64, center: f64, width: f64) -> f64 {
    if width == 0.0 {
        return if value > center { 255.0 } else { 0.0 };
    }
    ((value - center) / width + 0.5) * 255.0
}

/// True for X-Ray Angiographic / X-Ray Radiofluoroscopic Image Storage SOP
/// classes (including the retired biplane class), whose display omits the
/// modality LUT (Clunie guidance, docs; GrayscaleRenderOptions.cs:167-174).
fn is_xa_xrf(dataset: &Dataset) -> bool {
    // generated constants, not literals: the CI UID guard in lib.rs enforces it
    let xa = crate::uids::X_RAY_ANGIOGRAPHIC_IMAGE_STORAGE;
    let xrf = crate::uids::X_RAY_RADIOFLUOROSCOPIC_IMAGE_STORAGE;
    let xa_biplane = crate::uids::X_RAY_ANGIOGRAPHIC_BI_PLANE_IMAGE_STORAGE_RETIRED;
    dataset
        .try_get_str_ref(Tag::SOP_CLASS_UID)
        .map(|uid| {
            let uid = uid.trim();
            uid == xa || uid == xrf || uid == xa_biplane
        })
        .unwrap_or(false)
}

/// Clamps a stored-value range to the `BitDepth` representable range (fo-dicom
/// `FromMinMax` does the same before applying rescale; PR-07).
fn clamp_min_max_to_depth(min: f64, max: f64, depth: &BitDepth) -> (f64, f64) {
    (
        min.max(depth.min_value() as f64),
        max.min(depth.max_value() as f64),
    )
}

/// Resolves the top-level WindowCenter/WindowWidth pair (docs priority 1).
///
/// The per-frame functional-group window is resolved separately in
/// [`GrayscaleRenderOptions::from_dataset_frame_parts`]: fo-dicom tries it
/// before the Smallest/LargestImagePixelValue fallback below.
fn window_from_window_level(dataset: &Dataset) -> Option<(f64, f64)> {
    let center = first_number(dataset, Tag::WINDOW_CENTER)?;
    let width = first_number(dataset, Tag::WINDOW_WIDTH)?;
    // Only a non-positive or non-finite width is unusable. A width below 1 still
    // renders through the LINEAR_EXACT branch of `map_rescaled` (PR-C-02), so it
    // must not be discarded in favour of a coarser source.
    if !(width.is_finite() && width > 0.0) {
        return None;
    }
    Some((center, width))
}

/// Resolves the rescale slope/intercept for `frame`: top-level attributes win,
/// else the frame's Pixel Value Transformation Sequence `(0028,9145)`.
fn frame_rescale(dataset: &Dataset, frame: u32) -> (f64, f64) {
    let functional = FunctionalGroupValues::new(dataset, frame);
    let slope = first_number(dataset, Tag::RESCALE_SLOPE)
        .or_else(|| {
            functional
                .element(Tag::RESCALE_SLOPE)
                .and_then(first_number_from_element)
        })
        .unwrap_or(1.0);
    let intercept = first_number(dataset, Tag::RESCALE_INTERCEPT)
        .or_else(|| {
            functional
                .element(Tag::RESCALE_INTERCEPT)
                .and_then(first_number_from_element)
        })
        .unwrap_or(0.0);
    (slope, intercept)
}

/// Resolves Smallest/LargestImagePixelValue into a min/max window (docs
/// priority 3), converting the stored-value bounds with the frame's resolved
/// rescale (or a Modality LUT when present).
fn window_from_pixel_value_range(
    dataset: &Dataset,
    rescale_slope: f64,
    rescale_intercept: f64,
) -> Option<(f64, f64)> {
    let smallest = first_number(dataset, Tag::SMALLEST_IMAGE_PIXEL_VALUE)?;
    let largest = first_number(dataset, Tag::LARGEST_IMAGE_PIXEL_VALUE)?;
    // A degenerate or inverted range is not a window; fall through to FromMinMax
    // (PR-C-05).
    if smallest >= largest {
        return None;
    }
    // The tags are stored values: convert to the physical units `map()` works in.
    // A Modality LUT replaces the rescale and defines its own output domain, so
    // route the bounds through it exactly like `from_min_max`/`from_bit_range`.
    let (low, high) = match parse_modality_lut(dataset) {
        Some(lut) => (lut.map(smallest), lut.map(largest)),
        None => (
            smallest * rescale_slope + rescale_intercept,
            largest * rescale_slope + rescale_intercept,
        ),
    };
    if low >= high {
        return None;
    }
    let center = (low + high) / 2.0;
    let width = (high - low).abs().max(1.0);
    Some((center, width))
}

/// Parses the first value of a numeric (DS/IS) attribute, tolerating the
/// backslash-separated multi-value form.
pub(crate) fn first_number(dataset: &Dataset, tag: Tag) -> Option<f64> {
    first_number_from_element(dataset.get_element(tag).ok()?)
}

pub(crate) fn first_number_from_element(element: &DicomElement) -> Option<f64> {
    // Numeric VRs (US/SS/UL/SL/FL/FD) are byte-backed; string VRs (IS/DS) hold
    // text. Read numeric first so US attributes like PixelPaddingValue work, then
    // fall back to the textual form.
    if let Ok(v) = element.get::<f64>(None) {
        return Some(v);
    }
    let text = element_text(element)?;
    text.split('\\')
        .next()?
        .trim_matches(|c: char| c.is_whitespace() || c == '\0')
        .parse::<f64>()
        .ok()
}

fn element_text(element: &DicomElement) -> Option<&str> {
    match element.value() {
        crate::model::element::ElementValue::Str(text) => Some(text),
        crate::model::element::ElementValue::Bytes(buffer) if element.vr().is_string() => {
            std::str::from_utf8(buffer.as_slice()?).ok()
        }
        _ => None,
    }
}

/// The pixel padding range (PS3.3 C.7.6.3.1.2.3): `PixelPaddingValue` alone, or
/// the inclusive `[PixelPaddingValue, PixelPaddingRangeLimit]` range when the
/// limit is present. A limit below the value is malformed and ignored, so the
/// single padding value still applies.
fn padding_range(dataset: &Dataset) -> Option<(f64, f64)> {
    let value = first_number(dataset, Tag::PIXEL_PADDING_VALUE)?;
    match first_number(dataset, Tag::PIXEL_PADDING_RANGE_LIMIT) {
        Some(limit) if limit >= value => Some((value, limit)),
        _ => Some((value, value)),
    }
}

/// Whether a stored sample falls in the padding range (both ends inclusive).
fn is_padding(value: f64, range: Option<(f64, f64)>) -> bool {
    range.is_some_and(|(low, high)| value >= low && value <= high)
}

fn extend_non_padding_range(
    range: &mut Option<(f64, f64)>,
    value: f64,
    padding: Option<(f64, f64)>,
) {
    if !is_padding(value, padding) {
        *range = Some(match *range {
            Some((lo, hi)) => (lo.min(value), hi.max(value)),
            None => (value, value),
        });
    }
}

/// Borrows one native 1/8/16/32-bit frame's byte window plus its [`BitDepth`] and
/// frame dimensions.
///
/// Reads a frame through the read-only [`PixelDataRef`] view.
fn frame_sample_buffer(
    dataset: &Dataset,
    frame: u32,
) -> Result<(crate::model::buffer::SharedBuffer, BitDepth, usize, usize), Error> {
    let pixel = PixelDataRef::from_dataset(dataset)?;
    let bits = pixel.bits_allocated()?;
    if bits == 64 {
        return Err(unsupported(
            "64-bit grayscale samples are not supported (supported: 1, 8, 16, 32)",
        ));
    }
    if !matches!(bits, 1 | 8 | 16 | 32) || pixel.transfer_syntax().is_encapsulated() {
        return Err(unsupported(
            "frame values need native 1/8/16/32-bit samples",
        ));
    }
    let stored = match pixel.bits_stored() {
        0 => bits,
        s => s.min(bits),
    };
    let (width, height) = (pixel.width() as usize, pixel.height() as usize);
    let signed = pixel.pixel_representation() != 0;
    let depth = BitDepth::new(bits, stored, pixel.high_bit(), signed);
    let buffer = pixel.get_frame(frame)?;
    Ok((buffer, depth, width, height))
}

/// Calls `f` once per stored sample of a native 1/8/16/32-bit frame, without
/// ever materialising the frame as a `Vec`. Values are normalised and
/// sign-extended from the stored depth, matching the previous whole-frame
/// `Vec<f64>` result exactly.
fn visit_frame_stored_values(
    dataset: &Dataset,
    frame: u32,
    f: impl FnMut(f64),
) -> Result<(), Error> {
    let (buffer, depth, width, height) = frame_sample_buffer(dataset, frame)?;
    visit_stored_samples(&buffer.data()?, depth, width * height, f);
    Ok(())
}

fn visit_stored_samples(raw: &[u8], depth: BitDepth, count: usize, mut f: impl FnMut(f64)) {
    match depth.allocated {
        1 => {
            for bit in single_bit_samples(raw, count) {
                f(stored_value(depth.normalize(bit), depth));
            }
        }
        32 => {
            for bytes in raw.as_chunks::<4>().0 {
                f(sample32_value(u32::from_ne_bytes(*bytes), depth));
            }
        }
        _ => visit_normalized_samples(raw, depth, |value| f(stored_value(value, depth))),
    }
}

fn visit_normalized_samples(raw: &[u8], depth: BitDepth, mut f: impl FnMut(u16)) {
    if depth.allocated == 8 {
        for &byte in raw {
            f(depth.normalize(byte as u16));
        }
    } else {
        for bytes in raw.as_chunks::<2>().0 {
            f(depth.normalize(u16::from_ne_bytes(*bytes)));
        }
    }
}

fn stored_value(normalized: u16, depth: BitDepth) -> f64 {
    if depth.signed {
        signed_from_stored(normalized, depth.stored)
    } else {
        normalized as f64
    }
}

/// PS3.5 §8.2: rows are continuous and the first sample occupies bit zero.
fn single_bit_samples(raw: &[u8], count: usize) -> impl Iterator<Item = u16> + '_ {
    (0..count).map(move |index| {
        let byte = raw.get(index / 8).copied().unwrap_or(0);
        ((byte >> (index % 8)) & 1) as u16
    })
}

/// Interprets a normalised `stored`-bit sample as a signed value.
fn signed_from_stored(normalized: u16, stored: u16) -> f64 {
    if stored == 0 {
        return normalized as f64;
    }
    if stored >= 16 {
        return (normalized as i16) as f64;
    }
    let sign = 1u16 << (stored - 1);
    if normalized & sign != 0 {
        (normalized as i32 - (1i32 << stored)) as f64
    } else {
        normalized as f64
    }
}

/// A rendered frame: 8-bit grayscale expanded to a BGRA32 buffer (REND-07
/// `RawImage` default backend, docs).
#[derive(Debug, Clone)]
pub struct RawImage {
    width: u32,
    height: u32,
    /// BGRA32, row-major, top-left origin.
    bytes: Vec<u8>,
}

impl RawImage {
    /// Builds an image from BGRA32 bytes.
    ///
    /// # Panics
    ///
    /// Panics when a dimension is zero — a zero-sized PNG/BMP has an invalid
    /// header, so an empty image can never be encoded — or unless
    /// `bytes.len() == width * height * 4`. Every public encoder (`to_png`,
    /// `to_bmp`, `copy_overlays`, `scaled`, …) indexes the buffer by that
    /// invariant, so a short buffer can no longer panic later with an
    /// out-of-bounds index. Use [`RawImage::try_new`] for untrusted lengths.
    pub fn new(width: u32, height: u32, bytes: Vec<u8>) -> Self {
        assert!(
            width > 0 && height > 0,
            "RawImage needs a non-zero size (got {width}x{height})"
        );
        assert_eq!(
            (width as usize)
                .checked_mul(height as usize)
                .and_then(|pixels| pixels.checked_mul(4)),
            Some(bytes.len()),
            "RawImage bytes must be width*height*4 BGRA32 ({width}x{height})"
        );
        RawImage {
            width,
            height,
            bytes,
        }
    }

    /// Like [`RawImage::new`] but returns an error instead of panicking when a
    /// dimension is zero or `bytes` is not exactly `width * height * 4`.
    pub fn try_new(width: u32, height: u32, bytes: Vec<u8>) -> Result<Self, Error> {
        if width == 0 || height == 0 {
            return Err(Error::Data(DataError::Other {
                message: format!(
                    "RawImage needs a non-zero size (got {width}x{height}); \
                     a zero-sized image has no valid PNG/BMP header"
                ),
            }));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4));
        if expected != Some(bytes.len()) {
            return Err(Error::Data(DataError::Other {
                message: format!(
                    "RawImage needs {expected:?} BGRA bytes for {width}x{height}, got {}",
                    bytes.len()
                ),
            }));
        }
        Ok(RawImage {
            width,
            height,
            bytes,
        })
    }

    /// The image width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// The image height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The raw BGRA32 bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The raw BGRA32 bytes, mutable. Length stays `width * height * 4`, so a
    /// caller can map channels in place without a second full-image buffer.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// The BGRA pixels as `u32` (0xAARRGGBB, matching fo-dicom's Image).
    pub fn pixels(&self) -> Vec<u32> {
        self.bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
            .collect()
    }

    /// Remaps each pixel's grey level through `table` (REND-02 OutputLUT /
    /// REND-06 `ColorTable`). The blue channel carries the 8-bit grey value.
    pub fn apply_colormap(&mut self, table: &ColorTable) {
        for px in self.bytes.as_chunks_mut::<4>().0 {
            let c = table.get(px[0]);
            px[0] = c.b;
            px[1] = c.g;
            px[2] = c.r;
            if c.a != 0 {
                px[3] = c.a;
            }
        }
    }

    /// Returns a copy resized by `factor` (fo-dicom `DicomImage.Scale`): the
    /// output dimensions become `round(width*factor) × round(height*factor)`,
    /// bilinearly resampled per colour channel (REND-01/06). A non-positive or
    /// unit factor, or an unchanged size, returns an unmodified clone.
    pub fn scaled(&self, factor: f64) -> RawImage {
        if !factor.is_finite() || factor <= 0.0 || factor == 1.0 {
            return self.clone();
        }
        let out_w = ((self.width as f64 * factor).round() as u32).max(1);
        let out_h = ((self.height as f64 * factor).round() as u32).max(1);
        if out_w == self.width && out_h == self.height {
            return self.clone();
        }
        // resample the render buffer directly: BGRA in, BGRA out, no round trip
        // through an RGB copy (docs)
        let out = interpolation::bilinear_bgra32(
            &self.bytes,
            self.width as usize,
            self.height as usize,
            out_w as usize,
            out_h as usize,
        );
        RawImage::new(out_w, out_h, out)
    }

    /// Encodes the image as a PNG (8-bit grayscale, no alpha) into `out`.
    ///
    /// Zero-dependency: uses flate2's zlib for the IDAT stream and computes the
    /// CRC32 the PNG format requires. PNG is grayscale because the render
    /// output is 8-bit luminance.
    pub fn to_png(&self) -> Vec<u8> {
        // Build the grayscale scanline buffer optimistically: the "is every pixel
        // grey" test and the luminance copy are one pass. A colour image cannot
        // be represented as grayscale without discarding R/G, so it falls back to
        // true-colour RGB (at most one discarded buffer).
        let mut raw = Vec::with_capacity((self.width * self.height + self.height) as usize);
        for y in 0..self.height {
            raw.push(0); // filter type 0 (None) per scanline
            for x in 0..self.width {
                let i = ((y * self.width + x) * 4) as usize;
                if self.bytes[i] != self.bytes[i + 1] || self.bytes[i + 1] != self.bytes[i + 2] {
                    return self.to_png_rgb();
                }
                // BGRA → luminance is already the blue channel (B==G==R for gray)
                raw.push(self.bytes[i]);
            }
        }
        self.encode_png(&raw, 0) // colour type 0 = grayscale
    }

    /// Encodes the image as an 8-bit RGB PNG (3 channels, no alpha).
    ///
    /// Used for colour/palette render output; grayscale output still uses
    /// [`to_png`](Self::to_png) so it stays a compact single-channel PNG.
    pub fn to_png_rgb(&self) -> Vec<u8> {
        let mut raw = Vec::with_capacity((self.width * self.height * 3 + self.height) as usize);
        for y in 0..self.height {
            raw.push(0); // filter type 0 (None)
            for x in 0..self.width {
                let i = ((y * self.width + x) * 4) as usize;
                // BGRA → RGB
                raw.push(self.bytes[i + 2]);
                raw.push(self.bytes[i + 1]);
                raw.push(self.bytes[i]);
            }
        }
        self.encode_png(&raw, 2) // colour type 2 = truecolour RGB
    }

    /// Encodes the image as an uncompressed 24-bit BGR Windows BMP (bottom-up,
    /// rows padded to a 4-byte boundary). Zero-dependency counterpart to
    /// [`to_png`](Self::to_png) for REND-07's "PNG/BMP export".
    pub fn to_bmp(&self) -> Vec<u8> {
        let w = self.width as usize;
        let h = self.height as usize;
        let row_bytes = w * 3;
        let padded_row = (row_bytes + 3) & !3;
        let image_size = padded_row * h;
        let file_size = 54 + image_size;
        let mut out = Vec::with_capacity(file_size);
        // BITMAPFILEHEADER (14 bytes)
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(file_size as u32).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved 1
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved 2
        out.extend_from_slice(&54u32.to_le_bytes()); // pixel-data offset
                                                     // BITMAPINFOHEADER (40 bytes)
        out.extend_from_slice(&40u32.to_le_bytes()); // header size
        out.extend_from_slice(&(self.width as i32).to_le_bytes());
        out.extend_from_slice(&(self.height as i32).to_le_bytes()); // positive → bottom-up
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&24u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB (uncompressed)
        out.extend_from_slice(&(image_size as u32).to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes()); // x pixels/metre (~72 dpi)
        out.extend_from_slice(&2835i32.to_le_bytes()); // y pixels/metre
        out.extend_from_slice(&0u32.to_le_bytes()); // colours used
        out.extend_from_slice(&0u32.to_le_bytes()); // important colours
                                                    // pixel data: bottom-up rows, B,G,R per pixel, row padded to 4 bytes
        let pad = padded_row - row_bytes;
        for y in (0..h).rev() {
            for x in 0..w {
                let i = (y * w + x) * 4;
                out.push(self.bytes[i]); // B
                out.push(self.bytes[i + 1]); // G
                out.push(self.bytes[i + 2]); // R
            }
            out.resize(out.len() + pad, 0u8);
        }
        out
    }

    /// Writes the image to `path`, choosing the encoding from the extension:
    /// `.bmp` → BMP; otherwise PNG (single-channel grayscale when every pixel is
    /// grey, else true-colour RGB). Dependency-free `save(path)` (docs).
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), Error> {
        let path = path.as_ref();
        let is_bmp = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("bmp"));
        let bytes = if is_bmp {
            self.to_bmp()
        } else {
            // `to_png` picks grayscale vs true-colour itself, so the "is every
            // pixel grey" scan runs once instead of once here and once there.
            self.to_png()
        };
        std::fs::write(path, bytes)?;
        Ok(())
    }

    /// Wraps filtered scanlines in the PNG container with the given colour type.
    fn encode_png(&self, raw: &[u8], color_type: u8) -> Vec<u8> {
        let mut png = Vec::new();
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&self.width.to_be_bytes());
        ihdr.extend_from_slice(&self.height.to_be_bytes());
        ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]); // 8-bit, color_type, deflate, filter 0, no interlace
        write_chunk(&mut png, b"IHDR", &ihdr);
        let compressed = zlib_compress(raw);
        write_chunk(&mut png, b"IDAT", &compressed);
        write_chunk(&mut png, b"IEND", &[]);
        png
    }

    /// OR-composites one overlay onto this image (docs step 4).
    ///
    /// Sets overlay bits to `color`, placed at the overlay's Origin (1-based,
    /// so the top-left pixel lands at `origin - 1`). Pixels outside the image
    /// are clipped, never panicking (docs checklist).
    pub fn composite_overlay(
        &mut self,
        overlay: &OverlayData,
        dataset: &Dataset,
        color: crate::pixel::Color32,
    ) -> Result<(), Error> {
        self.composite_overlay_at_frame(overlay, dataset, 0, color)
    }

    /// Like [`Self::composite_overlay`], but resolves an embedded overlay plane
    /// from `frame` instead of frame 0.
    pub fn composite_overlay_at_frame(
        &mut self,
        overlay: &OverlayData,
        dataset: &Dataset,
        frame: u32,
        color: crate::pixel::Color32,
    ) -> Result<(), Error> {
        let bits = overlay.load_frame(dataset, frame)?;
        let bits_data = bits.data()?;
        let bits: &[u8] = bits_data.as_ref();
        let ov_rows = overlay.rows() as usize;
        let ov_cols = overlay.columns() as usize;
        if ov_rows == 0 || ov_cols == 0 {
            return Ok(());
        }
        // a buffer too small to hold the overlay's bit plane is skipped (docs)
        if bits.len() < (ov_cols * ov_rows).div_ceil(8) {
            return Ok(());
        }
        // Origin is 1-based; the composite starts at origin-1
        let (origin_x, origin_y) = overlay.origin();
        let base_x = origin_x as isize - 1;
        let base_y = origin_y as isize - 1;

        for oy in 0..ov_rows {
            for ox in 0..ov_cols {
                let bit = oy * ov_cols + ox;
                let set = bits[bit / 8] & (0x01 << (bit % 8)) != 0;
                if !set {
                    continue;
                }
                let px = base_x + ox as isize;
                let py = base_y + oy as isize;
                if px < 0 || py < 0 || px >= self.width as isize || py >= self.height as isize {
                    continue; // clipped
                }
                let i = ((py as u32 * self.width + px as u32) * 4) as usize;
                // BGRA (the render byte layout) — OR-composite like fo-dicom's
                // OverlayGraphic, so the underlying pixel's other bits survive
                self.bytes[i] |= color.b;
                self.bytes[i + 1] |= color.g;
                self.bytes[i + 2] |= color.r;
                self.bytes[i + 3] |= 0xFF;
            }
        }
        Ok(())
    }
}

/// Writes one PNG chunk: length, type, data, CRC32(type + data).
fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = Crc32::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(&crc.finish().to_be_bytes());
}

/// zlib-compresses `input` (2-byte header + deflate + Adler-32), as PNG IDAT.
fn zlib_compress(input: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(input)
        .expect("in-memory zlib write never fails");
    encoder.finish().expect("in-memory zlib finish never fails")
}

/// Minimal CRC-32 (the polynomial PNG uses), to avoid a dependency.
struct Crc32 {
    value: u32,
}

/// The byte-at-a-time CRC-32 table, built once: eight shift/xor rounds per
/// byte became one table load (PNG checksums cover whole chunks).
static CRC_TABLE: std::sync::LazyLock<[u32; 256]> = std::sync::LazyLock::new(|| {
    let mut table = [0u32; 256];
    for (index, slot) in table.iter_mut().enumerate() {
        let mut value = index as u32;
        for _ in 0..8 {
            value = if value & 1 != 0 {
                0xEDB8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
        }
        *slot = value;
    }
    table
});

impl Crc32 {
    fn new() -> Self {
        Crc32 { value: 0xFFFF_FFFF }
    }

    fn update(&mut self, bytes: &[u8]) {
        let table = &*CRC_TABLE;
        let mut value = self.value;
        for &byte in bytes {
            value = table[((value ^ u32::from(byte)) & 0xFF) as usize] ^ (value >> 8);
        }
        self.value = value;
    }

    fn finish(self) -> u32 {
        self.value ^ 0xFFFF_FFFF
    }
}

/// Renders one frame of `dataset` to an 8-bit `RawImage` using the dataset's
/// window settings (REND-01 `render_image`, docs grayscale path).
///
/// Encapsulated frames are decoded through the registered codec first;
/// other inputs return an error rather than a wrong image. A non-monochrome
/// single-sample dataset is rendered through a MONOCHROME2 view, preserving the
/// historical "window any single-sample data" behaviour.
pub fn render_grayscale_frame(dataset: &Dataset, frame: u32) -> Result<RawImage, Error> {
    if dataset.transfer_syntax().is_encapsulated() {
        let (decoded, isolated) = decode_render_frame(dataset, frame)?;
        let frame = if isolated { 0 } else { frame };
        return render_grayscale_frame(&decoded, frame);
    }
    let pixel = PixelDataRef::from_dataset(dataset)?;
    if pixel.samples_per_pixel() != 1 {
        return Err(unsupported("only single-sample grayscale can be rendered"));
    }
    use crate::pixel::photometric::PhotometricInterpretation as Pi;
    let pi = Pi::from_dataset(dataset).unwrap_or_else(|| Pi::infer_from_dataset(dataset));
    if matches!(pi, Pi::Monochrome1 | Pi::Monochrome2) {
        return render_frame(dataset, frame);
    }
    // Legacy "window any single-sample data" fallback. This path is rare
    // (non-monochrome PI with one sample per pixel); one metadata clone is
    // accepted here instead of threading a PI override through the whole
    // frame/render-parameter stack.
    let mut owned = dataset.clone();
    owned.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
    render_frame(&owned, frame)
}

/// The pre-P3 grayscale renderer, kept as the byte-for-byte test reference.
#[cfg(test)]
fn render_grayscale_frame_legacy(dataset: &Dataset, frame: u32) -> Result<RawImage, Error> {
    if dataset.transfer_syntax().is_encapsulated() {
        let (decoded, isolated) = decode_render_frame(dataset, frame)?;
        let frame = if isolated { 0 } else { frame };
        return render_grayscale_frame_legacy(&decoded, frame);
    }
    let (options, window_source) = GrayscaleRenderOptions::from_dataset_frame_parts(
        dataset,
        frame,
        parse_voi_lut(dataset),
        parse_modality_lut(dataset),
    );
    render_grayscale_with_threshold(
        dataset,
        frame,
        options,
        window_source == WindowSource::Auto,
        PARALLEL_MIN_PIXELS,
        |_| {},
    )
    .map(|(image, _)| image)
}

/// Pixels below this count render on one thread; spawning bands for a small
/// frame costs more than the loop itself. A 512×512 frame (0.26 MP) is
/// just above the threshold and measurably faster on bands; smaller frames stay
/// serial.
#[cfg(test)]
const PARALLEL_MIN_PIXELS: usize = 1 << 17;

/// Resolves the automatic window from the same bytes used to render, then
/// applies any user overrides. The test passes 0 or `usize::MAX` to exercise
/// parallel and serial rendering with the same samples.
#[cfg(test)]
fn render_grayscale_with_threshold(
    dataset: &Dataset,
    frame: u32,
    mut options: GrayscaleRenderOptions,
    automatic_window: bool,
    parallel_min_pixels: usize,
    adjust_options: impl FnOnce(&mut GrayscaleRenderOptions),
) -> Result<(RawImage, GrayscaleRenderOptions), Error> {
    // Render reads through PixelDataRef, so the dataset is only borrowed (02).
    let pixel = PixelDataRef::from_dataset(dataset)?;
    if pixel.samples_per_pixel() != 1 {
        return Err(unsupported("only single-sample grayscale can be rendered"));
    }
    let bits = pixel.bits_allocated()?;
    if bits == 64 {
        return Err(unsupported(
            "64-bit grayscale samples are not supported (supported: 1, 8, 16, 32)",
        ));
    }
    if !matches!(bits, 1 | 8 | 16 | 32) {
        return Err(unsupported(&format!(
            "bits allocated {bits} is not rendered"
        )));
    }
    if pixel.transfer_syntax().is_encapsulated() {
        return Err(unsupported("compressed frames need the codec layer"));
    }
    let (width, height) = (pixel.width(), pixel.height());
    if width == 0 || height == 0 {
        return Err(unsupported("frame has zero width or height"));
    }

    let buffer = pixel.get_frame(frame)?;
    let raw_data = buffer.data()?;
    let raw: &[u8] = raw_data.as_ref();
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
    let count = width as usize * height as usize;
    let resolve_window = |options: &mut GrayscaleRenderOptions, range| {
        // Scale the pixel range with the options the render actually uses
        // (including a frame-specific functional-group rescale), matching
        // `from_min_max` and `from_min_max_reader`.
        (options.window_center, options.window_width) =
            options.window_from_sample_range(range, &depth)?;
        Ok::<_, Error>(())
    };

    if automatic_window && matches!(bits, 1 | 32) {
        let padding = padding_range(dataset);
        let mut range = None;
        visit_stored_samples(raw, depth, count, |value| {
            extend_non_padding_range(&mut range, value, padding);
        });
        resolve_window(&mut options, range)?;
    }

    // One-bit samples are stored values 0/1 and go through the same window or
    // VOI LUT stage as other monochrome data (with no window metadata the
    // automatic 0..1 window still produces black/white).
    if bits == 1 {
        adjust_options(&mut options);
        let samples = single_bit_samples(raw, count);
        let mut bytes = Vec::with_capacity(count * 4);
        for v in samples {
            let gray = options.map(f64::from(v));
            bytes.extend_from_slice(&[gray, gray, gray, 0xFF]);
        }
        return Ok((RawImage::new(width, height, bytes), options));
    }

    // 32-bit samples have a value domain far too large for an occurring-range
    // LUT, so they are mapped per pixel (no 2^32 table). The window/rescale
    // pipeline is unchanged.
    if bits == 32 {
        adjust_options(&mut options);
        return render_grayscale_32(raw, width, height, depth, &options)
            .map(|image| (image, options));
    }

    // Precalculate the window: the mapping is a pure function of the stored
    // value, so evaluate it once per distinct value instead of once per pixel.
    // The table spans only the range that actually occurs, so a 12-bit frame
    // builds 4096 entries, not 65536. Two streaming passes over the sample
    // bytes find min/max and emit output, instead of holding the whole frame in
    // a `Vec<u16>`. Both passes walk slices/chunks, so they carry one
    // bounds check per row/pixel pair rather than one `Option` per sample
    // (FEAT-22).
    let unit = if bits == 8 { 1 } else { 2 };
    // A frame shorter than its shape is a typed error, not a panic: the min/max
    // pass below and `emit_rows` both slice by `rows * columns * unit` (docs
    // /). `get_frame` catches a short native element, but a fragment
    // buffer under a native syntax reaches this pass directly.
    if raw.len() < count * unit {
        return Err(unsupported(
            "frame is shorter than rows×cols samples for its bit depth",
        ));
    }
    let (mut min, mut max) = (u16::MAX, 0u16);
    let (pixels, trailing) = raw.split_at(count * unit);
    let mut collect_lut_range = |value: u16| {
        min = min.min(value);
        max = max.max(value);
    };
    if automatic_window {
        let padding = padding_range(dataset);
        let mut range = None;
        let mut extend_window_range = |value| {
            extend_non_padding_range(&mut range, stored_value(value, depth), padding);
        };
        visit_normalized_samples(pixels, depth, |value| {
            collect_lut_range(value);
            extend_window_range(value);
        });
        // Under a native syntax a fragment buffer may contain extra samples.
        // The automatic window includes them, while the rendered image is cropped.
        visit_normalized_samples(trailing, depth, extend_window_range);
        resolve_window(&mut options, range)?;
    } else {
        visit_normalized_samples(pixels, depth, collect_lut_range);
    }
    adjust_options(&mut options);
    let lut: Vec<u8> = (min..=max)
        .map(|value| options.map(stored_value(value, depth)))
        .collect();
    let bytes = render_pixel_rows(raw, width, height, depth, &lut, min, parallel_min_pixels);
    Ok((RawImage::new(width, height, bytes), options))
}

/// A 32-bit stored value as f64, normalised to the stored bits exactly like
/// fo-dicom `GrayscalePixelDataU32/S32` (left-align on HighBit, then drop the
/// sub-bit padding) and sign-extended when Pixel Representation is 1.
fn sample32_value(value: u32, depth: BitDepth) -> f64 {
    if depth.stored == 0 || depth.stored > 32 || depth.high_bit >= 32 {
        return if depth.signed {
            (value as i32) as f64
        } else {
            value as f64
        };
    }
    let up = (32 - depth.high_bit - 1) as u32;
    let down = (32 - depth.stored) as u32;
    if depth.signed {
        (((value as i32) << up) >> down) as f64
    } else {
        ((value << up) >> down) as f64
    }
}

/// Renders a 32-bit single-sample grayscale frame. Values are mapped per pixel
/// through [`GrayscaleRenderOptions::map`] (no occurring-range LUT, whose domain
/// would be up to 2^32 entries).
#[cfg(test)]
fn render_grayscale_32(
    raw: &[u8],
    width: u32,
    height: u32,
    depth: BitDepth,
    options: &GrayscaleRenderOptions,
) -> Result<RawImage, Error> {
    let (w, h) = (width as usize, height as usize);
    let count = w * h;
    if raw.len() < count * 4 {
        return Err(unsupported("frame is shorter than rows×cols×4 bytes"));
    }
    let mut bytes = Vec::with_capacity(count * 4);
    for i in 0..count {
        let v = u32::from_ne_bytes([raw[i * 4], raw[i * 4 + 1], raw[i * 4 + 2], raw[i * 4 + 3]]);
        let gray = options.map(sample32_value(v, depth));
        bytes.extend_from_slice(&[gray, gray, gray, 0xFF]);
    }
    Ok(RawImage::new(width, height, bytes))
}

/// Emits the output rows of one band into `dst` (the band's own contiguous
/// slice, row 0 of `dst` = row `rows.start` of the image).
#[cfg(test)]
fn emit_rows(
    dst: &mut [u8],
    raw: &[u8],
    depth: BitDepth,
    lut: &[u8],
    min: u16,
    width: usize,
    rows: std::ops::Range<usize>,
) {
    let unit = if depth.allocated == 8 { 1 } else { 2 };
    let row_bytes = width * unit;
    let mut o = 0usize;
    for y in rows {
        let row = &raw[y * row_bytes..(y + 1) * row_bytes];
        if unit == 1 {
            for &b in row {
                let gray = lut[(depth.normalize(b as u16) - min) as usize];
                dst[o..o + 4].copy_from_slice(&[gray, gray, gray, 0xFF]);
                o += 4;
            }
        } else {
            for c in row.as_chunks::<2>().0 {
                let v = depth.normalize(u16::from_ne_bytes([c[0], c[1]]));
                let gray = lut[(v - min) as usize];
                dst[o..o + 4].copy_from_slice(&[gray, gray, gray, 0xFF]);
                o += 4;
            }
        }
    }
}

/// Renders the pixel rows into a BGRA buffer, splitting the image into per-core
/// row bands with `std::thread::scope` when it is large enough. Each band
/// writes a disjoint slice, so the result is byte-identical to the serial path.
#[cfg(test)]
fn render_pixel_rows(
    raw: &[u8],
    width: u32,
    height: u32,
    depth: BitDepth,
    lut: &[u8],
    min: u16,
    parallel_min_pixels: usize,
) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut bytes = vec![0u8; w * h * 4];
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(h.max(1));
    if threads <= 1 || w * h < parallel_min_pixels {
        emit_rows(&mut bytes, raw, depth, lut, min, w, 0..h);
        return bytes;
    }
    let rows_per_band = h.div_ceil(threads);
    std::thread::scope(|scope| {
        for (band, chunk) in bytes.chunks_mut(rows_per_band * w * 4).enumerate() {
            let y0 = band * rows_per_band;
            scope.spawn(move || {
                let rows = chunk.len() / (w * 4);
                emit_rows(chunk, raw, depth, lut, min, w, y0..y0 + rows);
            });
        }
    });
    bytes
}

fn unsupported(message: &str) -> Error {
    Error::Data(DataError::Other {
        message: message.to_string(),
    })
}

/// Converts one full-range YCbCr sample (Cb/Cr centred on 128) to 8-bit RGB
/// (PS3.3 C.7.6.3.1.2; fo-dicom `YbrFullToRgb`).
pub fn ybr_full_to_rgb(y: f64, cb: f64, cr: f64) -> (u8, u8, u8) {
    ycbcr_to_rgb(y, cb - 128.0, cr - 128.0)
}

/// Converts one studio-range (partial) YCbCr sample to 8-bit RGB, expanding the
/// Y 16–235 / C 16–240 ranges to full scale (fo-dicom `YbrPartial422ToRgb`).
///
/// ponytail: partial-range expansion assumes 8-bit samples; PS3.3 only defines
/// YBR_PARTIAL at 8 bits, and 16-bit partial would need its own scale.
pub fn ybr_partial_to_rgb(y: f64, cb: f64, cr: f64) -> (u8, u8, u8) {
    let y = ((y - 16.0) * (255.0 / 219.0)).clamp(0.0, 255.0);
    let cb = ((cb - 128.0) * (255.0 / 224.0)).clamp(-128.0, 127.0);
    let cr = ((cr - 128.0) * (255.0 / 224.0)).clamp(-128.0, 127.0);
    ycbcr_to_rgb(y, cb, cr)
}

/// The shared YCbCr→RGB matrix for already-centred chroma (ITU-R BT.601).
fn ycbcr_to_rgb(y: f64, cb: f64, cr: f64) -> (u8, u8, u8) {
    let cl = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    (
        cl(y + 1.402 * cr),
        cl(y - 0.344_136 * cb - 0.714_136 * cr),
        cl(y + 1.772 * cb),
    )
}

fn decode_render_frame(dataset: &Dataset, frame: u32) -> Result<(Dataset, bool), Error> {
    let transcoder = render_transcoder(dataset);
    match transcoder.decode_frame_dataset(dataset, frame)? {
        Some(decoded) => Ok((decoded, true)),
        None => Ok((transcoder.transcode_dataset(dataset)?, false)),
    }
}

fn render_transcoder(dataset: &Dataset) -> crate::pixel::transcoder::Transcoder {
    crate::pixel::transcoder::Transcoder::new(
        dataset.transfer_syntax(),
        crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        None,
        None,
    )
}

/// Renders one frame, choosing the pipeline by photometric interpretation
/// (REND-02, docs): MONOCHROME → grayscale window; RGB → colour assembly;
/// PALETTE COLOR → palette index lookup; YBR_FULL / YBR_FULL_422 /
/// YBR_PARTIAL_422 → YCbCr→RGB conversion; YBR_PARTIAL_420 → planar 4:2:0 with
/// 2×2 chroma groups. Other PIs error.
pub fn render_frame(dataset: &Dataset, frame: u32) -> Result<RawImage, Error> {
    if dataset.transfer_syntax().is_encapsulated() {
        let (decoded, isolated) = decode_render_frame(dataset, frame)?;
        let frame = if isolated { 0 } else { frame };
        return render_frame(&decoded, frame);
    }
    let decoded = DecodedFrame::decode(dataset, frame)?;
    let mut params = RenderParams::from_dataset_unresolved(dataset, frame)?;
    engine::resolve_auto_window(&mut params, dataset, frame, decoded.reader())?;
    render_to_image(decoded.reader(), decoded.info(), &params)
}

/// The pre-P3 dispatcher/colour renderers, kept as the test reference.
#[cfg(test)]
fn render_frame_legacy(dataset: &Dataset, frame: u32) -> Result<RawImage, Error> {
    if dataset.transfer_syntax().is_encapsulated() {
        let (decoded, isolated) = decode_render_frame(dataset, frame)?;
        let frame = if isolated { 0 } else { frame };
        return render_frame_legacy(&decoded, frame);
    }
    use crate::pixel::photometric::PhotometricInterpretation as Pi;
    // ACR-NEMA files may omit PI; infer from samples + palette (docs).
    let pi = Pi::from_dataset(dataset).unwrap_or_else(|| Pi::infer_from_dataset(dataset));
    match pi {
        Pi::Monochrome1 | Pi::Monochrome2 => render_grayscale_frame_legacy(dataset, frame),
        Pi::Rgb => render_rgb_frame(dataset, frame),
        Pi::PaletteColor => render_palette_frame(dataset, frame, None),
        Pi::YbrFull => render_ybr_frame(dataset, frame, false, YbrSampling::Full),
        Pi::YbrFull422 => render_ybr_frame(dataset, frame, false, YbrSampling::H2),
        Pi::YbrPartial422 => render_ybr_frame(dataset, frame, true, YbrSampling::H2),
        Pi::YbrPartial420 => render_ybr_frame(dataset, frame, true, YbrSampling::H2V2),
        _ => Err(unsupported(
            "this photometric interpretation is not rendered yet",
        )),
    }
}

/// Renders one frame and composites its overlays in `color` (docs step 4).
///
/// Only overlays whose frame range covers `frame` are drawn (frame 0 by
/// default; multi-frame overlays offset by FrameOrigin). Overlays failing to
/// load (e.g. bit position inside stored bits) are skipped, not fatal.
pub fn render_frame_with_overlays(
    dataset: &Dataset,
    frame: u32,
    color: crate::pixel::Color32,
) -> Result<RawImage, Error> {
    if dataset.transfer_syntax().is_encapsulated() {
        let (decoded, isolated) = decode_render_frame(dataset, frame)?;
        if isolated {
            // Standalone overlays retain the source's ImageFrameOrigin and
            // packed frame sequence when the pixel data is isolated.
            return render_overlays_on(&decoded, 0, dataset, frame, color);
        }
        return render_frame_with_overlays(&decoded, frame, color);
    }
    render_overlays_on(dataset, frame, dataset, frame, color)
}

/// Renders `render_frame` and composites the overlays of `overlay_dataset` for
/// `overlay_frame`.
fn render_overlays_on(
    render_dataset: &Dataset,
    render_frame: u32,
    overlay_dataset: &Dataset,
    overlay_frame: u32,
    color: crate::pixel::Color32,
) -> Result<RawImage, Error> {
    let decoded = DecodedFrame::decode(render_dataset, render_frame)?;
    let mut params = RenderParams::from_dataset_unresolved(render_dataset, render_frame)?;
    engine::resolve_auto_window(&mut params, render_dataset, render_frame, decoded.reader())?;
    params.overlays = engine::load_overlays(
        overlay_dataset,
        &OverlayData::from_dataset(overlay_dataset),
        overlay_frame,
    );
    params.overlay_color = color;
    render_to_image(decoded.reader(), decoded.info(), &params)
}

/// The pre-P3 overlay renderer, kept as the byte-for-byte test reference.
#[cfg(test)]
fn render_frame_with_overlays_legacy(
    dataset: &Dataset,
    frame: u32,
    color: crate::pixel::Color32,
) -> Result<RawImage, Error> {
    if dataset.transfer_syntax().is_encapsulated() {
        let (decoded, isolated) = decode_render_frame(dataset, frame)?;
        if isolated {
            let mut image = render_frame_legacy(&decoded, 0)?;
            composite_overlays(&mut image, dataset, frame, color);
            return Ok(image);
        }
        return render_frame_with_overlays_legacy(&decoded, frame, color);
    }
    let mut image = render_frame_legacy(dataset, frame)?;
    composite_overlays(&mut image, dataset, frame, color);
    Ok(image)
}

/// OR-composites every overlay covering `frame` onto `image` in `color`
/// (docs step 4). Only Graphics overlays are drawn; ROI overlays are
/// annotations, not display graphics (fo-dicom `DicomImage.cs:409-412`). A
/// malformed overlay is skipped, never fatal.
#[cfg(test)]
fn composite_overlays(
    image: &mut RawImage,
    dataset: &Dataset,
    frame: u32,
    color: crate::pixel::Color32,
) {
    composite_overlay_list(
        image,
        dataset,
        &OverlayData::from_dataset(dataset),
        frame,
        color,
    );
}

/// OR-composites each overlay covering `frame` onto `image` in `color`
/// (docs step 4). Only Graphics overlays are drawn; ROI overlays are
/// annotations, not display graphics (fo-dicom `DicomImage.cs:409-412`). A
/// malformed overlay is skipped, never fatal.
#[cfg(test)]
fn composite_overlay_list(
    image: &mut RawImage,
    dataset: &Dataset,
    overlays: &[OverlayData],
    frame: u32,
    color: crate::pixel::Color32,
) {
    for overlay in overlays {
        if !is_graphics_overlay(overlay) {
            continue;
        }
        if !overlay_covers_frame(overlay, frame) {
            continue;
        }
        if let Err(error) = image.composite_overlay_at_frame(overlay, dataset, frame, color) {
            // a malformed overlay must not break the render (docs), but it
            // must not vanish silently either: a blank image is not a diagnosis
            tracing::warn!(
                group = format_args!("{:#06X}", overlay.group),
                frame,
                %error,
                "overlay skipped"
            );
        }
    }
}

/// High-level rendering entry point (REND-01, docs): wraps a dataset and
/// holds per-render overrides — the current frame, an explicit window that
/// overrides the dataset's own setting, an output `scale`, and a
/// [`SpatialTransform`]. `render` applies all of them and composites overlays.
#[derive(Debug, Clone)]
pub struct DicomImage {
    dataset: Dataset,
    frame: u32,
    window_override: Option<(f64, f64)>,
    /// Explicit invert override; `None` follows the photometric interpretation.
    invert_override: Option<bool>,
    colormap: Option<ColorTable>,
    show_overlays: bool,
    overlay_color: crate::pixel::Color32,
    scale: f64,
    transform: SpatialTransform,
    /// Geometry cached at construction so the accessors never re-clone.
    width: u32,
    height: u32,
    number_of_frames: u32,
    /// True only for MONOCHROME1/MONOCHROME2; a single sample per pixel is
    /// not enough (PALETTE COLOR is colour data).
    grayscale: bool,
    /// LUT tables parsed once at construction and reused for every frame.
    voi_lut: Option<Arc<VoiLut>>,
    modality_lut: Option<Arc<ModalityLut>>,
    /// Palette lookup resolved at construction (only for PALETTE COLOR).
    palette_lut: Option<Arc<PaletteLut>>,
    /// Overlay planes resolved at construction, so a render does not re-probe
    /// the 128 overlay groups every frame.
    overlays: Vec<OverlayData>,
    /// Encapsulated pixel data decoded on first use and kept for the frame it
    /// belongs to. Pure cache: the decoded dataset is a function of the frame,
    /// so clones share it. An image that is only inspected (geometry, LUTs,
    /// metadata) never pays for a decode.
    decoded: Arc<std::sync::Mutex<FrameCache>>,
    /// Decoded-frame cache policy (design §13 F10).
    cache_policy: CachePolicy,
    /// Cache memory budget in bytes; `0` disables caching.
    cache_budget: usize,
}

/// How [`DicomImage`] caches decoded encapsulated frames (design §13 F10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CachePolicy {
    /// Decode every render; keep nothing.
    None,
    /// Keep the most recent decoded frame (or the whole-series decode).
    #[default]
    DecodedFrame,
    /// Keep every decoded frame until the memory budget is reached.
    AllFrames,
}

/// Default cache budget: 64 MiB.
const DEFAULT_CACHE_BUDGET: usize = 64 * 1024 * 1024;

#[derive(Debug, Default)]
struct FrameCache {
    /// The frame `dataset` was decoded for.
    frame: u32,
    /// The codec could not isolate one frame, so `dataset` holds the whole
    /// series and answers any index.
    whole: bool,
    dataset: Option<Arc<Dataset>>,
    /// Extra isolated frames kept by [`CachePolicy::AllFrames`].
    frames: std::collections::HashMap<u32, Arc<Dataset>>,
    /// Approximate bytes held by `frames`.
    bytes: usize,
}

impl FrameCache {
    fn clear(&mut self) {
        self.frame = 0;
        self.whole = false;
        self.dataset = None;
        self.frames.clear();
        self.bytes = 0;
    }
}

/// The dataset a frame is rendered from: the source itself, or a cached
/// decoded dataset for an encapsulated image.
enum FrameData<'a> {
    Borrowed(&'a Dataset),
    Shared(Arc<Dataset>),
}

impl FrameData<'_> {
    fn as_dataset(&self) -> &Dataset {
        match self {
            FrameData::Borrowed(dataset) => dataset,
            FrameData::Shared(dataset) => dataset,
        }
    }
}

/// Approximate decoded bytes held by one cache entry.
fn decoded_frame_bytes(dataset: &Dataset, isolated: bool) -> usize {
    PixelDataRef::from_dataset(dataset)
        .ok()
        .and_then(|pixel| {
            let frame = pixel.get_frame(0).ok()?;
            let frames = if isolated {
                1
            } else {
                usize::try_from(pixel.number_of_frames()).ok()?
            };
            Some(frame.size() as usize * frames.max(1))
        })
        .unwrap_or(0)
}

impl DicomImage {
    /// Wraps a dataset at frame 0 (docs).
    pub fn from_dataset(dataset: &Dataset) -> Result<Self, Error> {
        Self::from_dataset_frame(dataset, 0)
    }

    /// Wraps a dataset at a specific frame.
    ///
    /// Geometry, LUTs and overlays are resolved here. Encapsulated pixel data
    /// is decoded on the first render of a frame and cached, so construction
    /// reports the structural problems (geometry, a transfer syntax without a
    /// registered codec) while a decode error surfaces from `render_frame`.
    pub fn from_dataset_frame(dataset: &Dataset, frame: u32) -> Result<Self, Error> {
        // One clone: validate and read the geometry from it, then keep it as the
        // owned dataset (the previous code cloned twice).
        let owned = dataset.clone();
        if owned.transfer_syntax().is_encapsulated() {
            // Fail early on the structural problem only: the pixel decode is
            // what must not happen at construction (B1).
            crate::pixel::codec::codec_registry().get_codec(&owned.transfer_syntax())?;
        }
        let (width, height, number_of_frames, grayscale) = {
            let pixel = PixelDataRef::from_dataset(&owned)?;
            let photometric = pixel
                .photometric_interpretation()
                .unwrap_or_else(|| PhotometricInterpretation::infer_from_dataset(&owned));
            (
                pixel.width(),
                pixel.height(),
                pixel.number_of_frames(),
                matches!(
                    photometric,
                    PhotometricInterpretation::Monochrome1 | PhotometricInterpretation::Monochrome2
                ),
            )
        };
        // The palette LUT and overlay planes are resolved once per image, like
        // the geometry and VOI/modality LUTs. A palette that fails to
        // resolve is left uncached so the render surfaces its own typed error.
        let palette_lut = {
            let pixel = PixelDataRef::from_dataset(&owned)?;
            PaletteLut::build(&pixel).ok().map(Arc::new)
        };
        let overlays = OverlayData::from_dataset(&owned);
        Ok(DicomImage {
            voi_lut: parse_voi_lut(&owned),
            modality_lut: parse_modality_lut(&owned),
            palette_lut,
            overlays,
            decoded: Arc::new(std::sync::Mutex::new(FrameCache::default())),
            cache_policy: CachePolicy::default(),
            cache_budget: DEFAULT_CACHE_BUDGET,
            dataset: owned,
            frame,
            window_override: None,
            invert_override: None,
            colormap: None,
            show_overlays: true,
            overlay_color: DEFAULT_OVERLAY_COLOR,
            scale: 1.0,
            transform: SpatialTransform::new(),
            width,
            height,
            number_of_frames,
            grayscale,
        })
    }

    /// Opens a DICOM file and wraps its main dataset.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self, Error> {
        let file = crate::io::file::DicomFile::open(path)?;
        Self::from_dataset(&file.dataset)
    }

    /// Opens a DICOM file with explicit read options (lazy windows, the
    /// in-memory threshold and the temp spill directory) and wraps its main
    /// dataset.
    pub fn open_with_options(
        path: impl AsRef<std::path::Path>,
        options: &crate::io::file::ReadOptions,
    ) -> Result<Self, Error> {
        let file = crate::io::file::DicomFile::open_with_options(path, options)?;
        Self::from_dataset(&file.dataset)
    }

    /// Image width, resolved once at construction.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Image height, resolved once at construction.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Number of frames, resolved once at construction.
    pub fn number_of_frames(&self) -> u32 {
        self.number_of_frames
    }

    /// True for a monochrome image (MONOCHROME1/MONOCHROME2). PALETTE COLOR
    /// has one sample per pixel but is colour data and returns false.
    pub fn is_grayscale(&self) -> bool {
        self.grayscale
    }

    /// The frame the default `render` draws.
    pub fn current_frame(&self) -> u32 {
        self.frame
    }

    /// Selects the frame `render` draws.
    pub fn set_frame(&mut self, frame: u32) -> &mut Self {
        self.frame = frame;
        self
    }

    /// Overrides the dataset's own window for grayscale rendering (docs).
    pub fn set_window(&mut self, center: f64, width: f64) -> &mut Self {
        self.window_override = Some((center, width));
        self
    }

    /// Drops a window override, reverting to the dataset's own setting.
    pub fn clear_window(&mut self) -> &mut Self {
        self.window_override = None;
        self
    }

    /// Inverts the grayscale output (`fo-dicom DicomImage.Invert`,
    /// `DicomImage.cs:174-193`): MONOCHROME2 prints as MONOCHROME1 and vice
    /// versa. Overrides the photometric interpretation for this image.
    pub fn set_invert(&mut self, invert: bool) -> &mut Self {
        self.invert_override = Some(invert);
        self
    }

    /// Drops an invert override, reverting to the photometric interpretation.
    pub fn clear_invert(&mut self) -> &mut Self {
        self.invert_override = None;
        self
    }

    /// Render-time scaling factor (docs `scale`); 1.0 is unscaled.
    pub fn set_scale(&mut self, scale: f64) -> &mut Self {
        self.scale = scale;
        self
    }

    /// Sets the 256-entry output colormap applied to grayscale output
    /// (REND-02 OutputLUT / REND-06 `ColorTable`); `None` keeps the plain grey
    /// output. Has no effect on colour images.
    pub fn set_colormap(&mut self, colormap: Option<ColorTable>) -> &mut Self {
        self.colormap = colormap;
        self
    }

    /// Turns overlay compositing on/off (docs `show_overlays`; default on).
    pub fn set_show_overlays(&mut self, show: bool) -> &mut Self {
        self.show_overlays = show;
        self
    }

    /// Sets the overlay compositing colour (docs `overlay_color`; default
    /// magenta `0xFF_FF00FF`).
    pub fn set_overlay_color(&mut self, color: crate::pixel::Color32) -> &mut Self {
        self.overlay_color = color;
        self
    }

    /// Mutable access to the flip/rotate transform applied at the output stage.
    pub fn transform(&mut self) -> &mut SpatialTransform {
        &mut self.transform
    }

    /// The wrapped data set (the escape hatch for tags not in [`ImageInfo`]).
    pub fn dataset(&self) -> &Dataset {
        &self.dataset
    }

    /// The decoded-frame cache policy.
    pub fn cache_policy(&self) -> CachePolicy {
        self.cache_policy
    }

    /// Sets the decoded-frame cache policy; `CachePolicy::None` also drops what
    /// is cached now.
    pub fn set_cache_policy(&mut self, policy: CachePolicy) -> &mut Self {
        self.cache_policy = policy;
        if policy == CachePolicy::None {
            self.clear_cache();
        }
        self
    }

    /// Sets the decoded-frame cache budget in bytes; `0` disables caching and
    /// drops what is cached now.
    pub fn set_cache_budget(&mut self, bytes: usize) -> &mut Self {
        self.cache_budget = bytes;
        if bytes == 0 {
            self.clear_cache();
        }
        self
    }

    /// Drops every cached decoded frame.
    pub fn clear_cache(&self) {
        let mut cache = self
            .decoded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.clear();
    }

    /// Metadata for the current frame.
    ///
    /// This is a metadata snapshot: it never reads pixel data. When no window
    /// tag exists, `window` is `None` and `window_source` is
    /// [`WindowSource::Auto`]. [`Self::render_with_info`] reports the window
    /// that was actually applied.
    pub fn info(&self) -> Result<ImageInfo, Error> {
        ImageInfo::from_dataset(&self.dataset, self.frame)
    }

    /// Renders the current frame with the metadata that was actually applied
    /// (automatic window, overrides and resolved rescale included).
    pub fn render_with_info(&self) -> Result<RenderedImage, Error> {
        self.render_frame_with_info(self.frame)
    }

    /// Renders the current frame and applies `ICC Profile (0028,2000)` when it is
    /// an RGB matrix/TRC profile.
    ///
    /// A missing profile is a no-op; an unsupported (LUT/gray) or malformed
    /// profile is an error rather than silently showing wrong colours.
    ///
    /// For an explicit profile (one that is not the dataset's), decode it with
    /// [`IccTransform::from_profile`] and apply it with
    /// [`IccTransform::apply_to`] or [`IccSink`].
    ///
    /// # Examples
    ///
    /// A dataset without an embedded profile renders unchanged:
    ///
    /// ```
    /// use radicom::render::DicomImage;
    /// # use radicom::model::dataset::Dataset;
    /// # use radicom::model::vr::Vr;
    /// # use radicom::Tag;
    /// # fn sample() -> Dataset {
    /// #     let mut dataset = Dataset::new();
    /// #     dataset.insert_value(Tag::ROWS, 2u16);
    /// #     dataset.insert_value(Tag::COLUMNS, 2u16);
    /// #     dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
    /// #     dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
    /// #     dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
    /// #     dataset.insert_value(Tag::BITS_STORED, 8u16);
    /// #     dataset.insert_value(Tag::HIGH_BIT, 7u16);
    /// #     dataset.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
    /// #     dataset.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
    /// #     dataset.set_transfer_syntax(
    /// #         radicom::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
    /// #     );
    /// #     radicom::pixel::PixelData::create_new(&mut dataset)
    /// #         .unwrap()
    /// #         .add_frame([10u8, 40, 70, 100])
    /// #         .unwrap();
    /// #     dataset
    /// # }
    /// # fn demo() -> Result<(), radicom::Error> {
    /// let image = DicomImage::from_dataset(&sample())?;
    /// let rendered = image.render_with_icc()?;
    /// assert_eq!((rendered.width(), rendered.height()), (2, 2));
    /// # Ok(())
    /// # }
    /// # demo().unwrap();
    /// ```
    pub fn render_with_icc(&self) -> Result<RenderedImage, Error> {
        let mut rendered = self.render_with_info()?;
        if let Some(transform) = IccTransform::from_dataset(self.dataset())? {
            transform.apply_to(&mut rendered.image);
        }
        Ok(rendered)
    }

    fn render_frame_with_info(&self, frame: u32) -> Result<RenderedImage, Error> {
        let (image, options, mut info) = self.render_frame_details(frame)?;
        if let Some(options) = &options {
            info.apply_effective_options(options, self.window_override.is_some());
        }
        Ok(RenderedImage { info, image })
    }

    /// Iterates every frame, rendering one at a time.
    ///
    /// ```
    /// use radicom::render::DicomImage;
    /// # use radicom::model::dataset::Dataset;
    /// # use radicom::model::vr::Vr;
    /// # use radicom::Tag;
    /// # fn sample() -> Dataset {
    /// #     let mut dataset = Dataset::new();
    /// #     dataset.insert_value(Tag::ROWS, 2u16);
    /// #     dataset.insert_value(Tag::COLUMNS, 2u16);
    /// #     dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
    /// #     dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
    /// #     dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
    /// #     dataset.insert_value(Tag::BITS_STORED, 8u16);
    /// #     dataset.insert_value(Tag::HIGH_BIT, 7u16);
    /// #     dataset.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
    /// #     dataset.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
    /// #     dataset.set_transfer_syntax(
    /// #         radicom::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
    /// #     );
    /// #     radicom::pixel::PixelData::create_new(&mut dataset)
    /// #         .unwrap()
    /// #         .add_frame([10u8, 40, 70, 100])
    /// #         .unwrap();
    /// #     dataset
    /// # }
    /// # fn demo() -> Result<(), radicom::Error> {
    /// let image = DicomImage::from_dataset(&sample())?;
    /// for frame in image.frames() {
    ///     let rendered = frame?;
    ///     assert_eq!((rendered.width(), rendered.height()), (2, 2));
    /// }
    /// # Ok(())
    /// # }
    /// # demo().unwrap();
    /// ```
    pub fn frames(&self) -> FrameSequence<'_> {
        FrameSequence::new(self, 0..self.number_of_frames())
    }

    /// Renders `frames` in order into `sink`, holding at most one frame.
    ///
    /// Each frame is wrapped in [`ImageSink::frame_begin`]/[`ImageSink::frame_end`];
    /// single-frame sinks (PNG/BMP) receive each frame as a separate image and
    /// should not be used for sequences.
    ///
    /// # Examples
    ///
    /// A sink that delimits frames is what this entry point is for:
    ///
    /// ```
    /// use radicom::render::{DicomImage, ImageInfo, ImageLayout, ImageSink};
    /// # use radicom::model::dataset::Dataset;
    /// # use radicom::model::vr::Vr;
    /// # use radicom::Tag;
    /// #
    /// #[derive(Default)]
    /// struct Counter {
    ///     frames: usize,
    ///     rows: usize,
    /// }
    ///
    /// impl ImageSink for Counter {
    ///     fn begin(&mut self, _info: &ImageInfo, _layout: ImageLayout) -> Result<(), radicom::Error> {
    ///         Ok(())
    ///     }
    ///
    ///     fn row(&mut self, _y: u32, _row: &[u8]) -> Result<(), radicom::Error> {
    ///         self.rows += 1;
    ///         Ok(())
    ///     }
    ///
    ///     fn end(&mut self) -> Result<(), radicom::Error> {
    ///         Ok(())
    ///     }
    ///
    ///     fn frame_begin(&mut self, _info: &ImageInfo, _layout: ImageLayout) -> Result<(), radicom::Error> {
    ///         self.frames += 1;
    ///         Ok(())
    ///     }
    /// }
    ///
    /// # fn sample() -> Dataset {
    /// #     let mut dataset = Dataset::new();
    /// #     dataset.insert_value(Tag::ROWS, 2u16);
    /// #     dataset.insert_value(Tag::COLUMNS, 2u16);
    /// #     dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
    /// #     dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
    /// #     dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
    /// #     dataset.insert_value(Tag::BITS_STORED, 8u16);
    /// #     dataset.insert_value(Tag::HIGH_BIT, 7u16);
    /// #     dataset.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
    /// #     dataset.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
    /// #     dataset.set_transfer_syntax(
    /// #         radicom::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
    /// #     );
    /// #     radicom::pixel::PixelData::create_new(&mut dataset)
    /// #         .unwrap()
    /// #         .add_frame([10u8, 40, 70, 100])
    /// #         .unwrap();
    /// #     dataset
    /// # }
    /// # fn demo() -> Result<(), radicom::Error> {
    /// let image = DicomImage::from_dataset(&sample())?;
    /// let mut counter = Counter::default();
    /// image.render_sequence_into([0], &mut counter)?;
    /// assert_eq!(counter.frames, 1);
    /// assert_eq!(counter.rows, 2);
    /// # Ok(())
    /// # }
    /// # demo().unwrap();
    /// ```
    pub fn render_sequence_into(
        &self,
        frames: impl IntoIterator<Item = u32>,
        sink: &mut dyn ImageSink,
    ) -> Result<(), Error> {
        for frame in frames {
            let (data, decode_frame, overlay_frame) = self.frame_source(frame)?;
            let dataset = data.as_dataset();
            let decoded = DecodedFrame::decode(dataset, decode_frame)?
                .with_source_position(overlay_frame, self.number_of_frames());
            let (params, _) =
                self.render_params(dataset, decoded.reader(), decode_frame, overlay_frame)?;
            let (effective, layout) =
                engine::output_layout(decoded.info(), &params, sink.preferred_format())?;
            // Reject a format the pixels cannot fill before the sink is started,
            // so a sequence sink never sees a `frame_begin` without a frame.
            engine::check_output_format(layout.format, layout.color)?;
            sink.frame_begin(&effective, layout)?;
            render_frame_into(decoded.reader(), decoded.info(), &params, sink)?;
            sink.frame_end()?;
        }
        Ok(())
    }

    /// Renders the current frame into a whole-frame [`RawImage`].
    ///
    /// This is the display API contract: the result is `width * height * 4`
    /// bytes, so use [`Self::render_into`], [`Self::render_region_into`] or
    /// [`Self::save`] when a large frame must not be materialized.
    pub fn render(&self) -> Result<RawImage, Error> {
        self.render_frame(self.frame)
    }

    /// Renders `frame` applying the window override, overlays, transform and
    /// scale in order.
    ///
    /// An encapsulated image is decoded here, per frame, and the most recent
    /// decode is cached; a codec without frame isolation decodes the whole
    /// series once and serves every frame from it.
    pub fn render_frame(&self, frame: u32) -> Result<RawImage, Error> {
        Ok(self.render_frame_details(frame)?.0)
    }

    /// Renders `frame` and also returns the resolved grayscale options, so
    /// [`Self::render_with_info`] can report the display settings that were
    /// actually applied.
    fn render_frame_details(
        &self,
        frame: u32,
    ) -> Result<(RawImage, Option<GrayscaleRenderOptions>, ImageInfo), Error> {
        let (data, decoded_frame, overlay_frame) = self.frame_source(frame)?;
        let dataset = data.as_dataset();
        let decoded = DecodedFrame::decode(dataset, decoded_frame)?
            .with_source_position(overlay_frame, self.number_of_frames());
        let (params, options) =
            self.render_params(dataset, decoded.reader(), decoded_frame, overlay_frame)?;
        let image = render_to_image(decoded.reader(), decoded.info(), &params)?;
        Ok((image, options, decoded.info().clone()))
    }

    /// The dataset and frame index a render or decode starts from, plus the
    /// source frame index overlays are selected by.
    ///
    /// Native images borrow the source dataset. Encapsulated images decode one
    /// frame through the cache; the lock covers the decode only.
    fn frame_source(&self, frame: u32) -> Result<(FrameData<'_>, u32, u32), Error> {
        if !self.dataset.transfer_syntax().is_encapsulated() {
            return Ok((FrameData::Borrowed(&self.dataset), frame, frame));
        }
        let caching = self.cache_policy != CachePolicy::None && self.cache_budget > 0;
        if !caching {
            let (decoded, isolated) = decode_render_frame(&self.dataset, frame)?;
            let decoded_frame = if isolated { 0 } else { frame };
            return Ok((FrameData::Shared(Arc::new(decoded)), decoded_frame, frame));
        }
        let (dataset, decoded_frame) = {
            let mut cache = self
                .decoded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if cache.whole {
                let dataset =
                    Arc::clone(cache.dataset.as_ref().expect("whole cache has a dataset"));
                return Ok((FrameData::Shared(dataset), frame, frame));
            }
            if self.cache_policy == CachePolicy::AllFrames {
                if let Some(dataset) = cache.frames.get(&frame) {
                    return Ok((FrameData::Shared(Arc::clone(dataset)), 0, frame));
                }
            }
            if cache.frame == frame {
                if let Some(dataset) = &cache.dataset {
                    return Ok((FrameData::Shared(Arc::clone(dataset)), 0, frame));
                }
            }
            let (decoded, isolated) = decode_render_frame(&self.dataset, frame)?;
            let decoded_frame = if isolated { 0 } else { frame };
            let bytes = decoded_frame_bytes(&decoded, isolated);
            let decoded = Arc::new(decoded);
            // A codec without frame isolation decodes the whole series at once;
            // that buffer is cached only while it fits the budget, because it
            // cannot be split or evicted per frame.
            if !isolated && bytes <= self.cache_budget {
                cache.whole = true;
                cache.dataset = Some(Arc::clone(&decoded));
                cache.frames.clear();
                cache.bytes = bytes;
            } else if self.cache_policy == CachePolicy::AllFrames {
                if cache.bytes + bytes <= self.cache_budget {
                    cache.frames.insert(frame, Arc::clone(&decoded));
                    cache.bytes += bytes;
                }
            } else if bytes <= self.cache_budget {
                cache.frame = frame;
                cache.dataset = Some(Arc::clone(&decoded));
                cache.bytes = bytes;
            }
            (decoded, decoded_frame)
        };
        Ok((FrameData::Shared(dataset), decoded_frame, frame))
    }

    /// Renders the current frame as rows into `sink`.
    ///
    /// A transform, a scale and an output region are banded: each band reads only
    /// the source rows it needs (design §6.2). The sink receives metadata whose
    /// window/rescale/invert fields are the ones actually applied.
    ///
    /// # Examples
    ///
    /// Peak memory is one band, so the encoded bytes can go straight into a
    /// `Vec`:
    ///
    /// ```
    /// use radicom::render::{DicomImage, PngSink};
    /// # use radicom::model::dataset::Dataset;
    /// # use radicom::model::vr::Vr;
    /// # use radicom::Tag;
    /// # fn sample() -> Dataset {
    /// #     let mut dataset = Dataset::new();
    /// #     dataset.insert_value(Tag::ROWS, 2u16);
    /// #     dataset.insert_value(Tag::COLUMNS, 2u16);
    /// #     dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
    /// #     dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
    /// #     dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
    /// #     dataset.insert_value(Tag::BITS_STORED, 8u16);
    /// #     dataset.insert_value(Tag::HIGH_BIT, 7u16);
    /// #     dataset.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
    /// #     dataset.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
    /// #     dataset.set_transfer_syntax(
    /// #         radicom::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
    /// #     );
    /// #     radicom::pixel::PixelData::create_new(&mut dataset)
    /// #         .unwrap()
    /// #         .add_frame([10u8, 40, 70, 100])
    /// #         .unwrap();
    /// #     dataset
    /// # }
    /// # fn demo() -> Result<(), radicom::Error> {
    /// let image = DicomImage::from_dataset(&sample())?;
    /// let mut png = Vec::new();
    /// image.render_into(&mut PngSink::new(&mut png))?;
    /// assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    /// # Ok(())
    /// # }
    /// # demo().unwrap();
    /// ```
    pub fn render_into(&self, sink: &mut dyn ImageSink) -> Result<(), Error> {
        self.render_into_inner(sink, None)
    }

    /// [`Self::render_into`] with cancellation and progress control.
    ///
    /// # Examples
    ///
    /// The control is `Clone`: hand the clone to another thread and call
    /// [`RenderControl::cancel`] to stop before the next band.
    ///
    /// ```
    /// use radicom::render::{DicomImage, RawImage, RawImageSink, RenderControl};
    /// # use radicom::model::dataset::Dataset;
    /// # use radicom::model::vr::Vr;
    /// # use radicom::Tag;
    /// # fn sample() -> Dataset {
    /// #     let mut dataset = Dataset::new();
    /// #     dataset.insert_value(Tag::ROWS, 2u16);
    /// #     dataset.insert_value(Tag::COLUMNS, 2u16);
    /// #     dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
    /// #     dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
    /// #     dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
    /// #     dataset.insert_value(Tag::BITS_STORED, 8u16);
    /// #     dataset.insert_value(Tag::HIGH_BIT, 7u16);
    /// #     dataset.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
    /// #     dataset.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
    /// #     dataset.set_transfer_syntax(
    /// #         radicom::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
    /// #     );
    /// #     radicom::pixel::PixelData::create_new(&mut dataset)
    /// #         .unwrap()
    /// #         .add_frame([10u8, 40, 70, 100])
    /// #         .unwrap();
    /// #     dataset
    /// # }
    /// # fn demo() -> Result<(), radicom::Error> {
    /// let image = DicomImage::from_dataset(&sample())?;
    /// let mut control = RenderControl::new();
    /// control.on_progress(|progress| {
    ///     let _ = (progress.frame, progress.rows_done, progress.rows_total);
    /// });
    /// let handle = control.clone();
    /// handle.cancel();
    ///
    /// let mut pixels = RawImage::new(2, 2, vec![0; 16]);
    /// let error = image
    ///     .render_into_with_control(&mut RawImageSink::new(&mut pixels), &control)
    ///     .unwrap_err();
    /// assert!(error.to_string().contains("cancelled"));
    /// # Ok(())
    /// # }
    /// # demo().unwrap();
    /// ```
    pub fn render_into_with_control(
        &self,
        sink: &mut dyn ImageSink,
        control: &RenderControl,
    ) -> Result<(), Error> {
        self.render_into_inner(sink, Some(control))
    }

    fn render_into_inner(
        &self,
        sink: &mut dyn ImageSink,
        control: Option<&RenderControl>,
    ) -> Result<(), Error> {
        let frame = self.frame;
        let (data, decode_frame, overlay_frame) = self.frame_source(frame)?;
        let dataset = data.as_dataset();
        let decoded = DecodedFrame::decode(dataset, decode_frame)?
            .with_source_position(overlay_frame, self.number_of_frames());
        let (params, _) =
            self.render_params(dataset, decoded.reader(), decode_frame, overlay_frame)?;
        match control {
            Some(control) => render_frame_into_with_control(
                decoded.reader(),
                decoded.info(),
                &params,
                sink,
                control,
            ),
            None => render_frame_into(decoded.reader(), decoded.info(), &params, sink),
        }
    }

    /// Streams the `rect` part of the final output into `sink`.
    ///
    /// `rect` is in output coordinates (after transform and scale);
    /// `ImageLayout.origin` carries its position, and `row(y)` is region-local.
    /// Without a transform, scale or overlay the rectangle is read directly;
    /// otherwise each band reads the source rectangle it maps to (design §6.4),
    /// so a tile never costs a whole frame. A 4:2:2 or 4:2:0 frame cannot be
    /// read at an odd `x` (or, for 4:2:0, an odd `y`), so such a region is
    /// widened to the even boundary by the band loop.
    ///
    /// The [module example](crate::render) renders one tile.
    pub fn render_region_into(
        &self,
        rect: PixelRect,
        sink: &mut dyn ImageSink,
    ) -> Result<(), Error> {
        let frame = self.frame;
        let (data, decode_frame, overlay_frame) = self.frame_source(frame)?;
        let dataset = data.as_dataset();
        let decoded = DecodedFrame::decode(dataset, decode_frame)?
            .with_source_position(overlay_frame, self.number_of_frames());
        let (params, _) =
            self.render_params(dataset, decoded.reader(), decode_frame, overlay_frame)?;
        render_region_into(decoded.reader(), decoded.info(), &params, rect, sink)
    }

    /// Renders the current frame into a 16-bit or float buffer.
    ///
    /// `format` is `Gray16`, `Rgba16` or `F32`. Monochrome `Gray16` uses the
    /// window at full 16-bit precision; `Rgba16`/`F32` are emitted from the
    /// source samples where possible and from the 8-bit display band otherwise.
    /// `Gray16` needs monochrome pixels, so a colour render (RGB, YBR, palette,
    /// a colormap or an overlay) returns an error instead of one channel.
    pub fn render16(&self, format: RowFormat) -> Result<RenderedImage16, Error> {
        if !matches!(
            format,
            RowFormat::Gray16 | RowFormat::Rgba16 | RowFormat::F32
        ) {
            return Err(unsupported("render16 needs Gray16, Rgba16 or F32 output"));
        }
        let mut sink = ImageBufferSink {
            format,
            info: None,
            width: 0,
            height: 0,
            bytes: Vec::new(),
        };
        self.render_into(&mut sink)?;
        Ok(RenderedImage16 {
            info: sink.info.expect("render_into begins the sink"),
            width: sink.width,
            height: sink.height,
            format,
            bytes: sink.bytes,
        })
    }

    /// Streams the current frame to `path`: `.bmp` writes BMP (top-down),
    /// anything else writes PNG. The header colour choice comes from the render
    /// itself (see [`ImageLayout::color`]).
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), Error> {
        let path = path.as_ref();
        let writer = std::io::BufWriter::new(std::fs::File::create(path)?);
        if is_bmp_path(path) {
            let mut sink = BmpSink::new(writer);
            self.render_into(&mut sink)
        } else {
            let mut sink = PngSink::new(writer);
            self.render_into(&mut sink)
        }
    }

    /// Decodes one frame into a band-addressable reader.
    ///
    /// Encapsulated frames share the render cache, so a decode is not repeated.
    pub fn decode_frame(&self, frame: u32) -> Result<DecodedFrame, Error> {
        let (data, decode_frame, overlay_frame) = self.frame_source(frame)?;
        Ok(DecodedFrame::decode(data.as_dataset(), decode_frame)?
            .with_source_position(overlay_frame, self.number_of_frames()))
    }

    /// Resolves the band-engine parameters for `frame`.
    fn render_params(
        &self,
        dataset: &Dataset,
        reader: &FrameReader,
        frame: u32,
        overlay_frame: u32,
    ) -> Result<(RenderParams, Option<GrayscaleRenderOptions>), Error> {
        use crate::pixel::photometric::PhotometricInterpretation as Pi;
        let pi = Pi::from_dataset(dataset).unwrap_or_else(|| Pi::infer_from_dataset(dataset));
        let grayscale = matches!(pi, Pi::Monochrome1 | Pi::Monochrome2);
        let (mut resolved, window_source) = GrayscaleRenderOptions::from_dataset_frame_parts(
            dataset,
            frame,
            self.voi_lut.clone(),
            self.modality_lut.clone(),
        );
        if grayscale {
            if let Some((center, width)) = self.window_override {
                resolved.window_center = center;
                resolved.window_width = width;
                resolved.use_voi_lut = false;
                resolved.voi_lut = None;
                resolved.voi_lut_function = VoiFunction::Linear;
            }
            if let Some(user) = self.invert_override {
                resolved.invert ^= user;
            }
        }
        let mut params = RenderParams {
            grayscale: resolved,
            palette: self.palette_lut.clone(),
            colormap: self.colormap.clone(),
            overlays: Vec::new(),
            overlay_color: self.overlay_color,
            transform: self.transform.clone(),
            scale: self.scale,
            band_bytes: RenderParams::default().band_bytes,
            window_source: if grayscale && self.window_override.is_some() {
                WindowSource::Explicit
            } else {
                window_source
            },
        };
        if self.show_overlays {
            params.overlays = engine::load_overlays(&self.dataset, &self.overlays, overlay_frame);
        }
        engine::resolve_auto_window(&mut params, dataset, frame, reader)?;
        let options = grayscale.then(|| params.grayscale.clone());
        Ok((params, options))
    }
}

/// A rendered frame at 16-bit or float precision (design §13 F1).
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct RenderedImage16 {
    /// Metadata for the source frame.
    pub info: ImageInfo,
    /// Output width in pixels.
    pub width: u32,
    /// Output height in pixels.
    pub height: u32,
    /// Row format (`Gray16`, `Rgba16` or `F32`).
    pub format: RowFormat,
    /// Interleaved rows in `format`, top to bottom.
    pub bytes: Vec<u8>,
}

impl RenderedImage16 {
    /// Encodes the image as a 16-bit PNG (Gray16 or Rgba16).
    pub fn to_png(&self) -> Result<Vec<u8>, Error> {
        if !matches!(self.format, RowFormat::Gray16 | RowFormat::Rgba16) {
            return Err(unsupported("PNG needs Gray16 or Rgba16 output"));
        }
        let color = self.format == RowFormat::Rgba16;
        let mut bytes = Vec::new();
        {
            let mut sink = PngSink::with_format(&mut bytes, self.format);
            sink.begin(
                &self.info,
                ImageLayout {
                    width: self.width,
                    height: self.height,
                    origin: (0, 0),
                    format: self.format,
                    color,
                },
            )?;
            let row_bytes = self.width as usize * self.format.bytes_per_pixel();
            for y in 0..self.height {
                let start = y as usize * row_bytes;
                sink.row(y, &self.bytes[start..start + row_bytes])?;
            }
            sink.end()?;
        }
        Ok(bytes)
    }

    /// Saves the image as a 16-bit PNG.
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), Error> {
        std::fs::write(path, self.to_png()?)?;
        Ok(())
    }
}

/// Collects engine rows into a [`RenderedImage16`] buffer.
struct ImageBufferSink {
    format: RowFormat,
    info: Option<ImageInfo>,
    width: u32,
    height: u32,
    bytes: Vec<u8>,
}

impl ImageSink for ImageBufferSink {
    fn preferred_format(&self) -> RowFormat {
        self.format
    }

    fn begin(&mut self, info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
        if layout.format != self.format {
            return Err(unsupported("the sink format differs from the layout"));
        }
        self.info = Some(info.clone());
        self.width = layout.width;
        self.height = layout.height;
        self.bytes.clear();
        Ok(())
    }

    fn row(&mut self, _y: u32, row: &[u8]) -> Result<(), Error> {
        let expected = self.width as usize * self.format.bytes_per_pixel();
        if row.len() != expected {
            return Err(unsupported("the row length differs from the layout width"));
        }
        self.bytes.extend_from_slice(row);
        Ok(())
    }

    fn end(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// Iterator over a [`DicomImage`]'s frames (design §13 F5).
pub struct FrameSequence<'a> {
    image: &'a DicomImage,
    next: u32,
    end: u32,
}

impl<'a> FrameSequence<'a> {
    /// Iterates `frames`, clipped to the image's frame count.
    pub fn new(image: &'a DicomImage, frames: std::ops::Range<u32>) -> Self {
        let end = frames.end.min(image.number_of_frames());
        FrameSequence {
            image,
            next: frames.start.min(end),
            end,
        }
    }
}

impl Iterator for FrameSequence<'_> {
    type Item = Result<RenderedImage, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.end {
            return None;
        }
        let frame = self.next;
        self.next += 1;
        Some(self.image.render_frame_with_info(frame))
    }
}

/// A rendered frame plus the metadata that was applied (P1 pull API).
///
/// `info` describes the **source** frame, so `info.width`/`height` are source
/// dimensions while `image.width()`/`height()` include transform and scale.
/// A grayscale image whose window was derived from its pixels
/// (`WindowSource::Auto`) reports the resolved window here.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct RenderedImage {
    /// Source metadata plus the display settings actually applied.
    pub info: ImageInfo,
    /// Output pixels; dimensions include transform and scale.
    pub image: RawImage,
}

impl std::ops::Deref for RenderedImage {
    type Target = RawImage;

    fn deref(&self) -> &RawImage {
        &self.image
    }
}

impl std::ops::DerefMut for RenderedImage {
    fn deref_mut(&mut self) -> &mut RawImage {
        &mut self.image
    }
}

impl RenderedImage {
    /// Splits into metadata and pixels.
    pub fn into_parts(self) -> (ImageInfo, RawImage) {
        (self.info, self.image)
    }

    /// Writes the image to `path` through the streaming sinks: `.bmp` writes
    /// BMP (top-down), anything else writes PNG.
    ///
    /// Colour output is detected from the pixels, so a grayscale image with a
    /// colormap or an overlay keeps an RGB PNG while a plain grayscale render
    /// stays single-channel.
    ///
    /// A [`RenderedImage`] carries pixels, not an [`ImageLayout`], so this scan
    /// stands in for the layout colour a streaming render (`DicomImage::save`)
    /// already knows.
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), Error> {
        let path = path.as_ref();
        let writer = std::io::BufWriter::new(std::fs::File::create(path)?);
        let color = image_has_colour(&self.image);
        let layout = ImageLayout {
            width: self.image.width(),
            height: self.image.height(),
            origin: (0, 0),
            format: RowFormat::Bgra8,
            color,
        };
        if is_bmp_path(path) {
            let mut sink = BmpSink::new(writer);
            self.write_to(&mut sink, layout)
        } else {
            let mut sink = PngSink::new(writer);
            self.write_to(&mut sink, layout)
        }
    }

    fn write_to(&self, sink: &mut dyn ImageSink, layout: ImageLayout) -> Result<(), Error> {
        sink.begin(&self.info, layout)?;
        let row_bytes = self.image.width() as usize * 4;
        for y in 0..self.image.height() {
            let start = y as usize * row_bytes;
            sink.row(y, &self.image.as_bytes()[start..start + row_bytes])?;
        }
        sink.end()
    }
}

/// True when any pixel is not grey.
fn image_has_colour(image: &RawImage) -> bool {
    image
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[0] != pixel[1] || pixel[1] != pixel[2])
}

/// `.bmp` extension (case-insensitive) selects the BMP sink.
fn is_bmp_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("bmp"))
}

/// True when the overlay's `(60xx,0040)` OverlayType is Graphics (`G...`), the
/// only type composited on the image (fo-dicom filters `Type == Graphics`).
fn is_graphics_overlay(overlay: &OverlayData) -> bool {
    overlay
        .overlay_type()
        .trim()
        .to_ascii_uppercase()
        .starts_with('G')
}

/// True when `overlay` applies to `frame` (docs frame-range filtering).
fn overlay_covers_frame(overlay: &OverlayData, frame: u32) -> bool {
    let frame_origin = overlay.frame_origin();
    let first = frame_origin.max(1) as u32 - 1;
    let count = overlay.number_of_frames().max(1);
    // `first + count` can overflow for peer-controlled (60xx,0015) values; the
    // shift keeps the comparison exact.
    frame >= first && frame - first < count
}

/// Borrows one native 8/16-bit frame buffer plus its dimensions and depth.
///
/// The buffer is returned (not a sample vector) so the colour paths can read
/// samples straight out of it instead of materialising a `Vec<u16>` per frame
/// (FEAT-22).
#[cfg(test)]
fn frame_buffer(
    pixel: &PixelDataRef<'_>,
    frame: u32,
) -> Result<(crate::model::buffer::SharedBuffer, u32, u32, u16), Error> {
    let (width, height) = (pixel.width(), pixel.height());
    let bits = pixel.bits_allocated()?;
    if !matches!(bits, 8 | 16) {
        return Err(unsupported(&format!(
            "bits allocated {bits} is not rendered"
        )));
    }
    if pixel.transfer_syntax().is_encapsulated() {
        return Err(unsupported("compressed frames need the codec layer"));
    }
    Ok((pixel.get_frame(frame)?, width, height, bits))
}

/// RgbColorPipeline (docs): 3 samples per pixel → BGRA directly.
#[cfg(test)]
fn render_rgb_frame(dataset: &Dataset, frame: u32) -> Result<RawImage, Error> {
    let pixel = PixelDataRef::from_dataset(dataset)?;
    if pixel.samples_per_pixel() != 3 {
        return Err(unsupported("RGB expects 3 samples per pixel"));
    }
    let planar = pixel.planar_configuration() == 1;
    let (buffer, width, height, bits) = frame_buffer(&pixel, frame)?;
    let raw_data = buffer.data()?;
    let raw: &[u8] = raw_data.as_ref();
    let unit = if bits == 8 { 1usize } else { 2usize };
    let count = (width as usize) * (height as usize);
    if raw.len() < count * 3 * unit {
        return Err(unsupported("frame is shorter than rows×cols×3 samples"));
    }
    let sample = |index: usize| -> u16 {
        if unit == 1 {
            raw[index] as u16
        } else {
            u16::from_ne_bytes([raw[index * 2], raw[index * 2 + 1]])
        }
    };
    // Normalise stored samples to the low BitsStored bits, then scale to 8-bit
    // (grayscale does the same; RGB must too for non-standard depth metadata such
    // as low-aligned 12-bit-in-16 colour, which a bare `>>8` would darken).
    let stored = match pixel.bits_stored() {
        0 => bits,
        s => s.min(bits),
    };
    let depth = BitDepth::new(bits, stored, pixel.high_bit(), false);
    let down = stored.saturating_sub(8);
    let up = 8u16.saturating_sub(stored);
    let to8 = |v: u16| -> u8 {
        let n = depth.normalize(v);
        if stored >= 8 {
            (n >> down) as u8
        } else {
            (n << up) as u8
        }
    };
    let at = |index: usize, channel: usize| -> u16 {
        // planar configuration 1 stores channel planes sequentially
        if planar {
            sample(channel * count + index)
        } else {
            sample(index * 3 + channel)
        }
    };
    let mut bytes = Vec::with_capacity(count * 4);
    for i in 0..count {
        let r = to8(at(i, 0));
        let g = to8(at(i, 1));
        let b = to8(at(i, 2));
        bytes.extend_from_slice(&[b, g, r, 0xFF]);
    }
    Ok(RawImage::new(width, height, bytes))
}

/// A palette lookup resolved once, at [`DicomImage`] construction.
///
/// Rebuilding it per frame re-parsed the three descriptors and the channel data
/// and re-allocated the entry table on every render. The flat table is
/// indexed by the normalised stored value, so a pixel costs one normalize and
/// one indexed read.
pub struct PaletteLut {
    /// `1 << stored` BGRA entries (or `1 << BitsAllocated` when the depth
    /// metadata is malformed), indexed by the normalised value.
    table: Vec<[u8; 4]>,
    depth: BitDepth,
}

impl std::fmt::Debug for PaletteLut {
    /// Keep `DicomImage`'s `Debug` from dumping a 65536-entry table.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaletteLut")
            .field("entries", &self.table.len())
            .field("depth", &self.depth)
            .finish()
    }
}

impl PaletteLut {
    /// Resolves the palette LUT of a PALETTE COLOR dataset.
    pub fn from_dataset(dataset: &Dataset) -> Result<Self, Error> {
        let pixel = PixelDataRef::from_dataset(dataset)?;
        Self::build(&pixel)
    }

    fn build(pixel: &PixelDataRef<'_>) -> Result<Self, Error> {
        let palette = pixel.palette_color_lut_checked()?;
        let first_mapped = pixel.palette_first_mapped().unwrap_or(0);
        let bits = pixel.bits_allocated()?;
        if !matches!(bits, 8 | 16) {
            return Err(unsupported(&format!(
                "bits allocated {bits} is not rendered"
            )));
        }
        let stored = match pixel.bits_stored() {
            0 => bits,
            s => s.min(bits),
        };
        let depth = BitDepth::new(bits, stored, pixel.high_bit(), false);
        // `normalize` passes a raw value through when the depth metadata is
        // malformed, so the table only shrinks to `1 << stored` when the
        // normalised value is guaranteed to fit (docs).
        let reachable = depth.normalize(u16::MAX) as usize;
        let entries = (reachable + 1).max(1).min(1usize << bits);
        // PS3.3 C.7.6.3.1.5: input value v maps to entry (v - first_mapped), and
        // values outside the table clamp to the first/last entry.
        let black = crate::pixel::Color32::new(0, 0, 0);
        let table = (0..entries)
            .map(|value| {
                let entry = value as i32 - first_mapped;
                let color = if entry < 0 {
                    palette.first().copied().unwrap_or(black)
                } else {
                    palette
                        .get(entry as usize)
                        .copied()
                        .or_else(|| palette.last().copied())
                        .unwrap_or(black)
                };
                [color.b, color.g, color.r, 0xFF]
            })
            .collect();
        #[cfg(test)]
        PALETTE_LUT_BUILDS.with(|builds| builds.set(builds.get() + 1));
        Ok(PaletteLut { table, depth })
    }
}

#[cfg(test)]
thread_local! {
    /// Palette LUTs built on this test thread, proving `DicomImage` builds one
    /// per image instead of one per frame.
    static PALETTE_LUT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn palette_lut_builds() -> usize {
    PALETTE_LUT_BUILDS.with(std::cell::Cell::get)
}

/// PaletteColorPipeline (docs): palette index → `BitsAllocated`-wide BGRA LUT.
///
/// `lut` is the table cached by [`DicomImage`]; the free [`render_frame`] entry
/// point passes `None` and builds one for that call.
#[cfg(test)]
fn render_palette_frame(
    dataset: &Dataset,
    frame: u32,
    lut: Option<&PaletteLut>,
) -> Result<RawImage, Error> {
    let pixel = PixelDataRef::from_dataset(dataset)?;
    if pixel.samples_per_pixel() != 1 {
        return Err(unsupported("PALETTE COLOR expects 1 sample per pixel"));
    }
    let owned;
    let lut = match lut {
        Some(lut) => lut,
        None => {
            owned = PaletteLut::build(&pixel)?;
            &owned
        }
    };
    let (buffer, width, height, bits) = frame_buffer(&pixel, frame)?;
    let raw_data = buffer.data()?;
    let raw: &[u8] = raw_data.as_ref();
    let unit = if bits == 8 { 1usize } else { 2usize };
    let count = (width as usize) * (height as usize);
    if raw.len() < count * unit {
        return Err(unsupported("frame is shorter than rows×cols samples"));
    }
    let depth = lut.depth;
    let mut bytes = Vec::with_capacity(count * 4);
    for i in 0..count {
        let sample = if unit == 1 {
            raw[i] as u16
        } else {
            u16::from_ne_bytes([raw[i * 2], raw[i * 2 + 1]])
        };
        // The table spans the full allocated width, so every normalised value
        // (including out-of-range metadata) finds one; a value past the last
        // entry clamps to it.
        let index = depth.normalize(sample) as usize;
        let entry = lut
            .table
            .get(index)
            .or_else(|| lut.table.last())
            .copied()
            .unwrap_or([0, 0, 0, 0xFF]);
        bytes.extend_from_slice(&entry);
    }
    Ok(RawImage::new(width, height, bytes))
}

/// How a YCbCr frame's chroma is subsampled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum YbrSampling {
    /// 4:4:4: one Cb/Cr pair per pixel.
    Full,
    /// 4:2:2: one Cb/Cr pair per 2 horizontally adjacent pixels (interleaved).
    H2,
    /// 4:2:0: one Cb/Cr pair per 2×2 pixel group (stored as Y, Cb, Cr planes).
    H2V2,
}

/// Hoisted BT.601 chroma products for full-range YCbCr → RGB.
///
/// The conversion is `y + 1.402·(cr−128)`, `y − 0.344136·(cb−128) −
/// 0.714136·(cr−128)` and `y + 1.772·(cb−128)` (fo-dicom `YbrFullToRgb`).
/// Computing the chroma products once and adding the integer luma at pixel time
/// performs exactly the same f64 additions/products as
/// [`ybr_full_to_rgb`], so the output is bit-identical.
///
/// A 16-bit fixed-point replacement is not bit-identical: at Cb/Cr = ±125 the
/// float expression is exactly ±221.5 (a rounding tie that `f64::round` moves
/// away from zero), and no fixed-point coefficient can place both signs of that
/// tie on the same side (see the exhaustive
/// `ybr_full_offset_tables_match_the_float_formula_for_every_sample` test).
struct YbrOffsets {
    /// The Y term, already expanded to full scale for the studio-range form.
    luma: [f64; 256],
    r: [f64; 256],
    g_cb: [f64; 256],
    g_cr: [f64; 256],
    b: [f64; 256],
}

impl YbrOffsets {
    /// Full-range tables (Cb/Cr centred on 128), mirroring [`ybr_full_to_rgb`].
    fn full() -> YbrOffsets {
        Self::new(false)
    }

    /// Studio-range tables, mirroring [`ybr_partial_to_rgb`]: Y is expanded from
    /// 16-235 and the chroma from 16-240 to the full range first. The expansion
    /// is per sample value, so it folds into the same tables as the full-range
    /// form; both then run one integer-add kernel.
    fn partial() -> YbrOffsets {
        Self::new(true)
    }

    fn new(partial: bool) -> YbrOffsets {
        let mut offsets = YbrOffsets {
            luma: [0.0; 256],
            r: [0.0; 256],
            g_cb: [0.0; 256],
            g_cr: [0.0; 256],
            b: [0.0; 256],
        };
        for value in 0..256 {
            let value = value as f64;
            let (luma, chroma) = if partial {
                (
                    ((value - 16.0) * (255.0 / 219.0)).clamp(0.0, 255.0),
                    ((value - 128.0) * (255.0 / 224.0)).clamp(-128.0, 127.0),
                )
            } else {
                (value, value - 128.0)
            };
            offsets.luma[value as usize] = luma;
            offsets.r[value as usize] = 1.402 * chroma;
            offsets.g_cb[value as usize] = 0.344_136 * chroma;
            offsets.g_cr[value as usize] = 0.714_136 * chroma;
            offsets.b[value as usize] = 1.772 * chroma;
        }
        offsets
    }

    /// One clamped BGRA pixel; the same operations [`ybr_full_to_rgb`] /
    /// [`ybr_partial_to_rgb`] perform, in the same association order.
    #[inline(always)]
    fn pixel(&self, y: u8, cb: u8, cr: u8) -> [u8; 4] {
        #[inline(always)]
        fn clamp(value: f64) -> u8 {
            value.round().clamp(0.0, 255.0) as u8
        }
        let y = self.luma[y as usize];
        let r = clamp(y + self.r[cr as usize]);
        let g = clamp((y - self.g_cb[cb as usize]) - self.g_cr[cr as usize]);
        let b = clamp(y + self.b[cb as usize]);
        [b, g, r, 0xFF]
    }
}

/// Reads one 8-bit-range sample from an 8- or 16-bit frame through the frame's
/// raw-sample → 8-bit-value map (the map applies `BitDepth::normalize` and the
/// 16→8 / low-stored-bit shifts).
#[inline(always)]
#[cfg(test)]
fn ybr_sample<const SIXTEEN: bool, F: Fn(u16) -> u8>(raw: &[u8], map: &F, index: usize) -> u8 {
    if SIXTEEN {
        map(u16::from_ne_bytes([raw[index * 2], raw[index * 2 + 1]]))
    } else {
        map(raw[index] as u16)
    }
}

/// YCbCr → RGB for the full-range and studio-range layouts (interleaved or
/// planar 4:4:4, interleaved 4:2:2, planar 4:2:0). `sample_map` turns one raw
/// stored sample into its 8-bit-range value, so the per-pixel work is clamped
/// adds, and `partial` selects the range-expanding tables.
#[cfg(test)]
fn render_ybr_bytes<F: Fn(u16) -> u8>(
    raw: &[u8],
    dims: (usize, usize),
    bits: u16,
    sampling: YbrSampling,
    planar: bool,
    partial: bool,
    sample_map: &F,
) -> Result<Vec<u8>, Error> {
    let (width, height) = dims;
    let count = width * height;
    let unit = if bits == 8 { 1 } else { 2 };
    let offsets = if partial {
        YbrOffsets::partial()
    } else {
        YbrOffsets::full()
    };
    let mut bytes = vec![0xFFu8; count * 4];
    match sampling {
        YbrSampling::Full if planar => {
            // 4:4:4 planar (PS3.3 C.7.6.3.1.3): the Y plane, then Cb, then Cr,
            // each holding `count` samples.
            if raw.len() < count * 3 * unit {
                return Err(unsupported("planar YBR frame is shorter than three planes"));
            }
            if bits == 8 {
                emit_ybr_444_planar::<false, F>(raw, count, sample_map, &offsets, &mut bytes);
            } else {
                emit_ybr_444_planar::<true, F>(raw, count, sample_map, &offsets, &mut bytes);
            }
        }
        YbrSampling::Full => {
            // 4:4:4 interleaved Y, Cb, Cr per pixel.
            if raw.len() < count * 3 * unit {
                return Err(unsupported("frame is shorter than rows×cols×3 samples"));
            }
            if bits == 8 {
                emit_ybr_444_interleaved::<false, F>(raw, sample_map, &offsets, &mut bytes);
            } else {
                emit_ybr_444_interleaved::<true, F>(raw, sample_map, &offsets, &mut bytes);
            }
        }
        YbrSampling::H2 => {
            // 4:2:2: per 2 pixels a group of Y1, Y2, Cb, Cr. The frame length is
            // Rows*Columns*2 (PS3.3 C.7.6.3.1.2 Note 2), which only lines up with
            // whole pixel-pair groups when Columns is even.
            if !width.is_multiple_of(2) {
                return Err(unsupported("4:2:2 requires an even number of columns"));
            }
            if raw.len() < width * 2 * height * unit {
                return Err(unsupported(
                    "4:2:2 frame is shorter than its subsampled layout",
                ));
            }
            if bits == 8 {
                emit_ybr_422::<false, F>(raw, width, height, sample_map, &offsets, &mut bytes);
            } else {
                emit_ybr_422::<true, F>(raw, width, height, sample_map, &offsets, &mut bytes);
            }
        }
        YbrSampling::H2V2 => {
            // 4:2:0 is studio-range only (PS3.3 C.7.6.3.1.2 lists it as
            // YBR_PARTIAL_420). The Y plane is stored with rows padded to an even
            // width, followed by the Cb and Cr planes.
            if !partial {
                return Err(unsupported("4:2:0 is not a full-range YBR layout"));
            }
            let cols = width.div_ceil(2) * 2;
            let chroma_cols = cols / 2;
            let chroma_rows = height.div_ceil(2);
            let luma_samples = cols * height;
            let chroma_samples = chroma_cols * chroma_rows;
            if raw.len() < (luma_samples + 2 * chroma_samples) * unit {
                return Err(unsupported(
                    "4:2:0 frame is shorter than its subsampled layout",
                ));
            }
            if bits == 8 {
                emit_ybr_420::<false, F>(
                    raw, width, height, cols, sample_map, &offsets, &mut bytes,
                );
            } else {
                emit_ybr_420::<true, F>(raw, width, height, cols, sample_map, &offsets, &mut bytes);
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
fn emit_ybr_444_interleaved<const SIXTEEN: bool, F: Fn(u16) -> u8>(
    raw: &[u8],
    map: &F,
    offsets: &YbrOffsets,
    bytes: &mut [u8],
) {
    let (chunks, _) = bytes.as_chunks_mut::<4>();
    for (index, chunk) in chunks.iter_mut().enumerate() {
        let base = index * 3;
        let y = ybr_sample::<SIXTEEN, F>(raw, map, base);
        let cb = ybr_sample::<SIXTEEN, F>(raw, map, base + 1);
        let cr = ybr_sample::<SIXTEEN, F>(raw, map, base + 2);
        let [b, g, r, _] = offsets.pixel(y, cb, cr);
        chunk[0..3].copy_from_slice(&[b, g, r]);
    }
}

#[cfg(test)]
fn emit_ybr_444_planar<const SIXTEEN: bool, F: Fn(u16) -> u8>(
    raw: &[u8],
    count: usize,
    map: &F,
    offsets: &YbrOffsets,
    bytes: &mut [u8],
) {
    let (chunks, _) = bytes.as_chunks_mut::<4>();
    for (index, chunk) in chunks.iter_mut().enumerate() {
        let y = ybr_sample::<SIXTEEN, F>(raw, map, index);
        let cb = ybr_sample::<SIXTEEN, F>(raw, map, count + index);
        let cr = ybr_sample::<SIXTEEN, F>(raw, map, 2 * count + index);
        let [b, g, r, _] = offsets.pixel(y, cb, cr);
        chunk[0..3].copy_from_slice(&[b, g, r]);
    }
}

#[cfg(test)]
fn emit_ybr_422<const SIXTEEN: bool, F: Fn(u16) -> u8>(
    raw: &[u8],
    width: usize,
    height: usize,
    map: &F,
    offsets: &YbrOffsets,
    bytes: &mut [u8],
) {
    // 4 samples (Y1, Y2, Cb, Cr) per pixel pair, `width / 2` pairs per row.
    let pairs = width / 2;
    for row in 0..height {
        let row_base = row * width * 2;
        let out_row = &mut bytes[row * width * 4..(row + 1) * width * 4];
        for pair in 0..pairs {
            let base = row_base + pair * 4;
            let cb = ybr_sample::<SIXTEEN, F>(raw, map, base + 2);
            let cr = ybr_sample::<SIXTEEN, F>(raw, map, base + 3);
            for half in 0..2 {
                let y = ybr_sample::<SIXTEEN, F>(raw, map, base + half);
                let [b, g, r, _] = offsets.pixel(y, cb, cr);
                let pixel = (pair * 2 + half) * 4;
                out_row[pixel..pixel + 3].copy_from_slice(&[b, g, r]);
            }
        }
    }
}

/// 4:2:0 (PS3.3 C.7.6.3.1.3): the luma plane with rows padded to an even width,
/// then the Cb and Cr planes, each one sample per 2×2 luma group.
#[cfg(test)]
fn emit_ybr_420<const SIXTEEN: bool, F: Fn(u16) -> u8>(
    raw: &[u8],
    width: usize,
    height: usize,
    cols: usize,
    map: &F,
    offsets: &YbrOffsets,
    bytes: &mut [u8],
) {
    let chroma_cols = cols / 2;
    let luma_samples = cols * height;
    let chroma_samples = chroma_cols * height.div_ceil(2);
    for row in 0..height {
        let out_row = &mut bytes[row * width * 4..(row + 1) * width * 4];
        for col in 0..width {
            let y = ybr_sample::<SIXTEEN, F>(raw, map, row * cols + col);
            let chroma = (row / 2) * chroma_cols + col / 2;
            let cb = ybr_sample::<SIXTEEN, F>(raw, map, luma_samples + chroma);
            let cr = ybr_sample::<SIXTEEN, F>(raw, map, luma_samples + chroma_samples + chroma);
            let [b, g, r, _] = offsets.pixel(y, cb, cr);
            let pixel = col * 4;
            out_row[pixel..pixel + 3].copy_from_slice(&[b, g, r]);
        }
    }
}

/// YCbCr → RGB pipelines (docs, PS3.3 C.7.6.3.1.2): YBR_FULL (4:4:4 full
/// range), YBR_FULL_422 (4:2:2, full range), YBR_PARTIAL_422 (4:2:2,
/// studio/limited range) and YBR_PARTIAL_420 (4:2:0, studio range). Compressed
/// YBR_ICT/RCT reach here only via the codec layer, so this handles native
/// 8/16-bit 4:4:4, 4:2:2 and 4:2:0 data.
#[cfg(test)]
fn render_ybr_frame(
    dataset: &Dataset,
    frame: u32,
    partial: bool,
    sampling: YbrSampling,
) -> Result<RawImage, Error> {
    let pixel = PixelDataRef::from_dataset(dataset)?;
    // PS3.3 C.7.6.3.1.2/3: every YBR interpretation is three-sample. A dataset
    // claiming otherwise is inconsistent, and reading it as YCbCr would
    // reinterpret an alpha sample or padding as chroma and return a plausible
    // but wrong image instead of failing (docs).
    if pixel.samples_per_pixel() != 3 {
        return Err(unsupported(&format!(
            "{:?} requires samples per pixel 3, got {}",
            pixel.photometric_interpretation(),
            pixel.samples_per_pixel()
        )));
    }
    // PS3.3 C.7.6.3.1.3: YBR_FULL may be planar (configuration 1); 4:2:2 is
    // defined only interleaved. 4:2:0 is always stored as Y/Cb/Cr planes (the
    // frame-size rule in `pixel::uncompressed_frame_size`), so Planar
    // Configuration does not select its layout.
    let planar = pixel.planar_configuration() == 1;
    if planar && sampling == YbrSampling::H2 {
        return Err(unsupported(
            "subsampled YBR must be interleaved (planar configuration 0)",
        ));
    }
    if pixel.transfer_syntax().is_encapsulated() {
        return Err(unsupported("compressed YBR frames need the codec layer"));
    }
    let bits = pixel.bits_allocated()?;
    if !matches!(bits, 8 | 16) {
        return Err(unsupported(&format!(
            "bits allocated {bits} is not rendered"
        )));
    }
    let (width, height) = (pixel.width(), pixel.height());
    let buffer = pixel.get_frame(frame)?;
    let raw_data = buffer.data()?;
    let raw: &[u8] = raw_data.as_ref();

    // Read a sample at byte level, honouring 8/16-bit little-endian storage.
    // The stored depth is normalised exactly like the RGB path: PS3.3 defines
    // YBR sample values in 0–255, so high-aligned 12-in-16 (or 10-in-16) data
    // must be shifted down rather than having its high byte taken.
    let stored = match pixel.bits_stored() {
        0 => bits,
        s => s.min(bits),
    };
    let depth = BitDepth::new(bits, stored, pixel.high_bit(), false);
    let down = stored.saturating_sub(8);
    let up = 8u16.saturating_sub(stored);
    let to8 = |v: u16| -> f64 {
        let n = depth.normalize(v);
        if stored >= 8 {
            (n >> down) as f64
        } else {
            (n << up) as f64
        }
    };
    let read = |byte_index: usize| -> f64 {
        if bits == 8 {
            to8(raw[byte_index] as u16)
        } else {
            to8(u16::from_ne_bytes([raw[byte_index], raw[byte_index + 1]]))
        }
    };
    let unit = if bits == 8 { 1usize } else { 2usize };
    let count = (width as usize) * (height as usize);

    // Table fast path: hoist the BT.601 chroma products, the studio-range
    // expansion and the raw-sample normalization out of the pixel loop. It is
    // only taken when every converted sample fits `u8` — 8-bit frames, and
    // 16-bit frames whose depth metadata keeps the shifted sample in 0..=255.
    if depth.stored == bits || depth.high_bit < bits {
        let pixels = if bits == 8 {
            let lut: Vec<u8> = (0..=u8::MAX)
                .map(|value| to8(u16::from(value)) as u8)
                .collect();
            render_ybr_bytes(
                raw,
                (width as usize, height as usize),
                bits,
                sampling,
                planar,
                partial,
                &|value: u16| lut[value as usize],
            )?
        } else if count * 3 >= (1 << 16) {
            // a 16-bit frame large enough to amortize the 64 KiB table
            let lut: Vec<u8> = (0..=u16::MAX).map(|value| to8(value) as u8).collect();
            render_ybr_bytes(
                raw,
                (width as usize, height as usize),
                bits,
                sampling,
                planar,
                partial,
                &|value: u16| lut[value as usize],
            )?
        } else {
            // a small 16-bit frame: computing the shift per sample beats
            // building a 64 KiB table for a handful of pixels
            render_ybr_bytes(
                raw,
                (width as usize, height as usize),
                bits,
                sampling,
                planar,
                partial,
                &|value: u16| to8(value) as u8,
            )?
        };
        return Ok(RawImage::new(width, height, pixels));
    }

    // Convert one (Y, Cb, Cr) triple to clamped RGB. Cb/Cr are centred on 128
    // (full range) or on the studio midpoint 128 after range expansion (partial).
    let to_rgb = |y: f64, cb: f64, cr: f64| -> (u8, u8, u8) {
        if partial {
            ybr_partial_to_rgb(y, cb, cr)
        } else {
            ybr_full_to_rgb(y, cb, cr)
        }
    };

    let mut bytes = Vec::with_capacity(count * 4);
    match sampling {
        YbrSampling::H2 => {
            // 4:2:2: per 2 pixels a group of Y1, Y2, Cb, Cr. The frame length is
            // Rows*Columns*2 (PS3.3 C.7.6.3.1.2 Note 2), which only lines up with
            // whole pixel-pair groups when Columns is even.
            if width % 2 != 0 {
                return Err(unsupported("4:2:2 requires an even number of columns"));
            }
            let row_bytes = (width as usize).div_ceil(2) * 4 * unit;
            if raw.len() < row_bytes * height as usize {
                return Err(unsupported(
                    "4:2:2 frame is shorter than its subsampled layout",
                ));
            }
            for row in 0..height as usize {
                let row_start = row * row_bytes;
                for col in 0..width as usize {
                    let group = col / 2;
                    let base = row_start + group * 4 * unit;
                    let y = read(base + (col % 2) * unit);
                    let cb = read(base + 2 * unit);
                    let cr = read(base + 3 * unit);
                    let (r, g, b) = to_rgb(y, cb, cr);
                    bytes.extend_from_slice(&[b, g, r, 0xFF]);
                }
            }
        }
        YbrSampling::H2V2 => {
            // 4:2:0: the Y plane (rows padded to an even width) then Cb and Cr
            // planes of ceil(cols/2) × ceil(rows/2) samples. Each 2×2 luma group
            // shares one Cb/Cr pair (PS3.3 C.7.6.3.1.3).
            let cols = (width as usize).div_ceil(2) * 2;
            let rows = height as usize;
            let chroma_cols = cols / 2;
            let chroma_rows = rows.div_ceil(2);
            let luma_samples = cols * rows;
            let chroma_samples = chroma_cols * chroma_rows;
            let total_bytes = (luma_samples + 2 * chroma_samples) * unit;
            if raw.len() < total_bytes {
                return Err(unsupported(
                    "4:2:0 frame is shorter than its subsampled layout",
                ));
            }
            let cb_plane = luma_samples * unit;
            let cr_plane = (luma_samples + chroma_samples) * unit;
            for row in 0..rows {
                for col in 0..width as usize {
                    let y = read((row * cols + col) * unit);
                    let chroma = (row / 2) * chroma_cols + col / 2;
                    let cb = read(cb_plane + chroma * unit);
                    let cr = read(cr_plane + chroma * unit);
                    let (r, g, b) = to_rgb(y, cb, cr);
                    bytes.extend_from_slice(&[b, g, r, 0xFF]);
                }
            }
        }
        YbrSampling::Full if planar => {
            // 4:4:4 planar (PS3.3 C.7.6.3.1.3): the Y plane, then Cb, then Cr, each
            // holding `count` samples.
            if raw.len() < count * 3 * unit {
                return Err(unsupported("planar YBR frame is shorter than three planes"));
            }
            for i in 0..count {
                let y = read(i * unit);
                let cb = read((count + i) * unit);
                let cr = read((2 * count + i) * unit);
                let (r, g, b) = to_rgb(y, cb, cr);
                bytes.extend_from_slice(&[b, g, r, 0xFF]);
            }
        }
        YbrSampling::Full => {
            // 4:4:4: interleaved Y, Cb, Cr per pixel
            if raw.len() < count * 3 * unit {
                return Err(unsupported("frame is shorter than rows×cols×3 samples"));
            }
            for i in 0..count {
                let base = i * 3 * unit;
                let y = read(base);
                let cb = read(base + unit);
                let cr = read(base + 2 * unit);
                let (r, g, b) = to_rgb(y, cb, cr);
                bytes.extend_from_slice(&[b, g, r, 0xFF]);
            }
        }
    }
    Ok(RawImage::new(width, height, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::vr::Vr;

    fn gray_image(
        width: u16,
        height: u16,
        bits: u16,
        samples: &[u16],
        center: Option<f64>,
        width_ds: Option<f64>,
    ) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, height);
        ds.insert_value(Tag::COLUMNS, width);
        ds.insert_value(Tag::BITS_ALLOCATED, bits);
        ds.insert_value(Tag::BITS_STORED, bits);
        ds.insert_value(Tag::HIGH_BIT, bits - 1);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        if let Some(center) = center {
            ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, format!("{center}"));
        }
        if let Some(width_ds) = width_ds {
            ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, format!("{width_ds}"));
        }
        let mut bytes = Vec::new();
        for &s in samples {
            if bits == 8 {
                bytes.push(s as u8);
            } else {
                bytes.extend_from_slice(&s.to_ne_bytes());
            }
        }
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes)),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    #[test]
    fn monochrome1_renders_inverted_relative_to_monochrome2() {
        // Same pixels + window, differing PI: MONOCHROME1 must invert.
        let m2 = gray_image(1, 2, 8, &[0, 255], Some(127.5), Some(255.0));
        let mut m1 = m2.clone();
        m1.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME1");
        let a = render_frame(&m2, 0).unwrap();
        let b = render_frame(&m1, 0).unwrap();
        assert_eq!(a.as_bytes()[0], 0, "MONOCHROME2: value 0 → black");
        assert_eq!(
            b.as_bytes()[0],
            255,
            "MONOCHROME1: value 0 → white (inverted)"
        );
        assert_eq!(a.as_bytes()[4], 255, "MONOCHROME2: value 255 → white");
        assert_eq!(
            b.as_bytes()[4],
            0,
            "MONOCHROME1: value 255 → black (inverted)"
        );
    }

    #[test]
    fn nul_padded_photometric_interpretation_renders_with_its_polarity() {
        // Issue #2: some writers NUL-pad CS values instead of the standard space.
        let m2 = gray_image(1, 2, 8, &[0, 255], Some(127.5), Some(255.0));
        let mut nul_m2 = m2.clone();
        nul_m2.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2\0");
        let a = render_frame(&nul_m2, 0).expect("NUL-padded MONOCHROME2 renders");
        assert_eq!(a.as_bytes()[0], 0, "value 0 → black");
        assert_eq!(a.as_bytes()[4], 255, "value 255 → white");

        let mut nul_m1 = m2.clone();
        nul_m1.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME1\0");
        let b = render_frame(&nul_m1, 0).expect("NUL-padded MONOCHROME1 renders");
        assert_eq!(b.as_bytes()[0], 255, "NUL-padded MONOCHROME1 is inverted");
        assert_eq!(b.as_bytes()[4], 0, "NUL-padded MONOCHROME1 is inverted");

        // Both PI-driven inversion paths (render_frame and the public factory).
        assert!(
            GrayscaleRenderOptions::from_dataset(&nul_m1)
                .unwrap()
                .invert
        );
        assert!(
            !GrayscaleRenderOptions::from_dataset(&nul_m2)
                .unwrap()
                .invert
        );
        let image = DicomImage::from_dataset(&nul_m1).unwrap();
        assert_eq!(
            image.render().unwrap().as_bytes()[0],
            255,
            "DicomImage uses the same parsed PI for inversion"
        );
    }

    #[test]
    fn legacy_monochrome_renders_as_monochrome2() {
        let m2 = gray_image(1, 2, 8, &[0, 255], Some(127.5), Some(255.0));
        for value in ["MONOCHROME", "MONOCHROME ", "MONOCHROME\0"] {
            let mut ds = m2.clone();
            ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, value);
            let image = render_frame(&ds, 0).unwrap_or_else(|e| panic!("{value:?}: {e}"));
            assert_eq!(image.as_bytes()[0], 0, "{value:?}: value 0 → black");
            assert_eq!(image.as_bytes()[4], 255, "{value:?}: value 255 → white");
        }
    }

    #[test]
    fn nul_padded_photometric_interpretation_reads_from_wire_and_renders() {
        use crate::io::file::{DicomFile, ReadOptions};
        use crate::io::writer::WriteOptions;

        // (0028,0004) CS: 11 content bytes plus the standard 0x20 pad = 12.
        let needle = [0x28u8, 0x00, 0x04, 0x00, b'C', b'S', 0x0c, 0x00];
        for (pi, at_zero, at_255) in [("MONOCHROME2", 0u8, 255u8), ("MONOCHROME1", 255, 0)] {
            let mut ds = gray_image(1, 2, 8, &[0, 255], Some(127.5), Some(255.0));
            ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, pi);
            ds.insert_str(
                Tag::SOP_CLASS_UID,
                Vr::Ui,
                crate::uids::SECONDARY_CAPTURE_IMAGE_STORAGE,
            );
            ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
            let mut bytes = DicomFile::from_dataset(ds)
                .to_bytes(&WriteOptions::default())
                .unwrap();
            let value_start = bytes
                .windows(needle.len())
                .position(|window| window == &needle[..])
                .expect("written file contains (0028,0004) CS")
                + needle.len();
            assert_eq!(
                bytes[value_start + 11],
                0x20,
                "{pi}: the writer uses the standard CS space pad"
            );
            bytes[value_start + 11] = 0x00; // reproduce the non-conformant NUL pad

            let file = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
            assert_eq!(
                file.dataset
                    .get_str(Tag::PHOTOMETRIC_INTERPRETATION)
                    .unwrap(),
                pi,
                "the reader trims non-conformant NUL padding on string VRs"
            );
            let image = render_frame(&file.dataset, 0).unwrap_or_else(|e| panic!("{pi}: {e}"));
            assert_eq!(image.as_bytes()[0], at_zero, "{pi}: value 0");
            assert_eq!(image.as_bytes()[4], at_255, "{pi}: value 255");
        }
    }

    #[test]
    fn dicom_image_invert_override_flips_the_output() {
        // fo-dicom DicomImage.Invert (DicomImage.cs:174-193) is a runtime control,
        // not only a PI-derived default.
        let ds = gray_image(1, 2, 8, &[0, 255], Some(127.5), Some(255.0));
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        let plain = image.render().unwrap();
        assert_eq!(plain.as_bytes()[0], 0);
        assert_eq!(plain.as_bytes()[4], 255);

        image.set_invert(true);
        let inverted = image.render().unwrap();
        assert_eq!(inverted.as_bytes()[0], 255);
        assert_eq!(inverted.as_bytes()[4], 0);

        image.clear_invert();
        assert_eq!(image.render().unwrap().as_bytes()[0], 0);
    }

    #[test]
    fn monochrome1_invert_override_toggles_the_pi_polarity() {
        // PR-C-03: the override is a toggle on top of the PI-derived inversion,
        // not a replacement. MONOCHROME1 value 0 renders white by default.
        let mut ds = gray_image(1, 2, 8, &[0, 255], Some(127.5), Some(255.0));
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME1");
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        assert_eq!(
            image.render().unwrap().as_bytes()[0],
            255,
            "MONOCHROME1 default: value 0 → white"
        );
        image.set_invert(false);
        assert_eq!(
            image.render().unwrap().as_bytes()[0],
            255,
            "invert(false) keeps the MONOCHROME1 polarity"
        );
        image.set_invert(true);
        assert_eq!(
            image.render().unwrap().as_bytes()[0],
            0,
            "invert(true) cancels the MONOCHROME1 polarity"
        );
    }

    #[test]
    fn voilinear_maps_window_endpoints_to_black_and_white() {
        // C.11.2.1.3.1: center 40, width 400 → the full 0..255 range spans ~ -160..240
        let o = GrayscaleRenderOptions::from_window_level(40.0, 400.0);
        // at the window edges the mapping clamps
        assert_eq!(o.map(-160.0), 0, "value at the low window edge is black");
        assert_eq!(o.map(240.0), 255, "value at the high window edge is white");
        // the centre maps to the middle grey; fo-dicom's PrecalculatedLUT stores
        // `(int)_lut[i]`, so 127.8 truncates to 127 rather than rounding to 128
        assert_eq!(o.map(40.0), 127);
    }

    #[test]
    fn window_output_truncates_like_fo_dicom() {
        // centre 0, width 3 → map_rescaled(-1) = ((-1 - -0.5) / 2 + 0.5) * 255
        // = 63.75, which fo-dicom stores as 63 (truncation, not rounding)
        let o = GrayscaleRenderOptions::from_window_level(0.0, 3.0);
        assert_eq!(o.map_rescaled(-1.0), 63);
        // linear-exact also truncates: (-1 / 3 + 0.5) * 255 = 42.5 → 42
        let mut exact = GrayscaleRenderOptions::from_window_level(0.0, 3.0);
        exact.voi_lut_function = VoiFunction::LinearExact;
        assert_eq!(exact.map_rescaled(-1.0), 42);
    }

    #[test]
    fn width_below_one_falls_back_to_linear_exact_without_panicking() {
        let o = GrayscaleRenderOptions::from_window_level(100.0, 0.5);
        // must not divide by zero; below the centre clamps to black
        assert_eq!(o.map(50.0), 0);
        assert_eq!(o.map(150.0), 255);
    }

    /// Inserts a LUT sequence at `seq_tag` whose one item maps stored values
    /// `[first.. first+entries)` through `data` (8-bit entries). A negative
    /// first-mapped value is written with an `SS` descriptor, as the standard
    /// requires for a signed input (PS3.3 C.11.2.1.1).
    fn put_lut_seq(ds: &mut Dataset, seq_tag: Tag, first: i16, data: &[u8]) {
        let seq = ds.insert_sequence(seq_tag);
        let mut item = Dataset::new();
        let entries = data.len() as u16;
        let mut desc = Vec::new();
        desc.extend_from_slice(&entries.to_ne_bytes()); // number of entries
        desc.extend_from_slice(&(first as u16).to_ne_bytes()); // first mapped
        desc.extend_from_slice(&8u16.to_ne_bytes()); // bits per entry
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DESCRIPTOR,
                if first < 0 { Vr::Ss } else { Vr::Us },
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(desc)),
            ),
        ));
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DATA,
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(data.to_vec())),
            ),
        ));
        seq.push(item);
    }

    fn put_voi_lut(ds: &mut Dataset, first: i16, data: &[u8]) {
        put_lut_seq(ds, Tag::VOILUT_SEQUENCE, first, data);
    }

    fn put_modality_lut(ds: &mut Dataset, first: i16, data: &[u8]) {
        put_lut_seq(ds, Tag::MODALITY_LUT_SEQUENCE, first, data);
    }

    /// Inserts a 16-bit-entry VOI LUT Sequence mapping `[first..)` through `data`.
    fn put_voi_lut_16(ds: &mut Dataset, first: i16, data: &[u16]) {
        let seq = ds.insert_sequence(Tag::VOILUT_SEQUENCE);
        let mut item = Dataset::new();
        let mut desc = Vec::new();
        desc.extend_from_slice(&(data.len() as u16).to_ne_bytes());
        desc.extend_from_slice(&(first as u16).to_ne_bytes());
        desc.extend_from_slice(&16u16.to_ne_bytes()); // 16 bits per entry
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DESCRIPTOR,
                if first < 0 { Vr::Ss } else { Vr::Us },
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(desc)),
            ),
        ));
        let mut bytes = Vec::new();
        for &v in data {
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DATA,
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes)),
            ),
        ));
        seq.push(item);
    }

    /// Inserts a VOI LUT item with an explicit descriptor `entries`/`bits` and
    /// explicit data VR, so malformed/SS tables can be exercised precisely.
    fn put_voi_lut_raw(
        ds: &mut Dataset,
        entries: u16,
        first: i16,
        bits: u16,
        data_vr: Vr,
        data: &[u8],
    ) {
        let seq = ds.insert_sequence(Tag::VOILUT_SEQUENCE);
        let mut item = Dataset::new();
        let mut desc = Vec::new();
        desc.extend_from_slice(&entries.to_ne_bytes());
        desc.extend_from_slice(&(first as u16).to_ne_bytes());
        desc.extend_from_slice(&bits.to_ne_bytes());
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DESCRIPTOR,
                Vr::Ss,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(desc)),
            ),
        ));
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DATA,
                data_vr,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(data.to_vec())),
            ),
        ));
        seq.push(item);
    }

    #[test]
    fn a_16_bit_voi_lut_scales_by_its_descriptor_bit_depth() {
        // PS3.3 C.11.2.1.1: the output range is 0..2^n-1 with n the third
        // descriptor value. A 16-bit table therefore scales by 255/65535; only
        // an 8-bit table maps its entries straight to display bytes.
        let mut ds = gray_image(1, 1, 8, &[5], None, None);
        put_voi_lut_16(&mut ds, 5, &[0, 250, 500, 750, 1000]);
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.map(5.0), 0, "first entry is black");
        assert_eq!(o.map(6.0), 0, "250/65535 rounds down to black");
        assert_eq!(o.map(7.0), 1, "500 of 65535 is one display level");
        assert_eq!(o.map(9.0), 3, "1000 of 65535 is three display levels");

        // An 8-bit table whose entries reach 255 already spans the display range.
        let mut ds = gray_image(2, 1, 8, &[0, 1], None, None);
        put_voi_lut(&mut ds, 0, &[0, 255]);
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.map(0.0), 0);
        assert_eq!(o.map(1.0), 255);
    }

    #[test]
    fn a_voi_lut_sequence_overrides_the_window_function() {
        // Stored values 10, 11 with a VOI LUT at first_mapped=10 and data
        // [0, 200]: 10 → first entry → 0, 11 → last entry → 200 (an 8-bit
        // table's entries are display bytes, PS3.3 C.11.2.1.1).
        let mut ds = gray_image(2, 1, 8, &[10, 11], None, None);
        put_voi_lut(&mut ds, 10, &[0, 200]);

        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert!(o.use_voi_lut && o.voi_lut.is_some(), "VOI LUT detected");
        assert_eq!(o.map(10.0), 0);
        assert_eq!(o.map(11.0), 200);

        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        assert_eq!(b[0], 0, "pixel 0 through the LUT");
        assert_eq!(b[4], 200, "pixel 1 through the LUT");
    }

    #[test]
    fn clearing_use_voi_lut_renders_through_the_window() {
        let mut ds = gray_image(2, 1, 8, &[10, 11], None, None);
        put_voi_lut(&mut ds, 10, &[0, 200]);
        let mut o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.map(11.0), 200, "the parsed LUT is applied while enabled");
        // fo-dicom `UseVOILUT` is the switch for the LUT stage: clearing it falls
        // back to the window function without discarding the table.
        o.use_voi_lut = false;
        assert_eq!(o.map(11.0), 255, "the window function takes over");
        assert!(o.voi_lut.is_some(), "the table itself is kept");
    }

    #[test]
    fn a_voi_lut_clamps_values_outside_its_range() {
        let mut ds = gray_image(1, 1, 8, &[50], None, None);
        // first_mapped=10, two entries [0, 250]; value 50 is beyond the top
        put_voi_lut(&mut ds, 10, &[0, 250]);
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.map(50.0), 250, "above range clamps to the last entry");
        assert_eq!(o.map(0.0), 0, "below range clamps to the first entry");
    }

    #[test]
    fn a_voi_lut_length_mismatch_is_rejected_and_falls_back_to_the_window() {
        // Descriptor claims 4 entries but only 2 data bytes are present: the LUT
        // is unusable, so options fall back to the WindowCenter/Width tags.
        let mut ds = gray_image(1, 1, 8, &[100], Some(128.0), Some(256.0));
        put_voi_lut_raw(&mut ds, 4, 0, 16, Vr::Ow, &[0, 0, 255]);
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert!(
            o.voi_lut.is_none() && !o.use_voi_lut,
            "a truncated LUT is not applied"
        );
        assert_eq!(
            (o.window_center, o.window_width),
            (128.0, 256.0),
            "falls back to the window tags"
        );
    }

    #[test]
    fn a_negative_voi_lut_entry_count_uses_its_absolute_value() {
        // The count is unsigned per PS3.3 C.11.2.1.1; a nonconformant writer
        // that stored a two's-complement count is tolerated by falling back to
        // its absolute value when the unsigned count cannot cover the data.
        let mut ds = gray_image(1, 1, 8, &[0], None, None);
        put_voi_lut_raw(&mut ds, (-3i16) as u16, -1, 8, Vr::Ow, &[10, 20, 30]);
        let options = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        let lut = options
            .voi_lut
            .as_ref()
            .expect("the three-entry LUT is accepted");
        assert_eq!(lut.map(-1.0), 10, "the first entry is a display byte");
        assert_eq!(lut.map(0.0), 20, "the middle entry is a display byte");
        assert_eq!(lut.map(1.0), 30, "the last entry is a display byte");
    }

    #[test]
    fn a_voi_lut_with_ss_data_keeps_negative_entries() {
        // SS data (not US/OW) with negative entries; first mapped -1, 3 entries.
        // If the bytes were read unsigned they would be 64536 and never map
        // correctly.
        let mut data = Vec::new();
        for v in [-1000i16, 0, 1000] {
            data.extend_from_slice(&v.to_ne_bytes());
        }
        let mut ds = gray_image(1, 1, 8, &[0], None, None);
        put_voi_lut_raw(&mut ds, 3, -1, 16, Vr::Ss, &data);
        let item = &ds.try_get_sequence(Tag::VOILUT_SEQUENCE).unwrap().items()[0];
        let table = super::LutTable::from_item(item).unwrap();
        assert_eq!(
            table.entries,
            vec![-1000, 0, 1000],
            "SS entries keep their sign"
        );
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.map(-1.0), 0, "a negative entry clamps to black");
        assert_eq!(
            o.map(1.0),
            3,
            "1000 of a 16-bit output range is nearly black"
        );
    }

    #[test]
    fn a_voi_lut_descriptor_first_mapped_is_signed_ss() {
        // (0028,3002) first-mapped is SS: -1 must select entry 0, not clamp an
        // unsigned 65535. Data [0, 255], first = -1: -1→0 (black), 0→255 (white).
        let mut ds = gray_image(2, 1, 8, &[255, 255], None, None);
        put_voi_lut(&mut ds, -1, &[0, 255]);
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.map(-1.0), 0, "-1 selects the first entry");
        assert_eq!(
            o.map(0.0),
            255,
            "0 selects the last entry (signed first-mapped)"
        );
    }

    #[test]
    fn a_modality_lut_replaces_the_rescale_slope_and_intercept() {
        // stored value 5 with a modality LUT mapping 5 → 200. A rescale
        // slope/intercept is also present and must be ignored; a window centred
        // on 200 then maps the 200 to mid grey.
        let mut ds = gray_image(1, 1, 8, &[5], Some(200.0), Some(400.0));
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "2"); // slope (ignored)
        ds.insert_str(Tag::RESCALE_INTERCEPT, Vr::Ds, "0"); // intercept
        put_modality_lut(&mut ds, 5, &[200]);

        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert!(o.modality_lut.is_some(), "modality LUT detected");
        assert_eq!(
            (o.rescale_slope, o.rescale_intercept),
            (1.0, 0.0),
            "rescale neutralised"
        );
        // modality LUT: 5 → 200, then window(200,400) → ~128 (mid grey)
        let mapped = o.map(5.0);
        assert!(
            mapped.abs_diff(128) <= 1,
            "200 through the window is mid grey: {mapped}"
        );
        // without the modality LUT the raw 5*2=10 would render near black
        assert!(
            mapped > 100,
            "the modality LUT, not rescale, drove the value"
        );
    }

    #[test]
    fn a_modality_lut_clamps_and_feeds_the_voi_stage() {
        // storing 8 maps through the modality LUT (first=8, data 200) → 200,
        // which is the VOI LUT's first entry (first=200, data [0, 255]) → black
        let mut ds = gray_image(1, 1, 8, &[8], None, None);
        put_modality_lut(&mut ds, 8, &[200]);
        put_voi_lut(&mut ds, 200, &[0, 255]);
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(
            o.modality_lut.as_ref().unwrap().map(8.0),
            200.0,
            "modality output"
        );
        assert_eq!(
            o.map(8.0),
            0,
            "modality output lands on the VOI LUT's first entry"
        );
    }

    #[test]
    fn xa_xrf_display_skips_the_modality_lut() {
        // An XA image with a modality LUT that would map 5→200. Display must
        // ignore it (Clunie guidance) and use the rescale slope/intercept.
        let mut ds = gray_image(1, 1, 8, &[5], Some(10.0), Some(1.0));
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.12.1"); // XA
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "3");
        ds.insert_str(Tag::RESCALE_INTERCEPT, Vr::Ds, "0");
        put_modality_lut(&mut ds, 5, &[200]);
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert!(
            o.modality_lut.is_none(),
            "XA display ignores the modality LUT"
        );
        assert_eq!(
            (o.rescale_slope, o.rescale_intercept),
            (3.0, 0.0),
            "rescale kept"
        );

        // The same dataset as a CT class does apply the modality LUT.
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        let ct = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert!(ct.modality_lut.is_some(), "CT applies the modality LUT");

        // The retired XA biplane class follows the same rule (L15).
        ds.insert_str(
            Tag::SOP_CLASS_UID,
            Vr::Ui,
            crate::uids::X_RAY_ANGIOGRAPHIC_BI_PLANE_IMAGE_STORAGE_RETIRED,
        );
        let biplane = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert!(
            biplane.modality_lut.is_none(),
            "the retired XA biplane class ignores the modality LUT"
        );
    }

    #[test]
    fn from_histogram_windows_the_central_percent() {
        // 10 distinct values 0..9 (one sample each). A 100% window covers the
        // full range; a tighter percent yields a strictly narrower window.
        let ds = gray_image(10, 1, 8, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], None, None);
        let full = GrayscaleRenderOptions::from_histogram(&ds, 0, 100).unwrap();
        let full_end = full.window_center + full.window_width / 2.0;
        let full_start = full.window_center - full.window_width / 2.0;
        assert!(
            full_start <= 0.0 && full_end >= 9.0,
            "100% covers the full range"
        );

        let narrow = GrayscaleRenderOptions::from_histogram(&ds, 0, 50).unwrap();
        assert!(
            narrow.window_width < full.window_width,
            "50% window (w={}) is narrower than 100% (w={})",
            narrow.window_width,
            full.window_width
        );
    }

    #[test]
    fn from_histogram_ignores_a_padding_spike() {
        // 9 padding zeros + the real cluster 100..104; with the padding bin
        // excluded the 100% window is the cluster itself (centre 102, width 4),
        // identical to the same data without the spike. Without trimming the 9
        // zeros would stretch the range to 0..104 (centre 52, width 104).
        let padded = gray_image(
            14,
            1,
            8,
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 100, 101, 102, 103, 104],
            None,
            None,
        );
        let mut padded = padded;
        padded.insert_value(Tag::PIXEL_PADDING_VALUE, 0u16);
        let clean = gray_image(5, 1, 8, &[100, 101, 102, 103, 104], None, None);

        let a = GrayscaleRenderOptions::from_histogram(&padded, 0, 100).unwrap();
        let b = GrayscaleRenderOptions::from_histogram(&clean, 0, 100).unwrap();
        assert_eq!(
            (a.window_center, a.window_width),
            (102.0, 4.0),
            "window is the real cluster, not 0..104"
        );
        assert_eq!(
            (a.window_center, a.window_width),
            (b.window_center, b.window_width),
            "padding spike does not change the derived window"
        );
    }

    #[test]
    fn invert_reverses_the_output() {
        let mut o = GrayscaleRenderOptions::from_window_level(40.0, 400.0);
        o.invert = true;
        assert_eq!(o.map(240.0), 0, "white becomes black when inverted");
        assert_eq!(o.map(-160.0), 255);
    }

    #[test]
    fn voilut_function_is_read_from_the_dataset() {
        // (0028,1056) SIGMOID must select the sigmoid window formula.
        let mut ds = gray_image(1, 1, 16, &[0], Some(40.0), Some(400.0));
        ds.insert_str(Tag::VOILUT_FUNCTION, Vr::Cs, "SIGMOID");
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.voi_lut_function, VoiFunction::Sigmoid);
        // value 140 = center + 100 → sigmoid ≈ 186 (linear-exact would be 191)
        assert_eq!(o.map(140.0), 186, "sigmoid formula applied from the tag");

        // LINEAR_EXACT is honoured too.
        let mut ds2 = gray_image(1, 1, 16, &[0], Some(40.0), Some(400.0));
        ds2.insert_str(Tag::VOILUT_FUNCTION, Vr::Cs, "LINEAR_EXACT");
        assert_eq!(
            GrayscaleRenderOptions::from_dataset(&ds2)
                .unwrap()
                .voi_lut_function,
            VoiFunction::LinearExact
        );

        // Absent tag → LINEAR.
        let ds3 = gray_image(1, 1, 16, &[0], Some(40.0), Some(400.0));
        assert_eq!(
            GrayscaleRenderOptions::from_dataset(&ds3)
                .unwrap()
                .voi_lut_function,
            VoiFunction::Linear
        );
    }

    #[test]
    fn rescale_is_applied_before_the_window() {
        let mut o = GrayscaleRenderOptions::from_window_level(40.0, 400.0);
        o.rescale_slope = 2.0;
        o.rescale_intercept = 10.0;
        // stored 15 → rescaled 40 → mid grey; fo-dicom truncates 127.8 to 127
        assert_eq!(o.map(15.0), 127);
    }

    #[test]
    fn a_sixteen_bit_frame_renders_to_a_bgra_image() {
        // 2x2 frame, stored values spanning the window centre 511 / width 1024.
        // LINEAR maps them to ((v-(511-0.5))/(1024-1)+0.5)*255, truncated like
        // fo-dicom's PrecalculatedLUT: 0→0, 255→63, 512→127, 1023→255. A
        // monotonic stub (identity, v>>8) cannot produce this exact gradient.
        let samples = [0u16, 255, 512, 1023];
        let ds = gray_image(2, 2, 16, &samples, Some(511.0), Some(1024.0));
        let image = render_grayscale_frame(&ds, 0).unwrap();
        assert_eq!((image.width(), image.height()), (2, 2));
        assert_eq!(image.as_bytes().len(), 2 * 2 * 4);
        assert_eq!(
            greys(&image),
            vec![0, 63, 127, 255],
            "each stored value maps to its documented grey"
        );
        // BGRA layout: grey in B/G/R, opaque alpha
        assert_eq!(&image.as_bytes()[4..8], &[63, 63, 63, 0xFF]);
    }

    /// Builds a 1-bit MONOCHROME2 frame from packed bytes (8 pixels per byte).
    fn single_bit_image(width: u16, height: u16, packed: &[u8]) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, height);
        ds.insert_value(Tag::COLUMNS, width);
        ds.insert_value(Tag::BITS_ALLOCATED, 1u16);
        ds.insert_value(Tag::BITS_STORED, 1u16);
        ds.insert_value(Tag::HIGH_BIT, 0u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(packed.to_vec())),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    fn greys(image: &RawImage) -> Vec<u8> {
        image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[0])
            .collect()
    }

    #[test]
    fn signed_stored_bits_are_sign_extended_in_the_window_lut() {
        // review #6: allocated 16, stored 12, high bit 11, signed -> 0x0FFF is -1.
        let mut ds = gray_image(1, 1, 16, &[0x0FFF], Some(0.0), Some(4096.0));
        ds.insert_value(Tag::BITS_STORED, 12u16);
        ds.insert_value(Tag::HIGH_BIT, 11u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 1u16);
        let image = render_frame(&ds, 0).unwrap();
        let grey = image.as_bytes()[0];
        assert!(
            grey.abs_diff(127) <= 1,
            "signed -1 maps near mid-grey, got {grey}"
        );
    }

    #[test]
    fn single_bit_frames_unpack_lsb_first_as_black_and_white() {
        // 2x2: four pixels in one byte, LSB first: 0b0000_0101 → pixels 1,0,1,0
        let image = render_frame(&single_bit_image(2, 2, &[0b0000_0101]), 0).unwrap();
        assert_eq!(
            greys(&image),
            vec![255, 0, 255, 0],
            "bit 1 is white, 0 is black"
        );
        // 8x1, byte 0b0000_0001: the first pixel is the least significant bit
        let image = render_frame(&single_bit_image(8, 1, &[0b0000_0001]), 0).unwrap();
        assert_eq!(greys(&image), vec![255, 0, 0, 0, 0, 0, 0, 0]);

        // 2x2, packed 0b0000_1001 read LSB-first: pixels 1,0,0,1
        let image = render_frame(&single_bit_image(2, 2, &[0b0000_1001]), 0).unwrap();
        assert_eq!(greys(&image), vec![255, 0, 0, 255]);

        // MONOCHROME1 flips the same bits: 1,0,0,1 → black,white,white,black
        let mut ds = single_bit_image(2, 2, &[0b0000_1001]);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME1");
        assert_eq!(greys(&render_frame(&ds, 0).unwrap()), vec![0, 255, 255, 0]);
    }

    #[test]
    fn multi_frame_single_bit_sc_uses_native_lsb_order() {
        // PS3.3 A.8.2.4 forbids a VOI LUT Module. Check stored values and
        // automatic rendering independently, with and without byte alignment.
        for (width, packed) in [(8u16, [0x01u8, 0x80]), (4, [0x21, 0])] {
            let mut ds = single_bit_image(width, 1, &packed);
            ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "2");
            ds.insert_str(
                Tag::SOP_CLASS_UID,
                Vr::Ui,
                crate::uids::MULTI_FRAME_SINGLE_BIT_SECONDARY_CAPTURE_IMAGE_STORAGE,
            );
            for frame in 0..2 {
                let mut expected = vec![0; width as usize];
                let index = match (frame, width) {
                    (0, _) => 0,
                    (_, 8) => 7,
                    _ => 1,
                };
                expected[index] = 1;
                let decoded = DecodedFrame::decode(&ds, frame).unwrap();
                let mut scratch = Vec::new();
                assert_eq!(
                    decoded
                        .reader()
                        .read_band(0, 1, &mut scratch)
                        .unwrap()
                        .bytes,
                    expected
                );
                expected[index] = 255;
                assert_eq!(greys(&render_frame(&ds, frame).unwrap()), expected);
                assert_eq!(
                    greys(&render_grayscale_frame(&ds, frame).unwrap()),
                    expected
                );
            }
        }
    }

    /// Builds a 32-bit MONOCHROME2 frame from raw `u32` sample bits (signed
    /// values are passed as their two's-complement `u32`).
    fn gray_image_32(
        width: u16,
        height: u16,
        signed: bool,
        samples: &[u32],
        center: f64,
        width_ds: f64,
    ) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, height);
        ds.insert_value(Tag::COLUMNS, width);
        ds.insert_value(Tag::BITS_ALLOCATED, 32u16);
        ds.insert_value(Tag::BITS_STORED, 32u16);
        ds.insert_value(Tag::HIGH_BIT, 31u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, if signed { 1u16 } else { 0u16 });
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, format!("{center}"));
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, format!("{width_ds}"));
        let mut bytes = Vec::new();
        for &s in samples {
            bytes.extend_from_slice(&s.to_ne_bytes());
        }
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes)),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    #[test]
    fn thirty_two_bit_grayscale_renders_through_the_window() {
        // window centre 1500 / width 3000 over 0,1000,2000,3000 → 0,85,170,255
        let ds = gray_image_32(2, 2, false, &[0, 1000, 2000, 3000], 1500.0, 3000.0);
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(greys(&image), vec![0, 85, 170, 255]);
    }

    #[test]
    fn signed_thirty_two_bit_grayscale_renders_negative_values() {
        // window centre 0 / width 2000 over -1000,-500,0,1000 → 0,63,127,255
        // (truncated, like fo-dicom's PrecalculatedLUT)
        let samples = [-1000i32, -500, 0, 1000].map(|v| v as u32);
        let ds = gray_image_32(2, 2, true, &samples, 0.0, 2000.0);
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(greys(&image), vec![0, 63, 127, 255]);
    }

    #[test]
    fn sixty_four_bit_grayscale_is_an_explicit_error() {
        let mut ds = gray_image_32(2, 2, false, &[0, 0, 0, 0], 1.0, 2.0);
        ds.insert_value(Tag::BITS_ALLOCATED, 64u16);
        ds.insert_value(Tag::BITS_STORED, 64u16);
        ds.insert_value(Tag::HIGH_BIT, 63u16);
        let err = render_frame(&ds, 0).unwrap_err();
        assert!(
            format!("{err}").contains("64-bit"),
            "error names 64-bit explicitly, got: {err}"
        );

        // also explicit when there is no window tag (the min/max derivation path)
        ds.remove(Tag::WINDOW_CENTER);
        ds.remove(Tag::WINDOW_WIDTH);
        let err = render_frame(&ds, 0).unwrap_err();
        assert!(
            format!("{err}").contains("64-bit"),
            "auto-window path also names 64-bit, got: {err}"
        );
    }

    #[test]
    fn rendered_image_encodes_to_a_well_formed_png() {
        let ds = gray_image(2, 2, 16, &[0, 255, 512, 1023], Some(511.0), Some(1024.0));
        let image = render_grayscale_frame(&ds, 0).unwrap();
        let png = image.to_png();
        // PNG signature
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        // first chunk is IHDR with our dimensions
        assert_eq!(&png[12..16], b"IHDR");
        let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        assert_eq!((width, height), (2, 2));
        // ends with IEND
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    #[test]
    fn from_dataset_reads_window_and_rescale() {
        let mut ds = gray_image(1, 1, 16, &[100], Some(40.0), Some(400.0));
        ds.insert_str(Tag::RESCALE_INTERCEPT, Vr::Ds, "-1024");
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "1");
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.window_center, 40.0);
        assert_eq!(o.window_width, 400.0);
        assert_eq!(o.rescale_intercept, -1024.0);
        assert_eq!(o.rescale_slope, 1.0);
    }

    #[test]
    fn a_dataset_without_a_window_falls_back_to_pixel_min_max() {
        // No WindowCenter/Width and no Smallest/Largest tags: priority 4 decodes
        // frame 0 and derives the window from the non-padding min/max (10..30).
        let ds = gray_image(3, 1, 8, &[10, 20, 30], None, None);
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.window_center, 20.0);
        assert_eq!(o.window_width, 20.0);
    }

    #[test]
    fn automatic_window_never_materializes_a_lazy_gray_frame() {
        use crate::model::buffer::ByteBuffer;
        use std::borrow::Cow;
        use std::io;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct CountingBuffer {
            pixels: Vec<u8>,
            reads: AtomicUsize,
        }

        impl ByteBuffer for CountingBuffer {
            fn size(&self) -> u64 {
                self.pixels.len() as u64
            }

            fn is_memory(&self) -> bool {
                false
            }

            fn data(&self) -> io::Result<Cow<'_, [u8]>> {
                self.reads.fetch_add(1, Ordering::Relaxed);
                Ok(Cow::Borrowed(&self.pixels))
            }

            fn get_byte_range(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                let start = usize::try_from(offset)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset"))?;
                let end = start
                    .checked_add(buf.len())
                    .filter(|end| *end <= self.pixels.len())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range"))?;
                buf.copy_from_slice(&self.pixels[start..end]);
                Ok(())
            }
        }

        let samples = [0x8000, 0xfff0, 0x0000, 0x0070];
        let mut ds = gray_image(4, 1, 16, &samples, None, None);
        ds.insert_value(Tag::BITS_STORED, 12u16);
        ds.insert_value(Tag::HIGH_BIT, 15u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 1u16);
        ds.insert_value(Tag::PIXEL_PADDING_VALUE, -2048i16);
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "-2");
        ds.insert_str(Tag::RESCALE_INTERCEPT, Vr::Ds, "10");

        let window = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!((window.window_center, window.window_width), (4.0, 16.0));
        let expected: Vec<u8> = [-2048.0, -1.0, 0.0, 7.0]
            .into_iter()
            .flat_map(|value| [window.map(value), window.map(value), window.map(value), 255])
            .collect();
        let buffer = Arc::new(CountingBuffer {
            pixels: samples.into_iter().flat_map(u16::to_ne_bytes).collect(),
            reads: AtomicUsize::new(0),
        });
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(Tag::PIXEL_DATA, Vr::Ow, buffer.clone()),
        ));

        assert_eq!(render_grayscale_frame(&ds, 0).unwrap().as_bytes(), expected);
        assert_eq!(
            buffer.reads.load(Ordering::Relaxed),
            0,
            "the band path reads ranges, never the whole buffer"
        );

        let image = DicomImage::from_dataset(&ds).unwrap();
        assert_eq!(image.render().unwrap().as_bytes(), expected);
        assert_eq!(
            buffer.reads.load(Ordering::Relaxed),
            0,
            "a second render still never materializes the frame"
        );
    }

    #[test]
    fn from_min_max_filters_the_pixel_padding_value() {
        // Padding value 200 must be excluded, leaving 10..30 → centre 20, width 20.
        let mut ds = gray_image(4, 1, 8, &[10, 20, 30, 200], None, None);
        ds.insert_value(Tag::PIXEL_PADDING_VALUE, 200u16);
        let o = GrayscaleRenderOptions::from_min_max(&ds, 0).unwrap();
        assert_eq!(o.window_center, 20.0);
        assert_eq!(o.window_width, 20.0);
    }

    #[test]
    fn from_min_max_filters_the_whole_pixel_padding_range() {
        // PS3.3 C.7.6.3.1.2.3: with a range limit the padding is the whole
        // inclusive range, so 10 and 20 are excluded and only 0 remains.
        let mut ds = gray_image(3, 1, 8, &[0, 10, 20], None, None);
        ds.insert_value(Tag::PIXEL_PADDING_VALUE, 10u16);
        ds.insert_value(Tag::PIXEL_PADDING_RANGE_LIMIT, 20u16);
        let o = GrayscaleRenderOptions::from_min_max(&ds, 0).unwrap();
        assert_eq!(o.window_center, 0.0);
        assert_eq!(o.window_width, 1.0);
    }

    #[test]
    fn from_histogram_clears_the_whole_pixel_padding_range() {
        // 200..=210 is padding: clearing only the value 200 would leave the
        // 201..=210 spike and stretch the window to 100..=210.
        let mut samples = vec![100u16; 100];
        samples.extend(200..=210u16);
        let mut ds = gray_image(samples.len() as u16, 1, 8, &samples, None, None);
        ds.insert_value(Tag::PIXEL_PADDING_VALUE, 200u16);
        ds.insert_value(Tag::PIXEL_PADDING_RANGE_LIMIT, 210u16);
        let o = GrayscaleRenderOptions::from_histogram(&ds, 0, 100).unwrap();
        assert_eq!(o.window_center, 100.0);
        assert_eq!(o.window_width, 1.0);
    }

    #[test]
    fn from_min_max_streams_a_known_sixteen_bit_frame_window() {
        //: the min/max window is derived without materialising a Vec<f64>.
        // Known samples 7..65535 → centre (7+65535)/2 = 32771, width 65528.
        let samples = [7u16, 100, 4096, 40000, 65535];
        let ds = gray_image(5, 1, 16, &samples, None, None);
        let o = GrayscaleRenderOptions::from_min_max(&ds, 0).unwrap();
        assert_eq!(o.window_center, 32771.0);
        assert_eq!(o.window_width, 65528.0);
    }

    #[test]
    fn high_bit_normalisation_drives_the_derived_min_max_window() {
        // 16/12/15: raw 0x0100 and 0x0F00 are stored values 16 and 240 (shift
        // right 4). The min/max derivation must see the normalised values, so
        // centre (16+240)/2=128 and width 224 — not the raw 256..3840 range.
        let mut ds = gray_image(2, 1, 16, &[0x0100, 0x0F00], None, None);
        ds.insert_value(Tag::BITS_STORED, 12u16);
        ds.insert_value(Tag::HIGH_BIT, 15u16);
        let o = GrayscaleRenderOptions::from_min_max(&ds, 0).unwrap();
        assert_eq!(
            (o.window_center, o.window_width),
            (128.0, 224.0),
            "window is derived from normalised samples"
        );
    }

    /// Wraps one window pair per frame in a PerFrameFunctionalGroupsSequence,
    /// each item holding a FrameVOILUTSequence (0028,9132) with WC/WW.
    fn put_per_frame_windows(ds: &mut Dataset, windows: &[(f64, f64)]) {
        let per = ds.insert_sequence(crate::model::dataset::PER_FRAME_FUNCTIONAL_GROUPS);
        for &(center, width) in windows {
            let mut fg = Dataset::new();
            {
                let vois = fg.insert_sequence(Tag::FRAME_VOILUT_SEQUENCE);
                let mut item = Dataset::new();
                item.insert_str(Tag::WINDOW_CENTER, Vr::Ds, format!("{center}"));
                item.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, format!("{width}"));
                vois.push(item);
            }
            per.push(fg);
        }
    }

    #[test]
    fn a_per_frame_functional_group_window_is_used() {
        // No top-level WindowCenter/Width; each frame carries its own window.
        let mut ds = gray_image(2, 2, 8, &[10, 20, 30, 40], None, None);
        put_per_frame_windows(&mut ds, &[(100.0, 50.0), (200.0, 20.0)]);

        let pair0 = GrayscaleRenderOptions::from_functional_window_level(&ds, 0).unwrap();
        assert_eq!(
            pair0,
            (100.0, 50.0),
            "frame 0 window from its functional group"
        );
        let pair1 = GrayscaleRenderOptions::from_functional_window_level(&ds, 1).unwrap();
        assert_eq!(
            pair1,
            (200.0, 20.0),
            "frame 1 window from its functional group"
        );

        // priority: from_dataset_frame picks the per-frame window over min/max
        let o = GrayscaleRenderOptions::from_dataset_frame(&ds, 1).unwrap();
        assert_eq!((o.window_center, o.window_width), (200.0, 20.0));
    }

    #[test]
    fn per_frame_voi_lut_sequence_is_used_when_top_level_absent() {
        // PR-NV-1: an enhanced multi-frame per-frame (0028,9132) item can nest
        // its own (0028,3010) VOI LUT Sequence; it must drive the VOI stage.
        let mut ds = gray_image(1, 1, 8, &[1], None, None);
        {
            let per = ds.insert_sequence(crate::model::dataset::PER_FRAME_FUNCTIONAL_GROUPS);
            let mut fg = Dataset::new();
            let mut lut_item = Dataset::new();
            let mut desc = Vec::new();
            desc.extend_from_slice(&2u16.to_ne_bytes()); // 2 entries
            desc.extend_from_slice(&0u16.to_ne_bytes()); // first mapped 0
            desc.extend_from_slice(&8u16.to_ne_bytes()); // 8 bits per entry
            lut_item.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::LUT_DESCRIPTOR,
                    Vr::Us,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(desc)),
                ),
            ));
            lut_item.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::LUT_DATA,
                    Vr::Ow,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![10u8, 200])),
                ),
            ));
            let mut holder = Dataset::new();
            holder.insert_sequence(Tag::VOILUT_SEQUENCE).push(lut_item);
            fg.insert_sequence(Tag::FRAME_VOILUT_SEQUENCE).push(holder);
            per.push(fg);
        }

        let options = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert!(options.use_voi_lut, "per-frame LUT enables the VOI stage");
        let lut = options.voi_lut.as_ref().expect("per-frame VOI LUT parsed");
        assert_eq!(lut.table.at(0.0), Some(10));
        assert_eq!(lut.table.at(1.0), Some(200));
    }

    #[test]
    fn per_frame_functional_window_renders_each_frame_differently() {
        // Two frames with the SAME stored value (100) but each carrying its own
        // window: only a per-frame end-to-end render can honour that.
        let mut ds = gray_image(1, 1, 8, &[100, 100], None, None);
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "2"); // NumberOfFrames
        put_per_frame_windows(&mut ds, &[(100.0, 2.0), (0.0, 400.0)]);
        let f0 = render_frame(&ds, 0).unwrap();
        let f1 = render_frame(&ds, 1).unwrap();
        assert_eq!(f0.as_bytes()[0], 255, "frame 0 tight window → white");
        assert_eq!(
            f1.as_bytes()[0],
            191,
            "frame 1 wide window → mid grey (truncated)"
        );
    }

    #[test]
    fn histogram_window_applies_the_rescale_slope() {
        // PR-03: window bounds come from the stored histogram; they must be
        // mapped through the rescale before center/width are derived.
        let mut ds = gray_image(4, 1, 8, &[0, 25, 50, 100], None, None);
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "2");
        let options = GrayscaleRenderOptions::from_histogram(&ds, 0, 100).unwrap();
        assert_eq!(options.window_center, 100.0);
        assert_eq!(options.window_width, 200.0);
    }

    #[test]
    fn bit_range_window_applies_the_rescale_slope() {
        // PR-04: stored bit range 0..255, slope 2 -> window 0..510.
        let mut ds = gray_image(1, 1, 8, &[0], None, None);
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "2");
        let options = GrayscaleRenderOptions::from_bit_range(&ds).unwrap();
        assert_eq!(options.window_center, 255.0);
        assert_eq!(options.window_width, 510.0);
    }

    #[test]
    fn functional_window_errors_when_absent() {
        // no functional groups at all → error (caller falls back to min/max)
        let ds = gray_image(2, 1, 8, &[10, 20], None, None);
        assert!(GrayscaleRenderOptions::from_functional_window_level(&ds, 0).is_err());
    }

    /// Puts a per-frame Pixel Value Transformation Sequence `(0028,9145)` with
    /// `(slope, intercept)` pairs into each frame's functional group.
    fn put_per_frame_rescale(ds: &mut Dataset, pairs: &[(f64, f64)]) {
        let per = ds.insert_sequence(crate::model::dataset::PER_FRAME_FUNCTIONAL_GROUPS);
        for &(slope, intercept) in pairs {
            let mut fg = Dataset::new();
            {
                let transformations = fg.insert_sequence(Tag::PIXEL_VALUE_TRANSFORMATION_SEQUENCE);
                let mut item = Dataset::new();
                item.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, format!("{slope}"));
                item.insert_str(Tag::RESCALE_INTERCEPT, Vr::Ds, format!("{intercept}"));
                transformations.push(item);
            }
            per.push(fg);
        }
    }

    #[test]
    fn per_frame_pixel_value_transformation_drives_the_rescale() {
        // Enhanced multi-frame: the window is physical, the rescale is per frame
        // in (0028,9145), and the top level has none (fo-dicom H4).
        let mut ds = gray_image(1, 2, 16, &[1524, 2524], Some(500.0), Some(1000.0));
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "2");
        put_per_frame_rescale(&mut ds, &[(1.0, -1024.0), (2.0, 0.0)]);

        let frame0 = GrayscaleRenderOptions::from_dataset_frame(&ds, 0).unwrap();
        assert_eq!(frame0.rescale_slope, 1.0);
        assert_eq!(frame0.rescale_intercept, -1024.0);
        // stored 1524 → physical 500 = window centre → mid grey, not clipped white
        assert_eq!(frame0.map(1524.0), 127);

        let frame1 = GrayscaleRenderOptions::from_dataset_frame(&ds, 1).unwrap();
        assert_eq!(frame1.rescale_slope, 2.0);
        assert_eq!(frame1.rescale_intercept, 0.0);
        // stored 2524 → physical 5048, above the window → white
        assert_eq!(frame1.map(2524.0), 255);
    }

    #[test]
    fn sub_one_window_width_is_used_instead_of_falling_through() {
        // PR-C-02: a positive width below 1 is a real window (rendered with
        // LINEAR_EXACT), not a reason to fall back to Smallest/Largest.
        let mut ds = gray_image(2, 1, 8, &[0, 100], Some(100.0), Some(0.5));
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, 0u16);
        ds.insert_value(Tag::LARGEST_IMAGE_PIXEL_VALUE, 255u16);
        let options = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(options.window_width, 0.5, "the sub-1 width is adopted");
        assert_eq!(options.window_center, 100.0);
        // and the render maps through it: stored 0 is far below the window → black
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(image.as_bytes()[0], 0);
    }

    #[test]
    fn from_bit_range_covers_the_stored_range() {
        // 8-bit unsigned: full range [0, 255] → centre 127.5, width 255.
        let ds = gray_image(1, 1, 8, &[0], None, None);
        let o = GrayscaleRenderOptions::from_bit_range(&ds).unwrap();
        assert_eq!(o.window_center, 127.5);
        assert_eq!(o.window_width, 255.0);

        // 16-bit signed: [-32768, 32767] → centre -0.5, width 65535.
        let mut ds = gray_image(1, 1, 16, &[0], None, None);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 1u16); // PixelRepresentation signed
        let o = GrayscaleRenderOptions::from_bit_range(&ds).unwrap();
        assert_eq!(o.window_center, -0.5);
        assert_eq!(o.window_width, 65535.0);
    }

    #[test]
    fn from_bit_range_converts_the_range_through_rescale() {
        // fo-dicom FromBitRange (GrayscaleRenderOptions.cs:446-472): the bit
        // range is mapped to physical values before the window is set.
        let mut ds = gray_image(1, 1, 16, &[0], None, None);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 1u16);
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "1");
        ds.insert_str(Tag::RESCALE_INTERCEPT, Vr::Ds, "-1024");
        let o = GrayscaleRenderOptions::from_bit_range(&ds).unwrap();
        // [-32768, 32767] - 1024 → centre -1024.5, width 65535
        assert_eq!(o.window_center, -1024.5);
        assert_eq!(o.window_width, 65535.0);
        assert_eq!((o.rescale_slope, o.rescale_intercept), (1.0, -1024.0));
    }

    #[test]
    fn voi_lut_index_truncates_fractional_input() {
        // PR-05: fo-dicom/pydicom cast (int)(value - first), i.e. truncate.
        let mut ds = gray_image(1, 1, 8, &[0], None, None);
        put_voi_lut_raw(&mut ds, 3, 0, 8, Vr::Ow, &[10, 20, 30]);
        let item = &ds.try_get_sequence(Tag::VOILUT_SEQUENCE).unwrap().items()[0];
        let table = super::LutTable::from_item(item).unwrap();
        assert_eq!(table.at(0.7), Some(10), "0.7 truncates to entry 0");
        assert_eq!(table.at(1.9), Some(20), "1.9 truncates to entry 1");
    }

    #[test]
    fn voi_lut_entry_width_follows_descriptor_not_length() {
        // PR-12: a 16-bit descriptor with only `count` bytes is truncated and
        // must be rejected instead of silently read as 8-bit low bytes.
        let mut ds = gray_image(1, 1, 8, &[0], None, None);
        put_voi_lut_raw(&mut ds, 3, 0, 16, Vr::Ow, &[1, 2, 3]);
        let item = &ds.try_get_sequence(Tag::VOILUT_SEQUENCE).unwrap().items()[0];
        assert!(super::LutTable::from_item(item).is_none());

        // An 8-bit descriptor with two bytes per entry reads the low byte.
        let mut ds = gray_image(1, 1, 8, &[0], None, None);
        put_voi_lut_raw(&mut ds, 2, 0, 8, Vr::Ow, &[5, 0, 6, 0]);
        let item = &ds.try_get_sequence(Tag::VOILUT_SEQUENCE).unwrap().items()[0];
        let table = super::LutTable::from_item(item).unwrap();
        assert_eq!(table.at(0.0), Some(5));
        assert_eq!(table.at(1.0), Some(6));
    }

    #[test]
    fn voi_lut_8_bit_entries_are_display_bytes() {
        // Two entries differing by 1 used to re-window through (width - 1) and
        // divide by zero. PS3.3 C.11.2.1.1 puts an 8-bit table's output directly
        // in 0..255, so each entry is already a display byte.
        let mut ds = gray_image(1, 1, 8, &[0], None, None);
        put_voi_lut(&mut ds, 0, &[10, 11]);
        let item = &ds.try_get_sequence(Tag::VOILUT_SEQUENCE).unwrap().items()[0];
        let table = super::LutTable::from_item(item).unwrap();
        assert_eq!(table.map_byte(0.0), 10);
        assert_eq!(table.map_byte(1.0), 11);
    }

    #[test]
    fn bit_range_clamp_bounds_the_min_max_window() {
        let unsigned = BitDepth::new(16, 12, 11, false);
        assert_eq!(
            super::clamp_min_max_to_depth(-5.0, 9000.0, &unsigned),
            (0.0, 4095.0)
        );
        let signed = BitDepth::new(16, 12, 11, true);
        assert_eq!(
            super::clamp_min_max_to_depth(-9000.0, 9000.0, &signed),
            (-2048.0, 2047.0)
        );
    }

    #[test]
    fn from_image_pixel_value_tags_uses_smallest_and_largest() {
        let mut ds = gray_image(1, 1, 16, &[0], None, None);
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, 0u16); // SmallestImagePixelValue
        ds.insert_value(Tag::LARGEST_IMAGE_PIXEL_VALUE, 1000u16); // LargestImagePixelValue
        let o = GrayscaleRenderOptions::from_image_pixel_value_tags(&ds).unwrap();
        assert_eq!(o.window_center, 500.0);
        assert_eq!(o.window_width, 1000.0);

        // PR-C-05: the stored range is converted to physical units through rescale.
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "2");
        let o = GrayscaleRenderOptions::from_image_pixel_value_tags(&ds).unwrap();
        assert_eq!(o.window_center, 1000.0);
        assert_eq!(o.window_width, 2000.0);

        // PR-C-05: a non-increasing range is not a window.
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, 1000u16);
        ds.insert_value(Tag::LARGEST_IMAGE_PIXEL_VALUE, 0u16);
        assert!(GrayscaleRenderOptions::from_image_pixel_value_tags(&ds).is_err());

        // absent tags → error
        let bare = gray_image(1, 1, 8, &[0], None, None);
        assert!(GrayscaleRenderOptions::from_image_pixel_value_tags(&bare).is_err());
    }

    #[test]
    fn window_from_pixel_value_range_requires_an_increasing_physical_range() {
        // PR-C-05: smallest >= largest must not produce a window.
        let mut ds = gray_image(1, 1, 8, &[0], None, None);
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, 200u16);
        ds.insert_value(Tag::LARGEST_IMAGE_PIXEL_VALUE, 100u16);
        assert!(super::window_from_pixel_value_range(&ds, 1.0, 0.0).is_none());

        // A slope ≠ 1 scales both bounds into the map() domain.
        let mut ds = gray_image(1, 1, 16, &[0], None, None);
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, 100u16);
        ds.insert_value(Tag::LARGEST_IMAGE_PIXEL_VALUE, 200u16);
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "3");
        ds.insert_str(Tag::RESCALE_INTERCEPT, Vr::Ds, "-10");
        let (center, width) = super::window_from_pixel_value_range(&ds, 3.0, -10.0).unwrap();
        // stored [100,200] → physical [290,590]: centre 440, width 300
        assert_eq!(center, 440.0);
        assert_eq!(width, 300.0);
    }

    #[test]
    fn missing_high_bit_renders_a_ramp_not_bit_zero_parity() {
        // PR-01: (0028,0102) is Type 1, but real legacy files omit it. The
        // high-bit fallback must be BitsStored-1, not 0, or normalize() masks
        // every sample to its least-significant bit.
        let mut ds = gray_image(4, 1, 8, &[0, 64, 128, 255], None, None);
        ds.remove(Tag::HIGH_BIT);
        let image = render_frame(&ds, 0).unwrap();
        let gray: Vec<u8> = (0..4).map(|i| image.as_bytes()[i * 4]).collect();
        assert_eq!(
            gray,
            vec![0, 64, 128, 255],
            "each sample keeps its full stored value instead of collapsing to bit 0"
        );
    }

    #[test]
    fn grayscale_normalises_high_bit_padding_before_windowing() {
        // 12-bit values stored left-aligned in a 16-bit word (bits_allocated=16,
        // bits_stored=12, high_bit=15). Stored 0x7FF0 must normalise to 2047 and
        // map to mid grey through a [0..4095] window.
        let mut ds = gray_image(1, 1, 16, &[0x7FF0], None, None);
        ds.insert_value(Tag::BITS_STORED, 12u16); // BitsStored
        ds.insert_value(Tag::HIGH_BIT, 15u16); // HighBit
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "2047.5"); // centre of 12-bit range
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "4095"); // full 12-bit width
        let image = render_frame(&ds, 0).unwrap();
        let g = image.as_bytes()[0];
        assert!(
            g.abs_diff(128) <= 1,
            "0x7FF0 normalises to 2047 → mid grey: {g}"
        );
    }

    #[test]
    fn malformed_bits_stored_is_clamped_to_bits_allocated() {
        // PR-C-09: BitsStored 9 on 8-bit signed data must clamp to 8 so 0xFF
        // sign-extends to -1 (black), not read as +255 (white).
        let mut ds = gray_image(1, 1, 8, &[255], Some(127.5), Some(255.0));
        ds.insert_value(Tag::BITS_STORED, 9u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 1u16);
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(
            image.as_bytes()[0],
            0,
            "0xFF is -1 under an 8-bit signed depth"
        );
    }

    #[test]
    fn crc32_matches_the_known_check_value() {
        // CRC-32 of "123456789" is 0xCBF43926 (the standard check value)
        let mut crc = Crc32::new();
        crc.update(b"123456789");
        assert_eq!(crc.finish(), 0xCBF4_3926);
    }

    fn color_image(
        pi: &str,
        samples_per_pixel: u16,
        bits: u16,
        samples: &[u16],
        planar: u16,
    ) -> Dataset {
        let count = (samples.len() / samples_per_pixel.max(1) as usize) as u16;
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, samples_per_pixel);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, pi);
        // square-ish frames for the test sizes used below
        ds.insert_value(Tag::ROWS, 1u16);
        ds.insert_value(Tag::COLUMNS, count);
        ds.insert_value(Tag::BITS_ALLOCATED, bits);
        ds.insert_value(Tag::BITS_STORED, bits);
        ds.insert_value(Tag::HIGH_BIT, bits - 1);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        if samples_per_pixel > 1 {
            ds.insert_value(Tag::PLANAR_CONFIGURATION, planar);
        }
        let mut bytes = Vec::new();
        for &s in samples {
            if bits == 8 {
                bytes.push(s as u8);
            } else {
                bytes.extend_from_slice(&s.to_ne_bytes());
            }
        }
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes)),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    #[test]
    fn an_rgb_frame_renders_interleaved_colour() {
        // 2 pixels: red (255,0,0) and green (0,255,0), interleaved RGB, 8-bit
        let ds = color_image("RGB", 3, 8, &[255, 0, 0, 0, 255, 0], 0);
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(image.width(), 2);
        let b = image.as_bytes();
        // first pixel BGRA = (0,0,255,255) = red
        assert_eq!(&b[0..4], &[0, 0, 255, 255]);
        // second pixel = green (0,255,0)
        assert_eq!(&b[4..8], &[0, 255, 0, 255]);
    }

    #[test]
    fn a_planar_rgb_frame_renders_the_same_as_interleaved() {
        // same two pixels, planar configuration 1: R plane, G plane, B plane
        let ds = color_image("RGB", 3, 8, &[255, 0, 0, 255, 0, 0], 1);
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        assert_eq!(&b[0..4], &[0, 0, 255, 255], "pixel 0 is red");
        assert_eq!(&b[4..8], &[0, 255, 0, 255], "pixel 1 is green");
    }

    #[test]
    fn a_ybr_full_frame_converts_to_rgb() {
        // neutral: Y=128, Cb=128, Cr=128 → mid grey
        let ds = color_image("YBR_FULL", 3, 8, &[128, 128, 128], 0);
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        assert_eq!(&b[0..4], &[128, 128, 128, 0xFF], "neutral YCbCr is grey");

        // pure red in the full-range model: Y=76, Cb=85, Cr=255
        let ds = color_image("YBR_FULL", 3, 8, &[76, 85, 255], 0);
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        assert!(
            b[2] > 240 && b[1] < 16 && b[0] < 16,
            "red-ish BGRA: {:?}",
            &b[0..4]
        );
    }

    #[test]
    fn the_ycbcr_helpers_convert_neutral_and_extreme_samples() {
        assert_eq!(ybr_full_to_rgb(128.0, 128.0, 128.0), (128, 128, 128));
        assert_eq!(ybr_full_to_rgb(0.0, 128.0, 128.0), (0, 0, 0));
        assert_eq!(ybr_full_to_rgb(255.0, 128.0, 128.0), (255, 255, 255));

        // partial range: Y=16 is black, Y=235 is white, neutral chroma
        assert_eq!(ybr_partial_to_rgb(16.0, 128.0, 128.0), (0, 0, 0));
        assert_eq!(ybr_partial_to_rgb(235.0, 128.0, 128.0), (255, 255, 255));
        let (r, g, b) = ybr_partial_to_rgb(126.0, 128.0, 128.0);
        assert!(
            r == g && g == b,
            "neutral partial chroma stays grey: {r},{g},{b}"
        );
    }

    /// Builds a `width`×`height` 8-bit YBR_FULL frame with explicit stored order.
    fn ybr_full_image(width: u16, height: u16, planar: u16, samples: &[u8]) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 3u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "YBR_FULL");
        ds.insert_value(Tag::ROWS, height);
        ds.insert_value(Tag::COLUMNS, width);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_value(Tag::PLANAR_CONFIGURATION, planar);
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(samples.to_vec())),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    #[test]
    fn an_encapsulated_image_decodes_lazily_and_caches_the_frame() {
        // B1: construction resolves structure only; the pixel decode happens on
        // the first render and the frame is then cached.
        use crate::model::transfer_syntax::syntaxes;
        use crate::pixel::codec::{Codec, CodecRegistry};
        use std::sync::atomic::{AtomicUsize, Ordering};

        static DECODES: AtomicUsize = AtomicUsize::new(0);

        struct CountingCodec;
        impl Codec for CountingCodec {
            fn name(&self) -> &str {
                "counting"
            }
            fn transfer_syntax(&self) -> &'static crate::model::transfer_syntax::TransferSyntax {
                &syntaxes::RLE_LOSSLESS
            }
            fn encode(
                &self,
                _src: &crate::pixel::PixelDataRef<'_>,
                _dst: &mut crate::pixel::PixelData<'_>,
                _params: &crate::pixel::codec::CodecParams,
            ) -> Result<(), Error> {
                Err(Error::other("the counting codec only decodes"))
            }
            fn decode(
                &self,
                src: &crate::pixel::PixelDataRef<'_>,
                dst: &mut crate::pixel::PixelData<'_>,
                _params: &crate::pixel::codec::CodecParams,
            ) -> Result<(), Error> {
                DECODES.fetch_add(1, Ordering::SeqCst);
                let ds = dst.dataset_mut();
                ds.insert_value(Tag::ROWS, src.height());
                ds.insert_value(Tag::COLUMNS, src.width());
                ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
                ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
                ds.insert_value(Tag::BITS_STORED, 8u16);
                ds.insert_value(Tag::HIGH_BIT, 7u16);
                ds.insert_value(Tag::PLANAR_CONFIGURATION, 0u16);
                ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
                ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
                for _ in 0..src.number_of_frames() {
                    dst.add_frame([10, 20, 30, 40])?;
                }
                Ok(())
            }
        }

        struct CountingRegistry;
        impl CodecRegistry for CountingRegistry {
            fn has_codec(&self, syntax: &crate::model::transfer_syntax::TransferSyntax) -> bool {
                syntax.uid() == syntaxes::RLE_LOSSLESS.uid()
            }
            fn can_transcode(
                &self,
                from: &crate::model::transfer_syntax::TransferSyntax,
                to: &crate::model::transfer_syntax::TransferSyntax,
            ) -> bool {
                (!from.is_encapsulated() || self.has_codec(from)) && !to.is_encapsulated()
            }
            fn get_codec(
                &self,
                syntax: &crate::model::transfer_syntax::TransferSyntax,
            ) -> Result<Arc<dyn Codec>, Error> {
                if !self.has_codec(syntax) {
                    return Err(Error::Codec(crate::error::CodecError::NotRegistered(
                        syntax.uid().to_string(),
                    )));
                }
                Ok(Arc::new(CountingCodec))
            }
        }

        let _guard = crate::pixel::codec::lock_registry();
        crate::pixel::codec::set_codec_registry(Arc::new(CountingRegistry));

        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, 2u16);
        ds.insert_value(Tag::COLUMNS, 2u16);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        // A Graphics overlay covering the second frame only (ImageFrameOrigin
        // is 1-based), so the frame the overlay is drawn on is observable.
        ds.insert_value(Tag::new(0x6000, 0x0010), 1u16);
        ds.insert_value(Tag::new(0x6000, 0x0011), 1u16);
        ds.insert_str(Tag::new(0x6000, 0x0040), Vr::Cs, "G");
        ds.insert_value(Tag::new(0x6000, 0x0051), 2u16);
        ds.insert_value_with_vr(Tag::new(0x6000, 0x3000), Vr::Ob, vec![1u8]);
        ds.set_transfer_syntax(syntaxes::RLE_LOSSLESS.clone());
        let mut pixel = crate::pixel::PixelData::create_new(&mut ds).unwrap();
        pixel.add_frame([1, 2, 3, 4]).unwrap();
        pixel.add_frame([5, 6, 7, 8]).unwrap();

        let mut image = DicomImage::from_dataset(&ds).expect("structure is valid");
        assert_eq!(
            DECODES.load(Ordering::SeqCst),
            0,
            "construction must not decode pixel data"
        );
        assert_eq!(image.width(), 2, "geometry is resolved at construction");

        let rendered = image.render_frame(0).unwrap();
        assert_eq!(rendered.width(), 2);
        assert_eq!(
            DECODES.load(Ordering::SeqCst),
            1,
            "the first render decodes"
        );

        image.render_frame(0).unwrap();
        assert_eq!(
            DECODES.load(Ordering::SeqCst),
            1,
            "a second render of the same frame reuses the cache"
        );

        // Overlays are selected by the requested frame, not by the isolated
        // decoded frame's index (which is always 0): the overlay covers frame 1
        // only, so frame 0 must stay clean and frame 1 must match the free
        // entry point that decodes and composites the same way.
        let first = image.render_frame(0).unwrap();
        let second = image.render_frame(1).unwrap();
        assert_eq!(
            DECODES.load(Ordering::SeqCst),
            2,
            "each distinct frame is decoded once"
        );
        assert_ne!(
            &first.as_bytes()[0..4],
            &second.as_bytes()[0..4],
            "the frame-1 overlay must not be drawn on frame 0"
        );
        // The free entry point decodes (and composites) the same way, so it is
        // the reference for the requested-frame mapping.
        let reference =
            crate::render::render_frame_with_overlays(&ds, 1, crate::render::DEFAULT_OVERLAY_COLOR)
                .unwrap();
        assert_eq!(
            second.as_bytes(),
            reference.as_bytes(),
            "the overlay must be composited for the requested frame"
        );

        // F10: cache policy and budget.
        let base = DECODES.load(Ordering::SeqCst);
        image.set_cache_policy(CachePolicy::None);
        image.render_frame(0).unwrap();
        assert_eq!(
            DECODES.load(Ordering::SeqCst),
            base + 1,
            "CachePolicy::None decodes on every render"
        );
        image.set_cache_policy(CachePolicy::AllFrames);
        image.render_frame(0).unwrap();
        assert_eq!(DECODES.load(Ordering::SeqCst), base + 2);
        image.render_frame(0).unwrap();
        assert_eq!(
            DECODES.load(Ordering::SeqCst),
            base + 2,
            "AllFrames reuses a decoded frame"
        );
        image.clear_cache();
        image.render_frame(1).unwrap();
        assert_eq!(DECODES.load(Ordering::SeqCst), base + 3);
        image.render_frame(1).unwrap();
        assert_eq!(
            DECODES.load(Ordering::SeqCst),
            base + 3,
            "the frame stays cached after clear_cache until it is decoded again"
        );
        image.set_cache_budget(0);
        image.render_frame(1).unwrap();
        assert_eq!(
            DECODES.load(Ordering::SeqCst),
            base + 4,
            "a zero budget disables caching"
        );

        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn multiframe_encapsulated_render_keeps_the_source_frame_metadata() {
        use crate::model::transfer_syntax::syntaxes;
        use crate::pixel::codec::{Codec, CodecParams, CodecRegistry};

        struct EchoCodec;
        impl Codec for EchoCodec {
            fn name(&self) -> &str {
                "echo"
            }
            fn transfer_syntax(&self) -> &'static crate::model::transfer_syntax::TransferSyntax {
                &syntaxes::JPEG_PROCESS_1
            }
            fn encode(
                &self,
                src: &crate::pixel::PixelDataRef<'_>,
                dst: &mut crate::pixel::PixelData<'_>,
                _params: &CodecParams,
            ) -> Result<(), Error> {
                for index in 0..src.number_of_frames() {
                    dst.add_frame(src.get_frame(index)?.data()?.as_ref())?;
                }
                Ok(())
            }
            fn decode(
                &self,
                src: &crate::pixel::PixelDataRef<'_>,
                dst: &mut crate::pixel::PixelData<'_>,
                params: &CodecParams,
            ) -> Result<(), Error> {
                self.encode(src, dst, params)
            }
        }
        struct EchoRegistry;
        impl CodecRegistry for EchoRegistry {
            fn has_codec(&self, syntax: &crate::model::transfer_syntax::TransferSyntax) -> bool {
                syntax.uid() == syntaxes::JPEG_PROCESS_1.uid()
            }
            fn can_transcode(
                &self,
                from: &crate::model::transfer_syntax::TransferSyntax,
                to: &crate::model::transfer_syntax::TransferSyntax,
            ) -> bool {
                (!from.is_encapsulated() || self.has_codec(from))
                    && (!to.is_encapsulated() || self.has_codec(to))
            }
            fn get_codec(
                &self,
                syntax: &crate::model::transfer_syntax::TransferSyntax,
            ) -> Result<Arc<dyn Codec>, Error> {
                if self.has_codec(syntax) {
                    Ok(Arc::new(EchoCodec))
                } else {
                    Err(Error::Codec(crate::error::CodecError::NotRegistered(
                        syntax.uid().to_string(),
                    )))
                }
            }
        }

        let _guard = crate::pixel::codec::lock_registry();
        crate::pixel::codec::set_codec_registry(Arc::new(EchoRegistry));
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
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "5");
        ds.set_transfer_syntax(syntaxes::JPEG_PROCESS_1.clone());
        {
            let mut pixel = crate::pixel::PixelData::create_new(&mut ds).unwrap();
            for frame in 0..5u8 {
                pixel.add_frame(vec![frame * 50 + 10; 4]).unwrap();
            }
        }
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        image.set_frame(3);
        let rendered = image.render_with_info().unwrap();
        assert_eq!(rendered.info.frame, 3);
        assert_eq!(rendered.info.frames, 5);
        assert_eq!((rendered.width(), rendered.height()), (2, 2));
        let decoded = image.decode_frame(3).unwrap();
        assert_eq!(decoded.info().frame, 3);
        assert_eq!(decoded.info().frames, 5);
        crate::pixel::codec::reset_codec_registry();
    }

    #[test]
    fn ybr_with_four_samples_is_rejected() {
        // PS3.3 C.7.6.3.1.2: YBR is three-sample. With four samples the frame
        // length check still passes and the chroma reads reinterpret the extra
        // sample, returning a plausible but wrong image (docs).
        let samples = vec![128u8; 4 * 4 * 4];
        let mut ds = ybr_full_image(4, 4, 0, &samples);
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 4u16);
        let error = render_frame(&ds, 0).unwrap_err();
        assert!(
            error.to_string().contains("samples per pixel"),
            "expected a samples-per-pixel error: {error}"
        );
    }

    #[test]
    fn a_planar_ybr_full_frame_renders_like_the_interleaved_one() {
        // 2x2 pixels p0..p3 = (Y,Cb,Cr): (128,128,128), (100,150,200),
        // (200,100,50), (50,128,128). Planar = the three channel planes.
        let interleaved: &[u8] = &[128, 128, 128, 100, 150, 200, 200, 100, 50, 50, 128, 128];
        let planar: &[u8] = &[128, 100, 200, 50, 128, 150, 100, 128, 128, 200, 50, 128];
        let a = render_frame(&ybr_full_image(2, 2, 0, interleaved), 0).unwrap();
        let b = render_frame(&ybr_full_image(2, 2, 1, planar), 0).unwrap();
        assert_eq!(
            a.as_bytes(),
            b.as_bytes(),
            "planar 1 de-interleaves to the same pixels"
        );
        assert_eq!(
            &a.as_bytes()[0..4],
            &[128, 128, 128, 0xFF],
            "neutral YCbCr is grey"
        );
    }

    #[test]
    fn ybr_full_offset_tables_match_the_float_formula() {
        let offsets = YbrOffsets::full();
        let check = |y: u8, cb: u8, cr: u8| {
            let (r, g, b) = ybr_full_to_rgb(f64::from(y), f64::from(cb), f64::from(cr));
            let pixel = offsets.pixel(y, cb, cr);
            assert_eq!(
                (pixel[2], pixel[1], pixel[0]),
                (r, g, b),
                "y={y} cb={cb} cr={cr}"
            );
        };
        // exhaustive grey axis
        for value in 0..=255u8 {
            check(value, 128, 128);
        }
        // the rounding ties of the float model: 1.772 * ±125 is exactly ±221.5,
        // and -0.344136*50 - 0.714136*(-50) is exactly -18.5.
        for &(cb, cr) in &[(125u8, 128u8), (3u8, 128u8), (78u8, 178u8), (178u8, 78u8)] {
            for y in 0..=255u8 {
                check(y, cb, cr);
            }
        }
        // deterministic stride over the cube; the full sweep is #[ignore]d
        for y in (0..=255u8).step_by(5) {
            for cb in (0..=255u8).step_by(3) {
                for cr in (0..=255u8).step_by(7) {
                    check(y, cb, cr);
                }
            }
        }
    }

    #[test]
    fn ybr_partial_offset_tables_match_the_float_formula() {
        // The studio-range tables fold the 16-235 / 16-240 expansion into the
        // same offsets, so they must agree with `ybr_partial_to_rgb` exactly.
        let offsets = YbrOffsets::partial();
        for y in (0..=255u8).step_by(3) {
            for cb in (0..=255u8).step_by(5) {
                for cr in (0..=255u8).step_by(7) {
                    let (r, g, b) = ybr_partial_to_rgb(f64::from(y), f64::from(cb), f64::from(cr));
                    let pixel = offsets.pixel(y, cb, cr);
                    assert_eq!(
                        (pixel[2], pixel[1], pixel[0]),
                        (r, g, b),
                        "y={y} cb={cb} cr={cr}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_partial_422_frame_matches_the_float_formula() {
        // One Y1/Y2/Cb/Cr pair through the table kernel.
        let ds = ybr422_image("YBR_PARTIAL_422", 2, &[100, 140, 90, 180]);
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        for (index, y) in [100u8, 140].into_iter().enumerate() {
            let (r, g, bl) = ybr_partial_to_rgb(f64::from(y), 90.0, 180.0);
            let px = &b[index * 4..index * 4 + 4];
            assert_eq!((px[2], px[1], px[0]), (r, g, bl), "pixel {index}");
        }
    }

    #[test]
    fn a_partial_420_frame_matches_the_float_formula() {
        // 4x4 4:2:0: luma plane, then 2x2 Cb and Cr planes. Every pixel must be
        // the float formula applied to its own Y and its group's chroma.
        let (width, height) = (4usize, 4usize);
        let mut samples = Vec::new();
        for row in 0..height {
            for col in 0..width {
                samples.push((16 + row * 40 + col * 7) as u8);
            }
        }
        let cb_plane: Vec<u8> = (0..4u8).map(|i| 100 + i * 10).collect();
        let cr_plane: Vec<u8> = (0..4u8).map(|i| 150 - i * 10).collect();
        samples.extend_from_slice(&cb_plane);
        samples.extend_from_slice(&cr_plane);
        let ds = ybr420_image(width as u16, height as u16, &samples);
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        for row in 0..height {
            for col in 0..width {
                let y = samples[row * width + col];
                let chroma = (row / 2) * 2 + col / 2;
                let (r, g, bl) = ybr_partial_to_rgb(
                    f64::from(y),
                    f64::from(cb_plane[chroma]),
                    f64::from(cr_plane[chroma]),
                );
                let px = &b[(row * width + col) * 4..][..4];
                assert_eq!(
                    (px[2], px[1], px[0], px[3]),
                    (r, g, bl, 0xFF),
                    "row {row} col {col}"
                );
            }
        }
    }

    #[test]
    #[ignore = "exhaustive 256^3 YBR sweep; run with --release -- --ignored"]
    fn ybr_full_offset_tables_match_the_float_formula_for_every_sample() {
        let offsets = YbrOffsets::full();
        for y in 0..=255u8 {
            for cb in 0..=255u8 {
                for cr in 0..=255u8 {
                    let (r, g, b) = ybr_full_to_rgb(f64::from(y), f64::from(cb), f64::from(cr));
                    let pixel = offsets.pixel(y, cb, cr);
                    assert_eq!(
                        (pixel[2], pixel[1], pixel[0]),
                        (r, g, b),
                        "y={y} cb={cb} cr={cr}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_full_range_444_frame_matches_the_float_formula_for_every_chroma_pair() {
        // 256×256 interleaved 4:4:4: pixel (row, col) carries Cb = col and
        // Cr = row, so every one of the 65536 chroma pairs is exercised.
        let (width, height) = (256u16, 256u16);
        let mut samples = Vec::with_capacity(width as usize * height as usize * 3);
        for row in 0..height as usize {
            for col in 0..width as usize {
                let y = (row * 7 + col * 13) % 256;
                samples.extend_from_slice(&[y as u8, col as u8, row as u8]);
            }
        }
        let image = render_frame(&ybr_full_image(width, height, 0, &samples), 0).unwrap();
        let bytes = image.as_bytes();
        for row in 0..height as usize {
            for col in 0..width as usize {
                let index = row * width as usize + col;
                let (y, cb, cr) = (
                    samples[index * 3],
                    samples[index * 3 + 1],
                    samples[index * 3 + 2],
                );
                let (r, g, b) = ybr_full_to_rgb(f64::from(y), f64::from(cb), f64::from(cr));
                assert_eq!(
                    &bytes[index * 4..index * 4 + 4],
                    &[b, g, r, 0xFF],
                    "pixel {row},{col}"
                );
            }
        }
    }

    #[test]
    fn a_full_range_422_frame_matches_the_float_formula() {
        // 6×3, 4:2:2 groups [Y1, Y2, Cb, Cr]; the chroma values include 125,
        // whose B channel lands exactly on a rounding tie.
        let (width, height) = (6u16, 3u16);
        let cb_values = [0u8, 125, 128, 255];
        let cr_values = [255u8, 3, 178, 128, 78];
        let mut samples = Vec::new();
        for row in 0..height as usize {
            for pair in 0..width as usize / 2 {
                let y1 = ((row * 41 + pair * 17) % 256) as u8;
                let y2 = ((row * 71 + pair * 59 + 3) % 256) as u8;
                let cb = cb_values[(row + pair) % cb_values.len()];
                let cr = cr_values[(row * 2 + pair) % cr_values.len()];
                samples.extend_from_slice(&[y1, y2, cb, cr]);
            }
        }
        let image =
            render_frame(&ybr422_image_of("YBR_FULL_422", width, height, &samples), 0).unwrap();
        let bytes = image.as_bytes();
        let mut index = 0;
        for row in 0..height as usize {
            for pair in 0..width as usize / 2 {
                let group = &samples[(row * (width as usize / 2) + pair) * 4..][..4];
                for (half, &y) in group[..2].iter().enumerate() {
                    let (r, g, b) =
                        ybr_full_to_rgb(f64::from(y), f64::from(group[2]), f64::from(group[3]));
                    assert_eq!(
                        &bytes[index * 4..index * 4 + 4],
                        &[b, g, r, 0xFF],
                        "row {row} pair {pair} half {half}"
                    );
                    index += 1;
                }
            }
        }
    }

    #[test]
    fn a_sixteen_bit_full_range_frame_matches_the_float_formula() {
        // 22000 pixels of 16-bit samples (value << 8), enough to take the
        // 64 KiB raw→8-bit table branch (count * 3 >= 1 << 16); the u16 → u8
        // lookup feeds the same tables as the 8-bit path.
        let mut samples = Vec::new();
        for i in 0..22000u16 {
            let y = (((u32::from(i) * 37) % 256) << 8) as u16;
            let cb = (((u32::from(i) * 3) % 256) << 8) as u16;
            let cr = (((u32::from(i) * 5) % 256) << 8) as u16;
            samples.extend_from_slice(&[y, cb, cr]);
        }
        // all greys, including the 125/128 ties in 16-bit form
        for value in 0..=255u16 {
            samples.extend_from_slice(&[value << 8, 128 << 8, 128 << 8]);
        }
        let image = render_frame(&color_image("YBR_FULL", 3, 16, &samples, 0), 0).unwrap();
        let bytes = image.as_bytes();
        let count = samples.len() / 3;
        for i in 0..count {
            let (y, cb, cr) = (
                (samples[i * 3] >> 8) as u8,
                (samples[i * 3 + 1] >> 8) as u8,
                (samples[i * 3 + 2] >> 8) as u8,
            );
            let (r, g, b) = ybr_full_to_rgb(f64::from(y), f64::from(cb), f64::from(cr));
            assert_eq!(&bytes[i * 4..i * 4 + 4], &[b, g, r, 0xFF], "pixel {i}");
        }
    }

    #[test]
    fn a_sixteen_bit_full_range_422_frame_matches_the_float_formula() {
        // two pixel pairs of 16-bit samples, including the B-channel tie at
        // Cb = 3 (centred chroma -125) and an extreme Cb/Cr pair.
        let groups: [[u16; 4]; 2] = [
            [10 << 8, 200 << 8, 0, 255 << 8],
            [125 << 8, 128 << 8, 3 << 8, 128 << 8],
        ];
        let samples: Vec<u16> = groups.iter().flatten().copied().collect();
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_ne_bytes()).collect();
        let image = render_frame(&ybr422_image_bits("YBR_FULL_422", 4, 1, 16, &bytes), 0).unwrap();
        let mut index = 0;
        for group in groups {
            for y in [group[0], group[1]] {
                let (r, g, b) = ybr_full_to_rgb(
                    f64::from((y >> 8) as u8),
                    f64::from((group[2] >> 8) as u8),
                    f64::from((group[3] >> 8) as u8),
                );
                assert_eq!(
                    &image.as_bytes()[index * 4..index * 4 + 4],
                    &[b, g, r, 0xFF],
                    "pixel {index}"
                );
                index += 1;
            }
        }
    }

    #[test]
    fn a_sixteen_bit_planar_ybr_full_frame_matches_the_interleaved_one() {
        let interleaved: [u16; 6] = [128 << 8, 128 << 8, 128 << 8, 100 << 8, 150 << 8, 200 << 8];
        // the same two pixels as three channel planes: Y plane, Cb plane, Cr plane
        let planar: [u16; 6] = [128 << 8, 100 << 8, 128 << 8, 150 << 8, 128 << 8, 200 << 8];
        let interleaved_image =
            render_frame(&color_image("YBR_FULL", 3, 16, &interleaved, 0), 0).unwrap();
        let planar_image = render_frame(&color_image("YBR_FULL", 3, 16, &planar, 1), 0).unwrap();
        assert_eq!(
            interleaved_image.as_bytes(),
            planar_image.as_bytes(),
            "16-bit planar 1 de-interleaves to the same pixels"
        );
        let (r, g, b) = ybr_full_to_rgb(128.0, 128.0, 128.0);
        assert_eq!(&interleaved_image.as_bytes()[0..4], &[b, g, r, 0xFF]);
    }

    #[test]
    fn an_eight_bit_low_stored_ybr_frame_uses_the_shifted_samples() {
        // BitsStored 4 in 8 allocated: stored 15 is left-aligned to 240 by the
        // sample lookup, not used as 15.
        let mut ds = ybr_full_image(1, 1, 0, &[15, 8, 8]);
        ds.insert_value(Tag::BITS_STORED, 4u16);
        ds.insert_value(Tag::HIGH_BIT, 3u16);
        let image = render_frame(&ds, 0).unwrap();
        let (r, g, b) = ybr_full_to_rgb(240.0, 128.0, 128.0);
        assert_eq!(image.as_bytes(), &[b, g, r, 0xFF]);
    }

    /// Builds a 4:2:2 YBR image of `width`×1 with explicit stored bytes.
    fn ybr422_image(pi: &str, width: u16, bytes: &[u8]) -> Dataset {
        ybr422_image_of(pi, width, 1, bytes)
    }

    /// Builds a `width`×`height` 4:2:2 YBR image with explicit stored bytes.
    fn ybr422_image_of(pi: &str, width: u16, height: u16, bytes: &[u8]) -> Dataset {
        ybr422_image_bits(pi, width, height, 8, bytes)
    }

    /// Builds a `width`×`height` 4:2:2 YBR image of `bits` allocated per sample.
    fn ybr422_image_bits(pi: &str, width: u16, height: u16, bits: u16, bytes: &[u8]) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 3u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, pi);
        ds.insert_value(Tag::ROWS, height);
        ds.insert_value(Tag::COLUMNS, width);
        ds.insert_value(Tag::BITS_ALLOCATED, bits);
        ds.insert_value(Tag::BITS_STORED, bits);
        ds.insert_value(Tag::HIGH_BIT, bits - 1);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_value(Tag::PLANAR_CONFIGURATION, 0u16);
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes.to_vec())),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    /// Builds a native YBR_PARTIAL_420 image: Y plane (rows padded to an even
    /// width), then a ceil(cols/2) × ceil(rows/2) Cb plane and Cr plane.
    fn ybr420_image(width: u16, height: u16, bytes: &[u8]) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 3u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "YBR_PARTIAL_420");
        ds.insert_value(Tag::ROWS, height);
        ds.insert_value(Tag::COLUMNS, width);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_value(Tag::PLANAR_CONFIGURATION, 0u16);
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes.to_vec())),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    #[test]
    fn a_native_ybr_partial_420_frame_expands_2x2_chroma_groups() {
        // 2×2: Y plane [16,235 / 16,235] row-major, then neutral Cb=128, Cr=128.
        // Studio-range 16 → black and 235 → white, with no colour cast.
        let ds = ybr420_image(2, 2, &[16, 235, 16, 235, 128, 128]);
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        assert_eq!(&b[0..4], &[0, 0, 0, 0xFF], "top-left black");
        assert_eq!(&b[4..8], &[255, 255, 255, 0xFF], "top-right white");
        assert_eq!(&b[8..12], &[0, 0, 0, 0xFF], "bottom-left black");
        assert_eq!(&b[12..16], &[255, 255, 255, 0xFF], "bottom-right white");
    }

    #[test]
    fn a_planar_ybr_full_422_frame_is_rejected() {
        // PS3.3 / docs: YBR_FULL_422 is planar-configuration 0; planar 1 is an
        // error, not a different byte layout to guess at.
        let mut ds = ybr422_image("YBR_FULL_422", 2, &[76, 76, 85, 255]);
        ds.insert_value(Tag::PLANAR_CONFIGURATION, 1u16); // PlanarConfiguration = 1
        let err = render_frame(&ds, 0).unwrap_err();
        assert!(
            format!("{err}").to_lowercase().contains("planar"),
            "expected a planar error, got: {err}"
        );
    }

    #[test]
    fn a_ybr_full_422_frame_with_odd_width_is_rejected() {
        // PS3.3 C.7.6.3.1.2 Note 2 gives a 4:2:2 frame the length
        // Rows*Columns*2*bytes, but the stored layout is per-pixel-pair groups,
        // so an odd Columns has no defined byte layout; reject instead of
        // silently reading a short/misaligned frame.
        let ds = ybr422_image("YBR_FULL_422", 3, &[76, 76, 85, 255, 76, 0]);
        let err = render_frame(&ds, 0).unwrap_err();
        assert!(
            format!("{err}").to_lowercase().contains("even"),
            "expected an even-columns error, got: {err}"
        );
    }

    #[test]
    fn a_ybr_partial_422_frame_with_odd_width_is_rejected() {
        // The per-pair layout is the same for the studio-range 4:2:2 form, so the
        // odd-columns rejection must not be limited to YBR_FULL_422.
        let ds = ybr422_image("YBR_PARTIAL_422", 3, &[126, 126, 128, 128, 126, 0]);
        let err = render_frame(&ds, 0).unwrap_err();
        assert!(
            format!("{err}").to_lowercase().contains("even"),
            "expected an even-columns error, got: {err}"
        );
    }

    #[test]
    fn a_ybr_full_422_frame_expands_shared_chroma() {
        // 2 pixels share one CbCr pair: Y1=76, Y2=76, Cb=85, Cr=255 → both red
        let ds = ybr422_image("YBR_FULL_422", 2, &[76, 76, 85, 255]);
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(image.width(), 2);
        let b = image.as_bytes();
        for p in 0..2 {
            let px = &b[p * 4..p * 4 + 4];
            assert!(
                px[2] > 240 && px[1] < 16 && px[0] < 16,
                "pixel {p} red-ish: {px:?}"
            );
        }
    }

    #[test]
    fn a_ybr_partial_422_frame_expands_studio_range() {
        // studio-range neutral: Y=126, Cb=128, Cr=128 → ~mid grey after expansion
        let ds = ybr422_image("YBR_PARTIAL_422", 2, &[126, 126, 128, 128]);
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        let px = &b[0..4];
        assert!(
            px[0].abs_diff(128) <= 2 && px[1].abs_diff(128) <= 2 && px[2].abs_diff(128) <= 2,
            "partial-range grey expands to ~128: {px:?}"
        );
    }

    #[test]
    fn rgb_low_aligned_stored_bits_are_normalised_before_scaling() {
        // 16-bit RGB carrying 12 significant bits low-aligned (high bit 11):
        // stored 4095 must render as 255, not (4095 >> 8) = 15.
        let mut ds = color_image("RGB", 3, 16, &[4095, 4095, 4095], 0);
        ds.insert_value(Tag::BITS_STORED, 12u16); // BitsStored
        ds.insert_value(Tag::HIGH_BIT, 11u16); // HighBit
        let img = render_frame(&ds, 0).unwrap();
        assert_eq!(
            &img.as_bytes()[0..4],
            &[255, 255, 255, 255],
            "low-aligned 12-bit RGB → white"
        );
    }

    #[test]
    fn sixteen_bit_ybr_full_is_scaled_to_the_eight_bit_range() {
        // y=cb=cr=128<<8 as 16-bit samples must decode to neutral ~grey (128); a
        // missing 16→8 scale treats them as 0..65535 magnitudes and clamps to magenta.
        let ds = color_image("YBR_FULL", 3, 16, &[128 << 8, 128 << 8, 128 << 8], 0);
        let img = render_frame(&ds, 0).unwrap();
        let px = &img.as_bytes()[0..4];
        assert!(
            px[0].abs_diff(128) <= 1 && px[1].abs_diff(128) <= 1 && px[2].abs_diff(128) <= 1,
            "16-bit neutral YBR → ~grey: {px:?}"
        );
    }

    fn us_bytes(values: &[u16]) -> crate::model::buffer::SharedBuffer {
        let mut bytes = Vec::with_capacity(values.len() * 2);
        for &v in values {
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
        std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes))
    }

    /// A 2x1 PALETTE COLOR image: index 0 → red (255,0,0), index 1 → blue.
    fn palette_image() -> Dataset {
        let mut ds = color_image("PALETTE COLOR", 1, 8, &[0, 1], 0);
        // 6-byte descriptor: [count=2, first=0, bits=8]
        for (desc_tag, data_tag, vals) in [
            (0x1101u16, 0x1201u16, [255u8, 0]), // red: entry0=red, entry1=black
            (0x1102, 0x1202, [0u8, 0]),         // green
            (0x1103, 0x1203, [0u8, 255]),       // blue: entry0=black, entry1=blue
        ] {
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, desc_tag),
                    Vr::Us,
                    us_bytes(&[2, 0, 8]),
                ),
            ));
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, data_tag),
                    Vr::Ow,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vals.to_vec()))
                        as crate::model::buffer::SharedBuffer,
                ),
            ));
        }
        ds
    }

    #[test]
    fn a_palette_frame_maps_indices_through_the_colour_lut() {
        let ds = palette_image();
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        assert_eq!(&b[0..4], &[0, 0, 255, 255], "index 0 is red");
        assert_eq!(&b[4..8], &[255, 0, 0, 255], "index 1 is blue");
    }

    #[test]
    fn dicom_image_resolves_the_palette_lut_once_for_all_frames() {
        let ds = palette_image();
        let before = palette_lut_builds();
        let image = DicomImage::from_dataset(&ds).unwrap();
        assert_eq!(
            palette_lut_builds(),
            before + 1,
            "the palette LUT is built at construction"
        );
        let first = image.render_frame(0).unwrap();
        let second = image.render_frame(0).unwrap();
        assert_eq!(first.as_bytes(), second.as_bytes(), "stable output");
        assert_eq!(
            palette_lut_builds(),
            before + 1,
            "rendering reuses the cached LUT"
        );
        assert_eq!(&first.as_bytes()[0..4], &[0, 0, 255, 255], "index 0 is red");
    }

    #[test]
    fn a_palette_frame_honours_the_first_mapped_value() {
        // 2 entries, first mapped 10: stored value v maps to entry (v - 10),
        // out-of-range values clamp to the first/last entry (PS3.3 C.7.6.3.1.5).
        let mut ds = color_image("PALETTE COLOR", 1, 8, &[10, 11, 5, 200], 0);
        for (desc_tag, data_tag, vals) in [
            (0x1101u16, 0x1201u16, [255u8, 0]), // red: entry0=red, entry1=black
            (0x1102, 0x1202, [0u8, 0]),         // green
            (0x1103, 0x1203, [0u8, 255]),       // blue: entry0=black, entry1=blue
        ] {
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, desc_tag),
                    Vr::Us,
                    us_bytes(&[2, 10, 8]),
                ),
            ));
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, data_tag),
                    Vr::Ow,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vals.to_vec()))
                        as crate::model::buffer::SharedBuffer,
                ),
            ));
        }
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        let px = |i: usize| &b[i * 4..i * 4 + 4];
        assert_eq!(px(0), &[0, 0, 255, 255], "value 10 → entry 0 red");
        assert_eq!(px(1), &[255, 0, 0, 255], "value 11 → entry 1 blue");
        assert_eq!(
            px(2),
            &[0, 0, 255, 255],
            "value 5 (< first) clamps to entry 0 red"
        );
        assert_eq!(
            px(3),
            &[255, 0, 0, 255],
            "value 200 (> last) clamps to entry 1 blue"
        );
    }

    #[test]
    fn a_legacy_palette_frame_without_photometric_interpretation_renders() {
        // PR-C-01: ACR-NEMA files may omit (0028,0004). One sample plus the three
        // palette descriptors must still render through the palette pipeline.
        let mut ds = color_image("PALETTE COLOR", 1, 8, &[0, 1], 0);
        ds.remove(Tag::PHOTOMETRIC_INTERPRETATION);
        for (desc_tag, data_tag, vals) in [
            (0x1101u16, 0x1201u16, [255u8, 0]), // red: entry0=red, entry1=black
            (0x1102, 0x1202, [0u8, 0]),         // green
            (0x1103, 0x1203, [0u8, 255]),       // blue: entry0=black, entry1=blue
        ] {
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, desc_tag),
                    Vr::Us,
                    us_bytes(&[2, 0, 8]),
                ),
            ));
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, data_tag),
                    Vr::Ow,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vals.to_vec()))
                        as crate::model::buffer::SharedBuffer,
                ),
            ));
        }
        let image = render_frame(&ds, 0).unwrap();
        let b = image.as_bytes();
        assert_eq!(&b[0..4], &[0, 0, 255, 255], "index 0 is red");
        assert_eq!(&b[4..8], &[255, 0, 0, 255], "index 1 is blue");
    }

    #[test]
    fn scaling_resamples_the_rendered_image() {
        // 2x2 BGRA: red, green / blue, white.
        let img = RawImage::new(
            2,
            2,
            vec![
                0, 0, 255, 255, 0, 255, 0, 255, // row 0: red, green
                255, 0, 0, 255, 255, 255, 255, 255, // row 1: blue, white
            ],
        );
        let up = img.scaled(2.0);
        assert_eq!((up.width(), up.height()), (4, 4), "2x2 scaled by 2 is 4x4");
        assert_eq!(
            &up.as_bytes()[0..4],
            &[0, 0, 255, 255],
            "top-left red preserved"
        );
        let n = up.as_bytes().len();
        assert_eq!(
            &up.as_bytes()[n - 4..],
            &[255, 255, 255, 255],
            "bottom-right white preserved"
        );

        let down = up.scaled(0.5);
        assert_eq!(
            (down.width(), down.height()),
            (2, 2),
            "4x4 scaled by 0.5 is 2x2"
        );

        assert_eq!(
            img.scaled(1.0).as_bytes(),
            img.as_bytes(),
            "unit factor is identity"
        );
        assert_eq!(
            img.scaled(0.0).as_bytes(),
            img.as_bytes(),
            "non-positive factor is identity"
        );
    }

    #[test]
    #[should_panic(expected = "BGRA32")]
    fn raw_image_new_rejects_a_short_buffer() {
        // the invariant is enforced at construction, so the encoders below
        // cannot index past the buffer
        RawImage::new(1, 1, vec![0u8; 3]);
    }

    #[test]
    #[should_panic(expected = "non-zero size")]
    fn raw_image_new_rejects_zero_dimensions() {
        // A 0-wide image is an invalid PNG/BMP, so it can never be constructed.
        RawImage::new(0, 0, Vec::new());
    }

    #[test]
    fn raw_image_try_new_checks_the_length() {
        let ok = RawImage::try_new(1, 1, vec![1, 2, 3, 255]).expect("exact length is valid");
        assert!(!ok.to_png().is_empty());
        assert!(ok.to_bmp().starts_with(b"BM"));

        assert!(RawImage::try_new(1, 1, vec![0u8; 3]).is_err(), "short");
        assert!(RawImage::try_new(2, 1, vec![0u8; 4]).is_err(), "short");
        assert!(RawImage::try_new(1, 1, vec![0u8; 8]).is_err(), "long");
        assert!(
            RawImage::try_new(0, 0, Vec::new()).is_err(),
            "a zero-sized image has no valid header"
        );
        assert!(RawImage::try_new(0, 1, vec![0u8; 4]).is_err(), "zero width");
        assert!(
            RawImage::try_new(1, 0, vec![0u8; 4]).is_err(),
            "zero height"
        );
    }

    #[test]
    fn scaling_interpolates_in_bgra_order_without_a_colour_round_trip() {
        // black ↔ white along one row: a 3-wide rescale must blend (not pick a
        // nearest neighbour) and keep the BGRA channel order
        let img = RawImage::new(2, 1, vec![0, 0, 0, 255, 250, 250, 250, 255]);
        let up = img.scaled(1.5); // 2 -> 3 columns (and 1 -> 2 rows)
        assert_eq!((up.width(), up.height()), (3, 2));
        let px = |i: usize| {
            let b = up.as_bytes();
            (b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3])
        };
        assert_eq!(px(0), (0, 0, 0, 255), "left edge keeps the dark end");
        assert_eq!(
            px(2),
            (250, 250, 250, 255),
            "right edge keeps the light end"
        );
        let (b, g, r, a) = px(1);
        assert!(
            b > 0 && b < 250,
            "the middle pixel is interpolated, got {b}"
        );
        assert_eq!((g, r), (b, b), "grey stays grey, so no channel was swapped");
        assert_eq!(a, 255, "alpha is opaque");
    }

    #[test]
    fn dicom_image_exposes_geometry_and_renders_like_render_frame() {
        let ds = gray_image(
            3,
            2,
            16,
            &[0, 1000, 2000, 3000, 4000, 5000],
            Some(2500.0),
            Some(5000.0),
        );
        let img = DicomImage::from_dataset(&ds).unwrap();
        assert_eq!(img.width(), 3);
        assert_eq!(img.height(), 2);
        assert_eq!(img.number_of_frames(), 1);
        assert!(img.is_grayscale());
        assert_eq!(img.current_frame(), 0);
        // no overrides → identical to the low-level render
        assert_eq!(
            img.render().unwrap().as_bytes(),
            render_frame(&ds, 0).unwrap().as_bytes()
        );
    }

    #[test]
    fn dicom_image_geometry_matches_the_dataset_attributes() {
        //: the cached accessors must agree with the dataset's own tags.
        let ds = gray_image(
            3,
            2,
            16,
            &[0, 1000, 2000, 3000, 4000, 5000],
            Some(2500.0),
            Some(5000.0),
        );
        let img = DicomImage::from_dataset(&ds).unwrap();
        assert_eq!(img.width(), ds.get_or(Tag::COLUMNS, 0u32));
        assert_eq!(img.height(), ds.get_or(Tag::ROWS, 0u32));
        assert_eq!(img.number_of_frames(), 1);
        assert_eq!(
            img.is_grayscale(),
            ds.get_or(Tag::SAMPLES_PER_PIXEL, 1u16) == 1
        );
    }

    #[test]
    fn rendering_the_same_dataset_twice_yields_identical_bytes() {
        //: with the dataset borrowed (cloned per render for now) a second
        // render of the same frame must be byte-identical — no state leaks.
        let ds = gray_image(
            4,
            3,
            16,
            &[
                0, 100, 500, 1000, 2048, 4000, 5000, 6000, 7000, 8000, 9000, 10000,
            ],
            Some(5000.0),
            Some(10000.0),
        );
        let first = render_frame(&ds, 0).unwrap();
        let second = render_frame(&ds, 0).unwrap();
        assert_eq!(first.as_bytes(), second.as_bytes());
        let img = DicomImage::from_dataset(&ds).unwrap();
        assert_eq!(
            img.render().unwrap().as_bytes(),
            first.as_bytes(),
            "DicomImage agrees too"
        );
    }

    #[test]
    fn dicom_image_renders_multiple_frames_with_a_voi_lut() {
        //: the VOI LUT is parsed once per DicomImage; every frame must still
        // render exactly like the free renderer, which re-parses each call.
        let mut ds = gray_image(2, 1, 8, &[10, 11, 20, 21], None, None);
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "2");
        put_voi_lut(&mut ds, 10, &[0, 255]);
        let img = DicomImage::from_dataset(&ds).unwrap();
        for frame in 0..2u32 {
            assert_eq!(
                img.render_frame(frame).unwrap().as_bytes(),
                render_frame(&ds, frame).unwrap().as_bytes(),
                "frame {frame} matches the re-parsing renderer",
            );
        }
    }

    #[test]
    fn dicom_image_window_override_changes_the_render() {
        // dataset window 2000/4000 → stored 1000 renders ~mid-dark
        let ds = gray_image(1, 1, 16, &[1000], Some(2000.0), Some(4000.0));
        let mut img = DicomImage::from_dataset(&ds).unwrap();
        let default = img.render().unwrap().as_bytes()[0];
        img.set_window(1000.0, 2.0); // tight window centred on the value → bright
        let overridden = img.render().unwrap().as_bytes()[0];
        assert!(
            overridden > default,
            "tight override brightens: {overridden} vs {default}"
        );
        img.clear_window();
        assert_eq!(
            img.render().unwrap().as_bytes()[0],
            default,
            "clearing restores the dataset window"
        );
    }

    #[test]
    fn functional_window_precedes_smallest_largest_pixel_value() {
        // FEAT-05: fo-dicom tries the per-frame functional-group window before
        // the Smallest/LargestImagePixelValue fallback.
        let mut ds = gray_image(2, 2, 8, &[10, 20, 30, 40], None, None);
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, 10u16);
        ds.insert_value(Tag::LARGEST_IMAGE_PIXEL_VALUE, 40u16);
        put_per_frame_windows(&mut ds, &[(100.0, 50.0), (200.0, 20.0)]);

        let o = GrayscaleRenderOptions::from_dataset_frame(&ds, 1).unwrap();
        assert_eq!(
            (o.window_center, o.window_width),
            (200.0, 20.0),
            "the per-frame functional-group window wins over Smallest/Largest"
        );
    }

    #[test]
    fn dicom_image_applies_a_flip_only_transform() {
        // FEAT-07: is_transformed omits flips for fo-dicom parity, so the
        // renderer must not gate the transform application on it alone.
        let ds = gray_image(2, 1, 8, &[0, 255], Some(127.5), Some(255.0));
        let mut img = DicomImage::from_dataset(&ds).unwrap();
        let plain = img.render().unwrap().as_bytes().to_vec();
        img.transform().flip_x = true;
        let flipped = img.render().unwrap().as_bytes().to_vec();
        assert_eq!(&plain[0..4], &[0, 0, 0, 255], "left pixel black");
        assert_eq!(
            &flipped[0..4],
            &[255, 255, 255, 255],
            "flip_x swaps the row"
        );
    }

    #[test]
    fn dicom_image_renders_palette_through_the_palette_pipeline() {
        // PALETTE COLOR is single-sample but must NOT go through grayscale
        // windowing (regression: dispatch must key on PI, not samples).
        let mut ds = color_image("PALETTE COLOR", 1, 8, &[0, 1], 0);
        for (desc_tag, data_tag, vals) in [
            (0x1101u16, 0x1201u16, [255u8, 0]),
            (0x1102, 0x1202, [0u8, 0]),
            (0x1103, 0x1203, [0u8, 255]),
        ] {
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, desc_tag),
                    Vr::Us,
                    us_bytes(&[2, 0, 8]),
                ),
            ));
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, data_tag),
                    Vr::Ow,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vals.to_vec()))
                        as crate::model::buffer::SharedBuffer,
                ),
            ));
        }
        let img = DicomImage::from_dataset(&ds).unwrap();
        let a = img.render().unwrap();
        assert_eq!(
            a.as_bytes(),
            render_frame(&ds, 0).unwrap().as_bytes(),
            "palette path matches render_frame"
        );
        assert_eq!(&a.as_bytes()[0..4], &[0, 0, 255, 255], "index 0 red");
        assert_eq!(&a.as_bytes()[4..8], &[255, 0, 0, 255], "index 1 blue");
    }

    #[test]
    fn dicom_image_renders_rgb_through_the_colour_pipeline() {
        let ds = color_image("RGB", 3, 8, &[255, 0, 0, 0, 255, 0], 0);
        let img = DicomImage::from_dataset(&ds).unwrap();
        assert_eq!(
            img.render().unwrap().as_bytes(),
            render_frame(&ds, 0).unwrap().as_bytes()
        );
    }

    #[test]
    fn dicom_image_scale_resizes_the_output() {
        let ds = gray_image(2, 2, 8, &[0, 85, 170, 255], Some(128.0), Some(256.0));
        let mut img = DicomImage::from_dataset(&ds).unwrap();
        let base = img.render().unwrap();
        assert_eq!((base.width(), base.height()), (2, 2));
        img.set_scale(2.0);
        let scaled = img.render().unwrap();
        assert_eq!(
            (scaled.width(), scaled.height()),
            (4, 4),
            "scale 2 doubles both dimensions"
        );
    }

    #[test]
    fn dicom_image_colormap_tints_the_grayscale_output() {
        let ds = gray_image(2, 1, 8, &[0, 200], Some(128.0), Some(256.0));
        let mut img = DicomImage::from_dataset(&ds).unwrap();
        let base = img.render().unwrap();
        // The ascending (MONOCHROME2) colormap reproduces the plain grey output.
        img.set_colormap(Some(ColorTable::monochrome2()));
        assert_eq!(
            img.render().unwrap().as_bytes(),
            base.as_bytes(),
            "monochrome2 is identity"
        );
        // An all-red colormap paints every pixel red (BGRA [0,0,255,255]).
        img.set_colormap(Some(ColorTable::from_entries(
            [crate::pixel::Color32::new(255, 0, 0); 256],
        )));
        let red = img.render().unwrap();
        for px in red.as_bytes().as_chunks::<4>().0 {
            assert_eq!(&px[..3], &[0, 0, 255], "BGRA red");
            assert_eq!(px[3], 255);
        }
    }

    #[test]
    fn dicom_image_overlay_toggle_and_colour() {
        // overlay bit only at (0,0); the rest of the 4x4 frame stays grey 128.
        let ds = image_with_embedded_overlay(&[(0, 0)]);
        let mut img = DicomImage::from_dataset(&ds).unwrap();
        // default overlays shown in magenta == render_frame_with_overlays default
        assert_eq!(
            img.render().unwrap().as_bytes(),
            render_frame_with_overlays(&ds, 0, DEFAULT_OVERLAY_COLOR)
                .unwrap()
                .as_bytes(),
        );
        // disabled → identical to the plain render (no overlay pixel)
        img.set_show_overlays(false);
        assert_eq!(
            img.render().unwrap().as_bytes(),
            render_frame(&ds, 0).unwrap().as_bytes()
        );
        // custom colour paints the overlay pixel green (BGRA [0,255,0,255])
        img.set_show_overlays(true);
        img.set_overlay_color(crate::pixel::Color32::new(0, 255, 0));
        // OR-composited: green 255 over grey 128 keeps the red/blue channels
        assert_eq!(
            &img.render().unwrap().as_bytes()[0..4],
            &[128, 255, 128, 255]
        );
    }

    #[test]
    fn a_cached_overlay_render_is_stable() {
        let ds = image_with_embedded_overlay(&[(0, 0)]);
        let image = DicomImage::from_dataset(&ds).unwrap();
        let first = image.render().unwrap();
        let second = image.render().unwrap();
        assert_eq!(
            first.as_bytes(),
            second.as_bytes(),
            "the cached overlay planes composite identically on every render"
        );
        assert_ne!(
            first.as_bytes(),
            render_frame(&ds, 0).unwrap().as_bytes(),
            "the overlay is still composited"
        );
    }

    #[test]
    fn rgb_png_is_truecolour_with_three_channels() {
        let ds = color_image("RGB", 3, 8, &[255, 0, 0, 0, 255, 0], 0);
        let image = render_frame(&ds, 0).unwrap();
        let png = image.to_png_rgb();
        assert_eq!(&png[12..16], b"IHDR");
        // colour type is byte 9 of IHDR data (offset 16..29)
        assert_eq!(png[16 + 9], 2, "PNG colour type 2 = truecolour");
    }

    #[test]
    fn render_frame_infers_rgb_when_pi_is_absent() {
        // Legacy file: no (0028,0004), 3 samples per pixel → inferred RGB.
        let mut ds = color_image("RGB", 3, 8, &[255, 0, 0, 0, 255, 0], 0);
        ds.remove(Tag::PHOTOMETRIC_INTERPRETATION);
        let img = render_frame(&ds, 0).unwrap();
        assert_eq!(img.width(), 2);
        assert_eq!(&img.as_bytes()[0..4], &[0, 0, 255, 255], "first pixel red");
        assert_eq!(
            &img.as_bytes()[4..8],
            &[0, 255, 0, 255],
            "second pixel green"
        );
    }

    #[test]
    fn bmp_export_has_a_valid_header_and_bottom_up_pixels() {
        // 2x2 BGRA: top row red,green; bottom row blue,white.
        let img = RawImage::new(
            2,
            2,
            vec![
                0, 0, 255, 255, 0, 255, 0, 255, // row 0: red, green
                255, 0, 0, 255, 255, 255, 255, 255, // row 1: blue, white
            ],
        );
        let bmp = img.to_bmp();
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(
            u32::from_le_bytes([bmp[2], bmp[3], bmp[4], bmp[5]]) as usize,
            bmp.len(),
            "file size field"
        );
        assert_eq!(
            u32::from_le_bytes([bmp[10], bmp[11], bmp[12], bmp[13]]),
            54,
            "pixel-data offset"
        );
        assert_eq!(
            i32::from_le_bytes([bmp[18], bmp[19], bmp[20], bmp[21]]),
            2,
            "width"
        );
        assert_eq!(
            i32::from_le_bytes([bmp[22], bmp[23], bmp[24], bmp[25]]),
            2,
            "height"
        );
        assert_eq!(
            u16::from_le_bytes([bmp[28], bmp[29]]),
            24,
            "24 bits per pixel"
        );
        // 2 px * 3 bytes = 6, padded to 8 per row × 2 rows = 16 + 54 header
        assert_eq!(bmp.len(), 54 + 16);
        // bottom-up: the first stored row is the BOTTOM row (blue, white) as B,G,R.
        assert_eq!(
            &bmp[54..60],
            &[255, 0, 0, 255, 255, 255],
            "bottom row blue,white in BGR"
        );
        // top row (red, green) follows, then 2 padding bytes per row
        assert_eq!(
            &bmp[62..68],
            &[0, 0, 255, 0, 255, 0],
            "top row red,green in BGR"
        );
    }

    #[test]
    fn save_writes_png_or_bmp_by_extension() {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let colour = RawImage::new(1, 1, vec![10, 20, 30, 255]); // not grey

        let png = dir.join(format!("radicom_save_{pid}.png"));
        colour.save(&png).unwrap();
        assert_eq!(&std::fs::read(&png).unwrap()[1..4], b"PNG");
        std::fs::remove_file(&png).ok();

        let bmp = dir.join(format!("radicom_save_{pid}.bmp"));
        colour.save(&bmp).unwrap();
        assert_eq!(&std::fs::read(&bmp).unwrap()[0..2], b"BM");
        std::fs::remove_file(&bmp).ok();

        // a grey pixel saves as a single-channel (colour type 0) PNG
        let grey = RawImage::new(1, 1, vec![128, 128, 128, 255]);
        let gpng = dir.join(format!("radicom_save_grey_{pid}.png"));
        grey.save(&gpng).unwrap();
        let bytes = std::fs::read(&gpng).unwrap();
        assert_eq!(bytes[16 + 9], 0, "grayscale PNG colour type 0");
        std::fs::remove_file(&gpng).ok();
    }

    /// Builds a dataset with a grayscale image plus one embedded overlay group
    /// packed into the pixel-data bits (bit position = bits_stored).
    fn image_with_embedded_overlay(overlay_pixels: &[(u16, u16)]) -> Dataset {
        // 4x4 8-bit MONOCHROME2 image, all mid-grey (128)
        let (w, h) = (4u16, 4u16);
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, h);
        ds.insert_value(Tag::COLUMNS, w);
        ds.insert_value(Tag::BITS_ALLOCATED, 16u16); // 16-bit so a spare overlay bit exists
        ds.insert_value(Tag::BITS_STORED, 8u16); // 8 bits stored → overlay bit at 8
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        // window via DS strings (center 128, width 256)
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
        // overlay group 0x6000 covering the whole image, bit position 8
        ds.insert_value(Tag::new(0x6000, 0x0010), h); // rows
        ds.insert_value(Tag::new(0x6000, 0x0011), w); // columns
        ds.insert_str(Tag::new(0x6000, 0x0040), Vr::Cs, "G"); // type
        ds.insert_value(Tag::new(0x6000, 0x0100), 1u16); // bits allocated
        ds.insert_value(Tag::new(0x6000, 0x0102), 8u16); // bit position = stored bits
                                                         // OverlayOrigin (6000,0050) is row\column, 1-based: row 1 \ column 1
        let mut origin = Vec::new();
        origin.extend_from_slice(&1i16.to_ne_bytes());
        origin.extend_from_slice(&1i16.to_ne_bytes());
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x0050),
                Vr::Ss,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(origin)),
            ),
        ));
        ds.insert_value(Tag::new(0x6000, 0x0051), 1u16); // ImageFrameOrigin: frame 1
                                                         // 16-bit pixel data: base value 128, with overlay bit set at the specified pixels
        let mut bytes = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let mut v = 128u16;
                if overlay_pixels.contains(&(x, y)) {
                    v |= 1 << 8; // overlay bit
                }
                bytes.extend_from_slice(&v.to_ne_bytes());
            }
        }
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes)),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    #[test]
    fn an_overlay_is_composited_in_the_overlay_colour() {
        // overlay bits at (0,0) and (2,1)
        let ds = image_with_embedded_overlay(&[(0, 0), (2, 1)]);
        let image = render_frame_with_overlays(&ds, 0, DEFAULT_OVERLAY_COLOR).unwrap();
        let b = image.as_bytes();
        // pixel (0,0) → index 0: magenta OR grey 128 → BGRA [255,128,255,255]
        assert_eq!(
            &b[0..4],
            &[255, 128, 255, 255],
            "overlay pixel is OR-composited magenta"
        );
        // pixel (1,0) has no overlay bit → stays grey (128)
        assert_eq!(b[4], 128, "non-overlay pixel keeps its grey value");
        // pixel (2,1) is overlay: row 1, col 2 → index (1*4+2)
        let i = (4 + 2) * 4; // row 1, col 2
        assert_eq!(
            &b[i..i + 4],
            &[255, 128, 255, 255],
            "second overlay pixel is magenta"
        );
    }

    #[test]
    fn overlay_packing_is_lsb_first_end_to_end() {
        // Standalone plane byte 0b0000_0010 sets only bit 1 → pixel (1,0) must be
        // painted. An MSB-first reader would place it at column 6 (clipped here),
        // leaving (1,0) grey.
        let mut ds = image_with_embedded_overlay(&[]);
        let mut plane = vec![0u8; 4];
        plane[0] = 0b0000_0010;
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x3000),
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(plane)),
            ),
        ));
        let image = render_frame_with_overlays(&ds, 0, DEFAULT_OVERLAY_COLOR).unwrap();
        let b = image.as_bytes();
        assert_eq!(
            &b[4..8],
            &[255, 128, 255, 255],
            "bit 1 is the second pixel (LSB first)"
        );
        assert_eq!(b[0], 128, "bit 0 was not set");
    }

    /// A two-frame 4x4 grey image with a standalone overlay whose
    /// ImageFrameOrigin is 2 (1-based) and NumberOfFrames is 1, so the plane
    /// covers frame 1 only.
    fn two_frame_gray_with_standalone_overlay() -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, 4u16);
        ds.insert_value(Tag::COLUMNS, 4u16);
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "2");
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
        ds.insert_value(Tag::new(0x6000, 0x0010), 4u16);
        ds.insert_value(Tag::new(0x6000, 0x0011), 4u16);
        ds.insert_str(Tag::new(0x6000, 0x0040), Vr::Cs, "G");
        ds.insert_value(Tag::new(0x6000, 0x0100), 1u16);
        ds.insert_value(Tag::new(0x6000, 0x0102), 0u16);
        ds.insert_value(Tag::new(0x6000, 0x0051), 2u16); // ImageFrameOrigin = 2
        ds.insert_str(Tag::new(0x6000, 0x0015), Vr::Is, "1"); // NumberOfFrames = 1
        let mut origin = Vec::new();
        origin.extend_from_slice(&1i16.to_ne_bytes());
        origin.extend_from_slice(&1i16.to_ne_bytes());
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x0050),
                Vr::Ss,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(origin)),
            ),
        ));
        let mut plane = vec![0u8; 4];
        plane[0] = 0b0000_0001; // (0,0)
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x3000),
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(plane)),
            ),
        ));
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![128u8; 32])),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    #[test]
    fn image_frame_origin_selects_the_frame_the_overlay_covers() {
        let ds = two_frame_gray_with_standalone_overlay();
        let frame0 = render_frame_with_overlays(&ds, 0, DEFAULT_OVERLAY_COLOR).unwrap();
        assert_eq!(
            frame0.as_bytes()[0],
            128,
            "frame 0 is not covered by an overlay whose origin is frame 2"
        );
        let frame1 = render_frame_with_overlays(&ds, 1, DEFAULT_OVERLAY_COLOR).unwrap();
        assert_eq!(
            &frame1.as_bytes()[0..4],
            &[255, 128, 255, 255],
            "frame 1 is covered and composited"
        );
    }

    #[test]
    fn an_overlay_origin_outside_the_image_is_clipped_not_panicking() {
        // A standalone 4x4 overlay plane with bits at (0,0) and (2,1), and its
        // Origin moved to row 3 \ column 3 (1-based) so the plane starts at
        // (2,2). (0,0)→(2,2) is inside and must be drawn; (2,1)→(4,3) falls past
        // the 4-wide edge and must be clipped, not panic. A renderer that never
        // blits overlays leaves (2,2) grey.
        let mut ds = image_with_embedded_overlay(&[]);
        let plane = vec![0b0100_0001, 0]; // continuous bits at (0,0) and (2,1)
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x3000),
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(plane)),
            ),
        ));
        let mut origin = Vec::new();
        origin.extend_from_slice(&3i16.to_ne_bytes()); // row
        origin.extend_from_slice(&3i16.to_ne_bytes()); // column
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x0050),
                Vr::Ss,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(origin)),
            ),
        ));
        let image = render_frame_with_overlays(&ds, 0, DEFAULT_OVERLAY_COLOR).unwrap();
        assert_eq!(
            (image.width(), image.height()),
            (4, 4),
            "rendered without panic"
        );
        let at = |x: usize, y: usize| {
            let b = image.as_bytes();
            let i = (y * 4 + x) * 4;
            [b[i], b[i + 1], b[i + 2], b[i + 3]]
        };
        assert_eq!(
            at(2, 2),
            [255, 128, 255, 255],
            "the in-image overlay bit is composited at (2,2)"
        );
        assert_eq!(at(3, 2)[0], 128, "the clipped bit never draws at (3,2)");
        assert_eq!(
            at(0, 0)[0],
            128,
            "the plane did not stay at its default origin"
        );
    }

    #[test]
    fn a_parsed_file_renders_a_real_frame() {
        // End-to-end: a real 256x256 16-bit file must render, not report
        // "frame has zero width or height".
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests-data/explicit-le/GH626.dcm"
        );
        let file = crate::io::file::DicomFile::open(path).expect("GH626 opens");
        let image = render_frame(&file.dataset, 0).expect("frame renders");
        assert_eq!((image.width(), image.height()), (256, 256));
        assert_eq!(
            image.as_bytes().len(),
            256 * 256 * 4,
            "BGRA bytes for the whole frame"
        );
        assert!(
            image
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[0] != 0),
            "not a blank image"
        );
    }

    #[test]
    fn ybr_normalises_bits_stored_for_low_aligned_16_bit_data() {
        // 1x1 YBR_FULL, 12 bits stored in 16 (low aligned): 2048 = 128 << 4
        let mut ds = color_image("YBR_FULL", 3, 16, &[2048, 2048, 2048], 0);
        ds.insert_value(Tag::BITS_STORED, 12u16);
        ds.insert_value(Tag::HIGH_BIT, 11u16);
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(
            &image.as_bytes()[0..4],
            &[128, 128, 128, 255],
            "neutral YCbCr is mid grey"
        );
    }

    #[test]
    fn palette_indices_are_normalised_for_high_aligned_depth() {
        // 12 bits stored, left-aligned in 16: index 3 arrives as 0x3000
        let mut ds = color_image("PALETTE COLOR", 1, 16, &[0x3000], 0);
        ds.insert_value(Tag::BITS_STORED, 12u16);
        ds.insert_value(Tag::HIGH_BIT, 15u16);
        for (desc_tag, data_tag, vals) in [
            (0x1101u16, 0x1201u16, [0u8, 0, 0, 200]),
            (0x1102, 0x1202, [0u8, 0, 0, 100]),
            (0x1103, 0x1203, [0u8, 0, 0, 50]),
        ] {
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, desc_tag),
                    Vr::Us,
                    us_bytes(&[4, 0, 8]),
                ),
            ));
            ds.insert_or_update(crate::model::item::DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    Tag::new(0x0028, data_tag),
                    Vr::Ow,
                    std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vals.to_vec()))
                        as crate::model::buffer::SharedBuffer,
                ),
            ));
        }
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(
            &image.as_bytes()[0..4],
            &[50, 100, 200, 255],
            "0x3000 >> 4 is entry 3"
        );
    }

    #[test]
    fn a_high_aligned_frame_renders_its_own_min_max_window() {
        // 16/12/15: raw 0x0100 and 0x0F00 are stored values 16 and 240; a
        // window derived from the raw bit patterns would render both black.
        let mut ds = gray_image(2, 1, 16, &[0x0100, 0x0F00], None, None);
        ds.insert_value(Tag::BITS_STORED, 12u16);
        ds.insert_value(Tag::HIGH_BIT, 15u16);
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(image.as_bytes()[0], 0, "minimum is black");
        assert_eq!(image.as_bytes()[4], 255, "maximum is white");
    }

    #[test]
    fn a_window_width_of_one_is_a_threshold() {
        // PS3.3 C.11.2.1.2.1: with width 1 the boundary is `x <= c - 0.5`.
        let ds = gray_image(1, 1, 8, &[0], Some(40.0), Some(1.0));
        let o = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(o.map(39.0), 0, "below the centre is black");
        assert_eq!(o.map(39.5), 0, "the boundary x = c - 0.5 is black");
        assert_eq!(o.map(40.0), 255, "above the centre is white");
    }

    #[test]
    fn an_embedded_overlay_is_carved_out_at_its_origin() {
        // 4x4 image; 2x2 overlay with OverlayOrigin row 2 \ column 2, so its
        // bits come from image pixels (1,1) and (2,2)
        let mut ds = gray_image(4, 4, 16, &[128; 16], None, None);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::new(0x6000, 0x0010), 2u16); // overlay rows
        ds.insert_value(Tag::new(0x6000, 0x0011), 2u16); // overlay columns
        ds.insert_str(Tag::new(0x6000, 0x0040), Vr::Cs, "G");
        ds.insert_value(Tag::new(0x6000, 0x0100), 1u16);
        ds.insert_value(Tag::new(0x6000, 0x0102), 8u16);
        let mut origin = Vec::new();
        origin.extend_from_slice(&2i16.to_ne_bytes()); // row
        origin.extend_from_slice(&2i16.to_ne_bytes()); // column
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x0050),
                Vr::Ss,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(origin)),
            ),
        ));
        let mut pixels = Vec::new();
        for y in 0..4u16 {
            for x in 0..4u16 {
                let mut v = 128u16;
                if (x, y) == (1, 1) || (x, y) == (2, 2) {
                    v |= 1 << 8;
                }
                pixels.extend_from_slice(&v.to_ne_bytes());
            }
        }
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(pixels)),
            ),
        ));
        let overlays = crate::pixel::overlay::OverlayData::from_dataset(&ds);
        let data = overlays[0].load(&ds).unwrap();
        assert_eq!(
            data.data().unwrap().as_ref(),
            &[0x09],
            "bits at (1,1) and (2,2) of the image"
        );
    }

    #[test]
    fn the_precalculated_window_matches_per_pixel_mapping() {
        //: the renderer evaluates the window once per distinct stored value.
        // It must agree exactly with applying the mapping to every pixel, for
        // unsigned and signed data and for an inverted window.
        for (bits, signed, samples) in [
            (8u16, false, vec![0u16, 1, 127, 128, 255, 255, 0, 64]),
            (16u16, false, vec![0u16, 4095, 2048, 1, 4095, 100, 0, 3999]),
            (
                16u16,
                true,
                vec![0x0001u16, 0xFFFF, 0x0F00, 0x8000, 0x7FFF, 5, 0x0100, 0x0FFF],
            ),
        ] {
            let mut ds = gray_image(8, 1, bits, &samples, Some(2000.0), Some(4000.0));
            ds.insert_value(Tag::BITS_STORED, if bits == 8 { 8u16 } else { 12u16 });
            ds.insert_value(Tag::HIGH_BIT, if bits == 8 { 7u16 } else { 11u16 });
            ds.insert_value(Tag::PIXEL_REPRESENTATION, if signed { 1u16 } else { 0u16 });
            let options = GrayscaleRenderOptions {
                invert: true,
                ..GrayscaleRenderOptions::from_dataset(&ds).unwrap()
            };
            let decoded = DecodedFrame::decode(&ds, 0).unwrap();
            let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
            params.grayscale = options.clone();
            let image = render_to_image(decoded.reader(), decoded.info(), &params).unwrap();

            let depth = BitDepth::new(bits, options_stored(&ds), options_high_bit(&ds), signed);
            for (i, &raw) in samples.iter().enumerate() {
                let stored = if signed {
                    signed_from_stored(depth.normalize(raw), options_stored(&ds))
                } else {
                    depth.normalize(raw) as f64
                };
                let expected = options.map(stored);
                assert_eq!(
                    image.as_bytes()[i * 4],
                    expected,
                    "pixel {i} of {bits}-bit signed={signed}"
                );
            }
        }
    }

    /// `(0028,0102)` of a fixture, defaulting to the allocated width.
    fn options_stored(ds: &Dataset) -> u16 {
        ds.get_or(Tag::BITS_STORED, 16u16)
    }

    /// `(0028,0103)` of a fixture, defaulting to `stored - 1`.
    fn options_high_bit(ds: &Dataset) -> u16 {
        ds.get_or(Tag::HIGH_BIT, options_stored(ds).saturating_sub(1))
    }

    #[test]
    fn a_non_right_angle_rotation_is_ignored() {
        let image = RawImage::new(2, 1, vec![1, 2, 3, 255, 4, 5, 6, 255]);
        let mut transform = SpatialTransform::new();
        transform.rotate(45);
        let rotated = transform.apply_to(&image);
        assert_eq!(
            rotated.as_bytes(),
            image.as_bytes(),
            "45° is not a right angle"
        );
    }

    #[test]
    fn raw_image_pixels_are_argb_words_and_bytes_are_mutable() {
        let mut image = RawImage::new(2, 1, vec![1, 2, 3, 255, 4, 5, 6, 255]);
        assert_eq!(image.pixels(), vec![0xFF03_0201, 0xFF06_0504]);
        for byte in image.as_bytes_mut() {
            *byte = 0;
        }
        assert_eq!(image.as_bytes(), &[0; 8]);
    }

    fn overlay_dataset() -> Dataset {
        let mut ds = gray_image(2, 1, 8, &[0, 0], None, None);
        let group = 0x6000u16;
        ds.insert_value(Tag::new(group, 0x0010), 1u16); // Rows
        ds.insert_value(Tag::new(group, 0x0011), 1u16); // Columns
        ds.insert_str(Tag::new(group, 0x0040), Vr::Cs, "G"); // Type
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(group, 0x0050),
                Vr::Us,
                us_bytes(&[1, 1]), // OverlayOrigin row\column = top-left
            ),
        ));
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(group, 0x3000),
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![0b1u8])),
            ),
        ));
        ds
    }

    #[test]
    fn narrow_standalone_overlay_renders_all_continuously_packed_rows() {
        let mut ds = overlay_dataset();
        ds.insert_value(Tag::new(0x6000, 0x0010), 9u16);
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x3000),
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![255, 1])),
            ),
        ));
        let overlay = OverlayData::from_dataset(&ds).pop().unwrap();
        let mut image = RawImage::new(1, 9, vec![0; 36]);
        image
            .composite_overlay(&overlay, &ds, crate::pixel::Color32::new(255, 255, 255))
            .unwrap();
        assert!(image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [255, 255, 255, 255]));
    }

    #[test]
    fn composite_overlay_draws_its_set_bits_and_clips_outside_pixels() {
        let ds = overlay_dataset();
        let overlays = crate::pixel::overlay::OverlayData::from_dataset(&ds);
        assert_eq!(overlays.len(), 1);
        let mut image = RawImage::new(2, 1, vec![0, 0, 0, 255, 10, 10, 10, 255]);
        image
            .composite_overlay(&overlays[0], &ds, crate::pixel::Color32::new(255, 0, 0))
            .unwrap();
        assert_eq!(&image.as_bytes()[0..4], &[0, 0, 255, 255], "red overlay");
        assert_eq!(
            &image.as_bytes()[4..8],
            &[10, 10, 10, 255],
            "untouched pixel"
        );
        // Origin (1,1) is the top-left; an origin past the image is clipped
        let mut ds = overlay_dataset();
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x0050),
                Vr::Us,
                us_bytes(&[1, 9]),
            ),
        ));
        let overlays = crate::pixel::overlay::OverlayData::from_dataset(&ds);
        assert!(image
            .composite_overlay(&overlays[0], &ds, crate::pixel::Color32::new(0, 255, 0))
            .is_ok());
    }

    #[test]
    fn an_unsupported_photometric_interpretation_is_rejected() {
        let ds = color_image("HSV", 3, 8, &[1, 2, 3], 0);
        let err = render_frame(&ds, 0).unwrap_err().to_string();
        assert!(err.contains("photometric"), "{err}");
    }

    #[test]
    fn a_malformed_overlay_is_skipped_not_fatal() {
        // an embedded overlay whose bit position is inside the stored pixel bits
        // is rejected by the overlay loader; the render must still succeed
        let ds = overlay_dataset();
        let mut ds = ds;
        ds.remove(Tag::new(0x6000, 0x3000));
        let image =
            render_frame_with_overlays(&ds, 0, crate::pixel::Color32::new(0, 255, 0)).unwrap();
        assert_eq!(image.width(), 2);
    }

    #[test]
    fn roi_overlays_are_not_composited() {
        // (60xx,0040) "R" is an ROI annotation; only Graphics ("G") is drawn
        // (fo-dicom DicomImage.cs:409-412).
        let mut ds = overlay_dataset();
        // a black background so an OR-composited overlay is visible
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "127.5");
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "255");
        let group = 0x6002u16;
        ds.insert_value(Tag::new(group, 0x0010), 1u16); // Rows
        ds.insert_value(Tag::new(group, 0x0011), 1u16); // Columns
        ds.insert_str(Tag::new(group, 0x0040), Vr::Cs, "R"); // Type
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(group, 0x0050),
                Vr::Us,
                us_bytes(&[1, 2]), // row 1, column 2 → covers pixel (1,0)
            ),
        ));
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(group, 0x3000),
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![0b1u8])),
            ),
        ));

        let image =
            render_frame_with_overlays(&ds, 0, crate::pixel::Color32::new(0, 255, 0)).unwrap();
        // the graphics overlay (origin 1,1) is drawn over pixel 0
        assert_eq!(&image.as_bytes()[0..4], &[0, 255, 0, 255]);
        // the ROI overlay would cover pixel 1; it must be left as rendered (black)
        assert_eq!(&image.as_bytes()[4..8], &[0, 0, 0, 255]);
    }

    #[test]
    fn dicom_image_opens_and_reads_a_file() {
        let mut ds = gray_image(1, 1, 8, &[7], None, None);
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        let bytes = crate::io::file::DicomFile::from_dataset(ds)
            .to_bytes(&crate::io::writer::WriteOptions::default())
            .unwrap();
        let path = std::env::temp_dir().join(format!(
            "radicom-render-open-{}-{}.dcm",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, &bytes).unwrap();
        let image = DicomImage::open(&path).unwrap();
        assert_eq!((image.width(), image.height()), (1, 1));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn colour_pipelines_reject_bad_depth_shape_and_truncation() {
        let _guard = crate::pixel::codec::lock_registry();
        crate::pixel::codec::reset_codec_registry();
        // BitsAllocated outside 8/16
        let mut ds = color_image("RGB", 3, 8, &[1, 2, 3], 0);
        ds.insert_value(Tag::BITS_ALLOCATED, 32u16);
        assert!(render_frame(&ds, 0).is_err(), "32-bit RGB rejected");

        // RGB must have exactly three samples
        let ds = color_image("RGB", 2, 8, &[1, 2], 0);
        assert!(render_frame(&ds, 0).is_err(), "two-sample RGB rejected");

        // a frame shorter than rows×cols×3 samples
        let mut ds = color_image("RGB", 3, 8, &[1, 2, 3, 4, 5, 6], 0);
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![0u8])),
            ),
        ));
        assert!(render_frame(&ds, 0).is_err(), "truncated RGB rejected");

        // encapsulated RGB reaches the codec gate
        let mut ds = color_image("RGB", 3, 8, &[1, 2, 3], 0);
        ds.set_transfer_syntax(crate::model::transfer_syntax::syntaxes::JPEG_2000_LOSSLESS.clone());
        let err = render_frame(&ds, 0).unwrap_err().to_string();
        assert!(err.contains("codec"), "{err}");

        // BitsStored below 8 is scaled up, not truncated
        let mut ds = color_image("RGB", 3, 8, &[3, 3, 3], 0);
        ds.insert_value(Tag::BITS_STORED, 4u16);
        ds.insert_value(Tag::HIGH_BIT, 3u16);
        let image = render_frame(&ds, 0).unwrap();
        assert_eq!(&image.as_bytes()[0..4], &[48, 48, 48, 255]);
    }

    #[test]
    fn ybr_pipelines_reject_bad_layouts_and_support_planar_444() {
        let _guard = crate::pixel::codec::lock_registry();
        crate::pixel::codec::reset_codec_registry();
        // subsampled YBR must be interleaved
        let ds = color_image("YBR_FULL_422", 3, 8, &[128, 128, 128], 1);
        assert!(render_frame(&ds, 0).is_err(), "planar 4:2:2 rejected");

        // compressed YBR reaches the codec gate
        let mut ds = color_image("YBR_FULL", 3, 8, &[128, 128, 128], 0);
        ds.set_transfer_syntax(crate::model::transfer_syntax::syntaxes::JPEG_2000_LOSSLESS.clone());
        let err = render_frame(&ds, 0).unwrap_err().to_string();
        assert!(err.contains("codec"), "{err}");

        // BitsAllocated outside 8/16
        let mut ds = color_image("YBR_FULL", 3, 8, &[128, 128, 128], 0);
        ds.insert_value(Tag::BITS_ALLOCATED, 32u16);
        assert!(render_frame(&ds, 0).is_err(), "32-bit YBR rejected");

        // 4:2:2 frame shorter than its subsampled layout
        let ds = color_image("YBR_FULL_422", 3, 8, &[128, 128, 128], 0);
        assert!(render_frame(&ds, 0).is_err(), "short 4:2:2 rejected");

        // An odd column count leaves 4:2:0's shared luma column of the last
        // chroma pair undefined, so the layout is refused rather than guessed.
        let ds = ybr420_image(3, 2, &[0u8; 12]);
        let err = render_frame(&ds, 0).unwrap_err().to_string();
        assert!(err.contains("even number of columns"), "{err}");

        // planar 4:4:4 shorter than three planes
        let mut ds = color_image("YBR_FULL", 3, 8, &[128, 128, 128, 128, 128, 128], 1);
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![0u8; 3])),
            ),
        ));
        assert!(render_frame(&ds, 0).is_err(), "short planar YBR rejected");

        // interleaved 4:4:4 shorter than rows×cols×3
        let mut ds = color_image("YBR_FULL", 3, 8, &[128, 128, 128, 128, 128, 128], 0);
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![0u8; 3])),
            ),
        ));
        assert!(
            render_frame(&ds, 0).is_err(),
            "short interleaved YBR rejected"
        );

        // planar 4:4:4 happy path: two neutral pixels across three planes
        let ds = color_image("YBR_FULL", 3, 8, &[128, 128, 128, 128, 128, 128], 1);
        let image = render_frame(&ds, 0).unwrap();
        let px = &image.as_bytes()[0..3];
        assert_eq!(px, &[128, 128, 128], "planar neutral is grey");
    }

    #[test]
    fn palette_render_rejects_a_non_single_sample_frame() {
        let ds = color_image("PALETTE COLOR", 2, 8, &[0, 0], 0);
        assert!(render_frame(&ds, 0).is_err());
    }

    #[test]
    fn a_short_grayscale_frame_is_a_typed_error_not_a_panic() {
        // 8x8 16-bit needs 128 bytes. A single 64-byte fragment under a native
        // syntax passes the encapsulation gate and reaches the pixel pass with a
        // buffer shorter than rows*columns*unit; the min/max slice used to panic
        // with "range end index out of range" (no panic, no blank).
        let mut ds = gray_image(8, 8, 16, &[], Some(128.0), Some(256.0));
        ds.remove(&Tag::PIXEL_DATA);
        let fragments = ds.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        fragments.push_fragment(std::sync::Arc::new(
            crate::model::buffer::MemoryBuffer::from(vec![0u8; 64]),
        ));
        let error = render_frame(&ds, 0).expect_err("a 64-byte frame cannot fill 8x8x16");
        assert!(error.to_string().contains("shorter"), "{error}");
    }

    #[test]
    fn a_short_colour_frame_is_a_typed_error_not_a_panic() {
        // RGB 2x2 needs 12 bytes; a 2-byte fragment passes the encapsulation gate
        // and reaches the colour assembly path short of its shape.
        let mut ds = color_image("RGB", 3, 8, &[1, 2, 3, 4, 5, 6], 0);
        ds.remove(&Tag::PIXEL_DATA);
        let fragments = ds.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        fragments.push_fragment(std::sync::Arc::new(
            crate::model::buffer::MemoryBuffer::from(vec![0u8; 2]),
        ));
        let error = render_frame(&ds, 0).expect_err("a 2-byte frame cannot fill 2x2 RGB");
        assert!(error.to_string().contains("shorter"), "{error}");
    }

    // -- P1: metadata snapshot and pull API --------------------------------

    #[test]
    fn image_info_reports_a_top_level_window() {
        let ds = gray_image(2, 1, 16, &[0, 1000], Some(500.0), Some(1000.0));
        let info = ImageInfo::from_dataset(&ds, 0).unwrap();
        assert_eq!((info.width, info.height), (2, 1));
        assert_eq!(info.frames, 1);
        assert_eq!(
            info.photometric,
            crate::pixel::photometric::PhotometricInterpretation::Monochrome2
        );
        assert_eq!(info.depth.allocated, 16);
        assert_eq!(info.window, Some((500.0, 1000.0)));
        assert_eq!(info.window_source, WindowSource::Dataset);
        assert_eq!(info.rescale, Some((1.0, 0.0)));
        assert!(!info.modality_lut);
        assert!(!info.invert);
    }

    #[test]
    fn image_info_reports_a_functional_group_window() {
        let mut ds = gray_image(2, 2, 8, &[10, 20, 30, 40], None, None);
        put_per_frame_windows(&mut ds, &[(100.0, 50.0), (200.0, 20.0)]);
        let info = ImageInfo::from_dataset(&ds, 1).unwrap();
        assert_eq!(info.window, Some((200.0, 20.0)));
        assert_eq!(info.window_source, WindowSource::FunctionalGroup);
    }

    #[test]
    fn image_info_reports_the_image_pixel_value_window() {
        let mut ds = gray_image(2, 2, 8, &[10, 20, 30, 40], None, None);
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, 10u16);
        ds.insert_value(Tag::LARGEST_IMAGE_PIXEL_VALUE, 40u16);
        let info = ImageInfo::from_dataset(&ds, 0).unwrap();
        assert_eq!(info.window_source, WindowSource::ImagePixelValue);
        assert!(
            info.window.is_some(),
            "pixel values pin the window endpoints"
        );
    }

    #[test]
    fn image_info_leaves_an_automatic_window_unresolved() {
        let ds = gray_image(2, 2, 8, &[10, 20, 30, 40], None, None);
        let info = ImageInfo::from_dataset(&ds, 0).unwrap();
        assert_eq!(info.window, None);
        assert_eq!(info.window_source, WindowSource::Auto);

        // The render resolves min/max, so the pull API reports a window.
        let image = DicomImage::from_dataset(&ds).unwrap();
        let rendered = image.render_with_info().unwrap();
        assert_eq!(rendered.info.window_source, WindowSource::Auto);
        assert!(rendered.info.window.is_some(), "render resolves the window");
        assert_eq!(
            rendered.image.as_bytes(),
            image.render().unwrap().as_bytes()
        );
    }

    #[test]
    fn image_info_reports_a_voi_lut() {
        let mut ds = gray_image(1, 1, 8, &[0], None, None);
        put_voi_lut(&mut ds, 0, &[0, 255]);
        let info = ImageInfo::from_dataset(&ds, 0).unwrap();
        assert_eq!(info.window, None, "a LUT is not a window function");
        assert_eq!(info.window_source, WindowSource::VoiLut);

        let rendered = DicomImage::from_dataset(&ds)
            .unwrap()
            .render_with_info()
            .unwrap();
        assert_eq!(rendered.info.window_source, WindowSource::VoiLut);
        assert_eq!(rendered.info.window, None);
    }

    #[test]
    fn image_info_omits_rescale_when_a_modality_lut_applies() {
        let mut ds = gray_image(1, 1, 8, &[0], Some(128.0), Some(256.0));
        put_modality_lut(&mut ds, 0, &[0, 255]);
        let info = ImageInfo::from_dataset(&ds, 0).unwrap();
        assert!(info.modality_lut);
        assert_eq!(info.rescale, None, "the LUT replaces slope/intercept");
    }

    #[test]
    fn image_info_is_colour_aware() {
        let ds = color_image("RGB", 3, 8, &[255, 0, 0], 0);
        let info = ImageInfo::from_dataset(&ds, 0).unwrap();
        assert_eq!(
            info.photometric,
            crate::pixel::photometric::PhotometricInterpretation::Rgb
        );
        assert_eq!(info.window, None);
        assert_eq!(info.window_source, WindowSource::None);
        assert_eq!(info.rescale, None);
        assert!(!info.modality_lut);
    }

    #[test]
    fn image_info_treats_palette_as_colour_output() {
        let mut ds = gray_image(1, 1, 8, &[0], Some(1.0), Some(1.0));
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "PALETTE COLOR");
        let info = ImageInfo::from_dataset(&ds, 0).unwrap();
        assert_eq!(
            info.photometric,
            crate::pixel::photometric::PhotometricInterpretation::PaletteColor
        );
        assert_eq!(info.window_source, WindowSource::None);
    }

    #[test]
    fn render_with_info_reports_a_window_override() {
        let ds = gray_image(1, 1, 16, &[1000], Some(2000.0), Some(4000.0));
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        image.set_window(1000.0, 2.0);
        let rendered = image.render_with_info().unwrap();
        assert_eq!(rendered.info.window, Some((1000.0, 2.0)));
        assert_eq!(rendered.info.window_source, WindowSource::Explicit);
        assert_eq!(rendered.info.voi_function, VoiFunction::Linear);
    }

    #[test]
    fn render_with_info_reports_an_invert_override() {
        let ds = gray_image(1, 1, 8, &[0], Some(127.5), Some(255.0));
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        image.set_invert(true);
        let rendered = image.render_with_info().unwrap();
        assert!(rendered.info.invert, "the override is reported");
        assert_eq!(rendered.image.as_bytes()[0], 255);
    }

    #[test]
    fn dicom_image_exposes_its_dataset_and_sop_uid() {
        let mut ds = gray_image(1, 1, 8, &[0], Some(128.0), Some(256.0));
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4");
        let image = DicomImage::from_dataset(&ds).unwrap();
        assert!(image.dataset().contains(&Tag::SOP_INSTANCE_UID));
        assert_eq!(
            image.info().unwrap().sop_instance_uid.as_deref(),
            Some("1.2.3.4")
        );
    }

    #[test]
    fn rendered_image_derefs_and_splits() {
        let ds = gray_image(2, 2, 8, &[0, 1, 2, 3], Some(2.0), Some(4.0));
        let image = DicomImage::from_dataset(&ds).unwrap();
        let rendered = image.render_with_info().unwrap();
        assert_eq!(rendered.width(), 2);
        assert_eq!(rendered.info.frame, 0);
        let (info, raw) = rendered.into_parts();
        assert_eq!(info.width, raw.width());
    }

    #[test]
    fn rendering_survives_dropping_and_deleting_the_source_file() {
        use crate::io::file::{DicomFile, FileReadOption, ReadOptions};
        use crate::io::writer::WriteOptions;

        let samples: Vec<u16> = (0..64 * 64).map(|i| (i % 4096) as u16).collect();
        let mut ds = gray_image(64, 64, 16, &samples, Some(2048.0), Some(4096.0));
        ds.insert_str(
            Tag::SOP_CLASS_UID,
            Vr::Ui,
            crate::uids::SECONDARY_CAPTURE_IMAGE_STORAGE,
        );
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        let bytes = DicomFile::from_dataset(ds)
            .to_bytes(&WriteOptions::default())
            .unwrap();
        let path = std::env::temp_dir().join(format!(
            "radicom-render-lifetime-{}-{}.dcm",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, &bytes).unwrap();
        let options = ReadOptions {
            read: FileReadOption::ReadLargeOnDemand,
            large_object_size: 1024,
            ..ReadOptions::default()
        };
        let file = DicomFile::open_with_options(&path, &options).unwrap();
        let image = DicomImage::from_dataset(&file.dataset).unwrap();
        let before = image.render().unwrap();
        drop(file);
        let _ = std::fs::remove_file(&path);

        let after = image.render().unwrap();
        assert_eq!(
            after.as_bytes(),
            before.as_bytes(),
            "lazy file windows keep reading after the source is gone"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn open_with_options_reads_through_lazy_windows() {
        use crate::io::file::{DicomFile, FileReadOption, ReadOptions};
        use crate::io::writer::WriteOptions;

        let samples: Vec<u16> = (0..16).map(|i| i * 1000).collect();
        let mut ds = gray_image(4, 4, 16, &samples, Some(8000.0), Some(16000.0));
        ds.insert_str(
            Tag::SOP_CLASS_UID,
            Vr::Ui,
            crate::uids::SECONDARY_CAPTURE_IMAGE_STORAGE,
        );
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.6");
        let expected = DicomImage::from_dataset(&ds).unwrap().render().unwrap();
        let bytes = DicomFile::from_dataset(ds)
            .to_bytes(&WriteOptions::default())
            .unwrap();
        let path = stream_temp_path("dcm");
        std::fs::write(&path, &bytes).unwrap();
        let options = ReadOptions {
            read: FileReadOption::ReadLargeOnDemand,
            large_object_size: 1024,
            ..ReadOptions::default()
        };
        let image = DicomImage::open_with_options(&path, &options).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(image.render().unwrap().as_bytes(), expected.as_bytes());
    }

    // -- P2: typed input, bands, sinks -------------------------------------

    fn engine_image(ds: &Dataset, params: &RenderParams) -> RawImage {
        let decoded = DecodedFrame::decode(ds, 0).unwrap();
        render_to_image(decoded.reader(), decoded.info(), params).unwrap()
    }

    fn ne_bytes(values: &[u16]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_ne_bytes())
            .collect()
    }

    #[test]
    fn band_engine_matches_grayscale_rendering() {
        let frames = [
            gray_image(
                3,
                2,
                8,
                &[0, 40, 80, 120, 200, 255],
                Some(128.0),
                Some(256.0),
            ),
            gray_image(
                3,
                2,
                16,
                &[0, 1000, 2048, 3000, 4095, 17],
                Some(2048.0),
                Some(4096.0),
            ),
            // automatic window: params resolve it before the band render
            gray_image(3, 2, 8, &[0, 40, 80, 120, 200, 255], None, None),
            gray_image_32(2, 2, true, &[1, 0xFFFF_FFFF, 0x8000_0000, 5], 0.0, 4.0),
            single_bit_image(3, 1, &[0b101]),
        ];
        for ds in &frames {
            let expected = render_frame_legacy(ds, 0).unwrap();
            let actual = engine_image(ds, &RenderParams::from_dataset(ds, 0).unwrap());
            assert_eq!(
                actual.as_bytes(),
                expected.as_bytes(),
                "band engine matches the whole-frame grayscale path"
            );
        }
    }

    #[test]
    fn band_engine_matches_colour_rendering() {
        let ybr_full_16 = ybr_full_image(2, 1, 0, &ne_bytes(&[100, 128, 128, 100, 128, 128]));
        let frames = [
            color_image("RGB", 3, 8, &[255, 0, 0, 0, 255, 0, 0, 0, 255], 0),
            color_image(
                "RGB",
                3,
                16,
                &[0, 0, 0, 65535, 0, 0, 0, 65535, 0, 1, 2, 3],
                0,
            ),
            // planar RGB: R plane [255, 0], G plane [0, 255], B plane [0, 0]
            color_image("RGB", 3, 8, &[255, 0, 0, 255, 0, 0], 1),
            palette_image(),
            ybr_full_image(2, 1, 0, &[100, 128, 128, 100, 128, 128]),
            ybr_full_image(2, 1, 1, &[100, 100, 128, 128, 128, 128]),
            ybr422_image("YBR_FULL_422", 2, &[100, 100, 128, 128]),
            ybr422_image("YBR_PARTIAL_422", 2, &[100, 100, 128, 128]),
            ybr420_image(2, 2, &[100, 100, 100, 100, 128, 128]),
        ];
        for ds in &frames {
            let expected = render_frame_legacy(ds, 0).unwrap();
            let actual = engine_image(ds, &RenderParams::from_dataset(ds, 0).unwrap());
            assert_eq!(
                actual.as_bytes(),
                expected.as_bytes(),
                "band engine matches the whole-frame colour path"
            );
        }
        let expected = render_frame_legacy(&ybr_full_16, 0).unwrap();
        let actual = engine_image(
            &ybr_full_16,
            &RenderParams::from_dataset(&ybr_full_16, 0).unwrap(),
        );
        assert_eq!(actual.as_bytes(), expected.as_bytes(), "16-bit YBR");
    }

    #[test]
    fn band_engine_matches_overlay_compositing() {
        let ds = image_with_embedded_overlay(&[(0, 0), (2, 3)]);
        let expected = render_frame_with_overlays_legacy(&ds, 0, DEFAULT_OVERLAY_COLOR).unwrap();
        let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
        params.overlays = engine::load_overlays(&ds, &OverlayData::from_dataset(&ds), 0);
        params.overlay_color = DEFAULT_OVERLAY_COLOR;
        let actual = engine_image(&ds, &params);
        assert_eq!(actual.as_bytes(), expected.as_bytes());
    }

    #[test]
    fn band_engine_matches_colormap_output() {
        let ds = gray_image(2, 1, 8, &[0, 200], Some(128.0), Some(256.0));
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
        let tables = [
            ColorTable::monochrome2(),
            ColorTable::from_entries([crate::pixel::Color32::new(255, 0, 0); 256]),
        ];
        for table in tables {
            params.colormap = Some(table.clone());
            image.set_colormap(Some(table));
            assert_eq!(
                engine_image(&ds, &params).as_bytes(),
                image.render().unwrap().as_bytes()
            );
        }
    }

    #[test]
    fn band_engine_matches_transform_and_scale() {
        let ds = gray_image(
            4,
            3,
            8,
            &[0, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200, 220],
            Some(128.0),
            Some(256.0),
        );
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        image.transform().rotate(180);
        image.transform().flip_x = true;
        image.transform().pan.x = 1.0;
        image.transform().pan.y = 1.0;
        image.transform().scale = 1.25;
        image.set_scale(1.5);
        let transform = image.transform().clone();
        let expected = image.render().unwrap();
        let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
        params.transform = transform;
        params.scale = 1.5;
        let actual = engine_image(&ds, &params);
        assert_eq!(
            (actual.width(), actual.height()),
            (expected.width(), expected.height())
        );
        assert_eq!(actual.as_bytes(), expected.as_bytes());
    }

    /// The whole-frame geometry operators, kept as the byte reference for the
    /// fused band path (design §6.3, §15): render the source frame, then
    /// `SpatialTransform::apply_to` and `RawImage::scaled` in that order.
    fn geometry_reference(
        reader: &FrameReader,
        info: &ImageInfo,
        params: &RenderParams,
    ) -> RawImage {
        let mut source = RawImage::new(
            info.width,
            info.height,
            vec![0u8; info.width as usize * info.height as usize * 4],
        );
        {
            let mut sink = RawImageSink::new(&mut source);
            engine::render_identity_into(
                reader,
                info,
                params,
                (info.width, info.height),
                (0, 0),
                None,
                &mut sink,
            )
            .unwrap();
        }
        let (display_width, display_height) = engine::display_dimensions(info);
        let source = if (display_width, display_height) != (info.width, info.height) {
            let bytes = bilinear_bgra32(
                source.as_bytes(),
                info.width as usize,
                info.height as usize,
                display_width as usize,
                display_height as usize,
            );
            RawImage::new(display_width, display_height, bytes)
        } else {
            source
        };
        let image = if params.transform.changes_pixels() {
            params.transform.apply_to(&source)
        } else {
            source
        };
        if engine::valid_scale(params.scale) {
            image.scaled(params.scale)
        } else {
            image
        }
    }

    /// Every rotation, flip pair and a pan that both shifts and exposes black.
    fn geometry_transforms() -> Vec<SpatialTransform> {
        let mut transforms = Vec::new();
        for rotation in [0, 90, 180, 270] {
            for (flip_x, flip_y) in [(false, false), (true, false), (false, true), (true, true)] {
                for (x, y) in [(0.0, 0.0), (1.0, 1.0), (-2.0, 1.0)] {
                    transforms.push(SpatialTransform {
                        scale: 1.0,
                        rotation,
                        flip_x,
                        flip_y,
                        pan: Point2 { x, y },
                    });
                }
            }
        }
        transforms
    }

    /// A 3-sample frame with a non-uniform colour ramp.
    fn rgb_frame(width: u16, height: u16, bits: u16) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 3u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "RGB");
        ds.insert_value(Tag::ROWS, height);
        ds.insert_value(Tag::COLUMNS, width);
        ds.insert_value(Tag::BITS_ALLOCATED, bits);
        ds.insert_value(Tag::BITS_STORED, bits);
        ds.insert_value(Tag::HIGH_BIT, bits - 1);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_value(Tag::PLANAR_CONFIGURATION, 0u16);
        let mut bytes = Vec::new();
        for index in 0..width as usize * height as usize * 3 {
            let value = ((index * 37) % 256) as u16;
            if bits == 8 {
                bytes.push(value as u8);
            } else {
                bytes.extend_from_slice(&(value * 257).to_ne_bytes());
            }
        }
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes)),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    /// Frames covering every photometric path, so one geometry matrix proves the
    /// fused mapping rather than one conversion.
    fn geometry_frames() -> Vec<(&'static str, Dataset)> {
        let mut frames = vec![
            (
                "mono8",
                gray_image(
                    4,
                    3,
                    8,
                    &[0, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200, 220],
                    Some(128.0),
                    Some(256.0),
                ),
            ),
            (
                "mono16",
                gray_image(
                    3,
                    2,
                    16,
                    &[0, 1000, 2000, 3000, 4000, 5000],
                    Some(2500.0),
                    Some(5000.0),
                ),
            ),
            ("rgb8", rgb_frame(3, 2, 8)),
            ("palette", palette_image()),
            ("overlay", image_with_embedded_overlay(&[(0, 0), (2, 3)])),
            (
                "ybr422",
                ybr422_image_of("YBR_FULL_422", 4, 2, &[100u8; 16]),
            ),
            (
                "ybr420",
                ybr420_image(
                    4,
                    2,
                    &[100, 90, 110, 120, 100, 90, 110, 120, 128, 120, 130, 140],
                ),
            ),
        ];
        // 5x2, LSB first: row0 [1,0,1,1,0], row1 [0,1,0,1,1].
        let mut packed = vec![0u8; 2];
        for (bit, value) in [1u8, 0, 1, 1, 0, 0, 1, 0, 1, 1].into_iter().enumerate() {
            if value == 1 {
                packed[bit / 8] |= 1 << (bit % 8);
            }
        }
        frames.push(("one_bit", single_bit_image(5, 2, &packed)));
        frames
    }

    #[test]
    fn fused_geometry_matches_the_whole_frame_operators() {
        let scales = [(1.0, 1.0), (1.25, 1.0), (1.0, 0.75), (1.5, 1.2), (0.5, 2.0)];
        for (name, ds) in geometry_frames() {
            let decoded = DecodedFrame::decode(&ds, 0).unwrap();
            let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
            // Overlays composite in source coordinates before the transform, so a
            // scaled band still puts them where the whole-frame render does.
            params.overlays = engine::load_overlays(&ds, &OverlayData::from_dataset(&ds), 0);
            for transform in geometry_transforms() {
                for (first, second) in scales {
                    params.transform = transform.clone();
                    params.transform.scale = first;
                    params.scale = second;
                    let expected = geometry_reference(decoded.reader(), decoded.info(), &params);
                    let actual = engine_image(&ds, &params);
                    assert_eq!(
                        (actual.width(), actual.height()),
                        (expected.width(), expected.height()),
                        "{name} rotation {} pan {:?} scale {first}/{second}",
                        transform.rotation,
                        transform.pan
                    );
                    assert_eq!(
                        actual.as_bytes(),
                        expected.as_bytes(),
                        "{name} rotation {} flips {}/{} pan {:?} scale {first}/{second}",
                        transform.rotation,
                        transform.flip_x,
                        transform.flip_y,
                        transform.pan
                    );
                }
            }
        }
    }

    #[test]
    fn fused_geometry_matches_the_reference_with_pixel_aspect_ratio() {
        let scales = [(1.0, 1.0), (1.25, 1.0), (1.0, 0.75), (0.5, 1.5)];
        for ratio in ["2\\1", "1\\2"] {
            let mut ds = gray_image(
                4,
                3,
                8,
                &[0, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200, 220],
                Some(128.0),
                Some(256.0),
            );
            ds.insert_str(Tag::PIXEL_ASPECT_RATIO, Vr::Is, ratio);
            let decoded = DecodedFrame::decode(&ds, 0).unwrap();
            let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
            for rotation in [0, 90, 180, 270] {
                for (flip_x, flip_y) in [(false, false), (true, true)] {
                    for pan in [Point2 { x: 0.0, y: 0.0 }, Point2 { x: 1.0, y: -2.0 }] {
                        for (first, second) in scales {
                            params.transform = SpatialTransform {
                                scale: first,
                                rotation,
                                flip_x,
                                flip_y,
                                pan,
                            };
                            params.scale = second;
                            let expected =
                                geometry_reference(decoded.reader(), decoded.info(), &params);
                            let actual = engine_image(&ds, &params);
                            assert_eq!(
                                actual.as_bytes(),
                                expected.as_bytes(),
                                "PAR {ratio} rotation {rotation} flips {flip_x}/{flip_y} pan {pan:?} scale {first}/{second}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fused_geometry_matches_the_reference_with_a_band_budget_of_one() {
        let scales = [(1.0, 1.0), (1.5, 1.2), (0.5, 2.0)];
        for (name, ds) in geometry_frames() {
            let decoded = DecodedFrame::decode(&ds, 0).unwrap();
            let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
            params.band_bytes = 1;
            for transform in geometry_transforms().into_iter().step_by(5) {
                for (first, second) in scales {
                    params.transform = transform.clone();
                    params.transform.scale = first;
                    params.scale = second;
                    let expected = geometry_reference(decoded.reader(), decoded.info(), &params);
                    let actual = engine_image(&ds, &params);
                    assert_eq!(
                        actual.as_bytes(),
                        expected.as_bytes(),
                        "{name} with one-row bands"
                    );
                }
            }
        }
    }

    #[test]
    fn fused_geometry_matches_the_colormap_and_scale_path() {
        let ds = gray_image(
            4,
            3,
            8,
            &[0, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200, 220],
            Some(128.0),
            Some(256.0),
        );
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
        params.colormap = Some(ColorTable::from_entries(std::array::from_fn(|index| {
            crate::pixel::Color32::new(index as u8, 0, 255 - index as u8)
        })));
        params.transform.rotation = 270;
        params.transform.flip_y = true;
        params.transform.scale = 1.5;
        params.scale = 0.75;
        let expected = geometry_reference(decoded.reader(), decoded.info(), &params);
        let actual = engine_image(&ds, &params);
        assert!(!actual.as_bytes().is_empty());
        assert_eq!(actual.as_bytes(), expected.as_bytes());
    }

    #[test]
    fn fused_single_pixel_regions_match_the_whole_frame_render() {
        let ds = gray_image(
            4,
            3,
            8,
            &[0, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200, 220],
            Some(128.0),
            Some(256.0),
        );
        for angle in [0, 90, 180, 270] {
            let mut image = DicomImage::from_dataset(&ds).unwrap();
            image.transform().rotate(angle);
            image.transform().flip_y = true;
            image.transform().pan = Point2 { x: 1.0, y: 1.0 };
            image.transform().scale = 1.5;
            image.set_scale(0.75);
            let full = image.render().unwrap();
            for y in 0..full.height() {
                for x in 0..full.width() {
                    let rect = PixelRect::new(x, y, 1, 1);
                    let mut sink = CollectSink::default();
                    image.render_region_into(rect, &mut sink).unwrap();
                    assert_eq!(sink.layout.unwrap().origin, (x, y), "angle {angle}");
                    let rows: Vec<Vec<u8>> = sink.rows.into_iter().map(|(_, row)| row).collect();
                    assert_eq!(
                        rows,
                        full_pixel_rows(&full, rect),
                        "angle {angle} at ({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn fused_subsampled_regions_match_the_whole_frame_render() {
        let frames = [
            ybr422_image_of("YBR_FULL_422", 4, 2, &[100u8; 16]),
            ybr420_image(
                4,
                2,
                &[100, 90, 110, 120, 100, 90, 110, 120, 128, 120, 130, 140],
            ),
        ];
        for ds in frames {
            for angle in [0, 90] {
                let mut image = DicomImage::from_dataset(&ds).unwrap();
                image.transform().rotate(angle);
                image.transform().pan = Point2 { x: 1.0, y: 1.0 };
                let full = image.render().unwrap();
                for y in 0..full.height() {
                    for x in 0..full.width() {
                        let rect = PixelRect::new(x, y, 1, 1);
                        let mut sink = CollectSink::default();
                        image.render_region_into(rect, &mut sink).unwrap();
                        let rows: Vec<Vec<u8>> =
                            sink.rows.into_iter().map(|(_, row)| row).collect();
                        assert_eq!(
                            rows,
                            full_pixel_rows(&full, rect),
                            "angle {angle} at ({x}, {y})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn render_into_matches_render() {
        let ds = gray_image(3, 2, 16, &[1, 2, 3, 4, 5, 6], Some(3.0), Some(6.0));
        let image = DicomImage::from_dataset(&ds).unwrap();
        let expected = image.render().unwrap();
        let mut output = RawImage::new(
            expected.width(),
            expected.height(),
            vec![0u8; expected.as_bytes().len()],
        );
        image
            .render_into(&mut RawImageSink::new(&mut output))
            .unwrap();
        assert_eq!(output.as_bytes(), expected.as_bytes());
    }

    #[test]
    fn band_size_does_not_change_the_output() {
        let samples: Vec<u16> = (0..64 * 8).map(|i| (i % 4096) as u16).collect();
        let ds = gray_image(64, 8, 16, &samples, Some(2048.0), Some(4096.0));
        let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
        let wide = engine_image(&ds, &params);
        params.band_bytes = 1;
        let narrow = engine_image(&ds, &params);
        assert_eq!(wide.as_bytes(), narrow.as_bytes());
        assert_eq!((narrow.width(), narrow.height()), (64, 8));
    }

    #[test]
    fn band_engine_never_materializes_the_pixel_buffer() {
        use crate::model::buffer::ByteBuffer;
        use std::borrow::Cow;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct CountingBuffer {
            inner: crate::model::buffer::MemoryBuffer,
            reads: std::sync::Arc<AtomicUsize>,
        }

        impl ByteBuffer for CountingBuffer {
            fn size(&self) -> u64 {
                self.inner.size()
            }
            fn is_memory(&self) -> bool {
                true
            }
            fn data(&self) -> std::io::Result<Cow<'_, [u8]>> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.inner.data()
            }
            fn as_slice(&self) -> Option<&[u8]> {
                self.inner.as_slice()
            }
            fn borrowed_range(&self, offset: u64, len: usize) -> Option<&[u8]> {
                self.inner.borrowed_range(offset, len)
            }
            fn get_byte_range(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
                self.inner.get_byte_range(offset, buf)
            }
        }

        let samples: Vec<u8> = (0..16 * 16).map(|i| (i % 256) as u8).collect();
        let mut ds = gray_image(16, 16, 8, &[], Some(128.0), Some(256.0));
        let reads = std::sync::Arc::new(AtomicUsize::new(0));
        let counting: crate::model::buffer::SharedBuffer = std::sync::Arc::new(CountingBuffer {
            inner: crate::model::buffer::MemoryBuffer::from(samples),
            reads: reads.clone(),
        });
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(Tag::PIXEL_DATA, Vr::Ob, counting),
        ));

        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let params = RenderParams::from_dataset(&ds, 0).unwrap();
        let image = render_to_image(decoded.reader(), decoded.info(), &params).unwrap();
        assert_eq!(image.as_bytes().len(), 16 * 16 * 4);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "the band engine must not materialize the pixel buffer"
        );

        // A rotated and scaled render maps its bands through `read_rect`, which
        // reads byte ranges too: geometry never materializes the frame either.
        let mut params = params;
        params.transform.rotation = 90;
        params.transform.flip_x = true;
        params.scale = 1.5;
        let image = render_to_image(decoded.reader(), decoded.info(), &params).unwrap();
        assert_eq!((image.width(), image.height()), (24, 24));
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "the fused geometry path must not materialize the pixel buffer"
        );
    }

    #[test]
    fn decode_frame_reads_raw_source_rows() {
        let ds = gray_image(2, 2, 16, &[1, 2, 3, 4], Some(2.0), Some(4.0));
        let image = DicomImage::from_dataset(&ds).unwrap();
        let decoded = image.decode_frame(0).unwrap();
        assert_eq!(decoded.info().width, 2);
        assert_eq!(decoded.reader().layout().format, FrameFormat::Mono);
        let mut scratch = Vec::new();
        let band = decoded.reader().read_band(1, 1, &mut scratch).unwrap();
        assert_eq!(band.bytes, ne_bytes(&[3, 4]).as_slice());
    }

    #[test]
    fn render_frame_view_matches_render() {
        let ds = gray_image(2, 1, 8, &[10, 200], Some(128.0), Some(256.0));
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let layout = *decoded.reader().layout();
        let mut scratch = Vec::new();
        let frame = decoded
            .reader()
            .read_band(0, 1, &mut scratch)
            .unwrap()
            .bytes
            .to_vec();
        let view = FrameView::new(layout, &frame).unwrap();
        let params = RenderParams::from_dataset(&ds, 0).unwrap();
        let mut image = RawImage::new(2, 1, vec![0u8; 8]);
        {
            let mut sink = RawImageSink::new(&mut image);
            render_frame_view(&view, decoded.info(), &params, &mut sink).unwrap();
        }
        assert_eq!(image.as_bytes(), render_frame(&ds, 0).unwrap().as_bytes());
    }

    // -- P3: streaming export ---------------------------------------------

    fn stream_temp_path(extension: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "radicom-render-stream-{}-{nanos}.{extension}",
            std::process::id()
        ))
    }

    /// Minimal PNG reader: (width, height, is-RGB, decompressed scanlines).
    fn read_streamed_png(bytes: &[u8]) -> (u32, u32, bool, Vec<u8>) {
        use std::io::Read;
        assert_eq!(
            &bytes[..8],
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
        );
        let mut pos = 8;
        let mut idat = Vec::new();
        let (mut width, mut height, mut color) = (0, 0, false);
        let mut bit_depth = 8;
        let mut color_type = 0;
        while pos + 12 <= bytes.len() {
            let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            let kind = &bytes[pos + 4..pos + 8];
            let data = &bytes[pos + 8..pos + 8 + len];
            match kind {
                b"IHDR" => {
                    width = u32::from_be_bytes(data[0..4].try_into().unwrap());
                    height = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    bit_depth = data[8];
                    color_type = data[9];
                    color = matches!(color_type, 2 | 6);
                }
                b"IDAT" => idat.extend_from_slice(data),
                b"IEND" => break,
                _ => {}
            }
            pos += 12 + len;
        }
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(idat.as_slice())
            .read_to_end(&mut raw)
            .unwrap();
        let bpp = match (bit_depth, color_type) {
            (8, 0) => 1,
            (16, 0) => 2,
            (8, 2) => 3,
            (16, 6) => 8,
            _ => panic!("unexpected PNG layout {bit_depth}/{color_type}"),
        };
        let row_bytes = width as usize * bpp;
        let mut unfiltered = Vec::with_capacity(raw.len());
        let mut prev = vec![0u8; row_bytes];
        for scanline in raw.chunks(row_bytes + 1) {
            let filter = scanline[0];
            let mut row = scanline[1..].to_vec();
            for index in 0..row.len() {
                let left = if index >= bpp { row[index - bpp] } else { 0 };
                let above = prev[index];
                row[index] = match filter {
                    0 => row[index],
                    1 => row[index].wrapping_add(left),
                    2 => row[index].wrapping_add(above),
                    _ => panic!("unexpected PNG filter {filter}"),
                };
            }
            unfiltered.push(0);
            unfiltered.extend_from_slice(&row);
            prev = row;
        }
        (width, height, color, unfiltered)
    }

    fn expected_scanlines(image: &RawImage, color: bool) -> Vec<u8> {
        let mut out = Vec::new();
        for y in 0..image.height() {
            out.push(0);
            for x in 0..image.width() {
                let i = ((y * image.width() + x) * 4) as usize;
                let pixel = &image.as_bytes()[i..i + 4];
                if color {
                    out.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
                } else {
                    out.push(pixel[0]);
                }
            }
        }
        out
    }

    fn png_filter_bytes(bytes: &[u8], row_bytes: usize) -> Vec<u8> {
        use std::io::Read;
        let mut pos = 8;
        let mut idat = Vec::new();
        while pos + 12 <= bytes.len() {
            let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            if &bytes[pos + 4..pos + 8] == b"IDAT" {
                idat.extend_from_slice(&bytes[pos + 8..pos + 8 + len]);
            }
            pos += 12 + len;
        }
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(idat.as_slice())
            .read_to_end(&mut raw)
            .unwrap();
        raw.chunks(row_bytes + 1)
            .map(|scanline| scanline[0])
            .collect()
    }

    #[test]
    fn dicom_image_save_streams_png_gray_and_rgb() {
        let gray = gray_image(
            3,
            2,
            16,
            &[0, 1000, 2000, 3000, 4000, 500],
            Some(2000.0),
            Some(4000.0),
        );
        let image = DicomImage::from_dataset(&gray).unwrap();
        let expected = image.render().unwrap();
        let path = stream_temp_path("png");
        image.save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let (width, height, color, raw) = read_streamed_png(&bytes);
        assert_eq!((width, height, color), (3, 2, false));
        assert_eq!(raw, expected_scanlines(&expected, false));

        let rgb = color_image("RGB", 3, 8, &[255, 0, 0, 0, 255, 0], 0);
        let image = DicomImage::from_dataset(&rgb).unwrap();
        let expected = image.render().unwrap();
        let path = stream_temp_path("png");
        image.save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let (width, height, color, raw) = read_streamed_png(&bytes);
        assert_eq!((width, height, color), (2, 1, true));
        assert_eq!(raw, expected_scanlines(&expected, true));
    }

    #[test]
    fn rendered_image_save_keeps_a_colormap_as_rgb() {
        let ds = gray_image(2, 1, 8, &[0, 200], Some(128.0), Some(256.0));
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        let red = ColorTable::from_entries([crate::pixel::Color32::new(255, 0, 0); 256]);
        image.set_colormap(Some(red));
        let rendered = image.render_with_info().unwrap();
        let path = stream_temp_path("png");
        rendered.save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let (_, _, color, raw) = read_streamed_png(&bytes);
        assert!(color, "a non-grey colormap is colour output");
        assert_eq!(raw, expected_scanlines(&rendered.image, true));
    }

    #[test]
    fn dicom_image_save_streams_a_top_down_bmp() {
        let ds = gray_image(
            3,
            2,
            16,
            &[0, 1000, 2000, 3000, 4000, 500],
            Some(2000.0),
            Some(4000.0),
        );
        let image = DicomImage::from_dataset(&ds).unwrap();
        let expected = image.render().unwrap();
        let path = stream_temp_path("bmp");
        image.save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(&bytes[..2], b"BM");
        assert_eq!(i32::from_le_bytes(bytes[22..26].try_into().unwrap()), -2);
        let mut pos = 54;
        for y in 0..2u32 {
            let row_start = (y * 3 * 4) as usize;
            for x in 0..3usize {
                let i = row_start + x * 4;
                assert_eq!(
                    &bytes[pos..pos + 3],
                    &[
                        expected.as_bytes()[i],
                        expected.as_bytes()[i + 1],
                        expected.as_bytes()[i + 2]
                    ]
                );
                pos += 3;
            }
            pos += 3; // 9 row bytes padded to 12
        }
    }

    // -- P4: regions -------------------------------------------------------

    #[derive(Default)]
    struct CollectSink {
        layout: Option<ImageLayout>,
        rows: Vec<(u32, Vec<u8>)>,
    }

    impl ImageSink for CollectSink {
        fn begin(&mut self, _info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
            self.layout = Some(layout);
            Ok(())
        }

        fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error> {
            self.rows.push((y, row.to_vec()));
            Ok(())
        }

        fn end(&mut self) -> Result<(), Error> {
            Ok(())
        }
    }

    fn full_pixel_rows(image: &RawImage, rect: PixelRect) -> Vec<Vec<u8>> {
        (0..rect.height)
            .map(|row| {
                let start =
                    ((rect.y + row) as usize * image.width() as usize + rect.x as usize) * 4;
                image.as_bytes()[start..start + rect.width as usize * 4].to_vec()
            })
            .collect()
    }

    #[test]
    fn identity_region_matches_the_full_render() {
        let ds = gray_image(
            4,
            3,
            16,
            &[0, 100, 200, 300, 400, 500, 600, 700, 800, 900, 1000, 1100],
            Some(600.0),
            Some(1200.0),
        );
        let full = render_frame(&ds, 0).unwrap();
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let params = RenderParams::from_dataset(&ds, 0).unwrap();
        let rect = PixelRect::new(1, 1, 2, 2);
        let mut sink = CollectSink::default();
        render_region_into(decoded.reader(), decoded.info(), &params, rect, &mut sink).unwrap();
        let layout = sink.layout.unwrap();
        assert_eq!((layout.width, layout.height, layout.origin), (2, 2, (1, 1)));
        assert!(!layout.color);
        let rows: Vec<Vec<u8>> = sink.rows.into_iter().map(|(_, row)| row).collect();
        assert_eq!(rows, full_pixel_rows(&full, rect));
    }

    #[test]
    fn one_bit_region_matches_the_full_render() {
        // 5x2, LSB first: row0 [1,0,1,1,0], row1 [0,1,0,1,1].
        let mut packed = vec![0u8; 2];
        for (bit, value) in [1u8, 0, 1, 1, 0, 0, 1, 0, 1, 1].into_iter().enumerate() {
            if value == 1 {
                packed[bit / 8] |= 1 << (bit % 8);
            }
        }
        let ds = single_bit_image(5, 2, &packed);
        let full = render_frame(&ds, 0).unwrap();
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let params = RenderParams::from_dataset(&ds, 0).unwrap();
        let rect = PixelRect::new(1, 0, 3, 2);
        let mut sink = CollectSink::default();
        render_region_into(decoded.reader(), decoded.info(), &params, rect, &mut sink).unwrap();
        let rows: Vec<Vec<u8>> = sink.rows.into_iter().map(|(_, row)| row).collect();
        assert_eq!(rows, full_pixel_rows(&full, rect));
    }

    #[test]
    fn transformed_region_matches_the_full_render() {
        let ds = gray_image(
            4,
            3,
            8,
            &[0, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200, 220],
            Some(128.0),
            Some(256.0),
        );
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        image.transform().rotate(180);
        image.transform().flip_x = true;
        image.set_scale(1.5);
        let full = image.render().unwrap();
        let rect = PixelRect::new(1, 1, 2, 2);
        let mut sink = CollectSink::default();
        image.render_region_into(rect, &mut sink).unwrap();
        let layout = sink.layout.unwrap();
        assert_eq!((layout.width, layout.height, layout.origin), (2, 2, (1, 1)));
        let rows: Vec<Vec<u8>> = sink.rows.into_iter().map(|(_, row)| row).collect();
        assert_eq!(rows, full_pixel_rows(&full, rect));
    }

    #[test]
    fn png_tiles_stitch_to_the_full_png() {
        let ds = gray_image(
            4,
            2,
            16,
            &[0, 500, 1000, 1500, 2000, 2500, 3000, 3500],
            Some(2000.0),
            Some(4000.0),
        );
        let image = DicomImage::from_dataset(&ds).unwrap();
        let full = image.render().unwrap();
        let mut tiles = Vec::new();
        for x in [0u32, 2] {
            let mut bytes = Vec::new();
            {
                let mut sink = PngSink::new(&mut bytes);
                image
                    .render_region_into(PixelRect::new(x, 0, 2, 2), &mut sink)
                    .unwrap();
            }
            tiles.push(read_streamed_png(&bytes));
        }
        let (_, _, _, left) = &tiles[0];
        let (_, _, _, right) = &tiles[1];
        let row_bytes = 1 + 2;
        let mut stitched = Vec::new();
        for row in 0..2usize {
            let start = row * row_bytes;
            stitched.push(0);
            stitched.extend_from_slice(&left[start + 1..start + row_bytes]);
            stitched.extend_from_slice(&right[start + 1..start + row_bytes]);
        }
        assert_eq!(stitched, expected_scanlines(&full, false));
    }

    #[test]
    fn region_outside_the_output_is_a_typed_error() {
        let ds = gray_image(2, 2, 8, &[0, 1, 2, 3], Some(2.0), Some(4.0));
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let params = RenderParams::from_dataset(&ds, 0).unwrap();
        let mut sink = CollectSink::default();
        assert!(render_region_into(
            decoded.reader(),
            decoded.info(),
            &params,
            PixelRect::new(1, 0, 2, 1),
            &mut sink
        )
        .is_err());

        // The fused path rejects the same rectangles, plus the ones that cannot
        // even be addressed.
        let mut params = params;
        params.transform.rotation = 90;
        for rect in [
            PixelRect::new(1, 0, 2, 1),
            PixelRect::new(0, 0, 0, 1),
            PixelRect::new(u32::MAX, 0, 2, 1),
            PixelRect::new(0, u32::MAX, 1, 2),
        ] {
            let mut sink = CollectSink::default();
            assert!(
                render_region_into(decoded.reader(), decoded.info(), &params, rect, &mut sink)
                    .is_err(),
                "{rect:?} should be rejected"
            );
        }
    }

    #[test]
    fn misaligned_subsampled_regions_match_the_full_render() {
        // 4:2:2 can only be read at an even x/width and 4:2:0 also at an even y,
        // so these legal output rectangles take the fused loop, which widens
        // the source rectangle itself.
        let frames = [
            ybr422_image_of("YBR_FULL_422", 4, 2, &[100u8; 16]),
            ybr420_image(
                4,
                2,
                &[100, 90, 110, 120, 100, 90, 110, 120, 128, 120, 130, 140],
            ),
        ];
        for ds in &frames {
            let full = render_frame(ds, 0).unwrap();
            let decoded = DecodedFrame::decode(ds, 0).unwrap();
            let params = RenderParams::from_dataset(ds, 0).unwrap();
            for rect in [
                PixelRect::new(1, 0, 1, 2),
                PixelRect::new(0, 0, 3, 2),
                PixelRect::new(0, 1, 2, 1),
            ] {
                let mut sink = CollectSink::default();
                render_region_into(decoded.reader(), decoded.info(), &params, rect, &mut sink)
                    .unwrap();
                let rows: Vec<Vec<u8>> = sink.rows.into_iter().map(|(_, row)| row).collect();
                assert_eq!(rows, full_pixel_rows(&full, rect), "{rect:?}");
            }
        }
    }

    #[test]
    fn pixel_aspect_ratio_regions_match_the_full_render() {
        let samples = [
            0u16, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200, 220, 240, 10, 30, 50,
        ];
        for ratio in ["2\\1", "1\\2"] {
            let mut ds = gray_image(4, 4, 8, &samples, Some(128.0), Some(256.0));
            ds.insert_str(Tag::PIXEL_ASPECT_RATIO, Vr::Is, ratio);
            for angle in [0, 90] {
                let mut image = DicomImage::from_dataset(&ds).unwrap();
                image.transform().rotate(angle);
                let full = image.render().unwrap();
                let (width, height) = (full.width(), full.height());
                let crops = [
                    PixelRect::new(0, 0, width, height),
                    PixelRect::new(0, 1, width, height - 1),
                    PixelRect::new(1, 0, width - 1, height),
                    PixelRect::new(1, 1, 1, 1),
                ];
                for rect in crops {
                    let mut sink = CollectSink::default();
                    image.render_region_into(rect, &mut sink).unwrap();
                    let layout = sink.layout.unwrap();
                    assert_eq!(
                        (layout.width, layout.height, layout.origin),
                        (rect.width, rect.height, (rect.x, rect.y)),
                        "{ratio} angle {angle} {rect:?}"
                    );
                    let rows: Vec<Vec<u8>> = sink.rows.into_iter().map(|(_, row)| row).collect();
                    assert_eq!(
                        rows,
                        full_pixel_rows(&full, rect),
                        "{ratio} angle {angle} {rect:?}"
                    );
                }
                let mut outside = CollectSink::default();
                assert!(
                    image
                        .render_region_into(PixelRect::new(0, 0, width, height + 1), &mut outside)
                        .is_err(),
                    "{ratio} angle {angle}: region past the output height"
                );

                // Tiny bands exercise non-uniform row ranges through the fused loop.
                let decoded = DecodedFrame::decode(&ds, 0).unwrap();
                let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
                params.transform.rotate(angle);
                params.band_bytes = 1;
                let expected = render_to_image(decoded.reader(), decoded.info(), &params).unwrap();
                assert_eq!(
                    expected.as_bytes(),
                    full.as_bytes(),
                    "{ratio} angle {angle}"
                );
                for rect in crops {
                    let mut sink = CollectSink::default();
                    render_region_into(decoded.reader(), decoded.info(), &params, rect, &mut sink)
                        .unwrap();
                    let rows: Vec<Vec<u8>> = sink.rows.into_iter().map(|(_, row)| row).collect();
                    assert_eq!(
                        rows,
                        full_pixel_rows(&expected, rect),
                        "banded {ratio} angle {angle} {rect:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn small_and_large_16_bit_ybr_match_the_whole_frame_reference() {
        // 16-bit 4:2:2 below the 64 KiB table threshold (4x2 => 24 samples) and
        // above it (256x86 => 66048 samples).
        let small_samples: Vec<u16> = (0..16).map(|i| (i * 4096 + 700) as u16).collect();
        let small = ybr422_image_bits("YBR_PARTIAL_422", 4, 2, 16, &ne_bytes(&small_samples));
        let large_count = 256 * 86 / 2 * 4;
        let large_samples: Vec<u16> = (0..large_count)
            .map(|i| ((i * 997) % 65536) as u16)
            .collect();
        let large = ybr422_image_bits("YBR_FULL_422", 256, 86, 16, &ne_bytes(&large_samples));
        for ds in [&small, &large] {
            let expected = render_frame_legacy(ds, 0).unwrap();
            let actual = engine_image(ds, &RenderParams::from_dataset(ds, 0).unwrap());
            assert_eq!(
                actual.as_bytes(),
                expected.as_bytes(),
                "16-bit YBR band engine matches the whole-frame reference"
            );
        }
    }

    #[test]
    fn gray16_output_requires_monochrome_pixels() {
        let ds = rgb_frame(2, 1, 8);
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let params = RenderParams::from_dataset(&ds, 0).unwrap();
        let mut bytes = Vec::new();
        let error = {
            let mut sink = PngSink::with_format(&mut bytes, RowFormat::Gray16);
            render_frame_into(decoded.reader(), decoded.info(), &params, &mut sink).unwrap_err()
        };
        assert!(format!("{error}").contains("Gray16"), "{error}");
        assert!(
            bytes.is_empty(),
            "the sink is never started for a rejected format"
        );

        let image = DicomImage::from_dataset(&ds).unwrap();
        assert!(image.render16(RowFormat::Gray16).is_err());
    }

    #[test]
    fn a_missing_palette_fails_before_the_sink_starts() {
        let ds = palette_image();
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
        params.palette = None;
        let mut sink = CollectSink::default();
        assert!(render_frame_into(decoded.reader(), decoded.info(), &params, &mut sink).is_err());
        assert!(
            sink.layout.is_none(),
            "a renderer that cannot be built never starts the sink"
        );
    }

    #[test]
    fn a_sequence_frame_begin_reports_the_sink_format() {
        struct RecordingSink {
            layout: Option<ImageLayout>,
        }
        impl ImageSink for RecordingSink {
            fn preferred_format(&self) -> RowFormat {
                RowFormat::Gray16
            }
            fn begin(&mut self, _info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
                self.layout = Some(layout);
                Ok(())
            }
            fn row(&mut self, _y: u32, _row: &[u8]) -> Result<(), Error> {
                Ok(())
            }
            fn end(&mut self) -> Result<(), Error> {
                Ok(())
            }
            fn frame_begin(&mut self, _info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
                self.layout = Some(layout);
                Ok(())
            }
        }

        let ds = gray_image(2, 2, 16, &[0, 1000, 2000, 3000], Some(2000.0), Some(4000.0));
        let image = DicomImage::from_dataset(&ds).unwrap();
        let mut sink = RecordingSink { layout: None };
        image.render_sequence_into([0], &mut sink).unwrap();
        assert_eq!(sink.layout.unwrap().format, RowFormat::Gray16);
    }

    #[test]
    fn a_sequence_never_announces_a_frame_it_will_reject() {
        struct CountingSink {
            frames: usize,
        }
        impl ImageSink for CountingSink {
            fn preferred_format(&self) -> RowFormat {
                RowFormat::Gray16
            }
            fn begin(&mut self, _info: &ImageInfo, _layout: ImageLayout) -> Result<(), Error> {
                Ok(())
            }
            fn row(&mut self, _y: u32, _row: &[u8]) -> Result<(), Error> {
                Ok(())
            }
            fn end(&mut self) -> Result<(), Error> {
                Ok(())
            }
            fn frame_begin(
                &mut self,
                _info: &ImageInfo,
                _layout: ImageLayout,
            ) -> Result<(), Error> {
                self.frames += 1;
                Ok(())
            }
        }

        // An RGB frame cannot fill Gray16, and the sink must not be told a frame
        // started when the render is rejected.
        let ds = rgb_frame(2, 1, 8);
        let image = DicomImage::from_dataset(&ds).unwrap();
        let mut sink = CountingSink { frames: 0 };
        assert!(image.render_sequence_into([0], &mut sink).is_err());
        assert_eq!(sink.frames, 0);
    }

    #[test]
    fn a_sink_error_in_row_aborts_the_render_without_end() {
        struct FailingSink {
            rows: usize,
            ended: bool,
        }
        impl ImageSink for FailingSink {
            fn begin(&mut self, _info: &ImageInfo, _layout: ImageLayout) -> Result<(), Error> {
                Ok(())
            }
            fn row(&mut self, _y: u32, _row: &[u8]) -> Result<(), Error> {
                self.rows += 1;
                if self.rows == 2 {
                    return Err(Error::other("the sink gave up"));
                }
                Ok(())
            }
            fn end(&mut self) -> Result<(), Error> {
                self.ended = true;
                Ok(())
            }
        }

        let ds = gray_image(
            4,
            4,
            8,
            &(0..16).map(|i| (i * 8) as u16).collect::<Vec<_>>(),
            Some(128.0),
            Some(256.0),
        );
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let params = RenderParams::from_dataset(&ds, 0).unwrap();
        let mut sink = FailingSink {
            rows: 0,
            ended: false,
        };
        let error =
            render_frame_into(decoded.reader(), decoded.info(), &params, &mut sink).unwrap_err();
        assert!(format!("{error}").contains("gave up"), "{error}");
        assert_eq!(sink.rows, 2, "the sink is not called after its first error");
        assert!(!sink.ended, "a failed render never ends the sink");
    }

    #[test]
    fn region_tiles_stitch_into_the_full_render() {
        let ds = gray_image(
            4,
            3,
            8,
            &[0, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200, 220],
            Some(128.0),
            Some(256.0),
        );
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        image.transform().rotate(90);
        image.transform().flip_x = true;
        image.set_scale(1.5);
        let full = image.render().unwrap();
        let (width, height) = (full.width(), full.height());
        let mut stitched = RawImage::new(
            width,
            height,
            vec![0u8; width as usize * height as usize * 4],
        );
        for y in (0..height).step_by(3) {
            for x in (0..width).step_by(3) {
                let rect = PixelRect::new(x, y, (width - x).min(3), (height - y).min(3));
                image
                    .render_region_into(rect, &mut RawImageSink::with_origin(&mut stitched, (x, y)))
                    .unwrap();
            }
        }
        assert_eq!(stitched.as_bytes(), full.as_bytes());
    }

    #[test]
    fn each_band_read_stays_within_the_band_budget() {
        use crate::model::buffer::ByteBuffer;
        use std::borrow::Cow;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        #[derive(Debug)]
        struct CountingBuffer {
            inner: crate::model::buffer::MemoryBuffer,
            requests: Arc<AtomicUsize>,
            largest: Arc<AtomicUsize>,
        }

        impl CountingBuffer {
            fn record(&self, len: usize) {
                self.requests.fetch_add(1, Ordering::SeqCst);
                self.largest.fetch_max(len, Ordering::SeqCst);
            }
        }

        impl ByteBuffer for CountingBuffer {
            fn size(&self) -> u64 {
                self.inner.size()
            }
            fn is_memory(&self) -> bool {
                true
            }
            fn data(&self) -> std::io::Result<Cow<'_, [u8]>> {
                self.inner.data()
            }
            fn as_slice(&self) -> Option<&[u8]> {
                self.inner.as_slice()
            }
            fn borrowed_range(&self, offset: u64, len: usize) -> Option<&[u8]> {
                self.record(len);
                self.inner.borrowed_range(offset, len)
            }
            fn get_byte_range(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
                self.record(buf.len());
                self.inner.get_byte_range(offset, buf)
            }
        }

        let samples: Vec<u8> = (0..32 * 8 * 2).map(|i| (i % 256) as u8).collect();
        let mut ds = gray_image(32, 8, 16, &[], Some(32768.0), Some(65536.0));
        let requests = Arc::new(AtomicUsize::new(0));
        let largest = Arc::new(AtomicUsize::new(0));
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ow,
                Arc::new(CountingBuffer {
                    inner: crate::model::buffer::MemoryBuffer::from(samples),
                    requests: requests.clone(),
                    largest: largest.clone(),
                }),
            ),
        ));

        let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
        params.band_bytes = 32 * 2; // exactly one 16-bit source row
        let image = engine_image(&ds, &params);
        assert_eq!((image.width(), image.height()), (32, 8));
        assert!(
            requests.load(Ordering::SeqCst) >= 8,
            "a one-row budget must read one band per row"
        );
        assert!(
            largest.load(Ordering::SeqCst) <= params.band_bytes,
            "a band read {} bytes with a {}-byte budget",
            largest.load(Ordering::SeqCst),
            params.band_bytes
        );

        // The budget counts the BGRA tile and the converted row too: a 32-pixel
        // 16-bit row costs 64 source + 128 tile + 256 Rgba16 bytes per row.
        let layout = *DecodedFrame::decode(&ds, 0).unwrap().reader().layout();
        params.band_bytes = 448 * 3;
        assert_eq!(
            engine::band_rows(&layout, (32, 8), &params, RowFormat::Rgba16),
            3
        );
        assert_eq!(
            engine::band_rows(&layout, (32, 8), &params, RowFormat::Bgra8),
            7
        );
    }

    #[test]
    fn rotated_regions_match_the_full_render() {
        let ds = gray_image(
            4,
            3,
            8,
            &[0, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200, 220],
            Some(128.0),
            Some(256.0),
        );
        for angle in [90, 180, 270] {
            let mut image = DicomImage::from_dataset(&ds).unwrap();
            image.transform().rotate(angle);
            let full = image.render().unwrap();
            let rect = PixelRect::new(1, 1, 2, 2);
            let mut sink = CollectSink::default();
            image.render_region_into(rect, &mut sink).unwrap();
            assert_eq!(sink.layout.unwrap().origin, (1, 1), "angle {angle}");
            let rows: Vec<Vec<u8>> = sink.rows.into_iter().map(|(_, row)| row).collect();
            assert_eq!(rows, full_pixel_rows(&full, rect), "angle {angle}");
        }
    }

    #[test]
    fn rotated_one_bit_region_matches_the_full_render() {
        let mut packed = vec![0u8; 2];
        for (bit, value) in [1u8, 0, 1, 1, 0, 0, 1, 0, 1, 1].into_iter().enumerate() {
            if value == 1 {
                packed[bit / 8] |= 1 << (bit % 8);
            }
        }
        let ds = single_bit_image(5, 2, &packed);
        let mut image = DicomImage::from_dataset(&ds).unwrap();
        image.transform().rotate(90);
        let full = image.render().unwrap();
        // 90 degrees turns 5x2 into 2x5.
        let rect = PixelRect::new(0, 1, 2, 3);
        let mut sink = CollectSink::default();
        image.render_region_into(rect, &mut sink).unwrap();
        let rows: Vec<Vec<u8>> = sink.rows.into_iter().map(|(_, row)| row).collect();
        assert_eq!(rows, full_pixel_rows(&full, rect));
    }

    #[test]
    fn banded_auto_window_matches_the_whole_frame_range() {
        let mut ds = gray_image(4, 1, 16, &[10, 20, 30, 4000], None, None);
        ds.insert_value(Tag::PIXEL_PADDING_VALUE, 20u16);
        ds.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "2");
        let expected = GrayscaleRenderOptions::from_min_max(&ds, 0).unwrap();
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let actual = GrayscaleRenderOptions::from_min_max_reader(&ds, 0, decoded.reader()).unwrap();
        assert_eq!(
            (actual.window_center, actual.window_width),
            (expected.window_center, expected.window_width)
        );
        let params = RenderParams::from_dataset(&ds, 0).unwrap();
        assert_eq!(
            (
                params.grayscale.window_center,
                params.grayscale.window_width
            ),
            (expected.window_center, expected.window_width),
            "the shipped params path agrees with the whole-frame range"
        );
    }

    #[test]
    fn rotated_region_reads_only_the_source_rectangle() {
        use crate::model::buffer::ByteBuffer;
        use std::borrow::Cow;
        use std::io;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct CountingBuffer {
            inner: crate::model::buffer::MemoryBuffer,
            bytes: std::sync::Arc<AtomicUsize>,
        }

        impl ByteBuffer for CountingBuffer {
            fn size(&self) -> u64 {
                self.inner.size()
            }
            fn is_memory(&self) -> bool {
                false
            }
            fn data(&self) -> io::Result<Cow<'_, [u8]>> {
                self.inner.data()
            }
            fn get_byte_range(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                self.bytes.fetch_add(buf.len(), Ordering::SeqCst);
                self.inner.get_byte_range(offset, buf)
            }
        }

        let width = 64u16;
        let height = 32u16;
        let samples: Vec<u8> = (0..width as usize * height as usize)
            .map(|index| (index % 251) as u8)
            .collect();
        let mut ds = gray_image(width, height, 8, &[], Some(128.0), Some(256.0));
        let bytes = std::sync::Arc::new(AtomicUsize::new(0));
        let counting: crate::model::buffer::SharedBuffer = std::sync::Arc::new(CountingBuffer {
            inner: crate::model::buffer::MemoryBuffer::from(samples),
            bytes: bytes.clone(),
        });
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(Tag::PIXEL_DATA, Vr::Ob, counting),
        ));

        let mut image = DicomImage::from_dataset(&ds).unwrap();
        image.transform().rotate(90);
        let rect = PixelRect::new(8, 4, 8, 8);
        let mut sink = CollectSink::default();
        image.render_region_into(rect, &mut sink).unwrap();
        assert_eq!(sink.rows.len(), 8);
        assert_eq!(
            bytes.load(Ordering::SeqCst),
            8 * 8,
            "a rotated 8x8 region reads 8 rows of 8 source samples"
        );
    }

    // -- F5: multi-frame sequence -----------------------------------------

    fn multi_frame_image(frames: u16, width: u16, height: u16, samples: &[u8]) -> Dataset {
        let samples: Vec<u16> = samples.iter().map(|&value| u16::from(value)).collect();
        let mut ds = gray_image(width, height, 8, &samples, Some(128.0), Some(256.0));
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, frames.to_string());
        ds
    }

    #[test]
    fn frame_sequence_visits_every_frame_once() {
        let ds = multi_frame_image(
            3,
            2,
            2,
            &[0, 50, 100, 150, 160, 180, 200, 220, 230, 235, 240, 245],
        );
        let image = DicomImage::from_dataset(&ds).unwrap();
        let rendered: Vec<RenderedImage> = image.frames().collect::<Result<_, _>>().unwrap();
        assert_eq!(rendered.len(), 3);
        for (index, rendered) in rendered.iter().enumerate() {
            assert_eq!(rendered.info.frame, index as u32);
            assert_eq!(
                rendered.image.as_bytes(),
                render_frame(&ds, index as u32).unwrap().as_bytes()
            );
        }
        let tail: Vec<RenderedImage> = FrameSequence::new(&image, 1..9)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(tail.len(), 2, "the range is clipped to the frame count");
    }

    #[test]
    fn render_sequence_into_delimits_frames() {
        #[derive(Default)]
        struct SequenceSink {
            frames: Vec<u32>,
            rows: usize,
        }

        impl ImageSink for SequenceSink {
            fn begin(&mut self, _info: &ImageInfo, _layout: ImageLayout) -> Result<(), Error> {
                Ok(())
            }
            fn row(&mut self, _y: u32, _row: &[u8]) -> Result<(), Error> {
                self.rows += 1;
                Ok(())
            }
            fn end(&mut self) -> Result<(), Error> {
                Ok(())
            }
            fn frame_begin(&mut self, info: &ImageInfo, _layout: ImageLayout) -> Result<(), Error> {
                self.frames.push(info.frame);
                Ok(())
            }
            fn frame_end(&mut self) -> Result<(), Error> {
                Ok(())
            }
        }

        let ds = multi_frame_image(3, 2, 2, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        let image = DicomImage::from_dataset(&ds).unwrap();
        let mut sink = SequenceSink::default();
        image.render_sequence_into([0, 2], &mut sink).unwrap();
        assert_eq!(sink.frames, vec![0, 2]);
        assert_eq!(sink.rows, 4);
    }

    // -- F9: cancellation and progress ------------------------------------

    #[test]
    fn render_control_reports_progress_and_cancels() {
        use std::sync::Mutex;

        let ds = gray_image(
            4,
            4,
            16,
            &[
                0, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150,
            ],
            Some(128.0),
            Some(256.0),
        );
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
        params.band_bytes = 1; // one row per band
        let mut control = RenderControl::new();
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        control.on_progress(move |progress| {
            recorder
                .lock()
                .unwrap()
                .push((progress.rows_done, progress.rows_total));
        });
        let mut sink = CollectSink::default();
        render_frame_into_with_control(
            decoded.reader(),
            decoded.info(),
            &params,
            &mut sink,
            &control,
        )
        .unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen.len() >= 4);
        assert_eq!(*seen.last().unwrap(), (4, 4));

        let cancelled = RenderControl::new();
        cancelled.cancel();
        let error = render_frame_into_with_control(
            decoded.reader(),
            decoded.info(),
            &params,
            &mut sink,
            &cancelled,
        )
        .unwrap_err();
        assert!(error.to_string().contains("cancel"), "{error}");
    }

    #[test]
    fn a_progress_callback_can_cancel_the_render() {
        let ds = gray_image(
            4,
            4,
            8,
            &[
                0, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150,
            ],
            Some(128.0),
            Some(256.0),
        );
        let decoded = DecodedFrame::decode(&ds, 0).unwrap();
        let mut params = RenderParams::from_dataset(&ds, 0).unwrap();
        params.band_bytes = 1;
        let mut control = RenderControl::new();
        let handle = control.clone();
        control.on_progress(move |progress| {
            if progress.rows_done >= 2 {
                handle.cancel();
            }
        });
        let mut sink = CollectSink::default();
        let error = render_frame_into_with_control(
            decoded.reader(),
            decoded.info(),
            &params,
            &mut sink,
            &control,
        )
        .unwrap_err();
        assert!(error.to_string().contains("cancel"), "{error}");
        assert_eq!(
            sink.rows.len(),
            2,
            "the cancelled band is not followed by more"
        );
    }

    // -- F1: 16-bit and float output --------------------------------------

    #[test]
    fn gray16_keeps_window_precision() {
        let ds = gray_image(2, 1, 16, &[0, 1], Some(0.0), Some(1000.0));
        let image = DicomImage::from_dataset(&ds).unwrap();
        let rendered = image.render16(RowFormat::Gray16).unwrap();
        assert_eq!(rendered.format, RowFormat::Gray16);
        assert_eq!(rendered.width, 2);
        let options = GrayscaleRenderOptions::from_dataset(&ds).unwrap();
        assert_eq!(
            options.map(0.0),
            options.map(1.0),
            "the 8-bit display collapses these values"
        );
        assert_ne!(options.map16(0.0), options.map16(1.0));
        let expected: Vec<u8> = [0u16, 1]
            .into_iter()
            .flat_map(|value| options.map16(f64::from(value)).to_le_bytes())
            .collect();
        assert_eq!(rendered.bytes, expected);
    }

    #[test]
    fn rgba16_expands_the_display_channels() {
        let ds = color_image("RGB", 3, 8, &[255, 0, 0, 0, 255, 0], 0);
        let rendered = DicomImage::from_dataset(&ds)
            .unwrap()
            .render16(RowFormat::Rgba16)
            .unwrap();
        let expected: Vec<u8> = [[65535u16, 0, 0, 65535], [0, 65535, 0, 65535]]
            .into_iter()
            .flat_map(|pixel| pixel.into_iter().flat_map(|value| value.to_le_bytes()))
            .collect();
        assert_eq!(rendered.bytes, expected);
    }

    #[test]
    fn f32_output_normalizes_the_display_channels() {
        let ds = color_image("RGB", 3, 8, &[255, 0, 0, 0, 255, 0], 0);
        let rendered = DicomImage::from_dataset(&ds)
            .unwrap()
            .render16(RowFormat::F32)
            .unwrap();
        let expected: Vec<u8> = [1.0f32, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        assert_eq!(rendered.bytes, expected);
    }

    #[test]
    fn rgba16_keeps_16_bit_rgb_precision() {
        // Two blue values that collapse to the same 8-bit display value.
        let ds = color_image("RGB", 3, 16, &[0, 0, 0, 0, 0, 1], 0);
        let image = DicomImage::from_dataset(&ds).unwrap();
        let rendered = image.render16(RowFormat::Rgba16).unwrap();
        assert_eq!(&rendered.bytes[..6], &[0; 6]);
        assert_eq!(&rendered.bytes[6..8], &[255, 255]);
        let blue = u16::from_le_bytes([rendered.bytes[12], rendered.bytes[13]]);
        assert_eq!(blue, 1, "the low blue bit survives RGBA16");
    }

    #[test]
    fn gray16_png_uses_16_bit_big_endian_samples() {
        let ds = gray_image(2, 1, 16, &[0, 1], Some(0.0), Some(1000.0));
        let rendered = DicomImage::from_dataset(&ds)
            .unwrap()
            .render16(RowFormat::Gray16)
            .unwrap();
        let png = rendered.to_png().unwrap();
        assert_eq!(png[24], 16, "IHDR bit depth");
        assert_eq!(png[25], 0, "IHDR colour type: grayscale");
        let (width, height, _, raw) = read_streamed_png(&png);
        assert_eq!((width, height), (2, 1));
        let expected: Vec<u8> = rendered
            .bytes
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|pair| u16::from_le_bytes([pair[0], pair[1]]).to_be_bytes())
            .collect();
        assert_eq!(&raw[1..], expected.as_slice());
    }

    #[test]
    fn png_chooses_adaptive_row_filters() {
        let samples: Vec<u16> = (0..16 * 8).map(|index| (index * 3 % 256) as u16).collect();
        let ds = gray_image(16, 8, 8, &samples, Some(128.0), Some(256.0));
        let image = DicomImage::from_dataset(&ds).unwrap();
        let mut bytes = Vec::new();
        {
            let mut sink = PngSink::new(&mut bytes);
            image.render_into(&mut sink).unwrap();
        }
        let filters = png_filter_bytes(&bytes, 16);
        assert_eq!(filters.len(), 8);
        assert!(
            filters.iter().any(|&filter| filter != 0),
            "a gradient row should pick Sub or Up, got {filters:?}"
        );
    }

    #[test]
    fn png_embeds_an_iccp_profile() {
        use std::io::Read;

        let ds = color_image("RGB", 3, 8, &[255, 0, 0], 0);
        let image = DicomImage::from_dataset(&ds).unwrap();
        let profile = crate::render::icc::tests::s_rgb_profile();
        let mut bytes = Vec::new();
        {
            let mut sink = PngSink::new(&mut bytes);
            sink.set_icc_profile(profile.clone());
            image.render_into(&mut sink).unwrap();
        }
        let mut position = 8;
        let mut chunk = None;
        while position + 12 <= bytes.len() {
            let length =
                u32::from_be_bytes(bytes[position..position + 4].try_into().unwrap()) as usize;
            if &bytes[position + 4..position + 8] == b"iCCP" {
                chunk = Some(bytes[position + 8..position + 8 + length].to_vec());
            }
            position += 12 + length;
        }
        let chunk = chunk.expect("the PNG has an iCCP chunk");
        assert!(chunk.starts_with(b"ICC\0"));
        assert_eq!(chunk[4], 0, "deflate compression method");
        let mut decoded = Vec::new();
        flate2::read::ZlibDecoder::new(&chunk[5..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, profile);
    }

    #[test]
    fn render16_rejects_bgra8() {
        let ds = gray_image(1, 1, 8, &[0], Some(128.0), Some(256.0));
        let image = DicomImage::from_dataset(&ds).unwrap();
        assert!(image.render16(RowFormat::Bgra8).is_err());
    }

    #[test]
    fn render_with_icc_applies_the_embedded_profile() {
        let mut ds = color_image("RGB", 3, 8, &[255, 0, 0], 0);
        let profile = crate::render::icc::tests::s_rgb_profile();
        let buffer: crate::model::buffer::SharedBuffer =
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(profile));
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(Tag::ICC_PROFILE, Vr::Ob, buffer),
        ));
        let image = DicomImage::from_dataset(&ds).unwrap();
        let managed = image.render_with_icc().unwrap();
        let pixel = &managed.as_bytes()[..4];
        assert!(
            pixel[2] >= 250 && pixel[1] <= 5 && pixel[0] <= 5,
            "a red pixel stays red after the profile, got {pixel:?}"
        );
    }

    #[test]
    fn a_row_target_receives_every_engine_row() {
        #[derive(Default)]
        struct Target {
            layout: Option<(RowFormat, u32, u32)>,
            rows: Vec<Vec<u8>>,
            finished: bool,
        }
        impl RowTarget for Target {
            fn begin(&mut self, format: RowFormat, width: u32, height: u32) -> Result<(), Error> {
                self.layout = Some((format, width, height));
                Ok(())
            }
            fn upload_row(&mut self, _y: u32, row: &[u8]) -> Result<(), Error> {
                self.rows.push(row.to_vec());
                Ok(())
            }
            fn finish(&mut self) -> Result<(), Error> {
                self.finished = true;
                Ok(())
            }
        }

        let ds = gray_image(2, 2, 8, &[10, 20, 30, 40], Some(128.0), Some(256.0));
        let image = DicomImage::from_dataset(&ds).unwrap();
        let mut sink = RowSink::new(Target::default());
        image.render_into(&mut sink).unwrap();
        let target = sink.into_inner();
        assert_eq!(target.layout, Some((RowFormat::Bgra8, 2, 2)));
        assert_eq!(target.rows.len(), 2);
        assert_eq!(target.rows[0], vec![10, 10, 10, 255, 20, 20, 20, 255]);
        assert!(target.finished);
    }

    #[test]
    fn functional_group_rescale_scales_the_automatic_window() {
        // 0..4095 stored with a functional-group intercept of -1024 must give
        // a window in physical units (centre 1023.5, width 4095), not the
        // unscaled stored-value window.
        let mut ds = Dataset::new();
        ds.insert_value(Tag::ROWS, 1u16);
        ds.insert_value(Tag::COLUMNS, 2u16);
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::BITS_ALLOCATED, 16u16);
        ds.insert_value(Tag::BITS_STORED, 12u16);
        ds.insert_value(Tag::HIGH_BIT, 11u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_value(Tag::SMALLEST_IMAGE_PIXEL_VALUE, 0u16);
        ds.insert_value(Tag::LARGEST_IMAGE_PIXEL_VALUE, 4095u16);
        let mut pvt = Dataset::new();
        pvt.insert_str(Tag::RESCALE_SLOPE, Vr::Ds, "1");
        pvt.insert_str(Tag::RESCALE_INTERCEPT, Vr::Ds, "-1024");
        let mut shared = Dataset::new();
        shared
            .insert_sequence(Tag::PIXEL_VALUE_TRANSFORMATION_SEQUENCE)
            .push(pvt);
        ds.insert_sequence(Tag::SHARED_FUNCTIONAL_GROUPS_SEQUENCE)
            .push(shared);
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0u16.to_ne_bytes());
        bytes.extend_from_slice(&4095u16.to_ne_bytes());
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes)),
            ),
        ));

        let options = GrayscaleRenderOptions::from_dataset_frame(&ds, 0).unwrap();
        assert_eq!(options.window_center, 1023.5);
        assert_eq!(options.window_width, 4095.0);
        let rendered = DicomImage::from_dataset(&ds)
            .unwrap()
            .render_with_info()
            .unwrap();
        assert_eq!(rendered.info.window, Some((1023.5, 4095.0)));
        assert_eq!(
            rendered.image.as_bytes(),
            &[0, 0, 0, 255, 255, 255, 255, 255]
        );
    }

    #[test]
    fn one_bit_grayscale_honours_an_explicit_window() {
        // Two 1-bit pixels at stored values 0 and 1, with Window C=0.5 W=2:
        // the window maps them to 127 and 255 instead of the old fixed 0/255.
        let mut ds = Dataset::new();
        ds.insert_value(Tag::ROWS, 1u16);
        ds.insert_value(Tag::COLUMNS, 2u16);
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::BITS_ALLOCATED, 1u16);
        ds.insert_value(Tag::BITS_STORED, 1u16);
        ds.insert_value(Tag::HIGH_BIT, 0u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "0.5");
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "2");
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![0b10u8])),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        let image = DicomImage::from_dataset(&ds).unwrap();
        assert_eq!(
            image.render().unwrap().as_bytes(),
            &[127, 127, 127, 255, 255, 255, 255, 255]
        );
        assert_eq!(
            image.render16(RowFormat::Gray16).unwrap().bytes,
            vec![0xFF, 0x7F, 0xFF, 0xFF]
        );
    }

    #[test]
    fn palette_color_image_is_not_reported_as_grayscale() {
        assert!(!DicomImage::from_dataset(&palette_image())
            .unwrap()
            .is_grayscale());
        assert!(
            DicomImage::from_dataset(&gray_image(1, 1, 8, &[0], None, None))
                .unwrap()
                .is_grayscale()
        );
    }

    #[test]
    fn pixel_aspect_ratio_scales_the_display_height() {
        let mut ds = gray_image(2, 3, 8, &[0; 6], Some(127.5), Some(255.0));
        ds.insert_str(Tag::PIXEL_ASPECT_RATIO, Vr::Is, "2\\1");
        let image = DicomImage::from_dataset(&ds).unwrap();
        assert_eq!(image.info().unwrap().pixel_aspect_ratio, Some(2.0));
        let rendered = image.render().unwrap();
        assert_eq!(
            (rendered.width(), rendered.height()),
            (2, 6),
            "vertical/horizontal ratio 2 doubles the displayed height"
        );
    }

    #[test]
    fn nul_padded_is_and_ds_values_are_read_tolerantly() {
        let mut ds = gray_image(2, 1, 8, &[10, 200], None, None);
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "2\0");
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128\0");
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256\0");
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![
                    10u8, 200, 20, 30,
                ])),
            ),
        ));
        let pixel = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(pixel.number_of_frames(), 2);
        assert_eq!(
            pixel.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[20u8, 30]
        );
        let options = GrayscaleRenderOptions::from_dataset_frame(&ds, 0).unwrap();
        assert_eq!(
            (options.window_center, options.window_width),
            (128.0, 256.0)
        );
    }
}
