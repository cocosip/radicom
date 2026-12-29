//! Film layout rendering (PRINT-02).
//!
//! `FilmBox::render_to_image`: fill a background with the EmptyImageDensity,
//! draw the Trim border, render each ImageBox's first image through the render
//! pipeline and scale it into its layout cell;
//! Polarity REVERSE inverts the cell. The film box's Presentation LUT is applied
//! next: a `(2050,0010)` sequence maps output bytes through its table, otherwise
//! `IDENTITY` is a no-op (`LIN OD` is validated by the model but not applied
//! here; `INVERSE` is softcopy-only and rejected by the model, PS3.3 C.11.4).
//! Built on the REND-07 `RawImage` backend, so it is the cross-platform
//! replacement for fo-dicom's GDI+ print extensions.

use super::layout::LayoutCell;
use super::models::{FilmBox, FilmSession, ImageBox};
use super::presentation_lut::PresentationLut;
use crate::error::{DataError, Error};
use crate::pixel::Color32;
use crate::render::{bilinear_bgra32, nearest_bgra32, render_frame, RawImage};

/// How dense to rasterise the film: pixels per millimetre on the printed page.
#[derive(Debug, Clone, Copy)]
pub struct RenderScale {
    /// Raster density in pixels per millimetre.
    pub pixels_per_mm: f64,
}

impl Default for RenderScale {
    fn default() -> Self {
        // a print-friendly ~150 dpi (≈5.9 px/mm)
        RenderScale {
            pixels_per_mm: 150.0 / 25.4,
        }
    }
}

/// A printed density. `EmptyImageDensity` (2010,0110) uses all three forms;
/// `BorderDensity` (2010,0100) is defined as `BLACK`/`WHITE`, and a numeric
/// value is accepted there as hundredths of optical density as well.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PrintDensity {
    /// Prints fully black.
    Black,
    /// Prints fully white.
    White,
    /// An optical-density value in `[0, 2]`; 0 = white, ≥2 = black.
    Optical(f64),
}

impl PrintDensity {
    /// The grey level this density prints as.
    pub fn background(self) -> Color32 {
        let level = match self {
            PrintDensity::Black => 0u8,
            PrintDensity::White => 255,
            PrintDensity::Optical(od) => od_to_grey(od),
        };
        Color32::new(level, level, level)
    }

    /// Parses an optical-density attribute value (`BLACK`, `WHITE` or a
    /// hundredths-of-OD number). `None` for anything else, so an unknown value
    /// falls back to "not printed" instead of guessing.
    pub fn parse(value: &str) -> Option<PrintDensity> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("BLACK") {
            return Some(PrintDensity::Black);
        }
        if value.eq_ignore_ascii_case("WHITE") {
            return Some(PrintDensity::White);
        }
        value
            .parse::<f64>()
            .ok()
            .map(|hundredths| PrintDensity::Optical(hundredths / 100.0))
    }
}

impl FilmBox {
    /// Renders the film to an 8-bit [`RawImage`] (PRINT-02).
    ///
    /// `FilmOrientation` LANDSCAPE swaps the canvas and the cell grid, the film
    /// box's `[MinDensity, MaxDensity]` window maps the rendered greys, `Trim`
    /// draws a box around every image on the film, and `SmoothingType` selects
    /// the per-cell filter only when the effective `MagnificationType` is
    /// `CUBIC` (Table C.13-3/C.13-5). `MagnificationType` selects nearest
    /// (`REPLICATE`, `NONE`) or bilinear scaling, film box first and image box
    /// override; it defaults to `BILINEAR`.
    /// `BorderDensity` paints the film areas surrounding and between images and
    /// `EmptyImageDensity` paints an image box area that contains no image; both
    /// come from the dataset first (Table C.13-3) and fall back to `empty_density`
    /// when the attribute is absent or unknown.
    pub fn render_to_image(
        &self,
        margins: f64,
        scale: RenderScale,
        empty_density: PrintDensity,
    ) -> Result<RawImage, Error> {
        let presentation_lut = self.presentation_lut()?;
        self.render_with_presentation_lut(&presentation_lut, margins, scale, empty_density)
    }

    /// Renders the film, resolving a `(2050,0500)` referenced Presentation LUT
    /// SOP instance through `session`; the embedded `(2050,0010)` path still
    /// applies when the film box carries no reference.
    pub fn render_to_image_with_session(
        &self,
        session: &FilmSession,
        margins: f64,
        scale: RenderScale,
        empty_density: PrintDensity,
    ) -> Result<RawImage, Error> {
        let presentation_lut = self.resolve_presentation_lut(session)?;
        self.render_with_presentation_lut(&presentation_lut, margins, scale, empty_density)
    }

    fn render_with_presentation_lut(
        &self,
        presentation_lut: &PresentationLut,
        margins: f64,
        scale: RenderScale,
        empty_density: PrintDensity,
    ) -> Result<RawImage, Error> {
        let film = self.effective_film_size().ok_or_else(|| {
            Error::Data(DataError::Other {
                message: "no FilmSizeID to render".into(),
            })
        })?;

        let canvas_w = ((film.width_mm * scale.pixels_per_mm).round() as u32).max(1);
        let canvas_h = ((film.height_mm * scale.pixels_per_mm).round() as u32).max(1);
        // Table C.13-3: BorderDensity and EmptyImageDensity are both film box
        // attributes, so the dataset wins and the argument is the fallback.
        let border = self
            .border_density()
            .as_deref()
            .and_then(PrintDensity::parse)
            .unwrap_or(empty_density);
        let empty = self
            .empty_image_density()
            .as_deref()
            .and_then(PrintDensity::parse)
            .unwrap_or(empty_density);
        let mut canvas = Canvas::filled(canvas_w, canvas_h, border.background());
        // PS3.3 Table C.13-3: `Trim` prints "a trim box... surrounding each
        // image on the film", so the border goes around every image box, not
        // around the film's outer edge. ≈2 mm (fo-dicom ImageBox BORDER =
        // 100*2/25.4 in 1/100 inch), scaled to the rasterisation so it is a real
        // band and not a 1-px hairline.
        let trim_thickness = ((2.0 * scale.pixels_per_mm).round() as i64).max(1);

        // docs: a missing or unparseable layout must fail the render. An empty
        // cell list would silently produce a blank film that is indistinguishable
        // from a legitimately empty one.
        if self.image_display_format().is_none() {
            return Err(Error::Data(DataError::Other {
                message: "no usable ImageDisplayFormat (2010,0010) to render".into(),
            }));
        }
        // Parse/validate once: a malformed shape or truncated LUT fails the render.
        let cells = self.layout(margins);
        // A CUSTOM format parses but has no closed-form grid, so its cell list is
        // empty. Returning the blank film would be indistinguishable from a
        // legitimately empty one (docs), so it fails like a missing format.
        if cells.is_empty() {
            return Err(Error::Data(DataError::Other {
                message: "ImageDisplayFormat (2010,0010) has no renderable cells".into(),
            }));
        }
        let boxes = self.image_boxes();
        // Index the boxes once instead of scanning the whole list per cell: the
        // film has up to `cells × boxes` lookups and neither side is bounded by
        // a small constant. The first box wins for a duplicated position, as
        // `iter().find` did.
        let mut by_position: std::collections::HashMap<u16, &ImageBox> =
            std::collections::HashMap::new();
        for image_box in &boxes {
            if let Some(position) = image_box.position() {
                by_position.entry(position).or_insert(image_box);
            }
        }
        let byte_lut = presentation_lut
            .table()
            .map(|table| std::array::from_fn(|gray| table.map_byte(gray as i32)));
        for (index, cell) in cells.iter().enumerate() {
            // PS3.3 C.11.1: ImageBoxPosition selects the cell (1-based). Fall back
            // to list order when a box omits the attribute.
            let position = (index + 1) as u16;
            let image_box = match by_position.get(&position) {
                Some(b) => *b,
                None => match boxes.get(index).filter(|b| b.position().is_none()) {
                    Some(b) => b,
                    None => {
                        canvas.fill_cell(cell, empty.background(), scale.pixels_per_mm);
                        continue;
                    }
                },
            };
            let Some(source) = image_box.images().first() else {
                // Table C.13-3: EmptyImageDensity paints "the area of an image
                // box that contains no image", so only an image-less cell takes
                // it. An occupied cell keeps the film (border) density in the
                // margins around its aspect-fitted image.
                canvas.fill_cell(cell, empty.background(), scale.pixels_per_mm);
                continue;
            };
            // docs: a cell that cannot be rendered fails the film. Skipping it
            // left a blank cell indistinguishable from an empty image box.
            let mut patch = render_frame(source, 0)?;
            // The Presentation LUT, the image box polarity and the film density
            // window are all pointwise maps of an 8-bit grey, so compose them
            // into one table and touch each pixel once instead of running a
            // full-image pass per stage. Smoothing stays its own pass: it is not
            // pointwise.
            //
            // Table C.13-3: Min/MaxDensity are *film box* attributes; they map the
            // rendered greys of every image. (The old image-box override used
            // attributes that Table C.13-5 does not define.)
            let table = pointwise_table(
                byte_lut.as_ref(),
                image_box.polarity(),
                self.min_density(),
                self.max_density(),
            );
            // With a Presentation LUT the old pass read the grey channel and wrote
            // it to all three; the stages without one were per channel.
            apply_pointwise(&mut patch, &table, byte_lut.is_some());
            // Table C.13-5: an image box MagnificationType overrides the film box
            // one, which defaults to BILINEAR (fo-dicom FilmBox.MagnificationType).
            let magnification = image_box
                .magnification_type()
                .unwrap_or_else(|| self.magnification_type());
            // Table C.13-3/C.13-5: Smoothing Type is valid only when
            // Magnification Type is CUBIC. A box value overrides the film value
            // only after the effective magnification has been resolved.
            if magnification.eq_ignore_ascii_case("CUBIC") {
                let smoothing = image_box.smoothing_type().or_else(|| self.smoothing_type());
                apply_smoothing(&mut patch, smoothing.as_deref());
            }
            canvas.blit_scaled(
                cell,
                &patch,
                scale.pixels_per_mm,
                Some(magnification.as_str()),
                image_box.requested_image_size(),
            );
            if self.trim() {
                canvas.draw_cell_border(
                    cell,
                    Color32::new(0, 0, 0),
                    trim_thickness,
                    scale.pixels_per_mm,
                );
            }
        }

        Ok(canvas.into_raw_image())
    }
}

/// Composes the print cell's pointwise stages, in their original order — the
/// Presentation LUT, the image box polarity, then the film box's density
/// window — into one 8-bit table.
///
/// Every stage maps a byte to a byte, so a 256-entry table is exact for all
/// inputs while touching the rendered cell once instead of three times.
fn pointwise_table(
    lut: Option<&[u8; 256]>,
    polarity: bool,
    min_density: Option<u16>,
    max_density: Option<u16>,
) -> [u8; 256] {
    std::array::from_fn(|grey| {
        let grey = grey as u8;
        // PS3.3 C.11.3: the LUT and the shape are alternatives, the table wins.
        let mut value = match lut {
            Some(table) => table[grey as usize],
            None => grey,
        };
        if polarity {
            value = 255 - value;
        }
        density_level(value, min_density, max_density)
    })
}

/// Applies a composed pointwise table in place (alpha preserved).
///
/// A Presentation LUT was applied by reading the grey channel and writing it to
/// all three channels, so `from_grey` preserves that rule; the polarity and
/// density stages map each channel on its own.
fn apply_pointwise(image: &mut RawImage, table: &[u8; 256], from_grey: bool) {
    for px in image.as_bytes_mut().as_chunks_mut::<4>().0 {
        if from_grey {
            let out = table[px[2] as usize];
            px[0] = out;
            px[1] = out;
            px[2] = out;
        } else {
            px[0] = table[px[0] as usize];
            px[1] = table[px[1] as usize];
            px[2] = table[px[2] as usize];
        }
    }
}

/// Applies the Smoothing Type filter (PS3.3 Table C.13-3/C.13-5).
///
/// The standard defines the values in the Conformance Statement and applies them
/// only for `MagnificationType` CUBIC, which this renderer does not implement, so
/// the recognised values are this library's: `SMOOTH` is a 3×3 box blur,
/// `MEDIUM` a 3×3 binomial (1-2-1 separable) blur, `SHARP` a 3×3 unsharp kernel
/// (centre 5, four-neighbour −1), and `NONE` or an unknown value prints the
/// rendered pixels unchanged.
fn apply_smoothing(image: &mut RawImage, smoothing: Option<&str>) {
    let Some(smoothing) = smoothing else {
        return;
    };
    let value = smoothing.trim().to_ascii_uppercase();
    match value.as_str() {
        "SMOOTH" => blur(image, [1, 1, 1]),
        "MEDIUM" => blur(image, [1, 2, 1]),
        "SHARP" => sharpen(image),
        "NONE" => {}
        other => {
            // like the rest of the print path, an unsupported value is a warning
            // rather than a failed film
            tracing::warn!(
                target: crate::logging::targets::PRINT,
                smoothing = other,
                "unknown SmoothingType; printed unfiltered"
            );
        }
    }
}

/// A separable 3-tap blur over the colour channels, edge-clamped and rounded.
fn blur(image: &mut RawImage, weights: [u32; 3]) {
    let width = image.width() as usize;
    let height = image.height() as usize;
    if width == 0 || height == 0 {
        return;
    }
    let sum: u32 = weights.iter().sum();
    let half = sum / 2;
    // one scratch buffer: horizontal pass image → scratch, vertical scratch → image
    let mut scratch = vec![0u8; image.as_bytes().len()];

    {
        let source = image.as_bytes();
        for y in 0..height {
            for x in 0..width {
                for channel in 0..3 {
                    let mut acc = 0u32;
                    for (tap, weight) in weights.iter().enumerate() {
                        let sx = (x + tap).saturating_sub(1).min(width - 1);
                        acc += source[(y * width + sx) * 4 + channel] as u32 * weight;
                    }
                    scratch[(y * width + x) * 4 + channel] = ((acc + half) / sum) as u8;
                }
                scratch[(y * width + x) * 4 + 3] = source[(y * width + x) * 4 + 3];
            }
        }
    }
    // vertical pass: scratch → image
    let target = image.as_bytes_mut();
    for y in 0..height {
        for x in 0..width {
            for channel in 0..3 {
                let mut acc = 0u32;
                for (tap, weight) in weights.iter().enumerate() {
                    let sy = (y + tap).saturating_sub(1).min(height - 1);
                    acc += scratch[(sy * width + x) * 4 + channel] as u32 * weight;
                }
                target[(y * width + x) * 4 + channel] = ((acc + half) / sum) as u8;
            }
        }
    }
}

/// A 3×3 unsharp kernel: centre 5, four-neighbour −1. A flat area is unchanged
/// (the weights sum to 1); an edge overshoots, which is what "sharp" means here.
fn sharpen(image: &mut RawImage) {
    let width = image.width() as usize;
    let height = image.height() as usize;
    if width == 0 || height == 0 {
        return;
    }
    let source = image.as_bytes().to_vec();
    let at = |x: usize, y: usize, channel: usize| -> i32 {
        source[(y.min(height - 1) * width + x.min(width - 1)) * 4 + channel] as i32
    };
    for y in 0..height {
        for x in 0..width {
            for channel in 0..3 {
                let centre = at(x, y, channel);
                let cross = at(x.saturating_sub(1), y, channel)
                    + at(x + 1, y, channel)
                    + at(x, y.saturating_sub(1), channel)
                    + at(x, y + 1, channel);
                let value = (5 * centre - cross).clamp(0, 255) as u8;
                image.as_bytes_mut()[(y * width + x) * 4 + channel] = value;
            }
        }
    }
}

/// Maps an optical density on the shared `0..=2` scale to a grey byte.
///
/// One rounding rule for the whole module: [`PrintDensity::background`] and
/// [`density_level`] must not disagree on the same OD value, so neither may
/// spell the conversion out itself.
fn od_to_grey(od: f64) -> u8 {
    let level = 255.0 * (1.0 - od.clamp(0.0, 2.0) / 2.0);
    level.round().clamp(0.0, 255.0) as u8
}

/// Maps one rendered grey into the film box's density window (PS3.3
/// C.13.3.2), using the same optical-density convention as
/// [`PrintDensity::background`]: a dark pixel (grey 0) prints at the **max**
/// density and a bright pixel (grey 255) at the **min** density, and density is
/// converted to grey on the shared `0..=2` OD scale (`255 * (1 - od / 2)`).
///
/// `MinDensity` / `MaxDensity` are hundredths of optical density; the defaults
/// `0..200` (0..2 OD) are therefore an identity mapping. A window such as
/// `[0, 250]` sets a 2.5-OD maximum, which darkens midtones while leaving white
/// at white and clipping the darkest pixels — the old map instead darkened white
/// (255) to mid-grey.
fn density_level(grey: u8, min: Option<u16>, max: Option<u16>) -> u8 {
    let min_od = min.unwrap_or(0) as f64 / 100.0;
    let max_od = max.unwrap_or(200) as f64 / 100.0;
    if max_od <= min_od {
        return grey;
    }
    // grey 0 (black) -> max density, grey 255 (white) -> min density
    let grey = grey as f64 / 255.0;
    od_to_grey(max_od - grey * (max_od - min_od))
}

/// A BGRA32 canvas under construction.
struct Canvas {
    width: u32,
    height: u32,
    bytes: Vec<u8>,
}

impl Canvas {
    fn filled(width: u32, height: u32, color: Color32) -> Self {
        let count = (width * height) as usize;
        let mut bytes = vec![0u8; count * 4];
        let pixel = [color.b, color.g, color.r, 0xFF];
        for chunk in bytes.as_chunks_mut::<4>().0 {
            *chunk = pixel;
        }
        Canvas {
            width,
            height,
            bytes,
        }
    }

    fn set(&mut self, x: i64, y: i64, color: Color32) {
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            return;
        }
        let i = ((y as u32 * self.width + x as u32) * 4) as usize;
        self.bytes[i] = color.b;
        self.bytes[i + 1] = color.g;
        self.bytes[i + 2] = color.r;
        self.bytes[i + 3] = 0xFF;
    }

    /// Fills `cell` with `color` (the empty-image density of the cell area).
    fn fill_cell(&mut self, cell: &LayoutCell, color: Color32, px_per_mm: f64) {
        let x0 = (cell.x * px_per_mm).round() as i64;
        let y0 = (cell.y * px_per_mm).round() as i64;
        let x1 = x0 + (cell.width * px_per_mm).round() as i64;
        let y1 = y0 + (cell.height * px_per_mm).round() as i64;
        for y in y0.max(0)..y1.min(self.height as i64) {
            for x in x0.max(0)..x1.min(self.width as i64) {
                self.set(x, y, color);
            }
        }
    }

    /// Draws a `thickness`-pixel border on the inside edge of `cell` (the Trim
    /// box, PS3.3 Table C.13-3: "surrounding each image on the film").
    fn draw_cell_border(
        &mut self,
        cell: &LayoutCell,
        color: Color32,
        thickness: i64,
        px_per_mm: f64,
    ) {
        let x0 = (cell.x * px_per_mm).round() as i64;
        let y0 = (cell.y * px_per_mm).round() as i64;
        let x1 = x0 + (cell.width * px_per_mm).round() as i64 - 1;
        let y1 = y0 + (cell.height * px_per_mm).round() as i64 - 1;
        if x1 < x0 || y1 < y0 {
            return;
        }
        self.draw_rect_border(x0, y0, x1, y1, color, thickness);
    }

    /// Draws a `thickness`-pixel frame on the rectangle's inside edge; pixels
    /// outside the canvas are ignored, so a cell on the film edge is clipped.
    fn draw_rect_border(
        &mut self,
        x0: i64,
        y0: i64,
        x1: i64,
        y1: i64,
        color: Color32,
        thickness: i64,
    ) {
        for t in 0..thickness {
            let (ax, ay, bx, by) = (x0 + t, y0 + t, x1 - t, y1 - t);
            if bx < ax || by < ay {
                break;
            }
            for x in ax..=bx {
                self.set(x, ay, color);
                self.set(x, by, color);
            }
            for y in ay..=by {
                self.set(ax, y, color);
                self.set(bx, y, color);
            }
        }
    }

    fn blit_scaled(
        &mut self,
        cell: &LayoutCell,
        patch: &RawImage,
        px_per_mm: f64,
        magnification: Option<&str>,
        requested_width_mm: Option<f64>,
    ) {
        let cell_x = (cell.x * px_per_mm).round() as i64;
        let cell_y = (cell.y * px_per_mm).round() as i64;
        let cell_w = (cell.width * px_per_mm).round() as i64;
        let cell_h = (cell.height * px_per_mm).round() as i64;
        if cell_w <= 0 || cell_h <= 0 || patch.width() == 0 || patch.height() == 0 {
            return;
        }
        // Fit preserving aspect ratio. RequestedImageSize is the desired image
        // width in millimetres; cap it when the requested aspect ratio exceeds
        // the image box so the patch remains inside its cell.
        let fit_scale =
            (cell_w as f64 / patch.width() as f64).min(cell_h as f64 / patch.height() as f64);
        let scale = requested_width_mm
            .filter(|width| width.is_finite() && *width > 0.0)
            .map(|width| (width * px_per_mm / patch.width() as f64).min(fit_scale))
            .unwrap_or(fit_scale);
        let dst_w = ((patch.width() as f64 * scale).round() as i64).max(1);
        let dst_h = ((patch.height() as f64 * scale).round() as i64).max(1);

        // Resample the BGRA patch directly into one full-image buffer, then copy
        // its rows into the canvas — no RGB round trip and no per-pixel set.
        //
        // PS3.3 Table C.13-3 defines REPLICATE, BILINEAR, CUBIC and NONE as the
        // interpolation terms. I treat REPLICATE and NONE as "no interpolation"
        // (pixels duplicated) and BILINEAR/CUBIC as bilinear: CUBIC would need a
        // cubic kernel, and NONE must not silently interpolate like BILINEAR.
        let nearest = magnification.is_some_and(|value| {
            value.eq_ignore_ascii_case("REPLICATE") || value.eq_ignore_ascii_case("NONE")
        });
        let rescaled = if nearest {
            nearest_bgra32(
                patch.as_bytes(),
                patch.width() as usize,
                patch.height() as usize,
                dst_w as usize,
                dst_h as usize,
            )
        } else {
            bilinear_bgra32(
                patch.as_bytes(),
                patch.width() as usize,
                patch.height() as usize,
                dst_w as usize,
                dst_h as usize,
            )
        };

        let off_x = cell_x + (cell_w - dst_w) / 2;
        let off_y = cell_y + (cell_h - dst_h) / 2;
        self.blit_bgra(off_x, off_y, dst_w, dst_h, &rescaled);
    }

    /// Copies a `dst_w`×`dst_h` BGRA patch at (`off_x`,`off_y`), clipping to the
    /// canvas exactly like the per-pixel [`Canvas::set`] loop did.
    fn blit_bgra(&mut self, off_x: i64, off_y: i64, dst_w: i64, dst_h: i64, src: &[u8]) {
        let x0 = (-off_x).max(0).min(dst_w);
        let x1 = (self.width as i64 - off_x).min(dst_w);
        let y0 = (-off_y).max(0).min(dst_h);
        let y1 = (self.height as i64 - off_y).min(dst_h);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let run = ((x1 - x0) * 4) as usize;
        for dy in y0..y1 {
            let src_start = ((dy * dst_w + x0) * 4) as usize;
            let dst_start = (((off_y + dy) * self.width as i64 + (off_x + x0)) * 4) as usize;
            self.bytes[dst_start..dst_start + run]
                .copy_from_slice(&src[src_start..src_start + run]);
        }
    }

    fn into_raw_image(self) -> RawImage {
        RawImage::new(self.width, self.height, self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::dataset::Dataset;
    use crate::model::tag::Tag;
    use crate::model::vr::Vr;
    use crate::print::presentation_lut::PresentationLutShape;

    fn grayscale_image(values: &[u8]) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, 4u16);
        ds.insert_value(Tag::COLUMNS, 4u16);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(values.to_vec())),
            ),
        ));
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds
    }

    /// Builds a FilmBox dataset directly with one image box holding `fill`.
    ///
    /// The tags are the PS3.6 numbers rather than `print::models::tags`, so a
    /// wrong constant in the model cannot make this test agree with itself.
    fn film_with_one_box(polarity: &str, fill: u8) -> FilmBox {
        film_with_patch(polarity, &[fill; 16])
    }

    /// A film box whose single image box holds a 4x4 patch with `values`.
    fn film_with_patch(polarity: &str, values: &[u8]) -> FilmBox {
        let image_display_format = Tag::new(0x2010, 0x0010);
        let film_size_id = Tag::new(0x2010, 0x0050);
        let referenced_image_box_sequence = Tag::new(0x2010, 0x0510);
        let image_box_position = Tag::new(0x2020, 0x0010);
        let polarity_tag = Tag::new(0x2020, 0x0020);

        let mut boxed = Dataset::new();
        boxed.insert_value(image_box_position, 1u16);
        if !polarity.is_empty() {
            boxed.insert_str(polarity_tag, Vr::Cs, polarity);
        }
        boxed
            .insert_sequence(Tag::BASIC_GRAYSCALE_IMAGE_SEQUENCE)
            .push(grayscale_image(values));

        let mut film = Dataset::new();
        film.insert_str(image_display_format, Vr::Cs, "STANDARD\\1,1");
        film.insert_str(film_size_id, Vr::Cs, "A4");
        film.insert_sequence(referenced_image_box_sequence)
            .push(boxed);
        FilmBox::from_dataset(film)
    }

    /// The grey channel of pixel (x, y) in a rendered BGRA image.
    fn grey_at(image: &RawImage, x: u32, y: u32) -> u8 {
        image.as_bytes()[((y * image.width() + x) * 4) as usize]
    }

    #[test]
    fn rendering_produces_a_canvas_of_the_film_size() {
        let film = film_with_one_box("", 128);
        let image = film
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 1.0 },
                PrintDensity::Black,
            )
            .unwrap();
        assert_eq!(image.width(), 210); // A4 width mm at 1 px/mm
        assert_eq!(image.height(), 297);
        // the 4x4 grey-128 patch is scaled into the central cell: the canvas
        // centre must carry the source grey, not the black background.
        assert_eq!(
            grey_at(&image, 105, 148),
            128,
            "the cell content is actually blitted"
        );
    }

    #[test]
    fn created_image_boxes_render_through_the_film_box() {
        // M9: a film box built through the Image Box SOP-instance API renders
        // through the same path as one parsed from a dataset.
        let mut film = FilmBox::new();
        film.set_image_display_format("STANDARD\\1,1").unwrap();
        film.set_film_size("A4").unwrap();
        film.create_image_box(1, false)
            .push_image(grayscale_image(&[128; 16]));
        let image = film
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 1.0 },
                PrintDensity::Black,
            )
            .unwrap();
        assert_eq!(grey_at(&image, 105, 148), 128);
    }

    /// A Presentation LUT SOP instance dataset with a 16-bit table.
    fn presentation_lut_instance(uid: &str, entries: &[u16]) -> Dataset {
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, crate::uids::PRESENTATION_LUT);
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, uid);
        let mut item = Dataset::new();
        let mut descriptor = Vec::new();
        for value in [entries.len() as u16, 0, 16] {
            descriptor.extend_from_slice(&value.to_ne_bytes());
        }
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DESCRIPTOR,
                Vr::Us,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(descriptor)),
            ),
        ));
        let mut data = Vec::new();
        for value in entries {
            data.extend_from_slice(&value.to_ne_bytes());
        }
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DATA,
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(data)),
            ),
        ));
        dataset
            .insert_sequence(Tag::PRESENTATION_LUT_SEQUENCE)
            .push(item);
        dataset
    }

    #[test]
    fn a_referenced_presentation_lut_is_applied_from_the_session() {
        // M10: (2050,0500) resolves a standalone Presentation LUT SOP instance
        // registered with the film session; the embedded path is unchanged.
        let mut film = film_with_one_box("", 128);
        film.set_referenced_presentation_lut("1.2.3.4.99");
        let mut session = FilmSession::new();
        session.add_presentation_lut(
            crate::print::presentation_lut::PresentationLut::from_dataset(
                &presentation_lut_instance("1.2.3.4.99", &[0]),
            )
            .unwrap(),
        );
        let plain = film
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 1.0 },
                PrintDensity::Black,
            )
            .unwrap();
        assert_eq!(
            grey_at(&plain, 105, 148),
            128,
            "the embedded path stays a no-op"
        );
        let with_lut = film
            .render_to_image_with_session(
                &session,
                10.0,
                RenderScale { pixels_per_mm: 1.0 },
                PrintDensity::Black,
            )
            .unwrap();
        assert_eq!(
            grey_at(&with_lut, 105, 148),
            0,
            "the referenced LUT maps every output byte to 0"
        );
    }

    /// A film box with one image box carrying explicit density bounds.
    fn film_with_densities(min: u16, max: u16) -> FilmBox {
        let mut film = film_with_one_box("", 128);
        film.set_min_density(min);
        film.set_max_density(max);
        film
    }

    #[test]
    fn landscape_rotates_the_canvas_and_the_cell_grid() {
        let film = film_with_one_box("", 128);
        let portrait = film
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 1.0 },
                PrintDensity::Black,
            )
            .unwrap();
        assert_eq!((portrait.width(), portrait.height()), (210, 297));

        let mut dataset = film.into_dataset();
        dataset.insert_str(Tag::new(0x2010, 0x0040), Vr::Cs, "LANDSCAPE");
        let landscape = FilmBox::from_dataset(dataset)
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 1.0 },
                PrintDensity::Black,
            )
            .unwrap();
        assert_eq!(
            (landscape.width(), landscape.height()),
            (297, 210),
            "LANDSCAPE swaps the film dimensions"
        );
        // the single cell now covers the rotated grid, so its centre still
        // carries the source grey (not the background)
        assert_eq!(grey_at(&landscape, 148, 105), 128);
    }

    #[test]
    fn min_and_max_density_keep_the_od_polarity() {
        // identity when absent: the default window 0..200 (0..2 OD) is identity
        let scale = RenderScale { pixels_per_mm: 1.0 };
        let plain = film_with_one_box("", 128)
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(grey_at(&plain, 105, 148), 128);

        // MaxDensity = 250 (2.5 OD): white keeps its brightness, black stays at
        // the maximum density. The old map darkened white to mid-grey (127).
        let mut white_film = film_with_one_box("", 255);
        white_film.set_min_density(0);
        white_film.set_max_density(250);
        let white = white_film
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(grey_at(&white, 105, 148), 255, "white stays white");

        let mut black_film = film_with_one_box("", 0);
        black_film.set_min_density(0);
        black_film.set_max_density(250);
        let black = black_film
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(grey_at(&black, 105, 148), 0, "black stays black");

        // a midtone is darkened by the 2.5-OD cap (density 1.245 -> ~96)
        let mid = film_with_densities(0, 250)
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(grey_at(&mid, 105, 148), 96);
    }

    /// The cell pipeline before the fusion: the same pointwise stages applied as
    /// separate passes, in their original order, on one `[B, G, R]` pixel.
    fn sequential_pointwise(
        pixel: [u8; 3],
        lut: Option<&[u8; 256]>,
        polarity: bool,
        min: Option<u16>,
        max: Option<u16>,
    ) -> [u8; 3] {
        let mut px = pixel;
        // Presentation LUT (a present table wins); IDENTITY is a no-op.
        if let Some(table) = lut {
            let out = table[px[2] as usize];
            px = [out, out, out];
        }
        if polarity {
            px = px.map(|channel| 255 - channel);
        }
        let min_od = min.unwrap_or(0) as f64 / 100.0;
        let max_od = max.unwrap_or(200) as f64 / 100.0;
        if max_od <= min_od {
            return px;
        }
        for channel in &mut px {
            let grey = *channel as f64 / 255.0;
            let density = max_od - grey * (max_od - min_od);
            let level = 255.0 * (1.0 - density.clamp(0.0, 2.0) / 2.0);
            *channel = level.round().clamp(0.0, 255.0) as u8;
        }
        px
    }

    #[test]
    fn the_fused_pointwise_table_matches_the_sequential_stages() {
        let luts: [Option<[u8; 256]>; 3] = [
            None,
            Some(std::array::from_fn(|grey| 255 - grey as u8)),
            Some(std::array::from_fn(|grey| (grey * grey / 255) as u8)),
        ];
        let densities: [(Option<u16>, Option<u16>); 4] = [
            (None, None),           // 0..200 = identity
            (Some(0), Some(250)),   // clip the top of the OD scale
            (Some(50), Some(150)),  // a narrow window
            (Some(200), Some(100)), // max <= min: no mapping
        ];
        for lut in &luts {
            for polarity in [false, true] {
                for &(min, max) in &densities {
                    let table = pointwise_table(lut.as_ref(), polarity, min, max);
                    for grey in 0..=255u8 {
                        let mut image = grey_image(1, &[grey]);
                        apply_pointwise(&mut image, &table, lut.is_some());
                        let expected =
                            sequential_pointwise([grey; 3], lut.as_ref(), polarity, min, max);
                        assert_eq!(
                            &image.as_bytes()[..3],
                            expected,
                            "grey {grey}, lut {}, polarity {polarity}, min {min:?}, max {max:?}",
                            lut.is_some()
                        );
                    }
                    // Non-grey pixels: the LUT drives all three channels from
                    // the grey one, while the other stages stay per channel.
                    for pixel in [[10u8, 200, 30], [0, 255, 128], [255, 0, 64]] {
                        let mut image =
                            RawImage::new(1, 1, vec![pixel[0], pixel[1], pixel[2], 0xFF]);
                        apply_pointwise(&mut image, &table, lut.is_some());
                        let expected =
                            sequential_pointwise(pixel, lut.as_ref(), polarity, min, max);
                        assert_eq!(
                            &image.as_bytes()[..3],
                            expected,
                            "pixel {pixel:?}, lut {}",
                            lut.is_some()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn film_level_magnification_selects_the_resampler() {
        // a 4x4 patch with one lit corner upscales differently under nearest
        // (REPLICATE) and bilinear, so the resampler choice is observable.
        let values = [0u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255];
        let render = |film: FilmBox| {
            film.render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 1.0 },
                PrintDensity::Black,
            )
            .unwrap()
        };
        let mut film_replicate = film_with_patch("", &values);
        film_replicate.set_magnification_type("REPLICATE");
        let film_replicate = render(film_replicate);
        let box_replicate = render(with_box_attribute(
            film_with_patch("", &values),
            Tag::new(0x2010, 0x0060),
            Vr::Cs,
            "REPLICATE",
        ));
        let default = render(film_with_patch("", &values));
        assert_eq!(
            film_replicate.as_bytes(),
            box_replicate.as_bytes(),
            "a film-level REPLICATE is applied like an image-box override"
        );
        assert_ne!(
            film_replicate.as_bytes(),
            default.as_bytes(),
            "a film-level REPLICATE must not silently fall back to BILINEAR"
        );
    }

    #[test]
    fn none_magnification_does_not_interpolate() {
        // PS3.3 Table C.13-3 lists NONE as its own term. It must not behave like
        // BILINEAR (the old code treated every non-REPLICATE value as bilinear).
        let values = [
            0u8, 255, 0, 255, 255, 0, 255, 0, 0, 255, 0, 255, 255, 0, 255, 0,
        ];
        let render = |film: FilmBox| {
            film.render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 1.0 },
                PrintDensity::Black,
            )
            .unwrap()
        };
        let mut none_film = film_with_patch("", &values);
        none_film.set_magnification_type("NONE");
        let none = render(none_film);
        let mut bilinear_film = film_with_patch("", &values);
        bilinear_film.set_magnification_type("BILINEAR");
        let bilinear = render(bilinear_film);
        let mut replicate_film = film_with_patch("", &values);
        replicate_film.set_magnification_type("REPLICATE");
        let replicate = render(replicate_film);
        assert_ne!(
            none.as_bytes(),
            bilinear.as_bytes(),
            "NONE must not interpolate like BILINEAR"
        );
        assert_eq!(
            none.as_bytes(),
            replicate.as_bytes(),
            "NONE duplicates pixels like REPLICATE"
        );
    }

    /// Sets a CS attribute on the film's first referenced image box item.
    fn with_box_attribute(film: FilmBox, tag: Tag, vr: Vr, value: &str) -> FilmBox {
        let mut dataset = film.into_dataset();
        {
            let sequence = dataset
                .sequence_mut(Tag::new(0x2010, 0x0510))
                .expect("film has an image box sequence");
            sequence.items_mut()[0].insert_str(tag, vr, value);
        }
        FilmBox::from_dataset(dataset)
    }

    #[test]
    fn the_background_uses_the_empty_density() {
        let film = film_with_one_box("", 128);
        let white = film
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 1.0 },
                PrintDensity::White,
            )
            .unwrap();
        // every corner is the white background
        for (x, y) in [(0, 0), (209, 0), (0, 296), (209, 296)] {
            assert_eq!(
                grey_at(&white, x, y),
                255,
                "corner ({x},{y}) is white background"
            );
        }
        // and the drawn cell differs from the background, so the test cannot
        // pass with background-only output.
        assert_eq!(
            grey_at(&white, 105, 148),
            128,
            "the cell is drawn over the background"
        );
    }

    #[test]
    fn smoothing_applies_the_documented_filter() {
        // A 3x3 image with a single lit centre: every 3x3 window covers the
        // whole image, so the blurred result is uniform and exact.
        let lit = [0, 0, 0, 0, 255, 0, 0, 0, 0];

        let mut none = grey_image(3, &lit);
        apply_smoothing(&mut none, None);
        assert_eq!(grey_at(&none, 1, 1), 255, "no smoothing keeps the pixel");

        let mut smooth = grey_image(3, &lit);
        apply_smoothing(&mut smooth, Some("SMOOTH"));
        for y in 0..3 {
            for x in 0..3 {
                // 3x3 box: 255 / 9 = 28 (two rounded passes: 85, then 28)
                assert_eq!(grey_at(&smooth, x, y), 28, "SMOOTH at ({x},{y})");
            }
        }

        let mut medium = grey_image(3, &lit);
        apply_smoothing(&mut medium, Some("medium"));
        // binomial 1-2-1 on a single lit centre: 16 32 16 / 32 64 32 / 16 32 16
        let expected = [16u8, 32, 16, 32, 64, 32, 16, 32, 16];
        for (index, expected) in expected.iter().enumerate() {
            let (x, y) = ((index % 3) as u32, (index / 3) as u32);
            assert_eq!(grey_at(&medium, x, y), *expected, "MEDIUM at ({x},{y})");
        }

        // SHARP is an unsharp kernel: beside a bright step the dark side
        // undershoots (and clamps) while the bright side clips
        let step = [100, 100, 200, 100, 100, 200, 100, 100, 200];
        let mut sharp = grey_image(3, &step);
        apply_smoothing(&mut sharp, Some("SHARP"));
        assert!(
            grey_at(&sharp, 1, 1) < 100,
            "the dark side of the step undershoots: {}",
            grey_at(&sharp, 1, 1)
        );
        assert_eq!(grey_at(&sharp, 2, 1), 255, "the bright side clips");

        // an unknown value prints unfiltered rather than failing the film
        let mut unknown = grey_image(3, &step);
        apply_smoothing(&mut unknown, Some("HEAVY"));
        assert_eq!(unknown.as_bytes(), grey_image(3, &step).as_bytes());
    }

    /// A grey BGRA image built from `greys` (row-major).
    fn grey_image(width: u32, greys: &[u8]) -> RawImage {
        let mut bytes = Vec::with_capacity(greys.len() * 4);
        for &grey in greys {
            bytes.extend_from_slice(&[grey, grey, grey, 0xFF]);
        }
        RawImage::new(width, greys.len() as u32 / width, bytes)
    }

    /// A film box carrying a BorderDensity (Table C.13-3).
    fn film_with_border(density: &str) -> FilmBox {
        let mut film = film_with_one_box("", 128);
        film.set_border_density(density);
        film
    }

    /// A film box whose single image box carries no image.
    fn film_with_empty_box() -> FilmBox {
        let mut film = FilmBox::from_dataset(Dataset::new());
        film.set_image_display_format("STANDARD\\1,1").unwrap();
        film.set_film_size("A4").unwrap();
        film.initialize_image_boxes(1);
        film
    }

    #[test]
    fn a_density_string_parses_into_the_printed_grey() {
        assert_eq!(PrintDensity::parse("black"), Some(PrintDensity::Black));
        assert_eq!(PrintDensity::parse(" White "), Some(PrintDensity::White));
        // Table C.13-3: a number is hundredths of optical density
        assert_eq!(PrintDensity::parse("150"), Some(PrintDensity::Optical(1.5)));
        assert_eq!(PrintDensity::parse("0"), Some(PrintDensity::Optical(0.0)));
        assert_eq!(PrintDensity::parse("GRAY"), None);
        assert_eq!(PrintDensity::parse(""), None);
        // 0 OD prints white, ≥2 OD prints black
        assert_eq!(
            PrintDensity::Optical(0.0).background(),
            Color32::new(255, 255, 255)
        );
        assert_eq!(
            PrintDensity::Optical(2.5).background(),
            Color32::new(0, 0, 0)
        );
    }

    #[test]
    fn the_dataset_empty_image_density_beats_the_argument() {
        // (2010,0110) is a film box attribute, so it wins over the call argument
        let scale = RenderScale { pixels_per_mm: 1.0 };
        // no attribute: the argument paints the empty box
        let arg_only = film_with_empty_box()
            .render_to_image(10.0, scale, PrintDensity::White)
            .unwrap();
        assert_eq!(
            grey_at(&arg_only, 105, 148),
            255,
            "argument is the fallback"
        );

        let mut film = film_with_empty_box();
        film.set_empty_image_density("BLACK");
        let from_dataset = film
            .render_to_image(10.0, scale, PrintDensity::White)
            .unwrap();
        assert_eq!(
            grey_at(&from_dataset, 105, 148),
            0,
            "the dataset value overrides the argument"
        );
    }

    #[test]
    fn border_density_paints_the_film_area_between_images() {
        // Table C.13-3: BorderDensity is "the density of the film areas
        // surrounding and between images", so it paints the film, not the image.
        let scale = RenderScale { pixels_per_mm: 1.0 };
        let white = film_with_border("WHITE")
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(
            grey_at(&white, 2, 2),
            255,
            "the margin is the border density"
        );
        assert_eq!(grey_at(&white, 105, 148), 128, "the image is untouched");

        // without the attribute the film area keeps the empty-image density
        let none = film_with_one_box("", 128)
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(
            grey_at(&none, 2, 2),
            0,
            "no BorderDensity means the empty density"
        );

        // 150 hundredths = 1.5 OD → 255 * (1 - 1.5/2) = 63.75 → 64
        let grey = film_with_border("150")
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(grey_at(&grey, 2, 2), 64, "150 means 1.5 OD");

        // an unknown value falls back instead of guessing
        let unknown = film_with_border("GRAYISH")
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(
            grey_at(&unknown, 2, 2),
            0,
            "an unknown density prints nothing"
        );

        // Table C.13-3 separates the two densities: the film area takes the
        // border density, an image box without an image takes the empty one.
        let mut empty_cell = film_with_empty_box();
        empty_cell.set_border_density("WHITE");
        let empty = empty_cell
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(grey_at(&empty, 2, 2), 255, "the film area is the border");
        assert_eq!(
            grey_at(&empty, 105, 148),
            0,
            "an image box with no image is the empty density"
        );

        // The letterbox around an image is film area too: it keeps the border
        // density, not the empty-image one. The 4x4 image fills a square inside
        // the tall cell, so the rows below it are margin.
        let mut occupied = film_with_one_box("", 128);
        occupied.set_border_density("WHITE");
        occupied.set_empty_image_density("BLACK");
        let occupied = occupied
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(
            grey_at(&occupied, 105, 286),
            255,
            "a cell that holds an image keeps the border density around it"
        );
    }

    #[test]
    fn smoothing_type_reaches_the_rendered_cell_only_for_cubic_magnification() {
        // A hard step in the patch, so the filter has something to change even
        // after the cell is scaled.
        let mut values = [0u8; 16];
        for (index, value) in values.iter_mut().enumerate() {
            *value = if index % 4 < 2 { 0 } else { 255 };
        }
        let scale = RenderScale { pixels_per_mm: 1.0 };
        let plain = film_with_patch("", &values)
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();

        // PS3.3 Table C.13-3: Smoothing Type is valid only for CUBIC. With the
        // default BILINEAR magnification the film-level SMOOTH must be ignored.
        let mut non_cubic = film_with_patch("", &values);
        non_cubic.set_smoothing_type("SMOOTH");
        let non_cubic = non_cubic
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(
            plain.as_bytes(),
            non_cubic.as_bytes(),
            "SMOOTH must not be applied for BILINEAR magnification"
        );

        // the film box value applies to every box when magnification is CUBIC
        let mut smoothed = film_with_patch("", &values);
        smoothed.set_magnification_type("CUBIC");
        smoothed.set_smoothing_type("SMOOTH");
        let smoothed = smoothed
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_ne!(
            plain.as_bytes(),
            smoothed.as_bytes(),
            "SMOOTH must change the rendered cell when magnification is CUBIC"
        );
        assert_eq!(
            grey_at(&plain, 2, 2),
            grey_at(&smoothed, 2, 2),
            "the film margin is not filtered"
        );

        // Table C.13-5: an image box value overrides the film box one
        let mut overridden = film_with_patch("", &values);
        overridden.set_magnification_type("CUBIC");
        overridden.set_smoothing_type("SMOOTH");
        let mut dataset = overridden.into_dataset();
        dataset
            .sequence_mut(Tag::new(0x2010, 0x0510))
            .expect("image box sequence")
            .items_mut()[0]
            .insert_str(Tag::new(0x2010, 0x0080), Vr::Cs, "NONE");
        let overridden = FilmBox::from_dataset(dataset)
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(
            plain.as_bytes(),
            overridden.as_bytes(),
            "the image box NONE overrides the film box SMOOTH"
        );

        // An image box CUBIC magnification overrides the film box default
        // BILINEAR, so the film-level smoothing becomes valid for that box.
        let mut box_cubic = film_with_patch("", &values);
        box_cubic.set_smoothing_type("SMOOTH");
        let box_cubic = with_box_attribute(box_cubic, Tag::new(0x2010, 0x0060), Vr::Cs, "CUBIC")
            .render_to_image(10.0, scale, PrintDensity::Black)
            .unwrap();
        assert_eq!(
            smoothed.as_bytes(),
            box_cubic.as_bytes(),
            "an image box CUBIC magnification enables the film-level SMOOTH"
        );
    }

    #[test]
    fn trim_draws_a_border_around_each_image() {
        let mut film = film_with_one_box("", 128);
        film.set_trim(true);
        // 2 px/mm → a 2 mm trim border is 4 px wide (fo-dicom BORDER 100*2/25.4).
        let scale = 2.0;
        let image = film
            .render_to_image(
                10.0,
                RenderScale {
                    pixels_per_mm: scale,
                },
                PrintDensity::White,
            )
            .unwrap();
        let cell = film
            .layout(10.0)
            .into_iter()
            .next()
            .expect("one image cell");
        let x0 = (cell.x * scale).round() as u32;
        let y0 = (cell.y * scale).round() as u32;
        let x1 = x0 + (cell.width * scale).round() as u32 - 1;
        let y1 = y0 + (cell.height * scale).round() as u32 - 1;
        // PS3.3 Table C.13-3: the trim box surrounds each image, so the cell's
        // inside edge is black and the film's own border stays background.
        for i in 0..4 {
            assert_eq!(grey_at(&image, x0 + i, y0 + 2), 0, "left cell border");
            assert_eq!(grey_at(&image, x0 + 2, y0 + i), 0, "top cell border");
            assert_eq!(grey_at(&image, x1 - i, y1 - 2), 0, "right cell border");
            assert_eq!(grey_at(&image, x1 - 2, y1 - i), 0, "bottom cell border");
        }
        assert_eq!(
            grey_at(&image, 2, 2),
            255,
            "the film edge is not a trim border"
        );
        assert_eq!(
            grey_at(&image, 140, 148),
            128,
            "the cell is drawn inside the border"
        );
    }

    /// Builds a FilmBox with two boxes in reverse list order (position 2 then 1),
    /// position 2 black and position 1 white.
    fn film_with_two_boxes_reversed() -> FilmBox {
        let image_display_format = Tag::new(0x2010, 0x0010);
        let film_size_id = Tag::new(0x2010, 0x0050);
        let referenced_image_box_sequence = Tag::new(0x2010, 0x0510);
        let image_box_position = Tag::new(0x2020, 0x0010);
        let build = |position: u16, fill: u8| {
            let mut boxed = Dataset::new();
            boxed.insert_value(image_box_position.clone(), position);
            boxed
                .insert_sequence(Tag::BASIC_GRAYSCALE_IMAGE_SEQUENCE)
                .push(grayscale_image(&[fill; 16]));
            boxed
        };
        let mut film = Dataset::new();
        film.insert_str(image_display_format, Vr::Cs, "STANDARD\\1,2");
        film.insert_str(film_size_id, Vr::Cs, "A4");
        let seq = film.insert_sequence(referenced_image_box_sequence);
        seq.push(build(2, 0));
        seq.push(build(1, 255));
        FilmBox::from_dataset(film)
    }

    #[test]
    fn image_box_position_selects_the_cell() {
        let film = film_with_two_boxes_reversed();
        let cells = film.layout(10.0);
        let image = film
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 2.0 },
                PrintDensity::Black,
            )
            .unwrap();
        let centre = |cell: &LayoutCell| {
            let cx = ((cell.x + cell.width / 2.0) * 2.0) as u32;
            let cy = ((cell.y + cell.height / 2.0) * 2.0) as u32;
            grey_at(&image, cx, cy)
        };
        assert_eq!(
            centre(&cells[0]),
            255,
            "position 1 (white) lands in the first cell, despite list order"
        );
        assert_eq!(
            centre(&cells[1]),
            0,
            "position 2 (black) lands in the second cell"
        );
    }

    #[test]
    fn polarity_reverse_darkens_a_white_cell() {
        // white source, REVERSE polarity → the drawn cell is dark
        let film = film_with_one_box("REVERSE", 255);
        let image = film
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 2.0 },
                PrintDensity::Black,
            )
            .unwrap();
        let cx = image.width() / 2;
        let cy = image.height() / 2;
        let i = ((cy * image.width() + cx) * 4) as usize;
        assert!(
            image.as_bytes()[i] < 60,
            "REVERSE inverts a white cell to dark, got {}",
            image.as_bytes()[i]
        );
    }

    #[test]
    fn a_normal_cell_keeps_its_brightness() {
        let film = film_with_one_box("", 255);
        let image = film
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 2.0 },
                PrintDensity::Black,
            )
            .unwrap();
        let cx = image.width() / 2;
        let cy = image.height() / 2;
        let i = ((cy * image.width() + cx) * 4) as usize;
        assert!(
            image.as_bytes()[i] > 200,
            "a white NORMAL cell stays bright, got {}",
            image.as_bytes()[i]
        );
    }

    fn centre_grey(image: &RawImage) -> u8 {
        let cx = image.width() / 2;
        let cy = image.height() / 2;
        image.as_bytes()[((cy * image.width() + cx) * 4) as usize]
    }

    #[test]
    fn presentation_lut_identity_is_a_no_op_and_inverse_is_rejected() {
        let mut identity = film_with_one_box("", 64);
        identity.set_presentation_lut_shape(PresentationLutShape::Identity);
        let lit = identity
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 2.0 },
                PrintDensity::Black,
            )
            .unwrap();
        assert_eq!(
            centre_grey(&lit),
            64,
            "IDENTITY maps the rendered value unchanged"
        );

        // LIN OD is a valid hardcopy shape but this renderer does not apply it.
        let mut lin_od = film_with_one_box("", 64);
        lin_od.set_presentation_lut_shape(PresentationLutShape::LinOd);
        let lin_od = lin_od
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 2.0 },
                PrintDensity::Black,
            )
            .unwrap();
        assert_eq!(
            centre_grey(&lin_od),
            64,
            "LIN OD is validated but not applied by this renderer"
        );

        // PS3.3 C.11.4: only IDENTITY and LIN OD are print Presentation LUT
        // Shapes; INVERSE is softcopy (C.11.6) and must be rejected.
        let mut dataset = film_with_one_box("", 64).into_dataset();
        dataset.insert_str(Tag::PRESENTATION_LUT_SHAPE, Vr::Cs, "INVERSE");
        let error = FilmBox::from_dataset(dataset)
            .render_to_image(
                10.0,
                RenderScale { pixels_per_mm: 2.0 },
                PrintDensity::Black,
            )
            .expect_err("INVERSE is a softcopy LUT shape");
        assert!(error.to_string().contains("INVERSE"), "{error}");
    }

    #[test]
    fn rendering_without_a_film_size_errors() {
        let mut film = FilmBox::new();
        film.set_image_display_format("STANDARD\\1,1").unwrap();
        assert!(film
            .render_to_image(10.0, RenderScale::default(), PrintDensity::Black)
            .is_err());
    }

    #[test]
    fn rendering_without_a_display_format_errors() {
        // docs: a missing or unparseable layout is an error, never a blank
        // film. A film size alone is not a layout.
        let mut film = FilmBox::new();
        film.set_film_size("A4").unwrap();
        let error = film
            .render_to_image(10.0, RenderScale::default(), PrintDensity::Black)
            .expect_err("no ImageDisplayFormat");
        assert!(error.to_string().contains("ImageDisplayFormat"), "{error}");

        // an unparseable value is the same defect
        let mut film = FilmBox::new();
        film.set_film_size("A4").unwrap();
        let mut dataset = film.into_dataset();
        dataset.insert_str(Tag::new(0x2010, 0x0010), Vr::Cs, "NOT A FORMAT");
        let error = FilmBox::from_dataset(dataset)
            .render_to_image(10.0, RenderScale::default(), PrintDensity::Black)
            .expect_err("unparseable ImageDisplayFormat");
        assert!(error.to_string().contains("ImageDisplayFormat"), "{error}");
    }

    #[test]
    fn rendering_a_custom_layout_errors_instead_of_a_blank_film() {
        // `CUSTOM\1` parses but has no closed-form grid: its cell list is empty,
        // so returning the blank film would be indistinguishable from a real one
        // (docs), just like a missing format.
        let mut film = FilmBox::new();
        film.set_film_size("A4").unwrap();
        film.set_image_display_format("CUSTOM\\1").unwrap();
        let error = film
            .render_to_image(10.0, RenderScale::default(), PrintDensity::Black)
            .expect_err("CUSTOM has no renderable cells");
        assert!(error.to_string().contains("no renderable cells"), "{error}");
    }

    #[test]
    fn slide_and_superslide_layouts_error_instead_of_filling_the_film() {
        // PS3.3 C.13.3.2: the number of 35 mm / 40 mm slides per film is
        // configuration dependent, so neither may render as one full-film cell.
        for format in ["SLIDE", "SUPERSLIDE"] {
            let mut film = FilmBox::new();
            film.set_film_size("A4").unwrap();
            film.set_image_display_format(format).unwrap();
            assert!(
                film.layout(10.0).is_empty(),
                "{format} has no built-in cell grid"
            );
            let error = film
                .render_to_image(10.0, RenderScale::default(), PrintDensity::Black)
                .expect_err("an unsupported layout has no renderable cells");
            assert!(
                error.to_string().contains("no renderable cells"),
                "{format}: {error}"
            );
        }
    }

    #[test]
    fn blit_scaled_matches_the_previous_rgb_round_trip_bytes() {
        // the new direct-BGRA blit must produce the same canvas bytes as the
        // old to_rgb24 → bilinear_color24 → per-pixel set path (incl. clipping).
        let patch = RawImage::new(
            3,
            2,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, //
                100, 110, 120, 255, 130, 140, 150, 255, 160, 170, 180, 255,
            ],
        );
        // a cell placed partly off the top-left of the canvas to exercise clipping
        let cell = LayoutCell {
            x: -0.5,
            y: -0.5,
            width: 5.0,
            height: 4.0,
        };
        let (cw, ch, ppm) = (30u32, 25u32, 3.0f64);
        let bg = crate::pixel::Color32::new(5, 6, 7);
        let mut actual = Canvas::filled(cw, ch, bg);
        actual.blit_scaled(&cell, &patch, ppm, None, None);

        // reference implementation: the previous RGB round-trip + per-pixel set
        let mut expected = Canvas::filled(cw, ch, bg);
        let bytes = patch.as_bytes();
        let mut rgb = Vec::new();
        for px in bytes.as_chunks::<4>().0 {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
        let cell_x = (cell.x * ppm).round() as i64;
        let cell_y = (cell.y * ppm).round() as i64;
        let cell_w = (cell.width * ppm).round() as i64;
        let cell_h = (cell.height * ppm).round() as i64;
        let fit = (cell_w as f64 / patch.width() as f64).min(cell_h as f64 / patch.height() as f64);
        let dst_w = ((patch.width() as f64 * fit).round() as i64).max(1);
        let dst_h = ((patch.height() as f64 * fit).round() as i64).max(1);
        let rescaled = crate::render::bilinear_color24(
            &rgb,
            patch.width() as usize,
            patch.height() as usize,
            dst_w as usize,
            dst_h as usize,
        );
        let off_x = cell_x + (cell_w - dst_w) / 2;
        let off_y = cell_y + (cell_h - dst_h) / 2;
        for dy in 0..dst_h {
            for dx in 0..dst_w {
                let si = ((dy * dst_w + dx) * 3) as usize;
                expected.set(
                    off_x + dx,
                    off_y + dy,
                    crate::pixel::Color32::new(rescaled[si], rescaled[si + 1], rescaled[si + 2]),
                );
            }
        }

        assert_eq!(
            actual.bytes, expected.bytes,
            "direct BGRA blit matches the RGB round trip byte for byte"
        );
    }

    #[test]
    fn replicate_magnification_uses_nearest_neighbour() {
        let patch = RawImage::new(
            2,
            1,
            vec![
                0, 0, 0, 255, // black
                255, 255, 255, 255, // white
            ],
        );
        let cell = LayoutCell {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 2.0,
        };
        let mut canvas = Canvas::filled(4, 2, crate::pixel::Color32::new(0, 0, 0));
        canvas.blit_scaled(&cell, &patch, 1.0, Some("REPLICATE"), None);

        let row = &canvas.bytes[..16];
        assert_eq!(&row[0..4], &[0, 0, 0, 255]);
        assert_eq!(&row[4..8], &[0, 0, 0, 255]);
        assert_eq!(&row[8..12], &[255, 255, 255, 255]);
        assert_eq!(&row[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn requested_image_size_controls_width_inside_the_cell() {
        let patch = RawImage::new(
            2,
            1,
            vec![
                0, 0, 0, 255, // black
                255, 255, 255, 255, // white
            ],
        );
        let cell = LayoutCell {
            x: 0.0,
            y: 0.0,
            width: 8.0,
            height: 4.0,
        };
        let mut canvas = Canvas::filled(8, 4, crate::pixel::Color32::new(7, 7, 7));
        canvas.blit_scaled(&cell, &patch, 1.0, None, Some(2.0));

        // RequestedImageSize is 2 mm at 1 px/mm, so the 2:1 patch occupies
        // exactly 2x1 pixels and is centred in the 8x4 image box.
        let lit_pixels = canvas
            .bytes
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] == 255)
            .count();
        assert_eq!(
            lit_pixels, 1,
            "requested width must shrink the rendered patch"
        );
        assert_eq!(
            &canvas.bytes[(8 + 4) * 4..(8 + 5) * 4],
            &[255, 255, 255, 255]
        );
    }

    #[test]
    fn optical_empty_density_maps_density_to_grey() {
        assert_eq!(PrintDensity::Optical(0.0).background().r, 255);
        // 255 * (1 - 1.0 / 2) = 127.5, rounded on the shared OD scale
        assert_eq!(PrintDensity::Optical(1.0).background().r, 128);
        assert_eq!(
            PrintDensity::Optical(99.0).background().r,
            0,
            "clamped to maximum density"
        );
    }

    #[test]
    fn a_box_without_a_position_falls_back_to_list_order() {
        // position 1 is absent; the first listed box is used instead. The second
        // box has no image and is skipped.
        let image_display_format = Tag::new(0x2010, 0x0010);
        let film_size_id = Tag::new(0x2010, 0x0050);
        let referenced_image_box_sequence = Tag::new(0x2010, 0x0510);

        let mut first = Dataset::new();
        first
            .insert_sequence(Tag::BASIC_GRAYSCALE_IMAGE_SEQUENCE)
            .push(grayscale_image(&[200; 16]));
        let empty = Dataset::new();

        let mut film = Dataset::new();
        film.insert_str(image_display_format, Vr::Cs, "STANDARD\\1,1");
        film.insert_str(film_size_id, Vr::Cs, "A5");
        let seq = film.insert_sequence(referenced_image_box_sequence);
        seq.push(first);
        seq.push(empty);
        let film = FilmBox::from_dataset(film);
        let image = film
            .render_to_image(5.0, RenderScale { pixels_per_mm: 1.0 }, PrintDensity::White)
            .unwrap();
        let lit = image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] != 255)
            .count();
        assert!(lit > 0, "the fallback box is rendered");
    }

    #[test]
    fn a_sparse_explicit_position_does_not_duplicate_the_image_in_an_empty_cell() {
        use crate::{Dataset, Tag, Vr};
        let mut boxed = Dataset::new();
        boxed.insert_value(Tag::new(0x2020, 0x0010), 2u16);
        boxed
            .insert_sequence(Tag::BASIC_GRAYSCALE_IMAGE_SEQUENCE)
            .push(grayscale_image(&[200; 16]));
        let mut film = Dataset::new();
        film.insert_str(Tag::new(0x2010, 0x0010), Vr::Cs, "STANDARD\\2,1");
        film.insert_str(Tag::new(0x2010, 0x0050), Vr::Cs, "A4");
        film.insert_sequence(Tag::new(0x2010, 0x0510)).push(boxed);
        let image = FilmBox::from_dataset(film)
            .render_to_image(0.0, RenderScale { pixels_per_mm: 1.0 }, PrintDensity::Black)
            .unwrap();
        assert_eq!(image.as_bytes()[((148 * 210 + 52) * 4) as usize], 0);
        assert_eq!(image.as_bytes()[((148 * 210 + 157) * 4) as usize], 200);
    }

    #[test]
    fn an_unrenderable_cell_is_an_error_not_a_blank_film() {
        // HSV is not a supported render photometric: docs requires the render
        // to return the error instead of leaving an empty (blank) cell behind.
        let mut broken = grayscale_image(&[255; 16]);
        broken.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "HSV");
        let image_display_format = Tag::new(0x2010, 0x0010);
        let film_size_id = Tag::new(0x2010, 0x0050);
        let referenced_image_box_sequence = Tag::new(0x2010, 0x0510);
        let image_box_position = Tag::new(0x2020, 0x0010);

        let mut boxed = Dataset::new();
        boxed.insert_value(image_box_position, 1u16);
        boxed
            .insert_sequence(Tag::BASIC_GRAYSCALE_IMAGE_SEQUENCE)
            .push(broken);
        let mut film = Dataset::new();
        film.insert_str(image_display_format, Vr::Cs, "STANDARD\\1,1");
        film.insert_str(film_size_id, Vr::Cs, "A5");
        film.insert_sequence(referenced_image_box_sequence)
            .push(boxed);
        let error = FilmBox::from_dataset(film)
            .render_to_image(0.0, RenderScale { pixels_per_mm: 0.1 }, PrintDensity::White)
            .expect_err("an unrenderable image box is fatal");
        assert!(error.to_string().contains("not rendered"), "{error}");
    }

    #[test]
    fn a_presentation_lut_sequence_maps_the_cell() {
        // a 256-entry 12-bit table whose P-value 3212 maps every grey to 200
        // (3212 * 255 / 4095 rounds to 200)
        let mut item = Dataset::new();
        let mut desc = Vec::new();
        desc.extend_from_slice(&256u16.to_ne_bytes());
        desc.extend_from_slice(&0u16.to_ne_bytes());
        desc.extend_from_slice(&12u16.to_ne_bytes());
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DESCRIPTOR,
                Vr::Us,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(desc)),
            ),
        ));
        // 3212 right-justified in a 16-bit 12-bit entry word
        let mut data = Vec::with_capacity(512);
        for _ in 0..256 {
            data.extend_from_slice(&3212u16.to_ne_bytes());
        }
        item.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DATA,
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(data)),
            ),
        ));
        let mut film = film_with_one_box("", 128);
        let mut dataset = film.clone().into_dataset();
        dataset
            .insert_sequence(Tag::PRESENTATION_LUT_SEQUENCE)
            .push(item);
        film = FilmBox::from_dataset(dataset);
        let image = film
            .render_to_image(0.0, RenderScale { pixels_per_mm: 0.2 }, PrintDensity::White)
            .unwrap();
        let mapped = image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] == 200)
            .count();
        assert!(mapped > 0, "the cell is mapped through the LUT");
    }

    #[test]
    fn a_twelve_bit_image_maps_through_a_4096_entry_presentation_lut() {
        // Table C.13-5 admits Bits Stored 12, and C.11.4.1 sizes the table for
        // the input domain (4096 entries for 12-bit input). Mid grey must stay
        // mid grey; indexing the table with the raw 8-bit sample would land on
        // entry 128 and print nearly black.
        let mut image = Dataset::new();
        image.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        image.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        image.insert_value(Tag::ROWS, 4u16);
        image.insert_value(Tag::COLUMNS, 4u16);
        image.insert_value(Tag::BITS_ALLOCATED, 16u16);
        image.insert_value(Tag::BITS_STORED, 12u16);
        image.insert_value(Tag::HIGH_BIT, 11u16);
        image.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        image.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "2047");
        image.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "4096");
        let mut pixels = Vec::new();
        for _ in 0..16 {
            pixels.extend_from_slice(&2055u16.to_le_bytes());
        }
        image.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(pixels)),
            ),
        ));
        image.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );

        let mut lut = Dataset::new();
        let descriptor = [0x00u8, 0x10, 0x00, 0x00, 0x0C, 0x00]; // US 4096, 0, 12 bits
        lut.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DESCRIPTOR,
                Vr::Us,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(
                    descriptor.to_vec(),
                )),
            ),
        ));
        let mut data = Vec::new();
        for value in 0..4096u16 {
            data.extend_from_slice(&value.to_ne_bytes());
        }
        lut.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::LUT_DATA,
                Vr::Ow,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(data)),
            ),
        ));

        let mut boxed = Dataset::new();
        boxed.insert_value(Tag::new(0x2020, 0x0010), 1u16);
        boxed
            .insert_sequence(Tag::BASIC_GRAYSCALE_IMAGE_SEQUENCE)
            .push(image);
        let mut film = Dataset::new();
        film.insert_str(Tag::new(0x2010, 0x0010), Vr::Cs, "STANDARD\\1,1");
        film.insert_str(Tag::new(0x2010, 0x0050), Vr::Cs, "A4");
        film.insert_sequence(Tag::new(0x2010, 0x0510)).push(boxed);
        film.insert_sequence(Tag::PRESENTATION_LUT_SEQUENCE)
            .push(lut);

        let rendered = FilmBox::from_dataset(film)
            .render_to_image(0.0, RenderScale { pixels_per_mm: 0.2 }, PrintDensity::White)
            .unwrap();
        let greys: Vec<u8> = rendered
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[0])
            .filter(|grey| *grey != 255)
            .collect();
        assert!(greys.contains(&128), "mid grey survives the 4096-entry LUT");
        assert!(
            !greys.contains(&8),
            "the table is not indexed with the raw 8-bit sample"
        );
    }

    #[test]
    fn trim_on_a_tiny_canvas_does_not_panic() {
        let mut film = film_with_one_box("", 255);
        film.set_trim(true);
        let image = film
            .render_to_image(
                0.0,
                RenderScale {
                    pixels_per_mm: 0.05,
                },
                PrintDensity::Black,
            )
            .unwrap();
        assert!(
            image.as_bytes().len() >= 4,
            "the tiny canvas still renders a pixel"
        );

        let mut canvas = Canvas::filled(2, 2, Color32::new(9, 9, 9));
        // a border thicker than the canvas is clipped, not a panic
        canvas.draw_rect_border(0, 0, 1, 1, Color32::new(1, 2, 3), 5);
        assert_eq!(canvas.into_raw_image().as_bytes().len(), 16);
    }

    #[test]
    fn nearest_neighbour_handles_a_one_pixel_output() {
        let out = nearest_bgra32(&[1, 2, 3, 4], 1, 1, 1, 1);
        assert_eq!(out, vec![1, 2, 3, 4]);
    }
}
