//! Native SHA-1 constructor.

use abi::Value;
use objects::PyResult;
use vm::VmThread;

/// Creates the lazily imported `_sha1` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    super::hash::init(vm, "_sha1")
}
