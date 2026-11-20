//! Statically allocated C objects: `None`, `True`, `False`, `Ellipsis`, `NotImplemented`, the
//! small ints −5…1024, and `Py_GetConstant`.
//!
//! They have no head, carry `_Py_STATICALLY_ALLOCATED_FLAG | _Py_IMMORTAL_FLAGS` in `ob_flags`
//! and the immortal count, so inline reference counting never touches them. Their `ob_type`
//! is set by [`init`] from the type bridge.

#![expect(
    clippy::used_underscore_items,
    reason = "CPython C API names start with an underscore"
)]

use core::ffi::c_uint;
use core::ptr::null_mut;

use abi::Value;
use objects::{Exc, PyResult, Rt};

use crate::ffi::{_Py_STATIC_IMMORTAL_INITIAL_REFCNT, PyObject};
use crate::{mirror, refcnt};

/// The layout CPython 3.15 gives `PyLongObject` (`_Py_TrueStruct`, the small ints): header,
/// `lv_tag`, one 30-bit digit.
#[repr(C)]
pub struct StaticLong {
    /// Object header.
    pub ob_base: PyObject,
    /// CPython's tag: digit count shifted by 3, sign in the low bits (0 positive, 1 zero,
    /// 2 negative).
    pub lv_tag: usize,
    /// The single digit (absolute value).
    pub ob_digit: u32,
}

impl StaticLong {
    /// A static int or bool, with the small-int bit set only for cached ints.
    const fn new(value: i64, small_int: bool) -> Self {
        let (tag, digit) = if value == 0 {
            (1, 0)
        } else if value > 0 {
            (1 << 3, value as u32)
        } else {
            ((1 << 3) | 2, value.unsigned_abs() as u32)
        };
        Self {
            ob_base: STATIC_HEAD,
            lv_tag: tag | ((small_int as usize) << 2),
            ob_digit: digit,
        }
    }
}

/// The header of a static object before [`init`] sets its type.
const STATIC_HEAD: PyObject = PyObject {
    ob_refcnt: _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
    ob_type: null_mut(),
};

/// Smallest static int.
pub const SMALL_MIN: i64 = -5;
/// Largest static int.
pub const SMALL_MAX: i64 = 1024;
/// Number of static ints.
const SMALL_COUNT: usize = (SMALL_MAX - SMALL_MIN + 1) as usize;

/// `Py_None`.
#[unsafe(no_mangle)]
pub static mut _Py_NoneStruct: PyObject = STATIC_HEAD;

/// `Py_NotImplemented`.
#[unsafe(no_mangle)]
pub static mut _Py_NotImplementedStruct: PyObject = STATIC_HEAD;

/// `Py_Ellipsis`.
#[unsafe(no_mangle)]
pub static mut _Py_EllipsisObject: PyObject = STATIC_HEAD;

/// `Py_True`.
#[unsafe(no_mangle)]
pub static mut _Py_TrueStruct: StaticLong = StaticLong::new(1, false);

/// `Py_False`.
#[unsafe(no_mangle)]
pub static mut _Py_FalseStruct: StaticLong = StaticLong::new(0, false);

/// The static ints −5…1024.
static mut SMALL_INTS: [StaticLong; SMALL_COUNT] = {
    let mut ints = [const { StaticLong::new(0, true) }; SMALL_COUNT];
    let mut index = 0;
    while index < SMALL_COUNT {
        ints[index] = StaticLong::new(index as i64 + SMALL_MIN, true);
        index += 1;
    }
    ints
};

/// `Py_None` as a pointer.
pub fn none() -> *mut PyObject {
    &raw mut _Py_NoneStruct
}

/// `Py_True` as a pointer.
pub fn true_object() -> *mut PyObject {
    (&raw mut _Py_TrueStruct).cast()
}

/// `Py_False` as a pointer.
pub fn false_object() -> *mut PyObject {
    (&raw mut _Py_FalseStruct).cast()
}

/// `Py_Ellipsis` as a pointer.
pub fn ellipsis() -> *mut PyObject {
    &raw mut _Py_EllipsisObject
}

/// `Py_NotImplemented` as a pointer.
pub fn not_implemented() -> *mut PyObject {
    &raw mut _Py_NotImplementedStruct
}

/// The static int of `value`, if it is in −5…1024.
pub fn small_int(value: i64) -> Option<*mut PyObject> {
    if !(SMALL_MIN..=SMALL_MAX).contains(&value) {
        return None;
    }
    let base = (&raw mut SMALL_INTS).cast::<StaticLong>();
    Some(base.wrapping_add((value - SMALL_MIN) as usize).cast())
}

/// The static C object of an immediate value, if it has one.
pub fn static_for(value: Value) -> Option<*mut PyObject> {
    if value.is_none() {
        Some(none())
    } else if value.is_bool() {
        Some(if value.as_bool() {
            true_object()
        } else {
            false_object()
        })
    } else if value.is_ellipsis() {
        Some(ellipsis())
    } else if value.is_not_implemented() {
        Some(not_implemented())
    } else if value.is_int() {
        small_int(value.as_int())
    } else {
        None
    }
}

/// The value of a static singleton or small int, if `op` is one.
pub fn value_of_static(op: *mut PyObject) -> Option<Value> {
    if op == none() {
        return Some(Value::NONE);
    }
    if op == true_object() {
        return Some(Value::TRUE);
    }
    if op == false_object() {
        return Some(Value::FALSE);
    }
    if op == ellipsis() {
        return Some(Value::ELLIPSIS);
    }
    if op == not_implemented() {
        return Some(Value::NOT_IMPLEMENTED);
    }
    let base = (&raw mut SMALL_INTS).addr();
    let offset = op.addr().checked_sub(base)?;
    let index = offset / size_of::<StaticLong>();
    if offset % size_of::<StaticLong>() != 0 || index >= SMALL_COUNT {
        return None;
    }
    Value::int(index as i64 + SMALL_MIN)
}

/// Sets the type of every static object from the type bridge; runs once from [`crate::init`],
/// after the types area's `init`.
pub(crate) fn init(rt: &mut Rt) -> PyResult<()> {
    let mut objects: Vec<(*mut PyObject, Value)> = vec![
        (none(), Value::NONE),
        (true_object(), Value::TRUE),
        (false_object(), Value::FALSE),
        (ellipsis(), Value::ELLIPSIS),
        (not_implemented(), Value::NOT_IMPLEMENTED),
    ];
    for value in SMALL_MIN..=SMALL_MAX {
        if let (Some(op), Some(int)) = (small_int(value), Value::int(value)) {
            objects.push((op, int));
        }
    }
    for (op, value) in objects {
        // SAFETY: called from `init` after the state exists; the statics are valid objects.
        unsafe { (*op).ob_type = mirror::ob_type_of(rt, value)? };
    }
    Ok(())
}

/// `Py_GetConstant`: a new reference to one of the `Py_CONSTANT_*` objects; `SystemError` for an
/// unknown id.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_GetConstant(constant_id: c_uint) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { Py_GetConstantBorrowed(constant_id) }
}

/// `Py_GetConstantBorrowed`: the `Py_CONSTANT_*` object (immortal, so borrowed and new are the
/// same); `SystemError` for an unknown id.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_GetConstantBorrowed(constant_id: c_uint) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let empty = match constant_id {
        0 => return none(),
        1 => return false_object(),
        2 => return true_object(),
        3 => return ellipsis(),
        4 => return not_implemented(),
        5 => return small_int(0).unwrap_or_else(null_mut),
        6 => return small_int(1).unwrap_or_else(null_mut),
        7 => rt.shared().consts.empty_str,
        8 => rt.shared().consts.empty_bytes,
        9 => rt.shared().consts.empty_tuple,
        _ => {
            let _raised = rt.raise(Exc::SystemError, "bad argument to internal function");
            return null_mut();
        }
    };
    // SAFETY: after init.
    let op = unsafe { mirror::new_ref(rt, empty) };
    if !op.is_null() {
        // SAFETY: a valid object; the empty singletons live as long as the runtime.
        unsafe { refcnt::make_immortal(op) };
    }
    op
}
