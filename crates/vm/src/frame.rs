//! Frames and their call and return protocols.
//!
//! Frames (PLAN.md §2.5, F1–F5; codegen.md §1.1): header words, frame tops, the Python call
//! and return protocol, the nested-driver entry Rust uses to run Python (`ENTRY` frames), and
//! the collector's view of the value stack.
//!
//! ```text
//! BASE-4  caller_base   CallerBase: the caller's BASE
//! BASE-3  ret           FrameRet: resume PC + kind (PY, ENTRY, GEN, CONT)
//! BASE-2  func          the exact function being run (every frame has one)
//! BASE-1  info          FrameInfo: ret_dst | flags (INFO_NATIVE_RESUMER) | nargs
//! BASE+0… slots         framesize slots
//! ```
//!
//! **Frame kinds.**
//! - `PY`: called from Python by a call handler with [`enter_py`]; `RETURN` resumes the
//!   caller in the same driver ([`return_from`]).
//! - `ENTRY`: pushed by Rust with [`push_entry`] above the innermost frame's top and run by
//!   [`run_nested`] in a nested driver (F5); `RETURN` leaves that driver with the result
//!   (`Ctl::Exit(value)`), the unwinder with `Ctl::Exit(ERR)`. Its `ret` PC is the
//!   instruction the Rust caller's frame was executing (for frame walking), never resumed.
//! - `GEN`: a running generator; see [`crate::generator`].
//! - `CONT`: reserved for Phase 8 continuation frames; nothing creates them yet.
//!
//! **Recursion depth.** `th.depth` counts the Python frames on the stack (all kinds, in
//! every driver; the module body is depth 1) and `th.recursion_limit` is
//! `sys.getrecursionlimit()`. A frame push that would make the depth exceed the limit raises
//! `RecursionError: maximum recursion depth exceeded` in the pusher's context instead
//! ([`enter_py`], [`push_entry`], generator resumes); every pop uncounts its frame
//! (`RETURN`, the unwinder, `YIELD`, generator completion, [`pop_entry`]). The failing frame
//! never exists, so it is not in the traceback (as in CPython). `ENTER` only checks stack
//! space, the backstop for frames whose `framesize` does not fit the value stack. Native
//! nesting (F5) is limited separately, by the native stack budget.
//!
//! **Tops.** A frame's top is `BASE + max(framesize, nargs)`: a call may pass more arguments
//! than the callee has slots (`*args`), and they stay live until the binder has packed them.
//! Frames pushed from Rust go above the innermost frame's top ([`frame_top`]).
//!
//! **The collector (F1 with live tops).** [`report_stack`] walks the frames from the published
//! innermost one. Of each frame it reports the four header words and the first
//! `code.live_top(pc)` slots, `pc` being the instruction the frame executes (the published
//! `th.pc` for the innermost frame; for the others the call they are in, from the header of
//! the frame above), and overwrites every other slot up to the next frame's header (above the
//! innermost frame: up to the high-water mark) with `None`. The invariant this keeps: **every
//! slot of the value stack holds a value written since the last collection, a value that
//! collection reported, or `None`** — so a register that becomes live without being written
//! (a call window's spare header words, an instruction's not-yet-written destination, the
//! locals `ENTER` has not cleared yet) can always be scanned, and a dead register keeps
//! nothing alive. When the innermost frame's published PC is not inside its own code (from
//! [`push_entry`] or a generator resume until the frame's first instruction publishes one, or
//! while Rust binds arguments into a pushed frame) the frame falls back to its top. `th.base`
//! is published by `slow!` before anything can allocate, so it always names the innermost
//! frame when a collection runs; every frame push writes all four header words before it
//! publishes the new `BASE`.

use core::{hint, slice};

use abi::{
    CALLER_BASE_SLOT, CallerBase, Ctl, FRAME_HEADER_SLOTS, FUNC_SLOT, FrameInfo, FrameKind,
    FrameRet, INFO_SLOT, Ins, Kind, Op, RET_SLOT, St, Thread, Value, Wide,
};
use gc::{NativeFloor, Roots};
use objects::{Exc, Gc, PyResult, Rt, typeops};

use crate::dispatch;
use crate::dunder;
use crate::function::{Function, frame_function};
use crate::generator;
use crate::operand::Operands;
use crate::slow::{RECURSION_MESSAGE, generic, recursion_error, slow};
use crate::state::VmThread;
use crate::unwind::unwind;

/// The header word at `slot` (one of the negative `abi::*_SLOT` constants) of the frame at
/// `base`.
///
/// # Safety
/// `base` is the `BASE` of a frame, so its four header words exist.
#[inline(always)]
pub const unsafe fn header(base: *mut Value, slot: isize) -> Value {
    // SAFETY: caller contract.
    unsafe { *base.offset(slot) }
}

/// `KBASE` for the frame at `base`: its function's.
///
/// # Safety
/// As [`header`], for a frame with a function (every frame but the bottom sentinel).
#[inline(always)]
pub const unsafe fn kbase_of(base: *mut Value) -> *const Value {
    // SAFETY: caller contract; frames hold exact functions.
    unsafe { frame_function(header(base, FUNC_SLOT)).kbase() }
}

/// One past the last live slot of the frame at `base`: `BASE + max(framesize, nargs)`, or
/// `base` itself for the bottom sentinel, which has no function.
///
/// # Safety
/// As [`header`].
pub unsafe fn frame_top(base: *mut Value) -> *mut Value {
    // SAFETY: caller contract.
    let func = unsafe { header(base, FUNC_SLOT) };
    let Some(function) = Gc::<Function>::exact(func) else {
        return base;
    };
    // SAFETY: a frame with a function has a complete header.
    let info = FrameInfo::from_value(unsafe { header(base, INFO_SLOT) });
    // SAFETY: the frame's slots lie inside the value stack.
    unsafe { base.add(function.code().framesize().max(info.nargs())) }
}

/// Raises the stack's high-water mark to `top` (F1): every frame push calls it.
#[inline(always)]
pub fn note_top(th: &mut Thread, top: *mut Value) {
    if top > th.high_water {
        th.high_water = top;
    }
}

/// Reports the value stack's live slots to the collector and clears its dead ones.
///
/// See the module docs ("The collector"). Afterwards the high-water mark is the innermost
/// frame's top (the most its running code can write without pushing a frame, which raises
/// the mark again): everything above it is `None`.
///
/// # Safety
/// `th` is the collecting thread: its published `base` is its innermost frame, every frame
/// below it is linked through complete headers, and nothing else accesses the value stack
/// during the call.
pub unsafe fn report_stack(th: *mut Thread, roots: &mut Roots<'_>) {
    // SAFETY: caller contract; only the frame-pointer fields are read.
    let (mut base, mut pc, high_water) = unsafe { ((*th).base, (*th).pc, (*th).high_water) };
    // The published PC is the start of the instruction the innermost frame executes.
    let mut at_instruction = true;
    let mut limit = high_water;
    let mut innermost_top = None;
    loop {
        // SAFETY: `base` is the innermost frame or a caller reached through a complete header,
        // the sentinel included, and every frame has its four header words.
        let function = unsafe { header(base, FUNC_SLOT) };
        let Some(function) = Gc::<Function>::exact(function) else {
            // The sentinel: nothing of its own; everything up to the frame above is stale.
            // SAFETY: `[base, limit)` lies inside the value stack.
            unsafe { clear_slots(base, limit) };
            innermost_top.get_or_insert(base);
            break;
        };
        // SAFETY: the header words exist; an operator frame's saved operands lie just below.
        let saved = unsafe { saved_slots(base) };
        // SAFETY: as above.
        roots.values(unsafe {
            slice::from_raw_parts(
                base.sub(FRAME_HEADER_SLOTS + saved),
                FRAME_HEADER_SLOTS + saved,
            )
        });
        let code = function.code();
        let known = code.live_top_at(pc);
        let live = known.unwrap_or_else(|| {
            // SAFETY: the header words exist.
            let info = FrameInfo::from_value(unsafe { header(base, INFO_SLOT) });
            code.framesize().max(info.nargs())
        });
        let live_end = base.wrapping_add(live);
        let live_end = if innermost_top.is_none() {
            live_end
        } else {
            live_end.min(limit).max(base)
        };
        // A call in progress: its window's two callee-written header words are dead.
        let gap = if at_instruction && known.is_some() {
            // SAFETY: `pc` is an instruction start inside this frame's verified code.
            unsafe { call_header_gap(pc) }
        } else {
            None
        }
        .filter(|&(start, _)| start >= code.nlocals())
        .map(|(start, end)| (base.wrapping_add(start), base.wrapping_add(end)))
        .filter(|&(start, _)| start < live_end);
        let (scan_end, resume) = gap.map_or((live_end, live_end), |(start, end)| {
            (start, end.min(live_end))
        });
        // SAFETY: `[base, scan_end)` and `[resume, live_end)` are slots of this frame, inside
        // the value stack, and by the invariant above they hold values or `None`; `[scan_end,
        // resume)` holds no live value.
        unsafe {
            roots.values(slice::from_raw_parts(
                base,
                scan_end.offset_from_unsigned(base),
            ));
            clear_slots(scan_end, resume);
            roots.values(slice::from_raw_parts(
                resume,
                live_end.offset_from_unsigned(resume),
            ));
        }
        // SAFETY: `[live_end, limit)` lies inside the value stack and belongs to no live frame.
        unsafe { clear_slots(live_end, limit) };
        // SAFETY: as above.
        innermost_top.get_or_insert_with(|| unsafe { frame_top(base) }.max(live_end));
        // The caller owns its slots up to this frame's header (and saved words).
        limit = base.wrapping_sub(FRAME_HEADER_SLOTS + saved);
        // SAFETY: as above.
        (base, pc, at_instruction) = unsafe { caller_link(base) };
    }
    if let Some(top) = innermost_top {
        // SAFETY: caller contract.
        unsafe { (*th).high_water = top };
    }
}

/// How many words the frame at `base` keeps below its header ([`OPERATOR_SAVED_SLOTS`] for a
/// `CONT_OPERATOR` frame, otherwise none).
///
/// # Safety
/// `base` is a frame with complete header words.
unsafe fn saved_slots(base: *mut Value) -> usize {
    // SAFETY: caller contract.
    let (ret, info) = unsafe { (header(base, RET_SLOT), header(base, INFO_SLOT)) };
    let operator = FrameRet::from_value(ret).kind() == FrameKind::Cont
        && FrameInfo::from_value(info).flags() & CONT_ID_MASK == CONT_OPERATOR;
    if operator { OPERATOR_SAVED_SLOTS } else { 0 }
}

/// Overwrites `[from, to)` with `None` (nothing when `to <= from`).
///
/// # Safety
/// The range lies inside the value stack and holds no live value.
unsafe fn clear_slots(from: *mut Value, to: *mut Value) {
    let mut slot = from;
    while slot < to {
        // SAFETY: caller contract.
        unsafe { slot.write(Value::NONE) };
        slot = slot.wrapping_add(1);
    }
}

/// Pushes a Python frame.
///
/// Pushes a `PY` frame for a call handler (F2): the callee's window starts at `window` in
/// the caller (`B`, or `B + 1` for `CALL_METHOD` with `NO_SELF`), its arguments are already
/// in place and bound (exact arity, or [`crate::call::call_slow`] returned `MISSING`), and
/// `ret_dst` is the caller's result register (A). Counts the new frame against the recursion
/// limit; past it, raises `RecursionError` at the call (the callee frame never exists, as in
/// CPython). Otherwise writes the header (including `func`) and continues at the callee's
/// `ENTER`. The X word has been fetched, so `st.pc` is the caller's resume point. `nargs` is
/// the number of values in the window the callee's binder has not consumed (0 after
/// `call_slow` bound them).
///
/// # Safety
/// `func` is an exact function; the window and its header lie inside the caller's frame and
/// nothing live sits at or above `window - 4` (F2).
#[inline(always)]
pub unsafe fn enter_py(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    window: usize,
    nargs: usize,
    func: Value,
) -> Ctl {
    // SAFETY: `st.th` is the running thread.
    if !unsafe { push_depth(&mut *st.th) } {
        let _ = slow!(st, o, recursion_error(st.th));
        return Ctl::Raise;
    }
    // SAFETY: caller contract.
    unsafe {
        let function = frame_function(func);
        let caller = st.base;
        let base = caller.add(window);
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new(caller).to_value());
        base.offset(RET_SLOT)
            .write(FrameRet::new(st.pc, FrameKind::Py).to_value());
        base.offset(FUNC_SLOT).write(func);
        base.offset(INFO_SLOT)
            .write(FrameInfo::new(ret_dst as u16, 0, nargs as u32).to_value());
        st.base = base;
        st.kbase = function.kbase();
        st.pc = function.entry();
    }
    Ctl::Next
}

/// `FrameInfo` flags of a `CONT` frame: the continuation discards the frame's result and
/// continues after the instruction (a property setter, `__setitem__`).
pub const CONT_DISCARD: u16 = 2;

/// Where the result of a frame pushed by [`enter_py_above`] goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AfterCall {
    /// Into the caller's register (a `PY` frame with this `ret_dst`).
    Write(usize),
    /// Nowhere (a `CONT` frame with [`CONT_DISCARD`]).
    Discard,
}

/// Calls the exact Python function `function` from a handler that has no call window.
///
/// `args` is exactly its positional arity (no keywords, not resumable): pushes its frame
/// above the running frame's top and continues at its `ENTER`.
///
/// The frame returns into the instruction's continuation: `PY` (the result goes to the
/// caller's register, [`AfterCall::Write`]), or `CONT` with [`CONT_DISCARD`]
/// ([`AfterCall::Discard`]). The instruction has fetched every X word, so `st.pc` is the next
/// instruction; the caller's PC seen by tracebacks and the unwinder is `ret - 1`, the
/// instruction's last word (its core word, or its X word, which the position, exception and
/// live-top tables treat as the instruction). Past the recursion limit or the stack's end:
/// `RecursionError` at the instruction, and no frame.
///
/// # Safety
/// Handler-body contract; `function` is an exact Python function whose `fast_arity` is
/// `args.len()`.
#[inline(always)]
pub unsafe fn enter_py_above(
    st: &mut St,
    o: impl Operands,
    function: Gc<Function>,
    args: &[Value],
    then: AfterCall,
) -> Ctl {
    let (kind, flags, ret_dst) = match then {
        AfterCall::Write(ret_dst) => (FrameKind::Py, 0, ret_dst),
        AfterCall::Discard => (FrameKind::Cont, CONT_DISCARD, 0),
    };
    // SAFETY: caller contract.
    unsafe { push_above(st, o, function, args, &[], kind, flags, ret_dst) }
}

/// Mask of the continuation id in a `CONT` frame's `FrameInfo` flags; the bits above it are
/// the continuation's own data ([`CONT_OPERATOR`]).
pub const CONT_ID_MASK: u16 = 0xf;

/// `FrameInfo` continuation id of a `CONT` frame running an operator's Python special method.
///
/// See [`crate::dunder`]: the flags' upper bits encode the operation and protocol stage, and
/// the two operands are kept in the [`OPERATOR_SAVED_SLOTS`] words just below the frame's
/// header; on return, the protocol resumes natively from that stage and its result goes to
/// `R[ret_dst]`.
pub const CONT_OPERATOR: u16 = 3;

/// Stack words a `CONT_OPERATOR` frame keeps below its header (the operation's operands).
pub const OPERATOR_SAVED_SLOTS: usize = 2;

/// Pushes a `CONT_OPERATOR` frame calling `method(args[0], args[1])`, keeping `operands`
/// below its header for the continuation (see [`enter_py_above`] for the PC rules and
/// [`crate::dunder`] for `flags`).
///
/// # Safety
/// As [`enter_py_above`]; `method`'s fast arity is 2; `flags` has [`CONT_OPERATOR`] as its id.
#[inline(always)]
pub unsafe fn enter_operator(
    st: &mut St,
    o: impl Operands,
    method: Gc<Function>,
    args: [Value; 2],
    operands: [Value; OPERATOR_SAVED_SLOTS],
    flags: u16,
    ret_dst: usize,
) -> Ctl {
    // SAFETY: caller contract.
    unsafe {
        push_above(
            st,
            o,
            method,
            &args,
            &operands,
            FrameKind::Cont,
            flags,
            ret_dst,
        )
    }
}

/// The frame push of [`enter_py_above`] and [`enter_operator`]: `saved` words, then the
/// header, then `args`, above the running frame's top.
///
/// # Safety
/// As [`enter_py_above`].
#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "one frame header's worth of fields"
)]
unsafe fn push_above(
    st: &mut St,
    o: impl Operands,
    function: Gc<Function>,
    args: &[Value],
    saved: &[Value],
    kind: FrameKind,
    flags: u16,
    ret_dst: usize,
) -> Ctl {
    // SAFETY: the running frame is complete; its top lies inside the stack; `st.th` is the
    // running thread.
    let (top, stack_end) = unsafe { (frame_top(st.base), (*st.th).stack_end) };
    let base = top.wrapping_add(saved.len() + FRAME_HEADER_SLOTS);
    // The callee's ENTER checks its whole frame; the words written here are checked first.
    let fits = base.wrapping_add(args.len()).addr() <= stack_end.addr();
    // SAFETY: `st.th` is the running thread.
    if !fits || !unsafe { push_depth(&mut *st.th) } {
        let _ = slow!(st, o, recursion_error(st.th));
        return Ctl::Raise;
    }
    // SAFETY: every word written fits the stack (checked); nothing allocates until the frame
    // is complete.
    unsafe {
        top.copy_from_nonoverlapping(saved.as_ptr(), saved.len());
        base.copy_from_nonoverlapping(args.as_ptr(), args.len());
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new(st.base).to_value());
        base.offset(RET_SLOT)
            .write(FrameRet::new(st.pc, kind).to_value());
        base.offset(FUNC_SLOT)
            .write(Value::heap(Kind::Func, function.as_ptr()));
        base.offset(INFO_SLOT)
            .write(FrameInfo::new(ret_dst as u16, flags, args.len() as u32).to_value());
        st.base = base;
        st.kbase = function.kbase();
        st.pc = function.entry();
    }
    Ctl::Next
}

/// `FrameInfo` flags of a `CONT` frame: the continuation is a class call's `__init__`
/// (objects-api.md §16): on return, the result must be `None` and the kept instance is the
/// call's value.
pub const CONT_INIT: u16 = 1;

/// Pushes a `CONT_INIT` frame for a class call whose `__init__` is a Python function.
///
/// The caller's call window starts at `window` (the instruction's B); the instance is
/// allocated and `__init__`'s arguments (the instance first) are bound at `B + 2` (the new
/// frame's slots); `nargs` is the number of values there the binder has not consumed (0
/// after binding). Counts the frame (past the recursion limit: `RecursionError` at the call,
/// no frame). Keeps the instance in the caller's `R[B-3]` and clears `R[B-4]` (a call's
/// spare header words, dead for the caller), writes the header at `BASE = B + 2` and
/// continues at `init`'s `ENTER`; [`return_from`] finishes the call. The X word has been
/// fetched, so `st.pc` is the caller's resume point.
///
/// # Safety
/// Handler-body contract; `init` is an exact Python function whose arguments are bound at
/// `B + 2` and whose frame fits the value stack (checked by the binder).
pub unsafe fn enter_cont_init(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    window: usize,
    nargs: usize,
    init: Value,
    instance: Value,
) -> Ctl {
    // SAFETY: `st.th` is the running thread.
    if !unsafe { push_depth(&mut *st.th) } {
        let _ = slow!(st, o, recursion_error(st.th));
        return Ctl::Raise;
    }
    // SAFETY: caller contract: `R[B-4] .. R[B+2+framesize]` lie in the caller's window and the
    // value stack.
    unsafe {
        let function = frame_function(init);
        let caller = st.base;
        caller.add(window - FRAME_HEADER_SLOTS).write(Value::NONE);
        caller.add(window - 3).write(instance);
        let base = caller.add(window + 2);
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new(caller).to_value());
        base.offset(RET_SLOT)
            .write(FrameRet::new(st.pc, FrameKind::Cont).to_value());
        base.offset(FUNC_SLOT).write(init);
        base.offset(INFO_SLOT)
            .write(FrameInfo::new(ret_dst as u16, CONT_INIT, nargs as u32).to_value());
        st.base = base;
        st.kbase = function.kbase();
        st.pc = function.entry();
    }
    Ctl::Next
}

/// `FrameInfo` flag of a `GEN` frame resumed from Rust: leaving it exits the nested driver
/// instead of returning into a `SEND`. Its `ret` PC is then the resumer's published
/// instruction, for frame walking.
pub const INFO_NATIVE_RESUMER: u16 = 1;

/// Counts one more Python frame (CPython's recursion limit counts
/// Python frames). Returns false, leaving the count unchanged, when the new frame would
/// exceed `th.recursion_limit`.
#[inline(always)]
pub const fn push_depth(th: &mut Thread) -> bool {
    if th.depth >= th.recursion_limit {
        return false;
    }
    th.depth += 1;
    true
}

/// Uncounts a Python frame that is being popped.
#[inline(always)]
pub const fn pop_depth(th: &mut Thread) {
    th.depth -= 1;
}

/// `RETURN value` (F4): writes `value` to the caller's `ret_dst` and resumes the caller in
/// the same driver; `ENTRY` frames leave the driver with the value, `GEN` frames finish
/// their generator.
///
/// # Safety
/// `st` is a running handler's state.
#[inline(always)]
pub unsafe fn return_from(st: &mut St, o: impl Operands, value: Value) -> Ctl {
    // SAFETY: every frame has its header words.
    let ret = FrameRet::from_value(unsafe { header(st.base, RET_SLOT) });
    if ret.kind() != FrameKind::Py {
        // The other frame kinds return out of line, in the generic variant (D8).
        generic!(st, o);
        // SAFETY: caller contract.
        return unsafe { leave(st, ret, value) };
    }
    // SAFETY: caller contract.
    unsafe { return_py(st, ret, value) };
    Ctl::Next
}

/// The `PY` case of [`return_from`]; also uncounts the frame.
///
/// # Safety
/// As [`return_from`], for a `PY` frame.
#[inline(always)]
unsafe fn return_py(st: &mut St, ret: FrameRet, value: Value) {
    // SAFETY: a PY frame's caller is a live frame with a function.
    unsafe {
        pop_depth(&mut *st.th);
        let caller = CallerBase::from_value(header(st.base, CALLER_BASE_SLOT)).base();
        let info = FrameInfo::from_value(header(st.base, INFO_SLOT));
        caller.add(info.ret_dst()).write(value);
        st.base = caller;
        st.pc = ret.pc();
        st.kbase = kbase_of(caller);
    }
}

/// The frame kinds that do not return into Python code in the same driver.
///
/// # Safety
/// As [`return_from`].
#[cold]
#[inline(never)]
unsafe fn leave(st: &mut St, ret: FrameRet, value: Value) -> Ctl {
    match ret.kind() {
        FrameKind::Py => {
            // SAFETY: caller contract.
            unsafe { return_py(st, ret, value) };
            Ctl::Next
        }
        FrameKind::Entry => {
            // SAFETY: `st.th` is the running thread.
            pop_depth(unsafe { &mut *st.th });
            Ctl::Exit(value.to_bits())
        }
        // SAFETY: caller contract; a GEN frame runs resumable code.
        FrameKind::Gen => unsafe { generator::finish(st, value) },
        // SAFETY: caller contract; a CONT frame's caller is a live frame.
        FrameKind::Cont => unsafe { return_cont(st, ret, value) },
    }
}

/// `RETURN` from a `CONT` frame: runs its continuation in the caller's context.
///
/// `CONT_DISCARD`: the result is dropped. `CONT_OPERATOR`: the operator protocol resumes
/// from the stage that ran ([`dunder::resume`]) with the caller innermost at the instruction,
/// and its result goes to `R[ret_dst]`.
///
/// `CONT_INIT`: `__init__` returned `value`. It must be `None`
/// (`typeops::check_init_result`; the `TypeError` is raised at the call, so the traceback
/// shows the caller's line and not `__init__`'s); then the instance kept in the caller's
/// `R[B-3]` (this frame's `BASE - 5`) becomes the call's result.
///
/// # Safety
/// As [`return_from`], for a `CONT` frame.
unsafe fn return_cont(st: &mut St, ret: FrameRet, value: Value) -> Ctl {
    // SAFETY: caller contract: the header words exist and the caller is live.
    let (caller, info, instance) = unsafe {
        pop_depth(&mut *st.th);
        (
            CallerBase::from_value(header(st.base, CALLER_BASE_SLOT)).base(),
            FrameInfo::from_value(header(st.base, INFO_SLOT)),
            st.base.sub(FRAME_HEADER_SLOTS + 1).read(),
        )
    };
    match info.flags() & CONT_ID_MASK {
        CONT_DISCARD => {
            // SAFETY: the caller is live; `ret` is the instruction after the one that pushed
            // this.
            unsafe {
                st.base = caller;
                st.kbase = kbase_of(caller);
                st.pc = ret.pc();
            }
            return Ctl::Next;
        }
        CONT_OPERATOR => {
            // SAFETY: an operator frame keeps its two operands just below its header.
            let (a, b) = unsafe {
                let saved = st.base.sub(FRAME_HEADER_SLOTS + OPERATOR_SAVED_SLOTS);
                (saved.read(), saved.add(1).read())
            };
            // The continuation runs with the caller as the innermost frame at the
            // instruction, so its errors and any Python it calls see the caller's line.
            // SAFETY: the caller is live; `ret` is just past the instruction.
            unsafe {
                st.base = caller;
                st.kbase = kbase_of(caller);
                (*st.th).base = caller;
                (*st.th).pc = ret.pc().sub(1);
            }
            // SAFETY: published above. The popped frame's words may be overwritten by frames
            // the continuation pushes; the operands live on in its native frame, which the
            // collector scans down to the driver's native floor.
            let resumed =
                dunder::resume(unsafe { Rt::from_thread(st.th) }, info.flags(), a, b, value);
            let Ok(result) = resumed else {
                return Ctl::Raise;
            };
            // SAFETY: the caller is live; `ret_dst` is the instruction's destination.
            unsafe {
                caller.add(info.ret_dst()).write(result);
                st.pc = ret.pc();
            }
            return Ctl::Next;
        }
        _ => {}
    }
    debug_assert_eq!(info.flags(), CONT_INIT, "the remaining continuation");
    // SAFETY: `st.th` is the running thread; checking allocates nothing.
    let checked = typeops::check_init_result(unsafe { Rt::from_thread(st.th) }, value);
    // SAFETY: the caller is live; `ret` points just past its call's X word.
    unsafe {
        st.base = caller;
        st.kbase = kbase_of(caller);
        if checked.is_err() {
            (*st.th).base = caller;
            (*st.th).pc = ret.pc().sub(1);
            return Ctl::Raise;
        }
        caller.add(info.ret_dst()).write(instance);
        st.pc = ret.pc();
    }
    Ctl::Next
}

/// Pushes an entry frame.
///
/// Pushes an `ENTRY` frame for `function` above the innermost frame's top and copies `args`
/// into its first slots (its `ret` PC is the pusher's published instruction, for frame
/// walking); the frame becomes the innermost one (`th.base`), so the arguments
/// are roots while the caller binds them, and it counts against the recursion limit. The
/// caller then binds (exact arity needs nothing) and runs it with [`run_nested`], or drops
/// it with [`pop_entry`] when binding raised.
///
/// Raises `RecursionError` when the recursion limit, the native stack budget (F5) or the
/// value stack is exhausted.
pub fn push_entry(
    vm: &mut VmThread,
    function: Gc<Function>,
    args: &[Value],
) -> PyResult<*mut Value> {
    vm.check_native_nesting()?;
    let slots = function.code().framesize().max(args.len());
    let th = &mut vm.rt.th;
    let caller = th.base;
    // SAFETY: the published base is the innermost frame; the new frame starts above its top.
    let base = unsafe { frame_top(caller).add(FRAME_HEADER_SLOTS) };
    let room = th.stack_end.addr().saturating_sub(base.addr()) / size_of::<Value>();
    if slots + FRAME_HEADER_SLOTS > room || !push_depth(th) {
        return Err(vm.rt.raise(Exc::RecursionError, RECURSION_MESSAGE));
    }
    // SAFETY: the frame and its header fit the stack (checked above).
    unsafe {
        base.copy_from_nonoverlapping(args.as_ptr(), args.len());
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new(caller).to_value());
        base.offset(RET_SLOT)
            .write(FrameRet::new(th.pc, FrameKind::Entry).to_value());
        base.offset(FUNC_SLOT)
            .write(Value::heap(Kind::Func, function.as_ptr()));
        base.offset(INFO_SLOT)
            .write(FrameInfo::new(0, 0, args.len() as u32).to_value());
        th.base = base;
        note_top(th, base.add(slots));
    }
    Ok(base)
}

/// Drops an `ENTRY` frame that [`push_entry`] pushed but that will not run.
///
/// # Safety
/// `base` is the innermost frame, pushed by [`push_entry`].
pub const unsafe fn pop_entry(vm: &mut VmThread, base: *mut Value) {
    pop_depth(&mut vm.rt.th);
    // SAFETY: caller contract.
    vm.rt.th.base = CallerBase::from_value(unsafe { header(base, CALLER_BASE_SLOT) }).base();
}

/// Where a nested driver starts.
#[derive(Clone, Copy, Debug)]
pub enum Start {
    /// Run from this instruction.
    At(*const Ins),
    /// The pending exception was raised by the instruction starting here: unwind first
    /// (`throw()` into a generator), then run from the handler, if any.
    RaiseAt(*const Ins),
}

/// Runs a frame in a nested driver.
///
/// Runs the frame at `base` (an `ENTRY` frame, or a `GEN` frame resumed from Rust) in a
/// nested driver until it leaves: returns the exit word, a `Value`'s bits or `ERR`. The
/// frame was counted when it was pushed and is uncounted when it is popped. Restores the
/// published `pc` and `base` of the Rust code that called it.
///
/// # Safety
/// The frame at `base` is complete (header, bound slots) and the start PC is an instruction
/// start of its function's execution copy; for [`Start::RaiseAt`] an exception is pending.
pub unsafe fn run_nested(vm: &mut VmThread, start: Start, base: *mut Value) -> u64 {
    // The callee-saved registers of every native frame above this one, spilled here, and the
    // floor of the explicit collection's native-stack scan for the nested run.
    let floor = NativeFloor::capture();
    let saved_floor = vm.swap_driver_native_sp(floor.address());
    let th = vm.thread_ptr();
    // SAFETY: `th` is this state's thread; the driver only reaches it through `th`.
    let word = unsafe {
        let saved_pc = (*th).pc;
        (*th).base = base;
        let word = match start {
            Start::At(pc) => {
                (*th).pc = pc;
                dispatch::execute(th, pc, base)
            }
            Start::RaiseAt(pc) => {
                (*th).pc = pc;
                let mut st = St {
                    pc,
                    base,
                    kbase: kbase_of(base),
                    th,
                    ins: Ins::from_bits(0),
                };
                let mut ctl = Ctl::Raise;
                while ctl == Ctl::Raise {
                    ctl = unwind(&mut st);
                }
                match ctl {
                    Ctl::Exit(word) => word,
                    _ => dispatch::execute(th, st.pc, st.base),
                }
            }
        };
        (*th).pc = saved_pc;
        (*th).base = CallerBase::from_value(header(base, CALLER_BASE_SLOT)).base();
        word
    };
    vm.swap_driver_native_sp(saved_floor);
    hint::black_box(&floor);
    word
}

/// The caller of a frame.
///
/// The caller of the frame at `base` and the instruction it is executing there (the call it
/// is in), or `None` at the bottom of the stack. For a `PY` frame and a `GEN` frame resumed
/// by `SEND` that is the instruction before the return PC; for an `ENTRY` frame and a `GEN`
/// frame resumed from Rust it is the PC the Rust caller published.
///
/// # Safety
/// `base` is a live frame (the published `th.base` or a frame reached from it).
pub const unsafe fn caller_of(base: *mut Value) -> Option<(*mut Value, *const Ins)> {
    // SAFETY: caller contract.
    let (caller, pc, _) = unsafe { caller_link(base) };
    // SAFETY: the caller of a live frame is a live frame (or the sentinel).
    if !unsafe { header(caller, FUNC_SLOT) }.is_func() || pc.is_null() {
        return None;
    }
    Some((caller, pc))
}

/// The caller's `BASE`, the instruction it is executing (null when the pusher published
/// none), read from the header of the frame at `base` (see [`caller_of`]), and whether that
/// PC is an instruction start (an `ENTRY` or natively resumed `GEN` frame's pusher) rather
/// than the X word of the call it is in.
///
/// # Safety
/// `base` is a live frame.
const unsafe fn caller_link(base: *mut Value) -> (*mut Value, *const Ins, bool) {
    // SAFETY: caller contract: the header words exist.
    let (ret, caller, info) = unsafe {
        (
            FrameRet::from_value(header(base, RET_SLOT)),
            CallerBase::from_value(header(base, CALLER_BASE_SLOT)).base(),
            FrameInfo::from_value(header(base, INFO_SLOT)),
        )
    };
    let returns_into_call = match ret.kind() {
        FrameKind::Py | FrameKind::Cont => true,
        FrameKind::Gen => info.flags() & INFO_NATIVE_RESUMER == 0,
        FrameKind::Entry => false,
    };
    let pc = if returns_into_call && !ret.pc().is_null() {
        ret.pc().wrapping_sub(1)
    } else {
        ret.pc()
    };
    (caller, pc, !returns_into_call)
}

/// For a call-family instruction starting at `pc` (`CALL`, `CALL_KW`, `CALL_METHOD`,
/// `CALL_EX` and their quickened forms), the slot range `[B-4, B-2)`: the two header words of
/// its window that only a pushed callee writes (`CallerBase`, `FrameRet`). While the call is
/// in progress without a pushed Python frame (a native callee, or Rust above it) they hold
/// whatever the registers last held, never a live value (codegen.md, "Live tops").
///
/// # Safety
/// `pc` is an instruction start in verified code.
unsafe fn call_header_gap(pc: *const Ins) -> Option<(usize, usize)> {
    // SAFETY: caller contract: a `WIDE` prefix is followed by its core word.
    let (op, window) = unsafe {
        let first = *pc;
        if first.op() == Some(Op::WIDE) {
            let core = *pc.add(1);
            (core.op()?, Wide::new(first, core).b())
        } else {
            (first.op()?, first.b())
        }
    };
    let call = matches!(
        op.canonical(),
        Op::CALL | Op::CALL_KW | Op::CALL_METHOD | Op::CALL_EX
    );
    let start = window.checked_sub(FRAME_HEADER_SLOTS)?;
    call.then_some((start, start + 2))
}

/// One live Python frame, as [`VmThread::python_frames`] yields it.
#[derive(Clone, Copy, Debug)]
pub struct PythonFrame {
    /// The frame's `BASE` (for [`crate::traceback::live_frame`] and `locals()`).
    pub base: *mut Value,
    /// The function it runs.
    pub function: Gc<Function>,
    /// The instruction it is executing (the call it is in, for every frame but the innermost).
    pub pc: *const Ins,
}

impl PythonFrame {
    /// The word offset of [`Self::pc`] in the function's code (`f_lasti // 2`, the position
    /// table's index: `function.code().location(offset)` is its source location).
    pub fn offset(&self) -> u32 {
        // SAFETY: a frame's executing PC points into its function's code.
        unsafe { self.function.code().pc_of(self.pc) }
    }
}

/// The live Python frames from the innermost outwards ([`VmThread::python_frames`]).
#[derive(Debug)]
pub struct PythonFrames<'a> {
    /// The next frame to yield, or `None` when done.
    next: Option<(*mut Value, *const Ins)>,
    /// Ties the walk to an unchanging stack.
    _vm: &'a VmThread,
}

impl Iterator for PythonFrames<'_> {
    type Item = PythonFrame;

    fn next(&mut self) -> Option<PythonFrame> {
        let (base, pc) = self.next?;
        // SAFETY: `base` is the published frame or a caller reached from it; the shared borrow
        // of the thread keeps every frame in place while the walk lasts.
        let function = unsafe { header(base, FUNC_SLOT) };
        let Some(function) = Gc::<Function>::exact(function) else {
            self.next = None;
            return None;
        };
        // SAFETY: as above.
        self.next = unsafe { caller_of(base) };
        Some(PythonFrame { base, function, pc })
    }
}

impl VmThread {
    /// Walks the Python frames on the stack from the innermost (the published `th.base`,
    /// executing the published `th.pc`) outwards: what `sys._getframe(depth)`, warnings
    /// stack levels, `inspect` and tracebacks of live frames share. Native code reached
    /// through `slow!` (native functions, methods, descriptors) sees its Python caller first.
    /// Empty when no Python code is running.
    pub const fn python_frames(&self) -> PythonFrames<'_> {
        let th = &self.rt.th;
        let next = if th.pc.is_null() {
            None
        } else {
            Some((th.base, th.pc))
        };
        PythonFrames { next, _vm: self }
    }
}
