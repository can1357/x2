//! `abc`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.4; ADR 0217).
//!
//! `ABCMeta` and `ABC` are `#[native(py, open)]` classes over the native `_abc`, whose
//! functions the module also binds (`from _abc import ...`); `ABCMeta.__new__` calls
//! `_abc_init` through the module's globals, as the source does. `ABCMeta`'s other methods
//! stay the source's Python, from the members file's `ABCMeta` holder: `register`,
//! `__instancecheck__` and `__subclasscheck__` must be frames of `abc` (`typing` allows
//! protocol subclass checks only when called from `abc` or `functools`), and the debugging
//! helpers (`_dump_registry`, `_abc_registry_clear`, `_abc_caches_clear`). `abstractmethod`,
//! `abstractclassmethod`, `abstractstaticmethod`, `abstractproperty` and
//! `update_abstractmethods` are Python in `abc_/members.py` too.

use objects::{Gc, PyResult, Rt, dict, mro};
use vm::VmThread;
use vm::binding::{Name, This, Value, native, protocol};
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, global, import, members, reserve, spread_keywords};

/// The `abc` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "abc",
    doc: Some("Abstract Base Classes (ABCs) according to PEP 3119."),
    imports: &[],
    natives: &["_abc"],
    exec,
};

/// The `ABCMeta` holder of the members file, whose debugging helpers the Rust class takes.
static HOLDER: vm::StateKey = vm::StateKey::new("abc.holder");

/// The names `from _abc import ...` binds.
const FROM_ABC: [&str; 8] = [
    "get_cache_token",
    "_abc_init",
    "_abc_register",
    "_abc_instancecheck",
    "_abc_subclasscheck",
    "_get_dump",
    "_reset_registry",
    "_reset_caches",
];

/// The module's names in the order the source binds them.
const ORDER: [&str; 15] = [
    "abstractmethod",
    "abstractclassmethod",
    "abstractstaticmethod",
    "abstractproperty",
    "get_cache_token",
    "_abc_init",
    "_abc_register",
    "_abc_instancecheck",
    "_abc_subclasscheck",
    "_get_dump",
    "_reset_registry",
    "_reset_caches",
    "ABCMeta",
    "update_abstractmethods",
    "ABC",
];

static NEW: Name = Name::new("__new__");
static ABC_INIT: Name = Name::new("_abc_init");
static REGISTER: Name = Name::new("register");
static INSTANCECHECK: Name = Name::new("__instancecheck__");
static SUBCLASSCHECK: Name = Name::new("__subclasscheck__");
static DUMP_REGISTRY: Name = Name::new("_dump_registry");
static REGISTRY_CLEAR: Name = Name::new("_abc_registry_clear");
static CACHES_CLEAR: Name = Name::new("_abc_caches_clear");

/// Builds `abc` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    members::instantiate(vm, target, &members::ABC_)?;
    let key = objects::intern::intern_static(&mut vm.rt, "ABCMeta")?;
    let holder = dict::lookup(&mut vm.rt, namespace, key)?.unwrap_or(Value::NONE);
    vm.set_state(&HOLDER, holder);
    let instancecheck = held(&mut vm.rt, &INSTANCECHECK)?;
    let subclasscheck = held(&mut vm.rt, &SUBCLASSCHECK)?;
    super::abc::bind_checks(vm, namespace, instancecheck, subclasscheck);
    dict::setitem(&mut vm.rt, namespace, key, Value::NONE)?;
    let native = import(vm, "_abc")?;
    for name in FROM_ABC {
        let value = attr(vm, native, name)?;
        bind(vm, namespace, name, value)?;
    }
    let meta = AbcMeta::PY.create(vm, target)?;
    bind(vm, namespace, "ABCMeta", meta)?;
    let abc = Abc::PY.create(vm, target)?;
    bind(vm, namespace, "ABC", abc)
}

/// The function `name` of the members file's `ABCMeta` holder.
fn held(rt: &mut Rt, name: &'static Name) -> PyResult<Value> {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let holder = unsafe { VmThread::from_rt(rt) }.state(&HOLDER);
    let holder = Gc::<objects::Type>::downcast(holder)
        .ok_or_else(|| rt.raise(objects::Exc::SystemError, "abc members are not instantiated"))?;
    let key = name.get(rt)?;
    let key = Gc::<objects::string::Str>::exact(key).expect("names are exact strings");
    mro::own_attribute(holder, key)
        .ok_or_else(|| rt.raise(objects::Exc::SystemError, format!("abc members lack {}", name.text())))
}

/// `_abc.<name>(args...)` through the global of the `abc` module `owner` belongs to.
fn call_global(rt: &mut Rt, owner: Value, name: &'static Name, args: &[Value]) -> PyResult<Value> {
    let function = global(rt, owner, "abc", name)?;
    objects::call::call(rt, function, args, Value::NONE)
}

/// `abc.ABCMeta`.
pub(super) struct AbcMeta;

#[native(py, open, module = "abc", name = "ABCMeta", firstlineno = 92, bases = ["builtins.type"],
         doc = "Metaclass for defining Abstract Base Classes (ABCs).\n\nUse this metaclass to create an ABC.  An ABC can be subclassed\ndirectly, and then acts as a mix-in class.  You can also register\nunrelated concrete classes (even built-in classes) and unrelated\nABCs as 'virtual subclasses' -- these and their descendants will\nbe considered subclasses of the registering ABC by the built-in\nissubclass() function, but the registering ABC won't show up in\ntheir MRO (Method Resolution Order) nor will method\nimplementations defined by the registering ABC be callable (not\neven via super()).\n")]
impl AbcMeta {
    /// A class with the ABC bookkeeping (`_abc_init`).
    #[native(signature = "(mcls, name, bases, namespace, /, **kwargs)")]
    fn __new__(this: This, rt: &mut Rt, name: Value, bases: Value, namespace: Value, kwargs: Value) -> PyResult<Value> {
        let mcls = this.value();
        let found = protocol::super_method(rt, Self::PY, Self::PY___NEW__, mcls, &NEW)?;
        let mut args = vec![mcls, name, bases, namespace];
        let kwnames = spread_keywords(rt, &mut args, kwargs)?;
        let cls = found.call(rt, &args, kwnames)?;
        call_global(rt, mcls, &ABC_INIT, &[cls])?;
        Ok(cls)
    }

    /// `register` of the members file: a Python method, so `_abc_register`'s subclass checks
    /// see a frame of `abc` as their caller, as `typing`'s protocol checks require.
    #[native(attr)]
    fn register(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &REGISTER)
    }

    /// `__instancecheck__` of the members file (a Python frame of `abc`, as `register`).
    #[native(attr)]
    fn __instancecheck__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &INSTANCECHECK)
    }

    /// `__subclasscheck__` of the members file (a Python frame of `abc`, as `register`).
    #[native(attr)]
    fn __subclasscheck__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &SUBCLASSCHECK)
    }

    /// `_dump_registry` of the members file.
    #[native(attr)]
    fn _dump_registry(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &DUMP_REGISTRY)
    }

    /// `_abc_registry_clear` of the members file.
    #[native(attr)]
    fn _abc_registry_clear(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &REGISTRY_CLEAR)
    }

    /// `_abc_caches_clear` of the members file.
    #[native(attr)]
    fn _abc_caches_clear(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &CACHES_CLEAR)
    }
}

/// `abc.ABC`.
pub(super) struct Abc;

#[native(py, open, module = "abc", name = "ABC", firstlineno = 184, metaclass = AbcMeta,
         doc = "Helper class that provides a standard way to create an ABC using\ninheritance.\n")]
impl Abc {
    /// No instance dict.
    #[native(attr)]
    fn __slots__(rt: &mut Rt) -> PyResult<Value> {
        objects::tuple::from_slice(rt, &[])
    }
}
