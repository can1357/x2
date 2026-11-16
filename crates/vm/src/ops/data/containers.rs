//! Container display windows, comprehension mutation and f-string operations.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::slice as raw_slice;

use abi::{Ctl, St, Thread, Value};
use compiler::opflags::{CONVERSION_NONE, FORMAT_HAS_SPEC};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::set::{self, Set};
use objects::{Exc, Gc, Rt, Slot, format, slice, to_abi, tuple, unit_to_abi};

use crate::operand::Operands;
use crate::slow::slow;

/// Borrows a verified input window of the published frame, which roots every element.
///
/// # Safety
/// `items` points to `count` readable slots in that frame.
const unsafe fn values<'a>(items: *const Value, count: usize) -> &'a [Value] {
    // SAFETY: caller contract; stack mappings and slots never move.
    unsafe { raw_slice::from_raw_parts(items, count) }
}

macro_rules! builders {
    ($(($name:ident, $helper:ident)),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($name), " A, B, C`: builds from the verified input window.")]
        ///
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            let items = st.base.wrapping_add(o.b());
            let result = slow!(st, o, $helper(st.th, items, o.c()));
            // SAFETY: A is verified and construction succeeded (H2).
            unsafe { st.w(o.a(), result) };
            Ctl::Next
        }
    )*};
}
builders! {
    (BUILD_LIST, build_list), (BUILD_TUPLE, build_tuple), (BUILD_SET, build_set),
    (BUILD_DICT, build_dict), (BUILD_SLICE, build_slice),
}

/// `BUILD_STR A, B, C`: bulk-concatenates the formatted string window.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BUILD_STR(st: &mut St, o: impl Operands) -> Ctl {
    let count = o.c();
    let result = if count == 0 {
        // SAFETY: th is the running runtime; reading a singleton cannot collect.
        unsafe { Rt::from_thread(st.th) }.consts.empty_str
    } else if count == 1 {
        // SAFETY: B is a verified register.
        let value = unsafe { st.r(o.b()) };
        if value.is_str() {
            value
        } else {
            slow!(st, o, build_str(st.th, st.base.wrapping_add(o.b()), count))
        }
    } else {
        slow!(st, o, build_str(st.th, st.base.wrapping_add(o.b()), count))
    };
    // SAFETY: A is verified and every input has been read.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

type Mutation = unsafe extern "C" fn(*mut Thread, Value, Value) -> u64;

#[inline(always)]
unsafe fn mutate(st: &mut St, o: impl Operands, helper: Mutation) -> Ctl {
    // SAFETY: both operands are verified registers (H1).
    let (target, source) = unsafe { (st.r(o.a()), st.r(o.d())) };
    let _ = slow!(st, o, helper(st.th, target, source));
    Ctl::Next
}

macro_rules! mutations {
    ($(($name:ident, $helper:ident)),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($name), " A, D`: mutates the compiler-built container in R[A].")]
        ///
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: handler-body contract.
            unsafe { mutate(st, o, $helper) }
        }
    )*};
}
mutations! {
    (LIST_APPEND, list_append), (SET_ADD, set_add), (LIST_EXTEND, list_extend),
    (SET_UPDATE, set_update), (DICT_UPDATE, dict_update),
}

/// `DICT_SET A, B, C`: stores R[C] under R[B] in the exact dict R[A].
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn DICT_SET(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: every input register is verified (H1).
    let (target, key, value) = unsafe { (st.r(o.a()), st.r(o.b()), st.r(o.c())) };
    let _ = slow!(st, o, dict_set(st.th, target, key, value));
    Ctl::Next
}

/// `FORMAT_VALUE A, B, C + X`: conversion and formatting, preserving valid str subclasses.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn FORMAT_VALUE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B is verified and the X flags word exists.
    let (value, flags) = unsafe { (st.r(o.b()), st.fetch().bits()) };
    let spec = if flags & FORMAT_HAS_SPEC != 0 {
        // SAFETY: C is the verified format-spec register when the flag is set.
        unsafe { st.r(o.c()) }
    } else {
        Value::UNBOUND
    };
    let result = if flags == CONVERSION_NONE && value.is_str() {
        value
    } else {
        slow!(st, o, format_value(st.th, value, spec, flags & 3))
    };
    // SAFETY: A is verified; formatting and conversion both succeeded.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// Constructs an exact list from a rooted register window.
///
/// # Safety
/// The frame is published; items/count identify a verified window.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_list(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    to_abi(list::from_slice(rt, items))
}

/// Constructs an exact tuple from a rooted register window.
///
/// # Safety
/// As `build_list`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_tuple(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    to_abi(tuple::from_slice(rt, items))
}

/// Inserts a rooted window into a fresh set in expression order.
///
/// # Safety
/// As `build_list`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_set(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    let result = (|| {
        let result = set::new(rt)?;
        let target = Gc::<Set>::downcast(result).expect("new exact set");
        for &item in items {
            set::add(rt, target, item)?;
        }
        Ok(result)
    })();
    to_abi(result)
}

/// Inserts a rooted key/value-pair window into a fresh dict in expression order.
///
/// # Safety
/// The frame is published; items points to 2*count verified slots.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_dict(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count * 2)) };
    let result = (|| {
        let result = dict::new(rt)?;
        let target = Gc::<Dict>::exact(result).expect("new exact dict");
        for pair in items.as_chunks::<2>().0 {
            let (key, value) = (pair[0], pair[1]);
            dict::setitem(rt, target, key, value)?;
        }
        Ok(result)
    })();
    to_abi(result)
}

/// Constructs a slice without converting or validating its components.
///
/// # Safety
/// The frame is published; items points to count (2 or 3) verified slots.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_slice(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract; all inputs are read before allocation.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    let (start, stop, step) = (
        items[0],
        items[1],
        if count == 3 { items[2] } else { Value::NONE },
    );
    to_abi(slice::new(rt, start, stop, step))
}

/// Bulk-concatenates a rooted register window through the sole formatting implementation.
///
/// # Safety
/// As `build_list`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_str(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    to_abi(format::build_str(rt, items))
}

/// Appends an item to the exact list the compiler built.
///
/// # Safety
/// The frame is published; target is an exact list.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn list_append(th: *mut Thread, target: Value, item: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    unit_to_abi(list::append(
        rt,
        Gc::<List>::exact(target).expect("compiler list"),
        item,
    ))
}

/// Adds an item to the exact set the compiler built.
///
/// # Safety
/// The frame is published; target is an exact set.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn set_add(th: *mut Thread, target: Value, item: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    unit_to_abi(set::add(
        rt,
        Gc::<Set>::downcast(target).expect("compiler set"),
        item,
    ))
}

/// Extends a list for a starred display, preserving exceptions raised by user iterators.
///
/// # Safety
/// The frame is published; target is an exact list.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn list_extend(th: *mut Thread, target: Value, source: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let ty = rt.type_of(source);
    if ty.slot(Slot::Iter).is_none() && ty.slot(Slot::GetItem).is_none() {
        return to_abi(Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "Value after * must be an iterable, not {}",
                rt.type_name(source)
            ),
        )));
    }
    unit_to_abi(list::extend(
        rt,
        Gc::<List>::exact(target).expect("compiler list"),
        source,
    ))
}

/// Updates a set through the object runtime's iterable/hash/reentrancy implementation.
///
/// # Safety
/// The frame is published; target is an exact set.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn set_update(th: *mut Thread, target: Value, source: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    unit_to_abi(set::update(
        rt,
        Gc::<Set>::downcast(target).expect("compiler set"),
        source,
    ))
}

/// Updates a dict from a mapping only, not from an iterable of pairs.
///
/// # Safety
/// The frame is published; target is an exact dict.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn dict_update(th: *mut Thread, target: Value, source: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    unit_to_abi(dict::update_mapping(
        rt,
        Gc::<Dict>::exact(target).expect("compiler dict"),
        source,
    ))
}

/// Stores one key/value pair through the dict's normal hash/compare protocol.
///
/// # Safety
/// The frame is published; target is an exact dict.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn dict_set(th: *mut Thread, target: Value, key: Value, value: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    unit_to_abi(dict::setitem(
        rt,
        Gc::<Dict>::exact(target).expect("compiler dict"),
        key,
        value,
    ))
}

/// Converts and formats one value; UNBOUND denotes the omitted format spec.
///
/// # Safety
/// The frame is published and conversion is a verified 0..=3 flag.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn format_value(
    th: *mut Thread,
    value: Value,
    spec: Value,
    conversion: u32,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(format::format_value(rt, value, spec, conversion))
}
