//! `float` and `complex` object layouts.

use super::object::PyObject;

/// Complex number value.
#[repr(C)]
pub struct Py_complex {
    /// Real part.
    pub real: f64,
    /// Imaginary part.
    pub imag: f64,
}

/// `float` object.
#[repr(C)]
pub struct PyFloatObject {
    /// Object header.
    pub ob_base: PyObject,
    /// Value.
    pub ob_fval: f64,
}

/// `complex` object.
#[repr(C)]
pub struct PyComplexObject {
    /// Object header.
    pub ob_base: PyObject,
    /// Value.
    pub cval: Py_complex,
}

