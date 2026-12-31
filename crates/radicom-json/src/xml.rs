//! DICOM XML export (XML-01).
//!
//! One-way export to fo-dicom's `NativeDicomModel` shape (PS3.19 A.1):
//!
//! ```xml
//! <NativeDicomModel xmlns="http://dicom.nema.org/PS3.19/models/NativeDICOM" xml:space="preserve">
//!   <DicomAttribute tag="00100020" vr="LO" keyword="PatientID">
//!     <Value number="1">12345</Value>
//!   </DicomAttribute>
//!   ...
//! </NativeDicomModel>
//! ```
//!
//! There is no reader: XML is a debugging/interchange export only. PN expands
//! to `Alphabetic`/`Ideographic`/`Phonetic` child elements, binary VRs use
//! `<InlineBinary>` (base64), and sequences nest their items inside the same
//! `<DicomAttribute>` element. A buffer carrying a bulk-data URI is written as
//! `<BulkData uri="..."/>` (PS3.19 A.1.5 Table A.1.5-1), gated by the same
//! PS3.18 F.2.2 VR allow-list as JSON, and its bytes are never materialized.
//! Encapsulated pixel data (a fragment sequence) is not representable: PS3.19
//! has no `Fragment` element and allows at most one `<InlineBinary>` per
//! attribute, so it is a typed error.

use crate::{allows_bulk_data_uri, is_binary};
use base64::Engine as _;
use radicom::model::dataset::Dataset;
use radicom::model::element::DicomElement;
use radicom::model::item::{DicomItem, DicomSequence};
use radicom::model::tag::Tag;
use radicom::model::vr::Vr;
use radicom::{DataError, Error};
use std::borrow::Cow;
use std::fmt::Write as _;
/// Renders a dataset as an XML string (XML-01). A deferred value that cannot be
/// read is an error. HTTP(S) bulk references produce WADO-RS Retrieve
/// Metadata output (PS3.19 A.1.5). Other URI schemes are rejected.
pub fn dataset_to_xml(dataset: &Dataset) -> Result<String, Error> {
    let mut out = String::with_capacity(1024 + dataset.len().saturating_mul(128));
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    // PS3.19 A.1.1: white space in text values is significant; A.1.6: the
    // Native DICOM Model's default namespace.
    out.push_str(
        "<NativeDicomModel xmlns=\"http://dicom.nema.org/PS3.19/models/NativeDICOM\" xml:space=\"preserve\">\n",
    );
    write_dataset(&mut out, dataset, 1)?;
    out.push_str("</NativeDicomModel>\n");
    Ok(out)
}

/// Writes one dataset's items at `depth`.
fn write_dataset(out: &mut String, dataset: &Dataset, depth: usize) -> Result<(), Error> {
    for item in dataset.items() {
        // PS3.19 A.1.2: Group Length elements are not encoded.
        if item.tag().is_group_length() {
            continue;
        }
        match item {
            DicomItem::Element(element) => write_element(out, element, depth)?,
            DicomItem::Sequence(sequence) => write_sequence(out, sequence, depth)?,
            // PS3.19 has no <Fragment> element and allows at most one
            // <InlineBinary> per attribute, so the Native DICOM Model cannot
            // represent encapsulated pixel data (the JSON side rejects it too).
            DicomItem::Fragments(_) => {
                return Err(Error::Data(DataError::Other {
                    message: "encapsulated pixel data (a fragment sequence) cannot be represented in the Native DICOM Model".to_string(),
                }))
            }
        }
    }
    Ok(())
}

fn indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

/// Writes a `<DicomAttribute>` for one element.
fn write_element(out: &mut String, element: &DicomElement, depth: usize) -> Result<(), Error> {
    indent(out, depth);
    write_attribute_open(out, element.tag(), element.vr())?;
    out.push('>');
    out.push('\n');

    let vr = element.vr();
    if write_bulk_data(out, element, depth + 1)? {
        // `<BulkData>` is the attribute's only child, like `<InlineBinary>`
        // (PS3.19 A.1.5 Table A.1.5-1); the buffer is never materialized.
    } else if is_binary(vr) {
        write_inline_binary(out, element, depth + 1)?;
    } else if vr == Vr::Sq {
        // an empty sequence element: no items
    } else {
        write_values(out, element, depth + 1)?;
    }

    indent(out, depth);
    out.push_str("</DicomAttribute>\n");
    Ok(())
}

/// `<DicomAttribute tag=.. vr=.. keyword=.. privateCreator=..>` (no closing
/// bracket).
///
/// PS3.19 A.1.5-2: a private data element's tag hides the block number
/// (`gggg00ee`) and is only valid together with its `privateCreator`, so one
/// without a creator is a typed error. A private creator-slot element keeps its
/// real tag and carries no creator. Only a PS3.6 keyword is written: unknown,
/// masked and private tags get none.
fn write_attribute_open(out: &mut String, tag: &Tag, vr: Vr) -> Result<(), Error> {
    if crate::is_internal_vr(vr) {
        return Err(Error::Data(DataError::Other {
            message: format!(
                "{tag}: internal VR {} has no Native DICOM Model form (PS3.19); resolve its VR through the dictionary first",
                vr.code()
            ),
        }));
    }
    let mut xml_tag = tag.to_json_string();
    let mut creator = None;
    if tag.is_private() && tag.element() > 0x00FF {
        let Some(private_creator) = tag.private_creator() else {
            return Err(Error::Data(DataError::Other {
                message: format!(
                    "private tag {tag} has no private creator: the Native DICOM Model requires a privateCreator attribute (PS3.19 A.1.5-2)"
                ),
            }));
        };
        xml_tag = format!("{:04X}00{:02X}", tag.group(), tag.element() & 0x00FF);
        creator = Some(private_creator.as_str());
    }
    let _ = write!(
        out,
        "<DicomAttribute tag=\"{xml_tag}\" vr=\"{}\"",
        vr.code()
    );
    if let Some((keyword, _)) = crate::keyword_and_name(tag) {
        let _ = write!(out, " keyword=\"{}\"", escape(keyword));
    }
    if let Some(creator) = creator {
        let _ = write!(out, " privateCreator=\"{}\"", escape(creator));
    }
    Ok(())
}

fn write_values(out: &mut String, element: &DicomElement, depth: usize) -> Result<(), Error> {
    let vr = element.vr();
    if vr == Vr::Pn {
        write_person_name(out, element, depth)?;
        return Ok(());
    }
    // byte-backed non-binary VRs (parsed US/AT/etc.) render through their text
    let text = text_form(element, vr)?;
    if text.is_empty() {
        return Ok(());
    }
    for (index, part) in text
        .split(|c| c == '\\' && (!vr.is_string() || vr.is_multi_value()))
        .enumerate()
    {
        indent(out, depth);
        // every component keeps its position, including empty ones: the
        // `number` attribute is the value index (PS3.19 A.1), so dropping an
        // empty component would renumber the following values (FEAT-18)
        let _ = writeln!(
            out,
            "<Value number=\"{}\">{}</Value>",
            index + 1,
            escape(part)
        );
    }
    Ok(())
}
/// Trims the even-length padding of a byte-backed text value without copying
/// contiguous UTF-8 (the common parsed case).
fn byte_backed_text(raw: &radicom::model::buffer::SharedBuffer) -> Result<Cow<'_, str>, Error> {
    if let Some(bytes) = raw.as_slice() {
        return Ok(match std::str::from_utf8(bytes) {
            Ok(text) => Cow::Borrowed(radicom::model::padding::trim_trailing_padding(text)),
            Err(_) => {
                let mut decoded = String::from_utf8_lossy(bytes).into_owned();
                let len = radicom::model::padding::trim_trailing_padding(&decoded).len();
                decoded.truncate(len);
                Cow::Owned(decoded)
            }
        });
    }
    let bytes = raw.data()?;
    let mut decoded = String::from_utf8_lossy(bytes.as_ref()).into_owned();
    let len = radicom::model::padding::trim_trailing_padding(&decoded).len();
    decoded.truncate(len);
    Ok(Cow::Owned(decoded))
}

/// The text of every value component, `\`-joined.
fn text_form<'a>(element: &'a DicomElement, vr: Vr) -> Result<Cow<'a, str>, Error> {
    match element.value().as_buffer() {
        // A byte-backed string VR (parsed from the wire) is text, not a
        // sequence of one-byte units: decode it as a string.
        Some(raw) if vr.is_string() => byte_backed_text(raw),
        // parsed binary VRs: render each unit as text so XML stays readable
        Some(raw) => raw_units_text(raw, vr).map(Cow::Owned),
        None => Ok(Cow::Borrowed(
            radicom::model::padding::trim_trailing_padding(element.string_value()),
        )),
    }
}

/// Text form of a byte-backed numeric VR (US/UL/SS/SL/FL/FD/AT).
fn raw_units_text(raw: &radicom::model::buffer::SharedBuffer, vr: Vr) -> Result<String, Error> {
    let bytes = raw.data()?;
    let bytes: &[u8] = bytes.as_ref();
    let unit = vr.unit_size().max(1);
    if matches!(
        vr,
        Vr::At | Vr::Us | Vr::Ss | Vr::Ul | Vr::Sl | Vr::Fl | Vr::Fd | Vr::Sv | Vr::Uv
    ) && !bytes.len().is_multiple_of(unit)
    {
        return Err(Error::Data(DataError::Other {
            message: format!(
                "{} value length {} is not a multiple of {}",
                vr,
                bytes.len(),
                unit
            ),
        }));
    }
    let mut text = String::new();
    for (index, chunk) in bytes.chunks(unit).enumerate() {
        if chunk.len() < unit {
            break;
        }
        if index > 0 {
            text.push('\\');
        }
        match vr {
            Vr::Us => {
                let _ = write!(text, "{}", u16::from_ne_bytes([chunk[0], chunk[1]]));
            }
            Vr::Ss => {
                let _ = write!(text, "{}", i16::from_ne_bytes([chunk[0], chunk[1]]));
            }
            Vr::Ul => {
                let _ = write!(
                    text,
                    "{}",
                    u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
                );
            }
            Vr::Sl => {
                let _ = write!(
                    text,
                    "{}",
                    i32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
                );
            }
            Vr::Sv if unit == 8 => {
                let _ = write!(
                    text,
                    "{}",
                    i64::from_ne_bytes([
                        chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6],
                        chunk[7]
                    ])
                );
            }
            Vr::Uv if unit == 8 => {
                let _ = write!(
                    text,
                    "{}",
                    u64::from_ne_bytes([
                        chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6],
                        chunk[7]
                    ])
                );
            }
            Vr::Fl => {
                let _ = write!(
                    text,
                    "{}",
                    f32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
                );
            }
            Vr::Fd => {
                let _ = write!(
                    text,
                    "{}",
                    f64::from_ne_bytes([
                        chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6],
                        chunk[7]
                    ])
                );
            }
            Vr::At if unit == 4 => {
                let _ = write!(
                    text,
                    "{:04X}{:04X}",
                    u16::from_ne_bytes([chunk[0], chunk[1]]),
                    u16::from_ne_bytes([chunk[2], chunk[3]])
                );
            }
            _ => text.push_str(&String::from_utf8_lossy(chunk)),
        }
    }
    Ok(text)
}

/// Writes PN as the Native DICOM Model shape (PS3.19 / PS3.18 F.3.1):
/// one `<PersonName number="n">` per value (VM `\`-separated), each carrying
/// `<Alphabetic>`/`<Ideographic>`/`<Phonetic>` groups of named component
/// elements `<FamilyName>`/`<GivenName>`/`<MiddleName>`/`<NamePrefix>`/`<NameSuffix>`.
fn write_person_name(out: &mut String, element: &DicomElement, depth: usize) -> Result<(), Error> {
    let text = match element.value().as_buffer() {
        // drop the even-length padding a byte-backed VR may carry (FJ-D-08)
        Some(raw) => byte_backed_text(raw)?,
        None => Cow::Borrowed(radicom::model::padding::trim_trailing_padding(
            element.string_value(),
        )),
    };
    // an empty PN has no value at all: do not emit an empty <PersonName> (FJ-D-07)
    if text.is_empty() {
        return Ok(());
    }
    const GROUPS: [&str; 3] = ["Alphabetic", "Ideographic", "Phonetic"];
    const COMPONENTS: [&str; 5] = [
        "FamilyName",
        "GivenName",
        "MiddleName",
        "NamePrefix",
        "NameSuffix",
    ];
    let mut number = 1;
    for value in text.split('\\') {
        // PS3.5 6.2.1 allows at most three '='-separated groups; a fourth has
        // no Native DICOM Model element and would otherwise be dropped
        // silently (the JSON writer rejects it the same way).
        let group_count = value.split('=').count();
        if group_count > 3 {
            return Err(Error::Data(DataError::Other {
                message: format!(
                    "{}: a PN value has at most three '='-separated groups (PS3.5 6.2.1); found {group_count}",
                    element.tag()
                ),
            }));
        }
        indent(out, depth);
        let _ = writeln!(out, "<PersonName number=\"{number}\">");
        let mut group_iter = value.split('=');
        for group in GROUPS {
            let Some(group_text) = group_iter.next() else {
                break;
            };
            let mut parts = [""; 5];
            for (index, part) in group_text.split('^').enumerate() {
                if index >= COMPONENTS.len() {
                    return Err(Error::Data(DataError::Other {
                        message: format!(
                            "{}: a PN group has at most five components (PS3.5 §6.2)",
                            element.tag()
                        ),
                    }));
                }
                parts[index] = part;
            }
            if !parts.iter().any(|p| !p.is_empty()) {
                continue; // an absent group is omitted
            }
            indent(out, depth + 1);
            let _ = writeln!(out, "<{group}>");
            for (index, component) in COMPONENTS.iter().enumerate() {
                let part = parts[index];
                if !part.is_empty() {
                    indent(out, depth + 2);
                    let _ = writeln!(out, "<{component}>{}</{component}>", escape(part));
                }
            }
            indent(out, depth + 1);
            let _ = writeln!(out, "</{group}>");
        }
        indent(out, depth);
        out.push_str("</PersonName>\n");
        number += 1;
    }
    Ok(())
}

// http::Uri accepts opaque port strings, drops fragments and leaves
// percent escapes unchecked. Validate those on the original signed URI.
fn is_bulk_data_uri(uri: &str) -> bool {
    let Ok(parsed) = uri.parse::<http::Uri>() else {
        return false;
    };
    let Some(authority) = parsed.authority() else {
        return false;
    };
    if !matches!(parsed.scheme_str(), Some("http" | "https"))
        || authority.host().is_empty()
        || uri.contains('#')
    {
        return false;
    }
    // A colon inside an IPv6 literal or user information is not a port.
    let endpoint = authority.as_str().rsplit('@').next().unwrap_or_default();
    if endpoint.len() > authority.host().len() && authority.port_u16().is_none() {
        return false;
    }
    uri.split('%').skip(1).all(|rest| {
        rest.as_bytes()
            .get(..2)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    })
}

/// Writes `<BulkData uri="..."/>` when the element's buffer carries a bulk-data
/// URI (PS3.19 A.1.5 Table A.1.5-1). Returns `false` when the element has no
/// URI-bearing buffer, letting the normal value path handle it.
///
/// The URI is written whether or not the buffer also holds resolved bytes: a
/// bulk-uri buffer is never materialized or inlined. Only VRs PS3.18 F.2.2
/// allows to carry a `BulkDataURI` may appear as `<BulkData>`; any other VR is
/// a typed error, matching the JSON writer instead of silently dropping the
/// reference.
fn write_bulk_data(out: &mut String, element: &DicomElement, depth: usize) -> Result<bool, Error> {
    let Some(buffer) = element.value().as_buffer() else {
        return Ok(false);
    };
    let Some(uri) = buffer.bulk_uri() else {
        return Ok(false);
    };
    let vr = element.vr();
    if !allows_bulk_data_uri(vr) {
        return Err(Error::Data(DataError::Other {
            message: format!(
                "{}: BulkData URI is not permitted for VR {} (PS3.18 F.2.2)",
                element.tag(),
                vr.code()
            ),
        }));
    }
    // PS3.19 A.1.5: the uri form of BulkData requires an HTTP(S) URI.
    // Preserve the original escaping and never put a signed URL in an error.
    if !is_bulk_data_uri(uri) {
        return Err(Error::Data(DataError::Other {
            message: format!(
                "{}: BulkData requires an absolute HTTP(S) URI",
                element.tag()
            ),
        }));
    }
    indent(out, depth);
    let _ = writeln!(out, "<BulkData uri=\"{}\"/>", escape(uri));
    Ok(true)
}

fn write_inline_binary(
    out: &mut String,
    element: &DicomElement,
    depth: usize,
) -> Result<(), Error> {
    let Some(buffer) = element.value().as_buffer() else {
        return Ok(());
    };
    if buffer.size() == 0 {
        return Ok(());
    }
    indent(out, depth);
    out.push_str("<InlineBinary>");
    // Encode straight into the document: no intermediate base64 String. A
    // lazy buffer is read in 12 KiB (3-byte aligned) ranges instead of being
    // materialized whole; contiguous in-memory values stay zero-copy.
    if let Some(bytes) = buffer.as_slice() {
        base64::engine::general_purpose::STANDARD.encode_string(bytes, out);
    } else if buffer.is_memory() {
        base64::engine::general_purpose::STANDARD.encode_string(buffer.data()?.as_ref(), out);
    } else {
        const CHUNK: usize = 12 * 1024;
        let size = buffer.size();
        let mut scratch = vec![0u8; CHUNK];
        let mut offset = 0u64;
        while offset < size {
            let take = (size - offset).min(CHUNK as u64) as usize;
            buffer.get_byte_range(offset, &mut scratch[..take])?;
            base64::engine::general_purpose::STANDARD.encode_string(&scratch[..take], out);
            offset += take as u64;
        }
    }
    out.push_str("</InlineBinary>\n");
    Ok(())
}

/// Writes a sequence attribute with its items nested as `<Item>`.
fn write_sequence(out: &mut String, sequence: &DicomSequence, depth: usize) -> Result<(), Error> {
    indent(out, depth);
    write_attribute_open(out, sequence.tag(), Vr::Sq)?;
    out.push_str(">\n");
    for (index, item) in sequence.items().iter().enumerate() {
        indent(out, depth + 1);
        let _ = writeln!(out, "<Item number=\"{}\">", index + 1);
        write_dataset(out, item, depth + 2)?;
        indent(out, depth + 1);
        out.push_str("</Item>\n");
    }
    indent(out, depth);
    out.push_str("</DicomAttribute>\n");
    Ok(())
}

/// Escapes the five XML metacharacters and drops characters XML 1.0 does not
/// allow (C0 controls other than tab/LF/CR, and the non-characters FFFE/FFFF),
/// so a leniently parsed value cannot make the document ill-formed (FEAT-18).
///
/// XML 1.0 §2.11 turns a literal CR and CRLF into LF even under
/// `xml:space="preserve"`, so CR (allowed in ST/LT/UT) is written as a
/// character reference; LF and TAB stay literal.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // XML 1.0 Char production: #x9 | #xA | #xD | [#x20-#xD7FF] |...
            '\u{9}' | '\u{A}' => out.push(ch),
            '\u{D}' => out.push_str("&#xD;"),
            ch if (ch as u32) < 0x20 || ch == '\u{FFFE}' || ch == '\u{FFFF}' => {
                out.push('\u{FFFD}')
            }
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use radicom::model::dataset::Dataset;
    use radicom::model::item::DicomItem;
    use radicom::model::tag::Tag;
    use radicom::model::vr::Vr;
    use std::sync::Arc;

    fn dataset() -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "12345");
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        ds
    }

    #[test]
    fn binary_numeric_values_keep_separate_xml_value_numbers() {
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::new(0x7776, 0x1010),
            Vr::Us,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(vec![1, 0, 2, 0])),
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("<Value number=\"1\">1</Value>"), "{xml}");
        assert!(xml.contains("<Value number=\"2\">2</Value>"), "{xml}");
    }

    #[derive(Debug)]
    struct RangeOnlyCountingBuffer {
        bytes: Vec<u8>,
        reads: std::sync::atomic::AtomicUsize,
        bytes_read: std::sync::atomic::AtomicUsize,
    }

    impl radicom::model::buffer::ByteBuffer for RangeOnlyCountingBuffer {
        fn size(&self) -> u64 {
            self.bytes.len() as u64
        }

        fn is_memory(&self) -> bool {
            false
        }

        fn data(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
            panic!("an inline binary must stream range reads, not materialize");
        }

        fn get_byte_range(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.bytes_read
                .fetch_add(buf.len(), std::sync::atomic::Ordering::SeqCst);
            let start = offset as usize;
            buf.copy_from_slice(&self.bytes[start..start + buf.len()]);
            Ok(())
        }
    }

    #[test]
    fn inline_binary_streams_a_lazy_buffer_in_three_byte_aligned_ranges() {
        use radicom::model::buffer::ByteBuffer as _;

        let bytes: Vec<u8> = (0..(12 * 1024 * 2 + 5u32))
            .map(|i| (i * 37 % 251) as u8)
            .collect();
        let expected = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let buffer = Arc::new(RangeOnlyCountingBuffer {
            bytes: bytes.clone(),
            reads: std::sync::atomic::AtomicUsize::new(0),
            bytes_read: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut ds = Dataset::new();
        ds.set_validation(false);
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            buffer.clone(),
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(
            xml.contains(&format!("<InlineBinary>{expected}</InlineBinary>")),
            "streamed base64 must equal the one-shot encoding"
        );
        let reads = buffer.reads.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(reads, 3, "two full ranges plus the tail");
        assert_eq!(
            buffer.bytes_read.load(std::sync::atomic::Ordering::SeqCst),
            bytes.len()
        );
        assert_eq!(buffer.size(), bytes.len() as u64);
    }

    #[test]
    fn review_single_text_xml_keeps_literal_backslashes() {
        let tag = Tag::new(0x7776, 0x1010);
        for vr in [Vr::Lt, Vr::St, Vr::Ut] {
            for element in [
                DicomElement::new_str(tag.clone(), vr, "A\\B\nC"),
                DicomElement::new_bytes(
                    tag.clone(),
                    vr,
                    Arc::new(radicom::model::buffer::MemoryBuffer::from(
                        b"A\\B\nC".to_vec(),
                    )),
                ),
            ] {
                let mut ds = Dataset::new();
                ds.insert_or_update(DicomItem::Element(element));
                let xml = dataset_to_xml(&ds).unwrap();
                assert!(xml.contains("<Value number=\"1\">A\\B\nC</Value>"), "{xml}");
                assert!(!xml.contains("<Value number=\"2\">"), "{xml}");
            }
        }
    }

    #[test]
    fn the_document_has_the_native_model_root() {
        let xml = dataset_to_xml(&dataset()).unwrap();
        assert!(xml.starts_with("<?xml"));
        assert!(
            xml.contains(
                "<NativeDicomModel xmlns=\"http://dicom.nema.org/PS3.19/models/NativeDICOM\" xml:space=\"preserve\">"
            ),
            "PS3.19 A.1.6 default namespace and A.1.1 xml:space: {xml}"
        );
        assert!(xml.trim_end().ends_with("</NativeDicomModel>"));
    }

    #[test]
    fn group_length_elements_are_not_encoded() {
        // PS3.19 A.1.2: Group Length (gggg,0000) never appears in Native XML.
        let mut ds = dataset();
        ds.insert_value(Tag::new(0x0010, 0x0000), 4u32);
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(!xml.contains("tag=\"00100000\""), "{xml}");
    }

    #[test]
    fn an_element_carries_tag_vr_keyword_and_value() {
        let xml = dataset_to_xml(&dataset()).unwrap();
        assert!(
            xml.contains("<DicomAttribute tag=\"00100020\" vr=\"LO\" keyword=\"PatientID\">"),
            "{xml}"
        );
        assert!(xml.contains("<Value number=\"1\">12345</Value>"));
        assert!(xml.contains("</DicomAttribute>"));
    }

    #[test]
    fn a_person_name_expands_to_named_component_groups() {
        let xml = dataset_to_xml(&dataset()).unwrap();
        assert!(xml.contains("<PersonName number=\"1\">"), "{xml}");
        assert!(xml.contains("<Alphabetic>"), "{xml}");
        assert!(xml.contains("<FamilyName>Doe</FamilyName>"), "{xml}");
        assert!(xml.contains("<GivenName>John</GivenName>"), "{xml}");
    }

    #[test]
    fn a_multi_valued_person_name_becomes_numbered_person_name_elements() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John\\Roe^Jane");
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(
            xml.contains("<PersonName number=\"1\">") && xml.contains("<PersonName number=\"2\">"),
            "{xml}"
        );
        assert!(xml.contains("<FamilyName>Doe</FamilyName>"), "{xml}");
        assert!(
            xml.contains("<FamilyName>Roe</FamilyName>"),
            "the second value is not merged: {xml}"
        );
    }

    #[test]
    fn a_multi_value_element_numbers_each_component() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::IMAGE_TYPE, Vr::Cs, "ORIGINAL\\PRIMARY\\AXIAL");
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(
            xml.contains("<Value number=\"1\">ORIGINAL</Value>"),
            "{xml}"
        );
        assert!(xml.contains("<Value number=\"2\">PRIMARY</Value>"), "{xml}");
        assert!(xml.contains("<Value number=\"3\">AXIAL</Value>"), "{xml}");
    }

    #[test]
    fn a_binary_value_is_inline_base64() {
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(vec![
                1u8, 2, 3, 4,
            ])),
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(
            xml.contains("<InlineBinary>AQIDBA==</InlineBinary>"),
            "{xml}"
        );
    }

    #[test]
    fn a_sequence_nests_its_items() {
        let mut ds = Dataset::new();
        let sequence = ds.insert_sequence(Tag::REFERENCED_IMAGE_SEQUENCE);
        let mut item = Dataset::new();
        item.insert_str(
            Tag::REFERENCED_SOP_CLASS_UID,
            Vr::Ui,
            "1.2.840.10008.5.1.4.1.1.2",
        );
        sequence.push(item);

        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("vr=\"SQ\""), "{xml}");
        assert!(xml.contains("<Item number=\"1\">"), "{xml}");
        assert!(xml.contains("<Value number=\"1\">1.2.840.10008.5.1.4.1.1.2</Value>"));
        assert!(xml.contains("</Item>"));
    }

    #[test]
    fn xml_metacharacters_are_escaped() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::INSTITUTION_ADDRESS, Vr::St, "a & b < c > d");
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("a &amp; b &lt; c &gt; d"), "{xml}");
        assert!(!xml.contains("a & b"), "the raw ampersand must not appear");
    }

    #[test]
    fn a_parsed_binary_integer_renders_as_text() {
        // a US element parsed from the wire is byte-backed
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(
                512u16.to_ne_bytes().to_vec(),
            )),
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("<Value number=\"1\">512</Value>"), "{xml}");
    }

    #[test]
    fn an_empty_value_writes_no_value_elements() {
        let mut ds = Dataset::new();
        ds.insert_empty(Tag::PATIENT_BIRTH_DATE, Vr::Da);
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(
            !xml.contains("<Value"),
            "an empty element carries no Value: {xml}"
        );
        assert!(xml.contains("</DicomAttribute>"));
    }

    /// The export must be well-formed XML, not just well-formed-looking text:
    /// parse it back and walk the element tree (docs: XML snapshot tests).
    #[test]
    fn the_export_parses_as_well_formed_xml() {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        // a dataset exercising every carrier: string, multi-value, PN, SQ, binary
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_ID, Vr::Lo, "P&<1>");
        ds.insert_str(Tag::IMAGE_TYPE, Vr::Cs, "ORIGINAL\\PRIMARY");
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(vec![
                1u8, 2, 3, 4,
            ])),
        )));
        let sequence = ds.insert_sequence(Tag::REFERENCED_IMAGE_SEQUENCE);
        let mut item = Dataset::new();
        item.insert_str(Tag::REFERENCED_SOP_CLASS_UID, Vr::Ui, "1.2.3");
        sequence.push(item);

        let xml = dataset_to_xml(&ds).unwrap();
        let mut reader = Reader::from_str(&xml);
        reader.config_mut().trim_text(false);

        let mut depth = 0i32;
        let mut saw_root = false;
        let mut saw_item = false;
        let mut saw_pn_group = false;
        loop {
            match reader.read_event().expect("well-formed XML") {
                Event::Start(start) => {
                    let name = start.name().as_ref().to_owned();
                    if name == "NativeDicomModel" {
                        saw_root = true;
                    }
                    if name == "Item" {
                        saw_item = true;
                    }
                    if name == "PersonName" {
                        saw_pn_group = true;
                    }
                    depth += 1;
                }
                Event::End(_) => depth -= 1,
                Event::Text(_) => {}
                Event::Eof => break,
                _ => {}
            }
            assert!(depth >= 0, "closing tag without an opener");
        }

        assert_eq!(depth, 0, "every tag must close");
        assert!(saw_root, "the NativeDicomModel root must parse");
        assert!(saw_item, "the sequence item must parse");
        assert!(saw_pn_group, "PN groups must parse as elements");
        assert!(
            xml.contains("<InlineBinary>AQIDBA==</InlineBinary>"),
            "binary must appear: {xml}"
        );
        // the escaped ampersand must decode back to the original text
        assert!(
            xml.contains("P&amp;&lt;1&gt;"),
            "value metacharacters are escaped: {xml}"
        );
    }

    #[test]
    fn fragment_sequences_are_rejected_instead_of_exported_as_a_nonstandard_element() {
        // FEAT-17 (review): PS3.19 has no <Fragment> element and permits at most
        // one <InlineBinary> per attribute, so encapsulated pixel data cannot be
        // exported; a typed error replaces the non-standard element.
        let mut ds = Dataset::new();
        let fragments = ds.insert_fragments(Tag::PIXEL_DATA, Vr::Ob);
        fragments.push_fragment(Arc::new(radicom::model::buffer::MemoryBuffer::from(vec![
            1u8, 2,
        ])));
        fragments.push_fragment(Arc::new(radicom::model::buffer::MemoryBuffer::from(vec![
            3u8,
        ])));

        let error = dataset_to_xml(&ds).expect_err("fragment sequences are not representable");
        assert!(
            error.to_string().contains("Native DICOM Model"),
            "the error names the model: {error}"
        );
    }

    #[test]
    fn a_private_data_element_uses_the_block_zeroed_tag_and_no_keyword() {
        // PS3.19 A.1.5-2: the XML tag of a private data element carries the block
        // offset only (gggg00ee) and is valid only with `privateCreator`.
        let creator = Arc::new(radicom::model::private_creator::PrivateCreator::new("ACME"));
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_str(
            Tag::private(0x0029, 0x1001, creator),
            Vr::Lo,
            "widget",
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("tag=\"00290001\""), "{xml}");
        assert!(xml.contains("privateCreator=\"ACME\""), "{xml}");
        assert!(
            !xml.contains("keyword="),
            "a private tag has no PS3.6 keyword: {xml}"
        );
    }

    #[test]
    fn a_private_creator_slot_keeps_its_real_tag_without_a_creator_attribute() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::new(0x0029, 0x0010), Vr::Lo, "ACME");
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("tag=\"00290010\""), "{xml}");
        assert!(!xml.contains("privateCreator="), "{xml}");
        assert!(!xml.contains("keyword="), "{xml}");
    }

    #[test]
    fn a_private_data_element_without_a_creator_is_an_error() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::new(0x0029, 0x1001), Vr::Lo, "widget");
        let error =
            dataset_to_xml(&ds).expect_err("a private element without a creator is not valid XML");
        assert!(error.to_string().contains("private"), "{error}");
    }

    #[test]
    fn an_unknown_tag_has_no_keyword_attribute() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::new(0x7776, 0x0010), Vr::Lo, "x");
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("tag=\"77760010\""), "{xml}");
        assert!(
            !xml.contains("keyword="),
            "an unknown tag has no PS3.6 keyword: {xml}"
        );
    }

    #[test]
    fn empty_value_components_keep_their_number() {
        // FEAT-18: dropping the empty middle component would renumber the rest.
        let mut ds = Dataset::new();
        ds.insert_str(Tag::IMAGE_TYPE, Vr::Cs, "A\\\\C");
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("<Value number=\"1\">A</Value>"), "{xml}");
        assert!(xml.contains("<Value number=\"2\"></Value>"), "{xml}");
        assert!(xml.contains("<Value number=\"3\">C</Value>"), "{xml}");
    }

    #[test]
    fn xml_invalid_control_characters_are_replaced() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::INSTITUTION_ADDRESS, Vr::St, "a\u{1}b");
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(!xml.contains('\u{1}'), "control char must not be emitted");
        assert!(xml.contains("a\u{FFFD}b"), "{xml}");
        // the document must stay well-formed
        use quick_xml::events::Event;
        use quick_xml::Reader;
        let mut reader = Reader::from_str(&xml);
        loop {
            if matches!(reader.read_event().expect("well-formed XML"), Event::Eof) {
                break;
            }
        }
    }

    #[test]
    fn an_empty_binary_value_carries_no_inline_binary() {
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(Vec::new())),
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(!xml.contains("<InlineBinary>"), "{xml}");
        assert!(xml.contains("vr=\"OB\""), "{xml}");
    }

    #[test]
    fn a_person_name_skips_empty_groups_and_keeps_phonetic() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John==Do^J");
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("<Alphabetic>"), "{xml}");
        assert!(!xml.contains("<Ideographic>"), "empty group omitted: {xml}");
        assert!(xml.contains("<Phonetic>"), "{xml}");
    }

    #[test]
    fn parsed_numeric_vrs_render_their_unit_text() {
        // covers SS/SL/SV/UV/FL/FD/AT branches of raw_units_text
        let cases: Vec<(Tag, Vr, Vec<u8>, &str)> = vec![
            (
                Tag::new(0x0011, 0x0001),
                Vr::Ss,
                (-2i16).to_ne_bytes().to_vec(),
                "-2",
            ),
            (
                Tag::new(0x0011, 0x0002),
                Vr::Sl,
                (-70000i32).to_ne_bytes().to_vec(),
                "-70000",
            ),
            (
                Tag::new(0x0011, 0x0003),
                Vr::Sv,
                (-5i64).to_ne_bytes().to_vec(),
                "-5",
            ),
            (
                Tag::new(0x0011, 0x0004),
                Vr::Uv,
                (9u64).to_ne_bytes().to_vec(),
                "9",
            ),
            (
                Tag::new(0x0011, 0x0005),
                Vr::Fl,
                (1.5f32).to_ne_bytes().to_vec(),
                "1.5",
            ),
            (
                Tag::new(0x0011, 0x0006),
                Vr::Fd,
                (2.25f64).to_ne_bytes().to_vec(),
                "2.25",
            ),
            (
                Tag::QUERY_RETRIEVE_LEVEL,
                Vr::At,
                {
                    let mut b = Vec::new();
                    b.extend_from_slice(&0x0010u16.to_ne_bytes());
                    b.extend_from_slice(&0x0010u16.to_ne_bytes());
                    b
                },
                "00100010",
            ),
        ];
        for (tag, vr, bytes, expected) in cases {
            let mut ds = Dataset::new();
            ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
                tag,
                vr,
                Arc::new(radicom::model::buffer::MemoryBuffer::from(bytes)),
            )));
            let xml = dataset_to_xml(&ds).unwrap();
            assert!(
                xml.contains(expected),
                "{vr:?} must render {expected:?}: {xml}"
            );
        }
    }

    #[test]
    fn a_private_tag_carries_its_creator_attribute() {
        let creator = Arc::new(radicom::model::private_creator::PrivateCreator::new(
            "ACME 1.2",
        ));
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_str(
            Tag::private(0x0029, 0x1001, creator),
            Vr::Lo,
            "widget",
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(
            xml.contains("privateCreator=\"ACME 1.2\""),
            "creator name is exported: {xml}"
        );
    }

    #[test]
    fn an_sq_element_without_items_writes_no_children() {
        // an SQ stored as a length-0 element (not a DicomSequence)
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_empty(
            Tag::REFERENCED_IMAGE_SEQUENCE,
            Vr::Sq,
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("vr=\"SQ\""), "{xml}");
        assert!(!xml.contains("<Item"), "{xml}");
        assert!(!xml.contains("<Value"), "{xml}");
    }

    #[test]
    fn a_short_byte_backed_value_is_rejected() {
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(vec![
                0x01, 0x00, 0x02,
            ])),
        )));
        assert!(dataset_to_xml(&ds).is_err());
    }

    #[test]
    fn a_byte_backed_string_vr_falls_back_to_lossy_text() {
        // a byte-backed LO has unit size 1; raw_units_text uses the string branch
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PATIENT_ID,
            Vr::Lo,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(
                b"PID-9".to_vec(),
            )),
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("<Value number=\"1\">PID-9</Value>"), "{xml}");
    }

    #[test]
    fn a_byte_backed_person_name_is_decoded_for_export() {
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PATIENT_NAME,
            Vr::Pn,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(
                b"Doe^Jane".to_vec(),
            )),
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("<FamilyName>Doe</FamilyName>"), "{xml}");
        assert!(xml.contains("<GivenName>Jane</GivenName>"), "{xml}");
    }

    #[test]
    fn an_empty_person_name_writes_no_value_element() {
        // FJ-D-07: an empty PN must not produce a nameless <PersonName>.
        let mut ds = Dataset::new();
        ds.insert_empty(Tag::PATIENT_NAME, Vr::Pn);
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(!xml.contains("<PersonName"), "{xml}");
    }

    #[test]
    fn a_byte_backed_person_name_drops_even_length_padding() {
        // FJ-D-08: the encoded PN is padded to even length with a space; that
        // padding must not leak into the value text.
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PATIENT_NAME,
            Vr::Pn,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(
                b"Doe^Jan ".to_vec(),
            )),
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("<GivenName>Jan</GivenName>"), "{xml}");
        assert!(!xml.contains("<GivenName>Jan </GivenName>"), "{xml}");
    }

    /// A buffer carrying a URI that must be written without ever reading its
    /// bytes: `data()` panics so any materializing path fails loudly.
    #[derive(Debug)]
    struct NeverMaterializeBulkBuffer;

    impl radicom::model::buffer::ByteBuffer for NeverMaterializeBulkBuffer {
        fn size(&self) -> u64 {
            4
        }
        fn is_memory(&self) -> bool {
            false
        }
        fn data(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
            panic!("a bulk-uri buffer must not be materialized");
        }
        fn bulk_uri(&self) -> Option<&str> {
            Some("http://example/bulk")
        }
    }

    fn bulk_uri_dataset(vr: Vr, buffer: Arc<dyn radicom::model::buffer::ByteBuffer>) -> Dataset {
        let mut ds = Dataset::new();
        // insert-time validation may read the bytes; the writer must not.
        ds.set_validation(false);
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::new(0x7776, 0x0010),
            vr,
            buffer,
        )));
        ds
    }

    #[test]
    fn a_bulk_data_uri_is_a_bulk_data_element_with_an_escaped_uri() {
        // PS3.19 A.1.5 Table A.1.5-1: BulkData is a child of DicomAttribute
        // carrying a URI, not a <Value> or <InlineBinary>.
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(radicom::model::buffer::BulkDataUri::new(
                "http://example/ob?a=1&b='x'%3Cy%3E",
            )),
        )));
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(
            xml.contains("<BulkData uri=\"http://example/ob?a=1&amp;b=&apos;x&apos;%3Cy%3E\"/>"),
            "the URI is XML-escaped: {xml}"
        );
        assert!(!xml.contains("<InlineBinary>"), "{xml}");
        assert!(!xml.contains("<Value"), "{xml}");
        // the escaped attribute must still parse as well-formed XML
        use quick_xml::events::Event;
        use quick_xml::Reader;
        let mut reader = Reader::from_str(&xml);
        loop {
            if matches!(reader.read_event().expect("well-formed XML"), Event::Eof) {
                break;
            }
        }
    }

    #[test]
    fn bulk_uri_buffers_are_never_materialized_for_binary_or_text_vrs() {
        for vr in [Vr::Ob, Vr::Ds] {
            let ds = bulk_uri_dataset(vr, Arc::new(NeverMaterializeBulkBuffer));
            let xml = dataset_to_xml(&ds).unwrap();
            assert!(
                xml.contains("<BulkData uri=\"http://example/bulk\"/>"),
                "{vr:?}: {xml}"
            );
            assert!(!xml.contains("<InlineBinary>"), "{vr:?}: {xml}");
            assert!(!xml.contains("<Value"), "{vr:?}: {xml}");
        }
    }

    #[test]
    fn every_vr_allowed_a_bulk_data_uri_writes_bulk_data() {
        // PS3.18 F.2.2 allow-list, identical to the JSON writer's.
        let allowed = [
            Vr::Ds,
            Vr::Fl,
            Vr::Fd,
            Vr::Is,
            Vr::Lt,
            Vr::Ob,
            Vr::Od,
            Vr::Of,
            Vr::Ol,
            Vr::Ov,
            Vr::Ow,
            Vr::Sl,
            Vr::Ss,
            Vr::St,
            Vr::Sv,
            Vr::Uc,
            Vr::Ul,
            Vr::Un,
            Vr::Us,
            Vr::Ut,
            Vr::Uv,
        ];
        for vr in allowed {
            let ds = bulk_uri_dataset(
                vr,
                Arc::new(radicom::model::buffer::BulkDataUri::new("http://example/x")),
            );
            let xml = dataset_to_xml(&ds).unwrap();
            assert!(
                xml.contains("<BulkData uri=\"http://example/x\"/>"),
                "{vr:?}: {xml}"
            );
            assert!(!xml.contains("<InlineBinary>"), "{vr:?}: {xml}");
            assert!(!xml.contains("<Value"), "{vr:?}: {xml}");
        }
    }

    #[test]
    fn a_bulk_data_uri_on_any_other_vr_is_a_typed_error() {
        // The 13 standard VRs outside PS3.18 F.2.2's BulkDataURI allow-list.
        let disallowed = [
            Vr::Ae,
            Vr::As,
            Vr::At,
            Vr::Cs,
            Vr::Da,
            Vr::Dt,
            Vr::Lo,
            Vr::Pn,
            Vr::Sh,
            Vr::Sq,
            Vr::Tm,
            Vr::Ui,
            Vr::Ur,
        ];
        for vr in disallowed {
            let ds = bulk_uri_dataset(vr, Arc::new(NeverMaterializeBulkBuffer));
            let error = dataset_to_xml(&ds)
                .expect_err("BulkData is not permitted for this VR by PS3.18 F.2.2");
            assert!(
                matches!(error, Error::Data(DataError::Other { .. })),
                "{vr:?}: not a typed DataError: {error:?}"
            );
            let message = error.to_string();
            assert!(
                message.contains("BulkData") && message.contains("F.2.2"),
                "{vr:?}: {message}"
            );
        }
    }

    #[test]
    fn a_resolved_bulk_data_uri_is_still_a_bulk_data_reference() {
        // A carrier that also holds a fallback still stands for its URI: write
        // <BulkData> and never inline the fallback bytes (for text VRs either).
        for (tag, vr, bytes) in [
            (Tag::PIXEL_DATA, Vr::Ob, vec![0x01u8, 0x02, 0x03]),
            (Tag::new(0x0018, 0x0050), Vr::Ds, b"12.5".to_vec()),
        ] {
            let mut ds = Dataset::new();
            ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
                tag,
                vr,
                Arc::new(radicom::model::buffer::BulkDataUri::with_data(
                    "http://example/x",
                    bytes,
                )),
            )));
            let xml = dataset_to_xml(&ds).unwrap();
            assert!(
                xml.contains("<BulkData uri=\"http://example/x\"/>"),
                "{vr:?}: {xml}"
            );
            assert!(!xml.contains("<InlineBinary>"), "{vr:?}: {xml}");
            assert!(!xml.contains("<Value"), "{vr:?}: {xml}");
        }
    }

    #[test]
    fn xml_rejects_invalid_bulk_uris_and_excess_pn_components() {
        for uri in [
            "file:///example.dcm",
            "urn:uuid:abc",
            "https://",
            "http:///bulk",
            "http://a b/x",
            "https://:443/path",
            "https://example.org:invalid/bulk",
            "https://example.org:65536/bulk",
            "https://example.org/bulk?sig=%XY",
            "https://example.org/bulk#fragment",
        ] {
            let ds = bulk_uri_dataset(
                Vr::Ob,
                Arc::new(radicom::model::buffer::BulkDataUri::new(uri)),
            );
            assert!(dataset_to_xml(&ds).is_err(), "{uri}");
        }
        for uri in [
            "https://[::1]/bulk",
            "HTTP://[2001:db8::1]:8042/bulk?sig=%2F%3D",
            "https://example.org:443/pixel%20data",
        ] {
            let ds = bulk_uri_dataset(
                Vr::Ob,
                Arc::new(radicom::model::buffer::BulkDataUri::new(uri)),
            );
            assert!(dataset_to_xml(&ds).unwrap().contains(uri));
        }
        for pn in ["A^B^C^D^E^EXTRA", "A=B^C^D^E^F^", "A\\B=C=D^E^F^G^H^I"] {
            let mut ds = Dataset::new();
            ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, pn);
            assert!(dataset_to_xml(&ds).is_err(), "{pn}");
        }
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "A^B^C^D^E");
        assert!(dataset_to_xml(&ds)
            .unwrap()
            .contains("<NameSuffix>E</NameSuffix>"));
    }

    #[test]
    fn a_person_name_with_more_than_three_groups_is_an_error_not_a_truncation() {
        // PS3.5 6.2.1 allows three '='-separated groups; a fourth used to be
        // dropped silently. The JSON writer rejects it; XML must too.
        for text in ["A^B=C^D=E^F=G^H", "A=B=C=", "Doe^John\\Roe^Jane=A=B=C"] {
            let mut ds = Dataset::new();
            ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, text);
            let error = dataset_to_xml(&ds).expect_err("a fourth PN group is not representable");
            assert!(
                matches!(error, Error::Data(DataError::Other { .. })),
                "{text}: not a typed DataError: {error:?}"
            );
            let message = error.to_string();
            assert!(
                message.contains("0010,0010") && message.contains("three"),
                "{text}: {message}"
            );
        }
        // byte-backed PN goes through the same group check
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PATIENT_NAME,
            Vr::Pn,
            Arc::new(radicom::model::buffer::MemoryBuffer::from(
                b"Doe^John\\Roe^Jane=A=B=C".to_vec(),
            )),
        )));
        let error = dataset_to_xml(&ds).expect_err("byte-backed PN overflow is rejected too");
        assert!(error.to_string().contains("three"), "{error}");
    }

    #[test]
    fn three_person_name_groups_are_still_accepted() {
        let mut ds = Dataset::new();
        ds.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John=Do^J=Phon");
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("<Alphabetic>"), "{xml}");
        assert!(xml.contains("<Ideographic>"), "{xml}");
        assert!(xml.contains("<Phonetic>"), "{xml}");
    }

    #[test]
    fn quotes_apostrophes_and_whitespace_are_escaped_or_preserved() {
        let mut ds = Dataset::new();
        ds.insert_str(
            Tag::INSTITUTION_ADDRESS,
            Vr::St,
            "he said \"hi\" & 'bye'\tend",
        );
        let xml = dataset_to_xml(&ds).unwrap();
        assert!(xml.contains("&quot;hi&quot;"), "{xml}");
        assert!(xml.contains("&apos;bye&apos;"), "{xml}");
        assert!(xml.contains('\t'), "tab is valid XML text: {xml}");
    }

    #[test]
    fn carriage_returns_survive_xml_line_end_normalization() {
        use quick_xml::events::Event;
        use quick_xml::Reader;
        use quick_xml::XmlVersion;

        let text = "A\r\nB\rC\nD\tE";
        for vr in [Vr::St, Vr::Ut] {
            let mut ds = Dataset::new();
            ds.insert_str(Tag::new(0x7776, 0x1010), vr, text);
            let xml = dataset_to_xml(&ds).unwrap();
            assert!(
                !xml.contains('\r'),
                "{vr:?}: literal CR would be normalized to LF: {xml:?}"
            );
            assert!(
                xml.contains("A&#xD;\nB&#xD;C\nD\tE"),
                "{vr:?}: CR is a character reference while LF and TAB stay literal: {xml:?}"
            );

            // Parse the emitted Value with XML 1.0 line-end normalization:
            // quick_xml's xml_content() applies §2.11 to literal text, while
            // numeric character references resolve to the referenced character.
            let value_start = "<Value number=\"1\">";
            let start = xml.find(value_start).expect("value start") + value_start.len();
            let end = xml[start..].find("</Value>").expect("value end") + start;
            let mut reader = Reader::from_str(&xml[start..end]);
            reader.config_mut().trim_text(false);
            let mut parsed = String::new();
            loop {
                match reader.read_event().expect("well-formed XML") {
                    Event::Text(t) => {
                        parsed.push_str(&t.xml_content(XmlVersion::Implicit1_0));
                    }
                    Event::GeneralRef(r) => {
                        if let Some(ch) = r.resolve_char_ref().expect("valid char ref") {
                            parsed.push(ch);
                        } else if let Some(entity) =
                            quick_xml::escape::resolve_predefined_entity(r.as_ref())
                        {
                            parsed.push_str(entity);
                        } else {
                            panic!("unknown entity in XML text: {r:?}");
                        }
                    }
                    Event::Eof => break,
                    _ => {}
                }
            }
            assert_eq!(parsed, text, "{vr:?}: {xml:?}");
        }
    }

    #[test]
    fn an_internal_vr_is_a_typed_error_instead_of_vr_none() {
        let mut ds = Dataset::new();
        ds.insert_or_update(DicomItem::Element(DicomElement::new_str(
            Tag::new(0x7777, 0x0001),
            Vr::Implicit,
            "x",
        )));
        match dataset_to_xml(&ds) {
            Err(Error::Data(DataError::Other { message })) => {
                assert!(message.contains("internal"), "{message}")
            }
            Err(e) => panic!("expected Data error, got {e}"),
            Ok(_) => panic!("internal VR was serialized"),
        }
    }
}
