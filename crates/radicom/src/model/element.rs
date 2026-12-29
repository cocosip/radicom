//! DICOM element value model and typed access (ELEM-01, ELEM-02).

use crate::error::{DataError, Error};
use crate::model::buffer::{MemoryBuffer, SharedBuffer};
use crate::model::dicom_datetime::{parse_da, parse_dt, parse_tm, DtPoint};
use crate::model::person_name::{parse_ds, parse_is, PersonName};
use crate::model::tag::Tag;
use crate::model::transfer_syntax::TransferSyntax;
use crate::model::uid::Uid;
use crate::model::vr::Vr;
use chrono::{NaiveDate, NaiveTime};
use std::sync::Arc;

/// The payload of an element: lazily-encoded strings or materialized bytes.
///
/// String elements keep their text form; byte encoding (with charset and
/// padding) happens at serialization time (ELEM-05 lazy semantics). Binary
/// VRs hold a shared buffer.
#[derive(Debug, Clone)]
pub enum ElementValue {
    /// Lazily-encoded text value.
    Str(String),
    /// Materialized byte buffer.
    Bytes(SharedBuffer),
}

impl ElementValue {
    /// The text form, or `None` when the value is byte-backed.
    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            ElementValue::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The shared buffer, or `None` when the value is text.
    #[inline]
    pub fn as_buffer(&self) -> Option<&SharedBuffer> {
        match self {
            ElementValue::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// True when the value holds no content.
    pub fn is_empty(&self) -> bool {
        match self {
            ElementValue::Str(s) => s.is_empty(),
            ElementValue::Bytes(b) => b.size() == 0,
        }
    }
}

/// A DICOM data element: tag + VR + value.
#[derive(Debug, Clone)]
pub struct DicomElement {
    tag: Tag,
    vr: Vr,
    value: ElementValue,
}

impl DicomElement {
    /// Creates a text-valued element; `vr` must be a string VR or `Implicit`.
    pub fn new_str(tag: Tag, vr: Vr, text: impl Into<String>) -> Self {
        debug_assert!(
            vr.is_string() || vr == Vr::Implicit,
            "{} is not a string VR",
            vr
        );
        DicomElement {
            tag,
            vr,
            value: ElementValue::Str(text.into()),
        }
    }

    /// Creates a binary element from a shared buffer.
    pub fn new_bytes(tag: Tag, vr: Vr, buffer: SharedBuffer) -> Self {
        DicomElement {
            tag,
            vr,
            value: ElementValue::Bytes(buffer),
        }
    }

    /// Creates an element whose value is empty.
    pub fn new_empty(tag: Tag, vr: Vr) -> Self {
        DicomElement {
            tag,
            vr,
            value: ElementValue::Bytes(crate::model::buffer::EmptyBuffer::shared()),
        }
    }

    /// The element tag.
    #[inline]
    pub fn tag(&self) -> &Tag {
        &self.tag
    }

    pub(crate) fn with_tag(mut self, tag: Tag) -> Self {
        self.tag = tag;
        self
    }

    /// Relabel the raw native pixel buffer without narrowing samples to u16.
    pub(crate) fn into_pixel_words(mut self) -> Self {
        debug_assert_eq!(self.tag, Tag::PIXEL_DATA);
        debug_assert_eq!(self.vr, Vr::Ob);
        self.vr = Vr::Ow;
        self
    }

    /// The element VR.
    #[inline]
    pub fn vr(&self) -> Vr {
        self.vr
    }

    /// The element payload.
    #[inline]
    pub fn value(&self) -> &ElementValue {
        &self.value
    }

    /// True when the value holds no content.
    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    /// Number of values: `\`-separated count for string VRs (empty → 0),
    /// buffer size / unit size for binary VRs.
    pub fn count(&self) -> usize {
        match &self.value {
            ElementValue::Str(s) => {
                if s.is_empty() {
                    0
                } else if self.vr.is_multi_value() {
                    s.split('\\').count()
                } else {
                    // single-value text VRs (LT/ST/UR/UT): backslash is literal
                    1
                }
            }
            ElementValue::Bytes(b) => {
                if self.vr.is_string() {
                    // Byte-backed string VRs still count by value, not by byte
                    // (CM-08): a multi-valued `US`-style byte buffer would
                    // otherwise report its byte length as the value count.
                    if b.size() == 0 {
                        0
                    } else if self.vr.is_multi_value() {
                        // UTF-8 text splits on `\`; a byte-backed value in
                        // another charset does not decode, so count separators on
                        // the raw bytes instead. No Vec and no materialization:
                        // a non-contiguous value stays a single value.
                        b.as_slice()
                            .map(|raw| raw.iter().filter(|&&x| x == b'\\').count() + 1)
                            .unwrap_or(1)
                    } else {
                        1
                    }
                } else if self.vr.unit_size() == 0 {
                    0
                } else {
                    (b.size() as usize) / self.vr.unit_size()
                }
            }
        }
    }

    /// The stored lazy string form (joined multi-value); empty for a
    /// byte-backed or non-string value.
    ///
    /// Kept for compatibility with callers that only handle
    /// [`ElementValue::Str`]. Use [`Self::text_value`] to also see a text VR
    /// stored through the public `new_bytes` API.
    pub fn string_value(&self) -> &str {
        self.value.as_str().unwrap_or("")
    }

    /// A lossy text view of the value: the stored string, or a UTF-8 decoding
    /// of a byte-backed text VR.
    ///
    /// The byte form is legal through [`DicomElement::new_bytes`], but the
    /// parser and JSON always produce [`ElementValue::Str`], so this is the
    /// accessor for internal consumers that must not silently see `""` for it.
    /// Contiguous UTF-8 is borrowed; other bytes (or a lazy value) are decoded
    /// lossily without caching. A non-string VR or an unreadable buffer yields
    /// `""`.
    pub fn text_value(&self) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;
        match &self.value {
            ElementValue::Str(text) => Cow::Borrowed(text.as_str()),
            ElementValue::Bytes(buffer) if self.vr.is_string() => match buffer.as_slice() {
                Some(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => Cow::Borrowed(text),
                    Err(_) => Cow::Owned(String::from_utf8_lossy(bytes).into_owned()),
                },
                None => Cow::Owned(
                    buffer
                        .data()
                        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                        .unwrap_or_default(),
                ),
            },
            ElementValue::Bytes(_) => Cow::Borrowed(""),
        }
    }

    /// Splits a multi-value string into its `\`-separated parts.
    ///
    /// Works for both text- and byte-backed string VRs (CM-08); the bytes are
    /// viewed as UTF-8 without allocating a `String` when they are an in-memory
    /// slice. Non-string VRs and unreadable/non-UTF-8 buffers yield no parts.
    pub fn string_parts(&self) -> Vec<&str> {
        match &self.value {
            ElementValue::Str(s) if !s.is_empty() => {
                s.split(|c| c == '\\' && self.vr.is_multi_value()).collect()
            }
            ElementValue::Bytes(b) if self.vr.is_string() => {
                match b
                    .as_slice()
                    .and_then(|bytes| std::str::from_utf8(bytes).ok())
                {
                    Some(text) if !text.is_empty() => text
                        .split(|c| c == '\\' && self.vr.is_multi_value())
                        .collect(),
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    /// Serializes the value as raw bytes: a byte-backed buffer passes through,
    /// a string is UTF-8 encoded and padded with the VR's padding byte.
    ///
    /// **Never call this for a string VR on the write path**: it bypasses the
    /// Specific Character Set and corrupts non-ASCII text. Dataset serialization
    /// uses the charset-aware `io::writer::encode_value`; the only production
    /// caller here is [`FromElement for SharedBuffer`], which rejects string VRs.
    pub fn encoded(&self) -> SharedBuffer {
        match &self.value {
            ElementValue::Bytes(b) => b.clone(),
            ElementValue::Str(s) => {
                let mut bytes = s.as_bytes().to_vec();
                if bytes.len() % 2 == 1 {
                    bytes.push(self.vr.padding());
                }
                Arc::new(MemoryBuffer::from(bytes))
            }
        }
    }

    /// Typed access (ELEM-02). `index = None` reads the whole (joined)
    /// string view; `Some(i)` the i-th `\`-separated value. Fails with
    /// [`DataError::UnexpectedType`] on VR/type mismatch.
    pub fn get<T: FromElement>(&self, index: Option<usize>) -> Result<T, Error> {
        T::from_element(self, index)
    }

    /// Convenience: first value.
    pub fn first<T: FromElement>(&self) -> Result<T, Error> {
        self.get(Some(0))
    }
}

/// Conversion from an element into Rust types (ELEM-02 conversion matrix).
pub trait FromElement: Sized {
    /// Reads the value as `Self`; `index` picks one `\`-separated part and
    /// `None` reads the joined whole.
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error>;
}

/// Picks the requested `\`-separated part (or the joined whole when
/// `index` is `None`).
///
/// An indexed read splits the value on demand instead of cloning it and
/// collecting every part first (review CORE-12).
fn select(e: &DicomElement, index: Option<usize>) -> Result<String, Error> {
    use std::borrow::Cow;
    let value: Cow<'_, str> = match &e.value {
        ElementValue::Str(s) => Cow::Borrowed(s.as_str()),
        ElementValue::Bytes(b) => match b.as_slice() {
            // Borrow the contiguous valid-UTF-8 form: an indexed read then copies
            // only the selected part instead of the whole value.
            Some(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) => Cow::Borrowed(text),
                // lossy text view over non-UTF-8 data (documented lenient read)
                Err(_) => Cow::Owned(String::from_utf8_lossy(bytes).into_owned()),
            },
            None => Cow::Owned(String::from_utf8_lossy(&b.data()?).into_owned()),
        },
    };
    match index {
        None => Ok(value.into_owned()),
        Some(i) => {
            if value.is_empty() {
                return Err(Error::Data(DataError::IndexOutOfRange {
                    tag: (&e.tag).into(),
                    index: i,
                    count: 0,
                }));
            }
            // Only string VRs are `\`-separated; a binary VR's bytes are not text,
            // so is_multi_value must not split them on a stray 0x5C byte.
            let separator = |c: char| c == '\\' && e.vr.is_string() && e.vr.is_multi_value();
            value
                .split(separator)
                .nth(i)
                .map(str::to_string)
                .ok_or_else(|| {
                    Error::Data(DataError::IndexOutOfRange {
                        tag: (&e.tag).into(),
                        index: i,
                        count: value.split(separator).count(),
                    })
                })
        }
    }
}

/// Reads the `index`-th `unit_size` group of a binary value as a host-order
/// integer/float. The reader wraps a value whose file byte order differs from
/// the host in an `EndianBuffer`, so range reads yield host order
/// (docs: in-memory values are native).
fn read_host_unit<T: FromHostBytes>(
    e: &DicomElement,
    b: &SharedBuffer,
    index: Option<usize>,
) -> Result<T, Error> {
    // Read at the VR's natural unit size, then widen to T. Using
    // `unit_size().max(T::SIZE)` forced a 4-byte stride for a `u32` read of a
    // US element (2-byte stride), so every such read landed out of range and
    // silently produced 0 — this is why Rows/Columns read as 0 on real files.
    let unit = e.vr().unit_size();
    // A VR with no numeric unit (SQ and the internal markers) has no value to
    // read; an empty zero-width unit used to widen to a silent 0.
    if unit == 0 {
        return Err(type_err(e, "a numeric value"));
    }
    let i = index.unwrap_or(0);
    let size = b.size();
    // `index` is caller input, so the stride multiplication must not wrap:
    // `i * unit` overflows for a huge index and used to panic in debug builds
    // (or slice out of bounds in release) instead of reporting a range error.
    let start = i
        .checked_mul(unit)
        .filter(|&start| {
            (start as u64)
                .checked_add(unit as u64)
                .is_some_and(|end| end <= size)
        })
        .ok_or_else(|| {
            Error::Data(DataError::IndexOutOfRange {
                tag: (&e.tag).into(),
                index: i,
                count: usize::try_from(size / unit as u64).unwrap_or(usize::MAX),
            })
        })?;
    let mut scratch = [0; 8]; // the widest numeric VR unit is 64 bits
    let bytes = if let Some(bytes) = b.borrowed_range(start as u64, unit) {
        bytes
    } else {
        let bytes = &mut scratch[..unit];
        b.get_byte_range(start as u64, bytes)?;
        bytes
    };
    Ok(T::from_host_widened(bytes, e.vr().is_signed_integer()))
}

/// Host-order construction for numeric element reads (see `read_host_unit`):
/// the byte order of a file is resolved at parse time.
pub trait FromHostBytes: Sized {
    /// Width in bytes of the destination type.
    const SIZE: usize;
    /// Reads one VR unit, already in host order, as this type.
    fn from_host(bytes: &[u8]) -> Self;
    /// Interpret `bytes` (the VR's natural unit) as this type, zero- or
    /// sign-extending to the destination width. `sign` is the *source VR's*
    /// signedness: an unsigned VR (US/UL/UV) is always zero-extended, even when
    /// the destination Rust type is signed (CM-02).
    fn from_host_widened(bytes: &[u8], sign: bool) -> Self;
}

macro_rules! impl_host {
    ($t:ty) => {
        impl FromHostBytes for $t {
            const SIZE: usize = std::mem::size_of::<$t>();
            fn from_host(bytes: &[u8]) -> Self {
                let mut arr = [0u8; std::mem::size_of::<$t>()];
                arr.copy_from_slice(&bytes[..std::mem::size_of::<$t>()]);
                <$t>::from_ne_bytes(arr)
            }
            fn from_host_widened(bytes: &[u8], sign: bool) -> Self {
                let size = std::mem::size_of::<$t>();
                let n = bytes.len().min(size);
                // `bytes` is in host order. Right-align them in a 16-byte window
                // and read it natively, which puts the source value in the low
                // bits on either host: copying them to the *start* of the
                // destination array (the old code) was only correct on a
                // little-endian host.
                let mut raw = [0u8; 16];
                let offset = if cfg!(target_endian = "little") {
                    0
                } else {
                    16 - n
                };
                raw[offset..offset + n].copy_from_slice(&bytes[..n]);
                let mut value = u128::from_ne_bytes(raw);
                // Sign-extend only for a signed source VR whose top byte (last in
                // host order on little endian, first on big endian) has its high
                // bit set, so SS -1 read as i32 stays -1 while US 65535 read as
                // i64 stays 65535.
                if sign && n > 0 && n < size {
                    let top = if cfg!(target_endian = "little") {
                        bytes[n - 1]
                    } else {
                        bytes[0]
                    };
                    if top & 0x80 != 0 {
                        value |= (!0u128) << (8 * n as u32);
                    }
                }
                value as $t
            }
        }
    };
}
impl_host!(i16);
impl_host!(u16);
impl_host!(i32);
impl_host!(u32);
impl_host!(i64);
impl_host!(u64);

// A float destination reinterprets a same-width float source and converts a
// different-width one numerically: the integer widening above would reinterpret
// the mantissa bits (1.5f32 read as 1069547520).
impl FromHostBytes for f32 {
    const SIZE: usize = 4;
    fn from_host(bytes: &[u8]) -> Self {
        f32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }
    fn from_host_widened(bytes: &[u8], sign: bool) -> Self {
        match bytes.len() {
            8 => f64::from_host(&bytes[..8]) as f32,
            4 => f32::from_host(bytes),
            _ => widen_integer_to_f64(bytes, sign) as f32,
        }
    }
}

impl FromHostBytes for f64 {
    const SIZE: usize = 8;
    fn from_host(bytes: &[u8]) -> Self {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(&bytes[..8]);
        f64::from_ne_bytes(arr)
    }
    fn from_host_widened(bytes: &[u8], sign: bool) -> Self {
        if bytes.len() == 8 {
            f64::from_host(bytes)
        } else {
            widen_integer_to_f64(bytes, sign)
        }
    }
}

/// Widens a narrow integer unit (host order) to `f64` numerically, sign-aware.
fn widen_integer_to_f64(bytes: &[u8], sign: bool) -> f64 {
    let n = bytes.len().min(8);
    let mut raw = [0u8; 16];
    let offset = if cfg!(target_endian = "little") {
        0
    } else {
        16 - n
    };
    raw[offset..offset + n].copy_from_slice(&bytes[..n]);
    let mut value = u128::from_ne_bytes(raw);
    if sign && n > 0 {
        let top = if cfg!(target_endian = "little") {
            bytes[n - 1]
        } else {
            bytes[0]
        };
        if top & 0x80 != 0 {
            value |= (!0u128) << (8 * n as u32);
        }
    }
    if sign {
        (value as i128) as f64
    } else {
        value as f64
    }
}

macro_rules! impl_from_int {
    ($t:ty) => {
        impl FromElement for $t {
            fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
                // A byte-backed *string* VR (IS/DS/...) is text, not a binary
                // unit stream: decode it and go through the text parse branch
                // (CM-A-02). Only binary VRs take the host-order fast path.
                if !e.vr().is_string() {
                    if let ElementValue::Bytes(b) = e.value() {
                        return read_host_unit::<$t>(e, b, index);
                    }
                }
                let s = select(e, index)?;
                match e.vr() {
                    Vr::Is => parse_is(&s).and_then(|v| {
                        <$t>::try_from(v as i64).map_err(|_| type_err(e, stringify!($t)))
                    }),
                    Vr::Ds => parse_ds(&s).and_then(|f| {
                        <$t>::try_from(f as i64).map_err(|_| type_err(e, stringify!($t)))
                    }),
                    _ => s
                        .trim()
                        .parse::<$t>()
                        .map_err(|_| type_err(e, stringify!($t))),
                }
            }
        }
    };
}

fn type_err(e: &DicomElement, expected: &'static str) -> Error {
    Error::Data(DataError::UnexpectedType {
        tag: (&e.tag).into(),
        expected,
        found: e.vr().code(),
    })
}

impl_from_int!(i16);
impl_from_int!(u16);
impl_from_int!(i32);
impl_from_int!(u32);
impl_from_int!(i64);
impl_from_int!(u64);

impl FromElement for f32 {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        Ok(f64::from_element(e, index)? as f32)
    }
}

impl FromElement for f64 {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        // Byte-backed string VRs (DS/IS) are text; parse them as such rather
        // than reading their bytes as an f64 unit (CM-A-02).
        if !e.vr().is_string() {
            if let ElementValue::Bytes(b) = e.value() {
                // Integer VRs must be widened numerically, not reinterpreted as
                // an f64 bit pattern.
                return match e.vr() {
                    Vr::Fl => read_host_unit::<f32>(e, b, index).map(f64::from),
                    Vr::Fd => read_host_unit::<f64>(e, b, index),
                    // OF is a 32-bit float array; without this arm the catch-all
                    // read the f32 bit pattern as a widened integer.
                    Vr::Of => read_host_unit::<f32>(e, b, index).map(f64::from),
                    Vr::Us => read_host_unit::<u16>(e, b, index).map(f64::from),
                    Vr::Ss => read_host_unit::<i16>(e, b, index).map(f64::from),
                    Vr::Ul => read_host_unit::<u32>(e, b, index).map(f64::from),
                    Vr::Sl => read_host_unit::<i32>(e, b, index).map(f64::from),
                    // OL is 32-bit unsigned; OV/UV are 64-bit unsigned. Widen
                    // numerically instead of reinterpreting the bits as f64.
                    Vr::Ol => read_host_unit::<u32>(e, b, index).map(f64::from),
                    Vr::Uv | Vr::Ov => read_host_unit::<u64>(e, b, index).map(|v| v as f64),
                    Vr::Sv => read_host_unit::<i64>(e, b, index).map(|v| v as f64),
                    _ => read_host_unit::<f64>(e, b, index),
                };
            }
        }
        let s = select(e, index)?;
        match e.vr() {
            Vr::Ds => parse_ds(&s),
            Vr::Is => parse_is(&s).map(|v| v as f64),
            _ => s.trim().parse::<f64>().map_err(|_| type_err(e, "f64")),
        }
    }
}

/// String access is deliberately lenient: a byte-backed value is viewed as
/// lossy UTF-8. This is correct for byte-backed *string* VRs (e.g. a decoded
/// value the parser kept as bytes); for a numeric VR prefer the typed
/// `get::<u16>()`/`get::<f64>()` accessors rather than `get_str`.
impl FromElement for String {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        select(e, index)
    }
}

impl FromElement for Uid {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        Ok((*Uid::parse(&select(e, index)?)).clone())
    }
}

impl FromElement for Arc<Uid> {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        Ok(Uid::parse(&select(e, index)?))
    }
}

impl FromElement for Arc<TransferSyntax> {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        crate::model::transfer_syntax::lookup(&Uid::parse(&select(e, index)?))
    }
}

impl FromElement for PersonName {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        Ok(PersonName::parse(&select(e, index)?))
    }
}

impl FromElement for NaiveDate {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        Ok(parse_da(&select(e, index)?)?.min)
    }
}

impl FromElement for NaiveTime {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        Ok(parse_tm(&select(e, index)?)?.min)
    }
}

impl FromElement for DtPoint {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        Ok(parse_dt(&select(e, index)?)?.min)
    }
}

impl FromElement for Tag {
    /// AT value: two 16-bit units per value, group first (M4). In-memory
    /// values are native like every other numeric VR.
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        if e.vr() != Vr::At {
            return Err(type_err(e, "AT"));
        }
        let Some(buffer) = e.value().as_buffer() else {
            return Err(type_err(e, "AT"));
        };
        let raw = read_host_unit::<u32>(e, buffer, index)?;
        // The reader swaps AT in 2-byte units and the writer swaps them back, so
        // the in-memory layout is "group unit, then element unit", each native.
        // Unpacking a single native u32 with `packed as u16`/`packed >> 16`
        // silently swapped group and element on a big-endian host.
        let bytes = raw.to_ne_bytes();
        Ok(Tag::new(
            u16::from_ne_bytes([bytes[0], bytes[1]]),
            u16::from_ne_bytes([bytes[2], bytes[3]]),
        ))
    }
}

impl<T: FromElement> FromElement for Vec<T> {
    fn from_element(e: &DicomElement, _index: Option<usize>) -> Result<Self, Error> {
        // Split a string value once and convert each part in place instead of
        // re-splitting the whole value per element (review CORE-12).
        if e.vr().is_string() {
            // Borrow an in-memory value instead of materializing the whole
            // string only to split it; a byte-backed value still goes through
            // `select` (which may decode it).
            let owned: String;
            let s: &str = match e.value() {
                ElementValue::Str(text) => text.as_str(),
                ElementValue::Bytes(_) => {
                    owned = select(e, None)?;
                    owned.as_str()
                }
            };
            if s.is_empty() {
                return Ok(Vec::new());
            }
            return s
                .split(|c| c == '\\' && e.vr().is_multi_value())
                .map(|part| {
                    let one = DicomElement {
                        tag: e.tag.clone(),
                        vr: e.vr(),
                        value: ElementValue::Str(part.to_string()),
                    };
                    T::from_element(&one, None)
                })
                .collect();
        }
        let count = e.count();
        if count == 0 {
            // A zero-length binary value has no values, not one bad value
            // (CM-03): fo-dicom GetValues returns an empty collection.
            return Ok(Vec::new());
        }
        (0..count).map(|i| T::from_element(e, Some(i))).collect()
    }
}

impl<T: FromElement> FromElement for Option<T> {
    fn from_element(e: &DicomElement, index: Option<usize>) -> Result<Self, Error> {
        Ok(T::from_element(e, index).ok())
    }
}

impl FromElement for SharedBuffer {
    fn from_element(e: &DicomElement, _index: Option<usize>) -> Result<Self, Error> {
        // Only binary VRs are byte-backed. Returning `encoded()` for a string VR
        // would hand back raw UTF-8 bytes, bypassing the Specific Character Set
        // and silently corrupting non-ASCII text when copied across datasets.
        match e.value() {
            ElementValue::Bytes(_) => Ok(e.encoded()),
            ElementValue::Str(_) => Err(type_err(e, "a binary value")),
        }
    }
}

/// Re-exports used by the dataset layer's date-time composition (DS-08).
pub mod temporal {
    pub use crate::model::dicom_datetime::{
        format_da, format_dt, format_tm, parse_da, parse_dt, parse_tm, DtPoint,
    };
    pub use crate::model::range::Range;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(vr: Vr, text: &str) -> DicomElement {
        DicomElement::new_str(Tag::PATIENT_NAME, vr, text)
    }

    fn bytes(vr: Vr, b: &[u8]) -> DicomElement {
        DicomElement::new_bytes(
            Tag::PATIENT_NAME,
            vr,
            Arc::new(MemoryBuffer::from(b.to_vec())),
        )
    }

    #[test]
    fn numeric_reads_on_a_zero_unit_vr_are_type_errors() {
        // A sequence-like VR has unit_size 0; reading it as a number must not
        // yield a silent 0 from a zero-length unit slice.
        let seq = DicomElement::new_bytes(
            Tag::REFERENCED_IMAGE_SEQUENCE,
            Vr::Sq,
            Arc::new(MemoryBuffer::from(vec![0u8; 4])),
        );
        assert!(seq.get::<u16>(None).is_err(), "SQ read as u16");
        assert!(seq.get::<i32>(Some(0)).is_err(), "SQ read as i32");
        assert!(seq.get::<f64>(None).is_err(), "SQ read as f64");
        assert!(
            seq.get::<Option<u16>>(None).unwrap().is_none(),
            "the Option tier yields None, not 0"
        );
    }

    #[test]
    fn review_single_text_values_keep_literal_backslashes() {
        for vr in [Vr::Lt, Vr::St, Vr::Ut, Vr::Ur] {
            let text = "A\\B";
            let string = el(vr, text);
            assert_eq!(string.string_parts(), [text]);
            let bytes = DicomElement::new_bytes(
                Tag::PATIENT_NAME,
                vr,
                Arc::new(MemoryBuffer::from(text.as_bytes().to_vec())),
            );
            for element in [string, bytes] {
                assert_eq!(element.count(), 1);
                assert_eq!(element.first::<String>().unwrap(), text);
                assert_eq!(element.get::<Vec<String>>(None).unwrap(), [text]);
                assert!(element.get::<String>(Some(1)).is_err());
            }
        }
    }

    #[test]
    fn count_and_multi_value() {
        assert_eq!(el(Vr::Lo, "A\\B\\C").count(), 3);
        assert_eq!(el(Vr::Lo, "A\\B\\C").string_parts(), vec!["A", "B", "C"]);
        assert_eq!(el(Vr::Lo, "").count(), 0, "empty element has zero values");
        assert_eq!(el(Vr::Lo, "single").count(), 1);
        // LT is single-value: the backslash is literal
        assert_eq!(el(Vr::Lt, "a\\b").count(), 1);
    }

    #[test]
    fn byte_backed_text_has_a_lossy_text_view() {
        let bytes = DicomElement::new_bytes(
            Tag::PATIENT_ID,
            Vr::Lo,
            Arc::new(MemoryBuffer::from(b"PID-1".to_vec())),
        );
        assert_eq!(
            bytes.text_value(),
            "PID-1",
            "byte-backed LO yields its text"
        );
        assert_eq!(
            bytes.string_value(),
            "",
            "the legacy accessor stays byte-blind"
        );

        let invalid = DicomElement::new_bytes(
            Tag::PATIENT_ID,
            Vr::Lo,
            Arc::new(MemoryBuffer::from(vec![b'A', 0xFF, b'B'])),
        );
        assert_eq!(invalid.text_value(), "A\u{FFFD}B", "lossy decoding");

        // A binary VR is not text, and a text VR stored as Str is borrowed.
        let binary = DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            Arc::new(MemoryBuffer::from(vec![1u8, 2])),
        );
        assert_eq!(binary.text_value(), "");
        let text = DicomElement::new_str(Tag::PATIENT_ID, Vr::Lo, "PID-1");
        assert!(matches!(
            text.text_value(),
            std::borrow::Cow::Borrowed("PID-1")
        ));
    }

    #[test]
    fn byte_backed_multi_value_selects_without_joining() {
        let multi = bytes(Vr::Lo, b"Alpha\\Beta\\Gamma");
        assert_eq!(multi.count(), 3);
        assert_eq!(
            multi.get::<String>(None).unwrap(),
            "Alpha\\Beta\\Gamma",
            "None still joins"
        );
        assert_eq!(multi.get::<String>(Some(1)).unwrap(), "Beta");
        assert!(
            multi.get::<String>(Some(3)).is_err(),
            "index past the last value"
        );

        let empty = bytes(Vr::Lo, b"");
        assert_eq!(empty.count(), 0);
        assert_eq!(empty.get::<String>(None).unwrap(), "");
        assert!(empty.get::<String>(Some(0)).is_err());

        // A single-value text VR keeps its backslash literal.
        let single = bytes(Vr::Lt, b"A\\B");
        assert_eq!(single.count(), 1);
        assert_eq!(single.get::<String>(Some(0)).unwrap(), "A\\B");
    }

    #[test]
    fn get_strings_and_indices() {
        let e = el(Vr::Lo, "foo\\bar");
        let s: String = e.get(None).unwrap();
        assert_eq!(s, "foo\\bar");
        let first: String = e.get(Some(0)).unwrap();
        assert_eq!(first, "foo");
        let second: String = e.get(Some(1)).unwrap();
        assert_eq!(second, "bar");
        assert!(e.get::<String>(Some(2)).is_err(), "index out of range");
    }

    #[test]
    fn get_numeric_by_vr() {
        let is = el(Vr::Is, "42\\-7");
        assert_eq!(is.first::<i32>().unwrap(), 42);
        let vals: Vec<i32> = is.get(None).unwrap();
        assert_eq!(vals, vec![42, -7]);

        let ds = el(Vr::Ds, "1,5\\2.5");
        let vals: Vec<f64> = ds.get(None).unwrap();
        assert_eq!(vals, vec![1.5, 2.5]);

        let us = DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(MemoryBuffer::from(vec![1, 0, 2, 0])),
        );
        let vals: Vec<u16> = us.get(None).unwrap();
        assert_eq!(vals, vec![1, 2], "little-endian unit reads");
    }

    /// A `US` element read into a wider type must stride by 2 bytes, not by the
    /// destination width. The old `unit_size().max(T::SIZE)` made every such read
    /// fall out of range and return 0, which is why Rows/Columns were 0 on real
    /// files and rendering produced empty frames.
    #[test]
    fn width_widening_reads_stride_by_the_vr_size() {
        // 3 US values: 300, 512, 65535
        let us = DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(MemoryBuffer::from(vec![
                0x2C, 0x01, // 300
                0x00, 0x02, // 512
                0xFF, 0xFF, // 65535
            ])),
        );

        assert_eq!(us.first::<u16>().unwrap(), 300);
        assert_eq!(us.first::<u32>().unwrap(), 300, "u32 widening read");
        assert_eq!(us.first::<u64>().unwrap(), 300, "u64 widening read");
        assert_eq!(us.first::<f64>().unwrap(), 300.0, "f64 widening read");

        // Index 1 must land on the second 2-byte unit.
        assert_eq!(us.get::<u32>(Some(1)).unwrap(), 512, "index strides by 2");
        let all: Vec<u32> = us.get(None).unwrap();
        assert_eq!(all, vec![300, 512, 65535], "all values widened");
    }

    /// A signed `SS` element widened to a wider type must sign-extend.
    #[test]
    fn signed_widening_reads_sign_extend() {
        let ss = DicomElement::new_bytes(
            Tag::new(0x0028, 0x0106),
            Vr::Ss,
            Arc::new(MemoryBuffer::from(vec![0xFF, 0xFF, 0x0A, 0x00])), // -1, 10
        );
        assert_eq!(ss.first::<i16>().unwrap(), -1);
        assert_eq!(ss.first::<i32>().unwrap(), -1, "sign-extended to i32");
        assert_eq!(ss.first::<i64>().unwrap(), -1, "sign-extended to i64");
        assert_eq!(ss.first::<f64>().unwrap(), -1.0);
        assert_eq!(ss.get::<i32>(Some(1)).unwrap(), 10);
    }

    /// Reading past the last unit must be an error, not a silent zero.
    #[test]
    fn reading_past_the_last_unit_errors() {
        let us = DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(MemoryBuffer::from(vec![0x2C, 0x01])),
        );
        assert_eq!(us.first::<u32>().unwrap(), 300, "index 0 is in range");
        assert!(us.get::<u32>(Some(1)).is_err(), "index 1 is out of range");
    }

    #[test]
    fn an_at_value_uses_the_native_two_unit_layout() {
        // AT is swapped in 2-byte units, so its in-memory bytes are "group unit,
        // element unit", each in host order. Packing both halves into one native
        // u32 (and unpacking with `packed as u16`/`packed >> 16`) swapped group
        // and element on a big-endian host; this asserts the layout directly.
        let tag = Tag::new(0x0028, 0x0010);
        let element = tag.clone().into_element(Tag::SOURCE_IMAGE_SEQUENCE, Vr::At);
        let raw = element.value().as_buffer().unwrap().data().unwrap();
        assert_eq!(&raw[..2], &tag.group().to_ne_bytes(), "group unit first");
        assert_eq!(
            &raw[2..4],
            &tag.element().to_ne_bytes(),
            "element unit second"
        );
        let back: Tag = element.get::<Tag>(None).unwrap();
        assert_eq!(back, tag, "AT reads back as the same tag");
    }

    /// An empty element must report an error rather than a bogus zero.
    #[test]
    fn empty_numeric_element_errors() {
        let empty =
            DicomElement::new_bytes(Tag::ROWS, Vr::Us, Arc::new(MemoryBuffer::from(Vec::new())));
        assert!(empty.get::<u16>(None).is_err());
    }

    #[test]
    fn an_index_whose_stride_overflows_reports_a_range_error() {
        // `i * unit` wraps for a huge index; it must be a typed error, not a
        // debug-build panic or a release-build slice out of bounds.
        let us = DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(MemoryBuffer::from(vec![0x2C, 0x01])),
        );
        let error = us.get::<u16>(Some(usize::MAX)).unwrap_err();
        assert!(
            matches!(
                error,
              Error::Data(DataError::IndexOutOfRange { index, count: 1,.. })
                    if index == usize::MAX
            ),
            "expected an IndexOutOfRange error, got {error:?}"
        );
    }

    #[test]
    fn get_uid_and_transfer_syntax() {
        let ui = el(Vr::Ui, "1.2.840.10008.1.2");
        let uid: Uid = ui.first().unwrap();
        assert_eq!(uid.uid_type(), crate::model::uid::UidType::TransferSyntax);
        let ts: Arc<TransferSyntax> = ui.first().unwrap();
        assert_eq!(ts.uid(), "1.2.840.10008.1.2");
    }

    #[test]
    fn get_dates() {
        let da = el(Vr::Da, "20240305");
        let d: NaiveDate = da.first().unwrap();
        assert_eq!(d.to_string(), "2024-03-05");

        let tm = el(Vr::Tm, "103015");
        let t: NaiveTime = tm.first().unwrap();
        assert_eq!(t.to_string(), "10:30:15");

        let dt = el(Vr::Dt, "20240305103015+0100");
        let p: DtPoint = dt.first().unwrap();
        assert_eq!(p.offset.map(|o| o.local_minus_utc()), Some(3600));
    }

    #[test]
    fn get_person_name() {
        let pn = el(Vr::Pn, "Doe^John=도^존");
        let name: PersonName = pn.first().unwrap();
        assert_eq!(name.family(), Some("Doe"));
        assert_eq!(name.ideographic(), Some("도^존"));
    }

    #[test]
    fn encoded_padding() {
        let odd = el(Vr::Lo, "abc");
        assert_eq!(&*odd.encoded().data().unwrap(), b"abc ");
        let even = el(Vr::Ui, "10.20.30");
        assert_eq!(&*even.encoded().data().unwrap(), b"10.20.30");
        // UI pads with NUL
        let ui_odd = el(Vr::Ui, "1.2");
        assert_eq!(&*ui_odd.encoded().data().unwrap(), b"1.2\x00");
    }

    #[test]
    fn ds_nan_formats_to_a_legal_zero() {
        use crate::model::dataset::Dataset;
        let mut ds = Dataset::new();
        ds.insert_value(Tag::PIXEL_SPACING, f64::NAN);
        assert_eq!(
            ds.get_element(Tag::PIXEL_SPACING).unwrap().string_value(),
            "0",
            "a non-finite DS must not become the illegal text \"NaN\""
        );
    }

    #[test]
    fn element_value_accessor_mismatches_are_none() {
        assert!(el(Vr::Lo, "x").value().as_buffer().is_none());
        let bytes = DicomElement::new_bytes(
            Tag::ROWS,
            Vr::Us,
            Arc::new(MemoryBuffer::from(vec![1u8, 0])),
        );
        assert!(bytes.value().as_str().is_none());
        assert!(!bytes.value().is_empty());
        assert_eq!(bytes.string_parts(), Vec::<&str>::new());
        assert!(el(Vr::Lo, "").string_parts().is_empty());
        assert_ne!(
            ElementValue::Str("a".into()),
            ElementValue::Bytes(Arc::new(MemoryBuffer::from(b"a".to_vec())))
        );
    }

    #[test]
    fn indexed_read_of_an_empty_value_reports_zero_count() {
        let err = el(Vr::Lo, "").get::<String>(Some(0)).unwrap_err();
        assert!(matches!(
            err,
            Error::Data(DataError::IndexOutOfRange {
                count: 0,
                index: 0,
                ..
            })
        ));
    }

    #[test]
    fn integer_into_element_covers_every_vr_branch() {
        let t = Tag::PATIENT_ID;
        assert_eq!(
            u16::into_element(42u16, t.clone(), Vr::Is).string_value(),
            "42"
        );
        assert_eq!(
            i8::into_element(-3i8, t.clone(), Vr::Ds).string_value(),
            "-3"
        );
        let e = i32::into_element(300i32, t.clone(), Vr::Us);
        assert_eq!(e.first::<u16>().unwrap(), 300);
        let e = i16::into_element(-2i16, t.clone(), Vr::Ss);
        assert_eq!(e.first::<i16>().unwrap(), -2);
        let e = i64::into_element(70_000i64, t.clone(), Vr::Ul);
        assert_eq!(e.first::<u32>().unwrap(), 70_000);
        let e = i32::into_element(-5i32, t.clone(), Vr::Sl);
        assert_eq!(e.first::<i32>().unwrap(), -5);
        let e = u8::into_element(1u8, t.clone(), Vr::Sv);
        assert_eq!(e.first::<i64>().unwrap(), 1);
        let e = u8::into_element(1u8, t.clone(), Vr::Uv);
        assert_eq!(e.first::<u64>().unwrap(), 1);
        assert_eq!(u8::into_element(7u8, t, Vr::Lo).string_value(), "7");
    }

    #[test]
    fn float_date_and_buffer_into_element() {
        let t = Tag::PATIENT_ID;
        let e = f32::into_element(1.5f32, t.clone(), Vr::Fl);
        assert_eq!(e.first::<f32>().unwrap(), 1.5);
        let e = f64::into_element(2.5f64, t.clone(), Vr::Fd);
        assert_eq!(e.first::<f64>().unwrap(), 2.5);
        assert_eq!(
            f64::into_element(2.5f64, t.clone(), Vr::Ds).string_value(),
            "2.5"
        );

        let d = NaiveDate::from_ymd_opt(2024, 3, 5).unwrap();
        assert_eq!(d.into_element(t.clone(), Vr::Da).string_value(), "20240305");
        assert!(d
            .into_element(t.clone(), Vr::Dt)
            .string_value()
            .starts_with("20240305"));
        assert_eq!(d.into_element(t.clone(), Vr::Lo).string_value(), "20240305");
        let time = NaiveTime::from_hms_opt(10, 30, 15).unwrap();
        assert_eq!(
            time.into_element(t.clone(), Vr::Tm).string_value(),
            "103015"
        );
        let point = DtPoint {
            naive: d.and_hms_opt(10, 30, 15).unwrap(),
            offset: None,
        };
        assert!(point
            .into_element(t.clone(), Vr::Dt)
            .string_value()
            .starts_with("20240305103015"));

        let bytes = vec![1u8, 2];
        assert_eq!(
            bytes
                .into_element(t.clone(), Vr::Ob)
                .value()
                .as_buffer()
                .unwrap()
                .size(),
            2
        );
        let shared: SharedBuffer = Arc::new(MemoryBuffer::from(b"ab".to_vec()));
        assert_eq!(
            shared
                .into_element(t.clone(), Vr::Ob)
                .value()
                .as_buffer()
                .unwrap()
                .size(),
            2
        );
        assert_eq!(
            (*Uid::parse("1.2.3"))
                .clone()
                .into_element(t.clone(), Vr::Ui)
                .string_value(),
            "1.2.3"
        );
        let ts = Arc::clone(&crate::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN);
        assert_eq!(
            ts.into_element(t.clone(), Vr::Ui).string_value(),
            "1.2.840.10008.1.2.1"
        );
        let pn = PersonName::default();
        assert_eq!(pn.into_element(t.clone(), Vr::Pn).string_value(), "");
        let parts = vec!["A".to_string(), "B".to_string()];
        assert_eq!(parts.into_element(t, Vr::Lo).string_value(), "A\\B");
    }

    #[test]
    fn f32_and_options_read_every_numeric_vr() {
        let t = Tag::ROWS;
        let mk = |vr: Vr, bytes: Vec<u8>| {
            DicomElement::new_bytes(t.clone(), vr, Arc::new(MemoryBuffer::from(bytes)))
        };
        assert_eq!(
            mk(Vr::Fl, 1.5f32.to_ne_bytes().to_vec())
                .first::<f32>()
                .unwrap(),
            1.5
        );
        assert_eq!(
            mk(Vr::Fd, 2.5f64.to_ne_bytes().to_vec())
                .first::<f32>()
                .unwrap(),
            2.5
        );
        assert_eq!(
            mk(Vr::Ul, 7u32.to_ne_bytes().to_vec())
                .first::<f32>()
                .unwrap(),
            7.0
        );
        assert_eq!(
            mk(Vr::Sl, (-7i32).to_ne_bytes().to_vec())
                .first::<f32>()
                .unwrap(),
            -7.0
        );
        assert_eq!(
            mk(Vr::Uv, 7u64.to_ne_bytes().to_vec())
                .first::<f32>()
                .unwrap(),
            7.0
        );
        assert_eq!(
            mk(Vr::Sv, 7i64.to_ne_bytes().to_vec())
                .first::<f32>()
                .unwrap(),
            7.0
        );
        assert_eq!(
            mk(Vr::Us, 7u16.to_ne_bytes().to_vec())
                .first::<f32>()
                .unwrap(),
            7.0
        );
        assert_eq!(el(Vr::Is, "12").first::<f32>().unwrap(), 12.0);
        assert_eq!(el(Vr::Ds, "1.25").first::<f32>().unwrap(), 1.25);

        let uid = el(Vr::Ui, "1.2.3");
        let got: Option<Uid> = uid.first().unwrap();
        assert_eq!(got.unwrap().value(), "1.2.3");
        let none: Option<u32> = el(Vr::Ds, "x").first().unwrap();
        assert!(none.is_none());
    }
}

// -- content equality (DS-07) -----------------------------------------------

impl PartialEq for ElementValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (ElementValue::Str(a), ElementValue::Str(b)) => a == b,
            (ElementValue::Bytes(a), ElementValue::Bytes(b)) => {
                crate::model::buffer::same_content(a, b)
            }
            _ => false,
        }
    }
}

/// VR-aware content equality between two element values (CM-A-06).
///
/// Same-variant values compare as before. For a *string* VR a text-backed value
/// and a byte-backed value are equal when their decoded text matches, so
/// `Str("ABC")` and `Bytes(b"ABC")` describe the same value regardless of the
/// backend that stored it. Non-string VRs keep representation-sensitive
/// semantics: a text value never equals a binary one.
pub(crate) fn values_equal(vr: Vr, a: &ElementValue, b: &ElementValue) -> bool {
    match (a, b) {
        (ElementValue::Str(x), ElementValue::Str(y)) => x == y,
        (ElementValue::Bytes(x), ElementValue::Bytes(y)) => {
            crate::model::buffer::same_content(x, y)
        }
        _ if vr.is_string() => {
            let text = |v: &ElementValue| -> Option<String> {
                match v {
                    ElementValue::Str(s) => Some(s.clone()),
                    ElementValue::Bytes(b) => b
                        .data()
                        .ok()
                        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
                }
            };
            matches!((text(a), text(b)), (Some(x), Some(y)) if x == y)
        }
        _ => false,
    }
}

impl PartialEq for DicomElement {
    /// Deep content equality: tag + VR + value content (recursion happens at
    /// the item/dataset layers). String VRs compare by decoded text so a text-
    /// and a byte-backed value of the same content are equal (CM-A-06).
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag
            && self.vr == other.vr
            && values_equal(self.vr, &self.value, &other.value)
    }
}

impl Eq for DicomElement {}

// -- write-side conversion (IntoElement, DS-03 dispatch) ------------------

/// Conversion from Rust values into elements (DS-03 dispatch matrix).
/// `preferred_vr` hints the dictionary resolver; the dataset layer picks
/// the final VR from the dictionary entry whose value type matches.
pub trait IntoElement {
    /// VR to prefer when the caller has no explicit VR, if any.
    fn preferred_vr(&self) -> Option<Vr>;
    /// True only when the value is a negative integer. Lets the dataset resolve
    /// a `US\SS` attribute to `SS` for signed values instead of always taking
    /// the first (`US`) VR (CM-01). Defaults to `false` for non-integer values.
    fn is_negative_integer(&self) -> bool {
        false
    }
    /// Builds the element for `tag` with the already-chosen `vr`.
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement;

    /// Fallible variant of [`Self::into_element`] used by the validated insert
    /// channels. Integer implementations reject values that do not fit the
    /// chosen binary VR instead of silently wrapping them.
    fn try_into_element(self, tag: Tag, vr: Vr) -> Result<DicomElement, Error>
    where
        Self: Sized,
    {
        Ok(self.into_element(tag, vr))
    }
}

fn join_multi(parts: &[String]) -> String {
    parts.join("\\")
}

impl IntoElement for &str {
    fn preferred_vr(&self) -> Option<Vr> {
        None
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_str(tag, vr, self)
    }
}

impl IntoElement for String {
    fn preferred_vr(&self) -> Option<Vr> {
        None
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_str(tag, vr, self)
    }
}

impl IntoElement for Vec<String> {
    fn preferred_vr(&self) -> Option<Vr> {
        None
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_str(tag, vr, join_multi(&self))
    }
}

impl IntoElement for Uid {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::Ui)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_str(tag, vr, self.value().to_string())
    }
}

impl IntoElement for Arc<TransferSyntax> {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::Ui)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_str(tag, vr, self.uid().to_string())
    }
}

impl IntoElement for PersonName {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::Pn)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_str(tag, vr, self.to_string())
    }
}

macro_rules! impl_into_int_string {
    ($t:ty) => {
        impl IntoElement for $t {
            fn preferred_vr(&self) -> Option<Vr> {
                Some(Vr::Is)
            }
            fn is_negative_integer(&self) -> bool {
                (*self as i128) < 0
            }
            fn try_into_element(self, tag: Tag, vr: Vr) -> Result<DicomElement, Error> {
                let value = self as i128;
                let fits = match vr {
                    Vr::Ss => (i128::from(i16::MIN)..=i128::from(i16::MAX)).contains(&value),
                    Vr::Us => (0..=i128::from(u16::MAX)).contains(&value),
                    Vr::Sl => (i128::from(i32::MIN)..=i128::from(i32::MAX)).contains(&value),
                    Vr::Ul => (0..=i128::from(u32::MAX)).contains(&value),
                    Vr::Sv => (i128::from(i64::MIN)..=i128::from(i64::MAX)).contains(&value),
                    Vr::Uv => (0..=i128::from(u64::MAX)).contains(&value),
                    // Word/long/very-long binary VRs hold raw words; accept
                    // both signed and unsigned representations of that width.
                    Vr::Ow => (i128::from(i16::MIN)..=i128::from(u16::MAX)).contains(&value),
                    Vr::Ol => (i128::from(i32::MIN)..=i128::from(u32::MAX)).contains(&value),
                    Vr::Ov => (i128::from(i64::MIN)..=i128::from(u64::MAX)).contains(&value),
                    _ => true,
                };
                if !fits {
                    return Err(Error::Data(DataError::Other {
                        message: format!(
                            "integer value {value} does not fit VR {} for tag {}",
                            vr.code(),
                            tag
                        ),
                    }));
                }
                Ok(self.into_element(tag, vr))
            }
            fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
                match vr {
                    Vr::Is | Vr::Ds => DicomElement::new_str(tag, vr, self.to_string()),
                    Vr::Ss | Vr::Us => {
                        let v = self as i64 as i16;
                        DicomElement::new_bytes(
                            tag,
                            vr,
                            Arc::new(MemoryBuffer::from(v.to_ne_bytes().to_vec())),
                        )
                    }
                    Vr::Sl | Vr::Ul => {
                        let v = self as i64 as i32;
                        DicomElement::new_bytes(
                            tag,
                            vr,
                            Arc::new(MemoryBuffer::from(v.to_ne_bytes().to_vec())),
                        )
                    }
                    Vr::Sv | Vr::Uv => {
                        let v = self as i64;
                        DicomElement::new_bytes(
                            tag,
                            vr,
                            Arc::new(MemoryBuffer::from(v.to_ne_bytes().to_vec())),
                        )
                    }
                    // An integer written to a float attribute (dictionary VR
                    // FL/FD) is encoded as that binary float, never as IS text.
                    Vr::Fl => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as f32).to_ne_bytes().to_vec())),
                    ),
                    Vr::Fd => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as f64).to_ne_bytes().to_vec())),
                    ),
                    // Binary "Other" VRs get the scalar's native bytes rather
                    // than IS text, which `new_str` only debug-asserts against.
                    Vr::Ob | Vr::Un => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from(self.to_ne_bytes().to_vec())),
                    ),
                    Vr::Ow => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from(
                            (self as i64 as i16).to_ne_bytes().to_vec(),
                        )),
                    ),
                    Vr::Of => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as f32).to_ne_bytes().to_vec())),
                    ),
                    Vr::Ol => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from(
                            (self as i64 as i32).to_ne_bytes().to_vec(),
                        )),
                    ),
                    Vr::Od => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as f64).to_ne_bytes().to_vec())),
                    ),
                    Vr::Ov => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as i64).to_ne_bytes().to_vec())),
                    ),
                    _ => DicomElement::new_str(tag, vr, self.to_string()),
                }
            }
        }
    };
}
impl_into_int_string!(i8);
impl_into_int_string!(u8);
impl_into_int_string!(i16);
impl_into_int_string!(u16);
impl_into_int_string!(i32);
impl_into_int_string!(u32);
impl_into_int_string!(i64);
impl_into_int_string!(u64);

macro_rules! impl_into_float {
    ($t:ty) => {
        impl IntoElement for $t {
            fn preferred_vr(&self) -> Option<Vr> {
                Some(Vr::Ds)
            }
            fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
                match vr {
                    Vr::Fl => {
                        let v = self as f32;
                        DicomElement::new_bytes(
                            tag,
                            vr,
                            Arc::new(MemoryBuffer::from(v.to_ne_bytes().to_vec())),
                        )
                    }
                    Vr::Fd => {
                        let v = self as f64;
                        DicomElement::new_bytes(
                            tag,
                            vr,
                            Arc::new(MemoryBuffer::from(v.to_ne_bytes().to_vec())),
                        )
                    }
                    Vr::Of => {
                        let v = self as f32;
                        DicomElement::new_bytes(
                            tag,
                            vr,
                            Arc::new(MemoryBuffer::from(v.to_ne_bytes().to_vec())),
                        )
                    }
                    Vr::Od => {
                        let v = self as f64;
                        DicomElement::new_bytes(
                            tag,
                            vr,
                            Arc::new(MemoryBuffer::from(v.to_ne_bytes().to_vec())),
                        )
                    }
                    // Other binary VRs take the scalar's native bytes; `new_str`
                    // would only debug-assert for them.
                    Vr::Ob | Vr::Un => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from(self.to_ne_bytes().to_vec())),
                    ),
                    Vr::Ow => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as i16).to_ne_bytes().to_vec())),
                    ),
                    Vr::Ol => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as i32).to_ne_bytes().to_vec())),
                    ),
                    Vr::Ov => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as i64).to_ne_bytes().to_vec())),
                    ),
                    // An explicit integer VR still gets an integer: a float stored
                    // as text under US/SS/... is unencodable (and `new_str` would
                    // debug-assert on it).
                    Vr::Us => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as u16).to_ne_bytes().to_vec())),
                    ),
                    Vr::Ss => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as i16).to_ne_bytes().to_vec())),
                    ),
                    Vr::Ul => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as u32).to_ne_bytes().to_vec())),
                    ),
                    Vr::Sl => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as i32).to_ne_bytes().to_vec())),
                    ),
                    Vr::Uv => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as u64).to_ne_bytes().to_vec())),
                    ),
                    Vr::Sv => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as i64).to_ne_bytes().to_vec())),
                    ),
                    // AT is a 4-byte tag value, SQ has no scalar form: an explicit
                    // request for either yields the scalar's bytes / an empty item.
                    Vr::At => DicomElement::new_bytes(
                        tag,
                        vr,
                        Arc::new(MemoryBuffer::from((self as u32).to_ne_bytes().to_vec())),
                    ),
                    Vr::Sq => DicomElement::new_empty(tag, vr),
                    _ => DicomElement::new_str(
                        tag,
                        vr,
                        crate::model::person_name::format_ds(self as f64),
                    ),
                }
            }
        }
    };
}
impl_into_float!(f32);
impl_into_float!(f64);

/// Multi-valued integers (M4). Mirrors the scalar impls: byte VRs get their
/// native little-endian units, text VRs a backslash-joined list, so the value
/// is never written with a unit size that disagrees with the chosen VR.
macro_rules! impl_into_int_vec {
    ($t:ty) => {
        impl IntoElement for Vec<$t> {
            fn preferred_vr(&self) -> Option<Vr> {
                Some(Vr::Is)
            }
            fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
                fn bytes<const N: usize>(tag: Tag, vr: Vr, units: Vec<[u8; N]>) -> DicomElement {
                    DicomElement::new_bytes(tag, vr, Arc::new(MemoryBuffer::from(units.concat())))
                }
                fn raw(tag: Tag, vr: Vr, bytes: Vec<u8>) -> DicomElement {
                    DicomElement::new_bytes(tag, vr, Arc::new(MemoryBuffer::from(bytes)))
                }
                match vr {
                    Vr::Ss | Vr::Us => bytes(
                        tag,
                        vr,
                        self.iter()
                            .map(|v| (*v as i64 as i16).to_ne_bytes())
                            .collect(),
                    ),
                    Vr::Sl | Vr::Ul => bytes(
                        tag,
                        vr,
                        self.iter()
                            .map(|v| (*v as i64 as i32).to_ne_bytes())
                            .collect(),
                    ),
                    Vr::Sv | Vr::Uv => bytes(
                        tag,
                        vr,
                        self.iter().map(|v| (*v as i64).to_ne_bytes()).collect(),
                    ),
                    // Binary "Other" VRs get native value units, never an IS
                    // text list: `new_str` only debug-asserts for these VRs and
                    // the bytes would not form the value the VR describes.
                    Vr::Ob | Vr::Un => {
                        raw(tag, vr, self.iter().flat_map(|v| v.to_ne_bytes()).collect())
                    }
                    Vr::Ow => raw(
                        tag,
                        vr,
                        self.iter()
                            .flat_map(|v| (*v as i64 as i16).to_ne_bytes())
                            .collect(),
                    ),
                    Vr::Of => raw(
                        tag,
                        vr,
                        self.iter()
                            .flat_map(|v| (*v as f32).to_ne_bytes())
                            .collect(),
                    ),
                    Vr::Ol => raw(
                        tag,
                        vr,
                        self.iter()
                            .flat_map(|v| (*v as i64 as i32).to_ne_bytes())
                            .collect(),
                    ),
                    Vr::Od => raw(
                        tag,
                        vr,
                        self.iter()
                            .flat_map(|v| (*v as f64).to_ne_bytes())
                            .collect(),
                    ),
                    Vr::Ov => raw(
                        tag,
                        vr,
                        self.iter()
                            .flat_map(|v| (*v as i64).to_ne_bytes())
                            .collect(),
                    ),
                    _ => DicomElement::new_str(
                        tag,
                        vr,
                        self.iter()
                            .map(|v| v.to_string())
                            .collect::<Vec<_>>()
                            .join("\\"),
                    ),
                }
            }
        }
    };
}
impl_into_int_vec!(i16);
impl_into_int_vec!(u16);
impl_into_int_vec!(i32);
impl_into_int_vec!(u32);
impl_into_int_vec!(i64);
impl_into_int_vec!(u64);

/// Multi-valued floats (M4): `FL`/`FD` byte units, otherwise a `DS` list.
macro_rules! impl_into_float_vec {
    ($t:ty) => {
        impl IntoElement for Vec<$t> {
            fn preferred_vr(&self) -> Option<Vr> {
                Some(Vr::Ds)
            }
            fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
                fn raw(tag: Tag, vr: Vr, bytes: Vec<u8>) -> DicomElement {
                    DicomElement::new_bytes(tag, vr, Arc::new(MemoryBuffer::from(bytes)))
                }
                fn units<const N: usize>(tag: Tag, vr: Vr, units: Vec<[u8; N]>) -> DicomElement {
                    DicomElement::new_bytes(tag, vr, Arc::new(MemoryBuffer::from(units.concat())))
                }
                match vr {
                    Vr::Fl | Vr::Of => units(
                        tag,
                        vr,
                        self.iter().map(|v| (*v as f32).to_ne_bytes()).collect(),
                    ),
                    Vr::Fd | Vr::Od => units(
                        tag,
                        vr,
                        self.iter().map(|v| (*v as f64).to_ne_bytes()).collect(),
                    ),
                    // Other binary VRs take native value units instead of a DS
                    // text list (which those VRs cannot represent).
                    Vr::Ob | Vr::Un => {
                        raw(tag, vr, self.iter().flat_map(|v| v.to_ne_bytes()).collect())
                    }
                    Vr::Ow => raw(
                        tag,
                        vr,
                        self.iter()
                            .flat_map(|v| (*v as i16).to_ne_bytes())
                            .collect(),
                    ),
                    Vr::Ol => raw(
                        tag,
                        vr,
                        self.iter()
                            .flat_map(|v| (*v as i32).to_ne_bytes())
                            .collect(),
                    ),
                    Vr::Ov => raw(
                        tag,
                        vr,
                        self.iter()
                            .flat_map(|v| (*v as i64).to_ne_bytes())
                            .collect(),
                    ),
                    _ => DicomElement::new_str(
                        tag,
                        vr,
                        self.iter()
                            .map(|v| crate::model::person_name::format_ds(*v as f64))
                            .collect::<Vec<_>>()
                            .join("\\"),
                    ),
                }
            }
        }
    };
}
impl_into_float_vec!(f32);
impl_into_float_vec!(f64);

impl IntoElement for Tag {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::At)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_bytes(
            tag,
            vr,
            Arc::new(MemoryBuffer::from(tag_bytes(self).to_vec())),
        )
    }
}

impl IntoElement for Vec<Tag> {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::At)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        let bytes = self.into_iter().flat_map(tag_bytes).collect::<Vec<u8>>();
        DicomElement::new_bytes(tag, vr, Arc::new(MemoryBuffer::from(bytes)))
    }
}

/// AT value bytes in the in-memory representation: group then element, each as a
/// native-order 16-bit unit. That is what the reader produces on every host
/// (`byte_swap_size(AT) == 2`) and what the writer swaps back to the wire, so
/// packing both halves into one native `u32` (which ordered them by host
/// endianness) was wrong on a big-endian host.
fn tag_bytes(tag: Tag) -> [u8; 4] {
    let (group, element) = (tag.group().to_ne_bytes(), tag.element().to_ne_bytes());
    [group[0], group[1], element[0], element[1]]
}

impl IntoElement for NaiveDate {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::Da)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        let text = match vr {
            Vr::Da => crate::model::dicom_datetime::format_da(self),
            Vr::Dt => crate::model::dicom_datetime::format_dt(DtPoint {
                naive: self.and_hms_opt(0, 0, 0).expect("midnight"),
                offset: None,
            }),
            _ => crate::model::dicom_datetime::format_da(self),
        };
        DicomElement::new_str(tag, vr, text)
    }
}

impl IntoElement for NaiveTime {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::Tm)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_str(tag, vr, crate::model::dicom_datetime::format_tm(self))
    }
}

impl IntoElement for DtPoint {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::Dt)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_str(tag, vr, crate::model::dicom_datetime::format_dt(self))
    }
}

impl IntoElement for Vec<u8> {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::Ob)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_bytes(tag, vr, Arc::new(MemoryBuffer::from(self)))
    }
}

impl IntoElement for SharedBuffer {
    fn preferred_vr(&self) -> Option<Vr> {
        Some(Vr::Ob)
    }
    fn into_element(self, tag: Tag, vr: Vr) -> DicomElement {
        DicomElement::new_bytes(tag, vr, self)
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;
    use crate::model::person_name::PersonName;
    use crate::model::transfer_syntax::syntaxes;
    use crate::model::uid::Uid;
    use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

    fn t(i: u16) -> Tag {
        Tag::new(0x0009, i)
    }

    #[test]
    fn every_into_element_impl_produces_an_element() {
        assert_eq!(
            "a".to_string().into_element(t(1), Vr::Lo).string_value(),
            "a"
        );
        let multi = vec!["a".to_string(), "b".to_string()];
        assert_eq!(multi.into_element(t(2), Vr::Lo).string_value(), "a\\b");
        assert_eq!(Uid::parse("1.2.3").preferred_vr(), Some(Vr::Ui));
        assert!(Uid::parse("1.2.3")
            .as_ref()
            .clone()
            .into_element(t(3), Vr::Ui)
            .string_value()
            .contains("1.2.3"));

        let ts = syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone();
        assert_eq!(ts.clone().preferred_vr(), Some(Vr::Ui));
        assert!(ts
            .into_element(t(4), Vr::Ui)
            .string_value()
            .contains("1.2.840.10008.1.2.1"));

        let person = PersonName::parse("Doe^John");
        assert_eq!(person.preferred_vr(), Some(Vr::Pn));
        assert!(person
            .clone()
            .into_element(t(5), Vr::Pn)
            .string_value()
            .contains("Doe"));

        let date = NaiveDate::from_ymd_opt(2024, 3, 5).unwrap();
        assert_eq!(date.preferred_vr(), Some(Vr::Da));
        assert_eq!(date.into_element(t(6), Vr::Da).string_value(), "20240305");
        assert!(date
            .into_element(t(7), Vr::Dt)
            .string_value()
            .starts_with("20240305"));
        let time = NaiveTime::from_hms_opt(10, 30, 15).unwrap();
        assert_eq!(time.preferred_vr(), Some(Vr::Tm));
        assert_eq!(time.into_element(t(8), Vr::Tm).string_value(), "103015");
        let point = DtPoint {
            naive: NaiveDateTime::new(date, time),
            offset: None,
        };
        assert_eq!(point.preferred_vr(), Some(Vr::Dt));
        assert!(point
            .into_element(t(9), Vr::Dt)
            .string_value()
            .starts_with("20240305"));

        assert_eq!(Vec::<u8>::new().preferred_vr(), Some(Vr::Ob));
        assert_eq!(
            vec![1u8, 2]
                .into_element(t(10), Vr::Ob)
                .value()
                .as_buffer()
                .unwrap()
                .size(),
            2
        );
        let shared: SharedBuffer = Arc::new(MemoryBuffer::from(vec![3u8]));
        assert_eq!(shared.preferred_vr(), Some(Vr::Ob));
        assert_eq!(
            shared
                .into_element(t(11), Vr::Ob)
                .value()
                .as_buffer()
                .unwrap()
                .size(),
            1
        );

        // reading a UID back through FromElement
        let element = DicomElement::new_str(t(12), Vr::Ui, "1.2.840.10008.1.2.1");
        let uid = <Uid as FromElement>::from_element(&element, None).unwrap();
        assert_eq!(uid.value(), "1.2.840.10008.1.2.1");
    }

    #[test]
    fn at_and_multi_valued_numerics_convert_both_ways() {
        use crate::model::dataset::Dataset;

        // AT: single value through the dictionary VR (FrameIncrementPointer, AT)
        let mut ds = Dataset::new();
        ds.insert_value(Tag::FRAME_INCREMENT_POINTER, Tag::new(0x0018, 0x1063));
        assert_eq!(
            ds.get_element(Tag::FRAME_INCREMENT_POINTER).unwrap().vr(),
            Vr::At
        );
        assert_eq!(
            ds.get::<Tag>(Tag::FRAME_INCREMENT_POINTER).unwrap(),
            Tag::new(0x0018, 0x1063)
        );

        // AT multi-value
        let pointers = vec![Tag::new(0x0018, 0x1063), Tag::new(0x0028, 0x0009)];
        ds.insert_value(Tag::FRAME_INCREMENT_POINTER, pointers.clone());
        assert_eq!(
            ds.get::<Vec<Tag>>(Tag::FRAME_INCREMENT_POINTER).unwrap(),
            pointers
        );

        // numeric vectors: US/SL byte units and a DS list
        ds.insert_value_with_vr(Tag::new(0x7777, 0x0001), Vr::Us, vec![1u16, 2, 3]);
        assert_eq!(
            ds.get::<Vec<u16>>(Tag::new(0x7777, 0x0001)).unwrap(),
            vec![1, 2, 3]
        );
        ds.insert_value_with_vr(Tag::new(0x7777, 0x0002), Vr::Sl, vec![-1i32, 2_000_000]);
        assert_eq!(
            ds.get::<Vec<i32>>(Tag::new(0x7777, 0x0002)).unwrap(),
            vec![-1, 2_000_000]
        );
        ds.insert_value(Tag::PIXEL_SPACING, vec![0.5f64, 0.75]);
        assert_eq!(
            ds.get_element(Tag::PIXEL_SPACING).unwrap().string_value(),
            "0.5\\0.75"
        );
        assert_eq!(
            ds.get::<Vec<f64>>(Tag::PIXEL_SPACING).unwrap(),
            vec![0.5, 0.75]
        );
    }
}

#[cfg(test)]
mod cm_regression {
    use super::*;
    use crate::model::buffer::MemoryBuffer;
    use crate::model::tag::Tag;
    use std::sync::Arc;

    fn bytes(vr: Vr, b: &[u8]) -> DicomElement {
        DicomElement::new_bytes(
            Tag::new(0x7777, 0x0001),
            vr,
            Arc::new(MemoryBuffer::from(b.to_vec())),
        )
    }

    #[test]
    fn cm02_unsigned_widening_zero_extends() {
        let us = bytes(Vr::Us, &[0xFF, 0xFF]);
        assert_eq!(us.get::<i64>(None).unwrap(), 65535, "US 65535 -> i64");
        assert_eq!(us.get::<i32>(None).unwrap(), 65535, "US 65535 -> i32");
        assert_eq!(us.get::<u16>(None).unwrap(), 65535);
        let ul = bytes(Vr::Ul, &[0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(ul.get::<i64>(None).unwrap(), 4294967295, "UL -> i64");
        let ss = bytes(Vr::Ss, &[0xFF, 0xFF]);
        assert_eq!(ss.get::<i32>(None).unwrap(), -1, "SS still sign-extends");
        assert_eq!(ss.get::<i64>(None).unwrap(), -1);
    }

    #[test]
    fn cm03_empty_binary_vec_is_empty() {
        let empty = DicomElement::new_empty(Tag::new(0x7777, 0x0002), Vr::Us);
        assert!(empty.get::<Vec<u16>>(None).unwrap().is_empty());
    }

    #[test]
    fn coverage_extra_conversion_branches() {
        use crate::model::buffer::EmptyBuffer;

        // count() for a binary VR with unit_size 0 (SQ) is zero.
        let sq = DicomElement {
            tag: Tag::new(0x7777, 0x0100),
            vr: Vr::Sq,
            value: ElementValue::Bytes(EmptyBuffer::shared()),
        };
        assert_eq!(sq.count(), 0);

        // string_parts over non-UTF-8 bytes yields no parts.
        let bad = DicomElement::new_bytes(
            Tag::new(0x7777, 0x0101),
            Vr::Lo,
            Arc::new(MemoryBuffer::from(vec![0xFFu8, 0xFE])),
        );
        assert!(bad.string_parts().is_empty());

        // A non-UTF-8 byte-backed multi-value string cannot be split as text, so
        // `count` falls back to counting raw `\` separators.
        let non_utf8_multi = DicomElement::new_bytes(
            Tag::new(0x7777, 0x0104),
            Vr::Lo,
            Arc::new(MemoryBuffer::from(vec![0xFFu8, b'\\', 0xFE, b'\\', 0xFD])),
        );
        assert_eq!(non_utf8_multi.count(), 3);

        // FromHostBytes::from_host reads a native-width host-order unit.
        assert_eq!(
            <u16 as FromHostBytes>::from_host(&0x1234u16.to_ne_bytes()),
            0x1234u16
        );
        assert_eq!(<u32 as FromHostBytes>::from_host(&1u32.to_ne_bytes()), 1u32);

        // a numeric VR holding text falls through to the text parse branch.
        let numeric_text = DicomElement {
            tag: Tag::new(0x7777, 0x0102),
            vr: Vr::Us,
            value: ElementValue::Str("5".into()),
        };
        assert_eq!(numeric_text.get::<u16>(None).unwrap(), 5);

        // f64 over an unexpected binary VR uses the catch-all unit read.
        let at = DicomElement::new_bytes(
            Tag::new(0x7777, 0x0103),
            Vr::At,
            Arc::new(MemoryBuffer::from(vec![0u8; 4])),
        );
        assert!(at.get::<f64>(None).is_ok());
        // f64 over an ordinary string VR parses as text.
        let text = DicomElement::new_str(Tag::new(0x7777, 0x0104), Vr::Lo, "1.5");
        assert_eq!(text.get::<f64>(None).unwrap(), 1.5);

        // Arc<Uid> conversion.
        let uid_elem = DicomElement::new_str(Tag::new(0x7777, 0x0105), Vr::Ui, "1.2.3");
        let arc_uid = <Arc<Uid> as FromElement>::from_element(&uid_elem, None).unwrap();
        assert_eq!(arc_uid.value(), "1.2.3");

        // Tag conversion rejects a non-AT VR and a text value under AT.
        let wrong_vr = DicomElement::new_bytes(
            Tag::new(0x7777, 0x0106),
            Vr::Us,
            Arc::new(MemoryBuffer::from(vec![0u8; 4])),
        );
        assert!(<Tag as FromElement>::from_element(&wrong_vr, None).is_err());
        let text_at = DicomElement {
            tag: Tag::new(0x7777, 0x0107),
            vr: Vr::At,
            value: ElementValue::Str("00100010".into()),
        };
        assert!(<Tag as FromElement>::from_element(&text_at, None).is_err());

        // Vec<T> from an empty string is an empty vector.
        let empty = DicomElement::new_str(Tag::new(0x7777, 0x0108), Vr::Lo, "");
        assert!(empty.get::<Vec<u16>>(None).unwrap().is_empty());
    }

    #[test]
    fn binary_bytes_are_not_split_as_multi_value_strings() {
        // A binary VR is not backslash-separated text: a 0x5C byte must not
        // create a second indexed value.
        let ob = DicomElement::new_bytes(
            Tag::new(0x7777, 0x0200),
            Vr::Ob,
            Arc::new(MemoryBuffer::from(vec![b'A', b'\\', b'B'])),
        );
        assert_eq!(ob.get::<String>(Some(0)).unwrap(), "A\\B");
        assert!(ob.get::<String>(Some(1)).is_err());
    }

    #[test]
    fn shared_buffer_rejects_string_vrs() {
        // A string VR must not be handed out as raw UTF-8 bytes through
        // get::<SharedBuffer> — that bypasses the Specific Character Set.
        let pn = DicomElement::new_str(Tag::PATIENT_NAME, Vr::Pn, "Doe^John");
        assert!(pn.get::<SharedBuffer>(None).is_err());
        // a binary VR is still byte-backed and works
        let us = DicomElement::new_bytes(
            Tag::new(0x7777, 0x0109),
            Vr::Us,
            Arc::new(MemoryBuffer::from(vec![1u8, 0])),
        );
        assert!(us.get::<SharedBuffer>(None).is_ok());
    }

    #[test]
    fn cm08_byte_backed_string_count_and_parts() {
        let multi = bytes(Vr::Lo, b"A\\B\\C");
        assert_eq!(multi.count(), 3);
        assert_eq!(multi.string_parts(), vec!["A", "B", "C"]);
        let single = bytes(Vr::Lt, b"a\\b");
        assert_eq!(single.count(), 1);
        assert_eq!(single.string_parts(), vec!["a\\b"]);
        assert!(bytes(Vr::Us, &[1, 0]).string_parts().is_empty());
    }

    #[test]
    fn cma02_byte_backed_string_vr_reads_as_text_numbers() {
        // A byte-backed IS/DS value is text, not a binary unit stream.
        assert_eq!(bytes(Vr::Is, b"42").get::<i32>(None).unwrap(), 42);
        assert_eq!(bytes(Vr::Ds, b"1.5").get::<f64>(None).unwrap(), 1.5);
        assert_eq!(bytes(Vr::Ds, b"1.5").get::<i32>(None).unwrap(), 1);
        // Binary VRs still read as little-endian units.
        assert_eq!(bytes(Vr::Us, &[0x2C, 0x01]).get::<u16>(None).unwrap(), 300);
    }

    #[test]
    fn cma06_text_and_byte_backed_strings_are_content_equal() {
        let text = DicomElement::new_str(Tag::new(0x7777, 0x0001), Vr::Lo, "ABC");
        let raw = bytes(Vr::Lo, b"ABC");
        assert_eq!(text, raw, "same content, different backend");
        assert!(values_equal(Vr::Lo, text.value(), raw.value()));
        // Non-string VRs keep representation-sensitive semantics.
        let one = ElementValue::Str("1".into());
        let binary = ElementValue::Bytes(Arc::new(MemoryBuffer::from(vec![1u8, 0])));
        assert!(!values_equal(Vr::Us, &one, &binary));
    }
}

#[cfg(test)]
mod review_fix_tests {
    use super::*;
    use crate::model::dataset::Dataset;

    /// REGRESSION: OF (Other Float, a 32-bit float array) was read through the
    /// `f64` catch-all as a widened integer bit pattern, and a float written to
    /// an OF/OD attribute silently became DS text. Both are now numeric.
    #[test]
    fn of_reads_as_float_and_float_vr_resolution() {
        let of = DicomElement::new_bytes(
            Tag::FLOAT_PIXEL_DATA,
            Vr::Of,
            Arc::new(MemoryBuffer::from(1.5f32.to_ne_bytes().to_vec())),
        );
        assert_eq!(of.first::<f32>().unwrap(), 1.5);
        assert_eq!(of.first::<f64>().unwrap(), 1.5);

        let mut ds = Dataset::new();
        ds.insert_value(Tag::FLOAT_PIXEL_DATA, 1.5f64);
        let el = ds.get_element(Tag::FLOAT_PIXEL_DATA).unwrap();
        assert_eq!(el.vr(), Vr::Of, "float into OF must stay binary OF");
        assert_eq!(el.first::<f32>().unwrap(), 1.5);

        ds.insert_value(Tag::B1RMS, 45i32);
        let el = ds.get_element(Tag::B1RMS).unwrap();
        assert_eq!(el.vr(), Vr::Fl, "integer into FL must stay binary FL");
        assert_eq!(el.first::<f32>().unwrap(), 45.0);
    }
}
