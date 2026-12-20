//! NSData file I/O keeps bundle resources read-only and app saves separate.
#[cfg(all(test, windows))]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };
    use wineglass_frameworks::{install_framework_stubs, AppContainer, FrameworkState};
    use wineglass_runtime::{stubs::StubOutcome, GuestMemory, StubRegistry};

    struct Fixture(PathBuf);
    impl Fixture {
        fn create() -> Self {
            let path = std::env::temp_dir()
                .join(format!("wineglass-nsdata-fixture-{}", std::process::id(),));
            fs::create_dir(&path).unwrap();
            fs::create_dir(path.join("Documents")).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            assert_eq!(self.0.parent(), Some(std::env::temp_dir().as_path()));
            assert!(self
                .0
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("wineglass-nsdata-fixture-"));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn session(root: &Path) -> (Arc<Mutex<FrameworkState>>, StubRegistry) {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        state.lock().unwrap().container = Some(AppContainer {
            id: "org.example.storage-fixture".into(),
            root: root.into(),
            files: [("asset.bin".into(), Arc::new(b"bundle resource".to_vec()))]
                .into_iter()
                .collect(),
            hidden: false,
            landscape: false,
        });
        let mut registry = StubRegistry::with_builtins();
        install_framework_stubs(&mut registry, state.clone());
        (state, registry)
    }

    fn guest_string(state: &mut FrameworkState, text: &str) -> u64 {
        let string = state.objc.alloc_object("NSString");
        state.strings.insert(string, text.into());
        string
    }

    fn send(reg: &mut StubRegistry, a: [u64; 4]) -> Option<StubOutcome> {
        reg.dispatch(
            "_objc_msgSend",
            [a[0], a[1], a[2], a[3], 0, 0, 0, 0],
            0,
            0,
            0,
            &mut GuestMemory::new(),
        )
    }

    #[test]
    fn nsdata_atomic_yes_persists_opaque_bytes_across_fresh_guest_frameworks() {
        let f = Fixture::create();
        let data = b"\xff\0small fixture";
        let save = "/home/Documents/test-save.dat";
        {
            let (s, mut r) = session(&f.0);
            let (blob, write, filename, bundle_path) = {
                let mut s = s.lock().unwrap();
                let blob = s.objc.alloc_object("NSData");
                s.data_blobs.insert(blob, data.to_vec());
                (
                    blob,
                    s.objc.intern_selector("writeToFile:atomically:"),
                    guest_string(&mut s, save),
                    guest_string(&mut s, "/app/asset.bin"),
                )
            };
            assert_eq!(
                send(&mut r, [blob, write, filename, 1]),
                Some(StubOutcome::Return(1))
            );
            assert_eq!(
                send(&mut r, [blob, write, bundle_path, 1]),
                Some(StubOutcome::Return(0))
            );
        }
        let (s, mut r) = session(&f.0);
        let (class, read, filename, bundle_path) = {
            let mut s = s.lock().unwrap();
            let class = s
                .objc
                .class_handle("NSData")
                .unwrap_or_else(|| s.objc.register_class("NSData", Some("NSObject"), vec![]));
            (
                class,
                s.objc.intern_selector("dataWithContentsOfFile:"),
                guest_string(&mut s, save),
                guest_string(&mut s, "/app/asset.bin"),
            )
        };
        let Some(StubOutcome::Return(saved)) = send(&mut r, [class, read, filename, 0]) else {
            panic!("no NSData read result");
        };
        let Some(StubOutcome::Return(bundle)) = send(&mut r, [class, read, bundle_path, 0]) else {
            panic!("no bundle read result");
        };
        // Check the reopened object as a real guest consumer sees it, not
        // only through the host-side blob map.
        let bytes = s.lock().unwrap().objc.intern_selector("bytes");
        let mut guest = GuestMemory::new();
        let Some(StubOutcome::Return(view)) = r.dispatch(
            "_objc_msgSend",
            [saved, bytes, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut guest,
        ) else {
            panic!("no NSData bytes result");
        };
        assert_eq!(guest.read_bytes(view, data.len()).unwrap(), data);
        let s = s.lock().unwrap();
        assert_eq!(
            s.data_blobs.get(&saved).map(Vec::as_slice),
            Some(data.as_slice())
        );
        assert_eq!(
            s.data_blobs.get(&bundle).map(Vec::as_slice),
            Some(b"bundle resource".as_slice())
        );
    }
}
