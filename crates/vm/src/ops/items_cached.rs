//! Exact-container subscript quickening; guards never call Python or allocate.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::ptr::addr_of_mut;

use abi::{Ctl, Op, St, Thread, Value};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::tuple::{self, Tuple};
use objects::{Gc, Rt, Slot, container, to_abi};

use super::access::python_dunder;
use crate::code::{ItemCache, item_site};
use crate::frame::{self, AfterCall};
use crate::operand::Operands;
use crate::quicken;
use crate::slow::{generic, slow};

trait Form {
    fn get(rt: &Rt, object: Value, key: Value) -> Option<Value>;
}

struct ListInt;
struct TupleInt;
struct DictKey;

// Normalizing a negative immediate index adds the current length; a negative
// result becomes a large usize and fails the probe's single bounds check.
#[inline(always)]
const fn index(key: Value, length: usize) -> usize {
    let index = key.as_int();
    index.wrapping_add((length as i64) & (index >> 63)) as usize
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

impl Form for DictKey {
    #[inline(always)]
    fn get(rt: &Rt, object: Value, key: Value) -> Option<Value> {
        let dict = Gc::<Dict>::exact(object)?;
        dict::lookup_fast(rt, dict, key).flatten()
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
    let (object, key, rt) = unsafe { (st.r(o.b()), st.r(o.c()), &*st.th.cast::<Rt>()) };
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

/// The quickened forms' hits without a site (`GET_ITEM_K`, whose constant key makes the
/// guards cheap): an exact list or tuple with an immediate int, an exact dict probed without
/// Python. `None`: the generic protocol decides.
#[inline(always)]
pub(super) fn constant_key_hit(rt: &Rt, object: Value, key: Value) -> Option<Value> {
    ListInt::get(rt, object, key)
        .or_else(|| TupleInt::get(rt, object, key))
        .or_else(|| DictKey::get(rt, object, key))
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

/// `GET_ITEM` guarded by an exact dict and a lookup requiring no Python hash/equality.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITEM_DICT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { cached::<DictKey>(st, o) }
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
    if result.is_ok() {
        // SAFETY: the fixed site array is rooted by the active frame's function.
        unsafe { specialize(th, object, key, site) };
    }
    to_abi(result)
}

#[cold]
unsafe fn specialize(th: *mut Thread, object: Value, key: Value, site: *mut ItemCache) {
    // SAFETY: the caller holds the running thread and this site's owning Code.
    unsafe {
        let state = addr_of_mut!((*site).state);
        if !quicken::due(state) {
            return;
        }
        let rt = &*th.cast::<Rt>();
        let candidate = if object.is_list() && key.is_int() {
            Some((Op::GET_ITEM_LIST_INT, Op::GET_ITEM_TUPLE_INT))
        } else if object.is_tuple() && key.is_int() {
            Some((Op::GET_ITEM_TUPLE_INT, Op::GET_ITEM_LIST_INT))
        } else if Gc::<Dict>::exact(object)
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
