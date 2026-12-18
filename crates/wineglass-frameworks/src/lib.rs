//! Foundation / UIKit / Darwin stub registry (phase 1 skeleton).
//!
//! Every handler here is explicit and logged. Unknown symbols do not get a
//! silent no-op from this crate: the loader marks them missing and the
//! runtime fails dispatch with symbol + library + call site.

use std::sync::{Arc, Mutex};
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::stubs::{stub_handler, StubOutcome, StubRegistry};

#[derive(Debug, Default, Clone)]
pub struct FrameworkState {
    pub objc: ObjcRuntime,
    pub log: Vec<String>,
    pub app_launched: bool,
    pub launched_with_args: Vec<u64>,
    pub last_nslog: Option<String>,
}

impl FrameworkState {
    pub fn new() -> Self {
        Self {
            objc: ObjcRuntime::new(),
            ..Default::default()
        }
    }
}

/// Install framework stubs into a registry. Handlers share `state` via
/// interior mutability; callers keep a clone to inspect results afterwards.
pub fn install_framework_stubs(registry: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    // ---- NSLog -----------------------------------------------------------
    {
        let st = state.clone();
        registry.register(
            "NSLog",
            stub_handler(move |a, mem, _out| {
                // Real NSLog takes an NSString* (id). Phase-1 fixtures pass a
                // plain C string pointer; accept both shapes best-effort.
                let text = mem.read_cstring(a.args[0], 4096).unwrap_or_default();
                let line = if text.is_empty() {
                    format!("[NSLog] <NSString object at 0x{:x}>", a.args[0])
                } else {
                    format!("[NSLog] {text}")
                };
                eprintln!("[wineglass:framework] {line}");
                let mut g = st.lock().unwrap();
                g.last_nslog = Some(line.clone());
                g.log.push(line);
                StubOutcome::Return(0)
            }),
        );
    }
    // ---- UIApplicationMain ----------------------------------------------
    {
        let st = state.clone();
        registry.register(
            "UIApplicationMain",
            stub_handler(move |a, _mem, _out| {
                eprintln!(
                    "[wineglass:framework] UIApplicationMain(argc={}, argv=0x{:x}, principal=0x{:x}, delegate=0x{:x}) — phase 1 records launch; the graphics shell owns the event loop",
                    a.args[0], a.args[1], a.args[2], a.args[3]
                );
                let mut g = st.lock().unwrap();
                g.app_launched = true;
                g.launched_with_args = a.args.to_vec();
                g.log.push("UIApplicationMain".to_string());
                StubOutcome::Return(0)
            }),
        );
    }
    // ---- Objective-C runtime entry points --------------------------------
    {
        let st = state.clone();
        registry.register(
            "objc_getClass",
            stub_handler(move |a, mem, _out| {
                let name = mem.read_cstring(a.args[0], 256).unwrap_or_default();
                let mut g = st.lock().unwrap();
                if !g.objc.has_class(&name) {
                    g.log
                        .push(format!("objc_getClass({name:?}) -> nil (unregistered)"));
                    eprintln!("[wineglass:objc] objc_getClass({name:?}) -> nil");
                    return StubOutcome::Return(0);
                }
                let handle = g.objc.intern_selector(&format!("class:{name}"));
                eprintln!("[wineglass:objc] objc_getClass({name:?}) -> 0x{handle:x}");
                StubOutcome::Return(handle)
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "sel_registerName",
            stub_handler(move |a, mem, _out| {
                let name = mem.read_cstring(a.args[0], 256).unwrap_or_default();
                let mut g = st.lock().unwrap();
                let id = g.objc.intern_selector(&name);
                eprintln!("[wineglass:objc] sel_registerName({name:?}) -> 0x{id:x}");
                StubOutcome::Return(id)
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "sel_getUid",
            stub_handler(move |a, mem, _out| {
                let name = mem.read_cstring(a.args[0], 256).unwrap_or_default();
                let mut g = st.lock().unwrap();
                StubOutcome::Return(g.objc.intern_selector(&name))
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "objc_msgSend",
            stub_handler(move |a, mem, _out| {
                // x0 = receiver, x1 = selector (SEL). Phase 1 approximates SEL
                // as a pointer to a C string (fixtures) or a registered id.
                let receiver = a.args[0];
                let sel_from_ptr = mem.read_cstring(a.args[1], 256).unwrap_or_default();
                let mut g = st.lock().unwrap();
                let sel_name = if !sel_from_ptr.is_empty()
                    && sel_from_ptr
                        .chars()
                        .all(|c| c.is_ascii_graphic() || c == ' ')
                {
                    sel_from_ptr.clone()
                } else if let Some(n) = g.objc.selector_name(a.args[1]) {
                    n.to_string()
                } else {
                    format!("<sel 0x{:x}>", a.args[1])
                };
                let result = g.objc.dispatch(receiver, &sel_name, &a.args[2..]);
                StubOutcome::Return(result)
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "class_getName",
            stub_handler(move |a, mem, _out| {
                let g = st.lock().unwrap();
                // Handles are interned "class:<Name>" selectors; the guest
                // string buffer is not writable-modelled in phase 1, so we
                // log and return the handle unchanged as a placeholder.
                let name = g.objc.selector_name(a.args[0]).unwrap_or("<unknown>").to_string();
                eprintln!("[wineglass:objc] class_getName(0x{:x}) -> {name:?} (guest buffer writeback deferred)", a.args[0]);
                let _ = mem;
                StubOutcome::Return(a.args[0])
            }),
        );
    }
    // ---- stack canary symbols (clang -fstack-protector) ----
    // Guest code loads ___stack_chk_guard (a data pointer) and compares
    // *guard against a saved copy. The loader points the GOT slot at a stub
    // address in a zero page, so the canary reads as 0 consistently; these
    // handlers exist so dispatching the fail path (or naming the guard)
    // is recorded instead of reported as a missing import.
    registry.register(
        "___stack_chk_guard",
        stub_handler(|_a, _m, _o| StubOutcome::Return(0)),
    );
    registry.register(
        "__stack_chk_guard",
        stub_handler(|_a, _m, _o| StubOutcome::Return(0)),
    );
    registry.register(
        "___stack_chk_fail",
        stub_handler(|a, _m, _o| {
            eprintln!("[wineglass:framework] __stack_chk_fail reached call_site=0x{:x} (guest stack canary mismatch)", a.call_site);
            StubOutcome::Exit(134)
        }),
    );
    registry.register(
        "__stack_chk_fail",
        stub_handler(|a, _m, _o| {
            eprintln!("[wineglass:framework] __stack_chk_fail reached call_site=0x{:x} (guest stack canary mismatch)", a.call_site);
            StubOutcome::Exit(134)
        }),
    );
    // malloc/free/calloc/realloc are provided by wineglass-runtime's guest
    // heap stubs (phase 2). They were removed from here so there is exactly
    // one allocator.

    // Convenience aliases are resolved by the registry's underscore handling,
    // so "_NSLog", "_objc_msgSend", "_UIApplicationMain" etc. all dispatch here.
}

#[cfg(test)]
mod tests {
    use super::*;
    use wineglass_runtime::{memory::GuestMemory, stubs::StubRegistry};

    #[test]
    fn nslog_stub_records_message() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1000, b"hello log\0").unwrap();
        let out = reg
            .dispatch("_NSLog", [0x1000, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
            .unwrap();
        assert_eq!(out, StubOutcome::Return(0));
        let g = state.lock().unwrap();
        assert_eq!(g.last_nslog.as_deref(), Some("[NSLog] hello log"));
    }

    #[test]
    fn objc_get_class_roundtrip() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1000, b"UILabel\0").unwrap();
        let out = reg
            .dispatch(
                "objc_getClass",
                [0x1000, 0, 0, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem,
            )
            .unwrap();
        assert!(matches!(out, StubOutcome::Return(v) if v != 0));
    }
}
