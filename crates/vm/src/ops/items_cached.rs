//! Exact-container subscript quickening; guards never call Python or allocate.
//!
//! Loads (`GET_ITEM`): `GET_ITEM_LIST_INT`, `GET_ITEM_TUPLE_INT`, `GET_ITEM_STR_INT` (an exact
//! str and an in-range int: latin-1 characters are the shared one-character strings, others
//! are built in the generic variant without a miss) and `GET_ITEM_DICT`. Stores
//! (`SET_ITEM`): `SET_ITEM_LIST_INT`, a leaf store into an exact list at an immediate index,
//! and `SET_ITEM_DICT`, a dict with a key that hashes and compares without Python (a leaf
//! overwrite of a key in its first probe slot; anything that may grow the table runs in the
//! generic variant).
//!
//! The dict forms take an exact dict or an instance of a subclass whose `__getitem__`
//! (`__setitem__` for stores) is dict's own, re-checked at every execution
//! ([`dict::base_slot`]). A key decided absent is no guard miss: `GET_ITEM_DICT` raises
//! `KeyError` for an exact dict and runs a subclass's `__missing__` (a plain Python one as a
//! frame of this driver).
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::ptr::addr_of_mut;

use core::ptr::NonNull;

use abi::{Ctl, GcHeader, Op, St, Thread, Value};
use gc::Heap;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{Gc, Rt, Slot, container, to_abi, unit_to_abi};

use super::access::python_dunder;
use crate::code::{DictGuard, ItemCache, item_site};
use crate::frame::{self, AfterCall};
use crate::operand::Operands;
use crate::quicken;
use crate::slow::{generic, slow, slow_opt};

/// Whether a store into the live object `owner` takes the barrier's slow path
/// ([`Heap::needs_barrier`]).
///
/// A fast variant tests it before storing and bails when it holds (gc.md, "Barrier tests in
/// fast handlers"): the barrier that follows then re-reads the same clear bit, so its
/// out-of-line call folds away and the handler stays a leaf.
#[inline(always)]
pub(super) const fn watched(owner: NonNull<GcHeader>) -> bool {
    // SAFETY: every caller passes the header of a live object read from a register.
    unsafe { Heap::needs_barrier(owner) }
}

/// A single boxed element store may add an edge only when the value is a heap pointer.
#[inline(always)]
pub(super) const fn watched_store(owner: NonNull<GcHeader>, value: Value) -> bool {
    value.is_heap() && watched(owner)
}

/// A constant string's guarded entry. `find_fast` declines if reaching the entry would
/// require a colliding key's Python equality; a keys-version guard alone cannot skip it.
pub(super) fn string_slot(rt: &mut Rt, map: Gc<Dict>, key: Value) -> Option<(DictGuard, u32)> {
    let (index, _, _) = dict::str_entry_slot(rt, map, Gc::<Str>::exact(key)?)?;
    let shape = map.shape.strings();
    let guard = if shape != 0 { DictGuard::StringSlots(shape) } else { DictGuard::new(rt, map)? };
    Some((guard, index))
}

/// Looks up the immutable key of a Python `*_ITEM_K` site. Cache only an index: fresh
/// literals may have the same shape without sharing their values.
///
/// # Safety
/// `site` belongs exclusively to this instruction, whose verified constant operand is `key`.
#[inline(always)]
pub(super) unsafe fn constant_slot(
    st: &St,
    site: usize,
    map: Gc<Dict>,
    key: Value,
    leaf: bool,
) -> Option<u32> {
    // SAFETY: caller contract. The code's fixed site array outlives this instruction.
    let cache = unsafe { &mut *item_site(st, site) };
    if let Some(index) = cache.dict_index(map) {
        return Some(index);
    }
    if leaf {
        return None;
    }
    // SAFETY: the driver owns the runtime; string_slot neither calls Python nor allocates.
    let (guard, index) = string_slot(unsafe { Rt::from_thread(st.th) }, map, key)?;
    cache.dict = Some(guard);
    cache.aux = index;
    Some(index)
}

/// Replaces a guarded entry; the fast handler bails before any barrier or invalidation.
///
/// # Safety
/// `index` is a live entry in the mutable `map`, either freshly probed or
/// covered by a current shape or keys-version guard.
#[inline(always)]
pub(super) unsafe fn indexed_store(
    rt: &Rt,
    map: Gc<Dict>,
    index: u32,
    value: Value,
    leaf: bool,
) -> bool {
    if leaf {
        if rt.needs_indexed_barrier(map, index as usize, value)
            || objects::runtime::is_lazy_import(value)
        {
            return false;
        }
        // SAFETY: the guard pins the entry, and no GC or invalidation work is needed.
        unsafe { dict::set_value_at_unwatched(map, index, value) };
    } else {
        // SAFETY: the guard pins the entry; the store handles GC and lazy imports.
        unsafe { dict::set_value_at(rt, map, index, value) };
    }
    true
}

trait Form {
    /// The leaf hit: no call, no allocation, no Python (D8).
    fn get(rt: &Rt, object: Value, key: Value) -> Option<Value>;

    /// The generic variant's second try after a leaf miss, before the site counts a miss:
    /// `Some(Some(value))` a hit, `Some(None)` when the guard holds but the key is absent
    /// ([`Form::absent`] runs, not a guard miss), `None` a guard miss.
    #[inline(always)]
    #[expect(clippy::option_option, reason = "hit, absent key, guard miss")]
    fn fallback(_rt: &Rt, _object: Value, _key: Value) -> Option<Option<Value>> {
        None
    }

    /// The generic variant's step for a key [`Form::fallback`] decided absent: the canonical
    /// body (`d[k]` of an exact dict without the key raises `KeyError`, a `KeyError` loop's
    /// normal case), so the site stays quickened.
    ///
    /// # Safety
    /// Handler-body contract; nothing changed and the X word is not consumed.
    #[inline(always)]
    unsafe fn absent(st: &mut St, o: impl Operands, _object: Value, _key: Value) -> Ctl {
        // SAFETY: caller contract.
        unsafe { super::access::GET_ITEM(st, o) }
    }
}

struct ListInt;
struct TupleInt;
struct StrInt;
struct DictKey;

// Normalize a negative index before converting it. On 64-bit hosts the cast turns
// a negative result into a large usize; on 32-bit hosts reject truncation too.
#[inline(always)]
const fn index(key: Value, length: usize) -> usize {
    let index = key.as_int();
    let index = index.wrapping_add((length as i64) & (index >> 63)) as u64;
    if index > usize::MAX as u64 {
        usize::MAX
    } else {
        index as usize
    }
}

impl Form for ListInt {
    #[inline(always)]
    fn get(_rt: &Rt, object: Value, key: Value) -> Option<Value> {
        if !key.is_int() {
            return None;
        }
        let list = Gc::<List>::exact(object)?;
        list::item_at(list, index(key, list::len(list)))
    }
}

impl Form for TupleInt {
    #[inline(always)]
    fn get(_rt: &Rt, object: Value, key: Value) -> Option<Value> {
        if !key.is_int() {
            return None;
        }
        let tuple = Gc::<Tuple>::exact(object)?;
        tuple::item_at(tuple, index(key, tuple::len(tuple)))
    }
}

impl Form for StrInt {
    #[inline(always)]
    fn get(rt: &Rt, object: Value, key: Value) -> Option<Value> {
        if !key.is_int() {
            return None;
        }
        let text = Gc::<Str>::exact(object)?;
        string::char_at(rt, text, index(key, string::len(text)))
    }
}

impl DictKey {
    /// The storage of an exact dict, or of a dict subclass instance whose `slot` is dict's.
    #[inline(always)]
    fn receiver(rt: &Rt, object: Value, slot: Slot) -> Option<Gc<Dict>> {
        Gc::<Dict>::exact(object).or_else(|| dict::base_slot(rt, object, slot))
    }
}

impl Form for DictKey {
    /// The first probe slot only (`dict::probe_first_str`); a collision, a deleted slot or an
    /// absent key leaves the decision to [`DictKey::fallback`] and the generic protocol.
    #[inline(always)]
    fn get(rt: &Rt, object: Value, key: Value) -> Option<Value> {
        dict::probe_first_str(rt, Self::receiver(rt, object, Slot::GetItem)?, key).flatten()
    }

    #[inline(always)]
    fn fallback(rt: &Rt, object: Value, key: Value) -> Option<Option<Value>> {
        dict::lookup_fast(rt, Self::receiver(rt, object, Slot::GetItem)?, key)
    }

    /// A subclass instance without the key runs [`missing`]; an exact dict raises in the
    /// canonical body.
    #[inline(always)]
    unsafe fn absent(st: &mut St, o: impl Operands, object: Value, key: Value) -> Ctl {
        // SAFETY: caller contract.
        unsafe {
            if Gc::<Dict>::exact(object).is_some() {
                super::access::GET_ITEM(st, o)
            } else {
                missing(st, o, object, key)
            }
        }
    }
}

/// Canonical `GET_ITEM` with a specialization attempt after a successful lookup.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn canonical(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verified X word indexes this code's immutable-size item array.
    let (object, key, site) = unsafe {
        let site = st.fetch().bits() as usize;
        (st.r(o.b()), st.r(o.c()), item_site(st, site))
    };
    // SAFETY: the driver owns the runtime, and the probe cannot call Python.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    if let Some(value) = objects::bytes::get_smallint(rt, object, key) {
        // SAFETY: verified destination, and X has already been consumed.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // A plain Python `__getitem__` runs as a frame of this driver.
    // SAFETY: `st.th` is the running runtime.
    if let Some(getter) = unsafe { python_dunder(st, object, Slot::GetItem, 2) } {
        // SAFETY: exact arity 2; the X word is fetched.
        return unsafe {
            frame::enter_py_above(st, o, getter, &[object, key], AfterCall::Write(o.a()))
        };
    }
    let value = slow!(st, o, get_item(st.th, object, key, site));
    // SAFETY: A is verified, and the canonical operation succeeded.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

#[inline(always)]
unsafe fn cached<F: Form>(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B and C are verified inputs; the driver exclusively owns the thread.
    let (object, key, rt) = unsafe { (st.r(o.b()), st.r(o.c()), Rt::from_thread_ref(st.th)) };
    if let Some(value) = F::get(rt, object, key) {
        // SAFETY: consume the verified X word exactly once, then write only on success.
        unsafe {
            let _ = st.fetch();
            st.w(o.a(), value);
        }
        Ctl::Next
    } else {
        // A miss runs in the generic variant (D8).
        generic!(st, o);
        match F::fallback(rt, object, key) {
            Some(Some(value)) => {
                // SAFETY: consume the verified X word exactly once, then write only on success.
                unsafe {
                    let _ = st.fetch();
                    st.w(o.a(), value);
                }
                return Ctl::Next;
            }
            // SAFETY: nothing changed; the X word is not consumed.
            Some(None) => return unsafe { F::absent(st, o, object, key) },
            None => {}
        }
        // SAFETY: no operand, iterator state or PC has changed on a failed probe.
        unsafe { miss(st, o) }
    }
}

#[cold]
#[inline(never)]
unsafe fn miss(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the X word has not been consumed; it indexes the current code's item site.
    unsafe {
        let site = item_site(st, (*st.pc).bits() as usize);
        quicken::miss(st.th, o.start(), addr_of_mut!((*site).state));
        super::access::GET_ITEM(st, o)
    }
}

/// The leaf hits of `GET_ITEM_K` (whose constant key makes the guards cheap): an exact
/// list, tuple or str with an immediate int, or an exact dict whose first probe slot holds
/// the key, with no call. `None`: try [`constant_dict_hit`], then the generic protocol.
#[inline(always)]
pub(super) fn constant_key_hit(rt: &Rt, object: Value, key: Value) -> Option<Value> {
    ListInt::get(rt, object, key)
        .or_else(|| TupleInt::get(rt, object, key))
        .or_else(|| StrInt::get(rt, object, key))
        .or_else(|| objects::bytes::get_smallint(rt, object, key))
        .or_else(|| DictKey::get(rt, object, key))
}

/// `GET_ITEM_K`'s full exact-dict probe without Python (`dict::lookup_fast`, a call: the
/// generic variant runs it, so the fast variant stays a leaf).
#[inline(always)]
pub(super) fn constant_dict_hit(rt: &Rt, object: Value, key: Value) -> Option<Value> {
    DictKey::fallback(rt, object, key).flatten()
}

/// `GET_ITEM` guarded by an exact list and an immediate (not bool/subclass) int key.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITEM_LIST_INT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { cached::<ListInt>(st, o) }
}

/// `GET_ITEM` guarded by an exact tuple and an immediate int key.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITEM_TUPLE_INT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { cached::<TupleInt>(st, o) }
}

/// `GET_ITEM` guarded by an exact str and an in-range immediate int key.
///
/// A latin-1 code point is one of the shared one-character strings (no allocation, the fast
/// variant); any other character satisfies the same guard but needs a new string, so it is
/// built in the generic variant (D8) without counting a miss: a str with a few non-latin-1
/// characters keeps its form.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITEM_STR_INT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B and C are verified inputs.
    let (object, key) = unsafe { (st.r(o.b()), st.r(o.c())) };
    if let Some((text, at)) = str_index(object, key) {
        // SAFETY: the driver exclusively owns the thread; the borrow ends here.
        let shared = string::char_at(unsafe { Rt::from_thread_ref(st.th) }, text, at);
        let value = if let Some(value) = shared {
            // SAFETY: consume the verified X word exactly once.
            let _ = unsafe { st.fetch() };
            value
        } else {
            generic!(st, o);
            // SAFETY: consume the verified X word exactly once, as the canonical form does.
            let _ = unsafe { st.fetch() };
            slow!(st, o, str_item(st.th, object, key))
        };
        // SAFETY: A is verified; written only on success.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: no operand or PC has changed on the failed guard.
    unsafe { miss(st, o) }
}

/// `GET_ITEM_STR_INT`'s guard: an exact str and an immediate int key in range, with the
/// normalized index.
#[inline(always)]
fn str_index(object: Value, key: Value) -> Option<(Gc<Str>, usize)> {
    if !key.is_int() {
        return None;
    }
    let text = Gc::<Str>::exact(object)?;
    let at = index(key, string::len(text));
    (at < string::len(text)).then_some((text, at))
}

/// `GET_ITEM_STR_INT`'s allocating hit: `text[index]` for an in-range index whose character
/// has no shared one-character string.
///
/// # Safety
/// The running frame/PC are published; `text` and `key` are rooted by registers.
#[cold]
#[inline(never)]
unsafe extern "C" fn str_item(th: *mut Thread, text: Value, key: Value) -> u64 {
    // SAFETY: slow! published the running thread; no other mutable Rt borrow exists.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(container::getitem(rt, text, key))
}

/// `GET_ITEM` guarded by a dict with dict's `__getitem__` and a lookup requiring no Python
/// hash/equality.
///
/// A key decided absent is no guard miss ([`DictKey`]'s [`Form::absent`]).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITEM_DICT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { cached::<DictKey>(st, o) }
}

/// `GET_ITEM_DICT` of a dict subclass instance without `key` (decided without Python): a
/// plain Python `__missing__(self, key)` as a frame of this driver, else
/// [`dict::missing`], as the canonical operation does.
///
/// # Safety
/// Handler-body contract; the X word is not consumed.
#[cold]
#[inline(never)]
unsafe fn missing(st: &mut St, o: impl Operands, object: Value, key: Value) -> Ctl {
    // SAFETY: the verified X word is consumed once, as the canonical form does.
    let _ = unsafe { st.fetch() };
    // SAFETY: `st.th` is the running runtime.
    if let Some(missing) = unsafe { python_dunder(st, object, Slot::Missing, 2) } {
        // SAFETY: exact arity 2; the X word is fetched.
        return unsafe {
            frame::enter_py_above(st, o, missing, &[object, key], AfterCall::Write(o.a()))
        };
    }
    let value = slow!(st, o, dict_missing(st.th, object, key));
    // SAFETY: A is verified; written only on success.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// [`dict::missing`] of a dict subclass instance.
///
/// # Safety
/// The running frame/PC are published; `object` (a dict instance) and `key` are rooted by
/// registers.
#[cold]
#[inline(never)]
unsafe extern "C" fn dict_missing(th: *mut Thread, object: Value, key: Value) -> u64 {
    // SAFETY: slow! published the running thread; no other mutable Rt borrow exists.
    let rt = unsafe { Rt::from_thread(th) };
    let dict = Gc::<Dict>::downcast(object).expect("GET_ITEM_DICT checked the receiver");
    to_abi(dict::missing(rt, dict, key))
}

/// Canonical `SET_ITEM` with a specialization attempt after a successful store.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn set_canonical(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verified X word indexes this code's item array; A, B, C are verified.
    let (object, key, value, site) = unsafe {
        let site = st.fetch().bits() as usize;
        (st.r(o.b()), st.r(o.c()), st.r(o.a()), item_site(st, site))
    };
    // SAFETY: the driver owns the runtime; no calls or allocations on a hit.
    if objects::bytes::set_smallint(unsafe { Rt::from_thread_ref(st.th) }, object, key, value) {
        return Ctl::Next;
    }
    // A plain Python `__setitem__` runs as a frame of this driver.
    // SAFETY: `st.th` is the running runtime.
    if let Some(setter) = unsafe { python_dunder(st, object, Slot::SetItem, 3) } {
        // SAFETY: exact arity 3; the X word is fetched; the result is discarded.
        return unsafe {
            frame::enter_py_above(st, o, setter, &[object, key, value], AfterCall::Discard)
        };
    }
    let _ = slow!(st, o, set_item(st.th, object, key, value, site));
    Ctl::Next
}

/// `SET_ITEM` guarded by an exact list and an in-range immediate (not bool) int index: the
/// barrier test, the store and the next instruction, with no call.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn SET_ITEM_LIST_INT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A, B and C are verified registers (H1: every input is read first).
    let (object, key, value) = unsafe { (st.r(o.b()), st.r(o.c()), st.r(o.a())) };
    if let Some(list) = Gc::<List>::exact(object)
        && let Some(index) = list::index_for(list, key)
    {
        // SAFETY: the driver owns this running thread.
        let rt = unsafe { Rt::from_thread_ref(st.th) };
        let needs_barrier = rt.needs_indexed_barrier(list, index, value);
        if needs_barrier {
            generic!(st, o);
        }
        // SAFETY: the verified X word is consumed once; `index` is in range and nothing ran
        // since it was computed; the driver exclusively owns the thread's runtime, and an
        // fast store needs no barrier (tested just above).
        unsafe {
            let _ = st.fetch();
            if needs_barrier {
                list::set_item_unchecked(rt, list, index, value);
            } else {
                list::set_item_unwatched(list, index, value);
            }
        }
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: nothing changed on the failed guard; the X word is not consumed.
    unsafe { set_miss(st, o) }
}

/// `SET_ITEM` guarded by a dict with dict's `__setitem__` and a key that hashes and compares
/// without Python (`dict::set_fast`).
///
/// The fast variant overwrites a first-probe hit with no call when the value needs no GC
/// barrier (`dict::store_first_unwatched`); anything else (an insertion may grow the table)
/// runs in the generic variant (D8), skipping the subscript protocol's dispatch.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn SET_ITEM_DICT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A, B and C are verified registers (H1: every input is read first); the driver
    // exclusively owns the thread.
    let (object, key, value, rt) = unsafe {
        (
            st.r(o.b()),
            st.r(o.c()),
            st.r(o.a()),
            Rt::from_thread_ref(st.th),
        )
    };
    let receiver = DictKey::receiver(rt, object, Slot::SetItem);
    // The generic variant goes straight to `dict::set_fast`, which decides everything the
    // leaf store would, without probing twice.
    if o.fast()
        && let Some(dict) = receiver
        && !watched_store(dict.header_ptr(), value)
        // SAFETY: either the RHS is immediate or the owner's barrier is unarmed; nothing ran
        // since the test.
        && unsafe { dict::store_first_unwatched(dict, key, value) }
    {
        // SAFETY: the verified X word is consumed once, after the store succeeded.
        let _ = unsafe { st.fetch() };
        return Ctl::Next;
    }
    generic!(st, o);
    if let Some(dict) = receiver
        && slow_opt!(st, o, dict_set_fast(st.th, dict, key, value)).is_some()
    {
        // SAFETY: the verified X word is consumed once, after the store succeeded.
        let _ = unsafe { st.fetch() };
        return Ctl::Next;
    }
    // SAFETY: a miss changed nothing (`dict::set_fast` stores only on `Some`); the X word is
    // not consumed.
    unsafe { set_miss(st, o) }
}

/// A quickened store's failed guard: counts the miss, then runs canonical `SET_ITEM`.
///
/// # Safety
/// Handler-body contract; the X word is not consumed.
#[cold]
#[inline(never)]
unsafe fn set_miss(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the X word indexes the current code's item site.
    unsafe {
        let site = item_site(st, (*st.pc).bits() as usize);
        quicken::miss(st.th, o.start(), addr_of_mut!((*site).state));
        set_canonical(st, o)
    }
}

/// `dict[key] = value` through `dict::set_fast`: `None` once stored, `MISSING` when the key
/// needs the general protocol (nothing changed), `ERR` when the store raised.
///
/// # Safety
/// The running frame/PC are published; `dict`, `key` and `value` are rooted by registers.
#[cold]
#[inline(never)]
unsafe extern "C" fn dict_set_fast(
    th: *mut Thread,
    dict: Gc<Dict>,
    key: Value,
    value: Value,
) -> u64 {
    // SAFETY: slow! published the running thread; no other mutable Rt borrow exists.
    let rt = unsafe { Rt::from_thread(th) };
    dict::set_fast(rt, dict, key, value).map_or(Value::MISSING.to_bits(), unit_to_abi)
}

/// Generic subscript store followed by nonallocating site adaptation.
///
/// # Safety
/// The running frame/PC are published and `site` belongs to its rooted Code.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn set_item(
    th: *mut Thread,
    object: Value,
    key: Value,
    value: Value,
    site: *mut ItemCache,
) -> u64 {
    // SAFETY: slow! published the running thread; no other mutable Rt borrow exists.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: the published frame roots the operands; nothing else is held here.
    let result = unsafe { container::setitem_from_frame(rt, object, key, value) };
    // The countdown runs here, so a site that is not due makes no call.
    // SAFETY: the fixed site array is rooted by the active frame's function.
    if result.is_ok() && unsafe { quicken::due(addr_of_mut!((*site).state)) } {
        // SAFETY: as above.
        unsafe { specialize_store(th, object, key, site) };
    }
    unit_to_abi(result)
}

/// Specialises the store site `site` that [`quicken::due`] just found due.
#[cold]
unsafe fn specialize_store(th: *mut Thread, object: Value, key: Value, site: *mut ItemCache) {
    // SAFETY: the caller holds the running thread and this site's owning Code.
    unsafe {
        let state = addr_of_mut!((*site).state);
        let rt = Rt::from_thread_ref(th);
        let candidate = if object.is_list() && key.is_int() {
            Some((Op::SET_ITEM_LIST_INT, Op::SET_ITEM_DICT))
        } else if DictKey::receiver(rt, object, Slot::SetItem)
            .is_some_and(|dict| dict::lookup_fast(rt, dict, key).is_some())
        {
            Some((Op::SET_ITEM_DICT, Op::SET_ITEM_LIST_INT))
        } else {
            None
        };
        if let Some((form, poisoned)) = candidate {
            // As for loads: the poisoned sibling's type guard always fails.
            let form = if quicken::poisoned(th) {
                poisoned
            } else {
                form
            };
            quicken::install(th, (*th).pc, form, state);
        } else {
            quicken::failed(th, state, Op::SET_ITEM);
        }
    }
}

/// Generic subscript protocol followed by nonallocating site adaptation.
///
/// # Safety
/// The running frame/PC are published and `site` belongs to its rooted Code.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn get_item(
    th: *mut Thread,
    object: Value,
    key: Value,
    site: *mut ItemCache,
) -> u64 {
    // SAFETY: slow! published the running thread; no other mutable Rt borrow exists.
    let rt = unsafe { Rt::from_thread(th) };
    let result = container::getitem(rt, object, key);
    // The countdown runs here, so a site that is not due makes no call.
    // SAFETY: the fixed site array is rooted by the active frame's function.
    if result.is_ok() && unsafe { quicken::due(addr_of_mut!((*site).state)) } {
        // SAFETY: as above.
        unsafe { specialize(th, object, key, site) };
    }
    to_abi(result)
}

/// Specialises the load site `site` that [`quicken::due`] just found due.
#[cold]
unsafe fn specialize(th: *mut Thread, object: Value, key: Value, site: *mut ItemCache) {
    // SAFETY: the caller holds the running thread and this site's owning Code.
    unsafe {
        let state = addr_of_mut!((*site).state);
        let rt = Rt::from_thread_ref(th);
        let candidate = if object.is_list() && key.is_int() {
            Some((Op::GET_ITEM_LIST_INT, Op::GET_ITEM_TUPLE_INT))
        } else if object.is_tuple() && key.is_int() {
            Some((Op::GET_ITEM_TUPLE_INT, Op::GET_ITEM_LIST_INT))
        } else if str_index(object, key).is_some() {
            Some((Op::GET_ITEM_STR_INT, Op::GET_ITEM_LIST_INT))
        } else if DictKey::receiver(rt, object, Slot::GetItem)
            .is_some_and(|dict| dict::lookup_fast(rt, dict, key).is_some())
        {
            Some((Op::GET_ITEM_DICT, Op::GET_ITEM_LIST_INT))
        } else {
            None
        };
        if let Some((form, poisoned)) = candidate {
            // A wrong sibling has the same operands/canonical operation but a
            // guaranteed-failing type guard: deopt stress costs no hit-path check.
            let form = if quicken::poisoned(th) {
                poisoned
            } else {
                form
            };
            quicken::install(th, (*th).pc, form, state);
        } else {
            quicken::failed(th, state, Op::GET_ITEM);
        }
    }
}
