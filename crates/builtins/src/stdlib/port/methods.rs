//! Native methods in precompiled classes (ADR 0228).
//!
//! A class whose members mostly stay Python is made by the port's members file, from the
//! upstream class statement: its namespace order, class attributes, docstring,
//! `__firstlineno__`, `__static_attributes__` and `__classcell__` are the source's by
//! construction. [`install`] then replaces the methods the port runs in Rust, each in place
//! (the namespace keeps its order), with a `method_descriptor` over the method's
//! `#[native(py, open)]` definition, named after the class as an open class's are. The
//! replaced Python functions are kept per interpreter: a native runs one of them through
//! [`original`] for inputs it does not handle in Rust, which is then exactly the source.
//!
//! Overrides keep working as for open classes: natives reach other methods through
//! `vm::binding::protocol`, and `Found::is` recognises a native's own definition.

use objects::tuple::{self, Tuple};
use objects::{Exc, Gc, MethodDef, PyResult, Rt, Type, descr, intern, mro};
use vm::binding::Value;
use vm::import::PortModule;
use vm::{StateKey, VmThread};

/// Replaces the methods `methods` (name and definition) of `class`, a class the port's members
/// made for `target`, with native methods, in place; the replaced functions are kept under
/// `originals`, in the order of `methods`, for [`original`]. `target` is recorded as the
/// class's defining module, whose globals the natives read
/// ([`vm::binding::protocol::defining_module`]).
///
/// # Errors
/// `SystemError` when `class` does not define one of the names itself; allocation failures.
pub fn install(
    vm: &mut VmThread,
    target: &PortModule<'_>,
    class: Value,
    methods: &[(&'static str, &'static MethodDef)],
    originals: &'static StateKey,
) -> PyResult<()> {
    let ty = Gc::<Type>::downcast(class).expect("members make classes");
    vm::binding::protocol::record_defining_module(&mut vm.rt, ty, target.module, target.namespace)?;
    // Every function is kept before the first is replaced: one taken out of the class is held
    // only by `kept`, and swapping a method can collect (docs/contracts/gc.md, rule G1). Until
    // then the class holds the functions `replaced` lists.
    let mut replaced = Vec::with_capacity(methods.len());
    for &(name, _) in methods {
        let key = intern::intern_static(&mut vm.rt, name)?;
        let text = Gc::<objects::string::Str>::exact(key).expect("names are exact strings");
        let Some(function) = mro::own_attribute(ty, text) else {
            return Err(vm
                .rt
                .raise(Exc::SystemError, format!("the members' class lacks {name}")));
        };
        replaced.push(function);
    }
    let kept = tuple::from_slice(&mut vm.rt, &replaced)?;
    vm.set_state(originals, kept);
    for &(name, def) in methods {
        let key = intern::intern_static(&mut vm.rt, name)?;
        let method = descr::new_open_method(&mut vm.rt, def)?;
        descr::set_method_owner(&vm.rt, method, ty);
        objects::attribute::setattr(&mut vm.rt, class, key, method)?;
    }
    Ok(())
}

/// The Python function [`install`] replaced at `index` of its `methods`, kept under
/// `originals`.
///
/// # Errors
/// `SystemError` if the port has not installed its methods in this interpreter.
pub fn original(rt: &mut Rt, originals: &'static StateKey, index: usize) -> PyResult<Value> {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let kept = unsafe { VmThread::from_rt(rt) }.state(originals);
    match Gc::<Tuple>::exact(kept) {
        Some(kept) if index < tuple::len(kept) => Ok(tuple::item(kept, index)),
        _ => Err(rt.raise(Exc::SystemError, "the port's methods are not installed")),
    }
}

/// Calls the Python function [`install`] replaced at `index` with `receiver` and `args`, as
/// the source's method runs.
///
/// # Errors
/// What the function raises.
pub fn call_original(
    rt: &mut Rt,
    originals: &'static StateKey,
    index: usize,
    receiver: Value,
    args: &[Value],
) -> PyResult<Value> {
    let function = original(rt, originals, index)?;
    objects::call::call_with_self(rt, function, receiver, args, Value::NONE)
}
