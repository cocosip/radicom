//! Character set handling (ENC-01..04).
//!
//! Maps Specific Character Set terms to encodings, handles ISO 2022
//! escape-sequence switching on decode, and mixed-repertoire encoding
//! with escape injection on encode.
//!
//! Known limit: ISO 2022 IR 159 (JIS X 0212, `ESC $ (D`) has no encoding table
//! in `encoding_rs`. Its bytes decode to replacement characters (`U+FFFD`)
//! rather than being silently mis-decoded as ASCII.
//!
//! Decoding is deliberately lenient: `ISO_IR 13` / `ISO 2022 IR 13` decode
//! through `encoding_rs`'s Shift_JIS so real-world files that put JIS X 0208
//! characters under the IR 13 term still read back, and `ISO_IR 149` (never a
//! Defined Term: PS3.3 Table C.12-4 only has `ISO 2022 IR 149`) still maps to
//! EUC-KR for the same reason. Writing is strict instead: ISO-IR 13 output is
//! limited to JIS X 0201 bytes, and ISO_IR 100 / 148 never emit the Windows
//! code-page bytes outside ISO-8859-1 / ISO-8859-9. ISO 2022 IR 58 permits
//! only GB 2312 assignments, even though its decoder accepts GBK extensions.

use crate::error::{DataError, Error};
use crate::model::vr::Vr;
use encoding_rs::Encoding;
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::RwLock;

/// The built-in term → encoding table. ISO 2022 extended
/// terms decode their base encoding; escape switching is handled by
/// [`decode_multi_charset`].
static BUILTINS: &[(&str, &str)] = &[
    ("ISO_IR 6", "ASCII"),
    ("ISO_IR 13", "Shift_JIS"),
    ("ISO_IR 100", "iso-8859-1"),
    ("ISO_IR 101", "iso-8859-2"),
    ("ISO_IR 109", "iso-8859-3"),
    ("ISO_IR 110", "iso-8859-4"),
    ("ISO_IR 126", "iso-8859-7"),
    ("ISO_IR 127", "iso-8859-6"),
    ("ISO_IR 138", "iso-8859-8"),
    ("ISO_IR 144", "iso-8859-5"),
    ("ISO_IR 148", "iso-8859-9"),
    ("ISO_IR 203", "iso-8859-15"),
    ("ISO_IR 166", "windows-874"),
    ("ISO_IR 192", "UTF-8"),
    ("GBK", "GBK"),
    ("GB18030", "gb18030"),
    ("ISO 2022 IR 6", "ASCII"),
    ("ISO 2022 IR 13", "Shift_JIS"),
    ("ISO 2022 IR 58", "gb2312"),
    ("ISO 2022 IR 87", "ISO-2022-JP"),
    ("ISO 2022 IR 100", "iso-8859-1"),
    ("ISO 2022 IR 101", "iso-8859-2"),
    ("ISO 2022 IR 109", "iso-8859-3"),
    ("ISO 2022 IR 110", "iso-8859-4"),
    ("ISO 2022 IR 126", "iso-8859-7"),
    ("ISO 2022 IR 127", "iso-8859-6"),
    ("ISO 2022 IR 138", "iso-8859-8"),
    ("ISO 2022 IR 144", "iso-8859-5"),
    ("ISO 2022 IR 148", "iso-8859-9"),
    ("ISO 2022 IR 203", "iso-8859-15"),
    ("ISO 2022 IR 149", "EUC-KR"),
    // JIS X 0212 has no `encoding_rs` table; this base only applies when the
    // term governs untagged bytes (the `ESC $ (D` escape decodes to U+FFFD).
    ("ISO 2022 IR 159", "ISO-2022-JP"),
    ("ISO 2022 IR 166", "windows-874"),
];

/// Terms accepted only for lenient decoding, never as Defined Terms. `ISO_IR 149`
/// is not in PS3.3 Table C.12-3/C.12-4 (only the `ISO 2022` form is), but older
/// files use it, so it keeps the same EUC-KR mapping on read.
const LENIENT_TERMS: &[(&str, &str)] = &[("ISO_IR 149", "EUC-KR"), ("ISO 2022 GBK", "GBK")];

static REGISTRY: Lazy<RwLock<HashMap<String, &'static Encoding>>> = Lazy::new(|| {
    let mut m = HashMap::new();
    for (term, enc) in BUILTINS.iter().chain(LENIENT_TERMS) {
        if let Some(e) = Encoding::for_label(enc.as_bytes()) {
            m.insert(normalize_term(term), e);
        }
    }
    RwLock::new(m)
});

/// Term matching is case/space/punctuation tolerant: `iso-ir 192`,
/// `ISO_IR192` and `ISO IR 192` all hit (ENC-01 tolerance).
fn normalize_term(term: &str) -> String {
    // The filtered result is never longer than its input, so one allocation of
    // the upper bound replaces the collect's growth reallocations.
    let mut out = String::with_capacity(term.len());
    out.extend(
        term.chars()
            .filter(|c| !matches!(c, ' ' | '-' | '_'))
            .map(|c| c.to_ascii_uppercase()),
    );
    out
}

/// Calls `f` with the normalized term, using a small stack buffer for the
/// common short ASCII case so a charset switch does not allocate (review).
fn with_normalized_term<R>(term: &str, f: impl FnOnce(&str) -> R) -> R {
    let mut buffer = [0u8; 32];
    let mut len = 0usize;
    for c in term.chars() {
        if matches!(c, ' ' | '-' | '_') {
            continue;
        }
        if !c.is_ascii() || len == buffer.len() {
            return f(&normalize_term(term));
        }
        buffer[len] = c.to_ascii_uppercase() as u8;
        len += 1;
    }
    f(std::str::from_utf8(&buffer[..len]).expect("normalized ASCII"))
}

/// Registers or remaps a character set term (ENC-04 extension point).
pub fn register_charset(term: &str, encoding_name: &str) -> Result<(), Error> {
    let enc = Encoding::for_label(encoding_name.as_bytes()).ok_or_else(|| {
        Error::Data(DataError::Other {
            message: format!("unknown encoding \"{encoding_name}\""),
        })
    })?;
    REGISTRY
        .write()
        .expect("registry lock")
        .insert(normalize_term(term), enc);
    tracing::debug!(
        target: crate::logging::targets::ENCODING,
        term,
        encoding_name,
        "character set registered"
    );
    Ok(())
}

/// Resolves a Specific Character Set term to an encoding; unknown terms fall
/// back to windows-1252 (encoding_rs's ASCII superset) so decoding never fails.
///
/// The returned `encoding_rs` value is the WHATWG encoding, not necessarily the
/// exact DICOM repertoire: `ISO_IR 100` and `ISO_IR 148` resolve to the
/// windows-1252 / windows-1254 supersets because `encoding_rs` aliases
/// ISO-8859-1 and ISO-8859-9 there. Calling `.encode()` directly on the result
/// can therefore produce bytes outside the declared DICOM term (for example
/// `€` -> `0x80` for `ISO_IR 100`). Decoding with it is intentionally lenient;
/// the DICOM writer and [`encode_multi_charset_with`] pin the ISO repertoire
/// when encoding.
///
/// The fallback is deliberate and is not logged; [`is_known_charset`] lets a
/// caller that cares detect and report it.
///
/// ponytail: every call takes the registry read lock. Parsing only pays this on
/// a charset switch (the builder caches), so the cost is confined to the write
/// path; a thread-local term→encoding cache would remove it if that ever shows up
/// in a profile (review). The normalized term no longer allocates for short
/// ASCII labels.
pub fn charset_encoding(term: &str) -> &'static Encoding {
    ensure_registry();
    with_normalized_term(term, |key| {
        REGISTRY
            .read()
            .expect("registry lock")
            .get(key)
            .copied()
            .unwrap_or(encoding_rs::WINDOWS_1252)
    })
}

/// True when the term is a known charset (used to decide whether to warn).
pub fn is_known_charset(term: &str) -> bool {
    ensure_registry();
    with_normalized_term(term, |key| {
        REGISTRY.read().expect("registry lock").contains_key(key)
    })
}

/// True when `term` is one of the PS3.3 C.12.1.1.2 Defined Terms, matched exactly
/// after trimming surrounding spaces. Unlike [`is_known_charset`] (which
/// tolerates case/punctuation variants for lenient decoding), `iso_ir 100`,
/// `ISO IR 100` and `ISO_IR100` are not defined terms and must be rejected by
/// validation.
pub fn is_defined_charset_term(term: &str) -> bool {
    let term = term.trim();
    BUILTINS.iter().any(|(defined, _)| *defined == term)
}

/// Include tolerant spellings since they select the same escapes on write.
pub(crate) fn is_code_extension_term(term: &str) -> bool {
    with_normalized_term(term, |key| key.starts_with("ISO2022"))
}

fn ensure_registry() {
    Lazy::force(&REGISTRY);
}

/// Reverse lookup: encoding → DICOM term (for writing SpecificCharacterSet,
/// ENC-04). Returns the single-byte/Unicode term, not the ISO 2022 variant.
///
/// `encoding_rs` maps both the `ASCII` and `windows-1252` labels to
/// `WINDOWS_1252`, so the bare-ASCII row is skipped: reporting `ISO_IR 6` for
/// a decoder that accepts the full Latin-1 range would misdescribe the bytes
/// (CORE-24). `ISO_IR 100` is the correct term for that encoding.
pub fn charset_for_encoding(encoding: &'static Encoding) -> Option<&'static str> {
    BUILTINS
        .iter()
        .filter(|(term, enc)| !term.starts_with("ISO 2022") && *enc != "ASCII")
        .find(|(_, enc)| Encoding::for_label(enc.as_bytes()) == Some(encoding))
        .map(|(term, _)| *term)
}

// -- decoding (ENC-02) ------------------------------------------------------

/// Length of a double-byte character led by `b` in `enc_name`, when `b` is a
/// valid lead byte and a trail byte follows. Used only to stop the raw-byte PN
/// delimiter scan from landing inside a DBCS character (IO-06).
fn dbcs_pair_len(enc_name: &str, b: u8, next: Option<u8>) -> Option<usize> {
    let next = next?;
    match enc_name {
        // GBK (the WHATWG alias that `GBK`/`gb2312` both resolve to): lead
        // 0x81-0xFE, trail 0x40-0xFE (0x5E is a legal trail).
        "GBK" => (0x81..=0xFE).contains(&b).then_some(2),
        // GB18030 is GBK plus four-byte sequences (lead 0x81-0xFE, second
        // 0x30-0x39); a two-byte character's trail may also be 0x5E.
        "gb18030" => {
            if (0x81..=0xFE).contains(&b) {
                if (0x30..=0x39).contains(&next) {
                    Some(4)
                } else {
                    Some(2)
                }
            } else {
                None
            }
        }
        // Shift_JIS: lead 0x81-0x9F / 0xE0-0xFC, trail 0x40-0xFC.
        "Shift_JIS" => ((0x81..=0x9F).contains(&b) || (0xE0..=0xFC).contains(&b)).then_some(2),
        // EUC-KR: lead/trail 0xA1-0xFE (no 0x5E trail, but keep pairs consistent).
        "EUC-KR" => (0xA1..=0xFE).contains(&b).then_some(2),
        _ => None,
    }
}

/// Decodes a possibly multi-charset string: splits at ESC (0x1B) boundaries
/// and maps known ISO 2022 sequences to their encoding; resets to the first
/// charset at any control character other than ESC (PS3.5 §6.1.2.5.3), at the
/// multi-value separator `\`, and at `^`/`=` for PN.
///
/// `first` is the encoding from SpecificCharacterSet; `pn` selects the PN
/// reset positions.
pub fn decode_multi_charset(bytes: &[u8], first: &'static Encoding, pn: bool) -> String {
    decode_multi_charset_impl(bytes, first, pn, true)
}

/// Decodes a value with the reset rules of `vr`: only multi-valued VRs reset
/// at the `\` delimiter, and only PN also resets at `^`/`=`. Single-valued
/// text VRs (LT/ST/UT) treat a literal backslash as ordinary text.
pub fn decode_multi_charset_for_vr(bytes: &[u8], first: &'static Encoding, vr: Vr) -> String {
    decode_multi_charset_impl(bytes, first, vr == Vr::Pn, vr.is_multi_value())
}

fn decode_multi_charset_impl(
    bytes: &[u8],
    first: &'static Encoding,
    pn: bool,
    reset_backslash: bool,
) -> String {
    // Pure 7-bit ASCII decodes to itself in every DICOM character set — ASCII is
    // invariant everywhere these tables reach — so skip the segment scan and the
    // per-segment decoder calls. The 0x1B check
    // matters: an ISO 2022 escape designator is itself 7-bit, so a run full of
    // them must still go through the stateful path.
    if bytes.iter().all(|b| *b < 0x80 && *b != 0x1B) {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    // ISO 2022 Japanese: the multibyte (JIS X 0208) designators only decode
    // correctly when their ESC prefixes reach the decoder (encoding_rs's
    // ISO-2022-JP is stateful). Stripping the escapes and decoding the bare JIS
    // bytes would yield ASCII garbage, so hand the whole run to the stateful
    // decoder, which handles the ESC $"B"/$@/$(B/(J/(I switches itself. A run
    // that designates another graphic set (ESC - A for ISO 2022 IR 100,...)
    // cannot go to that decoder: it does not know the designator and would
    // decode the alternate's bytes as replacement characters, so those runs take
    // the per-segment path like every other multi-charset value.
    if first.name() == "ISO-2022-JP" && jis_decoder_handles_designators(bytes) {
        let (text, _, _) = first.decode(bytes);
        return text.into_owned();
    }
    fn flush(
        out: &mut String,
        bytes: &[u8],
        range: std::ops::Range<usize>,
        enc: &'static Encoding,
        korean: bool,
        katakana: bool,
        designator: Option<&[u8]>,
    ) {
        if range.start >= range.end {
            return;
        }
        let slice = &bytes[range];
        // ISO-2022-JP is a stateful decoder: it only decodes JIS X 0208 bytes
        // correctly when the ESC designator that selected them is part of the
        // input. Replay it, or the bare bytes decode as ASCII garbage
        // (CORE-26).
        if enc.name() == "ISO-2022-JP" {
            let mut input = Vec::with_capacity(slice.len() + 4);
            if let Some(designator) = designator {
                input.extend_from_slice(designator);
            }
            input.extend_from_slice(slice);
            out.push_str(&enc.decode(&input).0);
            return;
        }
        // GB 2312 and GBK share all but two assigned code points. Only
        // correct these under an explicit IR 58 designation; GBK keeps its
        // own punctuation, and existing GBK extensions still decode.
        if designator == Some(b"\x1B$)A") {
            out.extend(enc.decode(slice).0.chars().map(|c| match c {
                '\u{00B7}' => '\u{30FB}',
                '\u{2014}' => '\u{2015}',
                c => c,
            }));
            return;
        }
        // ISO 2022 IR 13: ESC (I / ESC) I put JIS X 0201 katakana in G0/G1.
        // The 7-bit GL codes 0x21-0x5F are the half-width katakana (63 positions,
        // Shift_JIS 0xA1-0xDF); Shift_JIS decodes them from that 8-bit form.
        //
        // Only a pure 7-bit run may be shifted: a byte with the high bit set
        // means the producer used the 8-bit form (G1 invoked by the high bit),
        // where a 0x21-0x7E byte can be the trail of a double-byte character
        // (real files mix JIS X 0208 bytes under this designator). Shifting
        // those corrupted them and broke write → parse → write stability.
        if katakana && !slice.iter().any(|b| *b >= 0x80) {
            let shifted: Vec<u8> = slice
                .iter()
                .map(|b| {
                    if (0x21..=0x5F).contains(b) {
                        b + 0x80
                    } else {
                        *b
                    }
                })
                .collect();
            out.push_str(&enc.decode(&shifted).0);
            return;
        }
        // ISO 2022 IR 149: 7-bit double bytes (the GL graphics 0x21-0x7E) after
        // `ESC $) C` must be shifted to their EUC-KR 8-bit form. Bytes already
        // in 8-bit form (mixed encodings) pass through unchanged, and spaces or
        // controls are never shifted (bit 7 applies to graphic bytes only).
        if korean && !slice.iter().any(|b| *b >= 0x80) {
            let shifted: Vec<u8> = slice
                .iter()
                .map(|b| {
                    if (0x21..=0x7E).contains(b) {
                        b + 0x80
                    } else {
                        *b
                    }
                })
                .collect();
            out.push_str(&enc.decode(&shifted).0);
        } else {
            out.push_str(&enc.decode(slice).0);
        }
    }
    let mut out = String::with_capacity(bytes.len());
    let mut current = first;
    let mut korean = false;
    let mut katakana = false;
    let mut designator: Option<&[u8]> = None;
    let mut segment_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1B {
            if let Some(len) = escape_sequence_len(bytes, i) {
                flush(
                    &mut out,
                    bytes,
                    segment_start..i,
                    current,
                    korean,
                    katakana,
                    designator,
                );
                let sequence = &bytes[i..i + len];
                korean = sequence == [0x1B, 0x24, 0x29, 0x43];
                katakana = sequence == [0x1B, 0x28, 0x49] || sequence == [0x1B, 0x29, 0x49];
                designator = Some(sequence);
                if let Some(enc) = encoding_for_escape(sequence) {
                    current = enc;
                }
                segment_start = i + len;
                i += len;
                continue;
            }
        }
        // JIS graphic characters are byte pairs; their second byte may be a PN delimiter.
        if current.name() == "ISO-2022-JP"
            && (0x21..=0x7e).contains(&b)
            && bytes
                .get(i + 1)
                .is_some_and(|trail| (0x21..=0x7e).contains(trail))
        {
            i += 2;
            continue;
        }
        // IO-06: other DBCS encodings also use byte pairs, and their trail byte
        // may be 0x5E ('^') — GBK/GB18030 and Shift_JIS both allow it. Advancing
        // past the pair keeps a trail byte from being mistaken for a PN delimiter.
        if let Some(pair) = dbcs_pair_len(current.name(), b, bytes.get(i + 1).copied()) {
            i = (i + pair).min(bytes.len());
            continue;
        }
        // PS3.5 §6.1.2.5.3: the value-1 character set is active before any
        // control character other than ESC and before the value/PN delimiters.
        let reset = (b < 0x20 && b != 0x1B)
            || b == 0x7F
            || (reset_backslash && b == b'\\')
            || (pn && (b == b'^' || b == b'='));
        if reset {
            flush(
                &mut out,
                bytes,
                segment_start..i,
                current,
                korean,
                katakana,
                designator,
            );
            segment_start = i;
            current = first;
            korean = false;
            katakana = false;
            designator = None;
        }
        i += 1;
    }
    flush(
        &mut out,
        bytes,
        segment_start..bytes.len(),
        current,
        korean,
        katakana,
        designator,
    );
    out
}

/// Whether every ISO 2022 designator in `bytes` is one the stateful
/// ISO-2022-JP decoder handles by itself (ESC (B/(J/(I, ESC $ @/B/(D).
///
/// A run that designates another graphic set (ESC - A for ISO 2022 IR 100, ESC
/// $) C for IR 149,...) must go through the per-segment path instead.
fn jis_decoder_handles_designators(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1B {
            i += 1;
            continue;
        }
        let Some(len) = escape_sequence_len(bytes, i) else {
            return false;
        };
        let sequence = &bytes[i..i + len];
        let jis = sequence == &b"\x1B(B"[..]
            || sequence == &b"\x1B(J"[..]
            || sequence == &b"\x1B(I"[..]
            || sequence == &b"\x1B$@"[..]
            || sequence == &b"\x1B$B"[..]
            || sequence == &b"\x1B$(D"[..];
        if !jis {
            return false;
        }
        i += len;
    }
    true
}

/// Length of a recognizable ISO 2022 escape sequence at `bytes[i]` (0x1B),
/// or `None` when the bytes do not form a known designator.
fn escape_sequence_len(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = &bytes[i..];
    match rest.first()? {
        0x1B => {}
        _ => return None,
    }
    match rest.get(1)? {
        // 4-byte multibyte designators: ESC $ (X, ESC $) X
        b'$' => match rest.get(2) {
            Some(b'(') | Some(b')') => {
                if rest.len() >= 4 {
                    Some(4)
                } else {
                    None
                }
            }
            _ => {
                if rest.len() >= 3 {
                    Some(3)
                } else {
                    None
                }
            }
        },
        // 3-byte designators: ESC (X, ESC) X, ESC - X
        b'(' | b')' | b'-' => {
            if rest.len() >= 3 {
                Some(3)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Maps an ISO 2022 designator to its encoding (spec mapping table).
fn encoding_for_escape(seq: &[u8]) -> Option<&'static Encoding> {
    if seq.first() != Some(&0x1B) {
        return None;
    }
    // match the designator bytes directly: every arm is ASCII, so building a
    // String here (once per escape sequence inside the per-value decode loop)
    // was pure allocation
    let label = match &seq[1..] {
        b"(B" => "ASCII",
        b"(J" => "Shift_JIS",           // JIS X 0201 romaji
        b"(I" | b")I" => "Shift_JIS",   // JIS X 0201 katakana (G0 / G1)
        b"-A" => "iso-8859-1",          // Latin 1 (ISO 2022 IR 100)
        b"-B" => "iso-8859-2",          // Latin 2 (ISO 2022 IR 101)
        b"-C" => "iso-8859-3",          // Latin 3 (ISO 2022 IR 109)
        b"-D" => "iso-8859-4",          // Latin 4 (ISO 2022 IR 110)
        b"-F" => "iso-8859-7",          // Greek (ISO 2022 IR 126)
        b"-G" => "iso-8859-6",          // Arabic (ISO 2022 IR 127)
        b"-H" => "iso-8859-8",          // Hebrew (ISO 2022 IR 138)
        b"-L" => "iso-8859-5",          // Cyrillic (ISO 2022 IR 144)
        b"-M" => "iso-8859-9",          // Latin 5 (ISO 2022 IR 148)
        b"-b" => "iso-8859-15",         // Latin 9 (ISO 2022 IR 203)
        b"-T" => "windows-874",         // Thai (ISO 2022 IR 166)
        b"$B" | b"$@" => "ISO-2022-JP", // JIS X 0208
        // ISO 2022 IR 159 designates JIS X 0212, which `encoding_rs` has no
        // table for. Decode its bytes as replacement characters instead of
        // letting the stateful JIS decoder pass the escape through and turn
        // them into ASCII punctuation.
        b"$(D" => return Some(encoding_rs::REPLACEMENT),
        b"$)A" => "gb2312", // GB 2312 (ISO 2022 IR 58)
        b"$)C" => "EUC-KR", // KS X 1001 (ISO 2022 IR 149)
        _ => return None,
    };
    Encoding::for_label(label.as_bytes())
}

// -- encoding (ENC-03) -------------------------------------------------------

/// Prefers one repertoire per segment. If none fits, switch between the
/// declared repertoires within the segment, replacing only unencodable text.
pub fn encode_multi_charset(
    text: &str,
    first: &'static Encoding,
    alternates: &[&'static Encoding],
    pn: bool,
) -> Vec<u8> {
    encode_multi_charset_with(text, first, alternates, pn, None)
}

/// The ISO 2022 designation that a declared charset term requires before its
/// (8-bit) characters (PS3.5 §6.1.2.5.3). `None` for the default repertoire
/// and for stateful ISO-2022-JP, whose encoder emits its own escapes.
pub fn iso2022_designator_for_term(term: &str) -> Option<&'static [u8]> {
    // `with_normalized_term` keeps the common short ASCII term on the stack;
    // this runs once per dataset level in both the measure and write passes.
    with_normalized_term(term, |normalized| -> Option<&'static [u8]> {
        match normalized {
            "ISO2022IR58" => Some(b"\x1B$)A"),
            "ISO2022IR149" => Some(b"\x1B$)C"),
            "ISO2022IR13" => Some(b"\x1B)I"),
            "ISO2022IR100" => Some(b"\x1B-A"),
            "ISO2022IR101" => Some(b"\x1B-B"),
            "ISO2022IR109" => Some(b"\x1B-C"),
            "ISO2022IR110" => Some(b"\x1B-D"),
            "ISO2022IR126" => Some(b"\x1B-F"),
            "ISO2022IR127" => Some(b"\x1B-G"),
            "ISO2022IR138" => Some(b"\x1B-H"),
            "ISO2022IR144" => Some(b"\x1B-L"),
            "ISO2022IR148" => Some(b"\x1B-M"),
            "ISO2022IR203" => Some(b"\x1B-b"),
            "ISO2022IR166" => Some(b"\x1B-T"),
            _ => None,
        }
    })
}

/// True for the `ISO_IR 13` / `ISO 2022 IR 13` Defined Terms (PS3.3 Table
/// C.12-2/C.12-3). IR 13 is the single-byte JIS X 0201 repertoire; Shift_JIS is
/// only the lenient decode mapping, so writing these terms must not emit JIS
/// X 0208 double-byte characters. A parse-time Shift_JIS fallback is not a
/// declared IR 13 term and keeps double-byte encoding.
pub(crate) fn is_jis_x_0201_term(term: &str) -> bool {
    matches!(normalize_term(term).as_str(), "ISOIR13" | "ISO2022IR13")
}

/// Encodes like [`encode_multi_charset`], additionally emitting
/// `first_designator` before every non-ASCII run.
///
/// PS3.5 §6.1.2.5.3 requires the designation to be (re)established after each
/// PN/text/control delimiter, so this splits at the same reset positions as the
/// fallback path and writes the ASCII prefix of a segment before the
/// designator. `first_designator` comes from the declared
/// SpecificCharacterSet term ([`iso2022_designator_for_term`]); passing `None`
/// is exactly [`encode_multi_charset`].
pub fn encode_multi_charset_with(
    text: &str,
    first: &'static Encoding,
    alternates: &[&'static Encoding],
    pn: bool,
    first_designator: Option<&'static [u8]>,
) -> Vec<u8> {
    // No declared term is known here, so Shift_JIS is treated as ISO_IR 13.
    let mode = if pn { PnMode::LowLevel } else { PnMode::Other };
    encode_multi_charset_declared_impl(
        text,
        first,
        alternates,
        first_designator,
        EncodeRules {
            mode,
            strict_ascii: false,
            strict_jis_x_0201: true,
            reset_backslash: true,
        },
    )
}

/// Writer entry point carrying the declared term's strictness.
///
/// `strict_ascii` matches.NET `Encoding.ASCII` for an explicit ISO_IR 6 /
/// ISO 2022 IR 6 declaration: any non-7-bit character produced by the *first*
/// encoding is replaced with `?`. `strict_jis_x_0201` is true for declared
/// ISO_IR 13 / ISO 2022 IR 13 terms and false for a parse-time fallback
/// encoding, which may legitimately carry Shift_JIS double-byte text.
///
/// Under a multi-valued Specific Character Set, a PN alphabetic group that
/// Value 1 can encode directly omits all ISO 2022 designators (PS3.5 §6.2.1);
/// a legacy group that needs an alternate keeps the escape-emitting path so
/// existing files still round-trip (the opt-in writer validation rejects it).
#[cfg(test)]
pub(crate) fn encode_multi_charset_declared(
    text: &str,
    first: &'static Encoding,
    alternates: &[&'static Encoding],
    pn: bool,
    first_designator: Option<&'static [u8]>,
    strict_ascii: bool,
    strict_jis_x_0201: bool,
) -> Vec<u8> {
    let mode = if pn { PnMode::Declared } else { PnMode::Other };
    encode_multi_charset_declared_impl(
        text,
        first,
        alternates,
        first_designator,
        EncodeRules {
            mode,
            strict_ascii,
            strict_jis_x_0201,
            reset_backslash: true,
        },
    )
}

/// VR-aware writer encoder: multi-valued VRs reset at `\`, while single-valued
/// VRs (LT/ST/UT) keep a literal backslash inside the same charset segment.
pub(crate) fn encode_multi_charset_declared_for_vr(
    text: &str,
    first: &'static Encoding,
    alternates: &[&'static Encoding],
    vr: Vr,
    first_designator: Option<&'static [u8]>,
    strict_ascii: bool,
    strict_jis_x_0201: bool,
) -> Vec<u8> {
    let mode = if vr == Vr::Pn {
        PnMode::Declared
    } else {
        PnMode::Other
    };
    encode_multi_charset_declared_impl(
        text,
        first,
        alternates,
        first_designator,
        EncodeRules {
            mode,
            strict_ascii,
            strict_jis_x_0201,
            reset_backslash: vr.is_multi_value(),
        },
    )
}

#[derive(Clone, Copy)]
struct EncodeRules {
    mode: PnMode,
    strict_ascii: bool,
    strict_jis_x_0201: bool,
    reset_backslash: bool,
}

/// How the shared declared encoder treats PN delimiters and the PS3.5 §6.2.1
/// alphabetic-group rule.
#[derive(Clone, Copy)]
enum PnMode {
    Other,
    LowLevel,
    Declared,
}

impl PnMode {
    fn is_pn(self) -> bool {
        !matches!(self, Self::Other)
    }

    fn applies_first_group_rule(self) -> bool {
        matches!(self, Self::Declared)
    }
}

/// Shared declared encoder; `PnMode::Declared` enables the PS3.5 §6.2.1
/// PN alphabetic-group handling for the writer, while the public low-level
/// [`encode_multi_charset_with`] keeps its designator-per-run contract.
fn encode_multi_charset_declared_impl(
    text: &str,
    first: &'static Encoding,
    alternates: &[&'static Encoding],
    first_designator: Option<&'static [u8]>,
    rules: EncodeRules,
) -> Vec<u8> {
    let EncodeRules {
        mode,
        strict_ascii,
        strict_jis_x_0201,
        reset_backslash,
    } = rules;
    if text.is_ascii() {
        return text.as_bytes().to_vec();
    }
    if first_designator.is_none() && alternates.is_empty() {
        return encode_strict(first, text, strict_ascii, strict_jis_x_0201);
    }

    let mut bytes = Vec::with_capacity(text.len() + 8);
    let pn = mode.is_pn();
    let segments = split_at_resets(text, pn, reset_backslash);
    // PS3.5 §6.2.1: with a multi-valued SpecificCharacterSet, the alphabetic
    // (first `=`-delimited) group of each PN value uses Value 1 only and
    // carries no ISO 2022 designators, even when Value 1 is an ISO 2022 IR 100
    // etc. A single-byte Value 1 that represents the whole group is written
    // directly (including after `^` and in every VM). An unrepresentable group
    // that needs an alternate keeps the escape-emitting path below for legacy
    // round-trips; validate_text_encoding rejects those instead.
    let single_byte_designator =
        first_designator.is_some_and(|designator| designator.get(1).copied() != Some(b'$'));
    let omit_first_group = if mode.applies_first_group_rule() && single_byte_designator {
        pn_first_group_flags(&segments, first, strict_ascii, strict_jis_x_0201)
    } else {
        Vec::new()
    };
    for (index, segment) in segments.iter().copied().enumerate() {
        if matches!(omit_first_group.get(index), Some(true)) {
            bytes.extend_from_slice(&encode_strict(
                first,
                segment,
                strict_ascii,
                strict_jis_x_0201,
            ));
            continue;
        }
        // Write the delimiter and ASCII prefix before any new designation.
        let Some(start) = segment.find(|c: char| !c.is_ascii()) else {
            bytes.extend_from_slice(segment.as_bytes());
            continue;
        };
        bytes.extend_from_slice(&segment.as_bytes()[..start]);
        let rest = &segment[start..];
        let choose = |run: &str| {
            std::iter::once(first)
                .chain(alternates.iter().copied())
                .enumerate()
                .find_map(|(index, enc)| {
                    let designation = if index == 0 {
                        first_designator
                    } else {
                        escape_for_encoding(enc)
                    };
                    let encoded = if designation == Some(&b"\x1B$)A"[..]) {
                        encode_gb2312(run)?
                    } else {
                        let ascii = index == 0 && strict_ascii;
                        if !segment_can_encode(enc, run, ascii, strict_jis_x_0201) {
                            return None;
                        }
                        encode_strict(enc, run, ascii, strict_jis_x_0201)
                    };
                    Some((index, designation, encoded))
                })
        };
        // Use one repertoire when possible, preserving the existing wire
        // form. In a mixed segment only unrepresentable scalars are lost.
        let mut active = None;
        let mut emit =
            |bytes: &mut Vec<u8>,
             (index, designation, encoded): (usize, Option<&[u8]>, Vec<u8>)| {
                // The index distinguishes strict ASCII and Latin-1 even though
                // encoding_rs resolves both labels to windows-1252.
                if active != Some(index) {
                    if let Some(esc) = designation {
                        bytes.extend_from_slice(esc);
                    } else if index == 0 && active.is_some() && !strict_ascii {
                        if let Some(esc) = escape_for_encoding(first) {
                            bytes.extend_from_slice(esc);
                        }
                    }
                    active = Some(index);
                }
                bytes.extend_from_slice(&encoded);
            };
        if let Some(run) = choose(rest) {
            emit(&mut bytes, run);
        } else {
            for c in rest.chars() {
                // G0 remains available for ASCII. Designating IR 13 before
                // plain ASCII would be ambiguous with 7-bit katakana.
                if c.is_ascii() {
                    bytes.push(c as u8);
                    continue;
                }
                let mut buf = [0; 4];
                if let Some(run) = choose(c.encode_utf8(&mut buf)) {
                    emit(&mut bytes, run);
                } else if alternates.is_empty() {
                    emit(&mut bytes, (0, first_designator, vec![b'?']));
                } else {
                    bytes.push(b'?');
                }
            }
        }
        // Restore the initial G1 before the delimiter or end of value.
        // With ASCII as G0 alone, G1 need not be reset (PS3.5 §6.1.2.5.3).
        if active.is_some_and(|index| index != 0) {
            if let Some(esc) = first_designator {
                bytes.extend_from_slice(esc);
            }
        }
    }
    bytes
}

/// Per-segment flags for PN alphabetic groups that fit a single-byte Value 1
/// (PS3.5 §6.2.1). Each VM's text before its first `=` is checked as a whole,
/// so an unrepresentable legacy group keeps the escape-emitting path for all
/// of its components.
fn pn_first_group_flags(
    segments: &[&str],
    first: &'static Encoding,
    strict_ascii: bool,
    strict_jis_x_0201: bool,
) -> Vec<bool> {
    let mut omit = vec![false; segments.len()];
    let mut start = 0usize;
    while start < segments.len() {
        let mut value_end = start + 1;
        while value_end < segments.len() && !segments[value_end].starts_with('\\') {
            value_end += 1;
        }
        let group_end = segments[start..value_end]
            .iter()
            .position(|segment| segment.starts_with('='))
            .map_or(value_end, |offset| start + offset);
        if segments[start..group_end]
            .iter()
            .all(|segment| segment_can_encode(first, segment, strict_ascii, strict_jis_x_0201))
        {
            omit[start..group_end].fill(true);
        }
        start = value_end;
    }
    omit
}

/// PS3.5 §6.1.2.5.3 reset positions: any control character other than ESC,
/// the multi-value delimiter `\`, and (for PN) the `^` / `=` component
/// delimiters. The delimiter itself starts the next segment so it is encoded
/// in the value-1 repertoire and any alternate designation follows it.
fn split_at_resets(text: &str, pn: bool, reset_backslash: bool) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    for (i, c) in text.char_indices() {
        let reset = (c.is_control() && c != '\u{1B}')
            || (reset_backslash && c == '\\')
            || (pn && (c == '^' || c == '='));
        if reset {
            segments.push(&text[start..i]);
            start = i;
        }
    }
    segments.push(&text[start..]);
    segments
}

/// True when `enc` can encode `segment` without replacement characters.
/// `ascii_only` forces the strict 7-bit semantics of an ISO-IR 6 first term,
/// whose `encoding_rs` label resolves to the windows-1252 superset. The two
/// Windows code pages that `encoding_rs` uses as WHATWG aliases for ISO-8859-1
/// and ISO-8859-9 are pinned to the declared ISO repertoire on write.
fn segment_can_encode(
    enc: &'static Encoding,
    segment: &str,
    ascii_only: bool,
    strict_jis_x_0201: bool,
) -> bool {
    if ascii_only {
        return segment.is_ascii();
    }
    if enc == encoding_rs::WINDOWS_1252 {
        return segment.chars().all(|c| (c as u32) <= 0xFF);
    }
    if enc == encoding_rs::WINDOWS_1254 {
        return segment.chars().all(|c| latin5_byte(c).is_some());
    }
    if strict_jis_x_0201 && enc == encoding_rs::SHIFT_JIS {
        return segment.chars().all(is_jis_x_0201);
    }
    let (_, _, had_errors) = enc.encode(segment);
    !had_errors
}

/// Strict encoder matching the declared DICOM repertoire. Characters outside
/// it become `?`; this is only reached when no alternate can encode the
/// segment (the last resort), or for an already-validated run.
fn encode_strict(
    enc: &'static Encoding,
    segment: &str,
    ascii_only: bool,
    strict_jis_x_0201: bool,
) -> Vec<u8> {
    if ascii_only {
        return segment
            .chars()
            .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
            .collect();
    }
    if enc == encoding_rs::WINDOWS_1252 {
        // ISO-8859-1: code points U+0000..=U+00FF map 1:1 to the byte.
        return segment
            .chars()
            .map(|c| u8::try_from(c as u32).unwrap_or(b'?'))
            .collect();
    }
    if enc == encoding_rs::WINDOWS_1254 {
        return segment
            .chars()
            .map(|c| latin5_byte(c).unwrap_or(b'?'))
            .collect();
    }
    if strict_jis_x_0201 && enc == encoding_rs::SHIFT_JIS {
        return encode_jis_x_0201(segment);
    }
    enc.encode(segment).0.into_owned()
}

/// ISO-8859-9 byte for `c`, or `None` when `c` is a Windows-1254-only or
/// otherwise out-of-repertoire character. ISO-8859-9 is Latin-1 with six
/// characters replaced (Ğ İ Ş ğ ı ş).
fn latin5_byte(c: char) -> Option<u8> {
    match c {
        '\u{011E}' => Some(0xD0),
        '\u{0130}' => Some(0xDD),
        '\u{015E}' => Some(0xDE),
        '\u{011F}' => Some(0xF0),
        '\u{0131}' => Some(0xFD),
        '\u{015F}' => Some(0xFE),
        '\u{00D0}' | '\u{00DD}' | '\u{00DE}' | '\u{00F0}' | '\u{00FD}' | '\u{00FE}' => None,
        _ if (c as u32) <= 0xFF => Some(c as u8),
        _ => None,
    }
}

/// Members of the single-byte JIS X 0201 repertoire: ASCII Roman characters,
/// the two Roman replacements, and half-width katakana (PS3.3 C.12.1.1.2 Note).
fn is_jis_x_0201(c: char) -> bool {
    c.is_ascii() || ('\u{FF61}'..='\u{FF9F}').contains(&c) || matches!(c, '\u{00A5}' | '\u{203E}')
}

/// Encodes only JIS X 0201 characters; anything else (e.g. JIS X 0208 kanji)
/// becomes `?` instead of Shift_JIS double-byte sequences.
fn encode_jis_x_0201(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut buf = [0u8; 4];
    for c in text.chars() {
        if is_jis_x_0201(c) {
            let (encoded, _, _) = encoding_rs::SHIFT_JIS.encode(c.encode_utf8(&mut buf));
            out.extend_from_slice(&encoded);
        } else {
            out.push(b'?');
        }
    }
    out
}

/// GB 2312-80 has 7,445 assigned cells. GBK fills holes in the symbol
/// rows and the last five positions of row 55, as well as adding whole rows.
fn gb2312_cell(lead: u8, trail: u8) -> bool {
    match lead {
        0xA1 | 0xA3 | 0xB0..=0xD6 | 0xD8..=0xF7 => (0xA1..=0xFE).contains(&trail),
        0xA2 => matches!(trail, 0xB1..=0xE2 | 0xE5..=0xEE | 0xF1..=0xFC),
        0xA4 => (0xA1..=0xF3).contains(&trail),
        0xA5 => (0xA1..=0xF6).contains(&trail),
        0xA6 => matches!(trail, 0xA1..=0xB8 | 0xC1..=0xD8),
        0xA7 => matches!(trail, 0xA1..=0xC1 | 0xD1..=0xF1),
        0xA8 => matches!(trail, 0xA1..=0xBA | 0xC5..=0xE9),
        0xA9 => (0xA4..=0xEF).contains(&trail),
        0xD7 => (0xA1..=0xF9).contains(&trail),
        _ => false,
    }
}

fn encode_gb2312(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut encoder = encoding_rs::GBK.new_encoder();
    for c in text.chars() {
        match c {
            // These two assignments differ between GB 2312 and GBK.
            '\u{30FB}' => out.extend_from_slice(&[0xA1, 0xA4]),
            '\u{2015}' => out.extend_from_slice(&[0xA1, 0xAA]),
            '\u{00B7}' | '\u{2014}' => return None,
            c if c.is_ascii() => out.push(c as u8),
            _ => {
                // GBK shares an encoder with GB18030, which reserves four bytes.
                let mut pair = [0; 4];
                let (result, _, written) = encoder.encode_from_utf8_without_replacement(
                    c.encode_utf8(&mut [0; 4]),
                    &mut pair,
                    false,
                );
                if result != encoding_rs::EncoderResult::InputEmpty
                    || written != 2
                    || !gb2312_cell(pair[0], pair[1])
                {
                    return None;
                }
                out.extend_from_slice(&pair[..written]);
            }
        }
    }
    Some(out)
}

/// True when `term` declares the default ISO-IR 6 repertoire, whose encoding
/// must be strict 7-bit ASCII even though `encoding_rs` maps the `ASCII` label
/// to its windows-1252 superset. Covers the single-byte and ISO 2022 spellings.
pub(crate) fn is_strict_ascii_term(term: &str) -> bool {
    matches!(normalize_term(term).as_str(), "ISOIR6" | "ISO2022IR6")
}

/// The ISO 2022 escape prefix switching into `enc` (spec table).
fn escape_for_encoding(enc: &'static Encoding) -> Option<&'static [u8]> {
    match enc.name() {
        "windows-1252" => Some(b"\x1B-A"),
        "ISO-8859-2" => Some(b"\x1B-B"),
        "ISO-8859-3" => Some(b"\x1B-C"),
        "ISO-8859-4" => Some(b"\x1B-D"),
        "ISO-8859-7" => Some(b"\x1B-F"),
        "ISO-8859-6" => Some(b"\x1B-G"),
        "ISO-8859-8" => Some(b"\x1B-H"),
        "ISO-8859-5" => Some(b"\x1B-L"),
        "windows-1254" => Some(b"\x1B-M"), // WHATWG alias for ISO-8859-9
        "ISO-8859-15" => Some(b"\x1B-b"),
        "windows-874" => Some(b"\x1B-T"),
        // Shift_JIS only reaches this path as the ISO 2022 IR 13 alternative:
        // its non-ASCII half-width bytes are G1 katakana, so the designation is
        // ESC) I (PS3.5 Note 3: IR 13 is the G1 element). ESC (J
        // designates IR 14 romaji as G0 and must not carry katakana bytes.
        "Shift_JIS" => Some(b"\x1B)I"),
        // ISO-2022-JP emits its own switches, including any leading ASCII run.
        "ISO-2022-JP" => None,
        "GBK" => Some(b"\x1B$)A"),
        "EUC-KR" => Some(b"\x1B$)C"),
        // CORE-26: no `UTF-8`/`ASCII` arm - neither is a valid ISO 2022
        // target, and `encoding_rs` has no encoding named "ASCII" (the label
        // resolves to windows-1252, handled above), so those arms were dead.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_charset_runs_keep_ascii_and_reset_before_controls() {
        let first = charset_encoding("ISO 2022 IR 13");
        let cyrillic = charset_encoding("ISO 2022 IR 144");
        let text = "ｱЖA\rЖ\nЖ\tЖ\u{c}Жｱ";
        let bytes = encode_multi_charset_with(
            text,
            first,
            &[cyrillic],
            false,
            iso2022_designator_for_term("ISO 2022 IR 13"),
        );
        assert_eq!(decode_multi_charset(&bytes, first, false), text);
        for &delimiter in b"\r\n\t\x0c" {
            let mut expected = *b"\x1b)I\r\x1b-L";
            expected[3] = delimiter;
            assert!(bytes.windows(7).any(|w| w == expected));
        }
    }

    #[test]
    fn ir58_round_trips_every_assigned_gb2312_cell() {
        let mut bytes = b"\x1B$)A".to_vec();
        for lead in 0xA1..=0xFE {
            for trail in 0xA1..=0xFE {
                if gb2312_cell(lead, trail) {
                    bytes.extend_from_slice(&[lead, trail]);
                }
            }
        }
        let ascii = charset_encoding("ISO_IR 6");
        let text = decode_multi_charset(&bytes, ascii, false);
        assert_eq!(text.chars().count(), 7445);
        assert_eq!(encode_gb2312(&text).unwrap(), &bytes[4..]);
        assert_eq!(
            decode_multi_charset(b"\x1B$)A\xa1\xa4\xa1\xaa\xfd\x93", ascii, false),
            "\u{30FB}\u{2015}\u{9F98}"
        );
        assert_eq!(
            decode_multi_charset(b"\xa1\xa4\xa1\xaa", encoding_rs::GBK, false),
            "\u{00B7}\u{2014}"
        );
        assert!(encode_gb2312("\u{00B7}").is_none());
        assert!(encode_gb2312("\u{2014}").is_none());
    }

    #[test]
    fn ir13_uses_the_katakana_designator() {
        // PS3.5 §6.1.2.3 Note 3: IR 13 is the G1 element (katakana), so the
        // designation is ESC) I; ESC (J designates IR 14 romaji as G0.
        assert_eq!(
            iso2022_designator_for_term("ISO 2022 IR 13"),
            Some(&b"\x1B)I"[..]),
            "the declared IR 13 term must designate G1 katakana"
        );

        let latin1 = charset_encoding("ISO_IR 100");
        let katakana = charset_encoding("ISO 2022 IR 13");
        let text = "\u{FF71}\u{FF72}\u{FF73}"; // half-width katakana
        let bytes = encode_multi_charset(text, latin1, &[katakana], false);
        assert!(
            bytes.windows(3).any(|w| w == b"\x1B)I"),
            "expected the ESC) I designation: {bytes:02X?}"
        );
        assert!(
            !bytes.windows(3).any(|w| w == b"\x1B(J"),
            "ESC (J would label the katakana bytes as romaji: {bytes:02X?}"
        );
        assert_eq!(
            decode_multi_charset(&bytes, latin1, false),
            text,
            "the written value must read back through the same declaration"
        );
    }

    #[test]
    fn the_decoder_accepts_both_ir13_designations() {
        // Stored files carry either designation depending on the writer that
        // produced them; both must decode to the same katakana.
        let latin1 = charset_encoding("ISO_IR 100");
        for designator in [&b"\x1B)I"[..], &b"\x1B(J"[..]] {
            let mut bytes = designator.to_vec();
            bytes.extend_from_slice(&[0xB1, 0xB2, 0xB3]);
            assert_eq!(
                decode_multi_charset(&bytes, latin1, false),
                "\u{FF71}\u{FF72}\u{FF73}",
                "designation {designator:02X?} must decode as katakana"
            );
        }
    }

    #[test]
    fn ascii_text_is_returned_without_the_segment_scan() {
        // the ASCII fast path must agree with the general path for plain
        // text, including PN delimiters and resets.
        for text in [
            "",
            "SMITH^JOHN=DOE",
            "line one\r\nline two",
            "0123456789 ^=",
        ] {
            for encoding in ["ISO_IR 100", "ISO_IR 192", "ISO 2022 IR 87", "GB18030"] {
                let enc = charset_encoding(encoding);
                assert_eq!(
                    decode_multi_charset(text.as_bytes(), enc, true),
                    text,
                    "{encoding} plain ASCII"
                );
            }
        }
    }

    #[test]
    fn decode_iso2022jp_keeps_escape_switching() {
        // JIS X 0208 "あ" as ESC $ B 0x24 0x22, then ESC (B back to ASCII.
        let base = charset_encoding("ISO 2022 IR 87");
        let bytes = [0x1Bu8, 0x24, 0x42, 0x24, 0x22, 0x1B, 0x28, 0x42];
        let out = decode_multi_charset(&bytes, base, false);
        assert_eq!(
            out, "あ",
            "JIS X 0208 must decode to the Japanese char, not ASCII"
        );
    }

    #[test]
    fn a_japanese_term_with_a_latin_alternate_decodes_the_alternate() {
        use crate::io::file::{DicomFile, ReadOptions};
        use crate::io::writer::WriteOptions;
        use crate::model::{dataset::Dataset, tag::Tag, vr::Vr};

        // Legacy input uses IR 87 as the first term and IR 100 as a
        // designated alternate. The value is not representable in JIS X 0208, so
        // the writer emits ESC - A plus the Latin-1 byte; the reader must decode
        // that segment instead of handing it to the ISO-2022-JP decoder.
        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3");
        dataset.insert_str(
            Tag::SPECIFIC_CHARACTER_SET,
            Vr::Cs,
            "ISO 2022 IR 87\\ISO 2022 IR 100",
        );
        dataset.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Müller");
        let bytes = DicomFile::from_dataset(dataset)
            .to_bytes(&WriteOptions::default())
            .unwrap();
        assert!(
            bytes.windows(3).any(|w| w == b"\x1B-A"),
            "the alternate is designated as ESC - A"
        );
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.dataset.get_str(Tag::PATIENT_NAME).unwrap(), "Müller");
    }

    #[test]
    fn half_width_katakana_covers_the_whole_gl_range() {
        // ISO 2022 IR 13 / PS3.5 §6.1.2.5.3: GL 0x21-0x5F maps to the 63
        // half-width katakana (Shift_JIS 0xA1-0xDF); 0x5F is "ﾟ" (U+FF9F).
        let base = charset_encoding("ISO 2022 IR 13");
        let bytes = [0x1Bu8, 0x28, 0x49, 0x5F, 0x1B, 0x28, 0x42];
        assert_eq!(decode_multi_charset(&bytes, base, false), "ﾟ");
    }

    #[test]
    fn iso2022jp_round_trips_mixed_text() {
        let jp = charset_encoding("ISO 2022 IR 87");
        let text = "patient 山田";
        let bytes = encode_multi_charset(text, jp, &[], false);
        let back = decode_multi_charset(&bytes, jp, false);
        assert_eq!(back, text);
    }

    #[test]
    fn decode_iso2022kr_shifts_double_bytes_to_euc() {
        // "가" = KS X 1001 0x30 0x21 (7-bit), wrapped in ESC $) C... ESC (B
        let base = charset_encoding("ISO 2022 IR 149");
        let bytes = [0x1Bu8, 0x24, 0x29, 0x43, 0x30, 0x21, 0x1B, 0x28, 0x42];
        let out = decode_multi_charset(&bytes, base, false);
        assert_eq!(
            out, "가",
            "Korean ISO 2022 must decode, not fall back to ASCII"
        );
    }

    #[test]
    fn decode_iso2022kr_mixed_with_ascii() {
        let base = charset_encoding("ISO 2022 IR 149");
        // "A" + ESC $) C 가(0x30 0x21) + ESC (B + "B"
        let bytes = [
            0x41, 0x1B, 0x24, 0x29, 0x43, 0x30, 0x21, 0x1B, 0x28, 0x42, 0x42,
        ];
        let out = decode_multi_charset(&bytes, base, false);
        assert_eq!(out, "A가B");
    }

    #[test]
    fn plain_euc_kr_without_designator_is_unaffected() {
        // native EUC-KR 8-bit bytes, no ESC → the Korean branch does not trigger
        let base = charset_encoding("ISO_IR 149");
        let bytes = [0xB0u8, 0xA1];
        let out = decode_multi_charset(&bytes, base, false);
        assert_eq!(out, "가");
    }

    #[test]
    fn term_matching_is_tolerant() {
        for term in ["ISO_IR 192", "iso-ir 192", "ISOIR192", "ISO_IR192"] {
            assert!(is_known_charset(term), "{term}");
            assert_eq!(charset_encoding(term).name(), "UTF-8");
        }
        assert_eq!(charset_encoding("ISO_IR 149").name(), "EUC-KR");
        assert_eq!(charset_encoding("GBK").name(), "GBK");
        assert_eq!(
            charset_encoding(" Totally Unknown ").name(),
            "windows-1252",
            "unknown falls back"
        );
        assert!(!is_known_charset(" Totally Unknown "));
    }

    #[test]
    fn register_custom_charset() {
        register_charset("CUSTOM_X", "windows-1252").unwrap();
        assert_eq!(charset_encoding("custom-x").name(), "windows-1252");
        assert!(register_charset("BAD", "not-a-real-encoding").is_err());
    }

    #[test]
    fn reverse_lookup() {
        let utf8 = charset_encoding("ISO_IR 192");
        assert_eq!(charset_for_encoding(utf8), Some("ISO_IR 192"));
        let cyrillic = Encoding::for_label(b"iso-8859-5").unwrap();
        assert_eq!(charset_for_encoding(cyrillic), Some("ISO_IR 144"));
        // CORE-24: windows-1252 is Latin-1 on the wire, not bare ASCII
        assert_eq!(
            charset_for_encoding(encoding_rs::WINDOWS_1252),
            Some("ISO_IR 100")
        );
        assert_eq!(charset_for_encoding(encoding_rs::BIG5), None);
    }

    #[test]
    fn iso_ir_144_decodes_cyrillic_as_iso_8859_5() {
        // bytes from fo-dicom's chrRuss.dcm; fo-dicom asserts the same text
        let enc = charset_encoding("ISO_IR 144");
        let bytes = [0xBBu8, 0xEE, 0xDA, 0x63, 0x65, 0xDC, 0xD1, 0x79, 0x70, 0xD3];
        assert_eq!(decode_multi_charset(&bytes, enc, true), "Люкceмбypг");
    }

    #[test]
    fn iso_ir_127_decodes_arabic_as_iso_8859_6() {
        // bytes from fo-dicom's chrArab.dcm
        let enc = charset_encoding("ISO_IR 127");
        let bytes = [
            0xE2u8, 0xC8, 0xC7, 0xE6, 0xEA, 0x5E, 0xE4, 0xE6, 0xD2, 0xC7, 0xD1, 0x20,
        ];
        assert_eq!(
            decode_multi_charset(&bytes, enc, true).trim_end(),
            "قباني^لنزار"
        );
    }

    #[test]
    fn mixed_8bit_korean_and_delimiters_decode_per_fragment() {
        // chrI2.dcm shape: ESC $) C 洪 ^ ESC $) C 홍; the 8-bit bytes must
        // pass through and the delimiter must reset to the base encoding
        let base = charset_encoding("ISO_IR 6");
        let bytes = [
            0x1Bu8, 0x24, 0x29, 0x43, 0xFB, 0xF3, 0x5E, 0x1B, 0x24, 0x29, 0x43, 0xC8, 0xAB,
        ];
        assert_eq!(decode_multi_charset(&bytes, base, true), "洪^홍");
    }

    #[test]
    fn korean_designator_with_8bit_byte_never_overflows() {
        let base = charset_encoding("EUC-KR");
        let out = decode_multi_charset(&[0x1B, 0x24, 0x29, 0x43, 0xFB], base, false);
        assert!(!out.is_empty(), "deterministic output, no panic");
    }

    #[test]
    fn iso2022_single_byte_designators_switch_encoding() {
        // ESC - L designates ISO-8859-5 (Cyrillic) for the following bytes
        let base = charset_encoding("ISO_IR 6");
        let out = decode_multi_charset(b"\x1B-L\xBB\xEE\xDA", base, false);
        assert_eq!(out, "Люк");
        // ESC - C is Latin-3, not a Chinese designator
        assert_eq!(
            encoding_for_escape(b"\x1B-C").map(|e| e.name()),
            Some("ISO-8859-3")
        );
        assert_eq!(
            encoding_for_escape(b"\x1B$)A").map(|e| e.name()),
            Some("GBK")
        );
    }

    #[test]
    fn plain_decode() {
        let enc = charset_encoding("ISO_IR 192");
        assert_eq!(
            decode_multi_charset("héllo".as_bytes(), enc, false),
            "héllo"
        );
    }

    #[test]
    fn decode_with_escape_switching() {
        // Latin-1 base, then ESC - A switches (treated as latin-1 segment),
        // then CR resets to base
        let bytes = b"AB\x1B-A\xC3\xA9\rCD";
        let base = charset_encoding("ISO_IR 100");
        let out = decode_multi_charset(bytes, base, false);
        assert!(out.contains("AB"), "{out}");
        // reset at CR: CD decodes with the base encoding again
        assert!(out.contains("CD"), "{out}");
    }

    #[test]
    fn decode_pn_resets_at_caret() {
        // PN: 'Doe^José' where José arrives after an escape switch; the
        // caret resets to the base charset
        let bytes = b"Doe^\x1B-AJos\xC3\xA9";
        let base = charset_encoding("ISO_IR 100");
        let out = decode_multi_charset(bytes, base, true);
        assert!(out.starts_with("Doe^"), "{out}");
    }

    #[test]
    fn iso2022_ir13_katakana_designators_decode() {
        let first = charset_encoding("ISO_IR 6");
        // ESC) I designates JIS X 0201 katakana into G1; the 7-bit GL bytes
        // 0x31 0x32 are ｱ ｲ, not the ASCII punctuation "12".
        assert_eq!(decode_multi_charset(b"\x1B)I\x31\x32", first, false), "ｱｲ");
        // ESC (I is the G0 designation of the same set.
        assert_eq!(decode_multi_charset(b"\x1B(I\x31\x32", first, false), "ｱｲ");
        // A reset returns to the first encoding.
        assert_eq!(
            decode_multi_charset(b"\x1B)I\x31\x32\x1B(BAB", first, false),
            "ｱｲAB"
        );
    }

    #[test]
    fn iso2022_ir13_and_ir149_round_trip() {
        let first = charset_encoding("ISO_IR 6");
        let katakana = charset_encoding("ISO 2022 IR 13");
        let encoded = encode_multi_charset("ｱｲ", first, &[katakana], false);
        assert_eq!(decode_multi_charset(&encoded, first, false), "ｱｲ");

        let korean = charset_encoding("ISO 2022 IR 149");
        // 7-bit double bytes require the +0x80 shift: 0x30 0x21 is 가.
        assert_eq!(decode_multi_charset(b"\x1B$)C\x30\x21", first, false), "가");
        // 8-bit (GR) bytes must pass through unchanged.
        assert_eq!(decode_multi_charset(b"\x1B$)C\xB0\xA1", first, false), "가");
        let encoded = encode_multi_charset("가", first, &[korean], false);
        assert!(
            encoded.windows(4).any(|w| w == b"\x1B$)C"),
            "the Korean designation is emitted: {encoded:02X?}"
        );
        assert_eq!(decode_multi_charset(&encoded, first, false), "가");
    }

    #[test]
    fn iso2022_ir159_does_not_decode_silently_as_ascii() {
        // JIS X 0212 (ESC $ (D) has no encoding_rs table. The designator must
        // not be dropped and its bytes decoded as ASCII punctuation; a
        // replacement character is the honest result.
        let first = charset_encoding("ISO_IR 6");
        let decoded = decode_multi_charset(b"\x1B$(D\x21\x22", first, false);
        assert!(
            decoded.contains('\u{FFFD}'),
            "IR 159 bytes decode to replacement characters: {decoded:?}"
        );
        assert!(
            !decoded.contains('!') && !decoded.contains('"'),
            "the bytes are not silently decoded as ASCII: {decoded:?}"
        );
    }

    #[test]
    fn strict_ascii_first_term_falls_through_to_an_alternate() {
        // PS3.5 §6.1.2.5.3: with `ISO 2022 IR 6\ISO 2022 IR 100`, ü cannot be
        // written in the default repertoire, so the alternate must be selected
        // and designated instead of windows-1252 silently encoding it and the
        // strict mask turning every high byte into '?'.
        let first = charset_encoding("ISO 2022 IR 6");
        let latin = charset_encoding("ISO 2022 IR 100");
        let bytes =
            encode_multi_charset_declared("Müller", first, &[latin], true, None, true, false);
        assert!(
            bytes.windows(3).any(|w| w == b"\x1B-A"),
            "ESC - A designates Latin-1: {bytes:02X?}"
        );
        assert!(bytes.contains(&0xFC), "Latin-1 ü byte: {bytes:02X?}");
        assert_eq!(
            decode_multi_charset(&bytes, first, true),
            "Müller",
            "the fallback encoding round-trips"
        );
        // A pure-ASCII value must not gain an escape sequence.
        let plain =
            encode_multi_charset_declared("Doe^John", first, &[latin], true, None, true, false);
        assert_eq!(plain, b"Doe^John".to_vec());
        // With no alternate that can encode it, the last-resort '?' masking stays.
        let masked = encode_multi_charset_declared("Müller", first, &[], true, None, true, false);
        assert!(masked.iter().all(|b| *b < 0x80), "{masked:02X?}");
    }

    #[test]
    fn file_write_uses_the_iso2022_alternate_for_a_latin_name() {
        use crate::io::file::{DicomFile, ReadOptions};
        use crate::io::writer::WriteOptions;
        use crate::model::{dataset::Dataset, tag::Tag, vr::Vr};

        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3");
        dataset.insert_str(
            Tag::SPECIFIC_CHARACTER_SET,
            Vr::Cs,
            "ISO 2022 IR 6\\ISO 2022 IR 100",
        );
        dataset.insert_str(Tag::PATIENT_NAME, Vr::Pn, "Müller");
        let bytes = DicomFile::from_dataset(dataset)
            .to_bytes(&WriteOptions::default())
            .unwrap();
        assert!(
            bytes.windows(3).any(|w| w == b"\x1B-A"),
            "the alternate must be designated as ESC - A"
        );
        assert!(bytes.contains(&0xFC), "Latin-1 ü on the wire");
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.dataset.get_str(Tag::PATIENT_NAME).unwrap(), "Müller");
    }

    #[test]
    fn encode_strict_first_then_fallback() {
        let utf8 = charset_encoding("ISO_IR 192");
        // pure ASCII: no escapes needed
        let out = encode_multi_charset("plain", utf8, &[], false);
        assert_eq!(out, b"plain");

        // Windows-1252 base with a Chinese segment falls back to GBK
        let latin = charset_encoding("ISO_IR 100");
        let gbk = charset_encoding("GBK");
        let out = encode_multi_charset("ok:参数", latin, &[gbk], false);
        // The designation follows the ASCII run and precedes the GBK bytes
        // (PS3.5 §6.1.2.5.3: it is re-established after the delimiter), it is
        // not moved in front of the whole value.
        assert!(
            out.starts_with(b"ok:"),
            "the ASCII prefix stays in the first encoding: {out:02X?}"
        );
        assert!(
            out.windows(4).any(|w| w == b"\x1B$)A"),
            "escape injected before the GBK segment: {out:02X?}"
        );
        // round-trips: the escape switch makes the decode recover the text
        let decoded = decode_multi_charset(&out, latin, false);
        assert_eq!(decoded, "ok:参数");
    }

    #[test]
    fn encode_replacement_fallback() {
        // ISO_IR 6 must be strict 7-bit ASCII on the wire: a non-ASCII scalar
        // ('é') becomes '?' and never an 8-bit 0xE9 byte. Decode stays lenient.
        let ascii = charset_encoding("ISO_IR 6");
        assert!(is_strict_ascii_term("ISO_IR 6"));
        assert!(is_strict_ascii_term("ISO 2022 IR 6"));
        assert!(!is_strict_ascii_term("ISO_IR 100"));
        let out = encode_multi_charset_declared("café", ascii, &[], false, None, true, false);
        assert!(out.iter().all(|b| *b < 0x80), "no >0x7F bytes: {out:02x?}");
        assert_eq!(out, b"caf?");

        // ISO_IR 100 (Latin-1) is unaffected and still produces 0xE9 for 'é'.
        let latin = charset_encoding("ISO_IR 100");
        let out = encode_multi_charset_declared("café", latin, &[], false, None, false, false);
        assert!(out.contains(&0xE9), "Latin-1 keeps 0xE9: {out:02x?}");
    }

    #[test]
    fn iso2022_designator_is_resolved_from_the_declared_term() {
        assert_eq!(
            iso2022_designator_for_term("ISO 2022 IR 58"),
            Some(&b"\x1B$)A"[..])
        );
        assert_eq!(
            iso2022_designator_for_term("ISO 2022 IR 149"),
            Some(&b"\x1B$)C"[..])
        );
        // the default repertoire and stateful JIS need no injected designation
        assert!(iso2022_designator_for_term("ISO_IR 6").is_none());
        assert!(iso2022_designator_for_term("ISO 2022 IR 87").is_none());
    }

    #[test]
    fn encode_emits_iso2022_designation_after_delimiters() {
        // PS3.5 §6.1.2.5.3: the designation must follow every PN delimiter.
        let gbk = charset_encoding("ISO 2022 IR 58");
        let encoded = encode_multi_charset_with(
            "Zhang^XiaoDong=张^小东",
            gbk,
            &[],
            true,
            iso2022_designator_for_term("ISO 2022 IR 58"),
        );
        assert_eq!(
            encoded,
            b"Zhang^XiaoDong=\x1B$)A\xD5\xC5^\x1B$)A\xD0\xA1\xB6\xAB".to_vec()
        );
        // ASCII-only values never gain an escape
        let plain = encode_multi_charset_with(
            "Doe^John",
            gbk,
            &[],
            true,
            iso2022_designator_for_term("ISO 2022 IR 58"),
        );
        assert_eq!(plain, b"Doe^John".to_vec());
    }

    #[test]
    fn pn_alphabetic_groups_omit_single_byte_designators_but_keep_legacy_groups() {
        let latin = charset_encoding("ISO 2022 IR 100");
        let cyrillic = charset_encoding("ISO 2022 IR 144");
        let designator = iso2022_designator_for_term("ISO 2022 IR 100");
        let encoded = encode_multi_charset_declared(
            "Müller^Jürgen=Ж\\Émile^René=Ж",
            latin,
            &[cyrillic],
            true,
            designator,
            false,
            false,
        );
        assert_eq!(
            encoded,
            b"M\xFCller^J\xFCrgen=\x1B-L\xB6\x1B-A\\\xC9mile^Ren\xE9=\x1B-L\xB6\x1B-A".to_vec(),
            "first groups use Value 1 only; = groups keep their designators"
        );
        assert_eq!(
            decode_multi_charset(&encoded, latin, true),
            "Müller^Jürgen=Ж\\Émile^René=Ж"
        );

        // An unrepresentable legacy group still round-trips through the
        // alternate with the existing escapes.
        let legacy = encode_multi_charset_declared(
            "Ж^Ж=Ж",
            latin,
            &[cyrillic],
            true,
            designator,
            false,
            false,
        );
        assert!(legacy.windows(3).any(|w| w == b"\x1B-L"));
        assert_eq!(decode_multi_charset(&legacy, latin, true), "Ж^Ж=Ж");
    }

    #[test]
    fn escape_sequence_parsing_rejects_truncated_and_unknown_designators() {
        assert_eq!(escape_sequence_len(b"\x1B$", 0), None);
        assert_eq!(escape_sequence_len(b"\x1B$(", 0), None);
        assert_eq!(escape_sequence_len(b"\x1B(", 0), None);
        assert_eq!(escape_sequence_len(b"\x1BXY", 0), None);
        assert_eq!(escape_sequence_len(b"\x1B$)A", 0), Some(4));
        assert_eq!(escape_sequence_len(b"\x1B$B", 0), Some(3));
        assert_eq!(escape_sequence_len(b"\x1B-A", 0), Some(3));

        assert_eq!(encoding_for_escape(b"XY"), None);
        assert_eq!(encoding_for_escape(b"\x1B"), None);
        assert_eq!(encoding_for_escape(b"\x1BZZ"), None);
        assert_eq!(encoding_for_escape(b"\x1B$)Z"), None);
        assert_eq!(encoding_for_escape(b"\x1B-Z"), None);
        assert!(encoding_for_escape(b"\x1B(B").is_some());
        assert!(encoding_for_escape(b"\x1B$)C").is_some());
    }

    #[test]
    fn decode_switches_and_resets_between_segments() {
        let base = charset_encoding("ISO_IR 6");
        // ESC - A switches to Latin 1; CR resets to the base encoding
        let out = decode_multi_charset(b"a\x1B-A\xE9\rb\xE9", base, false);
        assert!(out.starts_with("aé\rb"), "{out}");
        // an unknown designator does not abort the decode
        let out = decode_multi_charset(b"a\x1BZYb", base, false);
        assert!(out.starts_with('a'), "{out}");
    }

    #[test]
    fn malformed_jis_lead_does_not_consume_a_text_reset() {
        let ascii = charset_encoding("ISO 2022 IR 6");
        for control in [b'\r', b'\n', b'\t', 0x0c] {
            let bytes = [b"\x1b$B$".as_slice(), &[control], b"ASCII"].concat();
            assert_eq!(
                decode_multi_charset(&bytes, ascii, true),
                format!("\u{fffd}{}ASCII", control as char)
            );
        }
    }

    #[test]
    fn review_jis_person_name_delimiter_bytes_round_trip() {
        let first = charset_encoding("ISO 2022 IR 6");
        let jis = charset_encoding("ISO 2022 IR 87");
        for text in ["ま^太郎", "十^ま", "ま=ま^太郎", "ま\\太郎"] {
            let bytes = encode_multi_charset(text, first, &[jis], true);
            assert_eq!(
                decode_multi_charset(&bytes, first, true),
                text,
                "{bytes:02x?}"
            );
        }
    }

    #[test]
    fn review_jis_person_name_survives_file_write_and_parse() {
        use crate::io::file::{DicomFile, ReadOptions};
        use crate::io::writer::WriteOptions;
        use crate::model::{dataset::Dataset, tag::Tag, vr::Vr};

        let mut dataset = Dataset::new();
        dataset.insert_str(Tag::SOP_CLASS_UID, Vr::Ui, "1.2.840.10008.5.1.4.1.1.7");
        dataset.insert_str(Tag::SOP_INSTANCE_UID, Vr::Ui, "1.2.3");
        dataset.insert_str(
            Tag::SPECIFIC_CHARACTER_SET,
            Vr::Cs,
            "ISO 2022 IR 6\\ISO 2022 IR 87",
        );
        dataset.insert_str(Tag::PATIENT_NAME, Vr::Pn, "ま^太郎");
        let bytes = DicomFile::from_dataset(dataset)
            .to_bytes(&WriteOptions::default())
            .unwrap();
        let back = DicomFile::from_bytes(&bytes, &ReadOptions::default()).unwrap();
        assert_eq!(back.dataset.get_str(Tag::PATIENT_NAME).unwrap(), "ま^太郎");
    }

    #[test]
    fn a_designated_jis_segment_is_decoded_with_its_escape() {
        // CORE-26: the base charset is not Japanese, so the JIS X 0208 bytes
        // only decode when the designator reaches the stateful decoder.
        let base = charset_encoding("ISO_IR 100");
        let bytes = [0x1Bu8, 0x24, 0x42, 0x24, 0x22];
        assert_eq!(decode_multi_charset(&bytes, base, false), "あ");
    }

    #[test]
    fn designator_encoder_covers_fallback_and_last_resort() {
        let gbk = charset_encoding("ISO 2022 IR 58");
        let designator = iso2022_designator_for_term("ISO 2022 IR 58");
        // first encoding cannot encode → the alternate's escape is used
        let ascii = charset_encoding("ISO_IR 6");
        let greek = charset_encoding("ISO_IR 126");
        let out = encode_multi_charset_with("Ω", ascii, &[greek], false, Some(b"\x1B(B"));
        assert!(
            out.windows(2).any(|w| w == b"\x1B-"),
            "Greek escape present: {out:02X?}"
        );
        // nothing can encode → replacement characters, still designated
        let out = encode_multi_charset_with("张\u{1F600}", gbk, &[], false, designator);
        assert!(out.starts_with(b"\x1B$)A"), "designator still written");
    }

    #[test]
    fn fallback_encoder_covers_reset_and_failure_branches() {
        let latin = charset_encoding("ISO_IR 100");
        let gbk = charset_encoding("GBK");
        // a '^' restarts the segment at the first encoding
        let out = encode_multi_charset("Doe^参数", latin, &[gbk], true);
        assert!(out.contains(&0x1B), "GBK escape injected after the reset");
        // no alternate can encode: replacement characters, no panic
        let out = encode_multi_charset("x\u{1F600}y", latin, &[], false);
        assert!(out.starts_with(b"x"));
        // the escape table covers Korean, and rejects non-ISO-2022 encodings
        assert_eq!(
            escape_for_encoding(charset_encoding("ISO 2022 IR 149")),
            Some(&b"\x1B$)C"[..])
        );
        // UTF-8 is not a valid ISO 2022 target (dead arm removed, CORE-26)
        assert_eq!(escape_for_encoding(charset_encoding("ISO_IR 192")), None);
        assert_eq!(escape_for_encoding(encoding_rs::BIG5), None);
    }

    #[test]
    fn pn_delimiter_does_not_split_a_dbcs_trail_byte() {
        // IO-06: U+4E5B '乛' is GBK 0x81 0x5E; the trail byte equals '^' (0x5E).
        // It must be consumed as part of the character, while a real '^' still
        // resets the PN segment.
        let gbk = charset_encoding("GBK");
        let bytes = [0x81u8, 0x5E, b'^', b'X'];
        assert_eq!(decode_multi_charset(&bytes, gbk, true), "乛^X");
        // a genuine delimiter still works
        assert_eq!(decode_multi_charset(b"Doe^John", gbk, true), "Doe^John");
        // Shift_JIS shares the 0x5E-trail hazard; verify a normal value survives
        let sjis = charset_encoding("ISO_IR 13");
        assert_eq!(decode_multi_charset(b"Doe^John", sjis, true), "Doe^John");
    }

    #[test]
    fn iso_ir_203_is_exact_latin9() {
        // ISO-8859-15 differs from Latin-1/windows-1252 in eight code points.
        // encoding_rs 0.8.44 ships an exact ISO-8859-15, not a windows-1252 alias.
        let latin9 = charset_encoding("ISO_IR 203");
        assert_eq!(latin9.name(), "ISO-8859-15");
        let text = "€ŠšŽžŒœŸ";
        let bytes = encode_multi_charset(text, latin9, &[], false);
        assert_eq!(
            bytes,
            vec![0xA4, 0xA6, 0xA8, 0xB4, 0xB8, 0xBC, 0xBD, 0xBE],
            "exact Latin-9 byte positions"
        );
        assert_eq!(decode_multi_charset(&bytes, latin9, false), text);
        assert!(is_defined_charset_term("ISO_IR 203"));
        assert!(is_defined_charset_term("ISO 2022 IR 203"));
        assert_eq!(
            iso2022_designator_for_term("ISO 2022 IR 203"),
            Some(&b"\x1B-b"[..]),
            "PS3.3 C.12-3: ESC 02/13 06/02"
        );
        let as_2022 = encode_multi_charset_with(
            "€",
            charset_encoding("ISO 2022 IR 203"),
            &[],
            false,
            iso2022_designator_for_term("ISO 2022 IR 203"),
        );
        assert_eq!(as_2022, vec![0x1B, 0x2D, 0x62, 0xA4]);
        assert_eq!(
            decode_multi_charset(&as_2022, charset_encoding("ISO_IR 6"), false),
            "€"
        );
        // Switching between the Latin-1 first charset and the Latin-9 alternate.
        let latin1 = charset_encoding("ISO_IR 100");
        let bytes = encode_multi_charset("café€", latin1, &[latin9], false);
        assert_eq!(bytes, vec![b'c', b'a', b'f', 0x1B, 0x2D, 0x62, 0xE9, 0xA4]);
        assert_eq!(decode_multi_charset(&bytes, latin1, false), "café€");
    }

    #[test]
    fn iso_ir_100_and_148_reject_windows_code_page_only_characters() {
        // ISO_IR 100 is ISO-8859-1, not windows-1252: € must not become 0x80.
        let latin1 = charset_encoding("ISO_IR 100");
        assert_eq!(encode_multi_charset("€", latin1, &[], false), b"?");
        let bytes = encode_multi_charset("café€", latin1, &[], false);
        assert_eq!(bytes, [b'c', b'a', b'f', 0xE9, b'?']);
        assert!(!bytes.contains(&0x80), "no windows-1252 byte on the wire");
        assert_eq!(
            encode_multi_charset("café", latin1, &[], false),
            [b'c', b'a', b'f', 0xE9]
        );
        // A declared alternate that can represent € is preferred and designated.
        let latin9 = charset_encoding("ISO 2022 IR 203");
        assert_eq!(
            encode_multi_charset("€", latin1, &[latin9], false),
            vec![0x1B, 0x2D, 0x62, 0xA4]
        );

        // ISO_IR 148 is ISO-8859-9 (Latin-5), not windows-1254.
        let latin5 = charset_encoding("ISO_IR 148");
        assert_eq!(latin5.name(), "windows-1254", "WHATWG alias");
        assert_eq!(encode_multi_charset("€", latin5, &[], false), b"?");
        assert_eq!(encode_multi_charset("Ş", latin5, &[], false), [0xDE]);
        assert_eq!(encode_multi_charset("ğ", latin5, &[], false), [0xF0]);
        // Ð is Latin-1 only; Latin-5 assigns 0xD0 to Ğ.
        assert_eq!(encode_multi_charset("Ð", latin5, &[], false), b"?");
    }

    #[test]
    fn iso_ir_149_is_not_a_defined_term_but_decodes_leniently() {
        assert!(!is_defined_charset_term("ISO_IR 149"));
        assert!(is_defined_charset_term("ISO 2022 IR 149"));
        // Lenient decode compatibility for legacy files using the undefined term.
        assert!(is_known_charset("ISO_IR 149"));
        assert_eq!(charset_encoding("ISO_IR 149").name(), "EUC-KR");
        assert_eq!(
            decode_multi_charset(&[0xB0, 0xA1], charset_encoding("ISO_IR 149"), false),
            "가"
        );
    }

    #[test]
    fn iso_ir_13_write_guard_rejects_double_byte_jis_x_0208() {
        let ir13 = charset_encoding("ISO_IR 13");
        // JIS X 0201 only: kanji are rejected instead of becoming Shift_JIS pairs.
        let bytes = encode_multi_charset("漢字", ir13, &[], false);
        assert_eq!(bytes, b"??");
        // ASCII and half-width katakana remain in the repertoire.
        assert_eq!(encode_multi_charset("Aｱ", ir13, &[], false), [0x41, 0xB1]);
        assert_eq!(decode_multi_charset(&[0x41, 0xB1], ir13, false), "Aｱ");

        // A declared ISO 2022 IR 13 term uses the same strict run.
        let katakana = charset_encoding("ISO 2022 IR 13");
        let designator = iso2022_designator_for_term("ISO 2022 IR 13");
        let bytes = encode_multi_charset_with("漢字", katakana, &[], false, designator);
        assert_eq!(bytes, [0x1B, 0x29, 0x49, b'?', b'?']);

        // Kanji can still reach the wire through the JIS X 0208 alternate.
        let jis = charset_encoding("ISO 2022 IR 87");
        let bytes = encode_multi_charset_with("漢字", katakana, &[jis], false, designator);
        assert!(
            bytes.windows(3).any(|w| w == b"\x1B$B"),
            "JIS X 0208 is designated: {bytes:02X?}"
        );
        assert!(
            !bytes
                .windows(2)
                .any(|w| w == b"\x93\xFA" || w == b"\x8A\xBF" || w == b"\x8E\x9A"),
            "no Shift_JIS double-byte kanji under IR 13: {bytes:02X?}"
        );
        assert_eq!(decode_multi_charset(&bytes, katakana, false), "漢字");

        // A parse-time Shift_JIS fallback is not a declared IR 13 term and keeps
        // double-byte encoding so legacy files still round-trip (H1).
        let bytes = encode_multi_charset_declared("日本", ir13, &[], true, None, false, false);
        assert_eq!(bytes, [0x93, 0xFA, 0x96, 0x7B]);
    }

    #[test]
    fn encoder_reinserts_iso2022_designation_after_backslash() {
        // PS3.5 §6.1.2.5.3: the value-1 charset is active at `\`, and the
        // alternate's escape sequence is required again before its first use
        // in the next value.
        let korean = charset_encoding("ISO 2022 IR 149");
        let designator = iso2022_designator_for_term("ISO 2022 IR 149").unwrap();
        let ga_na = korean.encode("가나").0.into_owned();
        let mut expected = Vec::new();
        expected.extend_from_slice(designator);
        expected.extend_from_slice(&ga_na);
        expected.push(b'\\');
        expected.extend_from_slice(designator);
        expected.extend_from_slice(&ga_na);
        for pn in [false, true] {
            let bytes = encode_multi_charset_with("가나\\가나", korean, &[], pn, Some(designator));
            assert_eq!(bytes, expected, "primary-designator path, pn={pn}");
            assert!(
                bytes
                    .windows(5)
                    .any(|w| w == [0x5C, 0x1B, 0x24, 0x29, 0x43]),
                "ESC $) C must follow the 05/12 separator: {bytes:02X?}"
            );
            assert_eq!(
                decode_multi_charset(&bytes, charset_encoding("ISO_IR 6"), pn),
                "가나\\가나"
            );
        }

        // Fallback path: first charset is ASCII, Korean comes from the alternate.
        let ascii = charset_encoding("ISO_IR 6");
        let bytes = encode_multi_charset("가\\나", ascii, &[korean], false);
        let mut expected = vec![0x1B, 0x24, 0x29, 0x43];
        expected.extend_from_slice(&korean.encode("가").0);
        expected.push(b'\\');
        expected.extend_from_slice(&[0x1B, 0x24, 0x29, 0x43]);
        expected.extend_from_slice(&korean.encode("나").0);
        assert_eq!(bytes, expected, "fallback path");
        assert!(bytes
            .windows(5)
            .any(|w| w == [0x5C, 0x1B, 0x24, 0x29, 0x43]));
        assert_eq!(decode_multi_charset(&bytes, ascii, false), "가\\나");
    }

    #[test]
    fn decoder_resets_to_first_charset_at_backslash() {
        let ascii = charset_encoding("ISO_IR 6");
        // ESC $) C 0x30 0x21 is 가 in the 7-bit IR 149 form. After the
        // backslash the value-1 charset is active again until re-designated.
        let bytes = [0x1B, 0x24, 0x29, 0x43, 0x30, 0x21, 0x5C, 0x30, 0x21];
        assert_eq!(decode_multi_charset(&bytes, ascii, false), "가\\0!");
        let mut redesigned = bytes.to_vec();
        redesigned.splice(7..7, [0x1B, 0x24, 0x29, 0x43]);
        assert_eq!(decode_multi_charset(&redesigned, ascii, false), "가\\가");
    }

    #[test]
    fn single_value_text_vrs_keep_a_literal_backslash() {
        let ascii = charset_encoding("ISO_IR 6");
        let cyrillic = charset_encoding("ISO 2022 IR 144");
        // ESC - L designates ISO 2022 IR 144; B6 is Ж and 5C is a literal
        // backslash inside the same LT value (PS3.5 §6.1.2.5.3).
        let bytes = [0x1B, 0x2D, 0x4C, 0xB6, 0x5C, 0xB6];
        for vr in [Vr::Lt, Vr::St, Vr::Ut] {
            assert_eq!(
                decode_multi_charset_for_vr(&bytes, ascii, vr),
                "Ж\\Ж",
                "{vr:?}"
            );
            assert_eq!(
                encode_multi_charset_declared_for_vr(
                    "Ж\\Ж",
                    ascii,
                    &[cyrillic],
                    vr,
                    None,
                    false,
                    false
                ),
                bytes,
                "{vr:?}"
            );
        }
        // A multi-valued VR still resets at the separator.
        assert_eq!(
            decode_multi_charset_for_vr(&bytes, ascii, Vr::Lo),
            "Ж\\¶",
            "the second value stays in the first charset"
        );
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    #[test]
    fn gb18030_pair_length_covers_two_and_four_byte_sequences() {
        // a 0x30-0x39 second byte is the four-byte GB18030 form
        assert_eq!(dbcs_pair_len("gb18030", 0x81, Some(0x30)), Some(4));
        // any other trail is a normal two-byte character
        assert_eq!(dbcs_pair_len("gb18030", 0x81, Some(0x40)), Some(2));
        // a non-lead byte never starts a pair
        assert_eq!(dbcs_pair_len("gb18030", 0x20, Some(0x40)), None);
    }

    #[test]
    fn escape_sequence_len_requires_an_escape_prefix() {
        // not 0x1B: no sequence
        assert_eq!(escape_sequence_len(&[0x00], 0), None);
    }
}
