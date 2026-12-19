use anyhow::{ensure, Context, Result};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn ordinary(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // A junction is a reparse point even when reported as a directory.
        meta.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    !meta.file_type().is_symlink()
}

fn directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(
            meta.is_dir() && ordinary(&meta),
            "Unsafe runtime cache directory"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent().filter(|p| p != &path) {
                directory(parent)?;
            }
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            ensure!(
                {
                    let meta = fs::symlink_metadata(path)?;
                    meta.is_dir() && ordinary(&meta)
                },
                "Unsafe runtime cache directory"
            );
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub fn verify_runtime_bytes(path: &Path, payload: &[u8]) -> Result<()> {
    let meta = fs::symlink_metadata(path).context("Bundled runtime executable not found")?;
    ensure!(
        meta.is_file() && ordinary(&meta),
        "The bundled runtime cache is not an ordinary file"
    );
    ensure!(
        meta.len() == payload.len() as u64,
        "The bundled runtime cache does not match this release"
    );
    let mut file = File::open(path)?;
    let mut buffer = [0; 64 * 1024];
    for expected in payload.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..expected.len()])?;
        ensure!(
            &buffer[..expected.len()] == expected,
            "The bundled runtime cache does not match this release"
        );
    }
    ensure!(
        file.read(&mut buffer[..1])? == 0,
        "The bundled runtime cache has trailing bytes"
    );
    Ok(())
}

pub fn materialize_runtime(root: &Path, id: &str, payload: &[u8]) -> Result<PathBuf> {
    ensure!(root.is_absolute(), "The runtime cache must be absolute");
    ensure!(
        id.len() == 64
            && id
                .bytes()
                .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f')),
        "Invalid embedded runtime ID"
    );
    ensure!(!payload.is_empty(), "Missing embedded runtime payload");
    for parent in root.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if !parent.as_os_str().is_empty() {
            directory(parent)?;
        }
    }
    let version = root.join(id);
    directory(&version)?;
    let path = version.join("icomputer.exe");
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            verify_runtime_bytes(&path, payload)?;
            return Ok(path);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let tmp = version.join(format!(
        ".extract-{}-{}.tmp",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    ));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let prepared = file.write_all(payload).and_then(|_| file.sync_all());
    drop(file);
    let installed = prepared.and_then(|_| install_no_replace(&tmp, &path));
    let _ = fs::remove_file(&tmp);
    // If another launcher installed the same build concurrently, accept it
    // only after independent verification. Never overwrite an unexpected file.
    if installed.is_err() && fs::symlink_metadata(&path).is_err() {
        installed?;
    }
    verify_runtime_bytes(&path, payload)?;
    Ok(path)
}

#[cfg(windows)]
fn install_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let src: Vec<u16> = src.as_os_str().encode_wide().chain([0]).collect();
    let dst: Vec<u16> = dst.as_os_str().encode_wide().chain([0]).collect();
    // MOVEFILE_WRITE_THROUGH only; deliberately no REPLACE_EXISTING.
    if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 0x8) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn install_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::hard_link(src, dst)
}
