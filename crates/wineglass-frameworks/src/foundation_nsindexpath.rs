//! `NSIndexPath` as a value object over a list of guest indexes.
//!
//! Apple documents `NSIndexPath` as an immutable list of indexes representing a
//! path through nested arrays, with value semantics: `compare:` orders two paths
//! in depth-first traversal order, `indexPathByRemovingLastIndex` answers an
//! empty path when the receiver holds one index or fewer, and the UIKit category
//! builds the two-element section/row path
//! (<https://developer.apple.com/documentation/foundation/nsindexpath>,
//! <https://developer.apple.com/documentation/foundation/nsindexpath/compare(_:)>,
//! <https://developer.apple.com/documentation/foundation/nsindexpath/removinglastindex()>).
//!
//! Representation: each live path is a guest scratch allocation whose first words
//! are a marker, the index count and the indexes; the object handle the ObjC
//! registry knows is that same address, so the payload travels with the object
//! and no per-object table is needed. Layout:
//!
//! ```text
//!   +0   u64  magic   (MAGIC; identifies our payload, so a stale or foreign
//!                     pointer is never trusted as a path)
//!   +8   u64  count
//!   +16  u64  index[0]
//!   ...
//! ```
//!
//! An `alloc`ed but not yet initialised `NSIndexPath` carries no payload; its
//! `init...` answers with a fresh path object, which is the object the guest
//! goes on to use. Reading such an object answers as an empty path (its
//! documented value right after `-init`).
use super::*;
use std::sync::Mutex;
use wineglass_objc::missing::MissingApiLog;
use wineglass_runtime::stubs::StubArgs;

const CLASS: &str = "NSIndexPath";
/// Longest path this model keeps. Documented paths are short (UIKit uses a
/// section and a row), and the cap stops a corrupt count from being trusted.
const MAX_INDEXES: usize = 512;
const MAGIC: u64 = 0x4E53_4958_5041_5448; // "NSIXPATH"
const COUNT_OFFSET: u64 = 8;
const INDEXES_OFFSET: u64 = 16;
const INDEX_BYTES: u64 = 8;
/// Ranked missing-API entries echoed per first sighting of a selector.
const MISSING_SUMMARY_TOP: usize = 4;

fn payload_size(count: usize) -> u64 {
    INDEXES_OFFSET + INDEX_BYTES * count as u64
}

/// Materialises a path object holding `indexes` and returns its object handle,
/// or 0 (nil) when the path cannot be built.
fn new_path(g: &mut FrameworkState, indexes: &[u64], mem: &mut GuestMemory) -> u64 {
    if indexes.len() > MAX_INDEXES {
        eprintln!(
            "[wineglass:nsindexpath] refusing a {}-index path (cap {MAX_INDEXES})",
            indexes.len()
        );
        return 0;
    }
    let size = payload_size(indexes.len());
    let Some(addr) = mem.allocate_scratch(size) else {
        eprintln!(
            "[wineglass:nsindexpath] scratch exhausted; {}-index path stays nil",
            indexes.len()
        );
        return 0;
    };
    let mut bytes = Vec::with_capacity(size as usize);
    bytes.extend_from_slice(&MAGIC.to_le_bytes());
    bytes.extend_from_slice(&(indexes.len() as u64).to_le_bytes());
    for index in indexes {
        bytes.extend_from_slice(&index.to_le_bytes());
    }
    if mem.write_bytes(addr, &bytes).is_err() {
        return 0;
    }
    g.objc.alloc_object_at(addr, CLASS);
    addr
}

/// The indexes stored in `object`, or `None` when it is not one of our
/// payloads (uninitialised or foreign storage).
fn read_path(g: &FrameworkState, object: u64, mem: &GuestMemory) -> Option<Vec<u64>> {
    if g.objc.object_class(object) != Some(CLASS) {
        return None;
    }
    if mem.read_u64(object).ok()? != MAGIC {
        return None;
    }
    let count = usize::try_from(mem.read_u64(object.checked_add(COUNT_OFFSET)?).ok()?).ok()?;
    if count > MAX_INDEXES {
        return None;
    }
    let mut indexes = Vec::with_capacity(count);
    for position in 0..count {
        let offset = INDEXES_OFFSET.checked_add(INDEX_BYTES * position as u64)?;
        indexes.push(mem.read_u64(object.checked_add(offset)?).ok()?);
    }
    Some(indexes)
}

/// Copies `len` guest `NSUInteger`s from `ptr`, refusing implausible counts.
fn read_guest_indexes(mem: &GuestMemory, ptr: u64, len: u64) -> Option<Vec<u64>> {
    let count = usize::try_from(len).ok()?;
    if count > MAX_INDEXES || (count > 0 && ptr == 0) {
        eprintln!("[wineglass:nsindexpath] ignoring a {len}-index source buffer at {ptr:#x}");
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for position in 0..count {
        let addr = ptr.checked_add(INDEX_BYTES * position as u64)?;
        out.push(mem.read_u64(addr).ok()?);
    }
    Some(out)
}

fn missing_log() -> &'static Mutex<MissingApiLog> {
    static LOG: std::sync::OnceLock<Mutex<MissingApiLog>> = std::sync::OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingApiLog::new()))
}

/// Records a selector this model does not answer and, on first sighting, emits
/// the ranked missing-API line the runtime uses everywhere else.
fn note_missing(class: Option<&str>, sel: &str, is_class_method: bool, a: &StubArgs) {
    let mut log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    let first = log.record_selector(class, sel, is_class_method, a.on_main_thread, a.call_site);
    if first {
        let summary = log.summary(MISSING_SUMMARY_TOP).replace('\n', " | ");
        eprintln!("[wineglass:missing-api] {summary}");
    }
}

fn compare_paths(lhs: &[u64], rhs: &[u64]) -> i64 {
    for (a, b) in lhs.iter().zip(rhs) {
        match a.cmp(b) {
            std::cmp::Ordering::Less => return -1,
            std::cmp::Ordering::Greater => return 1,
            std::cmp::Ordering::Equal => {}
        }
    }
    // A proper prefix comes first in depth-first traversal order.
    match lhs.len().cmp(&rhs.len()) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Greater => 1,
        std::cmp::Ordering::Equal => 0,
    }
}

/// FNV-1a over the indexes. Only has to agree with `isEqual:`; the value is not
/// Apple's.
fn hash_path(path: &[u64]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |value: u64| {
        for byte in value.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
    };
    feed(path.len() as u64);
    for index in path {
        feed(*index);
    }
    hash
}

fn describe(path: &[u64]) -> String {
    // Apple's description carries the object address before this tail; there is
    // no stable address to print here, so only the documented tail is produced.
    let joined = path
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(" - ");
    format!("{{length = {}, path = {joined}}}", path.len())
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    sel: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if class != CLASS {
        return None;
    }
    let result = match sel {
        "indexPathWithIndex:" => new_path(g, &[a.args[2]], mem),
        "indexPathWithIndexes:length:" => match read_guest_indexes(mem, a.args[2], a.args[3]) {
            Some(indexes) => new_path(g, &indexes, mem),
            None => 0,
        },
        // UIKit's table/collection category: index 0 is the outer (section)
        // array, index 1 the row or item inside it.
        "indexPathForRow:inSection:" | "indexPathForItem:inSection:" => {
            new_path(g, &[a.args[3], a.args[2]], mem)
        }
        _ => {
            note_missing(Some(CLASS), sel, true, a);
            return None;
        }
    };
    Some(StubOutcome::Return(result))
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    sel: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(object) != Some(CLASS) {
        return None;
    }
    // Initialisers answer with a new path object, which is what the guest keeps.
    match sel {
        "init" => return Some(StubOutcome::Return(new_path(g, &[], mem))),
        "initWithIndex:" => return Some(StubOutcome::Return(new_path(g, &[a.args[2]], mem))),
        "initWithIndexes:length:" => {
            let indexes = read_guest_indexes(mem, a.args[2], a.args[3]);
            return Some(StubOutcome::Return(
                indexes.map_or(0, |indexes| new_path(g, &indexes, mem)),
            ));
        }
        // Immutable value object: NSCopying answers the receiver.
        "copy" | "copyWithZone:" => return Some(StubOutcome::Return(object)),
        _ => {}
    }
    let path = read_path(g, object, mem).unwrap_or_default();
    let value = match sel {
        "length" => Some(path.len() as u64),
        "indexAtPosition:" => Some(match path.get(a.args[2] as usize) {
            Some(index) => *index,
            None => {
                eprintln!(
                    "[wineglass:nsindexpath] indexAtPosition:{} past length {}",
                    a.args[2],
                    path.len()
                );
                0
            }
        }),
        "section" => Some(named_index(&path, 0, "section")),
        "row" => Some(named_index(&path, 1, "row")),
        "item" => Some(named_index(&path, 1, "item")),
        "indexPathByAddingIndex:" => {
            let mut indexes = path.clone();
            indexes.push(a.args[2]);
            Some(new_path(g, &indexes, mem))
        }
        "indexPathByRemovingLastIndex" => {
            let kept = path.len().saturating_sub(1);
            Some(new_path(g, &path[..kept], mem))
        }
        "getIndexes:" => {
            write_indexes(mem, a.args[2], &path, 0, path.len());
            Some(0)
        }
        "getIndexes:range:" => {
            // NSRange {location, length} is two NSUInteger words: x3, x4. Measured
            // with clang for aarch64 (AAPCS64) on the same signature, which emits
            // `stp x3, x4, [x2]` for a buffer plus a 16-byte integer struct.
            let location = usize::try_from(a.args[3]).unwrap_or(usize::MAX);
            let length = usize::try_from(a.args[4]).unwrap_or(usize::MAX);
            let requested_end = location.saturating_add(length);
            let start = location.min(path.len());
            let end = requested_end.min(path.len());
            if requested_end > path.len() {
                eprintln!(
                    "[wineglass:nsindexpath] getIndexes:range: {{{location}, {length}}} runs past a {}-index path; copied {} index(es)",
                    path.len(),
                    end - start
                );
            }
            write_indexes(mem, a.args[2], &path, start, end - start);
            Some(0)
        }
        "compare:" => Some(match read_path(g, a.args[2], mem) {
            Some(other) => compare_paths(&path, &other) as u64,
            None => {
                eprintln!(
                    "[wineglass:nsindexpath] compare: against a non-index-path {:#x}",
                    a.args[2]
                );
                0
            }
        }),
        "isEqual:" => Some(u64::from(
            a.args[2] == object || read_path(g, a.args[2], mem).is_some_and(|other| other == path),
        )),
        "hash" => Some(hash_path(&path)),
        "description" => Some(g.ns_string(describe(&path))),
        _ => None,
    };
    let Some(value) = value else {
        note_missing(Some(CLASS), sel, false, a);
        return None;
    };
    Some(StubOutcome::Return(value))
}

/// `section`, `row` and `item` address position 0 or 1 of a two-element path;
/// a shorter path is a guest-side misuse, answered 0 with a line.
fn named_index(path: &[u64], position: usize, name: &str) -> u64 {
    match path.get(position) {
        Some(index) => *index,
        None => {
            eprintln!(
                "[wineglass:nsindexpath] {name} on a {}-index path",
                path.len()
            );
            0
        }
    }
}

fn write_indexes(mem: &mut GuestMemory, buffer: u64, path: &[u64], start: usize, count: usize) {
    if count == 0 {
        return;
    }
    if buffer == 0 {
        eprintln!("[wineglass:nsindexpath] getIndexes: with a null buffer");
        return;
    }
    for offset in 0..count {
        let addr = buffer.wrapping_add(INDEX_BYTES * offset as u64);
        if mem.write_u64(addr, path[start + offset]).is_err() {
            eprintln!("[wineglass:nsindexpath] getIndexes: buffer {buffer:#x} not writable");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn args(a2: u64, a3: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, a2, a3, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x1000,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn args4(a2: u64, a3: u64, a4: u64) -> StubArgs<'static> {
        let mut a = args(a2, a3);
        a.args[4] = a4;
        a
    }

    fn returned(outcome: Option<StubOutcome>) -> u64 {
        match outcome {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("expected a value, got {other:?}"),
        }
    }

    fn path_of(g: &FrameworkState, mem: &GuestMemory, object: u64) -> Vec<u64> {
        read_path(g, object, mem).expect("object carries an index path")
    }

    fn fresh() -> (FrameworkState, GuestMemory) {
        (FrameworkState::new(), GuestMemory::new())
    }

    #[test]
    fn factory_methods_build_paths() {
        let (mut g, mut mem) = fresh();
        let one = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndex:",
            &args(7, 0),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, one), vec![7]);
        assert_eq!(
            returned(instance_message(
                &mut g,
                one,
                "length",
                &args(0, 0),
                &mut mem
            )),
            1
        );

        // Guest source buffer of three NSUInteger values.
        let buffer = mem.allocate_scratch(24).unwrap();
        for (i, value) in [3u64, 1, 4].iter().enumerate() {
            mem.write_u64(buffer + 8 * i as u64, *value).unwrap();
        }
        let three = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndexes:length:",
            &args(buffer, 3),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, three), vec![3, 1, 4]);
        assert_eq!(
            returned(instance_message(
                &mut g,
                three,
                "indexAtPosition:",
                &args(2, 0),
                &mut mem
            )),
            4
        );
        // Absent indexes answer 0 rather than a fabricated value.
        assert_eq!(
            returned(instance_message(
                &mut g,
                three,
                "indexAtPosition:",
                &args(9, 0),
                &mut mem
            )),
            0
        );
    }

    #[test]
    fn initialisers_answer_new_paths() {
        let (mut g, mut mem) = fresh();
        let allocated = g.objc.alloc_object(CLASS);
        let empty = returned(instance_message(
            &mut g,
            allocated,
            "init",
            &args(0, 0),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, empty), Vec::<u64>::new());
        assert_eq!(
            returned(instance_message(
                &mut g,
                empty,
                "length",
                &args(0, 0),
                &mut mem
            )),
            0
        );

        let one = returned(instance_message(
            &mut g,
            allocated,
            "initWithIndex:",
            &args(5, 0),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, one), vec![5]);

        let buffer = mem.allocate_scratch(16).unwrap();
        mem.write_u64(buffer, 2).unwrap();
        mem.write_u64(buffer + 8, 9).unwrap();
        let two = returned(instance_message(
            &mut g,
            allocated,
            "initWithIndexes:length:",
            &args(buffer, 2),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, two), vec![2, 9]);

        // Copying an immutable value answers the same object.
        assert_eq!(
            returned(instance_message(&mut g, two, "copy", &args(0, 0), &mut mem)),
            two
        );
    }

    #[test]
    fn adding_and_removing_indexes() {
        let (mut g, mut mem) = fresh();
        let one = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndex:",
            &args(6, 0),
            &mut mem,
        ));
        let two = returned(instance_message(
            &mut g,
            one,
            "indexPathByAddingIndex:",
            &args(2, 0),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, two), vec![6, 2]);
        // The receiver is unchanged: value semantics.
        assert_eq!(path_of(&g, &mem, one), vec![6]);

        let back = returned(instance_message(
            &mut g,
            two,
            "indexPathByRemovingLastIndex",
            &args(0, 0),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, back), vec![6]);

        // Documented: one index or fewer yields an empty path.
        let empty = returned(instance_message(
            &mut g,
            one,
            "indexPathByRemovingLastIndex",
            &args(0, 0),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, empty), Vec::<u64>::new());
    }

    #[test]
    fn get_indexes_copies_into_guest_buffers() {
        let (mut g, mut mem) = fresh();
        let buffer = mem.allocate_scratch(24).unwrap();
        mem.write_u64(buffer, 8).unwrap();
        mem.write_u64(buffer + 8, 5).unwrap();
        mem.write_u64(buffer + 16, 3).unwrap();
        let path = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndexes:length:",
            &args(buffer, 3),
            &mut mem,
        ));

        let out = mem.allocate_scratch(24).unwrap();
        returned(instance_message(
            &mut g,
            path,
            "getIndexes:",
            &args(out, 0),
            &mut mem,
        ));
        assert_eq!(mem.read_u64(out).unwrap(), 8);
        assert_eq!(mem.read_u64(out + 8).unwrap(), 5);
        assert_eq!(mem.read_u64(out + 16).unwrap(), 3);

        // Range {location = 1, length = 1} copies one index from position 1.
        let ranged = mem.allocate_scratch(24).unwrap();
        for i in 0..3 {
            mem.write_u64(ranged + 8 * i, u64::MAX).unwrap();
        }
        returned(instance_message(
            &mut g,
            path,
            "getIndexes:range:",
            &args4(ranged, 1, 1),
            &mut mem,
        ));
        assert_eq!(mem.read_u64(ranged).unwrap(), 5);
        assert_eq!(mem.read_u64(ranged + 8).unwrap(), u64::MAX);
        assert_eq!(mem.read_u64(ranged + 16).unwrap(), u64::MAX);
    }

    #[test]
    fn compare_orders_depth_first() {
        let (mut g, mut mem) = fresh();
        let build = |g: &mut FrameworkState, mem: &mut GuestMemory, values: &[u64]| {
            let buffer = mem.allocate_scratch(8 * values.len() as u64).unwrap();
            for (i, value) in values.iter().enumerate() {
                mem.write_u64(buffer + 8 * i as u64, *value).unwrap();
            }
            returned(class_message(
                g,
                CLASS,
                "indexPathWithIndexes:length:",
                &args(buffer, values.len() as u64),
                mem,
            ))
        };
        let a = build(&mut g, &mut mem, &[1]);
        let b = build(&mut g, &mut mem, &[1, 0]);
        let c = build(&mut g, &mut mem, &[2]);
        let compare = |g: &mut FrameworkState, mem: &mut GuestMemory, x: u64, y: u64| {
            returned(instance_message(g, x, "compare:", &args(y, 0), mem)) as i64
        };
        // A proper prefix sorts first in depth-first traversal order.
        assert_eq!(compare(&mut g, &mut mem, a, b), -1);
        assert_eq!(compare(&mut g, &mut mem, b, a), 1);
        assert_eq!(compare(&mut g, &mut mem, a, c), -1);
        assert_eq!(compare(&mut g, &mut mem, c, a), 1);
        assert_eq!(compare(&mut g, &mut mem, a, a), 0);
    }

    #[test]
    fn equality_and_hash_follow_contents() {
        let (mut g, mut mem) = fresh();
        let x = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndex:",
            &args(4, 0),
            &mut mem,
        ));
        let same = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndex:",
            &args(4, 0),
            &mut mem,
        ));
        assert_ne!(x, same, "distinct objects");
        assert_eq!(
            returned(instance_message(
                &mut g,
                x,
                "isEqual:",
                &args(same, 0),
                &mut mem
            )),
            1
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                x,
                "isEqual:",
                &args(x, 0),
                &mut mem
            )),
            1
        );

        let buffer = mem.allocate_scratch(16).unwrap();
        mem.write_u64(buffer, 4).unwrap();
        mem.write_u64(buffer + 8, 0).unwrap();
        let longer = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndexes:length:",
            &args(buffer, 2),
            &mut mem,
        ));
        assert_eq!(
            returned(instance_message(
                &mut g,
                x,
                "isEqual:",
                &args(longer, 0),
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(&mut g, x, "hash", &args(0, 0), &mut mem)),
            returned(instance_message(
                &mut g,
                same,
                "hash",
                &args(0, 0),
                &mut mem
            ))
        );
        assert_ne!(
            returned(instance_message(&mut g, x, "hash", &args(0, 0), &mut mem)),
            returned(instance_message(
                &mut g,
                longer,
                "hash",
                &args(0, 0),
                &mut mem
            ))
        );
    }

    #[test]
    fn uikit_category_names_sections_and_rows() {
        let (mut g, mut mem) = fresh();
        // +indexPathForRow:inSection: takes (row, section) and stores the
        // section outside the row.
        let row = returned(class_message(
            &mut g,
            CLASS,
            "indexPathForRow:inSection:",
            &args(6, 2),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, row), vec![2, 6]);
        assert_eq!(
            returned(instance_message(
                &mut g,
                row,
                "section",
                &args(0, 0),
                &mut mem
            )),
            2
        );
        assert_eq!(
            returned(instance_message(&mut g, row, "row", &args(0, 0), &mut mem)),
            6
        );
        // A one-element path has no row: answered 0, not a fabricated index.
        let single = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndex:",
            &args(6, 0),
            &mut mem,
        ));
        assert_eq!(
            returned(instance_message(
                &mut g,
                single,
                "row",
                &args(0, 0),
                &mut mem
            )),
            0
        );

        let item = returned(class_message(
            &mut g,
            CLASS,
            "indexPathForItem:inSection:",
            &args(3, 1),
            &mut mem,
        ));
        assert_eq!(path_of(&g, &mem, item), vec![1, 3]);
        assert_eq!(
            returned(instance_message(
                &mut g,
                item,
                "item",
                &args(0, 0),
                &mut mem
            )),
            3
        );
    }

    #[test]
    fn description_reports_length_and_path() {
        let (mut g, mut mem) = fresh();
        let buffer = mem.allocate_scratch(16).unwrap();
        mem.write_u64(buffer, 0).unwrap();
        mem.write_u64(buffer + 8, 1).unwrap();
        let path = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndexes:length:",
            &args(buffer, 2),
            &mut mem,
        ));
        let text = returned(instance_message(
            &mut g,
            path,
            "description",
            &args(0, 0),
            &mut mem,
        ));
        assert_eq!(g.get_string(text), Some("{length = 2, path = 0 - 1}"));
    }

    #[test]
    fn uninitialised_object_reads_as_empty_path() {
        let (mut g, mut mem) = fresh();
        // `[[NSIndexPath alloc] ...]` before an initialiser has no payload; the
        // documented value of a fresh path is an empty one, not a crash.
        let allocated = g.objc.alloc_object(CLASS);
        assert_eq!(read_path(&g, allocated, &mem), None);
        assert_eq!(
            returned(instance_message(
                &mut g,
                allocated,
                "length",
                &args(0, 0),
                &mut mem
            )),
            0
        );
        // An unsupported selector is accounted for and left to the generic
        // runtime rather than decoding payload-less storage.
        assert!(instance_message(&mut g, allocated, "count", &args(0, 0), &mut mem).is_none());
    }

    #[test]
    fn compare_and_equality_against_foreign_objects() {
        let (mut g, mut mem) = fresh();
        let path = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndex:",
            &args(2, 0),
            &mut mem,
        ));
        let other = g.objc.alloc_object("NSString");
        // A non-index-path argument is undefined for compare: — answered as
        // unordered rather than reading foreign storage as a path.
        assert_eq!(
            returned(instance_message(
                &mut g,
                path,
                "compare:",
                &args(other, 0),
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                path,
                "isEqual:",
                &args(other, 0),
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                path,
                "compare:",
                &args(0, 0),
                &mut mem
            )),
            0
        );
    }

    #[test]
    fn each_path_occupies_one_scratch_page() {
        let (mut g, mut mem) = fresh();
        let path = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndex:",
            &args(1, 0),
            &mut mem,
        ));
        // Measured space cost of one path object in the guest scratch window.
        assert!(
            mem.is_mapped(path, 4096),
            "path payload sits in mapped storage"
        );
        assert!(
            !mem.is_mapped(path + 4096, 1),
            "no second page is reserved for a one-index path"
        );
    }

    #[test]
    fn unsupported_selector_logs_ranked_missing_api_line() {
        let (mut g, mut mem) = fresh();
        let path = returned(class_message(
            &mut g,
            CLASS,
            "indexPathWithIndex:",
            &args(1, 0),
            &mut mem,
        ));
        // Not a documented NSIndexPath method: falls through untouched so the
        // generic runtime keeps handling it, and is accounted for.
        assert!(instance_message(&mut g, path, "wobbleIndexPath", &args(0, 0), &mut mem).is_none());
        let summary = missing_log()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .summary(MISSING_SUMMARY_TOP);
        assert!(
            summary.contains("NSIndexPath wobbleIndexPath"),
            "ranked summary missing the selector: {summary}"
        );
        assert!(summary.contains("#1"), "summary is ranked: {summary}");

        // A different class never reaches this model.
        assert!(
            class_message(&mut g, "NSString", "wobbleIndexPath", &args(0, 0), &mut mem).is_none()
        );
    }
}
