//! Tuples and struct sequences: the `tupleobject.h` and `structseq.h` families and the
//! `Tuple` mirror kind (`docs/contracts/capi.md` §4.3, area W11).
//!
//! A tuple mirror keeps CPython's `PyTupleObject` layout: `ob_size` and the materialized
//! `ob_item[]`, each slot an owned reference to the item's C object, so `PyTuple_GET_ITEM`
//! reads memory and its borrowed results live as long as the tuple (ADR 0053). Slots past
//! `ob_size` hold a struct sequence's hidden fields, as in CPython. The private `_x2_hash`
//! word (`x2_hash` here) holds the number of allocated slots.
//!
//! `PyTuple_New(n)` makes a *C-primary* tuple: NULL items, no x2 value until its first
//! crossing, where [`bind`] builds the x2 tuple from the items. Filling the items of a bound
//! tuple's mirror creates the items' mirrors; nested tuples are queued and filled by the
//! outermost fill loop, so arbitrarily deep nesting uses no native recursion.

use core::ffi::{CStr, c_char, c_int, c_ulong};
use core::mem::offset_of;
use core::ptr::{self, NonNull, null_mut};

use abi::{RootRange, Value};
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Exc, Gc, PyResult, Raised, Rt, Type};

use crate::ffi::{
    Py_TPFLAGS_DISALLOW_INSTANTIATION, Py_TPFLAGS_TUPLE_SUBCLASS, Py_hash_t, Py_ssize_t, PyObject,
    PyStructSequence_Desc, PyTypeObject, PyVarObject,
};
use crate::mirror::{self, KindOps, MirrorFlags, MirrorKind};
use crate::refcnt;
use crate::types;

/// `PyTupleObject` with x2's private word (`capi/include/cpython/tupleobject.h`).
#[repr(C)]
pub(crate) struct PyTupleObject {
    /// Header with the item count.
    pub(crate) ob_base: PyVarObject,
    /// Number of allocated `ob_item` slots (visible items plus hidden struct-sequence fields).
    pub(crate) x2_hash: Py_hash_t,
    /// The items (owned references), `x2_hash` of them.
    pub(crate) ob_item: [*mut PyObject; 1],
}

/// Byte offset of `ob_item`.
const ITEMS: usize = offset_of!(PyTupleObject, ob_item);

/// The source file CPython names in its `bad argument to internal function` errors.
const FILE: &str = "Objects/tupleobject.c";

/// CPython's `PyErr_BadInternalCall()` at `line` of `tupleobject.c`.
fn bad_call(rt: &mut Rt, line: u32) -> Raised {
    rt.raise(
        Exc::SystemError,
        format!("{FILE}:{line}: bad argument to internal function"),
    )
}

/// The first item slot of a tuple object.
///
/// # Safety
/// `op` is a tuple-layout object.
#[inline]
pub(crate) const unsafe fn items(op: *mut PyObject) -> *mut *mut PyObject {
    // SAFETY: the items follow the fixed part inside the object (caller contract).
    unsafe { op.byte_add(ITEMS).cast() }
}

/// `ob_size`.
///
/// # Safety
/// `op` is a tuple-layout object.
#[inline]
const unsafe fn size_of_tuple(op: *mut PyObject) -> usize {
    // SAFETY: caller contract.
    unsafe { (*op.cast::<PyVarObject>()).ob_size as usize }
}

/// Allocated item slots: `x2_hash` (set by x2's own allocations and mirrors; struct
/// sequences have hidden slots past `ob_size`), at least `ob_size` (a tuple subtype's
/// `tp_alloc` sets only that).
///
/// # Safety
/// `op` is a tuple-layout object.
#[inline]
const unsafe fn capacity(op: *mut PyObject) -> usize {
    // SAFETY: caller contract.
    let (slots, size) = unsafe {
        (
            (*op.cast::<PyTupleObject>()).x2_hash as usize,
            (*op.cast::<PyVarObject>()).ob_size as usize,
        )
    };
    if slots > size { slots } else { size }
}

/// True when `op` passes `PyTuple_Check` (its type has `Py_TPFLAGS_TUPLE_SUBCLASS`).
///
/// # Safety
/// `op` is null or a valid object.
pub(crate) const unsafe fn is_tuple(op: *mut PyObject) -> bool {
    // SAFETY: valid object and type (caller contract).
    unsafe {
        !op.is_null()
            && !(*op).ob_type.is_null()
            && (*(*op).ob_type).tp_flags & Py_TPFLAGS_TUPLE_SUBCLASS != 0
    }
}

/// `_PyObject_IsUniquelyReferenced` (`docs/contracts/capi.md` §6): one C reference and no x2
/// value that Python code could reach.
///
/// # Safety
/// `op` is a valid object.
pub(crate) unsafe fn uniquely_referenced(op: *mut PyObject) -> bool {
    // SAFETY: valid object (caller contract).
    unsafe {
        mirror::has_head(op)
            && refcnt::count(op) == 1
            && mirror::flags_of(op) & MirrorFlags::BOUND == 0
    }
}

/// The visible and total field counts of `value`'s tuple storage: `(len, len)` for a tuple,
/// `(n_in_sequence, n_fields)` for a struct sequence.
fn shape(rt: &Rt, value: Value) -> (usize, usize) {
    let length = Gc::<Tuple>::downcast(value).map_or(0, tuple::len);
    match structseq::shape(rt.type_of(value)) {
        Some((_, total)) => (length, total.max(length)),
        None => (length, length),
    }
}

/// Field `index` of a tuple or struct sequence (visible or hidden).
fn field(value: Value, index: usize) -> Value {
    Gc::<Tuple>::downcast(value)
        .and_then(|tuple| tuple::item_at(tuple, index))
        .or_else(|| structseq::get_item(value, index))
        .unwrap_or(Value::NONE)
}

// ---- the Tuple kind ------------------------------------------------------------------

/// The tuple mirrors one crossing is filling (`CapiState::tuple_fill`, empty between
/// crossings): `work[done..]` still need their items; a nested tuple mirror created while
/// filling (`depth > 0`) only queues itself, so nesting depth costs no native stack.
pub(crate) struct Fill {
    work: Vec<NonNull<PyObject>>,
    done: usize,
    depth: u32,
}

impl Fill {
    /// An empty queue.
    pub(crate) const fn new() -> Self {
        Self {
            work: Vec::new(),
            done: 0,
            depth: 0,
        }
    }
}

/// Runs `f` on the fill queue; `f` must not call anything that crosses objects.
fn with_fill<R>(f: impl FnOnce(&mut Fill) -> R) -> R {
    // SAFETY: after init, on the interpreter thread; the borrow ends before `f` returns and
    // `f` does not re-enter.
    f(unsafe { &mut crate::state().tuple_fill })
}

fn kind_size(rt: &Rt, value: Value) -> usize {
    let (_, total) = shape(rt, value);
    ITEMS + total * size_of::<*mut PyObject>()
}

/// `KindOps::init`: sets the size and fills the items (or queues the mirror for the running
/// fill loop).
unsafe fn kind_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let (length, total) = shape(rt, value);
    // SAFETY: a fresh mirror of the size `kind_size` computed (KindOps contract).
    unsafe {
        (*op.cast::<PyVarObject>()).ob_size = length as Py_ssize_t;
        (*op.cast::<PyTupleObject>()).x2_hash = total as Py_hash_t;
    }
    if total == 0 {
        return Ok(());
    }
    // SAFETY: fresh, bound mirror.
    let op = unsafe { NonNull::new_unchecked(op) };
    let start = with_fill(|fill| {
        fill.work.push(op);
        if fill.depth > 0 {
            return None;
        }
        fill.depth += 1;
        fill.done = fill.work.len() - 1;
        Some(fill.work.len() - 1)
    });
    let Some(start) = start else {
        return Ok(());
    };
    let mut result = Ok(());
    while let Some(next) = with_fill(|fill| {
        (fill.done < fill.work.len()).then(|| {
            fill.done += 1;
            fill.work[fill.done - 1]
        })
    }) {
        // SAFETY: queued mirrors are bound tuple mirrors held by their parent's items.
        if let Err(raised) = unsafe { fill_one(rt, next.as_ptr()) } {
            result = Err(raised);
            break;
        }
    }
    let created = with_fill(|fill| {
        fill.depth -= 1;
        fill.done = start;
        fill.work.split_off(start)
    });
    if result.is_err() {
        // Half-filled nested mirrors must not stay bound: unbound, they are freed when the
        // failed outer mirror releases its items.
        for nested in created.iter().skip(1) {
            // SAFETY: mirrors created by this fill, still alive (held by their parents).
            unsafe { mirror::unbind(nested.as_ptr()) };
        }
    }
    result
}

/// Fills the item slots of a queued tuple mirror from its x2 value.
unsafe fn fill_one(rt: &mut Rt, op: *mut PyObject) -> PyResult<()> {
    // SAFETY: a bound tuple mirror (caller contract).
    let value = unsafe { (*mirror::head(op)).value };
    // SAFETY: as above; `capacity` was set by `kind_init`.
    let total = unsafe { capacity(op) };
    for index in 0..total {
        let item = field(value, index);
        // SAFETY: after init, on the interpreter thread.
        let item = unsafe { mirror::try_new_ref(rt, item) }?;
        // SAFETY: `index < capacity`; the slot is empty (fresh mirror).
        unsafe { items(op).add(index).write(item) };
    }
    Ok(())
}

/// `KindOps::bind`: the x2 tuple of a C-primary tuple (every item must be set); an instance
/// of a C subtype (`tp_alloc` of a type based on `tuple`) becomes an x2 instance of that
/// type, built directly as `PyType_GenericAlloc` does (no `__new__` runs).
unsafe fn kind_bind(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: forwarded caller contract.
    unsafe { bind_with(rt, op, false) }
}

/// The x2 copy of a C-primary exact tuple that is handed over with its only reference and
/// freed right after (`mirror::steal_result`): items that are themselves such objects, held
/// by this tuple alone (a nested tuple `Py_BuildValue` made, a number), are copied too
/// instead of bound, so they go with the tuple's block and keep nothing they hold alive
/// (a bound nested tuple's items would stay counted, and so rooted, until the next
/// collection swept it).
///
/// # Safety
/// As the kind's `bind`; `op` is freed by the caller's release of its only reference.
pub(crate) unsafe fn bind_unshared(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: forwarded caller contract.
    unsafe { bind_with(rt, op, true) }
}

/// [`kind_bind`], or [`bind_unshared`] with `unshared`.
unsafe fn bind_with(rt: &mut Rt, op: *mut PyObject, unshared: bool) -> PyResult<Value> {
    // SAFETY: a C-primary tuple object (KindOps contract).
    let (length, ob_type) = unsafe { (size_of_tuple(op), (*op).ob_type) };
    let subtype = if ob_type == types::builtin::static_type(BuiltinType::Tuple) {
        None
    } else {
        // SAFETY: the type of a live object.
        match unsafe { mirror::type_of_c(ob_type) } {
            Some(ty) => Some(ty),
            None => {
                return Err(rt.raise(
                    Exc::SystemError,
                    "a C tuple subclass instance cannot cross into Python before its type is \
                     ready",
                ));
            }
        }
    };
    let plain = if length == 0 {
        Ok(rt.consts.empty_tuple)
    } else {
        // SAFETY: forwarded caller contract.
        unsafe { plain_items(rt, op, length, unshared) }
    }?;
    let Some(subtype) = subtype else {
        return Ok(plain);
    };
    let plain = Gc::<Tuple>::downcast(plain).expect("an exact tuple");
    let instance = tuple::new_with_type(rt, subtype, length)?;
    for index in 0..length {
        // SAFETY: `instance` is fresh and private to this function; `index < length`.
        unsafe { tuple::set_initial_item(rt, instance, index, tuple::item(plain, index)) };
    }
    Ok(instance.value(rt))
}

/// An exact x2 tuple of the `length` (> 0) items of the C-primary tuple `op`; with
/// `unshared` ([`bind_unshared`]), items only `op` holds are copied.
unsafe fn plain_items(
    rt: &mut Rt,
    op: *mut PyObject,
    length: usize,
    unshared: bool,
) -> PyResult<Value> {
    // Shapes, scalar pairs and argument tuples are short: their values stay on the stack.
    let mut inline = [Value::NONE; 8];
    let mut spilled = Vec::new();
    let values: &mut [Value] = if length <= inline.len() {
        &mut inline[..length]
    } else {
        spilled.resize(length, Value::NONE);
        &mut spilled
    };
    let mut roots = RootRange::new(values.as_ptr(), length);
    // SAFETY: `roots` and `values` stay put until unlinked below on every path.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = (|| {
        for (index, slot) in values.iter_mut().enumerate() {
            // SAFETY: `index < ob_size` slots exist.
            let item = unsafe { items(op).add(index).read() };
            if item.is_null() {
                return Err(rt.raise(
                    Exc::SystemError,
                    "a tuple with NULL items crossed into Python",
                ));
            }
            // SAFETY: a valid item object owned by the tuple, which is freed with it when
            // `unshared` and the item is only the tuple's.
            *slot = match unshared
                .then(|| unsafe { mirror::unshared_copy(item) })
                .flatten()
            {
                // SAFETY: an unbound C-primary item of this kind (the KindOps contract).
                Some(copy) => unsafe { copy(rt, item) }?,
                // SAFETY: as above.
                None => unsafe { mirror::value(rt, item) }?,
            };
        }
        tuple::from_slice(rt, values)
    })();
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

/// `KindOps::clear`: releases the item references.
unsafe fn kind_clear(_rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: a tuple mirror being released (KindOps contract).
    unsafe {
        let total = capacity(op);
        (*op.cast::<PyTupleObject>()).x2_hash = 0;
        (*op.cast::<PyVarObject>()).ob_size = 0;
        for index in 0..total {
            let slot = items(op).add(index);
            let item = slot.replace(null_mut());
            refcnt::xdecref(item);
        }
    }
}

static TUPLE_OPS: KindOps = KindOps {
    size: kind_size,
    init: kind_init,
    bind: Some(kind_bind),
    refresh: None,
    clear: Some(kind_clear),
    live_size: None,
    set_live_size: None,
};

/// Registers the `Tuple` kind.
pub(crate) fn init() {
    // SAFETY: called by `crate::init` on the interpreter thread.
    unsafe { mirror::register_kind(MirrorKind::Tuple, &TUPLE_OPS) };
}

/// A new C-primary tuple of `length` NULL items (`length > 0`), of type `ob_type`.
unsafe fn alloc_primary(
    rt: &mut Rt,
    length: usize,
    ob_type: *mut PyTypeObject,
) -> PyResult<*mut PyObject> {
    let Some(size) = length
        .checked_mul(size_of::<*mut PyObject>())
        .and_then(|bytes| bytes.checked_add(ITEMS))
        .filter(|&bytes| isize::try_from(bytes).is_ok())
    else {
        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
    };
    // SAFETY: after init; `ob_type` is a valid type object.
    let op = unsafe { mirror::alloc_object(rt, size, MirrorKind::Tuple, ob_type) }?;
    // SAFETY: fresh zeroed object of the computed size.
    unsafe {
        (*op.cast::<PyVarObject>()).ob_size = length as Py_ssize_t;
        (*op.cast::<PyTupleObject>()).x2_hash = length as Py_hash_t;
    }
    Ok(op)
}

/// A new reference to the empty tuple.
unsafe fn empty(rt: &mut Rt) -> *mut PyObject {
    let value = rt.consts.empty_tuple;
    // SAFETY: after init.
    unsafe { mirror::new_ref(rt, value) }
}

/// A new tuple holding new references to `items` (the `PyTuple_Pack`/`PyTuple_FromArray`
/// body): the empty tuple for no items, else a C-primary tuple; null with `SystemError` for a
/// NULL item or `MemoryError`.
///
/// # Safety
/// After init; `items` are null or valid objects.
pub(crate) unsafe fn from_borrowed(rt: &mut Rt, values: &[*mut PyObject]) -> *mut PyObject {
    if values.is_empty() {
        // SAFETY: forwarded caller contract.
        return unsafe { empty(rt) };
    }
    if values.iter().any(|item| item.is_null()) {
        let _ = rt.raise(Exc::SystemError, "bad argument to internal function");
        return null_mut();
    }
    let tuple_type = types::builtin::static_type(BuiltinType::Tuple);
    // SAFETY: after init.
    let Ok(op) = (unsafe { alloc_primary(rt, values.len(), tuple_type) }) else {
        return null_mut();
    };
    for (index, &item) in values.iter().enumerate() {
        // SAFETY: valid items; the fresh tuple has `values.len()` slots.
        unsafe {
            refcnt::incref(item);
            items(op).add(index).write(item);
        }
    }
    op
}

/// A new reference to a tuple of the C objects of `values`, as CPython's `_PyTuple_FromArray`
/// builds a `METH_VARARGS` call's argument tuple: the empty tuple for none, else a C-primary
/// tuple that is bound only if it crosses into Python and is freed by its last release.
///
/// # Safety
/// After init, on the interpreter thread.
pub(crate) unsafe fn from_values(rt: &mut Rt, values: &[Value]) -> PyResult<*mut PyObject> {
    if values.is_empty() {
        let value = rt.consts.empty_tuple;
        // SAFETY: forwarded caller contract.
        return unsafe { mirror::try_new_ref(rt, value) };
    }
    let tuple_type = types::builtin::static_type(BuiltinType::Tuple);
    // SAFETY: forwarded caller contract.
    let op = unsafe { alloc_primary(rt, values.len(), tuple_type) }?;
    for (index, &value) in values.iter().enumerate() {
        // SAFETY: forwarded caller contract.
        match unsafe { mirror::try_new_ref(rt, value) } {
            // SAFETY: the fresh tuple has `values.len()` slots.
            Ok(item) => unsafe { items(op).add(index).write(item) },
            Err(raised) => {
                // SAFETY: the only reference; the kind's clear skips the NULL slots.
                unsafe { refcnt::decref(op) };
                return Err(raised);
            }
        }
    }
    Ok(op)
}

// ---- the tuple API ----------------------------------------------------------------------

/// `PyTuple_New`: a new tuple of `size` NULL items (the empty tuple for 0).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTuple_New(size: Py_ssize_t) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if size < 0 {
        let _ = bad_call(rt, 40);
        return null_mut();
    }
    if size == 0 {
        // SAFETY: after init.
        return unsafe { empty(rt) };
    }
    let tuple_type = types::builtin::static_type(BuiltinType::Tuple);
    // SAFETY: after init.
    unsafe { alloc_primary(rt, size as usize, tuple_type) }.unwrap_or(null_mut())
}

/// `PyTuple_Size`: `ob_size`, or -1 with `SystemError` for a non-tuple.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTuple_Size(op: *mut PyObject) -> Py_ssize_t {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is null or valid.
    if !unsafe { is_tuple(op) } {
        let _ = bad_call(rt, 96);
        return -1;
    }
    // SAFETY: a tuple-layout object.
    unsafe { size_of_tuple(op) as Py_ssize_t }
}

/// `PyTuple_GetItem`: item `index` (borrowed); `IndexError` out of range.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTuple_GetItem(op: *mut PyObject, index: Py_ssize_t) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is null or valid.
    if !unsafe { is_tuple(op) } {
        let _ = bad_call(rt, 107);
        return null_mut();
    }
    // SAFETY: a tuple-layout object.
    if index < 0 || index as usize >= unsafe { size_of_tuple(op) } {
        let _ = rt.raise(Exc::IndexError, "tuple index out of range");
        return null_mut();
    }
    // SAFETY: `index < ob_size`.
    unsafe { items(op).add(index as usize).read() }
}

/// Stores `value` (stolen) at `index` of the tuple `op` without releasing the previous item;
/// a bound tuple's x2 value gets the item too.
///
/// # Safety
/// `op` is a tuple-layout object, `index < capacity`, `value` null or valid.
unsafe fn store(rt: &mut Rt, op: *mut PyObject, index: usize, value: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe { items(op).add(index).write(value) };
    // SAFETY: valid object.
    if unsafe { mirror::flags_of(op) } & MirrorFlags::BOUND == 0 {
        return;
    }
    // SAFETY: bound tuple mirror.
    let tuple_value = unsafe { (*mirror::head(op)).value };
    let item = if value.is_null() {
        Value::NONE
    } else {
        // SAFETY: valid object owned by the tuple now.
        match unsafe { mirror::value(rt, value) } {
            Ok(item) => item,
            // The C macro has no error return: the exception stays pending.
            Err(_) => return,
        }
    };
    if let Some(tuple) = Gc::<Tuple>::downcast(tuple_value)
        && index < tuple::len(tuple)
    {
        // SAFETY: C stores only into tuples it builds (CPython's construction rule); the
        // index is in range.
        unsafe { tuple::set_initial_item(rt, tuple, index, item) };
    } else {
        // SAFETY: a struct sequence's field index below its capacity.
        unsafe { structseq::set_item(rt, tuple_value, index, item) };
    }
}

/// `PyTuple_SET_ITEM` (and `PyStructSequence_SetItem`): stores `value` (stolen) without
/// releasing the previous item; a bound tuple's x2 tuple gets the item too.
///
/// # Safety
/// Exported-function contract; `op` is a tuple and `index` in range (unchecked, as the macro).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_TupleSetItem(
    op: *mut PyObject,
    index: Py_ssize_t,
    value: *mut PyObject,
) {
    // SAFETY: forwarded caller contract.
    unsafe { set_item_unchecked(op, index, value) };
}

/// The body of `PyTuple_SET_ITEM` and `PyStructSequence_SetItem`: stores `value` (stolen)
/// at slot `index` of the tuple-layout object `op`; an index outside its slots is ignored.
///
/// # Safety
/// Called by C on the interpreter thread after init; `op` is a tuple-layout object.
unsafe fn set_item_unchecked(op: *mut PyObject, index: Py_ssize_t, value: *mut PyObject) {
    // SAFETY: caller contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: caller contract (the macro's preconditions).
    unsafe {
        if index < 0 || index as usize >= capacity(op) {
            return;
        }
        store(rt, op, index as usize, value);
    }
}

/// `PyTuple_SetItem`: stores `value` (stolen, also on failure) into a uniquely referenced tuple,
/// releasing the previous item; 0 or -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTuple_SetItem(
    op: *mut PyObject,
    index: Py_ssize_t,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is null or valid.
    if !unsafe { is_tuple(op) && uniquely_referenced(op) } {
        // SAFETY: the stolen reference.
        unsafe { refcnt::xdecref(value) };
        let _ = bad_call(rt, 123);
        return -1;
    }
    // SAFETY: a tuple-layout object.
    if index < 0 || index as usize >= unsafe { size_of_tuple(op) } {
        // SAFETY: the stolen reference.
        unsafe { refcnt::xdecref(value) };
        let _ = rt.raise(Exc::IndexError, "tuple assignment index out of range");
        return -1;
    }
    // SAFETY: in range; the previous item's reference is released after the store.
    unsafe {
        let old = items(op).add(index as usize).read();
        store(rt, op, index as usize, value);
        refcnt::xdecref(old);
    }
    0
}

/// `PyTuple_GetSlice`: the items `low..high` (clamped) as a new tuple; the tuple itself for an
/// exact tuple's whole range.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTuple_GetSlice(
    op: *mut PyObject,
    low: Py_ssize_t,
    high: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is null or valid.
    if !unsafe { is_tuple(op) } {
        let _ = bad_call(rt, 557);
        return null_mut();
    }
    // SAFETY: a tuple-layout object.
    let length = unsafe { size_of_tuple(op) } as Py_ssize_t;
    let low = low.clamp(0, length);
    let high = high.clamp(low, length);
    let tuple_type = types::builtin::static_type(BuiltinType::Tuple);
    // SAFETY: valid object.
    if low == 0 && high == length && unsafe { (*op).ob_type } == tuple_type {
        // SAFETY: valid object.
        unsafe { refcnt::incref(op) };
        return op;
    }
    // SAFETY: the slots `low..high` exist and stay unchanged while `op` is held.
    let slice = unsafe {
        core::slice::from_raw_parts(
            items(op).add(low as usize).cast_const(),
            (high - low) as usize,
        )
    };
    if slice.iter().any(|item| item.is_null()) {
        // A tuple still being built: copy the NULL items as CPython's memcpy would.
        // SAFETY: after init.
        let Ok(result) = (unsafe { alloc_primary(rt, slice.len(), tuple_type) }) else {
            return null_mut();
        };
        for (index, &item) in slice.iter().enumerate() {
            // SAFETY: fresh tuple with `slice.len()` slots; items null or valid.
            unsafe {
                if !item.is_null() {
                    refcnt::incref(item);
                }
                items(result).add(index).write(item);
            }
        }
        return result;
    }
    // SAFETY: valid items.
    unsafe { from_borrowed(rt, slice) }
}

/// `PyTuple_FromArray`: a new tuple holding new references to `array[0..size]`.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTuple_FromArray(
    array: *const *mut PyObject,
    size: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if size < 0 {
        let _ = bad_call(rt, 40);
        return null_mut();
    }
    if size == 0 {
        // SAFETY: after init.
        return unsafe { empty(rt) };
    }
    // SAFETY: the caller passes `size` readable pointers.
    let values = unsafe { core::slice::from_raw_parts(array, size as usize) };
    // SAFETY: valid items.
    unsafe { from_borrowed(rt, values) }
}

/// `_PyTuple_Resize`: resizes the uniquely referenced tuple `*pv` (new slots NULL, dropped items
/// released); on failure `*pv` is released and set to NULL.
///
/// # Safety
/// Exported-function contract; `pv` points at a tuple reference the caller owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyTuple_Resize(pv: *mut *mut PyObject, newsize: Py_ssize_t) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if pv.is_null() {
        let _ = bad_call(rt, 1058);
        return -1;
    }
    // SAFETY: caller contract.
    let v = unsafe { *pv };
    let tuple_type = types::builtin::static_type(BuiltinType::Tuple);
    // SAFETY: `v` is null or valid.
    let valid = !v.is_null()
        && unsafe { (*v).ob_type } == tuple_type
        // SAFETY: a tuple object.
        && (unsafe { size_of_tuple(v) } == 0 || unsafe { uniquely_referenced(v) });
    if !valid || newsize < 0 {
        // SAFETY: caller contract.
        unsafe {
            *pv = null_mut();
            refcnt::xdecref(v);
        }
        let _ = bad_call(rt, 1058);
        return -1;
    }
    // SAFETY: a tuple object.
    let old = unsafe { size_of_tuple(v) };
    let new = newsize as usize;
    if old == new {
        return 0;
    }
    if new == 0 {
        // SAFETY: caller contract; after init.
        unsafe {
            refcnt::decref(v);
            *pv = empty(rt);
            return if (*pv).is_null() { -1 } else { 0 };
        }
    }
    // SAFETY: after init.
    let Ok(fresh) = (unsafe { alloc_primary(rt, new, tuple_type) }) else {
        // SAFETY: caller contract.
        unsafe {
            *pv = null_mut();
            refcnt::decref(v);
        }
        return -1;
    };
    if old > 0 {
        // SAFETY: `v` is uniquely referenced and C-primary: its items move to `fresh`, the
        // dropped ones are released, and the emptied object is freed by the last decref.
        unsafe {
            let kept = old.min(new);
            ptr::copy_nonoverlapping(items(v), items(fresh), kept);
            for index in kept..old {
                refcnt::xdecref(items(v).add(index).replace(null_mut()));
            }
            for index in 0..kept {
                items(v).add(index).write(null_mut());
            }
            (*v.cast::<PyVarObject>()).ob_size = 0;
            (*v.cast::<PyTupleObject>()).x2_hash = 0;
        }
    }
    // SAFETY: caller contract.
    unsafe {
        refcnt::decref(v);
        *pv = fresh;
    }
    0
}

// ---- struct sequences ---------------------------------------------------------------------

/// `PyStructSequence_UnnamedField`: the name pointer marking an unnamed field.
#[unsafe(no_mangle)]
pub static mut PyStructSequence_UnnamedField: *const c_char = c"unnamed field".as_ptr();

/// A UTF-8 C string borrowed for the duration of a type construction (the type copies it).
///
/// # Safety
/// `text` is a NUL-terminated string that outlives the returned borrow.
unsafe fn borrowed_text<'a>(rt: &mut Rt, text: *const c_char) -> PyResult<&'a str> {
    // SAFETY: caller contract.
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    if let Ok(text) = core::str::from_utf8(bytes) {
        return Ok(text);
    }
    // Raises CPython's UnicodeDecodeError for the name.
    objects::bytes::decode_builtin(rt, bytes, Value::MISSING, Value::MISSING)?;
    Err(rt.raise(Exc::SystemError, "undecodable struct sequence name"))
}

/// Builds the struct-sequence type a C description describes (callable from Python unless
/// `constructible` is false); the strings are borrowed from the description only while
/// `structseq::new_type` copies them.
///
/// # Safety
/// `desc` is null or a valid description whose strings stay valid during the call.
unsafe fn new_structseq_type(
    rt: &mut Rt,
    desc: *mut PyStructSequence_Desc,
    constructible: bool,
) -> PyResult<Gc<Type>> {
    if desc.is_null() {
        return Err(rt.raise(Exc::SystemError, "bad argument to internal function"));
    }
    // SAFETY: a valid description (caller contract).
    let desc = unsafe { &*desc };
    // SAFETY: the description's name is a C string.
    let full = unsafe { borrowed_text(rt, desc.name) }?;
    let (module, name) = full.rsplit_once('.').unwrap_or(("builtins", full));
    let doc = if desc.doc.is_null() {
        None
    } else {
        // SAFETY: a C string.
        Some(unsafe { borrowed_text(rt, desc.doc) }?)
    };
    // SAFETY: reading the exported pointer static.
    let unnamed = unsafe { PyStructSequence_UnnamedField };
    let mut fields = Vec::new();
    let mut index = 0;
    loop {
        // SAFETY: the field array is terminated by a NULL name.
        let entry = unsafe { &*desc.fields.add(index) };
        if entry.name.is_null() {
            break;
        }
        let field = if entry.name == unnamed {
            StructSeqField::unnamed()
        } else {
            // SAFETY: C strings.
            let field_name = unsafe { borrowed_text(rt, entry.name) }?;
            let field_doc = if entry.doc.is_null() {
                None
            } else {
                // SAFETY: a C string.
                Some(unsafe { borrowed_text(rt, entry.doc) }?)
            };
            StructSeqField::named(field_name, field_doc)
        };
        fields.push(field);
        index += 1;
    }
    let Ok(visible) = usize::try_from(desc.n_in_sequence) else {
        return Err(rt.raise(Exc::SystemError, "bad argument to internal function"));
    };
    let spec = StructSeqSpec {
        name,
        module,
        doc,
        fields: &fields,
        n_in_sequence: visible,
        constructible,
    };
    structseq::new_type(rt, &spec)
}

/// `PyStructSequence_NewType`: a new struct-sequence type (new reference), or NULL.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyStructSequence_NewType(
    desc: *mut PyStructSequence_Desc,
) -> *mut PyTypeObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { new_structseq_type(rt, desc, true) };
    match result {
        Ok(ty) => {
            let value = ty.value(rt);
            // SAFETY: after init.
            unsafe { mirror::new_ref(rt, value) }.cast()
        }
        Err(_) => null_mut(),
    }
}

/// `_PyStructSequence_NewType`: [`PyStructSequence_NewType`] with extra `tp_flags`, of which
/// `Py_TPFLAGS_DISALLOW_INSTANTIATION` applies (CPython exports it for `_curses`).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyStructSequence_NewType(
    desc: *mut PyStructSequence_Desc,
    tp_flags: c_ulong,
) -> *mut PyTypeObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let constructible = tp_flags & Py_TPFLAGS_DISALLOW_INSTANTIATION == 0;
    // SAFETY: forwarded caller contract.
    match unsafe { new_structseq_type(rt, desc, constructible) } {
        Ok(ty) => {
            let value = ty.value(rt);
            // SAFETY: after init.
            unsafe { mirror::new_ref(rt, value) }.cast()
        }
        Err(_) => null_mut(),
    }
}

/// `PyStructSequence_InitType2`: makes the static `type` a struct-sequence type; 0 or -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyStructSequence_InitType2(
    type_: *mut PyTypeObject,
    desc: *mut PyStructSequence_Desc,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if type_.is_null() {
        let _ = rt.raise(Exc::SystemError, "bad argument to internal function");
        return -1;
    }
    // SAFETY: forwarded caller contract.
    let result = unsafe { new_structseq_type(rt, desc, true) }
        // SAFETY: a valid static type object (caller contract).
        .and_then(|ty| unsafe { types::adopt_static(rt, type_, ty) });
    mirror::ret_int(result)
}

/// `PyStructSequence_InitType`: [`PyStructSequence_InitType2`], aborting on failure as CPython.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyStructSequence_InitType(
    type_: *mut PyTypeObject,
    desc: *mut PyStructSequence_Desc,
) {
    // SAFETY: forwarded caller contract.
    if unsafe { PyStructSequence_InitType2(type_, desc) } < 0 {
        crate::fatal("PyStructSequence_InitType: initialization of type failed");
    }
}

/// `PyStructSequence_New`: a new instance of the struct-sequence `type_`, every field None.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyStructSequence_New(type_: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if type_.is_null() {
        let _ = rt.raise(Exc::SystemError, "bad argument to internal function");
        return null_mut();
    }
    // SAFETY: a valid type object.
    let ty: Option<Gc<Type>> = unsafe { mirror::type_of_c(type_) };
    let shape = ty.and_then(structseq::shape);
    let (Some(ty), Some((visible, _))) = (ty, shape) else {
        // SAFETY: a valid type object with a C name.
        let name = unsafe { CStr::from_ptr((*type_).tp_name) }.to_string_lossy();
        let _ = rt.raise(
            Exc::TypeError,
            format!("Missed attribute 'n_fields' of type {name}"),
        );
        return null_mut();
    };
    let nones = vec![Value::NONE; visible];
    let result = structseq::new(rt, ty, &nones);
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyStructSequence_SetItem`: stores `value` (stolen) at field `index` without releasing the
/// previous one (the `PyTuple_SET_ITEM` rule).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyStructSequence_SetItem(
    op: *mut PyObject,
    index: Py_ssize_t,
    value: *mut PyObject,
) {
    // SAFETY: forwarded caller contract.
    unsafe { set_item_unchecked(op, index, value) };
}

/// `PyStructSequence_GetItem`: field `index` (borrowed), hidden fields included.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn PyStructSequence_GetItem(
    op: *mut PyObject,
    index: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: caller contract: a struct sequence and an index below its field count.
    unsafe {
        if index < 0 || index as usize >= capacity(op) {
            return null_mut();
        }
        items(op).add(index as usize).read()
    }
}
