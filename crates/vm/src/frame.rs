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
//! - `CONT`: a Python function called by an instruction without a call window (a class
//!   call's `__init__`, a property, a special method; F5, Phase 8): pushed above the running
//!   frame's top by [`enter_cont`] and friends; `RETURN` runs the continuation its
//!   `FrameInfo` flags name in the caller's context ([`return_cont`], [`crate::dunder`]).
//!   It may keep up to [`MAX_SAVED_SLOTS`] values just below its header
//!   ([`cont_saved_slots`]), reported with it. The unwinder pops it like a `PY` frame, except
//!   that a `StopIteration` leaving a `CONT_NEXT` frame ends the caller's loop.
//!
//! **Recursion depth.** `th.depth` counts the frames on the stack (all kinds, in every
//! driver; the module body is depth 1) and `th.recursion_limit` is `sys.getrecursionlimit()`.
//! A frame push that would exceed the limit raises in the pusher's context: Python's
//! `RecursionError` or JS's `RangeError`, selected by the incoming frame's language
//! ([`enter_py`], [`push_entry`], generator resumes); every pop uncounts its frame
//! (`RETURN`, the unwinder, `YIELD`, generator completion, [`pop_entry`]). The failing frame
//! never exists, so it is not in the traceback (as in CPython). `ENTER` only checks stack
//! space, the backstop for frames whose `framesize` does not fit the value stack. On the
//! browser, without guard pages, the push verifies the full frame too, so an overflow
//! cannot publish an incomplete frame to the collector or unwinder. Native nesting (F5)
//! is limited separately, by the native stack budget.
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
//! collection reported, or a non-heap sentinel** — so a register that becomes live without being written
//! (a call window's spare header words, an instruction's not-yet-written destination, the
//! locals `ENTER` has not cleared yet) can always be scanned, and a dead register keeps
//! nothing alive. When the innermost frame's published PC is not inside its own code (from
//! [`push_entry`] or a generator resume until the frame's first instruction publishes one, or
//! while Rust binds arguments into a pushed frame) the frame falls back to its top. `th.base`
//! is published by `slow!` before anything can allocate, so it always names the innermost
//! frame when a collection runs; every frame push writes all four header words before it
//! publishes the new `BASE`.
//!
//! **The high-water mark.** The invariant holds because nothing is written above the mark:
//! whatever writes a slot raises the mark over it first, and whatever makes a frame current
//! raises it to the frame's top (frame pushes, function-entry traces, the JIT's exits and
//! links, docs/contracts/gc.md "G1 and the high-water mark"). Side-trace heads are the one
//! exception: they write up to `JitEngine::stack_margin` slots above a loop frame without
//! raising it, and every collection clears that many slots above the mark it finds. A collection
//! lowers it only to the highest top of any frame on the stack, as a return never raises it.

use core::hint::cold_path;
use core::sync::atomic::{AtomicBool, Ordering};
use core::{hint, ptr, slice};

use abi::{
    CALLER_BASE_SLOT, CallerBase, Ctl, FRAME_HEADER_SLOTS, FUNC_SLOT, FrameInfo, FrameKind,
    FrameRet, INFO_SLOT, Ins, Kind, Op, RET_SLOT, St, Thread, Value, Wide,
};
use gc::{NativeFloor, Roots};
use objects::string::Str;
use objects::{Gc, PyResult, Rt, typeops, unit_to_abi};

use crate::dispatch;
use crate::dunder;
use crate::function::{self, Function, frame_function};
use crate::generator;
use crate::operand::Operands;
use crate::slow::{frame_overflow, generic, recursion_error, slow};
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
    // The nominal top can lie beyond the value stack if `ENTER` rejected the frame.
    base.wrapping_add(function.code().framesize().max(info.nargs()))
}

/// Raises the stack's high-water mark to `top` (F1): every frame push calls it.
#[inline(always)]
pub fn note_top(th: &mut Thread, top: *mut Value) {
    if top > th.high_water {
        cold_path();
        th.high_water = top;
    }
}

/// Reports the value stack's live slots to the collector and clears its dead ones. Every
/// collection reports them again, so they are stable roots (`Roots::stable_values`): a large
/// byte string or str only a frame slot holds may stay young past one minor collection.
///
/// See the module docs ("The collector"). Afterwards the high-water mark is the highest top
/// of any frame on the stack (the innermost frame's, or a caller's above it: the most code
/// running in any of them, after the returns down to it, can write without pushing a frame,
/// which raises the mark again): everything above it is `None`. The `margin` slots above the
/// old mark are cleared too (`JitEngine::stack_margin`: side-trace heads write that far above
/// the mark without raising it).
///
/// # Safety
/// `th` is the collecting thread, or the saved copy of a parked thread's fields
/// (docs/design/threads.md §6.2): its published `base` is its innermost frame, every frame
/// below it is linked through complete headers, and nothing else accesses the value stack
/// during the call.
pub unsafe fn report_stack(
    th: *mut Thread,
    roots: &mut Roots<'_>,
    margin: usize,
    js_liveness: bool,
) {
    // SAFETY: caller contract; only the frame-pointer and stack-bound fields are read.
    let (mut base, mut pc, high_water, stack_end) =
        unsafe { ((*th).base, (*th).pc, (*th).high_water, (*th).stack_end) };
    // The published PC is the start of the instruction the innermost frame executes.
    let mut at_instruction = true;
    let mut limit = high_water;
    let mut innermost_top = None;
    // Where the innermost frame's dead slots start, and the highest top of any frame.
    let mut dead_from = high_water;
    let mut frames_top: *mut Value = ptr::null_mut();
    // Frames walked so far (0: the innermost).
    let mut depth = 0;
    // The base of the frame walked last (the callee of the next one) when it is a plain
    // Python frame keeping no saved words below its header.
    let mut py_callee: Option<*mut Value> = None;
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
        // SAFETY: the header words exist; any saved words lie just below.
        let saved = unsafe { saved_slots(base) };
        // SAFETY: as above.
        roots.stable_values(unsafe {
            slice::from_raw_parts(
                base.sub(FRAME_HEADER_SLOTS + saved),
                FRAME_HEADER_SLOTS + saved,
            )
        });
        let code = function.code();
        // SAFETY: every frame has its four header words.
        let ret = FrameRet::from_value(unsafe { header(base, RET_SLOT) });
        let prune_locals = js_liveness && code.has_js_local_liveness();
        // A newly pushed ENTRY frame's arguments are live while Rust binds them.
        // Its published PC is still its pusher's, which can belong to the *same*
        // Code on native reentry. Equality is ambiguous; keep the whole frame.
        let known = if prune_locals && ret.kind() == FrameKind::Entry && ret.pc() == pc {
            None
        } else {
            code.collector_live_top_at(pc)
        };
        let live = known.unwrap_or_else(|| {
            // SAFETY: the header words exist.
            let info = FrameInfo::from_value(unsafe { header(base, INFO_SLOT) });
            code.framesize().max(info.nargs())
        });
        // A rejected `ENTER` still has a complete header, but not necessarily all its slots.
        let live_end = base.wrapping_add(live).min(stack_end);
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
        // The window's `INFO` word (`B-1`) is written only by a pushed callee too: while a
        // native callee runs it holds an earlier callee's local or argument, never a live
        // value.
        if let Some((start, _)) = gap {
            let info = start.wrapping_add(FRAME_HEADER_SLOTS - 1);
            // SAFETY: `info` is `B-1`, a slot of this frame inside the value stack holding no
            // live value; nothing is cleared at or above `live_end`.
            unsafe { clear_slots(info, info.wrapping_add(1).min(live_end)) };
        }
        // The temporaries of this instruction's collector set: a dead one (a returned callee's
        // locals left in its window, a running call's old result register, a consumed
        // temporary) is cleared, not reported, as CPython keeps no reference to them. A frame
        // suspended in a call (`ret - 1`) uses the set of the instruction containing that
        // word (the call's own reads, writes and header; its window above the callee's
        // header belongs to the callee frame and is cut at `limit`).
        let (temporaries, js_locals) = known
            .and_then(|_| code.collector_masks_at(pc, at_instruction, prune_locals))
            .map_or((None, None), |(temps, locals)| (Some(temps), locals));
        // A `NO_SELF` method callee's frame starts at `B+1`, its header at `B-3`, so the
        // caller's `R[B-4]` lies below the cut at that header yet in the call's collector set,
        // and holds what an earlier call left there. Only for a plain Python callee: a
        // continuation keeps words below its header (`CONT_INIT` its instance in `R[B-3]`,
        // with its frame at `B+2`).
        if !at_instruction
            && known.is_some()
            && let Some(callee) = py_callee
            && let Some(call) = code.instruction_containing(pc)
            // SAFETY: `call` is an instruction start inside this frame's verified code.
            && let Some((start, _)) = unsafe { call_header_gap(call) }
            && start >= code.nlocals()
            && callee == base.wrapping_add(start + FRAME_HEADER_SLOTS + 1)
        {
            let stale = base.wrapping_add(start);
            // SAFETY: `stale` is `R[B-4]` of this frame, below its callee's header and inside
            // the value stack; it holds no live value.
            unsafe { clear_slots(stale, stale.wrapping_add(1).min(live_end)) };
        }
        let fixed = base.wrapping_add(code.nlocals());
        // The caller's return PC may point into an X word. An unknown PC or an
        // instruction-start mismatch must retain named locals, not assume them dead.
        let from = if let Some(bits) = js_locals {
            let end = scan_end.min(fixed);
            // SAFETY: fixed slots below the next frame's header belong to this frame.
            unsafe { report_js_locals(roots, base, end, bits) };
            end
        } else {
            base
        };
        // SAFETY: `[from, scan_end)` and `[resume, live_end)` are slots of this frame, inside
        // the value stack, and by the invariant above they hold values or `None`; `[scan_end,
        // resume)` holds no live value, nor does a temporary outside `temporaries`.
        unsafe {
            report_slots(roots, from, scan_end, fixed, temporaries);
            clear_slots(scan_end, resume);
            report_slots(roots, resume, live_end, fixed, temporaries);
        }
        // SAFETY: `[live_end, limit)` lies inside the value stack and belongs to no live frame.
        unsafe { clear_slots(live_end, limit) };
        // SAFETY: as above.
        let top = unsafe { frame_top(base) }.min(stack_end);
        if innermost_top.is_none() {
            dead_from = live_end;
            innermost_top = Some(top.max(live_end));
        }
        frames_top = frames_top.max(top);
        // SAFETY: `base` is a frame with complete header words.
        roots.label(|word| unsafe {
            describe_root(word, base, function, pc, at_instruction, depth, live)
        });
        depth += 1;
        py_callee = (saved == 0 && ret.kind() == FrameKind::Py).then_some(base);
        // The caller owns its slots up to this frame's header (and saved words).
        limit = base.wrapping_sub(FRAME_HEADER_SLOTS + saved);
        // SAFETY: as above.
        (base, pc, at_instruction) = unsafe { caller_link(base) };
    }
    if let Some(top) = innermost_top {
        // A return does not raise the mark, so it covers every frame's top. Between the old
        // mark and that top lie only dead slots (the innermost frame's above its live top, a
        // caller's above its call window) that code may have written above the old mark
        // since: cleared, so every slot below the new mark holds a reported value or `None`.
        let top = top.max(frames_top);
        // What heads wrote above the old mark lies below `high_water + margin`.
        let end = top.max(high_water.wrapping_add(margin).min(stack_end));
        // SAFETY: `[max(high_water, dead_from), end)` lies inside the value stack, at or above
        // the old mark or below a frame's top, and holds no live value.
        unsafe {
            clear_slots(high_water.max(dead_from), end);
            (*th).high_water = top;
        }
    }
}

/// The verifier's description of a root that is no live object held by the word at `word`
/// (0: reported alone) of the frame at `base`, `depth` frames below the innermost, running
/// `function` at `pc` with `live` live slots ([`Roots::label`]).
///
/// # Safety
/// `base` is a frame with complete header words.
unsafe fn describe_root(
    word: usize,
    base: *mut Value,
    function: Gc<Function>,
    pc: *const Ins,
    at_instruction: bool,
    depth: usize,
    live: usize,
) -> String {
    let code = function.code();
    let slot = match word.checked_sub(base.addr()) {
        _ if word == 0 => "a value reported alone".to_owned(),
        Some(bytes) => {
            let index = bytes / size_of::<Value>();
            let what = if index < code.nlocals() {
                "a fixed slot"
            } else if index < live {
                "a temporary below the live top"
            } else {
                "above the live top"
            };
            format!("slot {index}, {what},")
        }
        None => format!(
            "header or saved word BASE-{}",
            (base.addr() - word) / size_of::<Value>()
        ),
    };
    // SAFETY: caller contract.
    let kind = FrameRet::from_value(unsafe { header(base, RET_SLOT) }).kind();
    let name = Gc::<Str>::exact(code.qualname())
        .map_or_else(|| "?".to_owned(), |name| format!("{}", *name));
    let at = code.offset_of(pc).map_or_else(
        || format!("{pc:p} (outside its code)"),
        |offset| offset.to_string(),
    );
    let state = if at_instruction {
        "executing"
    } else {
        "suspended in a call"
    };
    format!(
        "{slot} of the {kind:?} frame of {name} {depth} below the innermost (BASE {base:p}), \
         {state} at pc {at}, live top {live}"
    )
}

/// How many words the frame at `base` keeps below its header (`CONT`, and join-fed and
/// job-driver `GEN`).
///
/// # Safety
/// `base` is a frame with complete header words.
const unsafe fn saved_slots(base: *mut Value) -> usize {
    // SAFETY: caller contract.
    let (ret, info) = unsafe { (header(base, RET_SLOT), header(base, INFO_SLOT)) };
    let flags = FrameInfo::from_value(info).flags();
    match FrameRet::from_value(ret).kind() {
        FrameKind::Cont => cont_saved_slots(flags),
        FrameKind::Gen if flags & crate::generator::INFO_JOIN_RESUMER != 0 => {
            crate::generator::JOIN_SAVED_SLOTS
        }
        FrameKind::Gen if flags & crate::generator::INFO_JOB_RESUMER != 0 => {
            crate::generator::JOB_SAVED_SLOTS
        }
        _ => 0,
    }
}


/// Clear a dead named binding to UNBOUND (not `None`), so `f_locals` omits it.
/// Live ranges are reported in bulk and include cell slots used implicitly.
unsafe fn report_js_locals(roots: &mut Roots<'_>, base: *mut Value, end: *mut Value, bits: &[u64]) {
    // SAFETY: caller supplies this frame's exclusive, contiguous fixed prefix.
    let slots = unsafe { slice::from_raw_parts_mut(base, end.offset_from_unsigned(base)) };
    for (word, chunk) in bits.iter().copied().zip(slots.chunks_mut(64)) {
        let mut rest = chunk;
        let mut mask = word;
        loop {
            let n = (mask.trailing_ones() as usize).min(rest.len());
            if n != 0 {
                let (live, tail) = rest.split_at_mut(n);
                roots.stable_values(live);
                rest = tail;
            }
            if rest.is_empty() {
                break;
            }
            mask >>= n;
            let n = (mask.trailing_zeros() as usize).min(rest.len());
            let (dead, tail) = rest.split_at_mut(n);
            // Omitted roots must not leave dangling pointers in potentially observable
            // frame slots after sweeping. This store is at GC, never at bytecode death.
            dead.fill(Value::UNBOUND);
            rest = tail;
            if rest.is_empty() {
                break;
            }
            mask >>= n;
        }
    }
}

/// Reports the slots `[from, to)` of a frame whose temporaries start at `fixed`: every fixed
/// slot, and a temporary only when its bit is set in `temporaries` (bit `i`: the slot
/// `fixed + i`); the other temporaries are overwritten with `None` ([`Value::CLEARED`] under
/// `--gc-verify`, [`poison_dead_temporaries`]). Without `temporaries`
/// every slot is reported.
///
/// # Safety
/// The range lies inside the value stack and holds values or `None`; a temporary whose bit
/// is clear holds no live value.
unsafe fn report_slots(
    roots: &mut Roots<'_>,
    from: *mut Value,
    to: *mut Value,
    fixed: *mut Value,
    temporaries: Option<&[u64]>,
) {
    if to <= from {
        return;
    }
    let Some(bits) = temporaries else {
        // SAFETY: caller contract.
        roots.stable_values(unsafe { slice::from_raw_parts(from, to.offset_from_unsigned(from)) });
        return;
    };
    let mut slot = from;
    while slot < to {
        let live = slot < fixed || {
            let index = slot.addr().wrapping_sub(fixed.addr()) / size_of::<Value>();
            bits.get(index / 64)
                .is_some_and(|word| word & (1 << (index % 64)) != 0)
        };
        if live {
            // SAFETY: caller contract.
            roots.stable_values(unsafe { slice::from_raw_parts(slot, 1) });
        } else {
            // SAFETY: caller contract: a dead temporary.
            unsafe { slot.write(dead_temporary()) };
        }
        slot = slot.wrapping_add(1);
    }
}

/// Whether dead temporaries are poisoned ([`Value::CLEARED`]) instead of cleared to `None`:
/// set once at start-up under `--gc-verify` ([`poison_dead_temporaries`]).
static POISON_DEAD: AtomicBool = AtomicBool::new(false);

/// Makes the collector write [`Value::CLEARED`] into the dead temporaries it clears, so a read
/// of one traps (debug builds) instead of computing with `None` (`--gc-verify`).
pub fn poison_dead_temporaries() {
    POISON_DEAD.store(true, Ordering::Relaxed);
}

/// What a dead temporary below a frame's live top becomes: `None`, or the trap value under
/// `--gc-verify`.
fn dead_temporary() -> Value {
    if POISON_DEAD.load(Ordering::Relaxed) {
        Value::CLEARED
    } else {
        Value::NONE
    }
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

/// Whether the browser can publish the whole frame, including space for the next header.
///
/// # Safety
/// `th` is the current thread. `base` is a prospective frame's base in its value stack.
#[cfg(target_os = "emscripten")]
#[inline(always)]
pub(crate) unsafe fn entry_fits(th: *const Thread, base: *mut Value, slots: usize) -> bool {
    // SAFETY: caller contract.
    let end = unsafe { (*th).stack_end }.addr();
    let room = end.saturating_sub(base.addr()) / size_of::<Value>();
    slots + FRAME_HEADER_SLOTS <= room
}

/// Pushes a Python frame.
///
/// Pushes a `PY` frame for a call handler (F2): the callee's window starts at `window` in
/// the caller (`B`, or `B + 1` for `CALL_METHOD` with `NO_SELF`), its arguments are already
/// in place and bound (exact arity, or [`crate::call::call_slow`] returned `MISSING`), and
/// `ret_dst` is the caller's result register (A). Counts the new frame against the recursion
/// limit; past it, raises the callee's stack overflow at the call (the frame never exists, as in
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
    #[cfg(target_os = "emscripten")]
    // SAFETY: caller contract: a complete call window and an exact function.
    if !unsafe {
        let function = frame_function(func);
        entry_fits(st.th, st.base.add(window), function.code().framesize().max(nargs))
    } {
        let _ = slow!(st, o, recursion_error(st.th, func));
        return Ctl::Raise;
    }
    // SAFETY: `st.th` is the running thread.
    if !unsafe { push_depth(&mut *st.th) } {
        let _ = slow!(st, o, recursion_error(st.th, func));
        return Ctl::Raise;
    }
    // SAFETY: caller contract; stack and code addresses are aligned user-space pointers, as
    // the unchecked header constructors require.
    unsafe {
        let function = frame_function(func);
        let caller = st.base;
        let base = caller.add(window);
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new_unchecked(caller).to_value());
        base.offset(RET_SLOT)
            .write(FrameRet::new_unchecked(st.pc, FrameKind::Py).to_value());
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

/// Mask of a short continuation id (0–14) in a `CONT` frame's `FrameInfo` flags; the bits
/// above it are the continuation's own data (see [`crate::dunder`]).
///
/// The short id 15 ([`CONT_EXTENDED`]) continues in bits 4–7: those continuations' ids are
/// the low byte ([`CONT_EXTENDED_MASK`]) and their data starts at bit 8. [`cont_id`] reads
/// either.
pub const CONT_ID_MASK: u16 = 0xf;

/// The short id that announces an extended continuation id (bits 0–7).
pub const CONT_EXTENDED: u16 = 0xf;

/// Mask of an extended continuation id (short id [`CONT_EXTENDED`]).
pub const CONT_EXTENDED_MASK: u16 = 0xff;

/// The continuation id of a `CONT` frame with `FrameInfo` flags `flags`: a short id, or an
/// extended one ([`CONT_EXTENDED`]).
#[inline(always)]
pub const fn cont_id(flags: u16) -> u16 {
    let id = flags & CONT_ID_MASK;
    if id == CONT_EXTENDED {
        flags & CONT_EXTENDED_MASK
    } else {
        id
    }
}

/// `FrameInfo` continuation id of a `CONT` frame running an operator's Python special method.
///
/// See [`crate::dunder`]: the flags' upper bits encode the operation and protocol stage, and
/// the two operands are kept in the two saved words; on return, the protocol resumes natively
/// from that stage and its result goes to `R[ret_dst]`.
pub const CONT_OPERATOR: u16 = 3;

/// Continuation id: `__bool__` (or `__len__`) of a truth test (`BR_TRUE`, `BR_FALSE`, `NOT`,
/// `BOOL`); keeps the tested value in its saved word (for the result-type error); see
/// [`crate::dunder`].
pub const CONT_TRUTH: u16 = 4;

/// Continuation id: `__contains__` of `in`/`not in` (`CMP_IN`, `CMP_NOT_IN`, `BR_CMP_*`).
pub const CONT_CONTAINS: u16 = 5;

/// Continuation id: a rich comparison's special method in a `BR_CMP_*`; keeps the two
/// operands in its saved words.
pub const CONT_COMPARE_BRANCH: u16 = 6;

/// Continuation id: `__iter__` of `GET_ITER`; keeps the iterable in its saved word (for the
/// result-type error).
pub const CONT_ITER: u16 = 7;

/// Continuation id: `__next__` of `ITER_NEXT`; a `StopIteration` leaving the frame ends the
/// loop ([`crate::unwind`]).
pub const CONT_NEXT: u16 = 8;

/// Continuation id: `__enter__` of `WITH_ENTER`; keeps the bound `__exit__` in its saved word.
pub const CONT_WITH_ENTER: u16 = 9;

/// Continuation id: `__getattr__` of `LOAD_METHOD` (the value, with no receiver); keeps the
/// object and the name in its saved words for the `AttributeError` it may raise.
pub const CONT_METHOD_ATTR: u16 = 10;

/// Continuation id: `__getattr__` of `LOAD_ATTR` (the value); keeps the object and the name
/// as [`CONT_METHOD_ATTR`] does.
pub const CONT_GETATTR: u16 = 11;

/// Continuation id: the Python callable `Context.run` called (ADR 0121).
///
/// Keeps the context
/// current before the call in its saved word, which its return and an exception leaving it
/// restore ([`ContextHooks::exit`]); the result goes to `R[ret_dst]`.
pub const CONT_CONTEXT: u16 = 12;

/// Continuation id: the Python function of an exact `map` over one iterator.
///
/// `ITER_NEXT` calls it on the item it stepped ([`crate::dunder::start_iter_call`]); the result is
/// the loop's item and the loop takes its back edge. A `StopIteration` leaving the frame ends
/// the loop, as `CONT_NEXT`'s does ([`crate::unwind`]).
pub const CONT_MAP: u16 = 13;

/// Continuation id: the Python predicate of an exact `filter`.
///
/// `ITER_NEXT` calls it on the item it stepped, which the frame keeps in its saved word; a true result makes that item
/// the loop's item (the back edge), a false one runs the `ITER_NEXT` again. A
/// `StopIteration` leaving the frame ends the loop, as `CONT_NEXT`'s does.
pub const CONT_FILTER: u16 = 14;

/// A JS constructor body; a returned object replaces the receiver kept below the header.
/// The first extended id ([`CONT_EXTENDED`]).
pub const CONT_JS_NEW: u16 = CONT_EXTENDED;

/// Continuation id: a listener of `EventEmitter.prototype.emit` called from a JS call site
/// (ADR 0200; [`crate::emit`]). Flags bit 8 ([`CONT_EMIT_LISTENERS`]): the listeners are an
/// array the frame walks, kept with the listener's index in its two saved words; bit 9
/// ([`CONT_EMIT_WIDE`]): the call has a `WIDE` prefix. The post-step answers `true`.
pub const CONT_EMIT: u16 = CONT_EXTENDED | 1 << 4;

/// `CONT_EMIT` flag: the frame walks an array of listeners (two saved words).
pub const CONT_EMIT_LISTENERS: u16 = 1 << 8;

/// `CONT_EMIT` flag: the call instruction has a `WIDE` prefix.
pub const CONT_EMIT_WIDE: u16 = 1 << 9;

/// `contextvars`' entry points for `Context.run` frames ([`CONT_CONTEXT`]), installed by
/// `_contextvars` ([`VmThread::set_context_hooks`]).
#[derive(Clone, Copy, Debug)]
pub struct ContextHooks {
    /// The context `callee` enters when it is `Context.run` bound to a context that is not
    /// entered; no effect.
    pub target: fn(&VmThread, Value) -> Option<Value>,
    /// Enters the context (not entered); returns the context current before (any value).
    pub enter: fn(&mut VmThread, Value) -> Value,
    /// Exits the current context back to the given previous one.
    pub exit: fn(&mut VmThread, Value),
}

/// The most words a `CONT` frame keeps below its header.
pub const MAX_SAVED_SLOTS: usize = 2;

/// How many words a `CONT` frame with `FrameInfo` flags `flags` keeps below its header.
///
/// They are the operands of `CONT_OPERATOR` and `CONT_COMPARE_BRANCH`, the object and the
/// name of `CONT_GETATTR` and `CONT_METHOD_ATTR`, the bound exit of `CONT_WITH_ENTER`, the
/// receiver of `CONT_TRUTH` and `CONT_ITER`, a spare word and receiver for `CONT_JS_NEW`, and
/// the listener array and index of a `CONT_EMIT` walking listeners.
pub const fn cont_saved_slots(flags: u16) -> usize {
    match cont_id(flags) {
        CONT_OPERATOR | CONT_COMPARE_BRANCH | CONT_GETATTR | CONT_METHOD_ATTR | CONT_JS_NEW => 2,
        CONT_EMIT if flags & CONT_EMIT_LISTENERS != 0 => 2,
        CONT_WITH_ENTER | CONT_TRUTH | CONT_ITER | CONT_CONTEXT | CONT_FILTER => 1,
        _ => 0,
    }
}

/// Pushes a `CONT` frame calling `function(*args)`, keeping `saved` below its header for the
/// continuation `flags` names (see [`enter_py_above`] for the PC rules and [`crate::dunder`]
/// for the continuations).
///
/// # Safety
/// As [`enter_py_above`]; `saved.len()` is `cont_saved_slots(flags)`.
#[inline(always)]
pub unsafe fn enter_cont(
    st: &mut St,
    o: impl Operands,
    function: Gc<Function>,
    args: &[Value],
    saved: &[Value],
    flags: u16,
    ret_dst: usize,
) -> Ctl {
    debug_assert_eq!(
        saved.len(),
        cont_saved_slots(flags),
        "saved words of the kind"
    );
    // SAFETY: caller contract.
    unsafe {
        push_above(
            st,
            o,
            function,
            args,
            saved,
            FrameKind::Cont,
            flags,
            ret_dst,
        )
    }
}

/// Links the exact function of a continuation while its caller is published.
///
/// # Safety
/// Both slices are live and the caller has published the instruction and its frame.
#[cold]
#[inline(never)]
unsafe fn prepare_above(
    th: *mut Thread,
    function: Gc<Function>,
    args: &[Value],
    saved: &[Value],
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    unit_to_abi(abi::rooted(vm, args.len() + saved.len(), |vm, roots| {
        roots.copy_from_slice(0, args);
        roots.copy_from_slice(args.len(), saved);
        function::prepare(vm, function)
    }))
}

/// The frame push of [`enter_py_above`] and [`enter_cont`]: `saved` words, then the header,
/// then `args`, above the running frame's top.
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
    #[cfg(target_os = "emscripten")]
    // SAFETY: `st.th` is the running thread, and the base is at the checked window.
    let fits = fits && unsafe {
        entry_fits(st.th, base, function.code().framesize().max(args.len()))
    };
    if function.entry().is_null() {
        generic!(st, o);
        // SAFETY: the handler owns the running thread.
        let th = unsafe { &*st.th };
        if !fits || th.depth >= th.recursion_limit() {
            let _ = slow!(st, o, recursion_error(st.th, Value::heap(Kind::Func, function.as_ptr())));
            return Ctl::Raise;
        }
        // SAFETY: the current frame is live and the argument slices remain live.
        unsafe { crate::slow::publish(st, o) };
        // SAFETY: the current frame and instruction are now published.
        if Value::from_bits(unsafe { prepare_above(st.th, function, args, saved) }).is_err() {
            return Ctl::Raise;
        }
    }
    // SAFETY: `st.th` is the running thread.
    if !fits || !unsafe { push_depth(&mut *st.th) } {
        let _ = slow!(st, o, recursion_error(st.th, Value::heap(Kind::Func, function.as_ptr())));
        return Ctl::Raise;
    }
    // SAFETY: every word written fits the stack (checked); nothing allocates until the frame
    // is complete. Stack and code addresses are aligned user-space pointers, and `args` is a
    // special method's handful of arguments, as the unchecked header constructors require.
    unsafe {
        write_args(top, saved);
        write_args(base, args);
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new_unchecked(st.base).to_value());
        base.offset(RET_SLOT)
            .write(FrameRet::new_unchecked(st.pc, kind).to_value());
        base.offset(FUNC_SLOT)
            .write(Value::heap(Kind::Func, function.as_ptr()));
        base.offset(INFO_SLOT)
            .write(FrameInfo::new_unchecked(ret_dst as u16, flags, args.len() as u16).to_value());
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
    // SAFETY: caller contract.
    unsafe { enter_cont_construct(st, o, ret_dst, window, nargs, init, instance, CONT_INIT) }
}

/// Pushes a constructor continuation with parameters already bound at `window + 2`.
///
/// # Safety
/// As [`enter_cont_init`]; `flags` is `CONT_INIT` or `CONT_JS_NEW`.
#[inline(always)]
pub(crate) unsafe fn enter_cont_construct(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    window: usize,
    nargs: usize,
    init: Value,
    instance: Value,
    flags: u16,
) -> Ctl {
    #[cfg(target_os = "emscripten")]
    // SAFETY: caller contract: a complete call window and an exact function.
    if !unsafe {
        let function = frame_function(init);
        entry_fits(st.th, st.base.add(window + 2), function.code().framesize().max(nargs))
    } {
        let _ = slow!(st, o, recursion_error(st.th, init));
        return Ctl::Raise;
    }
    // SAFETY: `st.th` is the running thread.
    if !unsafe { push_depth(&mut *st.th) } {
        let _ = slow!(st, o, recursion_error(st.th, init));
        return Ctl::Raise;
    }
    // SAFETY: caller contract: `R[B-4] .. R[B+2+framesize]` lie in the caller's window and the
    // value stack; stack and code addresses are aligned user-space pointers, as the unchecked
    // header constructors require.
    unsafe {
        let function = frame_function(init);
        let caller = st.base;
        caller.add(window - FRAME_HEADER_SLOTS).write(Value::NONE);
        caller.add(window - 3).write(instance);
        let base = caller.add(window + 2);
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new_unchecked(caller).to_value());
        base.offset(RET_SLOT)
            .write(FrameRet::new_unchecked(st.pc, FrameKind::Cont).to_value());
        base.offset(FUNC_SLOT).write(init);
        base.offset(INFO_SLOT)
            .write(FrameInfo::new(ret_dst as u16, flags, nargs as u32).to_value());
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

/// `FrameInfo` flag of a `PY`, `ENTRY`, `CONT_INIT` or `CONT_JS_NEW` frame with a frame object.
///
/// PEP 667 ([`crate::traceback::release_frame_object`]): its `RETURN` hands the frame's slots
/// to the frame object before popping it. The constructor continuations reserve this bit so a
/// compiled return can test it. Other `CONT` frames may use it for continuation data, so the
/// interpreter consults the frame-object registry for `CONT` frames.
pub const INFO_FRAME_OBJECT: u16 = 1 << 15;

/// Counts one more Python frame (CPython's recursion limit counts
/// Python frames). Returns false, leaving the count unchanged, when the new frame would
/// exceed `th.recursion_limit`.
#[inline(always)]
pub const fn push_depth(th: &mut Thread) -> bool {
    if th.depth >= th.recursion_limit() {
        cold_path();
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
    let (ret, info) = unsafe {
        (
            FrameRet::from_value(header(st.base, RET_SLOT)),
            FrameInfo::from_value(header(st.base, INFO_SLOT)),
        )
    };
    if ret.kind() == FrameKind::Py && info.flags() & INFO_FRAME_OBJECT == 0 {
        // SAFETY: caller contract.
        unsafe { return_py(st, ret, value) };
        return Ctl::Next;
    }
    // SAFETY: `st.th` is the running thread.
    if let Some(word) = native_return(unsafe { &mut *st.th }, ret, info, value) {
        return Ctl::Exit(word);
    }
    if ret.kind() != FrameKind::Py {
        // A JS constructor without a frame object (whose registration sets
        // `INFO_FRAME_OBJECT` in its flags) runs no code on return: either variant.
        if ret.kind() == FrameKind::Cont && info.flags() == CONT_JS_NEW {
            // SAFETY: caller contract.
            unsafe { return_js_new(st, ret, info, value) };
            return Ctl::Next;
        }
        // Resumptions and materialized frames return through the generic variant (D8).
        generic!(st, o);
        let release = match ret.kind() {
            FrameKind::Entry => info.flags() & INFO_FRAME_OBJECT != 0,
            FrameKind::Cont => {
                // SAFETY: `st.th` is the running thread.
                let vm = unsafe { VmThread::from_thread(st.th) };
                crate::traceback::has_cont_frame_objects(vm)
            }
            FrameKind::Py | FrameKind::Gen => false,
        };
        let value = if release {
            slow!(st, o, crate::traceback::release_on_return(st.th, value))
        } else {
            value
        };
        if ret.kind() == FrameKind::Gen {
            // The generator's frame object, if any, ends at this `RETURN`.
            // SAFETY: handler-body contract: `st.th` is the running thread.
            unsafe { crate::slow::publish(st, o) };
        }
        // SAFETY: caller contract.
        return unsafe { leave(st, ret, value) };
    }
    // A frame with a frame object hands its slots over before it is popped (PEP 667).
    let value = slow!(st, o, crate::traceback::release_on_return(st.th, value));
    // SAFETY: caller contract.
    unsafe { return_py(st, ret, value) };
    Ctl::Next
}

/// An unmaterialized ENTRY returns a boxed word to the driver, not to another guest
/// frame. No publication is necessary: `run_nested` restores the caller's boundary.
#[inline(always)]
pub(crate) fn native_return(th: &mut Thread, ret: FrameRet, info: FrameInfo, value: Value) -> Option<u64> {
    if ret.kind() != FrameKind::Entry || info.flags() & INFO_FRAME_OBJECT != 0 {
        return None;
    }
    pop_depth(th);
    Some(value.to_bits())
}

/// The `CONT_JS_NEW` case of [`return_from`] for a frame without a frame object: the
/// returned object, else the receiver kept below the header (`return_cont`'s
/// `js_new_result`), goes to the caller's destination. Nothing runs, so unlike
/// [`return_cont`] the caller is not published, as in [`return_py`].
///
/// # Safety
/// As [`return_from`], for a `CONT_JS_NEW` frame.
#[inline(always)]
unsafe fn return_js_new(st: &mut St, ret: FrameRet, info: FrameInfo, value: Value) {
    // SAFETY: a CONT frame's caller is a live frame; the receiver is its `R[B-3]`, the word
    // directly below this frame's header.
    unsafe {
        pop_depth(&mut *st.th);
        let caller = CallerBase::from_value(header(st.base, CALLER_BASE_SLOT)).base();
        let instance = st.base.sub(FRAME_HEADER_SLOTS + 1).read();
        let result = crate::js_runtime::js_new_result(instance, value);
        caller.add(info.ret_dst()).write(result);
        st.base = caller;
        st.pc = ret.pc();
        st.kbase = kbase_of(caller);
    }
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
/// An `ENTRY` frame's return (every call from Rust, a builtin's callback among them) is
/// hot and needs no stack frame here; the generator and continuation returns, which do,
/// run out of line.
///
/// # Safety
/// As [`return_from`].
#[inline(never)]
unsafe fn leave(st: &mut St, ret: FrameRet, value: Value) -> Ctl {
    match ret.kind() {
        FrameKind::Entry => {
            // SAFETY: `st.th` is the running thread.
            pop_depth(unsafe { &mut *st.th });
            Ctl::Exit(value.to_bits())
        }
        FrameKind::Py => {
            cold_path();
            // SAFETY: caller contract.
            unsafe { return_py(st, ret, value) };
            Ctl::Next
        }
        // SAFETY: caller contract.
        _ => unsafe { leave_slow(st, ret, value) },
    }
}

/// [`leave`] for a `GEN` or `CONT` frame.
///
/// # Safety
/// As [`return_from`], for a `GEN` or `CONT` frame.
#[cold]
#[inline(never)]
unsafe fn leave_slow(st: &mut St, ret: FrameRet, value: Value) -> Ctl {
    match ret.kind() {
        // SAFETY: caller contract; a GEN frame runs resumable code.
        FrameKind::Gen => unsafe { generator::finish(st, value) },
        // SAFETY: caller contract; a CONT frame's caller is a live frame.
        FrameKind::Cont => unsafe { return_cont(st, ret, value) },
        // SAFETY: caller contract (the hot kinds return through `leave`).
        FrameKind::Entry | FrameKind::Py => unsafe { leave(st, ret, value) },
    }
}

/// `RETURN` from a `CONT` frame: runs its continuation in the caller's context.
///
/// The frame is popped and the caller becomes the innermost frame at the instruction
/// (published: `th.base`, `th.pc` = [`dunder::caller_pc`]), so a continuation's errors and
/// any Python it calls see the caller's line, and the traceback of a failed post-step ends
/// there (the method's frame has returned, as in CPython).
///
/// `CONT_DISCARD`: the result is dropped. `CONT_INIT`: `__init__` returned `value`, which
/// must be `None` (`typeops::check_init_result`); then the instance kept in the caller's
/// `R[B-3]` (this frame's `BASE - 5`) becomes the call's result. `CONT_JS_NEW` keeps the
/// receiver in the same slot, but a returned object overrides it instead of raising.
/// The other ids are [`crate::dunder`]'s ([`dunder::resume`]), given the frame's saved words.
///
/// # Safety
/// As [`return_from`], for a `CONT` frame.
unsafe fn return_cont(st: &mut St, ret: FrameRet, value: Value) -> Ctl {
    // SAFETY: caller contract: the header words exist and the caller is live.
    let (caller, info) = unsafe {
        pop_depth(&mut *st.th);
        (
            CallerBase::from_value(header(st.base, CALLER_BASE_SLOT)).base(),
            FrameInfo::from_value(header(st.base, INFO_SLOT)),
        )
    };
    let id = cont_id(info.flags());
    let mut saved = [Value::NONE; MAX_SAVED_SLOTS];
    let count = cont_saved_slots(info.flags());
    // SAFETY: a `CONT` frame keeps `count` saved words just below its header; a `CONT_INIT`
    // frame's instance is the caller's `R[B-3]`, the word below its header. Both are read
    // before anything can overwrite the popped frame. From here on they live in this native
    // frame, which the collector scans down to the driver's native floor.
    unsafe {
        st.base
            .sub(FRAME_HEADER_SLOTS + count)
            .copy_to_nonoverlapping(saved.as_mut_ptr(), count);
        if id == CONT_INIT {
            saved[0] = st.base.sub(FRAME_HEADER_SLOTS + 1).read();
        }
    }
    // SAFETY: the caller is live; `ret` is just past the instruction (its X word included).
    unsafe {
        st.base = caller;
        st.kbase = kbase_of(caller);
        (*st.th).base = caller;
        (*st.th).pc = dunder::caller_pc(ret, info.flags());
    }
    match id {
        CONT_DISCARD => {
            st.pc = ret.pc();
            Ctl::Next
        }
        CONT_CONTEXT => {
            // SAFETY: `st.th` is the running thread, published at the call.
            let vm = unsafe { VmThread::from_thread(st.th) };
            if let Some(hooks) = vm.context_hooks() {
                (hooks.exit)(vm, saved[0]);
            }
            // SAFETY: `ret_dst` is the call's destination in the live caller.
            unsafe { st.w(info.ret_dst(), value) };
            st.pc = ret.pc();
            Ctl::Next
        }
        CONT_INIT => {
            // SAFETY: `st.th` is the running thread; checking allocates nothing.
            let checked = typeops::check_init_result(unsafe { Rt::from_thread(st.th) }, value);
            if checked.is_err() {
                return Ctl::Raise;
            }
            // SAFETY: `ret_dst` is the call's destination in the live caller.
            unsafe { st.w(info.ret_dst(), saved[0]) };
            st.pc = ret.pc();
            Ctl::Next
        }
        CONT_JS_NEW => {
            let result = crate::js_runtime::js_new_result(saved[1], value);
            // SAFETY: `ret_dst` is the call's destination in the live caller.
            unsafe { st.w(info.ret_dst(), result) };
            st.pc = ret.pc();
            Ctl::Next
        }
        // SAFETY: the frame is popped and the caller published, as `resume` requires.
        CONT_EMIT => unsafe { crate::emit::resume(st, ret, info, saved, value) },
        // SAFETY: the frame is popped and the caller published, as `resume` requires.
        _ => unsafe { dunder::resume(st, ret, info, saved, value) },
    }
}

fn entry_base(th: &Thread, slots: usize) -> Option<*mut Value> {
    // SAFETY: the published base is the innermost frame.
    let base = unsafe { frame_top(th.base) }.wrapping_add(FRAME_HEADER_SLOTS);
    let room = th.stack_end.addr().saturating_sub(base.addr()) / size_of::<Value>();
    (slots + FRAME_HEADER_SLOTS <= room).then_some(base)
}

fn entry_header(th: &Thread, function: Gc<Function>, nargs: usize) -> [Value; FRAME_HEADER_SLOTS] {
    [
        CallerBase::new(th.base).to_value(),
        FrameRet::new(th.pc, FrameKind::Entry).to_value(),
        Value::heap(Kind::Func, function.as_ptr()),
        FrameInfo::new(0, 0, nargs as u32).to_value(),
    ]
}

/// The stack window and header shared by repeated invocations from one native call site.
/// Between invocations this window is not live: nested calls or GC can overwrite it.
pub(crate) struct EntryFrame {
    base: *mut Value,
    slots: usize,
    caller: *mut Value,
    pc: *const Ins,
    stack_end: *mut Value,
    caller_version: Option<u32>,
    words: [Value; FRAME_HEADER_SLOTS],
}

impl EntryFrame {
    pub(crate) fn new(vm: &VmThread, function: Gc<Function>, nargs: usize) -> Option<Self> {
        let th = &vm.rt.th;
        let caller_version = Self::caller_version(th);
        if caller_version == Some(0) {
            return None;
        }
        let slots = function.code().framesize().max(nargs);
        Some(Self {
            base: entry_base(th, slots)?,
            slots,
            caller: th.base,
            pc: th.pc,
            stack_end: th.stack_end,
            caller_version,
            words: entry_header(th, function, nargs),
        })
    }

    pub(crate) fn matches(&self, vm: &VmThread) -> bool {
        let th = &vm.rt.th;
        th.base == self.caller
            && th.pc == self.pc
            && th.stack_end == self.stack_end
            && Self::caller_version(th) == self.caller_version
    }

    fn caller_version(th: &Thread) -> Option<u32> {
        // SAFETY: the published base is the innermost frame (or the sentinel).
        let caller = unsafe { header(th.base, FUNC_SLOT) };
        Gc::<Function>::exact(caller).map(|function| function.version())
    }

    /// Publishes the window for this invocation; the caller must write the bound arguments
    /// before any safepoint. `run_nested` pops it normally on both return and unwind.
    ///
    /// # Safety
    /// The same caller and callee frame layouts are still live in `vm`.
    #[inline]
    pub(crate) unsafe fn activate(&self, vm: &mut VmThread, function: Gc<Function>) -> PyResult<*mut Value> {
        vm.check_native_nesting(function)?;
        let th = &mut vm.rt.th;
        if !push_depth(th) {
            return Err(frame_overflow(&mut vm.rt, &function.code()));
        }
        // SAFETY: the caller layout is unchanged and this window fits above it. The value
        // stack is zero-initialized, and only the live thread accesses its slots here.
        unsafe {
            // Four stores cost less than comparing the words first.
            self.base.sub(FRAME_HEADER_SLOTS).cast::<[Value; FRAME_HEADER_SLOTS]>().write(self.words);
            th.base = self.base;
            note_top(th, self.base.add(self.slots));
        }
        Ok(self.base)
    }
}

/// Copies a call's arguments into the first slots of a new frame at `base`. Callbacks pass
/// a few arguments, where a `memcpy` call costs more than the stores.
///
/// # Safety
/// `base` has room for `args.len()` slots that do not overlap `args`.
#[inline(always)]
pub(crate) unsafe fn write_args(base: *mut Value, args: &[Value]) {
    // SAFETY: caller contract.
    unsafe {
        match *args {
            [] => {}
            [a] => base.write(a),
            [a, b] => {
                base.write(a);
                base.add(1).write(b);
            }
            [a, b, c] => {
                base.write(a);
                base.add(1).write(b);
                base.add(2).write(c);
            }
            [a, b, c, d] => {
                base.write(a);
                base.add(1).write(b);
                base.add(2).write(c);
                base.add(3).write(d);
            }
            _ => base.copy_from_nonoverlapping(args.as_ptr(), args.len()),
        }
    }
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
/// Raises a stack overflow in the language of `function` when the recursion limit, native
/// stack budget (F5) or value stack is exhausted.
pub fn push_entry(
    vm: &mut VmThread,
    function: Gc<Function>,
    args: &[Value],
) -> PyResult<*mut Value> {
    vm.check_native_nesting(function)?;
    let code = function.code();
    let slots = code.framesize().max(args.len());
    let th = &mut vm.rt.th;
    let Some(base) = entry_base(th, slots) else {
        return Err(frame_overflow(&mut vm.rt, &code));
    };
    if !push_depth(th) {
        return Err(frame_overflow(&mut vm.rt, &code));
    }
    // SAFETY: the frame and its header fit the stack (checked above).
    unsafe {
        write_args(base, args);
        base.sub(FRAME_HEADER_SLOTS)
            .cast::<[Value; FRAME_HEADER_SLOTS]>()
            .write(entry_header(th, function, args.len()));
        th.base = base;
        note_top(th, base.add(slots));
    }
    Ok(base)
}

/// Drops an `ENTRY` frame that [`push_entry`] pushed but that will not run.
///
/// # Safety
/// `base` is the innermost frame, pushed by [`push_entry`].
pub unsafe fn pop_entry(vm: &mut VmThread, base: *mut Value) {
    // SAFETY: caller contract: the frame is the innermost one, still intact; it ran no
    // instruction, so it has no final position.
    unsafe { crate::traceback::release_frame_object(vm, base, None) };
    pop_depth(&mut vm.rt.th);
    // SAFETY: caller contract.
    vm.rt.th.base = CallerBase::from_value(unsafe { header(base, CALLER_BASE_SLOT) }).base();
}

/// Where a nested driver starts.
#[derive(Clone, Copy, Debug)]
pub enum Start {
    /// Run from this instruction.
    At(*const Ins),
    /// [`Start::At`] in the interpreter's own activation, without [`dispatch::execute`]'s
    /// compiled entries: for a VM without a JIT engine, which has neither anchors nor
    /// baseline records.
    Interpreted(*const Ins),
    /// The pending exception was raised by the instruction starting here: unwind first
    /// (`throw()` into a generator), then run from the handler, if any.
    RaiseAt(*const Ins),
}

/// Runs a frame in a nested driver.
///
/// Runs the frame at `base` (an `ENTRY` frame, or a `GEN` frame resumed from Rust) in a
/// nested driver until it leaves: returns the exit word, a `Value`'s bits or `ERR`. The
/// frame was counted when it was pushed and is uncounted when it is popped. Restores the
/// published `pc` and `base` of the Rust code that called it: the caller is read from the
/// frame's header before it runs, since a frame that leaves can be overwritten before the
/// driver exits (the persistent job driver finishes a microtask, which may run nested frames
/// at the same place, after popping its frame).
///
/// # Safety
/// The frame at `base` is complete (header, bound slots) and the start PC is an instruction
/// start of its function's execution copy; for [`Start::RaiseAt`] an exception is pending.
pub unsafe fn run_nested(vm: &mut VmThread, start: Start, base: *mut Value) -> u64 {
    // SAFETY: caller contract.
    unsafe { run_nested_inline(vm, start, base) }
}

/// [`run_nested`] inlined into a native caller that enters frames over and over (a builtin's
/// repeated JS callback).
///
/// # Safety
/// As [`run_nested`].
#[inline(always)]
pub unsafe fn run_nested_inline(vm: &mut VmThread, start: Start, base: *mut Value) -> u64 {
    // The callee-saved registers of every native frame above this one, spilled here, and the
    // floor of the explicit collection's native-stack scan for the nested run.
    let floor = DriverFloor {
        registers: NativeFloor::capture(),
        outer: vm.driver_native_sp(),
    };
    vm.swap_driver_native_sp(floor.registers.address());
    // The traces running as this activation starts (jit.md §10.5 "Nested activations").
    let running = vm.jit_engine_ptr().map_or(0, |engine| {
        // SAFETY: the installed engine lives until this VM drops or replaces it.
        unsafe { engine.as_ref() }.running_traces()
    });
    let saved_running = vm.jit_local.floor_running.replace(running);
    let th = vm.thread_ptr();
    // SAFETY: `th` is this state's thread; the driver only reaches it through `th`.
    let word = unsafe {
        let saved_pc = (*th).pc;
        let caller = CallerBase::from_value(header(base, CALLER_BASE_SLOT)).base();
        (*th).base = base;
        let word = match start {
            Start::At(pc) => {
                (*th).pc = pc;
                dispatch::execute(th, pc, base)
            }
            Start::Interpreted(pc) => {
                (*th).pc = pc;
                dispatch::execute_interpreted(th, pc, base)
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
        (*th).base = caller;
        word
    };
    vm.swap_driver_native_sp(floor.outer);
    vm.jit_local.floor_running.set(saved_running);
    hint::black_box(&floor);
    word
}

/// The native-stack floor [`run_nested`] publishes for its driver activation
/// (`VmThread::driver_native_sp` is the address of `registers`), followed by the floor of the
/// activation it runs inside: the chain [`DriverFloors`] walks.
#[repr(C)]
struct DriverFloor {
    /// The callee-saved registers as the driver's Rust caller held them.
    registers: NativeFloor,
    /// The enclosing activation's floor; null for the outermost.
    outer: *const u8,
}

/// The native-stack floors of a thread's driver activations, innermost first: one per
/// [`run_nested`] on its native stack, as many as frames that start an activation
/// ([`PythonFrame::entered`]), in the same order. A crash report places each activation's
/// Python frames at the native frame holding its floor.
#[derive(Debug)]
pub struct DriverFloors {
    /// The next floor to yield (null when done).
    next: *const u8,
}

impl DriverFloors {
    /// The floors of the thread `vm` runs on, from its innermost activation.
    ///
    /// # Safety
    /// `vm` is live and its thread is the calling thread (or stopped): the floors lie on that
    /// thread's native stack, in frames that have not returned.
    pub const unsafe fn of(vm: *const VmThread) -> Self {
        // SAFETY: caller contract; reading one word of the live state.
        let next = unsafe { (*vm).local.driver_native_sp };
        Self { next }
    }
}

impl Iterator for DriverFloors {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        let floor = self.next;
        if floor.is_null() {
            return None;
        }
        // SAFETY: a published floor is the `registers` field of a live `DriverFloor` (caller
        // contract of `of`), so `outer` follows it.
        let outer = unsafe { (*floor.cast::<DriverFloor>()).outer };
        // Outer activations lie higher on the downward-growing stack: anything else is a
        // broken chain.
        self.next = if outer.addr() > floor.addr() { outer } else { core::ptr::null() };
        Some(floor.addr())
    }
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
    /// Rust pushed it (an `ENTRY` frame, or a `GEN` frame resumed from Rust): the first frame
    /// of its driver activation ([`DriverFloors`]).
    pub entered: bool,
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
    _vm: core::marker::PhantomData<&'a VmThread>,
}

impl PythonFrames<'static> {
    /// Walks the frames of the thread `th` from its published `base` and `pc` without
    /// borrowing its VM: for a fault handler, or a watchdog reading a thread that may be
    /// running (the walk is then a racy snapshot, as CPython's faulthandler's).
    ///
    /// # Safety
    /// `th` is a live thread whose published `base` heads a chain of complete frame headers.
    pub unsafe fn of_thread(th: *const abi::Thread) -> Self {
        // SAFETY: caller contract; volatile reads of the two published words.
        let (base, pc) = unsafe {
            (
                ptr::read_volatile(&raw const (*th).base),
                ptr::read_volatile(&raw const (*th).pc),
            )
        };
        Self {
            next: (!pc.is_null()).then_some((base, pc)),
            _vm: core::marker::PhantomData,
        }
    }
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
        let (caller, caller_pc, entered) = unsafe { caller_link(base) };
        // SAFETY: the caller of a live frame is a live frame (or the sentinel).
        let more = unsafe { header(caller, FUNC_SLOT) }.is_func() && !caller_pc.is_null();
        self.next = more.then_some((caller, caller_pc));
        Some(PythonFrame {
            base,
            function,
            pc,
            entered,
        })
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
        PythonFrames {
            next,
            _vm: core::marker::PhantomData,
        }
    }
}
