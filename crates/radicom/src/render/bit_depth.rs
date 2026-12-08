//! `BitDepth`: allocated/stored/high-bit/signedness description (REND-06).
//! Mirrors fo-dicom `Imaging.BitDepth`.

/// Describes how a pixel value is bit-packed (REND-06 `BitDepth`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitDepth {
    /// Bits occupied per sample in storage (`(0028,0100)`).
    pub allocated: u16,
    /// Significant bits (`(0028,0101)`); 0 means "unspecified".
    pub stored: u16,
    /// Position of the most significant stored bit (`(0028,0102)`).
    pub high_bit: u16,
    /// `true` when Pixel Representation (`(0028,0103)` … signed) is 1.
    pub signed: bool,
}

impl BitDepth {
    /// Builds the packing description from its four DICOM fields.
    pub const fn new(allocated: u16, stored: u16, high_bit: u16, signed: bool) -> Self {
        BitDepth {
            allocated,
            stored,
            high_bit,
            signed,
        }
    }

    /// The smallest representable stored value.
    pub fn min_value(&self) -> i64 {
        if self.stored == 0 {
            return 0;
        }
        if self.signed {
            if self.stored >= 64 {
                i64::MIN
            } else {
                -(1i64 << (self.stored - 1))
            }
        } else {
            0
        }
    }

    /// The largest representable stored value.
    pub fn max_value(&self) -> i64 {
        if self.stored == 0 {
            return 0;
        }
        if self.signed {
            if self.stored >= 64 {
                i64::MAX
            } else {
                (1i64 << (self.stored - 1)) - 1
            }
        } else if self.stored >= 63 {
            i64::MAX
        } else {
            (1i64 << self.stored) - 1
        }
    }

    /// The next power of two ≥ the allocated storage width (buffer size bucket).
    pub fn next_power_of_two(&self) -> u32 {
        (self.allocated.max(1) as u32).next_power_of_two()
    }

    /// Normalises a raw stored value to the low `stored` bits: left-align on the
    /// high bit, then drop the sub-bit padding. The common low-aligned case
    /// (`high_bit + 1 == stored`) leaves the value unchanged; malformed depth
    /// metadata (stored 0, stored > allocated, high_bit ≥ allocated) passes
    /// through unchanged (docs).
    pub fn normalize(&self, value: u16) -> u16 {
        if self.stored == 0 || self.stored > self.allocated || self.high_bit >= self.allocated {
            return value;
        }
        // Drop any junk above the high bit first: an 8-bit allocated value with
        // HighBit 3 must lose bits 4..7 instead of shifting them back in
        // (review #6).
        let value = if self.high_bit + 1 >= 16 {
            value
        } else {
            value & ((1u16 << (self.high_bit + 1)) - 1)
        };
        let up = self.allocated - self.high_bit - 1;
        let down = self.allocated - self.stored;
        value
            .checked_shl(up as u32)
            .unwrap_or(0)
            .wrapping_shr(down as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_and_max_follow_signedness() {
        let unsigned = BitDepth::new(16, 12, 11, false);
        assert_eq!((unsigned.min_value(), unsigned.max_value()), (0, 4095));
        let signed = BitDepth::new(16, 12, 11, true);
        assert_eq!((signed.min_value(), signed.max_value()), (-2048, 2047));
        // unspecified stored depth → (0, 0)
        assert_eq!((BitDepth::new(16, 0, 0, false).min_value(), 0), (0, 0));
    }

    #[test]
    fn normalize_is_identity_for_low_aligned_values() {
        // allocated 16, stored 12, high bit 11 → low-aligned, value unchanged
        let d = BitDepth::new(16, 12, 11, false);
        assert_eq!(d.normalize(0x0FFF), 0x0FFF);
        assert_eq!(d.normalize(0), 0);
    }

    #[test]
    fn normalize_drops_high_bit_padding() {
        // stored 12 bits left-aligned at the top of 16 → shift right by 4
        let d = BitDepth::new(16, 12, 15, false);
        assert_eq!(d.normalize(0xF000), 0x0F00);
    }

    #[test]
    fn normalize_drops_junk_above_the_high_bit() {
        // allocated 8, stored 4, high bit 3: bits 4..7 are padding and must not
        // survive the shift round-trip (review #6).
        let d = BitDepth::new(8, 4, 3, false);
        assert_eq!(d.normalize(0xF0), 0);
        assert_eq!(d.normalize(0x0F), 0x0F);
    }

    #[test]
    fn next_power_of_two_buckets_the_allocation() {
        assert_eq!(BitDepth::new(8, 8, 7, false).next_power_of_two(), 8);
        assert_eq!(BitDepth::new(12, 12, 11, false).next_power_of_two(), 16);
        assert_eq!(BitDepth::new(16, 16, 15, false).next_power_of_two(), 16);
    }

    #[test]
    fn extreme_depths_saturate_and_malformed_depth_passes_through() {
        // 64-bit signed saturates instead of overflowing the shift.
        let signed64 = BitDepth::new(64, 64, 63, true);
        assert_eq!(
            (signed64.min_value(), signed64.max_value()),
            (i64::MIN, i64::MAX)
        );
        // 63 significant unsigned bits is the widest non-overflowing shift.
        assert_eq!(BitDepth::new(64, 63, 62, false).max_value(), i64::MAX);
        // stored 0 → (0, 0) on both ends.
        let unspecified = BitDepth::new(16, 0, 0, false);
        assert_eq!((unspecified.min_value(), unspecified.max_value()), (0, 0));
        // malformed depth metadata (stored 0, stored > allocated, high_bit ≥
        // allocated) passes through unchanged.
        assert_eq!(BitDepth::new(8, 0, 0, false).normalize(0xAB), 0xAB);
        assert_eq!(BitDepth::new(8, 9, 0, false).normalize(0xAB), 0xAB);
        assert_eq!(BitDepth::new(8, 4, 8, false).normalize(0xAB), 0xAB);
    }
}
