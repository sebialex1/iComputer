//! GLES2 `GL_UNSIGNED_SHORT_5_6_5` texture upload: documented conversion, byte layout,
//! row alignment, and an independent reference decoder for the shipping path.
//!
//! ## What the API documents
//!
//! `glTexImage2D` accepts `type = GL_UNSIGNED_SHORT_5_6_5` (0x8363, per
//! <https://registry.khronos.org/OpenGL/api/GLES/gl.h>) only with `format = GL_RGB` (0x1907)
//! (<https://registry.khronos.org/OpenGL-Refpages/es2.0/xhtml/glTexImage2D.xml>). The reference
//! page states the component packing rules for the packed 16-bit types directly:
//!
//! * "When type is one of GL_UNSIGNED_SHORT_5_6_5, GL_UNSIGNED_SHORT_4_4_4_4, or
//!   GL_UNSIGNED_SHORT_5_5_5_1, each unsigned short value is interpreted as containing all the
//!   components for a single texel, with the color components arranged according to format."
//! * "When type is GL_UNSIGNED_SHORT_5_6_5, ... each component is divided by 2^N − 1, where N is
//!   the number of bits in the bitfield."
//! * For `GL_RGB`, "the GL converts it to floating point and assembles it into an RGBA element by
//!   attaching 1 for alpha".
//!
//! The full specification gives the same conversion as `f = c / (2^b − 1)` for normalized unsigned
//! integers (<https://registry.khronos.org/OpenGL/specs/es/2.0/es_full_spec_2.0.pdf>). So a 16-bit
//! little-endian word expands to normalized components `r/31`, `g/63`, `b/31` with `a = 1`, and
//! because the spec sentence above names GL_RGB as the matching format, alpha is always fully
//! opaque for this path. Row addressing follows `GL_UNPACK_ALIGNMENT`, which may be 1, 2, 4 or 8 and
//! starts at 4 (<https://registry.khronos.org/OpenGL-Refpages/es2.0/xhtml/glPixelStorei.xml>,
//! <https://registry.khronos.org/OpenGL-Refpages/es2.0/xhtml/glGet.xml>).
//!
//! ## What this runtime does with the documented conversion
//!
//! Texture storage in this runtime is RGBA8 (`gles::texels` unpacks every accepted encoding into
//! four bytes per texel), so an RGB565 upload is expanded once at upload time. The 5- and 6-bit
//! fields cannot represent every 8-bit value, so the expansion has to choose an 8-bit neighbour.
//! The shipping decoder rounds to the nearest multiple (`(n * 255 + max / 2) / max`). That choice is
//! safe to pin because there is no ambiguous case at these widths: for `max` of 31 and 63,
//! `n * 255 / max` is never exactly a half-integer, which the tests below prove exhaustively, so
//! round-to-nearest is a single well-defined value for every input. It is also the minimum-error
//! choice: the tests measure the maximum error of this rounding against an exact rational reference
//! and compare it with the bit-replication alternative, and rounding never loses.
//!
//! ## What this module adds
//!
//! The shipping decode path already implements the rules above; this module is the executable
//! specification and the regression net around it:
//!
//! * [`decode_word`] is an independent implementation of the documented conversion, written from the
//!   spec formulas rather than copied from the shipping decoder, using exact integer arithmetic.
//! * [`row_stride`] and [`expand`] model `GL_UNPACK_ALIGNMENT` row addressing and, unlike the
//!   shipping path, reject undersized input instead of silently decoding fewer texels than the
//!   caller asked for.
//! * The test module drives the real shipping decoder (`gles::texels::Encoding::Rgb565`) through
//!   its real entry point for all 65,536 possible words, for padded multi-row uploads, for the
//!   null-data path, and for the refused read path, so a future change to the shipping decoder that
//!   breaks the documented behaviour fails here.
//!
//! Not covered, and deliberately so: `GL_UNSIGNED_SHORT_5_6_5_REV` (channel order reversed, a
//! different token this runtime does not accept), sRGB handling, and the internal-format choice
//! (`GL_RGB565` as a sized internal format). The runtime stores RGBA8 and answers the documented
//! expanded colour, which is what a guest sampling the texture observes.
#![allow(dead_code)]

/// `GL_RGB`, the only pixel format `GL_UNSIGNED_SHORT_5_6_5` is valid with.
pub(super) const GL_RGB: u32 = 0x1907;
/// `GL_UNSIGNED_SHORT_5_6_5`.
pub(super) const GL_UNSIGNED_SHORT_5_6_5: u32 = 0x8363;
/// One packed word per texel, as the reference page states for the packed 16-bit types.
pub(super) const BYTES_PER_TEXEL: u32 = 2;
/// Bit widths of the three fields, high to low: 5 red, 6 green, 5 blue.
pub(super) const RED_BITS: u32 = 5;
pub(super) const GREEN_BITS: u32 = 6;
pub(super) const BLUE_BITS: u32 = 5;

/// Rounds `n * 255 / max` to the nearest integer using integer arithmetic only.
///
/// `(2 * n * 255 + max) / (2 * max)` is floor of `n * 255 / max + 1/2`, i.e. round-half-up. For the
/// widths used by RGB565 the half-way case never occurs, so half-up and half-even agree and the
/// result is the unique nearest 8-bit value.
fn unorm_to_u8(n: u32, max: u32) -> u8 {
    ((n * 510 + max) / (2 * max)) as u8
}

/// Expands one packed RGB565 word into the documented RGBA8 texel.
///
/// Bit layout follows the specification's field diagram: bits 15..11 red, 10..5 green, 4..0 blue,
/// and alpha is 1.0 (255) because the matching format is `GL_RGB`.
pub(super) fn decode_word(word: u16) -> [u8; 4] {
    let red = u32::from(word >> 11) & ((1 << RED_BITS) - 1);
    let green = u32::from(word >> 5) & ((1 << GREEN_BITS) - 1);
    let blue = u32::from(word) & ((1 << BLUE_BITS) - 1);
    [
        unorm_to_u8(red, (1 << RED_BITS) - 1),
        unorm_to_u8(green, (1 << GREEN_BITS) - 1),
        unorm_to_u8(blue, (1 << BLUE_BITS) - 1),
        255,
    ]
}

/// Byte distance between the starts of two consecutive rows.
///
/// `GL_UNPACK_ALIGNMENT` aligns the start of each row, so the stride is the row's byte length
/// rounded up to a multiple of `align`. `align` is validated by the GL entry point; values other
/// than 1, 2, 4 or 8 are refused here so a caller cannot silently get a wrong stride.
pub(super) fn row_stride(width: u32, align: u32) -> Option<u32> {
    if !matches!(align, 1 | 2 | 4 | 8) {
        return None;
    }
    let row_bytes = width.checked_mul(BYTES_PER_TEXEL)?;
    Some(row_bytes.div_ceil(align) * align)
}

/// Expands a complete RGB565 image into RGBA8, honouring `GL_UNPACK_ALIGNMENT` padding.
///
/// Returns `None` when the input cannot supply every texel the caller asked for, or when the
/// dimensions overflow. Traits of the shipping path worth stating: the shipping decoder refuses a
/// guest read that fails, but it has no length check of its own because the runtime's memory reads
/// are exact-length; this function is used by tests as the strict reference, so it validates.
pub(super) fn expand(data: &[u8], width: u32, height: u32, align: u32) -> Option<Vec<u8>> {
    if width == 0 || height == 0 {
        return None;
    }
    let stride = row_stride(width, align)?;
    let row_bytes = width.checked_mul(BYTES_PER_TEXEL)?;
    let last_row_end = stride
        .checked_mul(height.checked_sub(1)?)?
        .checked_add(row_bytes)?;
    if usize::try_from(last_row_end).ok()? > data.len() {
        return None;
    }
    let texels = usize::try_from(width.checked_mul(height)?).ok()?;
    let mut out = Vec::with_capacity(texels * 4);
    for y in 0..height {
        let start = usize::try_from(stride.checked_mul(y)?).ok()?;
        let row = &data[start..start + usize::try_from(row_bytes).ok()?];
        for pair in row.chunks_exact(2) {
            out.extend_from_slice(&decode_word(u16::from_le_bytes([pair[0], pair[1]])));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gles::texels::Encoding;

    /// Runs the shipping decoder for a `width` x `height` RGB565 upload through its real entry
    /// point, with `data` standing in for guest memory.
    fn shipping_decode(
        data: &[u8],
        width: u32,
        height: u32,
        align: u32,
        ptr: u64,
    ) -> Option<Vec<u8>> {
        Encoding::Rgb565.read(width, height, align, ptr, |address, len| {
            if ptr == 0 || address < ptr {
                return None;
            }
            let offset = usize::try_from(address - ptr).ok()?;
            let end = offset.checked_add(len)?;
            data.get(offset..end).map(|slice| slice.to_vec())
        })
    }

    /// Exact rational reference: round-half-up of `n * 255 / max`, expressed with f64 to catch an
    /// integer formula that is off by one in either direction.
    fn reference_unorm(n: u32, max: u32) -> u8 {
        (f64::from(n) * 255.0 / f64::from(max)).round() as u8
    }

    #[test]
    fn every_word_matches_the_documented_conversion() {
        let mut mismatches = 0usize;
        let mut first = None;
        for raw in 0..=0xffffu32 {
            let word = raw as u16;
            let expected = [
                reference_unorm(u32::from(word >> 11) & 31, 31),
                reference_unorm(u32::from(word >> 5) & 63, 63),
                reference_unorm(u32::from(word) & 31, 31),
                255,
            ];
            let got = decode_word(word);
            if got != expected {
                mismatches += 1;
                first.get_or_insert((word, got, expected));
            }
        }
        assert_eq!(mismatches, 0, "first mismatch: {first:?}");
    }

    #[test]
    fn shipping_decoder_agrees_for_every_word() {
        // 65,536 single-texel uploads through the real decode path. This is the differential test
        // that pins the shipping decoder to the documented conversion.
        for raw in 0..=0xffffu32 {
            let word = raw as u16;
            let data = word.to_le_bytes();
            let got = shipping_decode(&data, 1, 1, 4, 0x1000).expect("one texel must decode");
            assert_eq!(got, decode_word(word), "word {word:#06x}");
        }
    }

    #[test]
    fn field_extremes_are_the_documented_colours() {
        // Hand-computed vectors from the spec formula.
        assert_eq!(decode_word(0x0000), [0, 0, 0, 255], "black, fully opaque");
        assert_eq!(decode_word(0xffff), [255, 255, 255, 255], "white");
        assert_eq!(decode_word(0xf800), [255, 0, 0, 255], "red field saturated");
        assert_eq!(
            decode_word(0x07e0),
            [0, 255, 0, 255],
            "green field saturated"
        );
        assert_eq!(
            decode_word(0x001f),
            [0, 0, 255, 255],
            "blue field saturated"
        );
        // 1/31 of full scale rounds to 8, 1/63 rounds to 4.
        assert_eq!(decode_word(0x0800), [8, 0, 0, 255]);
        assert_eq!(decode_word(0x0020), [0, 4, 0, 255]);
        assert_eq!(decode_word(0x0001), [0, 0, 8, 255]);
    }

    #[test]
    fn alpha_is_always_opaque_because_the_format_is_rgb() {
        for raw in (0..=0xffffu32).step_by(97) {
            assert_eq!(decode_word(raw as u16)[3], 255);
        }
    }

    #[test]
    fn words_are_little_endian() {
        // 0xf800 written as guest bytes is 0x00, 0xf8; a big-endian read would produce blue.
        let data = [0x00u8, 0xf8];
        assert_eq!(
            shipping_decode(&data, 1, 1, 4, 0x1000).unwrap(),
            [255, 0, 0, 255]
        );
    }

    #[test]
    fn padded_rows_follow_the_unpack_alignment() {
        // Three texels wide: six data bytes, eight with alignment 4. The padding bytes are
        // deliberately non-zero so a stride bug changes the sampled colours.
        let row0 = [0x00, 0xf8, 0x00, 0x00, 0xe0, 0x07]; // red, black, green
        let row1 = [0xe0, 0x07, 0x1f, 0x00, 0x00, 0x00]; // green, blue, black
        let mut data = Vec::new();
        data.extend_from_slice(&row0);
        data.extend_from_slice(&[0xaa, 0xbb]);
        data.extend_from_slice(&row1);
        data.extend_from_slice(&[0xcc, 0xdd]);

        let expected = [
            [255, 0, 0, 255],
            [0, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [0, 0, 0, 255],
        ]
        .concat();
        assert_eq!(row_stride(3, 4), Some(8));
        assert_eq!(expand(&data, 3, 2, 4).unwrap(), expected);
        assert_eq!(shipping_decode(&data, 3, 2, 4, 0x1000).unwrap(), expected);

        // Alignment 1 packs rows tightly: six bytes apart, so the same buffer means something else.
        let tight: Vec<u8> = row0.iter().chain(row1.iter()).copied().collect();
        assert_eq!(row_stride(3, 1), Some(6));
        assert_eq!(expand(&tight, 3, 2, 1).unwrap(), expected);
        assert_eq!(shipping_decode(&tight, 3, 2, 1, 0x1000).unwrap(), expected);
        assert_ne!(
            expand(&data, 3, 2, 1),
            Some(expected.clone()),
            "alignment 1 must not skip the padding"
        );
    }

    #[test]
    fn odd_widths_respect_alignment_two_and_eight() {
        for (width, align) in [(1u32, 2u32), (5, 2), (5, 8), (7, 4)] {
            let row_bytes = width * 2;
            let stride = row_stride(width, align).unwrap();
            assert_eq!(stride, row_bytes.div_ceil(align) * align);
            let mut data = vec![0u8; (stride * 2) as usize];
            // Fill only real texel bytes with a repeating non-zero pattern.
            for row in 0..2u32 {
                for byte in 0..row_bytes {
                    data[(row * stride + byte) as usize] = 0x21;
                }
            }
            let got = shipping_decode(&data, width, 2, align, 0x1000).unwrap();
            assert_eq!(got.len(), (width * 2 * 4) as usize);
            let reference = expand(&data, width, 2, align).unwrap();
            assert_eq!(got, reference, "width={width} align={align}");
        }
    }

    #[test]
    fn null_data_yields_opaque_black_texels() {
        // The GL entry point passes a null pointer for an allocation-only upload; the runtime fills
        // zeroed source words, which decode to black with the documented opaque alpha.
        let shipping = shipping_decode(&[], 2, 2, 4, 0).expect("null upload must succeed");
        assert_eq!(shipping, [0, 0, 0, 255].repeat(4));
        let reference = expand(&vec![0u8; 8], 2, 2, 4).unwrap();
        assert_eq!(shipping, reference);
    }

    #[test]
    fn a_failed_guest_read_refuses_the_upload() {
        // Guest memory that cannot supply the second row must not decode a partial texture.
        let data = [0x00u8, 0xf8];
        let outcome = Encoding::Rgb565.read(1, 2, 4, 0x1000, |address, len| {
            if address == 0x1000 && len <= data.len() {
                Some(data[..len].to_vec())
            } else {
                None
            }
        });
        assert!(outcome.is_none());
    }

    #[test]
    fn undersized_buffers_are_rejected_by_the_strict_reference() {
        // Six bytes cannot fill a 3x2 aligned upload (needs two rows of eight).
        assert!(expand(&[0u8; 6], 3, 2, 4).is_none());
        assert!(expand(&[0u8; 16], 3, 2, 4).is_some());
        assert!(expand(&[], 1, 1, 4).is_none());
        assert!(expand(&[0u8; 8], 0, 1, 4).is_none());
        assert!(expand(&[0u8; 8], 1, 0, 4).is_none());
        assert!(
            expand(&[0u8; 8], 1, 1, 3).is_none(),
            "alignment 3 is not a legal value"
        );
    }

    #[test]
    fn rounding_has_no_ambiguous_case() {
        // `n * 255 / max` is never exactly k + 1/2, so round-to-nearest is single valued.
        for max in [31u32, 63] {
            for n in 0..=max {
                assert_ne!((2 * n * 255) % (2 * max), max, "tie at n={n} max={max}");
            }
        }
    }

    #[test]
    fn rounding_is_at_least_as_accurate_as_bit_replication() {
        // Two legal 8-bit expansions of a 5- or 6-bit field: round to nearest, and replicate the
        // high bits into the low ones. Both are within one LSB; measure which is closer.
        let mut worst_rounding = 0.0f64;
        let mut worst_replication = 0.0f64;
        for (bits, max) in [(5u32, 31u32), (6, 63)] {
            let shift = 8 - bits;
            for n in 0..=max {
                let exact = f64::from(n) * 255.0 / f64::from(max);
                let rounding = f64::from(unorm_to_u8(n, max));
                let replicated = f64::from((n << shift) | (n >> (2 * bits - 8)));
                worst_rounding = worst_rounding.max((rounding - exact).abs());
                worst_replication = worst_replication.max((replicated - exact).abs());
            }
        }
        assert!(worst_rounding <= 0.5, "rounding error {worst_rounding}");
        assert!(
            worst_rounding <= worst_replication,
            "rounding {worst_rounding} worse than replication {worst_replication}"
        );
        // Recorded so a change in the expansion rule is visible as a number change.
        println!(
            "max |error| in 8-bit levels: rounding={worst_rounding:.6} replication={worst_replication:.6}"
        );
    }

    #[test]
    fn format_and_type_pairing_matches_the_specification() {
        // GL_RGB with GL_UNSIGNED_SHORT_5_6_5 is the accepted pairing, two bytes per texel.
        let encoding =
            Encoding::from_gl(GL_RGB, GL_UNSIGNED_SHORT_5_6_5).expect("documented pairing");
        assert!(
            encoding == Encoding::Rgb565,
            "GL_RGB + 5_6_5 must decode as RGB565"
        );
        assert_eq!(encoding.bytes(), BYTES_PER_TEXEL);
        // Every other base format with this type is invalid: the reference page raises
        // GL_INVALID_OPERATION for packed types used with a format other than GL_RGB.
        for format in [0x1906u32, 0x1908, 0x1909, 0x190a, 0x80e1] {
            assert!(
                Encoding::from_gl(format, GL_UNSIGNED_SHORT_5_6_5) == Err(0x0502),
                "format {format:#x} with 5_6_5 must raise GL_INVALID_OPERATION"
            );
        }
    }
}
