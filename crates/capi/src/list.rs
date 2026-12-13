//! Lists: the `listobject.h` family and the `List` mirror kind (`docs/contracts/capi.md`
//! §4.3, area W11).
//!
//! A list's items live in the x2 list, which Python code may change at any time, so the
//! mirror has no item storage of its own: it is a `LIVE_SIZE` mirror (`Py_SIZE` asks the x2
//! list), and every borrowed item (`PyList_GetItem`, `PyList_GET_ITEM`,
//! `PySequence_Fast_ITEMS`) is pinned on the list mirror under its index (§5.1). A slot C
//! code has not filled yet (`PyList_New(n)`) holds `None` (ADR 0058).
//!
//! The private `_x2_item`/`_x2_allocated` words (`x2_item`/`x2_allocated` here) hold the
//! array `_PyX2_ListItems` returns for `PySequence_Fast_ITEMS`: borrowed pointers, valid
//! until the list changes.
//!
//! `ob_size` holds the length at the mirror's last hand-out or C API change: x2's headers never
//! read it, but `Py_SIZE` of stable-ABI binaries built against CPython's headers (limited API
//! below 3.15) does (ADR 0078).

use core::ffi::c_int;
use core::ptr::{NonNull, null_mut};

use abi::{RootRange, Value};
use objects::list::{self, List};
use objects::{Exc, Gc, PyResult, Raised, Rt, tuple};

use crate::ffi::{Py_ssize_t, PyObject, PyVarObject};
use crate::mirror::{self, KindOps, MirrorFlags, MirrorKind};
use crate::pins::{self, PinKey};
use crate::refcnt;

/// `PyListObject` with x2's private words (`capi/include/cpython/listobject.h`).
#[repr(C)]
struct PyListObject {
    ob_base: PyVarObject,
    /// The `_PyX2_ListItems` array (allocated with `libc::realloc`), or null.
    x2_item: *mut *mut PyObject,
    /// Its capacity in pointers.
    x2_allocated: Py_ssize_t,
}

/// The source file CPython names in its `bad argument to internal function` errors.
const FILE: &str = "Objects/listobject.c";

/// CPython's `PyErr_BadInternalCall()` at `line` of `listobject.c`.
fn bad_call(rt: &mut Rt, line: u32) -> Raised {
    rt.raise(
        Exc::SystemError,
        format!("{FILE}:{line}: bad argument to internal function"),
    )
}

/// The x2 list behind `op` (a list or list-subclass instance), or `None`.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn list_of(rt: &mut Rt, op: *mut PyObject) -> PyResult<Option<Gc<List>>> {
    if op.is_null() {
        return Ok(None);
    }
    // SAFETY: forwarded caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    Ok(Gc::<List>::downcast(value))
}

/// [`list_of`] with the common case first: the bound mirror of a list, read from its head.
///
/// # Safety
/// As for [`list_of`].
#[inline]
unsafe fn list_fast(rt: &mut Rt, op: *mut PyObject) -> PyResult<Option<Gc<List>>> {
    // SAFETY: null or a valid object (caller contract); the head exists when `has_head` says
    // so.
    unsafe {
        if !op.is_null() && mirror::has_head(op) {
            let head = mirror::head(op);
            if (*head).tag == mirror::HEAD_TAG_OBJECT
                && (*head).kind == MirrorKind::List
                && (*head).flags & MirrorFlags::BOUND != 0
            {
                return Ok(Gc::<List>::downcast((*head).value));
            }
        }
        list_of(rt, op)
    }
}

/// The x2 list behind `op`, or `SystemError` (CPython's `PyErr_BadInternalCall` at `line`).
///
/// # Safety
/// As for [`list_of`].
unsafe fn checked_list(rt: &mut Rt, op: *mut PyObject, line: u32) -> PyResult<Gc<List>> {
    // SAFETY: forwarded caller contract.
    match unsafe { list_of(rt, op) }? {
        Some(list) => Ok(list),
        None => Err(bad_call(rt, line)),
    }
}

/// An immediate int argument for the slice entry points.
fn index_value(index: usize) -> Value {
    Value::int(index as i64).unwrap_or(Value::NONE)
}

/// `list[low:high] = values` for indices already clamped to `0..=len`.
fn assign_slice(
    rt: &mut Rt,
    list: Gc<List>,
    low: usize,
    high: usize,
    values: Value,
) -> PyResult<()> {
    list::set_slice(
        rt,
        list,
        index_value(low),
        index_value(high),
        Value::NONE,
        values,
    )
}

/// CPython's `PySequence_Fast(value, message)`: an exact list or tuple as is, anything else
/// as a new list of its items; `TypeError(message)` when it is not iterable.
pub(crate) fn fast_sequence(rt: &mut Rt, value: Value, message: &'static str) -> PyResult<Value> {
    if value.is_list() || value.is_tuple() {
        return Ok(value);
    }
    let iterator = match objects::container::iter(rt, value) {
        Ok(iterator) => iterator,
        Err(_) if rt.catch(Exc::TypeError) => return Err(rt.raise(Exc::TypeError, message)),
        Err(raised) => return Err(raised),
    };
    let items = list::from_slice(rt, &[])?;
    list::extend(
        rt,
        Gc::<List>::downcast(items).expect("a new list"),
        iterator,
    )?;
    Ok(items)
}

/// An empty list value (the right-hand side of a deletion).
fn empty_list(rt: &mut Rt) -> PyResult<Value> {
    list::from_slice(rt, &[])
}

/// CPython's clamping of `PyList_GetSlice`/`PyList_SetSlice` bounds.
fn clamp(low: Py_ssize_t, high: Py_ssize_t, length: usize) -> (usize, usize) {
    let length = length as Py_ssize_t;
    let low = low.clamp(0, length);
    let high = high.clamp(low, length);
    (low as usize, high as usize)
}

// ---- the List kind ------------------------------------------------------------------------

const fn kind_size(_rt: &Rt, _value: Value) -> usize {
    size_of::<PyListObject>()
}

#[expect(clippy::unnecessary_wraps, reason = "the `KindOps::init` signature")]
unsafe fn kind_init(_rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let length = Gc::<List>::downcast(value).map_or(0, list::len);
    // SAFETY: a fresh, bound mirror of the list kind's size (KindOps contract).
    unsafe {
        (*mirror::head(op)).flags |= MirrorFlags::LIVE_SIZE;
        (*op.cast::<PyVarObject>()).ob_size = length as Py_ssize_t;
    }
    Ok(())
}

/// Copies the list's length into `ob_size` when `op` is a `List` mirror (see the module docs).
///
/// # Safety
/// `op` is a valid object.
unsafe fn sync_size(op: *mut PyObject, list: Gc<List>) {
    // SAFETY: a valid object; the head exists when `has_head` says so, and a `List` mirror is
    // at least a `PyVarObject`.
    unsafe {
        if mirror::has_head(op) && (*mirror::head(op)).kind == MirrorKind::List {
            let length = Py_ssize_t::try_from(list::len(list)).unwrap_or(Py_ssize_t::MAX);
            (*op.cast::<PyVarObject>()).ob_size = length;
        }
    }
}

/// Re-reads the length before a hand-out of a cached mirror.
unsafe fn kind_refresh(_rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: a bound list mirror (KindOps contract).
    let value = unsafe { (*mirror::head(op)).value };
    if let Some(list) = Gc::<List>::downcast(value) {
        // SAFETY: as above.
        unsafe { sync_size(op, list) };
    }
}

unsafe fn kind_clear(_rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: a list mirror being released (KindOps contract); the array holds borrowed
    // pointers only (the pins own the references).
    unsafe {
        let fields = op.cast::<PyListObject>();
        let array = core::mem::replace(&mut (*fields).x2_item, null_mut());
        (*fields).x2_allocated = 0;
        if !array.is_null() {
            libc::free(array.cast());
        }
    }
}

/// The current length, 0 for an orphaned or unbound mirror.
unsafe fn live_size(_rt: &mut Rt, op: *mut PyObject) -> isize {
    // SAFETY: a list mirror (KindOps contract).
    let value = unsafe { (*mirror::head(op)).value };
    Gc::<List>::downcast(value).map_or(0, |list| list::len(list) as isize)
}

/// `Py_SET_SIZE` on a list: truncates, or pads with `None` (errors stay pending).
unsafe fn set_live_size(rt: &mut Rt, op: *mut PyObject, size: isize) {
    // SAFETY: a list mirror (KindOps contract).
    let value = unsafe { (*mirror::head(op)).value };
    let Some(list) = Gc::<List>::downcast(value) else {
        return;
    };
    let size = size.max(0) as usize;
    let length = list::len(list);
    if size < length {
        let _ = empty_list(rt).and_then(|empty| assign_slice(rt, list, size, length, empty));
    } else {
        for _ in length..size {
            if list::append(rt, list, Value::NONE).is_err() {
                break;
            }
        }
    }
    // SAFETY: a list mirror (KindOps contract).
    unsafe { sync_size(op, list) };
}

static LIST_OPS: KindOps = KindOps {
    size: kind_size,
    init: kind_init,
    bind: None,
    refresh: Some(kind_refresh),
    clear: Some(kind_clear),
    live_size: Some(live_size),
    set_live_size: Some(set_live_size),
};

/// Registers the `List` kind.
pub(crate) fn init() {
    // SAFETY: called by `crate::init` on the interpreter thread.
    unsafe { mirror::register_kind(MirrorKind::List, &LIST_OPS) };
}

/// A borrowed reference to item `index` of `list`, pinned on `op`.
unsafe fn borrow_item(rt: &mut Rt, op: *mut PyObject, index: usize, item: Value) -> *mut PyObject {
    // SAFETY: after init; `op` is the list's mirror.
    unsafe { mirror::borrow_in(rt, op, PinKey::Index(index), item) }
}

/// Stores `value` (stolen) at `index`, pinning it there; with `transfer`, the reference the
/// slot's previous pin held passes to the caller (`PyList_SET_ITEM` overwrites the slot
/// without releasing it), otherwise it is released. On failure `value` is released.
unsafe fn store(
    rt: &mut Rt,
    op: *mut PyObject,
    list: Gc<List>,
    index: usize,
    value: *mut PyObject,
    transfer: bool,
) -> PyResult<()> {
    let item = if value.is_null() {
        Ok(Value::NONE)
    } else {
        // SAFETY: a valid object the caller handed over.
        unsafe { mirror::value(rt, value) }
    };
    let item = match item {
        Ok(item) => item,
        Err(raised) => {
            // SAFETY: the stolen reference.
            unsafe { refcnt::xdecref(value) };
            return Err(raised);
        }
    };
    if index >= list::len(list) {
        // SAFETY: the stolen reference.
        unsafe { refcnt::xdecref(value) };
        return Err(rt.raise(Exc::IndexError, "list assignment index out of range"));
    }
    // SAFETY: `op` is the list's headed mirror; the previous pin is a counted reference.
    unsafe {
        let old = pins::get(op, PinKey::Index(index));
        if transfer && !old.is_null() {
            refcnt::incref(old);
        }
        if value.is_null() {
            pins::remove(op, PinKey::Index(index));
        } else {
            pins::set(op, PinKey::Index(index), value);
        }
        list::set_item_unchecked(rt, list, index, item);
    }
    Ok(())
}

// ---- the list API ---------------------------------------------------------------------------

/// `PyList_New`: a new list of `size` slots (`None` until C fills them).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_New(size: Py_ssize_t) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if size < 0 {
        let _ = bad_call(rt, 265);
        return null_mut();
    }
    let slots = vec![Value::NONE; size as usize];
    let result = list::from_slice(rt, &slots);
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyList_Size`: the current length, or -1 with `SystemError` for a non-list.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_Size(op: *mut PyObject) -> Py_ssize_t {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    mirror::ret_ssize(unsafe { checked_list(rt, op, 333) }.map(|list| list::len(list) as isize))
}

/// `PyList_GetItem`: item `index` (borrowed, pinned on the list); `IndexError` out of range.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_GetItem(op: *mut PyObject, index: Py_ssize_t) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Ok(list) = (unsafe { checked_list(rt, op, 415) }) else {
        return null_mut();
    };
    let Some(item) = usize::try_from(index)
        .ok()
        .and_then(|index| list::item_at(list, index))
    else {
        let _ = rt.raise(Exc::IndexError, "list index out of range");
        return null_mut();
    };
    // SAFETY: `op` is the list's mirror.
    unsafe { borrow_item(rt, op, index as usize, item) }
}

/// `PyList_GetItemRef`: item `index` (new reference); `TypeError` for a non-list.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_GetItemRef(op: *mut PyObject, index: Py_ssize_t) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let list = match unsafe { list_of(rt, op) } {
        Ok(Some(list)) => list,
        Ok(None) => {
            let _ = rt.raise(Exc::TypeError, "expected a list");
            return null_mut();
        }
        Err(_) => return null_mut(),
    };
    let Some(item) = usize::try_from(index)
        .ok()
        .and_then(|index| list::item_at(list, index))
    else {
        let _ = rt.raise(Exc::IndexError, "list index out of range");
        return null_mut();
    };
    // SAFETY: after init.
    unsafe { mirror::new_ref(rt, item) }
}

/// `PyList_GET_ITEM`: item `index` (borrowed, pinned), NULL out of range (no checks, as the
/// macro).
///
/// # Safety
/// Exported-function contract; `op` is a list.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_ListGetItem(op: *mut PyObject, index: Py_ssize_t) -> *mut PyObject {
    // Fast path for bound list mirrors: statics and existing pins need no `rt()` lookup.
    if !op.is_null()
        // SAFETY: valid object (caller contract).
        && unsafe { mirror::has_head(op) }
    {
        // SAFETY: headed object.
        let head = unsafe { mirror::head(op) };
        // SAFETY: head is valid.
        let (tag, kind, flags, value) =
            unsafe { ((*head).tag, (*head).kind, (*head).flags, (*head).value) };
        if tag == mirror::HEAD_TAG_OBJECT
            && kind == MirrorKind::List
            && flags & MirrorFlags::BOUND != 0
            && let Some(list) = Gc::<List>::downcast(value)
        {
            let Some(item) = usize::try_from(index)
                .ok()
                .and_then(|i| list::item_at(list, i))
            else {
                return null_mut();
            };
            if let Some(fixed) = crate::statics::static_for(item) {
                return fixed;
            }
            // SAFETY: `op` is a valid headed owner.
            if let Some(existing) =
                unsafe { pins::find_same(op, PinKey::Index(index as usize), item) }
            {
                return existing;
            }
            // SAFETY: called by C on the interpreter thread after init.
            let rt = unsafe { crate::rt() };
            // SAFETY: `op` is the list's mirror.
            return unsafe { borrow_item(rt, op, index as usize, item) };
        }
    }
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Ok(Some(list)) = (unsafe { list_fast(rt, op) }) else {
        return null_mut();
    };
    let Some(item) = usize::try_from(index)
        .ok()
        .and_then(|index| list::item_at(list, index))
    else {
        return null_mut();
    };
    // Statics (None, booleans, small ints) are never pinned.
    if let Some(fixed) = crate::statics::static_for(item) {
        return fixed;
    }
    // SAFETY: `op` is the list's mirror.
    unsafe { borrow_item(rt, op, index as usize, item) }
}

/// `PyList_SET_ITEM`: stores `value` (stolen) at `index`; the list's reference to the
/// previous item passes to the caller (no checks, as the macro).
///
/// # Safety
/// Exported-function contract; `op` is a list and `index` in range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_ListSetItem(
    op: *mut PyObject,
    index: Py_ssize_t,
    value: *mut PyObject,
) {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Ok(Some(list)) = (unsafe { list_of(rt, op) }) else {
        // SAFETY: the stolen reference.
        unsafe { refcnt::xdecref(value) };
        return;
    };
    // The macro has no error return: a failure leaves its exception pending.
    // SAFETY: `op` is the list's mirror; the reference is stolen.
    let _ = unsafe { store(rt, op, list, index.max(0) as usize, value, true) };
}

/// `PySequence_Fast_ITEMS` of a list: an array of borrowed items (pinned), valid until the
/// list changes; NULL with an exception on failure.
///
/// # Safety
/// Exported-function contract; `op` is a list.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_ListItems(op: *mut PyObject) -> *mut *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Ok(Some(list)) = (unsafe { list_of(rt, op) }) else {
        return null_mut();
    };
    let length = list::len(list);
    // SAFETY: `op` is the list's headed mirror.
    let fields = op.cast::<PyListObject>();
    // SAFETY: as above.
    let allocated = unsafe { (*fields).x2_allocated } as usize;
    if length > allocated {
        // SAFETY: the array was allocated by this function (or is null).
        let grown = unsafe {
            libc::realloc(
                (*fields).x2_item.cast(),
                length * size_of::<*mut PyObject>(),
            )
        };
        if grown.is_null() {
            let _ = rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
            return null_mut();
        }
        // SAFETY: as above.
        unsafe {
            (*fields).x2_item = grown.cast();
            (*fields).x2_allocated = length as Py_ssize_t;
        }
    }
    for index in 0..length {
        // Borrowing allocates mirrors but runs no Python code, so the list keeps its length.
        let Some(item) = list::item_at(list, index) else {
            break;
        };
        // SAFETY: `op` is the list's mirror.
        let borrowed = unsafe { borrow_item(rt, op, index, item) };
        if borrowed.is_null() {
            return null_mut();
        }
        // SAFETY: the array holds `length` slots.
        unsafe { (*fields).x2_item.add(index).write(borrowed) };
    }
    // SAFETY: as above.
    let array = unsafe { (*fields).x2_item };
    if array.is_null() {
        // An empty list: any well-aligned pointer serves, nothing is read through it.
        return NonNull::<*mut PyObject>::dangling().as_ptr();
    }
    array
}

/// `PyList_SetItem`: stores `value` (stolen, also on failure) at `index`, releasing the
/// previous item; 0 or -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_SetItem(
    op: *mut PyObject,
    index: Py_ssize_t,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let Ok(list) = (unsafe { checked_list(rt, op, 480) }) else {
        // SAFETY: the stolen reference.
        unsafe { refcnt::xdecref(value) };
        return -1;
    };
    if index < 0 {
        // SAFETY: the stolen reference.
        unsafe { refcnt::xdecref(value) };
        let _ = rt.raise(Exc::IndexError, "list assignment index out of range");
        return -1;
    }
    // SAFETY: `op` is the list's mirror; the reference is stolen.
    mirror::ret_int(unsafe { store(rt, op, list, index as usize, value, false) })
}

/// `PyList_Insert`: inserts `item` (borrowed) before `index` (clamped as `list.insert`).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_Insert(
    op: *mut PyObject,
    index: Py_ssize_t,
    item: *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| -> PyResult<()> {
        // SAFETY: forwarded caller contract.
        let list = unsafe { checked_list(rt, op, 534) }?;
        if item.is_null() {
            return Err(bad_call(rt, 508));
        }
        // SAFETY: a valid object.
        let item = unsafe { mirror::value(rt, item) }?;
        list::insert(rt, list, index, item)?;
        // SAFETY: `op` is the list's object.
        unsafe { sync_size(op, list) };
        Ok(())
    })();
    mirror::ret_int(result)
}

/// `PyList_Append`: appends `item` (borrowed).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_Append(op: *mut PyObject, item: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| -> PyResult<()> {
        // SAFETY: forwarded caller contract.
        let list = unsafe { checked_list(rt, op, 569) }?;
        if item.is_null() {
            return Err(bad_call(rt, 569));
        }
        // SAFETY: a valid object.
        let item = unsafe { mirror::value(rt, item) }?;
        list::append(rt, list, item)?;
        // SAFETY: `op` is the list's object.
        unsafe { sync_size(op, list) };
        Ok(())
    })();
    mirror::ret_int(result)
}

/// `PyList_GetSlice`: the items `low..high` (clamped) as a new list.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_GetSlice(
    op: *mut PyObject,
    low: Py_ssize_t,
    high: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let list = unsafe { checked_list(rt, op, 768) }?;
        let (low, high) = clamp(low, high, list::len(list));
        list::get_slice(rt, list, index_value(low), index_value(high), Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyList_SetSlice`: replaces the items `low..high` (clamped) by the items of `items`
/// (borrowed; NULL deletes them).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_SetSlice(
    op: *mut PyObject,
    low: Py_ssize_t,
    high: Py_ssize_t,
    items: *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| -> PyResult<()> {
        // SAFETY: forwarded caller contract.
        let list = unsafe { checked_list(rt, op, 1095) }?;
        let values = if items.is_null() {
            empty_list(rt)?
        } else {
            // SAFETY: a valid object.
            let source = unsafe { mirror::value(rt, items) }?;
            fast_sequence(rt, source, "can only assign an iterable")?
        };
        let (low, high) = clamp(low, high, list::len(list));
        assign_slice(rt, list, low, high, values)?;
        // SAFETY: `op` is the list's object.
        unsafe { sync_size(op, list) };
        Ok(())
    })();
    mirror::ret_int(result)
}

/// `PyList_Sort`: sorts the list in place (`list.sort()` without a key, ignoring overrides).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_Sort(op: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { checked_list(rt, op, 3235) }
        .and_then(|list| list::sort(rt, list, Value::NONE, false));
    mirror::ret_int(result)
}

/// `PyList_Reverse`: reverses the list in place.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_Reverse(op: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let list = unsafe { checked_list(rt, op, 3269) }?;
        let backwards = Value::int(-1).unwrap_or(Value::NONE);
        let reversed = list::get_slice(rt, list, Value::NONE, Value::NONE, backwards)?;
        let length = list::len(list);
        assign_slice(rt, list, 0, length, reversed)
    })();
    mirror::ret_int(result)
}

/// `PyList_AsTuple`: a new tuple of the list's items.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_AsTuple(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let list = unsafe { checked_list(rt, op, 3284) }?;
        let values: Vec<Value> = (0..list::len(list))
            .map_while(|index| list::item_at(list, index))
            .collect();
        let mut roots = RootRange::new(values.as_ptr(), values.len());
        // SAFETY: `roots` and `values` stay put until unlinked below.
        unsafe { rt.thread_mut().link_roots(&raw mut roots) };
        let tuple = tuple::from_slice(rt, &values);
        // SAFETY: linked above.
        unsafe { rt.thread_mut().unlink_roots(&raw mut roots) };
        tuple
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyList_Extend`: appends the items of `iterable` (borrowed).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_Extend(op: *mut PyObject, iterable: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| -> PyResult<()> {
        // SAFETY: forwarded caller contract.
        let list = unsafe { checked_list(rt, op, 1563) }?;
        // SAFETY: null or a valid object.
        let iterable = unsafe { mirror::value(rt, iterable) }?;
        list::extend(rt, list, iterable)?;
        // SAFETY: `op` is the list's object.
        unsafe { sync_size(op, list) };
        Ok(())
    })();
    mirror::ret_int(result)
}

/// `PyList_Clear`: removes every item.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyList_Clear(op: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| -> PyResult<()> {
        // SAFETY: forwarded caller contract.
        let list = unsafe { checked_list(rt, op, 1574) }?;
        let empty = empty_list(rt)?;
        let length = list::len(list);
        assign_slice(rt, list, 0, length, empty)?;
        // SAFETY: `op` is the list's object.
        unsafe { sync_size(op, list) };
        Ok(())
    })();
    mirror::ret_int(result)
}
