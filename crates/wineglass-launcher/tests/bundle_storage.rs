use std::{
    fs,
    time::{SystemTime, UNIX_EPOCH},
};
use wineglass_launcher::materialize_runtime;

#[test]
fn cache_is_build_keyed_idempotent_and_fails_closed_if_tampered() {
    let dir = std::env::temp_dir().join(format!(
        "wineglass-bundle-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    assert!(materialize_runtime(&dir, "../escape", b"fixture").is_err());
    let first = materialize_runtime(&dir, a, b"fake known fixture").unwrap();
    assert_eq!(
        materialize_runtime(&dir, a, b"fake known fixture").unwrap(),
        first
    );
    assert_eq!(fs::read(&first).unwrap(), b"fake known fixture");
    let other = materialize_runtime(&dir, b, b"other known fixture").unwrap();
    assert_ne!(other, first);
    fs::write(&first, b"tampered").unwrap();
    assert!(materialize_runtime(&dir, a, b"fake known fixture").is_err());
    assert_eq!(fs::read(&first).unwrap(), b"tampered");
    fs::remove_file(&first).unwrap();
    fs::remove_dir(first.parent().unwrap()).unwrap();
    fs::remove_file(&other).unwrap();
    fs::remove_dir(other.parent().unwrap()).unwrap();
    fs::remove_dir(dir).unwrap();
}
