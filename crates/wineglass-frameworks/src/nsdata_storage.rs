//! NSData file I/O keeps bundle resources read-only and app saves separate.
use crate::AppContainer;
use wineglass_host::app_storage;

pub(super) fn read(container: &AppContainer, path: &str) -> Option<Vec<u8>> {
    if let Some(resource) = path.strip_prefix("/app/") {
        return container
            .files
            .get(resource)
            .map(|bytes| bytes.as_ref().clone());
    }
    if app_storage::is_scoped_path(path) {
        // A validation failure must not fall through to a weaker read.
        let result = app_storage::read(&container.root, path);
        if storage_trace_enabled() {
            let status = match &result {
                Ok(_) => "hit",
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => "missing",
                Err(_) => "refused",
            };
            eprintln!("[wineglass:storage] NSData read result={status}");
        }
        return result.ok();
    }
    // Preserve the existing behavior for other virtual paths; this change
    // doesn't broaden what temp/cache/bundle operations can open.
    std::fs::read(container.file(path)?).ok()
}

pub(super) fn write(container: &AppContainer, path: &str, data: &[u8], atomic: bool) -> bool {
    if app_storage::is_scoped_path(path) {
        // An atomic complete replacement also satisfies the non-atomic method
        // contract, without reopening or truncating a linked destination.
        let result = app_storage::atomic_write(&container.root, path, data);
        if storage_trace_enabled() {
            eprintln!(
                "[wineglass:storage] NSData save result={} requested_atomic={atomic}",
                if result.is_ok() {
                    "committed"
                } else {
                    "refused"
                }
            );
        }
        return result.is_ok();
    }
    // Support for atomic writes is never delegated to the older path mapping.
    // Leave the pre-existing non-atomic behavior outside approved roots alone.
    !atomic
        && container
            .file(path)
            .is_some_and(|p| std::fs::write(p, data).is_ok())
}

fn storage_trace_enabled() -> bool {
    std::env::var_os("WINEGLASS_STORAGE_TRACE").as_deref() == Some(std::ffi::OsStr::new("1"))
}
