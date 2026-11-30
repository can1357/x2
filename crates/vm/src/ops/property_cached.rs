//! `LOAD_ATTR_PROPERTY` and `STORE_ATTR_PROPERTY`: attribute access through a `property`
//! whose getter/setter is a plain Python function runs that function as an ordinary frame in
//! the current driver ([`frame::enter_py_above`]), instead of calling it through the property
//! descriptor, the call hook and a nested driver (caches.md §3).
//!
//! The attribute slice installs these forms from `objects::attrs::LoadPlan::Property` /
//! `StorePlan::Property`, recording `type_version` (the receiver type's version; any change
//! to the class, its bases or the property re-assigns it) and `cached` (the getter or setter
//! function). The guard is the type version plus the function's fast arity (1 for a getter,
//! 2 for a setter), which also follows `__code__` replacement.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::hint::cold_path;

use abi::{Ctl, St, Value};
use objects::{Gc, Rt};

use super::access::{LOAD_ATTR, STORE_ATTR};
use crate::code::{AttrCache, attr_site};
use crate::frame::{self, AfterCall};
use crate::function::Function;
use crate::operand::Operands;
use crate::quicken;
use crate::slow::generic;

/// The cached accessor of `site` when `object`'s type still has the recorded version and the
/// accessor takes exactly `arity` positional arguments.
///
/// # Safety
/// `site` is a live attribute record; `rt` is the running runtime.
#[inline(always)]
unsafe fn accessor(
    rt: &Rt,
    site: *const AttrCache,
    object: Value,
    arity: usize,
) -> Option<Gc<Function>> {
    // SAFETY: caller contract; the fields are plain words read by value.
    let (version, cached) = unsafe { ((*site).type_version, (*site).cached) };
    if rt.type_of(object).version.get() != version {
        cold_path();
        return None;
    }
    let function = Gc::<Function>::exact(cached)?;
    (usize::from(function.positional_arity()) == arity).then_some(function)
}

/// `LOAD_ATTR` specialised on a `property` with a plain Python getter: `R[A] = fget(R[B])` as a
/// frame of this driver.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_ATTR_PROPERTY(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B and C are verified; `st.th` is the running runtime.
    let (object, site, rt) = unsafe {
        (
            st.r(o.b()),
            attr_site(st, o.c()),
            Rt::from_thread_ref(st.th),
        )
    };
    // SAFETY: `site` is this instruction's record.
    if let Some(getter) = unsafe { accessor(rt, site, object, 1) } {
        // SAFETY: the getter takes exactly one positional argument; LOAD_ATTR is one word.
        return unsafe { frame::enter_py_above(st, o, getter, &[object], AfterCall::Write(o.a())) };
    }
    generic!(st, o);
    // SAFETY: nothing changed on the failed guard; `o.start()` is this instruction.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        LOAD_ATTR(st, o)
    }
}

/// `STORE_ATTR` specialised on a `property` with a plain Python setter: `fset(R[B], R[A])` as a
/// frame of this driver, its result discarded.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn STORE_ATTR_PROPERTY(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A, B and C are verified; `st.th` is the running runtime.
    let (object, value, site, rt) = unsafe {
        (
            st.r(o.b()),
            st.r(o.a()),
            attr_site(st, o.c()),
            Rt::from_thread_ref(st.th),
        )
    };
    // SAFETY: `site` is this instruction's record.
    if let Some(setter) = unsafe { accessor(rt, site, object, 2) } {
        // SAFETY: the setter takes exactly two positional arguments; STORE_ATTR is one word.
        return unsafe {
            frame::enter_py_above(st, o, setter, &[object, value], AfterCall::Discard)
        };
    }
    generic!(st, o);
    // SAFETY: nothing changed on the failed guard; `o.start()` is this instruction.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        STORE_ATTR(st, o)
    }
}
