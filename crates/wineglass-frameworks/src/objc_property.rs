//! Objective-C property accessors for the cooperative Darwin guest runtime.

use super::{guest_objc_class_name, mask48, parse_guest_method_list, FrameworkState, GuestMemory};
use std::sync::{Arc, Mutex};
use wineglass_runtime::stubs::{
    stub_handler, GuestCallback, GuestCallbackResult, StubOutcome, StubRegistry,
};

const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Method {
    imp: u64,
    selector: u64,
}

fn guest_method(
    g: &mut FrameworkState,
    mem: &GuestMemory,
    object: u64,
    name: &str,
) -> Option<Method> {
    let mut imp = g
        .objc
        .object_class(object)
        .and_then(|c| g.objc.lookup_guest_imp(c, name));
    if imp.is_none() {
        // Not every instance was allocated by Foundation's wrapper. Respect
        // real guest method tables when its isa is a known guest class.
        let mut class = mask48(mem.read_u64(object).ok()?);
        for _ in 0..16 {
            if class == 0 || !g.guest_classes.values().any(|&v| v == class) {
                break;
            }
            let (_, ro) = guest_objc_class_name(mem, class);
            imp = parse_guest_method_list(mem, ro)
                .into_iter()
                .find_map(|(selector, imp)| (selector == name).then_some(imp));
            if imp.is_some() {
                break;
            }
            class = mask48(mem.read_u64(class.checked_add(8)?).ok()?);
        }
    }
    Some(Method {
        imp: imp?,
        selector: g.objc.intern_selector(name),
    })
}

fn slot(mem: &GuestMemory, object: u64, offset: u64) -> Option<u64> {
    // An ivar lives at a positive ptrdiff_t from a nonnull object. Zero is
    // objc4's special object_setClass form, not a copyable property slot.
    if object == 0 || offset as i64 <= 0 {
        return None;
    }
    let slot = object.checked_add(offset)?;
    (slot & 7 == 0 && mem.is_mapped(slot, 8)).then_some(slot)
}

fn native_copy(
    g: &mut FrameworkState,
    mem: &GuestMemory,
    addr_names: &std::collections::HashMap<u64, String>,
    object: u64,
) -> Option<u64> {
    if object == 0 {
        return Some(0);
    }
    match g.objc.object_class(object) {
        Some("NSString")
        | Some("NSArray")
        | Some("NSDictionary")
        | Some("NSData")
        | Some("NSNumber")
        | Some("NSDecimalNumber")
        | Some("NSDate")
        | Some("NSURL") => {
            // The immutable Foundation arena uses process-lifetime object ids.
            // These NSCopying objects may legally return retained self.
            Some(object)
        }
        Some("NSMutableString") => {
            let text = g.strings.get(&object)?;
            if text.len() > MAX_SNAPSHOT_BYTES {
                return None;
            }
            Some(g.ns_string(text.clone()))
        }
        Some("NSMutableData") => {
            let bytes = g.data_blobs.get(&object)?;
            if bytes.len() > MAX_SNAPSHOT_BYTES {
                return None;
            }
            let bytes = bytes.clone();
            let id = g.objc.alloc_object("NSData");
            g.data_blobs.insert(id, bytes);
            Some(id)
        }
        Some("NSMutableArray") => {
            let data = g.arrays.get(&object)?;
            if data.len() > MAX_SNAPSHOT_BYTES / std::mem::size_of::<u64>() {
                return None;
            }
            let data = data.clone();
            let id = g.objc.alloc_object("NSArray");
            g.arrays.insert(id, data);
            Some(id)
        }
        Some("NSMutableDictionary") => {
            let data = g.dictionaries.get(&object)?;
            if data.len() > MAX_SNAPSHOT_BYTES / std::mem::size_of::<(u64, u64)>() {
                return None;
            }
            let data = data.clone();
            let id = g.objc.alloc_object("NSDictionary");
            g.dictionaries.insert(id, data);
            Some(id)
        }
        _ => {
            // String literals have the imported CF constant-string isa, and
            // are immortal. Don't interpret untyped guest addresses as text.
            let isa = mask48(mem.read_u64(object).ok()?);
            addr_names
                .get(&isa)
                .filter(|name| name.trim_start_matches('_') == "CFConstantStringClassReference")
                .map(|_| object)
        }
    }
}

fn swap_and_release(
    state: &Arc<Mutex<FrameworkState>>,
    mem: &mut GuestMemory,
    slot: u64,
    owned: u64,
) -> Result<Option<GuestCallback>, &'static str> {
    // An atomic read/exchange is one native operation on the exclusive
    // guest memory. No guest code or cooperative scheduler runs inside it.
    let old = mem.read_u64(slot).map_err(|_| "unmapped property slot")?;
    mem.write_u64(slot, owned)
        .map_err(|_| "unmapped property slot")?;
    if old == 0 {
        return Ok(None);
    }
    // Real guest MRC/custom ownership methods run after the exchange, with
    // no framework lock held. Ordinary ARC/Foundation values use the
    // existing session-lifetime object policy, not premature slot-based GC.
    let release = guest_method(&mut state.lock().unwrap(), mem, old, "release");
    Ok(release.map(|m| {
        GuestCallback::new(m.imp, [old, m.selector, 0, 0, 0, 0, 0, 0], |_, _| {
            GuestCallbackResult::Return(0)
        })
    }))
}

fn fail(message: &str, site: u64) -> StubOutcome {
    eprintln!("[compatibility] Objective-C property: {message} at call_site={site:#x}");
    StubOutcome::Exit(134)
}

pub(super) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    let st = state.clone();
    reg.register(
        "objc_setProperty_atomic_copy",
        stub_handler(move |a, mem, _| {
            let [object, _, value, offset, ..] = a.args;
            let Some(slot) = slot(mem, object, offset) else {
                return fail("invalid copy-property ivar", a.call_site);
            };
            let mut g = st.lock().unwrap();
            if value != 0 {
                if let Some(copy) = guest_method(&mut g, mem, value, "copyWithZone:") {
                    // -copyWithZone: returns an owned value; don't retain it again.
                    drop(g);
                    let state = st.clone();
                    return StubOutcome::GuestCallback(GuestCallback::new(
                        copy.imp,
                        [value, copy.selector, 0, 0, 0, 0, 0, 0],
                        move |response, mem| match swap_and_release(
                            &state,
                            mem,
                            slot,
                            response.x[0],
                        ) {
                            Ok(Some(release)) => GuestCallbackResult::Call(release),
                            Ok(None) => GuestCallbackResult::Return(0),
                            Err(error) => GuestCallbackResult::Fail(error),
                        },
                    ));
                }
            }
            let owned = native_copy(&mut g, mem, &a.addr_names, value);
            drop(g);
            let Some(owned) = owned else {
                return fail(
                    "value has no supported copyWithZone: implementation",
                    a.call_site,
                );
            };
            match swap_and_release(&st, mem, slot, owned) {
                Ok(Some(release)) => StubOutcome::GuestCallback(release),
                Ok(None) => StubOutcome::Return(0),
                Err(error) => fail(error, a.call_site),
            }
        }),
    );

    reg.register(
        "objc_getProperty",
        stub_handler(move |a, mem, _| {
            let [object, _, offset, atomic, ..] = a.args;
            let mut g = state.lock().unwrap();
            if offset == 0 {
                let isa = mem
                    .read_u64(object)
                    .ok()
                    .map(mask48)
                    .filter(|&p| p != 0)
                    .or_else(|| {
                        g.objc
                            .object_class(object)
                            .and_then(|cls| g.objc.class_handle(cls))
                    });
                return StubOutcome::Return(isa.unwrap_or(0));
            }
            let Some(value) = slot(mem, object, offset).and_then(|slot| mem.read_u64(slot).ok())
            else {
                return fail("invalid get-property ivar", a.call_site);
            };
            if atomic as u8 == 0 || value == 0 {
                return StubOutcome::Return(value);
            }

            // Preserve the usual autoreleased result convention for a guest
            // with custom ownership hooks. Most bridge values are session-owned.
            let retain = guest_method(&mut g, mem, value, "retain");
            let autorelease = guest_method(&mut g, mem, value, "autorelease");
            drop(g);
            match (retain, autorelease) {
                (None, None) => StubOutcome::Return(value),
                (Some(retain), Some(autorelease)) => {
                    StubOutcome::GuestCallback(GuestCallback::new(
                        retain.imp,
                        [value, retain.selector, 0, 0, 0, 0, 0, 0],
                        move |result, _| {
                            if result.x[0] == 0 {
                                GuestCallbackResult::Return(0)
                            } else {
                                GuestCallbackResult::Call(GuestCallback::new(
                                    autorelease.imp,
                                    [result.x[0], autorelease.selector, 0, 0, 0, 0, 0, 0],
                                    |result, _| GuestCallbackResult::Return(result.x[0]),
                                ))
                            }
                        },
                    ))
                }
                _ => fail("incomplete guest retain/autorelease hooks", a.call_site),
            }
        }),
    );
}

#[cfg(test)]
mod tests {
    use crate::{install_framework_stubs, FrameworkState, GuestMemory, StubOutcome, StubRegistry};
    use std::sync::{Arc, Mutex};
    use wineglass_runtime::{CpuState, Machine, ResolvedImport};

    const SET: &str = "_objc_setProperty_atomic_copy";
    const GET: &str = "_objc_getProperty";
    const OWNER: u64 = 0x1100;
    const OFFSET: u64 = 8;
    const SLOT: u64 = OWNER + OFFSET;

    fn fixture() -> (Arc<Mutex<FrameworkState>>, StubRegistry, GuestMemory) {
        let s = Arc::new(Mutex::new(FrameworkState::new()));
        let mut r = StubRegistry::with_builtins();
        install_framework_stubs(&mut r, s.clone());
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        (s, r, m)
    }

    fn call(
        r: &mut StubRegistry,
        m: &mut GuestMemory,
        symbol: &str,
        a: [u64; 4],
    ) -> Option<StubOutcome> {
        r.dispatch(symbol, [a[0], a[1], a[2], a[3], 0, 0, 0, 0], 0, 0, 0, m)
    }

    #[test]
    fn atomic_copy_property_snapshots_mutable_foundation_input_and_gets_original_copy() {
        let (s, mut r, mut m) = fixture();
        let src = {
            let mut s = s.lock().unwrap();
            let id = s.objc.alloc_object("NSMutableString");
            s.strings.insert(id, "before".into());
            id
        };
        assert_eq!(
            call(&mut r, &mut m, SET, [OWNER, 0xcafe, src, OFFSET]),
            Some(StubOutcome::Return(0))
        );
        let copy = m.read_u64(SLOT).unwrap();
        assert_ne!(copy, 0);
        assert_ne!(copy, src);
        {
            let mut s = s.lock().unwrap();
            s.strings.insert(src, "after".into());
            assert_eq!(s.objc.object_class(copy), Some("NSString"));
            assert_eq!(s.strings[&copy], "before");
        }
        assert_eq!(
            call(&mut r, &mut m, GET, [OWNER, 0xcafe, OFFSET, 1]),
            Some(StubOutcome::Return(copy))
        );
    }

    #[test]
    fn atomic_copy_property_calls_real_arm_copy_and_releases_old_after_the_swap() {
        let (s, r, mut m) = fixture();
        let source = 0x1200;
        let old = 0x1300;
        let new = 0x1400;
        let copy_imp = 0x1500;
        let release_imp = 0x1540;
        let setter = 0x1800;
        {
            let mut s = s.lock().unwrap();
            let class = s
                .objc
                .register_class("GuestManualCopying", Some("NSObject"), vec![]);
            let copy_sel = s.objc.intern_selector("copyWithZone:");
            let release_sel = s.objc.intern_selector("release");
            assert!(s.objc.add_method(class, copy_sel, copy_imp));
            assert!(s.objc.add_method(class, release_sel, release_imp));
            for id in [source, old, new] {
                s.objc.alloc_object_at(id, "GuestManualCopying");
            }
        }
        m.write_u64(SLOT, old).unwrap();
        m.write_u64(source + 8, new).unwrap();
        m.write_u64(source + 16, u64::MAX).unwrap();
        m.write_u64(old + 8, OWNER).unwrap();
        // Copy records the NSZone argument then returns its owned object.
        for (i, w) in [0xf900_0802, 0xf940_0400, 0xd65f_03c0]
            .into_iter()
            .enumerate()
        {
            m.write_u32(copy_imp + 4 * i as u64, w).unwrap();
        }
        // Release records the current property's value so it must run after
        // x0's replacement was already published, not before.
        for (i, w) in [0xf940_0401, 0xf940_0422, 0xf900_0802, 0xd65f_03c0]
            .into_iter()
            .enumerate()
        {
            m.write_u32(release_imp + 4 * i as u64, w).unwrap();
        }
        let mut g = Machine::new(
            CpuState::new(setter, 0x1f00),
            m,
            r,
            vec![ResolvedImport {
                name: SET.into(),
                library: None,
                stub_addr: setter,
                known: true,
            }],
        );
        assert_eq!(
            g.call_guest_callback(setter, &[OWNER, 0xcafe, source, OFFSET], &[], 256),
            Ok(0)
        );
        assert_eq!(g.memory.read_u64(SLOT).unwrap(), new);
        assert_eq!(
            g.memory.read_u64(source + 16).unwrap(),
            0,
            "copy received a null zone"
        );
        assert_eq!(
            g.memory.read_u64(old + 16).unwrap(),
            new,
            "old released after publish"
        );
    }

    #[test]
    fn atomic_copy_property_does_not_store_uncopyable_values_or_write_invalid_ivars() {
        let (s, mut r, mut m) = fixture();
        let uncopyable = s.lock().unwrap().objc.alloc_object("NSObject");
        m.write_u64(SLOT, 0xdead_beef).unwrap();
        assert_eq!(
            call(&mut r, &mut m, SET, [OWNER, 0, uncopyable, OFFSET]),
            Some(StubOutcome::Exit(134))
        );
        for offset in [0, 1, i64::MAX as u64, u64::MAX] {
            assert_eq!(
                call(&mut r, &mut m, SET, [OWNER, 0, 0, offset]),
                Some(StubOutcome::Exit(134))
            );
        }
        assert_eq!(m.read_u64(SLOT).unwrap(), 0xdead_beef);
        assert_eq!(
            call(&mut r, &mut m, SET, [OWNER, 0, 0, OFFSET]),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(m.read_u64(SLOT).unwrap(), 0);
    }
}
