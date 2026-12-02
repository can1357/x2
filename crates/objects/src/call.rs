//! Calling: any callable ([`call`]), a callable with a receiver prepended
//! ([`call_with_self`]), special methods found in a type's slot table ([`call_slot`],
//! [`call_method_value`]) and methods by name ([`call_method`]).
//!
//! **The call hook.** Python functions run in `vm`. [`call`] hands exact Python functions to
//! the hook ([`Rt::call_kw`]) and handles every other callable here; `vm`'s hook in turn runs
//! Python functions itself and passes everything else back to [`call`], so neither side
//! loops.
//!
//! **Special methods.** A slot holds the class attribute an MRO lookup found. Calling it on
//! `self` follows CPython's `lookup_maybe_method` + call: a method-like descriptor
//! ([`TypeFlags::METHOD_DESCRIPTOR`]) is called with `self` prepended, any other descriptor
//! is bound through its type's `__get__` first, and a plain object is called as is.
//!
//! Per-type entry points used here: `descr::call_native`, `descr::BoundMethod::{function,
//! receiver}`, `typeops::call_type`.

use abi::{RootRange, Value};

use crate::attribute::getattr;
use crate::descr::{self, BoundMethod, NativeEntry, NativeFunction};
use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::names::{Name, Slot};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::typeobj::{Type, TypeFlags};
use crate::typeops;

/// Arguments that fit in the on-stack buffer of [`call_with_self`].
const INLINE_ARGS: usize = 8;

/// `callable(*args, **kwargs)`; `kwnames` is a `tuple` naming the trailing `args` passed by
/// keyword, or `Value::NONE` (vectorcall layout, see [`crate::runtime::CallHook`]).
pub fn call(rt: &mut Rt, callable: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    call_impl::<false>(rt, callable, args, kwnames)
}

/// As [`call`], certifying the call window only for the immediate native callee.
///
/// # Safety
/// This must be a direct dispatch from a published bytecode call site that precisely
/// roots the callee, arguments and keyword names. Native-to-native calls use [`call`].
pub unsafe fn call_from_frame(
    rt: &mut Rt,
    callable: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    call_impl::<true>(rt, callable, args, kwnames)
}

fn call_impl<const FROM_FRAME: bool>(
    rt: &mut Rt,
    callable: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    if callable.is_func() {
        return rt.call_kw(callable, args, kwnames);
    }
    if let Some(native) = Gc::<NativeFunction>::downcast(callable) {
        if FROM_FRAME {
            // SAFETY: only call_from_frame sets FROM_FRAME; the immediate call is rooted.
            return unsafe { descr::call_native_from_frame(rt, native, args, kwnames) };
        }
        return descr::call_native(rt, native, args, kwnames);
    }
    if let Some(bound) = Gc::<BoundMethod>::downcast(callable) {
        return call_with_self(rt, bound.function(), bound.receiver(), args, kwnames);
    }
    let ty = rt.type_of(callable);
    let Some(method) = ty.slot(Slot::Call) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("'{}' object is not callable", ty.display_name()),
        ));
    };
    if let Some(class) = Gc::<Type>::downcast(callable)
        && Some(method) == rt.ty(BuiltinType::Type).slot(Slot::Call)
    {
        return typeops::call_type(rt, class, args, kwnames);
    }
    rt.check_native_stack(" while calling a Python object")?;
    // Kept out of tail position: a `__call__` that is itself a callable instance re-enters
    // `call`, and a tail call would turn that chain into a loop the stack guard never sees.
    core::hint::black_box(call_method_value(rt, method, callable, args, kwnames))
}

/// `func(self_, *args, **kwargs)`: calls with a receiver prepended, without allocating for
/// up to [`INLINE_ARGS`] arguments.
pub fn call_with_self(
    rt: &mut Rt,
    func: Value,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let count = args.len() + 1;
    if count <= INLINE_ARGS {
        let mut buffer = [Value::NONE; INLINE_ARGS];
        buffer[0] = self_;
        buffer[1..count].copy_from_slice(args);
        return call(rt, func, &buffer[..count], kwnames);
    }
    let mut spilled = Vec::with_capacity(count);
    spilled.push(self_);
    spilled.extend_from_slice(args);
    // The copies live in Rust heap memory, so they are registered as roots (G1).
    let mut roots = RootRange::new(spilled.as_ptr(), spilled.len());
    // SAFETY: `roots` stays on this frame, unmoved, until it is unlinked below.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = call(rt, func, &spilled, kwnames);
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

/// Calls the class attribute `method` (typically a slot entry) on `self_`, binding it the
/// way attribute access on an instance would.
pub fn call_method_value(
    rt: &mut Rt,
    method: Value,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    // A resolved native wrapper or method descriptor already tells us how to bind.
    // Receiver and arity mismatches still take the generic path, which raises.
    if kwnames.is_none()
        && let Some(NativeEntry::Unbound { def, owner }) = descr::native_entry(method)
        && descr::receiver_fits(rt.type_of(self_), owner)
        && let Some(result) = descr::call_def(rt, def, self_, args)
    {
        return result;
    }
    let method_type = rt.type_of(method);
    // A JavaScript prototype method or open-class `__init__` takes `this` first, so a class
    // call `C(...)` without `new` initializes the instance it allocated.
    if method_type.has_flags(TypeFlags::METHOD_DESCRIPTOR) || descr::native_def(method).is_some_and(|def| def.js_receiver) {
        return call_with_self(rt, method, self_, args, kwnames);
    }
    if let Some(get) = method_type.slot(Slot::Get) {
        let owner = rt.type_of(self_).value(rt);
        let bound = call_method_value(rt, get, method, &[self_, owner], Value::NONE)?;
        return call(rt, bound, args, kwnames);
    }
    call(rt, method, args, kwnames)
}

/// Calls the special method `slot` of `type(self_)` with `args`; `Ok(None)` when the type
/// does not define it.
pub fn call_slot(rt: &mut Rt, slot: Slot, self_: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(method) = rt.type_of(self_).slot(slot) else {
        return Ok(None);
    };
    call_method_value(rt, method, self_, args, Value::NONE).map(Some)
}

/// [`call_slot`] for a special method without a slot of its own, found by a cached MRO
/// lookup ([`crate::mro::lookup_name_cached`]).
pub fn call_special(rt: &mut Rt, name: Name, self_: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(method) = crate::mro::lookup_name_cached(rt, rt.type_of(self_), name) else {
        return Ok(None);
    };
    call_method_value(rt, method, self_, args, Value::NONE).map(Some)
}

/// `obj.name(*args)`: full attribute lookup, then a call.
pub fn call_method(rt: &mut Rt, obj: Value, name: Name, args: &[Value]) -> PyResult<Value> {
    let name = rt.name(name);
    let method = getattr(rt, obj, name)?;
    call(rt, method, args, Value::NONE)
}
