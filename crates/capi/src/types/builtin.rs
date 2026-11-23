//! The statically allocated `PyTypeObject`s of the builtin and runtime types.
//!
//! They cover the builtin types (`PyLong_Type`, `PyBaseObject_Type`, …), the exception classes
//! behind W7's `PyExc_*` pointers, and the exported statics of runtime types that are not x2
//! builtins (`PyEnum_Type`, `Py_GenericAliasType`, …).
//!
//! Sizes, offsets and flags are CPython 3.15.2's (probed on the oracle), so C subtypes of
//! builtins lay out their fields as on CPython. [`bind_all`] binds every static to its x2
//! type at init; [`finish`] fills `tp_bases`/`tp_mro`/`tp_dict` once the container kinds exist
//! and binds the non-builtin statics.

use core::ffi::{CStr, c_int, c_ulong, c_void};
use core::ptr::{self, NonNull, null_mut};
use std::ffi::CString;

use abi::Value;
use objects::{BuiltinType, Gc, PyResult, Rt, Type, attribute, string};
use vm::VmThread;

use super::{Origin, Suites, attach_record, point_suites, record, slots_rev};
use crate::ffi::{
    _Py_STATIC_IMMORTAL_INITIAL_REFCNT, Py_TPFLAGS_HAVE_GC, Py_TPFLAGS_HAVE_VECTORCALL,
    Py_TPFLAGS_HEAPTYPE, Py_TPFLAGS_INLINE_VALUES, Py_TPFLAGS_IS_ABSTRACT, Py_TPFLAGS_ITEMS_AT_END,
    Py_TPFLAGS_MANAGED_DICT, Py_TPFLAGS_MANAGED_WEAKREF, Py_TPFLAGS_READY,
    Py_TPFLAGS_VALID_VERSION_TAG, Py_hash_t, Py_ssize_t, PyObject, PyTypeObject, PyVarObject,
    visitproc,
};
use crate::mirror::MirrorFlags;

unsafe extern "C" {
    /// `PyType_GenericAlloc` (W2).
    pub(crate) fn PyType_GenericAlloc(tp: *mut PyTypeObject, nitems: Py_ssize_t) -> *mut PyObject;
    /// `PyObject_Free` (W2).
    pub(crate) fn PyObject_Free(block: *mut c_void);
    /// `PyObject_GC_Del` (W2).
    pub(crate) fn PyObject_GC_Del(block: *mut c_void);
    /// `PyObject_HashNotImplemented` (W9).
    pub(crate) fn PyObject_HashNotImplemented(op: *mut PyObject) -> Py_hash_t;
}

/// The initial value of a static `PyTypeObject` another area defines and then binds with
/// [`adopt_static`]: immortal static header, everything else empty.
pub(crate) const STATIC_TYPE_INIT: PyTypeObject = PyTypeObject {
    ob_base: PyVarObject {
        ob_base: PyObject {
            ob_refcnt: _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
            ob_type: null_mut(),
        },
        ob_size: 0,
    },
    ..PyTypeObject::ZERO
};

/// CPython 3.15.2's layout facts of a static type.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Facts {
    /// `tp_basicsize`.
    pub(crate) basic: Py_ssize_t,
    /// `tp_itemsize`.
    pub(crate) item: Py_ssize_t,
    /// `tp_flags` as the oracle reports them.
    pub(crate) flags: c_ulong,
    /// `tp_weaklistoffset`.
    pub(crate) weaklist: Py_ssize_t,
    /// `tp_dictoffset`.
    pub(crate) dict: Py_ssize_t,
    /// `tp_vectorcall_offset`.
    pub(crate) vectorcall: Py_ssize_t,
}

/// Shorthand for a [`Facts`] row.
const fn f(
    basic: Py_ssize_t,
    item: Py_ssize_t,
    flags: c_ulong,
    weaklist: Py_ssize_t,
    dict: Py_ssize_t,
    vectorcall: Py_ssize_t,
) -> Facts {
    Facts {
        basic,
        item,
        flags,
        weaklist,
        dict,
        vectorcall,
    }
}

/// Flags of the plain builtin exception classes.
const EXC_FLAGS: c_ulong = 0x4000_5502;

/// The oracle's facts of a builtin type.
const fn facts(builtin: BuiltinType) -> Facts {
    use BuiltinType as B;
    match builtin {
        B::Object => f(16, 0, 0x1502, 0, 0, 0),
        B::Type => f(944, 40, 0x8080_5d02, 368, 264, 400),
        B::Int => f(24, 4, 0x0140_1502, 0, 0, 0),
        B::Bool => f(24, 4, 0x0140_1102, 0, 0, 0),
        B::Float => f(24, 0, 0x0040_1502, 0, 0, 0),
        B::Complex => f(32, 0, 0x1502, 0, 0, 0),
        B::Str => f(64, 0, 0x1040_1502, 0, 0, 0),
        B::Bytes => f(33, 1, 0x0840_1502, 0, 0, 0),
        B::ByteArray => f(64, 0, 0x0040_1502, 0, 0, 0),
        B::MemoryView => f(144, 8, 0x5122, 136, 0, 0),
        B::List => f(40, 0, 0x0240_5522, 0, 0, 0),
        B::Tuple => f(32, 8, 0x0440_5522, 0, 0, 0),
        B::Dict => f(48, 0, 0x2040_5542, 0, 0, 0),
        B::Set | B::FrozenSet => f(200, 0, 0x0040_5502, 192, 0, 0),
        B::FrozenDict => f(56, 0, 0x0040_5542, 0, 0, 0),
        B::Range => f(48, 0, 0x1122, 0, 0, 0),
        B::Slice => f(40, 0, 0x5102, 0, 0, 0),
        B::NoneType | B::NotImplementedType | B::Ellipsis | B::UndefinedType => {
            f(16, 0, 0x1102, 0, 0, 0)
        }
        B::Function => f(152, 0, 0x0002_5902, 96, 88, 136),
        B::BuiltinFunction => f(56, 0, 0x5982, 40, 0, 48),
        B::Method => f(48, 0, 0x5902, 32, 0, 40),
        B::MethodDescriptor => f(56, 0, 0x0002_5982, 0, 0, 48),
        B::ClassMethodDescriptor => f(56, 0, 0x5182, 0, 0, 0),
        B::WrapperDescriptor => f(56, 0, 0x0002_5182, 0, 0, 0),
        B::MethodWrapper => f(32, 0, 0x5182, 0, 0, 0),
        B::GetSetDescriptor | B::MemberDescriptor => f(48, 0, 0x5182, 0, 0, 0),
        B::ClassMethod | B::StaticMethod => f(32, 0, 0x5502, 0, 24, 0),
        B::Property => f(64, 0, 0x5502, 0, 0, 0),
        B::Super => f(40, 0, 0x5502, 0, 0, 0),
        B::Cell => f(24, 0, 0x5102, 0, 0, 0),
        B::Code => f(208, 2, 0x1102, 144, 0, 0),
        B::Module => f(104, 0, 0x5502, 32, 16, 0),
        B::MappingProxy => f(24, 0, 0x5142, 0, 0, 0),
        B::ListIterator
        | B::ListReverseIterator
        | B::TupleIterator
        | B::StrAsciiIterator
        | B::StrIterator
        | B::BytesIterator
        | B::ByteArrayIterator
        | B::SeqIterator
        | B::CallableIterator => f(32, 0, 0x5182, 0, 0, 0),
        B::RangeIterator | B::LongRangeIterator => f(40, 0, 0x1182, 0, 0, 0),
        B::DictKeys | B::DictValues | B::DictItems => f(24, 0, 0x5182, 0, 0, 0),
        B::DictKeyIterator
        | B::DictValueIterator
        | B::DictItemIterator
        | B::DictReverseKeyIterator
        | B::DictReverseValueIterator
        | B::DictReverseItemIterator => f(56, 0, 0x5182, 0, 0, 0),
        B::SetIterator => f(48, 0, 0x5182, 0, 0, 0),
        B::Generator | B::Coroutine | B::AsyncGenerator => f(152, 8, 0x5182, 16, 0, 0),
        B::NameError | B::StopIteration | B::SystemExit | B::UnboundLocalError => {
            f(80, 0, EXC_FLAGS, 0, 16, 0)
        }
        B::AttributeError => f(88, 0, EXC_FLAGS, 0, 16, 0),
        B::BaseExceptionGroup | B::ExceptionGroup => f(96, 0, EXC_FLAGS, 0, 16, 0),
        B::SyntaxError | B::IndentationError | B::TabError | B::IncompleteInputError => {
            f(144, 0, EXC_FLAGS, 0, 16, 0)
        }
        B::ImportError | B::ImportCycleError | B::ModuleNotFoundError => {
            f(104, 0, EXC_FLAGS, 0, 16, 0)
        }
        B::OSError
        | B::BlockingIOError
        | B::ChildProcessError
        | B::ConnectionError
        | B::BrokenPipeError
        | B::ConnectionAbortedError
        | B::ConnectionRefusedError
        | B::ConnectionResetError
        | B::FileExistsError
        | B::FileNotFoundError
        | B::InterruptedError
        | B::IsADirectoryError
        | B::NotADirectoryError
        | B::PermissionError
        | B::ProcessLookupError
        | B::TimeoutError
        | B::UnicodeDecodeError
        | B::UnicodeEncodeError
        | B::UnicodeTranslateError => f(112, 0, EXC_FLAGS, 0, 16, 0),
        _ => f(72, 0, EXC_FLAGS, 0, 16, 0),
    }
}

/// True for builtin types whose mirrors hold a vectorcall pointer at `tp_vectorcall_offset`
/// (types, C functions, method descriptors); `Py_TPFLAGS_HAVE_VECTORCALL` is dropped for the
/// others, whose mirrors are smaller than CPython's structs.
const fn keeps_vectorcall(builtin: Option<BuiltinType>) -> bool {
    matches!(
        builtin,
        Some(BuiltinType::Type | BuiltinType::BuiltinFunction | BuiltinType::MethodDescriptor)
    )
}

/// The oracle's flags reduced to what the bridge supports (contract §8): no version-tag,
/// items-at-end, inline-values, managed or heap bits; ready.
const fn static_flags(oracle: c_ulong, builtin: Option<BuiltinType>) -> c_ulong {
    let mut flags = oracle
        & !(Py_TPFLAGS_VALID_VERSION_TAG
            | Py_TPFLAGS_ITEMS_AT_END
            | Py_TPFLAGS_INLINE_VALUES
            | Py_TPFLAGS_HEAPTYPE
            | Py_TPFLAGS_MANAGED_DICT
            | Py_TPFLAGS_MANAGED_WEAKREF
            | Py_TPFLAGS_IS_ABSTRACT);
    if !keeps_vectorcall(builtin) {
        flags &= !Py_TPFLAGS_HAVE_VECTORCALL;
    }
    flags | Py_TPFLAGS_READY
}

macro_rules! exported_types {
    ($($symbol:ident = $builtin:ident,)*) => {
        $(
            #[doc = concat!("`", stringify!($symbol), "`: the static type object of `BuiltinType::", stringify!($builtin), "`.")]
            #[unsafe(no_mangle)]
            pub static mut $symbol: PyTypeObject = STATIC_TYPE_INIT;
        )*

        /// The exported static of `builtin`, if CPython exports one.
        fn exported(builtin: BuiltinType) -> Option<*mut PyTypeObject> {
            match builtin {
                $(BuiltinType::$builtin => Some(&raw mut $symbol),)*
                _ => None,
            }
        }
    };
}

exported_types! {
    PyBaseObject_Type = Object,
    PyType_Type = Type,
    PyLong_Type = Int,
    PyBool_Type = Bool,
    PyFloat_Type = Float,
    PyComplex_Type = Complex,
    PyUnicode_Type = Str,
    PyBytes_Type = Bytes,
    PyByteArray_Type = ByteArray,
    PyMemoryView_Type = MemoryView,
    PyList_Type = List,
    PyTuple_Type = Tuple,
    PyDict_Type = Dict,
    PySet_Type = Set,
    PyFrozenSet_Type = FrozenSet,
    PyFrozenDict_Type = FrozenDict,
    PyRange_Type = Range,
    PySlice_Type = Slice,
    _PyNone_Type = NoneType,
    _PyNotImplemented_Type = NotImplementedType,
    PyEllipsis_Type = Ellipsis,
    PyFunction_Type = Function,
    PyCFunction_Type = BuiltinFunction,
    PyMethod_Type = Method,
    PyMethodDescr_Type = MethodDescriptor,
    PyClassMethodDescr_Type = ClassMethodDescriptor,
    PyWrapperDescr_Type = WrapperDescriptor,
    PyGetSetDescr_Type = GetSetDescriptor,
    PyMemberDescr_Type = MemberDescriptor,
    PyClassMethod_Type = ClassMethod,
    PyStaticMethod_Type = StaticMethod,
    PyProperty_Type = Property,
    PySuper_Type = Super,
    PyCell_Type = Cell,
    PyCode_Type = Code,
    PyModule_Type = Module,
    PyDictProxy_Type = MappingProxy,
    PyListIter_Type = ListIterator,
    PyListRevIter_Type = ListReverseIterator,
    PyTupleIter_Type = TupleIterator,
    PyUnicodeIter_Type = StrIterator,
    PyBytesIter_Type = BytesIterator,
    PyByteArrayIter_Type = ByteArrayIterator,
    PySeqIter_Type = SeqIterator,
    PyCallIter_Type = CallableIterator,
    PyRangeIter_Type = RangeIterator,
    PyLongRangeIter_Type = LongRangeIterator,
    PyDictKeys_Type = DictKeys,
    PyDictValues_Type = DictValues,
    PyDictItems_Type = DictItems,
    PyDictIterKey_Type = DictKeyIterator,
    PyDictIterValue_Type = DictValueIterator,
    PyDictIterItem_Type = DictItemIterator,
    PyDictRevIterKey_Type = DictReverseKeyIterator,
    PyDictRevIterValue_Type = DictReverseValueIterator,
    PyDictRevIterItem_Type = DictReverseItemIterator,
    PySetIter_Type = SetIterator,
    PyGen_Type = Generator,
    PyCoro_Type = Coroutine,
    PyAsyncGen_Type = AsyncGenerator,
}

/// The statics of the builtin types CPython does not export (exception classes,
/// `str_ascii_iterator`, `method-wrapper`), indexed by `BuiltinType`.
static mut UNEXPORTED: [PyTypeObject; BuiltinType::COUNT] =
    [const { STATIC_TYPE_INIT }; BuiltinType::COUNT];

/// The static type object of `builtin`.
pub(crate) fn static_type(builtin: BuiltinType) -> *mut PyTypeObject {
    exported(builtin).unwrap_or_else(|| {
        (&raw mut UNEXPORTED)
            .cast::<PyTypeObject>()
            .wrapping_add(builtin as usize)
    })
}

/// `&PyBaseObject_Type`.
pub(crate) fn object_type() -> *mut PyTypeObject {
    &raw mut PyBaseObject_Type
}

/// `&PyType_Type`.
pub(crate) fn type_type() -> *mut PyTypeObject {
    &raw mut PyType_Type
}

macro_rules! extra_types {
    ($($symbol:ident,)*) => {
        $(
            #[doc = concat!("`", stringify!($symbol), "`: an exported static type object bound to the runtime type of the same name (or a C-only type).")]
            #[unsafe(no_mangle)]
            pub static mut $symbol: PyTypeObject = STATIC_TYPE_INIT;
        )*
    };
}

extra_types! {
    PyCMethod_Type,
    PyFrame_Type,
    PyTraceBack_Type,
    PyEnum_Type,
    PyFilter_Type,
    PyMap_Type,
    PyZip_Type,
    PyReversed_Type,
    Py_GenericAliasType,
    _PyUnion_Type,
    PyLazyImport_Type,
    PySentinel_Type,
    _PyWeakref_RefType,
    _PyWeakref_ProxyType,
    _PyWeakref_CallableProxyType,
    PyInstanceMethod_Type,
    PyStdPrinter_Type,
    PyPickleBuffer_Type,
    PyFrameLocalsProxy_Type,
    _PyAsyncGenASend_Type,
    PyODict_Type,
    PyODictIter_Type,
    PyODictKeys_Type,
    PyODictValues_Type,
    PyODictItems_Type,
}

/// How an extra static finds its x2 type.
#[derive(Clone, Copy, Debug)]
enum Resolve {
    /// An attribute of an importable module.
    Attr(&'static str, &'static str),
    /// A type another C API area creates.
    Area(fn(&mut Rt) -> PyResult<Gc<Type>>),
    /// No x2 counterpart: readied as a C type of its own over `base`.
    Standalone(Option<BuiltinType>),
}

/// One exported static of a runtime type that is not an x2 builtin.
struct Extra {
    /// The static.
    symbol: fn() -> *mut PyTypeObject,
    /// CPython's `tp_name`.
    name: &'static CStr,
    /// CPython's layout facts.
    facts: Facts,
    /// Where its x2 type comes from.
    resolve: Resolve,
}

/// Shorthand for an [`Extra`] row.
const fn extra(
    symbol: fn() -> *mut PyTypeObject,
    name: &'static CStr,
    facts: Facts,
    resolve: Resolve,
) -> Extra {
    Extra {
        symbol,
        name,
        facts,
        resolve,
    }
}

/// Every extra static, with CPython 3.15.2's facts.
static EXTRAS: &[Extra] = &[
    extra(
        || &raw mut PyCMethod_Type,
        c"builtin_method",
        f(64, 0, 0x5902, 40, 0, 48),
        Resolve::Standalone(Some(BuiltinType::BuiltinFunction)),
    ),
    extra(
        || &raw mut PyFrame_Type,
        c"frame",
        f(152, 8, 0x5182, 0, 0, 0),
        Resolve::Attr("_types", "FrameType"),
    ),
    extra(
        || &raw mut PyTraceBack_Type,
        c"traceback",
        f(40, 0, 0x5102, 0, 0, 0),
        Resolve::Attr("_types", "TracebackType"),
    ),
    extra(
        || &raw mut PyEnum_Type,
        c"enumerate",
        f(56, 0, 0x5502, 0, 0, 0),
        Resolve::Attr("builtins", "enumerate"),
    ),
    extra(
        || &raw mut PyFilter_Type,
        c"filter",
        f(32, 0, 0x5502, 0, 0, 0),
        Resolve::Attr("builtins", "filter"),
    ),
    extra(
        || &raw mut PyMap_Type,
        c"map",
        f(40, 0, 0x5502, 0, 0, 0),
        Resolve::Attr("builtins", "map"),
    ),
    extra(
        || &raw mut PyZip_Type,
        c"zip",
        f(48, 0, 0x5502, 0, 0, 0),
        Resolve::Attr("builtins", "zip"),
    ),
    extra(
        || &raw mut PyReversed_Type,
        c"reversed",
        f(32, 0, 0x5502, 0, 0, 0),
        Resolve::Attr("builtins", "reversed"),
    ),
    extra(
        || &raw mut Py_GenericAliasType,
        c"types.GenericAlias",
        f(64, 0, 0x5d02, 40, 0, 56),
        Resolve::Attr("_types", "GenericAlias"),
    ),
    extra(
        || &raw mut _PyUnion_Type,
        c"typing.Union",
        f(56, 0, 0x5182, 48, 0, 0),
        Resolve::Attr("_types", "UnionType"),
    ),
    extra(
        || &raw mut PyLazyImport_Type,
        c"lazy_import",
        f(56, 0, 0x5182, 0, 0, 0),
        Resolve::Attr("_types", "LazyImportType"),
    ),
    extra(
        || &raw mut PySentinel_Type,
        c"sentinel",
        f(40, 0, 0x5102, 0, 0, 0),
        Resolve::Attr("builtins", "sentinel"),
    ),
    extra(
        || &raw mut _PyWeakref_RefType,
        c"weakref.ReferenceType",
        f(64, 0, 0x5d02, 0, 0, 56),
        Resolve::Attr("_weakref", "ref"),
    ),
    extra(
        || &raw mut _PyWeakref_ProxyType,
        c"weakref.ProxyType",
        f(64, 0, 0x5182, 0, 0, 0),
        Resolve::Attr("_weakref", "ProxyType"),
    ),
    extra(
        || &raw mut _PyWeakref_CallableProxyType,
        c"weakref.CallableProxyType",
        f(64, 0, 0x5182, 0, 0, 0),
        Resolve::Attr("_weakref", "CallableProxyType"),
    ),
    extra(
        || &raw mut PyInstanceMethod_Type,
        c"instancemethod",
        f(24, 0, 0x5102, 0, 0, 0),
        Resolve::Area(crate::descr::instancemethod_type),
    ),
    extra(
        || &raw mut crate::module::PyModuleDef_Type,
        c"moduledef",
        f(104, 0, 0x1182, 0, 0, 0),
        Resolve::Standalone(None),
    ),
    extra(
        || &raw mut PyStdPrinter_Type,
        c"stderrprinter",
        f(24, 0, 0x1182, 0, 0, 0),
        Resolve::Standalone(None),
    ),
    extra(
        || &raw mut PyPickleBuffer_Type,
        c"pickle.PickleBuffer",
        f(104, 0, 0x5102, 96, 0, 0),
        Resolve::Standalone(None),
    ),
    extra(
        || &raw mut PyFrameLocalsProxy_Type,
        c"FrameLocalsProxy",
        f(24, 0, 0x5142, 0, 0, 0),
        Resolve::Standalone(None),
    ),
    extra(
        || &raw mut _PyAsyncGenASend_Type,
        c"async_generator_asend",
        f(40, 0, 0x5182, 0, 0, 0),
        Resolve::Standalone(None),
    ),
    extra(
        || &raw mut PyODict_Type,
        c"collections.OrderedDict",
        f(112, 0, 0x2040_5542, 104, 96, 0),
        Resolve::Attr("_collections", "OrderedDict"),
    ),
    extra(
        || &raw mut PyODictIter_Type,
        c"odict_iterator",
        f(64, 0, 0x5182, 0, 0, 0),
        Resolve::Standalone(None),
    ),
    extra(
        || &raw mut PyODictKeys_Type,
        c"odict_keys",
        f(24, 0, 0x5102, 0, 0, 0),
        Resolve::Standalone(Some(BuiltinType::DictKeys)),
    ),
    extra(
        || &raw mut PyODictValues_Type,
        c"odict_values",
        f(24, 0, 0x5102, 0, 0, 0),
        Resolve::Standalone(Some(BuiltinType::DictValues)),
    ),
    extra(
        || &raw mut PyODictItems_Type,
        c"odict_items",
        f(24, 0, 0x5102, 0, 0, 0),
        Resolve::Standalone(Some(BuiltinType::DictItems)),
    ),
];

/// The flags C types of builtin origin get when the oracle facts are unknown.
const ADOPTED_FLAGS: c_ulong = Py_TPFLAGS_READY;

/// Fills the fields of the static `tp` that do not depend on other areas' kinds, binds it to
/// `ty` (`tp_cache`, bindings, root) and gives it a record of `origin` with suite storage.
///
/// Fields already non-zero are kept (an adopting area may have set them).
///
/// # Safety
/// After the state exists; `tp` is a statically allocated type object.
unsafe fn bind_static(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    ty: Gc<Type>,
    origin: Origin,
    facts: Option<Facts>,
    name: Option<&CStr>,
) -> PyResult<()> {
    // SAFETY: a static type object (caller contract), registered before this binding writes it.
    unsafe { crate::binding::static_type(tp) };
    let base_tp = match ty.base.get() {
        // SAFETY: after init (caller contract).
        Some(base) => unsafe { super::type_to_c(rt, base) }?,
        None => null_mut(),
    };
    // SAFETY: a static type object (caller contract); its record is created here and its
    // owned name and suites live as long as the record.
    unsafe {
        let previous_name = record(tp).and_then(|record| record.name.take());
        let previous_suites = record(tp).and_then(|record| record.suites.take());
        let record = attach_record(tp, origin);
        (*tp).ob_base.ob_base.ob_refcnt = _Py_STATIC_IMMORTAL_INITIAL_REFCNT;
        (*tp).ob_base.ob_base.ob_type = type_type();
        if (*tp).tp_name.is_null()
            || previous_name
                .as_ref()
                .is_some_and(|old| ptr::eq(old.as_ptr(), (*tp).tp_name))
        {
            let text = match name {
                Some(name) => name.to_owned(),
                None => CString::new(type_name_text(ty)).unwrap_or_default(),
            };
            (*tp).tp_name = text.as_ptr();
            record.name = Some(text);
        }
        if let Some(facts) = facts {
            (*tp).tp_basicsize = facts.basic;
            (*tp).tp_itemsize = facts.item;
            (*tp).tp_flags = static_flags(facts.flags, ty.builtin.get());
            (*tp).tp_weaklistoffset = facts.weaklist;
            (*tp).tp_dictoffset = facts.dict;
            (*tp).tp_vectorcall_offset = facts.vectorcall;
        } else {
            if (*tp).tp_basicsize == 0 && !base_tp.is_null() {
                (*tp).tp_basicsize = (*base_tp).tp_basicsize;
                (*tp).tp_itemsize = (*base_tp).tp_itemsize;
            }
            (*tp).tp_flags |= super::flags::shared_bits(ty) | ADOPTED_FLAGS | Py_TPFLAGS_HAVE_GC;
        }
        if (*tp).tp_base.is_null() {
            (*tp).tp_base = base_tp;
        }
        let owns_suites = previous_suites
            .as_ref()
            .is_some_and(|suites| ptr::eq(&raw const suites.as_number, (*tp).tp_as_number));
        if (*tp).tp_as_number.is_null() || owns_suites {
            let mut suites = previous_suites.unwrap_or_else(|| Box::new(Suites::ZERO));
            *suites = Suites::ZERO;
            point_suites(tp, &raw mut *suites);
            record.suites = Some(suites);
        }
        let have_gc = (*tp).tp_flags & Py_TPFLAGS_HAVE_GC != 0;
        if (*tp).tp_dealloc.is_none() || origin == Origin::Builtin {
            (*tp).tp_dealloc = Some(if ty.builtin.get() == Some(BuiltinType::Object) {
                object_dealloc
            } else {
                crate::mirror::builtin_dealloc
            });
        }
        if (*tp).tp_alloc.is_none() {
            // CPython's distinct allocators decide which base a C type inherits tp_alloc
            // from (inherit_slots copies a base's slot only when it differs from that base's
            // base): bytes has its own, the dict and set types the untracked one.
            (*tp).tp_alloc = Some(match ty.builtin.get() {
                Some(BuiltinType::Bytes) => crate::alloc::bytes_alloc,
                Some(
                    BuiltinType::Dict
                    | BuiltinType::FrozenDict
                    | BuiltinType::Set
                    | BuiltinType::FrozenSet,
                ) => crate::alloc::type_alloc_no_track,
                _ => PyType_GenericAlloc,
            });
        }
        if (*tp).tp_free.is_none() {
            (*tp).tp_free = Some(if have_gc {
                PyObject_GC_Del
            } else {
                PyObject_Free
            });
        }
        if have_gc {
            if (*tp).tp_traverse.is_none() {
                (*tp).tp_traverse = Some(builtin_traverse);
            }
            if (*tp).tp_clear.is_none() {
                (*tp).tp_clear = Some(builtin_clear);
            }
        }
        (*tp).tp_version_tag = ty.version.get();
        record.version = ty.version.get();
        (*tp).tp_cache = ty.header_ptr().as_ptr().cast();
        let value = ty.value(rt);
        crate::mirror::bindings_insert(
            crate::state(),
            value.addr(),
            NonNull::new_unchecked(tp.cast()),
        );
        crate::add_root(value);
    }
    Ok(())
}

/// CPython's `tp_name` of a type of x2 origin: its stored name (module-qualified for
/// static types, `__name__` for classes).
pub(crate) fn type_name_text(ty: Gc<Type>) -> String {
    match Gc::<objects::string::Str>::downcast(ty.name.get()) {
        Some(name) => name.to_string(),
        None => ty.display_name().to_string(),
    }
}

/// Binds every builtin static to its x2 type (contract §3.2, `types::init`).
///
/// # Safety
/// Called once per interpreter from `types::init`.
pub(crate) unsafe fn bind_all(rt: &mut Rt) -> PyResult<()> {
    for &builtin in BuiltinType::ALL {
        let tp = static_type(builtin);
        let ty = rt.ty(builtin);
        let name = CString::new(builtin.spec().name).unwrap_or_default();
        // SAFETY: the statics are valid type objects; bases come first in `ALL`. Each is
        // registered as a region before this binding writes it.
        unsafe {
            crate::binding::static_type(tp);
            *tp = PyTypeObject {
                tp_subclasses: (*tp).tp_subclasses,
                ..STATIC_TYPE_INIT
            };
            bind_static(
                rt,
                tp,
                ty,
                Origin::Builtin,
                Some(facts(builtin)),
                Some(&name),
            )?;
        }
    }
    for &builtin in BuiltinType::ALL {
        let tp = static_type(builtin);
        // SAFETY: a bound static with its suites in place.
        unsafe {
            slots_rev::fill_builtin(rt, tp, builtin)?;
        }
    }
    Ok(())
}

/// Sets `tp_bases`, `tp_dict` and (for statics) `tp_mro` of a bound type from its x2 type
/// where C has not set them.
///
/// # Safety
/// After init; `tp` is a type object bound to `ty`.
pub(crate) unsafe fn link_tuples(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    ty: Gc<Type>,
    with_mro: bool,
) -> PyResult<()> {
    // SAFETY: a valid type object (caller contract); each field owns the new reference.
    unsafe {
        if (*tp).tp_bases.is_null() {
            (*tp).tp_bases = crate::mirror::try_new_ref(rt, ty.bases.get())?;
        }
        if (*tp).tp_dict.is_null() {
            (*tp).tp_dict = crate::mirror::try_new_ref(rt, ty.dict.get())?;
        }
        if with_mro && (*tp).tp_mro.is_null() {
            (*tp).tp_mro = crate::mirror::try_new_ref(rt, ty.mro.get())?;
        }
    }
    Ok(())
}

/// Completes the builtin statics and binds the extra statics (`types::init_late`).
///
/// # Safety
/// Called once per interpreter after every area's `init`.
pub(crate) unsafe fn finish(rt: &mut Rt) -> PyResult<()> {
    for &builtin in BuiltinType::ALL {
        let ty = rt.ty(builtin);
        // SAFETY: a bound static.
        unsafe { link_tuples(rt, static_type(builtin), ty, true) }?;
    }
    for entry in EXTRAS {
        let tp = (entry.symbol)();
        // SAFETY: the extra statics are valid static type objects.
        unsafe {
            let subclasses = (*tp).tp_subclasses;
            *tp = PyTypeObject {
                tp_subclasses: subclasses,
                ..STATIC_TYPE_INIT
            };
            let found = match entry.resolve {
                Resolve::Attr(module, name) => resolve_attr(rt, module, name),
                Resolve::Area(make) => Some(make(rt)?),
                Resolve::Standalone(_) => None,
            };
            match found {
                Some(ty) if crate::mirror::lookup(ty.value(rt)).is_none() => {
                    bind_static(
                        rt,
                        tp,
                        ty,
                        Origin::Builtin,
                        Some(entry.facts),
                        Some(entry.name),
                    )?;
                    slots_rev::fill(rt, tp, ty)?;
                    link_tuples(rt, tp, ty, true)?;
                }
                _ => standalone(rt, tp, entry)?,
            }
        }
    }
    Ok(())
}

/// The type `module.name`, or `None` (exception cleared) when it cannot be imported.
fn resolve_attr(rt: &mut Rt, module: &str, name: &str) -> Option<Gc<Type>> {
    let had_exception = rt.is_pending();
    let found = (|| {
        let module_name = string::from_str(rt, module)?;
        let level = Value::int(0).unwrap_or(Value::NONE);
        // SAFETY: the runtime is the first field of the bound interpreter.
        let vm = unsafe { VmThread::from_rt(rt) };
        let module_value = vm::import::import_name(
            vm,
            module_name,
            Value::NONE,
            Value::NONE,
            Value::NONE,
            level,
        )?;
        let attr = string::from_str(rt, name)?;
        attribute::getattr_opt(rt, module_value, attr)
    })();
    if let Ok(value) = found {
        value.and_then(Gc::<Type>::downcast)
    } else {
        if !had_exception {
            rt.clear_exception();
        }
        None
    }
}

/// Readies an extra static without x2 counterpart as a C type of its own.
///
/// # Safety
/// After init; `tp` is a reset static type object.
unsafe fn standalone(rt: &mut Rt, tp: *mut PyTypeObject, entry: &Extra) -> PyResult<()> {
    let base = match entry.resolve {
        Resolve::Standalone(Some(base)) => static_type(base),
        _ => object_type(),
    };
    // SAFETY: a static type object (caller contract).
    unsafe {
        (*tp).ob_base.ob_base.ob_type = type_type();
        (*tp).tp_name = entry.name.as_ptr();
        (*tp).tp_basicsize = entry.facts.basic;
        (*tp).tp_itemsize = entry.facts.item;
        (*tp).tp_flags = static_flags(entry.facts.flags, None)
            & !(Py_TPFLAGS_READY | crate::ffi::Py_TPFLAGS_DISALLOW_INSTANTIATION);
        (*tp).tp_base = base;
        (*tp).tp_dealloc = Some(crate::mirror::builtin_dealloc);
        if (*tp).tp_flags & Py_TPFLAGS_HAVE_GC != 0 {
            (*tp).tp_traverse = Some(builtin_traverse);
            (*tp).tp_clear = Some(builtin_clear);
        }
        super::ready::ready(rt, tp)
    }
}

/// Makes the static `tp` (defined by another area or an extension) the C face of the
/// existing x2 type `ty`: header, name, sizes from the layout base, flags, base, protocol
/// suites and reverse slots, `tp_bases`/`tp_dict`/`tp_mro`, binding and root. Fields the
/// caller already set are kept.
///
/// # Safety
/// After init; `tp` is a statically allocated type object (immortal header) not bound yet.
pub(crate) unsafe fn adopt_static(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    ty: Gc<Type>,
) -> PyResult<()> {
    // SAFETY: forwarded caller contract.
    unsafe {
        bind_static(rt, tp, ty, Origin::Adopted, None, None)?;
        slots_rev::fill(rt, tp, ty)?;
        link_tuples(rt, tp, ty, true)
    }
}

/// `tp_dealloc` of `PyBaseObject_Type` (CPython's `object_dealloc`): an extension instance
/// goes to its type's `tp_free`; a mirror is released as builtin mirrors are.
unsafe extern "C" fn object_dealloc(op: *mut PyObject) {
    // SAFETY: `op` is a dying object (caller contract).
    unsafe {
        if crate::mirror::flags_of(op) & MirrorFlags::NATIVE != 0 {
            let tp = (*op).ob_type;
            match (*tp).tp_free {
                Some(free) => free(op.cast()),
                None => PyObject_Free(op.cast()),
            }
        } else {
            crate::mirror::builtin_dealloc(op);
        }
    }
}

/// `tp_traverse` of the GC-tracked builtin statics: x2 traces the objects behind mirrors, so
/// C subtypes chaining to their builtin base visit nothing more.
unsafe extern "C" fn builtin_traverse(
    _op: *mut PyObject,
    _visit: visitproc,
    _arg: *mut c_void,
) -> c_int {
    0
}

/// `tp_clear` of the GC-tracked builtin statics (cycles through C are not collected, E5).
const unsafe extern "C" fn builtin_clear(_op: *mut PyObject) -> c_int {
    0
}
