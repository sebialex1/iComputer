//! Exporting a guest app's save data as a real archive.
//!
//! The launcher could show a bundle's container contents but had no way to get them
//! out: per-app data was an explicit stub that only wrote a log line. This module is
//! the export side, and it is real work rather than a control that pretends: it walks
//! the guest container, decides what belongs in a save-data archive the way Apple
//! documents backups, writes a valid ZIP file, and reports exactly what went in and
//! what was left out.
//!
//! What Apple documents, and what this follows:
//!
//!   * A data container holds `Documents`, `Library` and `tmp`; the `tmp` and
//!     `Library/Caches` directories hold purgeable data and are excluded from backups
//!     by the system, while everything else in `Library` is included.
//!   * Files can be opted out of backup with `NSURLIsExcludedFromBackupKey`. That is a
//!     per-URL resource value; this port stores containers on Android storage, which
//!     has no such attribute, so it cannot honour the flag and does not claim to.
//!
//! So an export has two honest scopes: [`Scope::SaveData`], the backup-eligible set
//! (`Documents` plus `Library` minus `Caches`), and [`Scope::Everything`], the whole
//! container for a user who wants the cache and temporary files too. The difference is
//! visible in the archive, and the manifest says which scope produced it.
//!
//! The archive is written by hand as a stored (uncompressed) ZIP. Reasons, in order:
//! stored entries need no deflate implementation, so the writer is a few hundred lines
//! of local-header/central-directory bookkeeping instead of a compression dependency in
//! the middle of the export path; the output is deterministic, which makes it testable
//! byte for byte; and every platform can read it. The cost is size: a stored archive is
//! larger than a deflated one. Save data is typically small, and the alternative — a
//! deflated archive whose correctness this desktop cannot verify without the Android
//! build — would trade measured correctness for bytes. The total-size limit keeps the
//! archive below the ZIP64 threshold, because ZIP64 structures are not written here; a
//! container larger than that is refused with a named error rather than truncated.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

/// Most entries one archive may contain. A save-data export is not a bulk file dump;
/// this bounds the walk and keeps the central directory small.
pub const MAX_ENTRIES: usize = 20_000;

/// Largest total uncompressed size accepted, in bytes. Below the ZIP64 limit so the
/// writer never has to emit ZIP64 structures, and large enough for real save data.
pub const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Deepest directory nesting walked. A container is shallow by construction, so a
/// deeper tree means something is wrong (or hostile) and the walk stops growing.
pub const MAX_DEPTH: usize = 32;

/// Fixed MS-DOS timestamp stored in every entry: 1980-01-01 00:00:00, the earliest
/// value the format can represent. A fixed stamp makes the archive a pure function of
/// its contents, which is what lets a test compare two exports byte for byte. It is not
/// a lie about when the export happened: the archive is not a record of modification
/// times, and the manifest carries the export itself.
const DOS_TIME: u16 = 0;
const DOS_DATE: u16 = 0x0021;

/// Which part of a container an export covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Backup-eligible data: `Documents` plus `Library` without `Library/Caches`.
    /// This is what Apple's backup would carry.
    SaveData,
    /// The whole container, including `tmp` and `Library/Caches`.
    Everything,
}

impl Scope {
    /// Whether a container-relative directory is excluded from this scope.
    ///
    /// Matching is on the exact relative path, so a guest app that happens to have its
    /// own `Documents/tmp` keeps it: only the container's top-level `tmp` and
    /// `Library/Caches` are purgeable.
    pub fn excludes(self, relative: &str) -> bool {
        match self {
            Scope::SaveData => relative == "tmp" || relative == "Library/Caches",
            Scope::Everything => false,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Scope::SaveData => "save data",
            Scope::Everything => "all data",
        }
    }
}

/// Why an export did not produce an archive.
#[derive(Debug)]
pub enum ExportError {
    /// The container directory does not exist or is not a directory.
    NoContainer(PathBuf),
    /// More files than [`MAX_ENTRIES`].
    TooManyEntries { limit: usize },
    /// More bytes than [`MAX_TOTAL_BYTES`].
    TooLarge { limit: u64 },
    /// A file changed size while it was being exported, so its checksum would not match
    /// what was written. Refusing is the only honest answer: the archive cannot be
    /// repaired after the fact without rewriting it.
    ChangedDuringExport(PathBuf),
    Io(io::Error),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportError::NoContainer(path) => {
                write!(f, "no per-app data container at {}", path.display())
            }
            ExportError::TooManyEntries { limit } => {
                write!(f, "more than {limit} files to export")
            }
            ExportError::TooLarge { limit } => {
                write!(f, "export would exceed {limit} bytes")
            }
            ExportError::ChangedDuringExport(path) => {
                write!(f, "{} changed while being exported", path.display())
            }
            ExportError::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ExportError {}

impl From<io::Error> for ExportError {
    fn from(error: io::Error) -> Self {
        ExportError::Io(error)
    }
}

/// What an export produced, for the launcher to show on the share sheet line and for a
/// test to check without reopening the archive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub scope: Option<Scope>,
    /// Number of files written into the archive.
    pub entries: usize,
    /// Total uncompressed bytes written.
    pub bytes: u64,
    /// Directory entries written, one per non-empty directory that contained files.
    pub directories: usize,
    /// Symlinks encountered and skipped. They are never followed: following one would
    /// let a container reach outside itself, and a link loop would never end.
    pub skipped_links: usize,
    /// Entries skipped because their name could not be used safely in an archive
    /// (non-UTF-8, a `..` component, a backslash or a control character).
    pub skipped_names: usize,
    /// Top-level directories skipped because the scope excludes them.
    pub skipped_excluded: usize,
}

impl Manifest {
    /// One line the launcher can show, or `None` when nothing was written.
    pub fn summary(&self) -> Option<String> {
        if self.entries == 0 {
            return None;
        }
        let scope = self.scope.map(Scope::label).unwrap_or("data");
        let mut line = format!(
            "Exported {} file{} ({}) of {scope}",
            self.entries,
            if self.entries == 1 { "" } else { "s" },
            human_bytes(self.bytes)
        );
        let mut skipped = Vec::new();
        if self.skipped_links > 0 {
            skipped.push(format!("{} link(s)", self.skipped_links));
        }
        if self.skipped_names > 0 {
            skipped.push(format!("{} unusable name(s)", self.skipped_names));
        }
        if !skipped.is_empty() {
            line.push_str(&format!(", skipped {}", skipped.join(" and ")));
        }
        Some(line)
    }
}

/// Byte count in the units the launcher shows.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// One file selected for the archive.
struct Entry {
    /// Path inside the archive, `/`-separated.
    name: String,
    source: PathBuf,
    size: u64,
}

/// Decides the archive name for a container-relative path, or `None` when the name
/// cannot be represented safely.
///
/// The rules mirror the bundle loader's entry checks: no backslash or colon, no NUL or
/// other control character, no empty, `.` or `..` component. An archive entry that
/// escapes its own directory would write outside the extraction root on the machine
/// that opens it, so the check happens here rather than at extraction time.
fn safe_name(relative: &str) -> Option<String> {
    if relative.is_empty() || relative.len() > 4096 {
        return None;
    }
    if relative.contains(['\\', ':', '\0']) {
        return None;
    }
    if relative.chars().any(|c| c.is_control() && c != '\t') {
        return None;
    }
    if relative
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    Some(relative.to_owned())
}

/// Walks `root` and collects the files this scope covers.
///
/// Directories are visited in sorted order so the archive is deterministic. Symlinks
/// and special files are skipped and counted, never followed. The caps are enforced
/// during the walk, so a container that is too large fails before any bytes are written.
fn collect(
    root: &Path,
    scope: Scope,
    max_entries: usize,
    max_bytes: u64,
) -> Result<(Vec<Entry>, Manifest), ExportError> {
    if !root.is_dir() {
        return Err(ExportError::NoContainer(root.to_owned()));
    }
    let mut manifest = Manifest {
        scope: Some(scope),
        ..Manifest::default()
    };
    let mut entries = Vec::new();
    let mut total = 0u64;
    // (absolute directory, container-relative prefix, depth)
    let mut pending: Vec<(PathBuf, String, usize)> = vec![(root.to_owned(), String::new(), 0)];

    while let Some((dir, prefix, depth)) = pending.pop() {
        let mut children: Vec<_> = fs::read_dir(&dir)?.collect::<io::Result<Vec<_>>>()?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let name = child.file_name();
            let Some(component) = name.to_str() else {
                manifest.skipped_names += 1;
                continue;
            };
            let relative = if prefix.is_empty() {
                component.to_owned()
            } else {
                format!("{prefix}/{component}")
            };
            let ty = child.file_type()?;
            if ty.is_dir() {
                if depth + 1 > MAX_DEPTH {
                    continue;
                }
                if scope.excludes(&relative) {
                    manifest.skipped_excluded += 1;
                    continue;
                }
                pending.push((child.path(), relative, depth + 1));
                continue;
            }
            if ty.is_symlink() || !ty.is_file() {
                // A symlink is data we cannot represent honestly: storing the link
                // target could point anywhere, and storing the target's bytes would
                // silently copy a file the container does not own.
                manifest.skipped_links += 1;
                continue;
            }
            let Some(archive_name) = safe_name(&relative) else {
                manifest.skipped_names += 1;
                continue;
            };
            let size = child.metadata()?.len();
            total = total.saturating_add(size);
            if total > max_bytes {
                return Err(ExportError::TooLarge { limit: max_bytes });
            }
            if entries.len() + 1 > max_entries {
                return Err(ExportError::TooManyEntries { limit: max_entries });
            }
            entries.push(Entry {
                name: archive_name,
                source: child.path(),
                size,
            });
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    manifest.entries = entries.len();
    manifest.bytes = total;
    Ok((entries, manifest))
}

/// CRC-32 (IEEE 802.3), the checksum a ZIP reader verifies. Table-driven; the table is
/// built at compile time so there is no lazy initialisation in the export path.
const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut value = i as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                0xEDB8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[i] = value;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

fn crc32(chunks: &[&[u8]]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for chunk in chunks {
        for &byte in *chunk {
            crc = CRC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
        }
    }
    !crc
}

/// Incremental CRC over a file, reading in bounded chunks so a large file costs a fixed
/// buffer rather than its own size in memory.
fn file_crc(path: &Path, expected: u64) -> io::Result<(u32, u64)> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut crc = 0xFFFF_FFFFu32;
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        for &byte in &buffer[..n] {
            crc = CRC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
        }
        if total > expected {
            // Already longer than the first measurement; stop early and let the caller
            // report the mismatch instead of reading a growing file forever.
            break;
        }
    }
    Ok((!crc, total))
}

fn put_u16(out: &mut impl Write, value: u16) -> io::Result<()> {
    out.write_all(&value.to_le_bytes())
}

fn put_u32(out: &mut impl Write, value: u32) -> io::Result<()> {
    out.write_all(&value.to_le_bytes())
}

/// What the central directory records for one written entry.
struct Written {
    name: Vec<u8>,
    crc: u32,
    size: u32,
    offset: u32,
}

/// Writes one stored entry and its local header, returning what the central directory
/// needs. Two passes over the source: the first measures and checksums, the second
/// copies. The alternative — buffering the file — would cost its size in memory.
fn write_entry(
    out: &mut impl Write,
    entry: &Entry,
    offset: u32,
) -> Result<Written, ExportError> {
    let (crc, measured) = file_crc(&entry.source, entry.size)?;
    if measured != entry.size {
        return Err(ExportError::ChangedDuringExport(entry.source.clone()));
    }
    let size = u32::try_from(entry.size).map_err(|_| ExportError::TooLarge {
        limit: MAX_TOTAL_BYTES,
    })?;
    let name = entry.name.as_bytes().to_vec();
    let name_len = u16::try_from(name.len()).map_err(|_| ExportError::TooLarge {
        limit: MAX_TOTAL_BYTES,
    })?;
    // Local file header: signature, version 2.0, UTF-8 name flag, stored, fixed
    // timestamp, checksum and sizes known up front, then the name and the data.
    put_u32(out, 0x0403_4b50)?;
    put_u16(out, 20)?;
    put_u16(out, 0x0800)?;
    put_u16(out, 0)?;
    put_u16(out, DOS_TIME)?;
    put_u16(out, DOS_DATE)?;
    put_u32(out, crc)?;
    put_u32(out, size)?;
    put_u32(out, size)?;
    put_u16(out, name_len)?;
    put_u16(out, 0)?;
    out.write_all(&name)?;
    let mut file = File::open(&entry.source)?;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut copied = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        out.write_all(&buffer[..n])?;
        copied += n as u64;
        if copied > entry.size {
            return Err(ExportError::ChangedDuringExport(entry.source.clone()));
        }
    }
    if copied != entry.size {
        return Err(ExportError::ChangedDuringExport(entry.source.clone()));
    }
    Ok(Written {
        name,
        crc,
        size,
        offset,
    })
}

fn write_central(
    out: &mut impl Write,
    written: &[Written],
    directory_offset: u32,
) -> io::Result<()> {
    for entry in written {
        put_u32(out, 0x0201_4b50)?;
        put_u16(out, 20)?;
        put_u16(out, 20)?;
        put_u16(out, 0x0800)?;
        put_u16(out, 0)?;
        put_u16(out, DOS_TIME)?;
        put_u16(out, DOS_DATE)?;
        put_u32(out, entry.crc)?;
        put_u32(out, entry.size)?;
        put_u32(out, entry.size)?;
        put_u16(out, entry.name.len() as u16)?;
        put_u16(out, 0)?;
        put_u16(out, 0)?;
        put_u16(out, 0)?;
        put_u16(out, 0)?;
        put_u32(out, 0)?;
        put_u32(out, entry.offset)?;
        out.write_all(&entry.name)?;
    }
    let count = written.len() as u16;
    let size = written
        .iter()
        .map(|e| 46 + e.name.len())
        .sum::<usize>() as u32;
    put_u32(out, 0x0605_4b50)?;
    put_u16(out, 0)?;
    put_u16(out, 0)?;
    put_u16(out, count)?;
    put_u16(out, count)?;
    put_u32(out, size)?;
    put_u32(out, directory_offset)?;
    put_u16(out, 0)
}

/// Exports a container to `destination` as a ZIP archive.
///
/// The archive is built beside the destination and renamed into place, so a failure or
/// a process kill leaves either the previous file or no file, never a half-written one.
/// Directory entries are not stored: the archive contains files only, and every reader
/// creates the directories their names imply.
pub fn export(
    container: &Path,
    destination: &Path,
    scope: Scope,
) -> Result<Manifest, ExportError> {
    export_with(container, destination, scope, MAX_ENTRIES, MAX_TOTAL_BYTES)
}

/// [`export`] with explicit caps, for tests and for a caller that wants a tighter bound.
pub fn export_with(
    container: &Path,
    destination: &Path,
    scope: Scope,
    max_entries: usize,
    max_bytes: u64,
) -> Result<Manifest, ExportError> {
    let (entries, mut manifest) = collect(container, scope, max_entries, max_bytes)?;
    let mut partial = destination.as_os_str().to_owned();
    partial.push(".part");
    let partial = PathBuf::from(partial);
    let result = write_archive(&partial, &entries);
    match result {
        Ok(written) => {
            fs::rename(&partial, destination)?;
            manifest.directories = written;
            Ok(manifest)
        }
        Err(error) => {
            // Remove the partial archive so a failed export does not leave a file the
            // user might mistake for their data.
            let _ = fs::remove_file(&partial);
            Err(error)
        }
    }
}

/// Writes the archive body. Returns the number of distinct parent directories the
/// entries live in, which the manifest reports as the archive's shape.
fn write_archive(path: &Path, entries: &[Entry]) -> Result<usize, ExportError> {
    let file = File::create(path)?;
    let mut out = BufWriter::new(file);
    let mut written = Vec::with_capacity(entries.len());
    let mut offset = 0u32;
    for entry in entries {
        let record = write_entry(&mut out, entry, offset)?;
        offset = offset
            .checked_add(30 + record.name.len() as u32 + record.size)
            .ok_or(ExportError::TooLarge {
                limit: MAX_TOTAL_BYTES,
            })?;
        written.push(record);
    }
    write_central(&mut out, &written, offset)?;
    out.flush()?;
    let mut parents = BTreeSet::new();
    for entry in entries {
        if let Some((parent, _)) = entry.name.rsplit_once('/') {
            parents.insert(parent.to_owned());
        }
    }
    Ok(parents.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let base = std::env::temp_dir().join(format!(
                "wg-save-export-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(&base).unwrap();
            TempDir(base)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn container(root: &Path) {
        for dir in ["Documents", "Library/Preferences", "Library/Caches", "tmp"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("Documents/save.dat"), b"progress=42").unwrap();
        fs::write(root.join("Documents/notes.txt"), b"hello").unwrap();
        fs::write(root.join("Library/Preferences/com.example.plist"), b"<plist/>").unwrap();
        fs::write(root.join("Library/Caches/blob.bin"), vec![7u8; 4096]).unwrap();
        fs::write(root.join("tmp/scratch.tmp"), b"temporary").unwrap();
    }

    #[test]
    fn save_data_scope_excludes_purgeable_directories() {
        let dir = TempDir::new("scope-save");
        let root = dir.path().join("container");
        container(&root);
        let dest = dir.path().join("out.zip");
        let manifest = export(&root, &dest, Scope::SaveData).unwrap();
        assert_eq!(manifest.entries, 3, "Documents x2 plus Preferences");
        assert_eq!(manifest.bytes, 11 + 5 + 8, "progress=42, hello, <plist/>");
        assert_eq!(manifest.skipped_excluded, 2, "tmp and Library/Caches");
        assert_eq!(manifest.scope, Some(Scope::SaveData));
        assert_eq!(manifest.directories, 2);
        let bytes = fs::read(&dest).unwrap();
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        // The excluded names must not appear anywhere in the archive.
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("blob.bin"));
        assert!(!text.contains("scratch.tmp"));
        assert!(!text.contains("com.example.plist") == false);
    }

    #[test]
    fn everything_scope_keeps_cache_and_temp() {
        let dir = TempDir::new("scope-all");
        let root = dir.path().join("container");
        container(&root);
        let dest = dir.path().join("out.zip");
        let manifest = export(&root, &dest, Scope::Everything).unwrap();
        assert_eq!(manifest.entries, 5);
        assert_eq!(manifest.skipped_excluded, 0);
        assert_eq!(manifest.bytes, 11 + 5 + 8 + 4096 + 9);
        let archive = fs::read(&dest).unwrap();
        let text = String::from_utf8_lossy(&archive);
        for name in ["save.dat", "notes.txt", "com.example.plist", "blob.bin", "scratch.tmp"] {
            assert!(text.contains(name), "{name} should be in the archive");
        }
    }

    #[test]
    fn symlinks_are_skipped_and_never_followed() {
        let dir = TempDir::new("symlink");
        let root = dir.path().join("container");
        container(&root);
        let outside = dir.path().join("outside-secret");
        fs::write(&outside, b"must not be exported").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("Documents/link")).unwrap();
        let dest = dir.path().join("out.zip");
        let manifest = export(&root, &dest, Scope::SaveData).unwrap();
        assert_eq!(manifest.skipped_links, 1);
        assert_eq!(manifest.entries, 3, "the link is not one of them");
        let archive = fs::read(&dest).unwrap();
        let text = String::from_utf8_lossy(&archive);
        assert!(!text.contains("must not be exported"));
        assert!(!text.contains("Documents/link"));
    }

    #[test]
    fn a_missing_container_is_an_error_naming_the_path() {
        let dir = TempDir::new("missing");
        let root = dir.path().join("nope");
        let error = export(&root, &dir.path().join("out.zip"), Scope::SaveData).unwrap_err();
        match error {
            ExportError::NoContainer(path) => assert_eq!(path, root),
            other => panic!("wrong error: {other:?}"),
        }
        assert!(!dir.path().join("out.zip").exists());
    }

    #[test]
    fn an_empty_container_still_produces_a_valid_empty_archive() {
        let dir = TempDir::new("empty");
        let root = dir.path().join("container");
        for sub in ["Documents", "Library", "tmp"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        let dest = dir.path().join("out.zip");
        let manifest = export(&root, &dest, Scope::SaveData).unwrap();
        assert_eq!(manifest.entries, 0);
        assert_eq!(manifest.bytes, 0);
        assert_eq!(manifest.summary(), None, "nothing to announce");
        // An empty archive is its end-of-central-directory record and nothing else.
        let bytes = fs::read(&dest).unwrap();
        assert_eq!(bytes.len(), 22);
        assert_eq!(&bytes[..4], b"PK\x05\x06");
        assert_eq!(&bytes[20..22], &[0, 0], "zero comment length");
    }

    #[test]
    fn caps_fail_the_export_and_leave_no_file_behind() {
        let dir = TempDir::new("caps");
        let root = dir.path().join("container");
        container(&root);
        let dest = dir.path().join("out.zip");
        let error = export_with(&root, &dest, Scope::SaveData, 2, MAX_TOTAL_BYTES).unwrap_err();
        assert!(matches!(error, ExportError::TooManyEntries { limit: 2 }));
        assert!(!dest.exists());
        assert!(!dir.path().join("out.zip.part").exists());

        let error = export_with(&root, &dest, Scope::SaveData, MAX_ENTRIES, 10).unwrap_err();
        assert!(matches!(error, ExportError::TooLarge { limit: 10 }));
        assert!(!dest.exists());
        assert!(!dir.path().join("out.zip.part").exists());
    }

    #[test]
    fn an_existing_archive_is_replaced_atomically() {
        let dir = TempDir::new("replace");
        let root = dir.path().join("container");
        container(&root);
        let dest = dir.path().join("out.zip");
        fs::write(&dest, b"stale").unwrap();
        export(&root, &dest, Scope::SaveData).unwrap();
        let bytes = fs::read(&dest).unwrap();
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        assert_ne!(bytes, b"stale");
        assert!(!dir.path().join("out.zip.part").exists(), "no partial file kept");
    }

    #[test]
    fn unsafe_names_are_skipped_and_counted() {
        let dir = TempDir::new("names");
        let root = dir.path().join("container");
        fs::create_dir_all(root.join("Documents")).unwrap();
        fs::write(root.join("Documents/ok.txt"), b"ok").unwrap();
        // A colon and a backslash are legal in an Android file name and illegal in an
        // archive entry, so they must be refused rather than written.
        fs::write(root.join("Documents/bad:name.txt"), b"no").unwrap();
        fs::write(root.join("Documents/bad\\name.txt"), b"no").unwrap();
        let dest = dir.path().join("out.zip");
        let manifest = export(&root, &dest, Scope::SaveData).unwrap();
        assert_eq!(manifest.skipped_names, 2);
        assert_eq!(manifest.entries, 1);
        assert!(manifest.summary().unwrap().contains("2 unusable name(s)"));
    }

    #[test]
    fn the_archive_is_deterministic_and_checksums_are_correct() {
        let dir = TempDir::new("determinism");
        let root = dir.path().join("container");
        container(&root);
        let first = dir.path().join("a.zip");
        let second = dir.path().join("b.zip");
        export(&root, &first, Scope::SaveData).unwrap();
        export(&root, &second, Scope::SaveData).unwrap();
        assert_eq!(fs::read(&first).unwrap(), fs::read(&second).unwrap());

        // The stored checksum of "hello" is the well-known IEEE CRC-32 of those bytes.
        assert_eq!(crc32(&[b"hello"]), 0x3610_a686);
        assert_eq!(crc32(&[b"123456789"]), 0xCBF4_3926);
        assert_eq!(crc32(&[b""]), 0);
    }

    #[test]
    fn human_bytes_reads_like_the_launcher_line() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn a_file_that_grows_during_export_is_refused() {
        let dir = TempDir::new("grow");
        let root = dir.path().join("container");
        fs::create_dir_all(root.join("Documents")).unwrap();
        let file = root.join("Documents/grows.bin");
        fs::write(&file, b"first").unwrap();
        // Collect once, then grow the file behind the collected entry, exactly what a
        // guest writing to its container while the user exports would do.
        let (entries, _) = collect(&root, Scope::SaveData, MAX_ENTRIES, MAX_TOTAL_BYTES).unwrap();
        fs::write(&file, b"first and then a lot more").unwrap();
        let dest = dir.path().join("out.zip");
        let error = write_archive(&dest, &entries).unwrap_err();
        assert!(matches!(error, ExportError::ChangedDuringExport(_)), "{error:?}");
    }

    #[test]
    fn summary_names_the_scope_and_the_size() {
        let dir = TempDir::new("summary");
        let root = dir.path().join("container");
        container(&root);
        let dest = dir.path().join("out.zip");
        let manifest = export(&root, &dest, Scope::SaveData).unwrap();
        let line = manifest.summary().unwrap();
        assert!(line.starts_with("Exported 3 files (24 B) of save data"), "{line}");
    }

    #[test]
    fn scoped_exclusion_matches_only_the_container_level() {
        assert!(Scope::SaveData.excludes("tmp"));
        assert!(Scope::SaveData.excludes("Library/Caches"));
        assert!(!Scope::SaveData.excludes("Documents/tmp"));
        assert!(!Scope::SaveData.excludes("Library/Preferences"));
        assert!(!Scope::SaveData.excludes("tmpfiles"));
        for path in ["tmp", "Library/Caches", "Documents/tmp"] {
            assert!(!Scope::Everything.excludes(path));
        }
    }

    #[test]
    fn entries_can_be_read_back_out_of_the_archive() {
        // A minimal reader for the local headers this writer emits: enough to prove the
        // payload and name are where the format says they are.
        let dir = TempDir::new("readback");
        let root = dir.path().join("container");
        container(&root);
        let dest = dir.path().join("out.zip");
        export(&root, &dest, Scope::SaveData).unwrap();
        let bytes = fs::read(&dest).unwrap();
        let mut pos = 0usize;
        let mut found: Vec<(String, Vec<u8>)> = Vec::new();
        while bytes[pos..pos + 4] == [0x50, 0x4b, 0x03, 0x04] {
            let name_len = u16::from_le_bytes([bytes[pos + 26], bytes[pos + 27]]) as usize;
            let extra = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
            let size = u32::from_le_bytes([
                bytes[pos + 18],
                bytes[pos + 19],
                bytes[pos + 20],
                bytes[pos + 21],
            ]) as usize;
            let crc = u32::from_le_bytes([
                bytes[pos + 14],
                bytes[pos + 15],
                bytes[pos + 16],
                bytes[pos + 17],
            ]);
            let name = String::from_utf8(bytes[pos + 30..pos + 30 + name_len].to_vec()).unwrap();
            let data = bytes[pos + 30 + name_len + extra..pos + 30 + name_len + extra + size].to_vec();
            assert_eq!(crc32(&[&data]), crc, "stored checksum must match the payload");
            found.push((name, data));
            pos += 30 + name_len + extra + size;
        }
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].0, "Documents/notes.txt");
        assert_eq!(found[0].1, b"hello");
        assert_eq!(found[1].0, "Documents/save.dat");
        assert_eq!(found[1].1, b"progress=42");
        assert_eq!(found[2].0, "Library/Preferences/com.example.plist");
        assert_eq!(found[2].1, b"<plist/>");
        assert_eq!(&bytes[pos..pos + 4], b"PK\x01\x02", "central directory follows");
        // Reading the archive back also proves no byte was written past its end.
        let mut tail = Vec::new();
        File::open(&dest).unwrap().read_to_end(&mut tail).unwrap();
        assert_eq!(tail, bytes);
    }
}
