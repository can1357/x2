//! Object header, base integer types, slot function pointer types and general constants of `object.h`.

#![expect(
    clippy::used_underscore_items,
    reason = "CPython C API names start with an underscore"
)]
#![expect(non_camel_case_types, reason = "CPython names")]
#![expect(non_upper_case_globals, reason = "CPython names")]

use super::typeobject::PyTypeObject;
use core::ffi::{c_char, c_int, c_ulong, c_void};

/// C `Py_ssize_t`: signed size type.
pub type Py_ssize_t = isize;

/// C `Py_hash_t`: signed hash value.
pub type Py_hash_t = isize;

/// C `Py_uhash_t`: unsigned hash value.
pub type Py_uhash_t = usize;

/// C `PySendResult`: result of `am_send` (`PYGEN_*`).
pub type PySendResult = c_int;

/// C `PyGILState_STATE`: result of `PyGILState_Ensure`.
pub type PyGILState_STATE = c_int;

/// Reads the 16-bit `ob_flags` half of a GIL-build `ob_refcnt` word, laid out as `object.h` does for the target endianness.
pub const fn ob_flags(word: Py_ssize_t) -> u16 {
    let bytes = word.to_ne_bytes();
    #[cfg(target_endian = "little")]
    let flags = [bytes[6], bytes[7]];
    #[cfg(target_endian = "big")]
    let flags = [bytes[0], bytes[1]];
    u16::from_ne_bytes(flags)
}

/// Unary slot: `f(self)` returning a new reference.
pub type unaryfunc = Option<unsafe extern "C" fn(*mut PyObject) -> *mut PyObject>;

/// Binary slot: `f(self, other)` returning a new reference.
pub type binaryfunc = Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject>;

/// Ternary slot: `f(self, a, b)` returning a new reference.
pub type ternaryfunc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> *mut PyObject>;

/// Predicate or clear slot: `f(self)` returning an `int`.
pub type inquiry = Option<unsafe extern "C" fn(*mut PyObject) -> c_int>;

/// Length slot: `f(self)` returning a size or -1.
pub type lenfunc = Option<unsafe extern "C" fn(*mut PyObject) -> Py_ssize_t>;

/// Indexed get slot: `f(self, i)`.
pub type ssizeargfunc = Option<unsafe extern "C" fn(*mut PyObject, Py_ssize_t) -> *mut PyObject>;

/// Slice get slot: `f(self, i, j)`.
pub type ssizessizeargfunc =
    Option<unsafe extern "C" fn(*mut PyObject, Py_ssize_t, Py_ssize_t) -> *mut PyObject>;

/// Indexed set slot: `f(self, i, value)`.
pub type ssizeobjargproc =
    Option<unsafe extern "C" fn(*mut PyObject, Py_ssize_t, *mut PyObject) -> c_int>;

/// Slice set slot: `f(self, i, j, value)`.
pub type ssizessizeobjargproc =
    Option<unsafe extern "C" fn(*mut PyObject, Py_ssize_t, Py_ssize_t, *mut PyObject) -> c_int>;

/// Keyed set slot: `f(self, key, value)`.
pub type objobjargproc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> c_int>;

/// Containment slot: `f(self, key)` returning 1, 0 or -1.
pub type objobjproc = Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> c_int>;

/// GC visitor callback: `visit(obj, arg)`.
pub type visitproc = Option<unsafe extern "C" fn(*mut PyObject, *mut c_void) -> c_int>;

/// GC traversal slot: `f(self, visit, arg)`.
pub type traverseproc =
    Option<unsafe extern "C" fn(*mut PyObject, visitproc, *mut c_void) -> c_int>;

/// Memory release slot: `f(ptr)`.
pub type freefunc = Option<unsafe extern "C" fn(*mut c_void)>;

/// Destructor slot: `f(self)`.
pub type destructor = Option<unsafe extern "C" fn(*mut PyObject)>;

/// Attribute get by C string: `f(self, name)`.
pub type getattrfunc = Option<unsafe extern "C" fn(*mut PyObject, *mut c_char) -> *mut PyObject>;

/// Attribute get by object name: `f(self, name)`.
pub type getattrofunc = Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject>;

/// Attribute set by C string: `f(self, name, value)`.
pub type setattrfunc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut c_char, *mut PyObject) -> c_int>;

/// Attribute set by object name: `f(self, name, value)`.
pub type setattrofunc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> c_int>;

/// String conversion slot: `f(self)`.
pub type reprfunc = Option<unsafe extern "C" fn(*mut PyObject) -> *mut PyObject>;

/// Hash slot: `f(self)` returning a hash or -1.
pub type hashfunc = Option<unsafe extern "C" fn(*mut PyObject) -> Py_hash_t>;

/// Rich comparison slot: `f(self, other, op)` with `op` one of `Py_LT`..`Py_GE`.
pub type richcmpfunc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, c_int) -> *mut PyObject>;

/// Iterator creation slot: `f(self)`.
pub type getiterfunc = Option<unsafe extern "C" fn(*mut PyObject) -> *mut PyObject>;

/// Iterator advance slot: `f(self)`, NULL when exhausted.
pub type iternextfunc = Option<unsafe extern "C" fn(*mut PyObject) -> *mut PyObject>;

/// Indexed iteration slot: `f(self, index)` returning the next item and index.
pub type _Py_iteritemfunc =
    Option<unsafe extern "C" fn(*mut PyObject, Py_ssize_t) -> _PyObjectIndexPair>;

/// Descriptor get slot: `f(self, instance, owner)`.
pub type descrgetfunc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> *mut PyObject>;

/// Descriptor set slot: `f(self, instance, value)`.
pub type descrsetfunc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> c_int>;

/// Instance init slot: `f(self, args, kwargs)`.
pub type initproc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> c_int>;

/// Instance creation slot: `f(type, args, kwargs)`.
pub type newfunc =
    Option<unsafe extern "C" fn(*mut PyTypeObject, *mut PyObject, *mut PyObject) -> *mut PyObject>;

/// Allocation slot: `f(type, nitems)`.
pub type allocfunc = Option<unsafe extern "C" fn(*mut PyTypeObject, Py_ssize_t) -> *mut PyObject>;

/// Vectorcall entry: `f(callable, args, nargsf, kwnames)`.
pub type vectorcallfunc = Option<
    unsafe extern "C" fn(
        *mut PyObject,
        *const *mut PyObject,
        usize,
        *mut PyObject,
    ) -> *mut PyObject,
>;

/// Send slot: `f(iter, value, &result)` returning a `PySendResult`.
pub type sendfunc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut *mut PyObject) -> PySendResult>;

/// Object header: reference count word and type pointer (GIL build, 64-bit).
#[repr(C)]
pub struct PyObject {
    /// Whole reference count word: low 32 bits `ob_refcnt`, then 16-bit `ob_overflow`, then 16-bit `ob_flags` (little-endian).
    pub ob_refcnt: Py_ssize_t,
    /// Type of the object.
    pub ob_type: *mut PyTypeObject,
}

impl PyObject {
    /// All-null, all-zero value for static initializers.
    pub const ZERO: Self = Self {
        ob_refcnt: 0,
        ob_type: core::ptr::null_mut(),
    };
}

/// Header of variable-size objects.
#[repr(C)]
pub struct PyVarObject {
    /// Fixed object header.
    pub ob_base: PyObject,
    /// Number of items.
    pub ob_size: Py_ssize_t,
}

impl PyVarObject {
    /// All-null, all-zero value for static initializers.
    pub const ZERO: Self = Self {
        ob_base: PyObject::ZERO,
        ob_size: 0,
    };
}

/// Result of `_tp_iteritem`: an item and the next index.
#[repr(C)]
pub struct _PyObjectIndexPair {
    /// Item produced, or NULL.
    pub object: *mut PyObject,
    /// Next index to resume from.
    pub index: Py_ssize_t,
}

/// `ob_flags` bit marking an immortal object.
pub const _Py_IMMORTAL_FLAGS: u16 = 1;
/// `ob_flags` bit marking a statically allocated object.
pub const _Py_STATICALLY_ALLOCATED_FLAG: u16 = 1 << 2;
/// Initial reference count of immortal objects.
pub const _Py_IMMORTAL_INITIAL_REFCNT: Py_ssize_t = 3 << 30;
/// Reference count at or above which an object is immortal.
pub const _Py_IMMORTAL_MINIMUM_REFCNT: Py_ssize_t = 1 << 31;
/// `ob_flags` bits set on statically allocated immortal objects.
pub const _Py_STATIC_FLAG_BITS: Py_ssize_t =
    (_Py_STATICALLY_ALLOCATED_FLAG | _Py_IMMORTAL_FLAGS) as Py_ssize_t;
/// Initial `ob_refcnt` word of static immortal objects, `ob_flags` included.
pub const _Py_STATIC_IMMORTAL_INITIAL_REFCNT: Py_ssize_t =
    _Py_IMMORTAL_INITIAL_REFCNT | (_Py_STATIC_FLAG_BITS << 48);
/// Rich comparison opcode for `<`.
pub const Py_LT: c_int = 0;
/// Rich comparison opcode for `<=`.
pub const Py_LE: c_int = 1;
/// Rich comparison opcode for `==`.
pub const Py_EQ: c_int = 2;
/// Rich comparison opcode for `!=`.
pub const Py_NE: c_int = 3;
/// Rich comparison opcode for `>`.
pub const Py_GT: c_int = 4;
/// Rich comparison opcode for `>=`.
pub const Py_GE: c_int = 5;
/// `am_send` result: the generator returned.
pub const PYGEN_RETURN: PySendResult = 0;
/// `am_send` result: an exception was raised.
pub const PYGEN_ERROR: PySendResult = -1;
/// `am_send` result: the generator yielded.
pub const PYGEN_NEXT: PySendResult = 1;
/// `PyGILState_Ensure` result: the GIL was already held.
pub const PyGILState_LOCKED: PyGILState_STATE = 0;
/// `PyGILState_Ensure` result: the GIL was acquired.
pub const PyGILState_UNLOCKED: PyGILState_STATE = 1;
/// `PyObject_Print` flag: use `str()` instead of `repr()`.
pub const Py_PRINT_RAW: c_int = 1;
/// Largest `Py_ssize_t`.
pub const PY_SSIZE_T_MAX: Py_ssize_t = Py_ssize_t::MAX;
/// Smallest `Py_ssize_t`.
pub const PY_SSIZE_T_MIN: Py_ssize_t = Py_ssize_t::MIN;
/// Bit width of the numeric hash modulus.
pub const PyHASH_BITS: c_int = 61;
/// Prime modulus of numeric hashes, `2**61 - 1`.
pub const PyHASH_MODULUS: Py_uhash_t = (1 << PyHASH_BITS) - 1;
/// Hash of positive infinity.
pub const PyHASH_INF: Py_hash_t = 314159;
/// Multiplier used by tuple and complex hashing.
pub const PyHASH_MULTIPLIER: Py_uhash_t = 1000003;
/// Multiplier for the imaginary part of complex hashes.
pub const PyHASH_IMAG: Py_uhash_t = PyHASH_MULTIPLIER;
/// Major version of the mirrored headers.
pub const PY_MAJOR_VERSION: c_int = 3;
/// Minor version of the mirrored headers.
pub const PY_MINOR_VERSION: c_int = 15;
/// Micro version of the mirrored headers.
pub const PY_MICRO_VERSION: c_int = 2;
/// Release level code for alpha releases.
pub const PY_RELEASE_LEVEL_ALPHA: c_int = 0xA;
/// Release level code for beta releases.
pub const PY_RELEASE_LEVEL_BETA: c_int = 0xB;
/// Release level code for release candidates.
pub const PY_RELEASE_LEVEL_GAMMA: c_int = 0xC;
/// Release level code for final releases.
pub const PY_RELEASE_LEVEL_FINAL: c_int = 0xF;
/// Release level of the mirrored headers.
pub const PY_RELEASE_LEVEL: c_int = PY_RELEASE_LEVEL_FINAL;
/// Release serial of the mirrored headers.
pub const PY_RELEASE_SERIAL: c_int = 0;
/// Packed version `3.15.2` final.
pub const PY_VERSION_HEX: c_ulong = 0x030F_02F0;
/// C API version passed to `PyModule_Create2`.
pub const PYTHON_API_VERSION: c_int = 1013;
/// Stable ABI version.
pub const PYTHON_ABI_VERSION: c_int = 3;
