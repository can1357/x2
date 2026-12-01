//! Shared pieces of the `asyncio` ports: the holders of the members files' Python methods,
//! module-level natives with Python signatures, and Python's operations spelled through the
//! attribute and call protocols.

use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Exc, MethodDef, Raised, attribute, intern, mro, number, tuple};
use vm::binding::{Bound, Signature, bind};
use vm::binding::{Gc, Name, PyResult, Rt, Value, protocol};
use vm::import::PortModule;
use vm::{StateKey, VmThread};

/// Declares the `Name`s a port looks up.
macro_rules! names {
    ($($id:ident = $text:literal;)*) => {
        $(
            #[doc = concat!("`", $text, "`.")]
            pub(super) static $id: vm::binding::Name = vm::binding::Name::new($text);
        )*
    };
}
pub(super) use names;

/// Declares the module globals a port's natives read at call time.
macro_rules! globals {
    ($module:literal: $($id:ident = $text:literal;)*) => {
        $(
            #[doc = concat!("The global `", $text, "` of `", $module, "`.")]
            static $id: vm::binding::protocol::Global = vm::binding::protocol::Global::new($module, $text);
        )*
    };
}
pub(super) use globals;

/// The `VmThread` around a native's `rt`.
pub(super) fn vm_of(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: every runtime handed to a native is the `rt` of a live `VmThread`.
    unsafe { VmThread::from_rt(rt) }
}

/// The small int `value`.
pub(super) const fn small(value: i64) -> Value {
    Value::int(value).expect("a small int")
}

/// Moves the holder classes `names` of the members file out of `target`'s namespace (their
/// entries stay, `None` until the Rust classes are bound) into the state `holders`, where [`held`] finds their functions while the Rust classes are built.
///
/// # Errors
/// Allocation failures.
pub(super) fn take_holders(
    vm: &mut VmThread,
    target: &PortModule<'_>,
    holders: &'static StateKey,
    names: &[&'static str],
) -> PyResult<()> {
    let found = dict::new(&mut vm.rt)?;
    let table = Gc::<Dict>::exact(found).expect("a new dict");
    for &name in names {
        let key = intern::intern_static(&mut vm.rt, name)?;
        let holder = dict::lookup(&mut vm.rt, target.namespace, key)?.unwrap_or(Value::NONE);
        dict::setitem(&mut vm.rt, table, key, holder)?;
        // The Rust class takes the holder's place in the namespace.
        dict::setitem(&mut vm.rt, target.namespace, key, Value::NONE)?;
    }
    vm.set_state(holders, found);
    Ok(())
}

/// The namespace entry `name` of the holder `class` (a class of the members file named as the
/// Rust class it lends Python methods to), as the class body bound it.
///
/// # Errors
/// `SystemError` when the members lack it.
pub(super) fn held(rt: &mut Rt, holders: &'static StateKey, class: &'static str, name: &'static str) -> PyResult<Value> {
    let table = Gc::<Dict>::exact(vm_of(rt).state(holders));
    let class_key = intern::intern_static(rt, class)?;
    let holder = table
        .and_then(|table| dict::get_str(table, Gc::<Str>::exact(class_key).expect("interned")))
        .and_then(Gc::<objects::Type>::downcast);
    let Some(holder) = holder else {
        return Err(rt.raise(Exc::SystemError, format!("the members lack the holder {class}")));
    };
    let key = intern::intern_static(rt, name)?;
    let key = Gc::<Str>::exact(key).expect("interned names are exact strings");
    mro::own_attribute(holder, key)
        .ok_or_else(|| rt.raise(Exc::SystemError, format!("the members lack {class}.{name}")))
}

/// `raise NotImplementedError`.
pub(super) fn not_implemented(rt: &mut Rt) -> Raised {
    rt.raise(Exc::NotImplementedError, objects::ErrArg::Empty)
}

/// `bool(value)`.
pub(super) fn truthy(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if value == Value::TRUE {
        return Ok(true);
    }
    if value == Value::FALSE || value.is_none() {
        return Ok(false);
    }
    number::truthy(rt, value)
}

/// `obj.name`.
pub(super) fn get(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<Value> {
    protocol::getattr(rt, obj, name)
}

/// `obj.name = value`.
pub(super) fn set(rt: &mut Rt, obj: Value, name: &'static Name, value: Value) -> PyResult<()> {
    protocol::setattr(rt, obj, name, value)
}

/// `getattr(obj, name, None)` as `Option`: `None` where the attribute is missing.
pub(super) fn get_opt(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<Option<Value>> {
    match protocol::getattr(rt, obj, name) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::AttributeError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// `obj.name(*args)`.
pub(super) fn call_method(rt: &mut Rt, obj: Value, name: &'static Name, args: &[Value]) -> PyResult<Value> {
    protocol::call_method(rt, obj, name, args, Value::NONE)
}

/// `callable(*args)`.
pub(super) fn call(rt: &mut Rt, callable: Value, args: &[Value]) -> PyResult<Value> {
    objects::call::call(rt, callable, args, Value::NONE)
}

/// The keyword-name tuple of `names`, for a call whose last `names.len()` arguments are
/// passed by keyword.
pub(super) fn kwnames(rt: &mut Rt, names: &[&'static Name]) -> PyResult<Value> {
    let mut keys = [Value::NONE; 8];
    for (slot, name) in keys.iter_mut().zip(names) {
        *slot = name.get(rt)?;
    }
    tuple::from_slice(rt, &keys[..names.len()])
}

/// `isinstance(value, class)`.
pub(super) fn isinstance(rt: &mut Rt, value: Value, class: Value) -> PyResult<bool> {
    objects::typeops::isinstance(rt, value, class)
}

/// Whether the exception instance `exc` is an instance of the builtin `kind`.
pub(super) fn is_exception(rt: &Rt, exc: Value, kind: Exc) -> bool {
    mro::is_subtype(rt.type_of(exc), rt.ty(kind.builtin()))
}

/// Runs `body` as the body of an `except` clause handling `exc`: `sys.exception()` is `exc`
/// meanwhile, and the handled exception before it afterwards.
pub(super) fn handling<R>(rt: &mut Rt, exc: Value, body: impl FnOnce(&mut Rt) -> R) -> R {
    let saved = vm_of(rt).top_handled();
    vm_of(rt).set_top_handled(exc);
    let result = abi::rooted(rt, 1, |rt, held| {
        held.set(0, saved);
        let result = body(rt);
        let saved = held[0];
        vm_of(rt).set_top_handled(saved);
        result
    });
    result
}

/// Makes the exception `pending` pending again, chaining the one `body` raised to it as the
/// interpreter chains an exception raised in an `except` or `finally` block.
pub(super) fn chain(rt: &mut Rt, pending: Value) -> Raised {
    static CONTEXT: Name = Name::new("__context__");
    let raised = rt.take_exception();
    if raised != pending && protocol::setattr(rt, raised, &CONTEXT, pending).is_err() {
        rt.clear_exception();
    }
    rt.raise_value(raised)
}

/// Runs `then` after `body` as `try: body finally: then` does.
pub(super) fn finally<R>(
    rt: &mut Rt,
    body: impl FnOnce(&mut Rt) -> PyResult<R>,
    then: impl FnOnce(&mut Rt) -> PyResult<()>,
) -> PyResult<R> {
    match body(rt) {
        Ok(value) => then(rt).map(|()| value),
        Err(_) => {
            let pending = rt.take_exception();
            let outcome = abi::rooted(rt, 1, |rt, held| {
                held.set(0, pending);
                let outcome = handling(rt, pending, then);
                (outcome, held[0])
            });
            match outcome {
                (Ok(()), pending) => Err(rt.raise_value(pending)),
                (Err(_), pending) => Err(chain(rt, pending)),
            }
        }
    }
}

/// `with cm: body`, as the interpreter runs it: `__exit__` and `__enter__` looked up on the
/// type, `__enter__` called, then `__exit__` with `(None, None, None)`, or with the exception
/// `body` raised (handled meanwhile), which it may suppress. `Ok(None)` when it did (execution
/// continues after the statement).
pub(super) fn with_block<R>(rt: &mut Rt, cm: Value, body: impl FnOnce(&mut Rt) -> PyResult<R>) -> PyResult<Option<R>> {
    static TRACEBACK: Name = Name::new("__traceback__");
    abi::rooted(rt, 2, |rt, held| {
        held.set(0, cm);
        let exit = special(rt, cm, objects::Name::Exit, true)?;
        held.set(1, exit);
        let cm = held[0];
        let enter = special(rt, cm, objects::Name::Enter, false)?;
        call(rt, enter, &[])?;
        match body(rt) {
            Ok(result) => {
                let exit = held[1];
                call(rt, exit, &[Value::NONE, Value::NONE, Value::NONE])?;
                Ok(Some(result))
            }
            Err(_) => {
                let pending = rt.take_exception();
                held.set(0, pending);
                let suppress = handling(rt, pending, |rt| -> PyResult<bool> {
                    let pending = held[0];
                    let kind = rt.type_of(pending).value(rt);
                    let traceback = protocol::getattr(rt, pending, &TRACEBACK)?;
                    let exit = held[1];
                    let outcome = call(rt, exit, &[kind, pending, traceback])?;
                    truthy(rt, outcome)
                });
                match suppress {
                    Ok(true) => Ok(None),
                    Ok(false) => Err(rt.raise_value(held[0])),
                    Err(_) => Err(chain(rt, held[0])),
                }
            }
        }
    })
}

/// The bound special method `name` of the context manager `cm`, or the interpreter's
/// `TypeError` (`exit`: the one for a missing `__exit__`).
fn special(rt: &mut Rt, cm: Value, name: objects::Name, exit: bool) -> PyResult<Value> {
    if let Some(method) = objects::slots::lookup_special(rt, cm, name)? {
        return Ok(method);
    }
    let kind = rt.type_name(cm).to_string();
    let detail = if exit { " (missed __exit__ method)" } else { "" };
    Err(rt.raise(Exc::TypeError, format!("'{kind}' object does not support the context manager protocol{detail}")))
}

/// A module-level native of a port: a Python function's signature bound by
/// [`vm::binding::signature::bind`], its receiver the module (whose globals it reads).
pub(super) struct ModuleFn<const N: usize> {
    /// The binding.
    pub(super) signature: Signature,
}

impl<const N: usize> ModuleFn<N> {
    /// Binds a call of the function.
    pub(super) fn bind<'a>(&self, rt: &mut Rt, args: &'a [Value], kwnames: Value) -> PyResult<Bound<'a, N>> {
        bind::<N>(rt, &self.signature, Value::UNBOUND, args, kwnames)
    }
}

/// `param` as bound: `None` for a defaulted parameter that was not passed.
pub(super) fn passed(param: Value) -> Option<Value> {
    (!param.is_missing()).then_some(param)
}

/// Binds the module-level natives `defs` in `target` (each under its name).
///
/// # Errors
/// Allocation failures.
pub(super) fn bind_natives(vm: &mut VmThread, target: &PortModule<'_>, defs: &'static [MethodDef]) -> PyResult<()> {
    for def in defs {
        let value = objects::descr::new_native_function(&mut vm.rt, def, target.module)?;
        let key = intern::intern_static(&mut vm.rt, def.name)?;
        dict::setitem(&mut vm.rt, target.namespace, key, value)?;
    }
    Ok(())
}

/// Binds `name` in `target`'s namespace.
///
/// # Errors
/// Allocation failures.
pub(super) fn bind_name(vm: &mut VmThread, target: &PortModule<'_>, name: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    dict::setitem(&mut vm.rt, target.namespace, key, value)
}

/// The global `name` of `target` as module code reads it while the module is built.
///
/// # Errors
/// `NameError` when it is unbound.
pub(super) fn lookup(vm: &mut VmThread, target: &PortModule<'_>, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    dict::lookup(&mut vm.rt, target.namespace, key)?
        .ok_or_else(|| vm.rt.raise(Exc::NameError, format!("name '{name}' is not defined")))
}

/// `module.name`.
///
/// # Errors
/// What the attribute read raises.
pub(super) fn read(rt: &mut Rt, module: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, module, key)
}

/// `import name` (a dotted name binds nothing here; the caller binds what the source binds).
///
/// # Errors
/// What the import raises.
pub(super) fn import(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    vm::import::import_module(vm, key)
}

/// `from . import name` in the package `asyncio`: the submodule `asyncio.name`.
///
/// # Errors
/// What the import raises.
pub(super) fn import_sibling(vm: &mut VmThread, target: &PortModule<'_>, name: &'static str, dotted: &'static str) -> PyResult<Value> {
    let module = import(vm, dotted)?;
    bind_name(vm, target, name, module)?;
    Ok(module)
}

/// A tuple of the strings `names` (an `__all__` tuple display).
///
/// # Errors
/// Allocation failures.
pub(super) fn str_tuple(rt: &mut Rt, names: &[&'static str]) -> PyResult<Value> {
    abi::rooted(rt, names.len(), |rt, held| {
        for (index, &name) in names.iter().enumerate() {
            let text = intern::intern_static(rt, name)?;
            held.set(index, text);
        }
        tuple::from_slice(rt, held)
    })
}

/// Binds the names of `order` that `target` lacks to `None`, so the module lists its globals
/// in the order the source binds them; the port then assigns each in place.
///
/// # Errors
/// Allocation failures.
pub(super) fn reserve(vm: &mut VmThread, target: &PortModule<'_>, order: &[&'static str]) -> PyResult<()> {
    crate::stdlib::port::reserve(vm, target.namespace, order)
}
