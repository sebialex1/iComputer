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

// The mesh loader repeatedly reads a single little-endian word. Only
// accelerate its in-memory stream. Other stream subclasses and short reads
// must run the guest method with the original cursor and output untouched.
fn read_mesh_word(mem: &mut GuestMemory, stream: u64, dest: u64) -> Option<()> {
    let end = stream.checked_add(0x448)?;
    if !mem.is_mapped(stream, 0x448)
        || !mem.is_mapped(dest, 4)
        || (dest < end && dest.checked_add(4)? > stream)
    {
        return None;
    }
    let table = mem.read_u64(stream).ok()?;
    if mem.read_u64(table.checked_add(0x18)?).ok()? != 0x10001613c {
        return None;
    }
    let pos = mem.read_u64(stream + 0x430).ok()?;
    let next = pos.checked_add(4)?;
    if next > mem.read_u64(stream + 0x440).ok()? {
        return None;
    }
    let src = mem.read_u64(stream + 0x20).ok()?.checked_add(pos)?;
    let value = mem.read_u32(src).ok()?;
    let count = mem.read_u32(stream + 12).ok()?;
    mem.write_u32(dest, value).ok()?;
    mem.write_u64(stream + 0x430, next).ok()?;
    mem.write_u32(stream + 12, count.wrapping_add(4)).ok()
}

// The guest builds each mip level in place. Snapshot the source before
// writing the smaller image so the two ranges may overlap.
fn halve_image(mem: &mut GuestMemory, args: &[u64; 31]) -> Option<()> {
    let [source, dest, w, h, channels, ..] = *args;
    let (w, h, c) = (
        w as u32 as usize,
        h as u32 as usize,
        channels as u32 as usize,
    );
    if source != dest
        || !matches!(c, 1 | 3 | 4)
        || !w.is_power_of_two()
        || !h.is_power_of_two()
        || w > 2048
        || h > 2048
    {
        return None;
    }
    let bytes = mem.read_bytes(source, w * h * c).ok()?;
    let (ow, oh) = ((w / 2).max(1), (h / 2).max(1));
    let mut out = vec![0; ow * oh * c];
    for y in 0..oh {
        let row = 2 * y * w * c;
        for x in 0..ow {
            let a = row + 2 * x * c;
            let b = a + if w > 1 { c } else { 0 };
            let dy = if h > 1 { w * c } else { 0 };
            for k in 0..c {
                let sum = bytes[a + k] as u16
                    + bytes[b + k] as u16
                    + bytes[a + dy + k] as u16
                    + bytes[b + dy + k] as u16;
                out[(y * ow + x) * c + k] = (sum / 4) as u8;
            }
        }
    }
    mem.write_bytes(dest, &out).ok()
}

// Keep the game timer independent of adjustments to the host wall clock.
// Carry small scheduling errors forward, limiting corrections to avoid
// alternating short and long physics updates after a delayed presentation.
#[derive(Default)]
struct FrameClock {
    last: Option<std::time::Instant>,
    residual: f64,
}

impl FrameClock {
    fn sample(&mut self, now: std::time::Instant) -> f32 {
        const STEP: f64 = 1. / 60.;
        let elapsed = self
            .last
            .replace(now)
            .map_or(STEP, |t| now.saturating_duration_since(t).as_secs_f64());
        // Loading and resume time should never turn into catch-up movement.
        if elapsed > 0.1 {
            self.residual = 0.;
            return STEP as f32;
        }
        let error = self.residual + elapsed - STEP;
        let correction = if error.abs() < 0.002 {
            0.
        } else {
            error * 0.25
        };
        let dt = (STEP + correction).clamp(STEP * 0.5, STEP * 2.);
        self.residual = (self.residual + elapsed - dt).clamp(-STEP, 3. * STEP);
        dt as f32
    }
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
    if std::env::var_os("WINEGLASS_DISABLE_RAY_BLOCK").is_none()
        && machine
            .memory
            .page_slice(0x10004403c, 204)
            .is_some_and(|b| crc32fast::hash(b) == 0xa5edc660)
    {
        machine.native_block = Some((0x10004403c, 51, ray_box));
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
    if machine
        .memory
        .page_slice(0x10009bda8, 0x1d8)
        .is_some_and(|b| crc32fast::hash(b) == 0x612bc5a5)
    {
        for (site, crc) in [
            (0x10009ba44, 0xc6cadd6b),
            (0x10009bba8, 0xa35b32d2),
            (0x10009bc48, 0x21adec37),
        ] {
            if machine
                .memory
                .page_slice(site - 12, 20)
                .is_some_and(|b| crc32fast::hash(b) == crc)
            {
                sites.push(site);
            }
        }
    }
    // Check both call sequences, the read wrapper and the virtual method.
    if [
        (0x10001613c, 0x68, 0x1af71cd4),
        (0x10006b984, 0x40, 0xc52ed4a9),
        (0x1000e0fe8, 0x34, 0x9df6cbc3),
        (0x1000eab78, 0x34, 0x9adaea50),
    ]
    .into_iter()
    .all(|(addr, len, crc)| {
        machine
            .memory
            .read_bytes(addr, len)
            .is_ok_and(|bytes| crc32fast::hash(&bytes) == crc)
    }) {
        for first in [0x1000e0fe8, 0x1000eab78] {
            sites.extend((0..5).map(|i| first + i * 12));
        }
    }
    // Restrict pacing to the verified frameTime query. Timers used for
    // audio, profiling, network requests and other applications stay real.
    const FRAME_TIME: u64 = 0x1000630cc;
    let mut clock = FrameClock::default();
    if std::env::var_os("WINEGLASS_DISABLE_FRAME_PACING").is_none()
        && machine
            .memory
            .page_slice(FRAME_TIME - 4, 52)
            .is_some_and(|b| crc32fast::hash(b) == 0x17fd5e52)
        && machine
            .memory
            .page_slice(0x1000e35bc, 0x68)
            .is_some_and(|b| crc32fast::hash(b) == 0xb83fb8a6)
    {
        sites.push(FRAME_TIME);
    }
    let mut active: Option<(u64, String, usize)> = None;
    machine.native_calls = Some((
        sites,
        Box::new(move |pc, cpu, mem| {
            if matches!(pc, 0x10009ba44 | 0x10009bba8 | 0x10009bc48) {
                return halve_image(mem, &cpu.x).is_some();
            }
            if pc == FRAME_TIME {
                cpu.fp[0] = clock.sample(std::time::Instant::now()).to_bits() as u64;
                return true;
            }
            if pc >= 0x1000e0fe8 {
                if read_mesh_word(mem, cpu.x[0], cpu.x[1]).is_none() {
                    return false;
                }
                cpu.x[0] = 1;
                return true;
            }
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

#[test]
fn mesh_read_checks_stream_type_bounds_and_destination_before_advancing() {
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x3000);
    mem.write_u64(0x1000, 0x2000).unwrap();
    mem.write_u64(0x1020, 0x2ffe).unwrap();
    mem.write_u64(0x1440, 4).unwrap();
    mem.write_u32(0x2ffe, 0xdeadbeef).unwrap();
    assert_eq!(read_mesh_word(&mut mem, 0x1000, 0x1800), None);
    mem.write_u64(0x2018, 0x10001613c).unwrap();
    for dest in [0x1430, 0x3ffe, u64::MAX] {
        assert_eq!(read_mesh_word(&mut mem, 0x1000, dest), None);
    }
    assert_eq!(read_mesh_word(&mut mem, 0x1000, 0x1800), Some(()));
    assert_eq!(read_mesh_word(&mut mem, 0x1000, 0x1804), None);
    assert_eq!(mem.read_u32(0x1800).unwrap(), 0xdeadbeef);
    assert_eq!(mem.read_u32(0x1804).unwrap(), 0);
    assert_eq!(mem.read_u32(0x100c).unwrap(), 4);
    assert_eq!(mem.read_u64(0x1430).unwrap(), 4);
}

#[test]
fn frame_time_absorbs_jitter_without_drift_or_post_load_bursts() {
    use std::time::{Duration, Instant};
    let mut clock = FrameClock::default();
    let mut now = Instant::now();
    let step = 1. / 60.;
    assert_eq!(clock.sample(now), step);
    for _ in 0..60 {
        for elapsed in [step + 0.0015, step - 0.0015] {
            now += Duration::from_secs_f32(elapsed);
            assert_eq!(clock.sample(now), step);
        }
    }
    let mut total = 0.;
    for _ in 0..120 {
        now += Duration::from_millis(20);
        total += clock.sample(now);
    }
    assert!((total - 2.4).abs() < 0.015);
    now += Duration::from_millis(500);
    assert_eq!(clock.sample(now), step);
    now += Duration::from_secs_f32(step);
    assert_eq!(clock.sample(now), step);
}

// Fuse the slab intersection block on the inspected build. Preserve the
// architectural scratch registers and flags at each of its four exits.
fn ray_box(cpu: &mut wineglass_runtime::CpuState, mem: &GuestMemory) -> Option<u32> {
    let code = mem.page_slice(cpu.pc, 204)?;
    if crc32fast::hash(code) != 0xa5edc660 {
        return None;
    }
    let ray = mem.page_slice(cpu.x[20], 40)?;
    let bounds = mem.page_slice(cpu.x[24], 24)?;
    let word =
        |bytes: &[u8], i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
    let float = |bytes: &[u8], i| f32::from_bits(word(bytes, i));
    let axis = |i: usize| {
        let sign = word(ray, i + 6) as usize;
        if sign > 1 {
            return None;
        }
        let inv = float(ray, i + 3);
        let origin = float(ray, i);
        let near = float(bounds, i + 3 * sign);
        let far = float(bounds, i + 3 * (1 - sign));
        let lo = (near - origin) * inv;
        let hi = (far - origin) * inv;
        if lo.is_nan() || hi.is_nan() {
            return None;
        }
        Some((lo, hi, inv, far, sign as u64 * 12))
    };
    let (a, b, _, _, _) = axis(0)?;
    let (c, d, vy, ny, sy) = axis(1)?;
    let finish = |cpu: &mut wineglass_runtime::CpuState,
                  lanes: [f32; 6],
                  sign: u64,
                  steps: u32,
                  hit: bool,
                  flags: (bool, bool, bool)| {
        for (reg, value) in cpu.fp.iter_mut().zip(lanes) {
            *reg = u64::from(value.to_bits());
        }
        cpu.x[9] = cpu.x[24].wrapping_sub(sign);
        cpu.x[10] = cpu.x[24].wrapping_add(sign);
        (cpu.n, cpu.z, cpu.c) = flags;
        cpu.v = false;
        cpu.pc = if hit { 0x100044108 } else { 0x1000441a0 };
        Some(steps)
    };
    if a > d || c > b {
        return finish(
            cpu,
            [a, b, c, d, vy, ny],
            sy,
            23,
            false,
            (false, false, a <= d),
        );
    }
    let lo = if a > c { a } else { c };
    let hi = if b < d { b } else { d };
    let (e, f, vz, nz, sz) = axis(2)?;
    if lo > f || e > hi {
        return finish(
            cpu,
            [lo, hi, e, f, vz, nz],
            sz,
            42,
            false,
            (false, false, lo <= f),
        );
    }
    let enter = if lo > e { lo } else { e };
    let exit = if hi < f { hi } else { f };
    let limit = float(ray, 9);
    if !limit.is_finite() {
        return None;
    }
    let lanes = [exit, limit, enter, f, vz, nz];
    if enter >= limit {
        return finish(cpu, lanes, sz, 49, false, (false, enter == limit, true));
    }
    finish(
        cpu,
        lanes,
        sz,
        51,
        exit > 0.,
        (exit < 0., exit == 0., exit >= 0.),
    )
}

#[test]
fn mipmap_in_place_handles_odd_channel_counts_and_single_rows() {
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 64);
    let mut args = [0; 31];
    args[..5].copy_from_slice(&[0x1000, 0x1000, 4, 2, 3]);
    mem.write_bytes(0x1000, &(0..24).collect::<Vec<_>>())
        .unwrap();
    halve_image(&mut mem, &args).unwrap();
    assert_eq!(mem.read_bytes(0x1000, 6).unwrap(), [7, 8, 9, 13, 14, 15]);
    args[2] = 2;
    args[3] = 1;
    halve_image(&mut mem, &args).unwrap();
    assert_eq!(mem.read_bytes(0x1000, 3).unwrap(), [10, 11, 12]);
    args[2] = 3;
    assert!(halve_image(&mut mem, &args).is_none());
}
