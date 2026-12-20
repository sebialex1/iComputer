use super::*;

// A color-key checker with distinct alpha in each texel, plus deliberately padded
// rows. No file or application data participates in this fixture.
#[test]
fn padded_packed_rgba_upload_samples_translucent_checker() {
    let mut ctx = Context::default();
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);
    // Packed 4444 values: red @ 4/15, green @ 12/15, padded to eight bytes.
    mem.write_bytes(
        0x1000,
        &[4, 240, 12, 15, 0xcc, 0xcc, 0xcc, 0xcc, 12, 15, 4, 240],
    )
    .unwrap();
    ctx.unpack = 8;
    let args = [0x0de1, 0, 0x1908, 2, 2, 0, 0x1908, 0x8033];
    assert_eq!(ctx.upload(args, 0x1000, &mem, None), Some([8, 16]));
    let source = ctx.texture(0).expect("uploaded texture");
    let sampler = offscreen::Sampler {
        texture: &source,
        wrap: [0x812f; 2],
        min: 0x2600,
        mag: 0x2600,
        shock_line: None,
        chromatic: [0.; 2],
        invert_color: [0.; 3],
    };
    let mut surface = Texture {
        size: [2, 2],
        rgba: [0, 0, 255, 255].repeat(4),
    };
    let quad = [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]].map(|pos| {
        wineglass_graphics::scene::Vertex {
            pos,
            uv: pos,
            color: [255; 4],
        }
    });
    offscreen::render(
        &mut surface,
        true,
        &quad,
        Some(sampler),
        Some((0x302, 0x303)),
        None,
        false,
    )
    .unwrap();
    // This target reads bottom row first. Red @ 68, green @ 204 over blue.
    assert_eq!(
        surface.rgba,
        [
            [0, 204, 51, 255],
            [68, 0, 187, 255],
            [68, 0, 187, 255],
            [0, 204, 51, 255]
        ]
        .concat()
    );
}

#[test]
#[ignore = "opt-in synthetic CPU timing; no archives, graphics drivers or user files"]
fn fresh_upload_cpu_profile() {
    use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder};
    use std::{hint::black_box, time::Instant};
    let (w, h) = (1024u32, 1024u32);
    let src: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            [
                (i % 251) as u8,
                (i / 1024 % 251) as u8,
                (i / 4096 % 251) as u8,
                255,
            ]
        })
        .collect();
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&src, w, h, ExtendedColorType::Rgba8)
        .unwrap();
    let mut stage = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for _ in 0..7 {
        let start = Instant::now();
        let data = image::load_from_memory_with_format(black_box(&png), image::ImageFormat::Png)
            .unwrap()
            .into_rgba8()
            .into_raw();
        stage[0].push(start.elapsed().as_micros());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, data.len() as u64);
        let start = Instant::now();
        mem.write_bytes(0x1000, &data).unwrap();
        stage[1].push(start.elapsed().as_micros());
        let start = Instant::now();
        let mut ctx = Context::default();
        assert_eq!(
            ctx.upload(
                [0xde1, 0, 0x1908, w, h, 0, 0x1908, 0x1401],
                0x1000,
                &mem,
                None
            ),
            Some([data.len() as u64; 2])
        );
        stage[2].push(start.elapsed().as_micros());
        assert_eq!(&ctx.texture(0).unwrap().rgba, &src);
        let start = Instant::now();
        let read = mem.read_bytes(0x1000, data.len()).unwrap();
        stage[3].push(start.elapsed().as_micros());
        assert_eq!(black_box(read), src);
    }
    for (name, times) in [
        "decode PNG (memory)",
        "populate paged memory",
        "first RGBA8 upload (CPU staging)",
        "bulk read only (diagnostic)",
    ]
    .iter()
    .zip(stage.iter_mut())
    {
        times.sort_unstable();
        eprintln!("{name}: median {} us; seven samples {times:?}", times[3]);
    }
}

#[test]
fn direct_uploads_expand_defined_channels_and_reject_bad_pairs_transactionally() {
    let mut ctx = Context::default();
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);
    for (format, ty, bytes, expected) in [
        (0x1907, 0x8363, &[0x11, 0x7c][..], [123, 130, 140, 255]),
        (0x1908, 0x8034, &[0x3e, 0xf8][..], [255, 0, 255, 0]),
        (0x1908, 0x8034, &[0x3f, 0xf8][..], [255, 0, 255, 255]),
        (0x1906, 0x1401, &[177][..], [0, 0, 0, 177]),
        (0x1909, 0x1401, &[37][..], [37, 37, 37, 255]),
        (0x190a, 0x1401, &[37, 97][..], [37, 37, 37, 97]),
        (0x80e1, 0x1401, &[7, 90, 25, 55][..], [25, 90, 7, 55]),
    ] {
        mem.write_bytes(0x1000, bytes).unwrap();
        let args = [0xde1, 0, format, 1, 1, 0, format, ty];
        assert_eq!(
            ctx.upload(args, 0x1000, &mem, None),
            Some([bytes.len() as u64, 4])
        );
        assert_eq!(ctx.texture(0).unwrap().rgba, expected);
    }
    let old = ctx.texture(0).unwrap();
    assert!(ctx
        .upload(
            [0xde1, 0, 0x1908, 1, 1, 0, 0x1908, 0x8363],
            0x1000,
            &mem,
            None
        )
        .is_none());
    assert_eq!(ctx.error, 0x502);
    assert!(Arc::ptr_eq(&old, &ctx.texture(0).unwrap()));
    assert!(ctx
        .upload(
            [0xde1, 0, 0x1908, 2, 2, 0, 0x1908, 0x1401],
            0x1ffc,
            &mem,
            None
        )
        .is_none());
    assert!(Arc::ptr_eq(&old, &ctx.texture(0).unwrap()));
}

#[test]
fn contiguous_rgba_avoids_per_row_copies_but_keeps_separately_mapped_rows_valid() {
    let encoding = super::texels::Encoding::Rgba8;
    let input: Vec<u8> = (0..32).collect();
    let mut calls = Vec::new();
    let result = encoding
        .read(2, 4, 4, 0x1000, |addr, n| {
            calls.push((addr, n));
            Some(input[(addr - 0x1000) as usize..(addr - 0x1000) as usize + n].to_vec())
        })
        .unwrap();
    assert_eq!(result, input);
    assert_eq!(calls, [(0x1000, 32)]);
    let result = encoding
        .read(2, 4, 4, 0x1000, |addr, n| {
            (n == 8).then(|| input[(addr - 0x1000) as usize..(addr - 0x1000) as usize + n].to_vec())
        })
        .unwrap();
    assert_eq!(result, input);
    let result = super::texels::Encoding::Rgb565
        .read(3, 2, 8, 0, |_, _| {
            panic!("null allocated storage must not read guest memory")
        })
        .unwrap();
    assert_eq!(result, [0, 0, 0, 255].repeat(6));
}
