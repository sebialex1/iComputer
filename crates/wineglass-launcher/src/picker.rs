use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PickKind {
    Ipa,
    Folder,
}

type Choice = Result<Option<PathBuf>, String>;

#[derive(Default)]
pub struct Picker {
    pending: Option<(PickKind, mpsc::Receiver<Choice>)>,
}

impl Picker {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn begin(
        &mut self,
        kind: PickKind,
        choose: impl FnOnce() -> Choice + Send + 'static,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        if self.busy() {
            return Err("A file picker is already open.".into());
        }
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("wineglass-file-picker".into())
            .spawn(move || {
                let _ = tx.send(choose());
                wake();
            })
            .map_err(|e| format!("Could not start the file picker: {e}"))?;
        self.pending = Some((kind, rx));
        Ok(())
    }

    pub fn poll(&mut self) -> Option<(PickKind, Choice)> {
        let (kind, rx) = self.pending.as_ref()?;
        let choice = match rx.try_recv() {
            Ok(choice) => choice,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("The file picker closed unexpectedly.".into())
            }
            Err(mpsc::TryRecvError::Empty) => return None,
        };
        let kind = *kind;
        self.pending = None;
        Some((kind, choice))
    }
}

fn local_absolute(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return false;
        };
        let drive = match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) if drive.is_ascii_alphabetic() => {
                drive
            }
            _ => return false,
        };
        if path
            .components()
            .skip(1)
            .any(|p| p.as_os_str().to_string_lossy().contains(':'))
        {
            return false;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDriveTypeW(root: *const u16) -> u32;
        }
        let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
        // Reject remote/mapped drives before any metadata lookup.
        return matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 5 | 6);
    }
    #[cfg(not(windows))]
    true
}

pub fn validate_local_path(kind: PickKind, path: &Path) -> Result<PathBuf, String> {
    if !local_absolute(path) {
        return Err("Choose an absolute path on a local drive.".into());
    }
    if kind == PickKind::Ipa && !crate::is_ipa(path) {
        return Err("Choose a file ending in .ipa.".into());
    }
    // Check only this path and its ancestors, never their contents. An
    // untrusted junction/redirect can resolve onto a remote volume.
    #[cfg(windows)]
    {
        use std::{os::windows::fs::MetadataExt, path::Component};
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err("Use a full path without parent (..) segments.".into());
        }
        let ancestors: Vec<_> = path.ancestors().collect();
        for part in ancestors.into_iter().rev() {
            if part.as_os_str().is_empty() || part.parent().is_none() {
                continue;
            }
            let meta = std::fs::symlink_metadata(part)
                .map_err(|_| "That path does not exist or cannot be opened.".to_string())?;
            if meta.file_attributes() & 0x400 != 0 {
                return Err(
                    "Choose a local path without redirected folders or symbolic links.".into(),
                );
            }
        }
    }
    let path = path
        .canonicalize()
        .map_err(|_| "That path does not exist or cannot be opened.".to_string())?;
    if !local_absolute(&path) {
        return Err("That path does not resolve to a local drive.".into());
    }
    let metadata = path
        .metadata()
        .map_err(|_| "That path does not exist or cannot be opened.".to_string())?;
    let valid = match kind {
        PickKind::Ipa => metadata.is_file() && crate::is_ipa(&path),
        PickKind::Folder => metadata.is_dir(),
    };
    if !valid {
        return Err(match kind {
            PickKind::Ipa => "Choose an existing .ipa file.".into(),
            PickKind::Folder => "Choose an existing folder.".into(),
        });
    }
    Ok(path)
}
