//! Reference counts and object identity: the exported `Py_IncRef`/`Py_DecRef`/`_Py_Dealloc`
//! family, `Py_SIZE`/`Py_TYPE`, and the Rust helpers with the inline header semantics.
//!
//! On the 64-bit GIL layout the count is the low 32 bits of the `ob_refcnt` word (the upper
//! half holds `ob_overflow` and `ob_flags`). `Py_INCREF` leaves counts at or above
//! `_Py_IMMORTAL_INITIAL_REFCNT` alone; `Py_DECREF` leaves counts whose top bit is set alone
//! (immortal) and calls [`_Py_Dealloc`] at zero (`docs/contracts/capi.md` §6, §10.2).

#![expect(
    clippy::used_underscore_items,
    reason = "CPython C API names start with an underscore"
)]

use core::ffi::{CStr, c_char, c_int};
use core::ptr::NonNull;

use objects::Rt;

use crate::ffi::{_Py_IMMORTAL_INITIAL_REFCNT, Py_ssize_t, PyObject, PyTypeObject, PyVarObject};
use crate::mirror::{self, HEAD_TAG_OBJECT, HEAD_TAG_RAW, MirrorFlags};
use crate::statics;

/// The count (low 32 bits of the word).
///
/// # Safety
/// `op` is a valid object.
#[inline]
pub const unsafe fn count(op: *mut PyObject) -> u32 {
    // SAFETY: a valid object's header is readable (caller contract).
    unsafe { (*op).ob_refcnt as u64 as u32 }
}

/// Replaces the count, keeping `ob_overflow` and `ob_flags`.
///
/// # Safety
/// `op` is a valid object.
#[inline]
pub const unsafe fn set_count(op: *mut PyObject, count: u32) {
    // SAFETY: a valid object's header is writable (caller contract).
    unsafe {
        let word = (*op).ob_refcnt as u64;
        (*op).ob_refcnt = ((word & !0xFFFF_FFFF) | count as u64) as Py_ssize_t;
    }
}

/// `_Py_IsImmortal`: the count's top bit is set.
///
/// # Safety
/// `op` is a valid object.
#[inline]
pub const unsafe fn is_immortal(op: *mut PyObject) -> bool {
    // SAFETY: forwarded caller contract.
    (unsafe { count(op) } as i32) < 0
}

/// `Py_INCREF`.
///
/// # Safety
/// `op` is a valid object.
#[inline]
pub const unsafe fn incref(op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    let current = unsafe { count(op) };
    if current >= _Py_IMMORTAL_INITIAL_REFCNT as u32 {
        return;
    }
    // SAFETY: forwarded caller contract.
    unsafe { set_count(op, current + 1) };
}

/// `Py_DECREF`: may run [`_Py_Dealloc`].
///
/// # Safety
/// `op` is a valid object the caller owns a reference to; on the interpreter thread.
#[inline]
pub unsafe fn decref(op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe {
        let current = count(op);
        if (current as i32) < 0 {
            return;
        }
        set_count(op, current - 1);
        if current == 1 {
            if mirror::has_head(op) {
                let head = mirror::head(op);
                if (*head).tag == HEAD_TAG_OBJECT && (*head).flags & MirrorFlags::BOUND != 0 {
                    return;
                }
            }
            _Py_Dealloc(op);
        }
    }
}

/// Releases a reference to a still-bound object. A zero count leaves it bound; the GC,
/// not `_Py_Dealloc`, owns the binding's lifetime.
///
/// # Safety
/// `op` is a headed object with `BOUND` set and the caller owns a reference.
#[inline]
pub(crate) const unsafe fn decref_bound(op: *mut PyObject) {
    // SAFETY: valid object and owned reference (caller contract).
    unsafe {
        let current = count(op);
        if (current as i32) >= 0 {
            set_count(op, current - 1);
        }
    }
}

/// `Py_XDECREF`.
///
/// # Safety
/// As for [`decref`], or `op` is null.
#[inline]
pub unsafe fn xdecref(op: *mut PyObject) {
    if !op.is_null() {
        // SAFETY: forwarded caller contract.
        unsafe { decref(op) };
    }
}

/// Makes a headed object immortal (count `_Py_IMMORTAL_INITIAL_REFCNT`, flag `IMMORTAL`).
///
/// # Safety
/// `op` is a valid object.
pub unsafe fn make_immortal(op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe {
        set_count(op, _Py_IMMORTAL_INITIAL_REFCNT as u32);
        if mirror::has_head(op) {
            (*mirror::head(op)).flags |= MirrorFlags::IMMORTAL;
        }
    }
}

/// `_Py_Dealloc`: the count of `op` reached zero (`docs/contracts/capi.md` §10.2).
///
/// # Safety
/// `op` is a valid object whose count is zero; on the interpreter thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_Dealloc(op: *mut PyObject) {
    // SAFETY: exported-function contract.
    unsafe {
        if op.is_null() || !mirror::has_head(op) {
            return;
        }
        let head = mirror::head(op);
        match (*head).tag {
            HEAD_TAG_OBJECT => {}
            HEAD_TAG_RAW => {
                crate::fatal("_Py_Dealloc of a PyObject_Malloc block that is not an object")
            }
            _ => crate::fatal("_Py_Dealloc of a freed object"),
        }
        let flags = (*head).flags;
        if flags & (MirrorFlags::DEALLOC | MirrorFlags::BOUND | MirrorFlags::QUEUED) != 0 {
            return;
        }
        if flags & MirrorFlags::IMMEDIATE != 0 {
            if flags & MirrorFlags::FRESH != 0 {
                // Only the C caller ever held it (CPython frees it here too).
                mirror::retire_immediate_fresh(op);
            } else {
                crate::gc_hooks::defer_drain(op);
            }
            return;
        }
        // One lookup for the whole deallocation: the companion stays installed while this
        // attachment runs, and every access below is short (nested deallocations use their
        // own short accesses in between).
        let data: *mut crate::ThreadData = crate::thread_data();
        if (*data).dealloc_depth >= TRASHCAN_DEPTH {
            // Deep chains (nested tuple mirrors, linked C objects) are freed iteratively by the
            // outermost deallocation, as CPython's trashcan does: no native recursion.
            (*head).flags |= MirrorFlags::DEALLOC;
            (*data).trash.push(NonNull::new_unchecked(op));
            return;
        }
        (*data).dealloc_depth += 1;
        let rt = crate::rt();
        dealloc_now(rt, op);
        if (*data).dealloc_depth == 1 && !(*data).trash.is_empty() {
            empty_trash(rt);
        }
        (*data).dealloc_depth -= 1;
    }
}

/// Nesting of `_Py_Dealloc` calls beyond which a deallocation is deferred to the outermost
/// one (CPython's `Py_TRASHCAN`).
const TRASHCAN_DEPTH: u32 = 64;

/// Frees `op` (count zero, unbound, not queued) through its kind or its C deallocator.
///
/// # Safety
/// As for [`_Py_Dealloc`].
unsafe fn dealloc_now(rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        if (*mirror::head(op)).flags & MirrorFlags::NATIVE != 0 {
            mirror::dealloc_native(rt, op);
        } else {
            mirror::free_mirror(rt, op);
        }
    }
}

/// Services deferred deallocations inherited from a thread that will not resume.
pub(crate) fn drain_trash(rt: &mut Rt) -> bool {
    // SAFETY: called with the GIL, after checking this thread has trash to drain.
    let data = unsafe { crate::thread_data() };
    if data.dealloc_depth != 0 {
        return false;
    }
    data.dealloc_depth = 1;
    // SAFETY: the outermost deallocator owns this thread's trash list.
    unsafe { empty_trash(rt) };
    // SAFETY: called with the GIL; nested deallocations have now returned.
    unsafe { crate::thread_data() }.dealloc_depth = 0;
    true
}

/// Runs the outermost deallocator's deferred work.
///
/// # Safety
/// The caller holds the GIL and is the outermost deallocator for this attachment.
unsafe fn empty_trash(rt: &mut Rt) {
    // SAFETY: queued objects stay allocated until removed by the outermost deallocator.
    unsafe {
        while let Some(next) = crate::thread_data().trash.pop() {
            let op = next.as_ptr();
            if count(op) == 0 {
                dealloc_now(rt, op);
            } else {
                (*mirror::head(op)).flags &= !MirrorFlags::DEALLOC;
            }
        }
    }
}

/// `Py_IncRef`: `Py_XINCREF`.
///
/// # Safety
/// `op` is null or a valid object.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn Py_IncRef(op: *mut PyObject) {
    if !op.is_null() {
        // SAFETY: valid object (caller contract).
        unsafe { incref(op) };
    }
}

/// `Py_DecRef`: `Py_XDECREF`.
///
/// # Safety
/// `op` is null or a valid object the caller owns a reference to.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_DecRef(op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe { xdecref(op) };
}

/// `_Py_IncRef`: `Py_INCREF` of a non-null object (limited API 3.12+ and abi3t).
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn _Py_IncRef(op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe { incref(op) };
}

/// `_Py_DecRef`: `Py_DECREF` of a non-null object (limited API 3.12+ and abi3t).
///
/// # Safety
/// `op` is a valid object the caller owns a reference to.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_DecRef(op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe { decref(op) };
}

/// `Py_NewRef`: a new reference to `op`.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn Py_NewRef(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { incref(op) };
    op
}

/// `Py_XNewRef`: a new reference to `op`, or null.
///
/// # Safety
/// `op` is null or a valid object.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn Py_XNewRef(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { Py_IncRef(op) };
    op
}

/// `Py_REFCNT`: the count C references hold (`docs/contracts/capi.md` §6).
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn Py_REFCNT(op: *mut PyObject) -> Py_ssize_t {
    // SAFETY: forwarded caller contract.
    unsafe { count(op) as Py_ssize_t }
}

/// `_Py_SetRefcnt` (`Py_SET_REFCNT`): immortal objects keep their count; counts beyond 32 bits
/// make the object immortal. Does not deallocate.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_SetRefcnt(op: *mut PyObject, refcnt: Py_ssize_t) {
    // SAFETY: forwarded caller contract.
    unsafe {
        if is_immortal(op) {
            return;
        }
        match u32::try_from(refcnt) {
            Ok(value) if value < _Py_IMMORTAL_INITIAL_REFCNT as u32 => set_count(op, value),
            _ => make_immortal(op),
        }
    }
}

/// `_Py_NegativeRefcount`: reports a count that went below zero and aborts.
///
/// # Safety
/// `filename` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_NegativeRefcount(
    filename: *const c_char,
    lineno: c_int,
    op: *mut PyObject,
) {
    let file = if filename.is_null() {
        String::from("?")
    } else {
        // SAFETY: NUL-terminated (caller contract).
        unsafe { CStr::from_ptr(filename) }
            .to_string_lossy()
            .into_owned()
    };
    crate::fatal(&format!(
        "{file}:{lineno}: object at {op:p} has negative ref count"
    ));
}

/// `Py_SIZE`: `ob_size`, or the live length of a `LIVE_SIZE` mirror.
///
/// # Safety
/// `op` is a valid variable-size object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_SIZE(op: *mut PyObject) -> Py_ssize_t {
    // SAFETY: forwarded caller contract.
    unsafe {
        if mirror::flags_of(op) & MirrorFlags::LIVE_SIZE != 0
            && let Some(ops) = mirror::kind_ops((*mirror::head(op)).kind)
            && let Some(live_size) = ops.live_size
        {
            return live_size(crate::rt(), op);
        }
        (*op.cast::<PyVarObject>()).ob_size
    }
}

/// `Py_SET_SIZE`: writes `ob_size`, or resizes a `LIVE_SIZE` mirror.
///
/// # Safety
/// `op` is a valid variable-size object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_SET_SIZE(op: *mut PyVarObject, size: Py_ssize_t) {
    let object = op.cast::<PyObject>();
    // SAFETY: forwarded caller contract.
    unsafe {
        if mirror::flags_of(object) & MirrorFlags::LIVE_SIZE != 0
            && let Some(ops) = mirror::kind_ops((*mirror::head(object)).kind)
            && let Some(set_live_size) = ops.set_live_size
        {
            set_live_size(crate::rt(), object, size);
            return;
        }
        (*op).ob_size = size;
    }
}

/// `Py_TYPE`: the object's type (borrowed).
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_TYPE(op: *mut PyObject) -> *mut PyTypeObject {
    // SAFETY: forwarded caller contract.
    unsafe { (*op).ob_type }
}

/// `Py_IS_TYPE`: 1 when the object's type is exactly `ty`.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_IS_TYPE(op: *mut PyObject, ty: *mut PyTypeObject) -> c_int {
    // SAFETY: forwarded caller contract.
    c_int::from(unsafe { (*op).ob_type } == ty)
}

/// `Py_Is`: identity of two C objects.
#[unsafe(no_mangle)]
pub extern "C" fn Py_Is(x: *mut PyObject, y: *mut PyObject) -> c_int {
    c_int::from(x == y)
}

/// `Py_IsNone`: 1 for `Py_None`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_IsNone(x: *mut PyObject) -> c_int {
    c_int::from(x == statics::none())
}

/// `Py_IsTrue`: 1 for `Py_True`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_IsTrue(x: *mut PyObject) -> c_int {
    c_int::from(x == statics::true_object())
}

/// `Py_IsFalse`: 1 for `Py_False`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_IsFalse(x: *mut PyObject) -> c_int {
    c_int::from(x == statics::false_object())
}

/// `PyUnstable_Object_IsUniquelyReferenced`: count 1 and no x2 identity (x2 references are
/// not counted, so bound objects never qualify).
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_Object_IsUniquelyReferenced(op: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    let (count, flags) = unsafe { (count(op), mirror::flags_of(op)) };
    c_int::from(count == 1 && flags & MirrorFlags::BOUND == 0)
}

/// `PyUnstable_Object_IsUniqueReferencedTemporary`: always 0 (no stack temporaries are known).
#[unsafe(no_mangle)]
pub const extern "C" fn PyUnstable_Object_IsUniqueReferencedTemporary(_op: *mut PyObject) -> c_int {
    0
}

/// `PyUnstable_Object_EnableDeferredRefcount`: 0 (deferred counting does not exist here).
#[unsafe(no_mangle)]
pub const extern "C" fn PyUnstable_Object_EnableDeferredRefcount(_op: *mut PyObject) -> c_int {
    0
}

/// `PyUnstable_IsImmortal`: 1 for immortal objects.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_IsImmortal(op: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    c_int::from(unsafe { is_immortal(op) })
}

/// `PyUnstable_SetImmortal`: makes the object immortal; 1.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_SetImmortal(op: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { make_immortal(op) };
    1
}

/// `PyUnstable_TryIncRef`: adds a reference unless the count is zero; 1 when it did.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn PyUnstable_TryIncRef(op: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe {
        if count(op) == 0 {
            return 0;
        }
        incref(op);
    }
    1
}

/// `PyUnstable_EnableTryIncRef`: nothing to prepare in the GIL build.
#[unsafe(no_mangle)]
pub const extern "C" fn PyUnstable_EnableTryIncRef(_op: *mut PyObject) {}
