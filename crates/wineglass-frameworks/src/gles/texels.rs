//! Level-zero GLES 2 pixel unpacking. Input words follow the little-endian guest ABI.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Encoding {
    Rgba8,
    Bgra8,
    Rgb8,
    Alpha8,
    Lum8,
    LumAlpha8,
    Rgb565,
    Rgba4444,
    Rgba5551,
}

impl Encoding {
    pub(super) fn from_gl(format: u32, ty: u32) -> Result<Self, u32> {
        use Encoding::*;
        match (format, ty) {
            (0x1908, 0x1401) => Ok(Rgba8),
            (0x80e1, 0x1401) => Ok(Bgra8),
            (0x1907, 0x1401) => Ok(Rgb8),
            (0x1906, 0x1401) => Ok(Alpha8),
            (0x1909, 0x1401) => Ok(Lum8),
            (0x190a, 0x1401) => Ok(LumAlpha8),
            (0x1907, 0x8363) => Ok(Rgb565),
            (0x1908, 0x8033) => Ok(Rgba4444),
            (0x1908, 0x8034) => Ok(Rgba5551),
            (0x1906..=0x190a | 0x80e1, 0x8033 | 0x8034 | 0x8363) => Err(0x0502),
            _ => Err(0x0500),
        }
    }

    pub(super) fn bytes(self) -> u32 {
        use Encoding::*;
        match self {
            Rgba8 | Bgra8 => 4,
            Rgb8 => 3,
            Alpha8 | Lum8 => 1,
            LumAlpha8 | Rgb565 | Rgba4444 | Rgba5551 => 2,
        }
    }

    // Width, height and alignment were validated by the GL entry points.
    pub(super) fn read(
        self,
        w: u32,
        h: u32,
        align: u32,
        ptr: u64,
        mut read: impl FnMut(u64, usize) -> Option<Vec<u8>>,
    ) -> Option<Vec<u8>> {
        let row_bytes = w * self.bytes();
        let stride = row_bytes.div_ceil(align) * align;
        let size = (w * h * 4) as usize;
        if self == Self::Rgba8 && ptr != 0 && stride == row_bytes {
            // Guest memory returns an owned byte vector. Reuse it directly instead
            // of allocating a copy per scanline and then pushing every texel.
            if let Some(data) = read(ptr, size) {
                return Some(data);
            }
            // Separately mapped adjacent rows may not admit one bulk read.
        }
        let mut pixels = Vec::with_capacity(size);
        if ptr == 0 {
            // Preserve zero-initialized channels and format-derived opacity without
            // reading guest memory or allocating an input row for each scanline.
            let zero = vec![0; row_bytes as usize];
            self.append(&zero, &mut pixels);
            let one_row = pixels.len();
            for _ in 1..h {
                pixels.extend_from_within(..one_row);
            }
        } else {
            for y in 0..h {
                let address = ptr.checked_add(u64::from(stride) * u64::from(y))?;
                let row = read(address, row_bytes as usize)?;
                self.append(&row, &mut pixels);
            }
        }
        Some(pixels)
    }

    fn append(self, row: &[u8], out: &mut Vec<u8>) {
        use Encoding::*;
        if self == Rgba8 {
            out.extend_from_slice(row);
            return;
        }
        for p in row.chunks_exact(self.bytes() as usize) {
            let rgba = match self {
                Rgba8 => unreachable!(),
                Bgra8 => [p[2], p[1], p[0], p[3]],
                Rgb8 => [p[0], p[1], p[2], 255],
                Alpha8 => [0, 0, 0, p[0]],
                Lum8 => [p[0], p[0], p[0], 255],
                LumAlpha8 => [p[0], p[0], p[0], p[1]],
                Rgb565 | Rgba4444 | Rgba5551 => {
                    let v = u16::from_le_bytes([p[0], p[1]]);
                    let unorm = |n: u16, max: u16| ((n * 255 + max / 2) / max) as u8;
                    match self {
                        Rgb565 => [
                            unorm(v >> 11, 31),
                            unorm(v >> 5 & 63, 63),
                            unorm(v & 31, 31),
                            255,
                        ],
                        Rgba4444 => {
                            [v >> 12, v >> 8 & 15, v >> 4 & 15, v & 15].map(|x| (x * 17) as u8)
                        }
                        _ => [
                            unorm(v >> 11, 31),
                            unorm(v >> 6 & 31, 31),
                            unorm(v >> 1 & 31, 31),
                            if v & 1 == 0 { 0 } else { 255 },
                        ],
                    }
                }
            };
            out.extend_from_slice(&rgba);
        }
    }
}
