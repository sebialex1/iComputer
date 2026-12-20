//! Headless capture of an already-rendered guest surface, without host chrome.
use anyhow::{bail, ensure, Context, Result};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use wineglass_graphics::{render_offscreen_rgba, SceneActionCb, SceneNode, ShellConfig, ShellMode};

const MAX_EDGE: u32 = 4096;
const MAX_PIXELS: usize = 8 * 1024 * 1024;
const MAX_VERTICES: usize = 4 * 1024 * 1024;
const PIXEL_OFFSET: u32 = 14 + 40;

fn pixel_count(width: u32, height: u32) -> Result<usize> {
    ensure!(
        (1..=MAX_EDGE).contains(&width) && (1..=MAX_EDGE).contains(&height),
        "capture dimensions must be in 1..={MAX_EDGE}, got {width}x{height}"
    );
    let pixels = (width as usize) * (height as usize);
    ensure!(
        pixels <= MAX_PIXELS,
        "capture pixel count exceeds {MAX_PIXELS}"
    );
    Ok(pixels)
}

fn surface_dimensions(scene: &SceneNode) -> Result<(u32, u32)> {
    let SceneNode::Surface {
        frame,
        clear,
        draws,
    } = scene
    else {
        bail!("capture requires a guest-presented surface, not a UIKit or host preview");
    };
    ensure!(
        frame.x == 0.0 && frame.y == 0.0,
        "capture refuses an offset/padded surface"
    );
    ensure!(
        [frame.width, frame.height].iter().all(|&edge| {
            edge.is_finite() && edge.fract() == 0.0 && edge >= 1.0 && edge <= MAX_EDGE as f32
        }),
        "capture needs exact integral surface dimensions, got {}x{}",
        frame.width,
        frame.height
    );
    let (width, height) = (frame.width as u32, frame.height as u32);
    pixel_count(width, height)?;
    ensure!(
        clear.iter().all(|channel| channel.is_finite()),
        "guest frame has a non-finite background color"
    );
    ensure!(
        !draws.is_empty(),
        "capture requires a nonempty guest draw, not only a clear"
    );
    let mut vertices = 0usize;
    for draw in draws.iter() {
        ensure!(
            !draw.vertices.is_empty() && draw.vertices.len() % 3 == 0,
            "guest draw is not a complete triangle list"
        );
        vertices = vertices.saturating_add(draw.vertices.len());
        ensure!(vertices <= MAX_VERTICES, "capture vertex budget exceeded");
        ensure!(
            draw.vertices.iter().all(|v| {
                v.pos.iter().all(|n| n.is_finite())
                    && ((draw.texture.is_none() && draw.resident.is_none())
                        || v.uv.iter().all(|n| n.is_finite()))
            }),
            "guest draw has non-finite coordinates"
        );
        if let Some(texture) = draw.cpu_texture() {
            let [w, h] = texture.size;
            ensure!(
                w > 0 && h > 0 && w <= MAX_EDGE as usize && h <= MAX_EDGE as usize,
                "guest draw texture dimensions are invalid"
            );
            ensure!(
                texture.rgba.len() == w * h * 4,
                "guest texture is not tightly packed RGBA"
            );
        }
    }
    Ok((width, height))
}

/// Capture the real present supplied by the caller. A Surface does not encode
/// provenance: pass the guest's published front buffer, never a constructed
/// preview. No window is created and an existing destination is not overwritten.
pub fn capture(path: &Path, surface: SceneNode) -> Result<()> {
    let (width, height) = surface_dimensions(&surface)?;
    let on_action: SceneActionCb = Arc::new(Mutex::new(|_: &str| None));
    let config = ShellConfig {
        title: String::new(),
        subtitle: String::new(),
        mode: ShellMode::GuestScene {
            hide_status: true,
            scene: surface,
            on_action,
            on_text: None,
            missing_imports: Vec::new(),
            last_stub: None,
        },
    };
    let rgba = render_offscreen_rgba(config, width, height, true)
        .context("could not render the guest surface offscreen")?;
    ensure!(
        rgba.len() == pixel_count(width, height)? * 4,
        "renderer did not return tightly packed frame pixels"
    );
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("could not create capture {}", path.display()))?;
    let mut output = BufWriter::new(file);
    write_bmp(&mut output, width, height, &rgba)
        .and_then(|_| output.flush().map_err(Into::into))
        .with_context(|| format!("could not write capture {}", path.display()))
}

fn write_bmp(mut output: impl Write, width: u32, height: u32, rgba: &[u8]) -> Result<()> {
    let expected = pixel_count(width, height)? * 4;
    ensure!(
        rgba.len() == expected,
        "expected {expected} RGBA bytes, got {}",
        rgba.len()
    );

    // BITMAPINFOHEADER BI_RGB with 24-bit BGR pixels, padded to a DWORD per
    // BMP scanline. Positive height declares bottom-up rows in the file.
    let width_bytes = width as usize * 3;
    let stride = (width_bytes + 3) & !3;
    let image_bytes = (stride * height as usize) as u32;
    let mut header = [0u8; PIXEL_OFFSET as usize];
    header[..2].copy_from_slice(b"BM");
    header[2..6].copy_from_slice(&(PIXEL_OFFSET + image_bytes).to_le_bytes());
    header[10..14].copy_from_slice(&PIXEL_OFFSET.to_le_bytes());
    header[14..18].copy_from_slice(&40u32.to_le_bytes());
    header[18..22].copy_from_slice(&(width as i32).to_le_bytes());
    header[22..26].copy_from_slice(&(height as i32).to_le_bytes());
    header[26..28].copy_from_slice(&1u16.to_le_bytes());
    header[28..30].copy_from_slice(&24u16.to_le_bytes());
    header[34..38].copy_from_slice(&image_bytes.to_le_bytes());
    output.write_all(&header)?;
    let mut row = vec![0u8; stride];
    for input in rgba.chunks_exact(width as usize * 4).rev() {
        for (src, dst) in input
            .chunks_exact(4)
            .zip(row[..width_bytes].chunks_exact_mut(3))
        {
            dst.copy_from_slice(&[src[2], src[1], src[0]]);
        }
        output.write_all(&row)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wineglass_graphics::scene::{Draw, Vertex};
    use wineglass_graphics::{ColorRgba, Rect};

    fn frame() -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            width: 844.0,
            height: 390.0,
        }
    }

    fn triangle(frame: Rect) -> SceneNode {
        SceneNode::Surface {
            frame,
            clear: [0.0, 0.0, 0.0, 1.0],
            draws: Arc::new(vec![Draw {
                vertices: [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]
                    .into_iter()
                    .map(|pos| Vertex {
                        pos,
                        uv: [0.0, 0.0],
                        color: [255; 4],
                    })
                    .collect(),
                texture: None,
                resident: None,
                additive: false,
                sampler: None,
            }]),
        }
    }

    #[test]
    fn only_a_nonempty_surface_at_exact_pixel_dimensions_is_accepted() {
        assert_eq!(surface_dimensions(&triangle(frame())).unwrap(), (844, 390));
        let placeholder = SceneNode::View {
            frame: frame(),
            background: ColorRgba(0.0, 0.0, 0.0, 1.0),
            corner_radius: 0.0,
            children: Vec::new(),
        };
        let clear_only = SceneNode::Surface {
            frame: frame(),
            clear: [0.0; 4],
            draws: Arc::new(Vec::new()),
        };
        for bad in [
            placeholder,
            clear_only,
            triangle(Rect { x: 1.0, ..frame() }),
            triangle(Rect {
                width: 843.5,
                ..frame()
            }),
            triangle(Rect {
                width: f32::NAN,
                ..frame()
            }),
            triangle(Rect {
                height: (MAX_EDGE + 1) as f32,
                ..frame()
            }),
            triangle(Rect {
                width: 4096.0,
                height: 4096.0,
                ..frame()
            }),
        ] {
            assert!(surface_dimensions(&bad).is_err());
        }
    }

    #[test]
    fn bmp_has_exact_dimensions_and_bottom_up_bgr_rows_with_zero_padding() {
        let rgba = [
            255, 0, 0, 27, 0, 255, 0, 51, 0, 0, 255, 77, 1, 2, 3, 5, 6, 7, 8, 10, 11, 12, 13, 15,
        ];
        let mut bmp = Vec::new();
        write_bmp(&mut bmp, 3, 2, &rgba).unwrap();
        let u32_at = |i| u32::from_le_bytes(bmp[i..i + 4].try_into().unwrap());
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!((u32_at(2), u32_at(10), u32_at(14)), (78, 54, 40));
        assert_eq!((u32_at(18), u32_at(22), u32_at(34)), (3, 2, 24));
        assert_eq!(&bmp[26..34], &[1, 0, 24, 0, 0, 0, 0, 0]);
        assert_eq!(&bmp[54..66], &[3, 2, 1, 8, 7, 6, 13, 12, 11, 0, 0, 0]);
        assert_eq!(&bmp[66..], &[0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn rejects_padded_rgba_or_overflow_before_writing() {
        let mut out = Vec::new();
        assert!(write_bmp(&mut out, 1, 1, &[0; 8]).is_err());
        assert!(write_bmp(&mut out, u32::MAX, 1, &[0; 4]).is_err());
        assert!(out.is_empty());
    }
}
