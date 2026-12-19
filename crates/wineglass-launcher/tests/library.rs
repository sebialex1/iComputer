use std::{fs, io::Write};
use wineglass_launcher::{read_ipa, scan_folder};
use zip::{write::SimpleFileOptions, ZipWriter};

#[test]
fn scans_only_local_ipa_files_and_reads_display_metadata() {
    let dir = std::env::temp_dir().join(format!("wineglass-ipa-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("My file.IPA");
    let mut zip = ZipWriter::new(fs::File::create(&path).unwrap());
    zip.start_file(
        "Payload/Fixture.app/Info.plist",
        SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(
        br#"<plist version="1.0"><dict>
        <key>CFBundleDisplayName</key><string>Fixture App</string>
        <key>CFBundleIdentifier</key><string>org.example.fixture</string>
        <key>CFBundleShortVersionString</key><string>1.2</string><key>CFBundleIconFile</key><string>AppIcon</string>
    </dict></plist>"#,
    )
    .unwrap();
    let mut icon = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut icon, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[20, 40, 60, 255, 90, 120, 160, 128])
            .unwrap();
    }
    zip.start_file(
        "Payload/Fixture.app/AppIcon@2x.png",
        SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(&icon).unwrap();
    zip.finish().unwrap();
    fs::write(dir.join("notes.txt"), "ignored").unwrap();
    assert_eq!(scan_folder(&dir).unwrap(), [path.clone()]);
    let app = read_ipa(&path).unwrap();
    assert_eq!(
        (app.name.as_str(), app.id.as_str(), app.version.as_str()),
        ("Fixture App", "org.example.fixture", "1.2")
    );
    let icon = app
        .icon
        .as_ref()
        .expect("bundled thumbnail decodes without OS fonts");
    assert_eq!((icon.width, icon.height), (2, 1));
    assert_eq!(icon.rgba, [20, 40, 60, 255, 90, 120, 160, 128]);
    drop(app);
    fs::remove_file(path).unwrap();
    fs::remove_file(dir.join("notes.txt")).unwrap();
    fs::remove_dir(dir).unwrap();
}
