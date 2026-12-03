//! Descriptors and method-like objects of the C API.
//!
//! `PyGetSetDef`/`PyMemberDef` accessors (`MethodKind::ForeignGetSet` bodies over the C definitions, `docs/contracts/capi.md` §8),
//! `PyMember_GetOne/SetOne` for every `Py_T_*` type, the `PyDescr_New*` constructors and the
//! builders the types area installs from `tp_methods`/`tp_getset`/`tp_members`
//! ([`method_value`], [`getset_value`], [`member_value`]), the `Descr` mirror kind
//! (`d_type`, `d_name`, `d_method`/`d_getset`/`d_member`/`d_base` read by the headers),
//! `PyWrapper_New`, `PyDictProxy_New`, `PyMethod_*`, `PyInstanceMethod_*`,
//! `PyStaticMethod_New`, `PyClassMethod_New` and the `PyFunction_*` helpers.
//!
//! Like method definitions, each distinct C accessor gets one leaked [`MethodDef`] (the
//! objects API stores `&'static MethodDef`), deduplicated by C address, owner and contents.

#![expect(
    non_upper_case_globals,
    reason = "CPython `Py_T_*` member type names in patterns"
)]

use core::ffi::{CStr, c_char, c_int, c_long, c_ulong, c_void};
use core::mem::transmute;
use core::ptr::{self, null_mut};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CString;

use abi::Value;
use objects::descr::{self, BoundMethod, NativeFunction};
use objects::dict::Dict;
use objects::string::Str;
use objects::tuple::Tuple;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Slot, Type, TypeFlags,
    attribute, attrs, instance, int, intern, number,
};
use vm::VmThread;
use vm::code::Code;
use vm::function::{self, Function, FunctionEvent, FunctionField};
use vm::module::{self, Module};

use crate::call::{self, CArgs};
use crate::cfunction::{self, DefKind};
use crate::ffi::{
    METH_CLASS, METH_METHOD, METH_STATIC, Py_AUDIT_READ, Py_READONLY, Py_RELATIVE_OFFSET,
    Py_T_BOOL, Py_T_BYTE, Py_T_CHAR, Py_T_DOUBLE, Py_T_FLOAT, Py_T_INT, Py_T_LONG, Py_T_LONGLONG,
    Py_T_OBJECT_EX, Py_T_PYSSIZET, Py_T_SHORT, Py_T_STRING, Py_T_STRING_INPLACE, Py_T_UBYTE,
    Py_T_UINT, Py_T_ULONG, Py_T_ULONGLONG, Py_T_USHORT, PyDescrObject, PyGetSetDef,
    PyGetSetDescrObject, PyMemberDef, PyMemberDescrObject, PyMethodDef, PyMethodDescrObject,
    PyObject, PyTypeObject, PyWrapperDescrObject, T_NONE, T_OBJECT, vectorcallfunc, wrapperbase,
};
use crate::mirror::{self, AddrMap, KindOps, MirrorKind};
use crate::pins::{PinKey, Role};
use crate::{CallScope, refcnt};

/// `PyWrapperFlag_KEYWORDS`: the wrapper function takes keyword arguments.
const WRAPPER_FLAG_KEYWORDS: c_int = 1;

/// Which C definition an accessor reads.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub(crate) enum AccessorKind {
    /// A `PyGetSetDef`.
    GetSet,
    /// A `PyMemberDef`.
    Member,
}

/// The C side of an accessor definition (its [`MethodDef::data`], contract §8).
#[derive(Debug)]
pub(crate) struct ForeignAccessor {
    /// The `PyGetSetDef` or `PyMemberDef`.
    pub(crate) def: *const c_void,
    /// Which of the two `def` is.
    pub(crate) kind: AccessorKind,
    /// `tp_name` of the owner type, for messages.
    owner_name: &'static str,
}

/// The C side of a `PyDescr_NewWrapper` definition.
#[derive(Debug)]
struct CWrapper {
    base: *mut wrapperbase,
    wrapped: *mut c_void,
    owner_name: &'static str,
}

/// Definitions made from one C accessor: (name pointer, doc pointer, owner name, definition).
type AccessorEntries = Vec<(usize, usize, &'static str, &'static MethodDef)>;

/// Accessor and wrapper definitions, member descriptors made from C definitions, the C
/// definitions made for x2 descriptors, the `instancemethod` type and the function
/// watchers, for the bound C API state.
#[derive(Default)]
struct Registry {
    /// Address of the `CapiState` the entries belong to.
    state: usize,
    /// (C definition, owner type, kind) → the definitions made from it, with its name and
    /// doc pointers and owner name.
    accessors: HashMap<(usize, usize, AccessorKind), AccessorEntries>,
    /// `MethodDef` address → its accessor.
    by_def: AddrMap<&'static ForeignAccessor>,
    /// (wrapperbase, wrapped function, owner type) → definition.
    wrappers: HashMap<(usize, usize, usize), &'static MethodDef>,
    /// `MethodDef` address → its wrapper.
    wrapper_by_def: AddrMap<&'static CWrapper>,
    /// Member descriptor address → its `PyMemberDef`.
    members: AddrMap<usize>,
    /// x2 accessor `MethodDef` address → the C definition its mirror shows.
    synthesized: AddrMap<usize>,
    /// Member name → the read-only `PyMemberDef` shown by mirrors of x2 member descriptors.
    synthesized_members: HashMap<String, usize>,
    /// Index of the `instancemethod` type in `CapiState::roots`.
    instancemethod: Option<usize>,
    /// `PyFunction_AddWatcher` callbacks.
    watchers: [usize; 8],
}

static REGISTRY: crate::GilShared<RefCell<Registry>> =
    crate::GilShared::new(|| RefCell::new(Registry::default()));
/// `MethodDef` address → the C definition holding its current docstring, for the bound
/// interpreter.
static DOC_SOURCES: crate::GilShared<RefCell<AddrMap<DocSource>>> =
    crate::GilShared::new(|| RefCell::new(AddrMap::default()));

/// The C definition whose docstring field a C-made `MethodDef` shows.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DocSource {
    /// `PyMethodDef::ml_doc`.
    Method(*const PyMethodDef),
    /// `PyGetSetDef::doc`.
    GetSet(*const PyGetSetDef),
    /// `PyMemberDef::doc`.
    Member(*const PyMemberDef),
    /// `wrapperbase::doc`.
    Wrapper(*const wrapperbase),
}

/// Records where the docstring of `def` lives, so C writes to it (numpy's `add_docstring`)
/// show in `__doc__`.
pub(crate) fn record_doc_source(def: &'static MethodDef, source: DocSource) {
    DOC_SOURCES.with(|sources| {
        sources
            .borrow_mut()
            .insert(ptr::from_ref(def).addr(), source);
    });
}

/// The objects runtime's foreign-doc hook: the current docstring of a definition made from C,
/// read from its C definition (`None` when it has none or `def` was not made from C).
fn foreign_doc(def: &'static MethodDef) -> Option<String> {
    let source =
        DOC_SOURCES.with(|sources| sources.borrow().get(&ptr::from_ref(def).addr()).copied())?;
    // SAFETY: recorded C definitions outlive their x2 definitions (CPython's requirement for
    // method tables and descriptor definitions).
    let doc = unsafe {
        match source {
            DocSource::Method(ml) => (*ml).ml_doc,
            DocSource::GetSet(getset) => (*getset).doc,
            DocSource::Member(member) => (*member).doc,
            DocSource::Wrapper(base) => (*base).doc,
        }
    };
    // SAFETY: a non-null docstring is NUL-terminated.
    (!doc.is_null()).then(|| unsafe { cfunction::lossy(doc) })
}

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

/// Registers the `Descr` mirror kind.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the area init signature of contract §3.2"
)]
pub(crate) fn init(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: called by `crate::init` after the state exists.
    unsafe { mirror::register_kind(MirrorKind::Descr, &DESCR_OPS) };
    rt.set_foreign_doc_hook(Some(foreign_doc));
    Ok(())
}

/// The operations of the `Descr` kind.
static DESCR_OPS: KindOps = KindOps {
    size: descr_size,
    init: descr_init,
    bind: None,
    refresh: None,
    clear: Some(descr_clear),
    live_size: None,
    set_live_size: None,
};

/// The size of the largest `PyDescrObject` variant.
const DESCR_SIZE: usize = {
    let mut size = size_of::<PyMethodDescrObject>();
    if size_of::<PyWrapperDescrObject>() > size {
        size = size_of::<PyWrapperDescrObject>();
    }
    if size_of::<PyMemberDescrObject>() > size {
        size = size_of::<PyMemberDescrObject>();
    }
    if size_of::<PyGetSetDescrObject>() > size {
        size = size_of::<PyGetSetDescrObject>();
    }
    size
};

/// Every `Descr` mirror has the size of the largest descriptor struct.
const fn descr_size(_rt: &Rt, _value: Value) -> usize {
    DESCR_SIZE
}

/// The owner type and name of a descriptor value.
fn descriptor_parts(rt: &mut Rt, value: Value) -> PyResult<(Gc<Type>, Value)> {
    if let Some(function) = Gc::<NativeFunction>::downcast(value) {
        let owner = function
            .owner()
            .unwrap_or_else(|| rt.ty(BuiltinType::Object));
        let name = objects::string::from_str(rt, function.def().name)?;
        return Ok((owner, name));
    }
    let objclass = intern::intern_static(rt, "__objclass__")?;
    let owner = attribute::getattr(rt, value, objclass)?;
    let owner = Gc::<Type>::downcast(owner).unwrap_or_else(|| rt.ty(BuiltinType::Object));
    let key = rt.name(Name::DunderName);
    let name = attribute::getattr(rt, value, key)?;
    Ok((owner, name))
}

/// Fills `d_type`, `d_name` and the definition pointer of a descriptor's mirror.
unsafe fn descr_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let (owner, name) = descriptor_parts(rt, value)?;
    let owner_value = owner.value(rt);
    // SAFETY: after init.
    let type_op = unsafe { mirror::try_new_ref(rt, owner_value) }?;
    // SAFETY: as above.
    let name_op = match unsafe { mirror::try_new_ref(rt, name) } {
        Ok(name_op) => name_op,
        Err(raised) => {
            // SAFETY: the reference taken above.
            unsafe { refcnt::decref(type_op) };
            return Err(raised);
        }
    };
    let common = op.cast::<PyDescrObject>();
    // SAFETY: a fresh mirror of the size of the largest descriptor struct.
    unsafe {
        (*common).d_type = type_op.cast();
        (*common).d_name = name_op;
        (*common).d_qualname = null_mut();
    }
    let ty = rt.type_of(value);
    let pointer: *mut c_void = if let Some(function) = Gc::<NativeFunction>::downcast(value) {
        let def = function.def();
        if ty == rt.ty(BuiltinType::MethodDescriptor)
            || ty == rt.ty(BuiltinType::ClassMethodDescriptor)
        {
            let ml: *mut PyMethodDef = match cfunction::c_method_of(def) {
                Some(cmethod) => cmethod.ml,
                None => synthesized_method(rt, def)?,
            };
            let object = op.cast::<PyMethodDescrObject>();
            // SAFETY: the mirror has the method-descriptor layout.
            unsafe { (*object).vectorcall = Some(call::x2_vectorcall) };
            ml.cast()
        } else if ty == rt.ty(BuiltinType::GetSetDescriptor) {
            match accessor_of(def) {
                Some(accessor) if accessor.kind == AccessorKind::GetSet => accessor.def.cast_mut(),
                _ => synthesized_getset(rt, def)?.cast(),
            }
        } else if ty == rt.ty(BuiltinType::WrapperDescriptor) {
            if let Some(wrapper) = wrapper_of(def) {
                let object = op.cast::<PyWrapperDescrObject>();
                // SAFETY: the mirror has the wrapper-descriptor layout.
                unsafe { (*object).d_wrapped = wrapper.wrapped };
                wrapper.base.cast()
            } else {
                null_mut()
            }
        } else {
            null_mut()
        }
    } else {
        member_definition(rt, value, name)?.cast()
    };
    let object = op.cast::<PyMemberDescrObject>();
    // SAFETY: every descriptor layout has its definition pointer right after the header.
    unsafe { (*object).d_member = pointer.cast() };
    Ok(())
}

/// Visits the references a descriptor mirror owns (`d_type`, `d_name`), for the C API's cycle
/// detection (`cycles::owned`).
///
/// # Safety
/// `op` is a Descr mirror.
pub(crate) unsafe fn visit_owned(op: *mut PyObject, f: &mut dyn FnMut(*mut PyObject)) {
    let common = op.cast::<PyDescrObject>();
    // SAFETY: a Descr mirror; the fields hold owned references or null.
    let (type_op, name_op) = unsafe { ((*common).d_type.cast::<PyObject>(), (*common).d_name) };
    for owned in [type_op, name_op] {
        if !owned.is_null() {
            f(owned);
        }
    }
}

/// Releases `d_type` and `d_name` of a descriptor's mirror.
unsafe fn descr_clear(_rt: &mut Rt, op: *mut PyObject) {
    let common = op.cast::<PyDescrObject>();
    // SAFETY: a Descr mirror being released; the fields hold owned references or null.
    unsafe {
        let type_op = (*common).d_type;
        let name_op = (*common).d_name;
        (*common).d_type = null_mut();
        (*common).d_name = null_mut();
        refcnt::xdecref(type_op.cast());
        refcnt::xdecref(name_op);
    }
}

/// The `PyMemberDef` a member descriptor was made from, else a read-only `T_NONE`
/// definition carrying its name.
fn member_definition(rt: &mut Rt, value: Value, name: Value) -> PyResult<*mut PyMemberDef> {
    let recorded = with_registry(|registry| registry.members.get(&value.addr()).copied());
    let text = call::text_of(name).unwrap_or_default();
    if let Some(address) = recorded {
        let def = address as *mut PyMemberDef;
        // SAFETY: recorded definitions outlive their descriptors (CPython's requirement).
        let same = unsafe {
            !(*def).name.is_null() && CStr::from_ptr((*def).name).to_bytes() == text.as_bytes()
        };
        if same {
            return Ok(def);
        }
    }
    if let Some(existing) =
        with_registry(|registry| registry.synthesized_members.get(&text).copied())
    {
        return Ok(existing as *mut PyMemberDef);
    }
    let Ok(name) = CString::new(text.clone()) else {
        return Err(rt.raise(Exc::SystemError, "a member name contains a NUL character"));
    };
    let leaked = Box::leak(Box::new(PyMemberDef {
        name: name.into_raw(),
        r#type: T_NONE,
        offset: 0,
        flags: Py_READONLY,
        doc: ptr::null(),
    }));
    let address = ptr::from_mut(leaked).addr();
    with_registry(|registry| registry.synthesized_members.insert(text, address));
    Ok(ptr::from_mut(leaked))
}

/// The `PyMethodDef` the mirrors of an x2 method descriptor show.
fn synthesized_method(rt: &mut Rt, def: &'static MethodDef) -> PyResult<*mut PyMethodDef> {
    cfunction::method_pointer(rt, def)
}

/// The `PyGetSetDef` the mirrors of an x2 getset descriptor show (name only).
fn synthesized_getset(rt: &mut Rt, def: &'static MethodDef) -> PyResult<*mut PyGetSetDef> {
    let key = ptr::from_ref(def).addr();
    if let Some(existing) = with_registry(|registry| registry.synthesized.get(&key).copied()) {
        return Ok(existing as *mut PyGetSetDef);
    }
    let Ok(name) = CString::new(def.name) else {
        return Err(rt.raise(Exc::SystemError, "a getset name contains a NUL character"));
    };
    let leaked = Box::leak(Box::new(PyGetSetDef {
        name: name.into_raw(),
        get: None,
        set: None,
        doc: ptr::null(),
        closure: null_mut(),
    }));
    let address = ptr::from_mut(leaked).addr();
    with_registry(|registry| registry.synthesized.insert(key, address));
    Ok(ptr::from_mut(leaked))
}

/// The accessor behind `def` when [`accessor_def`] made it.
fn accessor_of(def: &'static MethodDef) -> Option<&'static ForeignAccessor> {
    with_registry(|registry| registry.by_def.get(&ptr::from_ref(def).addr()).copied())
}

/// The wrapper behind `def` when `PyDescr_NewWrapper` made it.
fn wrapper_of(def: &'static MethodDef) -> Option<&'static CWrapper> {
    with_registry(|registry| {
        registry
            .wrapper_by_def
            .get(&ptr::from_ref(def).addr())
            .copied()
    })
}

/// The leaked x2 definition of a `PyGetSetDef`/`PyMemberDef` of `owner` (deduplicated).
///
/// # Safety
/// After init; `def` is a valid definition of `kind` that outlives the type.
unsafe fn accessor_def(
    rt: &mut Rt,
    def: *const c_void,
    owner: Gc<Type>,
    kind: AccessorKind,
) -> PyResult<&'static MethodDef> {
    // SAFETY: a valid definition (caller contract).
    let (name_ptr, doc_ptr) = unsafe {
        match kind {
            AccessorKind::GetSet => {
                let getset = def.cast::<PyGetSetDef>();
                ((*getset).name, (*getset).doc)
            }
            AccessorKind::Member => {
                let member = def.cast::<PyMemberDef>();
                ((*member).name, (*member).doc)
            }
        }
    };
    if name_ptr.is_null() {
        return Err(call::bad_internal_call(rt, ""));
    }
    let owner_name = owner.display_name().to_string();
    let key = (def.addr(), owner.as_ptr().addr(), kind);
    let found = with_registry(|registry| {
        registry.accessors.get(&key).and_then(|entries| {
            entries
                .iter()
                .find(|(name, doc, shown, _)| {
                    *name == name_ptr.addr() && *doc == doc_ptr.addr() && *shown == owner_name
                })
                .map(|entry| entry.3)
        })
    });
    if let Some(found) = found {
        return Ok(found);
    }
    // SAFETY: NUL-terminated C strings.
    let name = unsafe { cfunction::leak_name(rt, name_ptr) }?;
    // SAFETY: as above.
    let doc = unsafe { cfunction::leak_doc(doc_ptr) };
    let owner_name: &'static str = Box::leak(owner_name.into_boxed_str());
    let accessor: &'static ForeignAccessor = Box::leak(Box::new(ForeignAccessor {
        def,
        kind,
        owner_name,
    }));
    let made = match kind {
        AccessorKind::GetSet => MethodDef::foreign_getset(name, getset_get, getset_set),
        AccessorKind::Member => MethodDef::foreign_getset(name, member_get, member_set).as_member(),
    }
    .with_data(ptr::from_ref(accessor).addr());
    let made = match doc {
        Some(doc) => made.with_doc(doc),
        None => made,
    };
    let made: &'static MethodDef = Box::leak(Box::new(made));
    with_registry(|registry| {
        registry.by_def.insert(ptr::from_ref(made).addr(), accessor);
        let source = match kind {
            AccessorKind::GetSet => DocSource::GetSet(def.cast()),
            AccessorKind::Member => DocSource::Member(def.cast()),
        };
        record_doc_source(made, source);
        registry.accessors.entry(key).or_default().push((
            name_ptr.addr(),
            doc_ptr.addr(),
            owner_name,
            made,
        ));
    });
    Ok(made)
}

/// The accessor of a definition this module made (its data).
const fn accessor(def: &'static MethodDef) -> &'static ForeignAccessor {
    // SAFETY: only `accessor_def` installs the accessor bodies; their data is a leaked
    // ForeignAccessor.
    unsafe { &*(def.data as *const ForeignAccessor) }
}

/// The value of an attribute getter's or member read's result: NULL with an exception is
/// the error, NULL without one is `SystemError: error return without exception set` (what
/// CPython's eval loop reports), a result with an exception pending is dropped for it.
///
/// # Safety
/// After init; `raw` is null or a new reference.
unsafe fn attribute_result(rt: &mut Rt, raw: *mut PyObject) -> PyResult<Value> {
    if raw.is_null() {
        if rt.is_pending() {
            return Err(rt.raised());
        }
        return Err(rt.raise(Exc::SystemError, "error return without exception set"));
    }
    if rt.is_pending() {
        // SAFETY: the caller's reference.
        unsafe { refcnt::decref(raw) };
        return Err(rt.raised());
    }
    // SAFETY: a new reference (caller contract), converted inside the call's scope.
    unsafe { mirror::steal_result(rt, raw) }
}

/// The result of a setter: -1 with an exception is the error, -1 without one is
/// `SystemError: error return without exception set`.
fn setter_result(rt: &mut Rt, status: c_int) -> PyResult<()> {
    if status < 0 {
        if rt.is_pending() {
            return Err(rt.raised());
        }
        return Err(rt.raise(Exc::SystemError, "error return without exception set"));
    }
    if rt.is_pending() {
        return Err(rt.raised());
    }
    Ok(())
}

/// The getter body of a `PyGetSetDef` (`getset_get`): `get(self, closure)`.
fn getset_get(rt: &mut Rt, def: &'static MethodDef, obj: Value) -> PyResult<Value> {
    let accessor = accessor(def);
    let getset = accessor.def.cast::<PyGetSetDef>();
    // SAFETY: a valid definition (it outlives the type).
    let (get, closure) = unsafe { ((*getset).get, (*getset).closure) };
    let Some(get) = get else {
        return Err(rt.raise(
            Exc::AttributeError,
            format!(
                "attribute '{}' of '{}' objects is not readable",
                def.name, accessor.owner_name
            ),
        ));
    };
    // SAFETY: after init.
    let op = unsafe { mirror::try_new_ref(rt, obj) }?;
    let scope = CallScope::enter(rt);
    // SAFETY: a getter takes (self, closure); `op` is a live object.
    let raw = unsafe { get(op, closure) };
    // SAFETY: the getter returned a new reference or null.
    let result = unsafe { attribute_result(rt, raw) };
    // SAFETY: the reference taken above.
    unsafe { refcnt::decref(op) };
    drop(scope);
    result
}

/// The setter body of a `PyGetSetDef` (`getset_set`): `set(self, value or NULL, closure)`.
fn getset_set(
    rt: &mut Rt,
    def: &'static MethodDef,
    obj: Value,
    value: Option<Value>,
) -> PyResult<()> {
    let accessor = accessor(def);
    let getset = accessor.def.cast::<PyGetSetDef>();
    // SAFETY: a valid definition.
    let (set, closure) = unsafe { ((*getset).set, (*getset).closure) };
    let Some(set) = set else {
        return Err(rt.raise(
            Exc::AttributeError,
            format!(
                "attribute '{}' of '{}' objects is not writable",
                def.name, accessor.owner_name
            ),
        ));
    };
    let mut owned = CArgs::new();
    owned.push(rt, obj)?;
    let value_op = match value {
        Some(value) => {
            owned.push(rt, value)?;
            owned.get(1)
        }
        None => null_mut(),
    };
    let scope = CallScope::enter(rt);
    // SAFETY: a setter takes (self, value or NULL, closure); the objects are live.
    let status = unsafe { set(owned.get(0), value_op, closure) };
    let result = setter_result(rt, status);
    owned.release();
    drop(scope);
    result
}

/// The getter body of a `PyMemberDef` (`member_get`): `PyMember_GetOne`, after the
/// `object.__getattr__` audit event of `Py_AUDIT_READ` members.
fn member_get(rt: &mut Rt, def: &'static MethodDef, obj: Value) -> PyResult<Value> {
    let member = accessor(def).def.cast::<PyMemberDef>().cast_mut();
    // SAFETY: a valid definition.
    if unsafe { (*member).flags } & Py_AUDIT_READ != 0 {
        let name = objects::string::from_str(rt, def.name)?;
        // SAFETY: the C API's runtime is the first field of its VmThread.
        let vm = unsafe { VmThread::from_rt(rt) };
        vm.audit("object.__getattr__", &[obj, name])?;
    }
    // SAFETY: after init.
    let op = unsafe { mirror::try_new_ref(rt, obj) }?;
    // SAFETY: `op` is the object the member's offset is relative to.
    let result = unsafe { get_one(rt, op, member) };
    // SAFETY: the reference taken above.
    unsafe { refcnt::decref(op) };
    result
}

/// The setter body of a `PyMemberDef` (`member_set`): `PyMember_SetOne`.
fn member_set(
    rt: &mut Rt,
    def: &'static MethodDef,
    obj: Value,
    value: Option<Value>,
) -> PyResult<()> {
    let member = accessor(def).def.cast::<PyMemberDef>().cast_mut();
    // SAFETY: after init.
    let op = unsafe { mirror::try_new_ref(rt, obj) }?;
    // SAFETY: `op` is the object the member's offset is relative to.
    let result = unsafe { set_one(rt, op, member, value, null_mut()) };
    // SAFETY: the reference taken above.
    unsafe { refcnt::decref(op) };
    result
}

/// Reads a `T` at `addr` (members need not be aligned).
///
/// # Safety
/// `addr` points at a readable `T`.
const unsafe fn read<T: Copy>(addr: *const u8) -> T {
    // SAFETY: caller contract.
    unsafe { addr.cast::<T>().read_unaligned() }
}

/// Writes a `T` at `addr`.
///
/// # Safety
/// `addr` points at a writable `T`.
const unsafe fn write<T>(addr: *mut u8, value: T) {
    // SAFETY: caller contract.
    unsafe { addr.cast::<T>().write_unaligned(value) };
}

/// `PyMember_GetOne` on x2 values: the member `def` of the C object `obj`.
///
/// # Safety
/// After init; `obj` is a valid object holding the member at its offset; `def` is valid.
unsafe fn get_one(rt: &mut Rt, obj: *mut PyObject, def: *mut PyMemberDef) -> PyResult<Value> {
    // SAFETY: a valid definition (caller contract).
    let (kind, offset, flags, name) =
        unsafe { ((*def).r#type, (*def).offset, (*def).flags, (*def).name) };
    if flags & Py_RELATIVE_OFFSET != 0 {
        return Err(rt.raise(
            Exc::SystemError,
            "PyMember_GetOne used with Py_RELATIVE_OFFSET",
        ));
    }
    let addr = obj.cast::<u8>().wrapping_offset(offset).cast_const();
    // SAFETY: the member lies at its offset inside the object (caller contract).
    unsafe {
        match kind {
            Py_T_BOOL => Ok(Value::from_bool(read::<i8>(addr) != 0)),
            Py_T_BYTE => int::from_i64(rt, i64::from(read::<i8>(addr))),
            Py_T_UBYTE => int::from_i64(rt, i64::from(read::<u8>(addr))),
            Py_T_SHORT => int::from_i64(rt, i64::from(read::<i16>(addr))),
            Py_T_USHORT => int::from_i64(rt, i64::from(read::<u16>(addr))),
            Py_T_INT => int::from_i64(rt, i64::from(read::<i32>(addr))),
            Py_T_UINT => int::from_i64(rt, i64::from(read::<u32>(addr))),
            Py_T_LONG => int::from_i64(rt, read::<c_long>(addr)),
            Py_T_ULONG => int::from_i128(rt, i128::from(read::<c_ulong>(addr))),
            Py_T_PYSSIZET => int::from_i64(rt, read::<isize>(addr) as i64),
            Py_T_LONGLONG => int::from_i64(rt, read::<i64>(addr)),
            Py_T_ULONGLONG => int::from_i128(rt, i128::from(read::<u64>(addr))),
            Py_T_FLOAT => Ok(Value::from_f64(f64::from(read::<f32>(addr)))),
            Py_T_DOUBLE => Ok(Value::from_f64(read::<f64>(addr))),
            Py_T_STRING => {
                let text = read::<*const c_char>(addr);
                if text.is_null() {
                    Ok(Value::NONE)
                } else {
                    call::text_from_bytes(rt, CStr::from_ptr(text).to_bytes())
                }
            }
            Py_T_STRING_INPLACE => {
                call::text_from_bytes(rt, CStr::from_ptr(addr.cast::<c_char>()).to_bytes())
            }
            Py_T_CHAR => call::text_from_bytes(rt, &[read::<u8>(addr)]),
            T_OBJECT => {
                let stored = read::<*mut PyObject>(addr);
                if stored.is_null() {
                    Ok(Value::NONE)
                } else {
                    mirror::value(rt, stored)
                }
            }
            Py_T_OBJECT_EX => {
                let stored = read::<*mut PyObject>(addr);
                if stored.is_null() {
                    let owner = mirror::value(rt, obj)?;
                    let ty = rt.type_of(owner);
                    let shown = typeops::fully_qualified_name(rt, ty)?;
                    let attribute = cfunction::lossy(name);
                    Err(rt.raise(
                        Exc::AttributeError,
                        format!("'{shown}' object has no attribute '{attribute}'"),
                    ))
                } else {
                    mirror::value(rt, stored)
                }
            }
            T_NONE => Ok(Value::NONE),
            _ => Err(rt.raise(Exc::SystemError, "bad memberdescr type")),
        }
    }
}

/// `RuntimeWarning: <message>` (structmember's `WARN`).
fn truncation(rt: &mut Rt, message: &str) -> PyResult<()> {
    rt.warn(Exc::RuntimeWarning, message, 1)
}

/// `PyLong_AsLong`: `__index__`, then the C `long`; `OverflowError` out of range.
fn as_long(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let exact = number::index(rt, value)?;
    int::to_i64(exact).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

/// `PyLong_AsLongLong`: `__index__`, then the C `long long`; `OverflowError` out of range.
fn as_long_long(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let exact = number::index(rt, value)?;
    int::to_i64(exact).ok_or_else(|| rt.raise(Exc::OverflowError, "int too big to convert"))
}

/// The unsigned 64-bit value of a non-negative exact int.
fn to_u64(exact: Value) -> Option<u64> {
    if let Some(small) = int::to_i64(exact) {
        return u64::try_from(small).ok();
    }
    int::with_big(exact, |big| u64::try_from(big).ok())
}

/// The `Py_T_UINT`/`Py_T_ULONG`/`Py_T_ULONGLONG` conversion: `__index__`; a negative value
/// is read as a C `long` and stored with a warning; a non-negative one must fit 64 bits
/// (`overflow` names the message). Returns the bits and whether to warn of truncation past
/// `limit`.
fn as_unsigned(rt: &mut Rt, value: Value, overflow: &'static str) -> PyResult<(u64, bool)> {
    let exact = number::index(rt, value)?;
    if int::is_negative(exact) {
        let long = int::to_i64(exact).ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            )
        })?;
        return Ok((long as u64, true));
    }
    let bits = to_u64(exact).ok_or_else(|| rt.raise(Exc::OverflowError, overflow))?;
    Ok((bits, false))
}

/// `PyLong_AsSsize_t`: an int (no `__index__`), as a `Py_ssize_t`.
fn as_ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "an integer is required"));
    }
    let exact = int::to_exact(rt, value)?;
    int::to_i64(exact)
        .map(|small| small as isize)
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })
}

/// `PyMember_SetOne` on x2 values: stores `value` (`None` deletes) into the member `def` of
/// `obj`; `value_op` is the C object of `value` when the caller has it (stored as is for
/// object members), else null.
///
/// # Safety
/// After init; `obj` is a valid object holding the member at its offset; `def` is valid;
/// `value_op` is null or the C object of `value`.
unsafe fn set_one(
    rt: &mut Rt,
    obj: *mut PyObject,
    def: *mut PyMemberDef,
    value: Option<Value>,
    value_op: *mut PyObject,
) -> PyResult<()> {
    // SAFETY: a valid definition (caller contract).
    let (kind, offset, flags, name) =
        unsafe { ((*def).r#type, (*def).offset, (*def).flags, (*def).name) };
    if flags & Py_RELATIVE_OFFSET != 0 {
        return Err(rt.raise(
            Exc::SystemError,
            "PyMember_SetOne used with Py_RELATIVE_OFFSET",
        ));
    }
    if flags & Py_READONLY != 0 {
        return Err(rt.raise(Exc::AttributeError, "readonly attribute"));
    }
    let addr = obj.cast::<u8>().wrapping_offset(offset);
    let Some(value) = value else {
        if kind != Py_T_OBJECT_EX && kind != T_OBJECT {
            return Err(rt.raise(Exc::TypeError, "can't delete numeric/char attribute"));
        }
        // SAFETY: an object member at its offset (caller contract).
        unsafe { store_object(rt, addr, kind, name, null_mut()) }?;
        return Ok(());
    };
    // SAFETY: the member lies at its offset inside the object (caller contract).
    unsafe {
        match kind {
            Py_T_BOOL => {
                if !value.is_bool() {
                    return Err(rt.raise(Exc::TypeError, "attribute value type must be bool"));
                }
                write::<i8>(addr, i8::from(value.as_bool()));
            }
            Py_T_BYTE => {
                let long = as_long(rt, value)?;
                write::<i8>(addr, long as i8);
                if long > i64::from(i8::MAX) || long < i64::from(i8::MIN) {
                    truncation(rt, "Truncation of value to char")?;
                }
            }
            Py_T_UBYTE => {
                let long = as_long(rt, value)?;
                write::<u8>(addr, long as u8);
                if long > i64::from(u8::MAX) || long < 0 {
                    truncation(rt, "Truncation of value to unsigned char")?;
                }
            }
            Py_T_SHORT => {
                let long = as_long(rt, value)?;
                write::<i16>(addr, long as i16);
                if long > i64::from(i16::MAX) || long < i64::from(i16::MIN) {
                    truncation(rt, "Truncation of value to short")?;
                }
            }
            Py_T_USHORT => {
                let long = as_long(rt, value)?;
                write::<u16>(addr, long as u16);
                if long > i64::from(u16::MAX) || long < 0 {
                    truncation(rt, "Truncation of value to unsigned short")?;
                }
            }
            Py_T_INT => {
                let long = as_long(rt, value)?;
                write::<i32>(addr, long as i32);
                if long > i64::from(i32::MAX) || long < i64::from(i32::MIN) {
                    truncation(rt, "Truncation of value to int")?;
                }
            }
            Py_T_UINT => {
                let (bits, negative) = as_unsigned(
                    rt,
                    value,
                    "Python int too large to convert to C unsigned long",
                )?;
                write::<u32>(addr, bits as u32);
                if negative {
                    truncation(rt, "Writing negative value into unsigned field")?;
                } else if bits > u64::from(u32::MAX) {
                    truncation(rt, "Truncation of value to unsigned int")?;
                }
            }
            Py_T_LONG => write::<c_long>(addr, as_long(rt, value)?),
            Py_T_ULONG => {
                let (bits, negative) = as_unsigned(
                    rt,
                    value,
                    "Python int too large to convert to C unsigned long",
                )?;
                write::<c_ulong>(addr, bits);
                if negative {
                    truncation(rt, "Writing negative value into unsigned field")?;
                }
            }
            Py_T_PYSSIZET => write::<isize>(addr, as_ssize(rt, value)?),
            Py_T_FLOAT => write::<f32>(addr, number::as_f64(rt, value)? as f32),
            Py_T_DOUBLE => write::<f64>(addr, number::as_f64(rt, value)?),
            T_OBJECT | Py_T_OBJECT_EX => {
                let op = if value_op.is_null() {
                    mirror::try_new_ref(rt, value)?
                } else {
                    refcnt::incref(value_op);
                    value_op
                };
                store_object(rt, addr, kind, name, op)?;
            }
            Py_T_CHAR => {
                let single = Gc::<Str>::downcast(value)
                    .map(|text| text.to_string())
                    .filter(|text| text.len() == 1);
                let Some(single) = single else {
                    return Err(
                        rt.raise(Exc::TypeError, "bad argument type for built-in operation")
                    );
                };
                write::<u8>(addr, single.as_bytes()[0]);
            }
            Py_T_STRING | Py_T_STRING_INPLACE => {
                return Err(rt.raise(Exc::TypeError, "readonly attribute"));
            }
            Py_T_LONGLONG => write::<i64>(addr, as_long_long(rt, value)?),
            Py_T_ULONGLONG => {
                let (bits, negative) = as_unsigned(rt, value, "int too big to convert")?;
                write::<u64>(addr, bits);
                if negative {
                    truncation(rt, "Writing negative value into unsigned field")?;
                }
            }
            _ => {
                let shown = cfunction::lossy(name);
                return Err(rt.raise(
                    Exc::SystemError,
                    format!("bad memberdescr type for {shown}"),
                ));
            }
        }
    }
    Ok(())
}

/// Stores the owned reference `op` (null deletes) into an object member, releasing the old
/// one; deleting an unset `Py_T_OBJECT_EX` member raises `AttributeError(name)`.
///
/// # Safety
/// `addr` is the member's slot; `op` is null or an owned reference.
unsafe fn store_object(
    rt: &mut Rt,
    addr: *mut u8,
    kind: c_int,
    name: *const c_char,
    op: *mut PyObject,
) -> PyResult<()> {
    // SAFETY: the member's slot (caller contract).
    unsafe {
        let old = read::<*mut PyObject>(addr);
        write::<*mut PyObject>(addr, op);
        if op.is_null() && old.is_null() && kind == Py_T_OBJECT_EX {
            let shown = cfunction::lossy(name);
            return Err(rt.raise(Exc::AttributeError, shown));
        }
        refcnt::xdecref(old);
    }
    Ok(())
}

/// `PyMember_GetOne`: the member `l` of the object at `obj_addr`; new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMember_GetOne(
    obj_addr: *const c_char,
    l: *mut PyMemberDef,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if obj_addr.is_null() || l.is_null() {
        call::leave_pending(call::bad_internal_call(rt, ""));
        return null_mut();
    }
    // SAFETY: `obj_addr` is an object holding the member (C API contract).
    unsafe {
        let result = get_one(rt, obj_addr.cast_mut().cast(), l);
        mirror::ret(rt, result)
    }
}

/// `PyMember_SetOne`: stores `v` (borrowed; NULL deletes) into the member `l` of the object at
/// `addr`; 0 or -1.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMember_SetOne(
    addr: *mut c_char,
    l: *mut PyMemberDef,
    v: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if addr.is_null() || l.is_null() {
        call::leave_pending(call::bad_internal_call(rt, ""));
        return -1;
    }
    // SAFETY: `addr` is an object holding the member; `v` is null or a valid object.
    unsafe {
        let value = if v.is_null() {
            None
        } else {
            match mirror::value(rt, v) {
                Ok(value) => Some(value),
                Err(_) => return -1,
            }
        };
        mirror::ret_int(set_one(rt, addr.cast(), l, value, v))
    }
}

/// The type object `tp` as an x2 type; `SystemError` before `PyType_Ready`.
///
/// # Safety
/// `tp` is null or a valid type object.
unsafe fn owner_of(rt: &mut Rt, tp: *mut PyTypeObject) -> PyResult<Gc<Type>> {
    if tp.is_null() {
        return Err(call::bad_internal_call(rt, ""));
    }
    // SAFETY: a valid type object.
    match unsafe { mirror::type_of_c(tp) } {
        Some(ty) => Ok(ty),
        None => Err(rt.raise(
            Exc::SystemError,
            "a descriptor was created for a type before PyType_Ready",
        )),
    }
}

/// The `PyTypeObject*` of `owner` (borrowed; the owner keeps it alive).
fn type_pointer(rt: &mut Rt, owner: Gc<Type>) -> PyResult<*mut PyTypeObject> {
    let value = owner.value(rt);
    // SAFETY: after init.
    let op = unsafe { mirror::try_new_ref(rt, value) }?;
    // SAFETY: the reference taken above; the type's C object stays bound to the live type.
    unsafe { refcnt::decref(op) };
    Ok(op.cast())
}

/// What CPython's `type_add_method` installs for `ml` in `owner`: a method descriptor, a
/// class-method descriptor (`METH_CLASS`) or a `staticmethod` around a builtin function
/// (`METH_STATIC`). The caller applies `METH_COEXIST`.
///
/// # Safety
/// After init; `ml` is null or a valid definition that outlives `owner`.
pub(crate) unsafe fn method_value(
    rt: &mut Rt,
    owner: Gc<Type>,
    ml: *mut PyMethodDef,
) -> PyResult<Value> {
    if ml.is_null() {
        return Err(call::bad_internal_call(rt, ""));
    }
    // SAFETY: a valid definition.
    let flags = unsafe { (*ml).ml_flags };
    cfunction::check_class_static(rt, flags)?;
    let kind = if flags & METH_CLASS != 0 {
        DefKind::ClassMethod
    } else if flags & METH_STATIC != 0 {
        DefKind::StaticMethod
    } else {
        DefKind::Method
    };
    let class = if flags & METH_METHOD != 0 && kind != DefKind::StaticMethod {
        type_pointer(rt, owner)?
    } else {
        null_mut()
    };
    // SAFETY: forwarded caller contract.
    let def = unsafe { cfunction::method_def(rt, ml, class, Some(owner), kind) }?;
    descr::from_method_def(rt, owner, def)
}

/// The `getset_descriptor` of the `PyGetSetDef` `def` of `owner`.
///
/// # Safety
/// After init; `def` is null or a valid definition that outlives `owner`.
pub(crate) unsafe fn getset_value(
    rt: &mut Rt,
    owner: Gc<Type>,
    def: *mut PyGetSetDef,
) -> PyResult<Value> {
    if def.is_null() {
        return Err(call::bad_internal_call(rt, ""));
    }
    // SAFETY: forwarded caller contract.
    let made = unsafe { accessor_def(rt, def.cast_const().cast(), owner, AccessorKind::GetSet) }?;
    descr::from_method_def(rt, owner, made)
}

/// The `member_descriptor` of the `PyMemberDef` `def` of `owner` (`SystemError` for a
/// `Py_RELATIVE_OFFSET` member, which the type constructor resolves first).
///
/// # Safety
/// After init; `def` is null or a valid definition that outlives `owner`.
pub(crate) unsafe fn member_value(
    rt: &mut Rt,
    owner: Gc<Type>,
    def: *mut PyMemberDef,
) -> PyResult<Value> {
    if def.is_null() {
        return Err(call::bad_internal_call(rt, ""));
    }
    // SAFETY: a valid definition.
    if unsafe { (*def).flags } & Py_RELATIVE_OFFSET != 0 {
        return Err(rt.raise(
            Exc::SystemError,
            "PyDescr_NewMember used with Py_RELATIVE_OFFSET",
        ));
    }
    // SAFETY: forwarded caller contract.
    let made = unsafe { accessor_def(rt, def.cast_const().cast(), owner, AccessorKind::Member) }?;
    let value = descr::from_method_def(rt, owner, made)?;
    with_registry(|registry| registry.members.insert(value.addr(), def.addr()));
    Ok(value)
}

/// `PyDescr_NewMethod`: a method descriptor of `type` for `method`; new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDescr_NewMethod(
    type_: *mut PyTypeObject,
    method: *mut PyMethodDef,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid arguments (C API contract).
        let owner = unsafe { owner_of(rt, type_) }?;
        if method.is_null() {
            return Err(call::bad_internal_call(rt, ""));
        }
        // SAFETY: a valid definition.
        let class = if unsafe { (*method).ml_flags } & METH_METHOD != 0 {
            type_
        } else {
            null_mut()
        };
        // SAFETY: as above.
        let def =
            unsafe { cfunction::method_def(rt, method, class, Some(owner), DefKind::Method) }?;
        descr::from_method_def(rt, owner, def)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyDescr_NewClassMethod`: a class-method descriptor of `type` for `method`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDescr_NewClassMethod(
    type_: *mut PyTypeObject,
    method: *mut PyMethodDef,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid arguments (C API contract).
        let owner = unsafe { owner_of(rt, type_) }?;
        if method.is_null() {
            return Err(call::bad_internal_call(rt, ""));
        }
        // SAFETY: a valid definition.
        let class = if unsafe { (*method).ml_flags } & METH_METHOD != 0 {
            type_
        } else {
            null_mut()
        };
        // SAFETY: as above.
        let def =
            unsafe { cfunction::method_def(rt, method, class, Some(owner), DefKind::ClassMethod) }?;
        descr::from_method_def(rt, owner, def)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyDescr_NewMember`: a member descriptor of `type` for `member`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDescr_NewMember(
    type_: *mut PyTypeObject,
    member: *mut PyMemberDef,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if !member.is_null()
            // SAFETY: a valid definition.
            && unsafe { (*member).flags } & Py_RELATIVE_OFFSET != 0
        {
            return Err(rt.raise(
                Exc::SystemError,
                "PyDescr_NewMember used with Py_RELATIVE_OFFSET",
            ));
        }
        // SAFETY: valid arguments (C API contract).
        let owner = unsafe { owner_of(rt, type_) }?;
        // SAFETY: as above.
        unsafe { member_value(rt, owner, member) }
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyDescr_NewGetSet`: a getset descriptor of `type` for `getset`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDescr_NewGetSet(
    type_: *mut PyTypeObject,
    getset: *mut PyGetSetDef,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid arguments (C API contract).
        let owner = unsafe { owner_of(rt, type_) }?;
        // SAFETY: as above.
        unsafe { getset_value(rt, owner, getset) }
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyDescr_NewWrapper`: a slot-wrapper descriptor of `type` calling `base->wrapper(self,
/// args, wrapped[, kwds])`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDescr_NewWrapper(
    type_: *mut PyTypeObject,
    base: *mut wrapperbase,
    wrapped: *mut c_void,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid arguments (C API contract).
        let owner = unsafe { owner_of(rt, type_) }?;
        if base.is_null() {
            return Err(call::bad_internal_call(rt, ""));
        }
        // SAFETY: as above.
        let def = unsafe { wrapper_def(rt, base, wrapped, owner) }?;
        descr::from_method_def(rt, owner, def)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// The leaked definition of a `PyDescr_NewWrapper` wrapper (deduplicated).
///
/// # Safety
/// After init; `base` is a valid `wrapperbase` that outlives the type.
unsafe fn wrapper_def(
    rt: &mut Rt,
    base: *mut wrapperbase,
    wrapped: *mut c_void,
    owner: Gc<Type>,
) -> PyResult<&'static MethodDef> {
    let key = (base.addr(), wrapped.addr(), owner.as_ptr().addr());
    if let Some(found) = with_registry(|registry| registry.wrappers.get(&key).copied()) {
        return Ok(found);
    }
    // SAFETY: a valid wrapperbase.
    let (name_ptr, doc_ptr) = unsafe { ((*base).name, (*base).doc) };
    if name_ptr.is_null() {
        return Err(call::bad_internal_call(rt, ""));
    }
    // SAFETY: NUL-terminated C strings.
    let name = unsafe { cfunction::leak_name(rt, name_ptr) }?;
    // SAFETY: as above.
    let doc = unsafe { cfunction::leak_doc(doc_ptr) };
    let owner_name: &'static str = Box::leak(owner.display_name().to_string().into_boxed_str());
    let wrapper: &'static CWrapper = Box::leak(Box::new(CWrapper {
        base,
        wrapped,
        owner_name,
    }));
    let made = MethodDef::method(name, NativeFn::Foreign(call_c_wrapper))
        .with_data(ptr::from_ref(wrapper).addr());
    let made = match doc {
        Some(doc) => made.with_doc(doc),
        None => made,
    };
    let made: &'static MethodDef = Box::leak(Box::new(made));
    with_registry(|registry| {
        registry.wrappers.insert(key, made);
        registry
            .wrapper_by_def
            .insert(ptr::from_ref(made).addr(), wrapper);
        record_doc_source(made, DocSource::Wrapper(base));
    });
    Ok(made)
}

/// The body of `PyDescr_NewWrapper` definitions: CPython's `wrapperdescr_raw_call`.
fn call_c_wrapper(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    // SAFETY: only `wrapper_def` installs this body; its data is a leaked CWrapper.
    let wrapper = unsafe { &*(def.data as *const CWrapper) };
    // SAFETY: a valid wrapperbase.
    let (function, flags) = unsafe { ((*wrapper.base).wrapper, (*wrapper.base).flags) };
    let keywords = call::keyword_count(kwnames);
    let nargs = args.len() - keywords;
    let takes_keywords = flags & WRAPPER_FLAG_KEYWORDS != 0;
    if !takes_keywords && keywords != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("wrapper {}() takes no keyword arguments", def.name),
        ));
    }
    let Some(function) = function else {
        return Err(call::bad_internal_call(rt, ""));
    };
    rt.check_native_stack(" while calling a Python object")?;
    let mut owned = CArgs::new();
    owned.push(rt, self_)?;
    let positional = objects::tuple::from_slice(rt, &args[..nargs])?;
    owned.push(rt, positional)?;
    let kwargs = if takes_keywords && keywords != 0 {
        let kwargs = call::kwargs_dict(rt, &args[nargs..], kwnames)?;
        owned.push(rt, kwargs)?;
        owned.get(2)
    } else {
        null_mut()
    };
    let scope = CallScope::enter(rt);
    let raw = if takes_keywords {
        // SAFETY: PyWrapperFlag_KEYWORDS wrappers take (self, args, wrapped, kwds).
        unsafe {
            let function = transmute::<
                unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut c_void) -> *mut PyObject,
                unsafe extern "C" fn(
                    *mut PyObject,
                    *mut PyObject,
                    *mut c_void,
                    *mut PyObject,
                ) -> *mut PyObject,
            >(function);
            function(owned.get(0), owned.get(1), wrapper.wrapped, kwargs)
        }
    } else {
        // SAFETY: wrappers take (self, args, wrapped).
        unsafe { function(owned.get(0), owned.get(1), wrapper.wrapped) }
    };
    let name = def.name;
    let owner = wrapper.owner_name;
    // SAFETY: the wrapper returned a new reference or null.
    let result = unsafe {
        call::check_result(rt, raw, |_| {
            format!("<slot wrapper '{name}' of '{owner}' objects>")
        })
    };
    owned.release();
    drop(scope);
    result
}

/// `PyDescr_IsData`: 1 when `ob`'s type defines `__set__` or `__delete__`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDescr_IsData(ob: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if ob.is_null() {
        return 0;
    }
    // SAFETY: a valid object.
    if let Ok(value) = unsafe { mirror::value(rt, ob) } {
        let ty = rt.type_of(value);
        c_int::from(ty.slot(Slot::Set).is_some() || ty.slot(Slot::Delete).is_some())
    } else {
        rt.clear_exception();
        0
    }
}

/// `PyWrapper_New`: the `method-wrapper` binding the slot wrapper `d` to `self`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyWrapper_New(d: *mut PyObject, self_: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if d.is_null() || self_.is_null() {
        call::leave_pending(call::bad_internal_call(rt, ""));
        return null_mut();
    }
    let result = (|| {
        // SAFETY: valid objects.
        let descriptor = unsafe { mirror::value(rt, d) }?;
        // SAFETY: as above.
        let receiver = unsafe { mirror::value(rt, self_) }?;
        if rt.type_of(descriptor) != rt.ty(BuiltinType::WrapperDescriptor) {
            return Err(call::bad_internal_call(rt, ""));
        }
        let owner = rt.type_of(receiver).value(rt);
        match descr::native_get(rt, descriptor, Some(receiver), owner)? {
            Some(bound) => Ok(bound),
            None => Err(call::bad_internal_call(rt, "")),
        }
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyDictProxy_New`: a read-only `mappingproxy` of `mapping` (`TypeError` unless it is a
/// mapping).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDictProxy_New(mapping: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if mapping.is_null() {
        call::leave_pending(call::bad_internal_call(rt, ""));
        return null_mut();
    }
    let result = (|| {
        // SAFETY: a valid object.
        let mapping = unsafe { mirror::value(rt, mapping) }?;
        let proxy = rt.ty(BuiltinType::MappingProxy).value(rt);
        objects::call::call(rt, proxy, &[mapping], Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyStaticMethod_New`: `staticmethod(callable)`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyStaticMethod_New(callable: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe { wrap_with(callable, BuiltinType::StaticMethod) }
}

/// `PyClassMethod_New`: `classmethod(callable)`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyClassMethod_New(callable: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe { wrap_with(callable, BuiltinType::ClassMethod) }
}

/// `builtin(callable)` for the wrapper types.
///
/// # Safety
/// Exported-function contract; `callable` is null or a valid object.
unsafe fn wrap_with(callable: *mut PyObject, builtin: BuiltinType) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if callable.is_null() {
        call::leave_pending(call::bad_internal_call(rt, ""));
        return null_mut();
    }
    let result = (|| {
        // SAFETY: a valid object.
        let callable = unsafe { mirror::value(rt, callable) }?;
        let class = rt.ty(builtin).value(rt);
        objects::call::call(rt, class, &[callable], Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// The value of `op` when it is a `method` object.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn bound_method(rt: &mut Rt, op: *mut PyObject) -> Option<Gc<BoundMethod>> {
    if op.is_null() {
        return None;
    }
    // SAFETY: a valid object.
    let value = unsafe { mirror::value(rt, op) }.ok()?;
    if rt.type_of(value) != rt.ty(BuiltinType::Method) {
        return None;
    }
    Gc::<BoundMethod>::downcast(value)
}

/// `PyMethod_New`: the `method` binding `func` to `self` (both borrowed; `self` non-NULL).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMethod_New(func: *mut PyObject, self_: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if self_.is_null() || func.is_null() {
        call::leave_pending(call::bad_internal_call(rt, "Objects/classobject.c:68"));
        return null_mut();
    }
    let result = (|| {
        // SAFETY: valid objects.
        let function = unsafe { mirror::value(rt, func) }?;
        // SAFETY: as above.
        let receiver = unsafe { mirror::value(rt, self_) }?;
        descr::new_bound_method(rt, function, receiver)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyMethod_Function`: `__func__` of a `method` (borrowed); NULL with `SystemError` for
/// anything else.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMethod_Function(im: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object or null.
    let Some(method) = (unsafe { bound_method(rt, im) }) else {
        rt.clear_exception();
        call::leave_pending(call::bad_internal_call(rt, "Objects/classobject.c:29"));
        return null_mut();
    };
    // SAFETY: `im` owns the pin.
    unsafe {
        mirror::borrow_in(
            rt,
            im,
            PinKey::Role(Role::MethodFunction),
            method.function(),
        )
    }
}

/// `PyMethod_Self`: `__self__` of a `method` (borrowed); NULL with `SystemError` for anything
/// else.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMethod_Self(im: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object or null.
    let Some(method) = (unsafe { bound_method(rt, im) }) else {
        rt.clear_exception();
        call::leave_pending(call::bad_internal_call(rt, "Objects/classobject.c:39"));
        return null_mut();
    };
    // SAFETY: `im` owns the pin.
    unsafe { mirror::borrow_in(rt, im, PinKey::Role(Role::MethodSelf), method.receiver()) }
}

/// The namespace of `instancemethod`.
static INSTANCEMETHOD_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(instancemethod_new)),
    MethodDef::method("__call__", NativeFn::Keywords(instancemethod_call))
        .with_doc("Call self as a function."),
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: instancemethod_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method(
        "__getattribute__",
        NativeFn::OneArg(instancemethod_getattribute),
    )
    .with_doc("Return getattr(self, name)."),
    MethodDef::method("__repr__", NativeFn::NoArgs(instancemethod_repr))
        .with_doc("Return repr(self)."),
    MethodDef::getter("__func__", instancemethod_func).as_member(),
    MethodDef::getter("__doc__", instancemethod_doc),
];

/// The `instancemethod` type (made on first use, rooted for the process).
pub(crate) fn instancemethod_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    if let Some(index) = with_registry(|registry| registry.instancemethod) {
        // SAFETY: after init; the index was returned by `add_root`.
        let root = unsafe { crate::state() }.roots[index];
        if let Some(ty) = Gc::<Type>::downcast(root) {
            return Ok(ty);
        }
    }
    let spec = StaticTypeSpec {
        name: "instancemethod",
        module: "builtins",
        doc: Some("Bind a function to a class."),
        layout: instance::layout(1),
        flags: TypeFlags::NONE,
        methods: INSTANCEMETHOD_METHODS,
    };
    let ty = typeops::new_static_type(rt, &spec, &[])?;
    let value = ty.value(rt);
    // SAFETY: after init.
    let index = unsafe { crate::add_root(value) };
    with_registry(|registry| registry.instancemethod = Some(index));
    Ok(ty)
}

/// The function an `instancemethod` wraps.
fn wrapped_function(rt: &Rt, this: Value) -> Value {
    let function = instance::field(rt, this, 0);
    if function.is_unbound() {
        Value::NONE
    } else {
        function
    }
}

/// `instancemethod(function)`.
fn instancemethod_new(
    rt: &mut Rt,
    class: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    if call::keyword_count(kwnames) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            "instancemethod() takes no keyword arguments",
        ));
    }
    if args.len() != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("instancemethod expected 1 argument, got {}", args.len()),
        ));
    }
    let function = args[0];
    if !(function.is_func() || rt.type_of(function).slot(Slot::Call).is_some()) {
        return Err(rt.raise(Exc::TypeError, "first argument must be callable"));
    }
    let Some(class) = Gc::<Type>::downcast(class) else {
        return Err(call::bad_internal_call(rt, ""));
    };
    new_instancemethod(rt, class, function)
}

/// A new `instancemethod` of `class` wrapping `function`.
fn new_instancemethod(rt: &mut Rt, class: Gc<Type>, function: Value) -> PyResult<Value> {
    let made = instance::new(rt, class)?;
    instance::set_field(rt, made, 0, function);
    Ok(made)
}

/// `instancemethod(*args, **kwargs)`: calls the function.
fn instancemethod_call(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let function = wrapped_function(rt, this);
    objects::call::call(rt, function, args, kwnames)
}

/// `instancemethod.__get__(instance, owner)`: the function on a class, else a `method`.
fn instancemethod_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let function = wrapped_function(rt, this);
    match args.first() {
        Some(&instance) if !instance.is_none() => descr::new_bound_method(rt, function, instance),
        _ => Ok(function),
    }
}

/// `instancemethod.__getattribute__(name)`: the type's attributes, then the function's.
fn instancemethod_getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    if !rt.has_type_flags(name, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "attribute name must be string, not '{}'",
                rt.type_name(name)
            ),
        ));
    }
    if let Some(found) = attrs::generic_getattr(rt, this, name)? {
        return Ok(found);
    }
    let function = wrapped_function(rt, this);
    attribute::getattr(rt, function, name)
}

/// `<instancemethod NAME at 0x…>`.
fn instancemethod_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = wrapped_function(rt, this);
    let key = rt.name(Name::DunderName);
    let name = attribute::getattr_opt(rt, function, key)?
        .and_then(call::text_of)
        .unwrap_or_else(|| "?".to_owned());
    objects::string::from_str(rt, &format!("<instancemethod {name} at {:#x}>", this.id()))
}

/// `__func__`.
#[expect(
    clippy::unnecessary_wraps,
    reason = "a getter of the objects method table returns PyResult"
)]
fn instancemethod_func(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(wrapped_function(rt, this))
}

/// `__doc__`: the function's.
fn instancemethod_doc(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = wrapped_function(rt, this);
    let key = rt.name(Name::Doc);
    attribute::getattr(rt, function, key)
}

/// `PyInstanceMethod_New`: an `instancemethod` wrapping `func` (borrowed).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInstanceMethod_New(func: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if func.is_null() {
        call::leave_pending(call::bad_internal_call(rt, ""));
        return null_mut();
    }
    let result = (|| {
        // SAFETY: a valid object.
        let function = unsafe { mirror::value(rt, func) }?;
        let class = instancemethod_type(rt)?;
        new_instancemethod(rt, class, function)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyInstanceMethod_Function`: the function of an `instancemethod` (borrowed); NULL with
/// `SystemError` for anything else.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInstanceMethod_Function(im: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let found = (|| {
        if im.is_null() {
            return None;
        }
        // SAFETY: a valid object.
        let value = unsafe { mirror::value(rt, im) }.ok()?;
        let class = instancemethod_type(rt).ok()?;
        (rt.type_of(value) == class).then_some(value)
    })();
    let Some(value) = found else {
        rt.clear_exception();
        call::leave_pending(call::bad_internal_call(rt, "Objects/classobject.c:361"));
        return null_mut();
    };
    let function = wrapped_function(rt, value);
    // SAFETY: `im` owns the pin.
    unsafe { mirror::borrow_in(rt, im, PinKey::Role(Role::MethodFunction), function) }
}

/// The Python function `op`, or `SystemError` at CPython's `location`.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn python_function(
    rt: &mut Rt,
    op: *mut PyObject,
    location: &str,
) -> PyResult<Gc<Function>> {
    if !op.is_null()
        // SAFETY: a valid object.
        && let Ok(value) = unsafe { mirror::value(rt, op) }
        && let Some(function) = Gc::<Function>::downcast(value)
    {
        return Ok(function);
    }
    rt.clear_exception();
    Err(call::bad_internal_call(rt, location))
}

/// A borrowed member of a Python function, pinned on `op`; NULL (no exception) for `None`
/// when `none_is_null`.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn function_member(
    op: *mut PyObject,
    location: &str,
    role: Role,
    none_is_null: bool,
    read: impl FnOnce(&mut Rt, Gc<Function>) -> PyResult<Value>,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Ok(function) = (unsafe { python_function(rt, op, location) }) else {
        return null_mut();
    };
    let Ok(value) = read(rt, function) else {
        return null_mut();
    };
    if none_is_null && value.is_none() {
        return null_mut();
    }
    // SAFETY: `op` owns the pin.
    unsafe { mirror::borrow_in(rt, op, PinKey::Role(role), value) }
}

/// `PyFunction_GetCode`: `__code__` (borrowed).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_GetCode(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe {
        function_member(
            op,
            "Objects/funcobject.c:385",
            Role::FuncCode,
            false,
            |rt, function| Ok(function.shown_code().value(rt)),
        )
    }
}

/// `PyFunction_GetGlobals`: `__globals__` (borrowed).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_GetGlobals(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe {
        function_member(
            op,
            "Objects/funcobject.c:395",
            Role::FuncGlobals,
            false,
            |_, function| Ok(function.globals()),
        )
    }
}

/// `PyFunction_GetModule`: `__module__` (borrowed).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_GetModule(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe {
        function_member(
            op,
            "Objects/funcobject.c:405",
            Role::FuncModule,
            false,
            |rt, function| Ok(function::field_value(rt, function, FunctionField::Module)),
        )
    }
}

/// `PyFunction_GetDefaults`: `__defaults__` (borrowed; NULL without an exception for none).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_GetDefaults(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe {
        function_member(
            op,
            "Objects/funcobject.c:415",
            Role::FuncDefaults,
            true,
            |_, function| Ok(function.defaults()),
        )
    }
}

/// `PyFunction_GetKwDefaults`: `__kwdefaults__` (borrowed; NULL without an exception for
/// none).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_GetKwDefaults(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe {
        function_member(
            op,
            "Objects/funcobject.c:464",
            Role::FuncKwDefaults,
            true,
            |_, function| Ok(function.kwdefaults()),
        )
    }
}

/// `PyFunction_GetClosure`: `__closure__` (borrowed; NULL without an exception for none).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_GetClosure(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe {
        function_member(
            op,
            "Objects/funcobject.c:503",
            Role::FuncClosure,
            true,
            |_, function| Ok(function.closure()),
        )
    }
}

/// `PyFunction_GetAnnotations`: `__annotations__` (borrowed; computed on first use).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_GetAnnotations(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe {
        function_member(
            op,
            "Objects/funcobject.c:589",
            Role::FuncAnnotations,
            true,
            |rt, function| {
                let value = function.value(rt);
                let key = rt.name(Name::Annotations);
                attribute::getattr(rt, value, key)
            },
        )
    }
}

/// Stores a value member of a Python function after `check` accepted `value` (NULL and
/// `None` store `None`).
///
/// # Safety
/// After init; `op` and `value` are null or valid objects.
unsafe fn set_function_member(
    op: *mut PyObject,
    value: *mut PyObject,
    location: &str,
    field: FunctionField,
    check: impl FnOnce(&mut Rt, Value) -> PyResult<()>,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let rt = &mut vm.rt;
    // SAFETY: forwarded caller contract.
    let Ok(function) = (unsafe { python_function(rt, op, location) }) else {
        return -1;
    };
    let stored = if value.is_null() {
        Value::NONE
    } else {
        // SAFETY: a valid object.
        match unsafe { mirror::value(rt, value) } {
            Ok(stored) => stored,
            Err(_) => return -1,
        }
    };
    if !stored.is_none() && check(rt, stored).is_err() {
        return -1;
    }
    let event = match field {
        FunctionField::Defaults => Some(FunctionEvent::ModifyDefaults),
        FunctionField::KwDefaults => Some(FunctionEvent::ModifyKwDefaults),
        _ => None,
    };
    if let Some(event) = event {
        let shown = if stored.is_none() {
            Value::UNBOUND
        } else {
            stored
        };
        function::notify(vm, event, function, shown);
    }
    if function::set_field(vm, function, field, stored).is_err() {
        return -1;
    }
    0
}

/// `PyFunction_SetDefaults`: `__defaults__ = defaults` (a tuple, `None` or NULL).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_SetDefaults(
    op: *mut PyObject,
    defaults: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    unsafe {
        set_function_member(
            op,
            defaults,
            "Objects/funcobject.c:425",
            FunctionField::Defaults,
            |rt, value| {
                if Gc::<Tuple>::downcast(value).is_some() {
                    Ok(())
                } else {
                    Err(rt.raise(Exc::SystemError, "non-tuple default args"))
                }
            },
        )
    }
}

/// `PyFunction_SetKwDefaults`: `__kwdefaults__ = defaults` (a dict, `None` or NULL).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_SetKwDefaults(
    op: *mut PyObject,
    defaults: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    unsafe {
        set_function_member(
            op,
            defaults,
            "Objects/funcobject.c:474",
            FunctionField::KwDefaults,
            |rt, value| {
                if Gc::<Dict>::downcast(value).is_some() {
                    Ok(())
                } else {
                    Err(rt.raise(Exc::SystemError, "non-dict keyword only default args"))
                }
            },
        )
    }
}

/// `PyFunction_SetClosure`: `__closure__ = closure` (a tuple, `None` or NULL).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_SetClosure(op: *mut PyObject, closure: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    unsafe {
        set_function_member(
            op,
            closure,
            "Objects/funcobject.c:513",
            FunctionField::Closure,
            |rt, value| {
                if Gc::<Tuple>::downcast(value).is_some() {
                    Ok(())
                } else {
                    Err(rt.raise(
                        Exc::SystemError,
                        format!("expected tuple for closure, got '{}'", rt.type_name(value)),
                    ))
                }
            },
        )
    }
}

/// `PyFunction_SetAnnotations`: `__annotations__ = annotations` (a dict, `None` or NULL).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_SetAnnotations(
    op: *mut PyObject,
    annotations: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    unsafe {
        set_function_member(
            op,
            annotations,
            "Objects/funcobject.c:599",
            FunctionField::Annotations,
            |rt, value| {
                if Gc::<Dict>::downcast(value).is_some() {
                    Ok(())
                } else {
                    Err(rt.raise(Exc::SystemError, "non-dict annotations"))
                }
            },
        )
    }
}

/// The callee of a vectorcall trampoline: `self` is `(function, vectorcall address)`, the
/// arguments are the trampoline's packed `args` and `kwargs`.
static C_VECTORCALL: MethodDef = MethodDef::method(
    "vectorcall",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: run_c_vectorcall,
    },
);

/// Calls the C vectorcall a function was given, as CPython calls `func->vectorcall`.
fn run_c_vectorcall(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let parts = Gc::<Tuple>::exact(this).expect("the trampoline callee's receiver");
    let function = objects::tuple::item(parts, 0);
    let address = int::to_i64(objects::tuple::item(parts, 1)).expect("a vectorcall address");
    // SAFETY: the address was stored from a non-null `vectorcallfunc` by
    // `PyFunction_SetVectorcall`.
    let entry = unsafe {
        transmute::<
            usize,
            unsafe extern "C" fn(
                *mut PyObject,
                *const *mut PyObject,
                usize,
                *mut PyObject,
            ) -> *mut PyObject,
        >(address as usize)
    };
    // SAFETY: after init (the trampoline exists only once the C API made it).
    let callable = unsafe { mirror::try_new_ref(rt, function) }?;
    let made = (|| {
        // SAFETY: as above.
        let positional = unsafe { mirror::try_new_ref(rt, args[0]) }?;
        let empty =
            Gc::<Dict>::downcast(args[1]).is_none_or(|kwargs| objects::dict::len(kwargs) == 0);
        let kwargs = if empty {
            null_mut()
        } else {
            // SAFETY: as above.
            match unsafe { mirror::try_new_ref(rt, args[1]) } {
                Ok(kwargs) => kwargs,
                Err(raised) => {
                    // SAFETY: the reference made above.
                    unsafe { refcnt::decref(positional) };
                    return Err(raised);
                }
            }
        };
        Ok((positional, kwargs))
    })();
    let (positional, kwargs) = match made {
        Ok(made) => made,
        Err(raised) => {
            // SAFETY: the reference made above.
            unsafe { refcnt::decref(callable) };
            return Err(raised);
        }
    };
    // SAFETY: valid objects; the C entry follows the vectorcall protocol.
    unsafe {
        let raw = call::native_tuple_dict(rt, entry, callable, positional, kwargs);
        let raw = call::check_callable_result(rt, callable, raw);
        refcnt::decref(positional);
        refcnt::xdecref(kwargs);
        refcnt::decref(callable);
        mirror::from_result(rt, raw)
    }
}

/// The C vectorcall `PyFunction_SetVectorcall` gave the function `value`, if any.
pub(crate) fn function_vectorcall(value: Value) -> Option<vectorcallfunc> {
    let trampoline = Gc::<Function>::downcast(value)?.trampoline()?;
    let callee = trampoline.consts().iter().find_map(|&constant| {
        let def = descr::native_def(constant)?;
        core::ptr::eq(def, &raw const C_VECTORCALL).then_some(constant)
    })?;
    let receiver = Gc::<NativeFunction>::downcast(callee)?.bound();
    let parts = Gc::<Tuple>::exact(receiver)?;
    let address = int::to_i64(objects::tuple::item(parts, 1))?;
    // SAFETY: stored from a non-null `vectorcallfunc` by `PyFunction_SetVectorcall`.
    Some(unsafe { transmute::<usize, vectorcallfunc>(address as usize) })
}

/// `PyFunction_SetVectorcall`: calls of `func` go through `vectorcall` (ADR 0059).
///
/// The function runs a trampoline that packs its arguments and calls the C entry, while
/// `__code__` keeps showing its code. Giving back the entry `PyVectorcall_Function` reported
/// for a plain function restores interpretation.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_SetVectorcall(func: *mut PyObject, vectorcall: vectorcallfunc) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: forwarded caller contract.
    let Ok(function) = (unsafe { python_function(&mut vm.rt, func, "Objects/funcobject.c") })
    else {
        vm.rt.clear_exception();
        return;
    };
    let restore = vectorcall.is_none_or(|entry| {
        std::ptr::fn_addr_eq(
            entry,
            call::x2_vectorcall as unsafe extern "C" fn(_, _, _, _) -> _,
        )
    });
    if restore {
        // Restoring stores nothing a function has no word for: it cannot fail.
        let _ = function::redirect(vm, function, None);
        return;
    }
    let address = vectorcall.map_or(0, |entry| entry as usize);
    let made = (|| {
        let rt = &mut vm.rt;
        let address = int::from_i64(rt, address as i64)?;
        let receiver = objects::tuple::from_slice(rt, &[function.value(rt), address])?;
        let callee = descr::new_native_function(rt, &C_VECTORCALL, receiver)?;
        let shown = function.shown_code();
        // Restoring the Python entry later must not leave an active frame unlinked.
        vm::code::prepare(vm, shown)?;
        let trampoline = vm::code::new_vectorcall_trampoline(vm, shown, callee)?;
        function::redirect(vm, function, Some(trampoline))
    })();
    if made.is_err() {
        vm.rt.report_pending_unraisable(
            Value::NONE,
            "Exception ignored in PyFunction_SetVectorcall",
        );
    }
}

/// `PyFunction_New`: a function for `code` with `globals` (`__qualname__` from the code).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_New(
    code: *mut PyObject,
    globals: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe { PyFunction_NewWithQualName(code, globals, null_mut()) }
}

/// `PyFunction_NewWithQualName`: a function for `code` with `globals` and `qualname` (NULL:
/// the code's); `__module__` is `globals['__name__']`, builtins come from
/// `globals['__builtins__']` or the interpreter's.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_NewWithQualName(
    code: *mut PyObject,
    globals: *mut PyObject,
    qualname: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        let rt = &mut vm.rt;
        if code.is_null() || globals.is_null() {
            return Err(call::bad_internal_call(rt, ""));
        }
        // SAFETY: valid objects.
        let code_value = unsafe { mirror::value(rt, code) }?;
        // SAFETY: as above.
        let globals_value = unsafe { mirror::value(rt, globals) }?;
        let (Some(code), Some(namespace)) = (
            Gc::<Code>::downcast(code_value),
            Gc::<Dict>::downcast(globals_value),
        ) else {
            return Err(call::bad_internal_call(rt, ""));
        };
        let qualname = if qualname.is_null() {
            None
        } else {
            // SAFETY: a valid object.
            Some(unsafe { mirror::value(rt, qualname) }?)
        };
        let key = intern::intern_static(rt, "__builtins__")?;
        let builtins = match objects::dict::lookup(rt, namespace, key)? {
            Some(found) => match Gc::<Module>::downcast(found) {
                Some(module_object) => module::namespace(module_object).value(rt),
                None => found,
            },
            None => vm.builtins(),
        };
        let made = function::new(vm, code, globals_value, builtins)?;
        if let Some(qualname) = qualname.filter(|qualname| !qualname.is_none()) {
            function::set_field(vm, made, FunctionField::QualName, qualname)?;
        }
        Ok(made.value(&vm.rt))
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyFunction_AddWatcher`: registers a function watcher; its id, or -1 with `RuntimeError`
/// when all eight are taken. x2 does not report function events (ADR 0059).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_AddWatcher(
    callback: Option<unsafe extern "C" fn(c_int, *mut PyObject, *mut PyObject) -> c_int>,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let address = callback.map_or(0, |callback| callback as usize);
    let slot = with_registry(|registry| {
        let free = registry.watchers.iter().position(|&watcher| watcher == 0)?;
        registry.watchers[free] = address.max(1);
        Some(free)
    });
    if let Some(slot) = slot {
        // SAFETY: exported-function contract.
        let vm = unsafe { crate::vm() };
        if vm.function_watch_hook().is_none() {
            watch_existing_functions(&mut vm.rt);
            vm.set_function_watch_hook(Some(function_watch_hook));
        }
        slot as c_int
    } else {
        call::leave_pending(rt.raise(Exc::RuntimeError, "no more func watcher IDs available"));
        -1
    }
}

/// `PyFunction_ClearWatcher`: unregisters watcher `watcher_id`; 0, or -1 with `ValueError`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFunction_ClearWatcher(watcher_id: c_int) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let Some(slot) = usize::try_from(watcher_id).ok().filter(|&slot| slot < 8) else {
        call::leave_pending(rt.raise(
            Exc::ValueError,
            format!("invalid func watcher ID {watcher_id}"),
        ));
        return -1;
    };
    let cleared =
        with_registry(|registry| core::mem::replace(&mut registry.watchers[slot], 0) != 0);
    if !cleared {
        call::leave_pending(rt.raise(
            Exc::ValueError,
            format!("no func watcher set for ID {watcher_id}"),
        ));
        return -1;
    }
    if with_registry(|registry| registry.watchers.iter().all(|&watcher| watcher == 0)) {
        // SAFETY: exported-function contract.
        unsafe { crate::vm() }.set_function_watch_hook(None);
    }
    0
}

/// Registers every live function for finalization, so the watchers hear of its destruction
/// (CPython reports `DESTROY` for any function freed while a watcher is active).
fn watch_existing_functions(rt: &mut Rt) {
    let mut functions = Vec::new();
    rt.heap().visit_objects(|object| {
        // SAFETY: heap visitors yield allocated objects, whose headers are initialised.
        if unsafe { object.as_ref() }.kind() == abi::ObjKind::Function {
            // SAFETY: as above; nothing runs Python during the visit.
            functions.push(unsafe { rt.box_object(object) });
        }
    });
    for value in functions {
        rt.register_finalizer(value);
    }
}

/// CPython's names of the function events, for the unraisable message.
const fn function_event_name(event: FunctionEvent) -> &'static str {
    match event {
        FunctionEvent::Create => "PyFunction_EVENT_CREATE",
        FunctionEvent::Destroy => "PyFunction_EVENT_DESTROY",
        FunctionEvent::ModifyCode => "PyFunction_EVENT_MODIFY_CODE",
        FunctionEvent::ModifyDefaults => "PyFunction_EVENT_MODIFY_DEFAULTS",
        FunctionEvent::ModifyKwDefaults => "PyFunction_EVENT_MODIFY_KWDEFAULTS",
        FunctionEvent::ModifyQualname => "PyFunction_EVENT_MODIFY_QUALNAME",
    }
}

/// The function-watcher dispatcher (CPython's `notify_func_watchers`): calls each registered
/// callback in id order; a failing one is reported as unraisable and the others still run.
/// A new function is registered for finalization so its `DESTROY` is reported.
fn function_watch_hook(
    vm: &mut VmThread,
    event: FunctionEvent,
    function: Gc<Function>,
    new_value: Value,
) {
    if event == FunctionEvent::Create {
        let value = function.value(&vm.rt);
        vm.rt.register_finalizer(value);
    }
    let watchers = with_registry(|registry| registry.watchers);
    let rt = &mut vm.rt;
    let saved = rt.is_pending().then(|| rt.take_exception());
    for address in watchers {
        if address <= 1 {
            continue;
        }
        // SAFETY: the address was stored from a callback by `PyFunction_AddWatcher`.
        let callback = unsafe {
            transmute::<usize, unsafe extern "C" fn(c_int, *mut PyObject, *mut PyObject) -> c_int>(
                address,
            )
        };
        let function_value = function.value(rt);
        // SAFETY: after init, on the interpreter thread.
        let Ok(function_op) = (unsafe { mirror::try_new_ref(rt, function_value) }) else {
            rt.report_pending_unraisable(Value::NONE, "Exception ignored in a function watcher");
            continue;
        };
        let value_op = if new_value.is_unbound() {
            null_mut()
        } else {
            // SAFETY: as above.
            let Ok(op) = (unsafe { mirror::try_new_ref(rt, new_value) }) else {
                // SAFETY: the reference made above.
                unsafe { refcnt::xdecref(function_op) };
                rt.report_pending_unraisable(
                    Value::NONE,
                    "Exception ignored in a function watcher",
                );
                continue;
            };
            op
        };
        let scope = CallScope::enter(rt);
        // SAFETY: a registered callback with valid (or NULL) arguments; the scope publishes
        // the runtime for the exported functions it calls.
        let rc = unsafe { callback(event as c_int, function_op, value_op) };
        drop(scope);
        if rc < 0 {
            let qualname = function.field(FunctionField::QualName);
            let qualname =
                Gc::<Str>::downcast(qualname).map_or_else(String::new, |name| (*name).to_string());
            let message = format!(
                "Exception ignored in {} watcher callback for function {qualname} at {function_op:p}",
                function_event_name(event)
            );
            rt.report_pending_unraisable(Value::NONE, &message);
        }
        // SAFETY: the references made for the call.
        unsafe {
            refcnt::xdecref(function_op);
            refcnt::xdecref(value_op);
        }
    }
    if let Some(saved) = saved {
        let _ = rt.raise_value(saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_layouts_share_the_definition_slot() {
        assert_eq!(core::mem::offset_of!(PyMethodDescrObject, d_method), 40);
        assert_eq!(core::mem::offset_of!(PyMemberDescrObject, d_member), 40);
        assert_eq!(core::mem::offset_of!(PyGetSetDescrObject, d_getset), 40);
        assert_eq!(core::mem::offset_of!(PyWrapperDescrObject, d_base), 40);
        assert_eq!(DESCR_SIZE, 56);
    }
}
