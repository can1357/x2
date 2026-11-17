//! Method definitions, builtin function objects and `METH_*` calling conventions.

use super::object::{Py_ssize_t, PyObject, vectorcallfunc};
use super::typeobject::PyTypeObject;
use core::ffi::{c_char, c_int};

/// `METH_VARARGS`, `METH_NOARGS` or `METH_O` function: `f(self, args)`.
pub type PyCFunction = Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject>;

/// `METH_FASTCALL` function: `f(self, args, nargs)`.
pub type PyCFunctionFast =
    Option<unsafe extern "C" fn(*mut PyObject, *const *mut PyObject, Py_ssize_t) -> *mut PyObject>;

/// `METH_VARARGS | METH_KEYWORDS` function: `f(self, args, kwargs)`.
pub type PyCFunctionWithKeywords =
    Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> *mut PyObject>;

/// `METH_FASTCALL | METH_KEYWORDS` function: `f(self, args, nargs, kwnames)`.
pub type PyCFunctionFastWithKeywords = Option<
    unsafe extern "C" fn(
        *mut PyObject,
        *const *mut PyObject,
        Py_ssize_t,
        *mut PyObject,
    ) -> *mut PyObject,
>;

/// `METH_METHOD | METH_FASTCALL | METH_KEYWORDS` function: `f(self, defining_class, args, nargs, kwnames)`.
pub type PyCMethod = Option<
    unsafe extern "C" fn(
        *mut PyObject,
        *mut PyTypeObject,
        *const *mut PyObject,
        Py_ssize_t,
        *mut PyObject,
    ) -> *mut PyObject,
>;

/// Method table entry.
#[repr(C)]
pub struct PyMethodDef {
    /// Method name.
    pub ml_name: *const c_char,
    /// Implementation, cast according to `ml_flags`.
    pub ml_meth: PyCFunction,
    /// `METH_*` calling convention bits.
    pub ml_flags: c_int,
    /// Docstring, or NULL.
    pub ml_doc: *const c_char,
}

impl PyMethodDef {
    /// All-null entry terminating a table.
    pub const SENTINEL: Self = Self {
        ml_name: core::ptr::null(),
        ml_meth: None,
        ml_flags: 0,
        ml_doc: core::ptr::null(),
    };
}

/// Builtin function or method object.
#[repr(C)]
pub struct PyCFunctionObject {
    /// Object header.
    pub ob_base: PyObject,
    /// Method definition.
    pub m_ml: *mut PyMethodDef,
    /// Bound `self`, or NULL.
    pub m_self: *mut PyObject,
    /// `__module__` value.
    pub m_module: *mut PyObject,
    /// Weak references.
    pub m_weakreflist: *mut PyObject,
    /// Vectorcall entry.
    pub vectorcall: vectorcallfunc,
}

/// Builtin method that knows its defining class (`METH_METHOD`).
#[repr(C)]
pub struct PyCMethodObject {
    /// Function object.
    pub func: PyCFunctionObject,
    /// Defining class.
    pub mm_class: *mut PyTypeObject,
}

/// Arguments passed as a tuple.
pub const METH_VARARGS: c_int = 0x0001;
/// Keyword arguments passed too.
pub const METH_KEYWORDS: c_int = 0x0002;
/// No arguments.
pub const METH_NOARGS: c_int = 0x0004;
/// Exactly one positional argument.
pub const METH_O: c_int = 0x0008;
/// Method receives the type (`classmethod`).
pub const METH_CLASS: c_int = 0x0010;
/// Method receives no `self` (`staticmethod`).
pub const METH_STATIC: c_int = 0x0020;
/// Method replaces an existing slot wrapper.
pub const METH_COEXIST: c_int = 0x0040;
/// Arguments passed as a C array.
pub const METH_FASTCALL: c_int = 0x0080;
/// Stackless flag (0 outside Stackless builds).
pub const METH_STACKLESS: c_int = 0x0000;
/// Method receives its defining class.
pub const METH_METHOD: c_int = 0x0200;
