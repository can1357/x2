//! Native-module initialisers.
//!
//! Native-module initialisers: the Rust-only table entry behind lazily created native
//! modules ([`crate::VmThread::register_native_initializer`]). The import machinery
//! ([`crate::import`]) decides when an entry runs; nothing here is visible to Python.

use abi::Value;
use objects::PyResult;

use crate::state::VmThread;

/// Creates a native module and returns it.
pub type NativeInit = fn(&mut VmThread) -> PyResult<Value>;

/// How a native module is initialised, as CPython's extension modules are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativePhase {
    /// Single-phase: one module object per interpreter, created on first import and reused.
    Single,
    /// Multi-phase: a fresh module object each time the import system creates one.
    Multi,
}

/// One registered native module.
#[derive(Clone, Copy, Debug)]
pub struct NativeModule {
    /// The initialiser.
    pub init: NativeInit,
    /// Its initialisation style.
    pub phase: NativePhase,
}
