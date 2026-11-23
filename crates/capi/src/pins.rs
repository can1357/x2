//! Borrowed-reference pins: counted references an owner object keeps for the borrowed
//! results it handed out (`docs/contracts/capi.md` §5.1).
//!
//! CPython's borrowed results (`PyList_GetItem`, `PyDict_GetItem`, `PyErr_Occurred`, …) stay
//! valid while their owner holds the referent. A mirror owns no CPython-shaped storage, so the
//! owner keeps one counted reference per handed-out object under a [`PinKey`]; the pin is
//! replaced when the slot is read again and holds another value, and released with the owner.

use core::hash::BuildHasherDefault;
use core::ptr::{self, NonNull, null_mut};
use std::collections::HashMap;

use abi::Value;

use crate::ffi::PyObject;
use crate::mirror::{self, AddrHasher, MirrorFlags};
use crate::refcnt;

/// The slot of an owner a borrowed result came from.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PinKey {
    /// A position (list and sequence items, `PyDict_Next` entries).
    Index(usize),
    /// A fixed role of the owner.
    Role(Role),
    /// A dict key hash; several entries may share one.
    Hash(i64),
}

/// Fixed roles of borrowed results.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Role {
    /// A type's `tp_dict`.
    TypeDict,
    /// A type's `tp_bases`.
    TypeBases,
    /// A type's `tp_mro`.
    TypeMro,
    /// A type's `tp_base`.
    TypeBase,
    /// A module's dict.
    ModuleDict,
    /// A module's name.
    ModuleName,
    /// A function's code.
    FuncCode,
    /// A function's globals.
    FuncGlobals,
    /// A function's module.
    FuncModule,
    /// A function's defaults.
    FuncDefaults,
    /// A function's keyword defaults.
    FuncKwDefaults,
    /// A function's closure.
    FuncClosure,
    /// A function's annotations.
    FuncAnnotations,
    /// A cell's content.
    CellContent,
    /// A weak reference's target.
    WeakrefTarget,
    /// The type of the pending exception.
    ExcType,
    /// The pending exception.
    ExcValue,
    /// The pending exception's traceback.
    ExcTraceback,
    /// The thread state's dict.
    ThreadStateDict,
    /// The builtins of the running frame.
    Builtins,
    /// The globals of the running frame.
    Globals,
    /// The locals of the running frame.
    Locals,
    /// A `sys` attribute (`PySys_GetObject`), by the owning area's numbering.
    SysAttr(u8),
    /// `PyErr_Occurred`'s result.
    ErrOccurred,
    /// A bound method's function.
    MethodFunction,
    /// A bound method's receiver.
    MethodSelf,
    /// An instance's `__dict__` (`_PyObject_GetDictPtr`).
    InstanceDict,
}

/// Most entries kept for one `Hash` key; older ones are released.
const MAX_PER_HASH: usize = 8;

/// The pins of one owner.
#[derive(Debug)]
pub struct Pins {
    /// This table's index in `CapiState::pin_tables`.
    index: usize,
    entries: HashMap<PinKey, Vec<NonNull<PyObject>>, BuildHasherDefault<AddrHasher>>,
}

/// The pin table of a headed owner, created on demand.
unsafe fn table(owner: *mut PyObject, create: bool) -> *mut Pins {
    // SAFETY: the owner has a head (caller contract).
    let head = unsafe { mirror::head(owner) };
    // SAFETY: the head is valid.
    let pins = unsafe { (*head).pins };
    if pins.is_null() && create {
        // SAFETY: pins are created on the interpreter thread after C API initialization.
        let tables = &mut unsafe { crate::state() }.pin_tables;
        let fresh = Box::into_non_null(Box::new(Pins {
            index: tables.len(),
            entries: HashMap::default(),
        }));
        tables.push(fresh);
        // SAFETY: the owner has a head (caller contract).
        unsafe { (*head).pins = fresh.as_ptr() };
        return fresh.as_ptr();
    }
    pins
}

/// The newest object pinned under `key`, or null.
///
/// # Safety
/// `owner` is a valid object with a head.
pub unsafe fn get(owner: *mut PyObject, key: PinKey) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    let pins = unsafe { table(owner, false) };
    if pins.is_null() {
        return null_mut();
    }
    // SAFETY: the table belongs to the owner and is not otherwise borrowed.
    unsafe { &*pins }
        .entries
        .get(&key)
        .and_then(|objects| objects.last())
        .map_or_else(null_mut, |op| op.as_ptr())
}

/// The address of the newest pin under `key` (null when none): stable until that key's pin is
/// replaced or removed.
///
/// # Safety
/// `owner` is a valid object with a head.
pub unsafe fn slot(owner: *mut PyObject, key: PinKey) -> *mut *mut PyObject {
    // SAFETY: forwarded caller contract.
    let pins = unsafe { table(owner, false) };
    if pins.is_null() {
        return null_mut();
    }
    // SAFETY: the table belongs to the owner and is not otherwise borrowed.
    unsafe { &mut *pins }
        .entries
        .get_mut(&key)
        .and_then(|objects| objects.last_mut())
        .map_or_else(null_mut, |op| ptr::from_mut(op).cast::<*mut PyObject>())
}

/// A pinned object under `key` whose x2 value is `value` (identical bits), if any.
///
/// # Safety
/// `owner` is a valid object with a head.
pub unsafe fn find_same(owner: *mut PyObject, key: PinKey, value: Value) -> Option<*mut PyObject> {
    // SAFETY: forwarded caller contract.
    let pins = unsafe { table(owner, false) };
    if pins.is_null() {
        return None;
    }
    // SAFETY: the table belongs to the owner and is not otherwise borrowed.
    let objects = unsafe { &*pins }.entries.get(&key)?;
    objects.iter().rev().map(|op| op.as_ptr()).find(|&op| {
        // SAFETY: pinned objects are alive (the pin is a counted reference) and headed.
        unsafe {
            mirror::has_head(op)
                && (*mirror::head(op)).flags & (MirrorFlags::BOUND | MirrorFlags::IMMEDIATE) != 0
                && (*mirror::head(op)).value.to_bits() == value.to_bits()
        }
    })
}

/// Pins `obj` (one reference, stolen) under `key`; a pin it replaces is released.
///
/// # Safety
/// `owner` is a valid object with a head; the caller owns one reference to `obj`.
pub unsafe fn set(owner: *mut PyObject, key: PinKey, obj: *mut PyObject) {
    let Some(obj) = NonNull::new(obj) else {
        return;
    };
    // SAFETY: forwarded caller contract.
    let pins = unsafe { table(owner, true) };
    let released: Vec<NonNull<PyObject>> = {
        // SAFETY: the table belongs to the owner; the borrow ends before any release runs.
        let entries = &mut unsafe { &mut *pins }.entries;
        let objects = entries.entry(key).or_default();
        match key {
            PinKey::Hash(_) => {
                objects.push(obj);
                if objects.len() > MAX_PER_HASH {
                    vec![objects.remove(0)]
                } else {
                    Vec::new()
                }
            }
            PinKey::Index(_) | PinKey::Role(_) => core::mem::replace(objects, vec![obj]),
        }
    };
    for old in released {
        // SAFETY: each released pin was a counted reference of the owner.
        unsafe { refcnt::decref(old.as_ptr()) };
    }
}

/// Releases every pin under `key`.
///
/// # Safety
/// `owner` is a valid object with a head.
pub unsafe fn remove(owner: *mut PyObject, key: PinKey) {
    // SAFETY: forwarded caller contract.
    let pins = unsafe { table(owner, false) };
    if pins.is_null() {
        return;
    }
    // SAFETY: the table belongs to the owner; the borrow ends before any release runs.
    let released = unsafe { &mut *pins }
        .entries
        .remove(&key)
        .unwrap_or_default();
    for old in released {
        // SAFETY: each pin was a counted reference of the owner.
        unsafe { refcnt::decref(old.as_ptr()) };
    }
}

/// Releases every pin of `owner` and its table (the owner's release).
///
/// # Safety
/// `owner` is a valid object with a head.
pub unsafe fn clear(owner: *mut PyObject) {
    // SAFETY: the owner has a head (caller contract).
    let head = unsafe { mirror::head(owner) };
    // SAFETY: the head is valid; the table is detached before releases can re-enter.
    let pins = unsafe { core::mem::replace(&mut (*head).pins, null_mut()) };
    if pins.is_null() {
        return;
    }
    // SAFETY: the table was created by `Box::into_non_null` in `table` and is detached.
    let pins = unsafe { Box::from_raw(pins) };
    {
        // SAFETY: pins are cleared on the interpreter thread after C API initialization.
        let tables = &mut unsafe { crate::state() }.pin_tables;
        tables.swap_remove(pins.index);
        if let Some(moved) = tables.get_mut(pins.index) {
            // SAFETY: every listed table belongs to a live owner; none is otherwise borrowed.
            unsafe { moved.as_mut() }.index = pins.index;
        }
    }
    for old in pins.entries.into_values().flatten() {
        // SAFETY: each pin was a counted reference of the owner.
        unsafe { refcnt::decref(old.as_ptr()) };
    }
}

/// Subtracts synthetic borrow pins from a counted C reference total. Used only by
/// `sys.getrefcount`: pins still count for C lifetime and cycle collection.
///
/// # Safety
/// `tables` is the live registry, held under the interpreter lock. `count` is nonzero.
pub(crate) unsafe fn subtract_refs(tables: &[NonNull<Pins>], op: *mut PyObject, mut count: u32) -> u32 {
    for table in tables {
        // SAFETY: the registry holds only live tables; iteration calls no C or Python code.
        let pins = unsafe { table.as_ref() };
        for pin in pins.entries.values().flatten() {
            if pin.as_ptr() == op {
                count -= 1;
                if count == 0 {
                    return 0;
                }
            }
        }
    }
    count
}

/// Calls `f` with every pinned object of `owner`.
///
/// # Safety
/// `owner` is a valid object with a head; `f` does not change the owner's pins.
pub unsafe fn visit(owner: *mut PyObject, f: &mut dyn FnMut(*mut PyObject)) {
    // SAFETY: forwarded caller contract.
    let pins = unsafe { table(owner, false) };
    if pins.is_null() {
        return;
    }
    // SAFETY: the table belongs to the owner and `f` does not modify it.
    for op in unsafe { &*pins }.entries.values().flatten() {
        f(op.as_ptr());
    }
}
