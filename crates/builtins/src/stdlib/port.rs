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
//! [`Globals`], as the source reads them.

pub mod members;
mod prepare;

use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Exc, Gc, PyResult, Rt, intern};
use vm::binding::{Name, Value};
use vm::{StateKey, VmThread};

/// Where a port's natives find its module's globals: the namespace the port last executed in
/// the interpreter (a reload executes in the same one; a fresh import of the module replaces
/// it). One `static` per port.
#[derive(Debug)]
pub struct Globals {
    state: StateKey,
}

impl Globals {
    /// The globals of the module `module`.
    pub const fn new(module: &'static str) -> Self {
        Self { state: StateKey::new(module) }
    }

    /// Makes `namespace` the one the natives read; the port's `exec` calls it first.
    pub fn bind(&'static self, vm: &mut VmThread, namespace: Gc<Dict>) {
        vm.set_state(&self.state, namespace.value(&vm.rt));
    }

    /// The module's namespace.
    ///
    /// # Errors
    /// `SystemError` before the port ran in this interpreter.
    pub fn namespace(&'static self, rt: &mut Rt) -> PyResult<Gc<Dict>> {
        // SAFETY: natives run in the VmThread whose runtime they receive.
        let held = unsafe { VmThread::from_rt(rt) }.state(&self.state);
        Gc::<Dict>::downcast(held).ok_or_else(|| rt.raise(Exc::SystemError, "the module is not initialized"))
    }

    /// The global `name`, read now.
    ///
    /// # Errors
    /// `NameError` when the module has no such global, as the source's read raises.
    pub fn get(&'static self, rt: &mut Rt, name: &'static Name) -> PyResult<Value> {
        let namespace = self.namespace(rt)?;
        let key = name.get(rt)?;
        let key = Gc::<Str>::exact(key).expect("names are exact strings");
        dict::get_str(namespace, key)
            .ok_or_else(|| rt.raise(Exc::NameError, format!("name '{}' is not defined", name.text())))
    }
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
