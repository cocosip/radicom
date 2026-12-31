//! Band engine and render parameters (design §6-§7, P2/P4).
//!
//! Source rows are rendered into BGRA bands with the same per-sample arithmetic
//! as the previous whole-frame pipelines. An output that only needs the identity
//! layout streams source bands directly; a transform, a scale or an output
//! region goes through the fused band loop (`render/fused.rs`), which maps output
//! bands back to the source rectangle they read.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::error::Error;
use crate::model::buffer::SharedBuffer;
use crate::model::dataset::Dataset;
use crate::pixel::overlay::OverlayData;
use crate::pixel::Color32;

use super::frame::{DecodedFrame, FrameFormat, FrameLayout, FrameReader, FrameView, PixelRect};
use super::info::{ImageInfo, WindowSource};
use super::sink::{ImageLayout, ImageSink, RawImageSink, RowFormat};
use super::{
    is_graphics_overlay, overlay_covers_frame, parse_modality_lut, parse_voi_lut, sample32_value,
    stored_value, unsupported, ybr_full_to_rgb, ybr_partial_to_rgb, BitDepth, ColorTable,
    GrayscaleRenderOptions, PaletteLut, RawImage, SpatialTransform, YbrOffsets, YbrSampling,
    DEFAULT_OVERLAY_COLOR,
};

/// One overlay plane ready to composite, in source-frame coordinates.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct RenderOverlay {
    /// Top-left position in the source frame (0-based).
    pub origin: (i32, i32),
    /// Overlay rows.
    pub rows: u32,
    /// Overlay columns.
    pub columns: u32,
    /// Packed 1-bit plane, LSB first, as `OverlayData::load_frame` returns it.
    pub bits: SharedBuffer,
}

impl RenderOverlay {
    /// Builds an overlay plane.
    pub fn new(origin: (i32, i32), rows: u32, columns: u32, bits: SharedBuffer) -> Self {
        RenderOverlay {
            origin,
            rows,
            columns,
            bits,
        }
    }
}

/// Progress of one render (design §13 F9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderProgress {
    /// Source frame index.
    pub frame: u32,
    /// Output rows completed.
    pub rows_done: u32,
    /// Output rows in this render (or region).
    pub rows_total: u32,
}

/// Cancellation and progress control for a long render (design §13 F9).
///
/// Clone it to keep a cancellation handle on another thread: `control.cancel()`
/// makes the render stop before the next band. The progress callback runs on
/// the rendering thread after each band.
#[derive(Clone, Default)]
pub struct RenderControl {
    cancel: Arc<AtomicBool>,
    progress: Option<Arc<dyn Fn(RenderProgress) + Send + Sync>>,
}

impl RenderControl {
    /// A control that is not cancelled and reports no progress.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation; the render stops before the next band.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Installs the progress callback, replacing an earlier one.
    pub fn on_progress(&mut self, callback: impl Fn(RenderProgress) + Send + Sync + 'static) {
        self.progress = Some(Arc::new(callback));
    }

    pub(super) fn check(&self) -> Result<(), Error> {
        if self.is_cancelled() {
            Err(unsupported("render cancelled"))
        } else {
            Ok(())
        }
    }

    pub(super) fn report(&self, progress: RenderProgress) {
        if let Some(callback) = &self.progress {
            callback(progress);
        }
    }
}

/// Render settings for one frame.
///
/// `grayscale` carries the resolved window and the VOI/modality LUT tables, so
/// the engine and [`ImageInfo`] cannot disagree about the display mapping.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct RenderParams {
    /// Window/LUT state, including the VOI and modality LUT tables.
    pub grayscale: GrayscaleRenderOptions,
    /// Palette for PALETTE COLOR input.
    pub palette: Option<Arc<PaletteLut>>,
    /// Output colour table, applied to grayscale output before overlays.
    pub colormap: Option<ColorTable>,
    /// Overlay planes to composite (already filtered for the frame).
    pub overlays: Vec<RenderOverlay>,
    /// Overlay colour.
    pub overlay_color: Color32,
    /// Spatial transform applied after the display mapping.
    pub transform: SpatialTransform,
    /// Output scale applied after the transform.
    pub scale: f64,
    /// Per-band memory budget, 8 MiB by default.
    pub band_bytes: usize,
    /// Provenance of the resolved window (for the sink's metadata).
    pub window_source: WindowSource,
}

impl Default for RenderParams {
    fn default() -> Self {
        RenderParams {
            grayscale: GrayscaleRenderOptions::default(),
            palette: None,
            colormap: None,
            overlays: Vec::new(),
            overlay_color: DEFAULT_OVERLAY_COLOR,
            transform: SpatialTransform::new(),
            scale: 1.0,
            band_bytes: 8 * 1024 * 1024,
            window_source: WindowSource::Auto,
        }
    }
}

impl RenderParams {
    /// Resolves every field from the dataset and frame.
    ///
    /// An automatic window (no window tag) is resolved through the band reader,
    /// so a lazy frame is never materialized. Colour images keep the unused
    /// grayscale options at their tag-derived values.
    pub fn from_dataset(dataset: &Dataset, frame: u32) -> Result<Self, Error> {
        let mut params = Self::from_dataset_unresolved(dataset, frame)?;
        let decoded = DecodedFrame::decode(dataset, frame)?;
        resolve_auto_window(&mut params, dataset, frame, decoded.reader())?;
        Ok(params)
    }

    /// Like [`Self::from_dataset`] but leaves an automatic window unresolved;
    /// the caller resolves it with [`resolve_auto_window`] once it has a
    /// [`FrameReader`] (avoiding a second decode).
    pub(crate) fn from_dataset_unresolved(dataset: &Dataset, frame: u32) -> Result<Self, Error> {
        let info = ImageInfo::from_dataset(dataset, frame)?;
        let (grayscale, window_source) = GrayscaleRenderOptions::from_dataset_frame_parts(
            dataset,
            frame,
            parse_voi_lut(dataset),
            parse_modality_lut(dataset),
        );
        let palette = if matches!(
            info.photometric,
            crate::pixel::photometric::PhotometricInterpretation::PaletteColor
        ) {
            PaletteLut::from_dataset(dataset).ok().map(Arc::new)
        } else {
            None
        };
        Ok(RenderParams {
            grayscale,
            palette,
            window_source,
            ..RenderParams::default()
        })
    }

    /// Builds params from a metadata snapshot.
    ///
    /// The snapshot carries no LUT tables or palette, so pass `palette`
    /// separately and use [`Self::from_dataset`] for LUT-based images. A
    /// snapshot with [`WindowSource::Auto`] and no window cannot be rendered
    /// until the caller supplies one.
    pub fn from_info(info: &ImageInfo) -> Self {
        let grayscale = GrayscaleRenderOptions {
            rescale_slope: info.rescale.map_or(1.0, |rescale| rescale.0),
            rescale_intercept: info.rescale.map_or(0.0, |rescale| rescale.1),
            voi_lut_function: info.voi_function,
            window_center: info.window.map_or(0.0, |window| window.0),
            window_width: info.window.map_or(0.0, |window| window.1),
            invert: info.invert,
            use_voi_lut: info.window_source == WindowSource::VoiLut,
            voi_lut: None,
            modality_lut: None,
        };
        RenderParams {
            grayscale,
            window_source: info.window_source,
            ..RenderParams::default()
        }
    }
}

/// Replaces an automatic window with the frame's band-computed min/max.
///
/// A non-automatic window and a non-single-sample frame are left untouched.
pub(crate) fn resolve_auto_window(
    params: &mut RenderParams,
    dataset: &Dataset,
    frame: u32,
    reader: &FrameReader,
) -> Result<(), Error> {
    if params.window_source != WindowSource::Auto {
        return Ok(());
    }
    if !matches!(
        reader.layout().format,
        FrameFormat::Mono | FrameFormat::Palette
    ) {
        return Ok(());
    }
    let range = GrayscaleRenderOptions::from_min_max_reader(dataset, frame, reader)?;
    params.grayscale.window_center = range.window_center;
    params.grayscale.window_width = range.window_width;
    Ok(())
}

/// Loads the graphics overlays covering `frame` into render-ready planes.
pub(crate) fn load_overlays(
    dataset: &Dataset,
    overlays: &[OverlayData],
    frame: u32,
) -> Vec<RenderOverlay> {
    let mut planes = Vec::new();
    for overlay in overlays {
        if !is_graphics_overlay(overlay) || !overlay_covers_frame(overlay, frame) {
            continue;
        }
        let Ok(bits) = overlay.load_frame(dataset, frame) else {
            continue;
        };
        let (x, y) = overlay.origin();
        planes.push(RenderOverlay::new(
            (x as i32 - 1, y as i32 - 1),
            overlay.rows() as u32,
            overlay.columns() as u32,
            bits,
        ));
    }
    planes
}

/// The output dimensions after transform and scale.
pub fn display_size(info: &ImageInfo, params: &RenderParams) -> Result<(u32, u32), Error> {
    let (display_width, display_height) = display_dimensions(info);
    let angle = params.transform.rotation.rem_euclid(360);
    let (mut width, mut height) = if matches!(angle, 90 | 270) {
        (display_height, display_width)
    } else {
        (display_width, display_height)
    };
    width = scaled_dimension(width, params.transform.scale);
    height = scaled_dimension(height, params.transform.scale);
    width = scaled_dimension(width, params.scale);
    height = scaled_dimension(height, params.scale);
    if width == 0 || height == 0 {
        return Err(unsupported("the render output has zero width or height"));
    }
    Ok((width, height))
}

/// The pre-transform display dimensions after Pixel Aspect Ratio correction.
///
/// PS3.3 C.7.6.3.1.7 makes the ratio vertical/horizontal pixel size, so it
/// scales the displayed height before rotation, transform scale and render
/// scale.
pub(super) fn display_dimensions(info: &ImageInfo) -> (u32, u32) {
    let height = match info.pixel_aspect_ratio {
        Some(ratio) if valid_scale(ratio) => scaled_dimension(info.height, ratio),
        _ => info.height,
    };
    (info.width, height)
}

/// The effective metadata and whole-frame layout a render is about to use.
pub(crate) fn output_layout(
    info: &ImageInfo,
    params: &RenderParams,
    format: RowFormat,
) -> Result<(ImageInfo, ImageLayout), Error> {
    let (width, height) = display_size(info, params)?;
    Ok((
        effective_info(info, params),
        ImageLayout {
            width,
            height,
            origin: (0, 0),
            format,
            color: output_is_color(info, params),
        },
    ))
}

pub(super) fn scaled_dimension(value: u32, factor: f64) -> u32 {
    if valid_scale(factor) {
        ((value as f64 * factor).round() as u32).max(1)
    } else {
        value
    }
}

pub(super) fn valid_scale(factor: f64) -> bool {
    factor.is_finite() && factor > 0.0 && factor != 1.0
}

/// Renders one frame into `sink`.
pub fn render_frame_into(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    sink: &mut dyn ImageSink,
) -> Result<(), Error> {
    render_frame_into_impl(reader, info, params, sink, None)
}

/// Renders one frame into `sink`, honouring cancellation and progress.
pub fn render_frame_into_with_control(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    sink: &mut dyn ImageSink,
    control: &RenderControl,
) -> Result<(), Error> {
    render_frame_into_impl(reader, info, params, sink, Some(control))
}

fn render_frame_into_impl(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    sink: &mut dyn ImageSink,
    control: Option<&RenderControl>,
) -> Result<(), Error> {
    if let Some(control) = control {
        control.check()?;
    }
    let (out_width, out_height) = display_size(info, params)?;
    let identity =
        !params.transform.changes_pixels() && (out_width, out_height) == (info.width, info.height);
    if identity {
        return render_identity_into(
            reader,
            info,
            params,
            (info.width, info.height),
            (0, 0),
            control,
            sink,
        );
    }
    super::fused::render_geometry_into(
        reader,
        info,
        params,
        PixelRect::new(0, 0, out_width, out_height),
        control,
        sink,
    )
}

/// Renders a contiguous in-memory frame into `sink`.
///
/// # Examples
///
/// Feed processed raw samples back to the engine (design §9.2):
///
/// ```
/// use radicom::model::buffer::MemoryBuffer;
/// use radicom::model::dataset::Dataset;
/// use radicom::model::element::DicomElement;
/// use radicom::model::item::DicomItem;
/// use radicom::model::vr::Vr;
/// use radicom::render::{
///     render_frame_view, DecodedFrame, FrameView, RawImage, RawImageSink, RenderParams,
/// };
/// use radicom::Tag;
/// use std::sync::Arc;
///
/// # fn demo() -> Result<(), radicom::Error> {
/// let mut dataset = Dataset::new();
/// dataset.insert_value(Tag::ROWS, 1u16);
/// dataset.insert_value(Tag::COLUMNS, 2u16);
/// dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
/// dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
/// dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
/// dataset.insert_value(Tag::BITS_STORED, 8u16);
/// dataset.insert_value(Tag::HIGH_BIT, 7u16);
/// dataset.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
/// dataset.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
/// dataset.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
///     Tag::PIXEL_DATA,
///     Vr::Ob,
///     Arc::new(MemoryBuffer::from(vec![10u8, 200])),
/// )));
/// dataset.set_transfer_syntax(
///     radicom::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
/// );
///
/// let decoded = DecodedFrame::decode(&dataset, 0)?;
/// let layout = *decoded.reader().layout();
/// let mut scratch = Vec::new();
/// let frame = decoded
///     .reader()
///     .read_band(0, 1, &mut scratch)?
///     .bytes
///     .to_vec();
/// // Custom processing belongs here; the layout and byte order stay the same.
/// let processed = FrameView::new(layout, &frame)?;
/// let params = RenderParams::from_dataset(&dataset, 0)?;
/// let mut image = RawImage::new(2, 1, vec![0; 8]);
/// render_frame_view(
///     &processed,
///     decoded.info(),
///     &params,
///     &mut RawImageSink::new(&mut image),
/// )?;
/// assert_eq!((image.width(), image.height()), (2, 1));
/// # Ok(())
/// # }
/// # demo().unwrap();
/// ```
pub fn render_frame_view(
    view: &FrameView<'_>,
    info: &ImageInfo,
    params: &RenderParams,
    sink: &mut dyn ImageSink,
) -> Result<(), Error> {
    let reader = FrameReader::new(super::frame::shared_from_slice(view.raw()), *view.layout())
        .with_expanded_1bit();
    render_frame_into(&reader, info, params, sink)
}

/// Renders one frame into a new whole image.
pub fn render_to_image(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
) -> Result<RawImage, Error> {
    let (width, height) = display_size(info, params)?;
    let mut image = RawImage::new(
        width,
        height,
        vec![0u8; width as usize * height as usize * 4],
    );
    {
        let mut sink = RawImageSink::new(&mut image);
        render_frame_into(reader, info, params, &mut sink)?;
    }
    Ok(image)
}

/// Renders the `rect` part of the final output into `sink`.
///
/// `rect` is in final output coordinates (after transform and scale). An identity
/// region (no transform, scale or overlay) is read through
/// [`FrameReader::read_rect`] and streamed, so memory is one rectangle plus a
/// band. Every other geometry runs the fused band loop (`render/fused.rs`), which
/// reads only the source rectangle each output band needs, so a tile never
/// materializes the whole frame (design §6.4).
///
/// A 4:2:2 or 4:2:0 frame cannot be read at an odd `x` (or, for 4:2:0, an odd
/// `y`), so such a region takes the fused path, which widens the source
/// rectangle to the even boundary itself.
pub fn render_region_into(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    rect: PixelRect,
    sink: &mut dyn ImageSink,
) -> Result<(), Error> {
    // Pixel Aspect Ratio reshapes the displayed frame before any transform or
    // scale, so a region is only in source coordinates when the final output
    // keeps the source frame's dimensions.
    let (out_width, out_height) = display_size(info, params)?;
    let identity = !params.transform.changes_pixels()
        && !valid_scale(params.scale)
        && params.overlays.is_empty()
        && (out_width, out_height) == (info.width, info.height)
        && region_aligned(reader.layout(), rect);
    if identity {
        let mut scratch = Vec::new();
        let source = reader.read_rect(rect, &mut scratch)?;
        let layout = FrameLayout::new(
            rect.width,
            rect.height,
            reader.layout().format,
            reader.layout().depth,
            reader.layout().samples,
            reader.layout().planar,
        )?;
        let region_reader = FrameReader::new(super::frame::shared_from_slice(source.bytes), layout)
            .with_expanded_1bit();
        return render_identity_into(
            &region_reader,
            info,
            params,
            (rect.width, rect.height),
            (rect.x, rect.y),
            None,
            sink,
        );
    }
    super::fused::render_geometry_into(reader, info, params, rect, None, sink)
}

/// True when [`FrameReader::read_rect`] can read `rect` directly: 4:2:2 needs an
/// even `x` and width, 4:2:0 also an even `y` (the shared chroma sample would
/// otherwise be cut in two). A misaligned region takes the fused band loop.
fn region_aligned(layout: &FrameLayout, rect: PixelRect) -> bool {
    match layout.format {
        FrameFormat::Ybr422 | FrameFormat::YbrPartial422 => {
            rect.x.is_multiple_of(2) && rect.width.is_multiple_of(2)
        }
        FrameFormat::Ybr420 => {
            rect.x.is_multiple_of(2) && rect.y.is_multiple_of(2) && rect.width.is_multiple_of(2)
        }
        _ => true,
    }
}

pub(super) fn render_identity_into(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    output: (u32, u32),
    origin: (u32, u32),
    control: Option<&RenderControl>,
    sink: &mut dyn ImageSink,
) -> Result<(), Error> {
    let format = sink.preferred_format();
    let color = output_is_color(info, params);
    check_output_format(format, color)?;
    // A monochrome render can be emitted at full 16-bit precision; every other
    // combination is expanded from the 8-bit BGRA display band.
    let mono16 = format == RowFormat::Gray16
        && !color
        && reader.layout().format == FrameFormat::Mono
        && reader.layout().samples == 1;
    let precise = matches!(format, RowFormat::Rgba16 | RowFormat::F32)
        && params.colormap.is_none()
        && params.overlays.is_empty();
    let renderer = if mono16 {
        None
    } else {
        Some(SourceRenderer::new(reader.layout(), info, params)?)
    };
    let rows_per_band = band_rows(reader.layout(), output, params, format);
    sink.begin(
        &effective_info(info, params),
        ImageLayout {
            width: output.0,
            height: output.1,
            origin,
            format,
            color,
        },
    )?;
    let mut scratch = Vec::new();
    let mut band = Vec::new();
    let mut y0 = 0u32;
    while y0 < output.1 {
        if let Some(control) = control {
            control.check()?;
        }
        let rows = rows_per_band.min(output.1 - y0);
        if precise {
            let row_bytes = output.0 as usize * format.bytes_per_pixel();
            renderer
                .as_ref()
                .expect("a precise renderer exists")
                .render_precise(reader, y0, rows, format, &mut scratch, &mut band)?;
            for row in 0..rows {
                let start = row as usize * row_bytes;
                sink.row(y0 + row, &band[start..start + row_bytes])?;
            }
        } else if mono16 {
            let source = reader.read_band(y0, rows, &mut scratch)?;
            let width = output.0 as usize;
            band.clear();
            band.resize(width * rows as usize * 2, 0);
            let depth = reader.layout().depth;
            let unit = match depth.allocated {
                32 => 4,
                16 => 2,
                _ => 1,
            };
            for index in 0..width * rows as usize {
                let value = match depth.allocated {
                    32 => {
                        let raw = u32::from_ne_bytes(
                            source.bytes[index * 4..index * 4 + 4]
                                .try_into()
                                .expect("4-byte sample"),
                        );
                        params.grayscale.map16(sample32_value(raw, depth))
                    }
                    _ => {
                        let raw = read_sample(source.bytes, index * unit, unit);
                        params
                            .grayscale
                            .map16(stored_value(depth.normalize(raw), depth))
                    }
                };
                band[index * 2..index * 2 + 2].copy_from_slice(&value.to_le_bytes());
            }
            let row_bytes = width * 2;
            for row in 0..rows {
                let start = row as usize * row_bytes;
                sink.row(y0 + row, &band[start..start + row_bytes])?;
            }
        } else {
            renderer.as_ref().expect("8-bit renderer exists").render(
                reader,
                y0,
                rows,
                &mut scratch,
                &mut band,
            )?;
            write_band(sink, y0, rows, output.0, &band)?;
        }
        y0 += rows;
        if let Some(control) = control {
            control.report(RenderProgress {
                frame: info.frame,
                rows_done: y0,
                rows_total: output.1,
            });
        }
    }
    sink.end()
}

pub(super) fn write_band(
    sink: &mut dyn ImageSink,
    y0: u32,
    rows: u32,
    width: u32,
    bytes: &[u8],
) -> Result<(), Error> {
    let format = sink.preferred_format();
    let row_bytes = width as usize * 4;
    if format == RowFormat::Bgra8 {
        if let Some((target, stride)) = sink.band_target(y0, rows) {
            for row in 0..rows as usize {
                let source = &bytes[row * row_bytes..(row + 1) * row_bytes];
                let start = row * stride;
                target[start..start + row_bytes].copy_from_slice(source);
            }
            return Ok(());
        }
        for row in 0..rows {
            sink.row(
                y0 + row,
                &bytes[row as usize * row_bytes..(row as usize + 1) * row_bytes],
            )?;
        }
        return Ok(());
    }
    let mut converted = vec![0u8; width as usize * format.bytes_per_pixel()];
    for row in 0..rows {
        convert_bgra_row(
            &bytes[row as usize * row_bytes..(row as usize + 1) * row_bytes],
            width,
            format,
            &mut converted,
        );
        sink.row(y0 + row, &converted)?;
    }
    Ok(())
}

/// Converts one BGRA row to the negotiated output format.
fn convert_bgra_row(source: &[u8], width: u32, format: RowFormat, out: &mut [u8]) {
    let pixels = width as usize;
    match format {
        RowFormat::Bgra8 => out[..pixels * 4].copy_from_slice(&source[..pixels * 4]),
        RowFormat::Gray16 => {
            for index in 0..pixels {
                let grey = u16::from(source[index * 4]) * 257;
                out[index * 2..index * 2 + 2].copy_from_slice(&grey.to_le_bytes());
            }
        }
        RowFormat::Rgba16 => {
            for index in 0..pixels {
                let pixel = &source[index * 4..index * 4 + 4];
                let values = [
                    u16::from(pixel[2]) * 257,
                    u16::from(pixel[1]) * 257,
                    u16::from(pixel[0]) * 257,
                    u16::MAX,
                ];
                for (component, value) in values.into_iter().enumerate() {
                    let at = index * 8 + component * 2;
                    out[at..at + 2].copy_from_slice(&value.to_le_bytes());
                }
            }
        }
        RowFormat::F32 => {
            for index in 0..pixels {
                let pixel = &source[index * 4..index * 4 + 4];
                let values = [
                    f32::from(pixel[2]) / 255.0,
                    f32::from(pixel[1]) / 255.0,
                    f32::from(pixel[0]) / 255.0,
                    1.0,
                ];
                for (component, value) in values.into_iter().enumerate() {
                    let at = index * 16 + component * 4;
                    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
}

/// The output rows one band may cover without exceeding `band_bytes`.
///
/// The source band, the BGRA tile and — for a non-BGRA sink — the converted row
/// all live at the same time, so all three count against the budget.
pub(super) fn band_rows(
    layout: &FrameLayout,
    output: (u32, u32),
    params: &RenderParams,
    format: RowFormat,
) -> u32 {
    let width = output.0 as usize;
    let rendered_row = width * 4;
    let converted_row = if format == RowFormat::Bgra8 {
        0
    } else {
        width * format.bytes_per_pixel()
    };
    let source_row = layout.band_row_bytes().max(1);
    let per_row = source_row
        .saturating_add(rendered_row)
        .saturating_add(converted_row)
        .max(1);
    let rows = (params.band_bytes / per_row).max(1);
    rows.min(output.1.max(1) as usize) as u32
}

/// Rejects an output format the pixels cannot fill.
///
/// `Gray16` carries display luminance, so a colour render (a palette, an RGB or
/// YBR source, a colormap or an overlay) has no luminance to emit; writing one
/// channel of BGRA would silently return the blue channel.
pub(super) fn check_output_format(format: RowFormat, color: bool) -> Result<(), Error> {
    if format == RowFormat::Gray16 && color {
        return Err(unsupported(
            "Gray16 output needs monochrome pixels; this image renders to colour",
        ));
    }
    Ok(())
}

pub(super) fn effective_info(info: &ImageInfo, params: &RenderParams) -> ImageInfo {
    let mut effective = info.clone();
    if matches!(
        effective.photometric,
        crate::pixel::photometric::PhotometricInterpretation::Monochrome1
            | crate::pixel::photometric::PhotometricInterpretation::Monochrome2
    ) {
        effective.apply_effective_options(
            &params.grayscale,
            params.window_source == WindowSource::Explicit,
        );
    }
    effective
}

pub(super) fn output_is_color(info: &ImageInfo, params: &RenderParams) -> bool {
    let grayscale = matches!(
        info.photometric,
        crate::pixel::photometric::PhotometricInterpretation::Monochrome1
            | crate::pixel::photometric::PhotometricInterpretation::Monochrome2
    );
    !grayscale || params.colormap.is_some() || !params.overlays.is_empty()
}

/// Per-render conversion state shared by every band.
struct SourceRenderer<'a> {
    layout: FrameLayout,
    width: usize,
    depth: BitDepth,
    options: &'a GrayscaleRenderOptions,
    mono_lut: Option<Vec<u8>>,
    ybr: Option<YbrPlan>,
    palette: Option<&'a PaletteLut>,
    colormap: Option<&'a ColorTable>,
    overlays: &'a [RenderOverlay],
    overlay_color: Color32,
}

struct YbrPlan {
    sampling: YbrSampling,
    planar: bool,
    partial: bool,
    scalar: bool,
    offsets: YbrOffsets,
    /// The raw→8-bit lookup table, omitted when samples shift inline (small
    /// 16-bit frames and the unusual scalar path).
    to8: Option<Vec<u8>>,
}

impl<'a> SourceRenderer<'a> {
    fn new(
        layout: &FrameLayout,
        info: &ImageInfo,
        params: &'a RenderParams,
    ) -> Result<Self, Error> {
        let depth = layout.depth;
        let mono_lut = if layout.format == FrameFormat::Mono && depth.allocated <= 16 {
            let entries = 1usize << depth.allocated;
            Some(
                (0..entries)
                    .map(|raw| {
                        params
                            .grayscale
                            .map(stored_value(depth.normalize(raw as u16), depth))
                    })
                    .collect(),
            )
        } else {
            None
        };
        let ybr = match layout.format {
            FrameFormat::YbrFull
            | FrameFormat::Ybr422
            | FrameFormat::YbrPartial422
            | FrameFormat::Ybr420 => Some(ybr_plan(layout)?),
            _ => None,
        };
        let palette = if layout.format == FrameFormat::Palette {
            Some(
                params
                    .palette
                    .as_deref()
                    .ok_or_else(|| unsupported("PALETTE COLOR needs its resolved palette LUT"))?,
            )
        } else {
            None
        };
        let grayscale = matches!(
            info.photometric,
            crate::pixel::photometric::PhotometricInterpretation::Monochrome1
                | crate::pixel::photometric::PhotometricInterpretation::Monochrome2
        );
        Ok(SourceRenderer {
            layout: *layout,
            width: layout.width as usize,
            depth,
            options: &params.grayscale,
            mono_lut,
            ybr,
            palette,
            colormap: if grayscale {
                params.colormap.as_ref()
            } else {
                None
            },
            overlays: &params.overlays,
            overlay_color: params.overlay_color,
        })
    }

    fn unit(&self) -> usize {
        match self.depth.allocated {
            16 => 2,
            32 => 4,
            _ => 1,
        }
    }

    fn shift8(&self, raw: u16) -> u8 {
        let stored = self.depth.stored;
        let value = self.depth.normalize(raw);
        if stored >= 8 {
            (value >> (stored - 8)) as u8
        } else {
            (value << (8 - stored)) as u8
        }
    }

    fn shift8_f64(&self, raw: u16) -> f64 {
        let stored = self.depth.stored;
        let value = self.depth.normalize(raw);
        if stored >= 8 {
            (value >> (stored - 8)) as f64
        } else {
            (value << (8 - stored)) as f64
        }
    }

    fn render(
        &self,
        reader: &FrameReader,
        y0: u32,
        rows: u32,
        scratch: &mut Vec<u8>,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let row_bytes = self.width * 4;
        out.clear();
        out.resize(rows as usize * row_bytes, 0);
        let band = reader.read_band(y0, rows, scratch)?;
        match self.layout.format {
            FrameFormat::Mono => self.render_mono(&band, out),
            FrameFormat::Rgb => self.render_rgb(&band, out),
            FrameFormat::Palette => self.render_palette(&band, out),
            FrameFormat::YbrFull
            | FrameFormat::Ybr422
            | FrameFormat::YbrPartial422
            | FrameFormat::Ybr420 => self.render_ybr(&band, y0, out),
        }
        if let Some(table) = self.colormap {
            for pixel in out.as_chunks_mut::<4>().0 {
                let colour = table.get(pixel[0]);
                pixel[0] = colour.b;
                pixel[1] = colour.g;
                pixel[2] = colour.r;
                if colour.a != 0 {
                    pixel[3] = colour.a;
                }
            }
        }
        self.apply_overlays(out, y0)?;
        Ok(())
    }

    /// Emits RGBA16/F32 rows from the source samples without going through the
    /// 8-bit display band. Colormaps and overlays are excluded by the caller
    /// (they are 8-bit elements).
    fn render_precise(
        &self,
        reader: &FrameReader,
        y0: u32,
        rows: u32,
        format: RowFormat,
        scratch: &mut Vec<u8>,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let band = reader.read_band(y0, rows, scratch)?;
        let row_bytes = self.width * format.bytes_per_pixel();
        out.clear();
        out.resize(rows as usize * row_bytes, 0);
        let unit = self.unit();
        let pixel_bytes = format.bytes_per_pixel();
        let mut store = |index: usize, red: f64, green: f64, blue: f64, alpha: f64| {
            let start = index * pixel_bytes;
            match format {
                RowFormat::Rgba16 => {
                    for (component, value) in [red, green, blue, alpha].into_iter().enumerate() {
                        let value = (value.clamp(0.0, 1.0) * 65535.0).round() as u16;
                        out[start + component * 2..start + component * 2 + 2]
                            .copy_from_slice(&value.to_le_bytes());
                    }
                }
                RowFormat::F32 => {
                    for (component, value) in [red, green, blue, alpha].into_iter().enumerate() {
                        let value = value.clamp(0.0, 1.0) as f32;
                        out[start + component * 4..start + component * 4 + 4]
                            .copy_from_slice(&value.to_le_bytes());
                    }
                }
                _ => {}
            }
        };
        match self.layout.format {
            FrameFormat::Mono => {
                let count = self.width * band.rows as usize;
                for index in 0..count {
                    let gray = match self.depth.allocated {
                        32 => {
                            let raw = u32::from_ne_bytes(
                                band.bytes[index * 4..index * 4 + 4]
                                    .try_into()
                                    .expect("4-byte sample"),
                            );
                            f64::from(self.options.map16(sample32_value(raw, self.depth))) / 65535.0
                        }
                        _ => {
                            let raw = read_sample(band.bytes, index * unit, unit);
                            f64::from(
                                self.options
                                    .map16(stored_value(self.depth.normalize(raw), self.depth)),
                            ) / 65535.0
                        }
                    };
                    store(index, gray, gray, gray, 1.0);
                }
            }
            FrameFormat::Rgb => {
                let width = self.width;
                for row in 0..band.rows as usize {
                    for x in 0..width {
                        let (red, green, blue) = if self.layout.planar {
                            let index = row * width + x;
                            (
                                read_sample(
                                    band.bytes,
                                    band.segments[0].start + index * unit,
                                    unit,
                                ),
                                read_sample(
                                    band.bytes,
                                    band.segments[1].start + index * unit,
                                    unit,
                                ),
                                read_sample(
                                    band.bytes,
                                    band.segments[2].start + index * unit,
                                    unit,
                                ),
                            )
                        } else {
                            let base = (row * width + x) * 3 * unit;
                            (
                                read_sample(band.bytes, base, unit),
                                read_sample(band.bytes, base + unit, unit),
                                read_sample(band.bytes, base + 2 * unit, unit),
                            )
                        };
                        store(
                            row * width + x,
                            self.unit_value(red),
                            self.unit_value(green),
                            self.unit_value(blue),
                            1.0,
                        );
                    }
                }
            }
            FrameFormat::Palette => {
                let lut = self.palette.expect("palette renderer has a LUT");
                let count = self.width * band.rows as usize;
                for index in 0..count {
                    let value = self
                        .depth
                        .normalize(read_sample(band.bytes, index * unit, unit))
                        as usize;
                    let entry = lut
                        .table
                        .get(value)
                        .or_else(|| lut.table.last())
                        .copied()
                        .unwrap_or([0, 0, 0, 0xFF]);
                    store(
                        index,
                        f64::from(entry[0]) / 255.0,
                        f64::from(entry[1]) / 255.0,
                        f64::from(entry[2]) / 255.0,
                        f64::from(entry[3]) / 255.0,
                    );
                }
            }
            FrameFormat::YbrFull
            | FrameFormat::Ybr422
            | FrameFormat::YbrPartial422
            | FrameFormat::Ybr420 => {
                let plan = self.ybr.as_ref().expect("YBR renderer has a plan");
                let width = self.width;
                let rows = band.rows as usize;
                let mut put = |index: usize, y: u16, cb: u16, cr: u16| {
                    let (red, green, blue) = if plan.partial {
                        ybr_partial_to_rgb(
                            self.unit_value(y) * 255.0,
                            self.unit_value(cb) * 255.0,
                            self.unit_value(cr) * 255.0,
                        )
                    } else {
                        ybr_full_to_rgb(
                            self.unit_value(y) * 255.0,
                            self.unit_value(cb) * 255.0,
                            self.unit_value(cr) * 255.0,
                        )
                    };
                    store(
                        index,
                        f64::from(red) / 255.0,
                        f64::from(green) / 255.0,
                        f64::from(blue) / 255.0,
                        1.0,
                    );
                };
                match plan.sampling {
                    YbrSampling::Full if plan.planar => {
                        for row in 0..rows {
                            for x in 0..width {
                                let index = row * width + x;
                                put(
                                    index,
                                    read_sample(
                                        band.bytes,
                                        band.segments[0].start + index * unit,
                                        unit,
                                    ),
                                    read_sample(
                                        band.bytes,
                                        band.segments[1].start + index * unit,
                                        unit,
                                    ),
                                    read_sample(
                                        band.bytes,
                                        band.segments[2].start + index * unit,
                                        unit,
                                    ),
                                );
                            }
                        }
                    }
                    YbrSampling::Full => {
                        for row in 0..rows {
                            for x in 0..width {
                                let base = (row * width + x) * 3 * unit;
                                put(
                                    row * width + x,
                                    read_sample(band.bytes, base, unit),
                                    read_sample(band.bytes, base + unit, unit),
                                    read_sample(band.bytes, base + 2 * unit, unit),
                                );
                            }
                        }
                    }
                    YbrSampling::H2 => {
                        let row_bytes = (width / 2) * 4 * unit;
                        for row in 0..rows {
                            for x in 0..width {
                                let base = row * row_bytes + (x / 2) * 4 * unit;
                                put(
                                    row * width + x,
                                    read_sample(band.bytes, base + (x % 2) * unit, unit),
                                    read_sample(band.bytes, base + 2 * unit, unit),
                                    read_sample(band.bytes, base + 3 * unit, unit),
                                );
                            }
                        }
                    }
                    YbrSampling::H2V2 => {
                        let columns = width.div_ceil(2) * 2;
                        let chroma_columns = columns / 2;
                        let chroma_start = y0 as usize / 2;
                        for row in 0..rows {
                            for x in 0..width {
                                let luma_index = row * columns + x;
                                let chroma_index = ((y0 as usize + row) / 2 - chroma_start)
                                    * chroma_columns
                                    + x / 2;
                                put(
                                    row * width + x,
                                    read_sample(band.bytes, luma_index * unit, unit),
                                    read_sample(
                                        band.bytes,
                                        band.segments[1].start + chroma_index * unit,
                                        unit,
                                    ),
                                    read_sample(
                                        band.bytes,
                                        band.segments[2].start + chroma_index * unit,
                                        unit,
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn unit_value(&self, raw: u16) -> f64 {
        let stored = self.depth.stored;
        let max = if stored >= 16 {
            65535.0
        } else {
            f64::from((1u32 << stored) - 1)
        };
        f64::from(self.depth.normalize(raw)) / max
    }

    fn render_mono(&self, band: &super::frame::Band<'_>, out: &mut [u8]) {
        let bytes = band.bytes;
        let count = self.width * band.rows as usize;
        let unit = self.unit();
        for index in 0..count {
            let gray = match self.depth.allocated {
                32 => {
                    let raw = u32::from_ne_bytes(
                        bytes[index * 4..index * 4 + 4]
                            .try_into()
                            .expect("4-byte sample"),
                    );
                    self.options.map(sample32_value(raw, self.depth))
                }
                _ => {
                    let raw = read_sample(bytes, index * unit, unit);
                    self.mono_lut.as_ref().expect("8/16-bit mono has a LUT")[raw as usize]
                }
            };
            out[index * 4..index * 4 + 4].copy_from_slice(&[gray, gray, gray, 0xFF]);
        }
    }

    fn render_rgb(&self, band: &super::frame::Band<'_>, out: &mut [u8]) {
        let bytes = band.bytes;
        let segments = &band.segments;
        let unit = self.unit();
        let width = self.width;
        for row in 0..band.rows as usize {
            for x in 0..width {
                let (r, g, b) = if self.layout.planar {
                    let index = row * width + x;
                    (
                        read_sample(bytes, segments[0].start + index * unit, unit),
                        read_sample(bytes, segments[1].start + index * unit, unit),
                        read_sample(bytes, segments[2].start + index * unit, unit),
                    )
                } else {
                    let index = (row * width + x) * 3;
                    let base = index * unit;
                    (
                        read_sample(bytes, base, unit),
                        read_sample(bytes, base + unit, unit),
                        read_sample(bytes, base + 2 * unit, unit),
                    )
                };
                let pixel = row * width * 4 + x * 4;
                out[pixel] = self.shift8(b);
                out[pixel + 1] = self.shift8(g);
                out[pixel + 2] = self.shift8(r);
                out[pixel + 3] = 0xFF;
            }
        }
    }

    fn render_palette(&self, band: &super::frame::Band<'_>, out: &mut [u8]) {
        let lut = self.palette.expect("palette renderer has a LUT");
        let bytes = band.bytes;
        let unit = self.unit();
        let count = self.width * band.rows as usize;
        for index in 0..count {
            let value = self.depth.normalize(read_sample(bytes, index * unit, unit)) as usize;
            let entry = lut
                .table
                .get(value)
                .or_else(|| lut.table.last())
                .copied()
                .unwrap_or([0, 0, 0, 0xFF]);
            out[index * 4..index * 4 + 4].copy_from_slice(&entry);
        }
    }

    fn render_ybr(&self, band: &super::frame::Band<'_>, y0: u32, out: &mut [u8]) {
        let plan = self.ybr.as_ref().expect("YBR renderer has a plan");
        let bytes = band.bytes;
        let segments = &band.segments;
        let unit = self.unit();
        let width = self.width;
        let rows = band.rows as usize;
        let mut put = |index: usize, y: u16, cb: u16, cr: u16| {
            let pixel = if plan.scalar {
                let (r, g, b) = if plan.partial {
                    ybr_partial_to_rgb(self.shift8_f64(y), self.shift8_f64(cb), self.shift8_f64(cr))
                } else {
                    ybr_full_to_rgb(self.shift8_f64(y), self.shift8_f64(cb), self.shift8_f64(cr))
                };
                [b, g, r, 0xFF]
            } else if let Some(table) = &plan.to8 {
                plan.offsets
                    .pixel(table[y as usize], table[cb as usize], table[cr as usize])
            } else {
                // Small 16-bit frames (and fused source rectangles) shift
                // inline; the result is byte-identical to the table.
                plan.offsets
                    .pixel(self.shift8(y), self.shift8(cb), self.shift8(cr))
            };
            out[index * 4..index * 4 + 4].copy_from_slice(&pixel);
        };
        match plan.sampling {
            YbrSampling::Full if plan.planar => {
                for row in 0..rows {
                    for x in 0..width {
                        let index = row * width + x;
                        put(
                            index,
                            read_sample(bytes, segments[0].start + index * unit, unit),
                            read_sample(bytes, segments[1].start + index * unit, unit),
                            read_sample(bytes, segments[2].start + index * unit, unit),
                        );
                    }
                }
            }
            YbrSampling::Full => {
                for row in 0..rows {
                    for x in 0..width {
                        let base = (row * width + x) * 3 * unit;
                        put(
                            row * width + x,
                            read_sample(bytes, base, unit),
                            read_sample(bytes, base + unit, unit),
                            read_sample(bytes, base + 2 * unit, unit),
                        );
                    }
                }
            }
            YbrSampling::H2 => {
                let row_bytes = (width / 2) * 4 * unit;
                for row in 0..rows {
                    for x in 0..width {
                        let base = row * row_bytes + (x / 2) * 4 * unit;
                        put(
                            row * width + x,
                            read_sample(bytes, base + (x % 2) * unit, unit),
                            read_sample(bytes, base + 2 * unit, unit),
                            read_sample(bytes, base + 3 * unit, unit),
                        );
                    }
                }
            }
            YbrSampling::H2V2 => {
                let columns = width.div_ceil(2) * 2;
                let chroma_columns = columns / 2;
                let chroma_start = y0 as usize / 2;
                for row in 0..rows {
                    for x in 0..width {
                        let luma_index = row * columns + x;
                        let chroma_index =
                            ((y0 as usize + row) / 2 - chroma_start) * chroma_columns + x / 2;
                        put(
                            row * width + x,
                            read_sample(bytes, luma_index * unit, unit),
                            read_sample(bytes, segments[1].start + chroma_index * unit, unit),
                            read_sample(bytes, segments[2].start + chroma_index * unit, unit),
                        );
                    }
                }
            }
        }
    }

    fn apply_overlays(&self, out: &mut [u8], y0: u32) -> Result<(), Error> {
        if self.overlays.is_empty() {
            return Ok(());
        }
        let width = self.width as i32;
        let rows = out.len() / (self.width * 4);
        for overlay in self.overlays {
            let data = overlay.bits.data().map_err(Error::Io)?;
            let bytes = data.as_ref();
            let columns = overlay.columns as usize;
            let overlay_rows = overlay.rows as usize;
            if columns == 0 || overlay_rows == 0 {
                continue;
            }
            if bytes.len() < (columns * overlay_rows).div_ceil(8) {
                continue;
            }
            let top = overlay.origin.1;
            let left = overlay.origin.0;
            let tile_top = y0 as i32;
            let first_row = (top - tile_top).max(0);
            let last_row = ((top + overlay_rows as i32) - tile_top).min(rows as i32);
            for row in first_row..last_row {
                let overlay_row = tile_top + row - top;
                let base = row as usize * self.width * 4;
                let bit_base = overlay_row as usize * columns;
                for column in 0..overlay.columns as i32 {
                    let x = left + column;
                    if x < 0 || x >= width {
                        continue;
                    }
                    let bit = bit_base + column as usize;
                    if bytes[bit / 8] & (1 << (bit % 8)) == 0 {
                        continue;
                    }
                    let pixel = base + x as usize * 4;
                    out[pixel] |= self.overlay_color.b;
                    out[pixel + 1] |= self.overlay_color.g;
                    out[pixel + 2] |= self.overlay_color.r;
                    out[pixel + 3] |= 0xFF;
                }
            }
        }
        Ok(())
    }
}

fn ybr_plan(layout: &FrameLayout) -> Result<YbrPlan, Error> {
    let (sampling, partial, planar) = match layout.format {
        FrameFormat::YbrFull => (YbrSampling::Full, false, layout.planar),
        FrameFormat::Ybr422 => (YbrSampling::H2, false, false),
        FrameFormat::YbrPartial422 => (YbrSampling::H2, true, false),
        FrameFormat::Ybr420 => (YbrSampling::H2V2, true, true),
        _ => return Err(unsupported("not a YBR layout")),
    };
    let depth = layout.depth;
    let scalar = !(depth.stored == depth.allocated || depth.high_bit < depth.allocated);
    let offsets = if partial {
        YbrOffsets::partial()
    } else {
        YbrOffsets::full()
    };
    // Match the whole-frame reference threshold: a 16-bit frame builds the
    // 64 KiB table only when `columns * rows * 3 >= 65536`; smaller frames (and
    // the fused path's smaller source rectangles) shift inline.
    let pixels = u64::from(layout.width) * u64::from(layout.height);
    let build_table =
        !scalar && !(depth.allocated == 16 && pixels.saturating_mul(3) < (1u64 << 16));
    let to8 = if build_table {
        let entries = 1usize << depth.allocated;
        Some(
            (0..entries)
                .map(|raw| {
                    let stored = depth.stored;
                    let value = depth.normalize(raw as u16);
                    if stored >= 8 {
                        (value >> (stored - 8)) as u8
                    } else {
                        (value << (8 - stored)) as u8
                    }
                })
                .collect(),
        )
    } else {
        None
    };
    Ok(YbrPlan {
        sampling,
        planar,
        partial,
        scalar,
        offsets,
        to8,
    })
}

fn read_sample(bytes: &[u8], index: usize, unit: usize) -> u16 {
    if unit == 1 {
        bytes[index] as u16
    } else {
        u16::from_ne_bytes([bytes[index], bytes[index + 1]])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ybr_layout(
        width: u32,
        height: u32,
        allocated: u16,
        stored: u16,
        high_bit: u16,
    ) -> FrameLayout {
        FrameLayout::new(
            width,
            height,
            FrameFormat::YbrFull,
            BitDepth::new(allocated, stored, high_bit, false),
            3,
            false,
        )
        .unwrap()
    }

    #[test]
    fn ybr_plan_builds_the_table_only_for_large_16_bit_frames() {
        let small = ybr_plan(&ybr_layout(16, 16, 16, 16, 15)).unwrap();
        assert!(!small.scalar);
        assert!(small.to8.is_none(), "small 16-bit frames shift inline");

        let large = ybr_plan(&ybr_layout(256, 86, 16, 16, 15)).unwrap();
        assert!(!large.scalar);
        assert!(large.to8.as_ref().is_some_and(|table| table.len() == 65536));

        let eight = ybr_plan(&ybr_layout(16, 16, 8, 8, 7)).unwrap();
        assert!(eight.to8.as_ref().is_some_and(|table| table.len() == 256));

        // Malformed depth keeps the unusual scalar conversion without a table.
        let unusual = ybr_plan(&ybr_layout(16, 16, 8, 7, 8)).unwrap();
        assert!(unusual.scalar);
        assert!(unusual.to8.is_none());
    }
}
