//! Metadata snapshot of a renderable frame (design §5.5, P1).
//!
//! The snapshot is resolved from tags only. It never reads pixel data, so an
//! automatic min/max window is left unresolved here and reported by
//! [`super::DicomImage::render_with_info`] once the render has computed it.

use std::sync::Arc;

use super::{
    parse_modality_lut, parse_voi_lut, FrameGeometry, GrayscaleRenderOptions, VoiFunction,
};
use crate::error::Error;
use crate::model::dataset::Dataset;
use crate::model::tag::Tag;
use crate::model::transfer_syntax::TransferSyntax;
use crate::pixel::bit_depth::BitDepth;
use crate::pixel::photometric::PhotometricInterpretation;
use crate::pixel::PixelDataRef;

/// Where the applied display window came from.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSource {
    /// The caller set the window explicitly (`DicomImage::set_window`).
    Explicit,
    /// A VOI LUT Sequence replaced the window function.
    VoiLut,
    /// Top-level Window Center/Width `(0028,1050)`/`(0028,1051)`.
    Dataset,
    /// Per-frame functional-group Window Center/Width `(0028,9132)`.
    FunctionalGroup,
    /// Smallest/Largest Image Pixel Value.
    ImagePixelValue,
    /// No tag supplies a window; the renderer derives min/max from pixels.
    Auto,
    /// Not applicable: the output is colour (palette, RGB or YBR).
    None,
}

/// Metadata snapshot of a renderable frame.
///
/// This is the source-frame view: identifiers, pixel layout, resolved display
/// settings and optional geometry. Patient/study/series tags are not part of it;
/// use [`super::DicomImage::dataset`] for the full data set.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct ImageInfo {
    /// Frame index this snapshot describes.
    pub frame: u32,
    /// Number of frames in the image.
    pub frames: u32,
    /// Source frame width in pixels.
    pub width: u32,
    /// Source frame height in pixels.
    pub height: u32,
    /// Source photometric interpretation.
    pub photometric: PhotometricInterpretation,
    /// Samples per pixel `(0028,0002)`.
    pub samples_per_pixel: u16,
    /// Bit packing of the stored samples.
    pub depth: BitDepth,
    /// Planar Configuration `(0028,0006)`; `true` for configuration 1.
    pub planar: bool,
    /// Display aspect correction from Pixel Aspect Ratio `(0028,0034)`
    /// (vertical size / horizontal size); `None` when absent or unusable.
    pub pixel_aspect_ratio: Option<f64>,
    /// Transfer syntax the frame was read with (the decoded syntax for an
    /// encapsulated frame decoded through `DecodedFrame`).
    pub transfer_syntax: Arc<TransferSyntax>,
    /// Rescale slope/intercept actually applied, for monochrome images without
    /// a modality LUT.
    pub rescale: Option<(f64, f64)>,
    /// True when a Modality LUT Sequence replaces the rescale.
    pub modality_lut: bool,
    /// The applied window; `None` for a VOI LUT table, colour output, or an
    /// automatic window that has not been resolved yet.
    pub window: Option<(f64, f64)>,
    /// Provenance of [`Self::window`].
    pub window_source: WindowSource,
    /// VOI LUT function `(0028,1056)` resolved for this frame.
    pub voi_function: VoiFunction,
    /// Polarity applied: the photometric interpretation's invert flag, XOR the
    /// caller's override.
    pub invert: bool,
    /// Frame geometry, when spacing and orientation are usable.
    pub geometry: Option<FrameGeometry>,
    /// SOP Instance UID `(0008,0018)`, trimmed.
    pub sop_instance_uid: Option<String>,
}

impl ImageInfo {
    /// Resolves the snapshot for `frame` from `dataset`.
    ///
    /// Never reads pixel data: a missing window reports `window: None` with
    /// [`WindowSource::Auto`]. LUT tables and the palette are not part of the
    /// snapshot; render parameters resolve them separately.
    pub fn from_dataset(dataset: &Dataset, frame: u32) -> Result<Self, Error> {
        let pixel = PixelDataRef::from_dataset(dataset)?;
        let photometric = pixel
            .photometric_interpretation()
            .unwrap_or_else(|| PhotometricInterpretation::infer_from_dataset(dataset));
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
        let grayscale = matches!(
            photometric,
            PhotometricInterpretation::Monochrome1 | PhotometricInterpretation::Monochrome2
        );
        let (options, resolved_source) = GrayscaleRenderOptions::from_dataset_frame_parts(
            dataset,
            frame,
            parse_voi_lut(dataset),
            parse_modality_lut(dataset),
        );
        let modality_lut = grayscale && options.modality_lut.is_some();
        let (window, window_source) = if grayscale {
            match resolved_source {
                WindowSource::Auto | WindowSource::VoiLut => (None, resolved_source),
                _ => (
                    Some((options.window_center, options.window_width)),
                    resolved_source,
                ),
            }
        } else {
            (None, WindowSource::None)
        };
        Ok(ImageInfo {
            frame,
            frames: pixel.number_of_frames(),
            width: pixel.width(),
            height: pixel.height(),
            photometric,
            samples_per_pixel: pixel.samples_per_pixel(),
            depth,
            planar: pixel.planar_configuration() == 1,
            pixel_aspect_ratio: pixel_aspect_ratio(dataset),
            transfer_syntax: pixel.transfer_syntax(),
            rescale: if grayscale && !modality_lut {
                Some((options.rescale_slope, options.rescale_intercept))
            } else {
                None
            },
            modality_lut,
            window,
            window_source,
            voi_function: options.voi_lut_function,
            invert: grayscale && options.invert,
            geometry: FrameGeometry::from_dataset_frame(dataset, frame).ok(),
            sop_instance_uid: dataset
                .try_get_str_ref(Tag::SOP_INSTANCE_UID)
                .map(|uid| uid.trim().to_string()),
        })
    }

    /// Overwrites the display fields with the options a render actually used.
    pub(crate) fn apply_effective_options(
        &mut self,
        options: &GrayscaleRenderOptions,
        explicit_window: bool,
    ) {
        self.invert = options.invert;
        self.voi_function = options.voi_lut_function;
        self.modality_lut = options.modality_lut.is_some();
        self.rescale = if self.modality_lut {
            None
        } else {
            Some((options.rescale_slope, options.rescale_intercept))
        };
        if options.use_voi_lut {
            self.window = None;
            self.window_source = WindowSource::VoiLut;
        } else {
            self.window = Some((options.window_center, options.window_width));
            if explicit_window {
                self.window_source = WindowSource::Explicit;
            } else if self.window_source == WindowSource::None {
                // A decoded encapsulated frame can be monochrome while the
                // source dataset is colour; the render still resolved a window.
                self.window_source = WindowSource::Auto;
            }
        }
    }
}

/// Parses Pixel Aspect Ratio `(0028,0034)` as the vertical/horizontal ratio
/// used to correct the displayed height (PS3.3 C.7.6.3.1.7).
fn pixel_aspect_ratio(dataset: &Dataset) -> Option<f64> {
    let text = dataset.try_get_str_ref(Tag::PIXEL_ASPECT_RATIO)?;
    let trimmed = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    // IS VM 2 uses the backslash delimiter; tolerate the legacy slash form.
    let (row, column) = trimmed
        .split_once('\\')
        .or_else(|| trimmed.split_once('/'))?;
    let parse = |value: &str| {
        value
            .trim_matches(|c: char| c.is_whitespace() || c == '\0')
            .parse::<f64>()
            .ok()
    };
    let row = parse(row)?;
    let column = parse(column)?;
    (row.is_finite() && column.is_finite() && row > 0.0 && column > 0.0).then_some(row / column)
}
