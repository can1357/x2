//! Module objects, module definitions and their slots, module state and `PyState_*`
//! (CPython 3.15.2 `Objects/moduleobject.c`, the module part of `Python/modsupport.c`,
//! `Python/slots.c` for module slots, and `PyState_*` from `Python/import.c`).
//!
//! Every module C sees is the mirror of an x2 `module` (kind [`MirrorKind::Module`]): a
//! [`PyModuleObject`] whose C fields (definition token, state, state hooks, exec function)
//! live as long as the mirror, which is as long as the x2 module plus the C references to
//! it. `m_free` runs when the mirror is released after the module died (`docs/contracts/capi.md`
//! §10.3); `m_traverse` and `m_clear` are not called (cycles through C are not collected, E5).

#![expect(
    non_upper_case_globals,
    clippy::used_underscore_items,
    reason = "CPython C API names"
)]

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicIsize, Ordering};
use std::ffi::CString;

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, Name, PyResult, Raised, Rt, attribute, exceptions, int, intern,
    mro, repr, typeops,
};
use vm::VmThread;
use vm::module::Module;

use crate::cfunction::PyCMethod_New;
use crate::ffi::{
    _Py_STATIC_IMMORTAL_INITIAL_REFCNT, METH_CLASS, METH_STATIC, PY_VERSION_HEX,
    PYTHON_ABI_VERSION, PYTHON_API_VERSION, Py_TPFLAGS_READY, Py_mod_abi, Py_mod_create,
    Py_mod_doc, Py_mod_exec, Py_mod_gil, Py_mod_methods, Py_mod_multiple_interpreters, Py_mod_name,
    Py_mod_slots, Py_mod_state_clear, Py_mod_state_free, Py_mod_state_size, Py_mod_state_traverse,
    Py_mod_token, Py_slot_subslots, Py_ssize_t, PyABIInfo, PyABIInfo_FREETHREADED, PyABIInfo_GIL,
    PyABIInfo_INTERNAL, PyABIInfo_STABLE, PyMethodDef, PyModuleDef, PyModuleDef_Slot, PyObject,
    PySlot, PySlot_INTPTR, PySlot_OPTIONAL, PySlot_STATIC, PyTypeObject, PyVarObject, freefunc,
    inquiry, traverseproc,
};
use crate::mirror::{self, KindOps, MirrorKind};
use crate::pins::{PinKey, Role};
use crate::unicode::{PyUnicode_AsUTF8, PyUnicode_FromString};
use crate::{CallScope, refcnt};

unsafe extern "C" {
    fn PyType_Ready(tp: *mut PyTypeObject) -> c_int;
}

/// `_Py_modexecfunc`.
pub type ExecFn = unsafe extern "C" fn(*mut PyObject) -> c_int;
/// A `Py_mod_create` function.
type CreateFn = unsafe extern "C" fn(*mut PyObject, *mut PyModuleDef) -> *mut PyObject;

/// The C struct of a module mirror: CPython 3.15's internal `PyModuleObject` (GIL build).
#[repr(C)]
pub struct PyModuleObject {
    /// Object header.
    pub ob_base: PyObject,
    /// The module's namespace (a pin of the mirror, [`Role::ModuleDict`]).
    pub md_dict: *mut PyObject,
    /// Per-module state (`PyModule_GetState`), or null.
    pub md_state: *mut c_void,
    /// Unused (x2 keeps weak references itself).
    pub md_weaklist: *mut PyObject,
    /// The name the module was created with (owned), or null.
    pub md_name: *mut PyObject,
    /// True when `md_token` is the module's `PyModuleDef`.
    pub md_token_is_def: bool,
    /// Size of the state, or -1 (single-phase modules without state).
    pub md_state_size: Py_ssize_t,
    /// `m_traverse` of the definition.
    pub md_state_traverse: traverseproc,
    /// `m_clear` of the definition.
    pub md_state_clear: inquiry,
    /// `m_free` of the definition, run when the module dies.
    pub md_state_free: freefunc,
    /// `Py_mod_token`, or the definition.
    pub md_token: *mut c_void,
    /// The `Py_mod_exec` function of a module created from slots only.
    pub md_exec: Option<ExecFn>,
}

/// `PyModuleDef_Type`: the type `PyModuleDef_Init` gives a definition (multi-phase init).
#[unsafe(no_mangle)]
pub static mut PyModuleDef_Type: PyTypeObject = PyTypeObject {
    ob_base: PyVarObject {
        ob_base: PyObject {
            ob_refcnt: _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
            ob_type: null_mut(),
        },
        ob_size: 0,
    },
    tp_name: c"moduledef".as_ptr(),
    tp_basicsize: size_of::<PyModuleDef>() as Py_ssize_t,
    tp_flags: Py_TPFLAGS_READY,
    ..PyTypeObject::ZERO
};

/// `_PyRuntime.imports.last_module_index`: the last `m_index` handed out.
static LAST_MODULE_INDEX: AtomicIsize = AtomicIsize::new(0);

/// Pin key of `PyModule_GetFilename`'s result (`__file__`).
const FILE_PIN: PinKey = PinKey::Hash(0x5f5f_6669_6c65_5f5f);

/// Module state of the C API interpreter (a field of `CapiState`).
#[derive(Debug, Default)]
pub struct ModuleState {
    /// Index in `CapiState::roots` of the `modules_by_index` list, once created.
    by_index_root: Option<usize>,
    /// `PySys_AddAuditHook` hooks, in registration order (read by `sys`).
    pub(crate) audit_hooks: Vec<(crate::sys::AuditHookFn, usize)>,
    /// The audit machinery installed before the C hooks were chained in front of it.
    pub(crate) previous_audit: Option<vm::AuditHook>,
    /// True once the C audit hook runner is installed.
    pub(crate) audit_installed: bool,
}

impl ModuleState {
    /// The state of a freshly bound interpreter.
    pub const fn new() -> Self {
        Self {
            by_index_root: None,
            audit_hooks: Vec::new(),
            previous_audit: None,
            audit_installed: false,
        }
    }
}

static MODULE_OPS: KindOps = KindOps {
    size: module_size,
    init: module_init,
    bind: None,
    refresh: None,
    clear: Some(module_clear),
    live_size: None,
    set_live_size: None,
};

/// Registers the module kind and binds `PyModuleDef_Type` to `type` (`docs/contracts/capi.md`
/// §3.2).
pub fn init() {
    // SAFETY: called by `crate::init` on the interpreter thread after the state exists; the
    // static type is only written here, before any extension runs.
    unsafe {
        mirror::register_kind(MirrorKind::Module, &MODULE_OPS);
        PyModuleDef_Type.ob_base.ob_base.ob_type = crate::types::builtin::type_type();
    }
}

const fn module_size(_rt: &Rt, _value: Value) -> usize {
    size_of::<PyModuleObject>()
}

/// Fills a fresh module mirror: the namespace pin; no state, no definition.
unsafe fn module_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let Some(module) = Gc::<Module>::downcast(value) else {
        return Ok(());
    };
    let namespace = vm::module::namespace(module).value(rt);
    // SAFETY: `op` is the fresh, bound mirror (KindOps contract).
    let dict = unsafe { mirror::borrow_in(rt, op, PinKey::Role(Role::ModuleDict), namespace) };
    if dict.is_null() {
        return Err(rt.raised());
    }
    // SAFETY: a module mirror is a zeroed PyModuleObject.
    unsafe { (*op.cast::<PyModuleObject>()).md_dict = dict };
    Ok(())
}

/// Visits the reference a module mirror owns (`md_name`), for the C API's cycle detection
/// (`cycles::owned`).
///
/// # Safety
/// `op` is a Module mirror.
pub unsafe fn visit_owned(op: *mut PyObject, f: &mut dyn FnMut(*mut PyObject)) {
    // SAFETY: a module mirror; `md_name` is null or an owned reference.
    let name = unsafe { (*op.cast::<PyModuleObject>()).md_name };
    if !name.is_null() {
        f(name);
    }
}

/// The module died: `m_free` (CPython's `module_dealloc` rule), then the state and name.
unsafe fn module_clear(rt: &mut Rt, op: *mut PyObject) {
    let module = op.cast::<PyModuleObject>();
    // SAFETY: `op` is a module mirror being released (KindOps contract).
    let (free, size, state) = unsafe {
        (
            (*module).md_state_free,
            (*module).md_state_size,
            (*module).md_state,
        )
    };
    if let Some(free) = free
        && (size <= 0 || !state.is_null())
    {
        let saved = rt.is_pending().then(|| rt.take_exception());
        {
            let _scope = CallScope::enter(rt);
            // SAFETY: the definition's m_free with the dying module, inside a scope.
            unsafe { free(op.cast()) };
        }
        if rt.is_pending() {
            rt.report_pending_unraisable(Value::NONE, "Exception ignored in m_free of a module");
        }
        if let Some(exception) = saved {
            let _ = rt.raise_value(exception);
        }
    }
    // SAFETY: the fields are ours; the state came from `alloc_state`.
    unsafe {
        let state = (*module).md_state;
        if !state.is_null() {
            libc::free(state);
            (*module).md_state = null_mut();
        }
        let name = (*module).md_name;
        (*module).md_name = null_mut();
        if !name.is_null() {
            refcnt::decref(name);
        }
        (*module).md_dict = null_mut();
    }
}

/// The end of a bound subinterpreter (ADR 0113 §7, CPython's `finalize_modules`): every live
/// module with a state hook gets `m_clear`, then `m_free`, and its state is freed; errors are
/// reported as unraisable.
pub fn finalize_all(rt: &mut Rt) {
    // SAFETY: after init, by the holder of the C API lock; the objects are only collected.
    let modules: Vec<*mut PyObject> = unsafe { crate::state() }
        .bindings
        .values()
        .map(|op| op.as_ptr())
        // SAFETY: bound C objects are valid; a headed object's head is readable.
        .filter(|&op| unsafe {
            mirror::has_head(op) && (*mirror::head(op)).kind == MirrorKind::Module
        })
        .collect();
    for op in modules {
        // SAFETY: a bound module mirror.
        unsafe { finalize(rt, op) };
    }
}

/// `m_clear` and `m_free` of one module mirror at its interpreter's end.
///
/// # Safety
/// `op` is a bound module mirror.
unsafe fn finalize(rt: &mut Rt, op: *mut PyObject) {
    let module = op.cast::<PyModuleObject>();
    // SAFETY: caller contract.
    let (clear, free, size, state) = unsafe {
        (
            (*module).md_state_clear,
            (*module).md_state_free,
            (*module).md_state_size,
            (*module).md_state,
        )
    };
    if clear.is_none() && free.is_none() {
        return;
    }
    let saved = rt.is_pending().then(|| rt.take_exception());
    if size <= 0 || !state.is_null() {
        if let Some(clear) = clear {
            {
                let _scope = CallScope::enter(rt);
                // SAFETY: the definition's m_clear with its live module, inside a scope.
                unsafe { clear(op) };
            }
            if rt.is_pending() {
                rt.report_pending_unraisable(
                    Value::NONE,
                    "Exception ignored in m_clear of a module",
                );
            }
        }
        if let Some(free) = free {
            {
                let _scope = CallScope::enter(rt);
                // SAFETY: the definition's m_free with its module, inside a scope.
                unsafe { free(op.cast()) };
            }
            if rt.is_pending() {
                rt.report_pending_unraisable(
                    Value::NONE,
                    "Exception ignored in m_free of a module",
                );
            }
        }
    }
    // SAFETY: the fields are ours; the state came from `alloc_state`. The hooks are cleared so
    // that the mirror's release does not run them again.
    unsafe {
        (*module).md_state_clear = None;
        (*module).md_state_free = None;
        let state = (*module).md_state;
        if !state.is_null() {
            libc::free(state);
            (*module).md_state = null_mut();
        }
    }
    if let Some(exception) = saved {
        let _ = rt.raise_value(exception);
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers shared with `import` and `sys`.

/// The module struct of `op` when it is a module mirror.
///
/// # Safety
/// `op` is null or a valid object.
pub unsafe fn module_object(op: *mut PyObject) -> Option<*mut PyModuleObject> {
    if op.is_null() {
        return None;
    }
    // SAFETY: valid object; the head exists when `has_head` says so.
    unsafe {
        if mirror::has_head(op)
            && (*mirror::head(op)).kind == MirrorKind::Module
            && (*mirror::head(op)).tag == mirror::HEAD_TAG_OBJECT
        {
            Some(op.cast())
        } else {
            None
        }
    }
}

/// `PyModule_Check(op)`.
///
/// # Safety
/// After [`crate::init`]; `op` is null or a valid object.
pub unsafe fn is_module(rt: &Rt, op: *mut PyObject) -> bool {
    // SAFETY: forwarded caller contract.
    if unsafe { module_object(op) }.is_some() {
        return true;
    }
    if op.is_null() {
        return false;
    }
    // SAFETY: valid object.
    let tp = unsafe { (*op).ob_type };
    if tp.is_null() {
        return false;
    }
    // SAFETY: a valid type object.
    let ty = unsafe { mirror::type_of_c(tp) };
    ty.is_some_and(|ty| mro::is_subtype(ty, rt.ty(BuiltinType::Module)))
}

/// The bytes of a C string (empty for null).
///
/// # Safety
/// `text` is null or NUL-terminated.
pub const unsafe fn c_bytes<'a>(text: *const c_char) -> &'a [u8] {
    if text.is_null() {
        return &[];
    }
    // SAFETY: NUL-terminated (caller contract).
    unsafe { CStr::from_ptr(text) }.to_bytes()
}

/// The text of a C string, invalid UTF-8 replaced (for messages).
///
/// # Safety
/// As for [`c_bytes`].
pub unsafe fn c_text(text: *const c_char) -> String {
    // SAFETY: forwarded caller contract.
    String::from_utf8_lossy(unsafe { c_bytes(text) }).into_owned()
}

/// `%.100s`: at most 100 bytes of a C string.
unsafe fn c_text100(text: *const c_char) -> String {
    // SAFETY: forwarded caller contract.
    let bytes = unsafe { c_bytes(text) };
    String::from_utf8_lossy(&bytes[..bytes.len().min(100)]).into_owned()
}

/// `PyUnicode_FromString(text)` as a value (CPython's decoding errors for invalid UTF-8).
///
/// # Safety
/// After [`crate::init`]; `text` is null or NUL-terminated.
pub unsafe fn text_value(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    if text.is_null() {
        return Err(rt.raise(Exc::SystemError, "NULL string passed to the C API"));
    }
    // SAFETY: NUL-terminated (caller contract).
    if let Ok(text) = unsafe { CStr::from_ptr(text) }.to_str() {
        string::from_str(rt, text)
    } else {
        // SAFETY: the exported decoder raises CPython's UnicodeDecodeError.
        let op = unsafe { PyUnicode_FromString(text) };
        // SAFETY: re-derived runtime after the exported call.
        let rt = unsafe { crate::rt() };
        // SAFETY: a new reference or null.
        unsafe { mirror::from_result(rt, op) }
    }
}

/// `PyErr_BadArgument()`.
pub fn bad_argument(rt: &mut Rt) -> Raised {
    rt.raise(Exc::TypeError, "bad argument type for built-in operation")
}

/// `PyErr_BadInternalCall()` at `file:line` of CPython 3.15.2.
pub fn bad_internal_call(rt: &mut Rt, file: &str, line: u32) -> Raised {
    rt.raise(
        Exc::SystemError,
        format!("{file}:{line}: bad argument to internal function"),
    )
}

/// `%T` of `op`: its type's fully qualified name.
///
/// # Safety
/// After [`crate::init`]; `op` is a valid object.
pub unsafe fn type_name_of(rt: &mut Rt, op: *mut PyObject) -> PyResult<String> {
    // SAFETY: valid object.
    let tp = unsafe { (*op).ob_type };
    if tp.is_null() {
        return Ok("NULL".to_owned());
    }
    // SAFETY: valid type object.
    match unsafe { mirror::type_of_c(tp) } {
        Some(ty) => typeops::fully_qualified_name(rt, ty),
        // SAFETY: a type's name is a NUL-terminated string.
        None => Ok(unsafe { c_text((*tp).tp_name) }),
    }
}

/// `repr(value)` as text.
pub fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = repr::repr(rt, value)?;
    Ok(Gc::<Str>::downcast(shown).map_or_default(|text| text.to_string()))
}

/// `_PyErr_FormatFromCause(kind, message)`: raises `kind(message)` with the pending exception
/// as `__cause__` and `__context__`; `message` is built after the exception was taken.
pub fn raise_from_cause(
    rt: &mut Rt,
    kind: Exc,
    message: impl FnOnce(&mut Rt) -> PyResult<String>,
) -> Raised {
    let cause = rt.take_exception();
    let built = (|| -> PyResult<Value> {
        let text = message(rt)?;
        let text = string::from_str(rt, &text)?;
        let class = rt.ty(kind.builtin());
        let exception = exceptions::materialize(rt, class, ErrArg::Value(text))?;
        for field in [Name::Cause, Name::Context] {
            if let Some(result) = exceptions::set_chain_field(rt, exception, field, cause) {
                result?;
            }
        }
        Ok(exception)
    })();
    match built {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// The namespace of the module behind `op`.
unsafe fn namespace_of(rt: &mut Rt, op: *mut PyObject) -> PyResult<Gc<Dict>> {
    // SAFETY: valid object (caller contract).
    let value = unsafe { mirror::value(rt, op) }?;
    match Gc::<Module>::downcast(value) {
        Some(module) => Ok(vm::module::namespace(module)),
        None => Err(rt.raise(Exc::SystemError, "module has no __dict__")),
    }
}

/// `module.__dict__[key]` for an interned `key`, or `None`.
unsafe fn namespace_get(rt: &mut Rt, op: *mut PyObject, key: Name) -> PyResult<Option<Value>> {
    // SAFETY: forwarded caller contract.
    let namespace = unsafe { namespace_of(rt, op) }?;
    let key = rt.name(key);
    dict::lookup(rt, namespace, key)
}

/// A new module named `name` (any object, as `module.__init__`), as a new reference.
///
/// # Safety
/// After [`crate::init`].
pub unsafe fn new_module(rt: &mut Rt, name: Value) -> PyResult<*mut PyObject> {
    let module = vm::module::new(rt, name)?;
    let value = module.value(rt);
    // SAFETY: forwarded caller contract.
    let op = unsafe { mirror::try_new_ref(rt, value) }?;
    if Gc::<Str>::exact(name).is_some()
        // SAFETY: `op` is the module's mirror.
        && let Some(object) = unsafe { module_object(op) }
    {
        // SAFETY: as above; the name is a live str value held by the namespace.
        unsafe {
            let name_op = mirror::try_new_ref(rt, name)?;
            let old = (*object).md_name;
            (*object).md_name = name_op;
            if !old.is_null() {
                refcnt::decref(old);
            }
        }
    }
    Ok(op)
}

/// The next `m_index` (`_PyImport_GetNextModuleIndex`).
fn next_module_index() -> Py_ssize_t {
    LAST_MODULE_INDEX.fetch_add(1, Ordering::Relaxed) + 1
}

/// Allocates zeroed module state of `size` bytes (at least one, so the pointer marks the
/// module as executed).
fn alloc_state(rt: &mut Rt, size: Py_ssize_t) -> PyResult<*mut c_void> {
    let bytes = usize::try_from(size).unwrap_or(0).max(1);
    // SAFETY: calloc has no preconditions; the result is checked.
    let state = unsafe { libc::calloc(1, bytes) };
    if state.is_null() {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    Ok(state)
}

/// Copies `m_size`, `m_traverse`, `m_clear` and `m_free` of a definition into the module.
unsafe fn copy_members(module: *mut PyModuleObject, def: &PyModuleDef) {
    // SAFETY: `module` is a module struct (caller contract).
    unsafe {
        (*module).md_state_size = def.m_size;
        (*module).md_state_traverse = def.m_traverse;
        (*module).md_state_clear = def.m_clear;
        (*module).md_state_free = def.m_free;
    }
}

/// The PEP 489 fixed name check of `PyModule_Create`: the full name of the module whose
/// single-phase init runs replaces a short `m_name` equal to its last component.
fn resolve_package_context(name: &[u8]) -> Option<String> {
    let context = crate::dynload::package_context()?;
    let (_, last) = context.rsplit_once('.')?;
    (last.as_bytes() == name).then_some(context)
}

// ---------------------------------------------------------------------------------------------
// Module objects.

/// The definition of a module struct (`_PyModule_GetDefOrNull`), or null.
unsafe fn module_def(m: *mut PyObject) -> *mut PyModuleDef {
    // SAFETY: `m` is null or a valid object.
    match unsafe { module_object(m) } {
        // SAFETY: a module struct.
        Some(object) if unsafe { (*object).md_token_is_def } => unsafe {
            (*object).md_token.cast()
        },
        _ => null_mut(),
    }
}

/// The state of a module struct, or null.
unsafe fn module_state(m: *mut PyObject) -> *mut c_void {
    // SAFETY: `m` is null or a valid object.
    match unsafe { module_object(m) } {
        // SAFETY: a module struct.
        Some(object) => unsafe { (*object).md_state },
        None => null_mut(),
    }
}

/// `PyModule_NewObject`: a new module whose `__name__` is `name` (borrowed); new reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_NewObject(name: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `name` is a valid object.
    let result = unsafe { mirror::value(rt, name) }.and_then(|name| {
        // SAFETY: after init.
        unsafe { new_module(rt, name) }
    });
    result.unwrap_or(null_mut())
}

/// `PyModule_New`: a new module named by the UTF-8 string `name`; new reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_New(name: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `name` is NUL-terminated.
    let result = unsafe { text_value(rt, name) }.and_then(|name| {
        // SAFETY: after init.
        unsafe { new_module(rt, name) }
    });
    result.unwrap_or(null_mut())
}

/// The namespace of a module as a borrowed C reference (the mirror's dict pin).
unsafe fn module_dict(rt: &mut Rt, op: *mut PyObject) -> *mut PyObject {
    // SAFETY: `op` is a module (caller contract).
    if let Some(object) = unsafe { module_object(op) } {
        // SAFETY: as above.
        let dict = unsafe { (*object).md_dict };
        if !dict.is_null() {
            return dict;
        }
    }
    // SAFETY: valid object.
    match unsafe { namespace_of(rt, op) } {
        Ok(namespace) => {
            let namespace = namespace.value(rt);
            // SAFETY: `op` is a valid owner.
            let dict =
                unsafe { mirror::borrow_in(rt, op, PinKey::Role(Role::ModuleDict), namespace) };
            // SAFETY: as above.
            if let Some(object) = unsafe { module_object(op) } {
                // SAFETY: as above.
                unsafe { (*object).md_dict = dict };
            }
            dict
        }
        Err(_) => null_mut(),
    }
}

/// `PyModule_GetDict`: the module's namespace (borrowed); `SystemError` for a non-module.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetDict(m: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `m` is null or a valid object.
    if !unsafe { is_module(rt, m) } {
        let _ = bad_internal_call(rt, "Objects/moduleobject.c", 833);
        return null_mut();
    }
    // SAFETY: `m` is a module.
    unsafe { module_dict(rt, m) }
}

/// `__name__` of a module as a str value (`SystemError("nameless module")` otherwise).
unsafe fn name_value(rt: &mut Rt, m: *mut PyObject) -> PyResult<Value> {
    // SAFETY: forwarded caller contract.
    if !unsafe { is_module(rt, m) } {
        return Err(bad_argument(rt));
    }
    // SAFETY: `m` is a module.
    match unsafe { namespace_get(rt, m, Name::DunderName) } {
        Ok(Some(name)) if Gc::<Str>::downcast(name).is_some() => Ok(name),
        Ok(_) => Err(rt.raise(Exc::SystemError, "nameless module")),
        Err(raised) => Err(raised),
    }
}

/// `PyModule_GetNameObject`: `__name__` of the module (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetNameObject(m: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `m` is null or a valid object.
    let result = unsafe { name_value(rt, m) };
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// The UTF-8 text of `value` pinned on `owner` under `key`, valid while the owner holds it.
unsafe fn pinned_utf8(
    rt: &mut Rt,
    owner: *mut PyObject,
    key: PinKey,
    value: Value,
) -> *const c_char {
    // SAFETY: `owner` is a valid object (caller contract).
    let op = unsafe { mirror::borrow_in(rt, owner, key, value) };
    if op.is_null() {
        return core::ptr::null();
    }
    // SAFETY: `op` is a str kept alive by the pin; the buffer lives with it.
    unsafe { PyUnicode_AsUTF8(op) }
}

/// `PyModule_GetName`: `__name__` as UTF-8, valid while the module keeps that name.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetName(m: *mut PyObject) -> *const c_char {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `m` is null or a valid object.
    match unsafe { name_value(rt, m) } {
        // SAFETY: `m` is a module.
        Ok(name) => unsafe { pinned_utf8(rt, m, PinKey::Role(Role::ModuleName), name) },
        Err(_) => core::ptr::null(),
    }
}

/// `_PyModule_GetFilenameObject`: `__file__` when it is a str, else `None`.
unsafe fn filename_value(rt: &mut Rt, m: *mut PyObject) -> PyResult<Option<Value>> {
    // SAFETY: forwarded caller contract.
    if !unsafe { is_module(rt, m) } {
        return Err(bad_argument(rt));
    }
    // SAFETY: `m` is a module.
    let file = unsafe { namespace_get(rt, m, Name::File) }?;
    Ok(file.filter(|file| Gc::<Str>::downcast(*file).is_some()))
}

/// `PyModule_GetFilenameObject`: `__file__` (new reference); `SystemError` when missing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetFilenameObject(m: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `m` is null or a valid object.
    let result = match unsafe { filename_value(rt, m) } {
        Ok(Some(file)) => Ok(file),
        Ok(None) => Err(rt.raise(Exc::SystemError, "module filename missing")),
        Err(raised) => Err(raised),
    };
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyModule_GetFilename`: `__file__` as UTF-8 (deprecated), valid while the module keeps it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetFilename(m: *mut PyObject) -> *const c_char {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `m` is null or a valid object.
    match unsafe { filename_value(rt, m) } {
        // SAFETY: `m` is a module.
        Ok(Some(file)) => unsafe { pinned_utf8(rt, m, FILE_PIN, file) },
        Ok(None) => {
            let _ = rt.raise(Exc::SystemError, "module filename missing");
            core::ptr::null()
        }
        Err(_) => core::ptr::null(),
    }
}

/// `PyModule_GetDef`: the module's definition, or NULL (no error) when it has none.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetDef(m: *mut PyObject) -> *mut PyModuleDef {
    // SAFETY: `m` is null or a valid object; a module mirror carries its definition token directly.
    if let Some(object) = unsafe { module_object(m) } {
        // SAFETY: `object` is a live `PyModuleObject`.
        return unsafe {
            if (*object).md_token_is_def {
                (*object).md_token.cast()
            } else {
                null_mut()
            }
        };
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `m` is null or a valid object.
    if !unsafe { is_module(rt, m) } {
        let _ = bad_argument(rt);
        return null_mut();
    }
    // SAFETY: `m` is a module; its struct is read only.
    unsafe { module_def(m) }
}

/// `PyModule_GetState`: the module's state, or NULL (no error) when it has none.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetState(m: *mut PyObject) -> *mut c_void {
    // SAFETY: `m` is null or a valid object; a module mirror carries `md_state` directly.
    if let Some(object) = unsafe { module_object(m) } {
        // SAFETY: `object` is a live `PyModuleObject`.
        return unsafe { (*object).md_state };
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `m` is null or a valid object.
    if !unsafe { is_module(rt, m) } {
        let _ = bad_argument(rt);
        return null_mut();
    }
    // SAFETY: `m` is a module.
    unsafe { module_state(m) }
}

/// `PyModule_GetState_DuringGC`: as `PyModule_GetState` without raising (NULL for a
/// non-module).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetState_DuringGC(m: *mut PyObject) -> *mut c_void {
    // SAFETY: `m` is null or a valid object; its struct is read only.
    unsafe { module_state(m) }
}

/// `PyModule_GetStateSize`: stores the state size in `*result`; `TypeError` (and -1 stored)
/// for a non-module.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetStateSize(m: *mut PyObject, result: *mut Py_ssize_t) -> c_int {
    // SAFETY: `m` is null or a valid object; `result` is writable.
    if let Some(object) = unsafe { module_object(m) } {
        // SAFETY: `object` is a live `PyModuleObject` and `result` is writable.
        unsafe { *result = (*object).md_state_size };
        return 0;
    }
    // SAFETY: exported-function contract; `result` is writable.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { *result = -1 };
    // SAFETY: `m` is null or a valid object.
    if !unsafe { is_module(rt, m) } {
        // SAFETY: as above.
        let _ = unsafe { expected_module(rt, m) };
        return -1;
    }
    // SAFETY: `m` is a module; `result` is writable.
    unsafe {
        if let Some(object) = module_object(m) {
            *result = (*object).md_state_size;
        } else {
            *result = 0;
        }
    }
    0
}

/// `TypeError("expected module, got %T")`.
unsafe fn expected_module(rt: &mut Rt, m: *mut PyObject) -> Raised {
    if m.is_null() {
        return rt.raise(Exc::SystemError, "NULL object passed to the C API");
    }
    // SAFETY: valid object (caller contract).
    match unsafe { type_name_of(rt, m) } {
        Ok(name) => rt.raise(Exc::TypeError, format!("expected module, got {name}")),
        Err(raised) => raised,
    }
}

/// `PyModule_GetToken`: stores the module's token (or NULL) in `*result`; `TypeError` for a
/// non-module.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetToken(m: *mut PyObject, result: *mut *mut c_void) -> c_int {
    // SAFETY: exported-function contract; `result` is writable.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { *result = null_mut() };
    // SAFETY: `m` is null or a valid object.
    if !unsafe { is_module(rt, m) } {
        // SAFETY: as above.
        let _ = unsafe { expected_module(rt, m) };
        return -1;
    }
    // SAFETY: `m` is a module; `result` is writable.
    unsafe {
        if let Some(object) = module_object(m) {
            *result = (*object).md_token;
        }
    }
    0
}

/// `PyModule_GetToken_DuringGC`: as `PyModule_GetToken` without raising.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_GetToken_DuringGC(
    m: *mut PyObject,
    result: *mut *mut c_void,
) -> c_int {
    // SAFETY: `result` is writable; `m` is null or a valid object.
    unsafe {
        *result = null_mut();
        match module_object(m) {
            Some(object) => {
                *result = (*object).md_token;
                0
            }
            None => -1,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Definitions and single-phase creation.

/// `PyModuleDef_Init`: gives `def` its type and module index (once); returns `def`.
///
/// A definition compiled with CPython headers older than 3.14 (a stable-ABI binary, ADR 0078)
/// starts with reference count 1 (3.12 and 3.13: `UINT_MAX`) and no
/// `_Py_STATICALLY_ALLOCATED_FLAG`; it gets the static immortal header that
/// `PyModuleDef_HEAD_INIT` writes since 3.14, so that [`mirror::has_head`] never reads before it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModuleDef_Init(def: *mut PyModuleDef) -> *mut PyObject {
    // SAFETY: `def` is a valid definition the extension keeps alive (and lets the runtime write,
    // as CPython writes `ob_type` and `m_index`).
    unsafe {
        if (*def).m_base.m_index == 0 {
            let header = &raw mut (*def).m_base.ob_base;
            if mirror::has_head(header) {
                (*header).ob_refcnt = _Py_STATIC_IMMORTAL_INITIAL_REFCNT;
            }
            (*header).ob_type = &raw mut PyModuleDef_Type;
            (*def).m_base.m_index = next_module_index();
        }
    }
    def.cast()
}

/// CPython's `check_api_version`: a `RuntimeWarning` for an unknown module API version.
unsafe fn check_api_version(rt: &mut Rt, name: *const c_char, version: c_int) -> PyResult<()> {
    if version == PYTHON_API_VERSION || version == PYTHON_ABI_VERSION {
        return Ok(());
    }
    // SAFETY: NUL-terminated name.
    let shown = unsafe { c_text100(name) };
    rt.warn(
        Exc::RuntimeWarning,
        &format!(
            "Python C API version mismatch for module {shown}: This Python has API version \
             {PYTHON_API_VERSION}, module {shown} has version {version}."
        ),
        1,
    )
}

/// `PyModule_Create2`: a single-phase module from `module` (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_Create2(
    module: *mut PyModuleDef,
    module_api_version: c_int,
) -> *mut PyObject {
    // SAFETY: forwarded contract (the import machinery is always initialized in x2).
    unsafe { _PyModule_CreateInitialized(module, module_api_version) }
}

/// _`PyModule_CreateInitialized`: `PyModule_Create2` without the import-machinery check.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyModule_CreateInitialized(
    module: *mut PyModuleDef,
    module_api_version: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract; `module` is a valid definition.
    let rt = unsafe { crate::rt() };
    if module.is_null() {
        let _ = bad_internal_call(rt, "Objects/moduleobject.c", 365);
        return null_mut();
    }
    // SAFETY: a valid definition.
    unsafe { PyModuleDef_Init(module) };
    // SAFETY: as above.
    let def = unsafe { &*module };
    // SAFETY: NUL-terminated name.
    if unsafe { check_api_version(rt, def.m_name, module_api_version) }.is_err() {
        return null_mut();
    }
    if !def.m_slots.is_null() {
        // SAFETY: as above.
        let name = unsafe { c_text(def.m_name) };
        let _ = rt.raise(
            Exc::SystemError,
            format!("module {name}: PyModule_Create is incompatible with m_slots"),
        );
        return null_mut();
    }
    // SAFETY: as above.
    let short = unsafe { c_bytes(def.m_name) };
    let name = match resolve_package_context(short) {
        Some(full) => string::from_str(rt, &full),
        // SAFETY: as above.
        None => unsafe { text_value(rt, def.m_name) },
    };
    let Ok(name) = name else {
        return null_mut();
    };
    // SAFETY: after init.
    let Ok(m) = (unsafe { new_module(rt, name) }) else {
        return null_mut();
    };
    // SAFETY: `m` is a fresh module mirror.
    let Some(object) = (unsafe { module_object(m) }) else {
        return m;
    };
    if def.m_size > 0 {
        if let Ok(state) = alloc_state(rt, def.m_size) {
            // SAFETY: as above.
            unsafe { (*object).md_state = state };
        } else {
            // SAFETY: our reference.
            unsafe { refcnt::decref(m) };
            return null_mut();
        }
    }
    // SAFETY: `m` is a module; the methods and doc belong to the definition.
    unsafe {
        if !def.m_methods.is_null() && PyModule_AddFunctions(m, def.m_methods) != 0 {
            refcnt::decref(m);
            return null_mut();
        }
        if !def.m_doc.is_null() && PyModule_SetDocString(m, def.m_doc) != 0 {
            refcnt::decref(m);
            return null_mut();
        }
        (*object).md_token = module.cast();
        (*object).md_token_is_def = true;
        copy_members(object, def);
    }
    m
}

// ---------------------------------------------------------------------------------------------
// Module slots (`Python/slots.c` for `_PySlot_KIND_MOD`).

/// `_PySlot_names`.
const SLOT_NAMES: [&str; 111] = [
    "Py_slot_end",
    "Py_bf_getbuffer/Py_mod_create",
    "Py_bf_releasebuffer/Py_mod_exec",
    "Py_mp_ass_subscript/Py_mod_multiple_interpreters",
    "Py_mp_length/Py_mod_gil",
    "Py_mp_subscript",
    "Py_nb_absolute",
    "Py_nb_add",
    "Py_nb_and",
    "Py_nb_bool",
    "Py_nb_divmod",
    "Py_nb_float",
    "Py_nb_floor_divide",
    "Py_nb_index",
    "Py_nb_inplace_add",
    "Py_nb_inplace_and",
    "Py_nb_inplace_floor_divide",
    "Py_nb_inplace_lshift",
    "Py_nb_inplace_multiply",
    "Py_nb_inplace_or",
    "Py_nb_inplace_power",
    "Py_nb_inplace_remainder",
    "Py_nb_inplace_rshift",
    "Py_nb_inplace_subtract",
    "Py_nb_inplace_true_divide",
    "Py_nb_inplace_xor",
    "Py_nb_int",
    "Py_nb_invert",
    "Py_nb_lshift",
    "Py_nb_multiply",
    "Py_nb_negative",
    "Py_nb_or",
    "Py_nb_positive",
    "Py_nb_power",
    "Py_nb_remainder",
    "Py_nb_rshift",
    "Py_nb_subtract",
    "Py_nb_true_divide",
    "Py_nb_xor",
    "Py_sq_ass_item",
    "Py_sq_concat",
    "Py_sq_contains",
    "Py_sq_inplace_concat",
    "Py_sq_inplace_repeat",
    "Py_sq_item",
    "Py_sq_length",
    "Py_sq_repeat",
    "Py_tp_alloc",
    "Py_tp_base",
    "Py_tp_bases",
    "Py_tp_call",
    "Py_tp_clear",
    "Py_tp_dealloc",
    "Py_tp_del",
    "Py_tp_descr_get",
    "Py_tp_descr_set",
    "Py_tp_doc",
    "Py_tp_getattr",
    "Py_tp_getattro",
    "Py_tp_hash",
    "Py_tp_init",
    "Py_tp_is_gc",
    "Py_tp_iter",
    "Py_tp_iternext",
    "Py_tp_methods",
    "Py_tp_new",
    "Py_tp_repr",
    "Py_tp_richcompare",
    "Py_tp_setattr",
    "Py_tp_setattro",
    "Py_tp_str",
    "Py_tp_traverse",
    "Py_tp_members",
    "Py_tp_getset",
    "Py_tp_free",
    "Py_nb_matrix_multiply",
    "Py_nb_inplace_matrix_multiply",
    "Py_am_await",
    "Py_am_aiter",
    "Py_am_anext",
    "Py_tp_finalize",
    "Py_am_send",
    "Py_tp_vectorcall",
    "Py_tp_token",
    "Py_mod_create",
    "Py_mod_exec",
    "Py_mod_multiple_interpreters",
    "Py_mod_gil",
    "Py_bf_getbuffer",
    "Py_bf_releasebuffer",
    "Py_mp_ass_subscript",
    "Py_mp_length",
    "Py_slot_subslots",
    "Py_tp_slots",
    "Py_mod_slots",
    "Py_tp_name",
    "Py_tp_basicsize",
    "Py_tp_extra_basicsize",
    "Py_tp_itemsize",
    "Py_tp_flags",
    "Py_mod_name",
    "Py_mod_doc",
    "Py_mod_state_size",
    "Py_mod_methods",
    "Py_mod_state_traverse",
    "Py_mod_state_clear",
    "Py_mod_state_free",
    "Py_tp_metaclass",
    "Py_tp_module",
    "Py_mod_abi",
    "Py_mod_token",
];

/// `Py_slot_invalid`.
const SLOT_INVALID: u16 = 0xffff;
/// Deepest slot nesting (`_PySlot_MAX_NESTING`).
const MAX_NESTING: usize = 5;

/// A slot id as the iterator's `u16` (C's `(uint16_t)` conversion).
const fn id(slot: c_int) -> u16 {
    (slot & 0xffff) as u16
}

/// `_PySlot_GetName`.
fn slot_name(slot: u16) -> &'static str {
    if slot == SLOT_INVALID {
        "Py_slot_invalid"
    } else {
        SLOT_NAMES
            .get(usize::from(slot))
            .copied()
            .unwrap_or("<unknown_slot>")
    }
}

/// `_PySlot_resolve_mod_slot`.
const fn resolve_mod_slot(slot: u16) -> u16 {
    match slot {
        1 => id(Py_mod_create),
        2 => id(Py_mod_exec),
        3 => id(Py_mod_multiple_interpreters),
        4 => id(Py_mod_gil),
        0 | 84..=87 | 92 | 94 | 100..=106 | 109 | 110 => slot,
        _ => SLOT_INVALID,
    }
}

/// True for slots whose value is a pointer or function (the NULL checks apply).
const fn is_pointer_slot(slot: u16) -> bool {
    matches!(slot, 84 | 85 | 92 | 94 | 100 | 101 | 103..=106 | 109 | 110)
}

/// How a NULL value of `slot` is handled.
enum Problem {
    Allow,
    Deprecated,
    Reject,
}

const fn null_handling(slot: u16) -> Problem {
    match slot {
        0 | 86 | 87 | 92 | 94 | 102 => Problem::Allow,
        84 => Problem::Deprecated,
        _ => Problem::Reject,
    }
}

const fn duplicate_handling(slot: u16) -> Problem {
    match slot {
        85 | 109 => Problem::Allow,
        _ => Problem::Reject,
    }
}

/// The struct an array of slots is made of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotStruct {
    /// `PySlot` (16 bytes).
    Generic,
    /// `PyModuleDef_Slot` (legacy).
    Legacy,
}

/// One slot as the iterator reports it.
#[derive(Clone, Copy)]
struct Slot {
    id: u16,
    flags: u16,
    value: *mut c_void,
}

impl Slot {
    /// The value as `Py_ssize_t` (`sl_size`).
    fn size(self) -> Py_ssize_t {
        self.value.addr().cast_signed()
    }
}

/// `_PySlotIterator` restricted to module slots.
struct SlotIter {
    stack: [(*const c_void, SlotStruct); MAX_NESTING],
    level: usize,
    seen: [u32; 4],
    name: Option<String>,
}

impl SlotIter {
    const fn new(slots: *const c_void, kind: SlotStruct) -> Self {
        Self {
            stack: [(slots, kind); MAX_NESTING],
            level: 0,
            seen: [0; 4],
            name: None,
        }
    }

    fn saw(&self, slot: u16) -> bool {
        self.seen[usize::from(slot / 32)] & (1 << (slot % 32)) != 0
    }

    const fn advance(&mut self) {
        let (ptr, kind) = self.stack[self.level];
        let step = match kind {
            SlotStruct::Generic => size_of::<PySlot>(),
            SlotStruct::Legacy => size_of::<PyModuleDef_Slot>(),
        };
        self.stack[self.level].0 = ptr.wrapping_byte_add(step);
    }

    /// The next slot, `None` at the end, or the raised error.
    ///
    /// # Safety
    /// The arrays are valid and terminated as the C API requires.
    unsafe fn next(&mut self, rt: &mut Rt) -> Option<PyResult<Slot>> {
        loop {
            let (ptr, kind) = self.stack[self.level];
            if ptr.is_null() {
                if self.level == 0 {
                    return None;
                }
                self.level -= 1;
                self.advance();
                continue;
            }
            // SAFETY: `ptr` points at an entry of a valid slot array (caller contract).
            let mut slot = unsafe {
                match kind {
                    SlotStruct::Generic => {
                        let entry = &*ptr.cast::<PySlot>();
                        Slot {
                            id: entry.sl_id,
                            flags: entry.sl_flags,
                            value: entry.sl_value.sl_ptr,
                        }
                    }
                    SlotStruct::Legacy => {
                        let entry = &*ptr.cast::<PyModuleDef_Slot>();
                        Slot {
                            id: id(entry.slot),
                            flags: PySlot_INTPTR,
                            value: entry.value,
                        }
                    }
                }
            };
            let original = slot.id;
            slot.id = resolve_mod_slot(slot.id);
            if slot.id == SLOT_INVALID {
                if slot.flags & PySlot_OPTIONAL != 0 {
                    self.advance();
                    continue;
                }
                let message = if usize::from(original) < SLOT_NAMES.len() {
                    format!(
                        "invalid module slot {original} ({})",
                        SLOT_NAMES[usize::from(original)]
                    )
                } else if original == SLOT_INVALID {
                    format!("invalid slot (Py_slot_invalid, {original})")
                } else {
                    format!("unknown module slot ID {original}")
                };
                return Some(Err(rt.raise(Exc::SystemError, message)));
            }
            if slot.id == 0 {
                if slot.flags & PySlot_OPTIONAL != 0 {
                    return Some(Err(rt.raise(
                        Exc::SystemError,
                        format!("invalid flags for Py_slot_end: 0x{:x}", slot.flags),
                    )));
                }
                self.stack[self.level].0 = core::ptr::null();
                continue;
            }
            if slot.id == id(Py_slot_subslots) || slot.id == id(Py_mod_slots) {
                if slot.value.is_null() {
                    self.advance();
                    continue;
                }
                if self.stack[0].1 == SlotStruct::Legacy
                    && kind == SlotStruct::Generic
                    && slot.flags & PySlot_STATIC == 0
                {
                    return Some(Err(rt.raise(
                        Exc::SystemError,
                        "slots included from PyModuleDef must be static",
                    )));
                }
                self.level += 1;
                if self.level >= MAX_NESTING {
                    return Some(Err(rt.raise(
                        Exc::SystemError,
                        format!(
                            "{} (slot {original}): too many levels of nested slots",
                            slot_name(slot.id)
                        ),
                    )));
                }
                let nested = if slot.id == id(Py_slot_subslots) {
                    SlotStruct::Generic
                } else {
                    SlotStruct::Legacy
                };
                self.stack[self.level] = (slot.value.cast_const(), nested);
                continue;
            }
            self.advance();
            if let Err(raised) = self.first_run(rt, slot) {
                return Some(Err(raised));
            }
            return Some(Ok(slot));
        }
    }

    /// `handle_first_run`: static, NULL and duplicate checks, then bookkeeping.
    fn first_run(&mut self, rt: &mut Rt, slot: Slot) -> PyResult<()> {
        let current = self.stack[self.level].1;
        if slot.id == id(Py_mod_methods)
            && slot.flags & PySlot_STATIC == 0
            && current == SlotStruct::Generic
        {
            return Err(rt.raise(
                Exc::SystemError,
                format!("{} requires PySlot_STATIC", slot_name(slot.id)),
            ));
        }
        if is_pointer_slot(slot.id) && slot.value.is_null() {
            match null_handling(slot.id) {
                Problem::Allow => {}
                Problem::Reject => {
                    return Err(rt.raise(
                        Exc::SystemError,
                        format!("NULL not allowed for slot {}", slot_name(slot.id)),
                    ));
                }
                Problem::Deprecated => {
                    if self.stack[0].1 == SlotStruct::Generic {
                        rt.warn(
                            Exc::DeprecationWarning,
                            &format!("NULL value in slot {} is deprecated", slot_name(slot.id)),
                            1,
                        )?;
                    }
                }
            }
        }
        if matches!(duplicate_handling(slot.id), Problem::Reject) && self.saw(slot.id) {
            let name = self
                .name
                .as_deref()
                .map_or_else(String::new, |name| format!(" {name}"));
            return Err(rt.raise(
                Exc::SystemError,
                format!(
                    "module{name} has multiple {} ({}) slots",
                    slot_name(slot.id),
                    slot.id
                ),
            ));
        }
        self.seen[usize::from(slot.id / 32)] |= 1 << (slot.id % 32);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Multi-phase creation and execution.

/// The ABI the file an extension module comes from promises by its suffix (ADR 0078).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileAbi {
    /// Built against `capi/include` (`EXT_SUFFIX`), or created by C code without a file.
    Own,
    /// A stable-ABI file (`.abi3.so`): a `Py_mod_abi` slot must declare `PyABIInfo_STABLE`,
    /// since a version-specific binary there was built against CPython's own layouts.
    Stable,
}

/// True when `info` (checked by [`abi_problem`]) declares the stable ABI or nothing at all
/// (`abiinfo_major_version` 0).
///
/// # Safety
/// `info` is a valid `PyABIInfo`.
unsafe fn declares_stable(info: *mut PyABIInfo) -> bool {
    // SAFETY: caller contract.
    let info = unsafe { &*info };
    info.abiinfo_major_version == 0 || info.flags & PyABIInfo_STABLE != 0
}

/// `PyABIInfo_Check`: 0 when `info` fits this runtime, else -1 with `ImportError`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyABIInfo_Check(
    info: *mut PyABIInfo,
    module_name: *const c_char,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `info` is null or valid; the name is null or NUL-terminated.
    match unsafe { abi_problem(info) } {
        None => 0,
        Some(problem) => {
            let message = if module_name.is_null() {
                problem
            } else {
                // SAFETY: as above.
                format!("{}: {problem}", unsafe { c_text(module_name) })
            };
            let _ = rt.raise(Exc::ImportError, message);
            -1
        }
    }
}

/// What makes `info` incompatible, if anything.
unsafe fn abi_problem(info: *mut PyABIInfo) -> Option<String> {
    if info.is_null() {
        return Some("NULL PyABIInfo".to_owned());
    }
    // SAFETY: a valid PyABIInfo (caller contract).
    let info = unsafe { &*info };
    if info.abiinfo_major_version == 0 {
        return None;
    }
    if info.abiinfo_major_version > 1 {
        return Some("PyABIInfo version too high".to_owned());
    }
    let hex = PY_VERSION_HEX as u32;
    let major = (info.abi_version >> 24) & 0xff;
    let minor = (info.abi_version >> 16) & 0xff;
    if info.flags & PyABIInfo_INTERNAL != 0 && info.abi_version != 0 && info.abi_version != hex {
        return Some(format!(
            "incompatible internal ABI (0x{:x} != 0x{hex:x})",
            info.abi_version
        ));
    }
    const XY_MASK: u32 = 0xffff_0000;
    if info.flags & PyABIInfo_STABLE != 0 {
        if info.abi_version != 0 {
            if info.abi_version & XY_MASK > hex & XY_MASK {
                return Some(format!(
                    "incompatible future stable ABI version ({major}.{minor})"
                ));
            }
            if info.abi_version < 0x0302_0000 {
                return Some(format!("invalid stable ABI version ({major}.{minor})"));
            }
        }
        if info.flags & PyABIInfo_INTERNAL != 0 {
            return Some("cannot use both internal and stable ABI".to_owned());
        }
    } else if info.abi_version != 0 && info.abi_version & XY_MASK != hex & XY_MASK {
        return Some(format!("incompatible ABI version ({major}.{minor})"));
    }
    if info.flags & (PyABIInfo_GIL | PyABIInfo_FREETHREADED) == PyABIInfo_FREETHREADED {
        return Some("only compatible with free-threaded CPython".to_owned());
    }
    None
}

/// `def_like` of `module_from_slots_and_spec`: the fields slots may set.
#[derive(Clone, Copy)]
struct DefLike {
    name: *const c_char,
    doc: *const c_char,
    size: Py_ssize_t,
    methods: *mut PyMethodDef,
    traverse: traverseproc,
    clear: inquiry,
    free: freefunc,
}

impl DefLike {
    const fn of(def: &PyModuleDef) -> Self {
        Self {
            name: def.m_name,
            doc: def.m_doc,
            size: def.m_size,
            methods: def.m_methods,
            traverse: def.m_traverse,
            clear: def.m_clear,
            free: def.m_free,
        }
    }

    /// A `PyModuleDef` view for `copy_members`.
    fn members(self) -> PyModuleDef {
        PyModuleDef {
            m_base: crate::ffi::PyModuleDef_Base {
                ob_base: PyObject::ZERO,
                m_init: None,
                m_index: 0,
                m_copy: null_mut(),
            },
            m_name: self.name,
            m_doc: self.doc,
            m_size: self.size,
            m_methods: self.methods,
            m_slots: null_mut(),
            m_traverse: self.traverse,
            m_clear: self.clear,
            m_free: self.free,
        }
    }
}

/// A function pointer stored in a slot value as an address.
fn fn_addr<T: Copy>(function: Option<T>) -> usize {
    function.map_or(0, |function| {
        // SAFETY: `T` is a function pointer type (one machine word).
        unsafe { core::mem::transmute_copy::<T, usize>(&function) }
    })
}

/// A slot value as an optional function pointer of type `T`.
///
/// # Safety
/// `T` is the function pointer type the slot holds.
unsafe fn slot_fn<T: Copy>(value: *mut c_void) -> Option<T> {
    // SAFETY: `T` is a function pointer type (caller contract), the same size as a pointer.
    (!value.is_null()).then(|| unsafe { core::mem::transmute_copy::<*mut c_void, T>(&value) })
}

/// `module_from_slots_and_spec` (CPython 3.15.2 `Objects/moduleobject.c`); `abi` is what the
/// module's file promises, checked against its `Py_mod_abi` slots.
unsafe fn from_slots_and_spec(
    rt: &mut Rt,
    slots: *const PySlot,
    spec: *mut PyObject,
    original_def: *mut PyModuleDef,
    abi: FileAbi,
    image_base: Option<usize>,
) -> PyResult<*mut PyObject> {
    // SAFETY: `spec` is a valid object.
    let spec_value = unsafe { mirror::value(rt, spec) }?;
    let key = intern::intern_static(rt, "name")?;
    let name_value = attribute::getattr(rt, spec_value, key)?;
    let Some(name_text) = Gc::<Str>::downcast(name_value).map(|text| text.to_string()) else {
        return Err(bad_argument(rt));
    };
    let mut iter = if original_def.is_null() {
        SlotIter::new(slots.cast(), SlotStruct::Generic)
    } else {
        // SAFETY: a valid definition.
        let legacy = unsafe { (*original_def).m_slots };
        SlotIter::new(legacy.cast_const().cast(), SlotStruct::Legacy)
    };
    iter.name = Some(name_text.clone());
    let mut def_like = if original_def.is_null() {
        DefLike {
            name: core::ptr::null(),
            doc: core::ptr::null(),
            size: 0,
            methods: null_mut(),
            traverse: None,
            clear: None,
            free: None,
        }
    } else {
        // SAFETY: as above.
        DefLike::of(unsafe { &*original_def })
    };
    let mut create: Option<CreateFn> = None;
    let mut exec: Option<ExecFn> = None;
    let mut token: *mut c_void = null_mut();
    // `Py_MOD_MULTIPLE_INTERPRETERS_SUPPORTED` without the slot.
    let mut multiple: usize = 1;
    // SAFETY: the slot arrays are valid (C API contract).
    while let Some(slot) = unsafe { iter.next(rt) } {
        let slot = slot?;
        let conflict = |rt: &mut Rt, slot: Slot, field: &str| -> Raised {
            rt.raise(
                Exc::SystemError,
                format!(
                    "module {name_text}: {} conflicts with PyModuleDef.{field}",
                    slot_name(slot.id)
                ),
            )
        };
        match c_int::from(slot.id) {
            // SAFETY: the slot holds a create function.
            Py_mod_create => create = unsafe { slot_fn::<CreateFn>(slot.value) },
            Py_mod_exec => {
                if original_def.is_null() {
                    if exec.is_some() {
                        return Err(rt.raise(
                            Exc::SystemError,
                            format!("module {name_text} has multiple Py_mod_exec slots"),
                        ));
                    }
                    // SAFETY: the slot holds an exec function.
                    exec = unsafe { slot_fn::<ExecFn>(slot.value) };
                }
            }
            Py_mod_abi => {
                // SAFETY: the slot holds a PyABIInfo pointer.
                let problem = unsafe { abi_problem(slot.value.cast()) };
                if let Some(problem) = problem {
                    return Err(rt.raise(Exc::ImportError, format!("{name_text}: {problem}")));
                }
                // SAFETY: a valid PyABIInfo (`abi_problem` rejected NULL).
                if abi == FileAbi::Stable && !unsafe { declares_stable(slot.value.cast()) } {
                    return Err(rt.raise(
                        Exc::ImportError,
                        format!(
                            "{name_text}: Py_mod_abi does not declare the stable ABI \
                             (PyABIInfo_STABLE) in a stable-ABI (abi3) file: x2 loads \
                             version-specific extension modules only when they are built \
                             against its own headers ({})",
                            crate::dynload::SOABI
                        ),
                    ));
                }
            }
            Py_mod_token => {
                if !original_def.is_null() && original_def.cast::<c_void>() != slot.value {
                    return Err(rt.raise(
                        Exc::SystemError,
                        format!("module {name_text}: arbitrary Py_mod_token not allowed with PyModuleDef"),
                    ));
                }
                token = slot.value;
            }
            Py_mod_name => {
                if !original_def.is_null() && def_like.name != slot.value.cast_const().cast() {
                    return Err(conflict(rt, slot, "m_name"));
                }
                def_like.name = slot.value.cast_const().cast();
            }
            Py_mod_doc => {
                if !original_def.is_null() && def_like.doc != slot.value.cast_const().cast() {
                    return Err(conflict(rt, slot, "m_doc"));
                }
                def_like.doc = slot.value.cast_const().cast();
            }
            Py_mod_state_size => {
                if !original_def.is_null() && def_like.size != slot.size() {
                    return Err(conflict(rt, slot, "m_size"));
                }
                def_like.size = slot.size();
            }
            Py_mod_methods => {
                if !original_def.is_null() && def_like.methods != slot.value.cast() {
                    return Err(conflict(rt, slot, "m_methods"));
                }
                def_like.methods = slot.value.cast();
            }
            Py_mod_state_traverse => {
                if !original_def.is_null() && fn_addr(def_like.traverse) != slot.value.addr() {
                    return Err(conflict(rt, slot, "m_traverse"));
                }
                // SAFETY: the slot holds a traverse function.
                def_like.traverse = unsafe { slot_fn(slot.value) };
            }
            Py_mod_state_clear => {
                if !original_def.is_null() && fn_addr(def_like.clear) != slot.value.addr() {
                    return Err(conflict(rt, slot, "m_clear"));
                }
                // SAFETY: the slot holds a clear function.
                def_like.clear = unsafe { slot_fn(slot.value) };
            }
            Py_mod_state_free => {
                if !original_def.is_null() && fn_addr(def_like.free) != slot.value.addr() {
                    return Err(conflict(rt, slot, "m_free"));
                }
                // SAFETY: the slot holds a free function.
                def_like.free = unsafe { slot_fn(slot.value) };
            }
            Py_mod_multiple_interpreters => multiple = slot.value.addr(),
            _ => {}
        }
    }
    if original_def.is_null() && !iter.saw(id(Py_mod_abi)) {
        return Err(rt.raise(
            Exc::SystemError,
            format!(
                "module {name_text} does not define Py_mod_abi, which is mandatory for modules \
                 defined from slots only."
            ),
        ));
    }
    if def_like.size < 0 {
        return Err(rt.raise(
            Exc::SystemError,
            format!(
                "module {name_text}: m_size may not be negative for multi-phase initialization"
            ),
        ));
    }
    // SAFETY: the C API runtime is a VmThread's.
    let vm = unsafe { VmThread::from_rt(rt) };
    if !vm::interpreters::allows_extension(vm, multiple) {
        return Err(vm::interpreters::refuse_module(rt, &name_text));
    }
    if let Some(base) = image_base {
        if multiple != crate::ffi::Py_MOD_PER_INTERPRETER_GIL_SUPPORTED.addr() {
            if !vm::interpreters::is_main(vm) && !vm::interpreters::checks_extensions(vm) {
                crate::binding::promote_image(vm, base);
                if !original_def.is_null() {
                    // Promoting a fresh image restored its pristine bytes, which reset
                    // `original_def`'s `ob_type` and `m_index`; re-initialize this binding's copy.
                    // SAFETY: valid definition (caller contract).
                    unsafe { PyModuleDef_Init(original_def) };
                }
            } else {
                crate::binding::register_candidate_image(base);
            }
        }
        crate::binding::mark_image_used(base);
    }
    let m = match create {
        Some(create) => {
            let created = {
                let _scope = CallScope::enter(rt);
                // SAFETY: the extension's create function with a live spec.
                unsafe { create(spec, original_def) }
            };
            if created.is_null() {
                if !rt.is_pending() {
                    let _ = rt.raise(
                        Exc::SystemError,
                        format!(
                            "creation of module {name_text} failed without setting an exception"
                        ),
                    );
                }
                return Err(rt.raised());
            }
            if rt.is_pending() {
                // SAFETY: the create function's new reference.
                unsafe { refcnt::decref(created) };
                return Err(raise_from_cause(rt, Exc::SystemError, |_| {
                    Ok(format!(
                        "creation of module {name_text} raised unreported exception"
                    ))
                }));
            }
            created
        }
        // SAFETY: after init.
        None => unsafe { new_module(rt, name_value) }?,
    };
    // SAFETY: `m` is a valid object we own.
    let finished = unsafe {
        finish_module(
            rt,
            m,
            &iter,
            def_like,
            original_def,
            token,
            exec,
            name_value,
        )
    };
    if finished.is_err() {
        // SAFETY: our reference.
        unsafe { refcnt::decref(m) };
    }
    finished.map(|()| m)
}

/// The part of `module_from_slots_and_spec` after creation: module fields, methods, doc.
unsafe fn finish_module(
    rt: &mut Rt,
    m: *mut PyObject,
    iter: &SlotIter,
    def_like: DefLike,
    original_def: *mut PyModuleDef,
    token: *mut c_void,
    exec: Option<ExecFn>,
    name_value: Value,
) -> PyResult<()> {
    let name_text = iter.name.clone().unwrap_or_default();
    // SAFETY: `m` is a valid object.
    if let Some(object) = unsafe { module_object(m) } {
        // SAFETY: a module struct we may write.
        unsafe {
            (*object).md_state = null_mut();
            copy_members(object, &def_like.members());
            if original_def.is_null() {
                (*object).md_token = token;
            } else {
                (*object).md_token = original_def.cast();
                (*object).md_token_is_def = true;
            }
            (*object).md_exec = exec;
        }
    } else {
        if def_like.size > 0
            || def_like.traverse.is_some()
            || def_like.clear.is_some()
            || def_like.free.is_some()
        {
            return Err(rt.raise(
                Exc::SystemError,
                format!("module {name_text} is not a module object, but requests module state"),
            ));
        }
        if iter.saw(id(Py_mod_exec)) {
            return Err(rt.raise(
                Exc::SystemError,
                format!(
                    "module {name_text} specifies execution slots, but did not create a ModuleType instance"
                ),
            ));
        }
        if !token.is_null() {
            return Err(rt.raise(
                Exc::SystemError,
                format!(
                    "module {name_text} specifies a token, but did not create a ModuleType instance"
                ),
            ));
        }
    }
    if !def_like.methods.is_null() {
        // SAFETY: after init.
        let name_op = unsafe { mirror::try_new_ref(rt, name_value) }?;
        // SAFETY: `m` and `name_op` are valid; the method table is the extension's.
        let status = unsafe { add_methods(m, name_op, def_like.methods) };
        // SAFETY: our reference.
        unsafe { refcnt::decref(name_op) };
        if status != 0 {
            // SAFETY: re-derived after exported calls.
            return Err(unsafe { crate::rt() }.raised());
        }
    }
    // SAFETY: as above.
    if !def_like.doc.is_null() && unsafe { PyModule_SetDocString(m, def_like.doc) } != 0 {
        // SAFETY: as above.
        return Err(unsafe { crate::rt() }.raised());
    }
    Ok(())
}

/// `PyModule_FromDefAndSpec2`: a module from a multi-phase definition and a spec (new
/// reference; the exec slots run in `PyModule_Exec`/`PyModule_ExecDef`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_FromDefAndSpec2(
    def: *mut PyModuleDef,
    spec: *mut PyObject,
    module_api_version: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract; `def` is a valid definition.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded contract.
    unsafe { from_def_and_spec(rt, def, spec, module_api_version, FileAbi::Own, None) }
}

/// `PyModule_FromDefAndSpec2` for a definition from a file whose suffix promises `abi`
/// (the import of an extension module).
///
/// # Safety
/// After init; `def` and `spec` are null or valid.
pub unsafe fn from_def_and_spec(
    rt: &mut Rt,
    def: *mut PyModuleDef,
    spec: *mut PyObject,
    module_api_version: c_int,
    abi: FileAbi,
    image_base: Option<usize>,
) -> *mut PyObject {
    if def.is_null() || spec.is_null() {
        let _ = bad_internal_call(rt, "Objects/moduleobject.c", 666);
        return null_mut();
    }
    // SAFETY: a valid definition (caller contract).
    unsafe { PyModuleDef_Init(def) };
    let spec_name = (|| -> PyResult<()> {
        // SAFETY: a valid spec object.
        let spec_value = unsafe { mirror::value(rt, spec) }?;
        let key = intern::intern_static(rt, "name")?;
        let name = attribute::getattr(rt, spec_value, key)?;
        let Some(text) = Gc::<Str>::downcast(name) else {
            return Err(bad_argument(rt));
        };
        let text = CString::new(text.to_string()).unwrap_or_default();
        // SAFETY: NUL-terminated.
        unsafe { check_api_version(rt, text.as_ptr(), module_api_version) }
    })();
    if spec_name.is_err() {
        return null_mut();
    }
    // SAFETY: valid definition and spec.
    unsafe { from_slots_and_spec(rt, core::ptr::null(), spec, def, abi, image_base) }
        .unwrap_or(null_mut())
}

/// `PyModule_FromSlotsAndSpec`: a module from a PEP 793 slot array and a spec (new reference).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_FromSlotsAndSpec(
    slots: *const PySlot,
    spec: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded contract.
    unsafe { from_slots(rt, slots, spec, FileAbi::Own, None) }
}

/// `PyModule_FromSlotsAndSpec` for slots from a file whose suffix promises `abi` (the import of
/// a PEP 793 extension module).
///
/// # Safety
/// After init; `slots` is null or a valid slot array, `spec` a valid object.
pub unsafe fn from_slots(
    rt: &mut Rt,
    slots: *const PySlot,
    spec: *mut PyObject,
    abi: FileAbi,
    image_base: Option<usize>,
) -> *mut PyObject {
    if slots.is_null() {
        let _ = rt.raise(
            Exc::SystemError,
            "PyModule_FromSlotsAndSpec called with NULL slots",
        );
        return null_mut();
    }
    // SAFETY: a valid slot array and spec.
    unsafe { from_slots_and_spec(rt, slots, spec, null_mut(), abi, image_base) }
        .unwrap_or(null_mut())
}

/// `run_exec_func`: runs one exec function and checks its result.
unsafe fn run_exec(rt: &mut Rt, module: *mut PyObject, exec: ExecFn) -> c_int {
    let status = {
        let _scope = CallScope::enter(rt);
        // SAFETY: the extension's exec function with a live module.
        unsafe { exec(module) }
    };
    let shown = |rt: &mut Rt| -> PyResult<String> {
        // SAFETY: `module` is a valid object.
        let value = unsafe { mirror::value(rt, module) }?;
        repr_text(rt, value)
    };
    if status != 0 {
        if !rt.is_pending()
            && let Ok(text) = shown(rt)
        {
            let _ = rt.raise(
                Exc::SystemError,
                format!("execution of {text} failed without setting an exception"),
            );
        }
        return -1;
    }
    if rt.is_pending() {
        let _ = raise_from_cause(rt, Exc::SystemError, |rt| {
            shown(rt).map(|text| format!("execution of module {text} raised unreported exception"))
        });
        return -1;
    }
    0
}

/// `alloc_state`: gives a module its (zeroed) state the first time it is executed.
unsafe fn ensure_state(rt: &mut Rt, module: *mut PyObject) -> PyResult<()> {
    // SAFETY: valid object (caller contract).
    if !unsafe { is_module(rt, module) } {
        // SAFETY: as above.
        return Err(unsafe { expected_module(rt, module) });
    }
    // SAFETY: as above.
    if let Some(object) = unsafe { module_object(module) } {
        // SAFETY: a module struct.
        let (size, state) = unsafe { ((*object).md_state_size, (*object).md_state) };
        if size >= 0 && state.is_null() {
            let state = alloc_state(rt, size)?;
            // SAFETY: as above.
            unsafe { (*object).md_state = state };
        }
    }
    Ok(())
}

/// `PyModule_Exec`: runs the module's exec slots once (allocating its state first); 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_Exec(module: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `module` is null or a valid object.
    if unsafe { ensure_state(rt, module) }.is_err() {
        return -1;
    }
    // SAFETY: as above.
    let Some(object) = (unsafe { module_object(module) }) else {
        return 0;
    };
    // SAFETY: a module struct.
    let (exec, def) = unsafe {
        (
            (*object).md_exec,
            (*object)
                .md_token_is_def
                .then(|| (*object).md_token.cast::<PyModuleDef>()),
        )
    };
    if let Some(exec) = exec {
        // SAFETY: the module's exec function.
        return unsafe { run_exec(rt, module, exec) };
    }
    match def {
        // SAFETY: the module's definition.
        Some(def) => unsafe { PyModule_ExecDef(module, def) },
        None => 0,
    }
}

/// `PyModule_ExecDef`: runs the `Py_mod_exec` slots of `def` on `module`; 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_ExecDef(module: *mut PyObject, def: *mut PyModuleDef) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `module` is null or a valid object.
    if unsafe { ensure_state(rt, module) }.is_err() {
        return -1;
    }
    // SAFETY: `def` is a valid definition.
    let slots = unsafe { (*def).m_slots };
    if slots.is_null() {
        return 0;
    }
    let mut iter = SlotIter::new(slots.cast_const().cast(), SlotStruct::Legacy);
    loop {
        // SAFETY: a valid slot array; the runtime is re-derived after exec functions ran.
        let rt = unsafe { crate::rt() };
        // SAFETY: as above.
        match unsafe { iter.next(rt) } {
            None => return 0,
            Some(Err(_)) => return -1,
            Some(Ok(slot)) if c_int::from(slot.id) == Py_mod_exec => {
                // SAFETY: the slot holds an exec function (non-null: checked by the iterator).
                if let Some(exec) = unsafe { slot_fn::<ExecFn>(slot.value) }
                    // SAFETY: as above.
                    && unsafe { run_exec(rt, module, exec) } < 0
                {
                    return -1;
                }
            }
            Some(Ok(_)) => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Adding to modules (`Python/modsupport.c`).

/// `_add_methods_to_object`: one builtin function per definition, bound to `module`.
unsafe fn add_methods(
    module: *mut PyObject,
    name: *mut PyObject,
    functions: *mut PyMethodDef,
) -> c_int {
    let mut def = functions;
    loop {
        // SAFETY: a sentinel-terminated method table (C API contract).
        let ml_name = unsafe { (*def).ml_name };
        if ml_name.is_null() {
            return 0;
        }
        // SAFETY: as above.
        let flags = unsafe { (*def).ml_flags };
        if flags & (METH_CLASS | METH_STATIC) != 0 {
            // SAFETY: exported-function context.
            let _ = unsafe { crate::rt() }.raise(
                Exc::ValueError,
                "module functions cannot set METH_CLASS or METH_STATIC",
            );
            return -1;
        }
        // SAFETY: a valid method definition, module and name.
        let func = unsafe { PyCMethod_New(def, module, name, null_mut()) };
        if func.is_null() {
            return -1;
        }
        // SAFETY: re-derived after the exported call; all objects are valid.
        let set = unsafe {
            let rt = crate::rt();
            (|| -> PyResult<()> {
                let target = mirror::value(rt, module)?;
                let value = mirror::value(rt, func)?;
                let key = text_value(rt, ml_name)?;
                attribute::setattr(rt, target, key, value)
            })()
        };
        // SAFETY: our reference.
        unsafe { refcnt::decref(func) };
        if set.is_err() {
            return -1;
        }
        def = def.wrapping_add(1);
    }
}

/// `PyModule_AddFunctions`: adds the functions of a sentinel-terminated table; 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_AddFunctions(
    m: *mut PyObject,
    functions: *mut PyMethodDef,
) -> c_int {
    // SAFETY: exported-function contract.
    let name = unsafe { PyModule_GetNameObject(m) };
    if name.is_null() {
        return -1;
    }
    // SAFETY: valid module, name and table.
    let status = unsafe { add_methods(m, name, functions) };
    // SAFETY: our reference.
    unsafe { refcnt::decref(name) };
    status
}

/// `PyModule_SetDocString`: sets `__doc__` from a UTF-8 string; 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_SetDocString(m: *mut PyObject, doc: *const c_char) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| -> PyResult<()> {
        // SAFETY: `doc` is NUL-terminated.
        let value = unsafe { text_value(rt, doc) }?;
        // SAFETY: `m` is a valid object.
        let target = unsafe { mirror::value(rt, m) }?;
        let key = rt.name(Name::Doc);
        attribute::setattr(rt, target, key, value)
    })();
    mirror::ret_int(result)
}

/// `module.__dict__[name] = value` with CPython's `PyModule_AddObjectRef` checks.
unsafe fn add_value(
    rt: &mut Rt,
    m: *mut PyObject,
    name: *const c_char,
    value: Value,
) -> PyResult<()> {
    // SAFETY: forwarded caller contract.
    if !unsafe { is_module(rt, m) } {
        return Err(rt.raise(
            Exc::TypeError,
            "PyModule_AddObjectRef() first argument must be a module",
        ));
    }
    // SAFETY: `m` is a module.
    let namespace = unsafe { namespace_of(rt, m) }?;
    // SAFETY: `name` is NUL-terminated.
    let key = unsafe { text_value(rt, name) }?;
    let key = match Gc::<Str>::downcast(key) {
        Some(text) => intern::intern(rt, text)?,
        None => key,
    };
    dict::setitem(rt, namespace, key, value)
}

/// `PyModule_AddObjectRef`: `module.name = value` (borrowed); 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_AddObjectRef(
    mod_: *mut PyObject,
    name: *const c_char,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `mod_` is null or a valid object.
    if !unsafe { is_module(rt, mod_) } {
        let _ = rt.raise(
            Exc::TypeError,
            "PyModule_AddObjectRef() first argument must be a module",
        );
        return -1;
    }
    if value.is_null() {
        if !rt.is_pending() {
            let _ = rt.raise(
                Exc::SystemError,
                "PyModule_AddObjectRef() must be called with an exception raised if value is NULL",
            );
        }
        return -1;
    }
    // SAFETY: `value` is a valid object.
    let result = unsafe { mirror::value(rt, value) }.and_then(|value| {
        // SAFETY: `mod_` is a module; NUL-terminated name.
        unsafe { add_value(rt, mod_, name, value) }
    });
    mirror::ret_int(result)
}

/// `PyModule_Add`: as `PyModule_AddObjectRef`, stealing `value` (also on failure).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_Add(
    mod_: *mut PyObject,
    name: *const c_char,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded contract.
    let status = unsafe { PyModule_AddObjectRef(mod_, name, value) };
    if !value.is_null() {
        // SAFETY: the stolen reference.
        unsafe { refcnt::decref(value) };
    }
    status
}

/// `PyModule_AddObject`: as `PyModule_AddObjectRef`, stealing `value` only on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_AddObject(
    mod_: *mut PyObject,
    name: *const c_char,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded contract.
    let status = unsafe { PyModule_AddObjectRef(mod_, name, value) };
    if status == 0 {
        // SAFETY: the stolen reference.
        unsafe { refcnt::decref(value) };
    }
    status
}

/// `PyModule_AddIntConstant`: `module.name = int(value)`; 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_AddIntConstant(
    m: *mut PyObject,
    name: *const c_char,
    value: core::ffi::c_long,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = int::from_i64(rt, value).and_then(|value| {
        // SAFETY: `m` is null or a valid object; NUL-terminated name.
        unsafe { add_value(rt, m, name, value) }
    });
    mirror::ret_int(result)
}

/// `PyModule_AddStringConstant`: `module.name = str(value)` (UTF-8); 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_AddStringConstant(
    m: *mut PyObject,
    name: *const c_char,
    value: *const c_char,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `value` is NUL-terminated.
    let result = unsafe { text_value(rt, value) }.and_then(|value| {
        // SAFETY: `m` is null or a valid object; NUL-terminated name.
        unsafe { add_value(rt, m, name, value) }
    });
    mirror::ret_int(result)
}

/// `PyModule_AddType`: readies `type` if needed and adds it under its short name; 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_AddType(
    module: *mut PyObject,
    type_: *mut PyTypeObject,
) -> c_int {
    // SAFETY: `type_` is a valid type object.
    unsafe {
        if (*type_).tp_flags & Py_TPFLAGS_READY == 0 && PyType_Ready(type_) < 0 {
            return -1;
        }
        let full = (*type_).tp_name;
        let bytes = c_bytes(full);
        let short = bytes
            .iter()
            .rposition(|&byte| byte == b'.')
            .map_or(full, |dot| full.add(dot + 1));
        PyModule_AddObjectRef(module, short, type_.cast())
    }
}

// ---------------------------------------------------------------------------------------------
// PyState_* (per-interpreter modules by index).

/// The `modules_by_index` list, created on demand.
unsafe fn by_index_list(rt: &mut Rt, create: bool) -> PyResult<Option<Gc<List>>> {
    // SAFETY: after init (caller contract).
    let state = unsafe { crate::state() };
    if let Some(root) = state.modules.by_index_root
        && let Some(list) = state
            .roots
            .get(root)
            .copied()
            .and_then(Gc::<List>::downcast)
    {
        return Ok(Some(list));
    }
    if !create {
        return Ok(None);
    }
    let value = list::from_slice(rt, &[])?;
    // SAFETY: after init; the state reference is not kept across the allocation.
    let root = unsafe { crate::add_root(value) };
    // SAFETY: as above.
    unsafe { crate::state() }.modules.by_index_root = Some(root);
    Ok(Gc::<List>::downcast(value))
}

/// `_modules_by_index_set(index, module)`.
unsafe fn by_index_set(rt: &mut Rt, index: Py_ssize_t, module: Value) -> PyResult<()> {
    // SAFETY: forwarded caller contract.
    let Some(table) = unsafe { by_index_list(rt, true) }? else {
        return Err(rt.raise(Exc::SystemError, "modules_by_index"));
    };
    let index = usize::try_from(index).unwrap_or(0);
    while list::len(table) <= index {
        list::append(rt, table, Value::NONE)?;
    }
    let key = int::from_i64(rt, i64::try_from(index).unwrap_or(i64::MAX))?;
    list::setitem(rt, table, key, module)
}

/// `_modules_by_index_check` + get: the module at `index`, if any.
unsafe fn by_index_get(rt: &mut Rt, index: Py_ssize_t) -> PyResult<Option<Value>> {
    if index <= 0 {
        return Ok(None);
    }
    // SAFETY: forwarded caller contract.
    let Some(table) = unsafe { by_index_list(rt, false) }? else {
        return Ok(None);
    };
    Ok(usize::try_from(index)
        .ok()
        .and_then(|index| list::item_at(table, index))
        .filter(|value| !value.is_none()))
}

/// Records a single-phase module under its definition's index (CPython's
/// `finish_singlephase_extension`), so `PyState_FindModule(def)` finds it; no-op for a null
/// `def`.
///
/// # Safety
/// After [`crate::init`]; `def` is null or the module's valid definition.
pub unsafe fn record_single_phase(
    rt: &mut Rt,
    module: Value,
    def: *mut PyModuleDef,
) -> PyResult<()> {
    if def.is_null() {
        return Ok(());
    }
    // SAFETY: a valid definition.
    let index = unsafe {
        if (*def).m_base.m_index == 0 {
            (*def).m_base.m_index = next_module_index();
        }
        (*def).m_base.m_index
    };
    // SAFETY: forwarded caller contract.
    unsafe { by_index_set(rt, index, module) }
}

/// `PyState_FindModule`: the module recorded for `module`'s index (borrowed), or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyState_FindModule(module: *mut PyModuleDef) -> *mut PyObject {
    // SAFETY: exported-function contract; `module` is a valid definition.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    let (slots, index) = unsafe { ((*module).m_slots, (*module).m_base.m_index) };
    if !slots.is_null() {
        return null_mut();
    }
    // SAFETY: after init.
    match unsafe { by_index_get(rt, index) } {
        Ok(Some(found)) => {
            // SAFETY: the list keeps the module alive, so its bound mirror stays valid.
            let op = unsafe { mirror::new_ref(rt, found) };
            if !op.is_null() {
                // SAFETY: borrowed result: the binding outlives this reference.
                unsafe { refcnt::decref(op) };
            }
            op
        }
        _ => null_mut(),
    }
}

/// `PyState_AddModule`: records `module` (borrowed) for `def`'s index; 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyState_AddModule(module: *mut PyObject, def: *mut PyModuleDef) -> c_int {
    if def.is_null() {
        crate::fatal("PyState_AddModule: module definition is NULL");
    }
    // SAFETY: exported-function contract; valid definition and module.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    let (slots, index) = unsafe { ((*def).m_slots, (*def).m_base.m_index) };
    if !slots.is_null() {
        let _ = rt.raise(
            Exc::SystemError,
            "PyState_AddModule called on module with slots",
        );
        return -1;
    }
    // SAFETY: as above.
    let result = unsafe { mirror::value(rt, module) }.and_then(|value| {
        // SAFETY: after init.
        if unsafe { by_index_get(rt, index) }? == Some(value) {
            crate::fatal(&format!(
                "PyState_AddModule: module {module:p} already added"
            ));
        }
        // SAFETY: after init.
        unsafe { by_index_set(rt, index, value) }
    });
    mirror::ret_int(result)
}

/// `_PyState_AddModule` (stable ABI only, for extensions built against 3.2-3.5): records
/// `module` (borrowed) for `def`'s index without `PyState_AddModule`'s duplicate check; 0 or -1
/// (a NULL `def` returns -1 with the caller's exception pending). `tstate` is the interpreter
/// thread's state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyState_AddModule(
    _tstate: *mut crate::runtime::PyThreadState,
    module: *mut PyObject,
    def: *mut PyModuleDef,
) -> c_int {
    if def.is_null() {
        return -1;
    }
    // SAFETY: exported-function contract; valid definition and module.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    let (slots, index) = unsafe { ((*def).m_slots, (*def).m_base.m_index) };
    if !slots.is_null() {
        let _ = rt.raise(
            Exc::SystemError,
            "PyState_AddModule called on module with slots",
        );
        return -1;
    }
    // SAFETY: as above.
    let result = unsafe { mirror::value(rt, module) }
        // SAFETY: after init.
        .and_then(|value| unsafe { by_index_set(rt, index, value) });
    mirror::ret_int(result)
}

/// `PyState_RemoveModule`: forgets the module recorded for `def`'s index; 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyState_RemoveModule(def: *mut PyModuleDef) -> c_int {
    // SAFETY: exported-function contract; valid definition.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    let (slots, index) = unsafe { ((*def).m_slots, (*def).m_base.m_index) };
    if !slots.is_null() {
        let _ = rt.raise(
            Exc::SystemError,
            "PyState_RemoveModule called on module with slots",
        );
        return -1;
    }
    if index <= 0 {
        crate::fatal("_modules_by_index_clear_one: invalid module index");
    }
    // SAFETY: after init.
    let table = match unsafe { by_index_list(rt, false) } {
        Ok(Some(table)) => table,
        Ok(None) => {
            crate::fatal("_modules_by_index_clear_one: Interpreters module-list not accessible.")
        }
        Err(_) => return -1,
    };
    if usize::try_from(index).is_ok_and(|index| index >= list::len(table)) {
        crate::fatal("_modules_by_index_clear_one: Module index out of bounds.");
    }
    let result = int::from_i64(rt, i64::try_from(index).unwrap_or(i64::MAX))
        .and_then(|key| list::setitem(rt, table, key, Value::NONE));
    mirror::ret_int(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_slots_resolve_like_cpython() {
        assert_eq!(resolve_mod_slot(1), id(Py_mod_create));
        assert_eq!(resolve_mod_slot(4), id(Py_mod_gil));
        assert_eq!(resolve_mod_slot(id(Py_mod_token)), id(Py_mod_token));
        assert_eq!(resolve_mod_slot(56), SLOT_INVALID);
        assert_eq!(resolve_mod_slot(93), SLOT_INVALID);
        assert_eq!(slot_name(101), "Py_mod_doc");
        assert_eq!(slot_name(500), "<unknown_slot>");
        assert_eq!(slot_name(SLOT_INVALID), "Py_slot_invalid");
    }

    #[test]
    fn abi_info_checks_match_cpython() {
        let mut ok = PyABIInfo {
            abiinfo_major_version: 1,
            abiinfo_minor_version: 0,
            flags: PyABIInfo_GIL,
            build_version: 0,
            abi_version: 0x030f_0000,
        };
        // SAFETY: valid infos.
        unsafe {
            assert_eq!(abi_problem(&raw mut ok), None);
            let mut future = PyABIInfo {
                flags: PyABIInfo_STABLE | PyABIInfo_GIL,
                abi_version: 0x0400_0000,
                ..ok
            };
            assert_eq!(
                abi_problem(&raw mut future).as_deref(),
                Some("incompatible future stable ABI version (4.0)")
            );
            let mut minor = PyABIInfo {
                abi_version: 0x030e_0000,
                ..ok
            };
            assert_eq!(
                abi_problem(&raw mut minor).as_deref(),
                Some("incompatible ABI version (3.14)")
            );
            let mut ft = PyABIInfo {
                flags: PyABIInfo_FREETHREADED,
                abi_version: 0,
                ..ok
            };
            assert_eq!(
                abi_problem(&raw mut ft).as_deref(),
                Some("only compatible with free-threaded CPython")
            );
            let mut zero = PyABIInfo {
                abiinfo_major_version: 0,
                flags: PyABIInfo_FREETHREADED,
                ..ok
            };
            assert_eq!(abi_problem(&raw mut zero), None);
            assert_eq!(abi_problem(null_mut()).as_deref(), Some("NULL PyABIInfo"));
        }
    }
}
