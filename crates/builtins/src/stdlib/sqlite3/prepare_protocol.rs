//! `prepare_protocol.c`: `sqlite3.PrepareProtocol`, the protocol adapters are registered
//! for.

use abi::Value;
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, Type, native};

/// `pysqlite_PrepareProtocol`: no state.
struct PrepareProtocol;

// SAFETY: no GC references and nothing to release.
unsafe impl native::NativeObject for PrepareProtocol {}

/// `__doc__` of the type.
pub(super) const DOC: &str = "PEP 246 style object adaption protocol type.";

/// `object.__new__` (the type has no `tp_new`): any arguments, since `tp_init` is
/// overridden.
fn new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(rt, class, PrepareProtocol)
}

/// `pysqlite_prepare_protocol_init`: accepts and ignores any arguments.
const fn init(_: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// The namespace of `PrepareProtocol`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(init)),
];
