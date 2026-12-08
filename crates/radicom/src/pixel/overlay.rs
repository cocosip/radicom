//! Overlay data access (PIX-05).

use crate::error::{Error, ImagingError};
use crate::model::buffer::{MemoryBuffer, SharedBuffer};
use crate::model::dataset::Dataset;
use crate::model::item::DicomItem;
use crate::model::tag::Tag;
use crate::model::vr::Vr;
use std::sync::Arc;

/// Candidate overlay groups are `0x6000..=0x60FF`, even.
const OVERLAY_GROUPS: std::ops::RangeInclusive<u16> = 0x6000..=0x60FF;

/// One overlay plane bound to a repeating group `60xx`.
#[derive(Debug, Clone)]
pub struct OverlayData {
    /// The repeating group, e.g. `0x6000`.
    pub group: u16,
    /// `(60xx,3000)` when present.
    pub data: Option<SharedBuffer>,
    rows: u16,
    columns: u16,
    /// `(60xx,0050)` OverlayOrigin, row\column, re-ordered to `(x, y)`.
    origin: (i16, i16),
    /// `(60xx,0051)` ImageFrameOrigin, 1-based frame number.
    frame_origin: u16,
    number_of_frames: u32,
    bits_allocated: u16,
    bit_position: u16,
    overlay_type: String,
    label: Option<String>,
    description: Option<String>,
}

impl OverlayData {
    /// Every qualifying overlay group in the dataset.
    pub fn from_dataset(ds: &Dataset) -> Vec<OverlayData> {
        let mut out = Vec::new();
        let mut group = *OVERLAY_GROUPS.start();
        while group <= *OVERLAY_GROUPS.end() {
            // a group qualifies when (gggg,0010) exists with a non-zero shape
            if ds.contains(&Tag::new(group, 0x0010)) {
                if let Some(overlay) = Self::read(ds, group) {
                    out.push(overlay);
                }
            }
            group += 2;
        }
        out
    }

    /// Embedded overlays are extracted across their original frame range
    /// during transcoding.
    #[cfg(feature = "render")]
    pub(crate) fn has_embedded(ds: &Dataset) -> bool {
        OVERLAY_GROUPS.clone().step_by(2).any(|group| {
            ds.contains(&Tag::new(group, 0x0010))
                && Self::read(ds, group).is_some_and(|overlay| overlay.data.is_none())
        })
    }

    fn read(ds: &Dataset, group: u16) -> Option<OverlayData> {
        let columns = ds.get_or(Tag::new(group, 0x0011), 0u16);
        let rows = ds.get_or(Tag::new(group, 0x0010), 0u16);
        let overlay_type = ds
            .try_get_str(Tag::new(group, 0x0040))
            .unwrap_or_default()
            .trim()
            .to_string();
        if rows == 0 || columns == 0 || overlay_type.is_empty() {
            return None;
        }
        let data = match ds.item(&Tag::new(group, 0x3000)) {
            Some(DicomItem::Element(e)) => e.value().as_buffer().cloned(),
            _ => None,
        };
        let origin_tag = Tag::new(group, 0x0050);
        // PS3.3 C.9.2: OverlayOrigin is row\column (VM 2); expose (x, y).
        let row = ds.get_at::<i16>(&origin_tag, 0).unwrap_or(1);
        let column = ds.get_at::<i16>(&origin_tag, 1).unwrap_or(1);
        Some(OverlayData {
            group,
            data,
            rows,
            columns,
            origin: (column, row),
            // PS3.3 C.9.2.1.4: ImageFrameOrigin (60xx,0051), US VM 1
            frame_origin: ds.get_or(Tag::new(group, 0x0051), 1u16),
            number_of_frames: ds
                .try_get_str(Tag::new(group, 0x0015))
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(1)
                .max(1),
            bits_allocated: ds.get_or(Tag::new(group, 0x0100), 1u16),
            bit_position: ds.get_or(Tag::new(group, 0x0102), 0u16),
            overlay_type,
            label: ds
                .try_get_str(Tag::new(group, 0x1500))
                .map(|s| s.trim().to_string()),
            description: ds
                .try_get_str(Tag::new(group, 0x0022))
                .map(|s| s.trim().to_string()),
        })
    }

    /// Overlay Rows (`(60xx,0010)`).
    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// Overlay Columns (`(60xx,0011)`).
    pub fn columns(&self) -> u16 {
        self.columns
    }

    /// Overlay Origin (`(60xx,0050)`) re-ordered to `(x, y)`; `(1, 1)` when absent.
    pub fn origin(&self) -> (i16, i16) {
        self.origin
    }

    /// Image Frame Origin (`(60xx,0051)`), the 1-based frame where the overlay starts.
    pub fn frame_origin(&self) -> u16 {
        self.frame_origin
    }

    /// Number of Frames in Overlay (`(60xx,0015)`), at least 1.
    pub fn number_of_frames(&self) -> u32 {
        self.number_of_frames
    }

    /// Overlay Bits Allocated (`(60xx,0100)`).
    pub fn bits_allocated(&self) -> u16 {
        self.bits_allocated
    }

    /// Overlay Bit Position (`(60xx,0102)`) inside the image sample.
    pub fn bit_position(&self) -> u16 {
        self.bit_position
    }

    /// Overlay Type (`(60xx,0040)`), e.g. `"G"` for graphics.
    pub fn overlay_type(&self) -> &str {
        &self.overlay_type
    }

    /// Overlay Label (`(60xx,1500)`), trimmed; `None` when absent.
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// Overlay Description (`(60xx,0022)`), trimmed; `None` when absent.
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Resolves the overlay bytes, extracting an embedded bit plane when
    /// `(60xx,3000)` is absent (rules 1 and 2). Embedded planes are taken
    /// from frame 0; use [`OverlayData::load_frame`] for multi-frame images.
    pub fn load(&self, ds: &Dataset) -> Result<SharedBuffer, Error> {
        self.load_frame(ds, 0)
    }

    /// Resolves the overlay plane for the zero-based image `frame`.
    /// Standalone frames are packed continuously and start at ImageFrameOrigin.
    pub fn load_frame(&self, ds: &Dataset, frame: u32) -> Result<SharedBuffer, Error> {
        if let Some(data) = &self.data {
            let first = self.frame_origin.max(1) as u32 - 1;
            let relative = frame
                .checked_sub(first)
                .filter(|f| *f < self.number_of_frames)
                .ok_or_else(|| {
                    Error::Imaging(ImagingError("frame outside overlay range".into()))
                })?;
            let frame_bits = self.rows as usize * self.columns as usize;
            let start = relative as usize * frame_bits;
            let bytes = data.data()?;
            if start + frame_bits > bytes.len() * 8 {
                return Err(Error::Imaging(ImagingError(
                    "overlay data is shorter than its shape".into(),
                )));
            }
            if self.number_of_frames == 1 {
                return Ok(data.clone());
            }
            let mut out = vec![0; frame_bits.div_ceil(8)];
            // One shift per output byte instead of two per bit: a frame offset
            // that is not a multiple of eight is a bit-slice across byte pairs.
            let offset = (start % 8) as u32;
            for (src, slot) in (start / 8..).zip(out.iter_mut()) {
                let low = u16::from(bytes.get(src).copied().unwrap_or(0));
                let high = u16::from(bytes.get(src + 1).copied().unwrap_or(0));
                *slot = ((low | (high << 8)) >> offset) as u8;
            }
            // The tail byte may only carry the bits the frame actually has.
            let spare = out.len() * 8 - frame_bits;
            if spare > 0 {
                if let Some(last) = out.last_mut() {
                    *last &= (1u8 << (8 - spare)) - 1;
                }
            }
            return Ok(Arc::new(MemoryBuffer::from(out)));
        }
        Self::extract_embedded_frame(ds, self.group, frame)
    }

    /// Extracts the embedded bit plane of `group` from frame 0 into an
    /// unpacked 1-bit buffer.
    pub fn extract_embedded(ds: &Dataset, group: u16) -> Result<SharedBuffer, Error> {
        Self::extract_embedded_frame(ds, group, 0)
    }

    /// Extracts the embedded bit plane of `group` from `frame` into an
    /// unpacked 1-bit buffer.
    pub fn extract_embedded_frame(
        ds: &Dataset,
        group: u16,
        frame: u32,
    ) -> Result<SharedBuffer, Error> {
        let syntax = ds.transfer_syntax();
        if syntax.is_encapsulated() {
            return Err(Error::Imaging(ImagingError(
                "embedded overlays require a decompressed dataset".into(),
            )));
        }
        let bit_position = ds.get_or(Tag::new(group, 0x0102), 0u16);
        let rows = ds.get_or(Tag::new(group, 0x0010), 0u16) as u64;
        let columns = ds.get_or(Tag::new(group, 0x0011), 0u16) as u64;
        if rows == 0 || columns == 0 {
            return Err(Error::Imaging(ImagingError(
                "embedded overlay has no shape".into(),
            )));
        }

        let pixel =
            match ds.item(&crate::pixel::PIXEL_DATA) {
                Some(DicomItem::Element(e)) => e.value().as_buffer().cloned().ok_or_else(|| {
                    Error::Imaging(ImagingError("pixel data holds no bytes".into()))
                })?,
                _ => {
                    return Err(Error::Imaging(ImagingError(
                        "dataset has no pixel data".into(),
                    )))
                }
            };
        let bits = ds.get_or(crate::pixel::BITS_ALLOCATED, 8u16);
        let bits_stored = ds.get_or(crate::pixel::BITS_STORED, bits);
        // absent HighBit implies BitsStored - 1 (PS3.3 C.7.6.3.1.2)
        let high_bit = ds.get_or(crate::pixel::HIGH_BIT, bits_stored.saturating_sub(1));
        // fo-dicom DicomOverlayData.Load (#110): the bit position lies inside
        // the stored pixel bits, so it is real pixel data, not an overlay.
        // Stored bits are [HighBit - BitsStored + 1, HighBit]; signed maths so a
        // low-aligned sample (HighBit == BitsStored - 1) rejects bit 0, which
        // `saturating_sub` wrongly let through.
        let stored_low = high_bit as i32 - bits_stored as i32 + 1;
        if bit_position <= high_bit && bit_position as i32 >= stored_low {
            return Err(Error::Imaging(ImagingError(format!(
                "overlay bit position {bit_position} lies inside the stored pixel bits"
            ))));
        }
        if !matches!(bits, 8 | 16) {
            return Err(Error::Imaging(ImagingError(format!(
                "embedded overlays support 8- and 16-bit pixel data, not {bits}"
            ))));
        }
        if bit_position >= bits {
            return Err(Error::Imaging(ImagingError(format!(
                "overlay bit position {bit_position} exceeds the allocated {bits}-bit sample"
            ))));
        }

        // The overlay plane is carved out of the image frame starting at
        // OverlayOrigin (1-based row\column), exactly like fo-dicom.
        let image_columns = ds.get_or(crate::pixel::COLUMNS, 0u16) as usize;
        let image_rows = ds.get_or(crate::pixel::ROWS, 0u16) as usize;
        if image_columns == 0 || image_rows == 0 {
            return Err(Error::Imaging(ImagingError(
                "dataset has no image dimensions".into(),
            )));
        }
        let origin_tag = Tag::new(group, 0x0050);
        let row = ds.get_at::<i16>(&origin_tag, 0).unwrap_or(1);
        let column = ds.get_at::<i16>(&origin_tag, 1).unwrap_or(1);
        let ox = column as isize - 1;
        let oy = row as isize - 1;

        let raw = pixel.data()?;
        let unit = (bits / 8) as usize;
        // Embedded overlays index the image frame; for multi-sample (colour)
        // data each pixel spans `samples_per_pixel` samples, so both the frame
        // stride and the pixel offset must include it.
        let samples = ds.get_or(Tag::new(0x0028, 0x0002), 1u16).max(1) as usize;
        let frame_size = image_columns * image_rows * unit * samples;
        let start = frame as usize * frame_size;
        if raw.len() < start + frame_size {
            return Err(Error::Imaging(ImagingError(format!(
                "frame {frame} is shorter than the image shape"
            ))));
        }
        let frame_bytes = &raw[start..start + frame_size];
        // Continuous bits, LSB first: neither rows nor frames have padding.
        let mut out = vec![0u8; (columns * rows).div_ceil(8) as usize];
        for y in 0..rows as usize {
            for x in 0..columns as usize {
                let (ix, iy) = (ox + x as isize, oy + y as isize);
                if ix < 0 || iy < 0 || ix >= image_columns as isize || iy >= image_rows as isize {
                    continue; // outside the image: no overlay bit
                }
                let idx = (iy as usize * image_columns + ix as usize) * unit * samples;
                let value = if unit == 1 {
                    frame_bytes[idx] as u16
                } else {
                    // in-memory pixel buffers are host byte order
                    u16::from_ne_bytes([frame_bytes[idx], frame_bytes[idx + 1]])
                };
                if (value >> bit_position) & 1 == 1 {
                    let bit = y * columns as usize + x;
                    out[bit / 8] |= 0x01 << (bit % 8);
                }
            }
        }
        Ok(Arc::new(MemoryBuffer::from(out)))
    }

    /// Writes the overlay back as a standalone `(60xx,3000)` element and
    /// normalizes bits allocated / bit position.
    pub fn store(&self, ds: &mut Dataset, data: SharedBuffer) -> Result<(), Error> {
        let group = self.group;
        // PS3.5 §8.1.2: under Implicit VR the VR comes from the dictionary, which
        // gives Overlay Data OW, so an 8-bit overlay must still be written as OW
        // (OB is only legal in Explicit VR). The bit plane is a sequence of
        // 16-bit words there, so an odd plane gets one padding byte; otherwise
        // the trailing byte takes part in the big-endian word swap and moves.
        let vr = if !ds.transfer_syntax().is_explicit_vr() || self.bits_allocated > 8 {
            Vr::Ow
        } else {
            Vr::Ob
        };
        let data = if vr == Vr::Ow && data.size() % 2 == 1 {
            let mut bytes = data.data()?.into_owned();
            bytes.push(0);
            Arc::new(MemoryBuffer::from(bytes)) as SharedBuffer
        } else {
            data
        };
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(Tag::new(group, 0x3000), vr, data),
        ));
        ds.insert_value(Tag::new(group, 0x0100), 1u16);
        ds.insert_value(Tag::new(group, 0x0102), 0u16);
        Ok(())
    }
}

/// Extracts every embedded overlay into a standalone `(60xx,3000)`
/// element. Datasets without overlays are left untouched.
pub fn extract_overlays(ds: &mut Dataset) -> Result<usize, Error> {
    let overlays: Vec<_> = OverlayData::from_dataset(ds)
        .into_iter()
        .filter(|o| o.data.is_none())
        .collect();
    let mut extracted = 0;
    for overlay in overlays {
        let frame_bits = overlay.rows as usize * overlay.columns as usize;
        let count = overlay.number_of_frames;
        let first = overlay.frame_origin.max(1) as u32 - 1;
        // Every overlay bit is carved out of one pixel sample, so the packed value
        // can never be longer than the pixel data. Checking that before allocating
        // turns a peer-declared 65535x65535x65535 overlay into an error instead of
        // a doomed multi-terabyte allocation (fo-dicom rejects an overlay longer
        // than its data the same way).
        let packed_bytes = (frame_bits as u64 * count as u64).div_ceil(8);
        let pixel_bytes = match ds.item(&crate::pixel::PIXEL_DATA) {
            Some(DicomItem::Element(e)) => e.value().as_buffer().map_or(0, |b| b.size()),
            _ => 0,
        };
        if packed_bytes > pixel_bytes {
            return Err(Error::Imaging(ImagingError(format!(
                "overlay {:04X} declares {packed_bytes} bytes of bits but the pixel data holds {pixel_bytes}",
                overlay.group
            ))));
        }
        let mut packed = vec![0; packed_bytes as usize];
        for relative in 0..count {
            let data = OverlayData::extract_embedded_frame(ds, overlay.group, first + relative)?;
            let bytes = data.data()?;
            for bit in 0..frame_bits {
                let target = relative as usize * frame_bits + bit;
                packed[target / 8] |= ((bytes[bit / 8] >> (bit % 8)) & 1) << (target % 8);
            }
        }
        overlay.store(ds, Arc::new(MemoryBuffer::from(packed)))?;
        extracted += 1;
    }
    Ok(extracted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::buffer::MemoryBuffer;
    use crate::model::transfer_syntax::syntaxes;
    use crate::pixel::{
        BITS_ALLOCATED, BITS_STORED, COLUMNS, PHOTOMETRIC_INTERPRETATION, PIXEL_DATA, ROWS,
    };

    fn base(bits: u16, w: u16, h: u16) -> Dataset {
        let mut ds = Dataset::new();
        // the file meta group is built from the dataset's own SOP class (#8)
        ds.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.2");
        ds.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3.4.5.6.7");
        ds.insert_value(ROWS, h);
        ds.insert_value(COLUMNS, w);
        ds.insert_value(BITS_ALLOCATED, bits);
        ds.insert_value(BITS_STORED, bits);
        ds.insert_str(PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds
    }

    fn add_overlay_shape(ds: &mut Dataset, group: u16, w: u16, h: u16, bit_position: u16) {
        ds.insert_value(Tag::new(group, 0x0010), h);
        ds.insert_value(Tag::new(group, 0x0011), w);
        ds.insert_str(Tag::new(group, 0x0040), Vr::Cs, "G");
        ds.insert_value(Tag::new(group, 0x0100), 1u16);
        ds.insert_value(Tag::new(group, 0x0102), bit_position);
    }

    #[test]
    fn standalone_frames_are_continuous_bits_relative_to_image_frame_origin() {
        let mut ds = base(8, 3, 1);
        add_overlay_shape(&mut ds, 0x6000, 3, 1, 0);
        ds.insert_str(Tag::new(0x6000, 0x0015), Vr::Is, "2");
        ds.insert_value(Tag::new(0x6000, 0x0051), 40000u16);
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x3000),
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![0b00010001])),
            ),
        ));
        let overlay = OverlayData::from_dataset(&ds).pop().unwrap();
        assert!(overlay.load_frame(&ds, 39998).is_err());
        assert_eq!(
            overlay
                .load_frame(&ds, 39999)
                .unwrap()
                .data()
                .unwrap()
                .as_ref(),
            &[1]
        );
        assert_eq!(
            overlay
                .load_frame(&ds, 40000)
                .unwrap()
                .data()
                .unwrap()
                .as_ref(),
            &[2]
        );
        assert!(overlay.load_frame(&ds, 40001).is_err());
    }

    #[test]
    fn an_overlay_larger_than_the_pixel_data_is_rejected_before_allocating() {
        // A peer-declared 65535 x 65535 x 65535 overlay would be a multi-terabyte
        // allocation; every overlay bit is carved out of one pixel sample, so a
        // value longer than the pixel data can never be valid.
        let mut ds = base(8, 1, 1);
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![0u8])),
            ),
        ));
        add_overlay_shape(&mut ds, 0x6000, 65535, 65535, 7);
        ds.insert_str(Tag::new(0x6000, 0x0015), Vr::Is, "65535");
        let error = extract_overlays(&mut ds).expect_err("declared overlay exceeds the pixel data");
        assert!(error.to_string().contains("declares"), "{error}");
    }

    #[test]
    fn embedded_narrow_rows_and_extracted_frames_pack_continuously() {
        let mut ds = base(8, 1, 9);
        ds.insert_value(BITS_STORED, 7u16);
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "2");
        add_overlay_shape(&mut ds, 0x6000, 1, 9, 7);
        ds.insert_str(Tag::new(0x6000, 0x0015), Vr::Is, "2");
        let bytes = [vec![0x80; 9], vec![0; 9]].concat();
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(bytes)),
            ),
        ));
        assert_eq!(
            OverlayData::extract_embedded(&ds, 0x6000)
                .unwrap()
                .data()
                .unwrap()
                .as_ref(),
            &[255, 1]
        );
        extract_overlays(&mut ds).unwrap();
        let overlay = OverlayData::from_dataset(&ds).pop().unwrap();
        assert_eq!(
            overlay.load_frame(&ds, 0).unwrap().data().unwrap().as_ref(),
            &[255, 1]
        );
        assert_eq!(
            overlay.load_frame(&ds, 1).unwrap().data().unwrap().as_ref(),
            &[0, 0]
        );
    }

    #[test]
    fn embedded_overlay_negative_origin_keeps_the_source_pixel_offset() {
        let mut ds = base(8, 3, 1);
        ds.insert_value(BITS_STORED, 7u16);
        add_overlay_shape(&mut ds, 0x6000, 5, 1, 7);
        for (tag, bytes) in [
            (
                Tag::new(0x6000, 0x0050),
                [1i16.to_ne_bytes(), (-1i16).to_ne_bytes()].concat(),
            ),
            (PIXEL_DATA, vec![0x80, 0, 0]),
        ] {
            let vr = if tag == PIXEL_DATA { Vr::Ob } else { Vr::Ss };
            ds.insert_or_update(DicomItem::Element(
                crate::model::element::DicomElement::new_bytes(
                    tag,
                    vr,
                    Arc::new(MemoryBuffer::from(bytes)),
                ),
            ));
        }
        let overlay = OverlayData::from_dataset(&ds).pop().unwrap();
        assert_eq!(overlay.load(&ds).unwrap().data().unwrap().as_ref(), &[4]);
    }

    #[test]
    fn an_overlay_bit_position_outside_the_allocated_sample_returns_an_error() {
        let mut ds = base(16, 1, 1);
        ds.insert_value(BITS_STORED, 12u16);
        add_overlay_shape(&mut ds, 0x6000, 1, 1, 16);
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ow,
                Arc::new(MemoryBuffer::from(vec![0, 0])),
            ),
        ));
        assert!(OverlayData::from_dataset(&ds)[0].load(&ds).is_err());
        assert!(extract_overlays(&mut ds).is_err());
    }

    #[test]
    fn standalone_overlay_data_is_used_directly() {
        let mut ds = base(8, 2, 2);
        add_overlay_shape(&mut ds, 0x6000, 2, 2, 0);
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6000, 0x3000),
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![0b1100_0000u8])),
            ),
        ));
        let overlays = OverlayData::from_dataset(&ds);
        assert_eq!(overlays.len(), 1);
        let loaded = overlays[0].load(&ds).unwrap();
        assert_eq!(
            loaded.data().unwrap().as_ref(),
            &[0b1100_0000],
            "stored bytes returned as-is"
        );
    }

    #[test]
    fn non_qualifying_groups_are_ignored() {
        let mut ds = base(8, 2, 2);
        // no overlay type
        ds.insert_value(Tag::new(0x6000, 0x0010), 2u16);
        ds.insert_value(Tag::new(0x6000, 0x0011), 2u16);
        assert!(OverlayData::from_dataset(&ds).is_empty());

        // zero shape
        let mut ds = base(8, 2, 2);
        add_overlay_shape(&mut ds, 0x6002, 0, 0, 0);
        assert!(OverlayData::from_dataset(&ds).is_empty());
    }

    #[test]
    fn embedded_overlay_extracts_the_bit_plane_8bit() {
        let mut ds = base(8, 8, 2);
        // 7 stored bits leaves bit 7 for the overlay (PS3.3 C.9.3)
        ds.insert_value(BITS_STORED, 7u16);
        add_overlay_shape(&mut ds, 0x6000, 8, 2, 7);
        // bit 7 set on the first pixel of each row
        let pixels = vec![0x80u8, 0, 0, 0, 0, 0, 0, 0, 0x80, 0, 0, 0, 0, 0, 0, 0];
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(pixels)),
            ),
        ));
        let overlays = OverlayData::from_dataset(&ds);
        let data = overlays[0].load(&ds).unwrap();
        assert_eq!(
            data.data().unwrap().as_ref(),
            &[0x01, 0x01],
            "one byte per row, LSB first"
        );
    }

    #[test]
    fn embedded_overlay_extracts_the_plane_from_the_requested_frame() {
        let mut ds = base(8, 8, 2);
        ds.insert_value(BITS_STORED, 7u16);
        add_overlay_shape(&mut ds, 0x6000, 8, 2, 7);
        // Two 8x2 frames; only frame 1 has bit 7 set on the first pixel of each row.
        let mut pixels = vec![0u8; 32];
        pixels[16] = 0x80;
        pixels[24] = 0x80;
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(pixels)),
            ),
        ));
        let overlay = &OverlayData::from_dataset(&ds)[0];
        assert_eq!(
            overlay.load_frame(&ds, 0).unwrap().data().unwrap().as_ref(),
            &[0x00, 0x00]
        );
        assert_eq!(
            overlay.load_frame(&ds, 1).unwrap().data().unwrap().as_ref(),
            &[0x01, 0x01],
            "frame 1's overlay plane"
        );
        assert!(overlay.load_frame(&ds, 2).is_err(), "frame out of range");
    }

    #[test]
    fn embedded_overlay_extracts_the_bit_plane_16bit() {
        let mut ds = base(16, 4, 1);
        ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        ds.insert_value(BITS_STORED, 12u16);
        add_overlay_shape(&mut ds, 0x6000, 4, 1, 12);
        // set bit 12 of pixels 0 and 2
        let mut pixels = vec![0u8; 8];
        let p0 = 1u16 << 12;
        let p2 = 1u16 << 12;
        pixels[0..2].copy_from_slice(&p0.to_le_bytes());
        pixels[4..6].copy_from_slice(&p2.to_le_bytes());
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ow,
                Arc::new(MemoryBuffer::from(pixels)),
            ),
        ));
        let data = OverlayData::from_dataset(&ds)[0].load(&ds).unwrap();
        assert_eq!(
            data.data().unwrap().as_ref(),
            &[0b0000_0101],
            "pixels 0 and 2 set"
        );
    }

    #[test]
    fn embedded_overlay_reads_big_endian_pixels_after_a_real_file_round_trip() {
        let mut ds = base(16, 2, 1);
        ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
        ds.insert_value(BITS_STORED, 12u16);
        add_overlay_shape(&mut ds, 0x6000, 2, 1, 12);
        // pixel 0 = 0x1000 (bit 12), pixel 1 = 0, in host byte order in memory
        let mut pixels = vec![0u8; 4];
        pixels[0..2].copy_from_slice(&(1u16 << 12).to_ne_bytes());
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ow,
                Arc::new(MemoryBuffer::from(pixels)),
            ),
        ));
        // Writing big-endian and re-reading must leave host-order pixels, so the
        // embedded overlay still finds bit 12 of pixel 0 (review #3).
        let bytes = crate::io::file::DicomFile::from_dataset(ds)
            .to_bytes(&crate::io::writer::WriteOptions::default())
            .unwrap();
        let back = crate::io::file::DicomFile::from_bytes(
            &bytes,
            &crate::io::file::ReadOptions::default(),
        )
        .unwrap();
        let data = OverlayData::from_dataset(&back.dataset)[0]
            .load(&back.dataset)
            .unwrap();
        assert_eq!(
            data.data().unwrap().as_ref(),
            &[0b0000_0001],
            "big-endian bit 12 of pixel 0 read correctly"
        );
    }

    #[test]
    fn implicit_vr_stores_overlay_data_as_ow_and_round_trips_it() {
        // PS3.5 §8.1.2: in Implicit VR the Overlay Data VR must be OW (the
        // dictionary has no OB row), so writing OB would make a reader treat the
        // bytes as 16-bit words with the wrong layout policy.
        let mut ds = base(8, 4, 4);
        ds.set_transfer_syntax(syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone());
        add_overlay_shape(&mut ds, 0x6000, 4, 4, 0);
        let overlay = OverlayData::from_dataset(&ds).pop().unwrap();
        overlay
            .store(
                &mut ds,
                Arc::new(MemoryBuffer::from(vec![0b1010_0101u8, 0x3C])),
            )
            .unwrap();
        assert_eq!(
            ds.get_element(Tag::new(0x6000, 0x3000)).unwrap().vr(),
            Vr::Ow,
            "implicit VR requires OW for Overlay Data"
        );

        let bytes = crate::io::file::DicomFile::from_dataset(ds)
            .to_bytes(&crate::io::writer::WriteOptions::default())
            .unwrap();
        let back = crate::io::file::DicomFile::from_bytes(
            &bytes,
            &crate::io::file::ReadOptions::default(),
        )
        .unwrap();
        assert_eq!(
            back.dataset
                .get_element(Tag::new(0x6000, 0x3000))
                .unwrap()
                .vr(),
            Vr::Ow,
            "the re-read value is OW"
        );
        let loaded = OverlayData::from_dataset(&back.dataset)[0]
            .load(&back.dataset)
            .unwrap();
        assert_eq!(
            loaded.data().unwrap().as_ref(),
            &[0b1010_0101u8, 0x3C],
            "the bit plane survives the implicit-VR round trip unchanged"
        );
    }

    #[test]
    fn an_odd_overlay_plane_gets_an_ow_padding_byte() {
        // An OW value is a sequence of 16-bit words, so an odd bit plane needs one
        // padding byte before it is stored; otherwise the last byte would move in
        // the big-endian word swap.
        let mut ds = base(8, 3, 1);
        ds.set_transfer_syntax(syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone());
        add_overlay_shape(&mut ds, 0x6000, 3, 1, 0);
        let overlay = OverlayData::from_dataset(&ds).pop().unwrap();
        overlay
            .store(&mut ds, Arc::new(MemoryBuffer::from(vec![0b0000_0101u8])))
            .unwrap();
        let element = ds.get_element(Tag::new(0x6000, 0x3000)).unwrap();
        assert_eq!(element.vr(), Vr::Ow);
        assert_eq!(
            element.value().as_buffer().unwrap().size(),
            2,
            "padded to a whole 16-bit word"
        );
    }

    #[test]
    fn embedded_overlay_requires_decompressed_data() {
        let mut ds = base(8, 8, 2);
        ds.set_transfer_syntax(syntaxes::JPEG_2000_LOSSLESS.clone());
        add_overlay_shape(&mut ds, 0x6000, 8, 2, 7);
        let overlays = OverlayData::from_dataset(&ds);
        assert!(
            overlays[0].load(&ds).is_err(),
            "encapsulated data cannot embed overlays"
        );
    }

    #[test]
    fn bit_position_inside_stored_bits_is_rejected() {
        let mut ds = base(8, 4, 1);
        // bits stored 8 means positions 0..7 are real pixel data
        add_overlay_shape(&mut ds, 0x6000, 4, 1, 3);
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![0u8; 4])),
            ),
        ));
        let overlays = OverlayData::from_dataset(&ds);
        assert!(
            overlays[0].load(&ds).is_err(),
            "#110 rule: not an overlay bit"
        );
    }

    #[test]
    fn bit_position_zero_inside_a_full_width_sample_is_rejected() {
        // BitsStored 8 / HighBit 7: bit 0 is real pixel data. The old
        // `saturating_sub` lower bound accepted position 0; it must be rejected.
        let mut ds = base(8, 4, 1);
        add_overlay_shape(&mut ds, 0x6000, 4, 1, 0);
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![0u8; 4])),
            ),
        ));
        let overlays = OverlayData::from_dataset(&ds);
        assert!(
            overlays[0].load(&ds).is_err(),
            "#110: bit 0 of a full-width stored sample is real pixel data"
        );
    }

    #[test]
    fn extract_overlays_normalizes_the_group() {
        let mut ds = base(8, 8, 1);
        ds.insert_value(BITS_STORED, 7u16);
        add_overlay_shape(&mut ds, 0x6000, 8, 1, 7);
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                PIXEL_DATA,
                Vr::Ob,
                Arc::new(MemoryBuffer::from(vec![0x80u8, 0, 0, 0, 0, 0, 0, 0])),
            ),
        ));
        assert_eq!(extract_overlays(&mut ds).unwrap(), 1);
        // now standalone
        let overlays = OverlayData::from_dataset(&ds);
        assert!(overlays[0].data.is_some(), "(60xx,3000) was created");
        assert_eq!(overlays[0].bit_position(), 0, "normalized to 0");
        assert_eq!(overlays[0].bits_allocated(), 1);
        // idempotent: nothing left to extract
        assert_eq!(extract_overlays(&mut ds).unwrap(), 0);
    }

    #[test]
    fn overlay_properties_map_the_group_tags() {
        let mut ds = base(8, 4, 2);
        add_overlay_shape(&mut ds, 0x6002, 4, 2, 0);
        // OverlayOrigin is row\column: row 2, column 3 → (x, y) = (3, 2)
        let mut origin_bytes = Vec::new();
        origin_bytes.extend_from_slice(&2i16.to_le_bytes());
        origin_bytes.extend_from_slice(&3i16.to_le_bytes());
        ds.insert_or_update(DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::new(0x6002, 0x0050),
                Vr::Ss,
                Arc::new(MemoryBuffer::from(origin_bytes)),
            ),
        ));
        ds.insert_value(Tag::new(0x6002, 0x0051), 4u16);
        ds.insert_str(Tag::new(0x6002, 0x1500), Vr::Lo, "LABEL");
        let overlays = OverlayData::from_dataset(&ds);
        assert_eq!(overlays[0].group, 0x6002);
        assert_eq!(overlays[0].origin(), (3, 2), "OverlayOrigin is row\\column");
        assert_eq!(
            overlays[0].frame_origin(),
            4,
            "ImageFrameOrigin is (60xx,0051)"
        );
        assert_eq!(overlays[0].label(), Some("LABEL"));
        assert_eq!(overlays[0].overlay_type(), "G");
    }

    #[test]
    fn overlay_origin_and_frame_origin_parse_from_standard_bytes() {
        fn element(group: u16, element: u16, vr: &[u8; 2], value: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(vr);
            out.extend_from_slice(&(value.len() as u16).to_le_bytes());
            out.extend_from_slice(value);
            out
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&element(0x6002, 0x0010, b"US", &2u16.to_le_bytes()));
        bytes.extend_from_slice(&element(0x6002, 0x0011, b"US", &4u16.to_le_bytes()));
        bytes.extend_from_slice(&element(0x6002, 0x0040, b"CS", b"G "));
        // (6002,0050) SS VM2 = row 2 \ column 3
        let mut origin = Vec::new();
        origin.extend_from_slice(&2i16.to_le_bytes());
        origin.extend_from_slice(&3i16.to_le_bytes());
        bytes.extend_from_slice(&element(0x6002, 0x0050, b"SS", &origin));
        // (6002,0051) US VM1 = frame 3
        bytes.extend_from_slice(&element(0x6002, 0x0051, b"US", &3u16.to_le_bytes()));
        let ds = crate::io::dataset_builder::parse_dataset_bytes(
            &bytes,
            &crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN,
        )
        .unwrap();
        let overlays = OverlayData::from_dataset(&ds);
        assert_eq!(overlays[0].origin(), (3, 2), "row\\column becomes (x, y)");
        assert_eq!(overlays[0].frame_origin(), 3);
    }
}
