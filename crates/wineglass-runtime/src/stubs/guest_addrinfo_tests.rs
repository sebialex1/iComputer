use super::{GuestMemory, StubOutcome, StubRegistry};

#[test]
fn darwin_numeric_addrinfo_uses_darwin_ipv6_layout_and_the_guest_owns_the_list() {
    // All inputs are inert numeric text. This test never invokes a resolver.
    const HOST: u64 = 0x1100;
    const SERVICE: u64 = 0x1140;
    const HINTS: u64 = 0x1180;
    const OUT: u64 = 0x11c0;
    let mut memory = GuestMemory::new();
    memory.map_region(0x1000, 0x1000);
    memory.write_bytes(HOST, b"2001:db8::9\0").unwrap();
    memory.write_bytes(SERVICE, b"443\0").unwrap();
    memory.write_u32(HINTS, 0x1004).unwrap(); // AI_NUMERICHOST|AI_NUMERICSERV
    memory.write_u32(HINTS + 4, 30).unwrap(); // Darwin AF_INET6
    memory.write_u32(HINTS + 8, 1).unwrap(); // SOCK_STREAM
    let mut registry = StubRegistry::with_builtins();
    let call = |r: &mut StubRegistry, m: &mut GuestMemory, name, args: [u64; 4]| {
        r.dispatch(
            name,
            [args[0], args[1], args[2], args[3], 0, 0, 0, 0],
            0,
            0,
            0,
            m,
        )
    };
    assert_eq!(
        call(
            &mut registry,
            &mut memory,
            "_getaddrinfo",
            [HOST, SERVICE, HINTS, OUT]
        ),
        Some(StubOutcome::Return(0))
    );
    let head = memory.read_u64(OUT).unwrap();
    assert_ne!(head, 0);
    assert_eq!(memory.read_u32(head + 4).unwrap(), 30);
    assert_eq!(memory.read_u32(head + 8).unwrap(), 1);
    assert_eq!(memory.read_u32(head + 12).unwrap(), 6);
    assert_eq!(memory.read_u32(head + 16).unwrap(), 28);
    assert_eq!(memory.read_u64(head + 24).unwrap(), 0);
    assert_eq!(memory.read_u64(head + 40).unwrap(), 0);
    let addr = memory.read_u64(head + 32).unwrap();
    assert_eq!(
        memory.read_bytes(addr, 28).unwrap(),
        [
            28, 30, 1, 187, 0, 0, 0, 0, 0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 0,
            0, 0, 0
        ]
    );
    assert_eq!(
        call(
            &mut registry,
            &mut memory,
            "_freeaddrinfo",
            [head + 8, 0, 0, 0]
        ),
        Some(StubOutcome::Return(0))
    );
    assert!(
        memory.is_mapped(head, 48),
        "arbitrary interior pointers are not owners"
    );
    assert_eq!(
        call(&mut registry, &mut memory, "_freeaddrinfo", [head, 0, 0, 0]),
        Some(StubOutcome::Return(0))
    );
    assert!(!memory.is_mapped(head, 48));
}

#[test]
fn darwin_addrinfo_observer_sees_only_exact_published_named_endpoints() {
    use std::{
        net::SocketAddr,
        sync::{Arc, Mutex},
    };
    use wineglass_host::net::bounded_dns::DnsError;

    const HOST: u64 = 0x1100;
    const SERVICE: u64 = 0x1140;
    const HINTS: u64 = 0x1180;
    const OUT: u64 = 0x11c0;
    let lookup_calls = Arc::new(Mutex::new(Vec::new()));
    let results = Arc::new(Mutex::new(Vec::new()));
    let mut registry = StubRegistry::new();
    let seen = lookup_calls.clone();
    let published = results.clone();
    super::guest_addrinfo::install(
        &mut registry,
        move |name, port| {
            seen.lock().unwrap().push((name.to_owned(), port));
            if name == "denied.example.com" {
                return Err(DnsError::Denied);
            }
            let mut candidates = vec![SocketAddr::from(([192, 0, 2, 8], port))];
            if name != "v4-only.example.com" {
                let v6 = "2001:db8::cafe".parse().unwrap();
                candidates.push(SocketAddr::new(v6, port));
            }
            Ok(candidates)
        },
        move |name, address| published.lock().unwrap().push((name.to_owned(), address)),
    );
    let mut memory = GuestMemory::new();
    memory.map_region(0x1000, 0x1000);
    memory.write_bytes(SERVICE, b"443\0").unwrap();
    memory.write_u32(HINTS + 4, 2).unwrap(); // AF_INET
    memory.write_u32(HINTS + 8, 1).unwrap(); // SOCK_STREAM
    let invoke = |r: &mut StubRegistry, m: &mut GuestMemory, node, service, output| {
        r.dispatch(
            "getaddrinfo",
            [node, service, HINTS, output, 0, 0, 0, 0],
            0,
            0,
            0,
            m,
        )
        .unwrap()
    };

    memory.write_bytes(HOST, b"192.0.2.6\0").unwrap();
    assert_eq!(
        invoke(&mut registry, &mut memory, HOST, SERVICE, OUT),
        StubOutcome::Return(0)
    );
    assert_eq!(
        invoke(&mut registry, &mut memory, 0, SERVICE, OUT),
        StubOutcome::Return(0)
    );
    assert!(lookup_calls.lock().unwrap().is_empty());
    assert!(results.lock().unwrap().is_empty());

    memory.write_bytes(HOST, b"Named.Example.Com.\0").unwrap();
    assert_eq!(
        invoke(&mut registry, &mut memory, HOST, 0, OUT),
        StubOutcome::Return(0)
    );
    assert!(
        results.lock().unwrap().is_empty(),
        "address-only metadata is inert"
    );
    assert_eq!(
        invoke(&mut registry, &mut memory, HOST, SERVICE, 0x1fff),
        StubOutcome::ReturnWithErrno {
            value: 11,
            errno: 14
        }
    );
    assert_eq!(
        lookup_calls.lock().unwrap().len(),
        1,
        "invalid out pointer was checked before lookup"
    );
    memory.write_u32(HINTS + 8, 2).unwrap(); // SOCK_DGRAM only
    assert_eq!(
        invoke(&mut registry, &mut memory, HOST, SERVICE, OUT),
        StubOutcome::Return(0)
    );
    assert!(
        results.lock().unwrap().is_empty(),
        "datagram-only result is not a TCP permit"
    );
    memory.write_u32(HINTS + 8, 1).unwrap(); // SOCK_STREAM
    assert_eq!(
        invoke(&mut registry, &mut memory, HOST, SERVICE, OUT),
        StubOutcome::Return(0)
    );
    assert_eq!(
        *results.lock().unwrap(),
        [(
            "Named.Example.Com.".into(),
            "192.0.2.8:443".parse().unwrap()
        )]
    );

    memory.write_bytes(HOST, b"denied.example.com\0").unwrap();
    assert_eq!(
        invoke(&mut registry, &mut memory, HOST, SERVICE, OUT),
        StubOutcome::Return(4)
    );
    assert_eq!(memory.read_u64(OUT).unwrap(), 0);

    memory.write_u32(HINTS + 4, 30).unwrap();
    memory.write_bytes(HOST, b"v4-only.example.com\0").unwrap();
    assert_eq!(
        invoke(&mut registry, &mut memory, HOST, SERVICE, OUT),
        StubOutcome::Return(1)
    );
    assert_eq!(memory.read_u64(OUT).unwrap(), 0);

    let mut exhausted = GuestMemory::new();
    exhausted.map_region(0x1000, 0x1000);
    exhausted.map_region(0x6000_0000, 0x0800_0000); // Reserve all guest scratch space.
    exhausted
        .write_bytes(HOST, b"allocation.example.com\0")
        .unwrap();
    exhausted.write_bytes(SERVICE, b"443\0").unwrap();
    assert_eq!(
        invoke(&mut registry, &mut exhausted, HOST, SERVICE, OUT),
        StubOutcome::Return(6)
    );
    assert_eq!(exhausted.read_u64(OUT).unwrap(), 0);
    assert_eq!(
        results.lock().unwrap().len(),
        1,
        "no permit on denial, mismatch, or allocation failure"
    );
}

#[test]
fn darwin_addrinfo_offline_names_and_allocation_pressure_are_bounded() {
    const HOST: u64 = 0x1100;
    const OUT: u64 = 0x1180;
    let mut memory = GuestMemory::new();
    memory.map_region(0x1000, 0x1000);
    let mut registry = StubRegistry::with_builtins();
    memory.write_bytes(HOST, b"no-dns.example.com\0").unwrap();
    let lookup = |r: &mut StubRegistry, m: &mut GuestMemory| {
        r.dispatch("getaddrinfo", [HOST, 0, 0, OUT, 0, 0, 0, 0], 0, 0, 0, m)
            .unwrap()
    };
    assert_eq!(lookup(&mut registry, &mut memory), StubOutcome::Return(4));
    assert_eq!(memory.read_u64(OUT).unwrap(), 0);
    memory.write_bytes(HOST, b"192.0.2.6\0").unwrap();
    let mut heads = Vec::new();
    for _ in 0..32 {
        assert_eq!(lookup(&mut registry, &mut memory), StubOutcome::Return(0));
        heads.push(memory.read_u64(OUT).unwrap());
    }
    assert_eq!(lookup(&mut registry, &mut memory), StubOutcome::Return(6));
    assert_eq!(memory.read_u64(OUT).unwrap(), 0);
    for head in heads {
        registry.dispatch(
            "freeaddrinfo",
            [head, 0, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut memory,
        );
        assert!(!memory.is_mapped(head, 48));
    }
    assert_eq!(lookup(&mut registry, &mut memory), StubOutcome::Return(0));
}
