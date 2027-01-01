//! Dataset-building parse observer (RD-02).

use crate::encoding::charset::{charset_encoding, decode_multi_charset_for_vr};
use crate::error::{DataError, Error};
use crate::io::reader::{ParseContext, ParseObserver};
use crate::model::buffer::SharedBuffer;
use crate::model::element::DicomElement;
use crate::model::item::{DicomFragmentSequence, DicomItem, DicomSequence};
use crate::model::tag::Tag;
use crate::model::transfer_syntax::TransferSyntax;
use crate::model::vr::Vr;
use crate::Dataset;
use std::sync::Arc;

/// Builds a [`Dataset`] from parser events: keeps a dataset stack for
/// sequence nesting, tracks SpecificCharacterSet per level and rejects
/// fragment sequences with non-OB/OW VRs.
#[derive(Debug)]
pub struct DatasetBuilder {
    root: Dataset,
    /// Innermost-first dataset stack; empty means the root.
    dataset_stack: Vec<Dataset>,
    /// Open sequences, innermost last.
    sequence_stack: Vec<DicomSequence>,
    /// Open fragment sequences (no nesting inside them).
    fragment_stack: Vec<DicomFragmentSequence>,
    /// A fragment of the sequence being read was dropped by the skip policy, so
    /// the whole item must be withheld (M1; fo-dicom's reader observer does the
    /// same for a null fragment buffer).
    fragment_skipped: bool,
    /// Basic offset table decoded from fragment 0, applied once all
    /// fragments are in (the wire table is authoritative, so it must not be
    /// recomputed by `push_fragment`).
    fragment_offset_table: Option<Vec<u32>>,
    /// Active charset per nesting level, parallel to the dataset stack.
    charset_stack: Vec<&'static encoding_rs::Encoding>,
    /// Decoding fallback used when a level has no (0008,0005), in priority
    /// order (H1, fo-dicom `FallbackEncodings`). Empty means the default
    /// repertoire (ISO-IR 6).
    fallback_encodings: Vec<&'static encoding_rs::Encoding>,
    /// Declared wire length of each fragment in the open fragment sequence,
    /// parallel to that sequence's fragments. Used to match a Basic Offset
    /// Table written with odd (non-conformant) fragment lengths.
    fragment_wire_lengths: Vec<u64>,
}

impl Default for DatasetBuilder {
    fn default() -> Self {
        DatasetBuilder::with_transfer_syntax(Dataset::new().transfer_syntax())
    }
}

impl DatasetBuilder {
    /// Builder for a dataset encoded with `syntax`.
    pub fn with_transfer_syntax(syntax: Arc<TransferSyntax>) -> Self {
        Self::with_transfer_syntax_and_fallback(syntax, Vec::new())
    }

    /// Builder for a dataset encoded with `syntax`, decoding text that has no
    /// (0008,0005) with `fallback` (H1; fo-dicom
    /// `DicomFile.Open(..., Encoding fallbackEncoding)`). The list is also
    /// stored on the built dataset so a save re-encodes with it.
    pub fn with_transfer_syntax_and_fallback(
        syntax: Arc<TransferSyntax>,
        fallback: Vec<&'static encoding_rs::Encoding>,
    ) -> Self {
        let mut root = Dataset::with_transfer_syntax(syntax);
        // lenient reading: parsed datasets never validate on insert (M3)
        root.set_validation(false);
        root.set_fallback_encodings(fallback.clone());
        let first = fallback
            .first()
            .copied()
            .unwrap_or_else(|| charset_encoding("ISO_IR 6"));
        DatasetBuilder {
            root,
            dataset_stack: Vec::new(),
            sequence_stack: Vec::new(),
            fragment_stack: Vec::new(),
            fragment_skipped: false,
            fragment_offset_table: None,
            charset_stack: vec![first],
            fallback_encodings: fallback,
            fragment_wire_lengths: Vec::new(),
        }
    }

    /// An empty builder with the default dataset transfer syntax and no
    /// fallback encoding; the same configuration as `DatasetBuilder::default()`.
    pub fn new() -> Self {
        DatasetBuilder::default()
    }

    /// Takes the built root dataset.
    pub fn into_dataset(self) -> Dataset {
        self.root
    }

    fn current(&mut self) -> &mut Dataset {
        self.dataset_stack.last_mut().unwrap_or(&mut self.root)
    }

    fn current_charset(&self) -> &'static encoding_rs::Encoding {
        self.charset_stack
            .last()
            .copied()
            .unwrap_or_else(|| charset_encoding("ISO_IR 6"))
    }

    fn charset_of(value: &str) -> Option<&'static encoding_rs::Encoding> {
        // PS3.5 §6.1.2.5.4 / CP-965: a leading empty term declares the default
        // repertoire (ISO-IR 6); the remaining terms are alternates reached by
        // an ISO 2022 escape, never the governing encoding.
        let first = value.split('\\').next().unwrap_or("").trim();
        Some(if first.is_empty() {
            charset_encoding("ISO_IR 6")
        } else {
            charset_encoding(first)
        })
    }

    /// Decodes raw value bytes with the active charset (ENC-02).
    fn decode_str(&self, bytes: &[u8], vr: Vr) -> String {
        decode_multi_charset_for_vr(bytes, self.current_charset(), vr)
    }
}

impl ParseObserver for DatasetBuilder {
    fn materializes_text(&self) -> bool {
        true
    }

    fn on_element(
        &mut self,
        _ctx: &ParseContext,
        tag: &Tag,
        vr: Vr,
        buffer: SharedBuffer,
    ) -> Result<(), Error> {
        // SpecificCharacterSet: ASCII by definition, and it governs this
        // level plus nested items that do not override it. Only a text VR can
        // select a charset; a non-conformant binary/UN encoding is stored
        // as-is instead of being re-labelled CS and decoded as text.
        if tag.group() == 0x0008 && tag.element() == 0x0005 {
            if matches!(vr, Vr::Cs | Vr::Lo | Vr::Sh) {
                let text = String::from_utf8_lossy(&buffer.data()?).into_owned();
                let text = trim_value_padding(vr, text);
                let enc = Self::charset_of(&text).unwrap_or_else(|| charset_encoding("ISO_IR 6"));
                if let Some(top) = self.charset_stack.last_mut() {
                    *top = enc;
                }
                self.current().insert_str(tag.clone(), vr, text);
            } else {
                self.current()
                    .insert_or_update(DicomItem::Element(DicomElement::new_bytes(
                        tag.clone(),
                        vr,
                        buffer,
                    )));
            }
            return Ok(());
        }

        let element = if vr == Vr::Ur {
            // UR is UTF-8 regardless of (0008,0005) (PS3.5 §6.2).
            let text = String::from_utf8_lossy(&buffer.data()?).into_owned();
            DicomElement::new_str(tag.clone(), vr, trim_value_padding(vr, text))
        } else if vr.is_string() {
            let text = self.decode_str(&buffer.data()?, vr);
            DicomElement::new_str(tag.clone(), vr, trim_value_padding(vr, text))
        } else {
            DicomElement::new_bytes(tag.clone(), vr, buffer)
        };
        self.current().insert_or_update(DicomItem::Element(element));
        Ok(())
    }

    fn on_begin_sequence(
        &mut self,
        _ctx: &ParseContext,
        tag: &Tag,
        _defined_length: Option<u32>,
    ) -> Result<(), Error> {
        self.sequence_stack.push(DicomSequence::new(tag.clone()));
        Ok(())
    }

    fn on_begin_sequence_item(
        &mut self,
        _ctx: &ParseContext,
        _defined_length: Option<u32>,
    ) -> Result<(), Error> {
        let mut ds = Dataset::with_transfer_syntax(self.current().transfer_syntax());
        // lenient reading: parsed datasets never validate on insert (M3)
        ds.set_validation(false);
        ds.set_fallback_encodings(self.fallback_encodings.clone());
        self.dataset_stack.push(ds);
        // nested items inherit the enclosing charset until they override it
        let inherited = self.current_charset();
        self.charset_stack.push(inherited);
        Ok(())
    }

    fn on_end_sequence_item(&mut self, _ctx: &ParseContext) -> Result<(), Error> {
        let item = self.dataset_stack.pop().ok_or_else(|| {
            Error::Data(DataError::Other {
                message: "sequence item stack underflow".into(),
            })
        })?;
        if self.charset_stack.len() > 1 {
            self.charset_stack.pop();
        }
        if let Some(seq) = self.sequence_stack.last_mut() {
            seq.push(item);
        }
        Ok(())
    }

    fn on_end_sequence(&mut self, _ctx: &ParseContext) -> Result<(), Error> {
        let seq = self.sequence_stack.pop().ok_or_else(|| {
            Error::Data(DataError::Other {
                message: "sequence stack underflow".into(),
            })
        })?;
        self.current().insert_or_update(DicomItem::Sequence(seq));
        Ok(())
    }

    fn on_begin_fragment(
        &mut self,
        _ctx: &ParseContext,
        tag: &Tag,
        vr: Vr,
        offset_table: Vec<u32>,
    ) -> Result<(), Error> {
        if !matches!(vr, Vr::Ob | Vr::Ow) {
            // fo-dicom's DicomDatasetReaderObserver leaves the fragment null
            // and skips the whole sequence; a malformed undefined-length value
            // must not make the file unreadable.
            tracing::warn!(
                tag = %crate::error::TagRef(tag.group(), tag.element()),
                vr = vr.code(),
                "undefined-length value is not OB/OW; fragment sequence skipped"
            );
            self.fragment_offset_table = None;
            return Ok(());
        }
        if self.fragment_skipped {
            // a skipped fragment already invalidated this sequence: fo-dicom
            // never adds a sequence with a missing fragment (M1)
            self.fragment_offset_table = None;
            return Ok(());
        }
        self.fragment_offset_table = Some(offset_table);
        self.fragment_stack
            .push(DicomFragmentSequence::new(tag.clone(), vr));
        self.fragment_wire_lengths.clear();
        Ok(())
    }

    fn on_fragment(&mut self, _ctx: &ParseContext, buffer: SharedBuffer) -> Result<(), Error> {
        if let Some(f) = self.fragment_stack.last_mut() {
            // the wire's own offset table replaces any computed one
            f.push_fragment_raw(buffer);
        }
        Ok(())
    }

    fn on_fragment_with_length(
        &mut self,
        ctx: &ParseContext,
        buffer: SharedBuffer,
        declared_length: u64,
    ) -> Result<(), Error> {
        if let Some(f) = self.fragment_stack.last_mut() {
            f.push_fragment_raw(buffer);
            self.fragment_wire_lengths.push(declared_length);
        } else {
            return self.on_fragment(ctx, buffer);
        }
        Ok(())
    }

    fn on_fragment_skipped(&mut self, _ctx: &ParseContext) -> Result<(), Error> {
        self.fragment_skipped = true;
        Ok(())
    }

    fn on_end_fragment(&mut self, _ctx: &ParseContext) -> Result<(), Error> {
        if self.fragment_skipped {
            // withhold the incomplete sequence entirely (M1)
            self.fragment_skipped = false;
            self.fragment_offset_table = None;
            self.fragment_stack.pop();
            return Ok(());
        }
        let Some(mut frags) = self.fragment_stack.pop() else {
            // the fragment sequence was skipped at begin time
            return Ok(());
        };
        let wire_lengths = if !self.fragment_wire_lengths.is_empty()
            && self.fragment_wire_lengths.len() == frags.fragments().len()
        {
            std::mem::take(&mut self.fragment_wire_lengths)
        } else {
            self.fragment_wire_lengths.clear();
            Vec::new()
        };
        if let Some(table) = self.fragment_offset_table.take() {
            if wire_lengths.is_empty() {
                frags.set_offset_table(table);
            } else {
                frags.set_parsed_offset_table(table, &wire_lengths);
            }
        }
        self.current().insert_or_update(DicomItem::Fragments(frags));
        Ok(())
    }
}

/// Strips the value padding (PS3.5 §6.2): UI pads with NUL, string VRs with a
/// space, and at most **one** pad character is ever added.
///
/// Removing exactly one is all a round-trip needs. Stripping every trailing pad
/// character destroyed content: a value ending in two spaces of its own is
/// stored as those two spaces plus one pad byte, and the old loop ate all three.
/// (A value whose content ends in a single space at even length is inherently
/// ambiguous on the wire - that space is the padding - so nothing can tell it
/// apart from a padded value.
///
fn trim_value_padding(vr: Vr, mut text: String) -> String {
    let trimmed = crate::model::padding::trim_string_padding(vr, &text);
    if trimmed.len() == text.len() {
        return text;
    }
    // Trailing padding (every VR except AE/UI with no leading blanks) keeps
    // the start pointer: shorten the existing allocation instead of copying.
    if trimmed.as_ptr() == text.as_ptr() {
        text.truncate(trimmed.len());
        text
    } else {
        trimmed.to_string()
    }
}

/// Convenience: parse a byte slice into a dataset. Deflated transfer
/// syntaxes are inflated first (RD-04/T10).
pub fn parse_dataset_bytes(bytes: &[u8], syntax: &TransferSyntax) -> Result<Dataset, Error> {
    let owned;
    let bytes = if syntax.is_deflate() {
        owned = crate::io::reader::inflate(bytes)?;
        &owned[..]
    } else {
        bytes
    };
    let mut source =
        crate::io::byte_source::ByteSourceReader::new(std::io::Cursor::new(bytes), syntax.endian());
    let reader = crate::io::reader::DicomReader::default();
    let mut builder = DatasetBuilder::with_transfer_syntax(Arc::new(syntax.clone()));
    reader.read(&mut source, syntax, &mut builder, None)?;
    Ok(builder.into_dataset())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ReaderError;
    use crate::model::transfer_syntax::{syntaxes, TransferSyntax};

    fn le() -> Arc<TransferSyntax> {
        syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone()
    }

    fn implicit() -> Arc<TransferSyntax> {
        syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone()
    }

    #[test]
    fn only_one_pad_character_is_stripped() {
        // PS3.5 §6.2: a value is padded with at most one character. Stripping
        // every trailing pad ate content: "abc  " (odd) is stored as
        // "abc  " + pad, and both content spaces must survive.
        let bytes = el_header(0x0008, 0x1030, "LO", b"abc   ");
        let ds = parse(&bytes, &le());
        assert_eq!(ds.get_str(Tag::STUDY_DESCRIPTION).unwrap(), "abc  ");

        // a single trailing pad is removed, as before
        let bytes = el_header(0x0008, 0x1030, "LO", b"abc ");
        let ds = parse(&bytes, &le());
        assert_eq!(ds.get_str(Tag::STUDY_DESCRIPTION).unwrap(), "abc");

        // a non-pad last byte is untouched
        let bytes = el_header(0x0008, 0x1030, "LO", b"abc x");
        let ds = parse(&bytes, &le());
        assert_eq!(ds.get_str(Tag::STUDY_DESCRIPTION).unwrap(), "abc x");
    }

    #[test]
    fn an_empty_first_charset_term_means_the_default_repertoire() {
        // PS3.5 §6.1.2.5.4 / CP-965: a leading empty term declares the default
        // repertoire; the remaining terms are only alternates reached by an
        // escape. Raw GBK bytes must therefore NOT decode as GBK.
        let mut bytes = el_header(0x0008, 0x0005, "CS", b"\\ISO 2022 IR 58 ");
        bytes.extend_from_slice(&el_header(0x0010, 0x0020, "LO", &[0xD5, 0xC5]));
        let ds = parse(&bytes, &le());
        assert_eq!(
            ds.get_str(Tag::PATIENT_ID).unwrap(),
            "\u{D5}\u{C5}",
            "the default repertoire decodes the raw bytes, not GBK"
        );

        // With the GBK designation the same bytes decode as Chinese.
        let mut bytes = el_header(0x0008, 0x0005, "CS", b"\\ISO 2022 IR 58 ");
        bytes.extend_from_slice(&el_header(
            0x0010,
            0x0020,
            "LO",
            &[0x1B, 0x24, 0x29, 0x41, 0xD5, 0xC5],
        ));
        let ds = parse(&bytes, &le());
        assert_eq!(
            ds.get_str(Tag::PATIENT_ID).unwrap(),
            "张",
            "an ESC $) A designation switches to GBK"
        );
    }

    #[test]
    fn a_binary_specific_character_set_keeps_its_vr() {
        // A non-conformant (0008,0005) encoded as OB must not be re-labelled CS
        // and decoded as text; its bytes are opaque and it selects no charset.
        let mut bytes = el_long(0x0008, 0x0005, "OB", &[0xFF, 0xFE, 0x00, 0x80]);
        bytes.extend_from_slice(&el_header(0x0010, 0x0010, "PN", b"Doe^John"));
        let ds = parse(&bytes, &le());
        let element = ds
            .items()
            .find(|item| item.tag() == &Tag::SPECIFIC_CHARACTER_SET)
            .and_then(|item| match item {
                crate::model::item::DicomItem::Element(element) => Some(element),
                _ => None,
            })
            .expect("the character set element is present");
        assert_eq!(element.vr(), Vr::Ob, "the original VR is preserved");
        assert_eq!(
            element.value().as_buffer().unwrap().size(),
            4,
            "the raw bytes are kept"
        );
        assert_eq!(
            ds.get_str(Tag::PATIENT_NAME).unwrap(),
            "Doe^John",
            "parsing continues with the default repertoire"
        );
    }

    #[test]
    fn sv_and_uv_accept_standard_and_legacy_lengths() {
        fn long_elem(
            group: u16,
            element: u16,
            vr: &[u8; 2],
            len_field: &[u8],
            value: &[u8],
        ) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(vr);
            out.extend_from_slice(len_field);
            out.extend_from_slice(value);
            out
        }
        fn read_bytes(bytes: &[u8]) -> Vec<u8> {
            let ds = parse_dataset_bytes(bytes, &le()).unwrap();
            match ds.item(&Tag::new(0x0028, 0x3002)) {
                Some(crate::model::item::DicomItem::Element(e)) => {
                    e.value().as_buffer().unwrap().data().unwrap().into_owned()
                }
                _ => panic!("SV element missing"),
            }
        }
        let value = (-3i16).to_le_bytes();
        // standard SV: reserved(2 bytes) + u32 length
        let standard = long_elem(0x0028, 0x3002, b"SV", &[0, 0, 2, 0, 0, 0], &value);
        assert_eq!(read_bytes(&standard), value.to_vec());
        // legacy SV (old fo-dicom): a bare u16 length, no reserved field
        let legacy = long_elem(0x0028, 0x3002, b"SV", &[2, 0], &value);
        assert_eq!(read_bytes(&legacy), value.to_vec());
    }

    fn el_header(group: u16, element: u16, vr: &str, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&group.to_le_bytes());
        out.extend_from_slice(&element.to_le_bytes());
        out.extend_from_slice(vr.as_bytes());
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value);
        out
    }

    fn el_long(group: u16, element: u16, vr: &str, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&group.to_le_bytes());
        out.extend_from_slice(&element.to_le_bytes());
        out.extend_from_slice(vr.as_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(value);
        out
    }

    fn item(content: &[u8], undefined: bool) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        if undefined {
            out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            out.extend_from_slice(content);
            out.extend_from_slice(&0xFFFEu16.to_le_bytes());
            out.extend_from_slice(&0xE00Du16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        } else {
            out.extend_from_slice(&(content.len() as u32).to_le_bytes());
            out.extend_from_slice(content);
        }
        out
    }

    fn sequence_delimiter() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE0DDu16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    fn parse(bytes: &[u8], syntax: &Arc<TransferSyntax>) -> Dataset {
        parse_dataset_bytes(bytes, syntax).unwrap()
    }

    #[test]
    fn undefined_length_un_is_read_as_an_implicit_vr_sequence() {
        // PS3.5 §6.2.2 / CP-246: a UN element with an undefined length holds a
        // sequence whose items are Implicit VR Little Endian, so the item-shaped
        // value is kept as a sequence instead of being dropped.
        let mut bytes = Vec::new();
        // (0044,1001) UN with undefined length, then an empty item and one item
        // holding four bytes, then the sequence delimiter
        bytes.extend_from_slice(&[
            0x44, 0x00, 0x01, 0x10, b'U', b'N', 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        bytes.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0x00, 0x00, 0x00, 0x00]);
        bytes.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0x04, 0x00, 0x00, 0x00]);
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0x00, 0x00, 0x00, 0x00]);
        bytes.extend_from_slice(&el_header(0x0010, 0x0010, "PN", b"Doe^John"));

        let ds = parse(&bytes, &le());
        let seq = ds
            .try_get_sequence(Tag::new(0x0044, 0x1001))
            .expect("UN with undefined length is a sequence");
        assert_eq!(seq.items().len(), 2);
        assert_eq!(ds.get_str(Tag::PATIENT_NAME).unwrap(), "Doe^John");
    }

    #[test]
    fn explicit_le_basic_elements() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&el_header(0x0010, 0x0010, "PN", b"Doe^John"));
        bytes.extend_from_slice(&el_header(0x0010, 0x0020, "LO", b"PID-1"));
        bytes.extend_from_slice(&el_header(0x0028, 0x0010, "IS", b"512"));
        let ds = parse(&bytes, &le());
        assert_eq!(ds.get_str(Tag::PATIENT_NAME).unwrap(), "Doe^John");
        assert_eq!(ds.get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
        let rows: u16 = ds.get(Tag::ROWS).unwrap();
        assert_eq!(rows, 512);
    }

    #[test]
    fn implicit_le_with_dictionary_vr() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(&0x0020u16.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(b"PID-1");
        // group length: implicit resolves to UL (T9 shape)
        bytes.extend_from_slice(&0x0008u16.to_le_bytes());
        bytes.extend_from_slice(&0x0000u16.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&12u32.to_le_bytes());
        let ds = parse(&bytes, &implicit());
        assert_eq!(ds.get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
        let gl: u32 = ds.get(Tag::new(0x0008, 0x0000)).unwrap();
        assert_eq!(gl, 12, "group length reads as UL (T9 shape)");
    }

    #[test]
    fn t1_two_space_vr_uses_dictionary() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(&0x0020u16.to_le_bytes());
        bytes.extend_from_slice(b"  "); // not a valid VR
        bytes.extend_from_slice(&5u16.to_le_bytes());
        bytes.extend_from_slice(b"PID-1");
        let ds = parse(&bytes, &le());
        assert_eq!(
            ds.get_str(Tag::PATIENT_ID).unwrap(),
            "PID-1",
            "T1: dictionary VR"
        );
    }

    #[test]
    fn t1_unknown_private_two_space_vr_uses_un_long_form() {
        // A private tag with no dictionary row has no VR to borrow for the
        // length width. T1's fallback is UN, whose explicit encoding uses the
        // long form (reserved + 32-bit length), never the 16-bit form.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0029u16.to_le_bytes());
        bytes.extend_from_slice(&0x1001u16.to_le_bytes());
        bytes.extend_from_slice(b"  ");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        let ds = parse(&bytes, &le());
        match ds.item(&Tag::new(0x0029, 0x1001)) {
            Some(crate::model::item::DicomItem::Element(element)) => {
                assert_eq!(element.vr(), Vr::Un);
                assert_eq!(
                    element
                        .value()
                        .as_buffer()
                        .unwrap()
                        .data()
                        .unwrap()
                        .as_ref(),
                    &[1, 2, 3, 4]
                );
            }
            other => panic!("expected UN element, got {other:?}"),
        }
    }

    #[test]
    fn t2_garbage_vr_falls_back_to_implicit() {
        // Real T2 shape: an implicit-VR element inside a dataset the parser
        // believes is explicit. The 4-byte length's leading bytes are not a
        // VR, so the parser rewinds and reads this element implicitly.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(&0x0020u16.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes()); // 05 00 00 00
        bytes.extend_from_slice(b"PID-1");
        let ds = parse(&bytes, &le());
        assert_eq!(
            ds.get_str(Tag::PATIENT_ID).unwrap(),
            "PID-1",
            "T2: implicit fallback"
        );
    }

    #[test]
    fn t3_un_undefined_length_parsed_as_sq() {
        // (0008,1140) written with VR UN + undefined length containing one item
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0008u16.to_le_bytes());
        bytes.extend_from_slice(&0x1140u16.to_le_bytes());
        bytes.extend_from_slice(b"UN");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&item(&el_header(0x0008, 0x1150, "UI", b"1.2.3"), false));
        bytes.extend_from_slice(&sequence_delimiter());

        let ds = parse(&bytes, &le());
        let seq = ds.get_sequence(Tag::REFERENCED_IMAGE_SEQUENCE).unwrap();
        assert_eq!(seq.len(), 1, "T3: UN + undefined length reads as SQ");
        assert_eq!(
            seq.items()[0]
                .get_str(Tag::REFERENCED_SOP_CLASS_UID)
                .unwrap(),
            "1.2.3"
        );
    }

    #[test]
    fn defined_length_sequence_and_nesting() {
        let mut sq = Vec::new();
        sq.extend_from_slice(&item(&el_header(0x0008, 0x1150, "UI", b"1.2.3"), false));
        sq.extend_from_slice(&item(&el_header(0x0008, 0x1155, "UI", b"4.5.6"), false));
        sq.extend_from_slice(&sequence_delimiter());

        let mut bytes = el_long(0x0008, 0x1140, "SQ", &sq);
        // nested SQ: item containing an inner sequence
        let inner_sq = el_long(
            0x0008,
            0x1140,
            "SQ",
            &[item(&el_header(0x0008, 0x1150, "UI", b"7.8.9"), false)].concat(),
        );
        bytes.extend_from_slice(&item(&inner_sq, true));

        let ds = parse(&bytes, &le());
        let seq = ds.get_sequence(Tag::REFERENCED_IMAGE_SEQUENCE).unwrap();
        assert_eq!(seq.len(), 2);
        assert_eq!(
            seq.items()[0]
                .get_str(Tag::REFERENCED_SOP_CLASS_UID)
                .unwrap(),
            "1.2.3"
        );
        assert_eq!(
            seq.items()[1]
                .get_str(Tag::REFERENCED_SOP_INSTANCE_UID)
                .unwrap(),
            "4.5.6"
        );
    }

    #[test]
    fn nested_sequences_build_inner_datasets() {
        let inner = el_long(
            0x0008,
            0x1140,
            "SQ",
            &[item(&el_header(0x0008, 0x1150, "UI", b"1.2.3"), false)].concat(),
        );
        let bytes = item(&inner, false);
        let mut outer = el_long(0x0008, 0x1115, "SQ", &bytes);
        outer.extend_from_slice(&sequence_delimiter());
        let ds = parse(&outer, &le());
        let outer_seq = ds.get_sequence(Tag::REFERENCED_SERIES_SEQUENCE).unwrap();
        assert_eq!(outer_seq.len(), 1);
        let inner_seq = outer_seq.items()[0]
            .get_sequence(Tag::REFERENCED_IMAGE_SEQUENCE)
            .unwrap();
        assert_eq!(inner_seq.len(), 1);
        assert_eq!(
            inner_seq.items()[0]
                .get_str(Tag::REFERENCED_SOP_CLASS_UID)
                .unwrap(),
            "1.2.3"
        );
    }

    #[test]
    fn undefined_length_item_with_delimiter() {
        let mut bytes = el_long(0x0008, 0x1140, "SQ", &[]);
        bytes.truncate(bytes.len() - 4); // drop the defined length
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&item(&el_header(0x0008, 0x1150, "UI", b"1.2.3"), true));
        bytes.extend_from_slice(&sequence_delimiter());
        let ds = parse(&bytes, &le());
        let seq = ds.get_sequence(Tag::REFERENCED_IMAGE_SEQUENCE).unwrap();
        assert_eq!(seq.len(), 1);
        assert_eq!(
            seq.items()[0]
                .get_str(Tag::REFERENCED_SOP_CLASS_UID)
                .unwrap(),
            "1.2.3"
        );
    }

    #[test]
    fn fragments_with_offset_table() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x7FE0u16.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(b"OB");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // offset table: 1 entry = 0
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        // fragment 1
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&[0xAA, 0xBB]);
        bytes.extend_from_slice(&sequence_delimiter());

        let ds = parse(&bytes, &le());
        let frags = match ds.item(&Tag::PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => f,
            other => panic!("expected fragments, got {other:?}"),
        };
        assert_eq!(frags.offset_table(), &[0]);
        assert_eq!(frags.fragments().len(), 1);
        assert_eq!(&*frags.fragments()[0].data().unwrap(), &[0xAA, 0xBB]);
    }

    #[test]
    fn odd_length_fragment_is_padded_to_even() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x7FE0u16.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(b"OB");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // empty basic offset table
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        // a 3-byte (odd) fragment, non-conformant but tolerated
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        bytes.extend_from_slice(&sequence_delimiter());

        let ds = parse(&bytes, &le());
        let frags = match ds.item(&Tag::PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => f,
            other => panic!("expected fragments, got {other:?}"),
        };
        assert_eq!(frags.fragments().len(), 1);
        assert_eq!(
            &*frags.fragments()[0].data().unwrap(),
            &[0xAA, 0xBB, 0xCC, 0x00],
            "an odd fragment is exposed even-length with a zero pad"
        );
    }

    #[test]
    fn t5_orphan_item_treated_as_undefined_sq() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&el_header(0x0008, 0x1150, "UI", b"1.2.3"));
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE00Du16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&sequence_delimiter());

        let ds = parse(&bytes, &le());
        let seq = ds
            .get_sequence(Tag::ITEM)
            .expect("T5: orphan item becomes SQ");
        assert_eq!(
            seq.tag(),
            &Tag::new(0xFFFE, 0xE000),
            "PS3.5 §7.5 item identity"
        );
        assert_eq!(seq.len(), 1);
        assert_eq!(
            seq.items()[0]
                .get_str(Tag::REFERENCED_SOP_CLASS_UID)
                .unwrap(),
            "1.2.3"
        );
    }

    #[test]
    fn t5_orphan_sequence_collects_sibling_items() {
        let mut bytes = Vec::new();
        for uid in [b"1.2.3".as_slice(), b"1.2.4".as_slice()] {
            bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
            bytes.extend_from_slice(&0xE000u16.to_le_bytes());
            bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            bytes.extend_from_slice(&el_header(0x0008, 0x1150, "UI", uid));
            bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
            bytes.extend_from_slice(&0xE00Du16.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
        }
        bytes.extend_from_slice(&sequence_delimiter());

        let ds = parse(&bytes, &le());
        let seq = ds
            .get_sequence(Tag::ITEM)
            .expect("T5: orphan items become one anonymous SQ");
        assert_eq!(seq.len(), 2, "both sibling items belong to the sequence");
        assert_eq!(
            seq.items()[1]
                .get_str(Tag::REFERENCED_SOP_CLASS_UID)
                .unwrap(),
            "1.2.4"
        );
    }

    #[test]
    fn t6_missing_fragment_delimiter_tolerated() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x7FE0u16.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(b"OB");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&[1, 2]);
        // NO 0xE0DD delimiter — EOF

        let ds = parse(&bytes, &le());
        match ds.item(&Tag::PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => {
                assert_eq!(f.fragments().len(), 1, "T6: offset table is not a fragment");
            }
            other => panic!("expected fragments, got {other:?}"),
        }
    }

    #[test]
    fn t7_sequence_ends_where_item_expected() {
        // k-pacs style: undefined-length SQ whose last item is terminated by
        // the *sequence* delimiter instead of an item delimiter
        let mut bytes = el_long(0x0008, 0x1140, "SQ", &[]);
        bytes.truncate(bytes.len() - 4);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&el_header(0x0008, 0x1150, "UI", b"1.2.3"));
        // straight to the SQ delimiter, no FFFE,E00D
        bytes.extend_from_slice(&sequence_delimiter());
        // a following element must still be reachable
        bytes.extend_from_slice(&el_header(0x0010, 0x0020, "LO", b"PID-1"));

        let ds = parse(&bytes, &le());
        let seq = ds.get_sequence(Tag::REFERENCED_IMAGE_SEQUENCE).unwrap();
        assert_eq!(seq.len(), 1, "T7: unterminated item is accepted");
        assert_eq!(
            seq.items()[0]
                .get_str(Tag::REFERENCED_SOP_CLASS_UID)
                .unwrap(),
            "1.2.3"
        );
        assert_eq!(ds.get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
    }

    #[test]
    fn t9_group_length_with_un_vr_reads_as_ul() {
        // Explicit dataset where a group length carries VR UN (some old
        // writers did this); it must be read as UL so lengths stay numeric
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0008u16.to_le_bytes());
        bytes.extend_from_slice(&0x0000u16.to_le_bytes());
        bytes.extend_from_slice(b"UN");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&12u32.to_le_bytes());
        let ds = parse(&bytes, &le());
        let gl: u32 = ds.get(Tag::new(0x0008, 0x0000)).unwrap();
        assert_eq!(gl, 12, "T9: UN group length reads as UL");
    }

    #[test]
    fn t4_private_sq_with_explicit_inner_in_implicit_dataset() {
        // Implicit dataset holding a private undefined-length SQ whose inner
        // elements were written explicitly — the T4 probe must switch mode
        // for this subtree only, leaving the outer dataset implicit.
        let inner = el_header(0x0029, 0x1010, "LO", b"widget");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0029u16.to_le_bytes());
        bytes.extend_from_slice(&0x1001u16.to_le_bytes());
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&item(&inner, true));
        bytes.extend_from_slice(&sequence_delimiter());
        // a following implicit element proves the outer mode was restored
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(&0x0020u16.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(b"PID-1");

        let ds = parse(&bytes, &implicit());
        assert_eq!(
            ds.get_str(Tag::PATIENT_ID).unwrap(),
            "PID-1",
            "T4: outer mode restored"
        );
        let seq = ds
            .get_sequence(Tag::new(0x0029, 0x1001))
            .expect("T4: private SQ parsed");
        assert_eq!(seq.len(), 1);
        assert_eq!(
            seq.items()[0].get_str(Tag::new(0x0029, 0x1010)).unwrap(),
            "widget"
        );
    }

    #[test]
    fn t10_deflated_dataset_is_inflated() {
        use std::io::Write as _;
        let mut plain = Vec::new();
        plain.extend_from_slice(&el_header(0x0010, 0x0020, "LO", b"PID-1"));
        // PS3.5 A.5: the body is raw DEFLATE (RFC 1951), not zlib-wrapped
        let mut deflated = Vec::new();
        let mut encoder =
            flate2::write::DeflateEncoder::new(&mut deflated, flate2::Compression::default());
        encoder.write_all(&plain).unwrap();
        encoder.finish().unwrap();

        let syntax = syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let ds = parse(&deflated, &syntax);
        assert_eq!(
            ds.get_str(Tag::PATIENT_ID).unwrap(),
            "PID-1",
            "T10: transparent inflate"
        );
    }

    #[test]
    fn t10_zlib_wrapped_body_still_inflates() {
        // some non-conformant writers wrap the deflate body in zlib; the reader
        // falls back to the zlib decoder for those
        use std::io::Write as _;
        let mut plain = Vec::new();
        plain.extend_from_slice(&el_header(0x0010, 0x0020, "LO", b"PID-1"));
        let mut deflated = Vec::new();
        let mut encoder =
            flate2::write::ZlibEncoder::new(&mut deflated, flate2::Compression::default());
        encoder.write_all(&plain).unwrap();
        encoder.finish().unwrap();

        let syntax = syntaxes::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let ds = parse(&deflated, &syntax);
        assert_eq!(
            ds.get_str(Tag::PATIENT_ID).unwrap(),
            "PID-1",
            "zlib fallback inflate"
        );
    }

    #[test]
    fn t8_trailing_garbage_ignored() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&el_header(0x0010, 0x0020, "LO", b"PID-1"));
        bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let ds = parse(&bytes, &le());
        assert_eq!(ds.get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
        assert_eq!(ds.len(), 1, "T8: trailing garbage ignored");
    }

    #[test]
    fn private_creator_tracking_binds_tags() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&el_header(0x0029, 0x0010, "LO", b"ACME 1.2"));
        bytes.extend_from_slice(&el_header(0x0029, 0x1001, "LO", b"widget"));
        let ds = parse(&bytes, &le());
        let tag = ds
            .items()
            .find_map(|item| {
                let t = item.tag();
                if t.group() == 0x0029 && t.element() == 0x1001 {
                    Some(t.clone())
                } else {
                    None
                }
            })
            .expect("private tag present");
        assert_eq!(
            tag.private_creator().map(|c| c.as_str()),
            Some("ACME 1.2"),
            "RD-05: creator bound"
        );
        assert_eq!(ds.get_str(tag).unwrap(), "widget");
    }

    #[test]
    fn stop_predicate_rewinds() {
        let first = el_header(0x0008, 0x0050, "SH", b"ACC1");
        let second = el_header(0x0010, 0x0020, "LO", b"PID-1");
        let third = el_header(0x0010, 0x0010, "PN", b"Doe^John");
        let bytes: Vec<u8> = [first, second, third.clone()].concat();

        let mut source = crate::io::byte_source::ByteSourceReader::new(
            std::io::Cursor::new(bytes.clone()),
            crate::model::endian::Endian::Little,
        );
        let reader = crate::io::reader::DicomReader::default();
        let mut builder = DatasetBuilder::with_transfer_syntax(le());
        let stop = |state: &crate::io::reader::ParseState| state.tag == (0x0010, 0x0010);
        let outcome = reader
            .read(&mut source, &le(), &mut builder, Some(&stop))
            .unwrap();
        assert_eq!(outcome, crate::io::reader::ReadOutcome::Stopped);

        // everything before the stop tag is built; the stop tag is not
        let ds = builder.into_dataset();
        assert_eq!(ds.len(), 2);
        assert_eq!(ds.get_str(Tag::ACCESSION_NUMBER).unwrap(), "ACC1");
        assert_eq!(ds.get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
        assert!(!ds.contains(&Tag::PATIENT_NAME));
        // the source was rewound to the element start
        assert_eq!(
            source.position().unwrap(),
            (bytes.len() - third.len()) as u64
        );

        // resuming from there parses the remaining element
        let mut builder2 = DatasetBuilder::with_transfer_syntax(le());
        let outcome = reader
            .read(&mut source, &le(), &mut builder2, None)
            .unwrap();
        assert_eq!(outcome, crate::io::reader::ReadOutcome::Success);
        let resumed = builder2.into_dataset();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed.get_str(Tag::PATIENT_NAME).unwrap(), "Doe^John");
    }

    fn runaway_nesting_bytes(max: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        for _ in 0..(max + 10) {
            bytes.extend_from_slice(&0x0008u16.to_le_bytes());
            bytes.extend_from_slice(&0x1140u16.to_le_bytes());
            bytes.extend_from_slice(b"UN");
            bytes.extend_from_slice(&[0, 0]);
            bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
            bytes.extend_from_slice(&0xE000u16.to_le_bytes());
            bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn depth_guard_rejects_runaway_nesting() {
        let max = crate::io::reader::DicomReader::default().max_depth;
        let bytes = runaway_nesting_bytes(max);
        let result = parse_dataset_bytes(&bytes, &le());
        assert!(
            matches!(result, Err(Error::Reader(ReaderError::TooDeep { .. }))),
            "depth cap fires"
        );
    }

    #[test]
    fn deep_nesting_uses_bounded_thread_stack() {
        // The parser keeps its active levels on the heap, so nesting up to
        // max_depth must fit a thread stack far smaller than the old recursive
        // frames needed. 512 KiB catches a return to per-level recursion while
        // staying generous for every target's thread bootstrap overhead.
        let handle = std::thread::Builder::new()
            .name("deep-nesting".into())
            .stack_size(512 * 1024)
            .spawn(|| {
                let max = crate::io::reader::DicomReader::default().max_depth;
                let bytes = runaway_nesting_bytes(max);
                let result = parse_dataset_bytes(&bytes, &le());
                assert!(
                    matches!(result, Err(Error::Reader(ReaderError::TooDeep { .. }))),
                    "depth cap fires inside a small thread stack"
                );
            })
            .expect("spawn deep-nesting thread");
        handle
            .join()
            .expect("deep-nesting thread must not overflow or panic");
    }

    #[test]
    fn truncated_value_reports_real_offset() {
        let mut bytes = el_header(0x0010, 0x0020, "LO", b"PID-1");
        bytes.truncate(bytes.len() - 2);
        match parse_dataset_bytes(&bytes, &le()) {
            Err(Error::Reader(ReaderError::Eof { position, needed })) => {
                assert_eq!(position, 8, "value starts right after the header");
                assert_eq!(needed, 5, "the whole declared length is missing");
            }
            other => panic!("expected Eof, got {other:?}"),
        }
    }

    #[test]
    fn big_endian_elements() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0018u16.to_be_bytes());
        bytes.extend_from_slice(&0x0060u16.to_be_bytes());
        bytes.extend_from_slice(b"IS");
        bytes.extend_from_slice(&4u16.to_be_bytes());
        bytes.extend_from_slice(b"0072");
        let ds = parse(&bytes, &syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
        let hr: i32 = ds.get(Tag::KVP).unwrap();
        assert_eq!(hr, 72);
    }

    #[test]
    fn big_endian_binary_value_is_swapped() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0028u16.to_be_bytes());
        bytes.extend_from_slice(&0x0010u16.to_be_bytes()); // Rows, US
        bytes.extend_from_slice(b"US");
        bytes.extend_from_slice(&2u16.to_be_bytes());
        bytes.extend_from_slice(&512u16.to_be_bytes());
        let ds = parse(&bytes, &syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
        let rows: u16 = ds.get(Tag::ROWS).unwrap();
        assert_eq!(rows, 512, "US value is byte-swapped on read");
    }

    #[test]
    fn deeply_nested_sequences_hit_the_depth_cap_not_a_stack_overflow() {
        // 300 nested undefined-length SQ/items: the reader must stop at max_depth
        // (256) with TooDeep rather than recursing to a stack overflow.
        let levels = 300u32;
        let mut bytes = Vec::new();
        for _ in 0..levels {
            // SQ (0008,1111), undefined length, then an undefined-length item
            bytes.extend_from_slice(&0x0008u16.to_le_bytes());
            bytes.extend_from_slice(&0x1111u16.to_le_bytes());
            bytes.extend_from_slice(b"SQ");
            bytes.extend_from_slice(&[0, 0]);
            bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
            bytes.extend_from_slice(&0xE000u16.to_le_bytes());
            bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        }
        bytes.extend_from_slice(&el_header(0x0010, 0x0010, "PN", b"X "));
        for _ in 0..levels {
            bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
            bytes.extend_from_slice(&0xE00Du16.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&sequence_delimiter());
        }
        match parse_dataset_bytes(&bytes, &le()) {
            Err(Error::Reader(ReaderError::TooDeep { .. })) => {}
            other => panic!("expected TooDeep, got {other:?}"),
        }
    }

    #[test]
    fn declared_length_beyond_the_file_errors_without_allocating() {
        // OB element claiming ~2 GB with no value bytes: must fail cleanly (Eof),
        // never attempt a 2 GB allocation. Assert the exact error shape so an
        // implementation that read from the wrong offset cannot pass.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x7FE0u16.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(b"OB");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        match parse_dataset_bytes(&bytes, &le()) {
            Err(Error::Reader(crate::error::ReaderError::Eof { position, needed })) => {
                assert_eq!(position, 12, "error points at the value start");
                assert_eq!(needed, 0x7FFF_FFFF, "error reports the declared length");
            }
            other => panic!("expected ReaderError::Eof at the value start, got {other:?}"),
        }
    }

    #[test]
    fn fragment_sequence_delimiter_length_is_consumed() {
        // 52-byte encapsulated value followed by a real element: the
        // SequenceDelimitationItem's 4-byte length must be consumed, otherwise
        // the following element is read from the wrong offset.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x7FE0u16.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(b"OB");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // empty basic offset table
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE0DDu16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&el_header(0x0008, 0x0050, "SH", b"TAIL"));

        let ds = parse(&bytes, &le());
        assert_eq!(
            ds.get_str(Tag::ACCESSION_NUMBER).unwrap(),
            "TAIL",
            "stream stayed in sync"
        );
        let fragments = match ds.item(&Tag::PIXEL_DATA) {
            Some(crate::model::item::DicomItem::Fragments(f)) => f.fragments().to_vec(),
            other => panic!("expected fragments, got {other:?}"),
        };
        assert_eq!(
            fragments.len(),
            1,
            "one data fragment besides the offset table"
        );
        assert_eq!(fragments[0].data().unwrap().as_ref(), &[1, 2, 3, 4]);
    }

    #[test]
    fn cp246_big_endian_un_sequence_reads_its_contents_as_little_endian() {
        // PS3.5 CP-246: a UN element with undefined length in a Big Endian
        // dataset contains Implicit VR Little Endian item data.
        let mut bytes = Vec::new();
        // (0008,2112) UN, undefined length, Big Endian header
        bytes.extend_from_slice(&0x0008u16.to_be_bytes());
        bytes.extend_from_slice(&0x2112u16.to_be_bytes());
        bytes.extend_from_slice(b"UN");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        // item header and body in little endian
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&13u32.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(&0x0020u16.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(b"PID-1");
        // sequence delimiter in little endian
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE0DDu16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        // a following Big Endian element proves the byte order was restored
        bytes.extend_from_slice(&0x0008u16.to_be_bytes());
        bytes.extend_from_slice(&0x0050u16.to_be_bytes());
        bytes.extend_from_slice(b"SH");
        bytes.extend_from_slice(&4u16.to_be_bytes());
        bytes.extend_from_slice(b"TAIL");

        let ds = parse(&bytes, &syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
        let seq = ds
            .get_sequence(Tag::SOURCE_IMAGE_SEQUENCE)
            .expect("CP-246 sequence");
        assert_eq!(seq.len(), 1);
        assert_eq!(seq.items()[0].get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
        assert_eq!(
            ds.get_str(Tag::ACCESSION_NUMBER).unwrap(),
            "TAIL",
            "byte order restored"
        );
    }

    #[test]
    fn private_undefined_length_real_sequence_still_parses() {
        // Implicit dataset: (0029,1001) undefined length whose value IS an item
        // (implicit inner element). The private-sequence probe must descend.
        let inner = {
            let mut v = Vec::new();
            v.extend_from_slice(&0x0029u16.to_le_bytes());
            v.extend_from_slice(&0x1010u16.to_le_bytes());
            v.extend_from_slice(&6u32.to_le_bytes());
            v.extend_from_slice(b"widget");
            v
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0029u16.to_le_bytes());
        bytes.extend_from_slice(&0x1001u16.to_le_bytes());
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&item(&inner, false));
        bytes.extend_from_slice(&sequence_delimiter());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(&0x0020u16.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(b"PID-1");

        let ds = parse(&bytes, &implicit());
        let seq = ds
            .get_sequence(Tag::new(0x0029, 0x1001))
            .expect("real private SQ parses");
        assert_eq!(seq.len(), 1);
        assert_eq!(
            seq.items()[0].get_str(Tag::new(0x0029, 0x1010)).unwrap(),
            "widget"
        );
        assert_eq!(ds.get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
    }

    #[test]
    fn bad_private_undefined_length_value_is_skipped_and_stream_stays_aligned() {
        // Implicit private undefined-length value that is not SQ items: the
        // bytes must be skipped to the sequence delimiter, not parsed as
        // elements, and the following element must still be read.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x0029u16.to_le_bytes());
        bytes.extend_from_slice(&0x1001u16.to_le_bytes());
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(b"GARBAGE!"); // no FFFE tag bytes inside
        bytes.extend_from_slice(&sequence_delimiter());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(&0x0020u16.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(b"PID-1");

        let ds = parse(&bytes, &implicit());
        assert!(
            ds.get_sequence(Tag::new(0x0029, 0x1001)).is_err(),
            "not treated as a sequence"
        );
        assert_eq!(
            ds.get_str(Tag::PATIENT_ID).unwrap(),
            "PID-1",
            "stream stayed aligned"
        );
    }

    #[test]
    fn basic_offset_table_odd_length_keeps_entries_aligned() {
        // Offset table item length 5: one complete 32-bit entry + one trailing
        // byte. The entry must survive and the next fragment must stay aligned.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x7FE0u16.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(b"OB");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.push(0x7F);
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&[0xAA, 0xBB]);
        bytes.extend_from_slice(&sequence_delimiter());
        bytes.extend_from_slice(&el_header(0x0008, 0x0050, "SH", b"TAIL"));

        let ds = parse(&bytes, &le());
        let frags = match ds.item(&Tag::PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => f,
            other => panic!("expected fragments, got {other:?}"),
        };
        assert_eq!(
            frags.offset_table(),
            &[1],
            "complete entry kept, trailing byte ignored"
        );
        assert_eq!(frags.fragments().len(), 1);
        assert_eq!(&*frags.fragments()[0].data().unwrap(), &[0xAA, 0xBB]);
        assert_eq!(ds.get_str(Tag::ACCESSION_NUMBER).unwrap(), "TAIL");
    }

    #[test]
    fn basic_offset_table_big_endian_reads_four_byte_entries() {
        // Big-endian OW pixel data: the offset table entries are 32-bit BE
        // values. Reading it through the OW (2-byte) swap would corrupt them, so
        // fragment 0 must be decoded in 4-byte units. Length 6 adds a trailing
        // partial entry the decoder must ignore.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x7FE0u16.to_be_bytes());
        bytes.extend_from_slice(&0x0010u16.to_be_bytes());
        bytes.extend_from_slice(b"OW");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        bytes.extend_from_slice(&0xFFFEu16.to_be_bytes());
        bytes.extend_from_slice(&0xE000u16.to_be_bytes());
        bytes.extend_from_slice(&6u32.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&[0x00, 0x00]);
        bytes.extend_from_slice(&0xFFFEu16.to_be_bytes());
        bytes.extend_from_slice(&0xE000u16.to_be_bytes());
        bytes.extend_from_slice(&2u32.to_be_bytes());
        bytes.extend_from_slice(&[0x11, 0x11]);
        bytes.extend_from_slice(&0xFFFEu16.to_be_bytes());
        bytes.extend_from_slice(&0xE0DDu16.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&0x0008u16.to_be_bytes());
        bytes.extend_from_slice(&0x0050u16.to_be_bytes());
        bytes.extend_from_slice(b"SH");
        bytes.extend_from_slice(&4u16.to_be_bytes());
        bytes.extend_from_slice(b"TAIL");

        let ds = parse(&bytes, &syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
        let frags = match ds.item(&Tag::PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => f,
            other => panic!("expected fragments, got {other:?}"),
        };
        assert_eq!(
            frags.offset_table(),
            &[1],
            "32-bit entries in big-endian order"
        );
        assert_eq!(frags.fragments().len(), 1);
        assert_eq!(
            ds.get_str(Tag::ACCESSION_NUMBER).unwrap(),
            "TAIL",
            "byte order restored"
        );
    }

    #[test]
    fn creator_slots_in_the_same_group_key_distinct_blocks() {
        // (gggg,0010) and (gggg,0011) are distinct creator slots; block 0x10/0x11
        // data elements must bind to their own creator strings.
        let mut bytes = Vec::new();
        let mut slot = |element: u16, creator: &[u8]| {
            bytes.extend_from_slice(&0x0029u16.to_le_bytes());
            bytes.extend_from_slice(&element.to_le_bytes());
            bytes.extend_from_slice(&(creator.len() as u32).to_le_bytes());
            bytes.extend_from_slice(creator);
        };
        slot(0x0010, b"ACME 1.2");
        slot(0x0011, b"OTHER 3.4");
        for (element, value) in [
            (0x1001u16, b"AAAA".as_slice()),
            (0x1101, b"BBBB".as_slice()),
        ] {
            bytes.extend_from_slice(&0x0029u16.to_le_bytes());
            bytes.extend_from_slice(&element.to_le_bytes());
            bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
            bytes.extend_from_slice(value);
        }

        let ds = parse(&bytes, &implicit());
        let mut seen = Vec::new();
        for item in ds.items() {
            if let DicomItem::Element(element) = item {
                let tag = element.tag();
                if tag.group() == 0x0029 && (tag.element() == 0x1001 || tag.element() == 0x1101) {
                    let value = element
                        .value()
                        .as_buffer()
                        .map(|b| b.data().unwrap().to_vec())
                        .unwrap_or_default();
                    seen.push((
                        tag.element(),
                        tag.private_creator().map(|c| c.as_str().to_string()),
                        value,
                    ));
                }
            }
        }
        seen.sort();
        assert_eq!(
            seen,
            vec![
                (0x1001, Some("ACME 1.2".to_string()), b"AAAA".to_vec()),
                (0x1101, Some("OTHER 3.4".to_string()), b"BBBB".to_vec()),
            ],
            "slot 0x0010 and 0x0011 stay distinct"
        );
    }

    #[test]
    fn cp246_large_inner_length_is_not_mistaken_for_a_vr() {
        // IO-04: CP-246 content is Implicit VR LE. A large inner element whose
        // 32-bit length bytes happen to spell a VR (0x4E50 = 50 4E = "PN") must
        // still be parsed implicitly; leaving explicit_vr=true mis-reads it.
        use crate::model::transfer_syntax::syntaxes;
        let vlen = 0x4E50usize;
        let mut inner = Vec::new();
        inner.extend_from_slice(&0x0010u16.to_le_bytes());
        inner.extend_from_slice(&0x0020u16.to_le_bytes());
        inner.extend_from_slice(&(vlen as u32).to_le_bytes());
        inner.extend_from_slice(&vec![b'A'; vlen]);

        let mut bytes = Vec::new();
        // (0008,2112) UN, undefined length, Big Endian header
        bytes.extend_from_slice(&0x0008u16.to_be_bytes());
        bytes.extend_from_slice(&0x2112u16.to_be_bytes());
        bytes.extend_from_slice(b"UN");
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        // item header/body in little endian
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&(inner.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&inner);
        // sequence delimiter, little endian
        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE0DDu16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());

        let ds = parse(&bytes, &syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone());
        let seq = ds
            .get_sequence(Tag::SOURCE_IMAGE_SEQUENCE)
            .expect("CP-246 sequence");
        assert_eq!(seq.len(), 1);
        assert_eq!(
            seq.items()[0].get_str(Tag::PATIENT_ID).unwrap().len(),
            vlen,
            "the implicit inner value was read with its real length"
        );
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::io::reader::{ParseContext, ParseObserver};

    fn ctx() -> ParseContext {
        ParseContext {
            position: 0,
            depth: 0,
        }
    }

    #[test]
    fn default_and_new_build_empty_datasets() {
        assert!(DatasetBuilder::default()
            .into_dataset()
            .items()
            .next()
            .is_none());
        assert!(DatasetBuilder::new()
            .into_dataset()
            .items()
            .next()
            .is_none());
    }

    #[test]
    fn stack_underflow_reports_a_typed_error() {
        let mut builder = DatasetBuilder::new();
        assert!(builder.on_end_sequence_item(&ctx()).is_err());
        assert!(builder.on_end_sequence(&ctx()).is_err());
    }

    #[test]
    fn non_ob_ow_fragment_sequence_is_skipped_not_fatal() {
        let mut builder = DatasetBuilder::new();
        builder
            .on_begin_fragment(&ctx(), &Tag::PATIENT_NAME, Vr::Lo, Vec::new())
            .unwrap();
    }
}

#[cfg(test)]
mod review_fix_tests {
    use crate::model::tag::Tag;
    use crate::model::transfer_syntax::syntaxes;

    use super::parse_dataset_bytes;

    fn le16(v: u16) -> [u8; 2] {
        v.to_le_bytes()
    }
    fn le32(v: u32) -> [u8; 4] {
        v.to_le_bytes()
    }

    // A single-item body: tag (7FE0,0010) + "OB" + reserved. With `length`
    // Some(0) it is a well-formed empty OB; with None its long-form header is
    // cut by the item boundary.
    fn item1(length: Option<u32>) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&le16(0x7FE0));
        v.extend_from_slice(&le16(0x0010));
        v.extend_from_slice(b"OB");
        v.extend_from_slice(&[0, 0]);
        if let Some(n) = length {
            v.extend_from_slice(&le32(n));
        }
        v
    }

    // (0008,1110) SQ { item1, item2 } where item2 carries (0028,0010) US 512.
    fn wrap(first: &[u8]) -> Vec<u8> {
        let mut item2 = Vec::new();
        item2.extend_from_slice(&le16(0x0028));
        item2.extend_from_slice(&le16(0x0010));
        item2.extend_from_slice(b"US");
        item2.extend_from_slice(&le16(2));
        item2.extend_from_slice(&le16(512));

        let mut b = Vec::new();
        let seq_body = 8 + first.len() + 8 + item2.len();
        b.extend_from_slice(&le16(0x0008));
        b.extend_from_slice(&le16(0x1110));
        b.extend_from_slice(b"SQ");
        b.extend_from_slice(&[0, 0]);
        b.extend_from_slice(&le32(seq_body as u32));
        b.extend_from_slice(&le16(0xFFFE));
        b.extend_from_slice(&le16(0xE000));
        b.extend_from_slice(&le32(first.len() as u32));
        b.extend_from_slice(first);
        b.extend_from_slice(&le16(0xFFFE));
        b.extend_from_slice(&le16(0xE000));
        b.extend_from_slice(&le32(item2.len() as u32));
        b.extend_from_slice(&item2);
        b
    }

    /// REGRESSION: a long-form explicit-VR header (needs 8 bytes after the tag)
    /// cut by a defined-length item boundary used to overrun the item and drop
    /// the following item. The declared item end is authoritative.
    #[test]
    fn a_truncated_long_form_header_at_item_boundary_keeps_the_next_item() {
        for (label, first) in [("well-formed", item1(Some(0))), ("truncated", item1(None))] {
            let ds =
                parse_dataset_bytes(&wrap(&first), &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN).unwrap();
            let seq = ds.get_sequence(Tag::new(0x0008, 0x1110)).unwrap();
            assert_eq!(seq.items().len(), 2, "{label}: both items must survive");
            assert_eq!(
                seq.items()[1].try_get::<u16>(Tag::new(0x0028, 0x0010)),
                Some(512),
                "{label}: the item after the truncated header must be readable"
            );
        }
    }
}
