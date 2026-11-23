//! Sets and frozensets: the `setobject.h` family, `_PySet_NextEntry(Ref)` and the `Set`
//! mirror kind (`docs/contracts/capi.md` §4.3, area W11).
//!
//! The elements live in the x2 set; the mirror is header-sized storage with CPython's
//! `sizeof(PySetObject)` and no live fields. `_PySet_NextEntry` pins the key it lends on the
//! set mirror under its slot index (§5.1).
//!
//! `PySet_Add` fills a frozenset only while C holds its single reference: x2 cannot see
//! references held by Python code, so the check is the mirror's count alone (ADR 0058).

use core::ffi::c_int;

use abi::Value;
use objects::set::{self, Set};
use objects::{BuiltinType, Exc, Gc, PyResult, Raised, Rt, call, container};

use crate::ffi::{Py_hash_t, Py_ssize_t, PyObject};
use crate::mirror::{self, KindOps, MirrorKind};
use crate::pins::PinKey;
use crate::refcnt;

/// One `setentry` of `PySetObject`'s small table.
#[repr(C)]
struct SetEntry {
    _key: *mut PyObject,
    _hash: Py_hash_t,
}

/// `PySet_MINSIZE`.
const SMALL_TABLE: usize = 8;

/// `PySetObject` (`capi/include/cpython/setobject.h`): CPython's size, private fields.
#[repr(C)]
struct PySetObject {
    ob_base: PyObject,
    _x2_fill: Py_ssize_t,
    _x2_used: Py_ssize_t,
    _x2_mask: Py_ssize_t,
    _x2_table: *mut SetEntry,
    _x2_hash: Py_hash_t,
    _x2_finger: Py_ssize_t,
    _x2_smalltable: [SetEntry; SMALL_TABLE],
    _x2_weakreflist: *mut PyObject,
}

/// The source file CPython names in its `bad argument to internal function` errors.
const FILE: &str = "Objects/setobject.c";

/// CPython's `PyErr_BadInternalCall()` at `line` of `setobject.c`.
fn bad_call(rt: &mut Rt, line: u32) -> Raised {
    rt.raise(
        Exc::SystemError,
        format!("{FILE}:{line}: bad argument to internal function"),
    )
}

/// The x2 value of a set or frozenset (`PyAnySet_Check`), else `SystemError` at `line`.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn any_set(rt: &mut Rt, op: *mut PyObject, line: u32) -> PyResult<Value> {
    if op.is_null() {
        return Err(bad_call(rt, line));
    }
    // SAFETY: forwarded caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    if set::len_any(value).is_none() {
        return Err(bad_call(rt, line));
    }
    Ok(value)
}

/// The mutable set behind `op` (`PySet_Check`), else `SystemError` at `line`.
///
/// # Safety
/// As for [`any_set`].
unsafe fn mutable_set(rt: &mut Rt, op: *mut PyObject, line: u32) -> PyResult<Gc<Set>> {
    if op.is_null() {
        return Err(bad_call(rt, line));
    }
    // SAFETY: forwarded caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    Gc::<Set>::downcast(value).ok_or_else(|| bad_call(rt, line))
}

/// The value of a non-null key argument, else `SystemError` at `line`.
///
/// # Safety
/// As for [`any_set`].
unsafe fn key_of(rt: &mut Rt, key: *mut PyObject, line: u32) -> PyResult<Value> {
    if key.is_null() {
        return Err(bad_call(rt, line));
    }
    // SAFETY: forwarded caller contract.
    unsafe { mirror::value(rt, key) }
}

// ---- the Set kind -------------------------------------------------------------------------

const fn kind_size(_rt: &Rt, _value: Value) -> usize {
    size_of::<PySetObject>()
}

#[expect(clippy::unnecessary_wraps, reason = "the `KindOps::init` signature")]
const unsafe fn kind_init(_rt: &mut Rt, _op: *mut PyObject, _value: Value) -> PyResult<()> {
    Ok(())
}

static SET_OPS: KindOps = KindOps {
    size: kind_size,
    init: kind_init,
    bind: None,
    refresh: None,
    clear: None,
    live_size: None,
    set_live_size: None,
};

/// Registers the `Set` kind.
pub(crate) fn init() {
    // SAFETY: called by `crate::init` on the interpreter thread.
    unsafe { mirror::register_kind(MirrorKind::Set, &SET_OPS) };
}

// ---- the set API ----------------------------------------------------------------------------

/// `PySet_New`: a new set of `iterable`'s elements (empty for NULL).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySet_New(iterable: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        let created = set::new(rt)?;
        if !iterable.is_null() {
            // SAFETY: a valid object.
            let source = unsafe { mirror::value(rt, iterable) }?;
            let target = Gc::<Set>::downcast(created).expect("a new set");
            set::update(rt, target, source)?;
        }
        Ok(created)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyFrozenSet_New`: a new frozenset of `iterable`'s elements (empty for NULL); always a new
/// object, so C may fill it with `PySet_Add`.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrozenSet_New(iterable: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        let class = rt.ty(BuiltinType::FrozenSet).value(rt);
        if iterable.is_null() {
            return call::call(rt, class, &[], Value::NONE);
        }
        // SAFETY: a valid object.
        let source = unsafe { mirror::value(rt, iterable) }?;
        // An iterator over the source: `frozenset(frozenset)` would return its argument.
        let iterator = container::iter(rt, source)?;
        call::call(rt, class, &[iterator], Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PySet_Size`: the number of elements, or -1 with `SystemError` for a non-set.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySet_Size(anyset: *mut PyObject) -> Py_ssize_t {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result =
        unsafe { any_set(rt, anyset, 3042) }.map(|value| set::len_any(value).unwrap_or(0) as isize);
    mirror::ret_ssize(result)
}

/// `PySet_Clear`: removes every element of a set.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySet_Clear(op: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { mutable_set(rt, op, 3052) }.map(|target| set::clear(rt, target));
    mirror::ret_int(result)
}

/// `PySet_Contains`: 1 when `key` is an element, 0 when not, -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySet_Contains(anyset: *mut PyObject, key: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let target = unsafe { any_set(rt, anyset, 3069) }?;
        // SAFETY: as above.
        let key = unsafe { key_of(rt, key, 3069) }?;
        set::contains_any(rt, target, key)
    })();
    mirror::ret_bool(result)
}

/// `PySet_Discard`: removes `key`; 1 when it was an element, 0 when not, -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySet_Discard(op: *mut PyObject, key: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let target = unsafe { mutable_set(rt, op, 3086) }?;
        // SAFETY: as above.
        let key = unsafe { key_of(rt, key, 3086) }?;
        set::discard(rt, target, key)
    })();
    mirror::ret_bool(result)
}

/// `PySet_Add`: adds `key` to a set, or to a frozenset C holds the only reference to.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySet_Add(anyset: *mut PyObject, key: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let target = unsafe { any_set(rt, anyset, 3121) }?;
        // SAFETY: a valid object.
        if Gc::<Set>::downcast(target).is_none() && unsafe { refcnt::count(anyset) } != 1 {
            return Err(bad_call(rt, 3121));
        }
        // SAFETY: forwarded caller contract.
        let key = unsafe { key_of(rt, key, 3121) }?;
        set::add_any(rt, target, key)
    })();
    mirror::ret_int(result)
}

/// `PySet_Pop`: removes and returns an arbitrary element (new reference); `KeyError` when
/// empty.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySet_Pop(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { mutable_set(rt, op, 3162) }.and_then(|target| set::pop(rt, target));
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// The `_PySet_NextEntry` walk: the next element after `*pos` and its hash, `*pos` advanced;
/// `Ok(None)` at the end.
unsafe fn next_entry(
    rt: &mut Rt,
    op: *mut PyObject,
    pos: *mut Py_ssize_t,
) -> PyResult<Option<(usize, Value, i64)>> {
    // SAFETY: forwarded caller contract.
    let target = unsafe { any_set(rt, op, 3131) }?;
    // SAFETY: a valid position pointer (caller contract).
    let start = unsafe { *pos };
    let mut cursor = usize::try_from(start).unwrap_or(usize::MAX);
    let Some((key, hash)) = set::next_entry(target, &mut cursor) else {
        return Ok(None);
    };
    // SAFETY: as above.
    unsafe { *pos = cursor as Py_ssize_t };
    Ok(Some((cursor - 1, key, hash)))
}

/// `_PySet_NextEntry`: 1 with the next element (borrowed) and its hash, 0 at the end, -1 for a
/// non-set.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PySet_NextEntry(
    op: *mut PyObject,
    pos: *mut Py_ssize_t,
    key: *mut *mut PyObject,
    hash: *mut Py_hash_t,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    match unsafe { next_entry(rt, op, pos) } {
        Ok(Some((slot, element, element_hash))) => {
            // SAFETY: `op` is the set's mirror.
            let borrowed = unsafe { mirror::borrow_in(rt, op, PinKey::Index(slot), element) };
            if borrowed.is_null() {
                return -1;
            }
            // SAFETY: valid output pointers (caller contract).
            unsafe {
                key.write(borrowed);
                hash.write(element_hash as Py_hash_t);
            }
            1
        }
        Ok(None) => 0,
        Err(_) => -1,
    }
}

/// `_PySet_Update`: adds every element of `iterable` to a set; 0, or -1 with the error
/// (`SystemError` for a non-set). CPython declares it in an internal header but exports it;
/// numba's generated code calls it for reflected sets.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PySet_Update(op: *mut PyObject, iterable: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let target = unsafe { mutable_set(rt, op, 3172) }?;
        // SAFETY: forwarded caller contract.
        let source = unsafe { key_of(rt, iterable, 3172) }?;
        set::update(rt, target, source)
    })();
    mirror::ret_int(result)
}

/// `_PySet_NextEntryRef`: [`_PySet_NextEntry`] with a new reference to the element.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PySet_NextEntryRef(
    op: *mut PyObject,
    pos: *mut Py_ssize_t,
    key: *mut *mut PyObject,
    hash: *mut Py_hash_t,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    match unsafe { next_entry(rt, op, pos) } {
        Ok(Some((_, element, element_hash))) => {
            // SAFETY: after init.
            let element = unsafe { mirror::new_ref(rt, element) };
            if element.is_null() {
                return -1;
            }
            // SAFETY: valid output pointers (caller contract).
            unsafe {
                key.write(element);
                hash.write(element_hash as Py_hash_t);
            }
            1
        }
        Ok(None) => 0,
        Err(_) => -1,
    }
}
