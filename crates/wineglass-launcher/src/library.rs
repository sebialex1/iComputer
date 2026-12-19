use anyhow::{ensure, Context, Result};
use plist::Value;
use std::{
    fs::{self, File},
    io::{Cursor, Read},
    path::{Path, PathBuf},
};
use zip::ZipArchive;

const MANIFEST_LIMIT: u64 = 512 * 1024;
const ICON_LIMIT: u64 = 4 * 1024 * 1024;
const ENTRY_LIMIT: usize = 50_000;

#[derive(Debug)]
pub struct AppIcon {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

#[derive(Debug)]
pub struct AppInfo {
    pub path: PathBuf,
    pub name: String,
    pub id: String,
    pub version: String,
    pub bytes: u64,
    pub modified: Option<std::time::SystemTime>,
    pub icon: Option<AppIcon>,
}

pub fn is_ipa(path: &Path) -> bool {
    path.extension()
        .and_then(|v| v.to_str())
        .is_some_and(|v| v.eq_ignore_ascii_case("ipa"))
}

pub fn scan_folder(path: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && is_ipa(&entry.path()) {
            files.push(entry.path());
        }
    }
    files.sort_unstable();
    Ok(files)
}

fn read_limited(archive: &mut ZipArchive<File>, name: &str, max: u64) -> Result<Vec<u8>> {
    let entry = archive.by_name(name)?;
    ensure!(
        !entry.is_symlink() && entry.size() <= max,
        "Unsafe or oversized IPA metadata entry"
    );
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= max, "Oversized IPA metadata entry");
    Ok(bytes)
}

fn field(dict: &plist::Dictionary, key: &str) -> Option<String> {
    let value = dict.get(key)?.as_string()?.trim();
    let value: String = value
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    (!value.is_empty()).then_some(value)
}

fn icon_names(dict: &plist::Dictionary) -> Vec<String> {
    let mut names = Vec::new();
    for key in ["CFBundleIcons", "CFBundleIcons~ipad"] {
        if let Some(primary) = dict
            .get(key)
            .and_then(Value::as_dictionary)
            .and_then(|v| v.get("CFBundlePrimaryIcon"))
            .and_then(Value::as_dictionary)
        {
            add_icon_names(primary, &mut names);
        }
    }
    add_icon_names(dict, &mut names);
    names.sort();
    names.dedup();
    names
}

fn add_icon_names(dict: &plist::Dictionary, names: &mut Vec<String>) {
    if let Some(name) = field(dict, "CFBundleIconFile") {
        names.push(name);
    }
    if let Some(files) = dict.get("CFBundleIconFiles").and_then(Value::as_array) {
        names.extend(
            files
                .iter()
                .take(32)
                .filter_map(Value::as_string)
                .filter(|s| s.len() <= 200)
                .map(str::to_owned),
        );
    }
}

fn decode_png(data: &[u8]) -> Result<AppIcon> {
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
    Ok(AppIcon {
        width: frame.width as usize,
        height: frame.height as usize,
        rgba,
    })
}

pub fn read_ipa(path: &Path) -> Result<AppInfo> {
    let path = path.canonicalize()?;
    ensure!(is_ipa(&path) && path.is_file(), "Not an IPA");
    let file = File::open(&path)?;
    let metadata = file.metadata()?;
    let bytes = metadata.len();
    let modified = metadata.modified().ok();
    let mut archive = ZipArchive::new(file).context("Not a readable IPA archive")?;
    ensure!(archive.len() <= ENTRY_LIMIT, "IPA has too many entries");
    let mut manifests: Vec<_> = archive
        .file_names()
        .filter(|name| {
            let mut parts = name.split('/');
            parts.next() == Some("Payload")
                && parts.next().is_some_and(|v| {
                    v.ends_with(".app") && !v.contains(['\\', ':']) && v.len() < 240
                })
                && parts.next() == Some("Info.plist")
                && parts.next().is_none()
        })
        .map(str::to_owned)
        .collect();
    ensure!(manifests.len() == 1, "Expected exactly one app in the IPA");
    let manifest = manifests.pop().unwrap();
    let data = read_limited(&mut archive, &manifest, MANIFEST_LIMIT)?;
    let plist = Value::from_reader(Cursor::new(data))?;
    let dict = plist.as_dictionary().context("Invalid IPA Info.plist")?;
    let name = field(dict, "CFBundleDisplayName")
        .or_else(|| field(dict, "CFBundleName"))
        .unwrap_or_else(|| {
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
    let id = field(dict, "CFBundleIdentifier").unwrap_or_default();
    let version = field(dict, "CFBundleShortVersionString")
        .or_else(|| field(dict, "CFBundleVersion"))
        .unwrap_or_default();
    let homes = icon_names(dict);
    let root = manifest.strip_suffix("Info.plist").unwrap();
    let mut candidates: Vec<_> = archive
        .file_names()
        .filter_map(|entry| {
            let leaf = entry.strip_prefix(root)?;
            if leaf.contains(['/', '\\', ':']) || leaf.len() > 200 {
                return None;
            }
            let stem = leaf.strip_suffix(".png")?;
            let normalized = stem.split('~').next()?.split('@').next()?;
            let named = homes
                .iter()
                .any(|home| home.trim_end_matches(".png").split('@').next() == Some(normalized));
            let conventional = normalized.to_ascii_lowercase().starts_with("appicon")
                || matches!(
                    normalized.to_ascii_lowercase().as_str(),
                    "icon" | "icon-60" | "icon-72" | "icon-76"
                );
            (named || conventional).then(|| (named, entry.to_owned()))
        })
        .collect();
    candidates.sort_by_key(|(named, _)| !*named);
    let icon = candidates
        .into_iter()
        .take(24)
        .filter_map(|(_, key)| read_limited(&mut archive, &key, ICON_LIMIT).ok())
        .filter_map(|data| decode_png(&data).ok())
        .max_by_key(|icon| icon.width * icon.height);
    Ok(AppInfo {
        path,
        name,
        id,
        version,
        bytes,
        modified,
        icon,
    })
}
fn decode_apple_png(bytes: &[u8]) -> Result<AppIcon> {
    use flate2::{read::DeflateDecoder, write::ZlibEncoder, Compression};
    use std::io::Write;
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
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    fn chunk(b: &mut Vec<u8>, kind: &[u8; 4], d: &[u8]) {
        b.extend_from_slice(&(d.len() as u32).to_be_bytes());
        let start = b.len();
        b.extend_from_slice(kind);
        b.extend_from_slice(d);
        b.extend_from_slice(&crc32fast::hash(&b[start..]).to_be_bytes());
    }
    #[test]
    fn ipa_icon_decodes_apple_bgra_and_unpremultiplies_alpha() {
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
