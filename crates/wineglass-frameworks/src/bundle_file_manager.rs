//! Read-only NSFileManager queries over the guest's bundled virtual filesystem.
use super::{AppContainer, FrameworkState, GuestMemory, StubOutcome};
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::stubs::StubArgs;

#[derive(Debug, Clone, Default)]
pub(super) struct BundleFileManager {
    default_manager: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Entry {
    File,
    Directory,
}

const CLASS: &str = "NSFileManager";
const MAX_PATH: usize = 4096;

fn normalize_relative(path: &str) -> Option<(String, bool)> {
    if path.len() > MAX_PATH || path.starts_with('/') || path.contains(['\\', ':', '\0']) {
        return None;
    }
    let wants_directory = path.ends_with('/') || path.ends_with("/.");
    let mut relative = String::new();
    for component in path.split('/') {
        match component {
            "" | "." => continue,
            ".." => return None,
            _ => {}
        }
        if !relative.is_empty() {
            relative.push('/');
        }
        relative.push_str(component);
    }
    Some((relative, wants_directory))
}

// This lookup never uses AppContainer::root, std::path host conventions,
// or the host filesystem. A bundle only has directories implied by its keys.
fn entry(container: &AppContainer, path: &str) -> Option<Entry> {
    if path.is_empty() || path.len() > MAX_PATH {
        return None;
    }
    if path == "/app" {
        return Some(Entry::Directory);
    }
    // A repeated slash inside this mount is harmless, while an absolute
    // path without the exact mount prefix is rejected by the normalizer.
    let raw = path
        .strip_prefix("/app/")
        .map_or(path, |body| body.trim_start_matches('/'));
    let (mut relative, wants_directory) = normalize_relative(raw)?;
    if relative.is_empty() {
        return Some(Entry::Directory);
    }
    if !wants_directory && container.files.contains_key(&relative) {
        return Some(Entry::File);
    }
    relative.push('/');
    container
        .files
        .range(relative.clone()..)
        .next()
        .and_then(|(key, _)| key.starts_with(&relative).then_some(Entry::Directory))
}
pub(super) fn class_message(
    manager: &mut BundleFileManager,
    objc: &mut ObjcRuntime,
    class: &str,
    selector: &str,
) -> Option<StubOutcome> {
    if class != CLASS || selector != "defaultManager" {
        return None;
    }
    let handle = *manager
        .default_manager
        .get_or_insert_with(|| objc.alloc_object(CLASS));
    Some(StubOutcome::Return(handle))
}

pub(super) fn path_string<'a>(
    g: &'a FrameworkState,
    a: &StubArgs,
    mem: &GuestMemory,
    object: u64,
) -> Option<std::borrow::Cow<'a, str>> {
    if object == 0 {
        return None;
    }
    if let Some(path) = g.get_string(object) {
        return Some(std::borrow::Cow::Borrowed(path));
    }
    // Read the guest Constant CFString/NSString layout only with its known
    // loader-resolved class, not by treating arbitrary pointers as NSStrings.
    let isa = super::mask48(mem.read_u64(object).ok()?);
    if a.addr_names.get(&isa)?.trim_start_matches('_') != "CFConstantStringClassReference" {
        return None;
    }
    let ptr = super::mask48(mem.read_u64(object.checked_add(16)?).ok()?);
    let len = mem.read_u64(object.checked_add(24)?).ok()?;
    if ptr == 0 || !(1..=MAX_PATH as u64).contains(&len) {
        return None;
    }
    String::from_utf8(mem.read_bytes(ptr, len as usize).ok()?)
        .ok()
        .map(std::borrow::Cow::Owned)
}

pub(super) fn instance_message(
    g: &FrameworkState,
    receiver: u64,
    selector: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if !matches!(
        selector,
        "fileExistsAtPath:" | "fileExistsAtPath:isDirectory:" | "isReadableFileAtPath:"
    ) || !g
        .objc
        .object_class(receiver)
        .is_some_and(|class| class == CLASS || g.objc.is_subclass_of(class, CLASS))
    {
        return None;
    }
    let node = g.container.as_ref().and_then(|container| {
        path_string(g, a, mem, a.args[2]).and_then(|path| entry(container, &path))
    });
    let Some(node) = node else {
        // Foundation leaves isDirectory undefined when the path is missing.
        return Some(StubOutcome::Return(0));
    };
    let out = a.args[3];
    if selector == "fileExistsAtPath:isDirectory:"
        && out != 0
        && mem
            .write_bytes(out, &[u8::from(node == Entry::Directory)])
            .is_err()
    {
        return Some(StubOutcome::Return(0));
    }
    // The virtual app is mounted read-only, with all existing nodes readable.
    Some(StubOutcome::Return(1))
}

/// Resolve an exact resource within an optional bundle-relative directory.
/// The in-bundle filename is never rewritten or searched in other directories.
pub(super) fn resource_path(
    container: &AppContainer,
    name: &str,
    extension: Option<&str>,
    directory: Option<&str>,
) -> Option<String> {
    let (mut name, wants_directory) = normalize_relative(name)?;
    if name.is_empty() || wants_directory {
        return None;
    }
    if let Some(extension) = extension.filter(|s| !s.is_empty()) {
        if extension.starts_with('.')
            || extension.contains(['/', '\\', ':', '\0'])
            || name.len() + 1 + extension.len().min(MAX_PATH + 1) > MAX_PATH
        {
            return None;
        }
        name.push('.');
        name.push_str(extension);
    }
    let (mut path, _) = normalize_relative(directory.unwrap_or_default())?;
    if !path.is_empty() {
        if path.len() + 1 + name.len() > MAX_PATH {
            return None;
        }
        path.push('/');
    }
    path.push_str(&name);
    container
        .files
        .contains_key(&path)
        .then(|| format!("/app/{path}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, sync::Arc};

    fn container() -> AppContainer {
        AppContainer {
            landscape: false,
            hidden: false,
            id: "org.example.fixture".into(),
            root: "this-host-path-must-never-be-opened".into(),
            files: [
                ("Info.plist".into(), Arc::new(vec![])),
                ("art/ui/icon.png".into(), Arc::new(vec![1])),
                ("art/ui/empty-file".into(), Arc::new(vec![])),
                ("artistry/not-in-art".into(), Arc::new(vec![2])),
            ]
            .into_iter()
            .collect(),
        }
    }

    fn args(receiver: u64, path: u64, is_dir: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [receiver, 0, path, is_dir, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(HashMap::new()),
        }
    }

    #[test]
    fn exact_files_and_real_directory_prefixes_are_recognized() {
        let c = container();
        for path in [
            "/app",
            "/app/",
            ".",
            "./",
            "/app/art",
            "art/ui/",
            "./art//ui/.",
        ] {
            assert_eq!(entry(&c, path), Some(Entry::Directory), "{path:?}");
        }
        for path in ["Info.plist", "/app/art/ui/icon.png", "./art//ui/empty-file"] {
            assert_eq!(entry(&c, path), Some(Entry::File), "{path:?}");
        }
        for path in [
            "",
            "/app/art/ui/missing.png",
            "art/ui/icon.png/",
            "art/ui/icon.png/.",
            "art/ui/icon.png/child",
            "artist",
            "ART/ui/icon.png",
        ] {
            assert_eq!(entry(&c, path), None, "{path:?}");
        }
    }

    #[test]
    fn outside_paths_are_not_reinterpreted_as_bundle_files() {
        let c = container();
        for path in [
            "/Info.plist",
            "//app/Info.plist",
            "/appx/Info.plist",
            "/home/Documents/Info.plist",
            "../Info.plist",
            "art/../Info.plist",
            "/app/../app/Info.plist",
            "C:\\Info.plist",
            "art\\ui\\icon.png",
            "art/ui/icon.png\0",
        ] {
            assert_eq!(entry(&c, path), None, "{path:?}");
        }
    }

    #[test]
    fn default_manager_is_stable_and_only_handles_the_right_class() {
        let mut objc = ObjcRuntime::new();
        let mut manager = BundleFileManager::default();
        assert_eq!(
            class_message(&mut manager, &mut objc, "NSObject", "defaultManager"),
            None
        );
        let Some(StubOutcome::Return(first)) =
            class_message(&mut manager, &mut objc, "NSFileManager", "defaultManager")
        else {
            panic!("no file manager")
        };
        assert_eq!(objc.object_class(first), Some("NSFileManager"));
        assert_eq!(
            class_message(&mut manager, &mut objc, "NSFileManager", "defaultManager"),
            Some(StubOutcome::Return(first))
        );
    }

    #[test]
    fn selectors_use_managed_strings_and_write_only_one_objc_bool() {
        let mut g = FrameworkState::new();
        g.container = Some(container());
        let manager = g.objc.alloc_object("NSFileManager");
        let p = g.objc.alloc_object("NSString");
        g.strings.insert(p, "/app/art/ui".into());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1000, &[0x51, 0xff, 0x52, 0x53]).unwrap();
        let a = args(manager, p, 0x1001);
        assert_eq!(
            instance_message(&g, manager, "fileExistsAtPath:isDirectory:", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );
        assert_eq!(mem.read_bytes(0x1000, 4).unwrap(), [0x51, 1, 0x52, 0x53]);
        assert_eq!(
            instance_message(&g, manager, "isReadableFileAtPath:", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );

        g.strings.insert(p, "art/ui/icon.png".into());
        assert_eq!(
            instance_message(&g, manager, "fileExistsAtPath:isDirectory:", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );
        assert_eq!(mem.read_bytes(0x1000, 4).unwrap(), [0x51, 0, 0x52, 0x53]);
        assert_eq!(
            instance_message(
                &g,
                manager,
                "fileExistsAtPath:isDirectory:",
                &args(manager, p, 0),
                &mut mem
            ),
            Some(StubOutcome::Return(1))
        );
        assert_eq!(
            instance_message(
                &g,
                manager,
                "fileExistsAtPath:isDirectory:",
                &args(manager, p, 0xffff),
                &mut mem
            ),
            Some(StubOutcome::Return(0))
        );

        g.strings.insert(p, "/etc/passwd".into());
        assert_eq!(
            instance_message(
                &g,
                manager,
                "fileExistsAtPath:",
                &args(manager, p, 0),
                &mut mem
            ),
            Some(StubOutcome::Return(0))
        );
        mem.write_bytes(0x1001, &[0x49]).unwrap();
        assert_eq!(
            instance_message(&g, manager, "fileExistsAtPath:isDirectory:", &a, &mut mem),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(mem.read_bytes(0x1000, 4).unwrap(), [0x51, 0x49, 0x52, 0x53]);
        assert_eq!(
            instance_message(&g, p, "fileExistsAtPath:", &a, &mut mem),
            None
        );
    }

    #[test]
    fn recognized_literal_string_uses_bounded_guest_bytes() {
        let mut g = FrameworkState::new();
        g.container = Some(container());
        let manager = g.objc.alloc_object("NSFileManager");
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        let data = b"/app/Info.plist";
        mem.write_bytes(0x1200, data).unwrap();
        mem.write_u64(0x1100, 0x8000).unwrap();
        mem.write_u64(0x1110, 0x1200).unwrap();
        mem.write_u64(0x1118, data.len() as u64).unwrap();
        let mut a = args(manager, 0x1100, 0);
        assert_eq!(
            instance_message(&g, manager, "fileExistsAtPath:", &a, &mut mem),
            Some(StubOutcome::Return(0))
        );
        a.addr_names = Arc::new(HashMap::from([(
            0x8000,
            "___CFConstantStringClassReference".into(),
        )]));
        assert_eq!(
            instance_message(&g, manager, "fileExistsAtPath:", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );
        mem.write_u64(0x1118, u64::MAX).unwrap();
        assert_eq!(
            instance_message(&g, manager, "fileExistsAtPath:", &a, &mut mem),
            Some(StubOutcome::Return(0))
        );
    }

    #[test]
    fn bundle_resource_lookup_uses_exact_subdirectory_and_extension_rules() {
        let c = container();
        assert_eq!(
            resource_path(&c, "Info", Some("plist"), None).as_deref(),
            Some("/app/Info.plist")
        );
        assert_eq!(
            resource_path(&c, "Info.plist", Some(""), Some("")).as_deref(),
            Some("/app/Info.plist")
        );
        assert_eq!(
            resource_path(&c, "icon.png", None, Some("./art//ui/")).as_deref(),
            Some("/app/art/ui/icon.png")
        );
        assert_eq!(
            resource_path(&c, "ui/icon", Some("png"), Some("art")).as_deref(),
            Some("/app/art/ui/icon.png")
        );
        assert_eq!(resource_path(&c, "icon.png", None, None), None);
        assert_eq!(
            resource_path(&c, "icon", Some("png"), Some("artistry")),
            None
        );
        assert_eq!(resource_path(&c, "ui", None, Some("art")), None);
        assert_eq!(resource_path(&c, "icon.png/", None, Some("art/ui")), None);
    }

    #[test]
    fn bundle_resource_lookup_cannot_change_roots_or_traverse_parents() {
        let c = container();
        assert_eq!(resource_path(&c, "Info.plist", None, Some("/app")), None);
        assert_eq!(resource_path(&c, "/app/Info.plist", None, None), None);
        assert_eq!(resource_path(&c, "../Info.plist", None, Some("art")), None);
        assert_eq!(resource_path(&c, "Info.plist", None, Some("../app")), None);
        assert_eq!(
            resource_path(&c, "icon", Some("png/../win"), Some("art/ui")),
            None
        );
        assert_eq!(resource_path(&c, "icon.png\0", None, Some("art/ui")), None);
    }
}
