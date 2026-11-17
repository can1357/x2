//! Struct sequence type descriptions.

use core::ffi::{c_char, c_int};

/// Struct sequence field description.
#[repr(C)]
pub struct PyStructSequence_Field {
    /// Field name, or `PyStructSequence_UnnamedField`.
    pub name: *const c_char,
    /// Docstring.
    pub doc: *const c_char,
}

impl PyStructSequence_Field {
    /// All-null entry terminating a table.
    pub const SENTINEL: Self = Self {
        name: core::ptr::null(),
        doc: core::ptr::null(),
    };
}

/// Struct sequence type description.
#[repr(C)]
pub struct PyStructSequence_Desc {
    /// Qualified type name.
    pub name: *const c_char,
    /// Docstring.
    pub doc: *const c_char,
    /// NULL-name-terminated field array.
    pub fields: *mut PyStructSequence_Field,
    /// Number of fields visible in the tuple.
    pub n_in_sequence: c_int,
}

