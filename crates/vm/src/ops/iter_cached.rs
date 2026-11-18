//! Allocation-free advancement of exact sequence and immediate-state range iterators, and the
//! direct native next bodies of the other builtin iterators (`ITER_NEXT_NATIVE`).
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::ptr::addr_of_mut;

use abi::{Ctl, ObjKind, Op, RootRange, St, Thread, Value};
use objects::dict::{self, DictIter};
use objects::range::{self, RangeIter};
use objects::seqiter::{self, SeqIter};
use objects::{BuiltinType, Exc, Gc, Rt, container, family_of, lookup_to_abi};

use super::data::temporary_dead_after;
use crate::code::{IterCache, iter_site, running_code};
use crate::dunder;
use crate::generator::{self, AnyGen, GenKind, GenState};
use crate::operand::Operands;
use crate::quicken;
use crate::slow::{branch, generic, slow, slow_opt};
use crate::state::VmThread;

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
    // A site that gave up specialising (always, under `--no-quicken`) runs a Python
    // `__next__` as a continuation frame of this driver; anything else, and every site that
    // may still specialise (so the statistics stay as they were), takes the slow path.
    // SAFETY: the record belongs to this site and is only read here.
    if unsafe { (*site).state.counter } == quicken::DISABLED {
        generic!(st, o);
        // SAFETY: the X word was fetched; handler-body contract.
        if let Some(ctl) = unsafe { dunder::start_next(st, o, iterator, o.a()) } {
            return ctl;
        }
    }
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

/// Whether `iterator` advances through a native next body (`container::next_builtin`): a
/// sequence, range, dict or set iterator (families that cannot be subclassed), or an
/// instance of a type with [`objects::Type::iternext`] (set only on exact builtin types:
/// `enumerate`, `zip`, `map`, `filter`, `reversed`). `Some` carries that type's row writer
/// ([`objects::Type::iternext_into`]), if any. Reads only.
#[inline(always)]
#[expect(
    clippy::option_option,
    reason = "outer `None` is a guard miss, inner one a type without a row writer"
)]
fn native_next_of(rt: &Rt, iterator: Value) -> Option<Option<objects::IterNextIntoFn>> {
    match family_of(iterator)? {
        // Dict item iterators may write `(key, value)` rows straight into an `UNPACK`.
        ObjKind::DictIter => Some(rt.type_of(iterator).iternext_into.get()),
        ObjKind::SeqIter | ObjKind::RangeIter | ObjKind::SetIter => Some(None),
        _ => {
            let ty = rt.type_of(iterator);
            (ty.iternext.get().is_some() || ty.iternext_fast.get().is_some())
                .then(|| ty.iternext_into.get())
        }
    }
}

/// Rows of at most this many items are written straight into an `UNPACK`'s targets.
const FUSED_ROW: usize = 8;

/// `ITER_NEXT` guarded by an iterator with a native next body (see [`native_next_of`]):
/// calls it directly, without the `__next__` slot call; exhaustion falls through without a
/// `StopIteration` object (a `StopIteration` raised by a source ends the loop, as in the
/// canonical form).
///
/// When the iterator's type has a row writer (`enumerate`, `zip`) and the loop body starts
/// with a narrow `UNPACK` of this item register into as many targets as the row has, and the
/// item register is a dead temporary after that `UNPACK` ([`temporary_dead_after`]), the row
/// goes straight into the `UNPACK`'s targets and the loop continues after it: no result
/// tuple is allocated. A forward dict key or value iterator steps without a call
/// (`dict::next_leaf`), an item iterator feeding such an `UNPACK` too
/// (`dict::next_item_leaf`). Every other native next body can allocate or run Python, so
/// this form runs in the generic variant only (D8): a fast variant that tested the dict
/// iterator first would give every `enumerate`/`zip` step a stack frame and a second test.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ITER_NEXT_NATIVE<O: Operands>(st: &mut St, o: O) -> Ctl {
    generic!(st, o);
    // SAFETY: B is a verified register.
    let iterator = unsafe { st.r(o.b()) };
    let dict_iterator = Gc::<DictIter>::downcast(iterator);
    if let Some(it) = dict_iterator
        && let Some(step) = dict::next_leaf(it)
    {
        quicken::plans::taken(Op::ITER_NEXT_NATIVE, "dict_leaf");
        // SAFETY: consume X exactly once, after the step succeeded.
        let jump = unsafe { st.fetch().x_displacement() };
        if let Some(value) = step {
            // SAFETY: A is verified; written only when an item was produced (H2).
            unsafe { st.w(o.a(), value) };
            branch!(st, o, jump);
        }
        return Ctl::Next;
    }
    // SAFETY: the driver exclusively owns the running thread; the shared borrow ends here,
    // before anything can mutate the runtime.
    let probe = native_next_of(unsafe { &*st.th.cast::<Rt>() }, iterator);
    let Some(into) = probe else {
        // SAFETY: the failed guard changed nothing; X is not consumed.
        return unsafe { miss(st, o) };
    };
    // SAFETY: consume X exactly once, after the guard passed.
    let jump = unsafe { st.fetch().x_displacement() };
    // `map` and `filter` have no row writer: an `enumerate` or `zip` step skips their test.
    if into.is_none()
        // SAFETY: the driver exclusively owns the running thread; only the registered-type
        // table and the iterator's fields are read.
        && let Some(call) = dunder::iter_call(unsafe { VmThread::from_thread(st.th) }, iterator)
    {
        quicken::plans::taken(Op::ITER_NEXT_NATIVE, "iter_call");
        // The source steps natively (it runs no Python); its exhaustion ends the loop.
        let Some(item) = slow_opt!(st, o, native_next(st.th, call.source)) else {
            return Ctl::Next;
        };
        // SAFETY: the X word was fetched; `call` came from `iter_call`, and the step ran no
        // Python (the function and its fast arity are as they were).
        return unsafe { dunder::start_iter_call(st, o, call, item, o.a()) };
    }
    if !O::WIDE
        && into.is_some()
        // SAFETY: X was fetched, so `st.pc` is where the displacement counts from.
        && let Some((first, count)) = unsafe { unpack_target(st, o.a(), jump, o.c()) }
    {
        let targets = st.base.wrapping_add(first);
        if count == 2
            && let Some(it) = dict_iterator
            && let Some(step) = dict::next_item_leaf(it)
        {
            quicken::plans::taken(Op::ITER_NEXT_NATIVE, "dict_items_leaf");
            let Some((key, value)) = step else {
                return Ctl::Next;
            };
            // SAFETY: the `UNPACK`'s two verified target registers; stack slots need no
            // barrier.
            unsafe {
                targets.write(key);
                targets.add(1).write(value);
            }
            // Past the UNPACK (one word) at the jump target.
            branch!(st, o, jump + 1);
            return Ctl::Next;
        }
        quicken::plans::taken(Op::ITER_NEXT_NATIVE, "row_into");
        let outcome = slow!(st, o, next_into(st.th, iterator, targets, count));
        if outcome == Value::TRUE {
            // Past the UNPACK (one word) at the jump target.
            branch!(st, o, jump + 1);
            return Ctl::Next;
        }
        if outcome.is_missing() {
            return Ctl::Next;
        }
        // `FALSE`: this instance's row has another width; nothing happened.
    }
    quicken::plans::taken(Op::ITER_NEXT_NATIVE, "next");
    if let Some(value) = slow_opt!(st, o, native_next(st.th, iterator)) {
        // SAFETY: A is verified; written only when an item was produced (H2).
        unsafe { st.w(o.a(), value) };
        branch!(st, o, jump);
    }
    Ctl::Next
}

/// [`IterCache::fusion`] before the fusion test ran.
const FUSION_UNKNOWN: u8 = 0;
/// [`IterCache::fusion`]: the item register is dead after the loop body's `UNPACK`.
const FUSION_DEAD: u8 = 1;
/// [`IterCache::fusion`]: the item register may be read after it.
const FUSION_LIVE: u8 = 2;

/// The narrow `UNPACK R[first..first+count], R[item]` at the loop body `jump` leads to, when
/// a row can be written straight into its targets: at most [`FUSED_ROW`] of them, and
/// `R[item]` an unobservable temporary once the `UNPACK` has run. Reads only, apart from
/// memoising the code-only liveness verdict in iterator site `site`.
///
/// # Safety
/// `st` is a running handler's state just past an `ITER_NEXT`'s X word whose displacement
/// is `jump`; `site` is that instruction's verified iterator site.
#[inline(always)]
unsafe fn unpack_target(st: &St, item: usize, jump: isize, site: usize) -> Option<(usize, usize)> {
    // SAFETY: the verified displacement lands on an instruction start of this code.
    let at = unsafe { st.pc.offset(jump) };
    // SAFETY: as above.
    let unpack = unsafe { *at };
    if unpack.op_byte() != Op::UNPACK as u8 || unpack.b() != item || unpack.c() > FUSED_ROW {
        return None;
    }
    let (first, count) = (unpack.a(), unpack.c());
    // SAFETY: the site index is verified; the record lives as long as the running code and
    // nothing else holds a reference into it.
    let site = unsafe { iter_site(st, site) };
    // SAFETY: as above.
    let verdict = unsafe { (*site).fusion };
    let dead = if verdict == FUSION_UNKNOWN {
        let overwritten = (first..first + count).contains(&item);
        // SAFETY: an `UNPACK` is one word and verified code never ends with it, so `at + 1`
        // is the next instruction start; both belong to the running frame's execution copy.
        let dead =
            unsafe { temporary_dead_after(running_code(st), item, at, at.add(1), overwritten) };
        // SAFETY: as above.
        unsafe { (*site).fusion = if dead { FUSION_DEAD } else { FUSION_LIVE } };
        dead
    } else {
        verdict == FUSION_DEAD
    };
    dead.then_some((first, count))
}

/// `ITER_NEXT_NATIVE`'s advancement: `container::next` tries the exact type's native body or
/// probe before using the slot. The item, `MISSING` when exhausted, or `ERR`.
///
/// # Safety
/// As [`iter_next`].
#[cold]
#[inline(never)]
unsafe extern "C" fn native_next(th: *mut Thread, iterator: Value) -> u64 {
    // SAFETY: slow! published the running thread and no other mutable Rt borrow exists.
    let rt = unsafe { Rt::from_thread(th) };
    lookup_to_abi(container::next(rt, iterator))
}

/// `ITER_NEXT_NATIVE`'s fused advancement: runs the iterator type's row writer into a rooted
/// buffer of `count` values and, on a full row, copies it to `targets` (the `UNPACK`'s
/// registers). `TRUE` when written, `MISSING` when exhausted (a `StopIteration` a source
/// raised included, as `container::next` treats it), `FALSE` when the row has another width
/// (nothing happened), or `ERR` (no register written).
///
/// # Safety
/// As [`iter_next`]; the guard found a row writer on `iterator`'s type; `targets` is `count
/// <= FUSED_ROW` registers of the published frame.
#[cold]
#[inline(never)]
unsafe extern "C" fn next_into(
    th: *mut Thread,
    iterator: Value,
    targets: *mut Value,
    count: usize,
) -> u64 {
    // SAFETY: slow! published the running thread and no other mutable Rt borrow exists.
    let rt = unsafe { Rt::from_thread(th) };
    let into = rt
        .type_of(iterator)
        .iternext_into
        .get()
        .expect("the guard found a row writer");
    let mut buffer = [Value::NONE; FUSED_ROW];
    let row = &mut buffer[..count];
    let mut roots = RootRange::new(row.as_ptr(), count);
    // SAFETY: the range and its storage live until unlinked below, on every path.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = into(rt, iterator, row);
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    let outcome = match result {
        None => Value::FALSE,
        Some(Ok(true)) => {
            // SAFETY: caller contract: `count` registers; stack slots need no barrier. Pairs
            // (`enumerate`, two-way `zip`, dict items) are stored without a `memcpy` call.
            unsafe {
                if count == 2 {
                    targets.write(row[0]);
                    targets.add(1).write(row[1]);
                } else {
                    core::ptr::copy_nonoverlapping(row.as_ptr(), targets, count);
                }
            }
            Value::TRUE
        }
        Some(Ok(false)) => Value::MISSING,
        Some(Err(_)) if rt.catch(Exc::StopIteration) => Value::MISSING,
        Some(Err(_)) => Value::ERR,
    };
    outcome.to_bits()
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
        } else if native_next_of(rt, iterator).is_some() {
            Some((Op::ITER_NEXT_NATIVE, Op::ITER_NEXT_LIST))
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
