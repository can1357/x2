//! Assignment unpacking: stage every value before committing any destination register.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::ptr;

use abi::{Ctl, St, Thread, Value};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::tuple::{self, Tuple};
use objects::{Exc, Gc, PyResult, Rt, Slot, container, to_abi};

use crate::operand::Operands;
use crate::scratch::rooted;
use crate::slow::slow;

/// Copies a known, nonallocating item iterator only when its full length is correct.
///
/// # Safety
/// `destination` has `count` writable frame slots, and iteration cannot allocate or run Python.
#[inline(always)]
unsafe fn copy_exact(
    destination: *mut Value,
    count: usize,
    items: impl ExactSizeIterator<Item = Value>,
) -> bool {
    if items.len() != count {
        return false;
    }
    for (index, value) in items.enumerate() {
        // SAFETY: length was checked before any output; this index is inside the window.
        unsafe { destination.add(index).write(value) };
    }
    true
}

/// `UNPACK A, B, C`: unpack exactly C elements, with no partial output on any failure.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn UNPACK(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B is a verified register; the C-slot destination window is verified.
    let source = unsafe { st.r(o.b()) };
    let destination = st.base.wrapping_add(o.a());
    let count = o.c();
    let copied = if let Some(tuple) = Gc::<Tuple>::exact(source) {
        // SAFETY: tuple item reads cannot allocate, and the destination window is verified.
        unsafe {
            copy_exact(
                destination,
                count,
                (0..tuple::len(tuple)).map(|i| tuple::item(tuple, i)),
            )
        }
    } else if let Some(list) = Gc::<List>::exact(source) {
        let length = list::len(list);
        // SAFETY: no callback or allocation can mutate this exact list while copying.
        unsafe {
            copy_exact(
                destination,
                count,
                (0..length).map(|i| list::item_at(list, i).expect("unchanged list")),
            )
        }
    } else {
        false
    };
    if !copied {
        let _ = slow!(st, o, unpack(st.th, source, destination, count));
    }
    Ctl::Next
}

/// `UNPACK_EX A, B, C + X`: leading elements, a fresh middle list, then trailing elements.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn UNPACK_EX(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B is verified and the trailing-count X word exists.
    let (source, after) = unsafe { (st.r(o.b()), st.fetch().bits() as usize) };
    let destination = st.base.wrapping_add(o.a());
    let _ = slow!(st, o, unpack_ex(st.th, source, destination, o.c(), after));
    Ctl::Next
}

/// Builds the unpack iterator, replacing only the missing-iteration-protocol error.
fn iterator(rt: &mut Rt, source: Value) -> PyResult<Value> {
    let ty = rt.type_of(source);
    if ty.slot(Slot::Iter).is_none() && ty.slot(Slot::GetItem).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("cannot unpack non-iterable {} object", rt.type_name(source)),
        ));
    }
    container::iter(rt, source)
}

/// CPython 3.14 reports the full length only for exact list, tuple and dict sources.
fn known_length(source: Value) -> Option<usize> {
    if let Some(tuple) = Gc::<Tuple>::exact(source) {
        Some(tuple::len(tuple))
    } else if let Some(list) = Gc::<List>::exact(source) {
        Some(list::len(list))
    } else {
        Gc::<Dict>::exact(source).map(dict::len)
    }
}

/// Unpacks an arbitrary iterable, rooting fresh items until the destination commit.
///
/// # Safety
/// The frame is published; destination has count writable slots.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn unpack(
    th: *mut Thread,
    source: Value,
    destination: *mut Value,
    count: usize,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let result = rooted(rt, count, |rt, slots| {
        let iterator = iterator(rt, source)?;
        for (index, slot) in slots.iter_mut().enumerate() {
            let Some(value) = container::next(rt, iterator)? else {
                return Err(rt.raise(
                    Exc::ValueError,
                    format_args!("not enough values to unpack (expected {count}, got {index})"),
                ));
            };
            *slot = value;
        }
        if container::next(rt, iterator)?.is_some() {
            let message = known_length(source).map_or_else(
                || format!("too many values to unpack (expected {count})"),
                |length| format!("too many values to unpack (expected {count}, got {length})"),
            );
            return Err(rt.raise(Exc::ValueError, message));
        }
        // SAFETY: every item was fetched successfully; scratch slots cannot overlap the frame.
        unsafe { ptr::copy_nonoverlapping(slots.as_ptr(), destination, count) };
        Ok(Value::NONE)
    });
    to_abi(result)
}

/// Unpacks a starred assignment into rooted slots and a rooted, fresh middle list.
///
/// # Safety
/// The frame is published; destination has before+after+1 writable slots.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn unpack_ex(
    th: *mut Thread,
    source: Value,
    destination: *mut Value,
    before: usize,
    after: usize,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let count = before + after + 1;
    let result = rooted(rt, count, |rt, slots| {
        let iterator = iterator(rt, source)?;
        for (index, slot) in slots[..before].iter_mut().enumerate() {
            let Some(value) = container::next(rt, iterator)? else {
                return Err(rt.raise(
                    Exc::ValueError,
                    format_args!(
                        "not enough values to unpack (expected at least {}, got {index})",
                        before + after
                    ),
                ));
            };
            *slot = value;
        }
        slots[before] = list::from_slice(rt, &[])?;
        let middle = Gc::<List>::exact(slots[before]).expect("new exact list");
        list::extend(rt, middle, iterator)?;
        let length = list::len(middle);
        if length < after {
            return Err(rt.raise(
                Exc::ValueError,
                format_args!(
                    "not enough values to unpack (expected at least {}, got {})",
                    before + after,
                    before + length
                ),
            ));
        }
        let start = length - after;
        for (index, slot) in slots[before + 1..].iter_mut().enumerate() {
            *slot = list::item_at(middle, start + index).expect("middle list length checked");
        }
        // Removing only the last element avoids moving the retained middle. Every tail
        // value remains rooted in scratch slots, including across future allocation.
        let last = Value::int(-1).expect("constant immediate");
        for _ in 0..after {
            list::delitem(rt, middle, last)?;
        }
        // SAFETY: no output is committed before successful iteration and list construction.
        unsafe { ptr::copy_nonoverlapping(slots.as_ptr(), destination, count) };
        Ok(Value::NONE)
    });
    to_abi(result)
}
