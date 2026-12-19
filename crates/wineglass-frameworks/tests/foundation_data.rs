use std::sync::{Arc, Mutex};
use wineglass_frameworks::{install_framework_stubs, FrameworkState};
use wineglass_runtime::{stubs::StubOutcome, GuestMemory, StubRegistry};

struct Fixture {
    state: Arc<Mutex<FrameworkState>>,
    registry: StubRegistry,
    memory: GuestMemory,
}

impl Fixture {
    fn new() -> Self {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut registry = StubRegistry::with_builtins();
        install_framework_stubs(&mut registry, state.clone());
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 0x1000);
        Self {
            state,
            registry,
            memory,
        }
    }

    fn send(&mut self, receiver: u64, name: &str, a: u64, b: u64) -> u64 {
        let selector = self.state.lock().unwrap().objc.intern_selector(name);
        let outcome = self.registry.dispatch(
            "_objc_msgSend",
            [receiver, selector, a, b, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut self.memory,
        );
        let Some(StubOutcome::Return(value)) = outcome else {
            panic!("expected normal Objective-C return, got {outcome:?}");
        };
        value
    }

    fn class(&self, name: &str) -> u64 {
        let mut state = self.state.lock().unwrap();
        state
            .objc
            .class_handle(name)
            .unwrap_or_else(|| state.objc.register_class(name, Some("NSObject"), vec![]))
    }

    fn string(&self, text: &str) -> u64 {
        let mut state = self.state.lock().unwrap();
        let id = state.objc.alloc_object("NSString");
        state.strings.insert(id, text.into());
        id
    }
}

#[test]
fn copies_string_objects_without_aliasing_mutable_input() {
    let mut f = Fixture::new();
    let class = f.class("NSString");
    let source = {
        let mut s = f.state.lock().unwrap();
        s.objc
            .register_class("NSMutableString", Some("NSString"), vec![]);
        let source = s.objc.alloc_object("NSMutableString");
        s.strings.insert(source, "café".into());
        source
    };
    let copy = f.send(class, "stringWithString:", source, 0);
    assert_ne!(copy, 0, "valid input should return a string");
    assert_ne!(
        copy, source,
        "the NSString copy must not alias mutable input"
    );
    let mut state = f.state.lock().unwrap();
    state.strings.insert(source, "new text".into());
    assert_eq!(state.objc.object_class(copy), Some("NSString"));
    assert_eq!(state.strings.get(&copy).map(String::as_str), Some("café"));
    drop(state);
    assert_eq!(f.send(class, "stringWithString:", 0, 0), 0);
    assert_eq!(f.send(class, "stringWithString:", 0x10000, 0), 0);
}

#[test]
fn encoding_returns_typed_exact_data_and_rejects_lossy_conversion() {
    let mut f = Fixture::new();
    let source = f.string("café\0");
    let utf8 = f.send(source, "dataUsingEncoding:", 4, 0);
    let latin1 = f.send(source, "dataUsingEncoding:", 5, 0);
    assert_eq!(f.send(source, "dataUsingEncoding:", 1, 0), 0);
    assert_eq!(f.send(source, "dataUsingEncoding:", 0, 0), 0);
    let ascii_input = f.string("abc");
    let ascii = f.send(ascii_input, "dataUsingEncoding:", 1, 0);
    let empty_input = f.string("");
    let empty = f.send(empty_input, "dataUsingEncoding:", 4, 0);
    let state = f.state.lock().unwrap();
    for (id, expected) in [
        (utf8, &b"caf\xc3\xa9\0"[..]),
        (latin1, b"caf\xe9\0"),
        (ascii, b"abc"),
        (empty, b""),
    ] {
        assert_eq!(state.objc.object_class(id), Some("NSData"));
        assert_eq!(state.data_blobs.get(&id).map(Vec::as_slice), Some(expected));
    }
}

#[test]
fn nsdata_bytes_are_stable_guest_memory_not_object_ids() {
    let mut f = Fixture::new();
    let class = f.class("NSData");
    f.memory.write_bytes(0x10000, b"\x00\xff\x17\x0a").unwrap();
    let blob = f.send(class, "dataWithBytes:length:", 0x10000, 4);
    let data = f.send(blob, "bytes", 0, 0);
    assert!(
        f.memory.is_mapped(data, 4),
        "bytes must return mapped memory"
    );
    assert_ne!(blob, data);
    assert_eq!(f.send(blob, "length", 0, 0), 4);
    assert_eq!(f.memory.read_bytes(data, 4).unwrap(), b"\x00\xff\x17\x0a");
    // Make another distinct blob in the same guest and alter the original
    // input address. Neither changes the original NSData's stable snapshot.
    f.memory.write_bytes(0x10000, b"week").unwrap();
    let second_blob = f.send(class, "dataWithBytes:length:", 0x10000, 4);
    let second = f.send(second_blob, "bytes", 0, 0);
    assert_ne!(second, data);
    assert_eq!(f.send(blob, "bytes", 0, 0), data);
    assert_eq!(f.memory.read_bytes(data, 4).unwrap(), b"\x00\xff\x17\x0a");
    assert_eq!(f.memory.read_bytes(second, 4).unwrap(), b"week");
    let empty = f.send(class, "dataWithBytes:length:", 0, 0);
    assert_ne!(empty, 0);
    assert_eq!(f.send(empty, "length", 0, 0), 0);
    assert_eq!(f.send(empty, "bytes", 0, 0), 0);
}
