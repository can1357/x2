//! Native module initialisers and shared native functions.
//!
//! The import machinery ([`crate::import`]) decides when a registered native
//! module initialiser ([`crate::VmThread::register_native_initializer`]) runs.

pub mod predicates;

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
