//! Dataset writer and length calculator (WR-01..03).
//!
//! Writing and length computation share one set of header/length helpers so
//! an explicit-length sequence can never disagree with its own byte count.

use crate::encoding::charset::{
    charset_encoding, encode_multi_charset_declared_for_vr, is_jis_x_0201_term,
    is_strict_ascii_term, iso2022_designator_for_term,
};
use crate::error::{DataError, Error};
use crate::io::byte_source::ByteTargetWriter;
use crate::model::buffer::{ByteBuffer, CompositeBuffer, MemoryBuffer};
use crate::model::dataset::Dataset;
use crate::model::element::{DicomElement, ElementValue};
use crate::model::endian::Endian;
use crate::model::item::{DicomFragmentSequence, DicomItem, DicomSequence};
use crate::model::tag::Tag;
use crate::model::transfer_syntax::TransferSyntax;
use crate::model::vr::Vr;
use std::io::Write;

/// How the writer treats a standard tag whose stored VR differs from its
/// dictionary VR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VrNormalization {
    /// Rewrite standard tags to the dictionary's VR when the conversion is
    /// safe; reject an unsafe conversion with an error (default).
    #[default]
    Normalize,
    /// Keep the element's stored VR for byte/semantic round-trips of legacy
    /// data. Fixed-width unit checks still apply.
    Preserve,
}

/// How the writer treats a fixed-width binary value whose byte length is not a
/// whole number of its VR unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WrongLengthBinary {
    /// Reject the write with a typed error instead of padding it into a
    /// different value (default).
    #[default]
    Reject,
    /// Write the raw bytes under `UN` (unit 1), padded to even length. The
    /// value bytes are preserved, at the cost of losing the numeric VR.
    WriteAsUn,
}

/// Writing switches (WR-03).
#[derive(Debug, Clone)]
pub struct WriteOptions {
    /// Emit defined lengths for sequences instead of delimiters.
    pub explicit_length_sequences: bool,
    /// Emit defined lengths for sequence items instead of delimiters.
    pub explicit_length_sequence_items: bool,
    /// Recalculate `(GGGG,0000)` group lengths; otherwise they are removed.
    pub keep_group_lengths: bool,
    /// Byte chunk used to stream a large value to the target (default 1 MiB),
    /// mirroring fo-dicom's write-side `LargeObjectSize`.
    pub large_object_size: u64,
    /// Standard-tag VR normalization policy (default [`VrNormalization::Normalize`]).
    pub vr_normalization: VrNormalization,
    /// Fixed-width binary value policy for lengths that are not a whole VR
    /// unit (default [`WrongLengthBinary::Reject`]).
    pub wrong_length_binary: WrongLengthBinary,
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            explicit_length_sequences: false,
            explicit_length_sequence_items: false,
            keep_group_lengths: false,
            large_object_size: 1024 * 1024,
            vr_normalization: VrNormalization::Normalize,
            wrong_length_binary: WrongLengthBinary::Reject,
        }
    }
}

/// A resolved SpecificCharacterSet for one dataset level (ENC-03).
#[derive(Clone)]
struct Charsets {
    declared: bool,
    first: &'static encoding_rs::Encoding,
    alternates: Vec<&'static encoding_rs::Encoding>,
    /// ISO 2022 designation the declared first term requires (PS3.5
    ///); `None` for the default repertoire and UTF-8.
    first_designator: Option<&'static [u8]>,
    /// True when the first term is ISO_IR 6 / ISO 2022 IR 6, whose wire form is
    /// strict 7-bit ASCII even though encoding_rs maps `ASCII` to windows-1252.
    strict_ascii: bool,
    /// True when a declared term is ISO_IR 13 / ISO 2022 IR 13, whose wire form
    /// is JIS X 0201 only. A parse-time Shift_JIS fallback leaves this false.
    strict_jis0201: bool,
}

impl Charsets {
    /// Reads `(0008,0005)` from `ds`; falls back to the enclosing level.
    fn resolve(ds: &Dataset, inherited: Option<&Charsets>) -> Result<Option<Charsets>, Error> {
        // Only a text encoding of (0008,0005) declares a charset; a
        // non-conformant binary value selects nothing.
        let charset_element = match ds.item(&Tag::SPECIFIC_CHARACTER_SET) {
            Some(DicomItem::Element(element))
                if matches!(element.vr(), Vr::Cs | Vr::Lo | Vr::Sh) =>
            {
                Some(element)
            }
            _ => None,
        };
        let Some(element) = charset_element else {
            // Item declarations override inherited declarations. A fallback
            // applies only when neither level declared a character set.
            if inherited.is_some_and(|c| c.declared) {
                return Ok(inherited.cloned());
            }
            // A dataset read with a fallback encoding writes its text back with
            // that encoding, so a round-trip of a legacy Latin-1/Shift-JIS file
            // does not silently become UTF-8 without (0008,0005) (H1). No ISO 2022
            // designation: a fallback has no declared term to derive one from,
            // and fo-dicom encodes with the bare Encoding too.
            if let Some((first, rest)) = ds.fallback_encodings().split_first() {
                return Ok(Some(Charsets {
                    declared: false,
                    first,
                    alternates: rest.to_vec(),
                    first_designator: None,
                    strict_ascii: false,
                    strict_jis0201: false,
                }));
            }
            return Ok(inherited.cloned());
        };
        let text = element.text_value();
        // PS3.5 / CP-965: a leading empty term declares the default
        // repertoire (not "inherit the parent"); the remaining terms are the
        // alternates an escape may switch into.
        let mut terms = text.split('\\').map(str::trim);
        let first = terms.next().unwrap_or("");
        // A lone ISO 2022 term cannot authorize any escape, including those
        // produced by the stateful Japanese encoder (PS3.5 §6.1.2.5.4).
        if !text.contains('\\') && crate::encoding::charset::is_code_extension_term(first) {
            return Err(Error::other(format!(
                "{first:?} requires a multi-valued Specific Character Set"
            )));
        }
        let first_encoding = if first.is_empty() {
            charset_encoding("ISO_IR 6")
        } else {
            charset_encoding(first)
        };
        let mut strict_jis0201 = is_jis_x_0201_term(first);
        let alternates = terms
            .filter(|term| !term.is_empty())
            .map(|term| {
                strict_jis0201 |= is_jis_x_0201_term(term);
                charset_encoding(term)
            })
            .collect();
        Ok(Some(Charsets {
            declared: true,
            first: first_encoding,
            alternates,
            first_designator: iso2022_designator_for_term(first),
            strict_ascii: first.is_empty() || is_strict_ascii_term(first),
            strict_jis0201,
        }))
    }
}

/// The lengths measured once for a write pass.
#[derive(Debug)]
struct Measured {
    /// The byte count the element's length field carries: an SQ body, else 0 (a
    /// leaf's header writer derives its own value length).
    vl: u64,
    /// The element's whole serialized length (tag through delimiter).
    total: u64,
    /// One entry per sequence item (empty for a leaf).
    items: Vec<MeasuredItem>,
    /// Effective VR written for this item (normalized for standard tags).
    vr: Vr,
    /// Materialized value cached by the measurement pass when encoding
    /// allocated (normalized AE/UI, non-ASCII charset text, ...). Pure-ASCII
    /// text stays borrowed from the dataset and is encoded zero-copy on write.
    encoded: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
struct MeasuredItem {
    /// The byte count the item's length field carries (its dataset only).
    payload: u64,
    /// One entry per element of the item's dataset, in `items()` order.
    elements: Vec<Measured>,
}

/// DICOM dataset writer (WR-01).
#[derive(Debug, Clone, Default)]
pub struct DicomWriter {
    /// Write options applied to every dataset this writer encodes.
    pub options: WriteOptions,
}

impl DicomWriter {
    /// A writer that encodes with `options`.
    pub fn new(options: WriteOptions) -> Self {
        DicomWriter { options }
    }

    /// Checks that in-memory strings survive encoding and decoding before saving.
    ///
    /// This opt-in check follows nested charset declarations and reader fallbacks.
    /// It reports the first affected tag without including the patient's text.
    /// Raw byte values pass through unchanged and are not materialized here,
    /// except Private Creator Data Elements, whose bytes are checked against
    /// the Default Character Repertoire.
    ///
    /// Under a multi-valued Specific Character Set, a Person Name alphabetic
    /// group that requires an ISO 2022 code extension or contains ESC is
    /// rejected (PS3.5 §6.2.1). The default writer still round-trips such
    /// legacy values through an alternate; this check reports them by tag.
    pub fn validate_text_encoding(ds: &Dataset) -> Result<(), Error> {
        fn check(ds: &Dataset, inherited: Option<&Charsets>) -> Result<(), Error> {
            let charset = Charsets::resolve(ds, inherited)?;
            let writer = DicomWriter::default();
            // Text normalization uses the default writer policy, so the check
            // must validate the effective (normalized) VR rather than the
            // stored one: a LO tag stored as UI is written as LO.
            let syntax = &crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN;
            for item in ds.items() {
                check_private_creator_item(item)?;
                match item {
                    DicomItem::Sequence(seq) => {
                        for child in seq.items() {
                            check(child, charset.as_ref())?;
                        }
                    }
                    DicomItem::Element(e) => {
                        let ElementValue::Str(text) = e.value() else {
                            continue;
                        };
                        let vr = writer.resolved_element_vr(ds, e, syntax, None)?;
                        if vr == Vr::Pn {
                            check_pn_first_groups(
                                e,
                                text,
                                charset.as_ref().filter(|c| c.declared),
                            )?;
                        }
                        // Always encode: ASCII values still have to pass the
                        // AE/UI/NUL checks that the writer applies.
                        let Some(encoded) = encode_value(e, vr, charset.as_ref())? else {
                            continue;
                        };
                        if let Some(c) = &charset {
                            if vr.is_character_encoded() {
                                let decoded = crate::encoding::charset::decode_multi_charset_for_vr(
                                    &encoded, c.first, vr,
                                );
                                if decoded != *text {
                                    return Err(Error::other(format!(
                                        "{}: text cannot round-trip through the selected character set",
                                        e.tag()
                                    )));
                                }
                            }
                        }
                    }
                    DicomItem::Fragments(_) => {}
                }
            }
            Ok(())
        }
        check(ds, None)
    }

    /// Writes `ds` encoded with `syntax`; returns the byte count.
    pub fn write_dataset<W: Write>(
        &self,
        ds: &Dataset,
        syntax: &TransferSyntax,
        out: &mut W,
    ) -> Result<u64, Error> {
        let mut target = ByteTargetWriter::new(out, syntax.endian());
        let mut written = 0u64;
        // One measurement pass feeds the whole write; nested sequences would
        // otherwise re-measure every enclosing subtree (WR: measured once).
        let measured = self.measure_dataset(ds, syntax, None)?;
        self.write_dataset_into(ds, syntax, None, &measured, &mut target, &mut written)?;
        Ok(written)
    }

    /// Encoded size of `ds` under `syntax` (WR-02).
    pub fn dataset_length(&self, ds: &Dataset, syntax: &TransferSyntax) -> Result<u64, Error> {
        self.dataset_len(ds, syntax, None)
    }

    /// Measures `ds` in one pass, in `items()` order, so the write pass never
    /// re-measures a value (a binary buffer's `size()` is a real read on a lazy
    /// file window) and the length field always matches what the body writes.
    fn measure_dataset(
        &self,
        ds: &Dataset,
        syntax: &TransferSyntax,
        inherited: Option<&Charsets>,
    ) -> Result<Vec<Measured>, Error> {
        // (0008,0005) is inherited by nested items (PS3.5 §6.1.2.5.2), so the
        // resolved set must reach the values here exactly as it does on write.
        let charset = Charsets::resolve(ds, inherited)?;
        let charset = charset.as_ref();
        let mut measured = Vec::with_capacity(ds.len());
        // PS3.5 §7.1: a tag may appear at most once. Checking during the
        // measurement (rather than while writing) means a duplicate fails before
        // any byte reaches the target.
        let mut previous: Option<(u16, u16)> = None;
        for item in ds.items() {
            check_duplicate_tag(&mut previous, item.tag())?;
            measured.push(self.measure_item(ds, item, syntax, charset)?);
        }
        Ok(measured)
    }

    fn measure_item(
        &self,
        ds: &Dataset,
        item: &DicomItem,
        syntax: &TransferSyntax,
        charset: Option<&Charsets>,
    ) -> Result<Measured, Error> {
        // PS3.5 §7.5: the FFFE group carries no VR and exists only as the Value
        // of a Data Element with VR SQ. A data-set-level orphan (the reader's
        // T5 tolerance) therefore has no legal encoding: writing it would emit
        // an item tag followed by a VR, which every reader (this one included)
        // parses as a length - the rest of the stream then desynchronizes.
        if item.tag().group() == 0xFFFE {
            return Err(Error::other(format!(
                "{}: item and delimiter tags cannot appear in a data set \
                 (PS3.5 §7.5); remove the orphan item before writing",
                item.tag()
            )));
        }
        check_private_creator_item(item)?;
        let DicomItem::Sequence(seq) = item else {
            let (total, vr, encoded) = match item {
                DicomItem::Element(e) => {
                    let size = match e.value() {
                        ElementValue::Bytes(buffer) => Some(buffer.size()),
                        ElementValue::Str(_) => None,
                    };
                    let vr = self.resolved_element_vr(ds, e, syntax, size)?;
                    let (total, encoded) =
                        self.measure_element_value(e, vr, syntax, charset, size)?;
                    (total, vr, encoded)
                }
                DicomItem::Fragments(f) => {
                    (self.item_len(ds, item, syntax, charset)?, f.vr(), None)
                }
                DicomItem::Sequence(_) => unreachable!("handled above"),
            };
            return Ok(Measured {
                vl: 0,
                total,
                items: Vec::new(),
                vr,
                encoded,
            });
        };
        let mut items = Vec::with_capacity(seq.items().len());
        for item_ds in seq.items() {
            let elements = self.measure_dataset(item_ds, syntax, charset)?;
            let payload: u64 = elements.iter().map(|element| element.total).sum();
            // An undefined-length item has no 32-bit length field on the
            // wire, so it is not limited to 4 GiB (PS3.5 §7.5). Only validate
            // the payload when the item length is actually written.
            if self.options.explicit_length_sequence_items {
                u32_length(seq.tag(), payload)?;
            }
            items.push(MeasuredItem { payload, elements });
        }
        let defined = self.sequence_has_defined_length(seq, syntax);
        let item_delimiter = if self.options.explicit_length_sequence_items {
            0
        } else {
            8
        };
        let body: u64 = items
            .iter()
            .map(|measured| 8 + measured.payload + item_delimiter)
            .sum();
        if defined {
            u32_length(seq.tag(), body)?;
        }
        Ok(Measured {
            vl: body,
            total: header_len(seq.tag(), Vr::Sq, body, syntax) + body + if defined { 0 } else { 8 },
            items,
            vr: Vr::Sq,
            encoded: None,
        })
    }

    /// Whether `seq` is written with a defined length: an explicit-length
    /// private SQ only exists in Explicit VR (fo-dicom rule).
    fn sequence_has_defined_length(&self, seq: &DicomSequence, syntax: &TransferSyntax) -> bool {
        (self.options.explicit_length_sequences && !seq.tag().is_private())
            || (seq.tag().is_private() && syntax.is_explicit_vr())
    }

    // -- write path ---------------------------------------------------------

    fn write_dataset_into<W: Write>(
        &self,
        ds: &Dataset,
        syntax: &TransferSyntax,
        inherited: Option<&Charsets>,
        measured: &[Measured],
        out: &mut ByteTargetWriter<W>,
        written: &mut u64,
    ) -> Result<(), Error> {
        let charset = Charsets::resolve(ds, inherited)?;
        let charset = charset.as_ref();
        let mut group: Option<u16> = None;
        // Group lengths are summed from the same measurement (a group length
        // covers its group's elements, excluding itself: PS3.5 §7.2), so keeping
        // them does not re-measure the group.
        let group_lengths: std::collections::HashMap<u16, u32> = if self.options.keep_group_lengths
        {
            let mut sums: std::collections::HashMap<u16, u64> = std::collections::HashMap::new();
            for (item, measured) in ds.items().zip(measured) {
                // A group whose only element is its group length still gets an
                // entry (a length of zero), as the previous pass did.
                let total = sums.entry(item.tag().group()).or_default();
                if !item.tag().is_group_length() {
                    *total += measured.total;
                }
            }
            let mut lengths = std::collections::HashMap::with_capacity(sums.len());
            for (group, total) in sums {
                let tag = Tag::new(group, 0x0000);
                let len = u32::try_from(total).map_err(|_| length_overflow(&tag, total))?;
                lengths.insert(group, len);
            }
            lengths
        } else {
            std::collections::HashMap::new()
        };
        for (item, measured) in ds.items().zip(measured) {
            let g = item.tag().group();
            let is_group_length = item.tag().is_group_length();
            if group != Some(g) {
                group = Some(g);
                // recalculate only a length that is present: a group without
                // (gggg,0000) gets none (L2, fo-dicom parity)
                if let Some(len) = group_lengths.get(&g).copied() {
                    if ds.item(&Tag::new(g, 0x0000)).is_some() {
                        // UL is binary: its bytes follow the target byte order
                        let len_bytes = match syntax.endian() {
                            Endian::Little => len.to_le_bytes(),
                            Endian::Big => len.to_be_bytes(),
                        };
                        *written +=
                            self.write_leaf(&Tag::new(g, 0x0000), Vr::Ul, &len_bytes, syntax, out)?;
                    }
                }
            }
            if is_group_length {
                // removed unless recalculated above (PS3.5 §7.2)
                continue;
            }
            *written += self.write_item(item, measured, syntax, charset, out)?;
        }
        Ok(())
    }

    fn write_item<W: Write>(
        &self,
        item: &DicomItem,
        measured: &Measured,
        syntax: &TransferSyntax,
        charset: Option<&Charsets>,
        out: &mut ByteTargetWriter<W>,
    ) -> Result<u64, Error> {
        check_private_creator_item(item)?;
        match item {
            DicomItem::Element(e) => {
                ensure_resolved_value(e)?;
                let vr = measured.vr;
                if let Some(encoded) = &measured.encoded {
                    return self.write_leaf(e.tag(), vr, encoded, syntax, out);
                }
                // A byte-backed value (binary or text VR) is streamed from its
                // buffer, never materialized: only a lazily stored string needs
                // the charset encoder. AE and UI are tiny and must still be
                // normalized/validated on write, so those two are materialized.
                match e.value() {
                    ElementValue::Bytes(_) if matches!(vr, Vr::Ae | Vr::Ui) => {
                        let value = normalized_small_string_bytes(e, vr)?;
                        self.write_leaf(e.tag(), vr, &value, syntax, out)
                    }
                    ElementValue::Bytes(_) => self.write_binary(e, vr, syntax, out),
                    ElementValue::Str(_) => match encode_value(e, vr, charset)? {
                        Some(value) => self.write_leaf(e.tag(), vr, &value, syntax, out),
                        None => self.write_binary(e, vr, syntax, out),
                    },
                }
            }
            DicomItem::Sequence(seq) => self.write_sequence(seq, measured, syntax, charset, out),
            DicomItem::Fragments(f) => self.write_fragments(f, syntax, out),
        }
    }

    fn write_sequence<W: Write>(
        &self,
        seq: &DicomSequence,
        measured: &Measured,
        syntax: &TransferSyntax,
        charset: Option<&Charsets>,
        out: &mut ByteTargetWriter<W>,
    ) -> Result<u64, Error> {
        // Private SQs are explicit-length only in Explicit VR (fo-dicom rule,
        //). Under Implicit VR there is no VR on the wire, so a defined-length
        // private SQ would be read back as opaque UN bytes (IO; needs-verification
        // item); writing it with undefined length lets the reader's T4 private
        // probe recover the sequence. Only then is the body length needed
        // (review CORE-05).
        let defined = self.sequence_has_defined_length(seq, syntax);
        let body = defined.then_some(measured.vl);
        let mut written = self.write_header(seq.tag(), Vr::Sq, body, syntax, out)?;
        let items_defined = self.options.explicit_length_sequence_items;
        for (item_ds, measured) in seq.items().iter().zip(&measured.items) {
            written += write_item_tag(out, measured.payload, items_defined)?;
            let mut inner = 0u64;
            self.write_dataset_into(
                item_ds,
                syntax,
                charset,
                &measured.elements,
                out,
                &mut inner,
            )?;
            written += inner;
            if !items_defined {
                written += write_delimiter(0xE00D, out)?;
            }
        }
        if !defined {
            written += write_delimiter(0xE0DD, out)?;
        }
        Ok(written)
    }

    fn write_fragments<W: Write>(
        &self,
        f: &DicomFragmentSequence,
        syntax: &TransferSyntax,
        out: &mut ByteTargetWriter<W>,
    ) -> Result<u64, Error> {
        // encapsulated data always uses undefined length + delimiters
        let mut written = self.write_header(f.tag(), f.vr(), None, syntax, out)?;
        // fragment 0: the basic offset table
        let table = f.offset_table();
        let mut table_bytes = Vec::with_capacity(table.len() * 4);
        for offset in table {
            table_bytes.extend_from_slice(&match syntax.endian() {
                Endian::Little => offset.to_le_bytes(),
                Endian::Big => offset.to_be_bytes(),
            });
        }
        written += write_item_tag(out, table_bytes.len() as u64, true)?;
        out.write_bytes(&table_bytes).map_err(io_err)?;
        written += table_bytes.len() as u64;
        for fragment in f.fragments() {
            // item lengths must be even; the pad byte is part of the value
            let pad = fragment.size() % 2;
            written += write_item_tag(out, fragment.size() + pad, true)?;
            // CORE-21: encapsulated payloads are opaque byte streams (already
            // in the syntax's own representation), so they are copied verbatim
            // even on a big-endian target - swapping an OW fragment would
            // corrupt the compressed frame.
            written += write_buffer(
                out,
                fragment.as_ref(),
                1,
                syntax.endian(),
                self.options.large_object_size,
            )?;
            if pad == 1 {
                out.write_u8(0).map_err(io_err)?;
                written += 1;
            }
        }
        written += write_delimiter(0xE0DD, out)?;
        Ok(written)
    }

    /// A leaf element whose value is fully materialized.
    fn write_leaf<W: Write>(
        &self,
        tag: &Tag,
        vr: Vr,
        value: &[u8],
        syntax: &TransferSyntax,
        out: &mut ByteTargetWriter<W>,
    ) -> Result<u64, Error> {
        let len = value.len() as u64;
        let padded = len + len % 2;
        let header = self.write_header(tag, vr, Some(padded), syntax, out)?;
        out.write_bytes(value).map_err(io_err)?;
        if len != padded {
            out.write_u8(vr.padding()).map_err(io_err)?;
        }
        Ok(header + padded)
    }

    /// A binary element streamed from its buffer.
    fn write_binary<W: Write>(
        &self,
        e: &DicomElement,
        vr: Vr,
        syntax: &TransferSyntax,
        out: &mut ByteTargetWriter<W>,
    ) -> Result<u64, Error> {
        let Some(buffer) = e.value().as_buffer() else {
            return Err(Error::Data(DataError::Other {
                message: format!("{}: expected a byte value", e.tag()),
            }));
        };
        let size = buffer.size();
        // Native Pixel Data with 8-bit samples (or 1-bit packed) is a byte
        // stream, even when its VR is OW under Implicit VR; an odd length is
        // legal and padded to an even word boundary. `resolved_element_vr`
        // already rejected odd lengths for wider samples. Encapsulated data
        // is a fragment sequence, not an Element.
        let native_pixel = e.tag() == &Tag::PIXEL_DATA && !syntax.is_encapsulated();
        if is_fixed_width_binary(vr) && !native_pixel && size % (vr.unit_size() as u64) != 0 {
            return Err(Error::other(format!(
                "{}: {} value length {} is not a multiple of the {}-byte VR unit",
                e.tag(),
                vr.code(),
                size,
                vr.unit_size()
            )));
        }
        let pad = size % 2;
        let mut written = self.write_header(e.tag(), vr, Some(size + pad), syntax, out)?;
        // GE Implicit VR Big Endian keeps the dataset little endian but puts
        // native Pixel Data on the wire as big-endian OW words, whatever the
        // source VR. Odd streams are padded to a whole word *before* swapping
        // so the pad byte travels with its pair instead of trailing the value.
        let ge_pixel = syntax.swap_pixel_data()
            && !syntax.is_encapsulated()
            && e.tag() == &Tag::PIXEL_DATA
            && matches!(vr, Vr::Ob | Vr::Ow);
        // For OW an odd pad byte belongs to the final 16-bit word, so it must
        // be present before an endian swap. OB has a 1-byte unit and needs no
        // pre-padding.
        let pad_before_swap = pad == 1 && (ge_pixel || (native_pixel && vr == Vr::Ow));
        let padded: Option<std::sync::Arc<dyn ByteBuffer>> = if pad_before_swap {
            Some(std::sync::Arc::new(CompositeBuffer::new(vec![
                buffer.clone(),
                std::sync::Arc::new(MemoryBuffer::from(vec![0u8])),
            ])))
        } else {
            None
        };
        let streamed: &dyn ByteBuffer = match &padded {
            Some(padded) => padded.as_ref(),
            None => buffer.as_ref(),
        };
        if ge_pixel && vr == Vr::Ob {
            // Source OB is a packed low-byte-first stream (PS3.5 §8.2:
            // implicit native Pixel Data is always OW). Swap every pair to
            // big-endian wire order independently of the host byte order.
            let chunk = usize::try_from(self.options.large_object_size)
                .unwrap_or(usize::MAX)
                .max(2);
            let aligned_chunk = chunk - chunk % 2;
            written += out
                .write_buffer_chunks(streamed, aligned_chunk, 2)
                .map_err(io_err)?;
        } else if ge_pixel {
            // Source OW holds host-order words; encode them as big-endian OW.
            let target_endian = match syntax.endian() {
                Endian::Little => Endian::Big,
                Endian::Big => Endian::Little,
            };
            written += write_buffer(
                out,
                streamed,
                2,
                target_endian,
                self.options.large_object_size,
            )?;
        } else {
            written += write_buffer(
                out,
                streamed,
                vr.byte_swap_size(),
                syntax.endian(),
                self.options.large_object_size,
            )?;
        }
        if !pad_before_swap && pad == 1 {
            out.write_u8(vr.padding()).map_err(io_err)?;
            written += 1;
        }
        Ok(written)
    }

    /// Tag + VR + length header (WR-01, incl. the CP-1066 demotion guard).
    /// `value_len = None` writes the undefined length `0xFFFFFFFF`.
    fn write_header<W: Write>(
        &self,
        tag: &Tag,
        vr: Vr,
        value_len: Option<u64>,
        syntax: &TransferSyntax,
        out: &mut ByteTargetWriter<W>,
    ) -> Result<u64, Error> {
        let len = value_len.unwrap_or(0xFFFF_FFFF);
        // 0xFFFFFFFF is the undefined-length marker; a computed *defined*
        // length with that exact value cannot be encoded (PS3.5 §7.1).
        if len == 0xFFFF_FFFF && value_len.is_some() {
            return Err(Error::Data(DataError::Other {
                message: format!(
                    "{tag}: encoded length {len} collides with the undefined-length marker"
                ),
            }));
        }
        out.write_u16(tag.group()).map_err(io_err)?;
        out.write_u16(tag.element()).map_err(io_err)?;
        let mut written = 4u64;
        let (vr, long_form) = effective_vr(vr, len);
        if syntax.is_explicit_vr() {
            out.write_bytes(vr.code().as_bytes()).map_err(io_err)?;
            written += 2;
            if long_form {
                out.write_u16(0).map_err(io_err)?;
                out.write_u32(u32_length(tag, len)?).map_err(io_err)?;
                written += 6;
            } else {
                out.write_u16(u16_length(tag, len)?).map_err(io_err)?;
                written += 2;
            }
        } else {
            out.write_u32(u32_length(tag, len)?).map_err(io_err)?;
            written += 4;
        }
        Ok(written)
    }

    // -- length path (WR-02) ------------------------------------------------

    fn dataset_len(
        &self,
        ds: &Dataset,
        syntax: &TransferSyntax,
        inherited: Option<&Charsets>,
    ) -> Result<u64, Error> {
        let charset = Charsets::resolve(ds, inherited)?;
        let charset = charset.as_ref();
        let mut total = 0u64;
        let mut group: Option<u16> = None;
        // The write path rejects a duplicate tag, so measuring a dataset must
        // reject it too: the media writer computes its offsets from this length.
        let mut previous: Option<(u16, u16)> = None;
        for item in ds.items() {
            let g = item.tag().group();
            check_duplicate_tag(&mut previous, item.tag())?;
            if group != Some(g) {
                group = Some(g);
                // only a present group length is recalculated (L2)
                if self.options.keep_group_lengths && ds.item(&Tag::new(g, 0x0000)).is_some() {
                    // a UL value is always 4 bytes, so the size does not depend
                    // on the computed length
                    total += leaf_len(&Tag::new(g, 0x0000), Vr::Ul, 4, syntax);
                }
            }
            if item.tag().is_group_length() {
                continue;
            }
            total += self.item_len(ds, item, syntax, charset)?;
        }
        Ok(total)
    }

    fn item_len(
        &self,
        ds: &Dataset,
        item: &DicomItem,
        syntax: &TransferSyntax,
        charset: Option<&Charsets>,
    ) -> Result<u64, Error> {
        check_private_creator_item(item)?;
        // Same rule as `write_item`: a length that cannot be written must not be
        // measured either, or the caller fails at the wrong place.
        if item.tag().group() == 0xFFFE {
            return Err(Error::other(format!(
                "{}: item and delimiter tags cannot appear in a data set \
                 (PS3.5 §7.5); remove the orphan item before writing",
                item.tag()
            )));
        }
        Ok(match item {
            DicomItem::Element(e) => {
                ensure_resolved_value(e)?;
                let size = match e.value() {
                    ElementValue::Bytes(buffer) => Some(buffer.size()),
                    ElementValue::Str(_) => None,
                };
                let vr = self.resolved_element_vr(ds, e, syntax, size)?;
                self.element_leaf_len(e, vr, syntax, charset, size)?
            }
            DicomItem::Sequence(seq) => {
                let body = self.sequence_body_len(seq, syntax, charset)?;
                let defined = self.sequence_has_defined_length(seq, syntax);
                if defined {
                    u32_length(seq.tag(), body)?;
                }
                header_len(seq.tag(), Vr::Sq, body, syntax) + body + if defined { 0 } else { 8 }
            }
            DicomItem::Fragments(f) => {
                let mut total = header_len(f.tag(), f.vr(), 0, syntax);
                let table = f.offset_table().len() as u64 * 4;
                u32_length(f.tag(), table)?;
                total += 8 + table;
                for fragment in f.fragments() {
                    let len = fragment.size() + fragment.size() % 2;
                    u32_length(f.tag(), len)?;
                    total += 8 + len;
                }
                total + 8
            }
        })
    }

    /// Effective VR for an element: normalizes standard tags to the dictionary
    /// VR, normalizes a private creator slot to LO, and enforces the
    /// fixed-width unit rule (rejecting or writing as UN).
    fn resolved_element_vr(
        &self,
        ds: &Dataset,
        e: &DicomElement,
        syntax: &TransferSyntax,
        byte_size: Option<u64>,
    ) -> Result<Vr, Error> {
        let old = e.vr();
        let mut vr = old;
        if self.options.vr_normalization == VrNormalization::Normalize {
            if e.tag().is_private_creator_slot() {
                if old.is_string() && old != Vr::Lo {
                    vr = Vr::Lo;
                }
            } else if old != Vr::Un && !e.tag().is_private() {
                if let Some(entry) = crate::model::dictionary::dictionary().find_entry(e.tag()) {
                    if entry.keyword != "Unknown"
                        && !entry.vrs.is_empty()
                        && !entry.vrs.contains(&old)
                    {
                        vr = choose_canonical_vr(ds, e.tag(), &entry.vrs, syntax);
                    }
                }
            }
        }
        if vr != old {
            let safe = if old.is_string() && vr.is_string() {
                true
            } else {
                !old.is_string()
                    && !vr.is_string()
                    && old.unit_size() > 0
                    && old.unit_size() == vr.unit_size()
                    && old.byte_swap_size() == vr.byte_swap_size()
            };
            if !safe {
                return Err(Error::other(format!(
                    "{}: cannot normalize VR {} to {}; set WriteOptions::vr_normalization \
                     to VrNormalization::Preserve to keep the source VR",
                    e.tag(),
                    old.code(),
                    vr.code()
                )));
            }
        }
        if let Some(size) = byte_size {
            // Native 1/8-bit Pixel Data may have an odd byte count and is
            // padded to an even word length by the writer. Wider native
            // samples still require whole VR units.
            let allow_odd_native_pixel = e.tag() == &Tag::PIXEL_DATA
                && !syntax.is_encapsulated()
                && ds
                    .try_get::<u16>(Tag::BITS_ALLOCATED)
                    .is_none_or(|bits| bits <= 8);
            if is_fixed_width_binary(vr)
                && size % (vr.unit_size() as u64) != 0
                && !allow_odd_native_pixel
            {
                match self.options.wrong_length_binary {
                    WrongLengthBinary::Reject => {
                        return Err(Error::other(format!(
                            "{}: {} value length {} is not a multiple of the {}-byte VR unit",
                            e.tag(),
                            vr.code(),
                            size,
                            vr.unit_size()
                        )));
                    }
                    WrongLengthBinary::WriteAsUn => vr = Vr::Un,
                }
            }
        }
        Ok(vr)
    }

    /// Measured leaf size for an element written with effective VR `vr`.
    fn element_leaf_len(
        &self,
        e: &DicomElement,
        vr: Vr,
        syntax: &TransferSyntax,
        charset: Option<&Charsets>,
        byte_size: Option<u64>,
    ) -> Result<u64, Error> {
        Ok(self
            .measure_element_value(e, vr, syntax, charset, byte_size)?
            .0)
    }

    /// Measures a leaf value and returns the bytes the measurement had to
    /// allocate, so the write pass does not encode the same text twice.
    fn measure_element_value(
        &self,
        e: &DicomElement,
        vr: Vr,
        syntax: &TransferSyntax,
        charset: Option<&Charsets>,
        byte_size: Option<u64>,
    ) -> Result<(u64, Option<Vec<u8>>), Error> {
        let (value_len, encoded) = match byte_size {
            Some(_) if matches!(vr, Vr::Ae | Vr::Ui) => {
                let bytes = normalized_small_string_bytes(e, vr)?;
                let len = bytes.len() as u64;
                (len + len % 2, Some(bytes))
            }
            Some(size) => (size + size % 2, None),
            None => match encode_value(e, vr, charset)? {
                Some(bytes) => {
                    let len = bytes.len() as u64;
                    let cached = match bytes {
                        std::borrow::Cow::Owned(bytes) => Some(bytes),
                        std::borrow::Cow::Borrowed(_) => None,
                    };
                    (len + len % 2, cached)
                }
                None => {
                    return Err(Error::Data(DataError::Other {
                        message: format!("{}: expected a byte value", e.tag()),
                    }))
                }
            },
        };
        // A value longer than the 32-bit length field cannot be encoded;
        // `write_header` already rejects it, so the length API must too.
        u32_length(e.tag(), value_len)?;
        Ok((leaf_len(e.tag(), vr, value_len, syntax), encoded))
    }

    fn sequence_body_len(
        &self,
        seq: &DicomSequence,
        syntax: &TransferSyntax,
        charset: Option<&Charsets>,
    ) -> Result<u64, Error> {
        let mut total = 0u64;
        for item in seq.items() {
            let body = self.dataset_len(item, syntax, charset)?;
            total += 8 + body;
            if !self.options.explicit_length_sequence_items {
                total += 8;
            }
        }
        Ok(total)
    }

    /// Bytes covered by one group, excluding its group length element.
    fn group_length(
        &self,
        ds: &Dataset,
        group: u16,
        syntax: &TransferSyntax,
        charset: Option<&Charsets>,
    ) -> Result<u32, Error> {
        let mut total = 0u64;
        for item in ds.enumerate_group(group) {
            total += self.item_len(ds, item, syntax, charset)?;
        }
        u32::try_from(total).map_err(|_| length_overflow(&Tag::new(group, 0x0000), total))
    }
}

/// Recalculates the `(gggg,0000)` elements already present in `ds`, adding one
/// for a group that lacks it only when `create_if_missing` is set (L2;
/// fo-dicom `RecalculateGroupLengths`). Sequences are visited first so a nested
/// item's final encoding contributes to the enclosing group's length.
pub fn recalculate_group_lengths(
    ds: &mut Dataset,
    syntax: &TransferSyntax,
    create_if_missing: bool,
) -> Result<(), Error> {
    let writer = DicomWriter::default();
    recalculate_level(&writer, ds, syntax, create_if_missing, None)
}

fn recalculate_level(
    writer: &DicomWriter,
    ds: &mut Dataset,
    syntax: &TransferSyntax,
    create_if_missing: bool,
    inherited: Option<&Charsets>,
) -> Result<(), Error> {
    // PS3.5 §6.1.2.5.3: an item inherits (0008,0005) from its parent when it
    // carries none. Resolving every level with `None` priced inherited text as
    // UTF-8, so the enclosing group length differed from the bytes actually
    // written (and every later offset shifted with it).
    let charset = Charsets::resolve(ds, inherited)?;
    let sequences: Vec<Tag> = ds
        .items()
        .filter(|item| matches!(item, DicomItem::Sequence(_)))
        .map(|item| item.tag().clone())
        .collect();
    for tag in sequences {
        if let Some(seq) = ds.sequence_mut(tag) {
            for item in seq.items_mut() {
                recalculate_level(writer, item, syntax, create_if_missing, charset.as_ref())?;
            }
        }
    }
    let mut groups: Vec<u16> = ds.items().map(|item| item.tag().group()).collect();
    groups.dedup(); // items are in ascending tag order
    for group in groups {
        let tag = Tag::new(group, 0x0000);
        if ds.item(&tag).is_none() && !create_if_missing {
            continue;
        }
        let length = writer.group_length(ds, group, syntax, charset.as_ref())?;
        ds.insert_value_with_vr(tag, Vr::Ul, length);
    }
    Ok(())
}

/// Removes every `(gggg,0000)` group length element, or only the dataset's own
/// when `first_level_only` (L2; fo-dicom `RemoveGroupLengths`).
pub fn remove_group_lengths(ds: &mut Dataset, first_level_only: bool) {
    let tags: Vec<Tag> = ds
        .items()
        .filter(|item| matches!(item, DicomItem::Sequence(_)))
        .map(|item| item.tag().clone())
        .collect();
    if !first_level_only {
        for tag in tags {
            if let Some(seq) = ds.sequence_mut(tag) {
                for item in seq.items_mut() {
                    remove_group_lengths(item, false);
                }
            }
        }
    }
    // one pass instead of collecting every group-length Tag just to remove it
    ds.retain(|item| !item.tag().is_group_length());
}

/// Encodes a lazily stored string with the level's charset; `None` for a
/// non-string VR.
///
/// A byte-backed string VR (legal through [`DicomElement::new_bytes`]) is not
/// routed here at all: the writer streams its buffer, so the declared length
/// (`item_len`) and the written bytes always agree without materialization.
fn encode_value<'a>(
    e: &'a DicomElement,
    vr: Vr,
    charset: Option<&Charsets>,
) -> Result<Option<std::borrow::Cow<'a, [u8]>>, Error> {
    if !vr.is_string() {
        return Ok(None);
    }
    let ElementValue::Str(text) = e.value() else {
        // Unreachable from the writer: both call sites stream `Bytes` first.
        return Ok(None);
    };
    if vr == Vr::Ae {
        let value = normalize_ae_value(e.tag(), text)?;
        return Ok(Some(match value {
            std::borrow::Cow::Borrowed(value) => std::borrow::Cow::Borrowed(value.as_bytes()),
            std::borrow::Cow::Owned(value) => std::borrow::Cow::Owned(value.into_bytes()),
        }));
    }
    if vr == Vr::Ui {
        let value = normalize_ui_value(e.tag(), text)?;
        return Ok(Some(std::borrow::Cow::Borrowed(value.as_bytes())));
    }
    if e.tag().is_private_creator_slot() {
        return Ok(Some(std::borrow::Cow::Borrowed(text.as_bytes())));
    }
    if text.contains('\0') {
        return Err(Error::other(format!(
            "{}: {:?} value contains an embedded NUL character",
            e.tag(),
            vr
        )));
    }
    let bytes = match charset {
        // Every encoder preserves pure ASCII. UTF-8 without a
        // designation also preserves the entire input byte-for-byte.
        Some(c)
            if vr.is_character_encoded()
                && !(text.is_ascii()
                    || (c.first == encoding_rs::UTF_8
                        && c.first_designator.is_none()
                        && !c.strict_ascii)) =>
        {
            std::borrow::Cow::Owned(encode_multi_charset_declared_for_vr(
                text,
                c.first,
                &c.alternates,
                vr,
                c.first_designator,
                c.strict_ascii,
                c.strict_jis0201,
            ))
        }
        Some(_) => {
            // PS3.5 §6.1.2.3: the (0008,0005) replacement repertoire applies only
            // to SH, LO, ST, LT, PN, UC and UT. Every other string VR (AE, CS,
            // DA, TM, DT, AS, DS, IS, UI, UR) stays in the Default Character
            // Repertoire, so a declared character set does not license writing
            // UTF-8 bytes into them.
            if !vr.is_character_encoded() && !text.is_ascii() {
                return Err(Error::other(format!(
                    "{}: {:?} must use the Default Character Repertoire, \
                     not the declared character set",
                    e.tag(),
                    vr
                )));
            }
            std::borrow::Cow::Borrowed(text.as_bytes())
        }
        // No declared charset and no fallback encoding: the default
        // repertoire is ISO-IR 6, so raw UTF-8 would be decoded as
        // Latin-1 garbage. Refuse to write it (WR-03) instead of
        // emitting bytes that no reader can recover.
        None => {
            if !text.is_ascii() {
                return Err(Error::other(format!(
                    "{}: non-ASCII text requires a declared character set \
                     (or open with ReadOptions::fallback_encoding/open_with_encoding \
                     and declare it explicitly)",
                    e.tag()
                )));
            }
            std::borrow::Cow::Borrowed(text.as_bytes())
        }
    };
    Ok(Some(bytes))
}

/// Validates and trims one AE value component, attaching the tag context.
fn normalize_ae_component<'a>(tag: &Tag, part: &'a str) -> Result<&'a str, Error> {
    crate::validation::validate_ae_component(part)
        .map_err(|reason| Error::other(format!("{tag}: AE value {reason}")))
}

/// Validates and canonicalizes an AE value (PS3.5 Table 6.2-1): each
/// `\`-separated component drops insignificant leading/trailing spaces and
/// NULs, stays within the 16-byte printable Default Character Repertoire, and
/// is neither empty nor all-blank. The returned value borrows `text` when it
/// is already canonical.
fn normalize_ae_value<'a>(tag: &Tag, text: &'a str) -> Result<std::borrow::Cow<'a, str>, Error> {
    if text.is_empty() {
        return Ok(std::borrow::Cow::Borrowed(""));
    }
    if !text.contains('\\') {
        let value = normalize_ae_component(tag, text)?;
        return Ok(if value.len() == text.len() {
            std::borrow::Cow::Borrowed(text)
        } else {
            std::borrow::Cow::Owned(value.to_string())
        });
    }
    let mut changed = false;
    for part in text.split('\\') {
        let value = normalize_ae_component(tag, part)?;
        changed |= value.len() != part.len();
    }
    if !changed {
        return Ok(std::borrow::Cow::Borrowed(text));
    }
    let mut joined = String::with_capacity(text.len());
    for (index, part) in text.split('\\').enumerate() {
        if index > 0 {
            joined.push('\\');
        }
        joined.push_str(normalize_ae_component(tag, part)?);
    }
    Ok(std::borrow::Cow::Owned(joined))
}

/// Validates and canonicalizes a UI value: strip trailing legacy SPACE/NUL
/// padding and require one or more valid UID components (PS3.5 Table 6.2-1).
fn normalize_ui_value<'a>(tag: &Tag, text: &'a str) -> Result<&'a str, Error> {
    let value = crate::model::padding::trim_uid(text);
    if value.is_empty() {
        return Ok(value);
    }
    if value
        .chars()
        .any(|c| !(c.is_ascii_digit() || c == '.' || c == '\\'))
        || !value.split('\\').all(crate::model::uid::Uid::is_valid)
    {
        return Err(Error::other(format!("{tag}: invalid UI value")));
    }
    Ok(value)
}

/// Byte-backed AE/UI values are tiny and must still obey the write-time
/// padding/validity rules, so they are normalized instead of streamed raw.
fn normalized_small_string_bytes(e: &DicomElement, vr: Vr) -> Result<Vec<u8>, Error> {
    let buffer = e.value().as_buffer().ok_or_else(|| {
        Error::Data(DataError::Other {
            message: format!("{}: expected a byte value", e.tag()),
        })
    })?;
    let data = buffer.data()?;
    let text = std::str::from_utf8(&data).map_err(|_| {
        Error::other(format!(
            "{}: {:?} value is not valid ASCII text",
            e.tag(),
            vr
        ))
    })?;
    let value = match vr {
        Vr::Ae => match normalize_ae_value(e.tag(), text)? {
            std::borrow::Cow::Borrowed(value) => value,
            std::borrow::Cow::Owned(value) => return Ok(value.into_bytes()),
        },
        Vr::Ui => normalize_ui_value(e.tag(), text)?,
        _ => text,
    };
    Ok(value.as_bytes().to_vec())
}

/// PS3.5 §6.2.1: under a multi-valued Specific Character Set, the alphabetic
/// (first `=`-delimited) group of each Person Name value uses Value 1 only and
/// may not carry ISO 2022 code extensions. The default writer still encodes a
/// legacy group that needs an alternate so existing files round-trip; this
/// opt-in check rejects such a group (and any embedded ESC) by tag only.
fn check_pn_first_groups(
    e: &DicomElement,
    text: &str,
    charset: Option<&Charsets>,
) -> Result<(), Error> {
    for value in text.split('\\') {
        let first_group = value.split_once('=').map_or(value, |(group, _)| group);
        if first_group.contains('\x1b') {
            return Err(Error::other(format!(
                "{}: Person Name alphabetic group contains ESC",
                e.tag()
            )));
        }
        let Some(charset) = charset else {
            continue;
        };
        let encoded = encode_multi_charset_declared_for_vr(
            first_group,
            charset.first,
            &charset.alternates,
            Vr::Pn,
            charset.first_designator,
            charset.strict_ascii,
            charset.strict_jis0201,
        );
        if encoded.contains(&0x1B) {
            return Err(Error::other(format!(
                "{}: Person Name alphabetic group requires ISO 2022 code extensions",
                e.tag()
            )));
        }
    }
    Ok(())
}

/// PS3.5 §7.8.1: a Private Creator Data Element uses VR LO, single-valued
/// Default Character Repertoire text. Reject a wrong VR (UN, SQ, ...) before
/// touching bytes, enforce the LO limit before materializing a lazy buffer, and
/// check raw bytes without permissive decoding.
fn check_private_creator_item(item: &DicomItem) -> Result<(), Error> {
    let tag = item.tag();
    if !tag.is_private_creator_slot() {
        return Ok(());
    }
    let DicomItem::Element(element) = item else {
        return Err(private_creator_error(
            tag,
            format!(
                "Private Creator Data Elements must be a string element (PS3.5 §7.8.1), not {}",
                item.vr().code()
            ),
        ));
    };
    if !element.vr().is_string() {
        return Err(private_creator_error(
            tag,
            format!(
                "Private Creator Data Elements must be a string VR (PS3.5 §7.8.1), not {}",
                element.vr().code()
            ),
        ));
    }
    match element.value() {
        ElementValue::Str(text) => {
            crate::validation::validate_private_creator_bytes(text.as_bytes())
                .map_err(|reason| private_creator_error(tag, reason))
        }
        ElementValue::Bytes(buffer) => {
            if let Err(reason) = crate::validation::validate_private_creator_size(buffer.size()) {
                return Err(private_creator_error(tag, reason));
            }
            let bytes = buffer.data()?;
            crate::validation::validate_private_creator_bytes(&bytes)
                .map_err(|reason| private_creator_error(tag, reason))
        }
    }
}

fn private_creator_error(tag: &Tag, reason: impl std::fmt::Display) -> Error {
    Error::other(format!("{tag}: {reason}"))
}

/// A `BulkDataURI` carrier holds no bytes until the caller resolves it; writing
/// it as a zero-length value would silently drop the attribute's content
/// (PS3.18 F.2.2). A URI buffer with materialized fallback bytes is writable.
fn ensure_resolved_value(e: &DicomElement) -> Result<(), Error> {
    let Some(buffer) = e.value().as_buffer() else {
        return Ok(());
    };
    if buffer.bulk_uri().is_some() && buffer.size() == 0 {
        return Err(Error::other(format!(
            "{}: BulkDataURI value must be resolved before writing",
            e.tag()
        )));
    }
    Ok(())
}

/// CP-1066 guard: a value too long for a 16-bit length field is demoted to
/// UN and written with the 32-bit form.
fn effective_vr(vr: Vr, value_len: u64) -> (Vr, bool) {
    let long_form = !vr.is_16bit_length() || value_len > 0xFFFE;
    if vr.is_16bit_length() && value_len > 0xFFFE {
        (Vr::Un, true)
    } else {
        (vr, long_form)
    }
}

/// True when `vr` carries fixed-width binary values whose byte length must be a
/// whole multiple of the VR unit (PS3.5 §6.2, Table 6.2-1).
fn is_fixed_width_binary(vr: Vr) -> bool {
    !vr.is_string() && vr.unit_size() > 1
}

/// Chooses the dictionary VR for a standard tag whose dictionary row allows
/// more than one VR, using the surrounding dataset for the contextual choice
/// (PS3.5 §8.2 and PS3.3 C.7.6.3.1.2 Note).
fn choose_canonical_vr(ds: &Dataset, tag: &Tag, vrs: &[Vr], syntax: &TransferSyntax) -> Vr {
    if vrs.len() == 1 {
        return vrs[0];
    }
    if vrs.contains(&Vr::Ob) && vrs.contains(&Vr::Ow) {
        let bits_allocated = ds.try_get::<u16>(Tag::new(0x0028, 0x0100));
        if *tag == Tag::new(0x7FE0, 0x0010)
            && (syntax.is_encapsulated()
                || (syntax.is_explicit_vr() && bits_allocated.is_some_and(|bits| bits <= 8)))
        {
            return Vr::Ob;
        }
        return Vr::Ow;
    }
    if vrs.contains(&Vr::Us) && vrs.contains(&Vr::Ss) {
        let representation = ds.try_get::<u16>(Tag::new(0x0028, 0x0103));
        return if representation == Some(1) {
            Vr::Ss
        } else {
            Vr::Us
        };
    }
    vrs[0]
}

fn leaf_len(tag: &Tag, vr: Vr, value_len: u64, syntax: &TransferSyntax) -> u64 {
    header_len(tag, vr, value_len, syntax) + value_len
}

fn header_len(_tag: &Tag, vr: Vr, value_len: u64, syntax: &TransferSyntax) -> u64 {
    let (_, long_form) = effective_vr(vr, value_len);
    if syntax.is_explicit_vr() {
        if long_form {
            12
        } else {
            8
        }
    } else {
        8
    }
}

/// `FFFE,XXXX` item header.
fn write_item_tag<W: Write>(
    out: &mut ByteTargetWriter<W>,
    len: u64,
    defined: bool,
) -> Result<u64, Error> {
    out.write_u16(0xFFFE).map_err(io_err)?;
    out.write_u16(0xE000).map_err(io_err)?;
    let value = if defined {
        // CORE-27: never truncate an item length into the 32-bit field
        let value = u32::try_from(len).map_err(|_| {
            Error::Data(DataError::Other {
                message: format!("item length {len} exceeds the 4 GiB DICOM limit"),
            })
        })?;
        // 0xFFFFFFFF is the undefined-length marker, never a defined length.
        if value == 0xFFFF_FFFF {
            return Err(Error::Data(DataError::Other {
                message: format!("item length {len} collides with the undefined-length marker"),
            }));
        }
        value
    } else {
        0xFFFF_FFFF
    };
    out.write_u32(value).map_err(io_err)?;
    Ok(8)
}

/// A computed length does not fit the on-wire field (CORE-27): a DICOM
/// element/item length is a 32-bit value, so `> 4 GiB - 1` must be an error,
/// never a silent truncation.
fn length_overflow(tag: &Tag, len: u64) -> Error {
    Error::Data(DataError::Other {
        message: format!("{tag}: encoded length {len} exceeds the 4 GiB DICOM limit"),
    })
}

fn u32_length(tag: &Tag, len: u64) -> Result<u32, Error> {
    u32::try_from(len).map_err(|_| length_overflow(tag, len))
}

fn u16_length(tag: &Tag, len: u64) -> Result<u16, Error> {
    u16::try_from(len).map_err(|_| length_overflow(tag, len))
}

/// Item/sequence delimiter (`FFFE,E00D` / `FFFE,E0DD`) with a zero length.
fn write_delimiter<W: Write>(element: u16, out: &mut ByteTargetWriter<W>) -> Result<u64, Error> {
    out.write_u16(0xFFFE).map_err(io_err)?;
    out.write_u16(element).map_err(io_err)?;
    out.write_u32(0).map_err(io_err)?;
    Ok(8)
}

/// Streams a buffer, byte-swapping `unit`-wide groups when the target byte
/// order differs from the native one. `chunk_size` bounds each read/write
/// request (fo-dicom's write-side `LargeObjectSize`).
fn write_buffer<W: Write>(
    out: &mut ByteTargetWriter<W>,
    buffer: &dyn ByteBuffer,
    unit: usize,
    target: Endian,
    chunk_size: u64,
) -> Result<u64, Error> {
    let native = if cfg!(target_endian = "big") {
        Endian::Big
    } else {
        Endian::Little
    };
    if unit <= 1 || target == native {
        // IO-05: keep chunk boundaries on whole VR units so an `EndianBuffer`
        // (a big-endian value read from disk) is never asked to swap a misaligned
        // slice when the target happens to be the native order.
        let chunk = if unit <= 1 {
            chunk_size.max(1)
        } else {
            align_up(chunk_size.max(1), unit)
        };
        return out
            .write_buffer_with_chunk(buffer, chunk as usize)
            .map_err(io_err);
    }
    // IO-05: a chunk smaller than one VR unit can never hold a whole swap unit;
    // rounding it to the unit keeps `take` from collapsing to zero (which used to
    // slice past the end of `chunk`) and keeps the swap aligned across chunks.
    let chunk_size = usize::try_from(chunk_size.max(unit as u64)).unwrap_or(usize::MAX);
    let aligned_chunk = chunk_size - chunk_size % unit;
    out.write_buffer_chunks(buffer, aligned_chunk, unit)
        .map_err(io_err)
}

/// Rounds `n` up to the next multiple of `unit` (used to keep chunked swaps aligned).
fn align_up(n: u64, unit: usize) -> u64 {
    let unit = unit as u64;
    n.saturating_add(unit - 1) / unit * unit
}

/// PS3.5 §7.1: a tag may appear at most once in one dataset. Distinct private
/// creators make two `Tag`s compare unequal, so the raw group/element pair is
/// compared. The write and length paths share this check: a dataset that is
/// measured must also be writable.
fn check_duplicate_tag(previous: &mut Option<(u16, u16)>, tag: &Tag) -> Result<(), Error> {
    let raw = (tag.group(), tag.element());
    if *previous == Some(raw) {
        return Err(Error::other(format!(
            "duplicate tag ({:04X},{:04X}) in one dataset",
            raw.0, raw.1
        )));
    }
    *previous = Some(raw);
    Ok(())
}

fn io_err(e: std::io::Error) -> Error {
    // A failed target write is a writer error, not a reader one (keeps the
    // two paths distinguishable).
    Error::Writer(crate::error::WriterError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::dataset_builder::parse_dataset_bytes;
    use crate::model::buffer::MemoryBuffer;
    use crate::model::transfer_syntax::syntaxes;
    use std::sync::Arc;

    fn le() -> Arc<TransferSyntax> {
        syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone()
    }

    fn implicit() -> Arc<TransferSyntax> {
        syntaxes::IMPLICIT_VR_LITTLE_ENDIAN.clone()
    }

    fn be() -> Arc<TransferSyntax> {
        syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone()
    }

    fn encode(ds: &Dataset, syntax: &TransferSyntax, options: WriteOptions) -> Vec<u8> {
        let mut out = Vec::new();
        DicomWriter::new(options)
            .write_dataset(ds, syntax, &mut out)
            .unwrap();
        out
    }

    fn sample() -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::ACCESSION_NUMBER, Vr::Sh, "ACC1");
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        ds.insert(crate::model::element::DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(MemoryBuffer::from(vec![0x00, 0x02])),
        ))
        .unwrap();
        ds
    }

    #[test]
    fn ge_swap_pixel_data_swaps_only_native_ow_pixel_data() {
        use crate::model::transfer_syntax::syntaxes;
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(MemoryBuffer::from(0x1234u16.to_ne_bytes().to_vec())),
        )));
        let pixels: Vec<u8> = [1u16, 2].into_iter().flat_map(u16::to_ne_bytes).collect();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(pixels)),
        )));
        let ge = encode(
            &ds,
            &syntaxes::GE_PRIVATE_IMPLICIT_VR_BIG_ENDIAN,
            WriteOptions::default(),
        );
        assert_eq!(
            ge,
            [
                0x28, 0x00, 0x10, 0x00, 0x02, 0x00, 0x00, 0x00, 0x34, 0x12, 0xE0, 0x7F, 0x10, 0x00,
                0x04, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x02,
            ]
        );
        let le = encode(
            &ds,
            &syntaxes::IMPLICIT_VR_LITTLE_ENDIAN,
            WriteOptions::default(),
        );
        assert_eq!(
            le,
            [
                0x28, 0x00, 0x10, 0x00, 0x02, 0x00, 0x00, 0x00, 0x34, 0x12, 0xE0, 0x7F, 0x10, 0x00,
                0x04, 0x00, 0x00, 0x00, 0x01, 0x00, 0x02, 0x00,
            ]
        );
    }

    #[test]
    fn ge_swap_pixel_data_pads_and_swaps_source_ob_as_ow_words() {
        // Regression: source OB is a packed low-byte-first stream and the GE
        // syntax writes native Pixel Data as big-endian OW words. [11,22,33]
        // becomes words 0x2211, 0x0033 -> wire [22,11,00,33]. The old writer
        // skipped the swap for OB and appended the pad after swapping.
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(MemoryBuffer::from(vec![0x11, 0x22, 0x33])),
        )));
        let ge = syntaxes::GE_PRIVATE_IMPLICIT_VR_BIG_ENDIAN.clone();
        let expected_wire = [
            0xE0, 0x7F, 0x10, 0x00, 0x04, 0x00, 0x00, 0x00, 0x22, 0x11, 0x00, 0x33,
        ];
        for chunk in [1, 2, 1024 * 1024] {
            let options = WriteOptions {
                large_object_size: chunk,
                ..Default::default()
            };
            let bytes = encode(&ds, &ge, options.clone());
            assert_eq!(bytes, expected_wire, "chunk size {chunk}");
            assert_eq!(
                DicomWriter::new(options).dataset_length(&ds, &ge).unwrap(),
                bytes.len() as u64
            );
        }

        let back = parse_dataset_bytes(&expected_wire, &ge).unwrap();
        let pixel_data = back.get_element(Tag::PIXEL_DATA).unwrap();
        assert_eq!(pixel_data.vr(), Vr::Ow, "implicit native Pixel Data is OW");
        let normalized = pixel_data.value().as_buffer().unwrap().data().unwrap();
        let expected_ow: Vec<u8> = [0x2211u16, 0x0033]
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect();
        assert_eq!(&*normalized, expected_ow.as_slice());

        // Encoding the normalized OW value produces the same wire bytes.
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(expected_ow)),
        )));
        assert_eq!(
            encode(&ds, &ge, WriteOptions::default()),
            expected_wire,
            "OB and normalized OW must produce identical GE wire bytes"
        );
    }

    #[test]
    fn ge_swap_pixel_data_rejects_odd_ow_length() {
        // A fixed-width OW value must be a whole number of 2-byte words; the
        // writer no longer pads an odd 3-byte source into a different value
        // when the samples are wider than 8 bits.
        let mut ds = Dataset::new();
        ds.set_validation(false);
        ds.insert_value(Tag::BITS_ALLOCATED, 16u16);
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(vec![0x11, 0x22, 0x33])),
        )));
        let ge = syntaxes::GE_PRIVATE_IMPLICIT_VR_BIG_ENDIAN.clone();
        let mut out = Vec::new();
        let error = DicomWriter::default()
            .write_dataset(&ds, &ge, &mut out)
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("not a multiple of the 2-byte VR unit"));
        assert!(out.is_empty());
    }

    #[test]
    fn ge_swap_pixel_data_handles_packed_1_bit_and_16_bit_samples() {
        let ge = syntaxes::GE_PRIVATE_IMPLICIT_VR_BIG_ENDIAN.clone();
        // 1-bit packed samples: one byte is the low half of a 16-bit word.
        let mut one_bit = Dataset::new();
        one_bit.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(MemoryBuffer::from(vec![0xAA])),
        )));
        assert_eq!(
            encode(&one_bit, &ge, WriteOptions::default()),
            [0xE0, 0x7F, 0x10, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0xAA]
        );

        // 16-bit samples: OW host words become big-endian wire words and
        // round-trip to the same host-normalized OW bytes.
        let words = [0x0102u16, 0x0304];
        let ow_bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
        let mut sixteen_bit = Dataset::new();
        sixteen_bit.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(ow_bytes.clone())),
        )));
        let wire = encode(&sixteen_bit, &ge, WriteOptions::default());
        let expected_wire: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
        assert_eq!(&wire[8..], expected_wire.as_slice());
        let back = parse_dataset_bytes(&wire, &ge).unwrap();
        let pixel_data = back.get_element(Tag::PIXEL_DATA).unwrap();
        assert_eq!(pixel_data.vr(), Vr::Ow);
        let normalized = pixel_data.value().as_buffer().unwrap().data().unwrap();
        assert_eq!(&*normalized, ow_bytes.as_slice());
    }

    #[test]
    fn text_encoding_check_reports_loss_without_exposing_text_or_changing_output() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "\\ISO 2022 IR 58");
        ds.insert_str(Tag::STUDY_DESCRIPTION, Vr::Lo, "中文?");
        DicomWriter::validate_text_encoding(&ds).unwrap();
        let mut child = Dataset::new();
        child.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Secret^龘");
        ds.insert_sequence(Tag::CONTENT_SEQUENCE).push(child);
        let before = encode(&ds, &le(), WriteOptions::default());
        let error = DicomWriter::validate_text_encoding(&ds)
            .unwrap_err()
            .to_string();
        assert!(error.contains("(0010,0010)"));
        assert!(!error.contains("Secret") && !error.contains('龘'));
        assert_eq!(encode(&ds, &le(), WriteOptions::default()), before);
        ds.sequence_mut(Tag::CONTENT_SEQUENCE).unwrap().items_mut()[0].insert_str(
            Tag::SPECIFIC_CHARACTER_SET,
            Vr::Cs,
            "ISO_IR 192",
        );
        DicomWriter::validate_text_encoding(&ds).unwrap();
        let back =
            parse_dataset_bytes(&encode(&ds, &le(), WriteOptions::default()), &le()).unwrap();
        assert_eq!(
            back.get_sequence(Tag::CONTENT_SEQUENCE).unwrap().items()[0]
                .get_str(Tag::PATIENT_NAME)
                .unwrap(),
            "Secret^龘"
        );
    }

    #[test]
    fn inherited_declaration_takes_precedence_over_reader_fallback() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "\\ISO 2022 IR 58");
        let mut child = Dataset::new();
        child.insert_str(Tag::STUDY_DESCRIPTION, Vr::Lo, "中文");
        ds.insert_sequence(Tag::CONTENT_SEQUENCE).push(child);
        ds.set_fallback_encodings(vec![encoding_rs::WINDOWS_1252]);
        let bytes = encode(&ds, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(
            back.get_sequence(Tag::CONTENT_SEQUENCE).unwrap().items()[0]
                .get_str(Tag::STUDY_DESCRIPTION)
                .unwrap(),
            "中文"
        );
    }

    #[test]
    fn charset_switches_within_a_value_and_restores_the_first_g1_set() {
        let mut ds = Dataset::new();
        ds.insert_str(
            Tag::SPECIFIC_CHARACTER_SET,
            Vr::Cs,
            "ISO 2022 IR 100\\ISO 2022 IR 144",
        );
        ds.insert_str(Tag::STUDY_DESCRIPTION, Vr::Lo, "éЖ");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::STUDY_DESCRIPTION).unwrap(), "éЖ");
        assert!(bytes.ends_with(b"\x1b-A\xe9\x1b-L\xb6\x1b-A "));
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Ж^Ж=Ж\\Ж");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        for &delimiter in b"^=\\" {
            let mut expected = *b"\x1b-A^\x1b-L";
            expected[3] = delimiter;
            assert!(bytes.windows(7).any(|w| w == expected));
        }
    }

    #[test]
    fn pn_alphabetic_groups_use_value_one_without_designators() {
        // PS3.5 §6.2.1: the alphabetic (first `=`-delimited) group of each VM
        // uses Value 1 only and carries no ISO 2022 designator, even when
        // Value 1 is spelled as an ISO 2022 term; the ideographic group keeps
        // its alternate designation.
        let mut ds = Dataset::new();
        ds.insert_str(
            Tag::SPECIFIC_CHARACTER_SET,
            Vr::Cs,
            "ISO 2022 IR 100\\ISO 2022 IR 144",
        );
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Müller^Jürgen=Ж\\Émile^René=Ж");
        DicomWriter::validate_text_encoding(&ds).unwrap();
        let bytes = encode(&ds, &le(), WriteOptions::default());
        let expected: &[u8] =
            b"M\xFCller^J\xFCrgen=\x1B-L\xB6\x1B-A\\\xC9mile^Ren\xE9=\x1B-L\xB6\x1B-A";
        assert!(
            bytes.windows(expected.len()).any(|w| w == expected),
            "PN bytes: {bytes:02X?}"
        );
        assert_eq!(
            DicomWriter::default().dataset_length(&ds, &le()).unwrap(),
            bytes.len() as u64
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(
            back.get_str(Tag::PATIENT_NAME).unwrap(),
            "Müller^Jürgen=Ж\\Émile^René=Ж"
        );

        // UTF-8, GBK and GB18030 keep their single-repertoire policy.
        for charset in ["ISO_IR 192", "GBK", "GB18030"] {
            let mut ds = Dataset::new();
            ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, charset);
            ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "王^小明=王");
            DicomWriter::validate_text_encoding(&ds).unwrap();
        }
    }

    #[test]
    fn validate_text_encoding_rejects_legacy_pn_first_groups_using_escapes() {
        // Legacy values still round-trip through an alternate in the default
        // writer; the opt-in check reports the tag without the stored text.
        for (charset, name) in [
            ("ISO 2022 IR 100\\ISO 2022 IR 144", "Ж^Ж=Ж"),
            ("\\ISO 2022 IR 87", "やまだ^たろう"),
            ("\\ISO 2022 IR 149", "김희중"),
        ] {
            let mut ds = Dataset::new();
            ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, charset);
            ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, name);
            let bytes = encode(&ds, &le(), WriteOptions::default());
            let back = parse_dataset_bytes(&bytes, &le()).unwrap();
            assert_eq!(
                back.get_str(Tag::PATIENT_NAME).unwrap(),
                name,
                "legacy round-trip changed for {charset}"
            );
            let error = DicomWriter::validate_text_encoding(&ds)
                .unwrap_err()
                .to_string();
            assert!(error.contains("(0010,0010)"), "{charset}: {error}");
            assert!(
                !error.contains(name) && !error.contains(charset),
                "the error must name the tag only: {error}"
            );
        }
    }

    #[test]
    fn validate_text_encoding_rejects_esc_in_a_pn_alphabetic_group() {
        let mut ds = Dataset::new();
        ds.set_validation(false);
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe\u{1B}^John=山田");
        let error = DicomWriter::validate_text_encoding(&ds)
            .unwrap_err()
            .to_string();
        assert!(error.contains("(0010,0010)"), "{error}");
        assert!(!error.contains("Doe") && !error.contains('山'), "{error}");
    }

    #[test]
    fn charset_latin5_alternate_designates_turkish() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "\\ISO 2022 IR 148");
        ds.insert_str(Tag::STUDY_DESCRIPTION, Vr::Lo, "Ğ");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        assert!(bytes.ends_with(b"\x1b-M\xd0"));
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::STUDY_DESCRIPTION).unwrap(), "Ğ");
    }

    #[test]
    fn charset_ir58_excludes_gbk_extensions_even_inside_the_symbol_rows() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "\\ISO 2022 IR 58");
        ds.insert_str(Tag::STUDY_DESCRIPTION, Vr::Lo, "中龘ⅰ文");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::STUDY_DESCRIPTION).unwrap(), "中??文");

        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "GBK");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        assert!(bytes.ends_with(b"\xd6\xd0\xfd\x93\xa2\xa1\xce\xc4"));
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::STUDY_DESCRIPTION).unwrap(), "中龘ⅰ文");
    }

    #[test]
    fn charset_single_iso2022_term_cannot_enable_code_extensions() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO 2022 IR 58");
        ds.insert_str(Tag::STUDY_DESCRIPTION, Vr::Lo, "中文");
        let mut out = Vec::new();
        let writer = DicomWriter::default();
        assert!(writer.write_dataset(&ds, &le(), &mut out).is_err());
        assert!(out.is_empty());
        assert!(writer.dataset_length(&ds, &le()).is_err());
    }

    #[test]
    fn a_declared_charset_does_not_license_utf8_in_ae() {
        // PS3.5 §6.1.2.3: the replacement repertoire applies only to
        // SH/LO/ST/LT/PN/UC/UT. AE stays in the Default Character Repertoire
        // (Table 6.2-1), so ISO_IR 192 must not admit UTF-8 bytes in an AE.
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
        ds.insert_str(Tag::RETRIEVE_AE_TITLE, Vr::Ae, "M\u{FC}ller");
        let mut out = Vec::new();
        let error = DicomWriter::default()
            .write_dataset(&ds, &le(), &mut out)
            .unwrap_err();
        assert!(
            error.to_string().contains("Default Character Repertoire"),
            "expected the AE repertoire error: {error}"
        );
    }

    #[test]
    fn private_creator_slots_stay_in_the_default_repertoire() {
        // PS3.5 §7.8.1: even with UTF-8 declared, a Private Creator Data
        // Element may only hold single-valued Default Character Repertoire
        // text, so the reader's creator binding matches the decoded element.
        let slot = Tag::new(0x0029, 0x0010);
        for bad in ["ACMÉ", "ACME\u{1B}-A", "ACME\tX", "ACME\0X", "ACME\\BETA"] {
            let mut ds = Dataset::new();
            ds.set_validation(false);
            ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
            ds.insert_str(slot.clone(), Vr::Lo, bad);
            let writer = DicomWriter::default();
            let mut out = Vec::new();
            let error = writer
                .write_dataset(&ds, &le(), &mut out)
                .expect_err("non-conformant creator value must be refused");
            assert!(
                error.to_string().contains("Private Creator"),
                "{bad:?}: the error names the slot: {error}"
            );
            assert!(out.is_empty(), "{bad:?} refused before writing bytes");
            assert!(
                writer.dataset_length(&ds, &le()).is_err(),
                "{bad:?}: the length path reports it too"
            );
            assert!(
                DicomWriter::validate_text_encoding(&ds).is_err(),
                "{bad:?}: the text encoding check reports it too"
            );
        }

        // An ASCII creator still writes and round-trips under a declared charset.
        let mut ok = Dataset::new();
        ok.set_validation(false);
        ok.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
        ok.insert_str(slot.clone(), Vr::Lo, "ACME");
        let bytes = encode(&ok, &le(), WriteOptions::default());
        assert_eq!(
            DicomWriter::default().dataset_length(&ok, &le()).unwrap(),
            bytes.len() as u64
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(&slot).unwrap(), "ACME");

        // Ordinary LO text still preserves non-ASCII with a declared charset.
        let mut lo = Dataset::new();
        lo.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
        lo.insert_str(Tag::STUDY_DESCRIPTION, Vr::Lo, "Müller 王");
        let bytes = encode(&lo, &le(), WriteOptions::default());
        assert!(bytes
            .windows("Müller 王".len())
            .any(|w| w == "Müller 王".as_bytes()));
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::STUDY_DESCRIPTION).unwrap(), "Müller 王");
        DicomWriter::validate_text_encoding(&lo).unwrap();
    }

    #[test]
    fn byte_backed_private_creator_slots_are_checked_on_measure_and_write() {
        let slot = Tag::new(0x0029, 0x0010);
        let bad_bytes: [&[u8]; 7] = [
            &b"ACM\xE9"[..],
            &b"ACME\x1B-A"[..],
            &b"ACME\\BETA"[..],
            &b"ACME\x01"[..],
            &b"ACME\0"[..],
            &b"ACME\t"[..],
            &b"ACME\x7F"[..],
        ];
        for bad in bad_bytes {
            let mut ds = Dataset::new();
            ds.set_validation(false);
            ds.insert_or_update(DicomElement::new_bytes(
                slot.clone(),
                Vr::Lo,
                Arc::new(MemoryBuffer::from(bad.to_vec())),
            ));
            let writer = DicomWriter::default();
            let mut out = Vec::new();
            assert!(
                writer.write_dataset(&ds, &le(), &mut out).is_err(),
                "{bad:?}"
            );
            assert!(out.is_empty(), "{bad:?} refused before writing bytes");
            assert!(writer.dataset_length(&ds, &le()).is_err(), "{bad:?} length");
            assert!(
                DicomWriter::validate_text_encoding(&ds).is_err(),
                "{bad:?} text check"
            );
        }

        let mut ok = Dataset::new();
        ok.set_validation(false);
        ok.insert_or_update(DicomElement::new_bytes(
            slot.clone(),
            Vr::Lo,
            Arc::new(MemoryBuffer::from(b"ACME".to_vec())),
        ));
        let bytes = encode(&ok, &le(), WriteOptions::default());
        assert_eq!(
            DicomWriter::default().dataset_length(&ok, &le()).unwrap(),
            bytes.len() as u64
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(&slot).unwrap(), "ACME");

        // A lazy non-creator private value is still streamed without `data()`.
        let mut ordinary = Dataset::new();
        ordinary.set_validation(false);
        ordinary.insert_or_update(DicomElement::new_bytes(
            Tag::new(0x0029, 0x1001),
            Vr::Lo,
            Arc::new(StreamOnlyBuffer(b"ACME1".to_vec())),
        ));
        let bytes = encode(&ordinary, &le(), WriteOptions::default());
        assert_eq!(
            DicomWriter::default()
                .dataset_length(&ordinary, &le())
                .unwrap(),
            bytes.len() as u64
        );
    }

    #[test]
    fn nested_private_creator_slots_are_checked_on_measure_and_write() {
        let slot = Tag::new(0x0029, 0x0010);
        let mut item = Dataset::new();
        item.set_validation(false);
        item.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
        item.insert_str(slot, Vr::Lo, "ACMÉ");
        let mut ds = Dataset::new();
        ds.insert_sequence(Tag::REFERENCED_STUDY_SEQUENCE)
            .push(item);
        let mut out = Vec::new();
        let writer = DicomWriter::default();
        assert!(writer.write_dataset(&ds, &le(), &mut out).is_err());
        assert!(out.is_empty());
        assert!(writer.dataset_length(&ds, &le()).is_err());
    }

    #[test]
    fn private_creator_slots_reject_wrong_vr_and_oversized_buffers() {
        let slot = Tag::new(0x0029, 0x0010);
        let writer = DicomWriter::default();
        let mut invalid = Vec::new();

        // UN is byte-backed; use the materialization guard so a wrong VR is
        // rejected before `data()` is called.
        let mut un = Dataset::new();
        un.set_validation(false);
        un.insert_or_update(DicomElement::new_bytes(
            slot.clone(),
            Vr::Un,
            Arc::new(StreamOnlyBuffer(b"ACME".to_vec())),
        ));
        invalid.push(("UN", un));

        let mut sq = Dataset::new();
        sq.set_validation(false);
        sq.insert_sequence(slot.clone());
        invalid.push(("SQ", sq));

        let mut long_str = Dataset::new();
        long_str.set_validation(false);
        long_str.insert_str(slot.clone(), Vr::Lo, "A".repeat(65));
        invalid.push(("oversized text", long_str));

        for (label, ds) in invalid {
            let mut out = Vec::new();
            assert!(
                writer.write_dataset(&ds, &le(), &mut out).is_err(),
                "{label} must be refused"
            );
            assert!(out.is_empty(), "{label} refused before writing bytes");
            assert!(
                writer.dataset_length(&ds, &le()).is_err(),
                "{label} length path"
            );
            assert!(
                DicomWriter::validate_text_encoding(&ds).is_err(),
                "{label} text encoding check"
            );
        }

        // An oversized lazy buffer is rejected from `size()` without `data()`.
        let mut oversized = Dataset::new();
        oversized.set_validation(false);
        oversized.insert_or_update(DicomElement::new_bytes(
            slot,
            Vr::Lo,
            Arc::new(StreamOnlyBuffer(vec![b'A'; 65])),
        ));
        let mut out = Vec::new();
        assert!(writer.write_dataset(&oversized, &le(), &mut out).is_err());
        assert!(out.is_empty());
        assert!(writer.dataset_length(&oversized, &le()).is_err());
        assert!(DicomWriter::validate_text_encoding(&oversized).is_err());
    }

    #[test]
    fn writer_keeps_legacy_repeated_private_creator_identifiers() {
        // Full Dataset::validate rejects duplicate slot reservations, but the
        // writer keeps round-tripping legacy datasets that repeat an identifier.
        let mut ds = Dataset::new();
        ds.set_validation(false);
        ds.insert_str(Tag::new(0x0029, 0x0010), Vr::Lo, "ACME");
        ds.insert_str(Tag::new(0x0029, 0x0011), Vr::Lo, "ACME ");
        let writer = DicomWriter::default();
        let bytes = encode(&ds, &le(), WriteOptions::default());
        assert_eq!(
            writer.dataset_length(&ds, &le()).unwrap(),
            bytes.len() as u64
        );
        DicomWriter::validate_text_encoding(&ds).unwrap();
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::new(0x0029, 0x0010)).unwrap(), "ACME");
        assert_eq!(
            back.get_str(Tag::new(0x0029, 0x0011)).unwrap().trim(),
            "ACME"
        );
    }

    #[test]
    fn defined_lengths_measure_each_value_once() {
        // Three nested defined-length sequences: every enclosing body used to
        // re-measure the innermost value (8 size() calls for one leaf). One
        // measurement pass makes the depth irrelevant: the value is measured
        // once and written once.
        use crate::model::buffer::ByteBuffer;
        use crate::model::element::DicomElement;
        use crate::model::item::DicomItem;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SIZES: AtomicUsize = AtomicUsize::new(0);

        #[derive(Debug)]
        struct CountingBuffer(Vec<u8>);
        impl ByteBuffer for CountingBuffer {
            fn size(&self) -> u64 {
                SIZES.fetch_add(1, Ordering::SeqCst);
                self.0.len() as u64
            }
            fn is_memory(&self) -> bool {
                true
            }
            fn data(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
                Ok(std::borrow::Cow::Borrowed(&self.0))
            }
            fn as_slice(&self) -> Option<&[u8]> {
                Some(&self.0)
            }
        }

        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(CountingBuffer(vec![0, 1])),
        )));
        for level in 0..3u16 {
            let mut outer = Dataset::new();
            outer
                .insert_sequence(Tag::new(0x0008, 0x1115 + level))
                .push(ds);
            ds = outer;
        }

        SIZES.store(0, Ordering::SeqCst);
        let options = WriteOptions {
            explicit_length_sequences: true,
            explicit_length_sequence_items: true,
            ..WriteOptions::default()
        };
        let writer = DicomWriter::new(options);
        let mut out = Vec::new();
        writer.write_dataset(&ds, &le(), &mut out).unwrap();

        let calls = SIZES.load(Ordering::SeqCst);
        assert!(
            calls <= 3,
            "the leaf was measured {calls} times; one measurement plus the write is expected \
             (it was 8 with three levels before the single-pass measure)"
        );
        // The measured tree and the standalone length API must agree.
        assert_eq!(
            out.len() as u64,
            writer.dataset_length(&ds, &le()).unwrap(),
            "written bytes differ from the measured length"
        );
    }

    #[test]
    fn a_data_set_level_item_tag_is_refused() {
        // PS3.5 §7.5: the FFFE group only exists as the Value of an SQ and is
        // encoded as Implicit VR; a data-set-level orphan (the reader's T5
        // tolerance) has no legal encoding, so the writer must refuse instead of
        // emitting an item tag followed by a VR (which every reader parses as a
        // length, desynchronizing the stream).
        let mut ds = Dataset::new();
        ds.insert_sequence(Tag::ITEM).push(Dataset::new());
        let mut out = Vec::new();
        let error = DicomWriter::default()
            .write_dataset(&ds, &le(), &mut out)
            .unwrap_err();
        assert!(
            error.to_string().contains("FFFE"),
            "the error should name the tag: {error}"
        );
        assert!(out.is_empty(), "a refused item must write nothing");
    }

    #[test]
    fn a_duplicate_group_element_pair_is_rejected() {
        use crate::model::private_creator::PrivateCreator;
        // PS3.5 §7.1: a tag may appear at most once in a dataset. Two private
        // creators make the Tags distinct in the BTreeMap, but the wire still
        // carries the same (0029,1001) twice.
        let mut ds = Dataset::new();
        for creator in ["ACME", "BETA"] {
            ds.insert_or_update(DicomElement::new_str(
                Tag::private(0x0029, 0x1001, Arc::new(PrivateCreator::new(creator))),
                Vr::Lo,
                creator,
            ));
        }
        assert_eq!(ds.len(), 2, "both creators are stored");
        let mut out = Vec::new();
        let error = DicomWriter::default()
            .write_dataset(&ds, &le(), &mut out)
            .expect_err("the same (group,element) must not be serialized twice");
        assert!(
            error.to_string().contains("duplicate tag"),
            "the error names the duplicate: {error}"
        );

        // A normal dataset (including one private element) still writes.
        let mut ok = sample();
        ok.insert_or_update(DicomElement::new_str(
            Tag::private(0x0029, 0x1001, Arc::new(PrivateCreator::new("ACME"))),
            Vr::Lo,
            "one",
        ));
        encode(&ok, &le(), WriteOptions::default());
    }

    #[test]
    fn a_uri_only_value_is_not_written_as_empty_data() {
        use crate::model::buffer::BulkDataUri;
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(BulkDataUri::new("http://example.org/x")),
        ));
        let mut out = Vec::new();
        let error = DicomWriter::default()
            .write_dataset(&ds, &le(), &mut out)
            .expect_err("an unresolved BulkDataURI must not become an empty value");
        assert!(
            error.to_string().contains("BulkDataURI"),
            "the error names the cause: {error}"
        );

        // A URI with materialized fallback bytes may be written.
        let mut resolved = Dataset::new();
        resolved.insert_or_update(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(BulkDataUri::with_data("http://example.org/x", vec![1u8, 2])),
        ));
        let bytes = encode(&resolved, &le(), WriteOptions::default());
        assert!(bytes.ends_with(&[1, 2]), "the fallback bytes are written");
    }

    #[test]
    fn non_ascii_text_without_a_charset_is_a_write_error() {
        // Without (0008,0005) the default repertoire is ISO-IR 6, so raw UTF-8
        // must not be emitted: a reader would decode it under another charset.
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "山田");
        let mut out = Vec::new();
        let error = DicomWriter::default()
            .write_dataset(&ds, &le(), &mut out)
            .expect_err("raw UTF-8 without a declared charset must fail");
        assert!(
            error.to_string().contains("character set"),
            "the error names the missing charset: {error}"
        );
        assert!(
            DicomWriter::default().dataset_length(&ds, &le()).is_err(),
            "the length path reports it too"
        );

        // ASCII-only values keep writing without a charset.
        let mut ascii = Dataset::new();
        ascii.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Yamada^Taro");
        let bytes = encode(&ascii, &le(), WriteOptions::default());
        assert!(bytes.windows(10).any(|w| w == b"Yamada^Tar"));

        // A dataset parsed with a fallback encoding still writes with it.
        let mut latin = Dataset::new();
        latin.set_fallback_encodings(vec![crate::encoding::charset::charset_encoding(
            "ISO_IR 100",
        )]);
        latin.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Müller");
        let bytes = encode(&latin, &le(), WriteOptions::default());
        assert!(
            bytes.contains(&0xFC),
            "the fallback Latin-1 encoding is used: {bytes:02X?}"
        );
    }

    #[test]
    fn leaf_headers_explicit_and_implicit() {
        let ds = sample();
        let explicit = encode(&ds, &le(), WriteOptions::default());
        // (0008,0050) SH "ACC1": 4 tag + 2 vr + 2 len + 4 value
        assert_eq!(
            &explicit[..10],
            &[0x08, 0x00, 0x50, 0x00, b'S', b'H', 4, 0, b'A', b'C']
        );
        let implicit = encode(&ds, &implicit(), WriteOptions::default());
        // implicit: 4 tag + 4 len, no VR bytes
        assert_eq!(&implicit[..8], &[0x08, 0x00, 0x50, 0x00, 4, 0, 0, 0]);
    }

    #[test]
    fn declared_length_matches_encoded_size() {
        let ds = sample();
        for syntax in [le(), implicit(), be()] {
            let bytes = encode(&ds, &syntax, WriteOptions::default());
            let declared = DicomWriter::default().dataset_length(&ds, &syntax).unwrap();
            assert_eq!(
                declared,
                bytes.len() as u64,
                "WR-02 must match WR-01 for {syntax:?}"
            );
        }
    }

    #[test]
    fn round_trip_explicit_little_endian() {
        let ds = sample();
        let bytes = encode(&ds, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::PATIENT_NAME).unwrap(), "Doe^John");
        let rows: u16 = back.get(Tag::ROWS).unwrap();
        assert_eq!(rows, 512);
        assert_eq!(back, ds, "byte round-trip preserves the dataset");
    }

    #[test]
    fn round_trip_implicit_and_big_endian() {
        let ds = sample();
        for syntax in [implicit(), be()] {
            let bytes = encode(&ds, &syntax, WriteOptions::default());
            let back = parse_dataset_bytes(&bytes, &syntax).unwrap();
            assert_eq!(back, ds, "round-trip under {syntax:?}");
        }
    }

    #[test]
    fn undefined_sequence_writes_delimiters() {
        let mut ds = Dataset::new();
        let seq_tag = Tag::REFERENCED_IMAGE_SEQUENCE;
        let seq = ds.insert_sequence(seq_tag.clone());
        let mut item = Dataset::new();
        item.insert_str(Tag::REFERENCED_SOP_CLASS_UID, Vr::Ui, "1.2.3");
        seq.push(item);

        let bytes = encode(&ds, &le(), WriteOptions::default());
        // SQ header: tag + "SQ" + 2 reserved + FFFFFFFF
        assert_eq!(&bytes[4..6], b"SQ");
        assert_eq!(
            &bytes[8..12],
            &[0xFF, 0xFF, 0xFF, 0xFF],
            "undefined SQ length"
        );
        // item header with undefined length
        assert_eq!(&bytes[12..16], &[0xFE, 0xFF, 0x00, 0xE0]);
        assert_eq!(&bytes[16..20], &[0xFF, 0xFF, 0xFF, 0xFF]);
        // ends with the sequence delimiter
        let tail = &bytes[bytes.len() - 8..];
        assert_eq!(
            tail,
            &[0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0],
            "sequence delimiter"
        );

        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back, ds);
    }

    #[test]
    fn explicit_length_sequence_round_trip() {
        let mut ds = Dataset::new();
        let seq = ds.insert_sequence(Tag::REFERENCED_IMAGE_SEQUENCE);
        let mut item = Dataset::new();
        item.insert_str(Tag::REFERENCED_SOP_CLASS_UID, Vr::Ui, "1.2.3");
        seq.push(item);

        let options = WriteOptions {
            explicit_length_sequences: true,
            explicit_length_sequence_items: true,
            keep_group_lengths: false,
            ..Default::default()
        };
        let bytes = encode(&ds, &le(), options.clone());
        assert_ne!(
            &bytes[8..12],
            &[0xFF, 0xFF, 0xFF, 0xFF],
            "defined SQ length"
        );
        assert_eq!(
            DicomWriter::new(options.clone())
                .dataset_length(&ds, &le())
                .unwrap(),
            bytes.len() as u64
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back, ds);
    }

    #[test]
    fn private_sequence_is_always_explicit_length() {
        let mut ds = Dataset::new();
        let tag = Tag::new(0x0029, 0x1001);
        let seq = ds.insert_sequence(tag.clone());
        let mut item = Dataset::new();
        item.insert_str(Tag::new(0x0029, 0x1010), Vr::Lo, "widget");
        seq.push(item);

        // even with the default (undefined) option, private SQs get a length
        let bytes = encode(&ds, &le(), WriteOptions::default());
        assert_ne!(
            &bytes[8..12],
            &[0xFF, 0xFF, 0xFF, 0xFF],
            "private SQ uses a defined length"
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back, ds);
    }

    #[test]
    fn fragments_write_offset_table_and_delimiter() {
        let mut ds = Dataset::new();
        let frags = ds.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![0xAA, 0xBB])));
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![0xCC])));

        let bytes = encode(&ds, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        match back.item(&Tag::PIXEL_DATA) {
            Some(DicomItem::Fragments(f)) => {
                assert_eq!(f.fragments().len(), 2);
                assert_eq!(
                    f.offset_table(),
                    &[0, 10],
                    "offset table follows item headers + padding"
                );
                assert_eq!(&*f.fragments()[0].data().unwrap(), &[0xAA, 0xBB]);
                // the reader keeps the declared (padded) item length, so a
                // re-write is byte-identical
                assert_eq!(&*f.fragments()[1].data().unwrap(), &[0xCC, 0x00]);
            }
            other => panic!("expected fragments, got {other:?}"),
        }
    }

    #[test]
    fn group_lengths_are_recalculated_or_removed() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");

        // default: no group length element on the wire
        let without = encode(&ds, &le(), WriteOptions::default());
        assert!(parse_dataset_bytes(&without, &le())
            .unwrap()
            .item(&Tag::new(0x0010, 0x0000))
            .is_none());

        // keep_group_lengths only recalculates lengths that are already there:
        // a group without (gggg,0000) gets none (L2, fo-dicom parity)
        let options = WriteOptions {
            keep_group_lengths: true,
            ..Default::default()
        };
        let invented = encode(&ds, &le(), options.clone());
        assert!(parse_dataset_bytes(&invented, &le())
            .unwrap()
            .item(&Tag::new(0x0010, 0x0000))
            .is_none());

        // an existing group length element is recalculated
        ds.insert_value_with_vr(Tag::new(0x0010, 0x0000), Vr::Ul, 0u32);
        let with = encode(&ds, &le(), options.clone());
        let back = parse_dataset_bytes(&with, &le()).unwrap();
        let gl: u32 = back.get(Tag::new(0x0010, 0x0000)).unwrap();
        let total = DicomWriter::new(options.clone())
            .dataset_length(&ds, &le())
            .unwrap();
        assert_eq!(
            gl as u64,
            total - 12,
            "group length covers the rest of the group"
        );
        assert_eq!(total, with.len() as u64);
    }

    #[test]
    fn group_length_helpers_recalculate_and_remove() {
        // item inside (0008,1140) holds a grid of group-0010 elements with a
        // stale group length, one level down
        fn build() -> Dataset {
            let mut inner = Dataset::new();
            inner.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID");
            inner.insert_value_with_vr(Tag::new(0x0010, 0x0000), Vr::Ul, 12_345u32);
            let mut item = Dataset::new();
            item.insert_sequence(Tag::new(0x0008, 0x1120)).push(inner);
            let mut ds = Dataset::new();
            ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
            ds.insert_value_with_vr(Tag::new(0x0010, 0x0000), Vr::Ul, 999u32);
            ds.insert_sequence(Tag::new(0x0008, 0x1140)).push(item);
            ds
        }
        fn inner_of(ds: &Dataset) -> &Dataset {
            &ds.try_get_sequence(Tag::new(0x0008, 0x1140))
                .unwrap()
                .items()[0]
                .try_get_sequence(Tag::new(0x0008, 0x1120))
                .unwrap()
                .items()[0]
        }

        // recalculation touches existing group lengths only (L2), nested included
        let mut ds = build();
        recalculate_group_lengths(&mut ds, &le(), false).unwrap();
        let gl: u32 = ds.get(Tag::new(0x0010, 0x0000)).unwrap();
        assert_ne!(gl, 999, "the stale length is replaced");
        assert!(
            ds.item(&Tag::new(0x0008, 0x0000)).is_none(),
            "no group length is invented for a group that had none"
        );
        let nested_gl: u32 = inner_of(&ds).get(Tag::new(0x0010, 0x0000)).unwrap();
        assert_ne!(nested_gl, 12_345, "sequence items are recalculated too");

        // and the written group length agrees with the recalculation
        let options = WriteOptions {
            keep_group_lengths: true,
            ..Default::default()
        };
        let bytes = encode(&ds, &le(), options);
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get::<u32>(Tag::new(0x0010, 0x0000)).unwrap(), gl);

        // create_if_missing adds group lengths to groups that lacked one
        recalculate_group_lengths(&mut ds, &le(), true).unwrap();
        assert!(ds.item(&Tag::new(0x0008, 0x0000)).is_some());

        // removal: first_level_only keeps nested lengths, deep removal takes all
        let mut shallow = ds.clone();
        remove_group_lengths(&mut shallow, true);
        assert!(shallow.item(&Tag::new(0x0010, 0x0000)).is_none());
        assert!(inner_of(&shallow).contains(&Tag::new(0x0010, 0x0000)));
        remove_group_lengths(&mut ds, false);
        assert!(ds.items().all(|item| item.tag().element() != 0x0000));
        assert!(!inner_of(&ds).contains(&Tag::new(0x0010, 0x0000)));
    }

    #[test]
    fn a_nested_item_inherits_the_charset_for_its_group_length() {
        // PS3.5 §6.1.2.5.3: the item inherits ISO_IR 100 from the root dataset,
        // so "Müller" is 6 Latin-1 bytes. Priced as UTF-8 (7, padded to 8) the
        // group length would be 16 instead of 14.
        let mut inner = Dataset::new();
        inner.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Müller");
        inner.insert_value_with_vr(Tag::new(0x0010, 0x0000), Vr::Ul, 0u32);
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 100");
        ds.insert_sequence(Tag::new(0x0008, 0x1140)).push(inner);
        recalculate_group_lengths(&mut ds, &le(), true).unwrap();
        let inner = &ds
            .try_get_sequence(Tag::new(0x0008, 0x1140))
            .unwrap()
            .items()[0];
        let declared: u32 = inner.get(Tag::new(0x0010, 0x0000)).unwrap();
        assert_eq!(
            declared, 14,
            "(0010,0010) is 4 tag + 2 VR + 2 length + 6 Latin-1 bytes"
        );
    }

    #[test]
    fn group_length_uses_target_byte_order() {
        // a big-endian dataset must write its UL group length big-endian too
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        // the writer recalculates a present group length, never invents one (L2)
        ds.insert_value_with_vr(Tag::new(0x0010, 0x0000), Vr::Ul, 0u32);
        let options = WriteOptions {
            keep_group_lengths: true,
            ..Default::default()
        };
        let bytes = encode(&ds, &be(), options);
        // tag(4) + "UL"(2) + len(2) then the value
        assert_eq!(&bytes[4..6], b"UL");
        let declared = u16::from_be_bytes([bytes[6], bytes[7]]) as usize;
        assert_eq!(declared, 4);
        let value = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        assert_eq!(
            value as usize,
            bytes.len() - 12,
            "value counts the remaining group bytes"
        );
        assert_eq!(
            DicomWriter::new(WriteOptions {
                keep_group_lengths: true,
                ..Default::default()
            })
            .dataset_length(&ds, &be())
            .unwrap(),
            bytes.len() as u64
        );
    }

    #[test]
    fn long_value_demoted_to_un() {
        // CP-1066: a value above 0xFFFE under a 16-bit-length VR becomes UN
        let mut ds = Dataset::new();
        let big = vec![b'A'; 0x10000];
        ds.insert_str(
            Tag::ACCESSION_NUMBER,
            Vr::Sh,
            String::from_utf8(big).unwrap(),
        );
        let bytes = encode(&ds, &le(), WriteOptions::default());
        assert_eq!(&bytes[4..6], b"UN", "demoted to UN");
        assert_eq!(&bytes[6..8], &[0, 0], "UN uses the reserved form");
        assert_eq!(
            u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            0x10000
        );
        assert_eq!(
            DicomWriter::default().dataset_length(&ds, &le()).unwrap(),
            bytes.len() as u64
        );
    }

    #[test]
    fn odd_length_string_is_padded() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        assert_eq!(
            u16::from_le_bytes([bytes[6], bytes[7]]),
            4,
            "padded to even length"
        );
        assert_eq!(bytes[bytes.len() - 1], b' ', "space padding for string VRs");
    }

    #[test]
    fn byte_backed_string_vr_writes_its_bytes() {
        // IO-01: a string VR held as `ElementValue::Bytes` must be written from
        // its buffer, not from `string_value()` (which is empty). The declared
        // length and the written bytes both come from `encode_value`.
        let mut ds = Dataset::new();
        ds.insert(crate::model::element::DicomElement::new_bytes(
            Tag::PATIENT_ID,
            Vr::Lo,
            Arc::new(MemoryBuffer::from(b"PID-1".to_vec())),
        ))
        .unwrap();
        let bytes = encode(&ds, &le(), WriteOptions::default());
        // "PID-1" is 5 bytes; a byte-backed string value is padded to even length.
        let declared = u16::from_le_bytes([bytes[6], bytes[7]]);
        assert_eq!(
            declared, 6,
            "the declared length is the padded buffer length"
        );
        assert_eq!(
            DicomWriter::default().dataset_length(&ds, &le()).unwrap(),
            bytes.len() as u64,
            "declared length matches the emitted bytes"
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::PATIENT_ID).unwrap(), "PID-1");
    }

    /// A byte-backed value that can only be read through `get_byte_range`;
    /// `data()` panics so a materializing length/write path fails loudly.
    #[derive(Debug)]
    struct StreamOnlyBuffer(Vec<u8>);

    impl ByteBuffer for StreamOnlyBuffer {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn is_memory(&self) -> bool {
            false
        }
        fn data(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
            panic!("a byte-backed value must be measured and written by streaming");
        }
        fn get_byte_range(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            let start = offset as usize;
            buf.copy_from_slice(&self.0[start..start + buf.len()]);
            Ok(())
        }
    }

    #[test]
    fn a_large_byte_backed_text_value_is_measured_and_streamed_without_data() {
        // > one 4 KiB write chunk and an odd length, so the chunked path and the
        // text-VR space padding are both exercised.
        let text: Vec<u8> = (0..50_001u32).map(|i| b'A' + (i % 26) as u8).collect();
        let mut ds = Dataset::new();
        // Write-time validation reads text content; this test is about the length
        // and write paths, so keep the value opaque.
        ds.set_validation(false);
        ds.insert_or_update(DicomElement::new_bytes(
            Tag::PATIENT_ID,
            Vr::Lo,
            Arc::new(StreamOnlyBuffer(text.clone())),
        ));
        let writer = DicomWriter::new(WriteOptions {
            large_object_size: 4096,
            ..Default::default()
        });
        let declared = writer.dataset_length(&ds, &le()).unwrap();
        let mut bytes = Vec::new();
        writer.write_dataset(&ds, &le(), &mut bytes).unwrap();
        assert_eq!(declared, bytes.len() as u64, "length and write agree");
        assert_eq!(
            &bytes[8..bytes.len() - 1],
            &text[..],
            "the buffer bytes are streamed verbatim"
        );
        assert_eq!(
            *bytes.last().unwrap(),
            b' ',
            "a text VR pads an odd length with a space"
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(
            back.get_str(Tag::PATIENT_ID).unwrap(),
            String::from_utf8(text).unwrap()
        );
    }

    #[test]
    fn a_large_byte_backed_text_value_round_trips_across_chunks() {
        let text: String = (0..60_001u32)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomElement::new_bytes(
            Tag::PATIENT_ID,
            Vr::Lo,
            Arc::new(MemoryBuffer::from(text.as_bytes().to_vec())),
        ));
        let options = WriteOptions {
            large_object_size: 4096,
            ..Default::default()
        };
        let bytes = encode(&ds, &le(), options.clone());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::PATIENT_ID).unwrap(), text);
        assert_eq!(
            DicomWriter::new(options.clone())
                .dataset_length(&ds, &le())
                .unwrap(),
            bytes.len() as u64
        );
        assert_eq!(
            encode(&back, &le(), options),
            bytes,
            "a re-write is byte-identical"
        );
    }

    #[test]
    fn charset_is_used_for_encoding() {
        // (0008,0005) selects the charset for character-encoded VRs
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "王^小明");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        // independent expectation: ISO_IR 192 is UTF-8, so the literal UTF-8
        // bytes of each character must appear. A windows-1252 fallback (the old
        // whole-table bug) would write `?` and still round-trip through itself.
        for ch in ["王", "小", "明"] {
            assert!(
                bytes.windows(ch.len()).any(|w| w == ch.as_bytes()),
                "PN should be UTF-8 encoded, missing {ch:?}"
            );
        }
        assert!(
            !bytes.contains(&b'?'),
            "no replacement fallback for encodable characters"
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(
            back.get_str(Tag::PATIENT_NAME).unwrap(),
            "王^小明",
            "UTF-8 round-trip"
        );
    }

    #[test]
    fn a_byte_backed_charset_selects_the_encoding() {
        // A text VR stored through `new_bytes` is still text for charset
        // resolution; `string_value()` alone would read it as empty and write
        // "Müller" under the default repertoire.
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomElement::new_bytes(
            Tag::SPECIFIC_CHARACTER_SET,
            Vr::Cs,
            Arc::new(MemoryBuffer::from(b"ISO_IR 100".to_vec())),
        ));
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Müller");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        assert!(
            bytes.contains(&0xFC),
            "Latin-1 ü must be written as 0xFC: {bytes:02X?}"
        );
        assert!(
            !bytes.windows(2).any(|w| w == "ü".as_bytes()),
            "the value must not stay raw UTF-8"
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::PATIENT_NAME).unwrap(), "Müller");
    }

    /// Records the length of each `get_byte_range` request, proving how the
    /// writer chunked the value.
    #[derive(Debug)]
    struct RecordingBuffer {
        bytes: Vec<u8>,
        reads: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl ByteBuffer for RecordingBuffer {
        fn size(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn is_memory(&self) -> bool {
            true
        }
        fn data(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
            Ok(std::borrow::Cow::Borrowed(&self.bytes))
        }
        fn get_byte_range(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            self.reads.lock().unwrap().push(buf.len());
            let start = offset as usize;
            buf.copy_from_slice(&self.bytes[start..start + buf.len()]);
            Ok(())
        }
    }

    #[test]
    fn large_object_size_controls_chunking_without_changing_bytes() {
        let payload: Vec<u8> = (0..10u8).collect();
        let build = |chunk: u64| {
            let reads = Arc::new(std::sync::Mutex::new(Vec::new()));
            let buffer: Arc<dyn ByteBuffer> = Arc::new(RecordingBuffer {
                bytes: payload.clone(),
                reads: reads.clone(),
            });
            let mut ds = Dataset::new();
            ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
                Tag::new(0x0009, 0x1001),
                Vr::Us,
                buffer,
            )));
            let options = WriteOptions {
                large_object_size: chunk,
                ..Default::default()
            };
            // big-endian target forces the swapping chunk path
            (encode(&ds, &be(), options), reads)
        };
        let (small, small_reads) = build(4);
        let (large, large_reads) = build(1024 * 1024);

        assert_eq!(small, large, "chunk size must not change the written bytes");
        assert_eq!(
            *small_reads.lock().unwrap(),
            vec![4, 4, 2],
            "small chunks bound each read"
        );
        assert_eq!(
            *large_reads.lock().unwrap(),
            vec![10],
            "default chunk reads the value once"
        );
        // the swap actually happened, so this is the swapping path
        assert_eq!(
            &small[8..10],
            &[1, 0],
            "0x0001 stored big-endian from little-endian source"
        );
    }

    #[test]
    fn deep_undefined_length_sequences_round_trip() {
        // Default WriteOptions write undefined lengths for sequences and items;
        // the length pass must be skipped then and the nesting stay exact
        // (review CORE-05).
        let mut chain: Option<Dataset> = None;
        for _ in 0..20 {
            let mut level = Dataset::new();
            if let Some(inner) = chain.take() {
                level
                    .insert_sequence(Tag::PLANE_POSITION_SEQUENCE)
                    .push(inner);
            }
            chain = Some(level);
        }
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        ds.insert_sequence(Tag::PLANE_POSITION_SEQUENCE)
            .push(chain.unwrap());

        fn link_depth(ds: &Dataset) -> usize {
            let Some(seq) = ds.try_get_sequence(Tag::PLANE_POSITION_SEQUENCE) else {
                return 0;
            };
            match seq.items().first() {
                Some(item) => 1 + link_depth(item),
                None => 1,
            }
        }

        let mut bytes = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN, &mut bytes)
            .unwrap();
        let back = crate::io::dataset_builder::parse_dataset_bytes(
            &bytes,
            &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN,
        )
        .unwrap();
        // 19 nested levels inside the chain plus the dataset-level sequence
        assert_eq!(link_depth(&back), 20);

        let mut again = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&back, &syntaxes::EXPLICIT_VR_LITTLE_ENDIAN, &mut again)
            .unwrap();
        assert_eq!(
            bytes, again,
            "undefined-length nesting re-serialises identically"
        );
    }

    #[test]
    fn odd_binary_value_on_big_endian_target_is_padded() {
        let mut ds = Dataset::new();
        ds.insert_value_with_vr(Tag::new(0x0009, 0x1001), Vr::Ob, vec![1u8, 2, 3]);
        let be = syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone();
        let writer = DicomWriter::new(WriteOptions::default());
        let mut out = Vec::new();
        writer.write_dataset(&ds, &be, &mut out).unwrap();
        assert_eq!(
            out.len() as u64,
            writer.dataset_length(&ds, &be).unwrap(),
            "the odd value is padded and the length agrees with the bytes"
        );
        assert_eq!(out[out.len() - 1], 0, "OB pads with NUL");
    }

    #[test]
    fn an_empty_charset_element_declares_the_default_repertoire() {
        // A present but empty (0008,0005) declares ISO-IR 6 for that level; it
        // must not silently inherit the parent's Latin-1 (CP-965).
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 100");
        let mut item = Dataset::new();
        item.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "");
        item.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Müller");
        ds.insert_sequence(Tag::PLANE_POSITION_SEQUENCE).push(item);
        let bytes = encode(&ds, &le(), WriteOptions::default());
        assert!(
            !bytes.contains(&0xFC),
            "the item's default repertoire does not emit Latin-1 ü: {bytes:02X?}"
        );
    }

    #[test]
    fn empty_charset_element_inherits_the_enclosing_encoding() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "");
        ds.insert_sequence(Tag::PLANE_POSITION_SEQUENCE)
            .push(Dataset::new());
        let mut out = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &le(), &mut out)
            .unwrap();
        assert!(!out.is_empty());
    }

    #[test]
    fn dataset_length_counts_fragments_and_existing_group_lengths() {
        let mut ds = Dataset::new();
        ds.insert_value_with_vr(Tag::new(0x0008, 0x0000), Vr::Ul, 0u32);
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "PID");
        let writer = DicomWriter::new(WriteOptions {
            keep_group_lengths: true,
            ..WriteOptions::default()
        });
        assert!(writer.dataset_length(&ds, &le()).unwrap() > 0);

        let mut encapsulated = Dataset::new();
        let frags = encapsulated.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        frags.set_offset_table(vec![0]);
        frags.push_fragment(Arc::new(MemoryBuffer::from(vec![1u8, 2, 3])));
        let len = DicomWriter::new(WriteOptions::default())
            .dataset_length(&encapsulated, &le())
            .unwrap();
        let mut out = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&encapsulated, &le(), &mut out)
            .unwrap();
        assert_eq!(len, out.len() as u64);
    }

    #[test]
    fn failing_target_maps_to_a_typed_writer_error() {
        struct Failing;
        impl std::io::Write for Failing {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("boom"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "x");
        let err = DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &le(), &mut Failing)
            .unwrap_err();
        assert!(matches!(err, Error::Writer(crate::error::WriterError(_))));
    }

    #[test]
    fn encapsulated_fragments_are_not_byte_swapped_on_a_big_endian_target() {
        let mut ds = Dataset::new();
        let fragments = ds.insert_fragments(Tag::PIXEL_DATA, Vr::Ow);
        fragments.set_offset_table(vec![0]);
        fragments.push_fragment(Arc::new(MemoryBuffer::from(vec![0x01u8, 0x02, 0x03, 0x04])));
        let be = syntaxes::EXPLICIT_VR_BIG_ENDIAN.clone();
        let mut out = Vec::new();
        DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &be, &mut out)
            .unwrap();
        assert!(
            out.windows(4).any(|w| w == [0x01, 0x02, 0x03, 0x04]),
            "fragment payload copied verbatim (CORE-21)"
        );
        assert!(
            !out.windows(4).any(|w| w == [0x02, 0x01, 0x04, 0x03]),
            "no unit swap inside the encapsulated payload"
        );
    }

    /// A buffer whose size exceeds 4 GiB without holding the bytes.
    #[derive(Debug)]
    struct HugeBuffer(u64);

    impl ByteBuffer for HugeBuffer {
        fn size(&self) -> u64 {
            self.0
        }
        fn is_memory(&self) -> bool {
            false
        }
        fn data(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
            Err(std::io::Error::other("huge buffer is not materialized"))
        }
    }

    #[test]
    fn lengths_above_four_gib_are_errors_not_truncation() {
        // CORE-27: the 32-bit length field cannot hold > 4 GiB
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(HugeBuffer(u32::MAX as u64 + 2)),
        ));
        let err = DicomWriter::new(WriteOptions::default())
            .write_dataset(&ds, &le(), &mut Vec::new())
            .unwrap_err();
        assert!(
            matches!(&err, Error::Data(DataError::Other { message }) if message.contains("4 GiB")),
            "{err}"
        );

        // a UL group length has the same ceiling (the element must exist: the
        // writer recalculates, but never invents one — L2)
        ds.insert_value_with_vr(Tag::new(0x7FE0, 0x0000), Vr::Ul, 0u32);
        let options = WriteOptions {
            keep_group_lengths: true,
            ..WriteOptions::default()
        };
        let err = DicomWriter::new(options)
            .write_dataset(&ds, &le(), &mut Vec::new())
            .unwrap_err();
        assert!(
            matches!(&err, Error::Data(DataError::Other { message }) if message.contains("4 GiB")),
            "{err}"
        );

        // the length API must reject it too, not report an unencodable size
        assert!(
            DicomWriter::new(WriteOptions::default())
                .dataset_length(&ds, &le())
                .is_err(),
            "dataset_length must reject a > 4 GiB value like the writer does"
        );
    }

    #[test]
    fn tiny_write_chunk_swaps_a_multibyte_value_without_panicking() {
        // IO-05: large_object_size smaller than the VR unit must not panic or
        // write unswapped bytes.
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::new(0x0009, 0x1001),
            Vr::Ul,
            Arc::new(MemoryBuffer::from(vec![1u8, 0, 0, 0, 2, 0, 0, 0])),
        )));
        let options = WriteOptions {
            large_object_size: 1,
            ..WriteOptions::default()
        };
        let out = encode(&ds, &be(), options);
        assert!(
            out.windows(8).any(|w| w == [0u8, 0, 0, 1, 0, 0, 0, 2]),
            "value written big-endian, not dropped or unswapped"
        );
    }

    #[test]
    fn chunked_native_write_of_an_endian_buffer_stays_aligned() {
        // IO-05: the non-swap path must also align chunks to the VR unit, so an
        // `EndianBuffer` (big-endian source read to native order) is not asked to
        // swap a misaligned slice at an odd chunk boundary.
        use crate::model::buffer::{EndianBuffer, SharedBuffer};
        let buffer: SharedBuffer = Arc::new(EndianBuffer::new(
            Arc::new(MemoryBuffer::from(vec![0u8, 0, 0, 1, 0, 0, 0, 2])),
            4,
        ));
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::new(0x0009, 0x1001),
            Vr::Ul,
            buffer,
        )));
        let options = WriteOptions {
            large_object_size: 3,
            ..WriteOptions::default()
        };
        let out = encode(&ds, &le(), options);
        assert!(
            out.windows(8).any(|w| w == [1u8, 0, 0, 0, 2, 0, 0, 0]),
            "native value read through EndianBuffer stays intact when chunked"
        );
    }

    #[test]
    fn private_sequence_round_trips_under_implicit_vr() {
        // needs-verification: a private SQ written in Implicit VR must survive a
        // write→reparse as a sequence (defined length would read back as UN).
        let mut ds = Dataset::new();
        let mut item = Dataset::new();
        item.insert_str(Tag::new(0x0029, 0x1010), Vr::Lo, "widget");
        ds.insert_sequence(Tag::new(0x0029, 0x1001)).push(item);

        let bytes = encode(&ds, &implicit(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &implicit()).expect("parse implicit private SQ");
        let seq = back
            .try_get_sequence(Tag::new(0x0029, 0x1001))
            .expect("private sequence recovered");
        assert_eq!(seq.items().len(), 1);
        assert_eq!(
            seq.items()[0].get_str(Tag::new(0x0029, 0x1010)).unwrap(),
            "widget"
        );
    }

    #[test]
    fn fixed_width_binary_lengths_reject_or_write_as_un() {
        let tag = Tag::new(0x0009, 0x1001);
        for (vr, bytes) in [
            (Vr::Us, vec![1u8, 2, 3]),
            (Vr::Ul, vec![1u8, 2, 3, 4, 5]),
            (Vr::At, vec![8u8, 0, 16]),
            (Vr::Fd, vec![0u8; 4]),
        ] {
            let mut ds = Dataset::new();
            ds.set_validation(false);
            ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
                tag.clone(),
                vr,
                Arc::new(MemoryBuffer::from(bytes.clone())),
            )));
            let writer = DicomWriter::default();
            let mut out = Vec::new();
            assert!(
                writer.write_dataset(&ds, &le(), &mut out).is_err(),
                "{vr:?} {} bytes must be rejected",
                bytes.len()
            );
            assert!(out.is_empty());
            assert!(writer.dataset_length(&ds, &le()).is_err());

            let lenient = DicomWriter::new(WriteOptions {
                wrong_length_binary: WrongLengthBinary::WriteAsUn,
                ..WriteOptions::default()
            });
            let mut out = Vec::new();
            lenient.write_dataset(&ds, &le(), &mut out).unwrap();
            let back = parse_dataset_bytes(&out, &le()).unwrap();
            let element = back.get_element(&tag).unwrap();
            assert_eq!(element.vr(), Vr::Un);
            let raw = element.value().as_buffer().unwrap().data().unwrap();
            let mut expected = bytes.clone();
            if expected.len() % 2 == 1 {
                expected.push(0);
            }
            assert_eq!(raw.as_ref(), expected.as_slice());
        }

        // Whole-unit values are still accepted under the default policy.
        let mut good = Dataset::new();
        good.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            tag,
            Vr::At,
            Arc::new(MemoryBuffer::from(vec![8u8, 0, 16, 0])),
        )));
        assert!(DicomWriter::default()
            .write_dataset(&good, &le(), &mut Vec::new())
            .is_ok());
    }

    #[test]
    fn standard_tag_vr_is_normalized_on_write_and_preserved_on_request() {
        let mut ds = Dataset::new();
        ds.set_validation(false);
        ds.insert_str(Tag::SERIES_DESCRIPTION, Vr::Pn, "Series A");
        ds.insert_str(Tag::new(0x0009, 0x1001), Vr::Pn, "PRIVATE");

        let bytes = encode(&ds, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(
            back.item(&Tag::SERIES_DESCRIPTION).unwrap().vr(),
            Vr::Lo,
            "standard tag is written with its dictionary VR"
        );
        assert_eq!(
            back.item(&Tag::new(0x0009, 0x1001)).unwrap().vr(),
            Vr::Pn,
            "private tags are not normalized"
        );

        let preserve = encode(
            &ds,
            &le(),
            WriteOptions {
                vr_normalization: VrNormalization::Preserve,
                ..WriteOptions::default()
            },
        );
        let back = parse_dataset_bytes(&preserve, &le()).unwrap();
        assert_eq!(back.item(&Tag::SERIES_DESCRIPTION).unwrap().vr(), Vr::Pn);

        // A conversion between string and binary is unsafe: Normalize rejects
        // it rather than reinterpreting the bytes.
        let mut bad = Dataset::new();
        bad.set_validation(false);
        bad.insert_str(Tag::ROWS, Vr::Lo, "not-a-number");
        let error = DicomWriter::default()
            .write_dataset(&bad, &le(), &mut Vec::new())
            .unwrap_err();
        assert!(error.to_string().contains("cannot normalize VR"), "{error}");
    }

    #[test]
    fn contextual_multi_vr_uses_pixel_representation() {
        // (0028,0106) Smallest Image Pixel Value is US or SS. A binary value
        // carrying the same 2-byte unit is re-labelled using Pixel Representation.
        let mut ds = Dataset::new();
        ds.set_validation(false);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 1u16);
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::new(0x0028, 0x0106),
            Vr::Ow,
            Arc::new(MemoryBuffer::from(vec![0xFFu8, 0xFF])),
        )));
        let bytes = encode(&ds, &le(), WriteOptions::default());
        assert!(
            bytes.windows(2).any(|window| window == b"SS"),
            "signed pixel representation selects SS"
        );
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.item(&Tag::new(0x0028, 0x0106)).unwrap().vr(), Vr::Ss);
    }

    #[test]
    fn string_padding_is_normalized_and_embedded_nul_is_rejected() {
        let mut ds = Dataset::new();
        ds.set_validation(false);
        ds.insert_str(Tag::STUDY_INSTANCE_UID, Vr::Ui, "1.2.3 ");
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::STUDY_INSTANCE_UID).unwrap(), "1.2.3");
        assert!(
            bytes.windows(2).any(|window| window == b"UI"),
            "UI element was written"
        );

        let mut bad = Dataset::new();
        bad.set_validation(false);
        bad.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe\0John");
        assert!(DicomWriter::default()
            .write_dataset(&bad, &le(), &mut Vec::new())
            .is_err());
    }

    #[test]
    fn ae_values_are_trimmed_validated_and_bounded() {
        let mut ds = Dataset::new();
        ds.set_validation(false);
        ds.insert_str(Tag::RETRIEVE_AE_TITLE, Vr::Ae, " SCP ");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::RETRIEVE_AE_TITLE).unwrap(), "SCP");

        // AE is VM 1-n: every `\`-separated component is trimmed and kept.
        let mut multi = Dataset::new();
        multi.set_validation(false);
        multi.insert_str(Tag::RETRIEVE_AE_TITLE, Vr::Ae, " SCP1 \\ SCP2 ");
        let bytes = encode(&multi, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::RETRIEVE_AE_TITLE).unwrap(), "SCP1\\SCP2");

        let mut long = Dataset::new();
        long.set_validation(false);
        long.insert_str(Tag::RETRIEVE_AE_TITLE, Vr::Ae, "SEVENTEEN_CHARS_X");
        let error = DicomWriter::default()
            .write_dataset(&long, &le(), &mut Vec::new())
            .unwrap_err();
        assert!(error.to_string().contains("16-byte limit"), "{error}");

        let mut blank = Dataset::new();
        blank.set_validation(false);
        blank.insert_str(Tag::RETRIEVE_AE_TITLE, Vr::Ae, "   ");
        assert!(
            DicomWriter::default()
                .write_dataset(&blank, &le(), &mut Vec::new())
                .is_err(),
            "all-blank AE is not a legal value"
        );
        let mut empty = Dataset::new();
        empty.set_validation(false);
        empty.insert_str(Tag::RETRIEVE_AE_TITLE, Vr::Ae, "");
        let bytes = encode(&empty, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::RETRIEVE_AE_TITLE).unwrap(), "");

        // Byte-backed AE/UI values follow the same normalization.
        let mut byte_backed = Dataset::new();
        byte_backed.set_validation(false);
        byte_backed.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::RETRIEVE_AE_TITLE,
            Vr::Ae,
            Arc::new(MemoryBuffer::from(b" SCP ".to_vec())),
        )));
        byte_backed.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::STUDY_INSTANCE_UID,
            Vr::Ui,
            Arc::new(MemoryBuffer::from(b"1.2.3 ".to_vec())),
        )));
        let bytes = encode(&byte_backed, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.get_str(Tag::RETRIEVE_AE_TITLE).unwrap(), "SCP");
        assert_eq!(back.get_str(Tag::STUDY_INSTANCE_UID).unwrap(), "1.2.3");

        let mut invalid_ui = Dataset::new();
        invalid_ui.set_validation(false);
        invalid_ui.insert_str(Tag::STUDY_INSTANCE_UID, Vr::Ui, "not-a-uid");
        assert!(DicomWriter::default()
            .write_dataset(&invalid_ui, &le(), &mut Vec::new())
            .is_err());
    }

    #[test]
    fn private_creator_string_vr_is_normalized_to_lo() {
        let slot = Tag::new(0x0029, 0x0010);
        let mut ds = Dataset::new();
        ds.set_validation(false);
        ds.insert_str(slot.clone(), Vr::Sh, "ACME");
        let bytes = encode(&ds, &le(), WriteOptions::default());
        let back = parse_dataset_bytes(&bytes, &le()).unwrap();
        assert_eq!(back.item(&slot).unwrap().vr(), Vr::Lo);
    }

    #[test]
    fn odd_native_8_bit_pixel_data_is_padded_not_rejected() {
        for syntax in [implicit(), le()] {
            let mut ds = Dataset::new();
            ds.set_validation(false);
            ds.set_transfer_syntax(syntax.clone());
            ds.insert_value(Tag::ROWS, 1u16);
            ds.insert_value(Tag::COLUMNS, 3u16);
            ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
            ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
            ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
            ds.insert_value(Tag::PIXEL_DATA, vec![1u8, 2, 3]);
            let bytes = encode(&ds, &syntax, WriteOptions::default());
            let back = parse_dataset_bytes(&bytes, &syntax).unwrap();
            let data = back
                .get_element(Tag::PIXEL_DATA)
                .unwrap()
                .value()
                .as_buffer()
                .unwrap()
                .data()
                .unwrap();
            assert_eq!(data.as_ref(), &[1u8, 2, 3, 0], "{syntax:?}");
        }

        // Wider native samples still require whole VR units.
        let mut wide = Dataset::new();
        wide.set_validation(false);
        wide.set_transfer_syntax(implicit());
        wide.insert_value(Tag::BITS_ALLOCATED, 16u16);
        wide.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ow,
            Arc::new(MemoryBuffer::from(vec![1u8, 2, 3])),
        )));
        assert!(DicomWriter::default()
            .write_dataset(&wide, &implicit(), &mut Vec::new())
            .is_err());

        // Non-pixel fixed-width values keep the strict rule.
        let mut other = Dataset::new();
        other.set_validation(false);
        other.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::new(0x0011, 0x1010),
            Vr::Ow,
            Arc::new(MemoryBuffer::from(vec![1u8, 2, 3])),
        )));
        assert!(DicomWriter::default()
            .write_dataset(&other, &le(), &mut Vec::new())
            .is_err());
    }

    #[test]
    fn at_normalization_rejects_incompatible_component_swap() {
        // Explicit VR BE: (0028,0009) stored as UL holds tag (0008,0016).
        let mut raw = Vec::new();
        raw.extend_from_slice(&0x0028u16.to_be_bytes());
        raw.extend_from_slice(&0x0009u16.to_be_bytes());
        raw.extend_from_slice(b"UL");
        raw.extend_from_slice(&4u16.to_be_bytes());
        raw.extend_from_slice(&[0x00, 0x08, 0x00, 0x16]);
        let syntax = be();
        let ds = parse_dataset_bytes(&raw, &syntax).unwrap();
        let mut normalized = Vec::new();
        let result = DicomWriter::new(WriteOptions {
            vr_normalization: VrNormalization::Normalize,
            ..Default::default()
        })
        .write_dataset(&ds, &syntax, &mut normalized);
        assert!(
            result.is_err(),
            "UL and AT do not share byte-swap semantics"
        );

        let mut preserved = Vec::new();
        DicomWriter::new(WriteOptions {
            vr_normalization: VrNormalization::Preserve,
            ..Default::default()
        })
        .write_dataset(&ds, &syntax, &mut preserved)
        .unwrap();
        assert_eq!(&preserved[8..], &[0x00, 0x08, 0x00, 0x16]);
    }

    #[test]
    fn validate_text_encoding_checks_ascii_rules_and_effective_vr() {
        let mut invalid_uid = Dataset::new();
        invalid_uid.set_validation(false);
        invalid_uid.insert_str(Tag::STUDY_INSTANCE_UID, Vr::Ui, "not-a-uid");
        assert!(DicomWriter::validate_text_encoding(&invalid_uid).is_err());
        assert!(DicomWriter::default()
            .write_dataset(&invalid_uid, &le(), &mut Vec::new())
            .is_err());

        let mut embedded_nul = Dataset::new();
        embedded_nul.set_validation(false);
        embedded_nul.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe\0John");
        assert!(DicomWriter::validate_text_encoding(&embedded_nul).is_err());

        // A dictionary LO attribute stored as UI normalizes to LO, so non-ASCII
        // text under ISO_IR 192 is legal and the check must not inspect the
        // stored UI VR.
        let mut normalized = Dataset::new();
        normalized.set_transfer_syntax(le());
        normalized.insert_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, "ISO_IR 192");
        normalized.insert_str(Tag::SERIES_DESCRIPTION, Vr::Ui, "Séries");
        DicomWriter::validate_text_encoding(&normalized).unwrap();
        let bytes = encode(&normalized, &le(), WriteOptions::default());
        assert!(parse_dataset_bytes(&bytes, &le()).is_ok());
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    #[test]
    fn an_item_length_above_4gib_is_a_typed_error() {
        let mut target = ByteTargetWriter::new(Vec::new(), Endian::Little);
        let error = write_item_tag(&mut target, (u32::MAX as u64) + 1, true).unwrap_err();
        assert!(matches!(error, Error::Data(_)));
    }

    #[test]
    fn a_text_value_on_a_binary_vr_is_a_typed_error() {
        use crate::model::transfer_syntax::syntaxes;
        let element = DicomElement::new_str(Tag::new(0x7777, 0x0001), Vr::Implicit, "x");
        let syntax = syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
        let mut target = ByteTargetWriter::new(Vec::new(), Endian::Little);
        let error = DicomWriter::default()
            .write_binary(&element, Vr::Implicit, &syntax, &mut target)
            .unwrap_err();
        assert!(matches!(error, Error::Data(_)));
    }
}
