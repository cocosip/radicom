//! The six-byte LUT Descriptor `(0028,3002)` shared header.
//!
//! Three PS3.3 clauses define this element with **different** semantics —
//! C.7.6.3.1.5 (palette colour LUT), C.11.2.1.1 (VOI/modality LUT) and
//! C.11.4.1 (presentation LUT) — so sign handling, the accepted bit depth and
//! the `first_mapped` rule stay with each reader. What is identical across all
//! three is the byte layout and the `0 ⇒ 65536` entry-count convention, and
//! getting those two wrong in one reader is a silent off-by-65536.

/// The three `US`/`SS` values of a LUT Descriptor, read from its in-memory
/// bytes (host order, docs §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LutDescriptorWords {
    /// The declared entry count, with the standard's `0 ⇒ 65536` rule applied.
    pub count: usize,
    /// The second value as its raw 16-bit pattern: its signedness depends on the
    /// descriptor's VR (US or SS), which the caller resolves.
    pub first_mapped: u16,
    /// Bits per entry, as declared.
    pub bits: u16,
}

/// Splits a LUT Descriptor value into its three words; `None` when shorter than
/// the required 6 bytes.
pub(crate) fn parse_lut_descriptor(desc: &[u8]) -> Option<LutDescriptorWords> {
    if desc.len() < 6 {
        return None;
    }
    let declared = u16::from_ne_bytes([desc[0], desc[1]]);
    // PS3.3 C.7.6.3.1.5, C.11.2.1.1 and C.11.4.1: a count of 0 means 65536.
    let count = if declared == 0 {
        65536
    } else {
        declared as usize
    };
    Some(LutDescriptorWords {
        count,
        first_mapped: u16::from_ne_bytes([desc[2], desc[3]]),
        bits: u16::from_ne_bytes([desc[4], desc[5]]),
    })
}

/// Reads `first_mapped` with the signedness its VR implies: `SS` is two's
/// complement, anything else is unsigned (C.11.2.1.1).
pub(crate) fn first_mapped_i32(words: &LutDescriptorWords, vr: crate::model::vr::Vr) -> i32 {
    if vr == crate::model::vr::Vr::Ss {
        (words.first_mapped as i16) as i32
    } else {
        words.first_mapped as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_count_means_65536_entries() {
        let words = parse_lut_descriptor(&[0, 0, 0x2A, 0x00, 16, 0]).unwrap();
        assert_eq!(words.count, 65536);
        assert_eq!(words.first_mapped, 42);
        assert_eq!(words.bits, 16);
    }

    #[test]
    fn a_short_descriptor_is_rejected() {
        assert!(parse_lut_descriptor(&[0, 0, 0, 0, 8]).is_none());
    }

    #[test]
    fn first_mapped_follows_the_descriptor_vr() {
        use crate::model::vr::Vr;
        // second value 0xFFFF
        let words = parse_lut_descriptor(&[1, 0, 0xFF, 0xFF, 8, 0]).unwrap();
        assert_eq!(first_mapped_i32(&words, Vr::Ss), -1);
        assert_eq!(first_mapped_i32(&words, Vr::Us), 65535);
    }
}
