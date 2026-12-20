//! Bundle icons: decoding and the texture cache.
//!
//! iOS ships its home-screen icons as Apple-optimised PNGs: a `CgBI` chunk, a
//! raw deflate stream and premultiplied BGRA pixels instead of sRGB RGBA. The
//! desktop launcher learned to decode those; this is the same decoder, wired
//! to egui textures.
//!
//! Textures are created the first time an app is drawn and kept in a map keyed
//! by bundle path, so scrolling and repainting never re-decode an IPA.

use std::collections::HashSet;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use egui::{ColorImage, TextureHandle, TextureOptions};

pub(crate) const ICON_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct DecodedIcon {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

pub(crate) fn decode_png(data: &[u8]) -> Result<DecodedIcon> {
    if data.get(12..16) == Some(b"CgBI") {
        return decode_apple_png(data);
    }
    let limits = png::Limits {
        bytes: 8 * 1024 * 1024,
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(data), limits);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    ensure!(
        (1..=512).contains(&reader.info().width) && (1..=512).contains(&reader.info().height),
        "Icon too large"
    );
    let mut bytes = vec![
        0;
        reader
            .output_buffer_size()
            .context("Unsupported PNG size")?
    ];
    let frame = reader.next_frame(&mut bytes)?;
    let pixels = &bytes[..frame.buffer_size()];
    let rgba = match frame.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|v| [*v, *v, *v, 255]).collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .chunks_exact(2)
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        _ => anyhow::bail!("Unsupported color format"),
    };
    Ok(DecodedIcon {
        width: frame.width as usize,
        height: frame.height as usize,
        rgba,
    })
}

fn decode_apple_png(bytes: &[u8]) -> Result<DecodedIcon> {
    use flate2::{read::DeflateDecoder, write::ZlibEncoder, Compression};
    fn append_chunk(out: &mut Vec<u8>, ty: &[u8; 4], bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(ty);
        out.extend_from_slice(bytes);
        out.extend_from_slice(&crc32fast::hash(&out[start..]).to_be_bytes());
    }
    ensure!(
        bytes.get(..8) == Some(b"\x89PNG\r\n\x1a\n"),
        "Invalid Apple PNG signature"
    );
    let mut png = bytes[..8].to_vec();
    let mut data = &bytes[8..];
    let mut compressed = Vec::new();
    let mut expected = None;
    let mut ended = false;
    while data.len() >= 12 {
        let n = u32::from_be_bytes(data[..4].try_into()?) as usize;
        let end = n.checked_add(12).context("Oversized PNG chunk")?;
        let chunk = data.get(..end).context("Truncated PNG chunk")?;
        let body = &chunk[8..end - 4];
        ensure!(
            crc32fast::hash(&chunk[4..end - 4]) == u32::from_be_bytes(chunk[end - 4..].try_into()?),
            "Invalid PNG chunk checksum"
        );
        match &chunk[4..8] {
            b"IHDR" => {
                ensure!(
                    expected.is_none() && body.len() == 13 && body[8..] == [8, 6, 0, 0, 0],
                    "Unsupported Apple icon format"
                );
                let w = u32::from_be_bytes(body[..4].try_into()?);
                let h = u32::from_be_bytes(body[4..8].try_into()?);
                ensure!(
                    (1..=512).contains(&w) && (1..=512).contains(&h),
                    "Icon too large"
                );
                expected = Some(((4 * w + 1) * h) as u64);
                append_chunk(&mut png, b"IHDR", body);
            }
            b"IDAT" => {
                ensure!(
                    expected.is_some() && compressed.len().saturating_add(n) <= ICON_LIMIT as usize,
                    "Oversized Apple icon stream"
                );
                compressed.extend_from_slice(body);
            }
            b"IEND" => {
                ended = true;
                break;
            }
            _ => {}
        }
        data = &data[end..];
    }
    ensure!(ended && !compressed.is_empty(), "Missing icon image data");
    let expected = expected.context("Missing Apple icon header")?;
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
    let mut raw = DeflateDecoder::new(compressed.as_slice()).take(expected + 1);
    let read = std::io::copy(&mut raw, &mut zlib)?;
    ensure!(
        read == expected,
        "Apple icon dimensions do not match its data"
    );
    zlib.flush()?;
    append_chunk(&mut png, b"IDAT", &zlib.finish()?);
    append_chunk(&mut png, b"IEND", &[]);
    let mut icon = decode_png(&png)?;
    for pixel in icon.rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        let alpha = pixel[3] as u32;
        if alpha != 0 && alpha != 255 {
            for c in &mut pixel[..3] {
                *c = ((*c as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    Ok(icon)
}

/// egui textures for app icons, keyed by bundle path.
#[derive(Default)]
pub(crate) struct IconCache {
    textures: std::collections::HashMap<PathBuf, TextureHandle>,
}

impl IconCache {
    pub(crate) fn retain(&mut self, alive: &HashSet<PathBuf>) {
        self.textures.retain(|path, _| alive.contains(path));
    }

    /// Forgets every uploaded icon. Needed when the renderer is rebuilt with a
    /// new surface: the old handles point at textures the new renderer has
    /// never seen, so tiles would draw blank until they are uploaded again.
    pub(crate) fn clear(&mut self) {
        self.textures.clear();
    }

    /// Returns the cached texture, creating it on first use. Icons decoded from
    /// the bundle are uploaded once; later frames reuse the handle.
    pub(crate) fn texture(
        &mut self,
        ctx: &egui::Context,
        path: &Path,
        icon: Option<&DecodedIcon>,
    ) -> Option<TextureHandle> {
        if let Some(texture) = self.textures.get(path) {
            return Some(texture.clone());
        }
        let icon = icon?;
        let image = ColorImage::from_rgba_unmultiplied([icon.width, icon.height], &icon.rgba);
        let texture = ctx.load_texture(
            format!("app-icon:{}", path.display()),
            image,
            TextureOptions::LINEAR,
        );
        self.textures.insert(path.to_path_buf(), texture.clone());
        Some(texture)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn chunk(b: &mut Vec<u8>, kind: &[u8; 4], d: &[u8]) {
        b.extend_from_slice(&(d.len() as u32).to_be_bytes());
        let start = b.len();
        b.extend_from_slice(kind);
        b.extend_from_slice(d);
        b.extend_from_slice(&crc32fast::hash(&b[start..]).to_be_bytes());
    }

    #[test]
    fn apple_png_is_unpremultiplied_and_channel_swapped() {
        let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut b, b"CgBI", &[0; 4]);
        chunk(&mut b, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0]);
        let mut raw = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        raw.write_all(&[0, 15, 25, 100, 128]).unwrap();
        chunk(&mut b, b"IDAT", &raw.finish().unwrap());
        chunk(&mut b, b"IEND", &[]);
        let icon = decode_png(&b).unwrap();
        assert_eq!((icon.width, icon.height), (1, 1));
        assert_eq!(icon.rgba, [199, 50, 30, 128]);
    }
}
