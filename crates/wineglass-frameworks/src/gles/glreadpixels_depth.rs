//! `glReadPixels` depth readback.
//!
//! Scoped to the depth path, because that is the part of `glReadPixels` with
//! fully specified conversion rules. Documented behaviour implemented here:
//!
//! * "Depth values are read from the depth buffer. Each component is converted
//!   to floating point such that the minimum depth value maps to 0 and the
//!   maximum value maps to 1. Each component is clamped to the range [0, 1]."
//! * Integer destinations scale by the full range of the type:
//!   `(2^b - 1) * c`. For a 16-bit depth buffer read as `GL_UNSIGNED_SHORT`
//!   that makes the conversion the identity (`65535 * (v / 65535) == v`), and
//!   reading it as `GL_UNSIGNED_INT` multiplies by exactly 65537, since
//!   `2^32 - 1 == 65535 * 65537`.
//! * `GL_PACK_ALIGNMENT` (1, 2, 4 or 8) pads the start of every row, so a row
//!   narrower than the alignment is followed by padding bytes; any other
//!   alignment is `GL_INVALID_VALUE`.
//! * Negative width or height is `GL_INVALID_VALUE`.
//! * Reading `GL_DEPTH_COMPONENT` with no depth buffer is
//!   `GL_INVALID_OPERATION`.
//! * Rows are returned lowest row first, left to right. The caller supplies the
//!   already-extracted region in that order, so this module is pure arithmetic
//!   over samples and cannot disagree with the framebuffer about geometry.
//!
//! Scope note: core OpenGL ES 2.0 allows only `GL_RGBA`/`GL_UNSIGNED_BYTE` for
//! `glReadPixels`; the depth read modelled here is the ES 3 / desktop GL
//! behaviour, which is the only documented depth-read contract. Formats other
//! than `GL_DEPTH_COMPONENT` are reported as unsupported instead of guessed.
//!
//! The renderer currently stores depth *state* only (clear value, depth func,
//! depth mask) and allocates `DEPTH_COMPONENT16` renderbuffers without ever
//! writing per-pixel depth, so today a real read returns the cleared depth. This
//! module is the conversion half, ready for the rasteriser to feed it real
//! samples; nothing here fabricates depth data.
#![allow(dead_code)]

pub const GL_UNSIGNED_BYTE: u32 = 0x1401;
pub const GL_UNSIGNED_SHORT: u32 = 0x1403;
pub const GL_UNSIGNED_INT: u32 = 0x1405;
pub const GL_FLOAT: u32 = 0x1406;
pub const GL_DEPTH_COMPONENT: u32 = 0x1902;
pub const GL_RGBA: u32 = 0x1908;

pub const GL_INVALID_ENUM: u32 = 0x0500;
pub const GL_INVALID_VALUE: u32 = 0x0501;
pub const GL_INVALID_OPERATION: u32 = 0x0502;
pub const GL_NO_ERROR: u32 = 0x0000;

/// Whatever a conversion needs to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DepthFailure {
    /// A documented GL error, to be raised through the context's error state.
    Gl(u32),
    /// A path this module does not implement; the caller logs it and raises no
    /// GL error, because guessing one would be a lie about the driver.
    Unsupported(&'static str),
}

/// The depth buffer a read is taken from. `None` means the framebuffer has no
/// depth attachment, which is a documented `GL_INVALID_OPERATION` for a depth
/// read.
#[derive(Clone, Copy, Debug)]
pub struct DepthBuffer<'a> {
    /// `DEPTH_COMPONENT16` samples, normalised so 0 is the near plane.
    pub samples: Option<&'a [u16]>,
    pub width: u32,
}

/// Round `value` to the nearest integer and clamp into `[0, max]`.
fn scale_to(value: f64, max: f64) -> f64 {
    value.mul_add(max, 0.0).round().clamp(0.0, max)
}

/// Convert one normalised depth sample to the destination type, returning the
/// little-endian bytes to write.
fn encode_sample(depth: f64, ty: u32) -> Result<Vec<u8>, DepthFailure> {
    let c = depth.clamp(0.0, 1.0);
    match ty {
        GL_UNSIGNED_BYTE => Ok(vec![scale_to(c, 255.0) as u8]),
        GL_UNSIGNED_SHORT => Ok((scale_to(c, 65535.0) as u16).to_le_bytes().to_vec()),
        GL_UNSIGNED_INT => Ok((scale_to(c, 4_294_967_295.0) as u32).to_le_bytes().to_vec()),
        GL_FLOAT => Ok((c as f32).to_le_bytes().to_vec()),
        _ => Err(DepthFailure::Gl(GL_INVALID_ENUM)),
    }
}

fn bytes_per_sample(ty: u32) -> usize {
    match ty {
        GL_UNSIGNED_BYTE => 1,
        GL_UNSIGNED_SHORT => 2,
        GL_UNSIGNED_INT | GL_FLOAT => 4,
        _ => 0,
    }
}

fn align_up(value: usize, alignment: usize) -> usize {
    if alignment <= 1 {
        value
    } else {
        value.div_ceil(alignment) * alignment
    }
}

/// Perform the packed conversion for a region already extracted from the depth
/// buffer, row-major from the lowest row, matching `glReadPixels` row order.
///
/// Returns the bytes to hand to the guest, `Err(DepthFailure::Gl(code))` for a
/// documented error, or `Err(DepthFailure::Unsupported)` for a path this module
/// does not model.
pub fn read_depth_pixels(
    buffer: DepthBuffer<'_>,
    width: i32,
    height: i32,
    format: u32,
    ty: u32,
    pack_alignment: u32,
) -> Result<Vec<u8>, DepthFailure> {
    if width < 0 || height < 0 {
        return Err(DepthFailure::Gl(GL_INVALID_VALUE));
    }
    if !matches!(pack_alignment, 1 | 2 | 4 | 8) {
        return Err(DepthFailure::Gl(GL_INVALID_VALUE));
    }
    if format != GL_DEPTH_COMPONENT {
        return Err(DepthFailure::Unsupported("glReadPixels non-depth format"));
    }
    let sample_bytes = bytes_per_sample(ty);
    if sample_bytes == 0 {
        return Err(DepthFailure::Gl(GL_INVALID_ENUM));
    }
    if ty == GL_UNSIGNED_BYTE {
        // Byte depth reads are not part of the documented depth contract.
        return Err(DepthFailure::Unsupported("glReadPixels depth as UNSIGNED_BYTE"));
    }
    let Some(samples) = buffer.samples else {
        // "GL_INVALID_OPERATION is generated if format is GL_DEPTH_COMPONENT and
        // there is no depth buffer."
        return Err(DepthFailure::Gl(GL_INVALID_OPERATION));
    };
    let width = width as usize;
    let height = height as usize;
    let needed = width.saturating_mul(height);
    if samples.len() < needed || (buffer.width as usize) < width {
        // Defensive guard: the caller asked for more than the attachment holds.
        return Err(DepthFailure::Gl(GL_INVALID_VALUE));
    }
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    // Every sample of a row has to be produced with the same conversion, so a
    // single unsupported type cannot half-write the destination.
    let stride = align_up(width.saturating_mul(sample_bytes), pack_alignment as usize);
    let mut out = vec![0u8; stride.saturating_mul(height)];
    for row in 0..height {
        let row_start = row * stride;
        for column in 0..width {
            let raw = samples[row * buffer.width as usize + column];
            let depth = f64::from(raw) / 65535.0;
            let bytes = encode_sample(depth, ty)?;
            let offset = row_start + column * sample_bytes;
            out[offset..offset + sample_bytes].copy_from_slice(&bytes);
        }
    }
    Ok(out)
}

/// Ranked accounting for unsupported readback paths, so the log says which one
/// is worth implementing next rather than just that something failed.
#[derive(Debug, Default)]
pub struct MissingLog {
    counts: std::collections::BTreeMap<String, u64>,
}

impl MissingLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn note(&mut self, symbol: &str) -> Option<String> {
        let calls = {
            let entry = self.counts.entry(symbol.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if calls != 1 && calls % 64 != 0 {
            return None;
        }
        let total: u64 = self.counts.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.counts.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rank = ranked
            .iter()
            .position(|(name, _)| name.as_str() == symbol)
            .map_or(0, |i| i + 1);
        Some(format!(
            "[glReadPixels:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=no-op",
            ranked.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depth(samples: &[u16], width: u32) -> DepthBuffer<'_> {
        DepthBuffer {
            samples: Some(samples),
            width,
        }
    }

    #[test]
    fn sixteen_bit_depth_reads_back_identically_as_unsigned_short() {
        let samples = [0u16, 1, 0x8000, 0xffff];
        let bytes = read_depth_pixels(
            depth(&samples, 4),
            4,
            1,
            GL_DEPTH_COMPONENT,
            GL_UNSIGNED_SHORT,
            4,
        )
        .expect("depth read");
        let values: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(values, samples);
    }

    #[test]
    fn unsigned_int_scaling_uses_the_full_type_range() {
        // 2^32 - 1 == 65535 * 65537, so the conversion is exact and checkable.
        let samples = [0u16, 0x8000, 0xffff];
        let bytes = read_depth_pixels(
            depth(&samples, 3),
            3,
            1,
            GL_DEPTH_COMPONENT,
            GL_UNSIGNED_INT,
            4,
        )
        .expect("depth read");
        let values: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(values, vec![0, 0x8000 * 65537, 4_294_967_295]);
    }

    #[test]
    fn float_reads_return_normalised_depth() {
        let samples = [0u16, 0xffff];
        let bytes = read_depth_pixels(
            depth(&samples, 2),
            2,
            1,
            GL_DEPTH_COMPONENT,
            GL_FLOAT,
            4,
        )
        .expect("depth read");
        let values: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(values, vec![0.0, 1.0]);
    }

    #[test]
    fn pack_alignment_pads_the_start_of_each_row() {
        // Three 16-bit samples is 6 bytes: alignment 4 and 8 pad to 8, 1 does not.
        let samples = [0x1111u16, 0x2222, 0x3333, 0x4444, 0x5555, 0x6666];
        for (alignment, expected_len, expected_pad) in [(1u32, 12usize, 0usize), (4, 16, 2), (8, 16, 2)] {
            let bytes = read_depth_pixels(
                depth(&samples, 3),
                3,
                2,
                GL_DEPTH_COMPONENT,
                GL_UNSIGNED_SHORT,
                alignment,
            )
            .expect("depth read");
            assert_eq!(bytes.len(), expected_len, "alignment {alignment}");
            if expected_pad > 0 {
                let row_one = &bytes[expected_len / 2..];
                assert_eq!(&row_one[6..8], &[0u8, 0u8], "padding is zero, alignment {alignment}");
                assert_eq!(&row_one[0..2], &0x4444u16.to_le_bytes());
            }
        }
    }

    #[test]
    fn rows_are_written_lowest_first_left_to_right() {
        let samples = [1u16, 2, 3, 4, 5, 6];
        let bytes = read_depth_pixels(
            depth(&samples, 3),
            3,
            2,
            GL_DEPTH_COMPONENT,
            GL_UNSIGNED_SHORT,
            2,
        )
        .expect("depth read");
        let values: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(values, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn missing_depth_attachment_is_the_documented_invalid_operation() {
        let empty = DepthBuffer {
            samples: None,
            width: 4,
        };
        assert_eq!(
            read_depth_pixels(empty, 4, 1, GL_DEPTH_COMPONENT, GL_UNSIGNED_SHORT, 4),
            Err(DepthFailure::Gl(GL_INVALID_OPERATION))
        );
    }

    #[test]
    fn invalid_arguments_raise_the_documented_errors() {
        let samples = [0u16; 4];
        assert_eq!(
            read_depth_pixels(depth(&samples, 4), -1, 1, GL_DEPTH_COMPONENT, GL_UNSIGNED_SHORT, 4),
            Err(DepthFailure::Gl(GL_INVALID_VALUE))
        );
        assert_eq!(
            read_depth_pixels(depth(&samples, 4), 4, 1, GL_DEPTH_COMPONENT, GL_UNSIGNED_SHORT, 3),
            Err(DepthFailure::Gl(GL_INVALID_VALUE))
        );
        assert_eq!(
            read_depth_pixels(depth(&samples, 4), 4, 1, GL_DEPTH_COMPONENT, 0x1234, 4),
            Err(DepthFailure::Gl(GL_INVALID_ENUM))
        );
        // Not modelled here: reported as unsupported instead of a fake GL error.
        assert_eq!(
            read_depth_pixels(depth(&samples, 4), 4, 1, GL_RGBA, GL_UNSIGNED_BYTE, 4),
            Err(DepthFailure::Unsupported("glReadPixels non-depth format"))
        );
        // A region larger than the attachment is a caller bug, guarded.
        assert_eq!(
            read_depth_pixels(depth(&samples, 4), 8, 1, GL_DEPTH_COMPONENT, GL_UNSIGNED_SHORT, 4),
            Err(DepthFailure::Gl(GL_INVALID_VALUE))
        );
    }

    #[test]
    fn zero_sized_reads_produce_no_bytes() {
        let samples = [0u16; 1];
        let bytes = read_depth_pixels(
            depth(&samples, 1),
            0,
            4,
            GL_DEPTH_COMPONENT,
            GL_UNSIGNED_SHORT,
            4,
        )
        .expect("zero-width read");
        assert!(bytes.is_empty());
    }

    #[test]
    fn unsupported_paths_log_one_ranked_line() {
        let mut log = MissingLog::new();
        let line = log
            .note("glReadPixels RGBA/UNSIGNED_BYTE")
            .expect("first hit logs");
        assert!(line.contains("rank=1/1"), "{line}");
        assert!(line.contains("default=no-op"));
        for _ in 0..10 {
            assert!(log.note("glReadPixels RGBA/UNSIGNED_BYTE").is_none());
        }
        let second = log.note("glReadPixels STENCIL_INDEX").expect("first hit logs");
        assert!(second.contains("rank=2/2"), "{second}");
    }
}
