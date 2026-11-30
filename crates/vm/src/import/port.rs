//! Native library modules (ADR 0217): Rust that builds a module of the pinned standard library
//! in place of executing its source.
//!
//! The import system finds and creates the module as it does for the source file: the path
//! finder's spec (origin, `cached`, the source loader), `__file__`, `__path__` of a package,
//! and the module in `sys.modules` while it initialises. Only the source loader's
//! `exec_module` differs: when a port is registered under the module's name, the file is the
//! pinned library's (or x2's own copy of it, ADR 0165) and the switch allows it, the loader
//! runs [`LibraryPort::exec`] on the module object instead of compiling and running the file.
//! `importlib.reload` reaches the same `exec_module` and runs the port again on the same
//! object. `get_code` still compiles the file, so `runpy` (`python -m`), `inspect` and
//! `pkgutil` see the upstream source.
//!
//! Ports run only when the process imports the pinned standard library: never with
//! `X2_STDLIB` set, nor with a library directory whose bootstrap digest is not the build's;
//! decided once per process (`PINNED`). `-X native_stdlib` (or `X2_NATIVE_STDLIB`) turns
//! every port, or the named ones, off for an interpreter ([`set_native_stdlib`]).

use std::path::Path;
use std::sync::LazyLock;

use abi::Value;
use compiler::cache::Blob;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::tuple::{self, Tuple};
use objects::{Gc, MethodDef, Name, NativeFn, PyResult, Rt, descr, string};

use crate::code::Code;
use crate::modules::text;
use crate::source::BlobImage;
use crate::{StateKey, VmThread, call, function, module};

/// A native library module: Rust that fills the module object of one upstream source file of
/// the pinned standard library. [`register_port`] enters it; the source loader runs it.
#[derive(Debug)]
pub struct LibraryPort {
    /// The module's dotted name (`"http.client"`).
    pub name: &'static str,
    /// The upstream module docstring, stored as `__doc__` before [`Self::exec`] runs; `None`
    /// for a module without one (`__doc__` stays as the import system set it).
    pub doc: Option<&'static str>,
    /// Implementation imports: `(attribute, module)` for each module the upstream source binds
    /// at module level only for its own use (`("ssl", "ssl")`), or `(attribute,
    /// "module:name")` for a name it imports from a module (`("_Random", "random:Random")`
    /// for `from random import Random as _Random`). The port does not import them:
    /// the module's `__getattr__` imports one when its attribute is first read and binds it,
    /// and the module's `__dir__` lists them.
    pub imports: &'static [(&'static str, &'static str)],
    /// The native modules the port is built on where the source imports them with a
    /// pure-Python fallback (`try: from _stat import * except ImportError: ...`). While
    /// `sys.modules` blocks one (holds `None`, as `test.support.import_helper.
    /// import_fresh_module(name, blocked=[...])` arranges), the source runs instead, so the
    /// module gets the source's fallback definitions.
    pub natives: &'static [&'static str],
    /// Builds the module's contents, in upstream order.
    pub exec: fn(&mut VmThread, &PortModule<'_>) -> PyResult<()>,
}

/// The module a [`LibraryPort`] fills.
#[derive(Clone, Copy)]
pub struct PortModule<'a> {
    /// The module object the source loader created, or the one `importlib.reload` re-executes,
    /// already holding the source module's import metadata, `__builtins__` and `__doc__`.
    pub module: Value,
    /// Its `__dict__`: the globals of the port's precompiled members.
    pub namespace: Gc<Dict>,
    /// The name code compiled from the module's file gets (`<frozen NAME>` for a module
    /// CPython freezes, else the file's path); precompiled members' code objects carry it, so
    /// tracebacks and `inspect.getsource` read the upstream file.
    pub filename: &'a str,
}

/// `-X native_stdlib`, `X2_NATIVE_STDLIB`: which registered ports an interpreter runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NativeStdlib {
    /// Every port runs (`on`, the default).
    #[default]
    On,
    /// No port runs (`off`): every module executes its upstream source.
    Off,
    /// The named modules execute their upstream source; the other ports run.
    Except(Vec<String>),
}

/// Registers `port` for this interpreter, replacing an earlier port of the same name. The
/// builtins crate registers its table once per interpreter at installation.
pub fn register_port(vm: &mut VmThread, port: &'static LibraryPort) {
    vm.shared_mut().library_ports.insert(port.name, port);
}

/// The interpreter's [`NativeStdlib`] setting: unbound for [`NativeStdlib::On`], `False` for
/// [`NativeStdlib::Off`], else the comma-separated names as a `str`.
static SWITCH: StateKey = StateKey::new("import.native_stdlib");

/// Applies the `-X native_stdlib` setting to `vm`; [`crate::program::configure`] calls it.
///
/// # Errors
/// `MemoryError` when the list of names cannot be stored.
pub fn set_native_stdlib(vm: &mut VmThread, setting: &NativeStdlib) -> PyResult<()> {
    let value = match setting {
        NativeStdlib::On => Value::UNBOUND,
        NativeStdlib::Off => Value::FALSE,
        NativeStdlib::Except(names) => string::from_str(&mut vm.rt, &names.join(","))?,
    };
    vm.set_state(&SWITCH, value);
    Ok(())
}

/// Whether this process imports the pinned standard library: no `X2_STDLIB`, and a library
/// directory that is the build's pin or a copy whose bootstrap digest is the build's
/// (ADR 0176). Ports replace exactly that library's files.
static PINNED: LazyLock<bool> = LazyLock::new(|| {
    std::env::var_os("X2_STDLIB").is_none() && super::STDLIB.frozen_bootstrap
});

/// The port the source loader runs for `module` (named `name`) loaded from `path`: registered,
/// allowed in this process and interpreter, and `path` is the pinned library's file for the
/// module or x2's own one.
pub(super) fn port_for(
    vm: &VmThread,
    module: Value,
    name: Value,
    path: &Path,
) -> Option<&'static LibraryPort> {
    if vm.interpreter().library_ports.is_empty() {
        return None;
    }
    Gc::<module::Module>::downcast(module)?;
    let port = vm.interpreter().library_ports.get(text(name)?.as_str()).copied()?;
    (*PINNED && enabled(vm, port.name) && is_upstream_file(port.name, path) && !blocked(vm, port))
        .then_some(port)
}

/// Whether `sys.modules` blocks one of `port`'s [`LibraryPort::natives`] (maps it to `None`).
fn blocked(vm: &VmThread, port: &LibraryPort) -> bool {
    if port.natives.is_empty() {
        return false;
    }
    let Some(modules) = Gc::<Dict>::downcast(vm.modules()) else {
        return false;
    };
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(modules, &mut cursor) {
        if value == Value::NONE && text(key).is_some_and(|name| port.natives.contains(&name.as_str())) {
            return true;
        }
    }
    false
}

/// Whether the interpreter's switch lets the port of `name` run.
fn enabled(vm: &VmThread, name: &str) -> bool {
    let setting = vm.state(&SWITCH);
    setting.is_unbound() || text(setting).is_some_and(|names| !names.split(',').any(|off| off == name))
}

/// Whether `path` is the file of module `name` in the pinned library (`<lib>/a/b.py` or
/// `<lib>/a/b/__init__.py`) or in x2's own library for it.
fn is_upstream_file(name: &str, path: &Path) -> bool {
    let (parent, leaf) = name.rsplit_once('.').unwrap_or(("", name));
    let mut directory = super::default_stdlib_path().to_path_buf();
    directory.extend(parent.split('.').filter(|part| !part.is_empty()));
    let owned = super::owned::overlay(&directory, name);
    [Some(directory), owned].into_iter().flatten().any(|directory| {
        path == directory.join(format!("{leaf}.py")) || path == directory.join(leaf).join("__init__.py")
    })
}

/// Runs `port` on `module`, loaded from `path`: sets `__builtins__` when missing (as executing
/// source does) and `__doc__` (unless `-OO`), installs the implementation-import hooks, then
/// runs [`LibraryPort::exec`].
pub(super) fn exec(
    vm: &mut VmThread,
    port: &'static LibraryPort,
    module: Value,
    path: &Path,
) -> PyResult<()> {
    let namespace = module::namespace(Gc::<module::Module>::downcast(module).expect("checked by port_for"));
    let key = vm.rt.name(Name::Builtins);
    if dict::lookup(&mut vm.rt, namespace, key)?.is_none() {
        let builtins = vm.builtins();
        dict::setitem(&mut vm.rt, namespace, key, builtins)?;
    }
    // `-OO` drops docstrings: the source module's `__doc__` stays `None`.
    if let Some(doc) = port.doc.filter(|_| crate::program::flags(vm).optimize < 2) {
        let doc = string::from_str(&mut vm.rt, doc)?;
        let key = vm.rt.name(Name::Doc);
        dict::setitem(&mut vm.rt, namespace, key, doc)?;
    }
    if !port.imports.is_empty() {
        let name = string::from_str(&mut vm.rt, port.name)?;
        let state = tuple::from_slice(&mut vm.rt, &[module, name])?;
        for (def, key) in [(&GETATTR, Name::GetAttr), (&DIR, Name::Dir)] {
            let hook = descr::new_native_function(&mut vm.rt, def, state)?;
            let key = vm.rt.name(key);
            dict::setitem(&mut vm.rt, namespace, key, hook)?;
        }
    }
    let filename = super::module_code_filename(Some(port.name), path);
    (port.exec)(vm, &PortModule { module, namespace, filename: &filename })
}

/// The module `__getattr__` of a port with implementation imports.
static GETATTR: MethodDef = MethodDef::method("__getattr__", NativeFn::OneArg(port_getattr));

/// The module `__dir__` of a port with implementation imports.
static DIR: MethodDef = MethodDef::method("__dir__", NativeFn::NoArgs(port_dir));

/// The module and the port of a `__getattr__`/`__dir__` hook, from its `(module, name)` state.
fn hook_state(vm: &VmThread, state: Value) -> (Value, Option<&'static LibraryPort>) {
    let state = Gc::<Tuple>::exact(state).expect("a port hook's state");
    let port = text(tuple::item(state, 1))
        .and_then(|name| vm.interpreter().library_ports.get(name.as_str()).copied());
    (tuple::item(state, 0), port)
}

/// `module.__getattr__(name)`: imports and binds the implementation import `name`; any other
/// name raises the `AttributeError` a module without `__getattr__` raises.
fn port_getattr(rt: &mut Rt, state: Value, name: Value) -> PyResult<Value> {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let (module, port) = hook_state(vm, state);
    let target = text(name).and_then(|wanted| {
        port?.imports.iter().find(|(attribute, _)| *attribute == wanted).map(|&(_, target)| target)
    });
    let Some(target) = target else {
        return Err(crate::modules::missing_attribute(&mut vm.rt, module, name)?);
    };
    // `module:name` is a name the source imports from a module (`from random import Random`).
    let (target, from) = target.split_once(':').map_or((target, None), |(module, name)| (module, Some(name)));
    let target = string::from_str(&mut vm.rt, target)?;
    let mut value = super::import_module(vm, target)?;
    if let Some(from) = from {
        let from = string::from_str(&mut vm.rt, from)?;
        value = objects::attribute::getattr(&mut vm.rt, value, from)?;
    }
    let namespace = module::namespace(Gc::<module::Module>::downcast(module).expect("a port's module"));
    dict::setitem(&mut vm.rt, namespace, name, value)?;
    Ok(value)
}

/// `module.__dir__()`: the namespace's keys without the two hooks, then the implementation
/// imports not bound yet (`dir()` sorts them).
fn port_dir(rt: &mut Rt, state: Value) -> PyResult<Value> {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let (module, port) = hook_state(vm, state);
    let namespace = module::namespace(Gc::<module::Module>::downcast(module).expect("a port's module"));
    let names = list::from_slice(&mut vm.rt, &[])?;
    let entries = Gc::<List>::downcast(names).expect("a new list");
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
        let hook = descr::native_def(value)
            .is_some_and(|def| core::ptr::eq(def, &GETATTR) || core::ptr::eq(def, &DIR));
        if !hook {
            list::append(&mut vm.rt, entries, key)?;
        }
    }
    for &(attribute, _) in port.map_or(&[][..], |port| port.imports) {
        let key = string::from_str(&mut vm.rt, attribute)?;
        if dict::lookup(&mut vm.rt, namespace, key)?.is_none() {
            list::append(&mut vm.rt, entries, key)?;
        }
    }
    Ok(names)
}

/// Loads a port's precompiled members from `blob`, an image the builtins build script
/// compiled and verified, naming every code object `filename` (the module's
/// [`PortModule::filename`]).
///
/// # Errors
/// `MemoryError` while building the code objects.
pub fn load_members(vm: &mut VmThread, blob: Blob, filename: &str) -> PyResult<Gc<Code>> {
    crate::code::load_named_blob(vm, BlobImage::private(blob), Some(filename))
}

/// Runs `code`, a port's precompiled members, with the port's module dict as globals and locals.
///
/// `code` is a module unit of `def` and `class` statements: each function and class is created
/// as the upstream module body creates it, with the module's globals and `__builtins__`.
///
/// # Errors
/// Whatever a decorator, default value or class body raises.
pub fn exec_members(vm: &mut VmThread, target: &PortModule<'_>, code: Gc<Code>) -> PyResult<()> {
    let namespace = target.namespace.value(&vm.rt);
    let key = vm.rt.name(Name::Builtins);
    let builtins = match dict::lookup(&mut vm.rt, target.namespace, key)? {
        Some(builtins) => match Gc::<module::Module>::downcast(builtins) {
            Some(module) => module::namespace(module).value(&vm.rt),
            None => builtins,
        },
        None => vm.builtins(),
    };
    let function = function::new(vm, code, namespace, builtins)?;
    call::run_with_locals(vm, function, namespace).map(drop)
}
