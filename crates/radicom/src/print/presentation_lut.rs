//! Print Presentation LUT (PRINT-01; PS3.3 C.11.4, PS3.4 F.1/F.2).
//!
//! The Print Presentation LUT Module lets a Film Box carry either a
//! Presentation LUT Sequence `(2050,0010)` (a descriptor `(0028,3002)` plus data
//! `(0028,3006)`) or a Presentation LUT Shape `(2050,0020)`. PS3.3 C.11.4
//! defines only two hardcopy print values for the shape: `IDENTITY` and
//! `LIN OD`; `INVERSE` is a softcopy value (C.11.6) and is rejected here.
//!
//! This module models and validates both; it does not render. `print::render`
//! applies `IDENTITY` unchanged and, when a sequence is present, maps each
//! output byte through the table. `LIN OD` is modelled and validated but not
//! applied (it needs the printer's optical-density response, which this
//! renderer does not have).

use crate::error::{DataError, Error};
use crate::model::dataset::Dataset;
use crate::model::item::DicomItem;
use crate::model::tag::Tag;

/// Print Presentation LUT Shape `(2050,0020)` values (PS3.3 C.11.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationLutShape {
    /// `IDENTITY`: values are used unchanged.
    Identity,
    /// `LIN OD`: linear optical density (film response).
    LinOd,
}

impl PresentationLutShape {
    /// Parses the CS value; trims and uppercases, rejects anything else.
    ///
    /// `INVERSE` is not a hardcopy print value (PS3.3 C.11.4 enumerates only
    /// `IDENTITY` and `LIN OD`), so it is rejected with a typed error.
    pub fn parse(text: &str) -> Result<Self, Error> {
        match text.trim().to_ascii_uppercase().as_str() {
            "IDENTITY" => Ok(PresentationLutShape::Identity),
            "LIN OD" => Ok(PresentationLutShape::LinOd),
            "INVERSE" => Err(data_error(
                "Presentation LUT Shape \"INVERSE\" is not a print value (PS3.3 C.11.4 allows IDENTITY and LIN OD; INVERSE is softcopy C.11.6)",
            )),
            other => Err(data_error(format!(
                "unknown Presentation LUT Shape \"{other}\""
            ))),
        }
    }

    /// The canonical CS spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            PresentationLutShape::Identity => "IDENTITY",
            PresentationLutShape::LinOd => "LIN OD",
        }
    }
}

/// One item of the Presentation LUT Sequence: descriptor `(0028,3002)` plus
/// data `(0028,3006)`, mirroring the VOI/modality LUT descriptor semantics.
#[derive(Debug, Clone)]
pub struct PresentationLutTable {
    first_mapped: i32,
    bits: u16,
    entries: Vec<i32>,
}

impl PresentationLutTable {
    /// Builds a table from a sequence item. Errors when the descriptor or data
    /// is missing/malformed or the entry count does not match.
    pub fn from_dataset(item: &Dataset) -> Result<Self, Error> {
        let descriptor = item
            .get_element(Tag::LUT_DESCRIPTOR)
            .map_err(|_| data_error("Presentation LUT Sequence item has no LUT Descriptor"))?;
        let desc = descriptor
            .value()
            .as_buffer()
            .ok_or_else(|| data_error("Presentation LUT Descriptor is not byte-backed"))?
            .data()?;
        let words = crate::pixel::lut_descriptor::parse_lut_descriptor(&desc)
            .ok_or_else(|| data_error("Presentation LUT Descriptor is shorter than 3 US values"))?;
        // PS3.3 C.11.4.1: all three descriptor values are always interpreted as
        // unsigned (the explicit VR used is always US), and a count of 0 means
        // 65536 entries.
        let count = words.count;
        // "The second Value is the first input value mapped, and shall always be
        // 0." A nonzero value is a broken presentation LUT, not a usable shift.
        let first_mapped = words.first_mapped as i32;
        if first_mapped != 0 {
            return Err(data_error(format!(
                "Presentation LUT Descriptor first mapped value {first_mapped} is not 0"
            )));
        }
        let bits = words.bits;
        // "It shall be between 10 and 16 inclusive."
        if !(10..=16).contains(&bits) {
            return Err(data_error(format!(
                "Presentation LUT Descriptor bit depth {bits} is not 10-16"
            )));
        }

        let data = element_bytes(item, Tag::LUT_DATA)?
            .ok_or_else(|| data_error("Presentation LUT Sequence item has no LUT Data"))?;

        let mut entries = Vec::with_capacity(count);
        if data.len() < count * 2 {
            return Err(data_error(format!(
                "Presentation LUT has {count} entries but only {} data bytes",
                data.len()
            )));
        }
        // "The LUT Data shall be stored in a format equivalent to 16 bits
        // allocated where the high bit is equal to bits stored - 1" for a
        // 12-bit entry is High Bit 11, i.e. a right-justified P-value in the
        // low `bits` bits (PS3.5 §8.1.1 Note 1). The unused high bits are masked
        // off rather than trusted to be zero.
        let mask = (1u32 << bits) - 1;
        for i in 0..count {
            let word = u16::from_ne_bytes([data[i * 2], data[i * 2 + 1]]);
            entries.push((u32::from(word) & mask) as i32);
        }
        Ok(PresentationLutTable {
            first_mapped,
            bits,
            entries,
        })
    }

    /// Number of LUT entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the table stores no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entry bit depth from the LUT Descriptor, 10-16.
    pub fn bits(&self) -> u16 {
        self.bits
    }

    /// First input value mapped by the descriptor; always `0` after validation.
    pub fn first_mapped(&self) -> i32 {
        self.first_mapped
    }

    /// The raw entry for `input`, or `None` outside `first_mapped..`.
    pub fn value_at(&self, input: i32) -> Option<i32> {
        let index = input - self.first_mapped;
        if index < 0 || index as usize >= self.entries.len() {
            return None;
        }
        Some(self.entries[index as usize])
    }

    /// Maps an 8-bit grey sample through the table to an 8-bit output byte.
    ///
    /// The sample is first scaled into the table's input domain: the
    /// descriptor's entry count *is* the number of possible input values
    /// (PS3.3 C.11.4.1: 256 entries for 8-bit input, 4096 for 12-bit input), and
    /// the print pipeline only carries 8-bit greys. Indexing a 4096-entry table
    /// with the raw byte would reach its first 256 entries and print nearly
    /// black. Samples clamp to the end entries; the P-value is rescaled from the
    /// descriptor's `bits` (the output precision).
    pub fn map_byte(&self, input: i32) -> u8 {
        let Some(value) = self.value_at_scaled(input) else {
            return 0;
        };
        let max = ((1u32 << self.bits) - 1) as f64;
        ((value as f64).clamp(0.0, max) * 255.0 / max).round() as u8
    }

    /// The entry for an 8-bit sample, scaled into the table's input domain and
    /// clamped to its ends.
    fn value_at_scaled(&self, input: i32) -> Option<i32> {
        let last = i32::try_from(self.entries.len().checked_sub(1)?).ok()?;
        let index = if last <= u8::MAX as i32 {
            // an 8-bit input domain: the sample already is the index
            input.clamp(0, last)
        } else {
            // a wider input domain (12-bit P-values): spread the 8-bit sample
            // across the whole table so a 4096-entry LUT is fully reachable
            ((input.clamp(0, u8::MAX as i32) as f64) * f64::from(last) / 255.0).round() as i32
        };
        Some(self.entries[index as usize])
    }
}

/// The presentation LUT carried by a Film Box: an optional table and/or shape.
///
/// A Presentation LUT SOP instance (PS3.4 F.1) is the same table plus a SOP
/// Class/Instance UID; [`FilmBox::resolve_presentation_lut`] resolves such an
/// instance from the film session when the film box references it through
/// `(2050,0500)` instead of embedding `(2050,0010)`.
///
/// [`FilmBox::resolve_presentation_lut`]: crate::print::models::FilmBox::resolve_presentation_lut
#[derive(Debug, Clone, Default)]
pub struct PresentationLut {
    shape: Option<PresentationLutShape>,
    table: Option<PresentationLutTable>,
    sop_instance_uid: Option<String>,
}

impl PresentationLut {
    /// Parses `(2050,0010)` and `(2050,0020)` from a film-box dataset, plus the
    /// SOP Instance UID `(0008,0018)` when the dataset is a Presentation LUT
    /// SOP instance.
    ///
    /// Missing attributes yield `None` fields; a malformed shape, an empty
    /// sequence or an inconsistent table is an error.
    pub fn from_dataset(dataset: &Dataset) -> Result<Self, Error> {
        let shape = match dataset.try_get_str(Tag::PRESENTATION_LUT_SHAPE) {
            Some(text) => Some(PresentationLutShape::parse(&text)?),
            None => None,
        };
        let table = match dataset.try_get_sequence(Tag::PRESENTATION_LUT_SEQUENCE) {
            Some(sequence) => {
                // PS3.3 C.11.4: "Only a single Item shall be included".
                if sequence.items().len() > 1 {
                    return Err(data_error(
                        "Presentation LUT Sequence shall contain a single item",
                    ));
                }
                let item = sequence
                    .items()
                    .first()
                    .ok_or_else(|| data_error("Presentation LUT Sequence has no item"))?;
                Some(PresentationLutTable::from_dataset(item)?)
            }
            None => None,
        };
        let sop_instance_uid = dataset.try_get_str(Tag::SOP_INSTANCE_UID);
        Ok(PresentationLut {
            shape,
            table,
            sop_instance_uid,
        })
    }

    /// The SOP Instance UID `(0008,0018)` of a Presentation LUT SOP instance.
    pub fn sop_instance_uid(&self) -> Option<String> {
        self.sop_instance_uid.clone()
    }

    /// The Presentation LUT Shape (`(2050,0020)`), when present.
    pub fn shape(&self) -> Option<PresentationLutShape> {
        self.shape
    }

    /// The embedded Presentation LUT Sequence table (`(2050,0010)`), when present.
    pub fn table(&self) -> Option<&PresentationLutTable> {
        self.table.as_ref()
    }

    /// True when neither a shape nor a table is present.
    pub fn is_empty(&self) -> bool {
        self.shape.is_none() && self.table.is_none()
    }
}

fn element_bytes(dataset: &Dataset, tag: Tag) -> Result<Option<Vec<u8>>, Error> {
    match dataset.item(&tag) {
        Some(DicomItem::Element(element)) => match element.value().as_buffer() {
            Some(buffer) => Ok(Some(buffer.data()?.to_vec())),
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

fn data_error(message: impl Into<String>) -> Error {
    Error::Data(DataError::Other {
        message: message.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::buffer::MemoryBuffer;
    use crate::model::element::DicomElement;
    use crate::model::vr::Vr;
    use crate::print::models::FilmBox;
    use std::sync::Arc;

    #[test]
    fn hardcopy_presentation_lut_shapes_parse_from_a_film_box() {
        for (text, expected) in [
            ("IDENTITY", PresentationLutShape::Identity),
            ("LIN OD", PresentationLutShape::LinOd),
        ] {
            let mut film = Dataset::new();
            film.insert_str(Tag::PRESENTATION_LUT_SHAPE, Vr::Cs, text);
            let lut = FilmBox::from_dataset(film).presentation_lut().unwrap();
            assert_eq!(lut.shape(), Some(expected));
            assert!(lut.table().is_none());
        }
        // canonical spelling round-trips, and an unknown value is an error
        assert_eq!(PresentationLutShape::LinOd.as_str(), "LIN OD");
        assert_eq!(PresentationLutShape::Identity.as_str(), "IDENTITY");

        // PS3.3 C.11.4 enumerates only IDENTITY and LIN OD for print; INVERSE
        // is the softcopy shape (C.11.6) and must not be accepted here.
        let mut inverse = Dataset::new();
        inverse.insert_str(Tag::PRESENTATION_LUT_SHAPE, Vr::Cs, "INVERSE");
        let error = FilmBox::from_dataset(inverse)
            .presentation_lut()
            .expect_err("INVERSE is not a print LUT shape");
        assert!(error.to_string().contains("INVERSE"), "{error}");

        let mut bad = Dataset::new();
        bad.insert_str(Tag::PRESENTATION_LUT_SHAPE, Vr::Cs, "NOPE");
        assert!(FilmBox::from_dataset(bad).presentation_lut().is_err());
    }

    #[test]
    fn a_presentation_lut_sequence_is_parsed() {
        // 12-bit, 4 entries, first mapped 0: 0, 0x555, 0xAAA, 0xFFF (right-justified)
        let mut item = Dataset::new();
        let descriptor = [4u8, 0x00, 0x00, 0x00, 0x0C, 0x00]; // US 4, US 0, US 12
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DESCRIPTOR,
            Vr::Us,
            Arc::new(MemoryBuffer::from(descriptor.to_vec())),
        )));
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(vec![
                0x00u8, 0x00, 0x55, 0x05, 0xAA, 0x0A, 0xFF, 0x0F,
            ])),
        )));

        let mut film = Dataset::new();
        film.insert_sequence(Tag::PRESENTATION_LUT_SEQUENCE)
            .push(item);
        let lut = FilmBox::from_dataset(film).presentation_lut().unwrap();
        let table = lut.table().expect("table parsed");
        assert_eq!(table.len(), 4);
        assert_eq!(table.bits(), 12);
        assert_eq!(table.first_mapped(), 0);
        assert_eq!(table.value_at(2), Some(0xAAA));
        assert_eq!(table.map_byte(3), 255);
        assert_eq!(table.value_at(9), None);
    }

    #[test]
    fn a_truncated_presentation_lut_sequence_errors() {
        let mut item = Dataset::new();
        // descriptor says 4 entries at 16 bits, but only one 2-byte entry follows
        let descriptor = [4u8, 0x00, 0x00, 0x00, 0x10, 0x00];
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DESCRIPTOR,
            Vr::Us,
            Arc::new(MemoryBuffer::from(descriptor.to_vec())),
        )));
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(vec![0u8, 0])),
        )));
        let mut film = Dataset::new();
        film.insert_sequence(Tag::PRESENTATION_LUT_SEQUENCE)
            .push(item);
        assert!(FilmBox::from_dataset(film).presentation_lut().is_err());
    }

    #[test]
    fn a_us_descriptor_keeps_a_large_entry_count_unsigned() {
        let mut item = Dataset::new();
        // US entry count 65535 must not become signed -1 (and then count 1).
        let descriptor = [0xFF, 0xFF, 0x00, 0x00, 0x08, 0x00];
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DESCRIPTOR,
            Vr::Us,
            Arc::new(MemoryBuffer::from(descriptor.to_vec())),
        )));
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(vec![0u8])),
        )));

        let mut film = Dataset::new();
        film.insert_sequence(Tag::PRESENTATION_LUT_SEQUENCE)
            .push(item);
        assert!(FilmBox::from_dataset(film).presentation_lut().is_err());
    }

    fn film_with_lut_item(item: Dataset) -> Result<PresentationLut, Error> {
        let mut film = Dataset::new();
        film.insert_sequence(Tag::PRESENTATION_LUT_SEQUENCE)
            .push(item);
        FilmBox::from_dataset(film).presentation_lut()
    }

    fn lut_item(descriptor: &[u8], data: &[u8], data_vr: Vr) -> Dataset {
        let mut item = Dataset::new();
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DESCRIPTOR,
            Vr::Us,
            Arc::new(MemoryBuffer::from(descriptor.to_vec())),
        )));
        if !data.is_empty() {
            item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
                Tag::LUT_DATA,
                data_vr,
                Arc::new(MemoryBuffer::from(data.to_vec())),
            )));
        }
        item
    }

    #[test]
    fn malformed_presentation_lut_items_are_rejected() {
        // no descriptor at all
        assert!(film_with_lut_item(Dataset::new()).is_err());

        // descriptor shorter than three US values
        assert!(film_with_lut_item(lut_item(&[1, 0, 0], &[0], Vr::Ow)).is_err());

        // PS3.3 C.11.4.1: the bit depth is 10-16 inclusive, never 8.
        assert!(film_with_lut_item(lut_item(&[1, 0, 0, 0, 8, 0], &[0, 0], Vr::Ow)).is_err());
        assert!(film_with_lut_item(lut_item(&[1, 0, 0, 0, 9, 0], &[0, 0], Vr::Ow)).is_err());
        assert!(film_with_lut_item(lut_item(&[1, 0, 0, 0, 17, 0], &[0, 0], Vr::Ow)).is_err());

        // the first mapped value "shall always be 0"
        assert!(film_with_lut_item(lut_item(&[1, 5, 0, 0, 12, 0], &[0, 0], Vr::Ow)).is_err());

        // no data element
        assert!(film_with_lut_item(lut_item(&[1, 0, 0, 0, 16, 0], &[], Vr::Ow)).is_err());
    }

    #[test]
    fn a_truncated_16_bit_table_of_exactly_count_bytes_is_rejected() {
        // Descriptor: 4 entries at 16 bits, but LUT Data is only 4 bytes (== the
        // entry count). The old width-from-length rule read it as 8-bit data; the
        // width must come from the descriptor's bit depth.
        assert!(
            film_with_lut_item(lut_item(&[4, 0, 0, 0, 16, 0], &[1, 0, 2, 0], Vr::Ow)).is_err(),
            "a 16-bit table needs 8 data bytes for 4 entries"
        );
        // two bytes per entry is the only legal length, whatever the bit depth
        assert!(film_with_lut_item(lut_item(
            &[4, 0, 0, 0, 12, 0],
            &[1, 0, 2, 0, 3, 0, 4, 0],
            Vr::Ow
        ))
        .is_ok());
    }

    #[test]
    fn ten_to_sixteen_bit_tables_produce_expected_bytes() {
        // 12-bit, four entries right-justified in 16-bit words: 0, 0x555, 0xAAA, 0xFFF
        let table = film_with_lut_item(lut_item(
            &[4, 0, 0, 0, 12, 0],
            &[0x00, 0x00, 0x55, 0x05, 0xAA, 0x0A, 0xFF, 0x0F],
            Vr::Ow,
        ))
        .unwrap()
        .table()
        .unwrap()
        .clone();
        assert_eq!(table.len(), 4);
        assert!(!table.is_empty());
        assert_eq!(table.first_mapped(), 0);
        assert_eq!(table.value_at(1), Some(0x555));
        assert_eq!(table.value_at(-1), None);
        assert_eq!(table.map_byte(0), 0);
        assert_eq!(table.map_byte(3), 255);

        // 16-bit unsigned entries are rescaled to 8 bits
        let table = film_with_lut_item(lut_item(
            &[2, 0, 0, 0, 16, 0],
            &[0x00, 0x00, 0xFF, 0xFF],
            Vr::Ow,
        ))
        .unwrap()
        .table()
        .unwrap()
        .clone();
        assert_eq!(table.bits(), 16);
        assert_eq!(table.map_byte(0), 0);
        assert_eq!(table.map_byte(1), 255);
    }

    #[test]
    fn a_twelve_bit_descriptor_parses_via_the_16_bit_path() {
        // PS3.3 C.11.4 allows 10-16 bits per entry, stored right-justified in
        // 16-bit words; the unused high bits are ignored. A 12-bit descriptor
        // must parse, not be rejected.
        let table = film_with_lut_item(lut_item(
            &[2, 0, 0, 0, 12, 0],
            &[0x00, 0x00, 0xFF, 0xFF],
            Vr::Ow,
        ))
        .unwrap()
        .table()
        .unwrap()
        .clone();
        assert_eq!(table.bits(), 12);
        assert_eq!(table.len(), 2);
        assert_eq!(table.value_at(1), Some(0x0FFF), "right-justified 4095");
        assert_eq!(table.map_byte(0), 0);
        assert_eq!(table.map_byte(1), 255, "4095 is the 12-bit maximum");
    }

    #[test]
    fn a_film_box_without_presentation_lut_attributes_is_empty() {
        let lut = FilmBox::from_dataset(Dataset::new())
            .presentation_lut()
            .unwrap();
        assert!(lut.is_empty());
        assert!(lut.shape().is_none());
        assert!(lut.table().is_none());
    }
    #[test]
    fn out_of_range_inputs_clamp_to_the_end_entries() {
        // PS3.3 C.11.4.1: the first mapped value is always 0; inputs outside the
        // table clamp to its first/last entry. 12-bit entries 100 and 200 are
        // right-justified in 16-bit words (0x0064, 0x00C8).
        let mut item = Dataset::new();
        let descriptor = [2u8, 0x00, 0x00, 0x00, 0x0C, 0x00]; // US 2, first 0, 12 bits
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DESCRIPTOR,
            Vr::Us,
            Arc::new(MemoryBuffer::from(descriptor.to_vec())),
        )));
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(vec![0x64u8, 0x00, 0xC8, 0x00])),
        )));
        let mut film = Dataset::new();
        film.insert_sequence(Tag::PRESENTATION_LUT_SEQUENCE)
            .push(item);
        let table = FilmBox::from_dataset(film)
            .presentation_lut()
            .unwrap()
            .table()
            .cloned()
            .unwrap();
        assert_eq!(table.value_at(0), Some(100));
        assert_eq!(table.value_at(1), Some(200));
        assert_eq!(table.map_byte(0), 6, "100 out of the 4095 output range");
        assert_eq!(table.map_byte(1), 12, "200 out of the 4095 output range");
        assert_eq!(
            table.map_byte(99),
            12,
            "past the table clamps to the last entry"
        );
        assert_eq!(
            table.map_byte(-5),
            6,
            "below the table clamps to the first entry"
        );
    }

    #[test]
    fn a_wide_input_domain_spreads_the_eight_bit_sample_over_the_table() {
        // 4096 entries, entry i = i (12-bit P-values): the table is sized for a
        // 12-bit input, so the 8-bit sample 128 must reach entry 2055 instead of
        // stopping at entry 128.
        let mut item = Dataset::new();
        let descriptor = [0x00u8, 0x10, 0x00, 0x00, 0x0C, 0x00]; // US 4096, 0, 12 bits
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DESCRIPTOR,
            Vr::Us,
            Arc::new(MemoryBuffer::from(descriptor.to_vec())),
        )));
        let mut data = Vec::new();
        for value in 0..4096u16 {
            data.extend_from_slice(&value.to_ne_bytes());
        }
        item.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::LUT_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(data)),
        )));
        let mut film = Dataset::new();
        film.insert_sequence(Tag::PRESENTATION_LUT_SEQUENCE)
            .push(item);
        let table = FilmBox::from_dataset(film)
            .presentation_lut()
            .unwrap()
            .table()
            .cloned()
            .unwrap();
        assert_eq!(table.len(), 4096);
        assert_eq!(table.map_byte(0), 0);
        assert_eq!(table.map_byte(128), 128, "entry 2055, not entry 128");
        assert_eq!(table.map_byte(255), 255);
    }
}
