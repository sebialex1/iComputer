use std::{fs, path::PathBuf, sync::mpsc, time::Duration};
use wineglass_launcher::{validate_local_path, PickKind, Picker};

#[test]
fn pending_picker_does_not_block_and_returns_only_one_result() {
    let (release, wait) = mpsc::channel::<()>();
    let (done, completion) = mpsc::channel::<()>();
    let mut picker = Picker::default();
    picker
        .begin(
            PickKind::Ipa,
            move || {
                wait.recv().unwrap();
                Ok(Some(PathBuf::from("chosen.ipa")))
            },
            move || {
                done.send(()).unwrap();
            },
        )
        .unwrap();
    // The launcher can poll and repaint while the external dialog waits.
    assert!(picker.busy());
    assert!(picker.poll().is_none());
    assert!(picker
        .begin(PickKind::Folder, || panic!("duplicate picker"), || {})
        .is_err());
    release.send(()).unwrap();
    completion.recv_timeout(Duration::from_secs(2)).unwrap();
    let (kind, picked) = picker.poll().unwrap();
    assert_eq!(kind, PickKind::Ipa);
    assert_eq!(picked.unwrap(), Some(PathBuf::from("chosen.ipa")));
    assert!(!picker.busy());
    assert!(picker.poll().is_none());
}

#[test]
fn paste_accepts_only_an_existing_absolute_local_ipa() {
    let dir = std::env::temp_dir().join(format!("wineglass-path-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let ipa = dir.join("My App.IPA");
    fs::write(&ipa, b"fixture metadata never read by path validation").unwrap();
    assert_eq!(
        validate_local_path(PickKind::Ipa, &ipa).unwrap(),
        ipa.canonicalize().unwrap()
    );
    assert!(validate_local_path(PickKind::Ipa, &dir).is_err());
    assert!(validate_local_path(PickKind::Ipa, &dir.join("missing.ipa")).is_err());
    assert!(validate_local_path(PickKind::Ipa, &PathBuf::from("relative.ipa")).is_err());
    assert!(validate_local_path(PickKind::Ipa, &PathBuf::from(r"\\server\share\app.ipa")).is_err());
    fs::remove_file(ipa).unwrap();
    fs::remove_dir(dir).unwrap();
}
