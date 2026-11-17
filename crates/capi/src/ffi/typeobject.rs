//! Type object, heap type, protocol method suites, type specs and `Py_TPFLAGS_*`.

#![expect(non_upper_case_globals, reason = "CPython names")]

use super::buffer::PyBufferProcs;
use super::descrobject::{PyGetSetDef, PyMemberDef};
use super::methodobject::PyMethodDef;
use super::object::{
    _Py_iteritemfunc, Py_ssize_t, PyObject, PyVarObject, allocfunc, binaryfunc, descrgetfunc,
    descrsetfunc, destructor, freefunc, getattrfunc, getattrofunc, getiterfunc, hashfunc, initproc,
    inquiry, iternextfunc, lenfunc, newfunc, objobjargproc, objobjproc, reprfunc, richcmpfunc,
    sendfunc, setattrfunc, setattrofunc, ssizeargfunc, ssizeobjargproc, ternaryfunc, traverseproc,
    unaryfunc, vectorcallfunc,
};
use core::ffi::{c_char, c_int, c_uchar, c_uint, c_ulong, c_void};

/// Type object (`struct _typeobject`).
#[repr(C)]
#[expect(clippy::pub_underscore_fields, reason = "CPython field name")]
pub struct PyTypeObject {
    /// Variable-size object header.
    pub ob_base: PyVarObject,
    /// Qualified type name, `module.Name` for non-builtins.
    pub tp_name: *const c_char,
    /// Instance size in bytes without items.
    pub tp_basicsize: Py_ssize_t,
    /// Size of one item for variable-size instances, else 0.
    pub tp_itemsize: Py_ssize_t,
    /// Instance deallocator.
    pub tp_dealloc: destructor,
    /// Offset of the per-instance vectorcall pointer.
    pub tp_vectorcall_offset: Py_ssize_t,
    /// Deprecated attribute getter by C string.
    pub tp_getattr: getattrfunc,
    /// Deprecated attribute setter by C string.
    pub tp_setattr: setattrfunc,
    /// Awaitable and async-iterator suite.
    pub tp_as_async: *mut PyAsyncMethods,
    /// `repr()` implementation.
    pub tp_repr: reprfunc,
    /// Number protocol suite.
    pub tp_as_number: *mut PyNumberMethods,
    /// Sequence protocol suite.
    pub tp_as_sequence: *mut PySequenceMethods,
    /// Mapping protocol suite.
    pub tp_as_mapping: *mut PyMappingMethods,
    /// `hash()` implementation.
    pub tp_hash: hashfunc,
    /// Call implementation.
    pub tp_call: ternaryfunc,
    /// `str()` implementation.
    pub tp_str: reprfunc,
    /// Attribute getter by object name.
    pub tp_getattro: getattrofunc,
    /// Attribute setter by object name.
    pub tp_setattro: setattrofunc,
    /// Buffer protocol suite.
    pub tp_as_buffer: *mut PyBufferProcs,
    /// `Py_TPFLAGS_*` bits.
    pub tp_flags: c_ulong,
    /// Docstring as UTF-8 C string.
    pub tp_doc: *const c_char,
    /// GC traversal.
    pub tp_traverse: traverseproc,
    /// GC reference clearing.
    pub tp_clear: inquiry,
    /// Rich comparison.
    pub tp_richcompare: richcmpfunc,
    /// Offset of the weak reference list, or 0.
    pub tp_weaklistoffset: Py_ssize_t,
    /// `iter()` implementation.
    pub tp_iter: getiterfunc,
    /// `next()` implementation.
    pub tp_iternext: iternextfunc,
    /// Sentinel-terminated method table.
    pub tp_methods: *mut PyMethodDef,
    /// Sentinel-terminated member table.
    pub tp_members: *mut PyMemberDef,
    /// Sentinel-terminated getset table.
    pub tp_getset: *mut PyGetSetDef,
    /// Base type.
    pub tp_base: *mut Self,
    /// Type dictionary.
    pub tp_dict: *mut PyObject,
    /// Descriptor `__get__`.
    pub tp_descr_get: descrgetfunc,
    /// Descriptor `__set__`/`__delete__`.
    pub tp_descr_set: descrsetfunc,
    /// Offset of the instance dictionary, or 0.
    pub tp_dictoffset: Py_ssize_t,
    /// `__init__` implementation.
    pub tp_init: initproc,
    /// Instance allocator.
    pub tp_alloc: allocfunc,
    /// `__new__` implementation.
    pub tp_new: newfunc,
    /// Instance memory release.
    pub tp_free: freefunc,
    /// Per-instance GC participation test.
    pub tp_is_gc: inquiry,
    /// Tuple of base types.
    pub tp_bases: *mut PyObject,
    /// Method resolution order tuple.
    pub tp_mro: *mut PyObject,
    /// Unused cache slot.
    pub tp_cache: *mut PyObject,
    /// Subclass registry (opaque).
    pub tp_subclasses: *mut c_void,
    /// Weak references to the type.
    pub tp_weaklist: *mut PyObject,
    /// Legacy finalizer.
    pub tp_del: destructor,
    /// Type version tag for attribute caches.
    pub tp_version_tag: c_uint,
    /// PEP 442 finalizer.
    pub tp_finalize: destructor,
    /// Vectorcall for calling the type itself.
    pub tp_vectorcall: vectorcallfunc,
    /// Bitset of type watchers.
    pub tp_watched: c_uchar,
    /// Number of version tags assigned.
    pub tp_versions_used: u16,
    /// Private indexed iteration hook.
    pub _tp_iteritem: _Py_iteritemfunc,
}

impl PyTypeObject {
    /// All-null, all-zero value for static initializers.
    pub const ZERO: Self = Self {
        ob_base: PyVarObject::ZERO,
        tp_name: core::ptr::null(),
        tp_basicsize: 0,
        tp_itemsize: 0,
        tp_dealloc: None,
        tp_vectorcall_offset: 0,
        tp_getattr: None,
        tp_setattr: None,
        tp_as_async: core::ptr::null_mut(),
        tp_repr: None,
        tp_as_number: core::ptr::null_mut(),
        tp_as_sequence: core::ptr::null_mut(),
        tp_as_mapping: core::ptr::null_mut(),
        tp_hash: None,
        tp_call: None,
        tp_str: None,
        tp_getattro: None,
        tp_setattro: None,
        tp_as_buffer: core::ptr::null_mut(),
        tp_flags: 0,
        tp_doc: core::ptr::null(),
        tp_traverse: None,
        tp_clear: None,
        tp_richcompare: None,
        tp_weaklistoffset: 0,
        tp_iter: None,
        tp_iternext: None,
        tp_methods: core::ptr::null_mut(),
        tp_members: core::ptr::null_mut(),
        tp_getset: core::ptr::null_mut(),
        tp_base: core::ptr::null_mut(),
        tp_dict: core::ptr::null_mut(),
        tp_descr_get: None,
        tp_descr_set: None,
        tp_dictoffset: 0,
        tp_init: None,
        tp_alloc: None,
        tp_new: None,
        tp_free: None,
        tp_is_gc: None,
        tp_bases: core::ptr::null_mut(),
        tp_mro: core::ptr::null_mut(),
        tp_cache: core::ptr::null_mut(),
        tp_subclasses: core::ptr::null_mut(),
        tp_weaklist: core::ptr::null_mut(),
        tp_del: None,
        tp_version_tag: 0,
        tp_finalize: None,
        tp_vectorcall: None,
        tp_watched: 0,
        tp_versions_used: 0,
        _tp_iteritem: None,
    };
}

/// Number protocol suite (`tp_as_number`).
#[repr(C)]
pub struct PyNumberMethods {
    /// Slot for `+`.
    pub nb_add: binaryfunc,
    /// Slot for `-`.
    pub nb_subtract: binaryfunc,
    /// Slot for `*`.
    pub nb_multiply: binaryfunc,
    /// Slot for `%`.
    pub nb_remainder: binaryfunc,
    /// Slot for `divmod()`.
    pub nb_divmod: binaryfunc,
    /// Slot for `**`/`pow()`.
    pub nb_power: ternaryfunc,
    /// Slot for unary `-`.
    pub nb_negative: unaryfunc,
    /// Slot for unary `+`.
    pub nb_positive: unaryfunc,
    /// Slot for `abs()`.
    pub nb_absolute: unaryfunc,
    /// Slot for truth test.
    pub nb_bool: inquiry,
    /// Slot for `~`.
    pub nb_invert: unaryfunc,
    /// Slot for `<<`.
    pub nb_lshift: binaryfunc,
    /// Slot for `>>`.
    pub nb_rshift: binaryfunc,
    /// Slot for `&`.
    pub nb_and: binaryfunc,
    /// Slot for `^`.
    pub nb_xor: binaryfunc,
    /// Slot for `|`.
    pub nb_or: binaryfunc,
    /// Slot for `int()`.
    pub nb_int: unaryfunc,
    /// Slot for unused (was `nb_long`).
    pub nb_reserved: *mut c_void,
    /// Slot for `float()`.
    pub nb_float: unaryfunc,
    /// Slot for `+=`.
    pub nb_inplace_add: binaryfunc,
    /// Slot for `-=`.
    pub nb_inplace_subtract: binaryfunc,
    /// Slot for `*=`.
    pub nb_inplace_multiply: binaryfunc,
    /// Slot for `%=`.
    pub nb_inplace_remainder: binaryfunc,
    /// Slot for `**=`.
    pub nb_inplace_power: ternaryfunc,
    /// Slot for `<<=`.
    pub nb_inplace_lshift: binaryfunc,
    /// Slot for `>>=`.
    pub nb_inplace_rshift: binaryfunc,
    /// Slot for `&=`.
    pub nb_inplace_and: binaryfunc,
    /// Slot for `^=`.
    pub nb_inplace_xor: binaryfunc,
    /// Slot for `|=`.
    pub nb_inplace_or: binaryfunc,
    /// Slot for `//`.
    pub nb_floor_divide: binaryfunc,
    /// Slot for `/`.
    pub nb_true_divide: binaryfunc,
    /// Slot for `//=`.
    pub nb_inplace_floor_divide: binaryfunc,
    /// Slot for `/=`.
    pub nb_inplace_true_divide: binaryfunc,
    /// Slot for `__index__`.
    pub nb_index: unaryfunc,
    /// Slot for `@`.
    pub nb_matrix_multiply: binaryfunc,
    /// Slot for `@=`.
    pub nb_inplace_matrix_multiply: binaryfunc,
}

impl PyNumberMethods {
    /// All-null, all-zero value for static initializers.
    pub const ZERO: Self = Self {
        nb_add: None,
        nb_subtract: None,
        nb_multiply: None,
        nb_remainder: None,
        nb_divmod: None,
        nb_power: None,
        nb_negative: None,
        nb_positive: None,
        nb_absolute: None,
        nb_bool: None,
        nb_invert: None,
        nb_lshift: None,
        nb_rshift: None,
        nb_and: None,
        nb_xor: None,
        nb_or: None,
        nb_int: None,
        nb_reserved: core::ptr::null_mut(),
        nb_float: None,
        nb_inplace_add: None,
        nb_inplace_subtract: None,
        nb_inplace_multiply: None,
        nb_inplace_remainder: None,
        nb_inplace_power: None,
        nb_inplace_lshift: None,
        nb_inplace_rshift: None,
        nb_inplace_and: None,
        nb_inplace_xor: None,
        nb_inplace_or: None,
        nb_floor_divide: None,
        nb_true_divide: None,
        nb_inplace_floor_divide: None,
        nb_inplace_true_divide: None,
        nb_index: None,
        nb_matrix_multiply: None,
        nb_inplace_matrix_multiply: None,
    };
}

/// Sequence protocol suite (`tp_as_sequence`).
#[repr(C)]
pub struct PySequenceMethods {
    /// `len()`.
    pub sq_length: lenfunc,
    /// Sequence `+`.
    pub sq_concat: binaryfunc,
    /// Sequence `*` by an integer.
    pub sq_repeat: ssizeargfunc,
    /// Item get by index.
    pub sq_item: ssizeargfunc,
    /// Unused (former slice getter).
    pub was_sq_slice: *mut c_void,
    /// Item set or delete by index.
    pub sq_ass_item: ssizeobjargproc,
    /// Unused (former slice setter).
    pub was_sq_ass_slice: *mut c_void,
    /// `in` test.
    pub sq_contains: objobjproc,
    /// Sequence `+=`.
    pub sq_inplace_concat: binaryfunc,
    /// Sequence `*=`.
    pub sq_inplace_repeat: ssizeargfunc,
}

impl PySequenceMethods {
    /// All-null, all-zero value for static initializers.
    pub const ZERO: Self = Self {
        sq_length: None,
        sq_concat: None,
        sq_repeat: None,
        sq_item: None,
        was_sq_slice: core::ptr::null_mut(),
        sq_ass_item: None,
        was_sq_ass_slice: core::ptr::null_mut(),
        sq_contains: None,
        sq_inplace_concat: None,
        sq_inplace_repeat: None,
    };
}

/// Mapping protocol suite (`tp_as_mapping`).
#[repr(C)]
pub struct PyMappingMethods {
    /// `len()`.
    pub mp_length: lenfunc,
    /// `self[key]`.
    pub mp_subscript: binaryfunc,
    /// `self[key] = value` or `del self[key]`.
    pub mp_ass_subscript: objobjargproc,
}

impl PyMappingMethods {
    /// All-null, all-zero value for static initializers.
    pub const ZERO: Self = Self {
        mp_length: None,
        mp_subscript: None,
        mp_ass_subscript: None,
    };
}

/// Async protocol suite (`tp_as_async`).
#[repr(C)]
pub struct PyAsyncMethods {
    /// `__await__`.
    pub am_await: unaryfunc,
    /// `__aiter__`.
    pub am_aiter: unaryfunc,
    /// `__anext__`.
    pub am_anext: unaryfunc,
    /// Generator-style send.
    pub am_send: sendfunc,
}

impl PyAsyncMethods {
    /// All-null, all-zero value for static initializers.
    pub const ZERO: Self = Self {
        am_await: None,
        am_aiter: None,
        am_anext: None,
        am_send: None,
    };
}

/// Per-heap-type cache used by the specializing interpreter.
#[repr(C)]
pub struct _specialization_cache {
    /// Cached `__getitem__` function.
    pub getitem: *mut PyObject,
    /// Function version of `getitem`.
    pub getitem_version: u32,
    /// Cached `__init__` function.
    pub init: *mut PyObject,
}

/// Heap-allocated type: type object followed by its own method suites.
#[repr(C)]
#[expect(clippy::pub_underscore_fields, reason = "CPython field names")]
pub struct PyHeapTypeObject {
    /// Type object proper.
    pub ht_type: PyTypeObject,
    /// Storage for `tp_as_async`.
    pub as_async: PyAsyncMethods,
    /// Storage for `tp_as_number`.
    pub as_number: PyNumberMethods,
    /// Storage for `tp_as_mapping`.
    pub as_mapping: PyMappingMethods,
    /// Storage for `tp_as_sequence`.
    pub as_sequence: PySequenceMethods,
    /// Storage for `tp_as_buffer`.
    pub as_buffer: PyBufferProcs,
    /// `__name__` string.
    pub ht_name: *mut PyObject,
    /// `__slots__` tuple, or NULL.
    pub ht_slots: *mut PyObject,
    /// `__qualname__` string.
    pub ht_qualname: *mut PyObject,
    /// Shared instance dictionary keys (`struct _dictkeysobject *`).
    pub ht_cached_keys: *mut c_void,
    /// Module that defined the type, or NULL.
    pub ht_module: *mut PyObject,
    /// Owned storage for `tp_name`.
    pub _ht_tpname: *mut c_char,
    /// Token identifying the type spec (`Py_tp_token`).
    pub ht_token: *mut c_void,
    /// Specialization cache.
    pub _spec_cache: _specialization_cache,
}

/// One `(slot id, pointer)` entry of a `PyType_Spec`.
#[repr(C)]
pub struct PyType_Slot {
    /// `Py_tp_*`-style slot id; 0 ends the array.
    pub slot: c_int,
    /// Slot value.
    pub pfunc: *mut c_void,
}

impl PyType_Slot {
    /// All-null entry terminating a table.
    pub const SENTINEL: Self = Self {
        slot: 0,
        pfunc: core::ptr::null_mut(),
    };
}

/// Heap type specification for `PyType_FromSpec`.
#[repr(C)]
pub struct PyType_Spec {
    /// Qualified type name.
    pub name: *const c_char,
    /// Instance size, or negative for extra size over the base.
    pub basicsize: c_int,
    /// Item size.
    pub itemsize: c_int,
    /// `Py_TPFLAGS_*` bits.
    pub flags: c_uint,
    /// Zero-terminated slot array.
    pub slots: *mut PyType_Slot,
}

/// Type is a static builtin type.
pub const _Py_TPFLAGS_STATIC_BUILTIN: c_ulong = 1 << 1;
/// Instances keep attribute values inline.
pub const Py_TPFLAGS_INLINE_VALUES: c_ulong = 1 << 2;
/// Weak reference list lives in the pre-header.
pub const Py_TPFLAGS_MANAGED_WEAKREF: c_ulong = 1 << 3;
/// Instance dictionary lives in the pre-header.
pub const Py_TPFLAGS_MANAGED_DICT: c_ulong = 1 << 4;
/// Instances have a pre-header.
pub const Py_TPFLAGS_PREHEADER: c_ulong = Py_TPFLAGS_MANAGED_WEAKREF | Py_TPFLAGS_MANAGED_DICT;
/// Instances match sequence patterns.
pub const Py_TPFLAGS_SEQUENCE: c_ulong = 1 << 5;
/// Instances match mapping patterns.
pub const Py_TPFLAGS_MAPPING: c_ulong = 1 << 6;
/// Type cannot be instantiated.
pub const Py_TPFLAGS_DISALLOW_INSTANTIATION: c_ulong = 1 << 7;
/// Type attributes cannot be set.
pub const Py_TPFLAGS_IMMUTABLETYPE: c_ulong = 1 << 8;
/// Type object is heap allocated.
pub const Py_TPFLAGS_HEAPTYPE: c_ulong = 1 << 9;
/// Type can be subclassed.
pub const Py_TPFLAGS_BASETYPE: c_ulong = 1 << 10;
/// Instances support vectorcall via `tp_vectorcall_offset`.
pub const Py_TPFLAGS_HAVE_VECTORCALL: c_ulong = 1 << 11;
/// Type is fully initialized.
pub const Py_TPFLAGS_READY: c_ulong = 1 << 12;
/// Type is being initialized.
pub const Py_TPFLAGS_READYING: c_ulong = 1 << 13;
/// Instances participate in cyclic GC.
pub const Py_TPFLAGS_HAVE_GC: c_ulong = 1 << 14;
/// Stackless extension bits (0 outside Stackless builds).
pub const Py_TPFLAGS_HAVE_STACKLESS_EXTENSION: c_ulong = 0;
/// Type behaves like an unbound method descriptor.
pub const Py_TPFLAGS_METHOD_DESCRIPTOR: c_ulong = 1 << 17;
/// `tp_version_tag` is valid.
pub const Py_TPFLAGS_VALID_VERSION_TAG: c_ulong = 1 << 19;
/// Type is abstract.
pub const Py_TPFLAGS_IS_ABSTRACT: c_ulong = 1 << 20;
/// Single positional class pattern matches the subject itself.
pub const _Py_TPFLAGS_MATCH_SELF: c_ulong = 1 << 22;
/// Items are stored at the end of the instance.
pub const Py_TPFLAGS_ITEMS_AT_END: c_ulong = 1 << 23;
/// Type is an `int` subclass.
pub const Py_TPFLAGS_LONG_SUBCLASS: c_ulong = 1 << 24;
/// Type is a `list` subclass.
pub const Py_TPFLAGS_LIST_SUBCLASS: c_ulong = 1 << 25;
/// Type is a `tuple` subclass.
pub const Py_TPFLAGS_TUPLE_SUBCLASS: c_ulong = 1 << 26;
/// Type is a `bytes` subclass.
pub const Py_TPFLAGS_BYTES_SUBCLASS: c_ulong = 1 << 27;
/// Type is a `str` subclass.
pub const Py_TPFLAGS_UNICODE_SUBCLASS: c_ulong = 1 << 28;
/// Type is a `dict` subclass.
pub const Py_TPFLAGS_DICT_SUBCLASS: c_ulong = 1 << 29;
/// Type is a `BaseException` subclass.
pub const Py_TPFLAGS_BASE_EXC_SUBCLASS: c_ulong = 1 << 30;
/// Type is a `type` subclass.
pub const Py_TPFLAGS_TYPE_SUBCLASS: c_ulong = 1 << 31;
/// Default flags for static types.
pub const Py_TPFLAGS_DEFAULT: c_ulong = Py_TPFLAGS_HAVE_STACKLESS_EXTENSION;
/// Legacy no-op flag: `tp_finalize` is present.
pub const Py_TPFLAGS_HAVE_FINALIZE: c_ulong = 1;
/// Legacy no-op flag: `tp_version_tag` is present.
pub const Py_TPFLAGS_HAVE_VERSION_TAG: c_ulong = 1 << 18;
