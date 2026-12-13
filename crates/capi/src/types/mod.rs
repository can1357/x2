//! The type bridge: every `PyTypeObject` C sees and the x2 `Type` behind it
//! (`docs/contracts/capi.md` §8).
//!
//! Four origins share one representation (a `PyTypeObject` whose `tp_cache` holds the x2
//! type): the exported static builtin types ([`builtin`]), extension types readied by
//! `PyType_Ready` ([`ready`]), heap types made from specs ([`spec`]) and on-demand mirrors of
//! x2 classes ([`mirror`]). Each bound type carries a [`TypeRecord`] in its otherwise unused
//! `tp_subclasses` field. This module holds the bridge functions other areas call
//! ([`type_to_c`], [`type_of_c`], [`is_c_defined`], [`adopt_static`]) and the query half of
//! the `PyType_*` API.

pub mod builtin;
pub mod flags;
pub mod mirror;
pub mod ready;
pub(crate) mod slotdefs;
pub(crate) mod slots_fwd;
pub(crate) mod slots_rev;
pub mod spec;

use core::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use core::ptr::{self, null_mut};
use std::ffi::CString;

use abi::Value;
use objects::dict::{self, Dict};
use objects::slots::{self, Change};
use objects::string::{self, Str};
use objects::{CObject, Exc, Gc, Name, PyResult, Rt, Type, TypeFlags, attrs, mro, typeops};

use crate::ffi::{
    Py_TPFLAGS_HEAPTYPE, Py_TPFLAGS_IMMUTABLETYPE, Py_ssize_t, PyAsyncMethods, PyBufferProcs,
    PyHeapTypeObject, PyMappingMethods, PyNumberMethods, PyObject, PySequenceMethods, PyTypeObject,
    visitproc,
};
use crate::mirror::{MirrorFlags, MirrorKind};
use crate::pins::PinKey;
use crate::{CallScope, refcnt};

pub(crate) use crate::mirror::type_of_c;
pub(crate) use builtin::{STATIC_TYPE_INIT, adopt_static};

/// Where a `PyTypeObject` comes from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Origin {
    /// An exported static bound to an x2 builtin type at init.
    Builtin,
    /// A static defined by another area (or an extension) made the C face of an existing x2
    /// type ([`adopt_static`]).
    Adopted,
    /// An extension's static type readied by `PyType_Ready`.
    CStatic,
    /// A heap type made by `PyType_FromSpec*`/`FromMetaclass`, or allocated by a metatype's
    /// `tp_alloc` and readied.
    CHeap,
    /// The on-demand mirror of an x2 type without a static.
    Mirror,
}

/// The protocol suites of a static type whose C definition has none of its own.
#[repr(C)]
#[expect(
    clippy::struct_field_names,
    reason = "the field names of CPython's PyHeapTypeObject suites"
)]
pub(crate) struct Suites {
    /// `tp_as_async` storage.
    pub(crate) as_async: PyAsyncMethods,
    /// `tp_as_number` storage.
    pub(crate) as_number: PyNumberMethods,
    /// `tp_as_mapping` storage.
    pub(crate) as_mapping: PyMappingMethods,
    /// `tp_as_sequence` storage.
    pub(crate) as_sequence: PySequenceMethods,
    /// `tp_as_buffer` storage.
    pub(crate) as_buffer: PyBufferProcs,
}

impl Suites {
    /// All slots empty.
    pub(crate) const ZERO: Self = Self {
        as_async: PyAsyncMethods::ZERO,
        as_number: PyNumberMethods::ZERO,
        as_mapping: PyMappingMethods::ZERO,
        as_sequence: PySequenceMethods::ZERO,
        as_buffer: PyBufferProcs::ZERO,
    };
}

/// Marks a [`TypeRecord`] behind `tp_subclasses`.
const RECORD_MAGIC: usize = 0x5832_5459_5245_4344;

/// What the bridge knows about one bound `PyTypeObject` (stored in `tp_subclasses`).
pub(crate) struct TypeRecord {
    /// [`RECORD_MAGIC`] while alive.
    magic: usize,
    /// Where the type object comes from.
    pub(crate) origin: Origin,
    /// The x2 `Type.version` the C fields were last filled from.
    pub(crate) version: u32,
    /// True while the C fields are being (re)filled (re-entrancy guard).
    pub(crate) busy: bool,
    /// Suite storage owned by a static type.
    pub(crate) suites: Option<Box<Suites>>,
    /// Owned `tp_name` text.
    pub(crate) name: Option<CString>,
    /// Owned `tp_doc` text.
    pub(crate) doc: Option<CString>,
    /// A mirror of a Python class standing in for a CPython static type
    /// (`mirror::present_as_static`): no `Py_TPFLAGS_HEAPTYPE`, module-qualified `tp_name`.
    pub(crate) static_face: bool,
    /// The kind and `NATIVE` flag of a C-primary instance (`alloc::c_primary_shape`), valid
    /// while the x2 type's version is the first field.
    pub(crate) shape: Option<(u32, MirrorKind, bool)>,
    /// The class whose `tp_new` a `__new__` builtin calls for this type
    /// (`slots_fwd::new_owner`): the builtin's definition address, the x2 type's version it
    /// was found at, and that class (on this type's MRO, so alive while the version holds).
    pub(crate) new_owner: Option<(usize, u32, ptr::NonNull<abi::GcHeader>)>,
}

/// The record of a bound type object, if it has one.
///
/// # Safety
/// `tp` is a valid type object; the reference is not kept across calls that may replace or
/// drop the record.
#[inline]
pub(crate) unsafe fn record<'a>(tp: *mut PyTypeObject) -> Option<&'a mut TypeRecord> {
    // SAFETY: valid type object (caller contract).
    let raw = unsafe { (*tp).tp_subclasses }.cast::<TypeRecord>();
    if raw.is_null() || !raw.is_aligned() {
        return None;
    }
    // SAFETY: only the bridge stores into `tp_subclasses` (CPython keeps its subclass
    // registry elsewhere in this layout); the magic word tells a record apart.
    let record = unsafe { &mut *raw };
    (record.magic == RECORD_MAGIC).then_some(record)
}

/// Gives `tp` a fresh record of `origin`, dropping an earlier one.
///
/// # Safety
/// `tp` is a valid type object.
pub(crate) unsafe fn attach_record<'a>(
    tp: *mut PyTypeObject,
    origin: Origin,
) -> &'a mut TypeRecord {
    // SAFETY: forwarded caller contract.
    unsafe { drop_record(tp) };
    let raw = Box::into_raw(Box::new(TypeRecord {
        magic: RECORD_MAGIC,
        origin,
        version: 0,
        busy: false,
        suites: None,
        name: None,
        doc: None,
        static_face: false,
        shape: None,
        new_owner: None,
    }));
    // SAFETY: valid type object; the record was just leaked for it.
    unsafe {
        (*tp).tp_subclasses = raw.cast();
        &mut *raw
    }
}

/// Drops the record of `tp`, if any.
///
/// # Safety
/// `tp` is a valid type object; nothing holds a reference into its record, and its
/// `tp_name`/`tp_doc`/suite pointers no longer point into the record (or are not used).
pub(crate) unsafe fn drop_record(tp: *mut PyTypeObject) {
    // SAFETY: forwarded caller contract.
    let Some(record) = (unsafe { record(tp) }) else {
        return;
    };
    record.magic = 0;
    let raw = ptr::from_mut(record);
    // SAFETY: records are created by `Box::into_raw` in `attach_record` only.
    drop(unsafe { Box::from_raw(raw) });
    // SAFETY: valid type object.
    unsafe { (*tp).tp_subclasses = null_mut() };
}

/// Points the `tp_as_*` fields of `tp` at `suites`.
///
/// # Safety
/// `tp` is a valid type object and `suites` outlives it.
pub(crate) unsafe fn point_suites(tp: *mut PyTypeObject, suites: *mut Suites) {
    // SAFETY: caller contract.
    unsafe {
        (*tp).tp_as_async = &raw mut (*suites).as_async;
        (*tp).tp_as_number = &raw mut (*suites).as_number;
        (*tp).tp_as_mapping = &raw mut (*suites).as_mapping;
        (*tp).tp_as_sequence = &raw mut (*suites).as_sequence;
        (*tp).tp_as_buffer = &raw mut (*suites).as_buffer;
    }
}

/// Number of type-watcher ids (CPython's `TYPE_MAX_WATCHERS`); id 0 is reserved.
const MAX_WATCHERS: usize = 8;

/// `PyType_WatchCallback`.
pub type WatchCallback = unsafe extern "C" fn(*mut PyTypeObject) -> c_int;

/// The types area's part of the C API state (`CapiState::types`).
#[derive(Debug)]
pub struct TypesState {
    /// Registered type watchers by id.
    pub(crate) watchers: [Option<WatchCallback>; MAX_WATCHERS],
}

impl TypesState {
    /// The state of a freshly bound interpreter.
    pub const fn new() -> Self {
        Self {
            watchers: [None; MAX_WATCHERS],
        }
    }
}

impl Default for TypesState {
    fn default() -> Self {
        Self::new()
    }
}

/// Registers the bridge with Core and binds the static builtin types (contract §3.2).
pub(crate) fn init(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: called from `crate::init` once the state exists, on the interpreter thread.
    unsafe {
        let state = crate::state();
        state.type_to_c = Some(type_to_c);
        state.native_size = Some(native_size);
        crate::mirror::register_kind(MirrorKind::Type, &mirror::TYPE_KIND_OPS);
        builtin::bind_all(rt)
    }
}

/// Completes the builtin statics once every area's kinds exist (`tp_dict`, `tp_bases`,
/// `tp_mro`) and binds the exported statics of runtime types that are not builtins.
pub(crate) fn init_late(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: called from `crate::init` after every area's `init`.
    unsafe { builtin::finish(rt) }
}

/// The `PyTypeObject*` of `ty` (borrowed): its static, C type or mirror, created on demand
/// (`CapiState::type_to_c`).
///
/// # Safety
/// After [`crate::init`], on the interpreter thread.
pub(crate) unsafe fn type_to_c(rt: &mut Rt, ty: Gc<Type>) -> PyResult<*mut PyTypeObject> {
    if let Some(builtin) = ty.builtin.get() {
        // `builtin::bind_all` bound every builtin to its static, whose record never refreshes.
        return Ok(builtin::static_type(builtin));
    }
    let value = ty.value(rt);
    // SAFETY: after init.
    if let Some(op) = unsafe { crate::mirror::lookup(value) } {
        let tp = op.cast::<PyTypeObject>();
        // SAFETY: a bound type object.
        unsafe { mirror::refresh_type(rt, tp) }?;
        return Ok(tp);
    }
    // SAFETY: `ty` has no C object yet.
    unsafe { mirror::create(rt, ty) }
}

/// True for types an extension defined: static types readied by `PyType_Ready` and heap
/// types made from specs (or still being made); false for the builtin statics, adopted
/// statics and mirrors of x2 types.
///
/// # Safety
/// `tp` is a valid type object.
pub(crate) unsafe fn is_c_defined(tp: *mut PyTypeObject) -> bool {
    // SAFETY: forwarded caller contract.
    match unsafe { record(tp) } {
        Some(record) => matches!(record.origin, Origin::CStatic | Origin::CHeap),
        None => true,
    }
}

/// `tp_basicsize` of the nearest extension-defined type on `tp`'s `tp_base` chain, or 0
/// (`CapiState::native_size`): a mirror of an instance of such a type needs that many bytes.
///
/// # Safety
/// `tp` is a valid type object.
pub(crate) unsafe fn native_size(tp: *mut PyTypeObject) -> usize {
    let mut current = tp;
    while !current.is_null() {
        // SAFETY: valid type objects along the base chain.
        unsafe {
            match record(current).map(|record| record.origin) {
                Some(Origin::CStatic | Origin::CHeap) | None => {
                    return usize::try_from((*current).tp_basicsize).unwrap_or(0);
                }
                // A builtin's bases are builtins.
                Some(Origin::Builtin) => return 0,
                Some(Origin::Adopted | Origin::Mirror) => {}
            }
            current = (*current).tp_base;
        }
    }
    0
}

/// The x2 type of `tp`, readying an extension's static type first if needed.
///
/// # Safety
/// After [`crate::init`]; `tp` is a valid type object.
pub(crate) unsafe fn ensure_ready(rt: &mut Rt, tp: *mut PyTypeObject) -> PyResult<Gc<Type>> {
    // SAFETY: forwarded caller contract.
    if let Some(ty) = unsafe { type_of_c(tp) } {
        return Ok(ty);
    }
    // SAFETY: forwarded caller contract.
    unsafe { ready::ready(rt, tp) }?;
    // SAFETY: as above.
    match unsafe { type_of_c(tp) } {
        Some(ty) => Ok(ty),
        None => Err(rt.raise(Exc::SystemError, "PyType_Ready did not bind the type")),
    }
}

/// An x2 `str` from a C string (invalid UTF-8 replaced, as names never contain it).
///
/// # Safety
/// `text` is a NUL-terminated string.
pub(crate) unsafe fn str_value(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    // SAFETY: caller contract.
    let bytes = unsafe { CStr::from_ptr(text) };
    string::from_str(rt, &bytes.to_string_lossy())
}

/// The part of a dotted name after its last dot.
pub(crate) fn name_tail(name: &str) -> &str {
    name.rfind('.').map_or(name, |dot| &name[dot + 1..])
}

/// `ty.__name__` as CPython's `type_name` computes it.
fn type_name_value(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let name = ty.name.get();
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        return Ok(name);
    }
    let Some(text) = Gc::<Str>::downcast(name) else {
        return Ok(name);
    };
    let full = text.to_string();
    let tail = name_tail(&full);
    if tail.len() == full.len() {
        return Ok(name);
    }
    string::from_str(rt, tail)
}

/// `ty.__qualname__` as CPython's `type_qualname` computes it.
fn type_qualname_value(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        return Ok(ty.qualname.get());
    }
    type_name_value(rt, ty)
}

/// `ty.__module__` as CPython's `type_module` computes it.
fn type_module_value(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        let key = rt.name(Name::Module);
        let found = match Gc::<Dict>::downcast(ty.dict.get()) {
            Some(namespace) => dict::lookup(rt, namespace, key)?,
            None => None,
        };
        return found.ok_or_else(|| rt.raise(Exc::AttributeError, "__module__"));
    }
    let Some(text) = Gc::<Str>::downcast(ty.name.get()) else {
        return Ok(rt.name(Name::BuiltinsModule));
    };
    let full = text.to_string();
    match full.rfind('.') {
        Some(dot) => string::from_str(rt, &full[..dot]),
        None => Ok(rt.name(Name::BuiltinsModule)),
    }
}

/// Runs the registered watchers of `tp` (CPython's `type_modified_unlocked`).
///
/// # Safety
/// After [`crate::init`]; `tp` is a valid type object.
unsafe fn notify_watchers(rt: &mut Rt, tp: *mut PyTypeObject) {
    // SAFETY: valid type object.
    let bits = unsafe { (*tp).tp_watched };
    if bits == 0 {
        return;
    }
    for id in 0..MAX_WATCHERS {
        if bits & (1 << id) == 0 {
            continue;
        }
        // SAFETY: after init; the state reference is not kept across the callback.
        let Some(callback) = (unsafe { crate::state() }).types.watchers[id] else {
            continue;
        };
        let failed = {
            let _scope = CallScope::enter(rt);
            // SAFETY: a registered watcher called with a valid type object.
            unsafe { callback(tp) < 0 }
        };
        if failed && rt.is_pending() {
            let exception = rt.take_exception();
            // SAFETY: valid type object.
            let owner = unsafe { type_of_c(tp) }.map_or(Value::NONE, |ty| ty.value(rt));
            let message = format!(
                "Exception ignored in type watcher callback #{id} for {}",
                class_repr(rt, owner)
            );
            rt.report_unraisable(exception, owner, &message);
        }
    }
}

/// `repr(cls)` without running Python code (`<class 'module.Qualname'>`).
fn class_repr(rt: &mut Rt, class: Value) -> String {
    let Some(ty) = Gc::<Type>::downcast(class) else {
        return String::from("<unknown>");
    };
    if let Ok(name) = typeops::fully_qualified_name(rt, ty) {
        format!("<class '{name}'>")
    } else {
        rt.clear_exception();
        format!("<class '{}'>", ty.display_name())
    }
}

/// `PyType_IsSubtype`: 1 when `a` is `b` or derives from it (by the x2 MRO; by the
/// `tp_base` chain for types not ready yet).
///
/// # Safety
/// `a` and `b` are valid type objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_IsSubtype(a: *mut PyTypeObject, b: *mut PyTypeObject) -> c_int {
    if a == b {
        return 1;
    }
    // SAFETY: valid type objects (caller contract).
    if let (Some(sub), Some(sup)) = (unsafe { type_of_c(a) }, unsafe { type_of_c(b) }) {
        return c_int::from(mro::is_subtype(sub, sup));
    }
    let mut current = a;
    while !current.is_null() {
        if current == b {
            return 1;
        }
        // SAFETY: valid type objects along the base chain.
        current = unsafe { (*current).tp_base };
    }
    c_int::from(b == builtin::object_type())
}

/// `PyType_GetFlags`: `tp_flags`.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetFlags(tp: *mut PyTypeObject) -> c_ulong {
    // SAFETY: valid type object (caller contract).
    unsafe { (*tp).tp_flags }
}

/// Runs `f` with the readied x2 type of `tp` and returns its result as a new reference.
unsafe fn with_type(
    tp: *mut PyTypeObject,
    f: fn(&mut Rt, Gc<Type>) -> PyResult<Value>,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid type object (caller contract).
    let result = unsafe { ensure_ready(rt, tp) }.and_then(|ty| f(rt, ty));
    // SAFETY: after init.
    unsafe { crate::mirror::ret(rt, result) }
}

/// `PyType_GetName`: new reference to `__name__`.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetName(tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { with_type(tp, type_name_value) }
}

/// `PyType_GetQualName`: new reference to `__qualname__`.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetQualName(tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { with_type(tp, type_qualname_value) }
}

/// `PyType_GetModuleName`: new reference to `__module__` (`AttributeError` for a heap type
/// without one).
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetModuleName(tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { with_type(tp, type_module_value) }
}

/// `PyType_GetFullyQualifiedName`: `module.qualname`, without the module for `builtins` and
/// `__main__`.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetFullyQualifiedName(tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe {
        with_type(tp, |rt, ty| {
            let name = typeops::fully_qualified_name(rt, ty)?;
            string::from_str(rt, &name)
        })
    }
}

/// `_PyType_Name`: `tp_name` after its last dot (borrowed from `tp_name`).
///
/// # Safety
/// `tp` is a valid type object with a `tp_name`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyType_Name(tp: *mut PyTypeObject) -> *const c_char {
    // SAFETY: valid type object (caller contract).
    let name = unsafe { (*tp).tp_name };
    if name.is_null() {
        return name;
    }
    // SAFETY: NUL-terminated (caller contract).
    let bytes = unsafe { CStr::from_ptr(name) }.to_bytes();
    match bytes.iter().rposition(|&byte| byte == b'.') {
        // SAFETY: the dot is inside the string, so the next byte is too (maybe the NUL).
        Some(dot) => unsafe { name.add(dot + 1) },
        None => name,
    }
}

/// `PyType_GetDict`: new reference to the type's namespace.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetDict(tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { with_type(tp, |_, ty| Ok(ty.dict.get())) }
}

/// `PyType_Modified`: the type or its namespace changed behind x2's back; refreshes the
/// slot table and versions of the type and its subclasses and runs the type's watchers.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_Modified(tp: *mut PyTypeObject) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid type object (caller contract).
    let Some(ty) = (unsafe { type_of_c(tp) }) else {
        return;
    };
    let had_exception = rt.is_pending();
    // SAFETY: valid type object.
    let new_added = if let Ok(added) = unsafe { sync_tp_new(rt, tp, ty) } {
        added
    } else {
        if !had_exception {
            rt.clear_exception();
        }
        false
    };
    // SAFETY: valid type object.
    if unsafe { (*tp).tp_version_tag } == 0 {
        if new_added && slots::type_modified(rt, ty, Change::Hierarchy).is_err() && !had_exception {
            rt.clear_exception();
        }
        return;
    }
    // SAFETY: as above.
    unsafe { notify_watchers(rt, tp) };
    if slots::type_modified(rt, ty, Change::Hierarchy).is_err() && !had_exception {
        rt.clear_exception();
    }
    // CPython's PyType_Modified leaves the C slots alone (C edited the namespace through
    // `tp_dict` and keeps its slots): the type object counts as filled from this version.
    // SAFETY: as above.
    unsafe {
        (*tp).tp_version_tag = ty.version.get();
        if let Some(record) = record(tp) {
            record.version = ty.version.get();
        }
    }
}

/// Gives an extension type whose `tp_new` C code replaced after `PyType_Ready` its own `__new__`
/// builtin, `Ok(true)` when it did.
///
/// CPython's `type_call` calls `tp->tp_new` directly while x2 resolves `__new__` on the MRO, so
/// an inherited `__new__` whose class's `tp_new` differs from `tp`'s would call the wrong
/// function (numpy's `PyArrayInitDTypeMeta_FromSpec` sets `tp_new` and calls `PyType_Modified`).
/// A `__new__` in the type's own dict needs nothing: the builtin reads its class's current
/// `tp_new` at call time.
///
/// # Safety
/// After init; `tp` is a valid type object bound to `ty`.
unsafe fn sync_tp_new(rt: &mut Rt, tp: *mut PyTypeObject, ty: Gc<Type>) -> PyResult<bool> {
    // SAFETY: valid type object (caller contract).
    let Some(tp_new) = (unsafe { (*tp).tp_new }) else {
        return Ok(false);
    };
    // SAFETY: as above.
    if !unsafe { is_c_defined(tp) } {
        return Ok(false);
    }
    let key = rt.name(Name::New);
    let mut owner = None;
    for class in mro::mro_types(ty) {
        if let Some(namespace) = Gc::<Dict>::downcast(class.dict.get())
            && dict::lookup(rt, namespace, key)?.is_some()
        {
            owner = Some(class);
            break;
        }
    }
    let Some(owner) = owner else {
        return Ok(false);
    };
    if owner == ty {
        return Ok(false);
    }
    // SAFETY: after init (caller contract).
    let owner_tp = unsafe { type_to_c(rt, owner) }?;
    // SAFETY: a valid type object.
    if unsafe { (*owner_tp).tp_new }.is_some_and(|inherited| ptr::fn_addr_eq(inherited, tp_new)) {
        return Ok(false);
    }
    // SAFETY: after init; `tp` is `ty`'s ready type object.
    unsafe { slots_fwd::add_tp_new_wrapper(rt, tp, ty) }?;
    Ok(true)
}

/// Shared body of [`_PyType_Lookup`] and [`_PyType_LookupRef`]: the MRO hit for `name`.
unsafe fn lookup_in_mro(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    name: *mut PyObject,
) -> Option<(Value, i64)> {
    // SAFETY: valid type object (caller contract).
    let ty = unsafe { type_of_c(tp) }?;
    if name.is_null() {
        return None;
    }
    let had_exception = rt.is_pending();
    // SAFETY: valid object (caller contract).
    let Ok(key) = (unsafe { crate::mirror::value(rt, name) }) else {
        if !had_exception {
            rt.clear_exception();
        }
        return None;
    };
    let text = Gc::<Str>::downcast(key)?;
    let hash = string::hash(rt, text);
    mro::lookup(ty, text).map(|found| (found, hash))
}

/// `_PyType_Lookup`: the attribute `name` found on the MRO of `tp` without binding
/// (borrowed, kept alive by the type); null when missing. Never raises.
///
/// # Safety
/// `tp` is a valid type object; `name` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyType_Lookup(
    tp: *mut PyTypeObject,
    name: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Some((found, hash)) = (unsafe { lookup_in_mro(rt, tp, name) }) else {
        return null_mut();
    };
    let had_exception = rt.is_pending();
    // SAFETY: `tp` is a valid object; the pin keeps the result alive while the type lives.
    let result = unsafe { crate::mirror::borrow_in(rt, tp.cast(), PinKey::Hash(hash), found) };
    if result.is_null() && !had_exception {
        rt.clear_exception();
    }
    result
}

/// `_PyType_LookupRef`: [`_PyType_Lookup`] as a new reference.
///
/// # Safety
/// `tp` is a valid type object; `name` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyType_LookupRef(
    tp: *mut PyTypeObject,
    name: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Some((found, _)) = (unsafe { lookup_in_mro(rt, tp, name) }) else {
        return null_mut();
    };
    let had_exception = rt.is_pending();
    // SAFETY: after init.
    let result = unsafe { crate::mirror::new_ref(rt, found) };
    if result.is_null() && !had_exception {
        rt.clear_exception();
    }
    result
}

/// `PyType_ClearCache`: x2 keeps no global attribute cache C could flush; returns 0.
#[unsafe(no_mangle)]
pub const extern "C" fn PyType_ClearCache() -> c_uint {
    0
}

/// `PyType_SUPPORTS_WEAKREFS`: `tp_weaklistoffset != 0`.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_SUPPORTS_WEAKREFS(tp: *mut PyTypeObject) -> c_int {
    // SAFETY: valid type object (caller contract).
    c_int::from(unsafe { (*tp).tp_weaklistoffset } != 0)
}

/// `PyType_AddWatcher`: registers `callback` under the first free id 1…7.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_AddWatcher(callback: Option<WatchCallback>) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: after init.
    let watchers = &mut unsafe { crate::state() }.types.watchers;
    for (id, slot) in watchers.iter_mut().enumerate().skip(1) {
        if slot.is_none() {
            *slot = callback;
            return id as c_int;
        }
    }
    let _raised = rt.raise(Exc::RuntimeError, "no more type watcher IDs available");
    -1
}

/// Checks a watcher id as CPython's `validate_watcher_id`.
fn valid_watcher(rt: &mut Rt, id: c_int) -> Option<usize> {
    let Some(index) = usize::try_from(id)
        .ok()
        .filter(|&index| index < MAX_WATCHERS)
    else {
        let _raised = rt.raise(
            Exc::ValueError,
            format_args!("Invalid type watcher ID {id}"),
        );
        return None;
    };
    // SAFETY: called by exported functions after init.
    if unsafe { crate::state() }.types.watchers[index].is_none() {
        let _raised = rt.raise(
            Exc::ValueError,
            format_args!("No type watcher set for ID {id}"),
        );
        return None;
    }
    Some(index)
}

/// `PyType_ClearWatcher`: unregisters the watcher `id`; 0 or -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_ClearWatcher(id: c_int) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let Some(index) = valid_watcher(rt, id) else {
        return -1;
    };
    // SAFETY: after init.
    unsafe { crate::state() }.types.watchers[index] = None;
    0
}

/// Shared body of [`PyType_Watch`] and [`PyType_Unwatch`].
unsafe fn set_watched(id: c_int, obj: *mut PyObject, watch: bool) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    if obj.is_null() || !unsafe { crate::mirror::is_type_object(obj) } {
        let _raised = rt.raise(Exc::ValueError, "Cannot watch non-type");
        return -1;
    }
    let Some(index) = valid_watcher(rt, id) else {
        return -1;
    };
    let tp = obj.cast::<PyTypeObject>();
    // SAFETY: a type object.
    unsafe {
        if watch {
            (*tp).tp_watched |= 1 << index;
        } else {
            (*tp).tp_watched &= !(1 << index);
        }
    }
    0
}

/// `PyType_Watch`: the watcher `id` is called when `type` is modified.
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_Watch(id: c_int, obj: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_watched(id, obj, true) }
}

/// `PyType_Unwatch`: stops calling the watcher `id` for `type`.
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_Unwatch(id: c_int, obj: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_watched(id, obj, false) }
}

/// `PyUnstable_Type_AssignVersionTag`: 1 when the type has a valid version tag.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_Type_AssignVersionTag(tp: *mut PyTypeObject) -> c_int {
    // SAFETY: valid type object (caller contract).
    unsafe {
        if let Some(ty) = type_of_c(tp) {
            (*tp).tp_version_tag = ty.version.get();
        }
        c_int::from((*tp).tp_version_tag != 0)
    }
}

/// `PyType_Freeze`: makes the type immutable; `TypeError` when a base in its MRO is mutable.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_Freeze(tp: *mut PyTypeObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid type object (caller contract).
    let Ok(ty) = (unsafe { ensure_ready(rt, tp) }) else {
        return -1;
    };
    for base in mro::mro_types(ty).skip(1) {
        if !base.has_flags(TypeFlags::IMMUTABLE) {
            let Ok(base_name) = typeops::fully_qualified_name(rt, base) else {
                return -1;
            };
            // SAFETY: valid type object with a name.
            let name = unsafe { c_name(tp) };
            let _raised = rt.raise(
                Exc::TypeError,
                format_args!("Creating immutable type {name} from mutable base {base_name}"),
            );
            return -1;
        }
    }
    ty.flags.set(ty.flags().union(TypeFlags::IMMUTABLE));
    // SAFETY: valid type object.
    unsafe {
        (*tp).tp_flags |= Py_TPFLAGS_IMMUTABLETYPE;
        if ty.c_flags.get().is_some() {
            ty.c_flags.set(Some((*tp).tp_flags));
        }
    }
    if slots::type_modified(rt, ty, Change::Attribute).is_err() {
        return -1;
    }
    // SAFETY: valid type object.
    unsafe { (*tp).tp_version_tag = ty.version.get() };
    0
}

/// `tp_name` as Rust text (`?` when missing).
///
/// # Safety
/// `tp` is a valid type object.
pub(crate) unsafe fn c_name(tp: *mut PyTypeObject) -> String {
    // SAFETY: valid type object (caller contract).
    let name = unsafe { (*tp).tp_name };
    if name.is_null() {
        return String::from("?");
    }
    // SAFETY: `tp_name` is NUL-terminated.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

/// The `ht_token` of a heap type (null for other types).
///
/// # Safety
/// `tp` is a valid type object.
unsafe fn heap_token(tp: *mut PyTypeObject) -> *mut c_void {
    // SAFETY: a heap type object is a `PyHeapTypeObject` (statics never carry HEAPTYPE).
    unsafe {
        if (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE == 0 {
            return null_mut();
        }
        (*tp.cast::<PyHeapTypeObject>()).ht_token
    }
}

/// Shared body of the `PyType_GetBaseByToken` pair: the first class of the MRO with `token`.
unsafe fn base_by_token(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    token: *mut c_void,
) -> PyResult<*mut PyTypeObject> {
    // SAFETY: valid type object (caller contract).
    unsafe {
        if (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE == 0 {
            return Ok(null_mut());
        }
        if heap_token(tp) == token {
            return Ok(tp);
        }
        let Some(ty) = type_of_c(tp) else {
            return Ok(null_mut());
        };
        for base in mro::mro_types(ty).skip(1) {
            let base_tp = type_to_c(rt, base)?;
            if heap_token(base_tp) == token {
                return Ok(base_tp);
            }
        }
    }
    Ok(null_mut())
}

/// `PyType_GetBaseByToken`: 1 and a new reference in `*result` when a class of the MRO was
/// made from a spec with `token`, 0 when none, -1 on error.
///
/// # Safety
/// `tp` is a valid object; `result` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetBaseByToken(
    tp: *mut PyTypeObject,
    token: *mut c_void,
    result: *mut *mut PyTypeObject,
) -> c_int {
    if !token.is_null()
        && !tp.is_null()
        // SAFETY: valid object (caller contract).
        && unsafe { crate::mirror::is_type_object(tp.cast()) }
        // SAFETY: valid type object; heap types are `PyHeapTypeObject`.
        && unsafe { heap_token(tp) } == token
    {
        if !result.is_null() {
            // SAFETY: a valid type object and writable output (caller contract).
            unsafe {
                refcnt::incref(tp.cast());
                *result = tp;
            }
        }
        return 1;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if !result.is_null() {
        // SAFETY: writable (caller contract).
        unsafe { *result = null_mut() };
    }
    if token.is_null() {
        let _raised = rt.raise(
            Exc::SystemError,
            "PyType_GetBaseByToken called with token=NULL",
        );
        return -1;
    }
    // SAFETY: valid object (caller contract).
    if !unsafe { crate::mirror::is_type_object(tp.cast()) } {
        // SAFETY: valid object.
        let found = unsafe { crate::mirror::value(rt, tp.cast()) };
        let Ok(type_name) = found.and_then(|value| {
            let class = rt.type_of(value);
            typeops::fully_qualified_name(rt, class)
        }) else {
            return -1;
        };
        let _raised = rt.raise(
            Exc::TypeError,
            format_args!("expected a type, got a '{type_name}' object"),
        );
        return -1;
    }
    // SAFETY: a type object.
    match unsafe { base_by_token(rt, tp, token) } {
        Ok(found) if found.is_null() => 0,
        Ok(found) => {
            if !result.is_null() {
                // SAFETY: a valid type object; the caller receives a new reference.
                unsafe {
                    refcnt::incref(found.cast());
                    *result = found;
                }
            }
            1
        }
        Err(_) => -1,
    }
}

/// `PyType_GetBaseByToken_DuringGC`: as [`PyType_GetBaseByToken`] with a borrowed result and
/// no exceptions (-1 for a null token or a non-type).
///
/// # Safety
/// `tp` is a valid object; `result` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GetBaseByToken_DuringGC(
    tp: *mut PyTypeObject,
    token: *mut c_void,
    result: *mut *mut PyTypeObject,
) -> c_int {
    if !token.is_null()
        && !tp.is_null()
        // SAFETY: valid object (caller contract).
        && unsafe { crate::mirror::is_type_object(tp.cast()) }
        // SAFETY: valid type object; heap types are `PyHeapTypeObject`.
        && unsafe { heap_token(tp) } == token
    {
        if !result.is_null() {
            // SAFETY: writable output (caller contract).
            unsafe { *result = tp };
        }
        return 1;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if !result.is_null() {
        // SAFETY: writable (caller contract).
        unsafe { *result = null_mut() };
    }
    // SAFETY: valid object (caller contract).
    if token.is_null() || !unsafe { crate::mirror::is_type_object(tp.cast()) } {
        return -1;
    }
    let had_exception = rt.is_pending();
    // SAFETY: a type object.
    match unsafe { base_by_token(rt, tp, token) } {
        Ok(found) if found.is_null() => 0,
        Ok(found) => {
            if !result.is_null() {
                // SAFETY: writable.
                unsafe { *result = found };
            }
            1
        }
        Err(_) => {
            if !had_exception {
                rt.clear_exception();
            }
            0
        }
    }
}

/// True when the instance dict of `op` is the x2 object's: `Py_TPFLAGS_MANAGED_DICT`, or a
/// mirror of an x2 object other than a module or type (whose dict slot the kind fills).
///
/// # Safety
/// `op` is a valid object.
unsafe fn managed_dict(op: *mut PyObject) -> bool {
    // SAFETY: a valid object and type (caller contract).
    unsafe {
        if (*(*op).ob_type).tp_flags & crate::ffi::Py_TPFLAGS_MANAGED_DICT != 0 {
            return true;
        }
        crate::mirror::has_head(op)
            && (*crate::mirror::head(op)).flags & MirrorFlags::NATIVE == 0
            && !matches!(
                (*crate::mirror::head(op)).kind,
                MirrorKind::Module | MirrorKind::Type
            )
    }
}

/// CPython's `_PyObject_ComputedDictPointer`: the `tp_dictoffset` slot (negative offsets
/// count from the end of a variable-size object), or null.
///
/// # Safety
/// `op` is a valid object whose storage covers its type's dict offset.
unsafe fn computed_dict_slot(op: *mut PyObject) -> *mut *mut PyObject {
    // SAFETY: a valid object and type (caller contract).
    unsafe {
        let tp = (*op).ob_type;
        let mut offset = (*tp).tp_dictoffset;
        if offset == 0 {
            return null_mut();
        }
        if offset < 0 {
            let items = refcnt::Py_SIZE(op).unsigned_abs();
            let size = size_of_ssize((*tp).tp_basicsize) + items * size_of_ssize((*tp).tp_itemsize);
            offset = offset.wrapping_add(size.next_multiple_of(size_of::<usize>()) as Py_ssize_t);
        }
        op.byte_offset(offset).cast()
    }
}

/// The instance-dict pin `_PyObject_GetDictPtr` hands out.
const DICT_PIN: PinKey = PinKey::Role(crate::pins::Role::InstanceDict);

/// The x2 instance dict of `op` (created on first use), `None` when it has none.
///
/// # Safety
/// After init; `op` is a valid object.
unsafe fn x2_dict(rt: &mut Rt, op: *mut PyObject) -> PyResult<Option<Value>> {
    // SAFETY: forwarded caller contract.
    let value = unsafe { crate::mirror::value(rt, op) }?;
    Ok(attrs::instance_dict(rt, value)?.map(|namespace| namespace.value(rt)))
}

/// The C dict slot of the extension instance behind `companion`: its block's
/// `tp_dictoffset` slot when the offset is positive (read per call: extensions may set it
/// after creating the type).
///
/// # Safety
/// After init; the companion's block, if any, is a live extension instance.
unsafe fn companion_slot(companion: Gc<CObject>) -> Option<*mut *mut PyObject> {
    let block = companion.block() as *mut PyObject;
    if block.is_null() {
        return None;
    }
    // SAFETY: a live block (caller contract) of `tp_basicsize` bytes, which covers its
    // type's positive dict offset.
    unsafe {
        let offset = (*(*block).ob_type).tp_dictoffset;
        (offset > 0).then(|| block.byte_offset(offset).cast())
    }
}

/// `CapiHooks::c_dict_get`: the dict in the C dict slot of an extension instance, without
/// allocating; `None` when its type has no C dict slot, `Some(None)` when the slot is empty
/// (or holds an object that has not crossed into Python yet).
#[expect(
    clippy::option_option,
    reason = "the three-way contract of CapiHooks::c_dict_get"
)]
pub(crate) fn c_dict_get(_rt: &Rt, companion: Gc<CObject>) -> Option<Option<Gc<Dict>>> {
    // SAFETY: hooks run after init; a companion's block is live while it holds it.
    let slot = unsafe { companion_slot(companion) }?;
    // SAFETY: the slot holds null or an owned reference.
    let held = unsafe { *slot };
    if held.is_null() {
        return Some(None);
    }
    // SAFETY: a valid object; only its head is read.
    let value = unsafe {
        if !crate::mirror::has_head(held) || crate::mirror::flags_of(held) & MirrorFlags::BOUND == 0
        {
            return Some(None);
        }
        (*crate::mirror::head(held)).value
    };
    Some(Gc::<Dict>::downcast(value))
}

/// `CapiHooks::c_dict_make`: the dict in the C dict slot of an extension instance, created
/// and stored there when the slot is empty; `Ok(None)` when its type has no C dict slot.
pub(crate) fn c_dict_make(rt: &mut Rt, companion: Gc<CObject>) -> PyResult<Option<Gc<Dict>>> {
    // SAFETY: hooks run after init; a companion's block is live while it holds it.
    let Some(slot) = (unsafe { companion_slot(companion) }) else {
        return Ok(None);
    };
    // SAFETY: the slot holds null or an owned reference.
    let held = unsafe { *slot };
    if !held.is_null() {
        // SAFETY: a valid object owned by the slot.
        let value = unsafe { crate::mirror::value(rt, held) }?;
        return match Gc::<Dict>::downcast(value) {
            Some(namespace) => Ok(Some(namespace)),
            None => Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "__dict__ must be a dictionary, not a '{}'",
                    rt.type_name(value)
                ),
            )),
        };
    }
    let created = dict::new(rt)?;
    // SAFETY: after init.
    let op = unsafe { crate::mirror::try_new_ref(rt, created) }?;
    // SAFETY: re-derived after the allocations above (the block does not move).
    if let Some(slot) = unsafe { companion_slot(companion) } {
        // SAFETY: the slot holds null or an owned reference; it owns the new one.
        unsafe {
            let old = core::mem::replace(&mut *slot, op);
            refcnt::xdecref(old);
        }
    }
    Ok(Gc::<Dict>::downcast(created))
}

/// `CapiHooks::set_c_dict`: stores `value` in (`None`: empties) the C dict slot of an
/// extension instance; `Ok(false)` when its type has no C dict slot.
pub(crate) fn set_c_dict(
    rt: &mut Rt,
    companion: Gc<CObject>,
    value: Option<Value>,
) -> PyResult<bool> {
    // SAFETY: hooks run after init; a companion's block is live while it holds it.
    if unsafe { companion_slot(companion) }.is_none() {
        return Ok(false);
    }
    let fresh = match value {
        // SAFETY: after init.
        Some(value) => unsafe { crate::mirror::try_new_ref(rt, value) }?,
        None => null_mut(),
    };
    // SAFETY: re-derived after the allocation; the slot owns the reference it receives.
    unsafe {
        if let Some(slot) = companion_slot(companion) {
            let old = core::mem::replace(&mut *slot, fresh);
            refcnt::xdecref(old);
        }
    }
    Ok(true)
}

/// `PyObject_GenericGetDict` as a `PyResult`.
unsafe fn generic_get_dict(rt: &mut Rt, op: *mut PyObject) -> PyResult<*mut PyObject> {
    // SAFETY: a valid object (caller contract).
    unsafe {
        if managed_dict(op) {
            return match x2_dict(rt, op)? {
                Some(namespace) => crate::mirror::try_new_ref(rt, namespace),
                None => Err(rt.raise(Exc::AttributeError, "This object has no __dict__")),
            };
        }
        let slot = computed_dict_slot(op);
        if slot.is_null() {
            return Err(rt.raise(Exc::AttributeError, "This object has no __dict__"));
        }
        // The slot is the instance dict (x2 attribute access reads it too, `c_dict_get`).
        if (*slot).is_null() {
            let created = dict::new(rt)?;
            let fresh = crate::mirror::try_new_ref(rt, created)?;
            let slot = computed_dict_slot(op);
            let old = core::mem::replace(&mut *slot, fresh);
            refcnt::xdecref(old);
        }
        let slot = computed_dict_slot(op);
        refcnt::incref(*slot);
        Ok(*slot)
    }
}

/// `PyObject_GenericGetDict`: new reference to the instance dict, created on first use.
///
/// Raises `AttributeError` "This object has no __dict__". For a type with `tp_dictoffset > 0`
/// the dict in the C slot is the instance dict x2 attribute access uses too.
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GenericGetDict(
    obj: *mut PyObject,
    _context: *mut c_void,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { generic_get_dict(rt, obj) }.unwrap_or(null_mut())
}

/// `text` cut to at most `limit` bytes on a character boundary (C's `%.200s`).
fn truncated(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `PyObject_GenericSetDict` as a `PyResult`.
unsafe fn generic_set_dict(rt: &mut Rt, op: *mut PyObject, value: *mut PyObject) -> PyResult<()> {
    if value.is_null() {
        return Err(rt.raise(Exc::TypeError, "cannot delete __dict__"));
    }
    // SAFETY: valid objects (caller contract).
    unsafe {
        let new = crate::mirror::value(rt, value)?;
        if !rt.has_type_flags(new, TypeFlags::DICT_SUBCLASS) {
            let name = rt.type_name(new).to_string();
            let message = format!(
                "__dict__ must be set to a dictionary, not a '{}'",
                truncated(&name, 200)
            );
            return Err(rt.raise(Exc::TypeError, message));
        }
        if managed_dict(op) {
            let this = crate::mirror::value(rt, op)?;
            attrs::dict_set(rt, this, Some(new))?;
            if crate::mirror::has_head(op) {
                crate::pins::remove(op, DICT_PIN);
            }
            return Ok(());
        }
        let slot = computed_dict_slot(op);
        if slot.is_null() {
            return Err(rt.raise(Exc::AttributeError, "This object has no __dict__"));
        }
        refcnt::incref(value);
        let old = core::mem::replace(&mut *slot, value);
        refcnt::xdecref(old);
    }
    Ok(())
}

/// `PyObject_GenericSetDict`: replaces the instance dict with the dict `value`; 0, or -1
/// with CPython's `TypeError` (deletion, non-dict) or `AttributeError` (no dict).
///
/// # Safety
/// `obj` is a valid object; `value` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GenericSetDict(
    obj: *mut PyObject,
    value: *mut PyObject,
    _context: *mut c_void,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    crate::mirror::ret_int(unsafe { generic_set_dict(rt, obj, value) })
}

/// `_PyObject_GetDictPtr`: the address of the instance-dict slot, or null; never raises.
///
/// A managed dict's slot is a pin of `obj` (`Role::InstanceDict`) holding the dict's C
/// object, created on first use as CPython materialises inline values; it stays valid until
/// the dict is replaced. Extension instances with `tp_dictoffset` get their C slot.
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_GetDictPtr(obj: *mut PyObject) -> *mut *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let had_exception = rt.is_pending();
    // SAFETY: a valid object (caller contract).
    unsafe {
        if !managed_dict(obj) {
            return computed_dict_slot(obj);
        }
        if !crate::mirror::has_head(obj) {
            return null_mut();
        }
        let namespace = match x2_dict(rt, obj) {
            Ok(Some(namespace)) => namespace,
            Ok(None) => return null_mut(),
            Err(_) => {
                if !had_exception {
                    rt.clear_exception();
                }
                return null_mut();
            }
        };
        if crate::mirror::borrow_in(rt, obj, DICT_PIN, namespace).is_null() {
            if !had_exception {
                rt.clear_exception();
            }
            return null_mut();
        }
        crate::pins::slot(obj, DICT_PIN)
    }
}

/// `PyObject_VisitManagedDict`: visits the C object of an existing managed dict that has one
/// (nothing is created while traversing); 0 or the visitor's non-zero result.
///
/// # Safety
/// `obj` is a valid object; `visit` is a valid visitor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_VisitManagedDict(
    obj: *mut PyObject,
    visit: visitproc,
    arg: *mut c_void,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (caller contract).
    unsafe {
        if (*(*obj).ob_type).tp_flags & crate::ffi::Py_TPFLAGS_MANAGED_DICT == 0
            || !crate::mirror::has_head(obj)
            || (*crate::mirror::head(obj)).flags & MirrorFlags::BOUND == 0
        {
            return 0;
        }
        let value = (*crate::mirror::head(obj)).value;
        let Some(namespace) = attrs::existing_dict(rt, value) else {
            return 0;
        };
        match (crate::mirror::lookup(namespace.value(rt)), visit) {
            (Some(dict_op), Some(visit)) => {
                let _scope = CallScope::enter(rt);
                visit(dict_op, arg)
            }
            _ => 0,
        }
    }
}

/// `PyObject_ClearManagedDict`: drops the managed dict (the next use sees a new empty one)
/// and the slot `_PyObject_GetDictPtr` handed out; an object whose x2 object is gone has
/// nothing to drop.
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_ClearManagedDict(obj: *mut PyObject) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (caller contract).
    unsafe {
        if !crate::mirror::has_head(obj) {
            return;
        }
        crate::pins::remove(obj, DICT_PIN);
        if (*crate::mirror::head(obj)).flags & MirrorFlags::BOUND == 0 {
            return;
        }
        let value = (*crate::mirror::head(obj)).value;
        let had_exception = rt.is_pending();
        if rt.type_of(value).layout().has_dict()
            && attrs::dict_set(rt, value, None).is_err()
            && !had_exception
        {
            rt.clear_exception();
        }
    }
}

/// The size of a `Py_ssize_t` count as `usize` (negative counts are 0).
pub(crate) fn size_of_ssize(value: Py_ssize_t) -> usize {
    usize::try_from(value).unwrap_or(0)
}
