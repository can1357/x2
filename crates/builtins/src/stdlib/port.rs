//! The port kit's builtins side (ADR 0217): native library modules, Rust that builds a module of
//! the pinned standard library in place of executing its source.
//!
//! A port is a [`vm::import::LibraryPort`] beside its Rust: the module's name, the upstream
//! docstring, its implementation imports and its `exec`, which fills the module in upstream
//! order through the [`vm::import::PortModule`] it receives: natives and values with
//! `crate::module::add` and friends, classes with `#[native(py, open)]`, and the members that
//! stay Python with [`members::instantiate`]. `stdlib::register` enters each port with
//! [`vm::import::register_port`]; the source loader runs it (docs/contracts/builtins.md,
//! "Native library modules"). A port's natives read its module's globals at call time through
//! [`global`], from their receiver's defining module, as the source reads them.

pub mod members;
pub mod methods;
pub mod ops;
mod prepare;

use objects::dict::{self, Dict};
use objects::list::List;
use objects::string::Str;
use objects::{Exc, Gc, PyResult, Rt, intern};
use vm::binding::{Name, Value, protocol};
use vm::import::PortModule;
use vm::{StateKey, VmThread};

/// The module whose port `exec` is running (innermost first): the owner of the globals that
/// data attributes and other code run while the module is built read, before the classes
/// carry their defining module ([`vm::binding::OpenClass::create`] records it after building).
static BUILDING: StateKey = StateKey::new("port.building");

/// Runs `build` as the body of the port `exec` of `target`: while it runs, [`building_global`]
/// and [`building_namespace`] read `target`'s globals. The previous module being built (an
/// outer port whose `exec` imported this one) is restored afterwards.
///
/// # Errors
/// What `build` raises.
pub fn building<R>(
    vm: &mut VmThread,
    target: &PortModule<'_>,
    build: impl FnOnce(&mut VmThread) -> PyResult<R>,
) -> PyResult<R> {
    let outer = vm.state(&BUILDING);
    vm.set_state(&BUILDING, target.module);
    let result = build(vm);
    vm.set_state(&BUILDING, outer);
    result
}

/// The namespace of the port module named `module` that `owner` belongs to
/// ([`vm::binding::protocol::defining_module_named`]): a port's native passes its receiver
/// (an instance or class of the port's classes, or the module itself for a module-level
/// native) and its module's name.
///
/// # Errors
/// `SystemError` when no port module of that name claims `owner`.
pub fn namespace(rt: &mut Rt, owner: Value, module: &str) -> PyResult<Gc<Dict>> {
    protocol::defining_module_named(rt, owner, module)
        .map(|(_, namespace)| namespace)
        .ok_or_else(|| rt.raise(Exc::SystemError, format!("the object belongs to no {module} module")))
}

/// The global `name` of the port module named `module` that `owner` belongs to, read now, as
/// the source's code reads a global of its own module (see [`namespace`]).
///
/// # Errors
/// `NameError` when the module has no such global; `SystemError` as [`namespace`].
pub fn global(rt: &mut Rt, owner: Value, module: &str, name: &'static Name) -> PyResult<Value> {
    let namespace = namespace(rt, owner, module)?;
    let key = name.get(rt)?;
    let key = Gc::<Str>::exact(key).expect("names are exact strings");
    dict::get_str(namespace, key)
        .ok_or_else(|| rt.raise(Exc::NameError, format!("name '{}' is not defined", name.text())))
}

/// The module being built ([`building`]).
///
/// # Errors
/// `SystemError` outside a port's `exec`.
fn building_module(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let module = unsafe { VmThread::from_rt(rt) }.state(&BUILDING);
    if module.is_unbound() || module == Value::NONE {
        return Err(rt.raise(Exc::SystemError, "no port module is being built"));
    }
    Ok(module)
}

/// The namespace of the module being built ([`building`]).
///
/// # Errors
/// `SystemError` outside a port's `exec`.
pub fn building_namespace(rt: &mut Rt) -> PyResult<Gc<Dict>> {
    let module = building_module(rt)?;
    let module = Gc::<vm::module::Module>::downcast(module).expect("a port's module");
    Ok(vm::module::namespace(module))
}

/// The global `name` of the module being built ([`building`]): for code that runs while a
/// port's classes are made (a data attribute's value), before they carry their module.
///
/// # Errors
/// As [`global`]; `SystemError` outside a port's `exec`.
pub fn building_global(rt: &mut Rt, name: &'static Name) -> PyResult<Value> {
    let namespace = building_namespace(rt)?;
    let key = name.get(rt)?;
    let key = Gc::<Str>::exact(key).expect("names are exact strings");
    dict::get_str(namespace, key)
        .ok_or_else(|| rt.raise(Exc::NameError, format!("name '{}' is not defined", name.text())))
}

/// Binds the names of `order` that `namespace` lacks to `None`, so a module the port builds
/// lists its globals in the order the source binds them (`vars()`): the port then assigns each
/// in place.
///
/// # Errors
/// Allocation failures.
pub fn reserve(vm: &mut VmThread, namespace: Gc<Dict>, order: &[&'static str]) -> PyResult<()> {
    for &name in order {
        let key = intern::intern_static(&mut vm.rt, name)?;
        if dict::lookup(&mut vm.rt, namespace, key)?.is_none() {
            dict::setitem(&mut vm.rt, namespace, key, Value::NONE)?;
        }
    }
    Ok(())
}

/// Leaves `namespace` in source order: the names the port did not bind (the import system's,
/// and those a reload keeps) first as they were, then the names of `order` it binds.
///
/// Each entry moves to the end in place, so its value stays reachable from the namespace when
/// the move rebuilds the table, which can collect: a value held only in Rust heap memory
/// meanwhile would be freed (docs/contracts/gc.md, rule G1).
///
/// # Errors
/// Allocation failures.
pub fn reorder(vm: &mut VmThread, namespace: Gc<Dict>, order: &[&'static str]) -> PyResult<()> {
    for &name in order {
        let key = intern::intern_static(&mut vm.rt, name)?;
        dict::move_to_end(&mut vm.rt, namespace, key, true)?;
    }
    Ok(())
}

/// Binds the global `name` of `namespace`.
///
/// # Errors
/// Allocation failures.
pub fn bind(vm: &mut VmThread, namespace: Gc<Dict>, name: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    dict::setitem(&mut vm.rt, namespace, key, value)
}

/// The global `name` of `namespace`, `None` when unbound.
///
/// # Errors
/// Allocation failures.
pub fn lookup(vm: &mut VmThread, namespace: Gc<Dict>, name: &'static str) -> PyResult<Option<Value>> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    dict::lookup(&mut vm.rt, namespace, key)
}

/// Removes the global `name` of `namespace` (`del name`), returning its value.
///
/// # Errors
/// Allocation failures.
pub fn take(vm: &mut VmThread, namespace: Gc<Dict>, name: &'static str) -> PyResult<Option<Value>> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    dict::remove(&mut vm.rt, namespace, key)
}

/// `import name`: the module.
///
/// # Errors
/// What the import raises.
pub fn import(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, name)?;
    vm::import::import_module(vm, name)
}

/// `from module import *` into `namespace`: the names of `module.__all__` when it has one,
/// else every name of its namespace that does not start with `_`, in its order.
///
/// # Errors
/// What reading `__all__` or one of its names raises.
pub fn star(vm: &mut VmThread, namespace: Gc<Dict>, module: Value) -> PyResult<()> {
    let all = intern::intern_static(&mut vm.rt, "__all__")?;
    if let Some(names) = objects::attribute::getattr_opt(&mut vm.rt, module, all)? {
        let names = objects::container::iter(&mut vm.rt, names)?;
        while let Some(name) = objects::container::next(&mut vm.rt, names)? {
            let value = objects::attribute::getattr(&mut vm.rt, module, name)?;
            dict::setitem(&mut vm.rt, namespace, name, value)?;
        }
        return Ok(());
    }
    let module = Gc::<vm::module::Module>::downcast(module).expect("an imported module");
    let source = vm::module::namespace(module);
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(source, &mut cursor) {
        if Gc::<Str>::downcast(key).is_some_and(public) {
            dict::setitem(&mut vm.rt, namespace, key, value)?;
        }
    }
    Ok(())
}

/// Whether `name` does not start with `_`: a name `import *` and `__all__` computations take.
pub fn public(name: Gc<Str>) -> bool {
    objects::string::len(name) == 0 || objects::string::code_point_at(name, 0) != u32::from('_')
}

/// The builtin `name`, as module code resolves a name its module does not bind.
///
/// # Errors
/// `NameError` when `builtins` has no such name.
pub fn builtin(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    let builtins = Gc::<Dict>::downcast(vm.builtins()).expect("the builtins namespace is a dict");
    let key = intern::intern_static(&mut vm.rt, name)?;
    dict::lookup(&mut vm.rt, builtins, key)?
        .ok_or_else(|| vm.rt.raise(Exc::NameError, format!("name '{name}' is not defined")))
}

/// The global `name` of `namespace` as module code reads it: the global, else the builtin.
///
/// # Errors
/// `NameError` when neither exists.
pub fn resolve(vm: &mut VmThread, namespace: Gc<Dict>, name: &'static str) -> PyResult<Value> {
    match lookup(vm, namespace, name)? {
        Some(value) => Ok(value),
        None => builtin(vm, name),
    }
}

/// `callable(*args)`.
///
/// # Errors
/// What the call raises.
pub fn call(vm: &mut VmThread, callable: Value, args: &[Value]) -> PyResult<Value> {
    objects::call::call(&mut vm.rt, callable, args, Value::NONE)
}

/// `callable(*args, **keywords)` with the keyword arguments `keywords` (names and values).
///
/// # Errors
/// What the call raises.
pub fn call_kw(
    vm: &mut VmThread,
    callable: Value,
    args: &[Value],
    keywords: &[(&'static str, Value)],
) -> PyResult<Value> {
    let count = args.len() + keywords.len();
    abi::rooted(vm, count + keywords.len(), |vm, held| {
        held.copy_from_slice(0, args);
        for (index, (_, value)) in keywords.iter().enumerate() {
            held.set(args.len() + index, *value);
        }
        for (index, (name, _)) in keywords.iter().enumerate() {
            let name = intern::intern_static(&mut vm.rt, name)?;
            held.set(count + index, name);
        }
        let names = objects::tuple::from_slice(&mut vm.rt, &held[count..])?;
        objects::call::call(&mut vm.rt, callable, &held[..count], names)
    })
}

/// `module.__name__` of the module being built (`target`), as the source's code reads
/// `__name__`: the name a namedtuple or class made by a port is created under.
///
/// # Errors
/// `NameError` when the namespace has no `__name__`.
pub fn module_name(vm: &mut VmThread, namespace: Gc<Dict>) -> PyResult<Value> {
    lookup(vm, namespace, "__name__")?.ok_or_else(|| vm.rt.raise(Exc::NameError, "name '__name__' is not defined"))
}

/// A new list of the strings `names`, as a list display of string literals makes.
///
/// # Errors
/// Allocation failures.
pub fn str_list(vm: &mut VmThread, names: &[&str]) -> PyResult<Gc<List>> {
    let list = objects::list::from_slice(&mut vm.rt, &[])?;
    let list = Gc::<List>::exact(list).expect("a new list");
    extend_strs(vm, list, names)?;
    Ok(list)
}

/// `list.extend(names)` for the strings `names`.
///
/// # Errors
/// Allocation failures.
pub fn extend_strs(vm: &mut VmThread, list: Gc<List>, names: &[&str]) -> PyResult<()> {
    for name in names {
        let text = objects::string::from_str(&mut vm.rt, name)?;
        objects::list::append(&mut vm.rt, list, text)?;
    }
    Ok(())
}

/// A constant a port builds: the literal data of a module (`token`'s numbers,
/// `_opcode_metadata`'s tables), written as a Rust `static` and made into new objects by
/// [`build`] each time the module is executed, as the source's literals are.
#[derive(Debug)]
pub enum Data {
    /// `None`.
    None,
    /// `True` or `False`.
    Bool(bool),
    /// An `int` that fits in an `i64`.
    Int(i64),
    /// A `str`.
    Str(&'static str),
    /// A `tuple` of the items.
    Tuple(&'static [Data]),
    /// A `list` of the items.
    List(&'static [Data]),
    /// A `dict` of the pairs, in order.
    Dict(&'static [(Data, Data)]),
    /// A `frozendict` of the pairs, in order.
    FrozenDict(&'static [(Data, Data)]),
}

/// A new object for `data` (strings that are identifiers are interned, as the compiler
/// interns such literals).
///
/// # Errors
/// Allocation failures; a `dict` key that is not hashable cannot occur in a port's data.
pub fn build(vm: &mut VmThread, data: &Data) -> PyResult<Value> {
    Ok(match data {
        Data::None => Value::NONE,
        Data::Bool(true) => Value::TRUE,
        Data::Bool(false) => Value::FALSE,
        Data::Int(value) => objects::int::from_i64(&mut vm.rt, *value)?,
        Data::Str(text) => {
            if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
                intern::intern_static(&mut vm.rt, text)?
            } else {
                objects::string::from_str(&mut vm.rt, text)?
            }
        }
        Data::Tuple(items) | Data::List(items) => abi::rooted(vm, items.len(), |vm, held| {
            for (index, item) in items.iter().enumerate() {
                let value = build(vm, item)?;
                held.set(index, value);
            }
            if matches!(data, Data::Tuple(_)) {
                objects::tuple::from_slice(&mut vm.rt, held)
            } else {
                objects::list::from_slice(&mut vm.rt, held)
            }
        })?,
        Data::Dict(pairs) | Data::FrozenDict(pairs) => {
            let made = dict::new(&mut vm.rt)?;
            let entries = Gc::<Dict>::exact(made).expect("a new dict");
            for (key, value) in *pairs {
                let key = build(vm, key)?;
                let value = build(vm, value)?;
                dict::setitem(&mut vm.rt, entries, key, value)?;
            }
            if matches!(data, Data::FrozenDict(_)) {
                dict::frozen_from_dict(&mut vm.rt, entries)?
            } else {
                made
            }
        }
    })
}

/// Binds each `(name, data)` of `values` in `namespace`, in order.
///
/// # Errors
/// As [`build`].
pub fn bind_data(vm: &mut VmThread, namespace: Gc<Dict>, values: &[(&'static str, &'static Data)]) -> PyResult<()> {
    for (name, data) in values {
        let value = build(vm, data)?;
        bind(vm, namespace, name, value)?;
    }
    Ok(())
}

/// Appends the values of the `**kwargs` dict `kwargs` (or nothing for `None`) to `args` and
/// returns the keyword-name tuple a call takes with them (`None` without keywords): a native
/// passing its `**kwargs` on, as `super().__new__(mcls, name, bases, namespace, **kwargs)`.
///
/// # Errors
/// Allocation failures.
pub fn spread_keywords(rt: &mut Rt, args: &mut Vec<Value>, kwargs: Value) -> PyResult<Value> {
    let Some(entries) = Gc::<Dict>::downcast(kwargs) else {
        return Ok(Value::NONE);
    };
    let mut names = Vec::with_capacity(dict::len(entries));
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(entries, &mut cursor) {
        args.push(value);
        names.push(key);
    }
    if names.is_empty() {
        return Ok(Value::NONE);
    }
    objects::tuple::from_slice(rt, &names)
}

/// `module.name`.
///
/// # Errors
/// What the attribute read raises.
pub fn attr(vm: &mut VmThread, module: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    objects::attribute::getattr(&mut vm.rt, module, key)
}

/// `hasattr(value, name)`.
///
/// # Errors
/// What the attribute read raises other than `AttributeError`.
pub fn has_attr(vm: &mut VmThread, value: Value, name: &'static str) -> PyResult<bool> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    Ok(objects::attribute::getattr_opt(&mut vm.rt, value, key)?.is_some())
}

/// `value.name = item`.
///
/// # Errors
/// What the attribute store raises.
pub fn set_attr(vm: &mut VmThread, value: Value, name: &'static str, item: Value) -> PyResult<()> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    objects::attribute::setattr(&mut vm.rt, value, key, item)
}

/// `value.name(*args)`.
///
/// # Errors
/// What the attribute read or the call raises.
pub fn call_method(vm: &mut VmThread, value: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let method = attr(vm, value, name)?;
    call(vm, method, args)
}

/// `value == text`.
///
/// # Errors
/// What the comparison raises.
pub fn equals(vm: &mut VmThread, value: Value, text: &str) -> PyResult<Value> {
    let text = objects::string::from_str(&mut vm.rt, text)?;
    objects::compare::rich_compare(&mut vm.rt, value, text, objects::compare::RichOp::Eq)
}

/// Runs `body` with new strings for `items`, held in GC root slots while `body` runs (a
/// collection while it allocates more would otherwise free them).
///
/// # Errors
/// Allocation failures and what `body` raises.
pub fn with_texts<R>(
    vm: &mut VmThread,
    items: &[&str],
    body: impl FnOnce(&mut VmThread, &[Value]) -> PyResult<R>,
) -> PyResult<R> {
    abi::rooted(vm, items.len(), |vm, held| {
        for (index, item) in items.iter().enumerate() {
            let text = objects::string::from_str(&mut vm.rt, item)?;
            held.set(index, text);
        }
        body(vm, held)
    })
}
