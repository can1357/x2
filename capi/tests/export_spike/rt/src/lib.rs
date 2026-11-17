//! Ten C API-shaped symbols the spike binary must export.

use core::ffi::{c_char, c_int, c_long};
use core::sync::atomic::{AtomicI64, Ordering};

static COUNTER: AtomicI64 = AtomicI64::new(0);

/// A function taking and returning integers.
#[unsafe(no_mangle)]
pub extern "C" fn Py_SpikeAdd(a: c_long, b: c_long) -> c_long {
    a + b
}

/// A function with a pointer argument.
///
/// # Safety
/// `text` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_SpikeLength(text: *const c_char) -> c_long {
    // SAFETY: the caller passes a NUL-terminated string.
    unsafe { core::ffi::CStr::from_ptr(text) }.to_bytes().len() as c_long
}

/// A variadic function: sums `count` C ints.
///
/// # Safety
/// The caller passes `count` ints after `count`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_SpikeSum(count: c_int, mut args: ...) -> c_long {
    let mut total = 0;
    for _ in 0..count {
        // SAFETY: the caller passes `count` ints.
        total += c_long::from(unsafe { args.next_arg::<c_int>() });
    }
    total
}

/// Underscore-prefixed private-style name.
#[unsafe(no_mangle)]
pub extern "C" fn _Py_SpikeDealloc(value: c_long) -> c_long {
    COUNTER.fetch_add(value, Ordering::Relaxed);
    COUNTER.load(Ordering::Relaxed)
}

/// `_PyX2_*`-style helper.
#[unsafe(no_mangle)]
pub extern "C" fn _PyX2_SpikeHelper() -> c_int {
    42
}

/// Returns its argument doubled.
#[unsafe(no_mangle)]
pub extern "C" fn PyLong_SpikeDouble(value: c_long) -> c_long {
    value * 2
}

/// A function no Rust code calls.
#[unsafe(no_mangle)]
pub extern "C" fn PyErr_SpikeUnused() -> c_int {
    -1
}

/// A function returning a float.
#[unsafe(no_mangle)]
pub extern "C" fn PyFloat_SpikeHalf(value: f64) -> f64 {
    value / 2.0
}

/// A mutable data symbol (like `PyExc_ValueError`).
#[unsafe(no_mangle)]
pub static mut PySpike_Data: [c_long; 4] = [1, 2, 3, 4];

/// An immutable data symbol (like `_Py_NoneStruct` read-only parts).
#[unsafe(no_mangle)]
pub static PySpike_Const: c_long = 7;

/// Addresses of every exported symbol, so the binary links this crate and LTO keeps them.
pub struct Keep(pub [*const (); 10]);

// SAFETY: the table only holds addresses; nothing is read or written through them here.
unsafe impl Sync for Keep {}

/// The keep table (see `crates/capi/src/exports.rs` for the generated real one).
#[used]
pub static KEEP: Keep = Keep([
    Py_SpikeAdd as *const (),
    PyUnicode_SpikeLength as *const (),
    PyArg_SpikeSum as *const (),
    _Py_SpikeDealloc as *const (),
    _PyX2_SpikeHelper as *const (),
    PyLong_SpikeDouble as *const (),
    PyErr_SpikeUnused as *const (),
    PyFloat_SpikeHalf as *const (),
    (&raw const PySpike_Data).cast::<()>(),
    (&raw const PySpike_Const).cast::<()>(),
]);
