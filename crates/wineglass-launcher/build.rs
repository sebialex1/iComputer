use std::{env, fs, io, path::PathBuf};
fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=WINEGLASS_EMBED_RUNTIME");
    if env::var_os("CARGO_FEATURE_BUNDLED_RUNTIME").is_none() {
        return Ok(());
    }
    let input = PathBuf::from(env::var_os("WINEGLASS_EMBED_RUNTIME").ok_or_else(|| {
        io::Error::other(
            "Set WINEGLASS_EMBED_RUNTIME to the absolute path of the built icomputer executable",
        )
    })?);
    if !input.is_absolute() || !input.is_file() {
        return Err(io::Error::other(
            "WINEGLASS_EMBED_RUNTIME is not an absolute file path",
        ));
    }
    let file_size = fs::metadata(&input)?.len();
    if !(128..=256 * 1024 * 1024).contains(&file_size) {
        return Err(io::Error::other("The bundled runtime size is invalid"));
    }
    println!("cargo:rerun-if-changed={}", input.display());
    let bytes = fs::read(input)?;
    if bytes.len() as u64 != file_size {
        return Err(io::Error::other(
            "Runtime changed while building the launcher",
        ));
    }
    let target = env::var("CARGO_CFG_TARGET_OS").expect("Cargo target OS");
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("Cargo target architecture");
    if arch != "x86_64" {
        return Err(io::Error::other(
            "Release packaging currently supports only x86_64",
        ));
    }
    let valid = match target.as_str() {
        "windows" => {
            let at = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
            bytes.starts_with(b"MZ")
                && at.checked_add(6).and_then(|end| bytes.get(at..end)) == Some(b"PE\0\0\x64\x86")
        }
        "linux" => bytes.starts_with(b"\x7fELF\x02\x01") && bytes.get(18..20) == Some(b"\x3e\x00"),
        _ => false,
    };
    if !valid {
        return Err(io::Error::other(
            "The bundled runtime is not an executable for the target OS/architecture",
        ));
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let id = blake3::hash(&bytes).to_hex().to_string();
    fs::write(out.join("runtime-id.txt"), id)?;
    if target == "windows" {
        fs::write(out.join("icomputer.exe"), bytes)?;
    }
    Ok(())
}
