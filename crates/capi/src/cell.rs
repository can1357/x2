//! Cells: the `cellobject.h` family and the `Cell` mirror kind (`docs/contracts/capi.md`
//! §4.3, area W11).
//!
//! The content lives in the x2 cell (`UNBOUND` when empty); `PyCell_GET` lends it pinned on
//! the cell mirror under `Role::CellContent` (§5.1), and `PyCell_SET` hands the reference
//! that pin held to the caller, as CPython's plain field store does.

use core::ffi::c_int;
use core::ptr::null_mut;

use abi::Value;
use objects::{Exc, Gc, PyResult, Raised, Rt};
use vm::cell::{self, ClosureCell};

use crate::ffi::PyObject;
use crate::mirror::{self, KindOps, MirrorKind};
use crate::pins::{self, PinKey, Role};
use crate::refcnt;

/// `PyCellObject` (`capi/include/cpython/cellobject.h`): CPython's size, a private field.
#[repr(C)]
struct PyCellObject {
    ob_base: PyObject,
    _x2_ref: *mut PyObject,
}

/// CPython's `PyErr_BadInternalCall()` at `line` of `cellobject.c`.
fn bad_call(rt: &mut Rt, line: u32) -> Raised {
    rt.raise(
        Exc::SystemError,
        format!("Objects/cellobject.c:{line}: bad argument to internal function"),
    )
}

/// The x2 cell behind `op`, or `None`.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn cell_of(rt: &mut Rt, op: *mut PyObject) -> PyResult<Option<Gc<ClosureCell>>> {
    if op.is_null() {
        return Ok(None);
    }
    // SAFETY: forwarded caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    Ok(Gc::<ClosureCell>::downcast(value))
}

/// The x2 cell behind `op`, else `SystemError` at `line`.
///
/// # Safety
/// As for [`cell_of`].
unsafe fn checked_cell(rt: &mut Rt, op: *mut PyObject, line: u32) -> PyResult<Gc<ClosureCell>> {
    // SAFETY: forwarded caller contract.
    match unsafe { cell_of(rt, op) }? {
        Some(found) => Ok(found),
        None => Err(bad_call(rt, line)),
    }
}

/// The content value for a C object: `UNBOUND` (empty) for NULL.
///
/// # Safety
/// As for [`cell_of`].
unsafe fn content_of(rt: &mut Rt, value: *mut PyObject) -> PyResult<Value> {
    if value.is_null() {
        return Ok(Value::UNBOUND);
    }
    // SAFETY: forwarded caller contract.
    unsafe { mirror::value(rt, value) }
}

// ---- the Cell kind ------------------------------------------------------------------------

const fn kind_size(_rt: &Rt, _value: Value) -> usize {
    size_of::<PyCellObject>()
}

#[expect(clippy::unnecessary_wraps, reason = "the `KindOps::init` signature")]
const unsafe fn kind_init(_rt: &mut Rt, _op: *mut PyObject, _value: Value) -> PyResult<()> {
    Ok(())
}

static CELL_OPS: KindOps = KindOps {
    size: kind_size,
    init: kind_init,
    bind: None,
    refresh: None,
    clear: None,
    live_size: None,
    set_live_size: None,
};

/// Registers the `Cell` kind.
pub(crate) fn init() {
    // SAFETY: called by `crate::init` on the interpreter thread.
    unsafe { mirror::register_kind(MirrorKind::Cell, &CELL_OPS) };
}

// ---- the cell API ---------------------------------------------------------------------------

/// `PyCell_New`: a new cell holding `value` (borrowed; NULL makes an empty cell).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCell_New(value: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or a valid object.
    let result = unsafe { content_of(rt, value) }
        .and_then(|content| cell::new(rt, content))
        .map(|created| created.value(rt));
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyCell_Get`: the content (new reference), NULL without an exception when empty.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCell_Get(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Ok(found) = (unsafe { checked_cell(rt, op, 59) }) else {
        return null_mut();
    };
    let content = found.get();
    if content.is_unbound() {
        return null_mut();
    }
    // SAFETY: after init.
    unsafe { mirror::new_ref(rt, content) }
}

/// `PyCell_Set`: replaces the content by `value` (borrowed; NULL empties the cell); 0 or -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCell_Set(op: *mut PyObject, value: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let found = unsafe { checked_cell(rt, op, 69) }?;
        // SAFETY: null or a valid object.
        let content = unsafe { content_of(rt, value) }?;
        cell::set_external(rt, found, content);
        Ok(())
    })();
    mirror::ret_int(result)
}

/// `PyCell_GET`: the content (borrowed, pinned on the cell), NULL when empty.
///
/// # Safety
/// Exported-function contract; `op` is a cell.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_CellGet(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Ok(Some(found)) = (unsafe { cell_of(rt, op) }) else {
        return null_mut();
    };
    let content = found.get();
    if content.is_unbound() {
        return null_mut();
    }
    // SAFETY: `op` is the cell's mirror.
    unsafe { mirror::borrow_in(rt, op, PinKey::Role(Role::CellContent), content) }
}

/// `PyCell_SET`: stores `value` (stolen; NULL empties the cell); the reference the cell's
/// pin held to the previous content passes to the caller.
///
/// # Safety
/// Exported-function contract; `op` is a cell.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_CellSet(op: *mut PyObject, value: *mut PyObject) {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let found: PyResult<Option<(Gc<ClosureCell>, Value)>> = (|| {
        // SAFETY: forwarded caller contract.
        let found = unsafe { cell_of(rt, op) }?;
        // SAFETY: null or a valid object.
        let content = unsafe { content_of(rt, value) }?;
        Ok(found.map(|found| (found, content)))
    })();
    // The macro has no error return: a failure leaves its exception pending.
    let Ok(Some((found, content))) = found else {
        // SAFETY: the stolen reference.
        unsafe { refcnt::xdecref(value) };
        return;
    };
    // SAFETY: `op` is the cell's headed mirror; the previous pin is a counted reference.
    unsafe {
        let key = PinKey::Role(Role::CellContent);
        let old = pins::get(op, key);
        if !old.is_null() {
            refcnt::incref(old);
        }
        if value.is_null() {
            pins::remove(op, key);
        } else {
            pins::set(op, key, value);
        }
    }
    cell::set_external(rt, found, content);
}
