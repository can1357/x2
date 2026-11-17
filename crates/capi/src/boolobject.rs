//! `PyBool_FromLong`: the static `True` and `False` objects (immortal; `Py_Is*` and the
//! structs themselves are Core's, in `statics.rs`).

use core::ffi::c_long;

use crate::ffi::PyObject;
use crate::statics;

/// `PyBool_FromLong`: `True` for non-zero, else `False` (new references to immortal statics).
#[unsafe(no_mangle)]
pub extern "C" fn PyBool_FromLong(value: c_long) -> *mut PyObject {
    if value != 0 {
        statics::true_object()
    } else {
        statics::false_object()
    }
}
