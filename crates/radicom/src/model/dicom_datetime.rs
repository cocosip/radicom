//! DA / DT / TM parsing and formatting (ELEM-01 date-time family).
//!
//! Accepted input shapes mirror fo-dicom's format arrays:
//! - DA: `YYYY`, `YYYYMM`, `YYYYMMDD`, `YYYY.MM.DD`, `YYYY/MM/DD`
//! - DT: `YYYY[MM[DD[HH[MM[SS[.F{1,6}]]]]]]` plus optional UTC offset
//!   (`±HHMM`; the legacy `&ZZXX` and the tolerant `±HH:MM`/`±HH` are still
//!   accepted on input), dotted/slashed date variants
//! - TM: `HH[MM[SS[.F{1,6}]]]` with `.`, `:` or none as fraction separator
//!
//! Ranges (`min-max`, at most two segments) parse into [`Range`].

use crate::error::{DataError, Error};
use crate::model::range::Range;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};

/// A DT point: wall-clock time with an optional UTC offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtPoint {
    /// Local wall-clock date and time, before any offset is applied.
    pub naive: NaiveDateTime,
    /// UTC offset carried by the value; `None` when it was absent, in which
    /// case the containing dataset's offset applies.
    pub offset: Option<FixedOffset>,
}

impl DtPoint {
    /// The absolute instant, treating `naive` as local time in `offset`;
    /// `None` when no offset was carried.
    pub fn to_fixed(self) -> Option<DateTime<FixedOffset>> {
        // `naive` is the local wall-clock reading, so attach the offset as
        // local time, not by treating the wall clock as UTC (review #11).
        self.offset
            .and_then(|o| o.from_local_datetime(&self.naive).single())
    }
}

fn digits(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn date_from_ymd(year: i32, month: u32, day: u32) -> Result<NaiveDate, Error> {
    NaiveDate::from_ymd_opt(year, month, day).ok_or_else(|| {
        Error::Data(DataError::Other {
            message: format!("invalid date {year:04}-{month:02}-{day:02}"),
        })
    })
}

fn time_from_hms(hour: u32, min: u32, sec: u32, nano: u32) -> Result<NaiveTime, Error> {
    // PS3.5 §6.2 allows second 60 for a leap second. chrono represents it as
    // 59 seconds plus at least 1_000_000_000 ns; from_hms_nano_opt returns
    // None (rather than panicking) when the components are out of range.
    let (sec, nano) = if sec == 60 {
        (59, nano + 1_000_000_000)
    } else {
        (sec, nano)
    };
    NaiveTime::from_hms_nano_opt(hour, min, sec, nano).ok_or_else(|| {
        Error::Data(DataError::Other {
            message: format!("invalid time {hour:02}:{min:02}:{sec:02}.{nano:09}"),
        })
    })
}

fn parse_date_core(s: &str) -> Result<NaiveDate, Error> {
    let invalid = || {
        Error::Data(DataError::Other {
            message: format!("invalid DA value \"{s}\""),
        })
    };
    if let Some((y, rest)) = s.split_once(['.', '/']) {
        // yyyy.MM.dd / yyyy/MM/dd
        let (m, d) = rest.split_once(['.', '/']).ok_or_else(invalid)?;
        let year: i32 = digits(y)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?;
        let month = digits(m).ok_or_else(invalid)?;
        let day = digits(d).ok_or_else(invalid)?;
        return date_from_ymd(year, month, day);
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    match s.len() {
        4 => date_from_ymd(digits(s).ok_or_else(invalid)? as i32, 1, 1),
        6 => {
            let year: i32 = digits(&s[..4])
                .ok_or_else(invalid)?
                .try_into()
                .map_err(|_| invalid())?;
            date_from_ymd(year, digits(&s[4..6]).ok_or_else(invalid)?, 1)
        }
        8 => {
            let year: i32 = digits(&s[..4])
                .ok_or_else(invalid)?
                .try_into()
                .map_err(|_| invalid())?;
            date_from_ymd(
                year,
                digits(&s[4..6]).ok_or_else(invalid)?,
                digits(&s[6..8]).ok_or_else(invalid)?,
            )
        }
        _ => Err(invalid()),
    }
}

/// Parses a DA value or range.
pub fn parse_da(s: &str) -> Result<Range<NaiveDate>, Error> {
    match s.split_once('-') {
        None => {
            let d = parse_date_core(s)?;
            Ok(Range::new(d, d))
        }
        Some((a, b)) => {
            let min = parse_date_core(a)?;
            let max = if b.is_empty() {
                min
            } else {
                parse_date_core(b)?
            };
            if min > max {
                return Err(Error::Data(DataError::Other {
                    message: format!("DA range ends before it begins: \"{s}\""),
                }));
            }
            Ok(Range::new(min, max))
        }
    }
}

/// Parses a TM value or range.
pub fn parse_tm(s: &str) -> Result<Range<NaiveTime>, Error> {
    fn one(s: &str) -> Result<NaiveTime, Error> {
        let invalid = || {
            Error::Data(DataError::Other {
                message: format!("invalid TM value \"{s}\""),
            })
        };
        if s.is_empty()
            || !s
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'.' || b == b':')
        {
            return Err(invalid());
        }
        let (main, frac) = if s.contains(':') {
            // colon forms: HH:MM[:SS[:F]] — HH and MM are always 2 digits,
            // so after dropping separators the fraction starts at digit 6
            let digits_only: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits_only.len() < 2 || digits_only.len() > 12 {
                return Err(invalid());
            }
            let at = digits_only.len().min(6);
            (digits_only[..at].to_string(), digits_only[at..].to_string())
        } else if s.contains('.') {
            let parts: Vec<&str> = s.split('.').collect();
            match parts.len() {
                // Lenient dotted forms: fo-dicom `TimeStringRegex` only accepts
                // digit-only TM or `HHMMSS.F`, so any dotted form here is a
                // tolerated extension; treat the last segment as the fraction.
                2 => (parts[0].to_string(), parts[1].to_string()), // main.fraction
                3 => (
                    format!("{}{}{}", parts[0], parts[1], parts[2]),
                    String::new(),
                ), // HH.mm.ss
                4 => (
                    format!("{}{}{}", parts[0], parts[1], parts[2]),
                    parts[3].to_string(), // HH.mm.ss.f
                ),
                _ => return Err(invalid()),
            }
        } else {
            (s.to_string(), String::new())
        };
        if !frac.bytes().all(|b| b.is_ascii_digit()) || frac.len() > 6 {
            return Err(invalid());
        }
        if main.len() > 6 || main.len() % 2 != 0 {
            return Err(invalid());
        }
        let hour = if main.is_empty() {
            0
        } else {
            digits(&main[..2]).ok_or_else(invalid)?
        };
        let minute = if main.len() >= 4 {
            digits(&main[2..4]).ok_or_else(invalid)?
        } else {
            0
        };
        let second = if main.len() >= 6 {
            digits(&main[4..6]).ok_or_else(invalid)?
        } else {
            0
        };
        let nano = if frac.is_empty() {
            0
        } else {
            let padded = format!("{frac:0<6}");
            digits(&padded).ok_or_else(invalid)? * 1_000
        };
        time_from_hms(hour, minute, second, nano)
    }
    match s.split_once('-') {
        None => {
            let t = one(s)?;
            Ok(Range::new(t, t))
        }
        Some((a, b)) => {
            let min = one(a)?;
            let max = if b.is_empty() { min } else { one(b)? };
            if min > max {
                return Err(Error::Data(DataError::Other {
                    message: format!("TM range ends before it begins: \"{s}\""),
                }));
            }
            Ok(Range::new(min, max))
        }
    }
}

/// Parses a DT value or range.
pub fn parse_dt(s: &str) -> Result<Range<DtPoint>, Error> {
    fn one(s: &str) -> Result<DtPoint, Error> {
        let invalid = || {
            Error::Data(DataError::Other {
                message: format!("invalid DT value \"{s}\""),
            })
        };
        // extract a trailing UTC offset: ±HHMM / ±HH:MM / ±HH
        let (body, offset) = match s.find(['+', '-']) {
            Some(i) if i > 0 => {
                let os = &s[i..];
                let sign = if os.starts_with('+') { 1 } else { -1 };
                let nums: String = os[1..].chars().filter(|c| *c != ':').collect();
                // reject non-digits before slicing: a multibyte char like 'é'
                // would otherwise make `nums[..2]` panic on a char boundary
                // (review #10).
                if !nums.chars().all(|c| c.is_ascii_digit()) {
                    return Err(invalid());
                }
                let (oh, om) = match nums.len() {
                    2 => (nums.parse::<u32>().map_err(|_| invalid())?, 0),
                    4 => {
                        let h: u32 = nums[..2].parse().map_err(|_| invalid())?;
                        let m: u32 = nums[2..].parse().map_err(|_| invalid())?;
                        (h, m)
                    }
                    _ => return Err(invalid()),
                };
                // PS3.3 §6.2: positive offsets are limited to 14h, negative to 12h.
                let max_hour = if sign > 0 { 14 } else { 12 };
                if oh > max_hour || om > 59 || (oh == max_hour && om != 0) {
                    return Err(invalid());
                }
                let off = FixedOffset::east_opt(sign * ((oh * 3600 + om * 60) as i32))
                    .ok_or_else(invalid)?;
                (&s[..i], Some(off))
            }
            _ => (s, None),
        };
        // PS3.5 §6.2 spells the offset `&ZZXX`; drop the separator so the date
        // and time digits parse. The bare `±HHMM` form (no `&`) still works.
        let body = body.strip_suffix('&').unwrap_or(body);
        // dotted/slashed date forms never carry a time part
        let date_only = body.contains('/') || (body.len() > 4 && body.as_bytes()[4] == b'.');
        let (date, hour_s, frac_s) = if date_only {
            (parse_date_core(body)?, "", "")
        } else {
            // split date digits (4/6/8) from trailing time digits+fraction
            let digit_len = body
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count()
                .min(8);
            let (date_s, rest_s) = body.split_at(digit_len);
            let date = parse_date_core(date_s)?;
            let (h, f) = match rest_s.find('.') {
                Some(i) => (&rest_s[..i], &rest_s[i + 1..]),
                None => (rest_s, ""),
            };
            (date, h, f)
        };
        if !hour_s.bytes().all(|b| b.is_ascii_digit())
            || !frac_s.bytes().all(|b| b.is_ascii_digit())
            || frac_s.len() > 6
        {
            return Err(invalid());
        }
        let (hour, minute, second) = match hour_s.len() {
            0 => (0, 0, 0),
            2 => (digits(hour_s).ok_or_else(invalid)?, 0, 0),
            4 => (
                digits(&hour_s[..2]).ok_or_else(invalid)?,
                digits(&hour_s[2..4]).ok_or_else(invalid)?,
                0,
            ),
            6 => (
                digits(&hour_s[..2]).ok_or_else(invalid)?,
                digits(&hour_s[2..4]).ok_or_else(invalid)?,
                digits(&hour_s[4..6]).ok_or_else(invalid)?,
            ),
            _ => return Err(invalid()),
        };
        let nano = if frac_s.is_empty() {
            0
        } else {
            let padded = format!("{frac_s:0<6}");
            digits(&padded).ok_or_else(invalid)? * 1_000
        };
        let time = time_from_hms(hour, minute, second, nano)?;
        Ok(DtPoint {
            naive: NaiveDateTime::new(date, time),
            offset,
        })
    }
    // Try a single value first: a trailing -HH[MM][:MM] suffix binds as a
    // UTC offset, so only a failed single parse falls back to splitting the
    // value into a min-max range.
    if let Ok(p) = one(s) {
        return Ok(Range::new(p, p));
    }
    if let Some(index) = find_dt_range_separator(s, false, true, |part| one(part).is_ok()) {
        let min = one(&s[..index])?;
        let end = &s[index + 1..];
        let max = if end.is_empty() { min } else { one(end)? };
        if dt_range_is_reversed(min, max) {
            return Err(Error::Data(DataError::Other {
                message: format!("DT range ends before it begins: \"{s}\""),
            }));
        }
        return Ok(Range::new(min, max));
    }
    one(s).map(|p| Range::new(p, p))
}

/// Finds the `-` that separates a DT range by trying each `-` from left to
/// right until both sides are valid single components.
///
/// `is_component` is called only for non-empty sides. Open ends are allowed
/// only where the caller sets the corresponding flag (PS3.4 C.2.2.2.5 query
/// ranges omit one bound). A single DT component contains at most one `-` (its
/// negative offset sign), so a range has at most three `-`; bailing out beyond
/// that keeps malformed long values linear instead of quadratic.
pub(crate) fn find_dt_range_separator(
    s: &str,
    allow_empty_start: bool,
    allow_empty_end: bool,
    mut is_component: impl FnMut(&str) -> bool,
) -> Option<usize> {
    let mut positions = [0usize; 3];
    let mut count = 0;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        if b == b'-' {
            if count == positions.len() {
                return None;
            }
            positions[count] = i;
            count += 1;
        }
    }
    for &i in &positions[..count] {
        let left = &s[..i];
        let right = &s[i + 1..];
        if left.is_empty() && right.is_empty() {
            continue;
        }
        if left.is_empty() {
            if allow_empty_start && is_component(right) {
                return Some(i);
            }
            continue;
        }
        if right.is_empty() {
            if allow_empty_end && is_component(left) {
                return Some(i);
            }
            continue;
        }
        if is_component(left) && is_component(right) {
            return Some(i);
        }
    }
    None
}

/// Whether a DT range's endpoints are ordered backwards.
///
/// PS3.4 C.2.2.2.5.3 compares endpoints accounting for UTC offsets: absolute
/// instants when both carry an offset, local wall-clock values when neither
/// does. With only one offset the other endpoint depends on the containing
/// dataset's Time Zone Offset From UTC, so its order is unknown and not
/// rejected here.
pub(crate) fn dt_range_is_reversed(start: DtPoint, end: DtPoint) -> bool {
    match (start.offset, end.offset) {
        (Some(_), Some(_)) => match (start.to_fixed(), end.to_fixed()) {
            (Some(start), Some(end)) => start > end,
            _ => false,
        },
        (None, None) => start.naive > end.naive,
        _ => false,
    }
}

/// Validates DT offsets anywhere in the string: single-value parsing binds
/// a trailing suffix as an offset, but a range split can swallow an
/// out-of-range offset (e.g. `-1500`) as the range end; this pre-check
/// rejects such inputs outright.
///
/// A value that `parse_dt` already accepts is, by definition, not an invalid
/// offset: the components it genuinely has (including a `YYYY-YYYY` year
/// range, CM-04) are valid DT values.
pub fn has_invalid_dt_offset(s: &str) -> bool {
    if parse_dt(s).is_ok() {
        return false;
    }
    let bytes = s.as_bytes();
    for i in 1..bytes.len() {
        if bytes[i] == b'+' || bytes[i] == b'-' {
            let nums: String = s[i + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            let hour: u32 = match nums.len() {
                2 => nums.parse().unwrap_or(u32::MAX),
                4 => nums[..2].parse().unwrap_or(u32::MAX),
                _ => continue,
            };
            // PS3.3 §6.2: positive offsets ≤14h, negative ≤12h.
            let max_hour = if bytes[i] == b'+' { 14 } else { 12 };
            let minute = if nums.len() == 4 {
                nums[2..].parse().unwrap_or(u32::MAX)
            } else {
                0
            };
            if hour > max_hour || (hour == max_hour && minute != 0) {
                return true;
            }
        }
    }
    false
}

// -- canonical formatting ---------------------------------------------------

/// Formats DA canonically: `YYYYMMDD`.
pub fn format_da(d: NaiveDate) -> String {
    d.format("%Y%m%d").to_string()
}

/// Formats TM canonically: `HHMMSS[.F…]` — fraction only when non-zero,
/// trailing zeros trimmed.
pub fn format_tm(t: NaiveTime) -> String {
    let nanos = t.nanosecond();
    // A leap second is stored by chrono as second 59 plus >= 1e9 ns; print it
    // back as second 60 (PS3.5 §6.2) and format only the fractional part.
    let second = if nanos >= 1_000_000_000 {
        60
    } else {
        t.second()
    };
    let mut s = format!("{:02}{:02}{:02}", t.hour(), t.minute(), second);
    // TM fractions are microseconds (PS3.5); a sub-microsecond value has no
    // printable fraction and must not leave a bare trailing '.' (review CORE-19).
    let micros = (nanos % 1_000_000_000) / 1_000;
    if micros > 0 {
        let frac = format!("{micros:06}");
        s.push('.');
        s.push_str(frac.trim_end_matches('0'));
    }
    s
}

/// Formats DT canonically: `YYYYMMDDHHMMSS[.F…][+HHMM|-HHMM]`.
///
/// PS3.5 Table 6.2-1 writes the UTC offset as `&ZZXX` in the *grammar*, where
/// `&` stands for the mandatory sign (`+`/`-`); `&` itself is not in the DT
/// repertoire, so the formatter emits `+0530`/`-0800`. `parse_dt` and the
/// validator still tolerate the legacy `&±HHMM` spelling on input.
pub fn format_dt(p: DtPoint) -> String {
    let d = p.naive.date();
    let mut s = format!("{}{}", d.format("%Y%m%d"), format_tm(p.naive.time()));
    if let Some(o) = p.offset {
        let total = o.local_minus_utc();
        let sign = if total < 0 { '-' } else { '+' };
        let abs = total.abs();
        s.push(sign);
        s.push_str(&format!("{:02}{:02}", abs / 3600, (abs % 3600) / 60));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn da_all_input_shapes() {
        let y = parse_da("2024").unwrap();
        assert_eq!(y.min.to_string(), "2024-01-01");
        let ym = parse_da("202402").unwrap().min;
        assert_eq!(ym.to_string(), "2024-02-01");
        let ymd = parse_da("20240305").unwrap().min;
        assert_eq!(ymd.to_string(), "2024-03-05");
        assert_eq!(parse_da("2024.03.05").unwrap().min, ymd);
        assert_eq!(parse_da("2024/03/05").unwrap().min, ymd);
        assert_eq!(format_da(ymd), "20240305");
    }

    #[test]
    fn da_range_and_errors() {
        let r = parse_da("20240101-20241231").unwrap();
        assert_eq!(r.min.to_string(), "2024-01-01");
        assert_eq!(r.max.to_string(), "2024-12-31");
        assert!(r.contains(&parse_da("20240615").unwrap().min));

        assert!(parse_da("202413").is_err(), "month 13");
        assert!(parse_da("20240230").is_err(), "day 30 in February");
        assert!(parse_da("202").is_err());
        assert!(parse_da("abcd").is_err());
    }

    #[test]
    fn reversed_da_tm_ranges_are_rejected() {
        // A range whose end precedes its start is malformed, like parse_dt.
        assert!(parse_da("20241231-20240101").is_err(), "reversed DA range");
        assert!(parse_tm("120000-080000").is_err(), "reversed TM range");
        // normal forward ranges still parse
        assert!(parse_da("20240101-20241231").is_ok());
        assert!(parse_tm("080000-120000").is_ok());
    }

    #[test]
    fn tm_shapes_and_round_trip() {
        assert_eq!(format_tm(parse_tm("103010").unwrap().min), "103010");
        assert_eq!(parse_tm("10").unwrap().min.to_string(), "10:00:00");
        assert_eq!(parse_tm("1030").unwrap().min.to_string(), "10:30:00");
        assert_eq!(
            parse_tm("10.30.15.5").unwrap().min.to_string(),
            "10:30:15.500"
        );
        assert_eq!(
            parse_tm("103015.123456").unwrap().min.nanosecond(),
            123_456_000
        );
        assert_eq!(
            parse_tm("10:30:15:123").unwrap().min.to_string(),
            "10:30:15.123"
        );
        assert_eq!(
            parse_tm("103015.1200").unwrap().min.nanosecond(),
            120_000_000
        );
        let r = parse_tm("080000-120000").unwrap();
        assert!(r.contains(&parse_tm("0900").unwrap().min));
        assert_eq!(format_tm(parse_tm("103015.5").unwrap().min), "103015.5");

        // a sub-microsecond fraction has no DICOM representation: no bare '.'
        let sub_micro = NaiveTime::from_hms_nano_opt(10, 30, 15, 999).unwrap();
        assert_eq!(format_tm(sub_micro), "103015");
        let one_micro = NaiveTime::from_hms_nano_opt(10, 30, 15, 1_000).unwrap();
        assert_eq!(format_tm(one_micro), "103015.000001");

        assert!(parse_tm("24").is_err(), "hour 24");
        assert!(parse_tm("1060").is_err(), "minute 60");
        assert!(parse_tm("1").is_err(), "odd digit count");
    }

    #[test]
    fn dt_offset_is_the_conformant_bare_form_and_validates() {
        // PS3.5 Table 6.2-1: DT's UTC offset is `+HHMM`/`-HHMM`; the `&` of the
        // standard's notation is a placeholder for the sign, not a wire byte.
        let text = format_dt(parse_dt("20170101120000+0530").unwrap().min);
        assert_eq!(text, "20170101120000+0530");
        assert!(!text.contains('&'), "no ampersand in a DT value: {text:?}");
        assert!(
            crate::validation::validate_single(crate::model::vr::Vr::Dt, &text).is_ok(),
            "the canonical output must validate: {text:?}"
        );
        // Legacy `&ZZXX` (and a fraction before the offset) are still accepted
        // on read, so old data keeps validating.
        for legacy in [
            "20170101120000&+0530",
            "20170101120000&-0800",
            "20170101120000.123456+0100",
            "20170101120000.123456&+0100",
        ] {
            assert!(
                crate::validation::validate_single(crate::model::vr::Vr::Dt, legacy).is_ok(),
                "{legacy:?}"
            );
        }
        // A negative offset round-trips through format -> validate too.
        for input in ["20170101120000+0530", "20170101120000-0800"] {
            let point = parse_dt(input).unwrap().min;
            let formatted = format_dt(point);
            assert!(!formatted.contains('&'), "{formatted:?}");
            assert!(
                crate::validation::validate_single(crate::model::vr::Vr::Dt, &formatted).is_ok(),
                "{formatted:?}"
            );
        }
        // A complete datetime followed by a 5-byte signed offset is an offset,
        // not a range; a real range keeps parsing as a range.
        assert!(crate::validation::validate_single(
            crate::model::vr::Vr::Dt,
            "20170101120000-0800"
        )
        .is_ok());
        assert!(
            crate::validation::validate_single(crate::model::vr::Vr::Dt, "20240101-20241231")
                .is_ok()
        );
        // On the wire `20170101120000-0800` is a single point with an offset.
        let p = parse_dt("20170101120000-0800").unwrap();
        assert_eq!(
            p.min.offset.map(|o| o.local_minus_utc()),
            Some(-8 * 3600),
            "a DT range must not swallow a negative offset"
        );
    }

    #[test]
    fn dt_shapes_offsets_and_round_trip() {
        let p = parse_dt("20240305103015").unwrap().min;
        assert_eq!(p.naive.to_string(), "2024-03-05 10:30:15");
        assert_eq!(p.offset, None);

        let with_off = parse_dt("20240305103015+0530").unwrap().min;
        assert_eq!(
            with_off.offset.map(|o| o.local_minus_utc()),
            Some(5 * 3600 + 30 * 60)
        );
        assert_eq!(format_dt(with_off), "20240305103015+0530");
        // the canonical output must itself pass the strict DT validator
        assert!(
            crate::validation::validate_single(crate::model::vr::Vr::Dt, &format_dt(with_off))
                .is_ok()
        );

        let colon_off = parse_dt("20240305103015-08:00").unwrap().min;
        assert_eq!(
            colon_off.offset.map(|o| o.local_minus_utc()),
            Some(-8 * 3600)
        );
        assert_eq!(format_dt(colon_off), "20240305103015-0800");

        let frac = parse_dt("20240305103015.123456+0100").unwrap().min;
        assert_eq!(frac.naive.nanosecond(), 123_456_000);
        assert_eq!(format_dt(frac), "20240305103015.123456+0100");

        assert_eq!(
            format_dt(parse_dt("202403051030").unwrap().min),
            "20240305103000",
            "canonical output is always 14 digits"
        );
        assert_eq!(format_dt(parse_dt("2024").unwrap().min), "20240101000000");

        let r = parse_dt("20240101-20241231").unwrap();
        assert_eq!(r.max.naive.to_string(), "2024-12-31 00:00:00");

        assert!(parse_dt("20240305T103015").is_err(), "non-digit separator");
        assert!(parse_dt("20240305103015+2500").is_err(), "offset hour > 14");
        assert!(
            parse_dt("20240305103015.1234567890").is_err(),
            "fraction too long"
        );

        // PS3.3 §6.2: a negative offset is limited to 12 hours (positive to 14).
        // The guard also catches malformed offsets when validating DT text.
        assert!(
            has_invalid_dt_offset("20240305103015-1300"),
            "negative offset hour > 12"
        );
        assert!(
            !has_invalid_dt_offset("20240305103015-1200"),
            "negative offset of 12h is allowed"
        );
        assert!(
            !has_invalid_dt_offset("20240305103015+1400"),
            "positive offset of 14h is allowed"
        );
        assert!(
            has_invalid_dt_offset("20240305103015+1500"),
            "positive offset hour > 14"
        );
    }

    #[test]
    fn review_non_ascii_dt_time_returns_an_error() {
        for value in ["20240101aéz", "20240101aéz01"] {
            assert!(parse_dt(value).is_err(), "{value}");
        }
        for offset in ["+1401", "-1201", "+14:01", "-12:01"] {
            assert!(
                crate::validation::validate_single(
                    crate::model::vr::Vr::Dt,
                    &format!("20240101120000{offset}")
                )
                .is_err(),
                "{offset}"
            );
        }
    }

    #[test]
    fn invalid_negative_offsets_do_not_become_reversed_datetime_ranges() {
        for value in [
            "20240101120000-1201",
            "20240101120000-1500",
            "20250101-20240101",
        ] {
            assert!(parse_dt(value).is_err(), "{value}");
        }
        let years = parse_dt("2024-2025").unwrap();
        assert_eq!(
            years.min.naive.date(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap()
        );
        assert_eq!(
            years.max.naive.date(),
            NaiveDate::from_ymd_opt(2025, 1, 1).unwrap()
        );
        let datetimes = parse_dt("20240101120000-20240101130000").unwrap();
        assert!(datetimes.min.naive < datetimes.max.naive);
        let offset = parse_dt("20240101120000-1200").unwrap();
        assert_eq!(offset.min, offset.max);
        assert_eq!(offset.min.offset.unwrap().local_minus_utc(), -43200);
        // Absolute time increases even though the local wall clock decreases.
        let offsets = parse_dt("20240101120000+0800-20240101113000+0700").unwrap();
        assert!(offsets.min.to_fixed().unwrap() < offsets.max.to_fixed().unwrap());
    }

    #[test]
    fn non_ascii_offset_is_rejected_without_panicking() {
        // review #10: a multibyte char in the offset must not slice mid-char.
        assert!(parse_dt("20240101+0é0").is_err());
    }

    #[test]
    fn dt_to_fixed_keeps_the_wall_clock_time() {
        // review #11: 12:00+0800 is 12:00 local, not 20:00+08:00.
        let at = parse_dt("20261029120000+0800")
            .unwrap()
            .min
            .to_fixed()
            .unwrap();
        assert_eq!(at.to_rfc3339(), "2026-10-29T12:00:00+08:00");
    }

    #[test]
    fn dt_ranges_account_for_offsets() {
        let r = parse_dt("20240101130000+0200-20240101120000+0000").unwrap();
        assert!(r.min.to_fixed().unwrap() < r.max.to_fixed().unwrap());
        assert!(parse_dt("20240101120000+0000-20240101130000+0200").is_err());

        let r = parse_dt("20240101100000-0500-20240101110000-0500").unwrap();
        assert_eq!(r.min.offset.map(|o| o.local_minus_utc()), Some(-5 * 3600));
        assert_eq!(r.max.offset.map(|o| o.local_minus_utc()), Some(-5 * 3600));
        let open = parse_dt("20240101100000-0500-").unwrap();
        assert_eq!(open.min, open.max);
        assert_eq!(open.min.offset.unwrap().local_minus_utc(), -5 * 3600);
        assert!(
            parse_dt("-20240101100000").is_err(),
            "open start cannot be represented"
        );
        // A single offset leaves the other endpoint dependent on the dataset.
        assert!(parse_dt("20240101130000-20240101120000-0500").is_ok());
    }

    #[test]
    fn tm_and_dt_fraction_ordering_and_local_partial_ranges() {
        assert!(parse_tm("090000.9-090000.10").is_err());
        assert!(parse_tm("090000.10-090000.9").is_ok());
        assert!(parse_tm("090000.10-090000.1").is_ok());

        assert!(parse_dt("20240101090000.9-20240101090000.10").is_err());
        assert!(parse_dt("20240101090000.10-20240101090000.9").is_ok());
        assert!(parse_dt("20240101090000.10-20240101090000.1").is_ok());

        assert!(parse_dt("20240101-202401").is_ok());
        assert!(parse_dt("202401-20240101").is_ok());
        assert!(parse_dt("20240101120000-2024010112").is_ok());
        assert!(parse_dt("20240102-202401").is_err());
    }

    #[test]
    fn leap_second_parses_and_formats() {
        let leap = parse_tm("235960.5").unwrap().min;
        assert_eq!(leap.second(), 59);
        assert_eq!(leap.nanosecond(), 1_500_000_000);
        assert_eq!(format_tm(leap), "235960.5");

        let dt = parse_dt("20240101235960").unwrap().min;
        assert_eq!(format_dt(dt), "20240101235960");
        let dt_frac = parse_dt("20240101235960.123456").unwrap().min;
        assert_eq!(format_dt(dt_frac), "20240101235960.123456");
        assert!(parse_dt("20240101235960-20240102000000").is_ok());
        assert!(parse_dt("20240102000000-20240101235960").is_err());
    }

    #[test]
    fn malformed_long_dt_inputs_do_not_scan_quadratically() {
        assert!(parse_dt(&"-".repeat(10_000)).is_err());
        assert!(parse_dt(&"20240101-".repeat(5_000)).is_err());
    }
}

#[cfg(test)]
mod cm_regression {
    use super::*;
    use crate::model::vr::Vr;

    #[test]
    fn cm04_year_range_is_not_a_bad_offset() {
        // "2024-2025" is a valid DT year range, not year 2024 at -20:25.
        assert!(!has_invalid_dt_offset("2024-2025"));
        assert!(parse_dt("2024-2025").is_ok());
        assert!(crate::validation::validate_single(Vr::Dt, "2024-2025").is_ok());
        // A genuinely out-of-range offset is still rejected.
        assert!(has_invalid_dt_offset("20240305103015+1500"));
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    #[test]
    fn digits_and_empty_range_edges() {
        // a non-digit dotted component rejects through digits()
        assert!(parse_da("2024.ab.05").is_err());
        // an open-ended DA range repeats the min as the max
        let r = parse_da("20240101-").unwrap();
        assert_eq!(r.min, r.max);
    }

    #[test]
    fn tm_lenient_and_invalid_shapes() {
        assert!(parse_tm("").is_err(), "empty TM");
        assert!(parse_tm(":").is_err(), "colon form with no digits");
        assert_eq!(
            parse_tm("10.30.15").unwrap().min.to_string(),
            "10:30:15",
            "three dotted parts is HH.mm.ss"
        );
        assert!(parse_tm("1.2.3.4.5").is_err(), "too many dotted parts");
        assert!(parse_tm("103015.1234567").is_err(), "fraction too long");
        assert_eq!(
            parse_tm(".5").unwrap().min.nanosecond(),
            500_000_000,
            "an empty main part is hour zero"
        );
    }

    #[test]
    fn dt_offset_and_shape_variants() {
        let two_digit = parse_dt("20240305103015+08").unwrap().min;
        assert_eq!(
            two_digit.offset.map(|o| o.local_minus_utc()),
            Some(8 * 3600),
            "two-digit offset"
        );

        let date_only = parse_dt("2024.03.05").unwrap().min;
        assert_eq!(date_only.naive.to_string(), "2024-03-05 00:00:00");

        let hour_only = parse_dt("2024030510").unwrap().min;
        assert_eq!(hour_only.naive.to_string(), "2024-03-05 10:00:00");

        assert!(parse_dt("20240305103").is_err(), "odd-length hour field");
    }

    #[test]
    fn dt_range_with_a_single_offset_is_not_reversed() {
        let r = parse_dt("20240101120000+0100-20240101130000").unwrap();
        assert!(r.min.naive < r.max.naive);
    }

    #[test]
    fn short_offset_suffix_is_not_treated_as_an_offset() {
        // a one-digit suffix is neither a 2- nor 4-digit offset; the scan skips it
        assert!(!has_invalid_dt_offset("2024-2"));
    }
}
