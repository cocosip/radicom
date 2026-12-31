//! Shared DICOM string padding rules (PS3.5 Table 6.2-1).
//!
//! DICOM string VRs are space padded and `UI` is NUL padded, but legacy
//! writers commonly use the other pad character. These helpers keep the
//! tolerance in one place so the reader, writer, validation and network layers
//! agree about what counts as padding versus content.

use crate::model::vr::Vr;

/// Trims insignificant leading/trailing spaces and NULs from an AE title.
///
/// PS3.5 Table 6.2-1 makes leading and trailing spaces in an AE value
/// insignificant; legacy peers also NUL-pad it.
pub fn trim_ae_title(value: &str) -> &str {
    value.trim_matches([' ', '\0'])
}

/// Trims leading/trailing spaces and NULs from a UID (`UI`) value.
///
/// A UID cannot contain either character, so removing all surrounding copies
/// is safe. `UI` is NUL padded by the standard and space padded by some legacy
/// writers.
pub fn trim_uid(value: &str) -> &str {
    value.trim_matches([' ', '\0'])
}

/// Trims trailing spaces and NULs from any string value.
pub fn trim_trailing_padding(value: &str) -> &str {
    value.trim_end_matches([' ', '\0'])
}

/// Applies the read-path padding tolerance for `vr`.
///
/// `UI` loses all trailing spaces/NULs and `AE` loses leading/trailing spaces
/// and NULs. Other string VRs lose one legal pad character and, if still
/// present, one legacy trailing NUL. Non-string VRs are returned unchanged.
pub fn trim_string_padding(vr: Vr, value: &str) -> &str {
    if !vr.is_string() {
        return value;
    }
    if vr == Vr::Ui {
        return trim_uid(value);
    }
    if vr == Vr::Ae {
        return trim_ae_title(value);
    }
    let mut value = value;
    let pad = vr.padding() as char;
    if value.ends_with(pad) {
        value = &value[..value.len() - pad.len_utf8()];
    }
    if let Some(stripped) = value.strip_suffix('\0') {
        value = stripped;
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ae_and_uid_helpers_trim_both_or_trailing_padding() {
        assert_eq!(trim_ae_title(" SCP\0 "), "SCP");
        assert_eq!(trim_ae_title(" \0"), "");
        assert_eq!(trim_uid(" 1.2.3 \0"), "1.2.3");
        assert_eq!(trim_trailing_padding("comment\0 "), "comment");
    }

    #[test]
    fn string_padding_tolerates_one_legacy_pad_without_eating_content() {
        assert_eq!(trim_string_padding(Vr::Cs, "CTX\0"), "CTX");
        assert_eq!(trim_string_padding(Vr::Lo, "ABC\0"), "ABC");
        assert_eq!(trim_string_padding(Vr::Lo, "AB\0\0"), "AB\0");
        assert_eq!(trim_string_padding(Vr::Lo, "A "), "A");
        assert_eq!(trim_string_padding(Vr::Ui, " 1.2.3 "), "1.2.3");
        assert_eq!(trim_string_padding(Vr::Ae, " SCP "), "SCP");
        assert_eq!(trim_string_padding(Vr::Us, "raw "), "raw ");
    }
}
