//! Allocation-free advancement of exact sequence and immediate-state range iterators.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::ptr::addr_of_mut;

use abi::{Ctl, Op, St, Thread, Value};
use objects::range::{self, RangeIter};
use objects::seqiter::{self, SeqIter};
use objects::{BuiltinType, Gc, Rt, container, lookup_to_abi};

use crate::code::{IterCache, iter_site};
use crate::generator::{self, AnyGen, GenKind, GenState};
use crate::operand::Operands;
use crate::quicken;
use crate::slow::{branch, generic, slow_opt};

trait Form {
    // None is a side-effect-free guard miss; Some(None) is sticky exhaustion.
    #[expect(
        clippy::option_option,
        reason = "mirrors the objects probes (`seqiter::str_next`, `range::try_next_small`)"
    )]
    fn next(rt: &Rt, iterator: Value) -> Option<Option<Value>>;
}

/// Advances `iterator` when it is an exact list or tuple iterator, without allocating or
/// running Python: `None` for any other object, `Some(None)` when it is exhausted (sticky).
/// `SEND` uses it for `yield from` over a list or tuple with nothing sent.
#[inline(always)]
#[expect(
    clippy::option_option,
    reason = "mirrors the objects probes: outer `None` is a guard miss, inner one exhaustion"
)]
pub(super) fn exact_sequence_next(rt: &Rt, iterator: Value) -> Option<Option<Value>> {
    ListIter::next(rt, iterator).or_else(|| TupleIter::next(rt, iterator))
}

struct ListIter;
struct TupleIter;
struct SmallRangeIter;
struct StrIter;

impl Form for ListIter {
    #[inline(always)]
    fn next(rt: &Rt, iterator: Value) -> Option<Option<Value>> {
        let iterator = Gc::<SeqIter>::downcast(iterator)?;
        // SAFETY: code runs only on a bootstrapped runtime.
        if iterator.ty() != unsafe { rt.ty_unchecked(BuiltinType::ListIterator) } {
            return None;
        }
        Some(seqiter::list_next(iterator))
    }
}

impl Form for TupleIter {
    #[inline(always)]
    fn next(rt: &Rt, iterator: Value) -> Option<Option<Value>> {
        let iterator = Gc::<SeqIter>::downcast(iterator)?;
        // SAFETY: code runs only on a bootstrapped runtime.
        if iterator.ty() != unsafe { rt.ty_unchecked(BuiltinType::TupleIterator) } {
            return None;
        }
        Some(seqiter::tuple_next(iterator))
    }
}

impl Form for StrIter {
    #[inline(always)]
    fn next(rt: &Rt, iterator: Value) -> Option<Option<Value>> {
        // `str_next` checks the iterator kind (either str iterator type) itself.
        seqiter::str_next(rt, Gc::<SeqIter>::downcast(iterator)?)
    }
}

impl Form for SmallRangeIter {
    #[inline(always)]
    fn next(_rt: &Rt, iterator: Value) -> Option<Option<Value>> {
        range::try_next_small(Gc::<RangeIter>::downcast(iterator)?)
    }
}

/// Canonical `ITER_NEXT`, adapting the site after successful advancement or exhaustion.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn canonical(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B, C and the displacement are verified; the site array never resizes.
    let (iterator, jump, site) = unsafe {
        let jump = st.fetch().x_displacement();
        (st.r(o.b()), jump, iter_site(st, o.c()))
    };
    if let Some(value) = slow_opt!(st, o, iter_next(st.th, iterator, site)) {
        // SAFETY: write only when next() produced an item.
        unsafe { st.w(o.a(), value) };
        branch!(st, o, jump);
    }
    Ctl::Next
}

#[inline(always)]
unsafe fn cached<F: Form>(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B is verified and the driver exclusively owns the running thread.
    let (iterator, rt) = unsafe { (st.r(o.b()), &*st.th.cast::<Rt>()) };
    let Some(item) = F::next(rt, iterator) else {
        generic!(st, o);
        // SAFETY: failed probes leave both the PC and the iterator unchanged.
        return unsafe { miss(st, o) };
    };
    // SAFETY: consume X exactly once, after every guard passed.
    let jump = unsafe { st.fetch().x_displacement() };
    if let Some(value) = item {
        // SAFETY: A is verified; the iterator was advanced without allocation/Python.
        unsafe { st.w(o.a(), value) };
        branch!(st, o, jump);
    }
    Ctl::Next
}

#[cold]
#[inline(never)]
unsafe fn miss(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: this site's Code is rooted; the X word has not been consumed.
    unsafe {
        let site = iter_site(st, o.c());
        quicken::miss(st.th, o.start(), addr_of_mut!((*site).state));
        super::access::ITER_NEXT(st, o)
    }
}

/// `ITER_NEXT` guarded by an exact live or exhausted list iterator.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ITER_NEXT_LIST(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { cached::<ListIter>(st, o) }
}

/// `ITER_NEXT` guarded by an exact tuple iterator.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ITER_NEXT_TUPLE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { cached::<TupleIter>(st, o) }
}

/// `ITER_NEXT` guarded by an exact str iterator over a one-byte-wide string: the shared
/// one-character strings, no allocation (`seqiter::str_next`).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ITER_NEXT_STR(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { cached::<StrIter>(st, o) }
}

/// `ITER_NEXT` guarded by a range iterator whose full next step stays immediate.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ITER_NEXT_RANGE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { cached::<SmallRangeIter>(st, o) }
}

/// `ITER_NEXT` guarded by an exact generator: the generator's frame runs in this driver
/// ([`generator::resume_from_iter`]); its yield delivers the item and jumps to the loop body,
/// its return exits the loop without a `StopIteration`. A finished generator exits the loop
/// here; a running one takes the canonical path (`ValueError: generator already executing`).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ITER_NEXT_GEN(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B is a verified register.
    let iterator = unsafe { st.r(o.b()) };
    if let Some(object) = AnyGen::downcast(iterator)
        && object.kind() == GenKind::Generator
    {
        match object.state() {
            GenState::Created | GenState::Suspended => {
                // SAFETY: the verified X word follows; the state allows a resume with `None`.
                return unsafe {
                    let _ = st.fetch();
                    generator::resume_from_iter(st, o, object, o.a())
                };
            }
            GenState::Finished => {
                // SAFETY: the verified X word follows; exhaustion falls through.
                let _ = unsafe { st.fetch() };
                return Ctl::Next;
            }
            GenState::Running => {
                generic!(st, o);
                // SAFETY: X is not consumed; the canonical body raises the protocol error.
                return unsafe { canonical(st, o) };
            }
        }
    }
    generic!(st, o);
    // SAFETY: no state changed on the failed guard.
    unsafe { miss(st, o) }
}

/// Generic iterator advancement followed by nonallocating site adaptation.
///
/// # Safety
/// The running frame/PC are published and `site` belongs to its rooted Code.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn iter_next(th: *mut Thread, iterator: Value, site: *mut IterCache) -> u64 {
    // SAFETY: slow! published the running thread and no other mutable Rt borrow exists.
    let rt = unsafe { Rt::from_thread(th) };
    let result = container::next(rt, iterator);
    if result.is_ok() {
        // SAFETY: the active frame's function roots this fixed-size site array.
        unsafe { specialize(th, iterator, site) };
    }
    lookup_to_abi(result)
}

#[cold]
unsafe fn specialize(th: *mut Thread, iterator: Value, site: *mut IterCache) {
    // SAFETY: the caller holds the running thread and the site's owning Code.
    unsafe {
        let state = addr_of_mut!((*site).state);
        if !quicken::due(state) {
            return;
        }
        let rt = &*th.cast::<Rt>();
        let candidate = if rt.is_exact(iterator, BuiltinType::ListIterator) {
            Some((Op::ITER_NEXT_LIST, Op::ITER_NEXT_TUPLE))
        } else if rt.is_exact(iterator, BuiltinType::TupleIterator) {
            Some((Op::ITER_NEXT_TUPLE, Op::ITER_NEXT_LIST))
        } else if rt.is_exact(iterator, BuiltinType::StrAsciiIterator)
            || rt.is_exact(iterator, BuiltinType::StrIterator)
        {
            Some((Op::ITER_NEXT_STR, Op::ITER_NEXT_LIST))
        } else if Gc::<RangeIter>::downcast(iterator).is_some_and(range::is_small_iterator) {
            Some((Op::ITER_NEXT_RANGE, Op::ITER_NEXT_LIST))
        } else if AnyGen::downcast(iterator)
            .is_some_and(|object| object.kind() == GenKind::Generator)
        {
            Some((Op::ITER_NEXT_GEN, Op::ITER_NEXT_LIST))
        } else {
            None
        };
        if let Some((form, poisoned)) = candidate {
            let form = if quicken::poisoned(th) {
                poisoned
            } else {
                form
            };
            quicken::install(th, (*th).pc, form, state);
        } else {
            quicken::failed(th, state, Op::ITER_NEXT);
        }
    }
}
