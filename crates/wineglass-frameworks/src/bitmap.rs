//! CoreGraphics image decoding and drawing into guest RGBA8 bitmap storage.
use super::*;

#[derive(Clone, Debug)]
pub struct Bitmap {
    ptr: u64,
    width: usize,
    height: usize,
    stride: usize,
    flags: u32,
}

pub fn decode(bytes: &[u8]) -> Option<image::RgbaImage> {
    if bytes.get(12..16) == Some(b"CgBI") {
        return optimized_png(bytes);
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    Some(reader.decode().ok()?.into_rgba8())
}

impl Bitmap {
    /// Guest buffer pointer, pixel width, pixel height and row stride, for the
    /// rasterisers (CoreGraphics paths/gradients) that composite into the same
    /// premultiplied RGBA8 storage this struct wraps.
    pub(super) fn surface(&self) -> (u64, usize, usize, usize) {
        (self.ptr, self.width, self.height, self.stride)
    }

    fn draw(&self, mem: &mut GuestMemory, fp: [u64; 8], src: Option<&image::RgbaImage>) {
        let [x, y, w, h, ..] = fp.map(|v| f64::from_bits(v) as i32);
        if w <= 0 || h <= 0 {
            return;
        }
        let left = x.max(0);
        let right = x.saturating_add(w).min(self.width as i32);
        if right <= left {
            return;
        }
        let mut row = vec![0; (right - left) as usize * 4];
        for j in y.max(0)..y.saturating_add(h).min(self.height as i32) {
            if let Some(img) = src {
                let sy = ((h - 1 - (j - y)) as u64 * img.height() as u64 / h as u64) as u32;
                for i in left..right {
                    let sx = ((i - x) as u64 * img.width() as u64 / w as u64) as u32;
                    let mut p = img.get_pixel(sx, sy).0;
                    if self.flags & 31 == 1 || self.flags & 31 == 2 {
                        let alpha = p[3] as u16;
                        for c in &mut p[..3] {
                            *c = ((*c as u16 * alpha + 127) / 255) as u8;
                        }
                    }
                    if matches!(self.flags & 31, 2 | 4 | 6) {
                        p.rotate_right(1)
                    }
                    if self.flags & 0x7000 == 0x2000 {
                        p.reverse()
                    }
                    let start = (i - left) as usize * 4;
                    row[start..start + 4].copy_from_slice(&p);
                }
            }
            let offset = (self.height - 1 - j as usize) * self.stride + left as usize * 4;
            if mem.write_bytes(self.ptr + offset as u64, &row).is_err() {
                break;
            }
        }
    }
}

pub fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    for op in [
        "CFRelease",
        "CGImageGetWidth",
        "CGImageGetHeight",
        "CGImageGetAlphaInfo",
        "CGImageGetColorSpace",
        "CGColorSpaceCreateDeviceRGB",
        "CGColorSpaceRelease",
        "CGBitmapContextCreate",
        "CGContextClearRect",
        "CGContextDrawImage",
        "CGContextRelease",
    ] {
        let st = state.clone();
        reg.register(
            op,
            stub_handler(move |a, mem, _| {
                let mut g = st.lock().unwrap();
                let [obj, w, h, bits, stride, _, flags, ..] = a.args;
                let img = g.decoded.get(&obj);
                let result = match op {
                    "CGImageGetWidth" => img.map_or(0, |i| i.width() as u64),
                    "CGImageGetHeight" => img.map_or(0, |i| i.height() as u64),
                    "CGImageGetAlphaInfo" => {
                        if img.is_some() {
                            3
                        } else {
                            0
                        }
                    }
                    "CGImageGetColorSpace" | "CGColorSpaceCreateDeviceRGB" => {
                        g.objc.alloc_object("CGColorSpace")
                    }
                    "CGBitmapContextCreate" => {
                        if bits != 8
                            || w == 0
                            || h == 0
                            || w > 4096
                            || h > 4096
                            || stride < w * 4
                            || stride > 65536
                            || !mem.is_mapped(obj, stride * h)
                        {
                            return StubOutcome::Return(0);
                        }
                        let id = g.objc.alloc_object("CGContext");
                        g.bitmaps.insert(
                            id,
                            Bitmap {
                                ptr: obj,
                                width: w as usize,
                                height: h as usize,
                                stride: stride as usize,
                                flags: flags as u32,
                            },
                        );
                        id
                    }
                    "CFRelease" | "CGContextRelease" => {
                        g.bitmaps.remove(&obj);
                        0
                    }
                    "CGContextClearRect" | "CGContextDrawImage" => {
                        if let Some(context) = g.bitmaps.get(&obj) {
                            if op == "CGContextClearRect" {
                                context.draw(mem, a.fp, None)
                            } else if let Some(src) = g.decoded.get(&w) {
                                context.draw(mem, a.fp, Some(src))
                            }
                        }
                        0
                    }
                    _ => 0,
                };
                StubOutcome::Return(result)
            }),
        );
    }
}

// Device-optimized PNG uses raw DEFLATE and premultiplied BGRA samples.
// Rewrap scanlines so the regular decoder still handles PNG filters.
fn optimized_png(bytes: &[u8]) -> Option<image::RgbaImage> {
    use flate2::{read::DeflateDecoder, write::ZlibEncoder, Compression};
    use std::io::{Read, Write};
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32fast::hash(&out[start..]).to_be_bytes());
    }
    let mut out = bytes.get(..8)?.to_vec();
    let mut rest = bytes.get(8..)?;
    let mut compressed = Vec::new();
    while rest.len() >= 12 {
        let n = u32::from_be_bytes(rest[..4].try_into().ok()?) as usize;
        let data = rest.get(8..8 + n)?;
        match &rest[4..8] {
            b"IHDR" => {
                if data.get(8..10)? != [8, 6] {
                    return None;
                }
                chunk(&mut out, b"IHDR", data);
            }
            b"IDAT" => compressed.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        rest = rest.get(n + 12..)?;
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    let mut input = DeflateDecoder::new(&compressed[..]).take(68 * 1024 * 1024);
    std::io::copy(&mut input, &mut encoder).ok()?;
    encoder.flush().ok()?;
    chunk(&mut out, b"IDAT", &encoder.finish().ok()?);
    chunk(&mut out, b"IEND", &[]);
    let mut image = decode(&out)?;
    for pixel in image.pixels_mut() {
        pixel.0.swap(0, 2);
        let alpha = pixel[3] as u32;
        if alpha != 0 {
            for c in &mut pixel.0[..3] {
                *c = ((*c as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    Some(image)
}
