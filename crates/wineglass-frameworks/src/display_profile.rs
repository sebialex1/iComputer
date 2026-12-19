//! Logical guest screen dimensions, independent of host-window scaling.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayProfile {
    long_side: u16,
    short_side: u16,
}

impl DisplayProfile {
    /// Preserve the original Wineglass phone viewport.
    pub const DEFAULT: Self = Self {
        long_side: 844,
        short_side: 390,
    };

    /// A comparable 16:9 phone viewport, expressed in logical points.
    pub const PHONE_16_9: Self = Self {
        long_side: 720,
        short_side: 405,
    };

    /// Parse two ASCII decimal dimensions from 240 through 2048 points each.
    /// The two sides can be written in either order; orientation determines
    /// which one becomes the width when the guest reads the display metrics.
    pub fn parse(raw: &str) -> Option<Self> {
        if !(7..=9).contains(&raw.len()) {
            return None;
        }
        let side = |text: &str| {
            if !(3..=4).contains(&text.len()) || !text.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let n = text.parse::<u16>().ok()?;
            (240..=2048).contains(&n).then_some(n)
        };
        let (width, height) = raw.split_once('x')?;
        let (width, height) = (side(width)?, side(height)?);
        Some(Self {
            long_side: width.max(height),
            short_side: width.min(height),
        })
    }

    /// Return the guest width and height in logical points in this orientation.
    pub fn dimensions(self, landscape: bool) -> (f32, f32) {
        let long = f32::from(self.long_side);
        let short = f32::from(self.short_side);
        if landscape {
            (long, short)
        } else {
            (short, long)
        }
    }
}

impl Default for DisplayProfile {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_retains_the_current_guest_dimensions() {
        let profile = DisplayProfile::default();
        assert_eq!(profile.dimensions(true), (844.0, 390.0));
        assert_eq!(profile.dimensions(false), (390.0, 844.0));
    }

    #[test]
    fn sixteen_by_nine_profile_rotates_without_stretching() {
        let landscape_first = DisplayProfile::parse("720x405").unwrap();
        assert_eq!(landscape_first, DisplayProfile::PHONE_16_9);
        assert_eq!(landscape_first, DisplayProfile::parse("405x720").unwrap());
        assert_eq!(landscape_first.dimensions(true), (720.0, 405.0));
        assert_eq!(landscape_first.dimensions(false), (405.0, 720.0));
    }

    #[test]
    fn accepted_dimensions_include_both_bounded_endpoints() {
        let p = DisplayProfile::parse("240x2048").unwrap();
        assert_eq!(p.dimensions(true), (2048.0, 240.0));
        assert_eq!(p.dimensions(false), (240.0, 2048.0));
    }

    #[test]
    fn invalid_formats_and_out_of_range_sides_are_rejected() {
        for raw in [
            "",
            "720",
            "x405",
            "720x",
            "720x405x720",
            "720X405",
            "720×405",
            "720.0x405",
            "+720x405",
            "-720x405",
            " 720x405",
            "720x405\n",
            "０７２０x405",
            "0x720",
            "239x720",
            "720x2049",
            "65536x405",
            "9999999999999999999x405",
        ] {
            assert_eq!(DisplayProfile::parse(raw), None, "{raw:?}");
        }
    }
}
