//! Member, getset and descriptor definitions with `Py_T_*` member types and member flags.

#![expect(
    clippy::used_underscore_items,
    reason = "CPython C API names start with an underscore"
)]
#![expect(non_camel_case_types, reason = "CPython names")]
#![expect(non_upper_case_globals, reason = "CPython names")]

use super::methodobject::PyMethodDef;
use super::object::{Py_ssize_t, PyObject, vectorcallfunc};
use super::typeobject::PyTypeObject;
use core::ffi::{c_char, c_int, c_void};

/// Getset getter: `get(self, closure)`.
pub type getter = Option<unsafe extern "C" fn(*mut PyObject, *mut c_void) -> *mut PyObject>;

/// Getset setter: `set(self, value, closure)`; value NULL means delete.
pub type setter = Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut c_void) -> c_int>;

/// Slot wrapper: `f(self, args, wrapped)`.
pub type wrapperfunc =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut c_void) -> *mut PyObject>;

/// Slot wrapper with keywords: `f(self, args, wrapped, kwds)`.
pub type wrapperfunc_kwds = Option<
    unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut c_void, *mut PyObject) -> *mut PyObject,
>;

/// Member table entry.
#[repr(C)]
pub struct PyMemberDef {
    /// Attribute name.
    pub name: *const c_char,
    /// `Py_T_*` member type.
    pub r#type: c_int,
    /// Byte offset in the instance.
    pub offset: Py_ssize_t,
    /// `Py_READONLY`, `Py_AUDIT_READ`, `Py_RELATIVE_OFFSET` bits.
    pub flags: c_int,
    /// Docstring, or NULL.
    pub doc: *const c_char,
}

impl PyMemberDef {
    /// All-null entry terminating a table.
    pub const SENTINEL: Self = Self {
        name: core::ptr::null(),
        r#type: 0,
        offset: 0,
        flags: 0,
        doc: core::ptr::null(),
    };
}

/// Getset table entry.
#[repr(C)]
pub struct PyGetSetDef {
    /// Attribute name.
    pub name: *const c_char,
    /// Getter, or None.
    pub get: getter,
    /// Setter, or None for read-only.
    pub set: setter,
    /// Docstring, or NULL.
    pub doc: *const c_char,
    /// Extra data passed to `get` and `set`.
    pub closure: *mut c_void,
}

impl PyGetSetDef {
    /// All-null entry terminating a table.
    pub const SENTINEL: Self = Self {
        name: core::ptr::null(),
        get: None,
        set: None,
        doc: core::ptr::null(),
        closure: core::ptr::null_mut(),
    };
}

/// Common header of descriptor objects.
#[repr(C)]
pub struct PyDescrObject {
    /// Object header.
    pub ob_base: PyObject,
    /// Owning type.
    pub d_type: *mut PyTypeObject,
    /// Attribute name.
    pub d_name: *mut PyObject,
    /// Qualified name, lazily computed.
    pub d_qualname: *mut PyObject,
}

/// Method descriptor.
#[repr(C)]
pub struct PyMethodDescrObject {
    /// Descriptor header.
    pub d_common: PyDescrObject,
    /// Method definition.
    pub d_method: *mut PyMethodDef,
    /// Vectorcall entry.
    pub vectorcall: vectorcallfunc,
}

/// Member descriptor.
#[repr(C)]
pub struct PyMemberDescrObject {
    /// Descriptor header.
    pub d_common: PyDescrObject,
    /// Member definition.
    pub d_member: *mut PyMemberDef,
}

/// Getset descriptor.
#[repr(C)]
pub struct PyGetSetDescrObject {
    /// Descriptor header.
    pub d_common: PyDescrObject,
    /// Getset definition.
    pub d_getset: *mut PyGetSetDef,
}

/// Slot wrapper definition (`struct wrapperbase`).
#[repr(C)]
pub struct wrapperbase {
    /// Dunder name.
    pub name: *const c_char,
    /// Offset of the slot in `PyHeapTypeObject`.
    pub offset: c_int,
    /// Slot function.
    pub function: *mut c_void,
    /// Wrapper calling `function`.
    pub wrapper: wrapperfunc,
    /// Docstring.
    pub doc: *const c_char,
    /// `PyWrapperFlag_*` bits.
    pub flags: c_int,
    /// Interned name string.
    pub name_strobj: *mut PyObject,
}

/// Slot wrapper descriptor.
#[repr(C)]
pub struct PyWrapperDescrObject {
    /// Descriptor header.
    pub d_common: PyDescrObject,
    /// Wrapper definition.
    pub d_base: *mut wrapperbase,
    /// Wrapped slot function.
    pub d_wrapped: *mut c_void,
}

/// Member type: C `short`.
pub const Py_T_SHORT: c_int = 0;
/// Member type: C `int`.
pub const Py_T_INT: c_int = 1;
/// Member type: C `long`.
pub const Py_T_LONG: c_int = 2;
/// Member type: C `float`.
pub const Py_T_FLOAT: c_int = 3;
/// Member type: C `double`.
pub const Py_T_DOUBLE: c_int = 4;
/// Member type: `const char *`.
pub const Py_T_STRING: c_int = 5;
/// Member type: single C `char` as a 1-character string.
pub const Py_T_CHAR: c_int = 7;
/// Member type: C `signed char`.
pub const Py_T_BYTE: c_int = 8;
/// Member type: C `unsigned char`.
pub const Py_T_UBYTE: c_int = 9;
/// Member type: C `unsigned short`.
pub const Py_T_USHORT: c_int = 10;
/// Member type: C `unsigned int`.
pub const Py_T_UINT: c_int = 11;
/// Member type: C `unsigned long`.
pub const Py_T_ULONG: c_int = 12;
/// Member type: inline `char` array.
pub const Py_T_STRING_INPLACE: c_int = 13;
/// Member type: C `char` as a `bool`.
pub const Py_T_BOOL: c_int = 14;
/// Member type: `PyObject *` raising `AttributeError` when NULL.
pub const Py_T_OBJECT_EX: c_int = 16;
/// Member type: C `long long`.
pub const Py_T_LONGLONG: c_int = 17;
/// Member type: C `unsigned long long`.
pub const Py_T_ULONGLONG: c_int = 18;
/// Member type: `Py_ssize_t`.
pub const Py_T_PYSSIZET: c_int = 19;
/// Deprecated member type: `PyObject *` read as None when NULL.
pub const _Py_T_OBJECT: c_int = 6;
/// Deprecated member type: always None.
pub const _Py_T_NONE: c_int = 20;
/// Member flag: read-only.
pub const Py_READONLY: c_int = 1;
/// Member flag: reading raises an audit event.
pub const Py_AUDIT_READ: c_int = 1 << 1;
/// Deprecated no-op member flag.
pub const _Py_WRITE_RESTRICTED: c_int = 1 << 2;
/// Member flag: `offset` is relative to the subclass data.
pub const Py_RELATIVE_OFFSET: c_int = 1 << 3;
/// Legacy alias of `Py_T_SHORT`.
pub const T_SHORT: c_int = Py_T_SHORT;
/// Legacy alias of `Py_T_INT`.
pub const T_INT: c_int = Py_T_INT;
/// Legacy alias of `Py_T_LONG`.
pub const T_LONG: c_int = Py_T_LONG;
/// Legacy alias of `Py_T_FLOAT`.
pub const T_FLOAT: c_int = Py_T_FLOAT;
/// Legacy alias of `Py_T_DOUBLE`.
pub const T_DOUBLE: c_int = Py_T_DOUBLE;
/// Legacy alias of `Py_T_STRING`.
pub const T_STRING: c_int = Py_T_STRING;
/// Legacy alias of `Py_T_CHAR`.
pub const T_CHAR: c_int = Py_T_CHAR;
/// Legacy alias of `Py_T_BYTE`.
pub const T_BYTE: c_int = Py_T_BYTE;
/// Legacy alias of `Py_T_UBYTE`.
pub const T_UBYTE: c_int = Py_T_UBYTE;
/// Legacy alias of `Py_T_USHORT`.
pub const T_USHORT: c_int = Py_T_USHORT;
/// Legacy alias of `Py_T_UINT`.
pub const T_UINT: c_int = Py_T_UINT;
/// Legacy alias of `Py_T_ULONG`.
pub const T_ULONG: c_int = Py_T_ULONG;
/// Legacy alias of `Py_T_STRING_INPLACE`.
pub const T_STRING_INPLACE: c_int = Py_T_STRING_INPLACE;
/// Legacy alias of `Py_T_BOOL`.
pub const T_BOOL: c_int = Py_T_BOOL;
/// Legacy alias of `Py_T_OBJECT_EX`.
pub const T_OBJECT_EX: c_int = Py_T_OBJECT_EX;
/// Legacy alias of `Py_T_LONGLONG`.
pub const T_LONGLONG: c_int = Py_T_LONGLONG;
/// Legacy alias of `Py_T_ULONGLONG`.
pub const T_ULONGLONG: c_int = Py_T_ULONGLONG;
/// Legacy alias of `Py_T_PYSSIZET`.
pub const T_PYSSIZET: c_int = Py_T_PYSSIZET;
/// Legacy alias of `_Py_T_OBJECT`.
pub const T_OBJECT: c_int = _Py_T_OBJECT;
/// Legacy alias of `_Py_T_NONE`.
pub const T_NONE: c_int = _Py_T_NONE;
/// Legacy alias of `Py_READONLY`.
pub const READONLY: c_int = Py_READONLY;
/// Legacy alias of `Py_AUDIT_READ`.
pub const READ_RESTRICTED: c_int = Py_AUDIT_READ;
/// Legacy alias of `_Py_WRITE_RESTRICTED`.
pub const PY_WRITE_RESTRICTED: c_int = _Py_WRITE_RESTRICTED;
/// Legacy combination of `READ_RESTRICTED` and `PY_WRITE_RESTRICTED`.
pub const RESTRICTED: c_int = READ_RESTRICTED | PY_WRITE_RESTRICTED;
