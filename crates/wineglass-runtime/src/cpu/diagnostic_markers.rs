//! Optional diagnostic-only imports. Neither the marker text nor its pointer is needed.
//! Public contract: https://registry.khronos.org/OpenGL/extensions/EXT/EXT_debug_marker.txt

use super::Machine;

const OPEN_GLES: &str = "/System/Library/Frameworks/OpenGLES.framework/OpenGLES";
pub(super) const SYMBOLS: [&str; 3] = [
    "_glInsertEventMarkerEXT",
    "_glPushGroupMarkerEXT",
    "_glPopGroupMarkerEXT",
];

#[derive(Default)]
pub(super) struct DiagnosticMarkers {
    enabled: bool,
    addresses: [Option<u64>; SYMBOLS.len()],
    calls: [u64; SYMBOLS.len()],
}

impl Machine {
    /// Symbols with optional diagnostic behavior; this is not an advertised extension.
    pub const OPEN_GLES_DIAGNOSTIC_MARKERS: [&'static str; 3] = SYMBOLS;

    /// Host-loader-only opt-in for a function whose two-level ordinary Mach-O
    /// binding has been independently corroborated. The diagnostic library
    /// field in ResolvedImport alone is not proof.
    pub fn certify_opengles_diagnostic_marker(&mut self, addr: u64, proven_library: &str) {
        if proven_library != OPEN_GLES {
            return;
        }
        let Some(import) = self.stub_for_addr(addr) else {
            return;
        };
        if import.library.as_deref() != Some(OPEN_GLES) {
            return;
        }
        if let Some(i) = SYMBOLS.iter().position(|&s| s == import.name) {
            self.diagnostic_markers.addresses[i] = Some(addr);
            self.diagnostic_markers.enabled = true;
        }
    }

    #[inline]
    pub(super) fn skip_certified_gl_marker(&mut self, pc: u64, name: &str, lr: u64) -> bool {
        if !self.diagnostic_markers.enabled {
            return false;
        }
        let Some(i) = self
            .diagnostic_markers
            .addresses
            .iter()
            .position(|&at| at == Some(pc))
        else {
            return false;
        };
        if SYMBOLS[i] != name
            || self.stubs.has_handler(name)
            || self.stubs.data_word_u32(name).is_some()
        {
            return false;
        }
        let calls = &mut self.diagnostic_markers.calls[i];
        if *calls == 0 {
            eprintln!("[wineglass:diagnostic-marker] {name} call_site={lr:#x}");
        }
        *calls = calls.saturating_add(1);
        // Actual C void ABI: do not fabricate an integer or FP result.
        self.cpu.pc = lr;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CpuState, ExecError, GuestMemory, ResolvedImport, StubRegistry};

    #[test]
    fn exact_certified_markers_only_advance_pc_and_count_calls_without_payload() {
        let base = 0x1000;
        let mut mem = GuestMemory::new();
        mem.map_region(0x2000, 0x1000);
        mem.write_u32(0x2000, 123).unwrap();
        let imports = SYMBOLS
            .iter()
            .enumerate()
            .map(|(i, name)| ResolvedImport {
                name: (*name).into(),
                library: Some(OPEN_GLES.into()),
                stub_addr: base + i as u64 * 16,
                known: false,
            })
            .collect();
        let mut m = Machine::new(
            CpuState::new(base, 0x2900),
            mem,
            StubRegistry::new(),
            imports,
        );
        for (i, &name) in SYMBOLS.iter().enumerate() {
            let target = base + i as u64 * 16;
            m.cpu.pc = target;
            m.cpu.x[30] = 0x2004;
            assert!(
                matches!(m.step(), Err(ExecError::UnknownImport { name: observed, .. }) if observed == name)
            );
            m.certify_opengles_diagnostic_marker(target, OPEN_GLES);
            let log_count = m.stubs.log.total();
            for attempt in 0..2 {
                m.cpu.pc = target;
                m.cpu.x[30] = 0x2004 + 4 * attempt;
                m.cpu.x[0] = 17 + attempt;
                m.cpu.x[1] = u64::MAX; // Invalid pointer must never be dereferenced.
                m.cpu.fp[0] = 19 + attempt;
                m.cpu.fp_hi[0] = 20 + attempt;
                m.cpu.n = true;
                m.cpu.z = false;
                m.cpu.c = true;
                m.cpu.v = false;
                let saved = m.cpu.clone();
                assert_eq!(m.step(), Ok(None));
                assert_eq!(m.cpu.pc, saved.x[30]);
                assert_eq!(m.cpu.x, saved.x);
                assert_eq!(m.cpu.fp, saved.fp);
                assert_eq!(m.cpu.fp_hi, saved.fp_hi);
                assert_eq!(m.cpu.sp, saved.sp);
                assert_eq!(
                    (m.cpu.n, m.cpu.z, m.cpu.c, m.cpu.v),
                    (saved.n, saved.z, saved.c, saved.v)
                );
                assert_eq!(m.stubs.log.total(), log_count);
                assert_eq!(m.memory.read_u32(0x2000).unwrap(), 123);
            }
            assert_eq!(m.diagnostic_markers.calls[i], 2);
        }
    }
}
