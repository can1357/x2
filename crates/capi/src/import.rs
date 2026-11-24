//! The import API (CPython 3.15.2 `Python/import.c`, `Include/import.h`,
//! `Include/cpython/import.h`).
//!
//! Imports go through x2's import system (`vm::import`): `PyImport_ImportModuleLevelObject`
//! is the native `__import__`, `PyImport_Import` calls the `__import__` of the running frame's
//! builtins (the interpreter's under a TS/JS frame, whose builtins are the JS globals).
//! `sys.modules` is the interpreter's module table (`VmThread::modules`). x2 has no
//! frozen modules and no init table: `PyImport_ImportFrozenModule*` returns 0 and
//! `PyImport_AppendInittab`/`PyImport_ExtendInittab` are fatal after start-up, as in CPython.

#![expect(
    non_camel_case_types,
    clippy::used_underscore_items,
    reason = "CPython C API names"
)]

use core::ffi::{c_char, c_int, c_long};
use core::ptr::{null, null_mut};

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{
    Exc, Gc, Name, PyResult, Rt, Slot, attribute, call, container, intern, list, string,
};
use vm::VmThread;
use vm::module::Module;

use crate::ffi::PyObject;
use crate::module::{bad_internal_call, repr_text, text_value, type_name_of};
use crate::{mirror, refcnt};

use crate::codecs::PyUnicode_DecodeFSDefault;

unsafe extern "C" {
    fn PyEval_GetGlobals() -> *mut PyObject;
}

/// An init function (`PyInit_*`).
pub type InitFunc = Option<unsafe extern "C" fn() -> *mut PyObject>;

/// An entry of the init table (`struct _inittab`).
#[repr(C)]
pub struct _inittab {
    /// Module name (ASCII), or NULL at the end.
    pub name: *const c_char,
    /// Its init function.
    pub initfunc: InitFunc,
}

/// A frozen module (`struct _frozen`).
#[repr(C)]
pub struct _frozen {
    /// Module name (ASCII), or NULL at the end.
    pub name: *const c_char,
    /// Marshalled code.
    pub code: *const u8,
    /// Size of `code`.
    pub size: c_int,
    /// True for a package.
    pub is_package: c_int,
}

static mut EMPTY_INITTAB: [_inittab; 1] = [_inittab {
    name: null(),
    initfunc: None,
}];
static mut EMPTY_FROZEN: [_frozen; 1] = [_frozen {
    name: null(),
    code: null(),
    size: 0,
    is_package: 0,
}];

/// `PyImport_Inittab`: the (empty) table of built-in extension modules.
#[unsafe(no_mangle)]
pub static mut PyImport_Inittab: *mut _inittab = (&raw mut EMPTY_INITTAB).cast();

/// `PyImport_FrozenModules`: the (empty) table of frozen modules.
#[unsafe(no_mangle)]
pub static mut PyImport_FrozenModules: *const _frozen = (&raw const EMPTY_FROZEN).cast();

/// `PyImport_LAZY_ALL`.
const LAZY_ALL: c_int = 1;

/// The interpreter's module table (`get_modules_dict(tstate, false)`).
fn modules(vm: &mut VmThread) -> PyResult<Value> {
    let modules = vm.modules();
    if modules.is_heap() {
        Ok(modules)
    } else {
        Err(vm.rt.raise(Exc::RuntimeError, "unable to get sys.modules"))
    }
}

/// `PyMapping_GetOptionalItem(mapping, key)`.
fn mapping_get(rt: &mut Rt, mapping: Value, key: Value) -> PyResult<Option<Value>> {
    if let Some(table) = Gc::<Dict>::exact(mapping) {
        return dict::lookup(rt, table, key);
    }
    match container::getitem(rt, mapping, key) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::KeyError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// `import_get_module`: `sys.modules.get(name)`.
fn get_module(vm: &mut VmThread, name: Value) -> PyResult<Option<Value>> {
    let table = modules(vm)?;
    mapping_get(&mut vm.rt, table, name)
}

/// `import_add_module`: the module `sys.modules[name]`, created and inserted when missing or
/// not a module.
fn add_module(vm: &mut VmThread, name: Value) -> PyResult<Value> {
    let table = modules(vm)?;
    if let Some(found) = mapping_get(&mut vm.rt, table, name)?
        && Gc::<Module>::downcast(found).is_some()
    {
        return Ok(found);
    }
    let module = vm::module::new(&mut vm.rt, name)?.value(&vm.rt);
    container::setitem(&mut vm.rt, table, name, module)?;
    Ok(module)
}

/// `remove_module`: `del sys.modules[name]`, ignoring a missing entry.
fn remove_module(vm: &mut VmThread, name: Value) {
    let Ok(table) = modules(vm) else {
        vm.rt.clear_exception();
        return;
    };
    if container::delitem(&mut vm.rt, table, name).is_err() && !vm.rt.catch(Exc::KeyError) {
        vm.rt.clear_exception();
    }
}

/// A borrowed reference to `value`, which a long-lived holder (`sys.modules`, the module
/// table) keeps alive: the bound mirror outlives the dropped count.
unsafe fn borrowed(rt: &mut Rt, value: Value) -> *mut PyObject {
    // SAFETY: after init (caller contract).
    let op = unsafe { mirror::new_ref(rt, value) };
    // SAFETY: a heap value's bound mirror stays while the value lives; immediates are
    // drained at the end of the outermost call, as for any borrowed immediate.
    if !op.is_null() && !unsafe { refcnt::is_immortal(op) } {
        // SAFETY: the reference new_ref returned.
        unsafe { refcnt::decref(op) };
    }
    op
}

/// `getattr(object, name)` with an interned name.
fn get_attr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, object, key)
}

/// `import name` (absolute, top-level result discarded) and `sys.modules[name]`.
fn import_absolute(vm: &mut VmThread, name: &str) -> PyResult<Value> {
    let name = string::from_str(&mut vm.rt, name)?;
    let probe = string::from_str(&mut vm.rt, "__name__")?;
    let fromlist = objects::tuple::from_slice(&mut vm.rt, &[probe])?;
    let zero = Value::int(0).unwrap_or(Value::NONE);
    vm::import::import_name(vm, name, Value::NONE, Value::NONE, fromlist, zero)
}

/// `PyImport_GetMagicNumber`: `_imp.pyc_magic_number_token`, the little-endian magic of the
/// `.pyc` files x2's importlib writes (ADR 0079).
#[unsafe(no_mangle)]
pub extern "C" fn PyImport_GetMagicNumber() -> c_long {
    c_long::from(vm::source::pyc_magic_number_token())
}

/// `PyImport_GetMagicTag`: `sys.implementation.cache_tag` (`x2-315`, ADR 0079).
#[unsafe(no_mangle)]
pub const extern "C" fn PyImport_GetMagicTag() -> *const c_char {
    MAGIC_TAG.as_ptr()
}

/// [`vm::source::CACHE_TAG`] as a C string.
const MAGIC_TAG: &core::ffi::CStr = c"x2-315";

const _: () = assert!(
    same_bytes(MAGIC_TAG.to_bytes(), vm::source::CACHE_TAG.as_bytes()),
    "PyImport_GetMagicTag must spell vm::source::CACHE_TAG"
);

/// Byte equality usable in constants.
const fn same_bytes(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut index = 0;
    while index < left.len() {
        if left[index] != right[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// `PyImport_GetModuleDict`: `sys.modules` (borrowed).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_GetModuleDict() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let table = vm.modules();
    if !table.is_heap() {
        crate::fatal("PyImport_GetModuleDict: interpreter has no modules dictionary");
    }
    // SAFETY: the interpreter keeps sys.modules alive.
    unsafe { borrowed(&mut vm.rt, table) }
}

/// `PyImport_GetModule`: `sys.modules[name]` (new reference), or NULL without an exception.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_GetModule(name: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: `name` is a valid object.
    let result = unsafe { mirror::value(&mut vm.rt, name) }.and_then(|name| get_module(vm, name));
    match result {
        // SAFETY: after init.
        Ok(Some(module)) => unsafe { mirror::new_ref(&mut vm.rt, module) },
        _ => null_mut(),
    }
}

/// `PyImport_AddModuleRef`: `sys.modules[name]`, created if missing (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_AddModuleRef(name: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: NUL-terminated name.
    let result = unsafe { text_value(&mut vm.rt, name) }.and_then(|name| add_module(vm, name));
    // SAFETY: after init.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyImport_AddModuleObject`: `sys.modules[name]`, created if missing (borrowed).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_AddModuleObject(name: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: `name` is a valid object.
    let result = unsafe { mirror::value(&mut vm.rt, name) }.and_then(|name| {
        let module = add_module(vm, name)?;
        if get_module(vm, name)? != Some(module) {
            return Err(vm.rt.raise(
                Exc::RuntimeError,
                "sys.modules does not hold a strong reference to the module",
            ));
        }
        Ok(module)
    });
    match result {
        // SAFETY: sys.modules keeps the module alive.
        Ok(module) => unsafe { borrowed(&mut vm.rt, module) },
        Err(_) => null_mut(),
    }
}

/// `PyImport_AddModule`: as `PyImport_AddModuleObject` with a UTF-8 name (borrowed).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_AddModule(name: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: NUL-terminated name.
    let Ok(name) = (unsafe { text_value(rt, name) }) else {
        return null_mut();
    };
    // SAFETY: after init.
    let name_op = unsafe { mirror::new_ref(rt, name) };
    if name_op.is_null() {
        return null_mut();
    }
    // SAFETY: a valid name object.
    let module = unsafe { PyImport_AddModuleObject(name_op) };
    // SAFETY: our reference.
    unsafe { refcnt::decref(name_op) };
    module
}

/// The native `__import__` with CPython's C-level argument checks.
unsafe fn import_level(
    name: *mut PyObject,
    globals: *mut PyObject,
    locals: *mut PyObject,
    fromlist: *mut PyObject,
    level: c_int,
) -> PyResult<Value> {
    // SAFETY: exported-function context.
    let vm = unsafe { crate::vm() };
    if name.is_null() {
        return Err(vm.rt.raise(Exc::ValueError, "Empty module name"));
    }
    // SAFETY: valid objects (or null).
    let name = unsafe { mirror::value(&mut vm.rt, name) }?;
    if Gc::<Str>::downcast(name).is_none() {
        return Err(vm.rt.raise(Exc::TypeError, "module name must be a string"));
    }
    if level < 0 {
        return Err(vm.rt.raise(Exc::ValueError, "level must be >= 0"));
    }
    if level > 0 && globals.is_null() {
        return Err(vm.rt.raise(Exc::KeyError, "'__name__' not in globals"));
    }
    let value_or_none = |vm: &mut VmThread, op: *mut PyObject| -> PyResult<Value> {
        if op.is_null() {
            Ok(Value::NONE)
        } else {
            // SAFETY: a valid object.
            unsafe { mirror::value(&mut vm.rt, op) }
        }
    };
    let globals = value_or_none(vm, globals)?;
    let locals = value_or_none(vm, locals)?;
    let fromlist = value_or_none(vm, fromlist)?;
    let level = Value::int(i64::from(level)).unwrap_or(Value::NONE);
    vm::import::import_name(vm, name, globals, locals, fromlist, level)
}

/// `PyImport_ImportModuleLevelObject`: `__import__(name, globals, locals, fromlist, level)`
/// through the native import (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ImportModuleLevelObject(
    name: *mut PyObject,
    globals: *mut PyObject,
    locals: *mut PyObject,
    fromlist: *mut PyObject,
    level: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let result = unsafe { import_level(name, globals, locals, fromlist, level) };
    // SAFETY: as above.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// `PyImport_ImportModuleLevel`: as `PyImport_ImportModuleLevelObject` with a UTF-8 name.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ImportModuleLevel(
    name: *const c_char,
    globals: *mut PyObject,
    locals: *mut PyObject,
    fromlist: *mut PyObject,
    level: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: NUL-terminated name.
    let name_op = match unsafe { text_value(rt, name) } {
        // SAFETY: after init.
        Ok(name) => unsafe { mirror::new_ref(rt, name) },
        Err(_) => return null_mut(),
    };
    if name_op.is_null() {
        return null_mut();
    }
    // SAFETY: valid objects.
    let module =
        unsafe { PyImport_ImportModuleLevelObject(name_op, globals, locals, fromlist, level) };
    // SAFETY: our reference.
    unsafe { refcnt::decref(name_op) };
    module
}

/// `PyImport_Import` on a value.
unsafe fn import_value(vm: &mut VmThread, name: Value) -> PyResult<Value> {
    let from_list = list::from_slice(&mut vm.rt, &[])?;
    // SAFETY: the running frame's globals (borrowed) or null.
    let globals_op = unsafe { PyEval_GetGlobals() };
    if vm.rt.is_pending() {
        return Err(vm.rt.raised());
    }
    let builtins_key = vm.rt.name(Name::Builtins);
    let frame = if globals_op.is_null() {
        None
    } else {
        // SAFETY: a valid dict object.
        let globals = unsafe { mirror::value(&mut vm.rt, globals_op) }?;
        let builtins = container::getitem(&mut vm.rt, globals, builtins_key)?;
        // A TS/JS frame's builtins are the JS globals: it imports with Python's import
        // system, as its `py:` imports do.
        (!vm::js_runtime::is_builtins_dict(vm, builtins)).then_some((globals, builtins))
    };
    let (globals, builtins) = match frame {
        Some(frame) => frame,
        None => {
            let globals = dict::new(&mut vm.rt)?;
            let builtins_dict = vm.builtins();
            let builtins_name = string::from_str(&mut vm.rt, "builtins")?;
            let builtins_module = match get_module(vm, builtins_name)? {
                Some(module) => module,
                None => builtins_dict,
            };
            if let Some(table) = Gc::<Dict>::downcast(globals) {
                dict::setitem(&mut vm.rt, table, builtins_key, builtins_module)?;
            }
            (globals, builtins_dict)
        }
    };
    let import_key = intern::intern_static(&mut vm.rt, "__import__")?;
    let import = if Gc::<Dict>::downcast(builtins).is_some() {
        if let Ok(import) = container::getitem(&mut vm.rt, builtins, import_key) {
            import
        } else {
            vm.rt.clear_exception();
            return Err(vm
                .rt
                .raise(Exc::KeyError, objects::ErrArg::Value(import_key)));
        }
    } else {
        attribute::getattr(&mut vm.rt, builtins, import_key)?
    };
    let zero = Value::int(0).unwrap_or(Value::NONE);
    call::call(
        &mut vm.rt,
        import,
        &[name, globals, globals, from_list, zero],
        Value::NONE,
    )?;
    match get_module(vm, name)? {
        Some(module) => Ok(module),
        None => Err(vm.rt.raise(Exc::KeyError, objects::ErrArg::Value(name))),
    }
}

/// `PyImport_Import`: imports `module_name` with the running frame's `__import__` and returns
/// `sys.modules[module_name]` (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_Import(module_name: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: `module_name` is a valid object.
    let result = unsafe { mirror::value(&mut vm.rt, module_name) }
        // SAFETY: after init.
        .and_then(|name| unsafe { import_value(vm, name) });
    // SAFETY: after init.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// `PyImport_ImportModule`: `PyImport_Import` of a UTF-8 name (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ImportModule(name: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: NUL-terminated name.
    let result = unsafe { text_value(&mut vm.rt, name) }
        // SAFETY: after init.
        .and_then(|name| unsafe { import_value(vm, name) });
    // SAFETY: after init.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// `PyImport_ImportModuleNoBlock`: deprecated alias of `PyImport_ImportModule` (stable ABI).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ImportModuleNoBlock(name: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if rt
        .warn(
            Exc::DeprecationWarning,
            "PyImport_ImportModuleNoBlock() is deprecated and scheduled for removal in Python \
             3.15. Use PyImport_ImportModule() instead.",
            1,
        )
        .is_err()
    {
        return null_mut();
    }
    // SAFETY: forwarded contract.
    unsafe { PyImport_ImportModule(name) }
}

/// `PyImport_ImportModuleAttr`: `getattr(PyImport_Import(modname), attrname)` (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ImportModuleAttr(
    modname: *mut PyObject,
    attrname: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: valid objects.
    let result = unsafe { mirror::value(&mut vm.rt, modname) }.and_then(|name| {
        // SAFETY: after init.
        let module = unsafe { import_value(vm, name) }?;
        // SAFETY: a valid object.
        let attr = unsafe { mirror::value(&mut vm.rt, attrname) }?;
        attribute::getattr(&mut vm.rt, module, attr)
    });
    // SAFETY: after init.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// `PyImport_ImportModuleAttrString`: as `PyImport_ImportModuleAttr` with UTF-8 names.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ImportModuleAttrString(
    modname: *const c_char,
    attrname: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: NUL-terminated names.
    let result = unsafe { text_value(&mut vm.rt, modname) }.and_then(|name| {
        // SAFETY: as above.
        let attr = unsafe { text_value(&mut vm.rt, attrname) }?;
        // SAFETY: after init.
        let module = unsafe { import_value(vm, name) }?;
        attribute::getattr(&mut vm.rt, module, attr)
    });
    // SAFETY: after init.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// `PyImport_ReloadModule`: `importlib.reload(m)` (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ReloadModule(m: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: a valid object.
    let result = unsafe { mirror::value(&mut vm.rt, m) }.and_then(|module| {
        let importlib_name = string::from_str(&mut vm.rt, "importlib")?;
        let importlib = match get_module(vm, importlib_name)? {
            Some(found) if !found.is_none() => found,
            // SAFETY: after init.
            _ => unsafe { import_value(vm, importlib_name) }?,
        };
        let reload = get_attr(&mut vm.rt, importlib, "reload")?;
        call::call(&mut vm.rt, reload, &[module], Value::NONE)
    });
    // SAFETY: after init.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// `PyImport_GetImporter`: the finder for a `sys.path` entry from `sys.path_importer_cache`
/// or `sys.path_hooks` (new reference; `None` when no hook accepts it).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_GetImporter(path: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: a valid object.
    let result = unsafe { mirror::value(&mut vm.rt, path) }.and_then(|path| {
        let cache = crate::sys::get_required(vm, "path_importer_cache")?;
        let hooks = crate::sys::get_required(vm, "path_hooks")?;
        let Some(hooks) = Gc::<list::List>::downcast(hooks) else {
            return Err(vm
                .rt
                .raise(Exc::RuntimeError, "sys.path_hooks is not a list"));
        };
        let Some(cache) = Gc::<Dict>::downcast(cache) else {
            return Err(vm
                .rt
                .raise(Exc::RuntimeError, "sys.path_importer_cache is not a dict"));
        };
        if let Some(found) = dict::lookup(&mut vm.rt, cache, path)? {
            return Ok(found);
        }
        dict::setitem(&mut vm.rt, cache, path, Value::NONE)?;
        let mut index = 0;
        while let Some(hook) = list::item_at(hooks, index) {
            match call::call(&mut vm.rt, hook, &[path], Value::NONE) {
                Ok(importer) => {
                    dict::setitem(&mut vm.rt, cache, path, importer)?;
                    return Ok(importer);
                }
                Err(_) if vm.rt.catch(Exc::ImportError) => index += 1,
                Err(raised) => return Err(raised),
            }
        }
        Ok(Value::NONE)
    });
    // SAFETY: after init.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// `PyUnicode_DecodeFSDefault(text)` as a value.
unsafe fn fs_value(text: *const c_char) -> PyResult<Value> {
    // SAFETY: NUL-terminated text (caller contract).
    let op = unsafe { PyUnicode_DecodeFSDefault(text) };
    // SAFETY: a new reference or null.
    unsafe { mirror::from_result(crate::rt(), op) }
}

/// `importlib._bootstrap_external`.
fn bootstrap_external(vm: &mut VmThread) -> PyResult<Value> {
    import_absolute(vm, "importlib._bootstrap_external")
}

/// `PyImport_ExecCodeModuleObject` on values (`pathname`/`cpathname` may be `None`).
fn exec_code_module(
    vm: &mut VmThread,
    name: Value,
    code: Value,
    pathname: Value,
    cpathname: Value,
) -> PyResult<Value> {
    let module = add_module(vm, name)?;
    let Some(namespace) = Gc::<Module>::downcast(module).map(vm::module::namespace) else {
        return Err(vm.rt.raise(Exc::SystemError, "module has no __dict__"));
    };
    let builtins_key = vm.rt.name(Name::Builtins);
    if !dict::contains(&mut vm.rt, namespace, builtins_key)? {
        let builtins = vm.builtins();
        if let Err(raised) = dict::setitem(&mut vm.rt, namespace, builtins_key, builtins) {
            remove_module(vm, name);
            return Err(raised);
        }
    }
    let globals = namespace.value(&vm.rt);
    let pathname = if pathname.is_none() {
        get_attr(&mut vm.rt, code, "co_filename")?
    } else {
        pathname
    };
    let external = bootstrap_external(vm)?;
    let fix_up = get_attr(&mut vm.rt, external, "_fix_up_module")?;
    call::call(
        &mut vm.rt,
        fix_up,
        &[globals, name, pathname, cpathname],
        Value::NONE,
    )?;
    let exec_key = intern::intern_static(&mut vm.rt, "exec")?;
    let builtins = vm.builtins();
    let exec = container::getitem(&mut vm.rt, builtins, exec_key)?;
    if call::call(&mut vm.rt, exec, &[code, globals, globals], Value::NONE).is_err() {
        let pending = vm.rt.take_exception();
        remove_module(vm, name);
        return Err(vm.rt.raise_value(pending));
    }
    if let Some(module) = get_module(vm, name)? {
        Ok(module)
    } else {
        let shown = repr_text(&mut vm.rt, name)?;
        Err(vm.rt.raise(
            Exc::ImportError,
            format!("Loaded module {shown} not found in sys.modules"),
        ))
    }
}

/// `PyImport_ExecCodeModuleObject`: executes `co` in the module `name` (created if needed)
/// and returns `sys.modules[name]` (new reference); the module is removed on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ExecCodeModuleObject(
    name: *mut PyObject,
    co: *mut PyObject,
    pathname: *mut PyObject,
    cpathname: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| -> PyResult<Value> {
        // SAFETY: valid objects (paths may be null).
        let (name, code, pathname, cpathname) = unsafe {
            (
                mirror::value(&mut vm.rt, name)?,
                mirror::value(&mut vm.rt, co)?,
                if pathname.is_null() {
                    Value::NONE
                } else {
                    mirror::value(&mut vm.rt, pathname)?
                },
                if cpathname.is_null() {
                    Value::NONE
                } else {
                    mirror::value(&mut vm.rt, cpathname)?
                },
            )
        };
        exec_code_module(vm, name, code, pathname, cpathname)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// `PyImport_ExecCodeModuleWithPathnames`: as `PyImport_ExecCodeModuleObject` with C strings;
/// a missing `pathname` is derived from `cpathname` (`_get_sourcefile`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ExecCodeModuleWithPathnames(
    name: *const c_char,
    co: *mut PyObject,
    pathname: *const c_char,
    cpathname: *const c_char,
) -> *mut PyObject {
    let result = (|| -> PyResult<Value> {
        // SAFETY: exported-function contract; NUL-terminated strings or null.
        let name = unsafe { text_value(crate::rt(), name) }?;
        let cpath = if cpathname.is_null() {
            Value::NONE
        } else {
            // SAFETY: `cpathname` is a NUL-terminated string (C caller contract).
            unsafe { fs_value(cpathname) }?
        };
        // SAFETY: as above.
        let vm = unsafe { crate::vm() };
        let path = if !pathname.is_null() {
            // SAFETY: as above.
            unsafe { fs_value(pathname) }?
        } else if cpath.is_none() {
            Value::NONE
        } else {
            let derived = bootstrap_external(vm).and_then(|external| {
                let get_sourcefile = get_attr(&mut vm.rt, external, "_get_sourcefile")?;
                call::call(&mut vm.rt, get_sourcefile, &[cpath], Value::NONE)
            });
            derived.unwrap_or_else(|_| {
                vm.rt.clear_exception();
                Value::NONE
            })
        };
        // SAFETY: `co` is a valid object.
        let code = unsafe { mirror::value(&mut vm.rt, co) }?;
        exec_code_module(vm, name, code, path, cpath)
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// `PyImport_ExecCodeModuleEx`: `PyImport_ExecCodeModuleWithPathnames(name, co, pathname, NULL)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ExecCodeModuleEx(
    name: *const c_char,
    co: *mut PyObject,
    pathname: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwarded contract.
    unsafe { PyImport_ExecCodeModuleWithPathnames(name, co, pathname, null()) }
}

/// `PyImport_ExecCodeModule`: `PyImport_ExecCodeModuleWithPathnames(name, co, NULL, NULL)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_ExecCodeModule(
    name: *const c_char,
    co: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded contract.
    unsafe { PyImport_ExecCodeModuleWithPathnames(name, co, null(), null()) }
}

/// `PyImport_ImportFrozenModuleObject`: 0 (x2 has no frozen modules).
#[unsafe(no_mangle)]
pub const extern "C" fn PyImport_ImportFrozenModuleObject(_name: *mut PyObject) -> c_int {
    0
}

/// `PyImport_ImportFrozenModule`: 0 (x2 has no frozen modules).
#[unsafe(no_mangle)]
pub const extern "C" fn PyImport_ImportFrozenModule(_name: *const c_char) -> c_int {
    0
}

/// `PyImport_ExtendInittab`: fatal, as in CPython after `Py_Initialize()`.
#[unsafe(no_mangle)]
pub extern "C" fn PyImport_ExtendInittab(_newtab: *mut _inittab) -> c_int {
    crate::fatal(
        "PyImport_ExtendInittab: PyImport_ExtendInittab() may not be called after Py_Initialize()",
    )
}

/// `PyImport_AppendInittab`: fatal, as in CPython after `Py_Initialize()`.
#[unsafe(no_mangle)]
pub extern "C" fn PyImport_AppendInittab(_name: *const c_char, _initfunc: InitFunc) -> c_int {
    crate::fatal(
        "PyImport_AppendInittab: PyImport_AppendInittab() may not be called after Py_Initialize()",
    )
}

/// `PyImport_CreateModuleFromInitfunc`: creates the module `spec.name` with an explicit init
/// function (single- or multi-phase), as a built-in module (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_CreateModuleFromInitfunc(
    spec: *mut PyObject,
    initfunc: InitFunc,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let Some(initfunc) = initfunc else {
        let _ = bad_internal_call(&mut vm.rt, "Python/import.c", 2604);
        return null_mut();
    };
    let result = (|| -> PyResult<Value> {
        // SAFETY: a valid spec object.
        let spec = unsafe { mirror::value(&mut vm.rt, spec) }?;
        let name = get_attr(&mut vm.rt, spec, "name")?;
        if Gc::<Str>::downcast(name).is_none() {
            // SAFETY: after init.
            let name_op = unsafe { mirror::try_new_ref(&mut vm.rt, name) }?;
            // SAFETY: a valid object.
            let shown = unsafe { type_name_of(&mut vm.rt, name_op) };
            // SAFETY: our reference.
            unsafe { refcnt::decref(name_op) };
            let shown = shown?;
            return Err(vm.rt.raise(
                Exc::TypeError,
                format!("spec name must be string, not {shown}"),
            ));
        }
        crate::dynload::create_from_initfunc(vm, initfunc, spec, name)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(crate::rt(), result) }
}

/// The `PyImport_LazyImportsMode` values.
pub type PyImport_LazyImportsMode = c_int;

/// `PyImport_SetLazyImportsMode`: `sys.set_lazy_imports` from C (0 normal, 1 all); 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_SetLazyImportsMode(mode: PyImport_LazyImportsMode) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    vm::import::set_lazy_imports_all(vm, mode == LAZY_ALL);
    0
}

/// `PyImport_GetLazyImportsMode`: the current lazy imports mode (0 normal, 1 all).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_GetLazyImportsMode() -> PyImport_LazyImportsMode {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    c_int::from(vm::import::lazy_imports_all(vm))
}

/// `PyImport_SetLazyImportsFilter`: installs a callable filter (NULL or `None` clears it);
/// `ValueError` for a non-callable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_SetLazyImportsFilter(filter: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let filter = if filter.is_null() {
        Value::NONE
    } else {
        // SAFETY: a valid object.
        match unsafe { mirror::value(&mut vm.rt, filter) } {
            Ok(value) => value,
            Err(_) => return -1,
        }
    };
    if !filter.is_none() && vm.rt.type_of(filter).slot(Slot::Call).is_none() && !filter.is_func() {
        let _ = vm
            .rt
            .raise(Exc::ValueError, "filter provided but is not callable");
        return -1;
    }
    vm::import::set_lazy_imports_filter(vm, filter);
    0
}

/// `PyImport_GetLazyImportsFilter`: the lazy imports filter (new reference), or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyImport_GetLazyImportsFilter() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let filter = vm::import::lazy_imports_filter(vm);
    if filter.is_none() {
        return null_mut();
    }
    // SAFETY: after init.
    unsafe { mirror::new_ref(&mut vm.rt, filter) }
}
