//! Value validation (VAL-01..03).
//!
//! Layering: global switch × per-dataset flag × RAII scope guard. File
//! parsing runs with validation off (read-tolerant policy).

use crate::error::{Error, TagRef, ValidationFailure};
use crate::model::dicom_datetime::{
    dt_range_is_reversed, find_dt_range_separator, parse_da, parse_dt, parse_tm,
};
use crate::model::element::{DicomElement, ElementValue};
use crate::model::vr::Vr;
use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};

static VALIDATION_ENABLED: AtomicBool = AtomicBool::new(true);

// IO-07: a scope guard disables validation for the *current thread* only. Keeping
// a depth here (rather than saving/restoring the global flag) means overlapping
// guards on different threads cannot clobber the shared switch or leave it off.
thread_local! {
    static SCOPE_DISABLE_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Global validation switch (default on).
pub fn set_validation_enabled(on: bool) {
    VALIDATION_ENABLED.store(on, Ordering::SeqCst);
}

/// True when validation runs on the calling thread: no scope guard is active
/// there and the global switch is on.
pub fn validation_enabled() -> bool {
    if SCOPE_DISABLE_DEPTH.with(Cell::get) > 0 {
        return false;
    }
    VALIDATION_ENABLED.load(Ordering::SeqCst)
}

/// RAII scope guard: disables validation on this thread until dropped (VAL-03).
#[derive(Debug)]
pub struct ValidationScopeGuard {
    // a thread-local depth must be unwound on the thread that set it
    _not_send: PhantomData<*const ()>,
}

impl ValidationScopeGuard {
    /// Disables validation on the current thread until the guard is dropped;
    /// guards nest, and the setting is restored when the outermost one drops.
    pub fn validation_off() -> Self {
        SCOPE_DISABLE_DEPTH.with(|depth| depth.set(depth.get().saturating_add(1)));
        ValidationScopeGuard {
            _not_send: PhantomData,
        }
    }
}

impl Drop for ValidationScopeGuard {
    fn drop(&mut self) {
        SCOPE_DISABLE_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Whether validation should run given the dataset-level flag.
pub fn should_validate(dataset_flag: bool) -> bool {
    dataset_flag && validation_enabled()
}

fn fail(vr: Vr, content: &str, reason: impl Into<String>) -> String {
    // include the VR and a bounded prefix of the value: "not a valid DA value"
    // alone does not tell a caller which element or what was in it.
    // One pass: cut at the 33rd character (if any) and reuse that as the
    // ellipsis signal, instead of counting the value twice.
    const SHOWN_CHARS: usize = 32;
    let mut end = content.len();
    let mut truncated = false;
    for (count, (index, _)) in content.char_indices().enumerate() {
        if count == SHOWN_CHARS {
            end = index;
            truncated = true;
            break;
        }
    }
    let ellipsis = if truncated { "…" } else { "" };
    format!(
        "{vr:?} \"{}{ellipsis}\": {}",
        &content[..end],
        reason.into()
    )
}

/// True when `s` has more than `limit` characters, stopped at `limit + 1`.
fn longer_than(s: &str, limit: usize) -> bool {
    s.chars().take(limit + 1).count() > limit
}

/// One DA component: a real calendar date `YYYYMMDD`.
fn validate_da_component(part: &str) -> Result<(), String> {
    let part = part.trim_end_matches(' ');
    if part.len() != 8 || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err("expected YYYYMMDD".into());
    }
    // IO-09: `parse_da` validates the real calendar (month 1-12, day valid
    // for the month/leap year), rejecting 20240000 / 20240231.
    parse_da(part)
        .map(|_| ())
        .map_err(|_| "not a valid calendar date".to_string())
}

/// DA per PS3.3 C.3.1 / fo-dicom `ValidateDA`: one or two `YYYYMMDD`
/// components joined by a single `-`, trailing spaces tolerated, and every
/// component a real calendar date. PS3.4 C.2.2.2.5 query ranges may omit one
/// end (`-20240305` or `20240305-`), but never both. Partial dates (`YYYY`,
/// `YYYYMM`), `.`/`/` separators and month/day `00` are not conformant, even
/// though the tolerant `parse_da` accepts the partial forms.
fn validate_da(content: &str) -> Result<(), String> {
    let mut parts = content.split('-');
    let first = parts.next().unwrap_or("").trim_end_matches(' ');
    let second = parts.next().map(|p| p.trim_end_matches(' '));
    if parts.next().is_some() {
        return Err("more than one range separator".into());
    }
    if first.is_empty() && second.unwrap_or("").is_empty() {
        // rejects "-" and an empty value: a range needs at least one end
        return Err("missing date component".into());
    }
    if !first.is_empty() {
        validate_da_component(first)?;
    }
    // a trailing separator ("YYYYMMDD-") is an open range too
    if let Some(second) = second {
        if !second.is_empty() {
            validate_da_component(second)?;
            // PS3.3 C.3.1: a range starts at or before it ends. Both sides are
            // fixed-width YYYYMMDD, so the byte order is chronological.
            if !first.is_empty() && first > second {
                return Err("range ends before it begins".into());
            }
        }
    }
    Ok(())
}

/// DS per PS3.3 C.3.4 / fo-dicom `DecimalStringRegex`:
/// `[+-]?((\d+(\.\d*)?)|(\.\d+))([eE][-+]?\d+)?`.
fn validate_ds(content: &str) -> Result<(), String> {
    let s = content.trim();
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let before = count_digits(bytes, &mut i);
    let mut after = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        after = count_digits(bytes, &mut i);
    }
    if before == 0 && after == 0 {
        return Err("no digits".into());
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        if count_digits(bytes, &mut i) == 0 {
            return Err("empty exponent".into());
        }
    }
    if i != bytes.len() {
        return Err("trailing characters".into());
    }
    Ok(())
}

fn count_digits(bytes: &[u8], i: &mut usize) -> usize {
    let start = *i;
    while *i < bytes.len() && bytes[*i].is_ascii_digit() {
        *i += 1;
    }
    *i - start
}

/// IS per PS3.3 C.3.5 / fo-dicom `ValidateIS`: optional sign, digits only,
/// at most 12 bytes, fits a 32-bit integer.
fn validate_is(content: &str) -> Result<(), String> {
    if content.len() > 12 {
        return Err("length exceeds 12".into());
    }
    let s = content.trim();
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
        return Err("expected [+-]?digits".into());
    }
    if s.parse::<i32>().is_err() {
        return Err("does not fit a 32-bit integer".into());
    }
    Ok(())
}

/// One TM component per PS3.5 §6.2: `HH[MM[SS[.F{1,6}]]]`. The ACR-NEMA forms
/// `HH:MM:SS` and `HH.MM.SS` are not conformant and are rejected here even
/// though the tolerant `parse_tm` accepts them.
fn validate_tm_component(part: &str) -> Result<(), String> {
    let part = part.trim_end_matches(' ');
    let (main, fraction) = match part.split_once('.') {
        Some((main, fraction)) => (main, Some(fraction)),
        None => (part, None),
    };
    if !matches!(main.len(), 2 | 4 | 6) || !main.bytes().all(|b| b.is_ascii_digit()) {
        return Err("expected HH[MM[SS]]".into());
    }
    if let Some(fraction) = fraction {
        // PS3.5: the fractional part only follows seconds and has 1-6 digits.
        if main.len() != 6
            || fraction.is_empty()
            || fraction.len() > 6
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("fraction needs SS and 1-6 digits".into());
        }
    }
    // PS3.5 §6.2: second 60 is the leap second and is valid; the parser
    // represents it as chrono's 59 s plus >= 1e9 ns leap second.
    parse_tm(main)
        .map(|_| ())
        .map_err(|_| "not a valid time".to_string())
}

/// TM per PS3.5 §6.2: a single value or a `-` range of single values.
/// PS3.4 C.2.2.2.5 query ranges may omit the start (`-103000`) or the end.
fn validate_tm(content: &str) -> Result<(), String> {
    let trimmed = content.trim_end_matches(' ');
    let mut parts = trimmed.split('-');
    let first = parts.next().unwrap_or("");
    let second = parts.next();
    if parts.next().is_some() {
        return Err("more than one range separator".into());
    }
    if first.is_empty() && second.unwrap_or("").is_empty() {
        return Err("missing time component".into());
    }
    if !first.is_empty() {
        validate_tm_component(first)?;
    }
    match second {
        // a trailing separator ("0900-") is an open range
        Some("") | None => Ok(()),
        Some(second) => {
            validate_tm_component(second)?;
            // PS3.3 C.3.2: a range starts at or before it ends. Components of
            // different precision are not comparable (0900 could mean 09:00:xx),
            // so only two complete HHMMSS values are ordered. Parsing keeps the
            // fraction so .9 > .10 and .10 == .1.
            let complete = |part: &str| {
                let part = part.trim_end_matches(' ');
                let main = part.split('.').next().unwrap_or("");
                if main.len() == 6 {
                    parse_tm(part).ok().map(|range| range.min)
                } else {
                    None
                }
            };
            if !first.is_empty() {
                if let (Some(start), Some(end)) = (complete(first), complete(second)) {
                    if start > end {
                        return Err("range ends before it begins".into());
                    }
                }
            }
            Ok(())
        }
    }
}

/// One DT component per PS3.5 Table 6.2-1:
/// `YYYY[MM[DD[HH[MM[SS[.F{1,6}]]]]]]` followed by an optional UTC offset.
/// The conformant offset is a bare `+HHMM`/`-HHMM` (the standard's `&ZZXX`
/// notation uses `&` as a placeholder for the sign); the legacy `&±HHMM`
/// spelling is still accepted on input. Dotted/slashed dates are ACR-NEMA
/// forms, not conformant DT.
fn validate_dt_component(part: &str) -> Result<(), String> {
    let part = part.trim_end_matches(' ');
    let (body, offset) = match part.split_once('&') {
        Some((body, offset)) => (body, Some(offset)),
        // A trailing 5-byte `[+-]HHMM` after a complete datetime is the offset,
        // not a range separator (callers strip it before splitting ranges).
        None => match trailing_dt_offset(part) {
            Some((body, offset)) => (body, Some(offset)),
            None => (part, None),
        },
    };
    validate_dt_body(body)?;
    if let Some(offset) = offset {
        let mut chars = offset.chars();
        let sign = match chars.next() {
            Some('+') => 1i32,
            Some('-') => -1i32,
            _ => return Err("UTC offset must start with + or -".into()),
        };
        let nums: String = chars.collect();
        // PS3.5 Table 6.2-1: the offset suffix, if present, contains 4 digits
        // (HHMM). Two-digit offsets are not conformant.
        if nums.len() != 4 || !nums.bytes().all(|b| b.is_ascii_digit()) {
            return Err("UTC offset needs 4 digits".into());
        }
        let hour: i32 = nums[..2]
            .parse()
            .map_err(|_| "UTC offset hour".to_string())?;
        let minute: i32 = if nums.len() == 4 {
            nums[2..]
                .parse()
                .map_err(|_| "UTC offset minute".to_string())?
        } else {
            0
        };
        // PS3.5 Table 6.2-1: -0000 (negative zero) is not a legal offset.
        if sign < 0 && hour == 0 && minute == 0 {
            return Err("UTC offset -0000 is not allowed".into());
        }
        // PS3.3 §6.2: positive offsets cap at 14h, negative at 12h.
        let max = if sign > 0 { 14 } else { 12 };
        if hour > max || minute > 59 || (hour == max && minute != 0) {
            return Err("UTC offset out of range".into());
        }
    }
    Ok(())
}

/// Splits a trailing bare `[+-]HHMM` offset (5 bytes) off `part`.
///
/// PS3.5 Table 6.2-1: the offset may be included regardless of null
/// components, so any valid DT body precision can carry it (e.g.
/// `2007-0500`). The body must still be a well-formed DT body; a value like
/// `2024-2025` is therefore only an offset when `-2025` is a legal offset,
/// and otherwise falls through to range parsing.
fn trailing_dt_offset(part: &str) -> Option<(&str, &str)> {
    let bytes = part.as_bytes();
    if bytes.len() > 5
        && matches!(bytes[bytes.len() - 5], b'+' | b'-')
        && bytes[bytes.len() - 4..].iter().all(|b| b.is_ascii_digit())
    {
        let body = &part[..bytes.len() - 5];
        if is_dt_body_shape(body) {
            return Some((body, &part[bytes.len() - 5..]));
        }
    }
    None
}

/// Whether `body` has the shape of a DT body (any allowed precision plus an
/// optional fraction after seconds).
fn is_dt_body_shape(body: &str) -> bool {
    let (digits, fraction) = match body.split_once('.') {
        Some((digits, fraction)) => (digits, Some(fraction)),
        None => (body, None),
    };
    if !matches!(digits.len(), 4 | 6 | 8 | 10 | 12 | 14)
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    match fraction {
        Some(fraction) => {
            digits.len() == 14
                && !fraction.is_empty()
                && fraction.len() <= 6
                && fraction.bytes().all(|b| b.is_ascii_digit())
        }
        None => true,
    }
}

/// The date/time body of a DT component: digits and an optional 1-6 digit
/// fraction after seconds.
fn validate_dt_body(body: &str) -> Result<(), String> {
    let (digits, fraction) = match body.split_once('.') {
        Some((digits, fraction)) => (digits, Some(fraction)),
        None => (body, None),
    };
    if !matches!(digits.len(), 4 | 6 | 8 | 10 | 12 | 14)
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("expected YYYY[MM[DD[HH[MM[SS]]]]]".into());
    }
    if let Some(fraction) = fraction {
        if digits.len() != 14
            || fraction.is_empty()
            || fraction.len() > 6
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("fraction needs seconds and 1-6 digits".into());
        }
    }
    // the tolerant parser validates the calendar date and the clock ranges
    parse_dt(digits).map_err(|_| "not a valid date or time".to_string())?;
    Ok(())
}

/// DT per PS3.5 Table 6.2-1: a single value or a `-` range. The separator is
/// whichever `-` leaves two valid single components, so an offset's `-` sign
/// (legacy `&-HHMM` or the conformant trailing `-HHMM`) is not mistaken for it.
fn validate_dt(content: &str) -> Result<(), String> {
    fn valid_component(part: &str) -> bool {
        validate_dt_component(part).is_ok()
    }
    let trimmed = content.trim_end_matches(' ');
    // A single value can carry an offset after any precision. Try that first.
    if validate_dt_component(trimmed).is_ok() {
        return Ok(());
    }
    // PS3.5 Table 6.2-1 forbids the -0000 offset: a date/time followed by it
    // is that invalid offset, not a range ending in year 0000.
    if trimmed.ends_with("-0000") {
        return Err("UTC offset -0000 is not allowed".into());
    }
    let Some(index) = find_dt_range_separator(trimmed, true, true, valid_component) else {
        return validate_dt_component(trimmed);
    };
    let first = &trimmed[..index];
    let second = &trimmed[index + 1..];
    if first.is_empty() && second.is_empty() {
        return Err("missing date/time component".into());
    }
    if !first.is_empty() {
        validate_dt_component(first)?;
    }
    if second.is_empty() {
        return Ok(());
    }
    validate_dt_component(second)?;
    if !first.is_empty() {
        // PS3.4 C.2.2.2.5.3: compare endpoints accounting for offsets when both
        // carry one, else compare local date/time. Mixed offsets stay unordered.
        let start_text = first.trim_end_matches(' ');
        let end_text = second.trim_end_matches(' ');
        if let (Ok(start), Ok(end)) = (parse_dt(start_text), parse_dt(end_text)) {
            if dt_range_is_reversed(start.min, end.min) {
                return Err("range ends before it begins".into());
            }
        }
    }
    Ok(())
}

/// Validates a stored (non-query) DA, TM or DT value: the same single-component
/// grammar as [`validate_single`], but no query range (PS3.4 C.2.2.2.5 ranges
/// belong to queries only) and no legacy `&` DT offset (PS3.5 Table 6.2-1
/// spells the offset as bare `±HHMM`). A valid negative offset such as
/// `20240305103000-0500` remains accepted.
pub(crate) fn validate_stored_temporal(vr: Vr, content: &str) -> Result<(), String> {
    let content = content.trim_end_matches(' ');
    let result = match vr {
        Vr::Da => validate_da_component(content),
        Vr::Tm => validate_tm_component(content),
        Vr::Dt => {
            if content.contains('&') {
                Err("legacy '&' UTC offset is not allowed in a stored DT".into())
            } else {
                validate_dt_component(content)
            }
        }
        _ => return Err(format!("{vr:?} is not a stored temporal VR")),
    };
    result.map_err(|reason| fail(vr, content, reason))
}

/// Trims and validates one component of an AE value (PS3.5 Table 6.2-1).
///
/// Leading and trailing spaces/NUL padding are insignificant, but an empty or
/// all-blank component is not a legal AE value, and a value must stay within
/// the 16-byte printable Default Character Repertoire without a backslash.
pub(crate) fn validate_ae_component(content: &str) -> Result<&str, &'static str> {
    let value = crate::model::padding::trim_ae_title(content);
    if value.is_empty() {
        return Err("is empty or consists only of spaces");
    }
    if longer_than(value, 16) {
        return Err("exceeds the 16-byte limit");
    }
    if value.chars().any(|c| {
        let code = c as u32;
        !(0x20..=0x7E).contains(&code) || c == '\\'
    }) {
        return Err(
            "contains a character outside the printable Default Character Repertoire or a backslash",
        );
    }
    Ok(value)
}

/// Validates one `\`-separated value per its VR rules (VAL-01).
pub fn validate_single(vr: Vr, content: &str) -> Result<(), String> {
    if content.is_empty() {
        return Ok(()); // empty values always validate
    }
    let has_control = |s: &str, allow_esc: bool| {
        s.chars().any(|c| {
            let code = c as u32;
            if allow_esc && code == 0x1B {
                return false;
            }
            // 0x7F (DEL) is a control character too (PS3.5 §6.1.3).
            code < 0x20 || code == 0x7F
        })
    };
    let no_backslash = |s: &str| !s.contains('\\');
    match vr {
        Vr::Ae => validate_ae_component(content)
            .map(|_| ())
            .map_err(|reason| fail(vr, content, reason)),
        Vr::As => {
            let b = content.as_bytes();
            if b.len() == 4
                && b[..3].iter().all(|c| c.is_ascii_digit())
                && matches!(b[3], b'D' | b'W' | b'M' | b'Y')
            {
                Ok(())
            } else {
                Err(fail(vr, content, "expected \\d{3}[DWMY]"))
            }
        }
        Vr::Cs => {
            if longer_than(content, 16) {
                return Err(fail(vr, content, "length exceeds 16"));
            }
            if !content
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == ' ')
            {
                return Err(fail(vr, content, "characters outside [A-Z0-9_ ]"));
            }
            Ok(())
        }
        Vr::Da => validate_da(content).map_err(|reason| fail(vr, content, reason)),
        Vr::Ds => {
            if longer_than(content, 16) {
                return Err(fail(vr, content, "length exceeds 16"));
            }
            validate_ds(content).map_err(|reason| fail(vr, content, reason))
        }
        Vr::Dt => validate_dt(content).map_err(|reason| fail(vr, content, reason)),
        Vr::Is => validate_is(content).map_err(|reason| fail(vr, content, reason)),
        Vr::Lo => {
            if longer_than(content, 64) {
                return Err(fail(vr, content, "length exceeds 64"));
            }
            if !no_backslash(content) || has_control(content, true) {
                return Err(fail(vr, content, "backslash or control character"));
            }
            Ok(())
        }
        Vr::Lt => {
            if longer_than(content, 10240) {
                return Err(fail(vr, content, "length exceeds 10240"));
            }
            validate_text_controls(vr, content)
        }
        Vr::Pn => {
            let mut group_count = 0usize;
            for g in content.split('=') {
                group_count += 1;
                if group_count > 3 {
                    return Err(fail(vr, content, "more than three name groups"));
                }
                if longer_than(g, 64) {
                    return Err(fail(vr, content, "group length exceeds 64"));
                }
                if g.split('^').nth(5).is_some() {
                    return Err(fail(vr, content, "more than five components"));
                }
                if has_control(g, true) {
                    return Err(fail(vr, content, "control character"));
                }
            }
            Ok(())
        }
        Vr::Sh => {
            if longer_than(content, 16) {
                return Err(fail(vr, content, "length exceeds 16"));
            }
            if !no_backslash(content) || has_control(content, true) {
                return Err(fail(vr, content, "backslash or control character"));
            }
            Ok(())
        }
        Vr::St => {
            if longer_than(content, 1024) {
                return Err(fail(vr, content, "length exceeds 1024"));
            }
            validate_text_controls(vr, content)
        }
        Vr::Ut => validate_text_controls(vr, content),
        Vr::Tm => validate_tm(content).map_err(|reason| fail(vr, content, reason)),
        Vr::Ui => {
            if longer_than(content, 64) {
                return Err(fail(vr, content, "length exceeds 64"));
            }
            // PS3.5 Table 6.2-1: only "0"-"9" and ".", no spaces; the value
            // field may carry one trailing NULL that is only there to make an
            // odd-length value even.
            let (value, padded) = match content.strip_suffix('\0') {
                Some(value) => (value, true),
                None => (content, false),
            };
            if value.contains('\0') {
                return Err(fail(vr, content, "embedded or repeated NUL padding"));
            }
            if padded && value.len() % 2 == 0 {
                return Err(fail(
                    vr,
                    content,
                    "NUL padding is only needed after an odd-length UID",
                ));
            }
            if content.contains(' ') {
                return Err(fail(vr, content, "spaces are not allowed in a UID"));
            }
            if !crate::model::uid::Uid::is_valid(value) {
                return Err(fail(vr, content, "not a valid UID"));
            }
            Ok(())
        }
        // Unlimited Characters: free text; PS3.5 Table 6.2-1 permits control
        // characters only for ESC (used by ISO 2022 escape sequences). The
        // backslash is the multi-value delimiter and is split out by
        // validate_string.
        Vr::Uc => {
            if content.chars().any(|c| {
                let code = c as u32;
                (code < 0x20 && code != 0x1B) || code == 0x7F
            }) {
                return Err(fail(vr, content, "control character other than ESC"));
            }
            Ok(())
        }
        Vr::Ur => {
            // PS3.5 Table 6.2-1: UR is the RFC 3986 subset of the Default
            // Character Repertoire, "plus the space (20H) character permitted
            // only as trailing padding"; characters outside that set must be
            // percent-encoded by the caller, and the backslash is not a legal
            // URI character (the table says so explicitly).
            if !content.is_ascii() {
                return Err(fail(
                    vr,
                    content,
                    "non-ASCII URI (characters outside RFC 3986 must be percent-encoded)",
                ));
            }
            if content.contains('\\') {
                return Err(fail(vr, content, "URI contains a backslash"));
            }
            validate_text_controls(vr, content)?;
            let body = content.trim_end_matches(' ');
            // A trailing pad space is the only space a URI may carry; every
            // other control character (ESC included, which the text VRs allow
            // for ISO 2022) is outside the RFC 3986 subset.
            if body.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(fail(
                    vr,
                    content,
                    "URI contains embedded or leading whitespace",
                ));
            }
            Ok(())
        }
        // VRs without string validators: AE-family rules cover the rest
        _ => Ok(()),
    }
}

fn validate_text_controls(vr: Vr, content: &str) -> Result<(), String> {
    if content.chars().any(|c| {
        (c < '\u{20}' || c == '\u{7f}') && !matches!(c, '\r' | '\n' | '\t' | '\u{c}' | '\u{1b}')
    }) {
        return Err(fail(vr, content, "control character"));
    }
    Ok(())
}

/// Validates every value of an element's string form, respecting single-value VRs.
pub fn validate_string(vr: Vr, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Ok(());
    }
    if vr == Vr::Ui {
        // PS3.5 Table 6.2-1 / §6.4: UI NUL padding is a property of the whole
        // value field, so its parity includes the `\` delimiters. At most one
        // trailing NUL is allowed, and only after an odd-length value field.
        let (field, padded) = match value.strip_suffix('\0') {
            Some(field) => (field, true),
            None => (value, false),
        };
        if field.contains('\0') {
            return Err(fail(vr, value, "embedded or repeated NUL padding"));
        }
        if padded && field.len() % 2 == 0 {
            return Err(fail(
                vr,
                value,
                "NUL padding is only needed after an odd-length value field",
            ));
        }
        let mut parts = field.split('\\').peekable();
        while let Some(part) = parts.next() {
            if part.is_empty() {
                return Err(fail(vr, value, "empty value component"));
            }
            // For the last UID, the trailing NUL counts toward its 64-byte limit.
            if padded && parts.peek().is_none() && longer_than(part, 63) {
                return Err(fail(vr, part, "length exceeds 64"));
            }
            validate_single(vr, part)?;
        }
        return Ok(());
    }
    for part in value.split(|c| c == '\\' && vr.is_multi_value()) {
        if matches!(vr, Vr::Ae) && part.is_empty() {
            return Err(fail(vr, value, "empty value component"));
        }
        validate_single(vr, part)?;
    }
    Ok(())
}

/// VM check against the dictionary entry (VAL-02): private tags, the Other
/// family (OB..OV), UC, UN and empty elements are exempt.
pub fn validate_vm(element: &DicomElement) -> Result<(), String> {
    if element.is_empty() {
        return Ok(());
    }
    let tag = element.tag();
    if tag.is_private() {
        return Ok(());
    }
    if matches!(
        element.vr(),
        Vr::Ob | Vr::Od | Vr::Of | Vr::Ol | Vr::Ov | Vr::Ow | Vr::Uc | Vr::Un
    ) {
        return Ok(());
    }
    let entry = crate::model::dictionary::dictionary().entry(tag);
    let count = element.count();
    if entry.vm.matches(count) {
        Ok(())
    } else {
        Err(format!(
            "value count {count} violates VM {} for {}",
            entry.vm, entry.name
        ))
    }
}

/// Full element validation: string rules (VAL-01) + VM rules (VAL-02).
/// Returns a [`ValidationFailure`]-shaped error.
/// Byte-backed strings are materialized so their values and VM are checked.
pub fn validate_element(element: &DicomElement) -> Result<(), Error> {
    let tag_ref = TagRef(element.tag().group(), element.tag().element());
    if element.tag().is_private_creator_slot() {
        let failure = |content: String, reason: String| {
            Error::Validation(ValidationFailure {
                tag: tag_ref,
                vr: element.vr().code(),
                content,
                reason,
            })
        };
        if let Err(reason) = validate_private_creator_vr(element.vr()) {
            return Err(failure(String::new(), reason));
        }
        match element.value() {
            ElementValue::Str(s) => {
                validate_private_creator_bytes(s.as_bytes())
                    .map_err(|reason| failure(s.clone(), reason.to_string()))?;
            }
            ElementValue::Bytes(buffer) => {
                validate_private_creator_size(buffer.size()).map_err(|reason| {
                    failure(format!("{} bytes", buffer.size()), reason.to_string())
                })?;
                let bytes = buffer.data()?;
                validate_private_creator_bytes(&bytes).map_err(|reason| {
                    failure(
                        String::from_utf8_lossy(&bytes).into_owned(),
                        reason.to_string(),
                    )
                })?;
            }
        }
        return Ok(());
    }
    // A binary numeric/AT value must be a whole number of VR units; otherwise
    // the writer would pad or truncate it into a different value.
    if matches!(
        element.vr(),
        Vr::Us
            | Vr::Ss
            | Vr::Ul
            | Vr::Sl
            | Vr::Uv
            | Vr::Sv
            | Vr::Fl
            | Vr::Fd
            | Vr::At
            | Vr::Ol
            | Vr::Ov
            | Vr::Of
            | Vr::Od
    ) {
        if let Some(buffer) = element.value().as_buffer() {
            let unit = element.vr().unit_size() as u64;
            let size = buffer.size();
            if unit > 0 && size % unit != 0 {
                return Err(Error::Validation(ValidationFailure {
                    tag: tag_ref,
                    vr: element.vr().code(),
                    content: format!("{size} bytes"),
                    reason: format!("length is not a multiple of the {unit}-byte VR unit"),
                }));
            }
        }
    }
    if element.vr().is_string()
        && matches!(
            element.value(),
            crate::model::element::ElementValue::Bytes(_)
        )
    {
        let decoded = DicomElement::new_str(
            element.tag().clone(),
            element.vr(),
            element.get::<String>(None)?,
        );
        return validate_element(&decoded);
    }
    if let ElementValue::Str(s) = element.value() {
        validate_string(element.vr(), s).map_err(|reason| {
            Error::Validation(ValidationFailure {
                tag: tag_ref,
                vr: element.vr().code(),
                content: s.clone(),
                reason,
            })
        })?;
        // PS3.3 C.12.1.1.2: every Specific Character Set value must be a Defined
        // Term, exactly (spaces around a term are trimmed). A zero-length first
        // value means the default repertoire; any other term must match the
        // registry's spelling, not a normalized variant.
        if element.tag() == &crate::model::tag::Tag::SPECIFIC_CHARACTER_SET {
            validate_specific_character_set(s).map_err(|reason| {
                Error::Validation(ValidationFailure {
                    tag: tag_ref,
                    vr: element.vr().code(),
                    content: s.clone(),
                    reason,
                })
            })?;
        }
    }
    validate_vm(element).map_err(|reason| {
        Error::Validation(ValidationFailure {
            tag: tag_ref,
            vr: element.vr().code(),
            content: element.text_value().into_owned(),
            reason,
        })
    })
}

/// PS3.5 §7.8.1: Private Creator Data Elements use VR LO but shall contain only
/// the Default Character Repertoire, regardless of (0008,0005), and are
/// single-valued. Reject non-ASCII bytes, ISO 2022 ESC, other control
/// characters and the multi-value backslash delimiter.
pub(crate) fn validate_private_creator_vr(vr: Vr) -> Result<(), String> {
    if vr == Vr::Lo {
        Ok(())
    } else {
        Err(format!(
            "Private Creator Data Elements must use VR LO (PS3.5 §7.8.1), not {}",
            vr.code()
        ))
    }
}

/// The LO 64-character limit, checked before materializing a lazy buffer.
pub(crate) fn validate_private_creator_size(size: u64) -> Result<(), &'static str> {
    if size > 64 {
        Err("length exceeds 64 (Private Creator Data Elements are LO)")
    } else {
        Ok(())
    }
}

pub(crate) fn validate_private_creator_bytes(bytes: &[u8]) -> Result<(), &'static str> {
    validate_private_creator_size(bytes.len() as u64)?;
    if bytes.iter().any(|&b| b >= 0x80) {
        return Err(
            "non-ASCII (Private Creator Data Elements use the Default Character Repertoire only)",
        );
    }
    if bytes.contains(&b'\\') {
        return Err("multi-value backslash (Private Creator Data Elements are single-valued)");
    }
    if bytes.contains(&0x1B) {
        return Err(
            "ISO 2022 ESC (Private Creator Data Elements use the Default Character Repertoire only)",
        );
    }
    if bytes.iter().any(|&b| b < 0x20 || b == 0x7F) {
        return Err(
            "control character (Private Creator Data Elements use the Default Character Repertoire only)",
        );
    }
    Ok(())
}

/// PS3.3 C.12.1.1.2 Specific Character Set list rules.
///
/// Every value must be a Defined Term, matched exactly (spaces around a term
/// are trimmed); a zero-length first value means the default repertoire. The
/// same character set may not be used more than once, and the single-byte and
/// `ISO 2022` spellings are the same set (`ISO_IR 100\ISO 2022 IR 100` is
/// explicitly forbidden by the standard). A single value cannot specify a
/// code-extension term (Table C.12-2). A multi-value list uses code
/// extensions, so every non-empty term must come from Table C.12-3/C.12-4
/// (the `ISO 2022` prefix), with the first value single-byte and an empty
/// first value meaning `ISO 2022 IR 6`; multi-byte alternates are allowed from
/// value 2 on. UTF-8, GB18030 and GBK prohibit code extensions (Table C.12-5)
/// and are valid only as the sole value.
fn validate_specific_character_set(value: &str) -> Result<(), String> {
    let terms: Vec<&str> = value.split('\\').map(str::trim).collect();
    let multiple = terms.len() > 1;
    let mut seen: Vec<&str> = Vec::with_capacity(terms.len());
    for (index, term) in terms.iter().copied().enumerate() {
        let (term, identity) = if term.is_empty() {
            if index != 0 {
                return Err(format!("undefined Specific Character Set term {term:?}"));
            }
            if !multiple {
                continue;
            }
            // With more than one value an empty first value is ISO 2022 IR 6.
            ("ISO 2022 IR 6", "6")
        } else {
            // `ISO_IR 100` and `ISO 2022 IR 100` identify the same character set;
            // the trailing registration number (or the GB/Unicode name) is the
            // identity used for the duplicate check.
            let identity = term
                .strip_prefix("ISO 2022 IR ")
                .or_else(|| term.strip_prefix("ISO_IR "))
                .unwrap_or(term);
            (term, identity)
        };
        if seen.contains(&identity) {
            return Err(format!(
                "Specific Character Set uses character set {term:?} more than once"
            ));
        }
        seen.push(identity);
        if !crate::encoding::charset::is_defined_charset_term(term) {
            return Err(format!("undefined Specific Character Set term {term:?}"));
        }
        if !multiple && crate::encoding::charset::is_code_extension_term(term) {
            return Err(format!(
                "{term:?} requires a multi-valued Specific Character Set"
            ));
        }
        if matches!(term, "ISO_IR 192" | "GB18030" | "GBK") {
            if multiple {
                return Err(format!(
                    "{term:?} prohibits code extensions and must be the only value"
                ));
            }
            continue;
        }
        if multiple {
            if !term.starts_with("ISO 2022 ") {
                return Err(format!(
                    "{term:?} is not an ISO 2022 code-extension term for a multi-valued Specific Character Set"
                ));
            }
            if index == 0
                && matches!(
                    term,
                    "ISO 2022 IR 87" | "ISO 2022 IR 159" | "ISO 2022 IR 149" | "ISO 2022 IR 58"
                )
            {
                return Err(format!(
                    "{term:?} is a multi-byte character set and is only valid from value 2"
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tag::Tag;
    use std::sync::Mutex;

    // tests that touch the process-global switch must not run concurrently
    static GLOBAL_SWITCH_LOCK: Mutex<()> = Mutex::new(());

    fn el(vr: Vr, text: &str) -> DicomElement {
        DicomElement::new_str(Tag::PATIENT_NAME, vr, text)
    }

    #[test]
    fn ae_and_ur_follow_the_default_repertoire() {
        // PS3.5 §6.1.2.3 Note: the (0008,0005) replacement repertoire does not
        // apply to AE and CS, so AE can never carry UTF-8.
        assert!(
            validate_single(Vr::Ae, "M\u{FC}ller").is_err(),
            "AE is ASCII-only"
        );
        assert!(validate_single(Vr::Ae, "CT_SCANNER").is_ok());

        // Table 6.2-1: UR is the RFC 3986 subset of the Default Character
        // Repertoire plus SPACE as trailing padding; the backslash is named as
        // disallowed, and out-of-set characters must be percent-encoded.
        assert!(
            validate_single(Vr::Ur, "http://a/b\\c").is_err(),
            "backslash"
        );
        assert!(
            validate_single(Vr::Ur, "http://\u{4F8B}.jp/").is_err(),
            "non-ASCII must be percent-encoded"
        );
        assert!(
            validate_single(Vr::Ur, "http://a/b ").is_ok(),
            "a trailing space is legal padding"
        );
        assert!(
            validate_single(Vr::Ur, "http://a b").is_err(),
            "embedded space"
        );
        assert!(
            validate_single(Vr::Ur, "http://a/%E4%BE%8B").is_ok(),
            "a percent-encoded path is legal"
        );
    }

    #[test]
    fn binary_numeric_lengths_must_be_a_multiple_of_the_vr_unit() {
        use crate::model::buffer::MemoryBuffer;
        let tag = Tag::new(0x0029, 0x1001);
        for (vr, bytes) in [
            (Vr::Us, 3usize),
            (Vr::Ss, 1),
            (Vr::Ul, 6),
            (Vr::Sl, 2),
            (Vr::Uv, 4),
            (Vr::Sv, 4),
            (Vr::Fl, 3),
            (Vr::Fd, 4),
            (Vr::At, 6),
            (Vr::Ol, 6),
            (Vr::Ov, 4),
            (Vr::Of, 6),
            (Vr::Od, 4),
        ] {
            let element = DicomElement::new_bytes(
                tag.clone(),
                vr,
                std::sync::Arc::new(MemoryBuffer::from(vec![0u8; bytes])),
            );
            assert!(
                validate_element(&element).is_err(),
                "{vr:?} with {bytes} bytes is not a whole number of units"
            );
        }
        for (vr, bytes) in [(Vr::Us, 4usize), (Vr::At, 8), (Vr::Ul, 8), (Vr::Fd, 16)] {
            let element = DicomElement::new_bytes(
                tag.clone(),
                vr,
                std::sync::Arc::new(MemoryBuffer::from(vec![0u8; bytes])),
            );
            assert!(validate_element(&element).is_ok(), "{vr:?} {bytes}");
        }
    }

    #[test]
    fn tm_accepts_a_leap_second_but_not_a_bad_minute_or_hour() {
        // PS3.5 §6.2: second 60 denotes a leap second and is valid TM.
        assert!(validate_single(Vr::Tm, "235960").is_ok());
        assert!(validate_single(Vr::Tm, "235960.123456").is_ok());
        assert!(validate_single(Vr::Tm, "236060").is_err(), "minute 60");
        assert!(validate_single(Vr::Tm, "240060").is_err(), "hour 24");
    }

    #[test]
    fn specific_character_set_terms_are_exact() {
        // PS3.3 C.12.1.1.2: only the defined terms are valid. Spaces are trimmed,
        // but case/underscore variants are not terms.
        let element = |text: &str| DicomElement::new_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, text);
        assert!(validate_element(&element("ISO_IR 100")).is_ok());
        assert!(validate_element(&element("ISO_IR 203")).is_ok());
        assert!(validate_element(&element("ISO 2022 IR 203")).is_err());
        assert!(validate_element(&element("ISO 2022 IR 100\\ISO 2022 IR 144")).is_ok());
        assert!(validate_element(&element(" \\ISO 2022 IR 58 ")).is_ok());
        assert!(validate_element(&element("")).is_ok(), "empty default term");
        assert!(
            validate_element(&element("ISO IR 100")).is_err(),
            "a space instead of the underscore is not the defined term"
        );
        assert!(
            validate_element(&element("ISO_IR 100\\ISO 2022IR 58")).is_err(),
            "a missing space is not the defined term"
        );
        assert!(
            validate_element(&element("ISO_IR 999")).is_err(),
            "undefined term"
        );
        assert!(
            validate_element(&element("ISO_IR 149")).is_err(),
            "Table C.12-4 defines only ISO 2022 IR 149"
        );
    }

    #[test]
    fn specific_character_set_list_constraints() {
        // PS3.3 C.12.1.1.2: one set may not appear twice, multi-byte sets
        // without code extensions must be the sole value, and a multi-value
        // list requires the ISO 2022 code-extension terms from C.12-3/C.12-4.
        let element = |text: &str| DicomElement::new_str(Tag::SPECIFIC_CHARACTER_SET, Vr::Cs, text);
        for bad in [
            "ISO 2022 IR 58",
            "ISO 2022 IR 87",
            "ISO 2022 IR 149",
            "ISO 2022 IR 159",
            "ISO 2022 IR 100",
            "ISO_IR 192\\ISO_IR 100",      // UTF-8 must be the only value
            "GB18030\\ISO_IR 100",         // GB18030 must be the only value
            "GBK\\ISO_IR 100",             // GBK must be the only value
            "ISO_IR 100\\ISO_IR 100",      // duplicate
            "ISO_IR 100\\ISO 2022 IR 144", // non-ISO-2022 term in a multi-value list
            "ISO_IR 100\\ISO 2022 IR 100", // same set as ISO_IR 100 (standard's own example)
            "ISO 2022 IR 100\\ISO 2022 IR 100", // exact duplicate
            "\\ISO 2022 IR 6",             // empty first value is already ISO 2022 IR 6
            "ISO 2022 IR 87\\ISO 2022 IR 100", // multi-byte set as value 1
        ] {
            assert!(
                validate_element(&element(bad)).is_err(),
                "{bad:?} must be rejected"
            );
        }
        for good in [
            "ISO_IR 100",
            "ISO_IR 192",
            "GB18030",
            "GBK",
            "ISO 2022 IR 100\\ISO 2022 IR 144",
            "\\ISO 2022 IR 58",
            "ISO 2022 IR 6\\ISO 2022 IR 87",
            "ISO 2022 IR 6\\ISO 2022 IR 203",
            "ISO 2022 IR 13\\ISO 2022 IR 87",
        ] {
            assert!(
                validate_element(&element(good)).is_ok(),
                "{good:?} must be accepted"
            );
        }
    }

    #[test]
    fn ae_rules() {
        assert!(validate_single(Vr::Ae, "SCPMED").is_ok());
        assert!(
            validate_single(Vr::Ae, "EXACTLY16CHARS").is_ok(),
            "exactly 16"
        );
        assert!(
            validate_single(Vr::Ae, "SEVENTEEN_CHARS_X").is_err(),
            "17 chars"
        );
        assert!(
            validate_single(Vr::Ae, "   ").is_err(),
            "PS3.5 Table 6.2-1 forbids an all-blank AE value"
        );
        assert!(
            validate_single(Vr::Ae, " SCPMED ").is_ok(),
            "leading/trailing spaces are not significant"
        );
        assert!(
            validate_single(Vr::Ae, " SEVENTEEN_CHARS_X ").is_err(),
            "16 characters after trimming"
        );
        assert!(validate_single(Vr::Ae, "A\\B").is_err(), "backslash");
        assert!(validate_single(Vr::Ae, "A\nB").is_err(), "control char");
        assert!(
            validate_string(Vr::Ae, "SCP1\\SCP2").is_ok(),
            "AE is VM 1-n"
        );
        assert!(
            validate_string(Vr::Ae, " SCP1 \\ SCP2 ").is_ok(),
            "spaces around each component are insignificant"
        );
        assert!(
            validate_string(Vr::Ae, "SCP1\\\\SCP2").is_err(),
            "empty AE component"
        );
        assert!(
            validate_string(Vr::Ae, "SCP1\\   ").is_err(),
            "all-blank AE component"
        );
    }

    #[test]
    fn as_cs_rules() {
        assert!(validate_single(Vr::As, "034Y").is_ok());
        assert!(
            validate_single(Vr::As, "034").is_err(),
            "AS needs a D/W/M/Y suffix"
        );
        assert!(validate_single(Vr::As, "034X").is_err());
        assert!(validate_single(Vr::As, "34Y").is_err());

        assert!(validate_single(Vr::Cs, "ORIGINAL PRIMARY").is_ok());
        assert!(validate_single(Vr::Cs, "lower case").is_err());
        assert!(validate_single(Vr::Cs, "HAS-DASH").is_err());
    }

    #[test]
    fn date_time_rules_are_strict() {
        assert!(validate_single(Vr::Da, "20240305").is_ok());
        assert!(validate_single(Vr::Da, "20241301").is_err());
        assert!(
            validate_single(Vr::Da, "20240101-20241231").is_ok(),
            "ranges valid"
        );
        assert!(validate_single(Vr::Tm, "103015").is_ok());
        assert!(validate_single(Vr::Tm, "240000").is_err());

        // PS3.5 Table 6.2-1: the DT UTC offset is a bare ±HHMM; `&` in the
        // grammar is the sign placeholder, and the legacy spelling stays valid.
        assert!(validate_single(Vr::Dt, "20240305103015+0530").is_ok());
        assert!(validate_single(Vr::Dt, "20240305103015&+0530").is_ok());
        assert!(
            validate_single(Vr::Dt, "20240305103015&1500").is_err(),
            "an offset needs its sign"
        );
        assert!(
            validate_single(Vr::Dt, "20240305103015+1500").is_err(),
            "offset hour 15"
        );
        // PS3.3 §6.2: negative offsets cap at 12h, positive at 14h.
        assert!(
            validate_single(Vr::Dt, "20240305103015-1300").is_err(),
            "negative offset hour 13"
        );
        assert!(
            validate_single(Vr::Dt, "20240305103015&-1300").is_err(),
            "negative offset hour 13 (legacy)"
        );
        assert!(
            validate_single(Vr::Dt, "20240305103015-1200").is_ok(),
            "negative offset hour 12"
        );
        assert!(
            validate_single(Vr::Dt, "20240305103015+1400").is_ok(),
            "positive offset hour 14"
        );

        // ACR-NEMA `HH:MM:SS`, `HH.MM.SS` and dotted dates are not conformant.
        assert!(validate_single(Vr::Tm, "10:30:15").is_err());
        assert!(validate_single(Vr::Tm, "10.30.15").is_err());
        assert!(validate_single(Vr::Dt, "2024.03.05").is_err());
        assert!(validate_single(Vr::Tm, "10").is_ok());
        assert!(validate_single(Vr::Tm, "1030").is_ok());
        assert!(validate_single(Vr::Tm, "103015.123456").is_ok());
        assert!(validate_single(Vr::Tm, "103015-110000").is_ok());
        assert!(validate_single(Vr::Dt, "20240305103015&+0530-20240306103015&+0530").is_ok());
        assert!(validate_single(Vr::Dt, "20240306103015-20240305103015").is_err());
    }

    #[test]
    fn ds_is_rules() {
        assert!(validate_single(Vr::Ds, "-1.5E2").is_ok());
        assert!(
            validate_single(Vr::Ds, "1234567890123456").is_ok(),
            "16 chars"
        );
        assert!(
            validate_single(Vr::Ds, "12345678901234567").is_err(),
            "17 chars"
        );
        assert!(validate_single(Vr::Ds, "abc").is_err());
        assert!(validate_single(Vr::Is, "+42").is_ok());
        assert!(validate_single(Vr::Is, "4 2").is_err());
    }

    #[test]
    fn da_requires_full_yyyymmdd() {
        assert!(validate_single(Vr::Da, "20240305").is_ok());
        assert!(
            validate_single(Vr::Da, "20240305-20241231").is_ok(),
            "range"
        );
        assert!(
            validate_single(Vr::Da, "2024").is_err(),
            "partial date is not conformant"
        );
        assert!(
            validate_single(Vr::Da, "202403").is_err(),
            "partial date is not conformant"
        );
        assert!(
            validate_single(Vr::Da, "2024.03.05").is_err(),
            "dots are not conformant"
        );
        assert!(
            validate_single(Vr::Da, "2024/03/05").is_err(),
            "slashes are not conformant"
        );
    }

    #[test]
    fn is_rejects_a_fraction_and_overflow() {
        assert!(validate_single(Vr::Is, "-42").is_ok());
        assert!(
            validate_single(Vr::Is, "3.0").is_err(),
            "an IS has no fraction"
        );
        assert!(
            validate_single(Vr::Is, "999999999999").is_err(),
            "over 32-bit"
        );
    }

    #[test]
    fn ds_rejects_a_comma_decimal_separator() {
        assert!(validate_single(Vr::Ds, "1.5").is_ok());
        assert!(validate_single(Vr::Ds, "1,5").is_err(), "DICOM uses '.'");
        assert!(validate_single(Vr::Ds, ".").is_err(), "no digits");
        assert!(validate_single(Vr::Ds, "1e").is_err(), "empty exponent");
    }

    #[test]
    fn a_failure_names_the_vr_and_the_value() {
        let message = validate_single(Vr::Is, "3.0").unwrap_err();
        assert!(message.contains("Is"), "VR in message: {message}");
        assert!(message.contains("3.0"), "value in message: {message}");
    }

    #[test]
    fn a_failure_message_shows_at_most_32_characters() {
        let exactly = "A".repeat(32);
        let message = validate_single(Vr::Is, &exactly).unwrap_err();
        assert!(
            message.contains(&exactly),
            "32 characters are shown in full: {message}"
        );
        assert!(
            !message.contains('…'),
            "no ellipsis at the limit: {message}"
        );

        let longer = "A".repeat(33);
        let message = validate_single(Vr::Is, &longer).unwrap_err();
        assert!(
            message.contains(&"A".repeat(32)),
            "the first 32 characters are shown: {message}"
        );
        assert!(
            !message.contains(&longer),
            "the 33rd character is elided: {message}"
        );
        assert!(
            message.contains('…'),
            "a truncated value carries the ellipsis: {message}"
        );
    }

    #[test]
    fn review_single_text_accepts_formatting_and_checks_the_whole_value() {
        for (vr, limit) in [(Vr::St, 1024), (Vr::Lt, 10240)] {
            assert!(validate_single(vr, "A\\B\r\nC\tD\u{c}E\u{1b}").is_ok());
            assert!(validate_string(vr, "A\\B\r\nC").is_ok());
            for bad in ['\0', '\u{1}', '\u{7}', '\u{b}', '\u{1f}', '\u{7f}'] {
                assert!(
                    validate_single(vr, &format!("A{bad}B")).is_err(),
                    "{vr:?} {bad:?}"
                );
            }
            let oversized = format!("{}\\{}", "A".repeat(limit / 2), "B".repeat(limit / 2));
            assert!(validate_string(vr, &oversized).is_err());
        }
    }

    #[test]
    fn byte_backed_text_rejects_the_same_controls_as_strings() {
        for vr in [Vr::St, Vr::Lt, Vr::Ut] {
            let tag = Tag::new(0x0029, 0x1001);
            let string = DicomElement::new_str(tag.clone(), vr, "A\0B");
            let bytes = DicomElement::new_bytes(
                tag,
                vr,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(b"A\0B".to_vec())),
            );
            assert!(validate_element(&string).is_err(), "{vr:?} string");
            assert!(validate_element(&bytes).is_err(), "{vr:?} bytes");
        }
    }

    #[test]
    fn byte_backed_single_text_keeps_multiline_and_literal_backslashes() {
        for vr in [Vr::St, Vr::Lt, Vr::Ut] {
            let tag = Tag::new(0x0029, 0x1001);
            let text = "A\\B\r\nC";
            let string = DicomElement::new_str(tag.clone(), vr, text);
            let bytes = DicomElement::new_bytes(
                tag,
                vr,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(
                    text.as_bytes().to_vec(),
                )),
            );
            assert!(validate_element(&string).is_ok(), "{vr:?} string");
            assert!(validate_element(&bytes).is_ok(), "{vr:?} bytes");
        }
    }

    #[test]
    fn byte_backed_dates_use_decoded_values_for_rules_and_vm() {
        for (text, valid) in [
            ("20240305", true),
            ("x", false),
            ("20240305\\20240306", false),
        ] {
            let element = DicomElement::new_bytes(
                Tag::PATIENT_BIRTH_DATE,
                Vr::Da,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(
                    text.as_bytes().to_vec(),
                )),
            );
            assert_eq!(validate_element(&element).is_ok(), valid, "{text:?}");
        }
    }

    #[test]
    fn byte_backed_string_validation_propagates_read_errors() {
        let unreadable = crate::model::buffer::StreamWindow::new(
            Box::new(std::io::Cursor::new(Vec::<u8>::new())),
            1,
        );
        let element = DicomElement::new_bytes(
            Tag::PATIENT_BIRTH_DATE,
            Vr::Da,
            std::sync::Arc::new(unreadable),
        );
        assert!(matches!(validate_element(&element), Err(Error::Io(_))));
    }

    #[test]
    fn private_creator_slots_use_only_the_default_character_repertoire() {
        // PS3.5 §7.8.1: LO does not let a Private Creator Data Element use the
        // replacement repertoire of (0008,0005), and it is a single value.
        let slot = Tag::new(0x0029, 0x0010);
        let creator = |text: &str| DicomElement::new_str(slot.clone(), Vr::Lo, text);
        assert!(validate_element(&creator("ACME")).is_ok());
        for bad in ["ACMÉ", "ACME\u{1B}-A", "ACME\tX", "ACME\0X", "ACME\\BETA"] {
            assert!(
                validate_element(&creator(bad)).is_err(),
                "{bad:?} must be rejected in a Private Creator Data Element"
            );
        }

        // Byte-backed creator slots follow the same rules.
        let bad_bytes: [&[u8]; 4] = [
            &b"ACM\xE9"[..],
            &b"ACME\x1B-A"[..],
            &b"ACME\\BETA"[..],
            &b"ACME\x01"[..],
        ];
        for bad in bad_bytes {
            let element = DicomElement::new_bytes(
                slot.clone(),
                Vr::Lo,
                std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(bad.to_vec())),
            );
            assert!(validate_element(&element).is_err(), "{bad:?} bytes");
        }
        let ok = DicomElement::new_bytes(
            slot,
            Vr::Lo,
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(b"ACME".to_vec())),
        );
        assert!(validate_element(&ok).is_ok());

        // Ordinary LO text keeps its non-ASCII validation behaviour, and a
        // private data element inside a block is not a creator slot.
        assert!(validate_element(&DicomElement::new_str(
            Tag::STUDY_DESCRIPTION,
            Vr::Lo,
            "Müller"
        ))
        .is_ok());
        assert!(validate_element(&DicomElement::new_str(
            Tag::new(0x0029, 0x1001),
            Vr::Lo,
            "Müller"
        ))
        .is_ok());
    }

    #[test]
    fn private_creator_slots_require_lo_and_raw_bytes_within_limit() {
        use crate::model::buffer::{ByteBuffer, MemoryBuffer};
        use std::borrow::Cow;
        use std::sync::Arc;

        #[derive(Debug)]
        struct UnmaterializedBuffer(u64);
        impl ByteBuffer for UnmaterializedBuffer {
            fn size(&self) -> u64 {
                self.0
            }
            fn is_memory(&self) -> bool {
                false
            }
            fn data(&self) -> std::io::Result<Cow<'_, [u8]>> {
                panic!("an oversized or wrong-VR creator must not be materialized");
            }
        }

        let slot = Tag::new(0x0029, 0x0010);
        for vr in [Vr::Un, Vr::Sh, Vr::Sq] {
            let element =
                DicomElement::new_bytes(slot.clone(), vr, Arc::new(UnmaterializedBuffer(4)));
            assert!(
                matches!(validate_element(&element), Err(Error::Validation(_))),
                "{vr:?} must be rejected"
            );
        }
        assert!(validate_element(&DicomElement::new_str(slot.clone(), Vr::Sh, "ACME")).is_err());

        // Raw bytes are checked before any decoding or trimming.
        for bad in [&b"ACME\0"[..], &b"ACME\t"[..], &b"ACME\x7F"[..]] {
            let element = DicomElement::new_bytes(
                slot.clone(),
                Vr::Lo,
                Arc::new(MemoryBuffer::from(bad.to_vec())),
            );
            assert!(
                matches!(validate_element(&element), Err(Error::Validation(_))),
                "{bad:?} must be rejected"
            );
        }

        let too_long = vec![b'A'; 65];
        let long_str = DicomElement::new_str(
            slot.clone(),
            Vr::Lo,
            String::from_utf8(too_long.clone()).unwrap(),
        );
        let long_bytes =
            DicomElement::new_bytes(slot.clone(), Vr::Lo, Arc::new(MemoryBuffer::from(too_long)));
        assert!(matches!(
            validate_element(&long_str),
            Err(Error::Validation(_))
        ));
        assert!(matches!(
            validate_element(&long_bytes),
            Err(Error::Validation(_))
        ));
        let lazy =
            DicomElement::new_bytes(slot.clone(), Vr::Lo, Arc::new(UnmaterializedBuffer(65)));
        assert!(matches!(validate_element(&lazy), Err(Error::Validation(_))));

        // Empty slots are allowed, and the LO limit is inclusive.
        assert!(validate_element(&DicomElement::new_empty(slot.clone(), Vr::Lo)).is_ok());
        assert!(validate_element(&DicomElement::new_str(slot, Vr::Lo, "A".repeat(64))).is_ok());
    }

    #[test]
    fn text_length_rules() {
        let lo64 = "L".repeat(64);
        let lo65 = "L".repeat(65);
        assert!(validate_single(Vr::Lo, &lo64).is_ok());
        assert!(validate_single(Vr::Lo, &lo65).is_err());
        assert!(validate_single(Vr::St, &"S".repeat(1024)).is_ok());
        assert!(validate_single(Vr::St, &"S".repeat(1025)).is_err());
        assert!(validate_single(Vr::Lt, &"L".repeat(10240)).is_ok());
        assert!(validate_single(Vr::Lt, &"L".repeat(10241)).is_err());
        // LO forbids backslash but allows escape (0x1B).
        assert!(validate_single(Vr::Lo, "a\\b").is_err());
        assert!(validate_single(Vr::Lo, "a\u{1B}b").is_ok());
    }

    #[test]
    fn pn_rules() {
        assert!(validate_single(Vr::Pn, "Doe^John^Quincy^Jr^MD").is_ok());
        assert!(validate_single(Vr::Pn, "A=B=C").is_ok());
        assert!(validate_single(Vr::Pn, "A=B=C=D").is_err(), "four groups");
        assert!(
            validate_single(Vr::Pn, "a^b^c^d^e^f").is_err(),
            "six components"
        );
        let long = format!("{}^x", "N".repeat(65));
        assert!(validate_single(Vr::Pn, &long).is_err(), "group over 64");
        // PN is charset-sensitive: ISO 2022 CJK names legitimately carry ESC
        // (0x1B), so it is allowed; other control characters are still rejected.
        assert!(
            validate_single(Vr::Pn, "山田^\u{1B}$B太郎").is_ok(),
            "ESC allowed for ISO 2022 PN"
        );
        assert!(validate_single(Vr::Pn, "a\u{7}b").is_err(), "BEL rejected");
    }

    #[test]
    fn ui_rules() {
        assert!(validate_single(Vr::Ui, "1.2.840.10008.1.2").is_ok());
        assert!(validate_single(Vr::Ui, "01.2").is_err(), "leading zero");
        assert!(validate_single(Vr::Ui, "1..2").is_err(), "empty component");
        assert!(
            validate_string(Vr::Ui, "1.2.3\\\\1.2.4").is_err(),
            "empty multi-value UID component is not a valid UID"
        );
        assert!(
            validate_single(Vr::Ui, &"1".repeat(65)).is_err(),
            "too long"
        );
    }

    #[test]
    fn ui_padding_parity_covers_the_whole_multi_value_field() {
        // PS3.5 Table 6.2-1 / §6.4: the whole value field, including its `\`
        // delimiters, must have odd length before the trailing NUL pad.
        assert!(
            validate_string(Vr::Ui, "1.23\\1.24\0").is_ok(),
            "9 bytes before padding"
        );
        assert!(
            validate_string(Vr::Ui, "1.23\\1.2\0").is_err(),
            "8 bytes before padding"
        );
        assert!(
            validate_string(Vr::Ui, "1.23\\1.24").is_ok(),
            "unpadded values are allowed in memory"
        );

        // The last UID's trailing NUL counts toward its 64-byte limit.
        let last_63 = "1".repeat(63);
        let last_64 = "1".repeat(64);
        assert!(
            validate_string(Vr::Ui, &format!("123\\{last_63}\0")).is_ok(),
            "63 bytes plus NUL is 64"
        );
        assert!(
            validate_string(Vr::Ui, &format!("12\\{last_64}\0")).is_err(),
            "64 bytes plus NUL exceeds 64"
        );
        assert!(
            validate_string(Vr::Ui, &format!("12\\{last_64}")).is_ok(),
            "unpadded 64-byte UID remains valid"
        );
    }

    #[test]
    fn multi_value_validates_each_part() {
        assert!(validate_string(Vr::Is, "1\\2\\3").is_ok());
        assert!(validate_string(Vr::Is, "1\\x\\3").is_err());
        assert!(validate_string(Vr::Lo, "").is_ok(), "empty always valid");
    }

    #[test]
    fn vm_check_with_exemptions() {
        // PatientID is LO VM 1
        let one = el(Vr::Lo, "ID1");
        assert!(validate_vm(&one).is_ok());
        let many = el(Vr::Lo, "ID1\\ID2");
        assert!(validate_vm(&many).is_err(), "LO VM 1 rejects two values");

        // private tag exempt
        let priv_tag = Tag::private(
            0x0029,
            0x1001,
            std::sync::Arc::new(crate::model::private_creator::PrivateCreator::new("X")),
        );
        let priv_el = DicomElement::new_str(priv_tag, Vr::Lo, "a\\b");
        assert!(validate_vm(&priv_el).is_ok(), "private tags exempt");

        // Other family exempt
        let ob = DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(vec![1, 2, 3])),
        );
        assert!(validate_vm(&ob).is_ok());

        // empty exempt
        let empty = el(Vr::Lo, "");
        assert!(validate_vm(&empty).is_ok());
    }

    #[test]
    fn validation_element_and_switches() {
        let _lock = GLOBAL_SWITCH_LOCK.lock().unwrap();
        // full validation produces a ValidationFailure with context
        let bad = el(Vr::Sh, "WAY_TOO_LONG_ACCESSION_NUMBER");
        let err = validate_element(&bad).unwrap_err();
        assert!(err.to_string().contains("does not validate"), "{err}");

        // global switch off → should_validate false
        let guard = ValidationScopeGuard::validation_off();
        assert!(!should_validate(true));
        drop(guard);
        assert!(should_validate(true));
        assert!(!should_validate(false), "dataset flag still gates");

        set_validation_enabled(false);
        assert!(!should_validate(true));
        set_validation_enabled(true);
        assert!(should_validate(true));
    }

    #[test]
    fn character_limits_count_characters_not_utf8_bytes() {
        // 40 CJK characters are 120 UTF-8 bytes but still one valid PN group
        // (PS3.5 §6.2 limits are in characters).
        let valid = "患".repeat(40);
        assert!(validate_string(Vr::Pn, &valid).is_ok());
        assert!(validate_string(Vr::Pn, &"患".repeat(65)).is_err());
        assert!(validate_string(Vr::Lo, &"检".repeat(64)).is_ok());
        assert!(validate_string(Vr::Lo, &"检".repeat(65)).is_err());
    }

    #[test]
    fn a_range_that_ends_before_it_begins_is_rejected() {
        // PS3.3 C.3.1/C.3.2: a range is ordered. fo-dicom's ValidateDA/ValidateTM
        // never compare the two sides; a backwards range is a query that can
        // never match, so it is a validation error here.
        assert!(validate_single(Vr::Da, "20240307-20240305").is_err());
        assert!(validate_single(Vr::Da, "20240305-20240305").is_ok());
        assert!(validate_single(Vr::Tm, "120000-090000").is_err());
        assert!(validate_single(Vr::Tm, "090000-120000.5").is_ok());
        // different precisions are not comparable (0900 may mean 09:00:xx)
        assert!(validate_single(Vr::Tm, "1200-0900").is_ok());
        assert!(
            validate_single(Vr::Dt, "20240101130000-20240101120000").is_err(),
            "a backwards DT range is rejected too"
        );
    }

    #[test]
    fn a_dt_range_with_an_offset_on_its_right_component_is_accepted() {
        // The offset's `-` is a sign, not a second range separator: this used to
        // fail with "more than one range separator".
        assert!(validate_single(Vr::Dt, "20240101120000-20240101130000-0500").is_ok());
        assert!(validate_single(Vr::Dt, "20240101120000-20240101130000&+0500").is_ok());
        // still exactly one separator when the offset is invalid
        assert!(validate_single(Vr::Dt, "20240101120000-20240101130000-9900").is_err());
        // A reversed local range with only one offset is not rejected: the
        // missing offset depends on the containing dataset (PS3.5 §6.2).
        assert!(validate_single(Vr::Dt, "20240101130000-20240101120000-0500").is_ok());
        // With both offsets defined, the reverse is still rejected.
        assert!(validate_single(Vr::Dt, "20240101130000-0500-20240101120000-0500").is_err());
    }

    #[test]
    fn dt_ranges_account_for_utc_offsets() {
        assert!(validate_single(Vr::Dt, "20240101130000+0200-20240101120000+0000").is_ok());
        assert!(validate_single(Vr::Dt, "20240101120000+0000-20240101130000+0200").is_err());
        // A negative offset on the left component is not a second separator.
        assert!(validate_single(Vr::Dt, "20240101100000-0500-20240101110000-0500").is_ok());
        assert!(validate_single(Vr::Dt, "20240101100000-0500-").is_ok());
        assert!(validate_single(Vr::Dt, "-20240101100000-0500").is_ok());
        // Neither offset: compare local date/time, so a local reverse is rejected.
        assert!(validate_single(Vr::Dt, "20240101130000-20240101120000").is_err());
    }

    #[test]
    fn tm_and_dt_fractions_and_local_partial_precision_are_ordered() {
        assert!(validate_single(Vr::Tm, "090000.9-090000.10").is_err());
        assert!(validate_single(Vr::Tm, "090000.10-090000.9").is_ok());
        assert!(validate_single(Vr::Tm, "090000.10-090000.1").is_ok());
        assert!(validate_single(Vr::Tm, "090000.1-090000.10").is_ok());

        assert!(validate_single(Vr::Dt, "20240101090000.9-20240101090000.10").is_err());
        assert!(validate_single(Vr::Dt, "20240101090000.10-20240101090000.9").is_ok());
        assert!(validate_single(Vr::Dt, "20240101090000.10-20240101090000.1").is_ok());
        assert!(validate_single(Vr::Dt, "20240101090000.1-20240101090000.10").is_ok());

        // Local partial precision uses the parsed local date/time, where the
        // omitted trailing components default to the start of the period.
        assert!(validate_single(Vr::Dt, "20240101-202401").is_ok());
        assert!(validate_single(Vr::Dt, "202401-20240101").is_ok());
        assert!(validate_single(Vr::Dt, "20240101120000-2024010112").is_ok());
        assert!(validate_single(Vr::Dt, "20240102-202401").is_err());
        // Partial TM values remain not comparable and accepted.
        assert!(validate_single(Vr::Tm, "1200-0900").is_ok());
    }

    #[test]
    fn dt_leap_second_validates_like_tm() {
        assert!(validate_single(Vr::Dt, "20240101235960").is_ok());
        assert!(validate_single(Vr::Dt, "20240101235960.123456").is_ok());
        assert!(validate_single(Vr::Dt, "20240101236060").is_err());
        assert!(validate_single(Vr::Dt, "20240101240060").is_err());
        assert!(validate_single(Vr::Dt, "20240101235960-20240102000000").is_ok());
        assert!(validate_single(Vr::Dt, "20240102000000-20240101235960").is_err());
        assert!(validate_single(Vr::Tm, "235959.5-235960.5").is_ok());
        assert!(validate_single(Vr::Tm, "235960.5-235959.5").is_err());
        assert!(validate_stored_temporal(Vr::Dt, "20240101235960").is_ok());
    }

    #[test]
    fn malformed_long_dt_values_are_rejected_without_quadratic_scanning() {
        assert!(validate_single(Vr::Dt, &"-".repeat(10_000)).is_err());
        assert!(validate_single(Vr::Dt, &"20240101-".repeat(5_000)).is_err());
        assert!(validate_single(Vr::Dt, &format!("2024{}", "0".repeat(10_000))).is_err());
    }

    #[test]
    fn da_rules_cover_ranges_and_day_limits() {
        assert!(validate_single(Vr::Da, "20240305").is_ok());
        assert!(validate_single(Vr::Da, "20240305-20240307").is_ok());
        assert!(validate_single(Vr::Da, "20240305-").is_ok());
        assert!(validate_single(Vr::Da, "a-b-c").is_err());
        assert!(validate_single(Vr::Da, "20240332").is_err(), "day > 31");
        assert!(validate_single(Vr::Da, "2024030X").is_err());
    }

    #[test]
    fn da_rejects_empty_components_and_impossible_calendar_dates() {
        // IO-09: these used to pass the old month<=12/day<=31 check.
        assert!(validate_single(Vr::Da, "-").is_err(), "lone separator");
        assert!(
            validate_single(Vr::Da, "-20240305").is_ok(),
            "an open-start range is legal in a query (PS3.4 C.2.2.2.5)"
        );
        assert!(
            validate_single(Vr::Da, "-20240230").is_err(),
            "open-start range with an impossible date"
        );
        assert!(validate_single(Vr::Da, "20240000").is_err(), "month/day 00");
        assert!(validate_single(Vr::Da, "20240230").is_err(), "Feb 30");
        assert!(
            validate_single(Vr::Da, "20230229").is_err(),
            "not a leap year"
        );
        assert!(validate_single(Vr::Da, "20240229").is_ok(), "real leap day");
        assert!(validate_single(Vr::Da, "20241301").is_err(), "month 13");
    }

    #[test]
    fn validation_scope_guard_is_thread_local() {
        // IO-07: a guard disables validation only on its own thread and does not
        // clobber the global switch.
        let _lock = GLOBAL_SWITCH_LOCK.lock().unwrap();
        set_validation_enabled(true);
        let guard = ValidationScopeGuard::validation_off();
        assert!(!validation_enabled(), "current thread disabled");
        let other = std::thread::spawn(validation_enabled).join().unwrap();
        assert!(
            other,
            "a scope guard on one thread must not disable validation elsewhere"
        );
        drop(guard);
        assert!(
            validation_enabled(),
            "dropping the guard restores this thread"
        );
    }

    #[test]
    fn nested_validation_guards_restore_at_the_outermost_drop() {
        let _lock = GLOBAL_SWITCH_LOCK.lock().unwrap();
        set_validation_enabled(true);
        let outer = ValidationScopeGuard::validation_off();
        assert!(!validation_enabled());
        {
            let _inner = ValidationScopeGuard::validation_off();
            assert!(!validation_enabled());
        }
        assert!(
            !validation_enabled(),
            "the outer scope still disables after the inner one drops"
        );
        drop(outer);
        assert!(validation_enabled());
    }

    #[test]
    fn is_ds_and_text_limits_cover_every_guard() {
        assert!(validate_single(Vr::Is, "1234567890123").is_err());
        assert!(validate_single(Vr::Ds, "12345678901234567").is_err());
        assert!(validate_single(Vr::Lo, "a\\b").is_err());
        assert!(validate_single(Vr::Pn, "a\u{7}b").is_err());
        assert!(validate_single(Vr::Sh, "abc\\def").is_err());
        assert!(validate_single(Vr::St, "abc\u{7}").is_err());
        // a VR without a string validator is accepted, and empties always are
        assert!(validate_single(Vr::Ur, "http://x").is_ok());
        assert!(validate_single(Vr::Lo, "").is_ok());
    }

    #[test]
    fn uc_and_ur_reject_control_and_whitespace() {
        // Uc is free text but may not carry control characters
        assert!(validate_single(Vr::Uc, "free text").is_ok());
        assert!(validate_single(Vr::Uc, "bad\u{7}text").is_err());
        // a URI has no embedded whitespace
        assert!(validate_single(Vr::Ur, "https://example.org/a?b=c").is_ok());
        assert!(validate_single(Vr::Ur, "http://x y").is_err());
        assert!(validate_single(Vr::Ur, "http://x\u{0}").is_err());
    }

    #[test]
    fn validate_element_reports_a_typed_failure() {
        let err = validate_element(&el(Vr::Lo, "a\\b")).unwrap_err();
        assert!(matches!(err, Error::Validation(_)));
    }

    #[test]
    fn partial_dt_offsets_ui_padding_and_uc_controls_are_strict() {
        // PS3.5 Table 6.2-1: any DT precision may carry a 4-digit UTC offset.
        assert!(validate_single(Vr::Dt, "20240101-0500").is_ok());
        assert!(validate_single(Vr::Dt, "202401011200-0500").is_ok());
        assert!(validate_single(Vr::Dt, "20240101-20240102-0500").is_ok());
        assert!(
            validate_single(Vr::Dt, "20240101120000&+08").is_err(),
            "a two-digit offset is not conformant"
        );

        // UI: one trailing NUL only after an odd-length UID; no spaces.
        assert!(validate_single(Vr::Ui, "1.2.3").is_ok());
        assert!(validate_single(Vr::Ui, "1.2.3\0").is_ok());
        assert!(validate_single(Vr::Ui, "1.2\0").is_ok(), "odd UID padded");
        assert!(validate_single(Vr::Ui, "1.23\0").is_err(), "even length");
        assert!(validate_single(Vr::Ui, "1.2.3\0\0").is_err());
        assert!(validate_single(Vr::Ui, " 1.2.3").is_err());
        assert!(validate_string(Vr::Ui, "1.2.3\\1.2.4\0").is_ok());
        assert!(
            validate_string(Vr::Ui, "1.2.3\0\\1.2.4").is_err(),
            "padding is only allowed at the end of the field"
        );

        // UC permits ESC (ISO 2022 escape) but Tab is a control character.
        assert!(validate_single(Vr::Uc, "a\u{1B}b").is_ok());
        assert!(validate_single(Vr::Uc, "a\tb").is_err());
    }

    #[test]
    fn open_start_query_ranges_and_negative_zero_dt_offset() {
        // PS3.4 C.2.2.2.5: DA/TM/DT query ranges may omit the start component.
        assert!(validate_single(Vr::Da, "-20240305").is_ok());
        assert!(validate_single(Vr::Tm, "-103000").is_ok());
        assert!(validate_single(Vr::Dt, "-20240305103000").is_ok());
        assert!(validate_single(Vr::Dt, "-20240305103000+0000").is_ok());
        assert!(validate_single(Vr::Dt, "-20240305103000-0500").is_ok());
        // Existing open-end ranges still validate.
        assert!(validate_single(Vr::Da, "20240305-").is_ok());
        assert!(validate_single(Vr::Tm, "103000-").is_ok());
        assert!(validate_single(Vr::Dt, "20240305103000-").is_ok());
        // Both ends omitted and malformed ends are rejected.
        assert!(validate_single(Vr::Da, "-").is_err());
        assert!(validate_single(Vr::Tm, "-").is_err());
        assert!(validate_single(Vr::Dt, "-").is_err());
        assert!(validate_single(Vr::Da, "-20240230").is_err());
        assert!(validate_single(Vr::Tm, "-240000").is_err());
        assert!(validate_single(Vr::Dt, "-20241305103000").is_err());
        // PS3.5 Table 6.2-1 forbids the -0000 DT offset; it must remain
        // rejected rather than being read as a range ending in year 0000.
        assert!(validate_single(Vr::Dt, "20240305103000-0000").is_err());
        assert!(validate_single(Vr::Dt, "20240305103000&-0000").is_err());
        assert!(validate_single(Vr::Dt, "-20240305103000-0000").is_err());
        assert!(validate_single(Vr::Dt, "-0000").is_err());
        assert!(validate_single(Vr::Dt, "20240305103000+0000").is_ok());
    }

    #[test]
    fn stored_temporal_values_reject_ranges_and_legacy_offsets() {
        // Stored SR DA/TM/DT values use single-component grammar only.
        assert!(validate_stored_temporal(Vr::Da, "20240305").is_ok());
        assert!(validate_stored_temporal(Vr::Tm, "103000").is_ok());
        assert!(validate_stored_temporal(Vr::Dt, "20240305103000+0530").is_ok());
        assert!(validate_stored_temporal(Vr::Dt, "20240305103000-0500").is_ok());
        for (vr, bad) in [
            (Vr::Da, "20240305-"),
            (Vr::Da, "-20240305"),
            (Vr::Da, "20240305-20240306"),
            (Vr::Tm, "103000-110000"),
            (Vr::Dt, "-20240305103000+0000"),
            (Vr::Dt, "20240305103000-20240305110000"),
            (Vr::Dt, "20240305103000&+0500"),
            (Vr::Dt, "20240305103000-0000"),
        ] {
            assert!(
                validate_stored_temporal(vr, bad).is_err(),
                "{vr:?} {bad:?} must be rejected in a stored value"
            );
        }
    }
}
