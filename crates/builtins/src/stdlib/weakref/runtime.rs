//! The collector-facing boundary, kept separate from Python weak-reference behavior.

use abi::Value;
use objects::weakref::{self, WeakKind, WeakRef};
use objects::{Gc, InstanceLayout, PyResult, Rt, Type};
use vm::VmThread;

pub(super) const fn layout() -> InstanceLayout {
    weakref::layout()
}

pub(super) fn allocate(
    rt: &mut Rt,
    class: Gc<Type>,
    referent: Value,
    callback: Value,
) -> PyResult<Value> {
    let kind = if callback.is_none() {
        // SAFETY: native builtins run only in a VmThread's runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        if vm.registered_type(&super::REFERENCE_TYPE) == Some(class) {
            WeakKind::BasicRef
        } else if vm.registered_type(&super::PROXY_TYPE) == Some(class)
            || vm.registered_type(&super::CALLABLE_PROXY_TYPE) == Some(class)
        {
            WeakKind::BasicProxy
        } else {
            WeakKind::Other
        }
    } else {
        WeakKind::Other
    };
    let reference = weakref::allocate(rt, class, referent, callback, kind)?;
    Ok(reference.value(rt))
}

pub(super) fn target(_rt: &Rt, reference: Value) -> Option<Value> {
    Gc::<WeakRef>::downcast(reference).and_then(|reference| reference.target())
}

pub(super) fn callback(reference: Value) -> Value {
    Gc::<WeakRef>::downcast(reference)
        .expect("weak reference")
        .callback()
        .unwrap_or(Value::NONE)
}

pub(super) fn hash(reference: Value) -> Option<i64> {
    let hash = Gc::<WeakRef>::downcast(reference)
        .expect("weak reference")
        .hash
        .get();
    (hash != -1).then_some(hash)
}

pub(super) fn set_hash(reference: Value, hash: i64) {
    Gc::<WeakRef>::downcast(reference)
        .expect("weak reference")
        .hash
        .set(hash);
}

pub(super) fn basic_ref(rt: &Rt, referent: Value) -> Option<Value> {
    weakref::basic(rt, referent, WeakKind::BasicRef).map(|reference| reference.value(rt))
}

pub(super) fn basic_proxy(rt: &Rt, referent: Value) -> Option<Value> {
    weakref::basic(rt, referent, WeakKind::BasicProxy).map(|reference| reference.value(rt))
}

pub(super) fn count(rt: &Rt, referent: Value) -> usize {
    weakref::count(rt, referent)
}

pub(super) fn references(rt: &mut Rt, referent: Value) -> PyResult<Value> {
    weakref::list(rt, referent)
}

pub(super) fn install(rt: &mut Rt, callback: fn(&mut Rt, Value, Value)) {
    rt.set_weakref_callback(callback);
}
