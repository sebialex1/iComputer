//! Public request and continuation types for bounded guest calls issued by native stubs.
use super::GuestMemory;
use std::{fmt, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestCallbackReturn {
    /// Integer return registers x0..x7.
    pub x: [u64; 8],
    /// Raw low 64 bits of FP/SIMD return registers v0..v7.
    pub fp: [u64; 8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestCallbackResult {
    /// Complete the original native call, returning x0.
    Return(u64),
    /// Run another callback in the same bounded native invocation.
    Call(GuestCallback),
    /// Stop the guest operation and unwind its callback frames.
    Fail(&'static str),
}

type Resume =
    dyn Fn(GuestCallbackReturn, &mut GuestMemory) -> GuestCallbackResult + Send + Sync + 'static;

/// A native stub's request to call a guest AArch64 ABI function and then
/// resume native code. Native handlers are not locked while guest code runs.
#[derive(Clone)]
pub struct GuestCallback {
    pub(crate) addr: u64,
    pub(crate) args: [u64; 8],
    pub(crate) fp_args: [u64; 8],
    pub(crate) resume: Arc<Resume>,
    pub(crate) scratch: Vec<u64>,
}

impl GuestCallback {
    pub fn new<F>(addr: u64, args: [u64; 8], resume: F) -> Self
    where
        F: Fn(GuestCallbackReturn, &mut GuestMemory) -> GuestCallbackResult + Send + Sync + 'static,
    {
        Self {
            addr,
            args,
            fp_args: [0; 8],
            resume: Arc::new(resume),
            scratch: Vec::new(),
        }
    }

    pub fn with_fp_args(mut self, args: [u64; 8]) -> Self {
        self.fp_args = args;
        self
    }

    /// Transfer an exclusively owned, live GuestMemory::allocate_scratch
    /// base to the runtime. It stays valid throughout chained calls and is
    /// released on return or unwind. Do not separately free it or return
    /// a pointer into it as the final result.
    pub fn with_scratch(mut self, base: u64) -> Self {
        self.scratch.push(base);
        self
    }
}

impl fmt::Debug for GuestCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuestCallback")
            .field("scratch_regions", &self.scratch.len())
            .finish_non_exhaustive()
    }
}

impl PartialEq for GuestCallback {
    fn eq(&self, other: &Self) -> bool {
        self.addr == other.addr
            && self.args == other.args
            && self.fp_args == other.fp_args
            && self.scratch == other.scratch
            && Arc::ptr_eq(&self.resume, &other.resume)
    }
}

impl Eq for GuestCallback {}
