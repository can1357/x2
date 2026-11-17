//! Native `_uuid` (macOS): `generate_time_safe()` over libSystem's `uuid_generate_time(3)`.
//!
//! libSystem has no `uuid_generate_time_safe`, so the status is `None`, as in a CPython built
//! against the system library. Linux keeps it in `libuuid`, which x2 does not
//! link, so there `uuid.py` falls back to its pure-Python generators, as CPython built
//! without `libuuid` does.

use abi::Value;
use objects::{MethodDef, NativeFn, PyResult, Rt, bytes, tuple};
use vm::VmThread;

unsafe extern "C" {
    fn uuid_generate_time(out: *mut u8);
}

/// `(uuid bytes, None)`: the system generator does not report whether the UUID is safe.
fn generate_time_safe(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let mut uuid = [0u8; 16];
    // SAFETY: `uuid_t` is 16 writable bytes.
    unsafe { uuid_generate_time(uuid.as_mut_ptr()) };
    let data = bytes::from_bytes(rt, &uuid)?;
    tuple::from_slice(rt, &[data, Value::NONE])
}

static METHODS: &[MethodDef] = &[MethodDef::method(
    "generate_time_safe",
    NativeFn::NoArgs(generate_time_safe),
)];

/// Creates the native `_uuid` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_uuid")?;
    for def in METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    for (name, value) in [
        ("has_uuid_generate_time_safe", 0),
        ("has_stable_extractable_node", 0),
    ] {
        crate::module::add(vm, module, name, Value::int(value).expect("flag"))?;
    }
    Ok(module)
}
