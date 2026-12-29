//! Value Representation (VR-01, VR-02).

use crate::error::{DataError, Error};

/// The 34 standard VRs plus internal markers.
///
/// `Item`, `ItemDelim` and `SeqDelim` mark item-family elements during
/// parsing/writing; `Implicit` is the placeholder used when an element's VR
/// could not be determined in explicit-VR context. Internal VRs never appear
/// in serialized VR fields and cannot be produced by [`Vr::parse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Vr {
    /// AE: Application Entity, a short name of an entity.
    Ae,
    /// AS: Age String, `nnnD`, `nnnW`, `nnnM` or `nnnY`.
    As,
    /// AT: Attribute Tag, one 32-bit tag.
    At,
    /// CS: Code String, an enumerated code.
    Cs,
    /// DA: Date, `YYYYMMDD`.
    Da,
    /// DS: Decimal String.
    Ds,
    /// DT: Date Time.
    Dt,
    /// FD: Floating Point Double, 64-bit.
    Fd,
    /// FL: Floating Point Single, 32-bit.
    Fl,
    /// IS: Integer String.
    Is,
    /// LO: Long String, up to 64 characters.
    Lo,
    /// LT: Long Text, up to 10 240 characters.
    Lt,
    /// OB: Other Byte, byte-oriented binary data.
    Ob,
    /// OD: Other Double, 64-bit floats.
    Od,
    /// OF: Other Float, 32-bit floats.
    Of,
    /// OL: Other Long, 32-bit words.
    Ol,
    /// OV: Other Very Long, 64-bit words.
    Ov,
    /// OW: Other Word, 16-bit words.
    Ow,
    /// PN: Person Name.
    Pn,
    /// SH: Short String, up to 16 characters.
    Sh,
    /// SL: Signed Long, a 32-bit integer.
    Sl,
    /// SQ: Sequence of items.
    Sq,
    /// SS: Signed Short, a 16-bit integer.
    Ss,
    /// ST: Short Text, up to 1024 characters.
    St,
    /// SV: Signed Very Long, a 64-bit integer.
    Sv,
    /// TM: Time of day.
    Tm,
    /// UC: Unlimited Characters.
    Uc,
    /// UI: Unique Identifier.
    Ui,
    /// UL: Unsigned Long, a 32-bit integer.
    Ul,
    /// UN: Unknown, raw bytes.
    Un,
    /// UR: Universal Resource Identifier.
    Ur,
    /// US: Unsigned Short, a 16-bit integer.
    Us,
    /// UT: Unlimited Text.
    Ut,
    /// UV: Unsigned Very Long, a 64-bit integer.
    Uv,
    /// Item marker opening a sequence item; internal, never serialized.
    Item,
    /// Item Delimitation Item marker; internal, never serialized.
    ItemDelim,
    /// Sequence Delimitation Item marker; internal, never serialized.
    SeqDelim,
    /// Placeholder for an element whose VR is unknown in implicit-VR context.
    Implicit,
}

impl Vr {
    /// Two-letter code; internal VRs report `"NONE"` (never serialized).
    #[inline]
    pub const fn code(self) -> &'static str {
        match self {
            Vr::Ae => "AE",
            Vr::As => "AS",
            Vr::At => "AT",
            Vr::Cs => "CS",
            Vr::Da => "DA",
            Vr::Ds => "DS",
            Vr::Dt => "DT",
            Vr::Fd => "FD",
            Vr::Fl => "FL",
            Vr::Is => "IS",
            Vr::Lo => "LO",
            Vr::Lt => "LT",
            Vr::Ob => "OB",
            Vr::Od => "OD",
            Vr::Of => "OF",
            Vr::Ol => "OL",
            Vr::Ov => "OV",
            Vr::Ow => "OW",
            Vr::Pn => "PN",
            Vr::Sh => "SH",
            Vr::Sl => "SL",
            Vr::Sq => "SQ",
            Vr::Ss => "SS",
            Vr::St => "ST",
            Vr::Sv => "SV",
            Vr::Tm => "TM",
            Vr::Uc => "UC",
            Vr::Ui => "UI",
            Vr::Ul => "UL",
            Vr::Un => "UN",
            Vr::Ur => "UR",
            Vr::Us => "US",
            Vr::Ut => "UT",
            Vr::Uv => "UV",
            _ => "NONE",
        }
    }

    /// True for the text VRs, whose value is stored as a string.
    #[inline]
    pub const fn is_string(self) -> bool {
        matches!(
            self,
            Vr::Ae
                | Vr::As
                | Vr::Cs
                | Vr::Da
                | Vr::Ds
                | Vr::Dt
                | Vr::Is
                | Vr::Lo
                | Vr::Lt
                | Vr::Pn
                | Vr::Sh
                | Vr::St
                | Vr::Tm
                | Vr::Uc
                | Vr::Ui
                | Vr::Ur
                | Vr::Ut
        )
    }

    /// Affected by Specific Character Set (PS3.5 §6.2). `UR` is UTF-8 by
    /// definition and deliberately excluded.
    #[inline]
    pub const fn is_character_encoded(self) -> bool {
        matches!(
            self,
            Vr::Lo | Vr::Lt | Vr::Pn | Vr::Sh | Vr::St | Vr::Uc | Vr::Ut
        )
    }

    /// 16-bit (short-form) length field; false = 32-bit (long-form).
    pub const fn is_16bit_length(self) -> bool {
        !matches!(
            self,
            Vr::Ob
                | Vr::Od
                | Vr::Of
                | Vr::Ol
                | Vr::Ov
                | Vr::Ow
                | Vr::Sq
                | Vr::Uc
                | Vr::Un
                | Vr::Ur
                | Vr::Ut
                | Vr::Uv
                | Vr::Sv
        )
    }

    /// Values may repeat for this VR. Matches fo-dicom `DicomVR.IsMultiValue`:
    /// false only for LT/ST/UR/UT/SQ (and the internal item markers); every
    /// other VR — string and binary alike — is multi-valued.
    #[inline]
    pub const fn is_multi_value(self) -> bool {
        !matches!(
            self,
            Vr::Lt
                | Vr::St
                | Vr::Ur
                | Vr::Ut
                | Vr::Sq
                | Vr::Item
                | Vr::ItemDelim
                | Vr::SeqDelim
                | Vr::Implicit
        )
    }

    /// Value padding byte (spec "pad").
    #[inline]
    pub const fn padding(self) -> u8 {
        if matches!(self, Vr::Ui) {
            0x00
        } else if self.is_string() || matches!(self, Vr::Sq) {
            b' '
        } else {
            0x00
        }
    }

    /// True for the signed integer VRs (SS/SL/SV). Used so binary widening
    /// sign-extends only for signed source values (CM-02).
    pub const fn is_signed_integer(self) -> bool {
        matches!(self, Vr::Ss | Vr::Sl | Vr::Sv)
    }

    /// Byte size of one value unit (spec "unit"); 0 for SQ and the
    /// internal VRs.
    #[inline]
    pub const fn unit_size(self) -> usize {
        match self {
            Vr::At => 4,
            Vr::Fd | Vr::Od | Vr::Ov | Vr::Sv | Vr::Uv => 8,
            Vr::Fl | Vr::Of | Vr::Ol => 4,
            Vr::Ob | Vr::Un => 1,
            Vr::Ow => 2,
            Vr::Sl | Vr::Ul => 4,
            Vr::Ss | Vr::Us => 2,
            Vr::Sq | Vr::Item | Vr::ItemDelim | Vr::SeqDelim | Vr::Implicit => 0,
            _ => 1, // string VRs
        }
    }

    /// Unit size used for endianness conversion (spec "swap"): AT
    /// swaps its two 2-byte components; everything else matches
    /// [`Vr::unit_size`].
    #[inline]
    pub const fn byte_swap_size(self) -> usize {
        if matches!(self, Vr::At) {
            2
        } else {
            self.unit_size()
        }
    }

    /// True while an explicit-VR parse of these bytes is possible.
    /// Dispatches on the first byte (hot path, VR-02).
    pub fn try_parse(code: &[u8; 2]) -> Option<Vr> {
        let second = code[1];
        let vr = match code[0] {
            b'A' => match second {
                b'E' => Vr::Ae,
                b'S' => Vr::As,
                b'T' => Vr::At,
                _ => return None,
            },
            b'C' if second == b'S' => Vr::Cs,
            b'D' => match second {
                b'A' => Vr::Da,
                b'S' => Vr::Ds,
                b'T' => Vr::Dt,
                _ => return None,
            },
            b'F' => match second {
                b'D' => Vr::Fd,
                b'L' => Vr::Fl,
                _ => return None,
            },
            b'I' if second == b'S' => Vr::Is,
            b'L' => match second {
                b'O' => Vr::Lo,
                b'T' => Vr::Lt,
                _ => return None,
            },
            b'O' => match second {
                b'B' => Vr::Ob,
                b'D' => Vr::Od,
                b'F' => Vr::Of,
                b'L' => Vr::Ol,
                b'V' => Vr::Ov,
                b'W' => Vr::Ow,
                _ => return None,
            },
            b'P' if second == b'N' => Vr::Pn,
            b'S' => match second {
                b'H' => Vr::Sh,
                b'L' => Vr::Sl,
                b'Q' => Vr::Sq,
                b'S' => Vr::Ss,
                b'T' => Vr::St,
                b'V' => Vr::Sv,
                _ => return None,
            },
            b'T' if second == b'M' => Vr::Tm,
            b'U' => match second {
                b'C' => Vr::Uc,
                b'I' => Vr::Ui,
                b'L' => Vr::Ul,
                b'N' => Vr::Un,
                b'R' => Vr::Ur,
                b'S' => Vr::Us,
                b'T' => Vr::Ut,
                b'V' => Vr::Uv,
                _ => return None,
            },
            _ => return None,
        };
        Some(vr)
    }

    /// Like [`Vr::try_parse`] but returns an [`Error`] on unknown codes.
    pub fn parse(code: &[u8; 2]) -> Result<Vr, Error> {
        Vr::try_parse(code).ok_or_else(|| {
            Error::Data(DataError::Other {
                message: format!("unknown VR code {:02X} {:02X}", code[0], code[1]),
            })
        })
    }

    /// Parses a two-letter string such as `"PN"`.
    pub fn parse_str(s: &str) -> Result<Vr, Error> {
        let b = s.as_bytes();
        if b.len() == 2 {
            Vr::parse(&[b[0], b[1]])
        } else {
            Err(Error::Data(DataError::Other {
                message: format!("invalid VR \"{s}\": expected two letters"),
            }))
        }
    }
}

impl std::fmt::Display for Vr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

/// Formats an `f64` as a DICOM DS value: at most 16 characters, no lower-case
/// exponent. `format!("{value}")` can print `0.30000000000000004` (19 chars) or
/// drop tiny values to "0", which produces an invalid DS (PR-11).
///
/// Lives in `model` (always compiled) so both the render pipeline and the print
/// models can share it without making `print` depend on the `render` feature
/// (PR-C-07).
pub(crate) fn format_ds(value: f64) -> String {
    if !value.is_finite() {
        return "0".to_string();
    }
    // Rust's Display for f64 is the shortest round-tripping decimal form. Use
    // it whenever it fits the 16-character DS limit instead of rounding to six
    // fractional digits (which lost value, e.g. 0.00001234 -> "0.000012").
    let shortest = format!("{value}");
    if shortest.len() <= 16 && !shortest.contains(['e', 'E']) {
        return shortest;
    }
    // Fixed form is too long (or too tiny). Scientific notation is allowed by
    // DS; keep as many significant digits as fit in 16 characters.
    for precision in (0..=15).rev() {
        let exponent = format!("{:.prec$E}", value, prec = precision);
        let normalized = normalize_scientific(&exponent);
        if normalized.len() <= 16 {
            return normalized;
        }
    }
    "0".to_string()
}

/// Trims trailing zeros in the mantissa and exponent leading zeros from an
/// uppercase scientific notation string (`1.500E-07` -> `1.5E-7`).
pub(crate) fn normalize_scientific(text: &str) -> String {
    let Some((mantissa, exponent)) = text.split_once('E') else {
        return text.to_string();
    };
    let mut mantissa = mantissa.to_string();
    if mantissa.contains('.') {
        while mantissa.ends_with('0') {
            mantissa.pop();
        }
        if mantissa.ends_with('.') {
            mantissa.pop();
        }
    }
    let (sign, digits) = if let Some(rest) = exponent.strip_prefix('-') {
        ("-", rest)
    } else if let Some(rest) = exponent.strip_prefix('+') {
        ("", rest)
    } else {
        ("", exponent)
    };
    let digits = digits.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    format!("{mantissa}E{sign}{digits}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The authoritative attribute table, asserted as one
    /// golden matrix over every standard VR: (code, string, charset, len16,
    /// pad, unit, swap).
    #[test]
    fn golden_attribute_table() {
        /// (Vr, code, is_string, charset_sensitive, is_16bit_len, pad, unit, swap)
        type Row = (Vr, &'static str, bool, bool, bool, u8, usize, usize);
        //        VR    code  str  charset 16bit pad    unit swap
        let table: &[Row] = &[
            (Vr::Ae, "AE", true, false, true, b' ', 1, 1),
            (Vr::As, "AS", true, false, true, b' ', 1, 1),
            (Vr::At, "AT", false, false, true, 0x00, 4, 2),
            (Vr::Cs, "CS", true, false, true, b' ', 1, 1),
            (Vr::Da, "DA", true, false, true, b' ', 1, 1),
            (Vr::Ds, "DS", true, false, true, b' ', 1, 1),
            (Vr::Dt, "DT", true, false, true, b' ', 1, 1),
            (Vr::Fd, "FD", false, false, true, 0x00, 8, 8),
            (Vr::Fl, "FL", false, false, true, 0x00, 4, 4),
            (Vr::Is, "IS", true, false, true, b' ', 1, 1),
            (Vr::Lo, "LO", true, true, true, b' ', 1, 1),
            (Vr::Lt, "LT", true, true, true, b' ', 1, 1),
            (Vr::Ob, "OB", false, false, false, 0x00, 1, 1),
            (Vr::Od, "OD", false, false, false, 0x00, 8, 8),
            (Vr::Of, "OF", false, false, false, 0x00, 4, 4),
            (Vr::Ol, "OL", false, false, false, 0x00, 4, 4),
            (Vr::Ov, "OV", false, false, false, 0x00, 8, 8),
            (Vr::Ow, "OW", false, false, false, 0x00, 2, 2),
            (Vr::Pn, "PN", true, true, true, b' ', 1, 1),
            (Vr::Sh, "SH", true, true, true, b' ', 1, 1),
            (Vr::Sl, "SL", false, false, true, 0x00, 4, 4),
            (Vr::Sq, "SQ", false, false, false, b' ', 0, 0),
            (Vr::Ss, "SS", false, false, true, 0x00, 2, 2),
            (Vr::St, "ST", true, true, true, b' ', 1, 1),
            (Vr::Sv, "SV", false, false, false, 0x00, 8, 8),
            (Vr::Tm, "TM", true, false, true, b' ', 1, 1),
            (Vr::Uc, "UC", true, true, false, b' ', 1, 1),
            (Vr::Ui, "UI", true, false, true, 0x00, 1, 1),
            (Vr::Ul, "UL", false, false, true, 0x00, 4, 4),
            (Vr::Un, "UN", false, false, false, 0x00, 1, 1),
            (Vr::Ur, "UR", true, false, false, b' ', 1, 1),
            (Vr::Us, "US", false, false, true, 0x00, 2, 2),
            (Vr::Ut, "UT", true, true, false, b' ', 1, 1),
            (Vr::Uv, "UV", false, false, false, 0x00, 8, 8),
        ];
        assert_eq!(table.len(), 34, "all standard VRs covered");
        for (vr, code, is_str, charset, len16, pad, unit, swap) in table {
            assert_eq!(vr.code(), *code);
            assert_eq!(vr.is_string(), *is_str, "{code} is_string");
            assert_eq!(vr.is_character_encoded(), *charset, "{code} charset");
            assert_eq!(vr.is_16bit_length(), *len16, "{code} len16");
            assert_eq!(vr.padding(), *pad, "{code} pad");
            assert_eq!(vr.unit_size(), *unit, "{code} unit");
            assert_eq!(vr.byte_swap_size(), *swap, "{code} swap");
        }
    }

    #[test]
    fn multi_value_classification() {
        let multi = [
            Vr::Ae,
            Vr::As,
            Vr::Cs,
            Vr::Da,
            Vr::Ds,
            Vr::Dt,
            Vr::Is,
            Vr::Lo,
            Vr::Pn,
            Vr::Sh,
            Vr::Tm,
            Vr::Ui,
            Vr::Uc,
        ];
        for vr in multi {
            assert!(vr.is_multi_value(), "{}", vr);
        }
        let single = [Vr::Lt, Vr::St, Vr::Ur, Vr::Ut];
        for vr in single {
            assert!(!vr.is_multi_value(), "{}", vr);
        }
        // binary VRs are multi-valued too (fo-dicom DicomVR.IsMultiValue); only
        // SQ (and the internal item markers) is not
        for vr in [Vr::Ob, Vr::Ow, Vr::Us, Vr::Ss, Vr::At, Vr::Sv, Vr::Uv] {
            assert!(vr.is_multi_value(), "{vr}");
        }
        assert!(!Vr::Sq.is_multi_value());
    }

    #[test]
    fn parse_all_codes_round_trip() {
        for vr in [
            Vr::Ae,
            Vr::As,
            Vr::At,
            Vr::Cs,
            Vr::Da,
            Vr::Ds,
            Vr::Dt,
            Vr::Fd,
            Vr::Fl,
            Vr::Is,
            Vr::Lo,
            Vr::Lt,
            Vr::Ob,
            Vr::Od,
            Vr::Of,
            Vr::Ol,
            Vr::Ov,
            Vr::Ow,
            Vr::Pn,
            Vr::Sh,
            Vr::Sl,
            Vr::Sq,
            Vr::Ss,
            Vr::St,
            Vr::Sv,
            Vr::Tm,
            Vr::Uc,
            Vr::Ui,
            Vr::Ul,
            Vr::Un,
            Vr::Ur,
            Vr::Us,
            Vr::Ut,
            Vr::Uv,
        ] {
            let code = vr.code();
            assert_eq!(Vr::parse_str(code).unwrap(), vr, "{}", code);
            let bytes: [u8; 2] = code.as_bytes().try_into().unwrap();
            assert_eq!(Vr::parse(&bytes).unwrap(), vr, "{}", code);
        }
    }

    #[test]
    fn parse_rejects_unknown_and_internal() {
        assert!(Vr::try_parse(b"ZZ").is_none());
        assert!(
            Vr::try_parse(b"OX").is_none(),
            "OX handled by reader logic, not parse"
        );
        assert!(Vr::try_parse(b"AO").is_none());
        assert!(Vr::parse_str("PNX").is_err());
        assert!(Vr::parse_str("").is_err());
        assert!(
            Vr::parse(b"NO").is_err(),
            "internal VR NONE is not parseable"
        );
        assert_eq!(
            Vr::parse(b"??").unwrap_err().to_string(),
            "unknown VR code 3F 3F"
        );
    }

    #[test]
    fn internal_vrs() {
        for vr in [Vr::Item, Vr::ItemDelim, Vr::SeqDelim, Vr::Implicit] {
            assert_eq!(vr.code(), "NONE");
            assert_eq!(vr.unit_size(), 0);
            assert!(!vr.is_string());
        }
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    #[test]
    fn format_ds_non_finite_and_tiny_values() {
        assert_eq!(format_ds(f64::NAN), "0");
        assert_eq!(format_ds(f64::INFINITY), "0");
        // The shortest round-tripping decimal wins while it fits; tiny values
        // keep their magnitude instead of collapsing to six-digit rounding.
        let tiny = format_ds(1e-10);
        assert!(tiny.len() <= 16, "DS must fit 16 chars: {tiny}");
        assert_eq!(tiny.parse::<f64>().unwrap(), 1e-10, "round-trips: {tiny}");
        // Fixed notation cannot fit a very small magnitude; scientific stays.
        let scientific = format_ds(1e-20);
        assert!(scientific.len() <= 16, "DS must fit 16 chars: {scientific}");
        assert_eq!(scientific.parse::<f64>().unwrap(), 1e-20);
        assert!(
            scientific.contains('E') || scientific.contains('e'),
            "scientific: {scientific}"
        );
    }
}
