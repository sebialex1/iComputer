use super::gles::decode_mtx;
use super::*;

fn decode_sound(data: &[u8], channels: u32, rate: u32) -> Option<Vec<u8>> {
    if data.len() > 2 * 1024 * 1024 || !(1..=2).contains(&channels) {
        return None;
    }
    let mut reader = lewton::inside_ogg::OggStreamReader::new(std::io::Cursor::new(data)).ok()?;
    if reader.ident_hdr.audio_channels as u32 != channels
        || reader.ident_hdr.audio_sample_rate != rate
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(samples) = reader.read_dec_packet_itl().ok()? {
        if bytes.len() + samples.len() * 2 > 8 * 1024 * 1024 {
            return None;
        }
        bytes.extend(samples.into_iter().flat_map(i16::to_le_bytes));
    }
    (!bytes.is_empty()).then_some(bytes)
}

// This ABI is specific to the inspected 1.5.8 asset loaders. The guest
// still opens each asset, allocates its buffer and performs its own GL upload.
pub fn accelerate_assets(
    machine: &mut wineglass_runtime::Machine,
    state: Arc<Mutex<FrameworkState>>,
) {
    if std::env::var_os("WINEGLASS_DISABLE_FAST_ASSETS").is_some()
        || !machine
            .memory
            .read_bytes(0x100021000, 0x300)
            .is_ok_and(|bytes| crc32fast::hash(&bytes) == 0xfce98dfb)
    {
        return;
    }
    let mut cache: HashMap<String, Vec<u8>> = HashMap::new();
    let mut used = 0;
    let mut sites = vec![0x1000211c8, 0x10002122c, 0x1000212b4];
    if machine
        .memory
        .read_bytes(0x1000830a4, 0xcc)
        .is_ok_and(|bytes| crc32fast::hash(&bytes) == 0xaa241374)
    {
        sites.push(0x100083108);
    }
    let mut active: Option<(u64, String, usize)> = None;
    machine.native_calls = Some((
        sites,
        Box::new(move |pc, cpu, mem| {
            let mut g = state.lock().unwrap();
            if pc == 0x100083108 {
                let [decoder, dest, limit, ..] = cpu.x;
                if let Some(path) = g.pending_sound.take() {
                    active = None;
                    let Ok(obj) = mem.read_u64(decoder) else {
                        return false;
                    };
                    let Ok(channels) = mem.read_u32(obj.wrapping_add(0x20c)) else {
                        return false;
                    };
                    let Ok(rate) = mem.read_u32(obj.wrapping_add(0x210)) else {
                        return false;
                    };
                    if !cache.contains_key(&path) {
                        let Some(data) = g.container.as_ref().and_then(|c| c.files.get(&path))
                        else {
                            return false;
                        };
                        let Some(bytes) = decode_sound(data, channels, rate) else {
                            return false;
                        };
                        if used + bytes.len() > 96 * 1024 * 1024 {
                            cache.clear();
                            used = 0;
                        }
                        used += bytes.len();
                        eprintln!("[assets] native pcm {} {path}", bytes.len());
                        cache.insert(path.clone(), bytes);
                    }
                    active = Some((decoder, path, 0));
                }
                let Some((owner, path, offset)) = active.as_mut() else {
                    return false;
                };
                if decoder != *owner || limit > 8192 || dest == 0 {
                    return false;
                }
                let Some(bytes) = cache.get(path) else {
                    return false;
                };
                let count = (limit as usize).min(bytes.len() - *offset);
                if count != 0
                    && mem
                        .write_bytes(dest, &bytes[*offset..*offset + count])
                        .is_err()
                {
                    return false;
                }
                *offset += count;
                cpu.x[0] = count as u64;
                // Keep returning EOF until the next sound replaces this stream.
                return true;
            }
            let Some(path) = g.pending_texture.as_ref() else {
                return false;
            };
            let decoder = cpu.x[0];
            let dest = cpu.x[1];
            let jpeg = pc == 0x1000211c8;
            let png = pc == 0x1000212b4;
            if png != path.ends_with(".png") || dest == 0 {
                return false;
            }
            let wh = if jpeg || png {
                let Ok(obj) = mem.read_u64(decoder) else {
                    return false;
                };
                obj.wrapping_add(if jpeg { 0x130 } else { 16 })
            } else {
                decoder.wrapping_add(12)
            };
            let (Ok(w), Ok(h)) = (mem.read_u32(wh), mem.read_u32(wh.wrapping_add(4))) else {
                return false;
            };
            if w == 0 || h == 0 || w > 4096 || h > 4096 {
                return false;
            }
            let len = (w * h) as usize * if jpeg { 3 } else { 4 };
            if !mem.is_mapped(dest, len as u64) {
                return false;
            }
            let hit = cache.contains_key(path);
            if !hit {
                let Some(data) = g.container.as_ref().and_then(|c| c.files.get(path)) else {
                    return false;
                };
                let decode = || -> Option<Vec<u8>> {
                    if !png && !jpeg {
                        return decode_mtx(data, w, h);
                    }
                    let (bytes, fmt) = if jpeg {
                        if data.get(..4)? != [0; 4] {
                            return None;
                        }
                        (data.get(12..)?, image::ImageFormat::Jpeg)
                    } else {
                        (data.as_slice(), image::ImageFormat::Png)
                    };
                    let reader =
                        || image::ImageReader::with_format(std::io::Cursor::new(bytes), fmt);
                    if reader().into_dimensions().ok()? != (w, h) {
                        return None;
                    }
                    let im = reader().decode().ok()?;
                    Some(if jpeg {
                        im.into_rgb8().into_raw()
                    } else {
                        im.into_rgba8().into_raw()
                    })
                };
                let Some(pixels) = decode() else {
                    return false;
                };
                if used + pixels.len() > 96 * 1024 * 1024 {
                    cache.clear();
                    used = 0;
                }
                used += pixels.len();
                cache.insert(path.clone(), pixels);
            }
            let pixels = &cache[path];
            if pixels.len() != len || mem.write_bytes(dest, pixels).is_err() {
                return false;
            }
            eprintln!(
                "[assets] {} {w}x{h} {path}",
                if hit { "cached" } else { "native" }
            );
            g.pending_texture = None;
            true
        }),
    ));
}
