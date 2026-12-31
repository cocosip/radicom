//! Pixel data facade (PIX-01..03).
//!
//! `PixelData` is the single read/write gate for `(7FE0,0010)`: codecs, the
//! transcoder and the render module all go through it. It never mutates
//! elements other than the pixel-module tags it exposes as properties.

pub mod bit_depth;
pub mod codec;
pub(crate) mod lut_descriptor;
pub mod overlay;
pub mod photometric;
pub mod transcoder;

use crate::error::{Error, ImagingError};
use crate::model::buffer::{CompositeBuffer, EmptyBuffer, MemoryBuffer, RangeBuffer, SharedBuffer};
use crate::model::dataset::Dataset;
use crate::model::item::{DicomFragmentSequence, DicomItem};
use crate::model::tag::Tag;
use crate::model::transfer_syntax::TransferSyntax;
use crate::model::vr::Vr;
use crate::pixel::photometric::PhotometricInterpretation;
use std::sync::Arc;

/// `(7FE0,0010)` Pixel Data.
pub const PIXEL_DATA: Tag = Tag::PIXEL_DATA;
/// `(0008,0016)` SOP Class UID.
pub const SOP_CLASS_UID: Tag = Tag::SOP_CLASS_UID;
/// `(0028,0002)` Samples per Pixel.
pub const SAMPLES_PER_PIXEL: Tag = Tag::SAMPLES_PER_PIXEL;
/// `(0028,0004)` Photometric Interpretation.
pub const PHOTOMETRIC_INTERPRETATION: Tag = Tag::PHOTOMETRIC_INTERPRETATION;
/// `(0028,0006)` Planar Configuration.
pub const PLANAR_CONFIGURATION: Tag = Tag::PLANAR_CONFIGURATION;
/// `(0028,0008)` Number of Frames.
pub const NUMBER_OF_FRAMES: Tag = Tag::NUMBER_OF_FRAMES;
/// `(0028,0010)` Rows.
pub const ROWS: Tag = Tag::ROWS;
/// `(0028,0011)` Columns.
pub const COLUMNS: Tag = Tag::COLUMNS;
/// `(0028,0100)` Bits Allocated.
pub const BITS_ALLOCATED: Tag = Tag::BITS_ALLOCATED;
/// `(0028,0101)` Bits Stored.
pub const BITS_STORED: Tag = Tag::BITS_STORED;
/// `(0028,0102)` High Bit.
pub const HIGH_BIT: Tag = Tag::HIGH_BIT;
/// `(0028,0103)` Pixel Representation.
pub const PIXEL_REPRESENTATION: Tag = Tag::PIXEL_REPRESENTATION;

/// Descriptors `(0028,1101..1103)` and data `(0028,1201..1203)` of the palette LUTs.
pub const RED_DESCRIPTOR: Tag = Tag::RED_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR;
/// `(0028,1102)` Green Palette Color Lookup Table Descriptor.
pub const GREEN_DESCRIPTOR: Tag = Tag::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR;
/// `(0028,1103)` Blue Palette Color Lookup Table Descriptor.
pub const BLUE_DESCRIPTOR: Tag = Tag::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR;
/// `(0028,1201)` Red Palette Color Lookup Table Data.
pub const RED_DATA: Tag = Tag::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA;
/// `(0028,1202)` Green Palette Color Lookup Table Data.
pub const GREEN_DATA: Tag = Tag::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DATA;
/// `(0028,1203)` Blue Palette Color Lookup Table Data.
pub const BLUE_DATA: Tag = Tag::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DATA;

/// VR policy for an encapsulated (fragment-sequence) Pixel Data element.
///
/// PS3.5 §8.2 requires `OB` for encapsulated Pixel Data regardless of Bits
/// Allocated: the compressed stream is a byte stream, never words. fo-dicom
/// 5.x wrote `OW` when more than 8 bits were allocated; `Compatible` keeps those
/// bytes for byte-for-byte interoperability with that output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PixelDataVrMode {
    /// Always `OB`, as the standard requires.
    #[default]
    Standard,
    /// `OW` when more than 8 bits are allocated, as fo-dicom 5.x wrote.
    Compatible,
}

/// The VR an encapsulated element takes under `mode`, resolved once at
/// creation so `add_frame` never re-decides it.
fn resolve_encapsulated_vr(mode: PixelDataVrMode, bits: u16) -> Vr {
    match mode {
        PixelDataVrMode::Standard => Vr::Ob,
        PixelDataVrMode::Compatible if bits <= 8 => Vr::Ob,
        PixelDataVrMode::Compatible => Vr::Ow,
    }
}

/// Storage kind of the pixel data element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelDataKind {
    /// `OB` — 8-bit (or packed 1-bit) native data.
    OtherByte,
    /// `OW` — 16/32/64-bit native data.
    OtherWord,
    /// Fragment sequence (encapsulated syntax).
    Encapsulated,
}

/// An 8-bit-per-channel colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color32 {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
    /// Alpha channel; `255` for a colour built by `new`.
    pub a: u8,
}

impl Color32 {
    /// Builds a fully opaque colour from red, green and blue channels.
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Color32 { r, g, b, a: 255 }
    }
}

/// Read/write gate over a dataset's pixel data.
pub struct PixelData<'a> {
    dataset: &'a mut Dataset,
    kind: PixelDataKind,
    vr_mode: PixelDataVrMode,
    /// VR resolved for an encapsulated element at creation; unused for the
    /// native kinds, whose VR follows the storage kind.
    encapsulated_vr: Vr,
}

macro_rules! pixel_read_methods {
    () => {
        /// Storage kind of this dataset's pixel data element.
        pub fn kind(&self) -> PixelDataKind {
            self.kind
        }

        /// Read-only view of the backing dataset.
        pub fn dataset(&self) -> &Dataset {
            &*self.dataset
        }

        // -- properties backed by tags -----------------------------------

        /// Image Columns (`(0028,0011)`); `0` when absent.
        pub fn width(&self) -> u32 {
            self.dataset.get_or(COLUMNS, 0u32)
        }

        /// Image Rows (`(0028,0010)`); `0` when absent.
        pub fn height(&self) -> u32 {
            self.dataset.get_or(ROWS, 0u32)
        }

        /// `(0028,0008)`; absent means one frame.
        pub fn number_of_frames(&self) -> u32 {
            self.dataset
                .try_get_str_ref(NUMBER_OF_FRAMES)
                .and_then(|s| {
                    s.trim_matches(|c: char| c.is_whitespace() || c == '\0')
                        .parse()
                        .ok()
                })
                .unwrap_or(1)
                .max(1)
        }

        /// `(0028,0100)`, validated to 1/8/16/32/64.
        pub fn bits_allocated(&self) -> Result<u16, Error> {
            let bits = self.dataset.get_or(BITS_ALLOCATED, 8u16);
            if matches!(bits, 1 | 8 | 16 | 32 | 64) {
                Ok(bits)
                } else {
                Err(pixel_err(format!("unsupported bits allocated {bits}")))
            }
        }

        /// Bits Stored (`(0028,0101)`); `0` when absent.
        pub fn bits_stored(&self) -> u16 {
            self.dataset.get_or(BITS_STORED, 0u16)
        }

        /// `(0028,0102)`; when absent, derive it as `BitsStored - 1` (falling
        /// back to `BitsAllocated - 1` when BitsStored is also absent), matching
        /// PS3.3 C.7.6.3.1.2 ("High Bit shall be one less than Bits Stored") and
        /// fo-dicom `BitDepth.FromDataset`. A `0` fallback would mask every
        /// sample down to bit 0 (PR-01).
        pub fn high_bit(&self) -> u16 {
            if let Some(high_bit) = self.dataset.try_get::<u16>(HIGH_BIT) {
                return high_bit;
            }
            let stored = match self.bits_stored() {
                0 => self.dataset.get_or(BITS_ALLOCATED, 8u16),
                stored => stored,
                };
            stored.saturating_sub(1)
        }

        /// Samples per Pixel (`(0028,0002)`), at least 1.
        pub fn samples_per_pixel(&self) -> u16 {
            self.dataset.get_or(SAMPLES_PER_PIXEL, 1u16).max(1)
        }

        /// `(0028,0103)`: 1 = signed.
        pub fn pixel_representation(&self) -> u16 {
            self.dataset.get_or(PIXEL_REPRESENTATION, 0u16)
        }

        /// Planar Configuration (`(0028,0006)`); `0` when absent.
        pub fn planar_configuration(&self) -> u16 {
            self.dataset.get_or(PLANAR_CONFIGURATION, 0u16)
        }

        /// Photometric Interpretation (`(0028,0004)`), parsed from the stored string.
        pub fn photometric_interpretation(&self) -> Option<PhotometricInterpretation> {
            PhotometricInterpretation::from_dataset(self.dataset)
        }

        /// Transfer syntax of the backing dataset.
        pub fn transfer_syntax(&self) -> Arc<TransferSyntax> {
            self.dataset.transfer_syntax()
        }

        // -- frame size (PIX-03) ------------------------------------------

        /// Size of one frame once decoded.
        pub fn uncompressed_frame_size(&self) -> Result<u64, Error> {
            let bits = self.bits_allocated()? as u64;
            let samples = self.samples_per_pixel() as u64;
            let columns = self.width() as u64;
            let rows = self.height() as u64;
            // A zero dimension is always a broken dataset, never a zero-byte
            // frame: returning Ok(0) would let the frame bounds check pass and
            // yield an empty frame instead of an error.
            if columns == 0 || rows == 0 {
                return Err(pixel_err(format!(
                    "image has zero dimensions ({columns}x{rows})"
                )));
            }
            let pi = self.photometric_interpretation();

            if bits == 1 {
                // Single-bit samples pack continuously, least-significant bit first;
                // row boundaries do not force byte alignment. Only the whole frame
                // rounds up to a byte (review #5).
                return Ok((columns * rows * samples.max(1)).div_ceil(8));
            }
            if pi.is_some_and(|p| p.is_subsampled()) {
                let sample_bytes = bits.div_ceil(8);
                // PS3.3 C.7.6.3.1.2 Note 2: a 4:2:2 frame is
                // `Rows * Columns * 2 * bytes`; the standard formula does not
                // round Columns up to an even number, so an odd width keeps
                // exactly `Columns` luma samples per row.
                if !pi.is_some_and(|p| p.is_420()) {
                    return Ok(2 * columns * rows * sample_bytes);
                }
                // 4:2:0 is encapsulated-only (PS3.5 §8.2), so this is the padded
                // plane model the renderer/codecs use: luma over the rounded-up
                // width plus two chroma planes at ceil(Columns/2) x ceil(Rows/2).
                let columns = columns.div_ceil(2) * 2;
                let luma = columns * rows * sample_bytes;
                let chroma = (columns / 2) * rows.div_ceil(2) * sample_bytes;
                return Ok(luma + 2 * chroma);
            }
            let bytes_per_sample = bits.div_ceil(8);
            Ok(columns * rows * samples * bytes_per_sample)
        }

        // -- frames (PIX-02) ----------------------------------------------

        /// One frame's bytes, endianness-normalized (guarantee).
        pub fn get_frame(&self, index: u32) -> Result<SharedBuffer, Error> {
            match self.kind {
                PixelDataKind::Encapsulated => self.encapsulated_frame(index),
                PixelDataKind::OtherByte | PixelDataKind::OtherWord => self.native_frame(index),
            }
        }

        /// Native (uncompressed) frame: a zero-copy window over the element.
        fn native_frame(&self, index: u32) -> Result<SharedBuffer, Error> {
            let buffer = match self.dataset.item(&PIXEL_DATA) {
                Some(DicomItem::Element(e)) => e.value().as_buffer().cloned(),
                Some(_) => return Err(pixel_err("pixel data is not a byte value")),
                None => return Err(pixel_err("dataset has no pixel data")),
            }
            .ok_or_else(|| pixel_err("pixel data element holds a string value"))?;

            let frames = self.number_of_frames() as u64;
            if index as u64 >= frames {
                return Err(pixel_err(format!(
                "frame {index} out of range (0..{frames})"
                )));
            }
            if self.bits_allocated()? == 1 {
                // A zero dimension is a broken dataset, never a zero-byte frame:
                // the 1-bit fast path bypasses `uncompressed_frame_size`'s guard
                // and would otherwise return an empty `Ok` frame.
                if self.width() == 0 || self.height() == 0 {
                    return Err(pixel_err(format!(
                        "image has zero dimensions ({}x{})",
                        self.width(),
                        self.height()
                    )));
                }
                // PS3.5 §8.1.1 Note 2: in a native multi-frame image with Bits
                // Allocated 1 the frames are not padded, so frame `index` starts
                // at bit `index * rows * cols * samples` and may begin in the
                // middle of a byte. A frame sharing a byte with its neighbours is
                // re-aligned to bit 0 in a fresh buffer; the zero-copy window is
                // used only when it starts on a byte boundary.
                let frame_bits = (self.width() as usize)
                    * (self.height() as usize)
                    * (self.samples_per_pixel() as usize);
                let start_bit = index as usize * frame_bits;
                let first_byte = start_bit / 8;
                let end_byte = (start_bit + frame_bits).div_ceil(8);
                if end_byte as u64 > buffer.size() {
                    return Err(pixel_err(format!(
                        "frame {index} needs bytes {first_byte}..{end_byte} but pixel data holds {}",
                    buffer.size()
                    )));
                }
                let frame_bytes = frame_bits.div_ceil(8);
                let shift = start_bit % 8;
                let tail = frame_bits % 8;
                // PS3.5 §8.2: native bits always run from least to most significant.
                if shift == 0 && tail == 0 {
                    return Ok(Arc::new(RangeBuffer::new(
                        buffer,
                        first_byte as u64,
                        frame_bytes as u64,
                    )));
                }
                let mut source = vec![0u8; end_byte - first_byte];
                buffer
                    .get_byte_range(first_byte as u64, &mut source)
                .map_err(|e| pixel_err(format!("pixel data read failed: {e}")))?;
                let mut frame = vec![0u8; frame_bytes];
                if shift == 0 {
                    frame.copy_from_slice(&source[..frame_bytes]);
                } else {
                    for (i, out) in frame.iter_mut().enumerate() {
                        let low = source.get(i).copied().unwrap_or(0) >> shift;
                        let high = source.get(i + 1).map_or(0, |byte| byte << (8 - shift));
                        *out = low | high;
                    }
                }
                // Drop the next frame's bits from the final partial byte.
                if tail != 0 {
                    if let Some(last) = frame.last_mut() {
                        *last &= (1u8 << tail) - 1;
                    }
                }
                return Ok(Arc::new(MemoryBuffer::from(frame)));
            }
            let frame_size = self.uncompressed_frame_size()?;
            let offset = (index as u64)
                .checked_mul(frame_size)
                .ok_or_else(|| pixel_err(format!("frame {index} byte offset overflows")))?;
            let end = offset
                .checked_add(frame_size)
                .ok_or_else(|| pixel_err(format!("frame {index} byte range overflows")))?;
            if end > buffer.size() {
                return Err(pixel_err(format!(
                    "frame {index} needs bytes {offset}..{end} but pixel data holds {}",
                buffer.size()
                )));
            }
            let window: SharedBuffer = Arc::new(RangeBuffer::new(buffer, offset, frame_size));
            Ok(window)
        }

        /// Encapsulated frame per the decision list.
        fn encapsulated_frame(&self, index: u32) -> Result<SharedBuffer, Error> {
            let Some(DicomItem::Fragments(f)) = self.dataset.item(&PIXEL_DATA) else {
                return Err(pixel_err("dataset has no encapsulated pixel data"));
            };
            // GH-1586: a trailing empty fragment is a terminator, not frame data
            let fragments = match f.cached_fragment_layout() {
                Some(layout) => &f.fragments()[..layout.fragment_count()],
                None => trimmed_fragments(f),
            };
            if fragments.is_empty() {
                return Err(pixel_err("encapsulated pixel data holds no fragment bytes"));
            }
            let frames = self.number_of_frames();
            if index >= frames {
                return Err(pixel_err(format!(
                "frame {index} out of range (0..{frames})"
                )));
            }
            // rule 1: a single-frame image is the concatenation of its fragments
            // (fo-dicom `EncapsulatedPixelData.GetFrame`: one fragment returns
            // directly, several are composited)
            if frames == 1 {
                if fragments.len() == 1 {
                    return Ok(fragments[0].clone());
                }
                return Ok(Arc::new(CompositeBuffer::new(fragments.to_vec())));
            }
            // rule 2: one fragment per frame
            if fragments.len() as u32 == frames {
                let fragment = fragments.get(index as usize).ok_or_else(|| {
                    pixel_err(format!("frame {index} out of range (0..{frames})"))
                })?;
                return Ok(fragment.clone());
            }
            // rule 3: the basic offset table
            if !f.offset_table().is_empty() {
                return self.frame_from_offset_table(f, index, frames);
            }
            // rule 4
            Err(Error::Imaging(ImagingError(
                "encapsulated pixel data has neither an offset table nor one fragment per frame"
                    .into(),
            )))
        }

        fn frame_from_offset_table(
            &self,
            f: &DicomFragmentSequence,
            index: u32,
            frames: u32,
        ) -> Result<SharedBuffer, Error> {
            let table = f.offset_table();
            let start = *table.get(index as usize).ok_or_else(|| {
                pixel_err(format!(
                    "offset table has no entry for frame {index} (of {frames})"
                ))
            })? as u64;
            // A non-conformant odd fragment is exposed padded to consumers,
            // but the wire Basic Offset Table was written against the declared
            // lengths. Use the wire layout for matching offsets and map each
            // fragment's real bytes back to its exposed buffer.
            let layout = f.offset_table_layout();
            let starts = layout.starts();
            let stream_len = layout.stream_len();
            let end = table
                .get(index as usize + 1)
                .map(|v| *v as u64)
                .unwrap_or(stream_len);
            if end < start {
                return Err(pixel_err(format!(
                    "offset table is not monotonic at frame {index}"
                )));
            }
            // fo-dicom: "Fragment start position does not match offset table."
            // A table entry must name a fragment item tag; anything else (in
            // particular an entry < 8, which used to underflow the range maths
            // below) is rejected instead of clamped.
            let fragment_count = starts.len();
            let first = starts.partition_point(|&offset| offset < start);
            if first >= fragment_count || starts[first] != start {
                if !start.is_multiple_of(2) {
                    return Err(pixel_err(format!("offset table entry {start} is not even")));
                }
                return Err(pixel_err(format!(
                    "offset table entry {start} does not match a fragment boundary"
                )));
            }
            if end > stream_len {
                return Err(pixel_err(format!(
                    "offset table entry {end} is past the fragment stream ({stream_len} bytes)"
                )));
            }

            // Walk only the fragments the frame covers, collecting byte ranges.
            // Offsets are measured from the first fragment's item tag.
            let fragments = &f.fragments()[..fragment_count];
            let mut parts: Vec<SharedBuffer> = Vec::new();
            for position in first..fragment_count {
                let item_start = starts[position];
                // `start` is an exact fragment boundary, so every fragment
                // begins at its data offset (local_start == 0).
                if item_start >= end {
                    break;
                }
                let item_end = starts
                    .get(position + 1)
                    .copied()
                    .unwrap_or(stream_len);
                let data_start = item_start + 8;
                let declared_size = item_end.saturating_sub(data_start);
                let fragment = &fragments[position];
                let content_size = layout
                    .exposed_size(position)
                    .unwrap_or_else(|| fragment.size());
                let whole = end >= item_end;
                let take = if whole {
                    declared_size.min(content_size)
                } else {
                    end.saturating_sub(data_start).min(content_size)
                };
                if take == 0 {
                    if !whole {
                        break;
                    }
                    continue;
                }
                let buffer_size = layout
                    .stored_size(position)
                    .unwrap_or_else(|| fragment.size());
                if take == buffer_size {
                    parts.push(fragment.clone());
                } else {
                    parts.push(Arc::new(RangeBuffer::new(fragment.clone(), 0, take)));
                }
                if !whole {
                    break;
                }
            }
            match parts.len() {
                0 => Err(pixel_err(format!("frame {index} spans no fragment bytes"))),
                1 => Ok(parts.pop().expect("len 1")),
                _ => Ok(Arc::new(CompositeBuffer::new(parts))),
            }
        }

        /// Frames currently present: an absent element holds none, otherwise
        /// `(0028,0008)` (which reads as 1 when the tag is absent) is trusted.
        ///
        /// This macro expands into both impls; only the writable `PixelData`
        /// calls it (`add_frame`/`add_frame_buffer`), so the read-only
        /// `PixelDataRef` expansion would trip the dead-code lint.
        #[allow(dead_code)]
        fn stored_frame_count(&self) -> u32 {
            match self.dataset.item(&PIXEL_DATA) {
                // A present-but-empty element (e.g. after `clear`) holds no
                // frames; `number_of_frames` would otherwise default to 1 and
                // shift every subsequent `add_frame` index by one.
                Some(DicomItem::Element(e))
                    if e.value()
                .as_buffer()
                        .is_some_and(|buffer| buffer.size() == 0) =>
                {
                    0
                }
                Some(DicomItem::Fragments(f)) if trimmed_fragments(f).is_empty() => 0,
                Some(_) => self.number_of_frames(),
                None => 0,
            }
        }

        // In-memory pixel buffers are always host byte order: the reader normalises
        // binary VRs on read (`io::reader`), `add_frame` stores host order and the
        // writer swaps to the target transfer syntax on write. `get_frame` must not
        // re-apply the file's endianness (review #3).

        // -- palette (PIX-04) ---------------------------------------------------

        /// Resolves `PALETTE COLOR` LUTs into colour tables.
        ///
        /// Returns `None` when the LUT is missing or fails validation; use
        /// [`palette_color_lut_checked`](Self::palette_color_lut_checked) to surface
        /// the typed error.
        pub fn palette_color_lut(&self) -> Option<Vec<Color32>> {
            self.palette_color_lut_checked().ok()
        }

        /// Resolves `PALETTE COLOR` LUTs, validating each descriptor and data length
        /// (/ PS3.3 C.7.6.3.1.5) instead of fabricating zero entries.
        pub fn palette_color_lut_checked(&self) -> Result<Vec<Color32>, Error> {
            let pi = self.photometric_interpretation();
            // Legacy (ACR-NEMA) files may omit (0028,0004). A single-sample image
            // carrying all three palette descriptors is PALETTE COLOR by the same
            // inference the renderer applies (PR-C-01), so accept it here too.
            let legacy_palette = pi.is_none()
                && self.samples_per_pixel() == 1
                && self.dataset.contains(&RED_DESCRIPTOR)
                && self.dataset.contains(&GREEN_DESCRIPTOR)
                && self.dataset.contains(&BLUE_DESCRIPTOR);
            if pi != Some(PhotometricInterpretation::PaletteColor) && !legacy_palette {
                return Err(pixel_err(
                    "palette LUT requested for a non-PALETTE COLOR image",
                ));
            }
            // PS3.3 C.7.6.3.1.5: the three descriptors must describe the same
            // table (entry count, first mapped value, bits per entry). Truncating
            // to the shortest of three disagreeing tables silently rendered a
            // wrong palette, and the first-mapped value then still came from red.
            let red = self.read_palette_descriptor(RED_DESCRIPTOR)?;
            let green = self.read_palette_descriptor(GREEN_DESCRIPTOR)?;
            let blue = self.read_palette_descriptor(BLUE_DESCRIPTOR)?;
            if red.count != green.count
                || red.count != blue.count
                || red.first_mapped != green.first_mapped
                || red.first_mapped != blue.first_mapped
                || red.bits != green.bits
                || red.bits != blue.bits
            {
                return Err(pixel_err(format!(
                    "palette LUT descriptors disagree: red ({} entries, first {}, {} bits), \
                     green ({} entries, first {}, {} bits), blue ({} entries, first {}, {} bits)",
                    red.count, red.first_mapped, red.bits,
                    green.count, green.first_mapped, green.bits,
                    blue.count, blue.first_mapped, blue.bits,
                )));
            }
            let channels = [
                self.read_lut_data(&red, RED_DATA)?,
                self.read_lut_data(&green, GREEN_DATA)?,
                self.read_lut_data(&blue, BLUE_DATA)?,
            ];
            Ok((0..red.count)
                .map(|i| Color32::new(channels[0][i], channels[1][i], channels[2][i]))
                .collect())
        }

        /// The first input value mapped by the palette LUTs (PS3.3 C.7.6.3.1.5).
        /// A PALETTE COLOR input value `v` maps to entry `v - first`; all three
        /// channels must share it, which
        /// [`palette_color_lut_checked`](Self::palette_color_lut_checked) validates.
        /// A missing/unreadable descriptor counts as absent.
        pub fn palette_first_mapped(&self) -> Option<i32> {
            Some(self.read_palette_descriptor(RED_DESCRIPTOR).ok()?.first_mapped)
        }

        /// Parses one LUT Descriptor (PS3.3 C.7.6.3.1.5): three US values, `[0]`
        /// number of entries (0 ⇒ 65536), `[1]` first mapped pixel value, `[2]`
        /// bits per entry. Each US is little-endian, so the byte layout is
        /// entries@0..2, first@2..4, bits@4..6 — a 6-byte descriptor. The buffer
        /// is host order in memory (docs invariant).
        fn read_palette_descriptor(&self, descriptor_tag: Tag) -> Result<PaletteDescriptor, Error> {
            let DicomItem::Element(element) = self
            .dataset
                .item(&descriptor_tag)
                .ok_or_else(|| pixel_err("palette LUT descriptor missing"))?
            else {
                return Err(pixel_err("palette LUT descriptor is not an element"));
                };
            let descriptor = element
            .value()
            .as_buffer()
                .ok_or_else(|| pixel_err("palette LUT descriptor holds no bytes"))?;
            let desc = descriptor.data()?;
            let words = crate::pixel::lut_descriptor::parse_lut_descriptor(&desc)
                .ok_or_else(|| pixel_err("palette LUT descriptor is shorter than 6 bytes"))?;
            // PS3.3 C.7.6.3.1.5: the second value follows the descriptor's VR.
            let first_mapped = crate::pixel::lut_descriptor::first_mapped_i32(&words, element.vr());
            let (count, bits) = (words.count, words.bits);
            if !matches!(bits, 8 | 16) {
                return Err(pixel_err(format!(
                    "palette LUT bits per entry {bits} is not 8 or 16"
                )));
            }
            Ok(PaletteDescriptor {
                count,
                first_mapped,
                bits,
                })
        }

        /// One LUT channel: descriptor-driven 8-bit expansion, validated against
        /// the descriptor entry count and the stored data length.
        fn read_lut_data(
        &self,
            descriptor: &PaletteDescriptor,
            data_tag: Tag,
        ) -> Result<Vec<u8>, Error> {
            let count = descriptor.count;
            let bits = descriptor.bits;
            let data = self
            .dataset
                .item(&data_tag)
                .and_then(DicomItem::as_element_buffer)
                .ok_or_else(|| pixel_err("palette LUT data missing"))?;
            let raw = data.data()?;

            // PS3.3 C.7.6.3.1.5 Note: an 8-bit table is `count` bytes, plus the
            // single even-length padding byte that an odd entry count needs
            // (`count + 1`), so both lengths are legal. A table that stores its
            // 8-bit entries in 16-bit words is tolerated too.
            let mut out = Vec::with_capacity(count);
            if bits == 8 && raw.len() >= count && raw.len() <= count + 1 {
                out.extend_from_slice(&raw[..count]);
            } else if raw.len() >= count * 2 {
                // Two bytes per entry: an 8-bit descriptor inside 16-bit words
                // takes the low byte, a 16-bit descriptor the high byte. The
                // buffer is host order (docs), so read the word, not a byte
                // at a fixed offset.
                for i in 0..count {
                    let word = u16::from_ne_bytes([raw[i * 2], raw[i * 2 + 1]]);
                    out.push(if bits == 16 {
                        (word >> 8) as u8
                        } else {
                        (word & 0xFF) as u8
                    });
                }
                } else {
                return Err(pixel_err(format!(
                    "palette LUT data length {} does not cover {count} entries",
                    raw.len()
                )));
            }
            Ok(out)
        }
        };
    }

/// One parsed palette LUT descriptor (PS3.3 C.7.6.3.1.5).
struct PaletteDescriptor {
    count: usize,
    first_mapped: i32,
    bits: u16,
}

/// Read-only gate over a dataset's pixel data.
///
/// PixelData takes &mut Dataset because it can append frames; a renderer or
/// transcoder that only reads can use this view and skip the per-call dataset
/// clone. It exposes the same accessors.
pub struct PixelDataRef<'a> {
    dataset: &'a Dataset,
    kind: PixelDataKind,
}

impl<'a> PixelData<'a> {
    /// Chooses the storage kind for a dataset that is about to receive pixel
    /// data, with the standard `OB` VR for encapsulated data.
    pub fn create_new(ds: &'a mut Dataset) -> Result<Self, Error> {
        Self::create_new_with_vr_mode(ds, PixelDataVrMode::Standard)
    }

    /// Chooses the storage kind and the encapsulated VR policy.
    ///
    /// The encapsulated VR is resolved here, once, and never re-decided by
    /// `add_frame`; codecs only append fragments (fo-dicom
    /// `DicomPixelData.CreateNew`, go-dicom `buildFragmentSequence`).
    pub fn create_new_with_vr_mode(
        ds: &'a mut Dataset,
        mode: PixelDataVrMode,
    ) -> Result<Self, Error> {
        let syntax = ds.transfer_syntax();
        let bits = ds.get_or(BITS_ALLOCATED, 8u16);
        let kind = if syntax.is_encapsulated() {
            if bits > 16 {
                return Err(pixel_err(
                    "encapsulated pixel data supports at most 16 bits allocated",
                ));
            }
            PixelDataKind::Encapsulated
        } else if matches!(bits, 16 | 32 | 64) {
            PixelDataKind::OtherWord
        } else if !syntax.is_explicit_vr() {
            // PS3.5 §8.2: native Pixel Data is OB only when the transfer syntax
            // carries an explicit VR and Bits Allocated <= 8. Under Implicit VR
            // the element must be OW even for 8-bit samples.
            PixelDataKind::OtherWord
        } else {
            PixelDataKind::OtherByte
        };
        Ok(PixelData {
            dataset: ds,
            kind,
            vr_mode: mode,
            encapsulated_vr: resolve_encapsulated_vr(mode, bits),
        })
    }

    /// Binds to an existing pixel data element, dispatching on its kind.
    ///
    /// An existing fragment sequence keeps its own VR, whatever the default
    /// mode: a file read as `OW` must be written back as `OW` (round-trip
    /// fidelity). The parser is deliberately tolerant of either VR.
    pub fn from_dataset(ds: &'a mut Dataset) -> Result<Self, Error> {
        let kind = kind_of(ds)?;
        let vr_mode = PixelDataVrMode::default();
        let encapsulated_vr = match ds.item(&PIXEL_DATA) {
            Some(DicomItem::Fragments(fragments)) => fragments.vr(),
            _ => resolve_encapsulated_vr(vr_mode, ds.get_or(BITS_ALLOCATED, 8u16)),
        };
        Ok(PixelData {
            dataset: ds,
            kind,
            vr_mode,
            encapsulated_vr,
        })
    }

    /// Mutable view of the backing dataset, for codecs that adjust allocation
    /// or syntax before writing.
    pub fn dataset_mut(&mut self) -> &mut Dataset {
        self.dataset
    }

    /// Re-reads the storage kind after a codec changed allocation or syntax
    /// through `dataset_mut`. An existing fragment sequence keeps its VR; a
    /// new one takes the VR resolved at creation.
    fn refresh_kind(&mut self) -> Result<(), Error> {
        let next = PixelData::create_new_with_vr_mode(self.dataset, self.vr_mode)?;
        let (kind, vr) = (next.kind, next.encapsulated_vr);
        self.kind = kind;
        if !matches!(
            self.dataset.item(&PIXEL_DATA),
            Some(DicomItem::Fragments(_))
        ) {
            self.encapsulated_vr = vr;
        }
        Ok(())
    }

    /// Appends a frame, returning its index.
    ///
    /// Encapsulated fragments are padded individually. Native frames are
    /// concatenated with no per-frame padding: only the whole Pixel Data value
    /// is kept to an even length, and a pad left by the previous append is
    /// dropped first (review #4).
    pub fn add_frame(&mut self, data: impl AsRef<[u8]>) -> Result<u32, Error> {
        // A codec may update allocation through dataset_mut before writing.
        self.refresh_kind()?;
        // the index comes from the frames actually stored, not from
        // `(0028,0008)`, which reads as 1 when absent
        let index = self.stored_frame_count();
        match self.kind {
            PixelDataKind::Encapsulated => {
                let mut bytes = data.as_ref().to_vec();
                if bytes.len() % 2 == 1 {
                    bytes.push(0);
                }
                let vr = self.encapsulated_vr;
                let buffer: SharedBuffer = Arc::new(MemoryBuffer::from(bytes));
                self.append_encapsulated(buffer, vr)?;
                self.bump_frame_count(index + 1);
                Ok(index)
            }
            _ => {
                let vr = match self.kind {
                    PixelDataKind::OtherWord => Vr::Ow,
                    _ => Vr::Ob,
                };
                let bytes = data.as_ref();
                if self.bits_allocated()? == 1 {
                    self.append_native_bits(bytes, index, vr)?;
                } else {
                    let buffer: SharedBuffer = Arc::new(MemoryBuffer::from(bytes.to_vec()));
                    self.append_native_parts(buffer, index, vr)?;
                }
                self.bump_frame_count(index + 1);
                Ok(index)
            }
        }
    }

    /// The native Pixel Data value, when the element holds bytes.
    fn native_value(&self) -> Option<SharedBuffer> {
        match self.dataset.item(&PIXEL_DATA) {
            Some(DicomItem::Element(e)) => e.value().as_buffer().cloned(),
            _ => None,
        }
    }

    /// The frames already stored, truncated to `keep` bytes, as buffer parts.
    ///
    /// `index * frame_size` data bytes are stored, plus at most one trailing pad
    /// from the previous append; truncating to the natural frame boundary drops
    /// that pad (review #4). The kept bytes stay a zero-copy range view, so an
    /// append never copies the value accumulated so far.
    fn stored_native_prefix(&self, keep: u64) -> (Vec<SharedBuffer>, u64) {
        let mut parts: Vec<SharedBuffer> = Vec::with_capacity(2);
        let Some(old) = self.native_value() else {
            return (parts, 0);
        };
        let kept = old.size().min(keep);
        if kept > 0 {
            if kept == old.size() {
                parts.push(old);
            } else {
                parts.push(Arc::new(RangeBuffer::new(old, 0, kept)));
            }
        }
        (parts, kept)
    }

    /// Inserts native Pixel Data as one composite value over `parts`.
    fn insert_native_parts(&mut self, parts: Vec<SharedBuffer>, vr: Vr) {
        self.dataset.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                vr,
                Arc::new(CompositeBuffer::new(parts)),
            ),
        ));
    }

    /// Appends one evenly sized native frame as another part of the value.
    ///
    /// fo-dicom's `OtherBytePixelData`/`OtherWordPixelData.AddFrame` append to the
    /// element's composite and keep at most one trailing pad byte, so storing `n`
    /// frames costs O(n) bytes instead of re-copying the value on every append.
    fn append_native_parts(
        &mut self,
        frame: SharedBuffer,
        index: u32,
        vr: Vr,
    ) -> Result<(), Error> {
        // `index * frame_size` data bytes are stored, plus at most one trailing
        // pad from the previous append; that pad is not part of the frames.
        let natural = if index == 0 {
            0
        } else {
            (index as u64).saturating_mul(self.uncompressed_frame_size()?)
        };
        let (mut parts, mut total) = self.stored_native_prefix(natural);
        total += frame.size();
        parts.push(frame);
        if total % 2 == 1 {
            parts.push(Arc::new(MemoryBuffer::from(vec![0u8])));
        }
        self.insert_native_parts(parts, vr);
        Ok(())
    }

    /// Appends one 1-bit native frame without copying the value already stored.
    ///
    /// PS3.5 §8.1.1 Note 2: 1-bit native frames are bit-continuous, so frame
    /// `index` starts at bit `index * rows * cols * samples` and may share a
    /// byte with its neighbours. Only that shared boundary byte is rebuilt; the
    /// frames already stored stay zero-copy parts of the composite value.
    fn append_native_bits(&mut self, src: &[u8], index: u32, vr: Vr) -> Result<(), Error> {
        let frame_bits = (self.width() as usize)
            .checked_mul(self.height() as usize)
            .and_then(|pixels| pixels.checked_mul(self.samples_per_pixel() as usize))
            .ok_or_else(|| pixel_err(format!("frame {index} pixel count overflows")))?;
        let start_bit = (index as usize)
            .checked_mul(frame_bits)
            .ok_or_else(|| pixel_err(format!("frame {index} bit offset overflows")))?;
        let shift = start_bit % 8;
        let prefix = (start_bit / 8) as u64;
        // The byte this frame starts in may hold the previous frame's tail bits;
        // they must survive (PS3.5 §8.1.1 Note 2).
        let boundary = if shift == 0 {
            0
        } else {
            match self.native_value() {
                Some(old) if prefix < old.size() => {
                    let mut byte = [0u8; 1];
                    old.get_byte_range(prefix, &mut byte)
                        .map_err(|e| pixel_err(format!("pixel data read failed: {e}")))?;
                    byte[0]
                }
                _ => 0,
            }
        };
        let (mut parts, mut total) = self.stored_native_prefix(prefix);
        if total < prefix {
            // A value shorter than the frame offset implies is zero-filled, as
            // the previous whole-value rewrite did.
            let zeros = (prefix - total) as usize;
            parts.push(Arc::new(MemoryBuffer::from(vec![0u8; zeros])));
            total = prefix;
        }
        let frame_bytes = frame_bits.div_ceil(8);
        if shift == 0 {
            let mut frame = vec![0u8; frame_bytes];
            let copied = src.len().min(frame_bytes);
            frame[..copied].copy_from_slice(&src[..copied]);
            if !frame_bits.is_multiple_of(8) {
                frame[frame_bytes - 1] &= (1 << (frame_bits % 8)) - 1;
            }
            parts.push(Arc::new(MemoryBuffer::from(frame)));
            total += frame_bytes as u64;
        } else {
            let merged_len = (shift + frame_bits).div_ceil(8);
            let mut merged = vec![0u8; merged_len];
            // Ignore padding in both the stored tail and the incoming frame.
            merged[0] = boundary & ((1 << shift) - 1);
            for (i, &byte) in src.iter().take(frame_bytes).enumerate() {
                merged[i] |= byte << shift;
                if let Some(next) = merged.get_mut(i + 1) {
                    *next = byte >> (8 - shift);
                }
            }
            let tail = (shift + frame_bits) % 8;
            if tail != 0 {
                merged[merged_len - 1] &= (1 << tail) - 1;
            }
            parts.push(Arc::new(MemoryBuffer::from(merged)));
            total += merged_len as u64;
        }
        if total % 2 == 1 {
            parts.push(Arc::new(MemoryBuffer::from(vec![0u8])));
        }
        self.insert_native_parts(parts, vr);
        Ok(())
    }

    /// Appends an owned frame buffer, taking it over without copying when the
    /// element is still empty (and the frame is evenly sized, as DICOM requires).
    /// This is the zero-copy path for transcoding, where frames are already
    /// shared windows over the source (PIX-02).
    pub fn add_frame_buffer(&mut self, frame: SharedBuffer) -> Result<u32, Error> {
        self.refresh_kind()?;
        if !frame.size().is_multiple_of(2) {
            // odd frames need padding, which `add_frame` handles by copying
            return self.add_frame(frame.data()?);
        }
        let index = self.stored_frame_count();
        match self.kind {
            PixelDataKind::Encapsulated => {
                let vr = self.encapsulated_vr;
                self.append_encapsulated(frame, vr)?;
                self.bump_frame_count(index + 1);
                Ok(index)
            }
            _ => {
                let vr = match self.kind {
                    PixelDataKind::OtherWord => Vr::Ow,
                    _ => Vr::Ob,
                };
                if self.dataset.item(&PIXEL_DATA).is_none() {
                    self.dataset.insert_or_update(DicomItem::Element(
                        crate::model::element::DicomElement::new_bytes(PIXEL_DATA, vr, frame),
                    ));
                } else if self.bits_allocated()? != 1 {
                    self.append_native_parts(frame, index, vr)?;
                } else {
                    // 1-bit native frames are bit-continuous
                    self.append_native_bits(frame.data()?.as_ref(), index, vr)?;
                }
                self.bump_frame_count(index + 1);
                Ok(index)
            }
        }
    }

    /// Appends one fragment to the encapsulated element, keeping the frames
    /// already stored.
    ///
    /// Previously every append replaced the whole fragment sequence, so only the
    /// last added frame survived (masked by the old single-fragment shortcut).
    fn append_encapsulated(&mut self, frame: SharedBuffer, vr: Vr) -> Result<(), Error> {
        match self.dataset.remove(PIXEL_DATA) {
            Some(DicomItem::Fragments(mut fragments)) => {
                fragments.push_fragment(frame);
                self.dataset
                    .insert_or_update(DicomItem::Fragments(fragments));
                Ok(())
            }
            Some(other) => {
                self.dataset.insert_or_update(other);
                Err(pixel_err(
                    "encapsulated pixel data element is not a fragment sequence",
                ))
            }
            None => {
                let fragments = self.dataset.insert_fragments(PIXEL_DATA, vr);
                fragments.push_fragment(frame);
                Ok(())
            }
        }
    }

    /// Sets `(0028,0008)` when there is more than one frame.
    fn bump_frame_count(&mut self, frames: u32) {
        if frames > 1 {
            self.dataset
                .insert_str(NUMBER_OF_FRAMES, Vr::Is, frames.to_string());
        } else {
            self.dataset.remove(NUMBER_OF_FRAMES);
        }
    }

    /// Replaces the pixel data with an empty element of the current kind.
    pub fn clear(&mut self) {
        match self.kind {
            PixelDataKind::Encapsulated => {
                self.dataset.remove(PIXEL_DATA);
            }
            PixelDataKind::OtherWord => {
                self.dataset.insert_or_update(DicomItem::Element(
                    crate::model::element::DicomElement::new_empty(PIXEL_DATA, Vr::Ow),
                ));
            }
            PixelDataKind::OtherByte => {
                self.dataset.insert_or_update(DicomItem::Element(
                    crate::model::element::DicomElement::new_empty(PIXEL_DATA, Vr::Ob),
                ));
            }
        }
        self.dataset.remove(NUMBER_OF_FRAMES);
    }

    pixel_read_methods!();
}

impl<'a> PixelDataRef<'a> {
    /// Binds to an existing pixel data element through a shared borrow.
    pub fn from_dataset(ds: &'a Dataset) -> Result<Self, Error> {
        Ok(PixelDataRef {
            dataset: ds,
            kind: kind_of(ds)?,
        })
    }

    pixel_read_methods!();
}

impl DicomItem {
    /// The element's byte buffer, if it holds one.
    fn as_element_buffer(&self) -> Option<&SharedBuffer> {
        match self {
            DicomItem::Element(e) => e.value().as_buffer(),
            _ => None,
        }
    }
}
/// Storage kind implied by the dataset's existing pixel element and syntax.
fn kind_of(ds: &Dataset) -> Result<PixelDataKind, Error> {
    match ds.item(&PIXEL_DATA) {
        Some(DicomItem::Fragments(_)) => Ok(PixelDataKind::Encapsulated),
        Some(DicomItem::Element(e)) => match e.vr() {
            Vr::Ow => Ok(PixelDataKind::OtherWord),
            Vr::Ob => Ok(PixelDataKind::OtherByte),
            other => Err(pixel_err(format!("pixel data has unsupported VR {other}"))),
        },
        Some(DicomItem::Sequence(_)) => Err(pixel_err("pixel data is a sequence")),
        None => {
            // no element yet: pick the kind the syntax implies
            if ds.transfer_syntax().is_encapsulated() {
                Ok(PixelDataKind::Encapsulated)
            } else if matches!(ds.get_or(BITS_ALLOCATED, 8u16), 16 | 32 | 64) {
                Ok(PixelDataKind::OtherWord)
            } else {
                Ok(PixelDataKind::OtherByte)
            }
        }
    }
}
pub(crate) fn pixel_err(message: impl Into<String>) -> Error {
    Error::Imaging(ImagingError(message.into()))
}

/// Ensures `(7FE0,0010)` exists with a VR matching the kind.
pub fn ensure_pixel_element(ds: &mut Dataset, kind: PixelDataKind) -> Result<(), Error> {
    if ds.contains(&PIXEL_DATA) {
        return Ok(());
    }
    match kind {
        PixelDataKind::Encapsulated => {
            // Encapsulated Pixel Data is a fragment sequence, never a native
            // byte element (PS3.5 §8.2 / PS3.3 C.7.6.3.1.1). Starting it as an
            // `OB` element made `from_dataset` resolve the kind back to
            // OtherByte and write native bytes into an encapsulated dataset.
            ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        }
        PixelDataKind::OtherByte => {
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    PIXEL_DATA,
                    Vr::Ob,
                    EmptyBuffer::shared(),
                ),
            ));
        }
        PixelDataKind::OtherWord => {
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    PIXEL_DATA,
                    Vr::Ow,
                    EmptyBuffer::shared(),
                ),
            ));
        }
    }
    Ok(())
}

/// The fragment buffers without a trailing empty terminator (fo-dicom
/// GH-1586: some encoders end the stream with a zero-length fragment).
fn trimmed_fragments(f: &DicomFragmentSequence) -> &[SharedBuffer] {
    let all = f.fragments();
    let len = all
        .iter()
        .rposition(|b| b.size() > 0)
        .map_or(0, |last| last + 1);
    &all[..len]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::element::DicomElement;
    use crate::model::transfer_syntax::syntaxes;

    fn mono_dataset(width: u32, height: u32, bits: u16, frames: u32) -> Dataset {
        let mut ds = Dataset::new();
        // a real image instance always names its SOP class; the file meta group
        // is built from it (review #8)
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6.7");
        ds.insert_value(ROWS, height);
        ds.insert_value(COLUMNS, width);
        ds.insert_value(BITS_ALLOCATED, bits);
        ds.insert_value(BITS_STORED, bits);
        ds.insert_value(HIGH_BIT, bits - 1);
        ds.insert_value(SAMPLES_PER_PIXEL, 1u16);
        ds.insert_value(PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        if frames > 1 {
            ds.insert_str(NUMBER_OF_FRAMES, Vr::Is, frames.to_string());
        }
        ds
    }

    fn stored_pixel_bytes(ds: &Dataset) -> Vec<u8> {
        match ds.item(&PIXEL_DATA) {
            Some(DicomItem::Element(e)) => e
                .value()
                .as_buffer()
                .and_then(|buffer| buffer.data().ok().map(|data| data.to_vec()))
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn create_new_picks_the_storage_kind() {
        let mut ds = mono_dataset(2, 2, 8, 1);
        assert_eq!(
            PixelData::create_new(&mut ds).unwrap().kind(),
            PixelDataKind::OtherByte
        );
        let mut ds = mono_dataset(2, 2, 16, 1);
        assert_eq!(
            PixelData::create_new(&mut ds).unwrap().kind(),
            PixelDataKind::OtherWord
        );
        let mut ds = mono_dataset(2, 2, 16, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        assert_eq!(
            PixelData::create_new(&mut ds).unwrap().kind(),
            PixelDataKind::Encapsulated
        );

        // encapsulated above 16 bits is rejected
        let mut ds = mono_dataset(2, 2, 32, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        assert!(PixelData::create_new(&mut ds).is_err());
    }

    #[test]
    fn frame_size_for_monochrome() {
        let mut ds = mono_dataset(4, 3, 8, 1);
        assert_eq!(
            PixelData::from_dataset(&mut ds)
                .unwrap()
                .uncompressed_frame_size()
                .unwrap(),
            12
        );
        let mut ds = mono_dataset(4, 3, 16, 1);
        assert_eq!(
            PixelData::from_dataset(&mut ds)
                .unwrap()
                .uncompressed_frame_size()
                .unwrap(),
            24
        );
        // single-bit samples pack continuously (LSB first), so only the whole
        // frame rounds up to a byte, not each row
        let mut ds = mono_dataset(9, 2, 1, 1);
        assert_eq!(
            PixelData::from_dataset(&mut ds)
                .unwrap()
                .uncompressed_frame_size()
                .unwrap(),
            3
        );
        let mut ds = mono_dataset(1, 9, 1, 1);
        assert_eq!(
            PixelData::from_dataset(&mut ds)
                .unwrap()
                .uncompressed_frame_size()
                .unwrap(),
            2
        );
    }

    #[test]
    fn frame_size_for_rgb_and_subsampled_ybr() {
        let mut ds = mono_dataset(4, 4, 8, 1);
        ds.insert_value(SAMPLES_PER_PIXEL, 3u16);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "RGB");
        assert_eq!(
            PixelData::from_dataset(&mut ds)
                .unwrap()
                .uncompressed_frame_size()
                .unwrap(),
            48
        );

        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "YBR_FULL_422");
        let size = PixelData::from_dataset(&mut ds)
            .unwrap()
            .uncompressed_frame_size()
            .unwrap();
        // 4:2:2: 16 luma + 2 * 8 chroma
        assert_eq!(size, 32);
    }

    #[test]
    fn frame_size_for_420_uses_ceil_rows_and_columns() {
        // PR-09: an odd height keeps ceil(rows/2) chroma rows.
        let mut ds = mono_dataset(3, 3, 8, 1);
        ds.insert_value(SAMPLES_PER_PIXEL, 3u16);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "YBR_PARTIAL_420");
        // columns padded to 4: luma 4*3 = 12, chroma 2*2 = 4 each -> 20.
        assert_eq!(
            PixelData::from_dataset(&mut ds)
                .unwrap()
                .uncompressed_frame_size()
                .unwrap(),
            20
        );

        // 4:2:2 on the same odd geometry is Rows*Columns*2 bytes = 18; the
        // standard formula does not round Columns up (PS3.3 C.7.6.3.1.2 Note 2).
        let mut ds = mono_dataset(3, 3, 8, 1);
        ds.insert_value(SAMPLES_PER_PIXEL, 3u16);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "YBR_FULL_422");
        assert_eq!(
            PixelData::from_dataset(&mut ds)
                .unwrap()
                .uncompressed_frame_size()
                .unwrap(),
            18
        );
    }

    #[test]
    fn native_frames_are_zero_copy_windows() {
        let mut ds = mono_dataset(2, 2, 8, 2);
        let bytes = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(bytes)),
            ),
        ));
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!(
            pd.get_frame(0).unwrap().data().unwrap().as_ref(),
            &[1, 2, 3, 4]
        );
        assert_eq!(
            pd.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[5, 6, 7, 8]
        );
        assert!(pd.get_frame(2).is_err(), "frame index is range-checked");
    }

    #[test]
    fn native_odd_length_frames_are_not_padded_between() {
        // review #4: two 1x1 8-bit frames are one byte each and must stay
        // contiguous; only the whole Pixel Data value is padded.
        let mut ds = mono_dataset(1, 1, 8, 2);
        {
            let mut pd = PixelData::create_new(&mut ds).unwrap();
            assert_eq!(pd.add_frame([0x11]).unwrap(), 0);
            assert_eq!(pd.add_frame([0x22]).unwrap(), 1);
        }
        let view = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(view.get_frame(0).unwrap().data().unwrap().as_ref(), &[0x11]);
        assert_eq!(
            view.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[0x22],
            "no padding between odd native frames"
        );

        // 3-byte frames: [1,2,3] then [4,5,6] (total even, no trailing pad)
        let mut ds = mono_dataset(3, 1, 8, 2);
        {
            let mut pd = PixelData::create_new(&mut ds).unwrap();
            pd.add_frame([1u8, 2, 3]).unwrap();
            pd.add_frame([4u8, 5, 6]).unwrap();
        }
        let view = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(
            view.get_frame(0).unwrap().data().unwrap().as_ref(),
            &[1, 2, 3]
        );
        assert_eq!(
            view.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[4, 5, 6]
        );
    }

    #[test]
    fn single_bit_frames_are_bit_continuous() {
        // PS3.5 §8.1.1 Note 2: 1-bit native frames are not padded, so the next
        // frame starts at the next bit, not at the next byte. Two 1x1 frames
        // therefore share one byte; frame 1 starts at bit 1.
        let mut ds = mono_dataset(1, 1, 1, 2);
        {
            let mut pd = PixelData::create_new(&mut ds).unwrap();
            pd.add_frame([0x01]).unwrap();
            pd.add_frame([0x00]).unwrap();
        }
        let stored = match ds.item(&PIXEL_DATA) {
            Some(DicomItem::Element(e)) => e.value().as_buffer().map(|b| b.size()).unwrap_or(0),
            _ => 0,
        };
        // one data byte, plus the even-length pad of the Value Field
        assert_eq!(stored, 2, "1-bit frames share a byte");
        let view = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(view.get_frame(0).unwrap().data().unwrap().as_ref(), &[0x01]);
        assert_eq!(view.get_frame(1).unwrap().data().unwrap().as_ref(), &[0x00]);

        // 3x1: frame 0 is bits 0..3, frame 1 bits 3..6 of the same byte.
        let mut ds = mono_dataset(3, 1, 1, 2);
        {
            let mut pd = PixelData::create_new(&mut ds).unwrap();
            pd.add_frame([0b0000_0101]).unwrap();
            pd.add_frame([0b0000_0110]).unwrap();
        }
        let view = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(
            view.get_frame(0).unwrap().data().unwrap().as_ref(),
            &[0b0000_0101]
        );
        // the frame is re-aligned to bit 0 when it starts mid-byte
        assert_eq!(
            view.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[0b0000_0110]
        );
    }

    #[test]
    fn single_bit_appends_pack_three_frames_bit_continuously() {
        // 5 pixels per frame is not a multiple of 8, so all three frames share
        // bytes. Concatenated LSB-first by hand:
        //   f0 = 1 0 1 0 0, f1 = 1 1 0 0 0, f2 = 1 0 0 1 0
        //   bits 0..8  -> 0b0110_0101; bits 8..15 -> 0b0010_0100
        let frames = [0b0000_0101u8, 0b0000_0011, 0b0000_1001];
        let mut ds = mono_dataset(5, 1, 1, 1);
        {
            let mut pd = PixelData::create_new(&mut ds).unwrap();
            for (index, frame) in frames.iter().enumerate() {
                assert_eq!(pd.add_frame([*frame]).unwrap() as usize, index);
            }
        }
        assert_eq!(
            stored_pixel_bytes(&ds),
            vec![0b0110_0101, 0b0010_0100],
            "three bit-continuous 5-bit frames pack into two bytes"
        );
        let view = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(view.number_of_frames(), 3);
        for (index, frame) in frames.iter().enumerate() {
            assert_eq!(
                view.get_frame(index as u32)
                    .unwrap()
                    .data()
                    .unwrap()
                    .as_ref(),
                &[*frame],
                "frame {index} re-aligns to its own bits"
            );
        }
    }

    #[test]
    fn odd_length_eight_bit_appends_keep_only_the_final_pad() {
        // 5x5 8-bit frames are 25 bytes each: odd, so frames stay contiguous and
        // only the whole Pixel Data value is padded (docs, review #4).
        let frames: Vec<Vec<u8>> = (0..3u8)
            .map(|frame| (0..25u8).map(|i| frame * 25 + i).collect())
            .collect();
        let mut ds = mono_dataset(5, 5, 8, 1);
        {
            let mut pd = PixelData::create_new(&mut ds).unwrap();
            for (index, frame) in frames.iter().enumerate() {
                assert_eq!(pd.add_frame(frame).unwrap() as usize, index);
            }
        }
        let expected: Vec<u8> = frames.concat();
        let stored = stored_pixel_bytes(&ds);
        assert_eq!(
            &stored[..expected.len()],
            expected.as_slice(),
            "25-byte frames are concatenated with no padding between them"
        );
        assert_eq!(stored.len(), expected.len() + 1, "only the value is padded");
        assert_eq!(stored[expected.len()], 0);
        let view = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(view.number_of_frames(), 3);
        for (index, frame) in frames.iter().enumerate() {
            assert_eq!(
                view.get_frame(index as u32)
                    .unwrap()
                    .data()
                    .unwrap()
                    .as_ref(),
                frame.as_slice(),
                "frame {index} starts at its own offset"
            );
        }
    }

    #[test]
    fn big_endian_pixels_survive_a_file_round_trip_without_a_second_swap() {
        // review #3: the reader normalises binary VRs to host order, so
        // get_frame must not re-apply the file's big-endian byte order.
        let mut ds = mono_dataset(1, 1, 16, 1);
        ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
        PixelData::create_new(&mut ds)
            .unwrap()
            .add_frame(0x0102u16.to_ne_bytes())
            .unwrap();
        let bytes = crate::io::file::DicomFile::from_dataset(ds)
            .to_bytes(&crate::io::writer::WriteOptions::default())
            .unwrap();
        let back = crate::io::file::DicomFile::from_bytes(
            &bytes,
            &crate::io::file::ReadOptions::default(),
        )
        .unwrap();
        let frame = PixelDataRef::from_dataset(&back.dataset)
            .unwrap()
            .get_frame(0)
            .unwrap();
        assert_eq!(
            frame.data().unwrap().as_ref(),
            &0x0102u16.to_ne_bytes(),
            "host-order 0x0102 once, not swapped twice"
        );
    }

    #[test]
    fn short_pixel_data_is_reported() {
        let mut ds = mono_dataset(4, 4, 8, 1);
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![0u8; 4])),
            ),
        ));
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert!(
            pd.get_frame(0).is_err(),
            "declared frame does not fit the buffer"
        );
    }

    #[test]
    fn single_fragment_is_the_whole_data() {
        let mut ds = mono_dataset(2, 2, 8, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![9u8, 9, 9, 9])));
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!(
            pd.get_frame(0).unwrap().data().unwrap().as_ref(),
            &[9, 9, 9, 9]
        );
    }

    #[test]
    fn a_single_frame_split_across_fragments_is_composited() {
        let mut ds = mono_dataset(1, 1, 8, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 2])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![3u8, 4])));
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!(
            pd.get_frame(0).unwrap().data().unwrap().as_ref(),
            &[1, 2, 3, 4],
            "all fragments of a single-frame image are concatenated"
        );
    }

    #[test]
    fn trailing_empty_fragments_are_ignored() {
        // GH-1586: a zero-length trailing fragment is a terminator.
        let mut ds = mono_dataset(1, 1, 8, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 1])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![2u8, 2])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(Vec::new())));
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!(pd.get_frame(0).unwrap().data().unwrap().as_ref(), &[1, 1]);
        assert_eq!(pd.get_frame(1).unwrap().data().unwrap().as_ref(), &[2, 2]);
    }

    #[test]
    fn trailing_empty_fragments_are_ignored_with_an_offset_table() {
        let mut ds = mono_dataset(1, 1, 8, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 1])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![2u8, 2])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![5u8, 6])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(Vec::new())));
        // three data fragments, two frames: the BOT locates them. Item tags sit
        // at 0, 10 and 20; the trailing empty fragment is not part of the data.
        frags.set_offset_table(vec![0, 10]);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        // frame 1 runs to the end of the *trimmed* stream (30)
        assert_eq!(
            pd.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[2, 2, 5, 6]
        );
        assert_eq!(pd.get_frame(0).unwrap().data().unwrap().as_ref(), &[1, 1]);
    }

    #[test]
    fn an_offset_before_the_first_fragment_is_rejected_without_panicking() {
        // FEAT-04: an entry < 8 (and one that is not a fragment boundary) must
        // be a clean error, never a subtraction overflow.
        let mut ds = mono_dataset(1, 1, 8, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 2])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![3u8, 4])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![5u8, 6])));
        frags.set_offset_table(vec![2, 20]);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert!(pd.get_frame(0).is_err(), "offset 2 is not a fragment tag");
        assert_eq!(
            pd.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[5, 6],
            "the later frame is still readable"
        );
    }

    #[test]
    fn an_offset_past_the_fragment_stream_is_rejected() {
        let mut ds = mono_dataset(1, 1, 8, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 2])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![3u8, 4])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![5u8, 6])));
        frags.set_offset_table(vec![0, 100]);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert!(pd.get_frame(0).is_err(), "frame ends past the stream");
    }

    #[test]
    fn one_fragment_per_frame_maps_directly() {
        let mut ds = mono_dataset(1, 1, 8, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 1])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![2u8, 2])));
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!(pd.get_frame(0).unwrap().data().unwrap().as_ref(), &[1, 1]);
        assert_eq!(pd.get_frame(1).unwrap().data().unwrap().as_ref(), &[2, 2]);
    }

    #[test]
    fn offset_table_locates_frames_across_fragments() {
        let mut ds = mono_dataset(1, 1, 8, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        // three fragments, frames are [0..10) and [10..)
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 2])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![3u8, 4])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![5u8, 6])));
        // each item is 8 header bytes + 2 value bytes => offsets 0, 10, 20
        frags.set_offset_table(vec![0, 20]);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        // frame 0 spans fragments 0 and 1
        assert_eq!(
            pd.get_frame(0).unwrap().data().unwrap().as_ref(),
            &[1, 2, 3, 4],
            "frame spans fragments"
        );
        assert_eq!(pd.get_frame(1).unwrap().data().unwrap().as_ref(), &[5, 6]);
    }

    #[test]
    fn missing_offset_table_with_mismatched_fragments_errors() {
        let mut ds = mono_dataset(1, 1, 8, 5);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let frags = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 1])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![2u8, 2])));
        frags.set_offset_table(Vec::new());
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert!(pd.get_frame(0).is_err(), "no rule can locate the frame");
    }

    #[test]
    fn add_frame_grows_native_and_encapsulated_data() {
        // 2x2 at 8 bits is 4 bytes per frame
        let mut ds = mono_dataset(2, 2, 8, 1);
        {
            let mut pd = PixelData::from_dataset(&mut ds).unwrap();
            assert_eq!(pd.add_frame([1u8, 2, 3, 4]).unwrap(), 0);
            assert_eq!(pd.add_frame([5u8, 6, 7, 8]).unwrap(), 1);
            assert_eq!(pd.number_of_frames(), 2);
            assert_eq!(
                pd.get_frame(1).unwrap().data().unwrap().as_ref(),
                &[5, 6, 7, 8]
            );
        }

        let mut ds = mono_dataset(1, 1, 8, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let mut pd = PixelData::from_dataset(&mut ds).unwrap();
        pd.add_frame([7u8, 8]).unwrap();
        pd.add_frame([9u8, 9]).unwrap();
        assert_eq!(pd.get_frame(1).unwrap().data().unwrap().as_ref(), &[9, 9]);
    }

    #[test]
    fn add_frame_buffer_takes_over_even_frames_and_pads_odd_ones() {
        // first even frame is stored directly, later frames append by copy
        let mut ds = mono_dataset(2, 2, 8, 1);
        {
            let mut pd = PixelData::from_dataset(&mut ds).unwrap();
            let first: SharedBuffer = Arc::new(MemoryBuffer::from(vec![1u8, 2, 3, 4]));
            assert_eq!(pd.add_frame_buffer(first).unwrap(), 0);
            let second: SharedBuffer = Arc::new(MemoryBuffer::from(vec![5u8, 6, 7, 8]));
            assert_eq!(pd.add_frame_buffer(second).unwrap(), 1);
            assert_eq!(pd.number_of_frames(), 2);
            assert_eq!(
                pd.get_frame(1).unwrap().data().unwrap().as_ref(),
                &[5, 6, 7, 8]
            );
        }

        // an odd frame cannot be stored verbatim and falls back to padding
        let mut ds = mono_dataset(2, 2, 8, 1);
        let mut pd = PixelData::from_dataset(&mut ds).unwrap();
        let odd: SharedBuffer = Arc::new(MemoryBuffer::from(vec![5u8, 6, 7]));
        assert_eq!(pd.add_frame_buffer(odd).unwrap(), 0);
        assert_eq!(
            pd.get_frame(0).unwrap().data().unwrap().as_ref(),
            &[5, 6, 7, 0]
        );
    }

    #[test]
    fn pixel_data_ref_reads_the_same_frame_without_a_mutable_borrow() {
        let mut ds = mono_dataset(2, 1, 8, 1);
        {
            let mut pd = PixelData::from_dataset(&mut ds).unwrap();
            pd.add_frame([1u8, 2]).unwrap();
            pd.add_frame([3u8, 4]).unwrap();
        }
        let view = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(view.width(), 2);
        assert_eq!(view.number_of_frames(), 2);
        assert_eq!(view.get_frame(1).unwrap().data().unwrap().as_ref(), &[3, 4]);
    }

    #[test]
    fn palette_lut_expands_8_bit_entries() {
        let mut ds = mono_dataset(4, 1, 8, 1);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "PALETTE COLOR");
        // descriptor: 3 entries, first mapped 0, 8 bits
        for (desc_tag, data_tag, values) in [
            (RED_DESCRIPTOR, RED_DATA, [0u8, 100, 200]),
            (GREEN_DESCRIPTOR, GREEN_DATA, [10u8, 110, 210]),
            (BLUE_DESCRIPTOR, BLUE_DATA, [20u8, 120, 220]),
        ] {
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    desc_tag,
                    Vr::Us,
                    Arc::new(MemoryBuffer::from(vec![3u8, 0, 0, 0, 8, 0])),
                ),
            ));
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    data_tag,
                    Vr::Ow,
                    Arc::new(MemoryBuffer::from(values.to_vec())),
                ),
            ));
        }
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        let lut = pd.palette_color_lut().expect("palette LUT");
        assert_eq!(lut.len(), 3);
        assert_eq!(lut[1], Color32::new(100, 110, 120));
    }

    #[test]
    fn a_16_bit_allocated_palette_keeps_the_high_byte() {
        // 3 entries, 8 bits each, but stored as 16-bit words (little-endian):
        // the high byte is the entry value (fo-dicom truncation rule).
        let mut ds = mono_dataset(3, 1, 8, 1);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "PALETTE COLOR");
        let us = |vals: &[u16]| {
            let mut b = Vec::new();
            for &v in vals {
                b.extend_from_slice(&v.to_ne_bytes());
            }
            Arc::new(MemoryBuffer::from(b)) as SharedBuffer
        };
        // 16-bit-allocated words whose high byte is the intended 8-bit value
        let words = |vals: [u16; 3]| {
            let mut b = Vec::new();
            for &v in &vals {
                // low byte = 0xEE filler, high byte = value
                let word = ((v) << 8) | 0x00EE;
                b.extend_from_slice(&word.to_ne_bytes());
            }
            Arc::new(MemoryBuffer::from(b)) as SharedBuffer
        };
        for (d, t, v) in [
            (RED_DESCRIPTOR, RED_DATA, [50u16, 100, 150]),
            (GREEN_DESCRIPTOR, GREEN_DATA, [60u16, 110, 160]),
            (BLUE_DESCRIPTOR, BLUE_DATA, [70u16, 120, 170]),
        ] {
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(d, Vr::Us, us(&[3, 0, 16])),
            ));
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(t, Vr::Ow, words(v)),
            ));
        }
        let palette = PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut()
            .unwrap();
        assert_eq!(palette.len(), 3);
        assert_eq!(
            (palette[1].r, palette[1].g, palette[1].b),
            (100, 110, 120),
            "high byte is the entry value"
        );
    }

    #[test]
    fn palette_lut_is_none_for_other_interpretations() {
        let mut ds = mono_dataset(4, 1, 8, 1);
        assert!(PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut()
            .is_none());
    }

    #[test]
    fn unsupported_bits_allocated_is_rejected() {
        let mut ds = mono_dataset(2, 2, 12, 1);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert!(pd.bits_allocated().is_err());
    }

    #[test]
    fn a_six_byte_palette_descriptor_is_read_correctly() {
        // 3-US descriptor [count=3, first=0, bits=8] is exactly 6 bytes;
        // the old code rejected it (needed >=8) and misread the fields.
        let mut ds = mono_dataset(3, 1, 8, 1);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "PALETTE COLOR");
        let us = |vals: &[u16]| {
            let mut b = Vec::new();
            for &v in vals {
                b.extend_from_slice(&v.to_ne_bytes());
            }
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(b)) as SharedBuffer
        };
        let ds8 = |vals: [u8; 3]| {
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vals.to_vec()))
                as SharedBuffer
        };
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(RED_DESCRIPTOR, Vr::Us, us(&[3, 0, 8])),
        ));
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                GREEN_DESCRIPTOR,
                Vr::Us,
                us(&[3, 0, 8]),
            ),
        ));
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(BLUE_DESCRIPTOR, Vr::Us, us(&[3, 0, 8])),
        ));
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(RED_DATA, Vr::Ow, ds8([10, 20, 30])),
        ));
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(GREEN_DATA, Vr::Ow, ds8([1, 2, 3])),
        ));
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(BLUE_DATA, Vr::Ow, ds8([100, 110, 120])),
        ));

        let palette = PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut()
            .unwrap();
        assert_eq!(palette.len(), 3, "the 6-byte descriptor yields 3 entries");
        assert_eq!(
            (palette[2].r, palette[2].g, palette[2].b),
            (30, 3, 120),
            "last entry maps right"
        );
    }

    #[test]
    fn a_zero_entry_palette_descriptor_means_65536() {
        // entries == 0 ⇒ 65536 (PS3.3), verified through the 8-bit path length
        let mut ds = mono_dataset(1, 1, 8, 1);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "PALETTE COLOR");
        let us = |vals: &[u16]| {
            let mut b = Vec::new();
            for &v in vals {
                b.extend_from_slice(&v.to_ne_bytes());
            }
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(b)) as SharedBuffer
        };
        // 65536 one-byte entries
        let big = std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![0u8; 65536]))
            as SharedBuffer;
        for (d, t) in [
            (RED_DESCRIPTOR, RED_DATA),
            (GREEN_DESCRIPTOR, GREEN_DATA),
            (BLUE_DESCRIPTOR, BLUE_DATA),
        ] {
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(d, Vr::Us, us(&[0, 0, 8])),
            ));
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(t, Vr::Ow, big.clone()),
            ));
        }
        let palette = PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut()
            .unwrap();
        assert_eq!(palette.len(), 65536, "zero entries expands to 65536");
    }

    /// A PALETTE COLOR dataset whose three channels share `entries`/`bits` and
    /// per-channel `data` bytes.
    fn palette_dataset(entries: u16, bits: u16, data: &[u8]) -> Dataset {
        let mut ds = mono_dataset(1, 1, 8, 1);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "PALETTE COLOR");
        let mut desc = Vec::new();
        desc.extend_from_slice(&entries.to_ne_bytes());
        desc.extend_from_slice(&0u16.to_ne_bytes());
        desc.extend_from_slice(&bits.to_ne_bytes());
        let desc: SharedBuffer = Arc::new(MemoryBuffer::from(desc));
        let data: SharedBuffer = Arc::new(MemoryBuffer::from(data.to_vec()));
        for (d, t) in [
            (RED_DESCRIPTOR, RED_DATA),
            (GREEN_DESCRIPTOR, GREEN_DATA),
            (BLUE_DESCRIPTOR, BLUE_DATA),
        ] {
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(d, Vr::Us, desc.clone()),
            ));
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(t, Vr::Ow, data.clone()),
            ));
        }
        ds
    }

    #[test]
    fn palette_lut_accepts_exactly_the_descriptor_length() {
        let mut ds = palette_dataset(4, 8, &[10, 20, 30, 40]);
        let lut = PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut_checked()
            .unwrap();
        assert_eq!(lut.len(), 4);
        assert_eq!(
            lut[2],
            Color32::new(30, 30, 30),
            "the third entry of every channel is 30"
        );
    }

    #[test]
    fn palette_lut_rejects_short_data() {
        // descriptor says 4 entries but only 2 bytes are present per channel
        let mut ds = palette_dataset(4, 8, &[10, 20]);
        assert!(PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut_checked()
            .is_err());
    }

    #[test]
    fn palette_lut_accepts_more_entries_than_bits_stored_addresses() {
        // The standard puts no cap on the descriptor count beyond 2^16; entries
        // the indexed input can never reach are legal, just unreachable.
        let data = vec![0u8; 300];
        let mut ds = palette_dataset(300, 8, &data);
        let lut = PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut_checked()
            .expect("300 entries are legal");
        assert_eq!(lut.len(), 300);
    }

    #[test]
    fn palette_lut_accepts_an_odd_entry_count_with_a_padding_byte() {
        // PS3.3 C.7.6.3.1.5 Note: an 8-bit table with an odd entry count stores
        // `count + 1` bytes because the Value Field must have even length.
        let mut ds = palette_dataset(3, 8, &[10, 20, 30, 0]);
        let lut = PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut_checked()
            .expect("odd 8-bit palette");
        assert_eq!(lut.len(), 3);
        assert_eq!(lut[2], Color32::new(30, 30, 30));
    }

    #[test]
    fn palette_descriptor_reads_a_signed_first_mapped_value() {
        let mut ds = palette_dataset(2, 8, &[10, 20]);
        let descriptor = [2u16, (-2i16) as u16, 8]
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect::<Vec<_>>();
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                RED_DESCRIPTOR,
                Vr::Ss,
                Arc::new(MemoryBuffer::from(descriptor)),
            ),
        ));

        let pixel = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!(pixel.palette_first_mapped(), Some(-2));
    }

    #[test]
    fn zero_dimensions_error_instead_of_yielding_an_empty_frame() {
        // a dataset without Rows/Columns must not report a 0-byte frame
        let mut ds = Dataset::new();
        ds.insert_value(BITS_ALLOCATED, 16u16);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ow,
                Arc::new(MemoryBuffer::from(vec![0u8; 8])),
            ),
        ));
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!((pd.width(), pd.height()), (0, 0));
        assert!(
            pd.uncompressed_frame_size().is_err(),
            "zero dimensions are an error"
        );
        assert!(pd.get_frame(0).is_err(), "no silent empty frame");

        // a lone Columns or Rows is equally broken (width known, height 0)
        let mut half = Dataset::new();
        half.insert_value(COLUMNS, 4u32);
        half.insert_value(BITS_ALLOCATED, 16u16);
        half.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        let hp = PixelData::from_dataset(&mut half).unwrap();
        assert_eq!((hp.width(), hp.height()), (4, 0));
        assert!(
            hp.uncompressed_frame_size().is_err(),
            "a missing height is an error, not Ok(0)"
        );
    }

    #[test]
    fn single_bit_zero_dimensions_error_instead_of_an_empty_frame() {
        // The 1-bit fast path bypasses `uncompressed_frame_size`; a zero
        // dimension there must still be an error, never an empty `Ok` frame.
        let mut ds = mono_dataset(0, 0, 1, 1);
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![0u8; 8])),
            ),
        ));
        let view = PixelDataRef::from_dataset(&ds).unwrap();
        assert!(
            view.get_frame(0).is_err(),
            "1-bit zero dimensions must not yield an empty frame"
        );
    }

    #[test]
    fn a_parsed_file_reports_real_dimensions_and_a_full_frame() {
        // Regression for the byte-path geometry bug: a parsed file stores
        // Rows/Columns as US bytes, which used to read back as 0.
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests-data/explicit-le/GH626.dcm"
        );
        let file = crate::io::file::DicomFile::open(path).expect("GH626 opens");
        let mut ds = file.dataset;
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!(
            (pd.width(), pd.height()),
            (256, 256),
            "US geometry reads back"
        );
        let frame = pd.get_frame(0).expect("frame 0 available");
        assert_eq!(
            frame.size(),
            256 * 256 * 2,
            "full 16-bit frame, not an empty window"
        );
    }

    fn native_with_pixels(
        width: u32,
        height: u32,
        bits: u16,
        frames: u32,
        data: Vec<u8>,
    ) -> Dataset {
        let mut ds = mono_dataset(width, height, bits, frames);
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            PIXEL_DATA,
            Vr::Ob,
            Arc::new(MemoryBuffer::from(data)),
        )));
        ds
    }

    #[test]
    fn native_frame_reports_absent_and_non_byte_pixel_data() {
        let mut ds = native_with_pixels(1, 1, 8, 1, vec![1]);
        let mut pd = PixelData::from_dataset(&mut ds).unwrap();
        assert!(pd.get_frame(3).is_err(), "frame index out of range");
        // the element disappears between construction and the read
        pd.dataset_mut().remove(PIXEL_DATA);
        let err = pd.get_frame(0).unwrap_err().to_string();
        assert!(err.contains("no pixel data"), "{err}");

        // a fragment sequence stored under a native kind
        pd.dataset_mut().insert_fragments(PIXEL_DATA, Vr::Ob);
        let err = pd.get_frame(0).unwrap_err().to_string();
        assert!(err.contains("not a byte value"), "{err}");
    }

    #[test]
    fn one_bit_frames_are_checked_against_the_buffer() {
        let mut ds = native_with_pixels(8, 1, 1, 2, vec![0xFF]);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert!(pd.get_frame(0).is_ok());
        let err = pd.get_frame(1).unwrap_err().to_string();
        assert!(err.contains("needs bytes"), "{err}");
    }

    fn encapsulated_with(fragments: &[&'static [u8]], frames: u32) -> Dataset {
        let mut ds = mono_dataset(1, 1, 8, frames);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let seq = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        for f in fragments {
            seq.push_fragment(Arc::new(MemoryBuffer::from(f.to_vec())));
        }
        ds
    }

    #[test]
    fn encapsulated_frame_reports_absent_empty_and_out_of_range_data() {
        // no fragment sequence at all
        let mut ds = mono_dataset(1, 1, 8, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        let err = pd.get_frame(0).unwrap_err().to_string();
        assert!(err.contains("no encapsulated"), "{err}");

        // only a trailing empty terminator
        let mut ds = encapsulated_with(&[&[]], 1);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        let err = pd.get_frame(0).unwrap_err().to_string();
        assert!(err.contains("no fragment bytes"), "{err}");

        // one fragment per frame, index out of range
        let mut ds = encapsulated_with(&[&[1, 2], &[3, 4]], 2);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        let err = pd.get_frame(5).unwrap_err().to_string();
        assert!(err.contains("out of range"), "{err}");
    }

    #[test]
    fn offset_table_errors_are_reported_without_panicking() {
        fn fragment_dataset(sizes: &[usize], table: Vec<u32>, frames: u32) -> Dataset {
            let mut ds = mono_dataset(1, 1, 8, frames);
            ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
            let mut seq = DicomFragmentSequence::new(PIXEL_DATA, Vr::Ob);
            for &size in sizes {
                seq.push_fragment_raw(Arc::new(MemoryBuffer::from(vec![7u8; size])));
            }
            seq.set_offset_table(table);
            ds.insert_or_update(DicomItem::Fragments(seq));
            ds
        }

        // table shorter than the requested frame index
        let mut ds = fragment_dataset(&[2, 2, 2], vec![0, 10, 20], 4);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert!(pd
            .get_frame(3)
            .unwrap_err()
            .to_string()
            .contains("no entry"));

        // odd start offset
        let mut ds = fragment_dataset(&[2, 2, 2], vec![1, 10, 20], 2);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        assert!(pd
            .get_frame(0)
            .unwrap_err()
            .to_string()
            .contains("not even"));

        // non-monotonic table
        let mut ds = fragment_dataset(&[2, 2, 2], vec![10, 0, 20], 2);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        let err = pd.get_frame(0).unwrap_err().to_string();
        assert!(err.contains("not monotonic"), "{err}");

        // an empty range spans no bytes
        let mut ds = fragment_dataset(&[2, 2, 2], vec![0, 0, 30], 2);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        let err = pd.get_frame(0).unwrap_err().to_string();
        assert!(err.contains("spans no fragment bytes"), "{err}");

        // a frame ending inside a fragment is clipped to the fragment data
        let mut ds = fragment_dataset(&[10, 10, 10], vec![0, 14, 28], 2);
        let pd = PixelData::from_dataset(&mut ds).unwrap();
        let frame = pd.get_frame(0).unwrap();
        assert_eq!(frame.data().unwrap().as_ref().len(), 6);
    }

    #[test]
    fn odd_fragment_with_wire_offset_table_round_trips() {
        use crate::io::dataset_builder::parse_dataset_bytes;
        use crate::io::writer::{DicomWriter, WriteOptions};

        let mut bytes = Vec::new();
        // (0028,0008) Number of Frames = "2"
        bytes.extend_from_slice(&0x0028u16.to_le_bytes());
        bytes.extend_from_slice(&0x0008u16.to_le_bytes());
        bytes.extend_from_slice(b"IS");
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(b"2 ");
        // (7FE0,0010) OB undefined length
        bytes.extend_from_slice(&0x7FE0u16.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(b"OB");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // BOT item [0, 11]: item 0 has a declared (odd) length of 3.
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&8u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&11u32.to_le_bytes());
        for fragment in [&[1u8, 2, 3][..], &[4u8, 5, 6, 7][..], &[8u8, 9][..]] {
            bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
            bytes.extend_from_slice(&0xE000u16.to_le_bytes());
            bytes.extend_from_slice(&(fragment.len() as u32).to_le_bytes());
            bytes.extend_from_slice(fragment);
        }
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE0DDu16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());

        let syntax = syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let ds = parse_dataset_bytes(&bytes, &syntax).unwrap();
        let pd = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(
            pd.get_frame(0).unwrap().data().unwrap().as_ref(),
            &[1, 2, 3]
        );
        assert_eq!(
            pd.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[4, 5, 6, 7, 8, 9]
        );

        let mut out = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &syntax, &mut out)
            .unwrap();
        let back = parse_dataset_bytes(&out, &syntax).unwrap();
        let table = match back.item(&PIXEL_DATA).unwrap() {
            DicomItem::Fragments(f) => f.offset_table().to_vec(),
            _ => panic!("fragments"),
        };
        assert_eq!(
            table,
            vec![0, 12],
            "BOT entries are re-based to padded items"
        );
        let pd = PixelDataRef::from_dataset(&back).unwrap();
        // The writer pads the odd fragment to its required even length; the
        // re-based BOT keeps frame 1 aligned with the padded stream.
        assert_eq!(
            pd.get_frame(0).unwrap().data().unwrap().as_ref(),
            &[1, 2, 3, 0]
        );
        assert_eq!(
            pd.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[4, 5, 6, 7, 8, 9]
        );
    }

    #[test]
    fn mutating_odd_fragments_keeps_the_offset_table_aligned() {
        use crate::io::dataset_builder::parse_dataset_bytes;
        use crate::io::writer::{DicomWriter, WriteOptions};

        let fixture = || {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&0x0028u16.to_le_bytes());
            bytes.extend_from_slice(&0x0008u16.to_le_bytes());
            bytes.extend_from_slice(b"IS");
            bytes.extend_from_slice(&2u16.to_le_bytes());
            bytes.extend_from_slice(b"2 ");
            bytes.extend_from_slice(&0x7FE0u16.to_le_bytes());
            bytes.extend_from_slice(&0x0010u16.to_le_bytes());
            bytes.extend_from_slice(b"OB");
            bytes.extend_from_slice(&[0, 0]);
            bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
            bytes.extend_from_slice(&0xE000u16.to_le_bytes());
            bytes.extend_from_slice(&8u32.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&11u32.to_le_bytes());
            for fragment in [&[1u8, 2, 3][..], &[4u8, 5, 6, 7][..], &[8u8, 9][..]] {
                bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
                bytes.extend_from_slice(&0xE000u16.to_le_bytes());
                bytes.extend_from_slice(&(fragment.len() as u32).to_le_bytes());
                bytes.extend_from_slice(fragment);
            }
            bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
            bytes.extend_from_slice(&0xE0DDu16.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            let syntax = syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
            parse_dataset_bytes(&bytes, &syntax).unwrap()
        };

        let syntax = syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let mut ds = fixture();
        let Some(DicomItem::Fragments(mut f)) = ds.remove(&PIXEL_DATA) else {
            panic!("fragments");
        };
        assert_eq!(
            f.offset_table(),
            &[0, 12],
            "parsed offsets use padded items"
        );
        f.push_fragment(Arc::new(MemoryBuffer::from(vec![9u8, 10])));
        assert_eq!(f.offset_table(), &[0, 12, 34]);
        ds.insert_or_update(DicomItem::Fragments(f));
        let pd = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(
            pd.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[4, 5, 6, 7, 8, 9]
        );
        let mut out = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &syntax, &mut out)
            .unwrap();
        let back = parse_dataset_bytes(&out, &syntax).unwrap();
        let pd = PixelDataRef::from_dataset(&back).unwrap();
        assert_eq!(
            pd.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[4, 5, 6, 7, 8, 9]
        );

        let mut ds = fixture();
        let Some(DicomItem::Fragments(mut f)) = ds.remove(&PIXEL_DATA) else {
            panic!("fragments");
        };
        f.set_offset_table(vec![0, 12]);
        ds.insert_or_update(DicomItem::Fragments(f));
        let pd = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(
            pd.get_frame(1).unwrap().data().unwrap().as_ref(),
            &[4, 5, 6, 7, 8, 9]
        );
    }

    #[test]
    fn encapsulated_appends_pad_odd_frames_and_keep_prior_fragments() {
        let mut ds = mono_dataset(1, 1, 16, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let mut pd = PixelData::from_dataset(&mut ds).unwrap();
        // encapsulated data is OB even at 16 bits (PS3.5 §8.2)
        assert_eq!(pd.add_frame([1u8, 2]).unwrap(), 0);
        assert_eq!(pd.add_frame([3u8]).unwrap(), 1, "odd frame is padded");
        let frags = match pd.dataset().item(&PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => f.fragments().len(),
            _ => 0,
        };
        assert_eq!(frags, 2, "both frames kept");
        assert_eq!(
            pd.dataset().item(&PIXEL_DATA).unwrap().vr(),
            Vr::Ob,
            "default standard mode writes OB"
        );
        assert_eq!(pd.get_frame(1).unwrap().size(), 2);

        // an Element under an encapsulated kind is not a fragment sequence
        let mut ds = mono_dataset(1, 1, 8, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let mut pd = PixelData::from_dataset(&mut ds).unwrap();
        pd.dataset_mut()
            .insert_or_update(DicomItem::Element(DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![1])),
            )));
        let err = pd.add_frame([7u8, 8]).unwrap_err().to_string();
        assert!(err.contains("not a fragment sequence"), "{err}");
    }

    #[test]
    fn add_frame_buffer_takes_owned_frames_for_word_and_copy_paths() {
        // fresh native 16-bit element: inserted as OW without copying
        let mut ds = mono_dataset(1, 1, 16, 1);
        let mut pd = PixelData::from_dataset(&mut ds).unwrap();
        let frame: SharedBuffer = Arc::new(MemoryBuffer::from(vec![1u8, 2]));
        assert_eq!(pd.add_frame_buffer(frame).unwrap(), 0);
        assert_eq!(pd.get_frame(0).unwrap().size(), 2);

        // existing native element: appended by copy
        let mut ds = native_with_pixels(2, 1, 8, 1, vec![1, 2, 3, 4]);
        let mut pd = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!(
            pd.add_frame_buffer(Arc::new(MemoryBuffer::from(vec![5u8, 6])))
                .unwrap(),
            1
        );
        assert_eq!(pd.get_frame(1).unwrap().data().unwrap().as_ref(), &[5, 6]);

        // an odd owned frame is delegated to add_frame for padding
        assert_eq!(
            pd.add_frame_buffer(Arc::new(MemoryBuffer::from(vec![7u8])))
                .unwrap(),
            2
        );
    }

    #[test]
    fn clear_and_ensure_cover_every_storage_kind() {
        // native byte and word kinds are replaced by an empty element of the kind
        for (bits, vr) in [(8u16, Vr::Ob), (16u16, Vr::Ow)] {
            let mut ds = mono_dataset(2, 2, bits, 2);
            let mut pd = PixelData::from_dataset(&mut ds).unwrap();
            pd.clear();
            let element = ds.get_element(PIXEL_DATA).unwrap();
            assert_eq!(element.vr(), vr);
            assert!(element.is_empty());
            assert!(!ds.contains(&NUMBER_OF_FRAMES));
        }

        // encapsulated clears by removing the element
        let mut ds = mono_dataset(1, 1, 8, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let mut pd = PixelData::from_dataset(&mut ds).unwrap();
        pd.dataset_mut().insert_fragments(PIXEL_DATA, Vr::Ob);
        pd.clear();
        assert!(!ds.contains(&PIXEL_DATA));

        // ensure creates the element for each kind, and is a no-op when present
        for kind in [
            PixelDataKind::Encapsulated,
            PixelDataKind::OtherByte,
            PixelDataKind::OtherWord,
        ] {
            let mut ds = Dataset::new();
            ensure_pixel_element(&mut ds, kind).unwrap();
            assert!(ds.contains(&PIXEL_DATA));
            guarantee_input_kind(&ds, kind);
            ensure_pixel_element(&mut ds, kind).unwrap();
        }
    }

    fn guarantee_input_kind(ds: &Dataset, kind: PixelDataKind) {
        if kind == PixelDataKind::Encapsulated {
            // encapsulated pixel data is a fragment sequence, not an element
            assert!(matches!(
                ds.item(&PIXEL_DATA),
                Some(crate::model::item::DicomItem::Fragments(_))
            ));
            return;
        }
        let element = ds.get_element(PIXEL_DATA).unwrap();
        let expected = if kind == PixelDataKind::OtherWord {
            Vr::Ow
        } else {
            Vr::Ob
        };
        assert_eq!(element.vr(), expected);
    }

    #[test]
    fn kind_of_rejects_unsupported_element_kinds() {
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            PIXEL_DATA,
            Vr::Un,
            Arc::new(MemoryBuffer::from(vec![1u8])),
        )));
        assert!(PixelData::from_dataset(&mut ds).is_err());

        let mut ds = Dataset::new();
        ds.insert_sequence(PIXEL_DATA);
        let err = match PixelData::from_dataset(&mut ds) {
            Ok(_) => panic!("a pixel data sequence must be rejected"),
            Err(error) => error.to_string(),
        };
        assert!(err.contains("sequence"), "{err}");

        // no element: the bits-allocated width picks byte vs word
        let mut ds = mono_dataset(1, 1, 16, 1);
        assert_eq!(
            PixelData::create_new(&mut ds).unwrap().kind(),
            PixelDataKind::OtherWord
        );
        let mut ds = mono_dataset(1, 1, 8, 1);
        assert_eq!(
            PixelData::create_new(&mut ds).unwrap().kind(),
            PixelDataKind::OtherByte
        );
    }

    #[test]
    fn palette_descriptors_must_agree() {
        // PS3.3 C.7.6.3.1.5: all three descriptors describe the same table. A
        // mismatched first-mapped value used to be silently ignored (and the red
        // one still drove the index), producing a wrong palette.
        let mut ds = palette_dataset(2, 8, &[10, 20]);
        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&2u16.to_ne_bytes());
        descriptor.extend_from_slice(&5u16.to_ne_bytes()); // red says first = 0
        descriptor.extend_from_slice(&8u16.to_ne_bytes());
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            GREEN_DESCRIPTOR,
            Vr::Us,
            Arc::new(MemoryBuffer::from(descriptor)),
        )));
        let error = PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut_checked()
            .expect_err("descriptors disagree");
        assert!(error.to_string().contains("descriptor"), "{error}");

        // an entry-count disagreement is the same defect
        let mut ds = palette_dataset(2, 8, &[10, 20]);
        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&3u16.to_ne_bytes());
        descriptor.extend_from_slice(&0u16.to_ne_bytes());
        descriptor.extend_from_slice(&8u16.to_ne_bytes());
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            BLUE_DESCRIPTOR,
            Vr::Us,
            Arc::new(MemoryBuffer::from(descriptor)),
        )));
        assert!(PixelData::from_dataset(&mut ds)
            .unwrap()
            .palette_color_lut_checked()
            .is_err());

        // matching descriptors still succeed, and the shared first value is used
        let mut ds = palette_dataset(2, 8, &[10, 20]);
        let pixel = PixelData::from_dataset(&mut ds).unwrap();
        assert!(pixel.palette_color_lut_checked().is_ok());
        assert_eq!(pixel.palette_first_mapped(), Some(0));
    }

    #[test]
    fn palette_descriptor_errors_are_reported() {
        // no descriptor: first mapped is absent
        let ds = Dataset::new();
        assert_eq!(
            PixelDataRef::from_dataset(&ds)
                .unwrap()
                .palette_first_mapped(),
            None
        );

        // a short descriptor counts as absent
        let mut ds = Dataset::new();
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "PALETTE COLOR");
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::RED_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
            Vr::Us,
            Arc::new(MemoryBuffer::from(vec![1u8, 2, 3, 4])),
        )));
        let pd = PixelDataRef::from_dataset(&ds).unwrap();
        assert_eq!(pd.palette_first_mapped(), None);
        assert!(pd.palette_color_lut_checked().is_err());

        // a non-8/16 bits-per-entry descriptor is rejected
        let mut ds = Dataset::new();
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "PALETTE COLOR");
        let mut desc = Vec::new();
        desc.extend_from_slice(&2u16.to_ne_bytes());
        desc.extend_from_slice(&0u16.to_ne_bytes());
        desc.extend_from_slice(&12u16.to_ne_bytes());
        for tag in [
            Tag::RED_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
            Tag::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
            Tag::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
        ] {
            ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
                tag,
                Vr::Us,
                Arc::new(MemoryBuffer::from(desc.clone())),
            )));
        }
        let err = PixelDataRef::from_dataset(&ds)
            .unwrap()
            .palette_color_lut_checked()
            .unwrap_err()
            .to_string();
        assert!(err.contains("bits per entry"), "{err}");
    }

    /// Appends one encapsulated frame and reports the VR the sequence got.
    fn encapsulated_vr_after_add(bits: u16, mode: PixelDataVrMode, owned: bool) -> Vr {
        let mut ds = mono_dataset(2, 1, bits, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        let mut pd = PixelData::create_new_with_vr_mode(&mut ds, mode).unwrap();
        let frame: SharedBuffer = Arc::new(MemoryBuffer::from(vec![1u8, 2]));
        if owned {
            pd.add_frame_buffer(frame).unwrap();
        } else {
            pd.add_frame([1u8, 2]).unwrap();
        }
        pd.dataset().item(&PIXEL_DATA).unwrap().vr()
    }

    #[test]
    fn standard_vr_mode_writes_ob_fragments_at_every_allocation() {
        for bits in [8u16, 16] {
            for owned in [false, true] {
                assert_eq!(
                    encapsulated_vr_after_add(bits, PixelDataVrMode::Standard, owned),
                    Vr::Ob,
                    "encapsulated data is OB at {bits} bits (PS3.5 8.2)"
                );
            }
        }
    }

    #[test]
    fn compatible_vr_mode_keeps_the_fo_dicom_ow_fragments() {
        assert_eq!(
            encapsulated_vr_after_add(8, PixelDataVrMode::Compatible, false),
            Vr::Ob,
            "8-bit encapsulated data is OB in both modes"
        );
        assert_eq!(
            encapsulated_vr_after_add(16, PixelDataVrMode::Compatible, false),
            Vr::Ow
        );
        assert_eq!(
            encapsulated_vr_after_add(16, PixelDataVrMode::Compatible, true),
            Vr::Ow
        );
    }

    #[test]
    fn from_dataset_keeps_an_existing_fragment_sequences_vr() {
        let mut ds = mono_dataset(1, 1, 16, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        ds.insert_fragments(PIXEL_DATA, Vr::Ow)
            .push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 2])));
        let mut pd = PixelData::from_dataset(&mut ds).unwrap();
        assert_eq!(
            pd.kind(),
            PixelDataKind::Encapsulated,
            "the VR never selects the storage kind"
        );
        assert_eq!(pd.get_frame(0).unwrap().size(), 2);
        // appending must not rewrite the existing sequence's VR
        pd.add_frame([3u8, 4]).unwrap();
        assert_eq!(pd.dataset().item(&PIXEL_DATA).unwrap().vr(), Vr::Ow);
    }

    #[test]
    fn an_ow_encapsulated_file_round_trips_as_ow() {
        let mut ds = mono_dataset(1, 1, 16, 1);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        ds.insert_fragments(PIXEL_DATA, Vr::Ow)
            .push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 2])));
        let bytes = crate::io::file::DicomFile::from_dataset(ds)
            .to_bytes(&crate::io::writer::WriteOptions::default())
            .unwrap();
        let back = crate::io::file::DicomFile::from_bytes(
            &bytes,
            &crate::io::file::ReadOptions::default(),
        )
        .unwrap();
        assert_eq!(
            back.dataset.item(&PIXEL_DATA).unwrap().vr(),
            Vr::Ow,
            "a read fragment sequence keeps the VR it was written with"
        );
        assert_eq!(
            PixelDataRef::from_dataset(&back.dataset)
                .unwrap()
                .get_frame(0)
                .unwrap()
                .size(),
            2
        );
    }
}

#[cfg(test)]
mod review_fix_tests {
    use super::*;
    use crate::model::transfer_syntax::syntaxes;

    /// REGRESSION: after `clear()` the pixel element is present but empty;
    /// `stored_frame_count` must report 0 frames, so the first `add_frame`
    /// lands at index 0 and NumberOfFrames is not bumped to "2" for one frame.
    #[test]
    fn add_frame_after_clear_keeps_frame_count() {
        let mut ds = Dataset::new();
        ds.set_transfer_syntax(
            crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
        );
        ds.insert_value(Tag::ROWS, 1u16);
        ds.insert_value(Tag::COLUMNS, 1u16);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        {
            let mut pd = PixelData::create_new(&mut ds).unwrap();
            pd.clear();
            assert_eq!(pd.add_frame([7u8; 1]).unwrap(), 0, "first frame is index 0");
        }
        assert!(
            ds.try_get_str(Tag::NUMBER_OF_FRAMES).is_none(),
            "one stored frame must not report NumberOfFrames=2"
        );
    }

    /// REGRESSION: `ensure_pixel_element` for Encapsulated must create a fragment
    /// sequence, not a native byte element.
    #[test]
    fn ensure_pixel_element_encapsulated_is_fragments() {
        let mut ds = Dataset::new();
        super::ensure_pixel_element(&mut ds, PixelDataKind::Encapsulated).unwrap();
        assert!(matches!(
            ds.item(&PIXEL_DATA),
            Some(crate::model::item::DicomItem::Fragments(_))
        ));
    }

    /// PS3.3 A.8.2.4 uses PS3.5 §8.2 packing, even at a mid-byte boundary.
    #[test]
    fn multi_frame_single_bit_append_round_trips_lsb_first_frames() {
        let mut ds = Dataset::new();
        ds.insert_str(
            Tag::SOP_CLASS_UID,
            Vr::Ui,
            crate::uids::MULTI_FRAME_SINGLE_BIT_SECONDARY_CAPTURE_IMAGE_STORAGE,
        );
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5");
        ds.insert_value(Tag::ROWS, 1u16);
        ds.insert_value(Tag::COLUMNS, 4u16);
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_value(Tag::BITS_ALLOCATED, 1u16);
        ds.insert_value(Tag::BITS_STORED, 1u16);
        ds.insert_value(Tag::HIGH_BIT, 0u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        {
            let mut pixel = PixelData::create_new(&mut ds).unwrap();
            pixel.add_frame([0b1111_0101u8]).unwrap();
            pixel.add_frame([0b0000_0011u8]).unwrap();
            pixel.add_frame([0b0000_0110u8]).unwrap();
        }
        let stored = ds
            .get_element(Tag::PIXEL_DATA)
            .unwrap()
            .value()
            .as_buffer()
            .unwrap()
            .data()
            .unwrap()
            .to_vec();
        assert_eq!(stored, vec![0b0011_0101, 0b0000_0110]);
        let pixel = PixelDataRef::from_dataset(&ds).unwrap();
        let frames: Vec<Vec<u8>> = (0..3)
            .map(|index| pixel.get_frame(index).unwrap().data().unwrap().to_vec())
            .collect();
        assert_eq!(
            frames,
            vec![
                vec![0b0000_0101u8],
                vec![0b0000_0011u8],
                vec![0b0000_0110u8]
            ]
        );
    }

    /// PS3.5 §8.2: native Pixel Data in an Implicit VR syntax must be OW even
    /// when Bits Allocated is 8; OB is only available with an explicit VR.
    #[test]
    fn implicit_vr_8_bit_pixel_data_is_created_as_ow() {
        for (syntax, expected) in [
            (syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone(), Vr::Ow),
            (syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(), Vr::Ob),
        ] {
            let mut ds = Dataset::new();
            ds.insert_value(Tag::ROWS, 1u16);
            ds.insert_value(Tag::COLUMNS, 2u16);
            ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
            ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
            ds.insert_value(Tag::BITS_STORED, 8u16);
            ds.insert_value(Tag::HIGH_BIT, 7u16);
            ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
            ds.set_transfer_syntax(syntax);
            let mut pixel = PixelData::create_new(&mut ds).unwrap();
            pixel.add_frame([1u8, 2]).unwrap();
            assert_eq!(ds.item(&PIXEL_DATA).unwrap().vr(), expected);
        }
    }
}

#[cfg(test)]
mod offset_cache_tests {
    use super::*;
    use crate::model::buffer::{ByteBuffer, SharedBuffer};
    use std::borrow::Cow;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct CountingBuffer(Vec<u8>, Arc<AtomicUsize>);
    impl ByteBuffer for CountingBuffer {
        fn size(&self) -> u64 {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.len() as u64
        }
        fn is_memory(&self) -> bool {
            true
        }
        fn data(&self) -> std::io::Result<Cow<'_, [u8]>> {
            Ok(Cow::Borrowed(&self.0))
        }
    }
    fn counted(bytes: Vec<u8>, calls: &Arc<AtomicUsize>) -> SharedBuffer {
        Arc::new(CountingBuffer(bytes, calls.clone()))
    }

    #[test]
    fn offset_lookups_stay_linear() {
        const FRAMES: usize = 100;
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ds = Dataset::new();
        ds.insert_str(NUMBER_OF_FRAMES, Vr::Is, FRAMES.to_string());
        let seq = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        for frame in 0..FRAMES {
            seq.push_fragment_raw(counted(vec![frame as u8, 1, 2], &calls));
            seq.push_fragment_raw(counted(vec![frame as u8, 3, 4, 5], &calls));
        }
        // 3-byte and 4-byte fragments each pad to 4: 12 bytes per item.
        seq.set_offset_table((0..FRAMES as u32).map(|f| f * 24).collect());
        calls.store(0, Ordering::Relaxed);
        let pd = PixelDataRef::from_dataset(&ds).unwrap();
        for i in 0..FRAMES {
            let expected = [i as u8, 1, 2, i as u8, 3, 4, 5];
            let frame = pd.get_frame(i as u32).unwrap();
            assert_eq!(frame.data().unwrap().as_ref(), expected.as_slice());
        }
        let built = calls.load(Ordering::Relaxed);
        assert!(built <= 8 * FRAMES, "lookup work must stay linear: {built}");
    }

    #[test]
    fn clone_mutation_is_independent() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ds = Dataset::new();
        ds.insert_str(NUMBER_OF_FRAMES, Vr::Is, "2");
        let seq = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
        for frame in [1u8, 2] {
            seq.push_fragment_raw(counted(vec![frame, 0xA0], &calls));
            seq.push_fragment_raw(counted(vec![frame, 0xB0], &calls));
        }
        seq.set_offset_table(vec![0, 20]);
        let pd = PixelDataRef::from_dataset(&ds).unwrap();
        let base = [2u8, 0xA0, 2, 0xB0];
        assert_eq!(pd.get_frame(1).unwrap().data().unwrap().as_ref(), base);
        let mut mutated = match ds.item(&PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => f.clone(),
            _ => unreachable!(),
        };
        mutated.push_fragment(counted(vec![0xCD], &calls));
        assert_eq!(mutated.offset_table().len(), 3);
        let mut other = Dataset::new();
        other.insert_str(NUMBER_OF_FRAMES, Vr::Is, "3");
        other.insert_or_update(DicomItem::Fragments(mutated));
        let other_pd = PixelDataRef::from_dataset(&other).unwrap();
        assert_eq!(
            other_pd.get_frame(2).unwrap().data().unwrap().as_ref(),
            &[0xCD]
        );
        assert_eq!(pd.get_frame(1).unwrap().data().unwrap().as_ref(), base);
    }

    #[test]
    fn odd_padding_and_clipped_end() {
        let frame = |table: Vec<u32>, index: u32| -> Vec<u8> {
            let calls = Arc::new(AtomicUsize::new(0));
            let mut ds = Dataset::new();
            ds.insert_str(NUMBER_OF_FRAMES, Vr::Is, "2");
            let seq = ds.insert_fragments(PIXEL_DATA, Vr::Ob);
            for i in 0..3 {
                let bytes = (0..3).map(|j| (i * 10 + j + 1) as u8).collect();
                seq.push_fragment(counted(bytes, &calls));
            }
            seq.set_offset_table(table);
            let pd = PixelDataRef::from_dataset(&ds).unwrap();
            pd.get_frame(index).unwrap().data().unwrap().into_owned()
        };
        // 3-byte fragments pad to even items at starts 0, 12, 24.
        assert_eq!(frame(vec![0, 24], 0), [1, 2, 3, 11, 12, 13]);
        assert_eq!(frame(vec![0, 24], 1), [21, 22, 23]);
        // An end inside the padded region still clips to fragment data.
        assert_eq!(frame(vec![0, 34], 0), [1, 2, 3, 11, 12, 13, 21, 22]);
    }
}
