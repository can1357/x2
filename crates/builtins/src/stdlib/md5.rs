//! Native MD5 constructor.

use abi::Value;
use objects::PyResult;
use vm::VmThread;

/// Creates the lazily imported `_md5` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    super::hash::init(vm, "_md5")
}
