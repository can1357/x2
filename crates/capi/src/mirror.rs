//! Mirror heads, kinds, bindings and the crossings between x2 values and `PyObject*`.
//!
//! Every C object the runtime allocates is preceded by a 32-byte [`MirrorHead`] in the same
//! allocation; its last 6 bytes (`flags`, `tag`) are part of the ABI the patched headers read
//! (`docs/contracts/capi.md` §4). The [`CapiState`](crate::CapiState) binding table maps each
//! x2 heap object to its one C object; the crossing functions ([`new_ref`], [`borrow_in`],
//! [`value`], [`steal`], [`from_result`]) are the only way values move between the two worlds.

use core::ffi::{c_int, c_void};
use core::hash::{BuildHasherDefault, Hasher};
use core::ptr::{NonNull, null_mut};
use std::collections::HashMap;

use abi::{GcHeader, ObjKind, Value};
use objects::{
    BuiltinType, CObject, Exc, Gc, PyResult, Rt, Type, TypeFlags, cobject, family_of, mro,
};

use crate::ffi::{
    _Py_STATIC_IMMORTAL_INITIAL_REFCNT, Py_TPFLAGS_TYPE_SUBCLASS, PyFloatObject, PyObject,
    PyTypeObject, PyVarObject,
};
use crate::pins::{self, PinKey};
use crate::{CallScope, CapiState, refcnt, statics};

/// The head preceding every runtime-allocated C object (`op - 32`).
#[repr(C)]
pub struct MirrorHead {
    /// The x2 value when bound or immediate, otherwise `UNBOUND` or the requested byte extent.
    pub value: Value,
    /// Borrowed references this object handed out ([`crate::pins`]), or null.
    pub pins: *mut pins::Pins,
    /// Index in `CapiState::young` (`u32::MAX` when not listed); Core only.
    pub link: u32,
    /// Index in the collector's list of `PyObject_GC_Track`ed objects (`u32::MAX` when not
    /// tracked); Core only (`cycles`).
    pub track: u32,
    /// The C struct following the `PyObject` header.
    pub kind: MirrorKind,
    /// The block's size class (`total bytes / 16`, head included) when it came from
    /// [`block_alloc`]; 0 when unknown (the system allocator's usable size counts then).
    pub reserved: u8,
    /// [`MirrorFlags`] bits; bit 0 is read by the patched headers.
    pub flags: u16,
    /// [`HEAD_TAG_OBJECT`], [`HEAD_TAG_RAW`] or [`HEAD_TAG_FREED`].
    pub tag: u32,
}

const _: () = {
    assert!(size_of::<MirrorHead>() == HEAD_SIZE);
    assert!(core::mem::offset_of!(MirrorHead, flags) == HEAD_SIZE - 6);
    assert!(core::mem::offset_of!(MirrorHead, tag) == HEAD_SIZE - 4);
};

/// Bytes of the head before the `PyObject`.
pub const HEAD_SIZE: usize = 32;
/// Tag of a head followed by a `PyObject` ("X2OB").
pub const HEAD_TAG_OBJECT: u32 = 0x424F_3258;
/// Tag of a `PyObject_Malloc` block that is not an object yet ("X2RW").
pub const HEAD_TAG_RAW: u32 = 0x5752_3258;
/// Tag written when a block is released ("X2FR").
pub const HEAD_TAG_FREED: u32 = 0x5246_3258;

/// The flag bits of [`MirrorHead::flags`] (`docs/contracts/capi.md` §4.2).
#[derive(Clone, Copy, Debug)]
pub struct MirrorFlags;

impl MirrorFlags {
    /// `Py_SIZE`/`Py_SET_SIZE` go through the kind's live-size operations (ABI bit).
    pub const LIVE_SIZE: u16 = 0x0001;
    /// `value` is an x2 heap object registered in the bindings.
    pub const BOUND: u16 = 0x0002;
    /// `value` is an immediate; the object is never in the bindings.
    pub const IMMEDIATE: u16 = 0x0004;
    /// Extension instance: the C payload is authoritative and `tp_dealloc` frees it.
    pub const NATIVE: u16 = 0x0008;
    /// `PyObject_GC_Track`ed.
    pub const TRACKED: u16 = 0x0010;
    /// `tp_finalize` ran (PEP 442).
    pub const FINALIZED: u16 = 0x0020;
    /// The x2 object died while C held references; `value` is `UNBOUND`.
    pub const ORPHAN: u16 = 0x0040;
    /// On the release or drain list.
    pub const QUEUED: u16 = 0x0080;
    /// Deallocation in progress.
    pub const DEALLOC: u16 = 0x0100;
    /// Kept after the count reaches zero while bound.
    pub const PERSIST: u16 = 0x0200;
    /// Made immortal by the runtime (interned identifiers, empty singletons).
    pub const IMMORTAL: u16 = 0x0400;
    /// A tracked C-only block the running major collection reached (`cycles`).
    pub const REACHED: u16 = 0x0800;
    /// An immediate mirror a C API constructor (`PyLong_FromLong`, `PyFloat_FromDouble`, …)
    /// made for its C caller, whose value x2 has not read since ([`value`] clears it): no x2
    /// object can stand for it, so `_Py_Dealloc` frees it at count 0 instead of draining it.
    pub const FRESH: u16 = 0x1000;
    /// The binding holds one counted reference for x2: a C-made object C still references
    /// was handed to x2, so C code sees the count of a shared object (CPython's
    /// `Py_REFCNT(result) == 1` reuse checks). Released when the x2 object dies (`orphan`);
    /// never a root ([`c_count`]).
    pub const X2_REF: u16 = 0x2000;
    /// One bit of per-object state owned by the kind's operations (`DateTime`: the `fold` its
    /// mirror last filled or synced, `datetime::sync`), so it needs no bytes after the
    /// CPython struct, where C subtypes keep their fields.
    pub const KIND_BIT: u16 = 0x4000;
}

/// The references C code holds to `op`: its count without the binding's own
/// ([`MirrorFlags::X2_REF`]). What the collector treats as roots.
///
/// # Safety
/// `op` is a valid object.
#[inline]
pub unsafe fn c_count(op: *mut PyObject) -> u32 {
    // SAFETY: valid object (caller contract).
    unsafe {
        let count = refcnt::count(op);
        if count != 0 && has_head(op) && (*head(op)).flags & MirrorFlags::X2_REF != 0 {
            count - 1
        } else {
            count
        }
    }
}

/// Which C struct follows the `PyObject` header (`docs/contracts/capi.md` §4.3).
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum MirrorKind {
    /// `PyObject_Malloc` block before `PyObject_Init`.
    Raw = 0,
    /// Header only.
    Object = 1,
    /// Extension instance over `object`.
    Native = 2,
    /// `PyHeapTypeObject`.
    Type = 3,
    /// `PyModuleObject`.
    Module = 4,
    /// `PyCMethodObject`.
    CFunction = 5,
    /// `PyDescrObject` family.
    Descr = 6,
    /// `PyLongObject`.
    Long = 7,
    /// `PyFloatObject`.
    Float = 8,
    /// `PyComplexObject`.
    Complex = 9,
    /// `PyUnicodeObject`.
    Str = 10,
    /// `PyBytesObject`.
    Bytes = 11,
    /// `PyByteArrayObject`.
    ByteArray = 12,
    /// `PyMemoryViewObject`.
    MemoryView = 13,
    /// `PyTupleObject` with materialized items.
    Tuple = 14,
    /// `PyListObject` (live size).
    List = 15,
    /// `PyDictObject`.
    Dict = 16,
    /// `PySetObject`.
    Set = 17,
    /// `PySliceObject`.
    Slice = 18,
    /// `PyCellObject`.
    Cell = 19,
    /// Exception structs.
    Exception = 20,
    /// Capsules (reserved, unused).
    Capsule = 21,
    /// `PyCodeObject`.
    Code = 22,
    /// Instances of `datetime.date`/`datetime`/`time`/`timedelta` (CPython's `PyDateTime_*`
    /// structs).
    DateTime = 23,
}

impl MirrorKind {
    /// Number of kinds.
    pub const COUNT: usize = 24;
}

/// The operations an area registers for its kind (`docs/contracts/capi.md` §4.4).
#[derive(Clone, Copy, Debug)]
pub struct KindOps {
    /// Total object size in bytes (`PyObject` header included) of a mirror of the value.
    pub size: fn(&Rt, Value) -> usize,
    /// Fills the kind fields of a fresh mirror (bound, count 1, `ob_type` set); must not run
    /// Python.
    pub init: unsafe fn(&mut Rt, *mut PyObject, Value) -> PyResult<()>,
    /// Builds the x2 value of a C-primary object of the kind at its first crossing.
    pub bind: Option<unsafe fn(&mut Rt, *mut PyObject) -> PyResult<Value>>,
    /// Re-reads mutable facts before a cached mirror is handed out (may allocate; must not run
    /// Python).
    pub refresh: Option<unsafe fn(&mut Rt, *mut PyObject)>,
    /// Releases what the kind fields own (pins are released by Core).
    pub clear: Option<unsafe fn(&mut Rt, *mut PyObject)>,
    /// Current length of a `LIVE_SIZE` mirror.
    pub live_size: Option<unsafe fn(&mut Rt, *mut PyObject) -> isize>,
    /// `Py_SET_SIZE` on a `LIVE_SIZE` mirror.
    pub set_live_size: Option<unsafe fn(&mut Rt, *mut PyObject, isize)>,
}

/// The type bridge's x2 `Type` → borrowed `PyTypeObject*` function (`docs/contracts/capi.md`
/// §8).
pub type TypeToC = unsafe fn(&mut Rt, Gc<Type>) -> PyResult<*mut PyTypeObject>;

/// The types area's instance size of the nearest C-defined type on a type's base chain (0 when
/// there is none): how large a mirror of an x2 object of that type must be.
pub type NativeSize = unsafe fn(*mut PyTypeObject) -> usize;

/// [`KindOps::bind`]: the x2 value of a C-primary object of the kind.
type KindBindFn = unsafe fn(&mut Rt, *mut PyObject) -> PyResult<Value>;

/// A hasher for addresses and small keys: one multiply per word.
#[derive(Default, Clone, Copy, Debug)]
pub struct AddrHasher(u64);

impl Hasher for AddrHasher {
    /// The product with its high half folded into the low bits: the table indexes buckets by
    /// the low bits, which a multiply leaves as poorly mixed as the key's (16-byte aligned
    /// addresses end in four zero bits), and tags entries with the top seven, which it mixes.
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 29)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }

    fn write_u64(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn write_usize(&mut self, word: usize) {
        self.write_u64(word as u64);
    }
}

/// A hash map keyed by addresses.
pub type AddrMap<V> = HashMap<usize, V, BuildHasherDefault<AddrHasher>>;

/// An empty [`BindingMap`] slot.
const EMPTY_SLOT: (usize, NonNull<PyObject>) = (0, NonNull::dangling());

/// The binding table (`CapiState::bindings`, contract §4.5): x2 heap object address → its
/// C object, by open addressing with linear probing (Fibonacci hashing of the address) and
/// deletion by backward shift, so a lookup, insert or removal is one multiply and a few loads.
#[derive(Default)]
pub(crate) struct BindingMap {
    /// `(address, object)` slots, address 0 marking an empty one; empty or a power of two long.
    slots: Vec<(usize, NonNull<PyObject>)>,
    /// Occupied slots.
    len: usize,
    /// `64 - log2(slots.len())`: turns a hash into a slot index.
    shift: u32,
}

impl BindingMap {
    /// Number of bindings.
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    /// The slot index probing for `key` starts at (the table is not empty).
    const fn home(&self, key: usize) -> usize {
        ((key as u64 >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> self.shift) as usize
    }

    /// The C object bound to `key`.
    pub(crate) fn get(&self, key: usize) -> Option<&NonNull<PyObject>> {
        if self.len == 0 {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut index = self.home(key);
        loop {
            let slot = &self.slots[index];
            if slot.0 == key {
                return Some(&slot.1);
            }
            if slot.0 == 0 {
                return None;
            }
            index = (index + 1) & mask;
        }
    }

    /// Binds `key` to `op` (replacing an earlier binding).
    pub(crate) fn insert(&mut self, key: usize, op: NonNull<PyObject>) {
        // At most three quarters full: 16 bytes a slot, about hashbrown's footprint.
        if (self.len + 1) * 4 > self.slots.len() * 3 {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut index = self.home(key);
        loop {
            let slot = &mut self.slots[index];
            if slot.0 == key {
                slot.1 = op;
                return;
            }
            if slot.0 == 0 {
                *slot = (key, op);
                self.len += 1;
                return;
            }
            index = (index + 1) & mask;
        }
    }

    /// Removes the binding of `key`, if any.
    pub(crate) fn remove(&mut self, key: usize) {
        if self.len == 0 {
            return;
        }
        let mask = self.slots.len() - 1;
        let mut hole = self.home(key);
        loop {
            let found = self.slots[hole].0;
            if found == key {
                break;
            }
            if found == 0 {
                return;
            }
            hole = (hole + 1) & mask;
        }
        self.len -= 1;
        let mut next = hole;
        loop {
            next = (next + 1) & mask;
            let key = self.slots[next].0;
            if key == 0 {
                break;
            }
            // The entry may fill the hole unless its home lies after the hole (cyclically).
            let home = self.home(key);
            if next.wrapping_sub(home) & mask >= next.wrapping_sub(hole) & mask {
                self.slots[hole] = self.slots[next];
                hole = next;
            }
        }
        self.slots[hole] = EMPTY_SLOT;
    }

    /// The bound C objects.
    pub(crate) fn values(&self) -> impl Iterator<Item = &NonNull<PyObject>> {
        self.slots
            .iter()
            .filter(|slot| slot.0 != 0)
            .map(|slot| &slot.1)
    }

    /// The bindings as `(address, object)` pairs.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&usize, &NonNull<PyObject>)> {
        self.slots
            .iter()
            .filter(|slot| slot.0 != 0)
            .map(|slot| (&slot.0, &slot.1))
    }

    /// Doubles the table (1024 slots at first) and reinserts every binding.
    fn grow(&mut self) {
        let capacity = (self.slots.len() * 2).max(1024);
        let old = core::mem::replace(&mut self.slots, vec![EMPTY_SLOT; capacity]);
        self.shift = 64 - capacity.trailing_zeros();
        self.len = 0;
        for (key, op) in old {
            if key != 0 {
                self.insert(key, op);
            }
        }
    }
}

/// The type every mirror carries before the types area registers [`TypeToC`].
static mut PLACEHOLDER_TYPE: PyTypeObject = PyTypeObject {
    ob_base: PyVarObject {
        ob_base: PyObject {
            ob_refcnt: _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
            ob_type: null_mut(),
        },
        ob_size: 0,
    },
    tp_name: c"object".as_ptr(),
    tp_basicsize: size_of::<PyObject>() as isize,
    ..PyTypeObject::ZERO
};

/// The head of `op`.
///
/// # Safety
/// `op` has a head ([`has_head`]).
#[inline]
pub const unsafe fn head(op: *mut PyObject) -> *mut MirrorHead {
    // SAFETY: the head precedes the object in the same allocation (caller contract).
    unsafe { op.byte_sub(HEAD_SIZE).cast::<MirrorHead>() }
}

/// The object following `head`.
#[inline]
pub const fn object(head: *mut MirrorHead) -> *mut PyObject {
    head.wrapping_byte_add(HEAD_SIZE).cast::<PyObject>()
}

/// True when `op` was allocated by the runtime (statically allocated objects have no head).
///
/// # Safety
/// `op` is a valid object.
#[inline]
pub unsafe fn has_head(op: *mut PyObject) -> bool {
    // SAFETY: a valid object's header is readable.
    let word = unsafe { (*op).ob_refcnt };
    crate::ffi::ob_flags(word) & crate::ffi::_Py_STATICALLY_ALLOCATED_FLAG == 0
}

/// The flags of a headed object (0 for statics).
///
/// # Safety
/// `op` is a valid object.
#[inline]
pub unsafe fn flags_of(op: *mut PyObject) -> u16 {
    // SAFETY: valid object; the head exists when `has_head` says so.
    unsafe { if has_head(op) { (*head(op)).flags } else { 0 } }
}

/// The registered operations of `kind`.
///
/// # Safety
/// After [`crate::init`].
pub unsafe fn kind_ops(kind: MirrorKind) -> Option<&'static KindOps> {
    // SAFETY: forwarded caller contract.
    unsafe { crate::state() }.kind_ops[kind as usize]
}

/// Bitmask of mirror kinds that may register a [`KindOps::refresh`] callback.
const REFRESH_KINDS: u32 = (1 << MirrorKind::Type as u32)
    | (1 << MirrorKind::List as u32)
    | (1 << MirrorKind::Str as u32)
    | (1 << MirrorKind::ByteArray as u32)
    | (1 << MirrorKind::CFunction as u32);

/// Registers the operations of `kind` (each area's `init`).
///
/// # Safety
/// After [`crate::init`], on the interpreter thread.
pub unsafe fn register_kind(kind: MirrorKind, ops: &'static KindOps) {
    debug_assert!(
        ops.refresh.is_none() || (REFRESH_KINDS & (1 << kind as u32)) != 0,
        "MirrorKind::{kind:?} registers refresh; add it to REFRESH_KINDS"
    );
    // SAFETY: forwarded caller contract.
    unsafe { crate::state() }.kind_ops[kind as usize] = Some(ops);
}

/// Usable size of a system allocation, for the heap's external-memory accounting.
#[cfg(target_vendor = "apple")]
pub(crate) fn usable_size(block: *mut c_void) -> usize {
    // SAFETY: `block` is a live allocation of the system allocator.
    unsafe { libc::malloc_size(block) }
}

/// Usable size of a system allocation, for the heap's external-memory accounting.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn usable_size(block: *mut c_void) -> usize {
    // SAFETY: `block` is a live allocation of the system allocator.
    unsafe { libc::malloc_usable_size(block) }
}

/// Size classes of recycled C blocks: totals of 16 to `16 * BLOCK_CLASSES` bytes, head included.
pub const BLOCK_CLASSES: usize = 32;
/// Most bytes of recycled blocks kept over all size classes.
///
/// They are the blocks a minor collection's sweep releases at once (C blocks count toward the 2 MiB nursery budget as external memory),
/// so that the next nursery's objects reuse them instead of the system allocator.
pub const BLOCK_CACHE_BYTES: usize = 2 << 20;

/// A block of at least `total` bytes for a C object and its head (zeroed when asked).
///
/// It is a recycled block of its size class, else the system allocator's. Returns the block and its size class
/// (`total` rounded up to 16, divided by 16; 0 for blocks too large to recycle), which the caller
/// stores in the head's `reserved`. Counts the block as external heap memory. Null on failure.
///
/// # Safety
/// After [`crate::init`], on the interpreter thread.
pub unsafe fn block_alloc(rt: &mut Rt, total: usize, zeroed: bool) -> (*mut c_void, u8) {
    let rounded = total.next_multiple_of(16);
    let class = rounded / 16;
    if (1..=BLOCK_CLASSES).contains(&class) {
        // SAFETY: forwarded caller contract.
        let state = unsafe { crate::state() };
        let cached = state.free_blocks[class - 1].pop();
        if let Some(block) = cached {
            state.free_bytes -= rounded;
            if zeroed {
                // SAFETY: a recycled block of this class holds at least `rounded` bytes.
                unsafe { block.as_ptr().write_bytes(0, rounded) };
            }
            rt.heap_mut().note_external_alloc(rounded);
            return (block.as_ptr().cast(), u8::try_from(class).unwrap_or(0));
        }
    }
    // SAFETY: the system allocator has no preconditions; the result is checked for null.
    let block = unsafe {
        if zeroed {
            libc::calloc(1, rounded)
        } else {
            libc::malloc(rounded)
        }
    };
    if block.is_null() {
        return (block, 0);
    }
    if (1..=BLOCK_CLASSES).contains(&class) {
        rt.heap_mut().note_external_alloc(rounded);
        (block, u8::try_from(class).unwrap_or(0))
    } else {
        rt.heap_mut().note_external_alloc(usable_size(block));
        (block, 0)
    }
}

/// The bytes a block counts as external heap memory: its size class, or the system allocator's
/// usable size when the class is unknown (0).
///
/// # Safety
/// `head` starts a live block.
pub unsafe fn block_size(head: *mut MirrorHead) -> usize {
    // SAFETY: caller contract.
    match unsafe { (*head).reserved } {
        0 => usable_size(head.cast()),
        class => usize::from(class) * 16,
    }
}

/// Returns the block starting at `head` to its size-class cache, or to the system allocator, and
/// stops counting it as external heap memory.
///
/// # Safety
/// After [`crate::init`]; `head` starts a block nothing refers to any more.
pub unsafe fn block_free(rt: &mut Rt, head: *mut MirrorHead) {
    // SAFETY: caller contract.
    let class = unsafe { (*head).reserved };
    let size = if class != 0 {
        usize::from(class) * 16
    } else {
        usable_size(head.cast())
    };
    rt.heap_mut().note_external_free(size);
    if !POISON.load(core::sync::atomic::Ordering::Relaxed) {
        // SAFETY: forwarded caller contract.
        unsafe { block_release_class(head, class, size) };
        return;
    }
    // SAFETY: the block is `size` bytes, head included, and nothing uses it any more.
    if let Some(oldest) = unsafe { quarantine(head, size) } {
        let oldest = oldest.as_ptr();
        // SAFETY: a quarantined block, unused; its head still holds its size class.
        let old_class = unsafe { (*oldest).reserved };
        let old_size = if old_class != 0 {
            usize::from(old_class) * 16
        } else {
            usable_size(oldest.cast())
        };
        // SAFETY: as above.
        unsafe { block_release_class(oldest, old_class, old_size) };
    }
}

/// Byte the object part of a poisoned block is filled with.
const POISON_BYTE: u8 = 0xDB;
/// `ob_refcnt` of a poisoned object: no `_Py_STATICALLY_ALLOCATED_FLAG` (its head stays
/// reachable) and a count the inline `Py_INCREF`/`Py_DECREF` treat as immortal (no
/// `_Py_Dealloc` of a freed block).
const POISON_REFCNT: isize = 0xDBDB_DBDB;
/// Blocks kept out of reuse while poisoning is on.
const QUARANTINE: usize = 8192;

/// Whether freed blocks are poisoned and quarantined ([`enable_poison`]).
static POISON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Turns on poisoning (`--gc-verify`, debug builds).
///
/// Every freed C block is filled with
/// [`POISON_BYTE`] after its head (tagged [`HEAD_TAG_FREED`]) and kept out of reuse for the
/// next [`QUARANTINE`] frees, so a C API function handed a dangling `PyObject*` aborts naming
/// its caller ([`value`]) and C code reading one finds a poisoned type pointer, instead of
/// reading a reused block.
pub fn enable_poison() {
    POISON.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Poisons the freed block at `head` (`size` bytes) and quarantines it; returns the oldest
/// quarantined block once the quarantine is full, for the caller to release.
///
/// # Safety
/// After [`crate::init`]; `head` starts a block of `size` bytes nothing uses any more.
#[cold]
#[inline(never)]
unsafe fn quarantine(head: *mut MirrorHead, size: usize) -> Option<NonNull<MirrorHead>> {
    // SAFETY: caller contract: the object part follows the head inside the block.
    unsafe {
        (*head).tag = HEAD_TAG_FREED;
        (*head).value = Value::UNBOUND;
        let object = head.cast::<u8>().add(HEAD_SIZE);
        if size > HEAD_SIZE {
            object.write_bytes(POISON_BYTE, size - HEAD_SIZE);
        }
        if size >= HEAD_SIZE + size_of::<PyObject>() {
            let op = object.cast::<PyObject>();
            (*op).ob_refcnt = POISON_REFCNT;
        }
        let queue = &mut crate::state().quarantine;
        queue.push_back(NonNull::new_unchecked(head));
        if queue.len() > QUARANTINE {
            queue.pop_front()
        } else {
            None
        }
    }
}

/// Returns the block starting at `head` (`size` bytes, size class `class`) to its
/// size-class cache, or to the system allocator.
///
/// # Safety
/// After [`crate::init`]; `head` starts a block nothing refers to any more.
#[inline]
unsafe fn block_release_class(head: *mut MirrorHead, class: u8, size: usize) {
    let class = usize::from(class);
    if class != 0 && class <= BLOCK_CLASSES {
        // SAFETY: forwarded caller contract.
        let state = unsafe { crate::state() };
        if state.free_bytes + size <= BLOCK_CACHE_BYTES {
            state.free_bytes += size;
            // SAFETY: `head` is non-null (a live block).
            state.free_blocks[class - 1].push(unsafe { NonNull::new_unchecked(head.cast()) });
            return;
        }
    }
    // SAFETY: every block comes from the system allocator.
    unsafe { libc::free(head.cast()) };
}

/// Allocates a zeroed C object of `size` bytes (header included) with a head.
///
/// The head is tagged OBJECT with `value = UNBOUND`; the object has count 1 and `ob_type`
/// (one reference taken when the type has a head). Raises `MemoryError`.
///
/// # Safety
/// After [`crate::init`]; `ob_type` is null or a valid type object.
#[inline]
pub unsafe fn alloc_object(
    rt: &mut Rt,
    size: usize,
    kind: MirrorKind,
    ob_type: *mut PyTypeObject,
) -> PyResult<*mut PyObject> {
    // SAFETY: forwarded caller contract; no special ownership flags.
    unsafe { alloc_object_with_flags(rt, size, kind, ob_type, 0) }
}

/// Allocates a C-primary object with its initial ownership flags.
///
/// # Safety
/// As for [`alloc_object`]; `flags` is zero or `NATIVE` for a C-owned payload.
pub(crate) unsafe fn alloc_object_with_flags(
    rt: &mut Rt,
    size: usize,
    kind: MirrorKind,
    ob_type: *mut PyTypeObject,
    flags: u16,
) -> PyResult<*mut PyObject> {
    let body = size.max(size_of::<PyObject>()).next_multiple_of(16);
    // SAFETY: after init (caller contract).
    let (block, class) = unsafe { block_alloc(rt, HEAD_SIZE + body, true) };
    if block.is_null() {
        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
    }
    let head = block.cast::<MirrorHead>();
    let op = object(head);
    // SAFETY: the block is zeroed, 16-byte aligned and large enough for the head and object.
    unsafe {
        head.write(MirrorHead {
            value: Value::UNBOUND,
            pins: null_mut(),
            link: u32::MAX,
            track: u32::MAX,
            kind,
            reserved: class,
            flags,
            tag: HEAD_TAG_OBJECT,
        });
        (*op).ob_refcnt = 1;
        (*op).ob_type = ob_type;
        if !ob_type.is_null() {
            refcnt::incref(ob_type.cast());
        }
    }
    Ok(op)
}

/// Frees the block of a headed object whose last reference is gone (no clearing).
///
/// # Safety
/// `op` has a head, nothing refers to it any more, and it is not on a Core list.
pub unsafe fn free_object(rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: caller contract.
    let head = unsafe { head(op) };
    // SAFETY: the head is valid until freed here; the block came from `block_alloc` or the
    // system allocator (W2's), both of which `block_free` takes.
    unsafe {
        if (*head).flags & MirrorFlags::TRACKED != 0 {
            crate::cycles::untrack(op);
        }
        (*head).tag = HEAD_TAG_FREED;
        block_free(rt, head);
    }
}

/// Makes `value` the x2 value of the headed object `op`.
///
/// Heap values are registered in the bindings (an extension block bound to its companion only on `young`: the companion holds
/// its block), immediates are flagged `IMMEDIATE`. A value with a C payload (an extension
/// block's companion, a NATIVE mirror) whose class is a Python class is registered for
/// finalization: the collector then keeps it, and its class, alive until `gc_hooks::finalize`
/// ran its C deallocator, as CPython's heap types outlive their instances (each holds a
/// reference to its type).
///
/// # Safety
/// After [`crate::init`]; `op` has a head and no value yet; a heap `value` has no C object yet.
pub unsafe fn bind(rt: &mut Rt, op: *mut PyObject, value: Value) {
    // SAFETY: caller contract.
    let head = unsafe { head(op) };
    // SAFETY: the head is valid.
    unsafe {
        (*head).value = value;
        (*head).flags &= !MirrorFlags::ORPHAN;
        if value.is_heap() {
            (*head).flags |= MirrorFlags::BOUND;
            let companion = Gc::<CObject>::downcast(value).is_some();
            let state = crate::state();
            if !companion {
                bindings_insert(state, value.addr(), NonNull::new_unchecked(op));
            }
            list_push(&mut state.young, op);
            if (companion || (*head).flags & MirrorFlags::NATIVE != 0)
                && rt.type_of(value).has_flags(TypeFlags::HEAP_TYPE)
            {
                rt.register_finalizer(value);
            }
        } else {
            (*head).flags |= MirrorFlags::IMMEDIATE;
        }
    }
}

/// Lists the headed object `op` on `list` (`CapiState::young` or `natives`); its head's
/// `link` becomes the index.
///
/// # Safety
/// `op` has a head and is not listed.
pub(crate) unsafe fn list_push(list: &mut Vec<NonNull<PyObject>>, op: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        (*head(op)).link = u32::try_from(list.len()).unwrap_or(u32::MAX);
        list.push(NonNull::new_unchecked(op));
    }
}

/// Removes the headed object `op` from `list` (`CapiState::young` or `natives`) when it is
/// listed there; true when it was.
///
/// # Safety
/// `op` has a head; the entries of `list` are valid headed objects.
pub(crate) unsafe fn list_remove(list: &mut Vec<NonNull<PyObject>>, op: *mut PyObject) -> bool {
    // SAFETY: caller contract.
    unsafe {
        let head = head(op);
        let index = (*head).link as usize;
        if index >= list.len() || list[index].as_ptr() != op {
            return false;
        }
        (*head).link = u32::MAX;
        list.swap_remove(index);
        if let Some(moved) = list.get(index) {
            (*self::head(moved.as_ptr())).link = u32::try_from(index).unwrap_or(u32::MAX);
        }
        true
    }
}

/// Removes the binding of the headed object `op` (its value becomes `UNBOUND`).
///
/// # Safety
/// After [`crate::init`]; `op` has a head.
pub unsafe fn unbind(op: *mut PyObject) {
    // SAFETY: caller contract.
    let head = unsafe { head(op) };
    // SAFETY: the head is valid.
    unsafe {
        let value = (*head).value;
        if (*head).flags & MirrorFlags::BOUND != 0 && value.is_heap() {
            let state = crate::state();
            if Gc::<CObject>::downcast(value).is_none() {
                bindings_remove(state, value.addr());
            }
            if !list_remove(&mut state.young, op) {
                list_remove(&mut state.natives, op);
            }
        }
        (*head).link = u32::MAX;
        (*head).value = Value::UNBOUND;
        (*head).flags &= !(MirrorFlags::BOUND | MirrorFlags::IMMEDIATE);
    }
}

/// The x2 type a `PyTypeObject` is bound to (its `tp_cache`), or `None` before it is ready.
///
/// # Safety
/// `tp` is a valid type object.
pub unsafe fn type_of_c(tp: *mut PyTypeObject) -> Option<Gc<Type>> {
    // SAFETY: valid type object (caller contract).
    let cache = unsafe { (*tp).tp_cache };
    // SAFETY: the type bridge stores only x2 `Type` header addresses in `tp_cache`, and those
    // types stay alive while their C type is in use.
    NonNull::new(cache.cast::<GcHeader>()).map(|header| unsafe { Gc::from_header(header) })
}

/// The `PyTypeObject*` of `type(value)` (borrowed).
///
/// # Safety
/// After [`crate::init`].
pub unsafe fn ob_type_of(rt: &mut Rt, value: Value) -> PyResult<*mut PyTypeObject> {
    let ty = rt.type_of(value);
    // SAFETY: forwarded caller contract.
    match unsafe { crate::state() }.type_to_c {
        // SAFETY: the registered bridge is called with a live type.
        Some(type_to_c) => unsafe { type_to_c(rt, ty) },
        None => Ok(&raw mut PLACEHOLDER_TYPE),
    }
}

/// The mirror kind of an x2 value (`docs/contracts/capi.md` §4.3).
pub fn kind_of(rt: &Rt, value: Value) -> MirrorKind {
    if value.is_float() {
        return MirrorKind::Float;
    }
    if value.is_int() || value.is_bool() {
        return MirrorKind::Long;
    }
    let Some(family) = family_of(value) else {
        return MirrorKind::Object;
    };
    match family {
        ObjKind::CObject => MirrorKind::Native,
        ObjKind::Type => MirrorKind::Type,
        ObjKind::Module => MirrorKind::Module,
        ObjKind::Str => MirrorKind::Str,
        ObjKind::Bytes => MirrorKind::Bytes,
        ObjKind::ByteArray => MirrorKind::ByteArray,
        ObjKind::Tuple => MirrorKind::Tuple,
        ObjKind::List => MirrorKind::List,
        ObjKind::Dict | ObjKind::FrozenDict => MirrorKind::Dict,
        ObjKind::Set | ObjKind::FrozenSet => MirrorKind::Set,
        ObjKind::BigInt if objects::int::python_object(value).is_some() => MirrorKind::Long,
        ObjKind::Slice => MirrorKind::Slice,
        ObjKind::Cell => MirrorKind::Cell,
        ObjKind::Exception => MirrorKind::Exception,
        ObjKind::Code => MirrorKind::Code,
        ObjKind::NativeFunction => match rt.type_of(value).builtin.get() {
            Some(BuiltinType::BuiltinFunction) => MirrorKind::CFunction,
            Some(
                BuiltinType::MethodDescriptor
                | BuiltinType::ClassMethodDescriptor
                | BuiltinType::WrapperDescriptor
                | BuiltinType::GetSetDescriptor,
            ) => MirrorKind::Descr,
            _ => MirrorKind::Object,
        },
        ObjKind::Instance if rt.is_exact(value, BuiltinType::MemberDescriptor) => MirrorKind::Descr,
        _ => {
            let ty = rt.type_of(value);
            if ty.has_flags(TypeFlags::FLOAT_SUBCLASS) {
                MirrorKind::Float
            } else if mro::is_subtype(ty, rt.ty(BuiltinType::Complex)) {
                MirrorKind::Complex
            } else if mro::is_subtype(ty, rt.ty(BuiltinType::MemoryView)) {
                MirrorKind::MemoryView
            } else if crate::datetime::is_instance(ty) {
                MirrorKind::DateTime
            } else {
                MirrorKind::Object
            }
        }
    }
}

/// The size of a mirror of `kind` when its area registered no operations.
const fn default_size(kind: MirrorKind) -> usize {
    match kind {
        MirrorKind::Float => size_of::<PyFloatObject>(),
        _ => size_of::<PyObject>(),
    }
}

/// New reference to the C object of `value`; null with an exception pending on failure
/// (`docs/contracts/capi.md` §5).
///
/// # Safety
/// After [`crate::init`], on the interpreter thread.
pub unsafe fn new_ref(rt: &mut Rt, value: Value) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { try_new_ref(rt, value) }.unwrap_or(null_mut())
}

/// [`new_ref`] as a `PyResult`.
///
/// # Safety
/// As for [`new_ref`].
#[inline]
pub unsafe fn try_new_ref(rt: &mut Rt, value: Value) -> PyResult<*mut PyObject> {
    if let Some(companion) = Gc::<CObject>::downcast(value) {
        let block = companion.block() as *mut PyObject;
        if block.is_null() {
            return Err(rt.raise(Exc::SystemError, "the C object was deallocated"));
        }
        // SAFETY: a companion's block stays allocated while the companion holds it.
        unsafe { refcnt::incref(block) };
        return Ok(block);
    }
    // SAFETY: forwarded caller contract; `value` has no C companion.
    unsafe { new_ref_without_companion(rt, value) }
}

/// Mirrors of ordinary x2 objects and immediates.
///
/// # Safety
/// After init; `value` has no C companion.
#[inline(never)]
unsafe fn new_ref_without_companion(rt: &mut Rt, value: Value) -> PyResult<*mut PyObject> {
    if !value.is_heap() {
        if let Some(op) = statics::static_for(value) {
            return Ok(op);
        }
        if value.is_float() || value.is_int() {
            // SAFETY: forwarded caller contract.
            if let Some(op) = unsafe { reuse_immediate(value) } {
                return Ok(op);
            }
            // SAFETY: forwarded caller contract.
            if let Some(op) = unsafe { reuse_spare(rt, value) }? {
                return Ok(op);
            }
            // SAFETY: forwarded caller contract.
            return unsafe { create(rt, value) };
        }
        return Err(rt.raise(
            Exc::SystemError,
            "an internal marker value crossed into the C API",
        ));
    }
    // SAFETY: `value` is a heap object without a C companion; after init.
    if let Some(op) = unsafe { lookup_binding(value) } {
        // SAFETY: bound objects are valid while bound.
        unsafe {
            refcnt::incref(op);
            if let Err(raised) = refresh(rt, op, value) {
                refcnt::decref(op);
                return Err(raised);
            }
        }
        return Ok(op);
    }
    if let Some(ty) = Gc::<Type>::downcast(value)
        // SAFETY: forwarded caller contract.
        && let Some(type_to_c) = unsafe { crate::state() }.type_to_c
    {
        // SAFETY: the registered bridge is called with a live type.
        let tp = unsafe { type_to_c(rt, ty) }?.cast::<PyObject>();
        // SAFETY: the bridge returns a valid type object.
        unsafe { refcnt::incref(tp) };
        return Ok(tp);
    }
    // SAFETY: forwarded caller contract.
    unsafe { create(rt, value) }
}

/// Creates the mirror of `value` (bound for heap values, `IMMEDIATE` otherwise).
unsafe fn create(rt: &mut Rt, value: Value) -> PyResult<*mut PyObject> {
    let wanted = kind_of(rt, value);
    // SAFETY: after init (caller contract).
    let ops = unsafe { kind_ops(wanted) };
    let kind = if ops.is_some() || (wanted == MirrorKind::Float && value.is_float()) {
        wanted
    } else {
        MirrorKind::Object
    };
    let mut size = match ops {
        Some(ops) => (ops.size)(rt, value),
        None => default_size(kind),
    };
    // SAFETY: after init.
    let tp = unsafe { ob_type_of(rt, value) }?;
    // A C subtype of a builtin or native static type (numpy's float64, str_; gevent's
    // `ValuedWeakRef` over `weakref.ref`, whose kind has no operations) has C fields after the
    // CPython struct: the instance size of the nearest C-defined type on its base chain (types
    // area), in a NATIVE mirror that lives as long as the value. Immediates are exact builtins.
    let native = if value.is_heap() {
        // SAFETY: after init; `tp` is a valid type object.
        let basic = match unsafe { crate::state() }.native_size {
            // SAFETY: the registered function is called with a valid type object.
            Some(native_size) => unsafe { native_size(tp) },
            None => 0,
        };
        if kind == MirrorKind::Long {
            // SAFETY: `tp` is the resolved C type and `size` is the Long kind's digit
            // storage. Even a non-native Python subtype can advertise a larger layout.
            let Some(extent) = (unsafe { crate::long::mirror_extent(tp, size) }) else {
                return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
            };
            size = extent.max(basic);
            basic != 0
        } else if basic > size {
            size = basic;
            true
        } else {
            false
        }
    } else {
        false
    };
    // SAFETY: after init; `tp` is a valid type object.
    let op = unsafe { alloc_object(rt, size, kind, tp) }?;
    if native {
        // SAFETY: fresh headed object.
        unsafe { (*head(op)).flags |= MirrorFlags::NATIVE };
    }
    // SAFETY: fresh headed object without a value; `value` has no C object (looked up first).
    unsafe { bind(rt, op, value) };
    if ops.is_none() {
        // SAFETY: fresh object of the size of its kind's struct.
        unsafe { fill_default(op, value) };
    }
    if let Some(ops) = ops
        // SAFETY: fresh, bound mirror of `value` (the KindOps contract).
        && let Err(raised) = unsafe { (ops.init)(rt, op, value) }
    {
        // SAFETY: the mirror is ours alone; its clear copes with partially filled fields.
        unsafe {
            unbind(op);
            free_mirror(rt, op);
        }
        return Err(raised);
    }
    Ok(op)
}

/// Entries of `CapiState::immediates`.
pub const IMMEDIATE_CACHE: usize = 64;

/// The `CapiState::immediates` entry of an immediate's bits.
const fn immediate_slot(bits: u64) -> usize {
    (bits.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize % IMMEDIATE_CACHE
}

/// A cached unreferenced mirror of the immediate `value`, now with count 1
/// ([`retire_immediate`]).
///
/// # Safety
/// After [`crate::init`], on the interpreter thread.
unsafe fn reuse_immediate(value: Value) -> Option<*mut PyObject> {
    let bits = value.to_bits();
    // SAFETY: caller contract.
    let slot = &mut unsafe { crate::state() }.immediates[immediate_slot(bits)];
    if slot.0 != bits || slot.1.is_null() {
        return None;
    }
    let op = core::mem::replace(slot, (0, null_mut())).1;
    // SAFETY: cached mirrors stay allocated while cached.
    unsafe {
        if refcnt::count(op) != 0 {
            // A stale C pointer revived it: it is no longer free to hand out.
            return None;
        }
        refcnt::set_count(op, 1);
    }
    Some(op)
}

/// Most spare immediate mirrors kept per kind (`CapiState::spare_immediates`).
const SPARE_IMMEDIATES: usize = 32;

/// The `CapiState::spare_immediates` list of an immediate mirror of `kind`.
const fn spare_list(kind: MirrorKind) -> Option<usize> {
    match kind {
        MirrorKind::Long => Some(0),
        MirrorKind::Float => Some(1),
        _ => None,
    }
}

/// A spare unreferenced immediate mirror of `value`'s kind ([`retire_immediate`]) made the
/// mirror of `value`, now with count 1: an exact int or float mirror has the same size, type
/// and flags whatever its value, so only the value and the kind fields change.
///
/// # Safety
/// After [`crate::init`]; `value` is an immediate int or float.
unsafe fn reuse_spare(rt: &mut Rt, value: Value) -> PyResult<Option<*mut PyObject>> {
    let (list, kind) = if value.is_float() {
        (1, MirrorKind::Float)
    } else {
        (0, MirrorKind::Long)
    };
    // SAFETY: caller contract.
    let Some(op) = unsafe { crate::state() }.spare_immediates[list].pop() else {
        return Ok(None);
    };
    let op = op.as_ptr();
    // SAFETY: spare mirrors stay allocated while listed.
    unsafe {
        if refcnt::count(op) != 0 {
            // A stale C pointer revived it: it is no longer free to hand out.
            return Ok(None);
        }
        (*head(op)).value = value;
        refcnt::set_count(op, 1);
        match kind_ops(kind) {
            Some(ops) => {
                if let Err(raised) = (ops.init)(rt, op, value) {
                    refcnt::set_count(op, 0);
                    free_mirror(rt, op);
                    return Err(raised);
                }
            }
            None => fill_default(op, value),
        }
    }
    Ok(Some(op))
}

/// Tries to cache an unreferenced immediate mirror without touching `rt`; `false` when it
/// must be freed instead.
///
/// # Safety
/// After [`crate::init`]; `op` is a headed IMMEDIATE mirror with count 0 that nothing lists.
#[inline]
unsafe fn try_retire_immediate(op: *mut PyObject) -> bool {
    // SAFETY: caller contract.
    let head = unsafe { head(op) };
    // SAFETY: the head is valid.
    let pinned = unsafe { !(*head).pins.is_null() };
    if POISON.load(core::sync::atomic::Ordering::Relaxed) || pinned {
        return false;
    }
    // SAFETY: as above.
    let bits = unsafe {
        (*head).flags &= !(MirrorFlags::FRESH | MirrorFlags::QUEUED);
        (*head).value.to_bits()
    };
    // SAFETY: after init (caller contract).
    let state = unsafe { crate::state() };
    let slot = &mut state.immediates[immediate_slot(bits)];
    // The entry keeps the value it holds (a loop over many values passes through).
    if slot.1.is_null() {
        *slot = (bits, op);
        return true;
    }
    // SAFETY: as above.
    let kind = unsafe { (*head).kind };
    if let Some(list) = spare_list(kind)
        && state.spare_immediates[list].len() < SPARE_IMMEDIATES
        && let Some(op) = NonNull::new(op)
    {
        state.spare_immediates[list].push(op);
        return true;
    }
    false
}

/// Ends an immediate mirror whose count is 0: kept for the next crossing of its value when
/// its cache entry is free, else as a spare for any value of its kind while there is room,
/// else freed (always when poisoning is on, so a dangling pointer is still caught).
///
/// # Safety
/// After [`crate::init`]; `op` is a headed IMMEDIATE mirror with count 0 that nothing lists.
pub(crate) unsafe fn retire_immediate(rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    if !unsafe { try_retire_immediate(op) } {
        // SAFETY: caller contract.
        unsafe { free_mirror(rt, op) };
    }
}

/// [`retire_immediate`] for a `FRESH` immediate mirror in `_Py_Dealloc`, looking up `rt`
/// only when the mirror must actually be freed.
///
/// # Safety
/// After [`crate::init`], on the interpreter thread; `op` is a headed IMMEDIATE mirror with
/// count 0 that nothing lists.
pub(crate) unsafe fn retire_immediate_fresh(op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    if !unsafe { try_retire_immediate(op) } {
        // SAFETY: exported-function contract and caller contract.
        unsafe { free_mirror(crate::rt(), op) };
    }
}

/// Fills the fields Core knows for kinds whose area registered nothing (immediate floats).
unsafe fn fill_default(op: *mut PyObject, value: Value) {
    if value.is_float() {
        // SAFETY: a Float mirror is at least a PyFloatObject.
        unsafe { (*op.cast::<PyFloatObject>()).ob_fval = value.as_f64() };
    }
}

/// Re-reads `ob_type` and the kind's mutable facts of a cached mirror before a hand-out.
unsafe fn refresh(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    // SAFETY: `op` is a valid bound object (caller contract).
    unsafe {
        if !has_head(op) {
            return Ok(());
        }
        let tp = (*op).ob_type;
        let ty = rt.type_of(value);
        if tp.is_null() || type_of_c(tp) != Some(ty) {
            let fresh = ob_type_of(rt, value)?;
            refcnt::incref(fresh.cast());
            (*op).ob_type = fresh;
            if !tp.is_null() {
                refcnt::decref(tp.cast());
            }
        } else if has_head(tp.cast())
            && (*head(tp.cast())).kind == MirrorKind::Type
            && let Some(ops) = kind_ops(MirrorKind::Type)
            && let Some(refresh) = ops.refresh
        {
            refresh(rt, tp.cast());
        }
        let kind = (*head(op)).kind;
        if (REFRESH_KINDS & (1 << kind as u32)) != 0
            && let Some(ops) = kind_ops(kind)
            && let Some(refresh) = ops.refresh
        {
            refresh(rt, op);
        }
    }
    Ok(())
}

/// The existing C object of a bound heap value, without creating one or counting.
///
/// # Safety
/// After [`crate::init`].
pub unsafe fn lookup(value: Value) -> Option<*mut PyObject> {
    if !value.is_heap() {
        return None;
    }
    if let Some(companion) = Gc::<CObject>::downcast(value) {
        return NonNull::new(companion.block() as *mut PyObject).map(NonNull::as_ptr);
    }
    // SAFETY: `value` is a heap object without a C companion; after init.
    unsafe { lookup_binding(value) }
}

/// The bindings-table lookup for a heap value without a C companion.
///
/// # Safety
/// After init and `value` is a heap object.
#[inline]
unsafe fn lookup_binding(value: Value) -> Option<*mut PyObject> {
    // SAFETY: forwarded caller contract.
    let state = unsafe { crate::state() };
    let address = value.addr();
    let slot = cache_slot(address);
    let (cached, op) = state.lookup_cache[slot];
    if cached == address {
        return Some(op);
    }
    let op = state.bindings.get(address)?.as_ptr();
    state.lookup_cache[slot] = (address, op);
    Some(op)
}

/// Entries of `CapiState::lookup_cache`.
pub const LOOKUP_CACHE: usize = 256;

/// The `lookup_cache` entry an address maps to.
const fn cache_slot(address: usize) -> usize {
    ((address >> 4) ^ (address >> 12)) & (LOOKUP_CACHE - 1)
}

/// Binds the heap object at `address` to `op` in `bindings` (and its cache entry).
pub(crate) fn bindings_insert(state: &mut CapiState, address: usize, op: NonNull<PyObject>) {
    state.bindings.insert(address, op);
    state.lookup_cache[cache_slot(address)] = (address, op.as_ptr());
}

/// Removes the binding of the heap object at `address` from `bindings` (and its cache entry).
pub(crate) fn bindings_remove(state: &mut CapiState, address: usize) {
    state.bindings.remove(address);
    let entry = &mut state.lookup_cache[cache_slot(address)];
    if entry.0 == address {
        *entry = (0, null_mut());
    }
}

/// Borrowed reference to the C object of `value`, valid while `owner` lives and its slot
/// `key` holds the same value (`docs/contracts/capi.md` §5.1); null with an exception on
/// failure.
///
/// # Safety
/// After [`crate::init`]; `owner` is a valid object.
pub unsafe fn borrow_in(
    rt: &mut Rt,
    owner: *mut PyObject,
    key: PinKey,
    value: Value,
) -> *mut PyObject {
    // Statics (None, booleans, small ints, …) are immortal: never pinned.
    if let Some(op) = statics::static_for(value) {
        return op;
    }
    // SAFETY: valid owner (caller contract).
    let owner_has_head = unsafe { has_head(owner) };
    if owner_has_head
        // SAFETY: valid headed owner.
        && let Some(existing) = unsafe { pins::find_same(owner, key, value) }
    {
        return existing;
    }
    // SAFETY: forwarded caller contract.
    let op = unsafe { new_ref(rt, value) };
    if op.is_null() {
        return op;
    }
    // SAFETY: `op` is a valid object we hold one reference to.
    unsafe {
        if !has_head(op) || refcnt::is_immortal(op) || !owner_has_head {
            refcnt::decref(op);
        } else {
            pins::set(owner, key, op);
        }
    }
    op
}

/// The x2 value of `op` (borrowed; the count is unchanged). Binds a C-primary object first,
/// which may allocate.
///
/// # Safety
/// After [`crate::init`]; `op` is null or a valid object.
#[track_caller]
pub unsafe fn value(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    if op.is_null() {
        return Err(rt.raise(Exc::SystemError, "NULL object passed to the C API"));
    }
    // SAFETY: valid object (caller contract).
    if !unsafe { has_head(op) } {
        // SAFETY: forwarded caller contract.
        return unsafe { static_value(rt, op) };
    }
    // SAFETY: headed object.
    let head = unsafe { head(op) };
    // SAFETY: the head is valid.
    let (tag, flags, current, kind) =
        unsafe { ((*head).tag, (*head).flags, (*head).value, (*head).kind) };
    if tag != HEAD_TAG_OBJECT {
        let caller = core::panic::Location::caller();
        crate::fatal(&format!(
            "{} C object {op:p} passed to the C API at {caller}",
            if tag == HEAD_TAG_FREED {
                "a freed (poisoned)"
            } else {
                "a raw"
            }
        ));
    }
    if flags & (MirrorFlags::BOUND | MirrorFlags::IMMEDIATE) != 0 {
        if flags & MirrorFlags::FRESH != 0 {
            // SAFETY: the head is valid; x2 may keep the value from here on.
            unsafe { (*head).flags = flags & !MirrorFlags::FRESH };
        }
        if kind == MirrorKind::DateTime {
            // SAFETY: a bound datetime mirror of `current`.
            unsafe { crate::datetime::sync(rt, op, current) }?;
        }
        return Ok(current);
    }
    if kind == MirrorKind::Native {
        // SAFETY: an unbound extension block (C-primary or orphaned).
        return unsafe { bind_native(rt, op) };
    }
    // SAFETY: after init.
    let Some(bind_fn) = (unsafe { kind_ops(kind) }).and_then(|ops| ops.bind) else {
        return Err(rt.raise(
            Exc::SystemError,
            if flags & MirrorFlags::ORPHAN != 0 {
                "a C object whose Python object was destroyed crossed into Python"
            } else {
                "a C object of this kind cannot cross into Python"
            },
        ));
    };
    // SAFETY: an unbound object of this kind (the KindOps contract).
    let bound = unsafe { bind_fn(rt, op) }?;
    if kind == MirrorKind::Long {
        if !bound.is_heap() {
            // V3 represents this exact int as an immediate. Do not admit the C-owned
            // allocation to a cache whose blocks must fit any immediate's digits.
            return Ok(bound);
        }
        // SAFETY: a fresh binding; the C allocation retains its identity across crossings.
        unsafe {
            bind(rt, op, bound);
            crate::long::retain_bound(op);
        }
    } else {
        // SAFETY: the object has no value; a heap `bound` is fresh, hence unbound.
        unsafe { bind(rt, op, bound) };
    }
    Ok(bound)
}

/// The value of a statically allocated object: a singleton, a builtin or extension static
/// type, or a statically allocated extension instance (companion created and rooted on first
/// use).
unsafe fn static_value(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    if let Some(value) = statics::value_of_static(op) {
        return Ok(value);
    }
    // SAFETY: valid object (caller contract).
    let ob_type = unsafe { (*op).ob_type };
    if ob_type.is_null() {
        return Err(rt.raise(Exc::SystemError, "a static C object has no type"));
    }
    // SAFETY: valid type object.
    if unsafe { (*ob_type).tp_flags } & Py_TPFLAGS_TYPE_SUBCLASS != 0 {
        // SAFETY: `op` is a type object.
        return match unsafe { type_of_c(op.cast()) } {
            Some(ty) => Ok(ty.value(rt)),
            None => Err(rt.raise(
                Exc::SystemError,
                "a C type crossed into Python before PyType_Ready",
            )),
        };
    }
    // SAFETY: after init.
    let state = unsafe { crate::state() };
    if let Some(&index) = state.static_instances.get(&op.addr()) {
        return Ok(state.roots[index]);
    }
    // SAFETY: valid type object; readied first if needed, as for an extension block.
    let ty = unsafe { crate::types::ensure_ready(rt, ob_type) }?;
    let companion = cobject::alloc(rt, ty, op.addr())?;
    let companion_value = companion.value(rt);
    // SAFETY: after init.
    let index = unsafe { crate::add_root(companion_value) };
    // SAFETY: after init (the state reference is not kept across the allocation above).
    unsafe { crate::state() }
        .static_instances
        .insert(op.addr(), index);
    Ok(companion_value)
}

/// Creates the companion of an unbound extension block and binds it.
///
/// An instance of a static type C has not readied yet readies the type first: CPython lets
/// `PyObject_New` run before `PyType_Ready` and readies the type when the object is first used
/// (`PyObject_GenericGetAttr`); f2py's `PyFortran_Type` instances reach the module dict before
/// its `PyInit_*` readies the type (scipy's `_fblas`).
unsafe fn bind_native(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: valid object (caller contract).
    let ob_type = unsafe { (*op).ob_type };
    // SAFETY: valid type object; fast path when the type is already ready.
    let ty = match unsafe { type_of_c(ob_type) } {
        Some(ty) => ty,
        // SAFETY: valid type object (caller contract).
        None => unsafe { crate::types::ensure_ready(rt, ob_type) }?,
    };
    let companion = cobject::alloc(rt, ty, op.addr())?;
    let companion_value = companion.value(rt);
    // SAFETY: `op` is a headed, unbound extension block and `companion` is a fresh heap CObject.
    unsafe {
        let head = head(op);
        (*head).value = companion_value;
        (*head).flags = ((*head).flags & !MirrorFlags::ORPHAN) | MirrorFlags::BOUND;
        list_push(&mut crate::state().young, op);
    }
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        rt.register_finalizer(companion_value);
    }
    Ok(companion_value)
}

/// [`value`] then one reference released (also on failure).
///
/// A tuple, str or bytes C hands over while it keeps another reference (a result tuple an
/// iterator reuses when `Py_REFCNT(result) == 1`, a cached object) keeps the handed-over
/// reference as the binding's own ([`MirrorFlags::X2_REF`]): while the x2 object lives, C
/// code sees the object shared, as CPython's count would show the new owner's reference.
///
/// # Safety
/// As for [`value`]; the caller owns one reference to a non-null `op`.
#[track_caller]
pub unsafe fn steal(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: forwarded caller contract.
    let result = unsafe { value(rt, op) };
    if op.is_null() {
        return result;
    }
    // SAFETY: the caller's reference keeps `op` valid until released here.
    unsafe {
        if result.is_ok()
            && has_head(op)
            && matches!(
                (*head(op)).kind,
                MirrorKind::Tuple | MirrorKind::Str | MirrorKind::Bytes
            )
            && refcnt::count(op) > 1
            && (*head(op)).flags & (MirrorFlags::BOUND | MirrorFlags::X2_REF) == MirrorFlags::BOUND
        {
            // C keeps it: the caller's reference becomes the binding's.
            (*head(op)).flags |= MirrorFlags::X2_REF;
        } else {
            refcnt::decref(op);
        }
    }
    result
}

/// [`steal`] for the result a C function returns to x2 (the trampolines' conversion, inside
/// the call's [`CallScope`](crate::CallScope)).
///
/// A result whose mirror was bound during this C call and that C no longer references once
/// the result's reference is consumed (a bound method `PyObject_GenericGetAttr` made, a
/// scalar or tuple C built) is unbound and freed now: no C code outside the call ever saw it,
/// and the call has returned, so CPython's object would be owned by its caller alone. Mirrors
/// that may hold C state x2 does not copy (extension instances, instances of C subtypes that
/// add fields, types, modules, buffers C may point into) are left to the weak sweep.
///
/// # Safety
/// As for [`steal`].
#[track_caller]
pub unsafe fn steal_result(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // Extension payloads are never copied or freed as temporary result mirrors. Bind a
    // new instance directly and consume the caller's reference, without probing either
    // temporary-result path.
    // SAFETY: caller contract; only a live headed native object takes this branch.
    if op.is_null() || !unsafe { has_head(op) } {
        // SAFETY: a static object or NULL. Neither has a temporary mirror to dispose of.
        return unsafe { steal(rt, op) };
    }
    // SAFETY: the caller's live reference points to a headed object.
    let head = unsafe { &*head(op) };
    if head.tag == HEAD_TAG_OBJECT && head.kind == MirrorKind::Native {
        let result = if head.flags & MirrorFlags::BOUND != 0 {
            Ok(head.value)
        } else {
            // SAFETY: an unbound extension block.
            unsafe { bind_native(rt, op) }
        };
        // SAFETY: consume the caller's reference. A successful conversion leaves the
        // native payload bound, even when that reference was the last C owner.
        unsafe {
            if result.is_ok() {
                refcnt::decref_bound(op);
            } else {
                refcnt::decref(op);
            }
        }
        return result;
    }
    // SAFETY: valid object (caller contract).
    if let Some(bind_copy) = unsafe { unshared_copy(op) } {
        // A float, complex or tuple C hands over with its only reference: x2 takes a copy
        // and the block goes now, without a binding made and dropped (numpy's scalars and
        // shapes).
        // SAFETY: an unbound C-primary object of this kind (the KindOps contract).
        let result = unsafe { bind_copy(rt, op) };
        // SAFETY: the caller's reference, the only one: `_Py_Dealloc` frees the block.
        unsafe { refcnt::decref(op) };
        return result;
    }
    // SAFETY: forwarded caller contract.
    let result = unsafe { steal(rt, op) };
    // SAFETY: only results with a heap binding keep the object allocated after `steal`
    // released the caller's reference. In particular a C-primary exact small int need
    // not have an immediate mirror on the drain list.
    if result.is_ok_and(Value::is_heap) && unsafe { made_in_call(rt, op) } {
        // SAFETY: bound, unreferenced by C, not on a Core list (checked).
        unsafe {
            unbind(op);
            free_mirror(rt, op);
        }
    }
    result
}

/// The kind's `bind` when `op` is a C-primary float, complex, exact tuple or bound C
/// method (unbound, never handed out, not an extension's instance with fields of its own)
/// whose only reference is the caller's: its x2 value is a copy (for a method, the bound
/// method its descriptor makes), so the block can go once it is made.
///
/// # Safety
/// After [`crate::init`]; `op` is a valid object.
pub(crate) unsafe fn unshared_copy(op: *mut PyObject) -> Option<KindBindFn> {
    // SAFETY: valid object (caller contract); the head exists when `has_head` says so.
    unsafe {
        if !has_head(op) || refcnt::count(op) != 1 || crate::thread_data().depth == 0 {
            return None;
        }
        let head = head(op);
        let excluded = MirrorFlags::BOUND
            | MirrorFlags::IMMEDIATE
            | MirrorFlags::ORPHAN
            | MirrorFlags::QUEUED
            | MirrorFlags::DEALLOC
            | MirrorFlags::NATIVE
            | MirrorFlags::IMMORTAL;
        let kind = (*head).kind;
        let copied = match kind {
            MirrorKind::Float | MirrorKind::Complex => (*head).flags & MirrorFlags::TRACKED == 0,
            MirrorKind::Tuple => is_exact_tuple(op),
            // A bound method `PyObject_GenericGetAttr` made in C (`cfunction::bound_method`).
            MirrorKind::CFunction => true,
            _ => false,
        };
        if !copied
            || (*head).tag != HEAD_TAG_OBJECT
            || (*head).flags & excluded != 0
            || !(*head).pins.is_null()
            || (kind != MirrorKind::CFunction && adds_c_fields(op))
        {
            return None;
        }
        if kind == MirrorKind::Tuple {
            // Its items only it holds are copied too (they go with its block).
            return Some(crate::tuple::bind_unshared);
        }
        kind_ops(kind).and_then(|ops| ops.bind)
    }
}

/// True when `op` is an exact tuple (a struct sequence or other tuple subtype may keep fields
/// past `ob_size` only in C).
///
/// # Safety
/// `op` is a valid object.
unsafe fn is_exact_tuple(op: *mut PyObject) -> bool {
    // SAFETY: caller contract.
    unsafe { (*op).ob_type == crate::types::builtin::static_type(BuiltinType::Tuple) }
}

/// True when `op`'s type is an extension type (or a subclass of one) whose instances carry C
/// fields past the builtin struct of `op`'s kind (a C subtype of `float` adding a field; not
/// numpy's `float64`, whose struct is `float`'s).
///
/// # Safety
/// After [`crate::init`]; `op` is a valid headed object.
unsafe fn adds_c_fields(op: *mut PyObject) -> bool {
    // SAFETY: caller contract.
    let (tp, kind) = unsafe { ((*op).ob_type, (*head(op)).kind) };
    // SAFETY: after init (caller contract).
    let size = match unsafe { crate::state() }.native_size {
        // SAFETY: a valid object's non-null type is a valid type object.
        Some(native_size) if !tp.is_null() => unsafe { native_size(tp) },
        _ => 0,
    };
    isize::try_from(size).unwrap_or(isize::MAX) > crate::alloc::builtin_basic_size(kind)
}

/// True when `op` is a bound, unreferenced mirror listed in `young` at or past the innermost
/// call scope's mark of the current epoch, of a kind whose mirror only reflects its x2 value.
///
/// # Safety
/// After [`crate::init`]; `op` is a valid object.
unsafe fn made_in_call(rt: &Rt, op: *mut PyObject) -> bool {
    // SAFETY: valid object (caller contract); the head exists when `has_head` says so.
    unsafe {
        if !has_head(op) || refcnt::count(op) != 0 {
            return false;
        }
        let head = head(op);
        let flags = (*head).flags;
        let unsafe_flags = MirrorFlags::NATIVE
            | MirrorFlags::QUEUED
            | MirrorFlags::DEALLOC
            | MirrorFlags::X2_REF
            | MirrorFlags::IMMORTAL;
        if flags & (MirrorFlags::BOUND | unsafe_flags) != MirrorFlags::BOUND
            || matches!(
                (*head).kind,
                MirrorKind::Native
                    | MirrorKind::Type
                    | MirrorKind::Module
                    | MirrorKind::Raw
                    | MirrorKind::MemoryView
                    | MirrorKind::ByteArray
            )
            || adds_c_fields(op)
            || ((*head).kind == MirrorKind::Tuple && !is_exact_tuple(op))
        {
            return false;
        }
        let state = crate::state();
        let data = crate::thread_data();
        let mark = data.mark;
        let epoch = mark.young >> 32;
        let first = mark.young & u64::from(u32::MAX);
        let link = (*head).link;
        data.depth != 0
            && epoch == u64::from(state.epoch)
            && mark.switches == vm::VmThread::from_rt_ref(rt).thread_switch_epoch()
            && u64::from(link) >= first
            && state
                .young
                .get(link as usize)
                .is_some_and(|listed| listed.as_ptr() == op)
    }
}

/// The value of a C call's result: null means an exception (a `SystemError` when none is
/// pending), otherwise the reference is consumed.
///
/// # Safety
/// As for [`steal`].
pub unsafe fn from_result(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    if op.is_null() {
        if rt.is_pending() {
            return Err(rt.raised());
        }
        return Err(rt.raise(Exc::SystemError, "NULL result without error set"));
    }
    // SAFETY: forwarded caller contract.
    unsafe { steal(rt, op) }
}

/// `Ok(v)` → new reference to `v`; `Err` → null.
///
/// # Safety
/// As for [`new_ref`].
pub unsafe fn ret(rt: &mut Rt, result: PyResult<Value>) -> *mut PyObject {
    match result {
        // SAFETY: forwarded caller contract.
        Ok(value) => unsafe { new_ref(rt, value) },
        Err(_) => null_mut(),
    }
}

/// [`ret`] for C API constructors returning a new number to their C caller: a fresh immediate
/// mirror (the caller holds its only reference) is flagged [`MirrorFlags::FRESH`].
///
/// # Safety
/// As for [`new_ref`]; the result goes to C code as a new reference.
pub unsafe fn ret_fresh(rt: &mut Rt, result: PyResult<Value>) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    let op = unsafe { ret(rt, result) };
    // SAFETY: a non-null result is a valid object; the head exists when `has_head` says so.
    unsafe {
        if !op.is_null() && has_head(op) && refcnt::count(op) == 1 {
            let head = head(op);
            let flags = (*head).flags;
            if flags & MirrorFlags::IMMEDIATE != 0 && flags & MirrorFlags::QUEUED == 0 {
                (*head).flags = flags | MirrorFlags::FRESH;
            }
        }
    }
    op
}

/// Fast path of [`fresh_immediate`] for cached and spare immediate int/float mirrors without
/// looking up `rt`; `None` when a new mirror must be allocated.
///
/// # Safety
/// After [`crate::init`], on the interpreter thread; `value` is an immediate int or float.
#[inline]
pub(crate) unsafe fn fresh_immediate_cached(value: Value) -> Option<*mut PyObject> {
    if let Some(op) = statics::static_for(value) {
        return Some(op);
    }
    // SAFETY: forwarded caller contract.
    if let Some(op) = unsafe { reuse_immediate(value) } {
        // SAFETY: a reused immediate mirror with count 1, on no list.
        unsafe { (*head(op)).flags |= MirrorFlags::FRESH };
        return Some(op);
    }
    let list = usize::from(value.is_float());
    // SAFETY: forwarded caller contract.
    let op = unsafe { crate::state() }.spare_immediates[list].pop()?.as_ptr();
    // SAFETY: spare mirrors stay allocated while listed; an immediate int or float's payload
    // writes only into the mirror's own fixed storage.
    unsafe {
        if refcnt::count(op) != 0 {
            return None;
        }
        let head = head(op);
        (*head).value = value;
        (*head).flags |= MirrorFlags::FRESH;
        refcnt::set_count(op, 1);
        if value.is_float() {
            (*op.cast::<PyFloatObject>()).ob_fval = value.as_f64();
        } else {
            crate::long::write_payload(op, value);
        }
    }
    Some(op)
}

/// [`ret_fresh`] of an immediate int or float, without the generic hand-out: a static, a
/// cached or spare mirror of the value, or a new one, flagged [`MirrorFlags::FRESH`] unless
/// static; null with an exception on failure.
///
/// # Safety
/// After [`crate::init`], on the interpreter thread; `value` is an immediate int or float.
pub(crate) unsafe fn fresh_immediate(rt: &mut Rt, value: Value) -> *mut PyObject {
    if let Some(op) = statics::static_for(value) {
        return op;
    }
    // SAFETY: forwarded caller contract.
    let made = match unsafe { reuse_immediate(value) } {
        Some(op) => Ok(op),
        // SAFETY: as above.
        None => match unsafe { reuse_spare(rt, value) } {
            Ok(Some(op)) => Ok(op),
            // SAFETY: as above; an immediate has no binding to look up.
            Ok(None) => unsafe { create(rt, value) },
            Err(raised) => Err(raised),
        },
    };
    let Ok(op) = made else {
        return null_mut();
    };
    // SAFETY: a reused or new immediate mirror with count 1, on no list.
    unsafe { (*head(op)).flags |= MirrorFlags::FRESH };
    op
}

/// `Ok(())` → 0, `Err` → -1.
pub const fn ret_int(result: PyResult<()>) -> c_int {
    match result {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// `Ok(b)` → 0 or 1, `Err` → -1.
pub const fn ret_bool(result: PyResult<bool>) -> c_int {
    match result {
        Ok(true) => 1,
        Ok(false) => 0,
        Err(_) => -1,
    }
}

/// `Ok(n)` → n, `Err` → -1.
pub const fn ret_ssize(result: PyResult<isize>) -> isize {
    match result {
        Ok(n) => n,
        Err(_) => -1,
    }
}

/// Drops a reference to the mirror of a *temporary*.
///
/// A temporary is a value a trampoline made for one C call that nothing in x2 keeps (the
/// argument tuple, the keyword dict). When C kept no reference
/// the mirror is unbound and freed now, as CPython frees a call's argument tuple when the call
/// returns; otherwise it stays bound like any other mirror. Statics and headless objects are
/// only released.
///
/// # Safety
/// After [`crate::init`], on the interpreter thread; `op` is a reference the caller owns to
/// the mirror of such a temporary.
pub unsafe fn release_temporary(rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        refcnt::decref(op);
        if !has_head(op) || refcnt::count(op) != 0 {
            return;
        }
        let flags = (*head(op)).flags;
        if flags & MirrorFlags::BOUND == 0
            || flags & (MirrorFlags::QUEUED | MirrorFlags::DEALLOC | MirrorFlags::NATIVE) != 0
        {
            return;
        }
        unbind(op);
        free_mirror(rt, op);
    }
}

/// Frees a non-native mirror whose last reference is gone: kind clear, pins, `ob_type`, block.
///
/// # Safety
/// After [`crate::init`]; `op` has a head, is unbound, count 0, and not on a Core list.
pub unsafe fn free_mirror(rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        let head = head(op);
        (*head).flags |= MirrorFlags::DEALLOC;
        if let Some(ops) = kind_ops((*head).kind)
            && let Some(clear) = ops.clear
        {
            clear(rt, op);
        }
        pins::clear(op);
        let tp = (*op).ob_type;
        (*op).ob_type = null_mut();
        free_object(rt, op);
        if !tp.is_null() {
            refcnt::decref(tp.cast());
        }
    }
}

/// Runs the C deallocator of an extension object whose last reference is gone (or frees the
/// block when its type has none), inside a call scope.
///
/// # Safety
/// After [`crate::init`]; `op` has a head, is NATIVE, unbound and count 0.
pub unsafe fn dealloc_native(rt: &mut Rt, op: *mut PyObject) {
    let _scope = CallScope::enter(rt);
    // SAFETY: caller contract; the type pointer is valid while the object exists.
    unsafe {
        (*head(op)).flags |= MirrorFlags::DEALLOC;
        let tp = (*op).ob_type;
        if let Some(dealloc) = (*tp).tp_dealloc {
            dealloc(op);
        } else {
            let rt = crate::rt();
            pins::clear(op);
            free_object(rt, op);
        }
    }
}

/// `tp_dealloc` of the builtin static types: frees a mirror (`free_mirror`), also when a C
/// subtype's deallocator chains to its builtin base.
///
/// # Safety
/// Called by C deallocator chains with an object whose count reached zero.
pub unsafe extern "C" fn builtin_dealloc(op: *mut PyObject) {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is a dying object (caller contract).
    unsafe {
        if !has_head(op) {
            return;
        }
        unbind(op);
        free_mirror(rt, op);
    }
}

/// True when `op` is a type object (by its metatype's flags).
///
/// # Safety
/// `op` is a valid object.
#[inline]
pub unsafe fn is_type_object(op: *mut PyObject) -> bool {
    // SAFETY: valid object and type.
    unsafe {
        let tp = (*op).ob_type;
        !tp.is_null() && (*tp).tp_flags & Py_TPFLAGS_TYPE_SUBCLASS != 0
    }
}

/// The address of the placeholder type (tests and early bring-up).
pub fn placeholder_type() -> *mut PyTypeObject {
    &raw mut PLACEHOLDER_TYPE
}

#[cfg(test)]
mod tests {
    use super::{BindingMap, NonNull, PyObject};

    /// A non-null object pointer that is never dereferenced.
    fn object(n: usize) -> NonNull<PyObject> {
        NonNull::new(core::ptr::without_provenance_mut::<PyObject>(n * 16)).expect("non-null")
    }

    #[test]
    fn binding_map_agrees_with_a_hash_map_under_churn() {
        let mut map = BindingMap::default();
        let mut model = std::collections::HashMap::new();
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        for step in 1..=50_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let key = usize::try_from(seed % 5000).expect("small") * 16 + 16;
            if step % 3 == 0 {
                map.remove(key);
                model.remove(&key);
            } else {
                map.insert(key, object(step));
                model.insert(key, object(step));
            }
            assert_eq!(map.len(), model.len());
        }
        for key in (1..=5000).map(|k| k * 16) {
            assert_eq!(map.get(key), model.get(&key));
        }
        assert_eq!(map.values().count(), model.len());
        assert!(map.iter().all(|(key, op)| model.get(key) == Some(op)));
    }
}
