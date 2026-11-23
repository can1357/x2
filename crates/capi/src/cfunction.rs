//! C functions as x2 callables.
//!
//! `PyMethodDef` entries of every calling convention become leaked [`MethodDef`]s whose shared body ([`NativeFn::Foreign`]) converts the arguments,
//! calls the C function inside a [`CallScope`] and converts its result
//! (`docs/contracts/capi.md` §8, §7); the `PyCFunction_*`/`PyCMethod_New` family; and the
//! `CFunction` mirror kind (`PyCMethodObject`), whose `m_ml`/`m_self`/`mm_class` the inline
//! `PyCFunction_GET_*` helpers read.
//!
//! [`MethodDef`] is `&'static` by the objects API, so each distinct C definition gets one
//! leaked definition for the process, deduplicated by its C address and contents (contract
//! §8); C method tables are static data with the same lifetime.

use core::ffi::{CStr, c_char, c_int};
use core::mem::transmute;
use core::ptr::{self, null_mut};
use std::cell::RefCell;
use std::collections::HashMap;

use abi::{ObjKind, Value};
use objects::descr::{self, NativeFunction};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, MethodKind, Name, NativeFn, PyResult, Raised, Rt, Type,
    attribute, family_of,
};
use vm::VmThread;

use crate::call::{self, CArgs};
use crate::ffi::{
    METH_CLASS, METH_FASTCALL, METH_KEYWORDS, METH_METHOD, METH_NOARGS, METH_O, METH_STATIC,
    METH_VARARGS, PyCFunction, PyCFunctionObject, PyCMethodObject, PyMethodDef, PyObject,
    PyTypeObject,
};
use crate::mirror::{self, AddrMap, KindOps, MirrorFlags, MirrorKind};
use crate::{CallScope, refcnt};

/// The `ml_flags` bits that select the calling convention.
const CONVENTION: c_int =
    METH_VARARGS | METH_FASTCALL | METH_NOARGS | METH_O | METH_KEYWORDS | METH_METHOD;
/// `METH_VARARGS | METH_KEYWORDS`.
const VARARGS_KEYWORDS: c_int = METH_VARARGS | METH_KEYWORDS;
/// `METH_FASTCALL | METH_KEYWORDS`.
const FASTCALL_KEYWORDS: c_int = METH_FASTCALL | METH_KEYWORDS;
/// `METH_METHOD | METH_FASTCALL | METH_KEYWORDS`.
const METHOD_FASTCALL_KEYWORDS: c_int = METH_METHOD | METH_FASTCALL | METH_KEYWORDS;

/// What a C method definition becomes in its x2 [`MethodDef`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DefKind {
    /// An instance method (`method_descriptor`) or a builtin function.
    Method,
    /// A class method (`classmethod_descriptor`).
    ClassMethod,
    /// A static method (`staticmethod` around a builtin function).
    StaticMethod,
}

/// The C side of a definition made by [`method_def`] (its [`MethodDef::data`]).
#[derive(Debug)]
pub(crate) struct CMethod {
    /// The C definition; read at every call, as CPython does.
    pub(crate) ml: *mut PyMethodDef,
    /// The defining class passed to `METH_METHOD` functions (one reference held forever),
    /// or null.
    pub(crate) class: *mut PyTypeObject,
    /// `tp_name` of the type whose namespace holds the descriptor, for messages.
    pub(crate) owner_name: Option<&'static str>,
    /// `__qualname__` of that type, for messages.
    pub(crate) owner_qualname: Option<&'static str>,
}

/// One registered definition and the C facts it was made from.
struct Entry {
    meth: usize,
    flags: c_int,
    name: usize,
    doc: usize,
    class: usize,
    owner: usize,
    owner_name: Option<&'static str>,
    kind: DefKind,
    def: &'static MethodDef,
}

/// The definitions made for C method tables (deduplicated) and the C definitions made for
/// x2 builtins, for the bound C API state.
#[derive(Default)]
struct Registry {
    /// Address of the `CapiState` the entries belong to.
    state: usize,
    /// `PyMethodDef` address → the definitions made from it.
    methods: HashMap<usize, Vec<Entry>>,
    /// `MethodDef` address → its C side.
    by_def: AddrMap<&'static CMethod>,
    /// `MethodDef` address of an x2 builtin → the `PyMethodDef` its mirrors point to.
    synthesized: AddrMap<usize>,
    /// (definition address, [`DirectSelf`] tag, pinned mirror address, positional count) →
    /// the leaked [`DirectSite`] of that key.
    direct: HashMap<(usize, usize, usize, usize), usize>,
}

static REGISTRY: crate::GilShared<RefCell<Registry>> =
    crate::GilShared::new(|| RefCell::new(Registry::default()));

/// Runs `f` on the registry of the current C API state (emptied when the state changed).
fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    // SAFETY: called from exported functions and trampolines, after init.
    let state = ptr::from_mut(unsafe { crate::state() }) as usize;
    REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        if registry.state != state {
            *registry = Registry {
                state,
                ..Registry::default()
            };
        }
        f(&mut registry)
    })
}

/// Registers the `CFunction` mirror kind.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the area init signature of contract §3.2"
)]
pub(crate) fn init(_rt: &mut Rt) -> PyResult<()> {
    // SAFETY: called by `crate::init` after the state exists.
    unsafe { mirror::register_kind(MirrorKind::CFunction, &CFUNCTION_OPS) };
    Ok(())
}

/// The operations of the `CFunction` kind.
static CFUNCTION_OPS: KindOps = KindOps {
    size: cfunction_size,
    init: cfunction_init,
    bind: Some(cfunction_bind),
    refresh: Some(cfunction_refresh),
    clear: Some(cfunction_clear),
    live_size: None,
    set_live_size: None,
};

/// A `CFunction` object: the `PyCMethodObject` C code sees, then x2's own word.
#[repr(C)]
struct CFunctionBlock {
    /// The fields of `methodobject.h`.
    method: PyCMethodObject,
    /// For a bound method [`bound_method`] made without an x2 object: a counted reference
    /// to the C object of the `method_descriptor` it binds (kept until the block is freed);
    /// null for every other `CFunction` object.
    descriptor: *mut PyObject,
}

/// Every `CFunction` object is a [`CFunctionBlock`].
const fn cfunction_size(_rt: &Rt, _value: Value) -> usize {
    size_of::<CFunctionBlock>()
}

/// `KindOps::bind`: the x2 builtin method a C-primary bound method ([`bound_method`])
/// stands for, made as its descriptor's `__get__` on `m_self` makes it.
unsafe fn cfunction_bind(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    let block = op.cast::<CFunctionBlock>();
    // SAFETY: an unbound CFunction object (KindOps contract).
    let (descriptor, self_op, flags) = unsafe {
        (
            (*block).descriptor,
            (*block).method.func.m_self,
            mirror::flags_of(op),
        )
    };
    if descriptor.is_null() || self_op.is_null() {
        return Err(rt.raise(
            Exc::SystemError,
            if flags & MirrorFlags::ORPHAN != 0 {
                "a C object whose Python object was destroyed crossed into Python"
            } else {
                "a C object of this kind cannot cross into Python"
            },
        ));
    }
    // Both stay alive through the counted references the block holds.
    // SAFETY: valid objects (the block's references).
    let instance = unsafe { mirror::value(rt, self_op) }?;
    // SAFETY: as above.
    let descriptor = unsafe { mirror::value(rt, descriptor) }?;
    match descr::native_get(rt, descriptor, Some(instance), Value::NONE)? {
        Some(bound) => Ok(bound),
        None => Err(rt.raise(
            Exc::SystemError,
            "a C method object's descriptor is not a method descriptor",
        )),
    }
}

/// CPython's `method_get` for the attribute `descriptor` `PyObject_GenericGetAttr` found on
/// `ty`, the type of `self_op`: when it is the `method_descriptor` of a C method definition
/// that applies to `ty`, a new C-primary bound method object (`PyCMethod_New(ml, self, NULL,
/// class)`, holding the descriptor) whose x2 builtin method is made only when it crosses
/// into Python ([`cfunction_bind`]; a result handed back to x2 is copied and freed,
/// `mirror::steal_result`). `None` for any other descriptor.
///
/// # Safety
/// After init; `self_op` is a valid object whose x2 value has type `ty`.
pub(crate) unsafe fn bound_method(
    rt: &mut Rt,
    self_op: *mut PyObject,
    ty: Gc<Type>,
    descriptor: Value,
) -> PyResult<Option<*mut PyObject>> {
    if !rt.is_exact(descriptor, BuiltinType::MethodDescriptor) {
        return Ok(None);
    }
    let Some(descr::NativeEntry::Unbound { def, owner }) = descr::native_entry(descriptor) else {
        return Ok(None);
    };
    let MethodKind::Method(NativeFn::Foreign(body)) = def.kind else {
        return Ok(None);
    };
    if !ptr::fn_addr_eq(body, call_c_method as objects::ForeignFn)
        || !descr::receiver_fits(ty, owner)
    {
        return Ok(None);
    }
    // SAFETY: `method_def` gives every definition with this body its leaked CMethod as data.
    let cmethod = unsafe { &*(def.data as *const CMethod) };
    // C never sees this reference, so an existing mirror is taken without its hand-out
    // refresh.
    // SAFETY: after init (caller contract); a bound mirror is valid while bound.
    let descriptor_op = match unsafe { mirror::lookup(descriptor) } {
        Some(op) => {
            // SAFETY: as above.
            unsafe { refcnt::incref(op) };
            op
        }
        // SAFETY: after init (caller contract).
        None => unsafe { mirror::try_new_ref(rt, descriptor) }?,
    };
    let function_type = crate::types::builtin::static_type(BuiltinType::BuiltinFunction);
    // SAFETY: after init; a static type object.
    let op = match unsafe {
        mirror::alloc_object(
            rt,
            size_of::<CFunctionBlock>(),
            MirrorKind::CFunction,
            function_type,
        )
    } {
        Ok(op) => op,
        Err(raised) => {
            // SAFETY: the reference taken above.
            unsafe { refcnt::decref(descriptor_op) };
            return Err(raised);
        }
    };
    let block = op.cast::<CFunctionBlock>();
    // SAFETY: a fresh zeroed block of a CFunctionBlock; `self_op` is valid (caller contract).
    unsafe {
        refcnt::incref(self_op);
        (*block).method.func.m_ml = cmethod.ml;
        (*block).method.func.m_self = self_op;
        (*block).method.func.vectorcall = Some(call::x2_vectorcall);
        (*block).method.mm_class = cmethod.class;
        (*block).descriptor = descriptor_op;
        retype_cmethod(op);
    }
    Ok(Some(op))
}

/// Fills `m_ml`, `m_self`, `vectorcall` and `mm_class` of a builtin function's mirror.
unsafe fn cfunction_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let Some(function) = Gc::<NativeFunction>::downcast(value) else {
        return Ok(());
    };
    let def = function.def();
    let (ml, class) = match c_method_of(def) {
        Some(cmethod) => (cmethod.ml, cmethod.class),
        None => (synthesized_def(rt, def)?, null_mut()),
    };
    let bound = function.bound();
    let self_op = if bound.is_unbound() {
        null_mut()
    } else {
        // SAFETY: after init.
        unsafe { mirror::try_new_ref(rt, bound) }?
    };
    let object = op.cast::<PyCMethodObject>();
    // SAFETY: a fresh mirror of the size of a PyCMethodObject.
    unsafe {
        (*object).func.m_ml = ml;
        (*object).func.m_self = self_op;
        (*object).func.m_module = null_mut();
        (*object).func.m_weakreflist = null_mut();
        (*object).func.vectorcall = Some(call::x2_vectorcall);
        (*object).mm_class = class;
        retype_cmethod(op);
    }
    Ok(())
}

/// Keeps a `METH_METHOD` function's mirror typed `PyCMethod_Type` after Core's `ob_type`
/// refresh (which sets the static of `builtin_function_or_method`).
unsafe fn cfunction_refresh(_rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: a CFunction mirror (the kind's contract).
    unsafe { retype_cmethod(op) };
}

/// `ob_type` = `PyCMethod_Type` for a mirror whose `mm_class` is set, as CPython allocates
/// `METH_METHOD` functions (`PyCMethod_Check`, asserted by `PyCFunction_GET_CLASS`).
///
/// # Safety
/// `op` is a filled `CFunction` mirror.
unsafe fn retype_cmethod(op: *mut PyObject) {
    let cmethod_type = &raw mut crate::types::builtin::PyCMethod_Type;
    // SAFETY: a CFunction mirror; both types are statically allocated (immortal), so the
    // count changes are formal.
    unsafe {
        if (*op.cast::<PyCMethodObject>()).mm_class.is_null() || (*op).ob_type == cmethod_type {
            return;
        }
        let previous = (*op).ob_type;
        refcnt::incref(cmethod_type.cast());
        (*op).ob_type = cmethod_type;
        if !previous.is_null() {
            refcnt::decref(previous.cast());
        }
    }
}

/// Releases the references a builtin function's object holds.
unsafe fn cfunction_clear(_rt: &mut Rt, op: *mut PyObject) {
    let block = op.cast::<CFunctionBlock>();
    // SAFETY: a CFunction object being released; the fields hold owned references or null.
    unsafe {
        let object = &raw mut (*block).method.func;
        let self_op = (*object).m_self;
        let module = (*object).m_module;
        let descriptor = (*block).descriptor;
        (*object).m_self = null_mut();
        (*object).m_module = null_mut();
        (*block).descriptor = null_mut();
        refcnt::xdecref(self_op);
        refcnt::xdecref(module);
        refcnt::xdecref(descriptor);
    }
}

/// The `PyMethodDef` the mirrors of a native function or method descriptor with definition
/// `def` show: the C definition of a C method, else a synthesized one.
pub(crate) fn method_pointer(rt: &mut Rt, def: &'static MethodDef) -> PyResult<*mut PyMethodDef> {
    match c_method_of(def) {
        Some(cmethod) => Ok(cmethod.ml),
        None => synthesized_def(rt, def),
    }
}

/// The C side of `def` when [`method_def`] made it.
pub(crate) fn c_method_of(def: &'static MethodDef) -> Option<&'static CMethod> {
    let body = match def.kind {
        MethodKind::Method(body)
        | MethodKind::ClassMethod(body)
        | MethodKind::StaticMethod(body) => Some(body),
        _ => None,
    };
    if let Some(NativeFn::Foreign(f)) = body
        && ptr::fn_addr_eq(f, call_c_method as objects::ForeignFn)
    {
        // SAFETY: `method_def` gives every definition with this body its leaked CMethod as
        // data (what `call_c_method` reads).
        return Some(unsafe { &*(def.data as *const CMethod) });
    }
    with_registry(|registry| registry.by_def.get(&ptr::from_ref(def).addr()).copied())
}

/// The `PyMethodDef` the mirrors of an x2 builtin point to: its name, `METH_VARARGS |
/// METH_KEYWORDS` (so C callers use the call protocol) and an entry point that raises.
fn synthesized_def(rt: &mut Rt, def: &'static MethodDef) -> PyResult<*mut PyMethodDef> {
    let key = ptr::from_ref(def).addr();
    if let Some(existing) = with_registry(|registry| registry.synthesized.get(&key).copied()) {
        return Ok(existing as *mut PyMethodDef);
    }
    let Ok(name) = std::ffi::CString::new(def.name) else {
        return Err(rt.raise(Exc::SystemError, "a builtin name contains a NUL character"));
    };
    let entry: unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> *mut PyObject =
        x2_builtin_entry;
    // SAFETY: PyMethodDef stores every convention as a PyCFunction; METH_VARARGS |
    // METH_KEYWORDS tells readers to call it with three arguments, as it is defined.
    let meth: PyCFunction = Some(unsafe {
        transmute::<
            unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> *mut PyObject,
            unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject,
        >(entry)
    });
    let leaked = Box::leak(Box::new(PyMethodDef {
        ml_name: name.into_raw(),
        ml_meth: meth,
        ml_flags: VARARGS_KEYWORDS,
        ml_doc: ptr::null(),
    }));
    let address = ptr::from_mut(leaked).addr();
    with_registry(|registry| registry.synthesized.insert(key, address));
    Ok(ptr::from_mut(leaked))
}

/// The `ml_meth` of a builtin implemented by x2: it has no C body, so a direct call raises.
unsafe extern "C" fn x2_builtin_entry(
    _self: *mut PyObject,
    _args: *mut PyObject,
    _kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    call::leave_pending(rt.raise(
        Exc::SystemError,
        "the C entry point of a builtin implemented by x2 cannot be called; call the function object",
    ));
    null_mut()
}

/// The text of a C string for messages (invalid UTF-8 replaced).
///
/// # Safety
/// `text` is null or NUL-terminated.
pub(crate) unsafe fn lossy(text: *const c_char) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: NUL-terminated (caller contract).
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

/// A C name as a leaked `&'static str`; `UnicodeDecodeError` (as `PyUnicode_FromString`)
/// when it is not UTF-8.
///
/// # Safety
/// `text` is NUL-terminated.
pub(crate) unsafe fn leak_name(rt: &mut Rt, text: *const c_char) -> PyResult<&'static str> {
    // SAFETY: NUL-terminated (caller contract).
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    match core::str::from_utf8(bytes) {
        Ok(name) => Ok(&*Box::leak(name.to_owned().into_boxed_str())),
        Err(_) => Err(match call::text_from_bytes(rt, bytes) {
            Err(raised) => raised,
            Ok(_) => rt.raise(Exc::SystemError, "a C name is not valid UTF-8"),
        }),
    }
}

/// A leaked docstring, or `None` for a null pointer (invalid UTF-8 replaced).
///
/// # Safety
/// `text` is null or NUL-terminated.
pub(crate) unsafe fn leak_doc(text: *const c_char) -> Option<&'static str> {
    if text.is_null() {
        return None;
    }
    // SAFETY: forwarded caller contract.
    Some(Box::leak(unsafe { lossy(text) }.into_boxed_str()))
}

/// True when `flags` select one of CPython's seven calling conventions.
const fn is_convention(flags: c_int) -> bool {
    matches!(
        flags & CONVENTION,
        METH_VARARGS
            | VARARGS_KEYWORDS
            | METH_FASTCALL
            | FASTCALL_KEYWORDS
            | METH_NOARGS
            | METH_O
            | METHOD_FASTCALL_KEYWORDS
    )
}

/// `SystemError: <name>() method: bad call flags` unless `flags` name a calling convention.
fn check_flags(rt: &mut Rt, name: &str, flags: c_int) -> PyResult<()> {
    if is_convention(flags) {
        return Ok(());
    }
    Err(rt.raise(Exc::SystemError, format!("{name}() method: bad call flags")))
}

/// The leaked x2 definition of the C method table entry `ml` (deduplicated).
///
/// `class` is the defining class of a `METH_METHOD` entry (null otherwise; `PyCMethod_New`'s
/// checks are made here), `owner` the type whose namespace will hold the descriptor (for
/// messages), `kind` what the definition installs.
///
/// # Safety
/// After init; `ml` is null or a valid `PyMethodDef` that outlives every function made from
/// it (CPython's requirement); `class` is null or a valid type object.
pub(crate) unsafe fn method_def(
    rt: &mut Rt,
    ml: *mut PyMethodDef,
    class: *mut PyTypeObject,
    owner: Option<Gc<Type>>,
    kind: DefKind,
) -> PyResult<&'static MethodDef> {
    if ml.is_null() {
        return Err(call::bad_internal_call(rt, ""));
    }
    // SAFETY: a valid definition (caller contract).
    let (name_ptr, meth, flags, doc_ptr) =
        unsafe { ((*ml).ml_name, (*ml).ml_meth, (*ml).ml_flags, (*ml).ml_doc) };
    if name_ptr.is_null() {
        return Err(call::bad_internal_call(rt, ""));
    }
    // SAFETY: NUL-terminated C name.
    let shown = unsafe { lossy(name_ptr) };
    check_flags(rt, &shown, flags)?;
    if flags & METH_METHOD != 0 && class.is_null() {
        return Err(rt.raise(
            Exc::SystemError,
            "attempting to create PyCMethod with a METH_METHOD flag but no class",
        ));
    }
    if flags & METH_METHOD == 0 && !class.is_null() {
        return Err(rt.raise(
            Exc::SystemError,
            "attempting to create PyCFunction with class but no METH_METHOD flag",
        ));
    }
    let owner_name = owner.map(|owner| owner.display_name().to_string());
    let meth_addr = meth.map_or(0, |f| f as usize);
    let owner_addr = owner.map_or(0, |owner| owner.as_ptr().addr());
    let found = with_registry(|registry| {
        registry.methods.get(&ml.addr()).and_then(|entries| {
            entries
                .iter()
                .find(|entry| {
                    entry.meth == meth_addr
                        && entry.flags == flags
                        && entry.name == name_ptr.addr()
                        && entry.doc == doc_ptr.addr()
                        && entry.class == class.addr()
                        && entry.owner == owner_addr
                        && entry.owner_name == owner_name.as_deref()
                        && entry.kind == kind
                })
                .map(|entry| entry.def)
        })
    });
    if let Some(def) = found {
        return Ok(def);
    }
    // SAFETY: NUL-terminated C name and docstring.
    let name = unsafe { leak_name(rt, name_ptr) }?;
    // SAFETY: as above.
    let doc = unsafe { leak_doc(doc_ptr) };
    let owner_name: Option<&'static str> =
        owner_name.map(|text| &*Box::leak(text.into_boxed_str()));
    let owner_qualname: Option<&'static str> = owner.map(|owner| {
        let qualname =
            call::text_of(owner.qualname.get()).unwrap_or_else(|| owner.display_name().to_string());
        &*Box::leak(qualname.into_boxed_str())
    });
    if !class.is_null() {
        // SAFETY: a valid type object; the reference is kept by the leaked definition.
        unsafe { refcnt::incref(class.cast()) };
    }
    let cmethod: &'static CMethod = Box::leak(Box::new(CMethod {
        ml,
        class,
        owner_name,
        owner_qualname,
    }));
    let body = NativeFn::Foreign(call_c_method);
    let made = match kind {
        DefKind::Method => MethodDef::method(name, body),
        DefKind::ClassMethod => MethodDef::class_method(name, body),
        DefKind::StaticMethod => MethodDef::static_method(name, body),
    }
    .as_method_descriptor()
    .with_data(ptr::from_ref(cmethod).addr());
    let made = match doc {
        Some(doc) => made.with_doc(doc),
        None => made,
    };
    let def: &'static MethodDef = Box::leak(Box::new(made));
    with_registry(|registry| {
        registry.by_def.insert(ptr::from_ref(def).addr(), cmethod);
        crate::descr::record_doc_source(def, crate::descr::DocSource::Method(ml));
        registry.methods.entry(ml.addr()).or_default().push(Entry {
            meth: meth_addr,
            flags,
            name: name_ptr.addr(),
            doc: doc_ptr.addr(),
            class: class.addr(),
            owner: owner_addr,
            owner_name,
            kind,
            def,
        });
    });
    Ok(def)
}

/// True when `value` is a module object.
pub(crate) fn is_module(value: Value) -> bool {
    family_of(value) == Some(ObjKind::Module)
}

/// CPython's `_PyObject_FunctionStr` of the C function `def` called with `self_`:
/// `module.name()` for module functions (`name()` for `builtins` or none), `Owner.name()` for
/// methods, `Class.name()` for class methods and builtins bound to an object.
fn function_str(
    rt: &mut Rt,
    def: &'static MethodDef,
    cmethod: &CMethod,
    self_: Value,
) -> PyResult<String> {
    let name = def.name;
    if self_.is_unbound() {
        return Ok(format!("{name}()"));
    }
    if is_module(self_) {
        let key = rt.name(Name::DunderName);
        let module = attribute::getattr_opt(rt, self_, key)?;
        return Ok(match module.and_then(call::text_of) {
            Some(module) if module != "builtins" => format!("{module}.{name}()"),
            _ => format!("{name}()"),
        });
    }
    let owner = match def.kind {
        MethodKind::StaticMethod(_) | MethodKind::Method(_) => {
            cmethod.owner_qualname.map(str::to_owned)
        }
        _ => None,
    };
    let qualname = owner.unwrap_or_else(|| {
        let class = Gc::<Type>::downcast(self_).unwrap_or_else(|| rt.type_of(self_));
        call::text_of(class.qualname.get()).unwrap_or_else(|| class.display_name().to_string())
    });
    Ok(format!("{qualname}.{name}()"))
}

/// The `repr` of the callable CPython would name in "returned NULL without setting an
/// exception": the module function, the method descriptor an instance call goes through, or
/// the builtin bound to a class.
fn describe(rt: &Rt, def: &'static MethodDef, cmethod: &CMethod, self_: Value) -> String {
    let name = def.name;
    if self_.is_unbound() || self_.is_none() || is_module(self_) {
        return format!("<built-in function {name}>");
    }
    match (def.kind, cmethod.owner_name) {
        (MethodKind::Method(_), Some(owner)) => format!("<method '{name}' of '{owner}' objects>"),
        _ => format!(
            "<built-in method {name} of {} object at {:#x}>",
            rt.type_name(self_),
            self_.id()
        ),
    }
}

/// `TypeError: <function>() takes no keyword arguments`, worded as CPython's vectorcall
/// paths do (function string) or as `cfunction_call` does for `METH_VARARGS` builtins
/// (the bare C name).
fn no_keywords(
    rt: &mut Rt,
    def: &'static MethodDef,
    cmethod: &CMethod,
    self_: Value,
    bare: bool,
) -> Raised {
    let shown = if bare {
        format!("{}()", def.name)
    } else {
        match function_str(rt, def, cmethod, self_) {
            Ok(shown) => shown,
            Err(raised) => return raised,
        }
    };
    rt.raise(
        Exc::TypeError,
        format!("{shown} takes no keyword arguments"),
    )
}

/// The shared body of every C method definition: CPython's `cfunction_vectorcall_*`,
/// `cfunction_call` and `method_vectorcall_*` after the receiver checks x2 made.
fn call_c_method(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    // SAFETY: only `method_def` installs this body; its data is a leaked CMethod.
    let cmethod = unsafe { &*(def.data as *const CMethod) };
    let ml = cmethod.ml;
    // SAFETY: the definition outlives its functions (CPython's requirement).
    let (flags, meth) = unsafe { ((*ml).ml_flags, (*ml).ml_meth) };
    let convention = flags & CONVENTION;
    let keywords = if kwnames.is_none() {
        0
    } else {
        call::keyword_count(kwnames)
    };
    let nargs = args.len() - keywords;
    if keywords != 0 {
        match convention {
            METH_NOARGS | METH_O | METH_FASTCALL => {
                return Err(no_keywords(rt, def, cmethod, self_, false));
            }
            METH_VARARGS => {
                let bare = !matches!(def.kind, MethodKind::Method(_))
                    || cmethod.owner_name.is_none()
                    || self_.is_unbound()
                    || is_module(self_);
                return Err(no_keywords(rt, def, cmethod, self_, bare));
            }
            _ => {}
        }
    }
    if convention == METH_NOARGS && nargs != 0 {
        let shown = function_str(rt, def, cmethod, self_)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("{shown} takes no arguments ({nargs} given)"),
        ));
    }
    if convention == METH_O && nargs != 1 {
        let shown = function_str(rt, def, cmethod, self_)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("{shown} takes exactly one argument ({nargs} given)"),
        ));
    }
    let Some(meth) = meth else {
        return Err(call::bad_internal_call(rt, ""));
    };
    rt.check_native_stack(" while calling a Python object")?;
    let self_op = if flags & METH_STATIC != 0
        || self_.is_unbound()
        || matches!(def.kind, MethodKind::StaticMethod(_))
    {
        null_mut()
    } else {
        // SAFETY: after init.
        unsafe { mirror::try_new_ref(rt, self_) }?
    };
    let held = hold(rt, self_op);
    let result = invoke(
        rt, def, cmethod, meth, convention, self_op, self_, args, nargs, kwnames,
    );
    unhold(rt, held);
    // SAFETY: the reference `try_new_ref` returned (or null).
    unsafe { refcnt::xdecref(self_op) };
    result
}

/// Releases a reference a C call held when its execution context was dropped with the call
/// in progress (`vm::VmThread::hold_while_running`).
///
/// # Safety
/// `object` is a counted reference the dropped call owned.
unsafe fn release_held(object: *mut ()) {
    // SAFETY: caller contract; called under the GIL.
    unsafe { refcnt::decref(object.cast()) };
}

/// Records `op` (a reference this C call owns until it returns; null: nothing) with the
/// running execution context, so a greenlet dropped while suspended inside the call does not
/// leak it (ADR 0179). True when recorded: [`unhold`] follows the call.
fn hold(rt: &mut Rt, op: *mut PyObject) -> bool {
    // SAFETY: C calls run on a VM-backed runtime; `release_held` matches this reference.
    !op.is_null() && unsafe { VmThread::from_rt(rt).hold_while_running(op.cast(), release_held) }
}

/// Ends what [`hold`] recorded once the call returned.
fn unhold(rt: &mut Rt, held: bool) {
    if held {
        // SAFETY: C calls run on a VM-backed runtime.
        unsafe { VmThread::from_rt(rt) }.unhold();
    }
}

/// Converts the arguments for `convention`, calls `meth` inside a scope and converts the
/// result with CPython's result checks.
#[expect(clippy::too_many_arguments, reason = "the parts of one C call")]
fn invoke(
    rt: &mut Rt,
    def: &'static MethodDef,
    cmethod: &CMethod,
    meth: unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject,
    convention: c_int,
    self_op: *mut PyObject,
    self_: Value,
    args: &[Value],
    nargs: usize,
    kwnames: Value,
) -> PyResult<Value> {
    match convention {
        METH_NOARGS => {
            let scope = CallScope::enter(rt);
            // SAFETY: a METH_NOARGS function takes (self, NULL).
            let raw = unsafe { meth(self_op, null_mut()) };
            finish(rt, scope, raw, def, cmethod, self_)
        }
        METH_O => {
            // SAFETY: after init; this reference keeps the argument alive through the call.
            let arg = unsafe { mirror::try_new_ref(rt, args[0]) }?;
            let scope = CallScope::enter(rt);
            // SAFETY: a METH_O function takes (self, arg).
            let raw = unsafe { meth(self_op, arg) };
            let result = finish(rt, scope, raw, def, cmethod, self_);
            // SAFETY: the reference taken above.
            unsafe { refcnt::decref(arg) };
            result
        }
        METH_VARARGS => {
            // SAFETY: after init; this convention has only positional arguments.
            let positional = unsafe { crate::tuple::from_values(rt, args) }?;
            let held = hold(rt, positional);
            let scope = CallScope::enter(rt);
            // SAFETY: the tuple reference belongs to this call, and `meth` takes (self, args).
            let raw = unsafe { meth(self_op, positional) };
            unhold(rt, held);
            // SAFETY: as above.
            unsafe { refcnt::decref(positional) };
            finish(rt, scope, raw, def, cmethod, self_)
        }
        VARARGS_KEYWORDS => {
            let mut owned = CArgs::new();
            let kwargs = if args.len() > nargs {
                let kwargs = call::kwargs_dict(rt, &args[nargs..], kwnames)?;
                owned.push(rt, kwargs)?;
                owned.get(0)
            } else {
                null_mut()
            };
            // SAFETY: after init.
            let positional = unsafe { crate::tuple::from_values(rt, &args[..nargs]) }?;
            let held = hold(rt, positional);
            let scope = CallScope::enter(rt);
            // SAFETY: this convention takes (self, args, kwargs).
            let raw =
                unsafe { invoke_varargs(meth, VARARGS_KEYWORDS, self_op, positional, kwargs) };
            unhold(rt, held);
            // SAFETY: the reference `from_values` returned; a tuple C kept stays C-primary.
            unsafe { refcnt::decref(positional) };
            // The keyword dict is the call's own.
            owned.release_temporaries(rt);
            finish(rt, scope, raw, def, cmethod, self_)
        }
        _ => {
            let owned = CArgs::from_values(rt, args)?;
            let names = if args.len() > nargs {
                // SAFETY: after init.
                unsafe { mirror::try_new_ref(rt, kwnames) }?
            } else {
                null_mut()
            };
            let scope = CallScope::enter(rt);
            let vector = owned.as_ptr();
            let raw = match convention {
                METH_FASTCALL => {
                    // SAFETY: METH_FASTCALL functions take (self, args, nargs).
                    unsafe {
                        let meth = transmute::<
                            unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject,
                            unsafe extern "C" fn(
                                *mut PyObject,
                                *const *mut PyObject,
                                isize,
                            ) -> *mut PyObject,
                        >(meth);
                        meth(self_op, vector, nargs as isize)
                    }
                }
                FASTCALL_KEYWORDS => {
                    // SAFETY: FASTCALL|KEYWORDS functions take (self, args, nargs, kwnames).
                    unsafe {
                        let meth = transmute::<
                            unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject,
                            unsafe extern "C" fn(
                                *mut PyObject,
                                *const *mut PyObject,
                                isize,
                                *mut PyObject,
                            ) -> *mut PyObject,
                        >(meth);
                        meth(self_op, vector, nargs as isize, names)
                    }
                }
                _ => {
                    // SAFETY: METHOD|FASTCALL|KEYWORDS functions take (self, class, args,
                    // nargs, kwnames).
                    unsafe {
                        let meth = transmute::<
                            unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject,
                            unsafe extern "C" fn(
                                *mut PyObject,
                                *mut PyTypeObject,
                                *const *mut PyObject,
                                isize,
                                *mut PyObject,
                            ) -> *mut PyObject,
                        >(meth);
                        meth(self_op, cmethod.class, vector, nargs as isize, names)
                    }
                }
            };
            let result = finish(rt, scope, raw, def, cmethod, self_);
            // SAFETY: the reference `try_new_ref` returned (or null).
            unsafe { refcnt::xdecref(names) };
            result
        }
    }
}

/// Calls a `METH_VARARGS` or `METH_VARARGS | METH_KEYWORDS` body.
///
/// # Safety
/// `meth` implements `convention` and the pointers are valid arguments of that convention.
unsafe fn invoke_varargs(
    meth: unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject,
    convention: c_int,
    self_op: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    if convention == METH_VARARGS {
        // SAFETY: the caller guarantees the two-argument convention.
        return unsafe { meth(self_op, args) };
    }
    // SAFETY: the caller guarantees the three-argument convention.
    let meth = unsafe {
        transmute::<
            unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject,
            unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> *mut PyObject,
        >(meth)
    };
    // SAFETY: valid arguments (caller contract).
    unsafe { meth(self_op, args, kwargs) }
}

/// `PyObject_Call` of a bound C varargs builtin can use the caller's tuple as is. Like
/// CPython's `cfunction_call`, no copy or extra reference to the caller's arguments is
/// needed. `None` means no body ran; the regular call path handles all other callees and
/// argument errors.
///
/// # Safety
/// After init; `callable` and `args` are valid, `kwargs` is null or valid.
pub(crate) unsafe fn call_varargs_tuple(
    rt: &mut Rt,
    callable: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> Option<*mut PyObject> {
    // SAFETY: the exact builtin function type has a PyCFunctionObject prefix.
    unsafe {
        if (*callable).ob_type != crate::types::builtin::static_type(BuiltinType::BuiltinFunction) {
            return None;
        }
        let object = callable.cast::<PyCFunctionObject>();
        let ml = (*object).m_ml;
        if ml.is_null() {
            return None;
        }
        let flags = (*ml).ml_flags;
        let convention = flags & CONVENTION;
        if !matches!(convention, METH_VARARGS | VARARGS_KEYWORDS) {
            return None;
        }
        let meth = (*ml).ml_meth?;
        // Synthesized definitions describe x2 builtins; their ml_meth is not a C body.
        if meth as *const () == x2_builtin_entry as *const () || !crate::tuple::is_tuple(args) {
            return None;
        }
        if !kwargs.is_null() {
            let Ok(value) = mirror::value(rt, kwargs) else {
                return Some(null_mut());
            };
            let table = Gc::<objects::dict::Dict>::downcast(value)?;
            if convention == METH_VARARGS && objects::dict::len(table) != 0 {
                return None;
            }
        }
        if rt
            .check_native_stack(" while calling a Python object")
            .is_err()
        {
            return Some(null_mut());
        }
        let self_op = if flags & METH_STATIC == 0 {
            (*object).m_self
        } else {
            null_mut()
        };
        let scope = CallScope::enter(rt);
        let raw = invoke_varargs(meth, convention, self_op, args, kwargs);
        let result = call::check_callable_result(rt, callable, raw);
        drop(scope);
        Some(result)
    }
}

/// How a [`DirectSite`] finds the `self` it passes to the C function.
#[derive(Clone, Copy)]
enum DirectSelf {
    /// Null: a static method, or a function bound to nothing.
    Null,
    /// The mirror of the callee's bound module, which existed when the site was made: a
    /// module's mirror stays bound while the module lives (it is never freed early, contract
    /// §5.3), and the trace that calls the site guards the callee, which holds the module.
    Pinned(*mut PyObject),
    /// A handle of the callee's bound receiver, made per call.
    Bound,
    /// A handle of the first argument (a method descriptor's receiver), made per call.
    Receiver,
}

/// A call of one C method definition with a fixed number of positional arguments and no
/// keywords from a compiled trace (`docs/design/jit-c-calls.md` §2): its calling convention,
/// arity and `self` were settled when the site was made, so a call skips the callee's
/// re-dispatch, the keyword and arity checks and, for a module function, the binding
/// lookup of its module. Leaked: its content is a function of its registry key, so a trace
/// may keep its address for any time.
struct DirectSite {
    def: &'static MethodDef,
    cmethod: &'static CMethod,
    convention: c_int,
    this: DirectSelf,
}

/// The C API's [`descr::ForeignDirect`] (registered by `crate::init`).
pub(crate) static DIRECT: descr::ForeignDirect = descr::ForeignDirect {
    site: direct_site,
    call: direct_call,
};

/// [`descr::ForeignDirect::site`]: a site when `callee` is a builtin function or method
/// descriptor made by [`method_def`] and `nargs` fits its calling convention.
fn direct_site(_rt: &mut Rt, callee: Value, nargs: usize) -> Option<usize> {
    let (def, bound, receiver) = match descr::native_entry(callee)? {
        descr::NativeEntry::Bound { def, bound } => (def, bound, false),
        descr::NativeEntry::Unbound { def, .. } => (def, Value::UNBOUND, true),
    };
    let (MethodKind::Method(NativeFn::Foreign(body))
    | MethodKind::ClassMethod(NativeFn::Foreign(body))
    | MethodKind::StaticMethod(NativeFn::Foreign(body))) = def.kind
    else {
        return None;
    };
    if !ptr::fn_addr_eq(body, call_c_method as objects::ForeignFn) {
        return None;
    }
    // SAFETY: `method_def` gives every definition with this body its leaked CMethod as data.
    let cmethod = unsafe { &*(def.data as *const CMethod) };
    // SAFETY: the definition outlives its functions (CPython's requirement).
    let (flags, meth) = unsafe { ((*cmethod.ml).ml_flags, (*cmethod.ml).ml_meth) };
    meth?;
    let convention = flags & CONVENTION;
    let positional = if receiver {
        nargs.checked_sub(1)?
    } else {
        nargs
    };
    let fits = match convention {
        METH_NOARGS => positional == 0,
        METH_O => positional == 1,
        METH_VARARGS
        | VARARGS_KEYWORDS
        | METH_FASTCALL
        | FASTCALL_KEYWORDS
        | METHOD_FASTCALL_KEYWORDS => true,
        _ => false,
    };
    if !fits {
        return None;
    }
    let this = if flags & METH_STATIC != 0 || matches!(def.kind, MethodKind::StaticMethod(_)) {
        DirectSelf::Null
    } else if receiver {
        DirectSelf::Receiver
    } else if bound.is_unbound() {
        DirectSelf::Null
    } else if is_module(bound)
        // SAFETY: after init; a lookup creates nothing.
        && let Some(op) = unsafe { mirror::lookup(bound) }
    {
        DirectSelf::Pinned(op)
    } else {
        DirectSelf::Bound
    };
    let (tag, pinned) = match this {
        DirectSelf::Null => (0, 0),
        DirectSelf::Pinned(op) => (1, op.addr()),
        DirectSelf::Bound => (2, 0),
        DirectSelf::Receiver => (3, 0),
    };
    let key = (ptr::from_ref(def).addr(), tag, pinned, positional);
    Some(with_registry(|registry| {
        *registry.direct.entry(key).or_insert_with(|| {
            let site: &'static DirectSite = Box::leak(Box::new(DirectSite {
                def,
                cmethod,
                convention,
                this,
            }));
            ptr::from_ref(site).addr()
        })
    }))
}

/// [`descr::ForeignDirect::call`]: `call_c_method` without the parts its site settled.
///
/// # Safety
/// As [`descr::ForeignDirect::call`] documents.
unsafe fn direct_call(rt: &mut Rt, site: usize, callee: Value, args: &[Value]) -> PyResult<Value> {
    // SAFETY: a leaked site (caller contract).
    let site = unsafe { &*(site as *const DirectSite) };
    let (self_, args) = if matches!(site.this, DirectSelf::Receiver) {
        (args[0], &args[1..])
    } else {
        let function = Gc::<NativeFunction>::downcast(callee);
        (
            function.map_or(Value::UNBOUND, |function| function.bound()),
            args,
        )
    };
    // SAFETY: the definition outlives its functions; `ml_meth` is read at every call, as
    // CPython does.
    let Some(meth) = (unsafe { (*site.cmethod.ml).ml_meth }) else {
        return Err(call::bad_internal_call(rt, ""));
    };
    rt.check_native_stack(" while calling a Python object")?;
    let self_op = match site.this {
        DirectSelf::Null => null_mut(),
        // SAFETY: the pinned mirror of the callee's module, alive while the module is
        // (`DirectSelf::Pinned`); a module whose class changed takes the generic handle.
        DirectSelf::Pinned(op) if unsafe { pinned_current(rt, op, self_) } => {
            // SAFETY: as above.
            unsafe { refcnt::incref(op) };
            op
        }
        // SAFETY: after init.
        _ => unsafe { mirror::try_new_ref(rt, self_) }?,
    };
    let result = invoke(
        rt,
        site.def,
        site.cmethod,
        meth,
        site.convention,
        self_op,
        self_,
        args,
        args.len(),
        Value::NONE,
    );
    // SAFETY: the reference taken above (or null).
    unsafe { refcnt::xdecref(self_op) };
    result
}

/// Whether the pinned mirror `op` of `module` can be passed as it is: its type is still the
/// module's and a static type (a module whose `__class__` changed, or of a heap subtype,
/// takes [`mirror::try_new_ref`], which refreshes the mirror's type).
///
/// # Safety
/// `op` is the live mirror of `module`.
unsafe fn pinned_current(rt: &Rt, op: *mut PyObject, module: Value) -> bool {
    // SAFETY: caller contract; a type object is valid while an instance's mirror refers to it.
    unsafe {
        let tp = (*op).ob_type;
        !tp.is_null()
            && !mirror::has_head(tp.cast())
            && mirror::type_of_c(tp) == Some(rt.type_of(module))
    }
}

/// Converts the result of a C method call before its scope ends.
#[inline(always)]
fn finish(
    rt: &mut Rt,
    scope: CallScope,
    raw: *mut PyObject,
    def: &'static MethodDef,
    cmethod: &CMethod,
    self_: Value,
) -> PyResult<Value> {
    // SAFETY: the C function returned a new reference or null.
    let result = unsafe { call::check_result(rt, raw, |rt| describe(rt, def, cmethod, self_)) };
    drop(scope);
    result
}

/// `PyCFunction_NewEx`'s body: a builtin function for `ml` bound to `self_op` (null for
/// none), with `m_module` and the defining class of `METH_METHOD` functions.
///
/// # Safety
/// After init; arguments as `PyCMethod_New` documents.
unsafe fn new_cfunction(
    rt: &mut Rt,
    ml: *mut PyMethodDef,
    self_op: *mut PyObject,
    module: *mut PyObject,
    class: *mut PyTypeObject,
) -> PyResult<*mut PyObject> {
    // SAFETY: forwarded caller contract.
    let def = unsafe { method_def(rt, ml, class, None, DefKind::Method) }?;
    let bound = if self_op.is_null() {
        Value::UNBOUND
    } else {
        // SAFETY: a valid object (caller contract).
        unsafe { mirror::value(rt, self_op) }?
    };
    let function = descr::new_native_function(rt, def, bound)?;
    let module_value = if module.is_null() {
        Value::NONE
    } else {
        // SAFETY: a valid object (caller contract).
        unsafe { mirror::value(rt, module) }?
    };
    descr::set_native_module(rt, function, module_value);
    // SAFETY: after init.
    let op = unsafe { mirror::try_new_ref(rt, function) }?;
    // SAFETY: `op` is the fresh CFunction mirror of `function` (or an object of another kind
    // when the kind is not registered, which has no m_module to fill).
    unsafe {
        if !module.is_null()
            && mirror::has_head(op)
            && (*mirror::head(op)).kind == MirrorKind::CFunction
        {
            let object = op.cast::<PyCFunctionObject>();
            refcnt::incref(module);
            let previous = (*object).m_module;
            (*object).m_module = module;
            refcnt::xdecref(previous);
        }
    }
    Ok(op)
}

/// `PyCFunction_New`: a builtin function for `ml` bound to `self` (borrowed, may be NULL).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCFunction_New(
    ml: *mut PyMethodDef,
    self_: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe { PyCMethod_New(ml, self_, null_mut(), null_mut()) }
}

/// `PyCFunction_NewEx`: a builtin function for `ml` bound to `self` with `__module__` source
/// `module` (both borrowed, may be NULL).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCFunction_NewEx(
    ml: *mut PyMethodDef,
    self_: *mut PyObject,
    module: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe { PyCMethod_New(ml, self_, module, null_mut()) }
}

/// `PyCMethod_New`: a builtin function for `ml` bound to `self`, with `module` and the
/// defining class `cls` of a `METH_METHOD` function; new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCMethod_New(
    ml: *mut PyMethodDef,
    self_: *mut PyObject,
    module: *mut PyObject,
    cls: *mut PyTypeObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    // SAFETY: arguments as documented.
    unsafe { new_cfunction(rt, ml, self_, module, cls) }.unwrap_or(null_mut())
}

/// The fields of `op` when it is a builtin function's mirror (`PyCFunction_Check`).
///
/// # Safety
/// `op` is null or a valid object.
unsafe fn cfunction_fields(op: *mut PyObject) -> Option<*mut PyCMethodObject> {
    if op.is_null() {
        return None;
    }
    // SAFETY: a valid object; its head exists when `has_head` says so.
    unsafe {
        (mirror::has_head(op) && (*mirror::head(op)).kind == MirrorKind::CFunction)
            .then(|| op.cast::<PyCMethodObject>())
    }
}

/// `PyCFunction_GetFunction`: `ml_meth` of a builtin function; NULL with `SystemError` for
/// anything else.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCFunction_GetFunction(op: *mut PyObject) -> PyCFunction {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object or null.
    let Some(fields) = (unsafe { cfunction_fields(op) }) else {
        call::leave_pending(call::bad_internal_call(rt, "Objects/methodobject.c:128"));
        return None;
    };
    // SAFETY: a CFunction mirror's m_ml is a valid definition.
    unsafe { (*(*fields).func.m_ml).ml_meth }
}

/// `PyCFunction_GetSelf`: the bound `self` (borrowed; NULL for none or `METH_STATIC`); NULL
/// with `SystemError` for anything else.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCFunction_GetSelf(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object or null.
    let Some(fields) = (unsafe { cfunction_fields(op) }) else {
        call::leave_pending(call::bad_internal_call(rt, "Objects/methodobject.c:138"));
        return null_mut();
    };
    // SAFETY: a CFunction mirror's fields are filled.
    unsafe {
        if (*(*fields).func.m_ml).ml_flags & METH_STATIC != 0 {
            null_mut()
        } else {
            (*fields).func.m_self
        }
    }
}

/// `PyCFunction_GetFlags`: `ml_flags` of a builtin function; -1 with `SystemError` for anything
/// else.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCFunction_GetFlags(op: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object or null.
    let Some(fields) = (unsafe { cfunction_fields(op) }) else {
        call::leave_pending(call::bad_internal_call(rt, "Objects/methodobject.c:148"));
        return -1;
    };
    // SAFETY: a CFunction mirror's m_ml is a valid definition.
    unsafe { (*(*fields).func.m_ml).ml_flags }
}

/// `PyCFunction_Call`: `PyObject_Call` (kept in the stable ABI).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCFunction_Call(
    callable: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe { call::PyObject_Call(callable, args, kwargs) }
}

/// True when `value` is a builtin function made from a C definition whose convention has a
/// vectorcall entry in CPython (every convention but `METH_VARARGS`).
pub(crate) fn has_c_vectorcall(rt: &Rt, value: Value) -> Option<bool> {
    let function = Gc::<NativeFunction>::downcast(value)?;
    if rt.type_of(value) != rt.ty(BuiltinType::BuiltinFunction) {
        return None;
    }
    let cmethod = c_method_of(function.def())?;
    // SAFETY: the definition outlives its functions.
    let flags = unsafe { (*cmethod.ml).ml_flags };
    Some(flags & METH_VARARGS == 0)
}

/// `METH_CLASS` and `METH_STATIC` together: `ValueError` (CPython's `type_add_method`).
pub(crate) fn check_class_static(rt: &mut Rt, flags: c_int) -> PyResult<()> {
    if flags & METH_CLASS != 0 && flags & METH_STATIC != 0 {
        return Err(rt.raise(Exc::ValueError, "method cannot be both class and static"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conventions_are_the_seven_of_cpython() {
        // CPython 3.15.2's PyCMethod_New switch: these pass, every other combination raises
        // "bad call flags"; METH_CLASS/STATIC/COEXIST are ignored by the switch.
        for flags in [
            METH_VARARGS,
            METH_VARARGS | METH_KEYWORDS,
            METH_FASTCALL,
            METH_FASTCALL | METH_KEYWORDS,
            METH_NOARGS | METH_CLASS,
            METH_O | METH_STATIC,
            METH_METHOD | METH_FASTCALL | METH_KEYWORDS,
        ] {
            assert!(is_convention(flags), "{flags:#x}");
        }
        for flags in [
            0,
            METH_NOARGS | METH_O,
            METH_KEYWORDS,
            METH_NOARGS | METH_KEYWORDS,
            METH_METHOD | METH_FASTCALL,
            METH_METHOD | METH_VARARGS | METH_KEYWORDS,
        ] {
            assert!(!is_convention(flags), "{flags:#x}");
        }
        assert_eq!(size_of::<PyCMethodObject>(), 64);
    }
}
