//! GLES 2 renderbuffer storage.
//!
//! `glRenderbufferStorage` establishes the format, dimensions and byte store of a
//! renderbuffer image. This module owns those rules: which internal formats are
//! renderbuffer-legal, which width/height pairs are rejected, how the byte budget is
//! accounted when an image is redefined, and what
//! `glGetRenderbufferParameteriv` reports afterwards.
//!
//! Error precedence is a documented choice: the internal format is validated before
//! the dimensions, so a call with both a bad format and bad dimensions reports
//! `INVALID_ENUM`. The OpenGL ES 2.0 specification requires both errors but does not
//! order them when both apply to one call.
//!
//! The default state matches the specification's initial renderbuffer state:
//! `RENDERBUFFER_INTERNAL_FORMAT` is `RGBA4` with width, height and every component
//! size equal to zero.

// ---- standalone-core-begin ----

/// Largest renderbuffer width or height, matching `GL_MAX_RENDERBUFFER_SIZE`.
pub const MAX_SIZE: i32 = 4096;

/// Total byte ceiling shared by every renderbuffer image in one context.
pub const MAX_STORAGE_BYTES: usize = 128 * 1024 * 1024;

pub const INVALID_ENUM: u32 = 0x0500;
pub const INVALID_VALUE: u32 = 0x0501;
pub const OUT_OF_MEMORY: u32 = 0x0505;

const RGBA4: u32 = 0x8056;
const DEPTH_COMPONENT16: u32 = 0x81a5;
const STENCIL_INDEX8: u32 = 0x8d48;

pub const RENDERBUFFER_WIDTH: u32 = 0x8d42;
pub const RENDERBUFFER_HEIGHT: u32 = 0x8d43;
pub const RENDERBUFFER_INTERNAL_FORMAT: u32 = 0x8d44;
pub const RENDERBUFFER_RED_SIZE: u32 = 0x8d50;
pub const RENDERBUFFER_GREEN_SIZE: u32 = 0x8d51;
pub const RENDERBUFFER_BLUE_SIZE: u32 = 0x8d52;
pub const RENDERBUFFER_ALPHA_SIZE: u32 = 0x8d53;
pub const RENDERBUFFER_DEPTH_SIZE: u32 = 0x8d54;
pub const RENDERBUFFER_STENCIL_SIZE: u32 = 0x8d55;

/// Component bit widths (red, green, blue, alpha, depth, stencil) and byte stride of
/// one renderbuffer-legal internal format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub bits: [u32; 6],
    pub stride: usize,
}

/// The renderbuffer-legal internal formats. Anything else is `INVALID_ENUM`.
pub const fn format(internalformat: u32) -> Option<Format> {
    let (bits, stride) = match internalformat {
        RGBA4 => ([4, 4, 4, 4, 0, 0], 2),
        0x8057 => ([5, 5, 5, 1, 0, 0], 2), // RGB5_A1
        0x8d62 => ([5, 6, 5, 0, 0, 0], 2), // RGB565
        DEPTH_COMPONENT16 => ([0, 0, 0, 0, 16, 0], 2),
        STENCIL_INDEX8 => ([0, 0, 0, 0, 0, 8], 1),
        _ => return None,
    };
    Some(Format { bits, stride })
}

/// One renderbuffer image: format, dimensions, reported component sizes and store.
#[derive(Clone, Debug)]
pub struct Storage {
    internalformat: u32,
    size: [u32; 2],
    bits: [u32; 6],
    bytes: Vec<u8>,
}

impl Default for Storage {
    /// The specification's initial renderbuffer state: `RGBA4`, zero extent, no store.
    fn default() -> Self {
        Self {
            internalformat: RGBA4,
            size: [0, 0],
            bits: [0; 6],
            bytes: Vec::new(),
        }
    }
}

impl Storage {
    pub fn size(&self) -> [u32; 2] {
        self.size
    }

    pub fn internalformat(&self) -> u32 {
        self.internalformat
    }

    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Establish a new image, replacing any previous one.
    ///
    /// `used` is the context-wide number of renderbuffer bytes currently allocated and
    /// `limit` its ceiling. On any error the previous image and `used` are left exactly
    /// as they were; a rejected call must not damage the existing store. On success the
    /// old store is released before the new one is charged, and the new contents start
    /// zeroed because a re-specified image has undefined but never stale contents.
    pub fn define(
        &mut self,
        internalformat: u32,
        width: i32,
        height: i32,
        used: &mut usize,
        limit: usize,
    ) -> Result<(), u32> {
        let format = format(internalformat).ok_or(INVALID_ENUM)?;
        if width < 0 || height < 0 || width > MAX_SIZE || height > MAX_SIZE {
            return Err(INVALID_VALUE);
        }
        let count = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(format.stride))
            .ok_or(OUT_OF_MEMORY)?;
        let total = used
            .saturating_sub(self.bytes.len())
            .checked_add(count)
            .ok_or(OUT_OF_MEMORY)?;
        if total > limit {
            return Err(OUT_OF_MEMORY);
        }
        let mut store = Vec::new();
        store.try_reserve_exact(count).map_err(|_| OUT_OF_MEMORY)?;
        store.resize(count, 0);
        self.bytes = store;
        self.internalformat = internalformat;
        self.bits = format.bits;
        self.size = [width as u32, height as u32];
        *used = total;
        Ok(())
    }

    /// `glGetRenderbufferParameteriv` on the object this image belongs to.
    pub fn parameter(&self, pname: u32) -> Result<u32, u32> {
        match pname {
            RENDERBUFFER_WIDTH => Ok(self.size[0]),
            RENDERBUFFER_HEIGHT => Ok(self.size[1]),
            RENDERBUFFER_INTERNAL_FORMAT => Ok(self.internalformat),
            RENDERBUFFER_RED_SIZE..=RENDERBUFFER_STENCIL_SIZE => {
                Ok(self.bits[(pname - RENDERBUFFER_RED_SIZE) as usize])
            }
            _ => Err(INVALID_ENUM),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn define(storage: &mut Storage, format: u32, width: i32, height: i32) -> Result<(), u32> {
        let mut used = storage.byte_len();
        storage.define(format, width, height, &mut used, MAX_STORAGE_BYTES)
    }

    #[test]
    fn default_state_is_unallocated_rgba4() {
        let storage = Storage::default();
        assert_eq!(storage.internalformat(), RGBA4);
        assert_eq!(storage.size(), [0, 0]);
        assert_eq!(storage.byte_len(), 0);
        assert_eq!(storage.parameter(RENDERBUFFER_WIDTH), Ok(0));
        assert_eq!(storage.parameter(RENDERBUFFER_HEIGHT), Ok(0));
        assert_eq!(storage.parameter(RENDERBUFFER_INTERNAL_FORMAT), Ok(RGBA4));
        for pname in [
            RENDERBUFFER_RED_SIZE,
            RENDERBUFFER_GREEN_SIZE,
            RENDERBUFFER_BLUE_SIZE,
            RENDERBUFFER_ALPHA_SIZE,
            RENDERBUFFER_DEPTH_SIZE,
            RENDERBUFFER_STENCIL_SIZE,
        ] {
            assert_eq!(storage.parameter(pname), Ok(0));
        }
    }

    #[test]
    fn rgba4_storage_records_extent_format_and_store() {
        let mut storage = Storage::default();
        assert_eq!(define(&mut storage, RGBA4, 32, 24), Ok(()));
        assert_eq!(storage.size(), [32, 24]);
        assert_eq!(storage.internalformat(), RGBA4);
        assert_eq!(storage.byte_len(), 32 * 24 * 2);
        assert_eq!(storage.parameter(RENDERBUFFER_WIDTH), Ok(32));
        assert_eq!(storage.parameter(RENDERBUFFER_HEIGHT), Ok(24));
        for pname in [
            RENDERBUFFER_RED_SIZE,
            RENDERBUFFER_GREEN_SIZE,
            RENDERBUFFER_BLUE_SIZE,
            RENDERBUFFER_ALPHA_SIZE,
        ] {
            assert_eq!(storage.parameter(pname), Ok(4));
        }
        assert_eq!(storage.parameter(RENDERBUFFER_DEPTH_SIZE), Ok(0));
        assert_eq!(storage.parameter(RENDERBUFFER_STENCIL_SIZE), Ok(0));
        assert!(storage.bytes().iter().all(|&b| b == 0));
    }

    #[test]
    fn depth_and_stencil_formats_report_their_component_sizes() {
        let mut storage = Storage::default();
        assert_eq!(define(&mut storage, DEPTH_COMPONENT16, 31, 24), Ok(()));
        assert_eq!(storage.byte_len(), 31 * 24 * 2);
        assert_eq!(storage.parameter(RENDERBUFFER_DEPTH_SIZE), Ok(16));
        assert_eq!(storage.parameter(RENDERBUFFER_RED_SIZE), Ok(0));
        assert_eq!(
            storage.parameter(RENDERBUFFER_INTERNAL_FORMAT),
            Ok(DEPTH_COMPONENT16)
        );

        assert_eq!(define(&mut storage, STENCIL_INDEX8, 31, 24), Ok(()));
        assert_eq!(storage.byte_len(), 31 * 24);
        assert_eq!(storage.parameter(RENDERBUFFER_STENCIL_SIZE), Ok(8));
        assert_eq!(storage.parameter(RENDERBUFFER_DEPTH_SIZE), Ok(0));
        assert_eq!(
            storage.parameter(RENDERBUFFER_INTERNAL_FORMAT),
            Ok(STENCIL_INDEX8)
        );
    }

    #[test]
    fn unsupported_internal_format_is_invalid_enum_and_keeps_the_image() {
        let mut storage = Storage::default();
        assert_eq!(define(&mut storage, RGBA4, 8, 8), Ok(()));
        let before = storage.byte_len();
        // 0x1908 is RGBA, a texture format that is not renderbuffer-legal in GLES2.
        assert_eq!(define(&mut storage, 0x1908, 8, 8), Err(INVALID_ENUM));
        assert_eq!(storage.byte_len(), before);
        assert_eq!(storage.size(), [8, 8]);
        assert_eq!(storage.internalformat(), RGBA4);
    }

    #[test]
    fn negative_or_oversized_dimensions_are_invalid_value_and_keep_the_image() {
        let mut storage = Storage::default();
        assert_eq!(define(&mut storage, RGBA4, 8, 8), Ok(()));
        for (width, height) in [
            (-1, 8),
            (8, -1),
            (MAX_SIZE + 1, 8),
            (8, MAX_SIZE + 1),
            (i32::MIN, 8),
        ] {
            assert_eq!(
                define(&mut storage, RGBA4, width, height),
                Err(INVALID_VALUE),
                "{width}x{height}"
            );
            assert_eq!(storage.size(), [8, 8]);
            assert_eq!(storage.byte_len(), 8 * 8 * 2);
        }
        // The boundary itself is legal.
        assert_eq!(define(&mut storage, RGBA4, MAX_SIZE, 1), Ok(()));
        assert_eq!(storage.size(), [MAX_SIZE as u32, 1]);
    }

    #[test]
    fn zero_dimensions_are_legal_and_allocate_no_store() {
        let mut storage = Storage::default();
        assert_eq!(define(&mut storage, RGBA4, 0, 0), Ok(()));
        assert_eq!(storage.size(), [0, 0]);
        assert_eq!(storage.byte_len(), 0);
        assert_eq!(storage.parameter(RENDERBUFFER_INTERNAL_FORMAT), Ok(RGBA4));
        assert_eq!(define(&mut storage, DEPTH_COMPONENT16, 0, 32), Ok(()));
        assert_eq!(storage.size(), [0, 32]);
        assert_eq!(storage.byte_len(), 0);
        assert_eq!(storage.parameter(RENDERBUFFER_DEPTH_SIZE), Ok(16));
    }

    #[test]
    fn redefinition_replaces_the_store_and_charge() {
        let mut used = 0;
        let mut storage = Storage::default();
        assert_eq!(
            storage.define(RGBA4, 64, 64, &mut used, MAX_STORAGE_BYTES),
            Ok(())
        );
        assert_eq!(used, 64 * 64 * 2);
        assert_eq!(
            storage.define(RGBA4, 16, 16, &mut used, MAX_STORAGE_BYTES),
            Ok(())
        );
        assert_eq!(used, 16 * 16 * 2);
        assert_eq!(storage.byte_len(), 16 * 16 * 2);
        assert_eq!(storage.size(), [16, 16]);
        assert_eq!(
            storage.define(STENCIL_INDEX8, 32, 32, &mut used, MAX_STORAGE_BYTES),
            Ok(())
        );
        assert_eq!(used, 32 * 32);
        assert_eq!(storage.byte_len(), 32 * 32);
        assert_eq!(storage.internalformat(), STENCIL_INDEX8);
    }

    #[test]
    fn redefinition_zeroes_the_new_store() {
        let mut used = 0;
        let mut storage = Storage::default();
        storage
            .define(RGBA4, 4, 4, &mut used, MAX_STORAGE_BYTES)
            .unwrap();
        assert!(storage.bytes().iter().all(|&b| b == 0));
        storage.bytes = vec![0xab; 4 * 4 * 2];
        assert_eq!(
            storage.define(RGBA4, 4, 4, &mut used, MAX_STORAGE_BYTES),
            Ok(())
        );
        assert!(storage.bytes().iter().all(|&b| b == 0));
    }

    #[test]
    fn budget_exhaustion_is_out_of_memory_and_unwinds_the_charge() {
        let limit = 1024;
        let mut used = 0;
        let mut storage = Storage::default();
        assert_eq!(storage.define(RGBA4, 16, 16, &mut used, limit), Ok(()));
        assert_eq!(used, 512);
        // 32x32 RGBA4 needs 2048 bytes, more than the whole budget.
        assert_eq!(
            storage.define(RGBA4, 32, 32, &mut used, limit),
            Err(OUT_OF_MEMORY)
        );
        assert_eq!(used, 512);
        assert_eq!(storage.size(), [16, 16]);
        assert_eq!(storage.byte_len(), 512);
        // A re-specification that fits inside the released budget succeeds.
        assert_eq!(storage.define(RGBA4, 22, 22, &mut used, limit), Ok(()));
        assert_eq!(used, 22 * 22 * 2);
    }

    #[test]
    fn repeated_identical_storage_does_not_leak_budget() {
        let mut used = 0;
        let mut storage = Storage::default();
        for _ in 0..8 {
            assert_eq!(
                storage.define(RGBA4, 128, 96, &mut used, MAX_STORAGE_BYTES),
                Ok(())
            );
            assert_eq!(used, 128 * 96 * 2);
        }
        assert_eq!(storage.byte_len(), 128 * 96 * 2);
    }

    #[test]
    fn unknown_parameter_is_invalid_enum() {
        let storage = Storage::default();
        for pname in [0, 0x8d41, 0x8d56, 0x8056] {
            assert_eq!(storage.parameter(pname), Err(INVALID_ENUM), "{pname:#x}");
        }
        for pname in RENDERBUFFER_RED_SIZE..=RENDERBUFFER_STENCIL_SIZE {
            assert!(storage.parameter(pname).is_ok(), "{pname:#x}");
        }
    }

    #[test]
    fn format_validation_precedes_dimension_validation() {
        let mut storage = Storage::default();
        assert_eq!(define(&mut storage, 0x1908, -1, -1), Err(INVALID_ENUM));
        assert_eq!(define(&mut storage, RGBA4, -1, -1), Err(INVALID_VALUE));
    }

    #[test]
    fn only_renderbuffer_legal_formats_are_accepted() {
        for internalformat in [RGBA4, 0x8057, 0x8d62, DEPTH_COMPONENT16, STENCIL_INDEX8] {
            assert!(format(internalformat).is_some(), "{internalformat:#x}");
        }
        for internalformat in [0, 0x1908, 0x1907, 0x8c3a, 0x81a6, 0x8d62 + 1] {
            assert!(format(internalformat).is_none(), "{internalformat:#x}");
        }
        let rgba4 = format(RGBA4).unwrap();
        assert_eq!(rgba4.stride, 2);
        assert_eq!(rgba4.bits, [4, 4, 4, 4, 0, 0]);
        let depth = format(DEPTH_COMPONENT16).unwrap();
        assert_eq!(depth.bits, [0, 0, 0, 0, 16, 0]);
        let stencil = format(STENCIL_INDEX8).unwrap();
        assert_eq!(stencil.stride, 1);
        assert_eq!(stencil.bits, [0, 0, 0, 0, 0, 8]);
    }
}

// ---- standalone-core-end ----
