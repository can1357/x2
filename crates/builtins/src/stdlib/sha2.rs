//! Native SHA-224, SHA-256, SHA-384 and SHA-512 constructors.

use abi::Value;
use objects::PyResult;
use vm::VmThread;

/// Creates the lazily imported `_sha2` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    super::hash::init(vm, "_sha2")
}
