use super::*;
use wineglass_runtime::stubs::StubOutcome;
use wineglass_runtime::{stub_handler, ExecError};

const GL: &str = "/System/Library/Frameworks/OpenGLES.framework/OpenGLES";
const SYMBOL: &str = "_glInsertEventMarkerEXT";
const TEXT: u64 = 0x1_0000_0000;
const START: usize = 0x800;
const TRAMP: usize = 0x820;
const GOT: u64 = TEXT + 0x2000;

#[derive(Clone, Copy, Debug)]
enum Change {
    None,
    Flat,
    ForceFlat,
    NoStub,
    WrongLibrary,
    WeakLibrary,
    AlternateOrdinal,
    WeakBind,
    WeakSymbol,
    Ambiguous,
    NonPointer,
    Addend,
    TrailingUnparsed,
    UnknownSymbol,
}

fn image(change: Change) -> Vec<u8> {
    fn w16(b: &mut [u8], at: usize, n: u16) {
        b[at..at + 2].copy_from_slice(&n.to_le_bytes());
    }
    fn w32(b: &mut [u8], at: usize, n: u32) {
        b[at..at + 4].copy_from_slice(&n.to_le_bytes());
    }
    fn w64(b: &mut [u8], at: usize, n: u64) {
        b[at..at + 8].copy_from_slice(&n.to_le_bytes());
    }
    fn name(b: &mut [u8], at: usize, s: &str) {
        b[at..at + s.len()].copy_from_slice(s.as_bytes());
    }
    fn command(kind: u32, len: usize) -> Vec<u8> {
        let mut b = vec![0; len];
        w32(&mut b, 0, kind);
        w32(&mut b, 4, len as u32);
        b
    }
    fn segment(
        seg: &str,
        section: &str,
        file: u64,
        location: u64,
        size: u64,
        kind: u32,
        prot: u32,
        table_index: u32,
        width: u32,
    ) -> Vec<u8> {
        let mut b = command(0x19, 152);
        name(&mut b, 8, seg);
        w64(&mut b, 24, TEXT + file);
        w64(&mut b, 32, if file == 0 { 0x2000 } else { 0x1000 });
        w64(&mut b, 40, file);
        w64(&mut b, 48, if file == 0 { 0x2000 } else { 0x1000 });
        w32(&mut b, 56, prot);
        w32(&mut b, 60, prot);
        w32(&mut b, 64, 1);
        name(&mut b, 72, section);
        name(&mut b, 88, seg);
        w64(&mut b, 104, TEXT + location);
        w64(&mut b, 112, size);
        w32(&mut b, 120, location as u32);
        w32(&mut b, 124, 2);
        w32(&mut b, 136, kind);
        w32(&mut b, 140, table_index);
        w32(&mut b, 144, width);
        b
    }

    let target_symbol = if matches!(change, Change::UnknownSymbol) {
        "_glDrawArrays"
    } else {
        SYMBOL
    };
    let stream_type = if matches!(change, Change::NonPointer) {
        0x52
    } else {
        0x51
    };
    let bind_flags = if matches!(change, Change::WeakBind) {
        0x41
    } else {
        0x40
    };
    let mut bind = vec![0x11, bind_flags];
    bind.extend_from_slice(target_symbol.as_bytes());
    bind.extend_from_slice(&[0, stream_type, 0x71, 0]);
    if matches!(change, Change::Addend) {
        bind.extend_from_slice(&[0x60, 1]);
    }
    bind.push(0x90);
    if matches!(change, Change::Ambiguous) {
        bind.extend_from_slice(&[0x3e, 0x71, 0, 0x90]);
    }
    bind.push(0);
    if matches!(change, Change::TrailingUnparsed) {
        bind.extend_from_slice(&[0x3e, 0x71, 0, 0x90, 0]);
    }

    let lib = if matches!(change, Change::WrongLibrary) {
        "/System/Library/Frameworks/OpenGL.framework/OpenGL"
    } else {
        GL
    };
    let dylib_cmd = if matches!(change, Change::WeakLibrary) {
        0x8000_0018
    } else {
        0xc
    };
    let mut dylib = command(dylib_cmd, (24 + lib.len() + 1 + 7) & !7);
    w32(&mut dylib, 8, 24);
    name(&mut dylib, 24, lib);
    let mut main = command(0x8000_0028, 24);
    w64(&mut main, 8, START as u64);
    let mut sym = command(0x2, 24);
    w32(&mut sym, 8, 0x1000);
    w32(&mut sym, 12, 1);
    w32(&mut sym, 16, 0x1020);
    w32(&mut sym, 20, target_symbol.len() as u32 + 2);
    let mut dsym = command(0xb, 80);
    w32(&mut dsym, 56, 0x1080);
    w32(&mut dsym, 60, 2);
    let mut dyld = command(0x8000_0022, 48);
    w32(&mut dyld, 16, 0x1100);
    w32(&mut dyld, 20, bind.len() as u32);
    let stub_kind = if matches!(change, Change::NoStub) {
        0
    } else {
        0x8000_0008
    };
    let mut cmds = vec![
        segment(
            "__TEXT",
            "__stubs",
            0,
            TRAMP as u64,
            12,
            stub_kind,
            5,
            0,
            12,
        ),
        segment("__DATA", "__got", 0x2000, 0x2000, 8, 6, 3, 1, 0),
        dylib,
        main,
        sym,
        dsym,
        dyld,
    ];
    if matches!(change, Change::AlternateOrdinal) {
        // A re-export command occupies an ordinal before OpenGLES, even
        // though the phase-1 compatibility parser doesn't model this command.
        let mut reexport = command(0x8000_001f, 64);
        w32(&mut reexport, 8, 24);
        name(&mut reexport, 24, "/usr/lib/libOther.dylib");
        cmds.insert(2, reexport);
    }
    let mut bytes = vec![0; 0x3000];
    w32(&mut bytes, 0, 0xfeed_facf);
    w32(&mut bytes, 4, 0x0100_000c);
    w32(&mut bytes, 12, 2);
    w32(&mut bytes, 16, cmds.len() as u32);
    w32(&mut bytes, 20, cmds.iter().map(|c| c.len() as u32).sum());
    let flags = match change {
        Change::Flat => 0,
        Change::ForceFlat => 0x180,
        _ => 0x80,
    };
    w32(&mut bytes, 24, flags);
    let mut next = 32;
    for c in cmds {
        bytes[next..next + c.len()].copy_from_slice(&c);
        next += c.len();
    }
    for (i, code) in [0xaa1e_03f3, 0x9400_0007, 0xaa13_03fe, 0xd65f_03c0]
        .into_iter()
        .enumerate()
    {
        w32(&mut bytes, START + i * 4, code);
    }
    for (i, code) in [0xd000_0010, 0xf940_0210, 0xd61f_0200]
        .into_iter()
        .enumerate()
    {
        w32(&mut bytes, TRAMP + i * 4, code);
    }
    w32(&mut bytes, 0x1000, 1);
    bytes[0x1004] = 1;
    w16(
        &mut bytes,
        0x1006,
        if matches!(change, Change::WeakSymbol) {
            0x140
        } else {
            0x100
        },
    );
    name(&mut bytes, 0x1021, target_symbol);
    bytes[0x1100..0x1100 + bind.len()].copy_from_slice(&bind);
    bytes
}

#[test]
fn diagnostic_marker_classic_function_uses_real_bound_pointer_but_keeps_x0() {
    let input = image(Change::None);
    let macho = wineglass_macho::parse(&input).unwrap();
    let mut m = load(&macho, &input, StubRegistry::new()).unwrap();
    assert_eq!(m.memory.read_u64(GOT).unwrap(), STUB_REGION_BASE);
    assert_eq!(
        m.call_guest_callback(TEXT + START as u64, &[0xdead], &[], 30),
        Ok(0xdead)
    );
    assert_eq!(
        m.stubs.log.total(),
        0,
        "marker arguments must not be recorded"
    );
    assert_eq!(m.memory.read_u64(GOT).unwrap(), STUB_REGION_BASE);
}

#[test]
fn diagnostic_marker_configuration_rejects_nonfunction_and_untrusted_imports() {
    for change in [
        Change::Flat,
        Change::ForceFlat,
        Change::NoStub,
        Change::WrongLibrary,
        Change::WeakLibrary,
        Change::AlternateOrdinal,
        Change::WeakBind,
        Change::WeakSymbol,
        Change::Ambiguous,
        Change::NonPointer,
        Change::Addend,
        Change::TrailingUnparsed,
        Change::UnknownSymbol,
    ] {
        let input = image(change);
        let macho = wineglass_macho::parse(&input).unwrap();
        let mut m = load(&macho, &input, StubRegistry::new()).unwrap();
        assert!(
            matches!(
                m.call_guest_callback(TEXT + START as u64, &[0xdead], &[], 30),
                Err(ExecError::UnknownImport { .. })
            ),
            "unexpected fallback for {change:?}"
        );
    }
}

#[test]
fn diagnostic_marker_explicit_handler_and_imported_data_are_not_skipped() {
    let input = image(Change::None);
    let macho = wineglass_macho::parse(&input).unwrap();
    let mut stubs = StubRegistry::new();
    stubs.register(SYMBOL, stub_handler(|_, _, _| StubOutcome::Return(17)));
    let mut m = load(&macho, &input, stubs).unwrap();
    assert_eq!(
        m.call_guest_callback(TEXT + START as u64, &[0xdead], &[], 30),
        Ok(17)
    );
    assert_eq!(m.stubs.log.total(), 1);
    let mut data = StubRegistry::new();
    data.register_data_word_u32(SYMBOL, 0x3256);
    let mut m = load(&macho, &input, data).unwrap();
    assert_eq!(m.memory.read_u32(STUB_REGION_BASE).unwrap(), 0x3256);
    assert!(matches!(
        m.call_guest_callback(TEXT + START as u64, &[0xdead], &[], 30),
        Err(ExecError::UnknownImport { .. })
    ));
}
