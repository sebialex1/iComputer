//! Guest memory, CPU state, and the phase-1 ARM64 interpreter spike.

pub mod cpu;
pub mod memory;
pub mod stubs;

pub use cpu::{CpuState, ExecError, Machine, RunOutcome, EXIT_SENTINEL};
pub use memory::GuestMemory;
pub use stubs::{stub_handler, ResolvedImport, StubHandler, StubRegistry, HEAP_BASE, HEAP_SIZE};
