//! Native keyed, salted, personalized and tree-mode BLAKE2 constructors.

use abi::Value;
use objects::PyResult;
use vm::VmThread;

/// Creates the lazily imported `_blake2` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    super::hash::init(vm, "_blake2")
}
