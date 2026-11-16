//! Native SHA3 and SHAKE constructors.

use abi::Value;
use objects::PyResult;
use vm::VmThread;

/// Creates the lazily imported `_sha3` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    super::hash::init(vm, "_sha3")
}
