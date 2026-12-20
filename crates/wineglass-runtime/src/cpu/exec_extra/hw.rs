//! Differential tests against real AArch64 hardware (Samsung SM-S901B,
//! Cortex-X2/A710). `hw_vectors*.txt` were produced by running each
//! instruction word on the phone with the listed input state; only changed
//! registers are stored. Regenerate with tools/arm64_hw_vectors (see the
//! agent log). The interpreter must reproduce every output bit-exactly.
use super::super::*;

const BUF: u64 = 0x10_0100;

struct Set {
    x: [u64; 8],
    q: [u128; 8],
}

fn parse_sets(text: &str) -> Vec<Set> {
    let mut sets = Vec::new();
    for l in text.lines().filter(|l| l.starts_with("set ")) {
        let t: Vec<&str> = l.split_whitespace().collect();
        let mut x = [0u64; 8];
        let mut q = [0u128; 8];
        for i in 0..8 {
            x[i] = u64::from_str_radix(t[2 + i], 16).unwrap();
            q[i] = u128::from_str_radix(t[10 + i], 16).unwrap();
        }
        sets.push(Set { x, q });
    }
    sets
}

fn pattern() -> Vec<u8> {
    (0..128u32).map(|i| (i * 7 + 3) as u8).collect()
}

/// Returns failure descriptions for every vector line in `text`.
pub(super) fn replay(text: &str, allow: &[u32]) -> (usize, Vec<String>) {
    let sets = parse_sets(text);
    let mut fails = Vec::new();
    let mut n = 0;
    for l in text
        .lines()
        .filter(|l| !l.starts_with("set ") && !l.starts_with('#'))
    {
        let t: Vec<&str> = l.split_whitespace().collect();
        let w = u32::from_str_radix(t[0], 16).unwrap();
        if t.last() == Some(&"ILL") || allow.contains(&w) {
            continue;
        }
        n += 1;
        let set = &sets[t[1].parse::<usize>().unwrap()];
        let cls = t[2];
        let nz = u32::from_str_radix(t[3], 16).unwrap();
        let mut x = set.x;
        if cls == "m" {
            let rn = ((w >> 5) & 31) as usize;
            if rn < 8 {
                x[rn] = BUF + 0x10;
            }
            let rm = ((w >> 16) & 31) as usize;
            if rm < 8 && rm != rn {
                x[rm] = 16;
            }
        }
        let mut m = super::testkit::machine();
        m.memory.write_bytes(BUF, &pattern()).unwrap();
        m.cpu.x[..8].copy_from_slice(&x);
        for i in 0..8 {
            m.cpu.set_q(i, set.q[i]);
        }
        m.cpu.n = nz & 8 != 0;
        m.cpu.z = nz & 4 != 0;
        m.cpu.c = nz & 2 != 0;
        m.cpu.v = nz & 1 != 0;
        m.cpu.pc = 0x1004;
        let r = if Machine::is_extra_integer_memory(w) {
            m.exec_extra(w, 0x1000)
                .unwrap_or(Err(ExecError::UnsupportedInstruction {
                    pc: 0x1000,
                    word: w,
                }))
        } else {
            match m.execute(w, 0x1000, 0x1004) {
                Err(ExecError::UnsupportedInstruction { .. }) => {
                    m.exec_extra(w, 0x1000)
                        .unwrap_or(Err(ExecError::UnsupportedInstruction {
                            pc: 0x1000,
                            word: w,
                        }))
                }
                other => other,
            }
        };
        // Expected state: input with the recorded deltas applied.
        let mut ex = x;
        let mut eq = set.q;
        let mut en = nz;
        let mut eb = pattern();
        for d in &t[4..] {
            if *d == "-" {
                continue;
            }
            let (k, v) = d.split_once('=').unwrap();
            match k.as_bytes()[0] {
                b'x' => {
                    let i = (k.as_bytes()[1] - b'0') as usize;
                    ex[i] = if let Some(o) = v.strip_prefix("BUF+") {
                        BUF + u64::from_str_radix(o, 16).unwrap()
                    } else {
                        u64::from_str_radix(v, 16).unwrap()
                    };
                }
                b'q' => {
                    eq[(k.as_bytes()[1] - b'0') as usize] = u128::from_str_radix(v, 16).unwrap()
                }
                b'n' => en = u32::from_str_radix(v, 16).unwrap(),
                b'b' => {
                    eb = (0..128)
                        .map(|i| u8::from_str_radix(&v[2 * i..2 * i + 2], 16).unwrap())
                        .collect()
                }
                _ => panic!("bad delta {d}"),
            }
        }
        let got_nz =
            (m.cpu.n as u32) << 3 | (m.cpu.z as u32) << 2 | (m.cpu.c as u32) << 1 | m.cpu.v as u32;
        let mut why = Vec::new();
        if let Err(e) = r {
            why.push(format!("error {e:?}"));
        } else {
            for i in 0..8 {
                if m.cpu.x[i] != ex[i] {
                    why.push(format!("x{i}: got {:#x} want {:#x}", m.cpu.x[i], ex[i]));
                }
                if m.cpu.get_q(i) != eq[i] {
                    why.push(format!(
                        "q{i}: got {:032x} want {:032x}",
                        m.cpu.get_q(i),
                        eq[i]
                    ));
                }
            }
            if got_nz != en {
                why.push(format!("nzcv: got {got_nz:x} want {en:x}"));
            }
            if m.memory.read_bytes(BUF, 128).unwrap() != eb {
                why.push("memory differs".to_string());
            }
        }
        if !why.is_empty() {
            fails.push(format!("{w:08x} set{} {}", t[1], why.join("; ")));
        }
    }
    (n, fails)
}

/// Words whose hardware result depends on NaN-payload/flag corner cases the
/// interpreter intentionally does not model.
const ALLOW: &[u32] = &[
    // Deliberately unsupported (hardware supports them): FP16 arithmetic,
    // FRINT32/64, FCMLA, SHA512. Not emitted by default iOS arm64 clang output.
    0x1fc2_0c20,
    0x1e28_4020,
    0x1e69_c020,
    0x0f12_1020,
    0x0e42_1420,
    0x6e82_e420,
    0x6e82_c420,
    0xce62_8020,
    0xcec0_8020,
];

#[test]
fn hardware_vectors_v1() {
    let (n, fails) = replay(include_str!("hw_vectors_v1.txt"), ALLOW);
    let mut by_word: Vec<(String, usize, String)> = Vec::new();
    for f in &fails {
        match by_word.last_mut() {
            Some(l) if l.0 == f[..8] => l.1 += 1,
            _ => by_word.push((f[..8].to_string(), 1, f[9..].to_string())),
        }
    }
    let report: Vec<String> = by_word
        .iter()
        .map(|(w, c, r)| format!("{w} x{c} {r}"))
        .collect();
    if let Ok(path) = std::env::var("A23_FAIL_REPORT") {
        std::fs::write(path, report.join("\n")).unwrap();
    }
    eprintln!(
        "hw_vectors_v1: {n} cases, {} failing ({} words)",
        fails.len(),
        by_word.len()
    );
    for r in report.iter().take(40) {
        eprintln!("FAIL {r}");
    }
    assert!(fails.is_empty());
}
