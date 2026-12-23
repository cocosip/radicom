//! Icon generation for DICOMDIR records (MEDIA-02).
//!
//! A DICOMDIR image record may carry an `IconImageSequence` (0088,0200) holding
//! a small (≤128×128), 8-bit MONOCHROME2 preview of the image. This module
//! defines the `IconGenerator` trait and a built-in builder that:
//!
//! 1. selects a frame — the `RepresentativeFrameNumber` (0028,6010) when in
//!    range, else the midpoint frame;
//! 2. downsamples that frame to at most 128×128 by box averaging;
//! 3. builds the icon dataset (8-bit MONOCHROME2, one frame).
//!
//! Only uncompressed 8-/16-bit grayscale is handled; other pixel formats yield
//! `None` rather than a wrong-looking icon (the caller then omits it).

use crate::error::Error;
use crate::model::dataset::Dataset;
use crate::model::tag::Tag;
use crate::model::vr::Vr;
use crate::pixel::photometric::PhotometricInterpretation;
use crate::pixel::PixelDataRef;

/// The largest icon dimension DICOM allows (PS3.3 C.7.6.1.1.6).
pub const MAX_ICON_SIZE: u32 = 128;

/// Builds an icon dataset for a source image, or `None` when unsupported.
pub trait IconGenerator {
    /// The `IconImageSequence` item for `dataset`, if one can be built.
    fn generate(&self, dataset: &Dataset) -> Result<Option<Dataset>, Error>;

    /// The icon for an explicit zero-based source frame.
    ///
    /// Implementors must decide their own frame selection: there is no silent
    /// fallback to `generate` (a caller asking for frame 3 must not silently get
    /// frame 0), so this method is required.
    fn generate_frame(&self, dataset: &Dataset, frame_index: u32)
        -> Result<Option<Dataset>, Error>;
}

/// The built-in generator: ≤128×128, 8-bit MONOCHROME2.
#[derive(Debug, Clone, Default)]
pub struct BasicIconGenerator;

impl IconGenerator for BasicIconGenerator {
    fn generate(&self, dataset: &Dataset) -> Result<Option<Dataset>, Error> {
        let Some(icon) = build_icon(dataset, None)? else {
            return Ok(None);
        };
        Ok(Some(icon))
    }

    fn generate_frame(
        &self,
        dataset: &Dataset,
        frame_index: u32,
    ) -> Result<Option<Dataset>, Error> {
        let Some(icon) = build_icon(dataset, Some(frame_index))? else {
            return Ok(None);
        };
        Ok(Some(icon))
    }
}

/// Extracts and downsamples one frame into a MONOCHROME2 icon dataset.
fn build_icon(dataset: &Dataset, requested_frame: Option<u32>) -> Result<Option<Dataset>, Error> {
    let pixel = PixelDataRef::from_dataset(dataset)?;

    // only uncompressed single-sample grayscale is supported here
    if pixel.transfer_syntax().is_encapsulated() || pixel.samples_per_pixel() != 1 {
        return Ok(None);
    }
    let bits = pixel.bits_allocated()?;
    if !matches!(bits, 8 | 16) {
        return Ok(None);
    }
    let (width, height) = (pixel.width(), pixel.height());
    if width == 0 || height == 0 {
        return Ok(None);
    }

    let frames = pixel.number_of_frames().max(1);
    let frame_index =
        requested_frame.unwrap_or_else(|| representative_frame(pixel.dataset(), frames));
    let frame = pixel.get_frame(frame_index)?;
    let raw_data = frame.data()?;
    let raw: &[u8] = raw_data.as_ref();

    // normalise high-bit padding so a 12-bit-in-16 source is not read at 16x
    // magnitude. This is the render path's BitDepth::normalize, not a copy:
    // docs/architecture.md §10 makes the rule mandatory for every raw-pixel
    // reader, and BitDepth lives in `pixel` so `media` can reach it without the
    // `render` feature.
    let signed = pixel.pixel_representation() != 0;
    let stored = match pixel.bits_stored() {
        0 => bits,
        s => s.min(bits),
    };
    let depth = crate::pixel::bit_depth::BitDepth::new(bits, stored, pixel.high_bit(), signed);
    let normalise = |v: u16| depth.normalize(v);
    // decode samples to i32 values in the low `stored` bits, sign-extending when
    // the image is signed: (0028,0103) PixelRepresentation 1 means each stored
    // sample is two's complement, not a large unsigned number
    let expected = (width as usize) * (height as usize);
    // Only the frame's own samples matter; an element carrying padding or a
    // longer buffer must not stretch the icon's min/max. The range is collected
    // in the same pass that fills the buffer, so a signed image costs no extra
    // traversal.
    let mut range: Option<(i32, i32)> = None;
    let push = |value: i32, out: &mut Vec<i32>, range: &mut Option<(i32, i32)>| {
        out.push(value);
        *range = Some(match *range {
            Some((min, max)) => (min.min(value), max.max(value)),
            None => (value, value),
        });
    };
    let mut samples: Vec<i32> = Vec::with_capacity(expected);
    if bits == 8 {
        for &byte in raw.iter().take(expected) {
            push(
                sample_value(normalise(byte as u16), stored, signed),
                &mut samples,
                &mut range,
            );
        }
    } else {
        for chunk in raw.as_chunks::<2>().0.iter().take(expected) {
            push(
                sample_value(normalise(u16::from_ne_bytes(*chunk)), stored, signed),
                &mut samples,
                &mut range,
            );
        }
    }
    if samples.len() < expected {
        return Ok(None);
    }

    let (icon_w, icon_h) = icon_dimensions(width, height);
    // Scale the samples to 8 bits. An unsigned image uses the full stored range
    // (max 255 for 8-bit, 65535 for 16-bit); a signed one is mapped from its
    // actual min/max, like the renderer's automatic window, so negative values
    // are not turned into huge positives.
    let (offset, scale) = if signed {
        let (min, max) = range.unwrap_or((0, 0));
        if max == min {
            (min, 0.0)
        } else {
            (min, 255.0 / f64::from(max - min))
        }
    } else {
        (0, 255.0 / ((1u32 << stored) - 1).max(1) as f64)
    };
    let mut icon_pixels = downsample(&samples, width, height, icon_w, icon_h, offset, scale);
    // MONOCHROME1 displays the minimum as white, so invert after scaling (the
    // icon itself is always MONOCHROME2).
    if PhotometricInterpretation::from_dataset(dataset)
        .is_some_and(|pi| pi == PhotometricInterpretation::Monochrome1)
    {
        for pixel in &mut icon_pixels {
            *pixel = 255 - *pixel;
        }
    }

    Ok(Some(icon_dataset(
        width,
        height,
        icon_w,
        icon_h,
        bits,
        &icon_pixels,
    )))
}

/// Interprets one normalised sample as signed when `PixelRepresentation` is 1.
fn sample_value(normalised: u16, stored: u16, signed: bool) -> i32 {
    if !signed {
        return i32::from(normalised);
    }
    // a 16-bit stored value is already the i16 two's complement
    if stored == 0 || stored >= 16 {
        return i32::from(normalised as i16);
    }
    let sign = 1u16 << (stored - 1);
    if normalised & sign != 0 {
        i32::from(normalised) - (1i32 << stored)
    } else {
        i32::from(normalised)
    }
}

/// The frame to preview: RepresentativeFrameNumber in range, else the midpoint.
fn representative_frame(dataset: &Dataset, frame_count: u32) -> u32 {
    // (0028,6010) RepresentativeFrameNumber is US (1-based).
    if let Some(number) = dataset.try_get::<u16>(Tag::REPRESENTATIVE_FRAME_NUMBER) {
        let number = number as u32;
        if number >= 1 && number <= frame_count {
            return number - 1;
        }
    }
    (frame_count - 1) / 2
}

/// Scale preserving aspect ratio so the longer side is at most `MAX_ICON_SIZE`.
fn icon_dimensions(width: u32, height: u32) -> (u32, u32) {
    if width <= MAX_ICON_SIZE && height <= MAX_ICON_SIZE {
        return (width, height);
    }
    let scale = MAX_ICON_SIZE as f64 / width.max(height) as f64;
    let w = ((width as f64 * scale).round() as u32).max(1);
    let h = ((height as f64 * scale).round() as u32).max(1);
    (w, h)
}

/// Box-averages the source into the target size (a simple downscale).
///
/// `offset`/`scale` map the averaged stored value to 8 bits: unsigned samples
/// use the full stored range (offset 0), signed samples their actual min/max.
fn downsample(
    samples: &[i32],
    width: u32,
    height: u32,
    target_w: u32,
    target_h: u32,
    offset: i32,
    scale: f64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity((target_w * target_h) as usize);
    for ty in 0..target_h {
        let y0 = (ty as u64 * height as u64 / target_h as u64) as u32;
        let y1 = (((ty + 1) as u64 * height as u64 / target_h as u64) as u32)
            .max(y0 + 1)
            .min(height);
        for tx in 0..target_w {
            let x0 = (tx as u64 * width as u64 / target_w as u64) as u32;
            let x1 = (((tx + 1) as u64 * width as u64 / target_w as u64) as u32)
                .max(x0 + 1)
                .min(width);
            let mut sum = 0i64;
            let mut count = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    sum += i64::from(samples[(y * width + x) as usize]);
                    count += 1;
                }
            }
            let average = sum as f64 / count.max(1) as f64;
            // map the stored value to 8-bit (16-bit sources must not clip)
            out.push((((average - f64::from(offset)) * scale).round()).clamp(0.0, 255.0) as u8);
        }
    }
    out
}

/// Assembles the icon dataset: 8-bit MONOCHROME2, one frame.
fn icon_dataset(
    _src_w: u32,
    _src_h: u32,
    icon_w: u32,
    icon_h: u32,
    _src_bits: u16,
    pixels: &[u8],
) -> Dataset {
    let mut icon = Dataset::new();
    icon.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16); // SamplesPerPixel
    icon.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2"); // PhotometricInterpretation
    icon.insert_value(Tag::ROWS, icon_h as u16); // Rows
    icon.insert_value(Tag::COLUMNS, icon_w as u16); // Columns
    icon.insert_value(Tag::BITS_ALLOCATED, 8u16); // BitsAllocated
    icon.insert_value(Tag::BITS_STORED, 8u16); // BitsStored
    icon.insert_value(Tag::HIGH_BIT, 7u16); // HighBit
    icon.insert_value(Tag::PIXEL_REPRESENTATION, 0u16); // PixelRepresentation (unsigned)
    icon.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "1"); // NumberOfFrames (IS)
    icon.insert_or_update(crate::model::item::DicomItem::Element(
        crate::model::element::DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(pixels.to_vec())),
        ),
    ));
    icon
}

/// Attaches an icon as `(0088,0200) IconImageSequence` on a directory record.
pub fn attach_icon(record: &mut Dataset, icon: Dataset) {
    record.insert_sequence(Tag::ICON_IMAGE_SEQUENCE).push(icon);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tag::Tag;

    fn source(
        width: u16,
        height: u16,
        frames: u16,
        bits: u16,
        fill: impl Fn(u32, u32) -> u16,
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
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Cs, frames.to_string());
        let mut bytes = Vec::new();
        for f in 0..frames {
            for y in 0..height as u32 {
                for x in 0..width as u32 {
                    let v = fill(x, y + f as u32 * height as u32);
                    if bits == 8 {
                        bytes.push(v as u8);
                    } else {
                        bytes.extend_from_slice(&v.to_ne_bytes());
                    }
                }
            }
        }
        ds.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::PIXEL_DATA,
                Vr::Ob,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bytes)),
            ),
        ));
        ds
    }

    #[test]
    fn a_small_image_becomes_an_eight_bit_icon() {
        let ds = source(64, 32, 1, 8, |x, _| (x * 4) as u16);
        let icon = BasicIconGenerator.generate(&ds).unwrap().unwrap();
        assert_eq!(
            icon.try_get_str(Tag::PHOTOMETRIC_INTERPRETATION).as_deref(),
            Some("MONOCHROME2")
        );
        assert_eq!(icon.try_get::<u16>(Tag::COLUMNS), Some(64), "columns");
        assert_eq!(icon.try_get::<u16>(Tag::ROWS), Some(32), "rows");
        assert_eq!(
            icon.try_get::<u16>(Tag::BITS_ALLOCATED),
            Some(8),
            "8-bit icon"
        );
        // NumberOfFrames (0028,0008) must be IS, not CS (PS3.6)
        assert_eq!(
            icon.get_element(Tag::NUMBER_OF_FRAMES).unwrap().vr(),
            Vr::Is,
            "NumberOfFrames VR is IS"
        );
    }

    #[test]
    fn a_large_image_is_scaled_to_at_most_128() {
        let ds = source(300, 200, 1, 8, |_, _| 7);
        let icon = BasicIconGenerator.generate(&ds).unwrap().unwrap();
        let columns: u32 = icon.try_get::<u16>(Tag::COLUMNS).unwrap() as u32;
        let rows: u32 = icon.try_get::<u16>(Tag::ROWS).unwrap() as u32;
        assert!(
            columns <= 128 && rows <= 128,
            "icon is at most 128x128, got {columns}x{rows}"
        );
        assert_eq!(columns, 128, "the longer side hits the cap");
        assert!(rows < 128, "the shorter side keeps aspect ratio");
    }

    #[test]
    fn a_sixteen_bit_source_is_downconverted_to_eight_bit() {
        let ds = source(16, 16, 1, 16, |_, _| 1000);
        let icon = BasicIconGenerator.generate(&ds).unwrap().unwrap();
        assert_eq!(icon.try_get::<u16>(Tag::BITS_ALLOCATED), Some(8));
        let element = icon.get_element(Tag::PIXEL_DATA).unwrap();
        assert_eq!(element.value().as_buffer().unwrap().size(), 16 * 16);
        // 1000 of 65535 scales to ~4, NOT clipped to 255 (the old white-icon bug)
        let bytes = element.value().as_buffer().unwrap().data().unwrap();
        assert_eq!(
            bytes[0], 4,
            "16-bit value scales to 8-bit, not clipped white"
        );
    }

    #[test]
    fn a_signed_source_is_scaled_from_its_actual_min_and_max() {
        // 2x2 signed 16-bit: -1000, -500 / 0, 500. Read as unsigned they would
        // be huge positives; the icon maps the real range to 0..255 instead.
        let mut ds = source(2, 2, 1, 16, |x, y| {
            [(-1000i16) as u16, (-500i16) as u16, 0, 500][(y * 2 + x) as usize]
        });
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 1u16);
        let icon = BasicIconGenerator.generate(&ds).unwrap().unwrap();
        assert_eq!(
            icon.try_get::<u16>(Tag::PIXEL_REPRESENTATION),
            Some(0),
            "the icon itself is unsigned"
        );
        let bytes = icon
            .get_element(Tag::PIXEL_DATA)
            .unwrap()
            .value()
            .as_buffer()
            .unwrap()
            .data()
            .unwrap();
        assert_eq!(
            bytes.as_ref(),
            &[0u8, 85, 170, 255][..],
            "-1000..500 maps linearly to 0..255"
        );
    }

    #[test]
    fn a_monochrome1_source_is_inverted_after_scaling() {
        let mut ds = source(2, 2, 1, 8, |x, y| ((y * 2 + x) * 85) as u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME1");
        let icon = BasicIconGenerator.generate(&ds).unwrap().unwrap();
        assert_eq!(
            icon.try_get_str(Tag::PHOTOMETRIC_INTERPRETATION).as_deref(),
            Some("MONOCHROME2"),
            "the icon is always MONOCHROME2"
        );
        let bytes = icon
            .get_element(Tag::PIXEL_DATA)
            .unwrap()
            .value()
            .as_buffer()
            .unwrap()
            .data()
            .unwrap();
        assert_eq!(
            bytes.as_ref(),
            &[255u8, 170, 85, 0][..],
            "MONOCHROME1 displays the minimum as white"
        );
    }

    #[test]
    fn a_nul_padded_monochrome1_source_is_inverted_after_scaling() {
        let mut ds = source(2, 2, 1, 8, |x, y| ((y * 2 + x) * 85) as u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME1\0");
        let icon = BasicIconGenerator.generate(&ds).unwrap().unwrap();
        let bytes = icon
            .get_element(Tag::PIXEL_DATA)
            .unwrap()
            .value()
            .as_buffer()
            .unwrap()
            .data()
            .unwrap();
        assert_eq!(
            bytes.as_ref(),
            &[255u8, 170, 85, 0][..],
            "NUL-padded MONOCHROME1 displays the minimum as white"
        );
    }

    #[test]
    fn a_twelve_bit_in_sixteen_source_is_normalised_not_clipped() {
        // 16-bit storage, 12 significant bits left-aligned: stored 0x8000 == 2048.
        let mut ds = source(8, 8, 1, 16, |_, _| 0x8000);
        ds.insert_value(Tag::BITS_STORED, 12u16); // BitsStored; HighBit stays 15
        let icon = BasicIconGenerator.generate(&ds).unwrap().unwrap();
        let bytes = icon
            .get_element(Tag::PIXEL_DATA)
            .unwrap()
            .value()
            .as_buffer()
            .unwrap()
            .data()
            .unwrap();
        assert_eq!(bytes[0], 128, "2048 of 4095 → ~128, not clipped");
    }

    #[test]
    fn representative_frame_number_selects_the_frame() {
        // frame 0 all 10, frame 1 all 20; representative frame 2 (1-based) → 20
        let mut ds = source(4, 4, 2, 8, |_, y| if y < 4 { 10 } else { 20 });
        ds.insert_value(Tag::REPRESENTATIVE_FRAME_NUMBER, 2u16);
        let icon = BasicIconGenerator.generate(&ds).unwrap().unwrap();
        let element = icon.get_element(Tag::PIXEL_DATA).unwrap();
        let bytes = element.value().as_buffer().unwrap().data().unwrap();
        assert_eq!(bytes[0], 20, "the representative frame's value is used");
    }

    #[test]
    fn explicit_frame_index_selects_the_requested_frame() {
        let ds = source(4, 4, 2, 8, |_, y| if y < 4 { 10 } else { 20 });
        let icon = BasicIconGenerator.generate_frame(&ds, 1).unwrap().unwrap();
        let bytes = icon
            .get_element(Tag::PIXEL_DATA)
            .unwrap()
            .value()
            .as_buffer()
            .unwrap()
            .data()
            .unwrap();
        assert_eq!(
            bytes[0], 20,
            "frame index is zero-based and selects frame 1"
        );
    }

    #[test]
    fn a_colour_image_yields_no_icon() {
        let mut ds = source(8, 8, 1, 8, |_, _| 1);
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 3u16); // RGB
        assert!(BasicIconGenerator.generate(&ds).unwrap().is_none());
    }

    #[test]
    fn an_icon_attaches_as_a_sequence() {
        let mut record = Dataset::new();
        let ds = source(8, 8, 1, 8, |_, _| 5);
        let icon = BasicIconGenerator.generate(&ds).unwrap().unwrap();
        attach_icon(&mut record, icon);
        let sequence = record.try_get_sequence(Tag::ICON_IMAGE_SEQUENCE).unwrap();
        assert_eq!(sequence.items().len(), 1);
    }

    #[test]
    fn empty_geometry_yields_no_icon() {
        let mut ds = source(8, 8, 1, 8, |_, _| 5);
        ds.insert_value(Tag::COLUMNS, 0u16); // Columns = 0
        assert!(BasicIconGenerator.generate(&ds).unwrap().is_none());
    }
}
