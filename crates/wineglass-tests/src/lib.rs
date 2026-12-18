//! Integration-test helpers for iComputer/Wineglass phase 1.
//! Binary fixtures we own live in `fixtures/`; synthetic Mach-O builders
//! live next to the parser unit tests that need byte-level control.

use std::path::PathBuf;

// Re-exported so integration tests (and downstream fixture tools) have a
// single entry point to the phase-1 crates.
pub use wineglass_frameworks as frameworks;
pub use wineglass_graphics as graphics;
pub use wineglass_loader as loader;
pub use wineglass_macho as macho;
pub use wineglass_objc as objc;
pub use wineglass_runtime as runtime;

pub fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name)
}

pub fn load_fixture(name: &str) -> Vec<u8> {
    std::fs::read(fixture_path(name)).unwrap_or_else(|e| {
        panic!("read fixture {name}: {e} (rebuild via fixtures/build_hello.sh)")
    })
}
