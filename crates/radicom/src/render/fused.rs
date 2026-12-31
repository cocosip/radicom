//! Fused transform and scale inside the band loop (design §6.2/§6.3, P4).
//!
//! Bands partition **output** rows. For one band this module maps the output rows
//! back through the two scale stages and the rotation/flip/pan transform, reads
//! only the source rectangle the band needs, and resamples it. The per-pixel
//! arithmetic is the whole-frame path's, not a re-derivation: the mapping is
//! [`SpatialTransform::apply_to`]'s inverse and each scale stage uses
//! [`bilinear_bgra32`](super::interpolation::bilinear_bgra32)'s grid and
//! expression, in the documented order (transform, then
//! `SpatialTransform::scale`, then `RenderParams::scale`). Two sequential
//! bilinear passes are not one fused pass, so both stages run.
//!
//! The output stays 8-bit BGRA whatever the leave format ([`write_band`] converts
//! it), so the display contract is unchanged: a scaled or rotated `Gray16`
//! output is still expanded from the 8-bit display band (design §15).
//!
//! Overlays are composited in source coordinates, before the transform, exactly
//! like the whole-frame path; a band renders its source rectangle through
//! [`render_identity_into`] with the overlay planes shifted into the rectangle's
//! local coordinates.

use super::engine::{
    check_output_format, display_dimensions, display_size, effective_info, output_is_color,
    render_identity_into, scaled_dimension, valid_scale, write_band, RenderControl, RenderParams,
    RenderProgress,
};
use super::frame::{shared_from_slice, FrameFormat, FrameLayout, FrameReader, PixelRect};
use super::info::ImageInfo;
use super::interpolation::ratio;
use super::sink::{ImageLayout, ImageSink, RawImageSink};
use super::{unsupported, RawImage, RenderOverlay, SpatialTransform};
use crate::error::Error;

/// Pixels the pan/flip/rotation can expose: opaque black, like `apply_to`.
const BLACK: [u8; 4] = [0, 0, 0, 0xFF];

/// Renders `output` (final output coordinates) into `sink`.
///
/// `output` is `(0, 0, out_width, out_height)` for a whole frame. The sink's
/// `row(y)` is region-local and `ImageLayout::origin` carries the region
/// position, so tiles assemble into the whole-image result byte for byte.
pub(super) fn render_geometry_into(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    output: PixelRect,
    control: Option<&RenderControl>,
    sink: &mut dyn ImageSink,
) -> Result<(), Error> {
    let (out_width, out_height) = display_size(info, params)?;
    if output.width == 0 || output.height == 0 {
        return Err(unsupported("render region is empty"));
    }
    let x_end = output
        .x
        .checked_add(output.width)
        .ok_or_else(|| unsupported("render region x range overflows"))?;
    let y_end = output
        .y
        .checked_add(output.height)
        .ok_or_else(|| unsupported("render region y range overflows"))?;
    if x_end > out_width || y_end > out_height {
        return Err(unsupported(&format!(
            "region {}x{} at ({}, {}) exceeds the {}x{} output",
            output.width, output.height, output.x, output.y, out_width, out_height
        )));
    }
    if let Some(control) = control {
        control.check()?;
    }

    let plan = Plan::new(info, &params.transform);
    // Stage 1 is `SpatialTransform::scale`, stage 2 is `RenderParams::scale`
    // (design §6.1); `display_size` resolves the same chain, so the output
    // dimensions and stage 2 agree by construction. An inactive stage leaves the
    // dimensions alone.
    let (b_width, b_height) = scaled_size(plan.a_width, plan.a_height, params.transform.scale);
    let horizontal1 = Stage::new(plan.a_width, b_width);
    let vertical1 = Stage::new(plan.a_height, b_height);
    let horizontal2 = Stage::new(b_width, out_width);
    let vertical2 = Stage::new(b_height, out_height);

    let color = output_is_color(info, params);
    check_output_format(sink.preferred_format(), color)?;
    sink.begin(
        &effective_info(info, params),
        ImageLayout {
            width: output.width,
            height: output.height,
            origin: (output.x, output.y),
            format: sink.preferred_format(),
            color,
        },
    )?;

    // Output columns → stage-2 input columns → stage-1 input columns. Both are
    // contiguous because a scale grid is monotone and bilinear reads one
    // neighbour per side.
    let output_columns = (output.x, x_end);
    let (b_low, b_high) = horizontal2.read_range(output_columns.0, output_columns.1 - 1);
    let (a_low, a_high) = horizontal1.read_range(b_low, b_high);
    let a_columns = (a_low, a_high + 1);
    let b_columns = (b_low, b_high + 1);
    let a_column_count = (a_columns.1 - a_columns.0) as usize;
    let b_column_count = (b_columns.1 - b_columns.0) as usize;
    let out_column_count = output.width as usize;

    // Column weights, rebased onto the band buffers. An inactive stage yields
    // the identity weights, which resample exactly (see `Stage::weights`).
    let stage1_columns = column_weights(horizontal1, b_columns, a_columns.0);
    let stage2_columns = column_weights(horizontal2, output_columns, b_columns.0);

    let rows_per_band = band_rows(
        out_column_count,
        a_column_count,
        b_column_count,
        (plan.a_height as f64 / out_height as f64).max(1.0),
        params.band_bytes,
        output.height,
    );
    let mut a_band = Vec::new();
    let mut b_band = Vec::new();
    let mut out_band = Vec::new();
    let mut done = 0u32;
    while done < output.height {
        if let Some(control) = control {
            control.check()?;
        }
        let rows = rows_per_band.min(output.height - done);
        let out_rows = (output.y + done, output.y + done + rows);
        let (b_row_low, b_row_high) = vertical2.read_range(out_rows.0, out_rows.1 - 1);
        let (a_row_low, a_row_high) = vertical1.read_range(b_row_low, b_row_high);
        let a_rows = (a_row_low, a_row_high + 1);
        let b_rows = (b_row_low, b_row_high + 1);

        // The pre-scale band: the transform's source rectangle, mapped.
        a_band.resize((a_rows.1 - a_rows.0) as usize * a_column_count * 4, 0);
        let source = match plan.source_rect(a_rows, a_columns) {
            Some(rect) => {
                let rect = aligned_source_rect(rect, reader.layout());
                Some((render_source_rect(reader, info, params, rect)?, rect))
            }
            None => None,
        };
        fill_pre_scale_band(
            &plan,
            source.as_ref().map(|(image, rect)| (image, *rect)),
            &mut a_band,
            a_rows,
            a_columns,
        );

        // Stage 1: the first scale (inside the transform), when it resizes.
        let scaled1 = horizontal1.active() || vertical1.active();
        if scaled1 {
            b_band.resize((b_rows.1 - b_rows.0) as usize * b_column_count * 4, 0);
            let pre = Rows {
                bytes: &a_band,
                first: a_rows.0,
                stride: a_column_count * 4,
            };
            for index in b_rows.0..b_rows.1 {
                let (first, second, weight, _) = vertical1.weights(index);
                let start = (index - b_rows.0) as usize * b_column_count * 4;
                resample_row(
                    pre.row(first),
                    pre.row(second),
                    &stage1_columns,
                    (1.0 - weight, weight),
                    &mut b_band[start..start + b_column_count * 4],
                );
            }
        }
        let intermediate = if scaled1 {
            Rows {
                bytes: &b_band,
                first: b_rows.0,
                stride: b_column_count * 4,
            }
        } else {
            Rows {
                bytes: &a_band,
                first: a_rows.0,
                stride: a_column_count * 4,
            }
        };

        // Stage 2: the render scale, when it resizes.
        out_band.resize(rows as usize * out_column_count * 4, 0);
        let scaled2 = horizontal2.active() || vertical2.active();
        for index in out_rows.0..out_rows.1 {
            let start = (index - out_rows.0) as usize * out_column_count * 4;
            let target = &mut out_band[start..start + out_column_count * 4];
            if scaled2 {
                let (first, second, weight, _) = vertical2.weights(index);
                resample_row(
                    intermediate.row(first),
                    intermediate.row(second),
                    &stage2_columns,
                    (1.0 - weight, weight),
                    target,
                );
            } else {
                target.copy_from_slice(intermediate.row(index as usize));
            }
        }
        write_band(sink, done, rows, output.width, &out_band)?;
        done += rows;
        if let Some(control) = control {
            control.report(RenderProgress {
                frame: info.frame,
                rows_done: done,
                rows_total: output.height,
            });
        }
    }
    sink.end()
}

/// The pre-scale geometry: where an output pixel reads in the source frame.
///
/// This is the inverse of [`SpatialTransform::apply_to`]: pan shifts the output
/// grid, flips mirror it, and the rotation maps the mirrored coordinate into the
/// source. A pixel outside the panned window is opaque black (`BLACK`).
struct Plan {
    /// Rotation in 0/90/180/270 degrees; any other angle is ignored, like
    /// `apply_to`.
    angle: i32,
    flip_x: bool,
    flip_y: bool,
    /// Pan rounded to whole pixels in the pre-scale grid.
    dx: i64,
    dy: i64,
    /// Pre-scale (post-rotation, pre-scale-factor) dimensions.
    a_width: u32,
    a_height: u32,
    /// Vertical Pixel Aspect Ratio resampling grid (source rows -> display rows).
    par: Stage,
}

impl Plan {
    fn new(info: &ImageInfo, transform: &SpatialTransform) -> Self {
        let angle = transform.rotation.rem_euclid(360);
        let angle = if matches!(angle, 90 | 180 | 270) {
            angle
        } else {
            0
        };
        let (display_width, display_height) = display_dimensions(info);
        let (a_width, a_height) = if matches!(angle, 90 | 270) {
            (display_height, display_width)
        } else {
            (display_width, display_height)
        };
        Plan {
            angle,
            flip_x: transform.flip_x,
            flip_y: transform.flip_y,
            dx: i64::from(transform.pan.x.round() as i32),
            dy: i64::from(transform.pan.y.round() as i32),
            a_width,
            a_height,
            par: Stage::new(info.height, display_height),
        }
    }

    /// `value` shifted by the pan and mirrored, or `None` where pan exposes black.
    fn mirror(value: u32, shift: i64, span: u32, flip: bool) -> Option<u32> {
        let shifted = i64::from(value) - shift;
        if !(0..i64::from(span)).contains(&shifted) {
            return None;
        }
        let mirrored = if flip {
            i64::from(span) - 1 - shifted
        } else {
            shifted
        };
        u32::try_from(mirrored).ok()
    }

    fn mirrored_column(&self, x: u32) -> Option<u32> {
        Self::mirror(x, self.dx, self.a_width, self.flip_x)
    }

    fn mirrored_row(&self, y: u32) -> Option<u32> {
        Self::mirror(y, self.dy, self.a_height, self.flip_y)
    }

    /// The pre-transform display coordinate of a target pixel, after pan,
    /// flips and rotation. The vertical axis is the PAR-corrected display grid.
    fn display_coords(&self, x: u32, y: u32) -> Option<(u32, u32)> {
        match self.angle {
            90 => Some((
                self.mirrored_row(y)?,
                self.a_width - 1 - self.mirrored_column(x)?,
            )),
            270 => Some((
                self.a_height - 1 - self.mirrored_row(y)?,
                self.mirrored_column(x)?,
            )),
            180 => Some((
                self.a_width - 1 - self.mirrored_column(x)?,
                self.a_height - 1 - self.mirrored_row(y)?,
            )),
            _ => Some((self.mirrored_column(x)?, self.mirrored_row(y)?)),
        }
    }

    fn row_display_x(&self, y: u32) -> Option<u32> {
        let mirrored = self.mirrored_row(y)?;
        Some(match self.angle {
            270 => self.a_height - 1 - mirrored,
            _ => mirrored,
        })
    }

    fn row_display_y(&self, y: u32) -> Option<u32> {
        let mirrored = self.mirrored_row(y)?;
        Some(match self.angle {
            180 => self.a_height - 1 - mirrored,
            _ => mirrored,
        })
    }

    fn column_display_x(&self, x: u32) -> Option<u32> {
        let mirrored = self.mirrored_column(x)?;
        Some(match self.angle {
            180 => self.a_width - 1 - mirrored,
            _ => mirrored,
        })
    }

    fn column_display_y(&self, x: u32) -> Option<u32> {
        let mirrored = self.mirrored_column(x)?;
        Some(match self.angle {
            90 => self.a_width - 1 - mirrored,
            _ => mirrored,
        })
    }

    /// The source rectangle the pre-scale band `rows` x `columns` reads, or `None`
    /// when pan hides the whole band.
    ///
    /// Both ranges are half-open and may extend outside the panned window; the
    /// part inside it is the rectangle. The maps are monotone, so the endpoints
    /// bound the range.
    fn source_rect(&self, rows: (u32, u32), columns: (u32, u32)) -> Option<PixelRect> {
        let (row_low, row_high) = clip(rows, self.dy, self.a_height)?;
        let (column_low, column_high) = clip(columns, self.dx, self.a_width)?;
        let (display_x_low, display_x_high, display_y_low, display_y_high) =
            if matches!(self.angle, 90 | 270) {
                (
                    self.row_display_x(row_low)?,
                    self.row_display_x(row_high - 1)?,
                    self.column_display_y(column_low)?,
                    self.column_display_y(column_high - 1)?,
                )
            } else {
                (
                    self.column_display_x(column_low)?,
                    self.column_display_x(column_high - 1)?,
                    self.row_display_y(row_low)?,
                    self.row_display_y(row_high - 1)?,
                )
            };
        let (sx_low, sx_high) = (
            display_x_low.min(display_x_high),
            display_x_low.max(display_x_high),
        );
        let (display_y_low, display_y_high) = (
            display_y_low.min(display_y_high),
            display_y_low.max(display_y_high),
        );
        let (sy_low, sy_high) = if self.par.active() {
            self.par.read_range(display_y_low, display_y_high)
        } else {
            (display_y_low, display_y_high)
        };
        Some(PixelRect::new(
            sx_low,
            sy_low,
            sx_high - sx_low + 1,
            sy_high - sy_low + 1,
        ))
    }
}

/// Clips a half-open range to the panned window `shift..shift + span`.
fn clip(range: (u32, u32), shift: i64, span: u32) -> Option<(u32, u32)> {
    let low = i64::from(range.0).max(shift);
    let high = i64::from(range.1).min(shift + i64::from(span));
    (low < high).then_some((low as u32, high as u32))
}

/// One bilinear rescale stage along one axis (design §6.3).
///
/// `input == output` is the identity: the stage is inactive, `weights` returns a
/// single sample, and resampling with it reproduces the input exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stage {
    input: u32,
    output: u32,
}

impl Stage {
    fn new(input: u32, output: u32) -> Self {
        Stage { input, output }
    }

    fn active(&self) -> bool {
        self.input != self.output
    }

    /// `(first, second, weight_first, weight_second)` for one output index, on
    /// [`bilinear_bgra32`](super::interpolation::bilinear_bgra32)'s grid:
    /// `index * (input - 1) / (output - 1)`, the second sample clamped to the
    /// last input index.
    fn weights(&self, index: u32) -> (usize, usize, f64, f64) {
        if !self.active() {
            let index = index as usize;
            return (index, index, 0.0, 1.0);
        }
        let position = index as f64 * ratio(self.input as usize, self.output as usize);
        let first = position as usize;
        let last = self.input.saturating_sub(1) as usize;
        let second = if first == last { first } else { first + 1 };
        let weight = position - first as f64;
        (first, second, weight, 1.0 - weight)
    }

    /// The inclusive input range the inclusive output range `low..=high` reads.
    fn read_range(&self, low: u32, high: u32) -> (u32, u32) {
        if !self.active() {
            return (low, high);
        }
        (self.weights(low).0 as u32, self.weights(high).1 as u32)
    }
}

/// Column weights for `output` columns, rebased by `origin` into a band buffer.
fn column_weights(stage: Stage, output: (u32, u32), origin: u32) -> Vec<(usize, usize, f64, f64)> {
    (output.0..output.1)
        .map(|index| {
            let (first, second, weight, other) = stage.weights(index);
            (
                first - origin as usize,
                second - origin as usize,
                weight,
                other,
            )
        })
        .collect()
}

/// Resamples one BGRA row from two input rows, exactly like
/// [`bilinear_bgra32`](super::interpolation::bilinear_bgra32): a horizontal blend
/// per input row, then the vertical blend, then a truncating cast. Alpha is
/// opaque, as the whole-frame operator writes it.
fn resample_row(
    top: &[u8],
    bottom: &[u8],
    columns: &[(usize, usize, f64, f64)],
    vertical: (f64, f64),
    out: &mut [u8],
) {
    for (index, &(first, second, weight, other)) in columns.iter().enumerate() {
        let start = index * 4;
        for channel in 0..3 {
            let value = vertical.0
                * (other * f64::from(top[first * 4 + channel])
                    + weight * f64::from(top[second * 4 + channel]))
                + vertical.1
                    * (other * f64::from(bottom[first * 4 + channel])
                        + weight * f64::from(bottom[second * 4 + channel]));
            out[start + channel] = value as u8;
        }
        out[start + 3] = 0xFF;
    }
}

/// A band of BGRA rows addressed by absolute row index.
#[derive(Clone, Copy)]
struct Rows<'a> {
    bytes: &'a [u8],
    first: u32,
    stride: usize,
}

impl<'a> Rows<'a> {
    fn row(&self, index: usize) -> &'a [u8] {
        let start = (index - self.first as usize) * self.stride;
        &self.bytes[start..start + self.stride]
    }
}

/// The dimensions after one scale factor, matching `RawImage::scaled`.
fn scaled_size(width: u32, height: u32, factor: f64) -> (u32, u32) {
    if valid_scale(factor) {
        (
            scaled_dimension(width, factor),
            scaled_dimension(height, factor),
        )
    } else {
        (width, height)
    }
}

/// Output rows per band: the band budget covers the output, the intermediate and
/// the pre-scale rows it needs.
fn band_rows(
    out_columns: usize,
    a_columns: usize,
    b_columns: usize,
    a_rows_per_output_row: f64,
    budget: usize,
    out_height: u32,
) -> u32 {
    // 12 bytes per pre-scale pixel: BGRA plus the widest source sample (6 bytes
    // for 16-bit RGB) rounded up.
    let a_row_bytes = (a_rows_per_output_row * a_columns as f64).ceil() as usize * 12;
    let per_row = out_columns * 4 + b_columns * 4 + a_row_bytes + 1;
    (budget / per_row.max(1))
        .max(1)
        .min(out_height.max(1) as usize) as u32
}

/// Expands a source rectangle to the even boundaries 4:2:2 and 4:2:0 reads need.
///
/// The extra samples are never read by the mapping, so this only makes the
/// rectangle readable.
fn aligned_source_rect(rect: PixelRect, layout: &FrameLayout) -> PixelRect {
    let mut x = rect.x;
    let mut y = rect.y;
    let mut x_end = rect.x + rect.width;
    let mut y_end = rect.y + rect.height;
    if matches!(
        layout.format,
        FrameFormat::Ybr422 | FrameFormat::YbrPartial422 | FrameFormat::Ybr420
    ) {
        x &= !1;
        x_end = ((x_end + 1) & !1).min(layout.width);
    }
    if layout.format == FrameFormat::Ybr420 {
        y &= !1;
        y_end = ((y_end + 1) & !1).min(layout.height);
    }
    PixelRect::new(x, y, x_end - x, y_end - y)
}

/// Renders one source rectangle to BGRA through the identity band engine.
///
/// ponytail: one renderer (and its mono LUT) per band; hoist it if a profile
/// shows the rebuild matters for a many-band rotation.
fn render_source_rect(
    reader: &FrameReader,
    info: &ImageInfo,
    params: &RenderParams,
    rect: PixelRect,
) -> Result<RawImage, Error> {
    let layout = *reader.layout();
    let mut scratch = Vec::new();
    let data = reader.read_rect(rect, &mut scratch)?;
    let sub_layout = FrameLayout::new(
        rect.width,
        rect.height,
        layout.format,
        layout.depth,
        layout.samples,
        layout.planar,
    )?;
    let sub_reader =
        FrameReader::new(shared_from_slice(data.bytes), sub_layout).with_expanded_1bit();
    let mut sub_params = params.clone();
    sub_params.overlays = shifted_overlays(&params.overlays, rect);
    let mut image = RawImage::new(
        rect.width,
        rect.height,
        vec![0u8; rect.width as usize * rect.height as usize * 4],
    );
    {
        let mut sink = RawImageSink::new(&mut image);
        render_identity_into(
            &sub_reader,
            info,
            &sub_params,
            (rect.width, rect.height),
            (0, 0),
            None,
            &mut sink,
        )?;
    }
    Ok(image)
}

/// Moves overlay planes into a source rectangle's local coordinates.
fn shifted_overlays(overlays: &[RenderOverlay], rect: PixelRect) -> Vec<RenderOverlay> {
    let dx = i32::try_from(rect.x).unwrap_or(i32::MAX);
    let dy = i32::try_from(rect.y).unwrap_or(i32::MAX);
    overlays
        .iter()
        .map(|overlay| {
            let mut shifted = overlay.clone();
            shifted.origin = (
                overlay.origin.0.saturating_sub(dx),
                overlay.origin.1.saturating_sub(dy),
            );
            shifted
        })
        .collect()
}

/// Fills the pre-scale band by mapping every output pixel back to the source.
fn fill_pre_scale_band(
    plan: &Plan,
    source: Option<(&RawImage, PixelRect)>,
    band: &mut [u8],
    rows: (u32, u32),
    columns: (u32, u32),
) {
    let column_count = (columns.1 - columns.0) as usize;
    let row_bytes = column_count * 4;
    for (index, y) in (rows.0..rows.1).enumerate() {
        let target = &mut band[index * row_bytes..(index + 1) * row_bytes];
        for pixel in target.as_chunks_mut::<4>().0 {
            *pixel = BLACK;
        }
        let Some((image, rect)) = source else {
            continue;
        };
        for (slot, x) in target
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(columns.0..columns.1)
        {
            let Some((display_x, display_y)) = plan.display_coords(x, y) else {
                continue;
            };
            let (first, second, weight, _) = plan.par.weights(display_y);
            if !plan.par.active() {
                *slot = source_pixel(image, rect, display_x, first as u32);
                continue;
            }
            let top = source_pixel(image, rect, display_x, first as u32);
            let bottom = source_pixel(image, rect, display_x, second as u32);
            let first_weight = 1.0 - weight;
            let second_weight = weight;
            *slot = [
                (first_weight * f64::from(top[0]) + second_weight * f64::from(bottom[0])) as u8,
                (first_weight * f64::from(top[1]) + second_weight * f64::from(bottom[1])) as u8,
                (first_weight * f64::from(top[2]) + second_weight * f64::from(bottom[2])) as u8,
                0xFF,
            ];
        }
    }
}

/// One source pixel as BGRA with opaque alpha, or black outside the rectangle.
fn source_pixel(image: &RawImage, rect: PixelRect, x: u32, y: u32) -> [u8; 4] {
    let column = x.wrapping_sub(rect.x);
    let row = y.wrapping_sub(rect.y);
    if column >= rect.width || row >= rect.height {
        return BLACK;
    }
    let index = (row as usize * rect.width as usize + column as usize) * 4;
    match image.as_bytes().get(index..index + 4) {
        Some(pixel) => [pixel[0], pixel[1], pixel[2], 0xFF],
        None => BLACK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(width: u32, height: u32) -> ImageInfo {
        let mut ds = crate::model::dataset::Dataset::new();
        ds.insert_value(crate::model::tag::Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_value(crate::model::tag::Tag::ROWS, height as u16);
        ds.insert_value(crate::model::tag::Tag::COLUMNS, width as u16);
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
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![
                    0u8;
                    width as usize * height as usize
                ])),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ImageInfo::from_dataset(&ds, 0).unwrap()
    }

    fn plan(width: u32, height: u32, transform: SpatialTransform) -> Plan {
        Plan::new(&info(width, height), &transform)
    }

    #[test]
    fn an_inactive_stage_is_the_identity() {
        let stage = Stage::new(7, 7);
        assert!(!stage.active());
        assert_eq!(stage.weights(3), (3, 3, 0.0, 1.0));
        assert_eq!(stage.read_range(2, 5), (2, 5));
    }

    #[test]
    fn a_stage_uses_the_endpoint_preserving_grid() {
        let stage = Stage::new(2, 3);
        assert!(stage.active());
        assert_eq!(stage.weights(0).0, 0);
        assert_eq!(stage.weights(2).0, 1);
        // The middle output sample sits on the 0.5 grid.
        let (first, second, weight, other) = stage.weights(1);
        assert_eq!((first, second), (0, 1));
        assert!((weight - 0.5).abs() < f64::EPSILON);
        assert!((other - 0.5).abs() < f64::EPSILON);
        assert_eq!(stage.read_range(0, 2), (0, 1));
    }

    #[test]
    fn a_single_sample_axis_does_not_divide_by_zero() {
        let stage = Stage::new(1, 4);
        assert_eq!(stage.weights(3), (0, 0, 0.0, 1.0));
    }

    #[test]
    fn the_plan_swaps_the_axes_for_ninety_degrees() {
        let mut transform = SpatialTransform::new();
        transform.rotation = 90;
        let plan = plan(4, 3, transform);
        assert_eq!((plan.a_width, plan.a_height), (3, 4));
        // Output (x, y) reads source (y, a_width - 1 - x).
        assert_eq!(plan.display_coords(0, 0), Some((0, 2)));
        assert_eq!(plan.display_coords(2, 2), Some((2, 0)));
        // Three of the four output rows read source columns 0..=2; the two
        // output columns read source rows 2 and 1.
        assert_eq!(
            plan.source_rect((0, 3), (0, 2)),
            Some(PixelRect::new(0, 1, 3, 2))
        );
        assert_eq!(
            plan.source_rect((0, 4), (0, 3)),
            Some(PixelRect::new(0, 0, 4, 3))
        );
    }

    #[test]
    fn a_pan_that_exposes_the_whole_band_reads_nothing() {
        let mut transform = SpatialTransform::new();
        transform.pan.x = 10.0;
        let plan = plan(4, 3, transform);
        // Columns 0..4 shifted by 10 fall outside a 4-column frame.
        assert_eq!(plan.source_rect((0, 3), (0, 4)), None);
        assert_eq!(plan.mirrored_column(0), None);
        assert_eq!(plan.mirrored_column(10), Some(0));
        // The rows are unaffected by a horizontal pan.
        assert_eq!(
            plan.source_rect((0, 3), (10, 14)),
            Some(PixelRect::new(0, 0, 4, 3))
        );
    }

    #[test]
    fn flips_mirror_the_mapped_coordinates() {
        let mut transform = SpatialTransform::new();
        transform.flip_x = true;
        transform.flip_y = true;
        let plan = plan(4, 3, transform);
        assert_eq!(plan.mirrored_column(0), Some(3));
        assert_eq!(plan.mirrored_row(0), Some(2));
        assert_eq!(
            (
                plan.display_coords(0, 2).map(|coords| coords.0),
                plan.display_coords(3, 2).map(|coords| coords.1),
            ),
            (Some(3), Some(0))
        );
    }

    #[test]
    fn a_source_rectangle_is_expanded_for_subsampled_ybr() {
        let layout = FrameLayout::new(
            8,
            4,
            FrameFormat::Ybr422,
            crate::render::BitDepth::new(8, 8, 7, false),
            3,
            false,
        )
        .unwrap();
        let rect = aligned_source_rect(PixelRect::new(3, 1, 3, 2), &layout);
        assert_eq!(rect, PixelRect::new(2, 1, 4, 2));
        let mono = FrameLayout::new(
            8,
            4,
            FrameFormat::Mono,
            crate::render::BitDepth::new(8, 8, 7, false),
            1,
            false,
        )
        .unwrap();
        assert_eq!(
            aligned_source_rect(PixelRect::new(3, 1, 3, 2), &mono),
            PixelRect::new(3, 1, 3, 2)
        );
    }

    #[test]
    fn the_source_pixel_is_bgra_and_opaque() {
        let image = RawImage::new(2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        let rect = PixelRect::new(0, 0, 2, 1);
        assert_eq!(source_pixel(&image, rect, 0, 0), [1, 2, 3, 0xFF]);
        assert_eq!(source_pixel(&image, rect, 1, 0), [5, 6, 7, 0xFF]);
        assert_eq!(source_pixel(&image, rect, 5, 5), BLACK);
    }

    #[test]
    fn overlays_are_shifted_into_the_rectangle() {
        let overlays = vec![RenderOverlay::new(
            (5, 7),
            1,
            1,
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![1u8])),
        )];
        let shifted = shifted_overlays(&overlays, PixelRect::new(4, 2, 2, 2));
        assert_eq!(shifted[0].origin, (1, 5));
    }
}
