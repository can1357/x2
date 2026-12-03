//! The drivers (PLAN.md §2.7, D1, D6): every handler body in [`crate::ops`] is wrapped by
//! drivers generated from `abi::for_each_op!`. Wasm uses only [`run_match`], so it does not
//! need the tail calls that chain the native handlers.
//!
//! - `THREADED` (native): one `extern "rust-preserve-none"` handler per opcode taking
//!   `(pc, base, kbase, dispatch, th, ins)`. It runs the body's **fast variant** (D8,
//!   [`crate::operand::Fast`]) and `become`s the next instruction's handler through `dispatch`
//!   (the thread's copy of the table, so hooks can rewrite entries in place, D6). Every other
//!   outcome leaves by tail call to an out-of-line continuation: a bail (`slow::BAIL`) to the
//!   opcode's **generic variant** (`generic::NAME`: the same body with [`Narrow`] operands,
//!   slow paths called inline, the unwinder run in place), which re-runs the instruction from
//!   its first word; a raise to `raised`; a completed instruction with a poll pending
//!   (`slow::POLL_AFTER`) to `poll_then_next`. The fast handler therefore has no call and no
//!   stack frame on its paths, so it saves none of the pinned state registers. An opcode
//!   whose fast variant cannot complete has its generic variant in the table instead.
//! - `STEPPING`: the same bodies, but after every instruction the handler publishes
//!   `th.pc`/`th.base` and leaves the driver with [`STEP_EXIT`]; [`execute`] rebuilds `KBASE`
//!   from the frame's function and re-enters. Used by `--step-reenter` (§2.10 item 2).
//! - `COUNTING` (`--cache-stats`): every entry counts the executed opcode byte, then
//!   `become`s the `THREADED` handler, which continues through the counting table.
//! - `STRESS` (`--deopt-stress`): the quickened bytes' entries flip the thread's seeded coin
//!   and run either the quickened handler or its canonical opcode's handler (same operands),
//!   so every quickened instruction's canonical fallback is exercised mid-stream.
//! - `RECORDING` (`--record`, installed while one hot loop is recorded): every entry logs
//!   the instruction ([`crate::record::before`]), runs its generic variant, logs the outcome
//!   ([`crate::record::after`]), settles and continues through `dispatch`. When the recording
//!   ends the thread's table is restored and the entry re-dispatches the instruction.
//! - `TRACING` (while `sys.settrace` & co. are active): every entry publishes the
//!   instruction and leaves with [`STEP_EXIT`] without running it; [`execute`] calls
//!   `trace::before_instruction` and runs that one instruction through its `STEPPING`
//!   handler.
//! - [`run_match`]: the `loop { match }` driver, instantiated for the step-reenter exit and for
//!   the plain, counting, stress and record modes ([`PLAIN`], [`COUNT`], [`DEOPT`],
//!   [`RECORD`]). The thread names the instantiation it wants ([`match_key`]); a running
//!   instance re-checks it after every out-of-line step (the only places Rust code that can
//!   change it runs) and leaves with [`STEP_EXIT`] when it changed. It runs the fast
//!   variants too; a bail re-runs the instruction through [`run_generic`] (one out-of-line
//!   function per generic body), and the unwinder and polls run out of line on a spill copy
//!   of the state, so the loop's own `St` never has its address taken and stays in registers.
//!   Opcodes whose fast variant always bails ([`GENERIC_FIRST`]: native calls, allocation,
//!   canonical attribute forms) skip it and call their generic body directly on a spill copy.
//!
//! **Exit protocol.** A body returns `Ctl::Next` (continue at `st.pc`; calls and returns
//! have updated `st.base`/`st.kbase`/`st.pc`), `Ctl::Raise` (an exception is pending) or
//! `Ctl::Exit(word)` (leave the driver with `word`). Both drivers pass `Ctl::Raise` to the
//! unwinder (`crate::unwind::unwind`), which returns `Ctl::Next` when a handler in this or an
//! outer frame of the same driver takes over, `Ctl::Exit(ERR)` when the exception leaves an
//! `ENTRY` frame (or a `GEN` frame resumed from Rust), or `Ctl::Raise` again when unwinding
//! replaced the pending exception, in which case it runs again. `Ctl::Exit` words are a
//! returned value's bits, `ERR`, or [`STEP_EXIT`].
//!
//! **Entering.** Rust code enters a driver only through [`crate::frame::run_nested`] (for an
//! `ENTRY` or `GEN` frame it pushed), which calls [`execute`].
//!
//! **Wide operands.** Both widening prefixes call [`run_wide`], which decodes the operands
//! and runs the core opcode's body with [`WideOps`] operands: the same bodies, instantiated
//! for wide operands in this one cold function.
//!
//! **Native JIT anchors** ([`crate::jit_api`]). The anchor bytes `JLOOP`/`JENTER` a compiled
//! trace patches over its start instruction have entries of their own: `anchor` with
//! `ANCHOR_ENTER` in `THREADED` (and so in `COUNTING`, which forwards to it), with
//! `ANCHOR_STRESS` in `STRESS` (enters unless the `--deopt-stress` coin says no), with
//! `ANCHOR_SAVED` in `STEPPING` and `RECORDING` (never enters; runs the instruction the
//! anchor replaced). `TRACING` keeps its `traced` entry, and `trace_step` runs the anchor
//! through `STEPPING`. In the `match` driver the bytes reach [`reserved`], which bails to the
//! generic variant and then decides from the thread's `run_match` key the same way. Entering
//! calls the engine out of line (`anchor_step`); the handlers of all other bytes are
//! unchanged, so a thread without an engine pays nothing.
#![allow(
    clippy::needless_pass_by_ref_mut,
    reason = "handler bodies share one signature whether or not they move control"
)]

use core::hint::{cold_path, likely};

#[cfg(not(target_family = "wasm"))]
use abi::Entry;
use abi::{Ctl, Ins, Op, St, Thread, Value, Wide, for_each_op};

use crate::code;
use crate::cpu_profile::{self, Charge};
use crate::frame::kbase_of;
use crate::hot;
#[cfg(not(target_family = "wasm"))]
use crate::jit_api::{
    self, BaselineEntry, EXIT_CONTINUE, EXIT_RAISE, JBASE, JENTER, JLOOP, JSTITCH, NOT_ENTERED, RESTART,
};
use crate::operand::{Fast, Narrow, Operands, WideOps};
use crate::ops;
use crate::record;
#[cfg(not(target_family = "wasm"))]
use crate::slow::generic;
use crate::slow::{BAIL, POLL_AFTER, invalid_opcode, slow};
use crate::state::{Driver, VmThread};
use crate::trace::{self, Step};
use crate::unwind::unwind;

/// Exit word of a step-reenter handler: "re-enter at `th.pc` in the frame at `th.base`".
/// No `Value` has these bits (tag 15 is reserved).
pub const STEP_EXIT: u64 = u64::MAX;

/// Exit word of a quick-run handler ([`QUICK_RUN`]) at its stop word.
///
/// The run reached its stop word in the same
/// frame with the baseline tier still allowed; nothing is published (the tier's code goes on
/// at the stop and publishes before anything that can collect). No `Value` has these bits.
#[cfg(not(target_family = "wasm"))]
pub const RUN_STOP: u64 = u64::MAX - 6;

/// `run_match` mode: plain dispatch.
pub const PLAIN: u8 = 0;
/// `run_match` mode: count executions per opcode byte (`--cache-stats`).
pub const COUNT: u8 = 1;
/// `run_match` mode: run quickened bytes' canonical opcodes at random (`--deopt-stress`).
pub const DEOPT: u8 = 2;
/// `run_match` mode: record every instruction (`--record`, one hot loop).
pub const RECORD: u8 = 3;

/// The key of a `run_match` instantiation: the mode, plus 16 for the step-reenter exit.
pub const fn match_key(step: bool, mode: u8) -> u8 {
    mode | ((step as u8) << 4)
}

/// Keys of the instantiations [`execute`] selects.
const KEY_PLAIN: u8 = match_key(false, PLAIN);
/// See [`KEY_PLAIN`].
const KEY_COUNT: u8 = match_key(false, COUNT);
/// See [`KEY_PLAIN`].
const KEY_DEOPT: u8 = match_key(false, DEOPT);
/// See [`KEY_PLAIN`].
const KEY_RECORD: u8 = match_key(false, RECORD);
/// See [`KEY_PLAIN`].
const KEY_STEP_DEOPT: u8 = match_key(true, DEOPT);
/// See [`KEY_PLAIN`].
const KEY_STEP_RECORD: u8 = match_key(true, RECORD);

/// Opcodes whose fast variant (D8) always bails: their first step calls out (a native call,
/// an allocation, a `generic!` before anything else). The `match` driver runs their generic
/// variant directly on a spill copy, without the fast attempt, the bail's rebuild of the
/// start state (`KBASE` from the frame) and [`run_generic`]'s second dispatch. The threaded
/// driver keeps their fast handlers, where a bail is a single tail call with the entry state;
/// only the opcodes whose fast variant has no path that completes enter their generic handler
/// directly ([`THREADED`]).
const GENERIC_FIRST: [bool; 256] = {
    let ops = [
        // Native calls and calls that always go through the binder or a slow path.
        Op::CALL_NATIVE,
        Op::CALL_KW,
        Op::CALL_EX,
        Op::CALL_BUILTIN_TYPE,
        // Canonical attribute forms (`generic!` first; their quickened forms stay fast).
        Op::LOAD_ATTR,
        Op::STORE_ATTR,
        Op::LOAD_METHOD,
        Op::JS_SET_PROP,
        Op::LOAD_SUPER_ATTR,
        Op::LOAD_SUPER_METHOD,
        // Native getters and native iterators' `__next__`.
        Op::LOAD_ATTR_GETSET,
        Op::ITER_NEXT_NATIVE,
        // Allocation and container mutation.
        Op::BUILD_LIST,
        Op::BUILD_TUPLE,
        Op::BUILD_SET,
        Op::BUILD_DICT,
        Op::BUILD_SLICE,
        Op::MAKE_FUNCTION,
        Op::GET_ITER,
        Op::LIST_EXTEND,
        Op::SET_ADD,
        Op::SET_UPDATE,
        Op::DICT_SET,
        Op::DICT_UPDATE,
        Op::SET_ITEM,
        Op::DEL_ITEM,
    ];
    let mut table = [false; 256];
    let mut index = 0;
    while index < ops.len() {
        table[ops[index] as usize] = true;
        index += 1;
    }
    table
};

/// True for the bytes of quickened forms.
const fn is_quickened(byte: u8) -> bool {
    match Op::from_u8(byte) {
        Some(op) => op.canonical() as u8 != byte,
        None => false,
    }
}

/// Adds one execution of `byte` to the `--cache-stats` counters.
///
/// # Safety
/// `th` is a live `VmThread`'s thread.
#[inline(always)]
unsafe fn count_execution(th: *mut Thread, byte: u8) {
    // SAFETY: caller contract.
    if let Some(stats) = unsafe { VmThread::from_thread(th) }.cache_stats_mut() {
        stats.executions[usize::from(byte)] += 1;
    }
}

/// The byte to run under `--deopt-stress`: a quickened byte's canonical opcode on a heads
/// of the thread's coin, else the byte itself.
///
/// # Safety
/// `th` is a live `VmThread`'s thread.
#[inline(always)]
unsafe fn stress_byte(th: *mut Thread, byte: u8) -> u8 {
    // SAFETY: caller contract.
    if is_quickened(byte) && unsafe { VmThread::from_thread(th) }.deopt_coin() {
        Op::from_u8(byte).map_or(byte, |op| op.canonical() as u8)
    } else {
        byte
    }
}

/// The [`COUNTING`] entry of every byte.
#[cfg(not(target_family = "wasm"))]
unsafe extern "rust-preserve-none" fn counting(
    pc: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    dispatch: *const Entry,
    th: *mut Thread,
    ins: Ins,
) -> u64 {
    let byte = ins.op_byte();
    // SAFETY: drivers pass the running thread.
    unsafe { count_execution(th, byte) };
    // SAFETY: the threaded handler takes the same state; it continues through `dispatch`.
    unsafe { become (THREADED[usize::from(byte)].0)(pc, base, kbase, dispatch, th, ins) }
}

/// The [`STRESS`] entry of the quickened bytes.
#[cfg(not(target_family = "wasm"))]
unsafe extern "rust-preserve-none" fn stressed(
    pc: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    dispatch: *const Entry,
    th: *mut Thread,
    ins: Ins,
) -> u64 {
    // SAFETY: drivers pass the running thread.
    let byte = unsafe { stress_byte(th, ins.op_byte()) };
    // SAFETY: a quickened form and its canonical opcode share operands and X words, so the
    // canonical handler runs the same instruction; it continues through `dispatch`.
    unsafe { become (THREADED[usize::from(byte)].0)(pc, base, kbase, dispatch, th, ins) }
}

/// The entry of `byte` in the thread's table while its CPU sampler runs (D6): a frame change
/// ([`cpu_profile::frame_change`], and the entry anchor, which stands for `ENTER`) takes the
/// requested sample first; `None` leaves the byte's entry alone.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn profiled_entry(byte: u8) -> Option<Entry> {
    let charge = if byte == JENTER {
        Charge::Caller
    } else {
        cpu_profile::frame_change(Op::from_u8(byte)?)?
    };
    Some(match charge {
        Charge::Caller => Entry(profiled::<true>),
        Charge::Running => Entry(profiled::<false>),
    })
}

/// A [`profiled_entry`]: takes the sample the timer asked for before the instruction runs,
/// charging the caller of the frame being entered (`ENTERED`) or the frame that is leaving
/// or switching away, then runs the instruction through the table the hooks cover.
#[cfg(not(target_family = "wasm"))]
unsafe extern "rust-preserve-none" fn profiled<const ENTERED: bool>(
    pc: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    dispatch: *const Entry,
    th: *mut Thread,
    ins: Ins,
) -> u64 {
    // SAFETY: drivers pass the running thread, and `pc` is past the first word of an
    // instruction that has not started: its frame (built by the call for `ENTER`) and the
    // callers are complete.
    unsafe {
        if (*th).pending_poll() & Thread::POLL_CPU_PROFILE != 0 {
            cold_path();
            let charge = if ENTERED { Charge::Caller } else { Charge::Running };
            cpu_profile::sample_requested(th, base, pc.sub(1), charge);
        }
        let entry = (*VmThread::from_thread_ptr(th)).unprofiled[usize::from(ins.op_byte())];
        become (entry.0)(pc, base, kbase, dispatch, th, ins)
    }
}

/// [`anchor`] mode: enter the trace (the `THREADED` and `COUNTING` tables, the `match`
/// driver's plain and counting modes).
#[cfg(not(target_family = "wasm"))]
pub const ANCHOR_ENTER: u8 = 0;
/// [`anchor`] mode: enter the trace unless the `--deopt-stress` coin says no (the `STRESS`
/// table, the `match` driver's stress mode).
#[cfg(not(target_family = "wasm"))]
pub const ANCHOR_STRESS: u8 = 1;
/// [`anchor`] mode: never enter; run the instruction the anchor replaced (the `STEPPING` and
/// `RECORDING` tables, the `match` driver's step and record modes).
#[cfg(not(target_family = "wasm"))]
pub const ANCHOR_SAVED: u8 = 2;

/// What an anchor byte does next ([`anchor_step`]).
#[cfg(not(target_family = "wasm"))]
enum Anchor {
    /// Run the instruction the anchor replaced: its opcode byte.
    Run(u8),
    /// A trace ran and left at the boundary published in `(th.pc, th.base)`.
    Resume,
    /// An exception is pending, raised at the published `th.pc` in the frame at `th.base`.
    Raise,
    /// Leave the driver with this exit word.
    Exit(u64),
    /// A recording started at the anchor: run the anchor again through the thread's current
    /// table.
    Restart,
}

/// The out-of-line part of an anchor byte: the saved byte from the thread's JIT engine,
/// then, when `mode` allows and the engine accepts, the trace through
/// [`jit_api::JitEngine::enter`]. An anchor without an engine or saved byte (only corrupt
/// state gets there) raises `SystemError` like any reserved byte.
///
/// # Safety
/// `th` is the running thread; `start` is the anchor instruction's first word in the frame at
/// `base`, at an instruction boundary.
#[cfg(not(target_family = "wasm"))]
#[cold]
#[inline(never)]
unsafe fn anchor_step(th: *mut Thread, start: *const Ins, base: *mut Value, mode: u8) -> Anchor {
    // SAFETY: caller contract.
    unsafe {
        let saved = jit_api::engine(th).and_then(|engine| engine.saved_byte(start));
        let Some(saved) = saved else {
            // The anchor went away after this instruction was fetched (a recording that
            // ended at it disarmed or retired it): the word holds its instruction again.
            let byte = start.read().op_byte();
            if !jit_api::is_anchor(byte) {
                return Anchor::Run(byte);
            }
            (*th).pc = start;
            (*th).base = base;
            let _ = invalid_opcode(th, u32::from(byte));
            return Anchor::Raise;
        };
        let enter = match mode {
            ANCHOR_ENTER => true,
            ANCHOR_STRESS => !VmThread::from_thread(th).deopt_coin(),
            _ => false,
        };
        if !enter {
            return Anchor::Run(saved);
        }
        let Some(engine) = jit_api::engine(th) else {
            return Anchor::Run(saved);
        };
        (*th).pc = start;
        (*th).base = base;
        match engine.enter(th, start, base) {
            NOT_ENTERED => Anchor::Run(saved),
            word => entered(word),
        }
    }
}

/// What an anchor does after its trace ran and returned the exit word `word` (not
/// [`NOT_ENTERED`]).
#[cfg(not(target_family = "wasm"))]
#[inline(always)]
const fn entered(word: u64) -> Anchor {
    match word {
        EXIT_CONTINUE => Anchor::Resume,
        EXIT_RAISE => Anchor::Raise,
        RESTART => Anchor::Restart,
        word => Anchor::Exit(word),
    }
}

/// An anchor byte's step: the trace through its fast-entry slot when `mode` enters and the
/// slot allows ([`jit_api::fast_enter`]), else [`anchor_step`].
///
/// # Safety
/// As [`anchor_step`], with `kbase` the frame's KBASE.
#[cfg(not(target_family = "wasm"))]
#[inline(always)]
unsafe fn anchor_enter(
    th: *mut Thread,
    start: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    mode: u8,
) -> Anchor {
    // SAFETY: caller contract.
    unsafe {
        if mode == ANCHOR_ENTER
            && let Some(word) = jit_api::fast_enter(th, start, base, kbase)
        {
            return entered(word);
        }
        anchor_step(th, start, base, mode)
    }
}

/// `ins` with its opcode byte replaced by `byte` (operands unchanged).
#[cfg(not(target_family = "wasm"))]
#[inline(always)]
const fn with_byte(ins: Ins, byte: u8) -> Ins {
    Ins::from_bits((ins.bits() & !0xff) | byte as u32)
}

/// The threaded entry of an anchor byte in mode `MODE` ([`ANCHOR_ENTER`], [`ANCHOR_STRESS`],
/// [`ANCHOR_SAVED`]): runs the saved instruction through `dispatch`, or the trace, after which
/// it continues at the boundary the trace published (a raise unwinds from there).
#[cfg(not(target_family = "wasm"))]
unsafe extern "rust-preserve-none" fn anchor<const MODE: u8>(
    pc: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    dispatch: *const Entry,
    th: *mut Thread,
    ins: Ins,
) -> u64 {
    // SAFETY: drivers pass the running thread and the state just past the anchor's core
    // word; after a trace, the published boundary is an instruction start of the published
    // frame's code; `dispatch` has an entry for every byte.
    unsafe {
        let start = pc.wrapping_sub(1);
        if MODE == ANCHOR_ENTER {
            // The fast entry (docs/contracts/jit.md §10.7): a claimed slot with a direct entry
            // gets this handler's own arguments, the slot in place of `pc`; the trace's exits
            // continue in `jit_resume`.
            let slot = jit_api::claim(th, start, base, kbase);
            if !slot.is_null() {
                if let Some(direct) = (*slot).direct {
                    become direct(slot.cast(), base, kbase, dispatch, th, ins)
                }
                let word = jit_api::run_claimed(th, &*slot, base, kbase);
                become jit_resume(
                    core::ptr::with_exposed_provenance(word as usize),
                    base,
                    kbase,
                    dispatch,
                    th,
                    ins,
                )
            }
        }
        let action = anchor_step(th, start, base, MODE);
        let action = if matches!(action, Anchor::Resume) { trace_exit_floor(th).unwrap_or(action) } else { action };
        match action {
            Anchor::Run(saved) => {
                let ins = with_byte(ins, saved);
                become ((*dispatch.add(usize::from(saved))).0)(pc, base, kbase, dispatch, th, ins)
            }
            // Continue at the published boundary without leaving the driver: `dispatch` is
            // the thread's table, switched in place if the trace ran Python that changed it.
            Anchor::Resume => {
                let (pc, base) = ((*th).pc, (*th).base);
                let ins = pc.read();
                become ((*dispatch.add(usize::from(ins.op_byte()))).0)(
                    pc.add(1),
                    base,
                    kbase_of(base),
                    dispatch,
                    th,
                    ins,
                )
            }
            Anchor::Raise => {
                let (pc, base) = ((*th).pc, (*th).base);
                let kbase = kbase_of(base);
                become raised(pc.add(1), base, kbase, dispatch, th, pc.read())
            }
            Anchor::Exit(word) => word,
            // `dispatch` is the thread's table, rewritten in place to the recording one.
            Anchor::Restart => {
                become ((*dispatch.add(usize::from(ins.op_byte()))).0)(
                    pc, base, kbase, dispatch, th, ins,
                )
            }
        }
    }
}

/// Whether this thread's anchors enter their traces now: the plain threaded table, with no
/// recording, tracing, stepping or stress state installed.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn enters_traces(vm: &VmThread) -> bool {
    vm.match_key() == KEY_PLAIN
        && matches!(vm.config().driver, Driver::Threaded)
        // SAFETY: the thread's table has an entry for every byte.
        && core::ptr::fn_addr_eq(
            unsafe { (*vm.dispatch_table().add(usize::from(JSTITCH))).0 },
            THREADED[usize::from(JSTITCH)].0,
        )
}

/// Offer a restored non-anchor PC to its compiled baseline body. A recording or an
/// instrumented dispatch mode must execute the original instruction instead.
#[cfg(not(target_family = "wasm"))]
#[inline]
unsafe fn trace_exit_floor(th: *mut Thread) -> Option<Anchor> {
    let vm = unsafe { VmThread::from_thread_ref(th) };
    if !vm.baseline_allowed || vm.match_key() != KEY_PLAIN || !vm.config().jit
        || matches!(vm.config().baseline, crate::state::Baseline::Off)
        || vm.rt.th.pending_poll() & Thread::POLL_CPU_PROFILE != 0
        || jit_api::is_anchor(unsafe { vm.rt.th.pc.read() }.op_byte()) {
        return None;
    }
    let base = vm.rt.th.base;
    let code = unsafe { crate::code::running_code_at(kbase_of(base)) };
    if code.baseline().is_null() { return None; }
    let word = unsafe { jit_api::engine(th)?.resume_baseline(th, BaselineEntry::TraceExit)? };
    Some(entered(word))
}

/// Continues the threaded driver after a trace entered from an anchor: `word` (carried in the
/// `pc` argument) is the trace's exit word.
///
/// [`EXIT_CONTINUE`] dispatches the instruction at the published `th.pc` in the frame at
/// `th.base`, [`EXIT_RAISE`] unwinds from there, any other word leaves the driver. The direct
/// entry's resume stub (`jit::entry`) jumps here with the driver's return address in place,
/// so `dispatch` and `th` are the anchor's.
///
/// # Safety
/// `th` is the running thread whose trace just left with `word`; `dispatch` is its table.
#[cfg(not(target_family = "wasm"))]
pub unsafe extern "rust-preserve-none" fn jit_resume(
    word: *const Ins,
    _base: *mut Value,
    _kbase: *const Value,
    dispatch: *const Entry,
    th: *mut Thread,
    _ins: Ins,
) -> u64 {
    // SAFETY: caller contract: after `EXIT_CONTINUE`/`EXIT_RAISE` the published boundary is
    // an instruction start of the published frame's code.
    unsafe {
        let action = entered(word.addr() as u64);
        let action = if matches!(action, Anchor::Resume) { trace_exit_floor(th).unwrap_or(action) } else { action };
        match action {
            Anchor::Resume => {
                let (pc, base) = ((*th).pc, (*th).base);
                let ins = pc.read();
                become ((*dispatch.add(usize::from(ins.op_byte()))).0)(
                    pc.add(1),
                    base,
                    kbase_of(base),
                    dispatch,
                    th,
                    ins,
                )
            }
            Anchor::Raise => {
                let (pc, base) = ((*th).pc, (*th).base);
                let kbase = kbase_of(base);
                become raised(pc.add(1), base, kbase, dispatch, th, pc.read())
            }
            Anchor::Exit(word) => word,
            // A trace never returns these words.
            Anchor::Run(_) | Anchor::Restart => word.addr() as u64,
        }
    }
}

/// The recording table's entry of an anchor byte: the recorder sees the anchor, then it runs.
///
/// At an anchor with a trace the recorder closes the recording at its own header, links to
/// it, or aborts; the anchor then runs as the dispatch state now says (entering its trace
/// when the recording ended, its saved instruction unrecorded while it goes on). An armed
/// stitch anchor (no trace yet, docs/contracts/jit.md §15) is recorded like any instruction:
/// its saved instruction's generic variant, then the recorder's outcome step.
#[cfg(not(target_family = "wasm"))]
unsafe extern "rust-preserve-none" fn recording_anchor(
    pc: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    dispatch: *const Entry,
    th: *mut Thread,
    ins: Ins,
) -> u64 {
    let mut st = St {
        pc,
        base,
        kbase,
        th,
        ins,
    };
    // SAFETY: drivers pass the running thread and the state just past the anchor's core
    // word; after the recorder's step `dispatch` holds the thread's current table.
    unsafe {
        if record::before(&st)
            && let Some(saved) =
                jit_api::engine(th).and_then(|engine| engine.saved_byte(pc.wrapping_sub(1)))
        {
            st.ins = with_byte(ins, saved);
            let o = Narrow::of(&st);
            let ctl = record::enter_recorded_method(&mut st, o).unwrap_or_else(|| generic_by_byte(&mut st, saved));
            record::after(&st, ctl);
            if let Ctl::Exit(word) = settle(&mut st, ctl) {
                return word;
            }
            if VmThread::from_thread(st.th).config().step_reenter {
                (*st.th).pc = st.pc;
                (*st.th).base = st.base;
                return STEP_EXIT;
            }
            let next = st.fetch();
            become ((*dispatch.add(usize::from(next.op_byte()))).0)(
                st.pc, st.base, st.kbase, dispatch, st.th, next,
            )
        }
        if record::recording(&st) {
            become anchor::<ANCHOR_SAVED>(pc, base, kbase, dispatch, th, ins)
        }
        become ((*dispatch.add(usize::from(ins.op_byte()))).0)(pc, base, kbase, dispatch, th, ins)
    }
}

/// The `match` driver's (and every generic variant's) body for an anchor byte: the mode
/// from the thread's `run_match` key, then as [`anchor`].
///
/// # Safety
/// Handler-body contract, with `st.ins` an anchor byte.
#[cfg(not(target_family = "wasm"))]
unsafe fn anchor_body(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler bodies receive the running thread.
    let vm = unsafe { VmThread::from_thread(st.th) };
    let key = vm.match_key();
    let mode = if key >= match_key(true, PLAIN) || key == KEY_RECORD || vm.local.jit_stepping {
        ANCHOR_SAVED
    } else if key == KEY_DEOPT {
        ANCHOR_STRESS
    } else {
        ANCHOR_ENTER
    };
    // SAFETY: handler-body contract.
    unsafe {
        let action = anchor_enter(st.th, o.start(), st.base, st.kbase, mode);
        let action = if matches!(action, Anchor::Resume) { trace_exit_floor(st.th).unwrap_or(action) } else { action };
        match action {
            Anchor::Run(saved) => {
                st.ins = with_byte(st.ins, saved);
                generic_by_byte(st, saved)
            }
            // The `match` driver's `recheck` leaves the instance if the key changed.
            Anchor::Resume => {
                st.base = (*st.th).base;
                st.kbase = kbase_of(st.base);
                st.pc = (*st.th).pc;
                Ctl::Next
            }
            Anchor::Raise => {
                st.base = (*st.th).base;
                st.kbase = kbase_of(st.base);
                st.pc = (*st.th).pc.add(1);
                Ctl::Raise
            }
            Anchor::Exit(word) => Ctl::Exit(word),
            // Fetch the anchor again: the `match` driver's `recheck` switches to the recording
            // instance first.
            Anchor::Restart => {
                st.pc = o.start();
                Ctl::Next
            }
        }
    }
}

/// Runs the unwinder until control settles: `Next` or `Exit`.
///
/// # Safety
/// `st` is a running handler's state.
#[inline(always)]
unsafe fn settle(st: &mut St, ctl: Ctl) -> Ctl {
    if ctl == Ctl::Raise {
        // SAFETY: caller contract.
        return unsafe { unwind_raised(st) };
    }
    ctl
}

/// [`settle`]'s raise, out of the handlers' hot code: unwinds until `ctl` is no raise.
///
/// # Safety
/// As [`settle`], with the pending exception on `st.th`.
#[cold]
#[inline(never)]
unsafe fn unwind_raised(st: &mut St) -> Ctl {
    let mut ctl = Ctl::Raise;
    while ctl == Ctl::Raise {
        // SAFETY: caller contract.
        ctl = unsafe { unwind(st) };
    }
    ctl
}

/// The body of every byte without an opcode, and of a nested widening prefix. On native
/// targets, a JIT anchor byte runs `anchor_body`. An entry that has not run yet
/// ([`code::LAZY_ENTRY`] at word 0 of its execution copy) is materialised
/// ([`code::materialise`]) and runs from its restored `ENTER`. Anything else raises
/// `SystemError` (the verifier rejects it, so only corrupt code gets here). The fast variant
/// bails first (D8), so every dispatch table reaches these through the generic variant,
/// before any effect of the instruction.
///
/// # Safety
/// `st` is a running handler's state.
pub unsafe fn reserved(st: &mut St, o: impl Operands) -> Ctl {
    let byte = st.ins.op_byte();
    #[cfg(not(target_family = "wasm"))]
    if jit_api::is_anchor(byte) {
        generic!(st, o);
        // SAFETY: handler-body contract; the byte is an anchor.
        return unsafe { anchor_body(st, o) };
    }
    // SAFETY: handler bodies run with the running frame's `KBASE`.
    if byte == code::LAZY_ENTRY && o.start() == unsafe { code::running_code(st) }.at(0) {
        let _ = slow!(st, o, code::materialise_entry(st.th));
        st.pc = o.start();
        return Ctl::Next;
    }
    let _ = slow!(st, o, invalid_opcode(st.th, u32::from(byte)));
    Ctl::Raise
}

/// Finish staging a cached JS method call. The load has *already* produced the real
/// callable and receiver. Only the plain threaded fast handler comes here, never a JIT
/// single-step or baseline run. Even there a counting/stress trampoline or a custom
/// dispatch table may have entered it: check every entry we would bypass.
///
/// # Safety
/// `next` was just fetched after the verified narrow load; `span` is its site's canonical
/// span, and `dispatch` points to the active 256-entry table.
#[cfg(not(target_family = "wasm"))]
#[inline(always)]
unsafe fn stage_cached_method_call(st: &mut St, next: &mut Ins, dispatch: *const Entry, span: u8) -> bool {
    if span == 0 {
        return false;
    }
    // `next` is already fetched, as it would be for ordinary threaded dispatch.
    let call_pc = st.pc.wrapping_sub(1).wrapping_add(usize::from(span) - 1);
    // SAFETY: the site's span proves call_pc lies in the execution copy.
    let byte = unsafe { (*call_pc).op_byte() };
    if byte != Op::CALL_METHOD_NATIVE as u8
        && byte != Op::CALL_METHOD_LEAF as u8
        && byte != Op::CALL_METHOD_PY_EXACT as u8
    {
        return false; // Cold, de-specialised, or a trace anchor.
    }
    // SAFETY: dispatch and THREADED contain every byte's entry.
    let entry = usize::from(byte);
    if !core::ptr::fn_addr_eq(unsafe { (*dispatch.add(entry)).0 }, THREADED[entry].0) {
        return false;
    }
    while st.pc.wrapping_sub(1) != call_pc {
        let Some(arg) = ops::js::MethodArg::decode(*next) else {
            return false; // An anchor on an argument: resume *at* it.
        };
        let byte = usize::from(next.op_byte());
        // SAFETY: both tables have an entry for byte. The staging instructions cannot
        // change the table or patch a subsequent instruction.
        if !core::ptr::fn_addr_eq(unsafe { (*dispatch.add(byte)).0 }, THREADED[byte].0) {
            return false;
        }
        // SAFETY: the live instruction is a verified non-raising argument load. Preserve
        // its real stack write, including reads of a preceding argument, before advancing.
        unsafe {
            arg.stage(st, next.a());
            *next = st.fetch();
        }
    }
    true
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn cached_method_stages_only_until_the_first_observed_boundary() {
    let words = [
        Ins::abc(Op::JS_LOAD_METHOD, 4, 0, 0),
        Ins::ad(Op::MOVE, 7, 1),
        Ins::ad(Op::LOAD_CONST, 8, 0),
        Ins::abc(Op::CALL_METHOD, 0, 6, 2),
        Ins::x(0),
    ];
    let span = ops::js::method_call_span(&words);
    assert_eq!(span, 3);
    let constants = [Value::TRUE];
    let try_tail = |form: Op, anchor: Option<usize>, hook: Option<Op>| {
        let mut exec = words;
        exec[3] = with_byte(exec[3], form as u8);
        if let Some(i) = anchor {
            exec[i] = with_byte(exec[i], JLOOP);
        }
        let mut table = THREADED;
        if let Some(op) = hook {
            table[op as usize] = COUNTING[op as usize];
        }
        let mut regs = [Value::NONE; 9];
        regs[1] = Value::FALSE;
        let mut next = exec[1];
        let mut st = St {
            pc: exec.as_ptr().wrapping_add(2),
            base: regs.as_mut_ptr(),
            kbase: constants.as_ptr(),
            th: core::ptr::null_mut(), // The staging instructions cannot touch the thread.
            ins: exec[0],
        };
        // SAFETY: fully backed call window and constant pool, same word layout as the
        // span's canonical tail. Only the two verified pure loads may execute here.
        let ready = unsafe { stage_cached_method_call(&mut st, &mut next, table.as_ptr(), span) };
        (ready, next.op_byte(), regs[7], regs[8])
    };
    for form in [Op::CALL_METHOD_NATIVE, Op::CALL_METHOD_LEAF, Op::CALL_METHOD_PY_EXACT] {
        assert_eq!(try_tail(form, None, None), (true, form as u8, Value::FALSE, Value::TRUE));
        assert_eq!(try_tail(form, Some(2), None), (false, JLOOP, Value::FALSE, Value::NONE));
        assert_eq!(try_tail(form, None, Some(Op::LOAD_CONST)),
            (false, Op::LOAD_CONST as u8, Value::FALSE, Value::NONE));
        for rejected in [try_tail(form, Some(3), None), try_tail(form, None, Some(form))] {
            assert_eq!(rejected, (false, Op::MOVE as u8, Value::NONE, Value::NONE));
        }
    }
}

// Fuse only ordinary successors: an instrumented or replaced dispatch entry must
// still see its instruction, even if a trampoline entered our fast handler.
#[cfg(not(target_family = "wasm"))]
macro_rules! fuse_threaded_successor {
    (ENTER, $st:ident, $next:ident, $dispatch:ident) => {
        // A non-resumable sloppy function binds its receiver in slot zero right after
        // ENTER. An object needs no write; avoid dispatching its separate binding op.
        const BIND_THIS: u32 = Ins::abc(
            Op::JS_UNARY, 0, 0, compiler::opflags::JS_UNARY_SLOPPY_THIS as u8,
        ).bits();
        if $next.bits() == BIND_THIS
            && core::ptr::fn_addr_eq((*$dispatch.add(Op::JS_UNARY as usize)).0,
                threaded::JS_UNARY as abi::Handler)
            && ops::js::keep_sloppy_this($st.r(0))
        {
            $next = $st.fetch();
        }
    };
    (JS_LOAD_METHOD_CACHED, $st:ident, $next:ident, $dispatch:ident) => {
        // The verifier makes the narrow load's attr site unique: its nonzero span ends
        // at a call in this same immutable word layout.
        let span = (*code::attr_site(&$st, $st.ins.c())).method_call_span;
        if stage_cached_method_call(&mut $st, &mut $next, $dispatch, span) {
            // Direct transfers into the existing guarded call bodies. They see the real
            // call PC, X word and rooted window. A call guard miss bails at the call,
            // never at the method load, and ENTER/return/raise still use normal dispatch.
            if $next.op_byte() == Op::CALL_METHOD_LEAF as u8 {
                become threaded::CALL_METHOD_LEAF($st.pc, $st.base, $st.kbase, $dispatch, $st.th, $next)
            }
            if $next.op_byte() == Op::CALL_METHOD_NATIVE as u8 {
                become threaded::CALL_METHOD_NATIVE($st.pc, $st.base, $st.kbase, $dispatch, $st.th, $next)
            }
            become threaded::CALL_METHOD_PY_EXACT($st.pc, $st.base, $st.kbase, $dispatch, $st.th, $next)
        }
    };
    (@emit $cmp:ident, $st:ident, $next:ident, $dispatch:ident) => {
        if $next.op_byte() == Op::$cmp as u8
            && core::ptr::fn_addr_eq((*$dispatch.add(Op::$cmp as usize)).0,
                threaded::$cmp as abi::Handler)
        {
            $st.ins = $next;
            let cmp_pc = $st.pc;
            let operand = Fast::of(&$st);
            match ops::$cmp(&mut $st, operand) {
                Ctl::Next => $next = $st.fetch(),
                Ctl::Exit(BAIL) => become generic::$cmp(cmp_pc, $st.base, $st.kbase,
                    $dispatch, $st.th, $st.ins),
                Ctl::Exit(POLL_AFTER) => become poll_then_next($st.pc, $st.base, $st.kbase,
                    $dispatch, $st.th, $st.ins),
                Ctl::Exit(word) => return word,
                Ctl::Raise => become raised($st.pc, $st.base, $st.kbase, $dispatch, $st.th, $st.ins),
            }
        }
    };
    // `JS_BR_CMP` after a JS operation: its hot body (two numbers) inline, anything else
    // continues in its warm handler, the full fast body.
    (@emit_js_br_cmp $st:ident, $next:ident, $dispatch:ident) => {
        if $next.op_byte() == Op::JS_BR_CMP as u8
            && core::ptr::fn_addr_eq((*$dispatch.add(Op::JS_BR_CMP as usize)).0,
                threaded::JS_BR_CMP as abi::Handler)
        {
            $st.ins = $next;
            let cmp_pc = $st.pc;
            let operand = Fast::of(&$st);
            match ops::js::hot::JS_BR_CMP(&mut $st, operand) {
                Ctl::Next => $next = $st.fetch(),
                Ctl::Exit(BAIL) => become warm::JS_BR_CMP(cmp_pc, $st.base, $st.kbase,
                    $dispatch, $st.th, $st.ins),
                Ctl::Exit(POLL_AFTER) => become poll_then_next($st.pc, $st.base, $st.kbase,
                    $dispatch, $st.th, $st.ins),
                Ctl::Exit(word) => return word,
                Ctl::Raise => become raised($st.pc, $st.base, $st.kbase, $dispatch, $st.th, $st.ins),
            }
        }
    };
    (JS_UNARY, $($arg:ident),+) => { fuse_threaded_successor!(@emit_js_br_cmp $($arg),+) };
    (@python $st:ident, $next:ident, $dispatch:ident) => {
        match $next.op_byte() {
            x if x == Op::BR_CMP_VK as u8 => { fuse_threaded_successor!(@emit BR_CMP_VK, $st, $next, $dispatch) }
            x if x == Op::BR_CMP_VV as u8 => { fuse_threaded_successor!(@emit BR_CMP_VV, $st, $next, $dispatch) }
            _ => {}
        }
    };
    (IADDVK_ONE, $($arg:ident),+) => { fuse_threaded_successor!(@python $($arg),+) };
    (ISUBVK_ONE, $($arg:ident),+) => { fuse_threaded_successor!(@python $($arg),+) };
    // Python runs `LOAD_CELL` hot too: its JS-only fusion is laid out off the hot path.
    (LOAD_CELL, $st:ident, $next:ident, $dispatch:ident) => {
        if $next.op_byte() == Op::JS_BR_CMP as u8 {
            ::core::hint::cold_path();
            fuse_threaded_successor!(@emit_js_br_cmp $st, $next, $dispatch)
        }
    };
    ($other:ident, $($arg:ident),+) => {};
}

/// Where a fast threaded handler's bail continues: the opcode's generic variant, except for
/// `CALL_METHOD_LEAF`. Its fast variant is only the site's call-free leaf, so that a leaf
/// hit sets up no frame; what the leaf declines is a `CALL_METHOD_NATIVE` on the same site,
/// whose fast handler takes over and bails to its own generic variant in turn.
#[cfg(not(target_family = "wasm"))]
macro_rules! bail_target {
    (CALL_METHOD_LEAF) => {
        CALL_METHOD_NATIVE
    };
    ($name:ident) => {
        generic::$name
    };
}

/// One fast threaded handler (D8): the body's fast variant, then `become` the next handler;
/// bails, raises and pending polls leave by tail call to their out-of-line continuations
/// (a bail to [`bail_target`]).
#[cfg(not(target_family = "wasm"))]
macro_rules! threaded_handler {
    // Out of line: `CALL_METHOD_LEAF`'s bail and the method-load fusion transfer to this
    // handler, and a copy inlined there would give those handlers its frame.
    (CALL_METHOD_NATIVE, $body:path) => {
        threaded_handler!(@def [#[inline(never)]] CALL_METHOD_NATIVE, $body, [bail_target!(CALL_METHOD_NATIVE)]);
    };
    // Hot handlers: only the numeric hot body (`ops::js`), which keeps them frameless; a bail
    // continues in the warm handler, the full fast body, whose own bail is the generic one.
    (JS_UNARY, $body:path) => {
        threaded_handler!(@def [] JS_UNARY, ops::js::hot::JS_UNARY, [warm::JS_UNARY]);
    };
    (JS_BINOP_K, $body:path) => {
        threaded_handler!(@def [] JS_BINOP_K, ops::js::hot::JS_BINOP_K, [warm::JS_BINOP_K]);
    };
    (JS_BR_CMP, $body:path) => {
        threaded_handler!(@def [] JS_BR_CMP, ops::js::hot::JS_BR_CMP, [warm::JS_BR_CMP]);
    };
    (JS_BINOP_NUMERIC, $body:path) => {
        threaded_handler!(@def [] JS_BINOP_NUMERIC, ops::js::hot::JS_BINOP_NUMERIC,
            [warm::JS_BINOP_NUMERIC]);
    };
    ($name:ident, $body:path) => {
        threaded_handler!(@def [] $name, $body, [bail_target!($name)]);
    };
    (@def [$(#[$attr:meta])*] $name:ident, $body:path, [$($bail:tt)+]) => {
        $(#[$attr])*
        pub unsafe extern "rust-preserve-none" fn $name(
            pc: *const Ins,
            base: *mut Value,
            kbase: *const Value,
            dispatch: *const Entry,
            th: *mut Thread,
            ins: Ins,
        ) -> u64 {
            let mut st = St {
                pc,
                base,
                kbase,
                th,
                ins,
            };
            let o = Fast::of(&st);
            // SAFETY: drivers enter with verified code and a live frame, every body leaves
            // `st` at an instruction boundary of verified code (or bails before any visible
            // effect), and `dispatch` has an entry for every opcode byte.
            unsafe {
                match $body(&mut st, o) {
                    Ctl::Next => {
                        #[allow(unused_mut)]
                        let mut next = st.fetch();
                        fuse_threaded_successor!($name, st, next, dispatch);
                        become ((*dispatch.add(usize::from(next.op_byte()))).0)(
                            st.pc, st.base, st.kbase, dispatch, st.th, next,
                        )
                    }
                    Ctl::Exit(BAIL) => become $($bail)+(pc, base, kbase, dispatch, th, ins),
                    Ctl::Exit(POLL_AFTER) => {
                        become poll_then_next(st.pc, st.base, st.kbase, dispatch, st.th, st.ins)
                    }
                    Ctl::Exit(word) => word,
                    Ctl::Raise => become raised(st.pc, st.base, st.kbase, dispatch, st.th, st.ins),
                }
            }
        }
    };
}

/// One generic threaded handler (D8): the body with generic operands, slow paths inline, the
/// unwinder in place, then `become` the next handler. Reached only from the fast handler's
/// bail, so it may have a stack frame.
#[cfg(not(target_family = "wasm"))]
macro_rules! generic_handler {
    // Its bail is `CALL_METHOD_NATIVE`'s fast handler ([`bail_target`]), which has this
    // body's generic variant behind it.
    (CALL_METHOD_LEAF, $body:path) => {};
    ($name:ident, $body:path) => {
        #[cold]
        pub unsafe extern "rust-preserve-none" fn $name(
            pc: *const Ins,
            base: *mut Value,
            kbase: *const Value,
            dispatch: *const Entry,
            th: *mut Thread,
            ins: Ins,
        ) -> u64 {
            let mut st = St {
                pc,
                base,
                kbase,
                th,
                ins,
            };
            let o = Narrow::of(&st);
            // SAFETY: as for the fast handlers.
            unsafe {
                let ctl = $body(&mut st, o);
                match settle(&mut st, ctl) {
                    // Leaving the driver: once per run, against every instruction's dispatch.
                    Ctl::Exit(word) => {
                        ::core::hint::cold_path();
                        word
                    }
                    _ => {
                        let next = st.fetch();
                        become ((*dispatch.add(usize::from(next.op_byte()))).0)(
                            st.pc, st.base, st.kbase, dispatch, st.th, next,
                        )
                    }
                }
            }
        }
    };
}

/// The continuation of a fast handler that left with `Ctl::Raise`: the unwinder, then the
/// next instruction (a handler in this driver) or the driver's exit word.
#[cfg(not(target_family = "wasm"))]
#[cold]
unsafe extern "rust-preserve-none" fn raised(
    pc: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    dispatch: *const Entry,
    th: *mut Thread,
    ins: Ins,
) -> u64 {
    let mut st = St {
        pc,
        base,
        kbase,
        th,
        ins,
    };
    // SAFETY: the exception is pending on the running thread, whose `pc`/`base` the raising
    // slow path published.
    unsafe {
        if let Ctl::Exit(word) = settle(&mut st, Ctl::Raise) {
            word
        } else {
            let next = st.fetch();
            become ((*dispatch.add(usize::from(next.op_byte()))).0)(
                st.pc, st.base, st.kbase, dispatch, st.th, next,
            )
        }
    }
}

/// The continuation of a fast handler that completed its instruction with a poll or a hot
/// counter trip pending (`slow::POLL_AFTER`; the instruction's `pc`/`base` are published):
/// [`hot::service`], the unwinder if it raised, then the next instruction (through the table
/// a trip may have just replaced).
#[cfg(not(target_family = "wasm"))]
#[cold]
unsafe extern "rust-preserve-none" fn poll_then_next(
    pc: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    dispatch: *const Entry,
    th: *mut Thread,
    ins: Ins,
) -> u64 {
    let mut st = St {
        pc,
        base,
        kbase,
        th,
        ins,
    };
    // SAFETY: `th` is the running thread with the completed instruction published, and
    // `st.pc` the next instruction of the published frame's code.
    unsafe {
        let ctl = if Value::from_bits(hot::service(th, st.pc)).is_err() {
            Ctl::Raise
        } else {
            Ctl::Next
        };
        if let Ctl::Exit(word) = settle(&mut st, ctl) {
            word
        } else {
            let next = st.fetch();
            become ((*dispatch.add(usize::from(next.op_byte()))).0)(
                st.pc, st.base, st.kbase, dispatch, st.th, next,
            )
        }
    }
}

/// The unwinder for the `match` driver, out of line. The loop passes a spill copy of its
/// state, never the state itself, so the loop's `St` never has its address taken and stays in
/// registers.
///
/// # Safety
/// As [`settle`].
#[cold]
#[inline(never)]
unsafe fn settle_spilled(spill: &mut St, ctl: Ctl) -> Ctl {
    // SAFETY: caller contract.
    unsafe { settle(spill, ctl) }
}

/// A completed instruction's pending poll or hot counter trip in the `match` driver
/// (`slow::POLL_AFTER`), on a spill copy of the loop's state (see [`settle_spilled`]).
///
/// # Safety
/// `spill.th` is the running thread with the instruction published; `spill.pc` is the next
/// instruction.
#[cold]
#[inline(never)]
unsafe fn poll_spilled(spill: &mut St) -> Ctl {
    // SAFETY: caller contract.
    let ctl = if Value::from_bits(unsafe { hot::service(spill.th, spill.pc) }).is_err() {
        Ctl::Raise
    } else {
        Ctl::Next
    };
    // SAFETY: as above.
    unsafe { settle(spill, ctl) }
}

/// After an out-of-line step of `run_match` instance `key`: when the thread now wants
/// another instantiation (tracing or recording switched, [`VmThread::refresh_dispatch`]) and
/// the step completed (`Ctl::Next`), publishes the next instruction and leaves with
/// [`STEP_EXIT`] so [`execute`] re-enters with the wanted one.
///
/// # Safety
/// `st.th` is the running thread; `st` is at an instruction boundary.
#[inline(always)]
unsafe fn recheck(st: &St, ctl: Ctl, key: u8) -> Ctl {
    // SAFETY: caller contract.
    unsafe {
        if ctl == Ctl::Next && VmThread::from_thread(st.th).match_key() != key {
            (*st.th).pc = st.pc;
            (*st.th).base = st.base;
            return Ctl::Exit(STEP_EXIT);
        }
    }
    ctl
}

/// The [`TRACING`] entry of every byte: publishes the instruction (not run) and leaves the
/// driver, so [`execute`] runs the tracing hook first.
#[cfg(not(target_family = "wasm"))]
unsafe extern "rust-preserve-none" fn traced(
    pc: *const Ins,
    base: *mut Value,
    _kbase: *const Value,
    _dispatch: *const Entry,
    th: *mut Thread,
    _ins: Ins,
) -> u64 {
    // SAFETY: drivers pass the running thread; `pc` is just past the dispatched word, the
    // instruction's first.
    unsafe {
        (*th).pc = pc.wrapping_sub(1);
        (*th).base = base;
    }
    STEP_EXIT
}

/// One recording handler: the recorder's step, the generic variant, the recorder's outcome
/// step, the unwinder, then the next instruction through `dispatch` (or the step exit under
/// `--step-reenter`). An instruction the recorder skips runs through its plain handler. When
/// no recording is active any more the instruction is re-dispatched through the (restored)
/// table without running here.
#[cfg(not(target_family = "wasm"))]
macro_rules! recording_handler {
    ($name:ident, $body:path) => {
        pub unsafe extern "rust-preserve-none" fn $name(
            pc: *const Ins,
            base: *mut Value,
            kbase: *const Value,
            dispatch: *const Entry,
            th: *mut Thread,
            ins: Ins,
        ) -> u64 {
            let mut st = St {
                pc,
                base,
                kbase,
                th,
                ins,
            };
            let o = Narrow::of(&st);
            // SAFETY: as for the threaded handlers; `th` is the running thread and the
            // recorder only reads the frame.
            unsafe {
                // The recorder may allocate (constants, records): a collection there must see
                // this instruction's frame and pc, like a slow path's (`slow::publish`).
                crate::slow::publish(&st, o);
                if !record::before(&st) {
                    if record::recording(&st) {
                        // The recorder skips this instruction (not in the recorded frame):
                        // it runs unrecorded, the next one goes through `dispatch` again.
                        let plain = if VmThread::from_thread(th).config().step_reenter {
                            STEPPING.as_ptr()
                        } else {
                            THREADED.as_ptr()
                        };
                        become ((*plain.add(usize::from(ins.op_byte()))).0)(
                            pc, base, kbase, dispatch, th, ins,
                        )
                    }
                    become ((*dispatch.add(usize::from(ins.op_byte()))).0)(
                        pc, base, kbase, dispatch, th, ins,
                    )
                }
                let ctl = record::enter_recorded_method(&mut st, o).unwrap_or_else(|| $body(&mut st, o));
                if ctl == Ctl::Next {
                    // Complete: `record::after` may allocate with the frame at the next
                    // instruction (the registers this one wrote are live there). A raise or an
                    // exit keeps what the body published.
                    (*st.th).pc = st.pc;
                    (*st.th).base = st.base;
                }
                record::after(&st, ctl);
                match settle(&mut st, ctl) {
                    Ctl::Exit(word) => word,
                    _ => {
                        if VmThread::from_thread(st.th).config().step_reenter {
                            (*st.th).pc = st.pc;
                            (*st.th).base = st.base;
                            return STEP_EXIT;
                        }
                        let next = st.fetch();
                        become ((*dispatch.add(usize::from(next.op_byte()))).0)(
                            st.pc, st.base, st.kbase, dispatch, st.th, next,
                        )
                    }
                }
            }
        }
    };
}

/// One step-reenter handler: body, unwinder, then leave the driver at the boundary.
#[cfg(not(target_family = "wasm"))]
macro_rules! stepping_handler {
    ($name:ident, $body:path) => {
        pub unsafe extern "rust-preserve-none" fn $name(
            pc: *const Ins,
            base: *mut Value,
            kbase: *const Value,
            _dispatch: *const Entry,
            th: *mut Thread,
            ins: Ins,
        ) -> u64 {
            let mut st = St {
                pc,
                base,
                kbase,
                th,
                ins,
            };
            let o = Narrow::of(&st);
            // SAFETY: as for the threaded handlers; `st.th` is the running thread.
            unsafe {
                let ctl = $body(&mut st, o);
                match settle(&mut st, ctl) {
                    Ctl::Exit(word) => word,
                    _ => {
                        (*st.th).pc = st.pc;
                        (*st.th).base = st.base;
                        STEP_EXIT
                    }
                }
            }
        }
    };
}

/// One quick-run handler (the baseline tier's generic run): runs the instruction's fast
/// variant, its generic variant on a bail (D8), the poll a completed instruction left pending
/// ([`hot::service`]) and the unwinder, then the next one through [`QUICK_RUN`] while control
/// stays in the run: the same frame, at or after this instruction's second word and before
/// `stop` (carried in the `dispatch` argument), with the tier still allowed. At `stop` in the
/// same frame with the tier allowed it returns [`RUN_STOP`]; otherwise it publishes the
/// boundary and returns [`STEP_EXIT`], or the driver's exit word.
#[cfg(not(target_family = "wasm"))]
macro_rules! quick_run_handler {
    ($name:ident, $body:path) => {
        pub unsafe extern "rust-preserve-none" fn $name(
            pc: *const Ins,
            base: *mut Value,
            kbase: *const Value,
            stop: *const Entry,
            th: *mut Thread,
            ins: Ins,
        ) -> u64 {
            let mut st = St {
                pc,
                base,
                kbase,
                th,
                ins,
            };
            let o = Fast::of(&st);
            // SAFETY: as for the stepping handlers; a bail made no visible effect, so the
            // generic variant re-runs the instruction from its first word; `stop` is a word
            // of the running frame's code (the baseline tier's caller contract).
            unsafe {
                let ctl = match $body(&mut st, o) {
                    Ctl::Exit(BAIL) => {
                        st = St {
                            pc,
                            base,
                            kbase,
                            th,
                            ins,
                        };
                        let o = Narrow::of(&st);
                        $body(&mut st, o)
                    }
                    Ctl::Exit(POLL_AFTER) => {
                        if Value::from_bits(hot::service(th, st.pc)).is_err() {
                            Ctl::Raise
                        } else {
                            Ctl::Next
                        }
                    }
                    ctl => ctl,
                };
                match settle(&mut st, ctl) {
                    Ctl::Exit(word) => word,
                    _ => {
                        if st.base == base && VmThread::from_thread(st.th).baseline_allowed {
                            if st.pc < stop.cast::<Ins>() && st.pc >= pc {
                                let next = st.fetch();
                                become (QUICK_RUN[usize::from(next.op_byte())].0)(
                                    st.pc, st.base, st.kbase, stop, st.th, next,
                                )
                            }
                            if st.pc == stop.cast::<Ins>() {
                                return RUN_STOP;
                            }
                        }
                        (*st.th).pc = st.pc;
                        (*st.th).base = st.base;
                        STEP_EXIT
                    }
                }
            }
        }
    };
}

/// The [`QUICK_RUN`] entry of an anchor byte. A call that falls through inside
/// the run can reach a stitch: publish it for the tier transfer instead of
/// swallowing its trip. Other anchors run their saved instruction and keep `stop`.
#[cfg(not(target_family = "wasm"))]
unsafe extern "rust-preserve-none" fn run_anchor(
    pc: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    stop: *const Entry,
    th: *mut Thread,
    ins: Ins,
) -> u64 {
    // SAFETY: as for [`anchor`]; `QUICK_RUN` has an entry for every byte.
    unsafe {
        let start = pc.wrapping_sub(1);
        if ins.op_byte() == JSTITCH {
            (*th).pc = start;
            (*th).base = base;
            return STEP_EXIT;
        }
        match anchor_step(th, start, base, ANCHOR_SAVED) {
            Anchor::Run(saved) => {
                let ins = with_byte(ins, saved);
                become (QUICK_RUN[usize::from(saved)].0)(pc, base, kbase, stop, th, ins)
            }
            Anchor::Resume => STEP_EXIT,
            Anchor::Raise => {
                let at = (*th).pc;
                let base = (*th).base;
                let mut st = St {
                    pc: at.add(1),
                    base,
                    kbase: kbase_of(base),
                    th,
                    ins: at.read(),
                };
                if let Ctl::Exit(word) = settle(&mut st, Ctl::Raise) {
                    word
                } else {
                    (*th).pc = st.pc;
                    (*th).base = st.base;
                    STEP_EXIT
                }
            }
            Anchor::Exit(word) => word,
            Anchor::Restart => {
                (*th).pc = start;
                (*th).base = base;
                STEP_EXIT
            }
        }
    }
}

/// Generates the handlers, tables and drivers from the opcode table.
macro_rules! drivers {
    ($( $(#[$attr:meta])* $num:literal $name:ident [ $($layout:tt)* ] ),* $(,)?) => {
        /// Fast handlers of the normal threaded table (D8).
        #[cfg(not(target_family = "wasm"))]
        #[expect(non_snake_case, reason = "handlers are named after their opcodes")]
        mod threaded {
            use super::*;

            $( threaded_handler!($name, ops::$name); )*
            threaded_handler!(RESERVED, reserved);
        }

        /// Generic variants of the threaded handlers, reached by bails (D8).
        #[cfg(not(target_family = "wasm"))]
        #[expect(non_snake_case, reason = "handlers are named after their opcodes")]
        mod generic {
            use super::*;

            $( generic_handler!($name, ops::$name); )*
            generic_handler!(RESERVED, reserved);
        }

        /// The fast bodies the `match` driver dispatches to. Inlined into the loop in optimised
        /// builds; separate functions in debug builds, where every inlined body would keep its
        /// own stack slots in the loop's frame (no slot sharing at `-O0`) and each nested
        /// interpreter entry would cost the frames of all 195 bodies. Also out of line on
        /// Wasm: Asyncify introduces locals for each inlined body, bloating the engine's
        /// call stack even for instructions that do not use those locals.
        #[expect(non_snake_case, reason = "bodies are named after their opcodes")]
        mod fast_body {
            use super::*;

            $(
                #[doc = concat!("The fast variant of `", stringify!($name), "`.")]
                #[cfg_attr(any(debug_assertions, target_family = "wasm"), inline(never))]
                #[cfg_attr(all(not(debug_assertions), not(target_family = "wasm")), inline(always))]
                pub unsafe fn $name(st: &mut St, o: Fast) -> Ctl {
                    // SAFETY: as for the threaded handlers.
                    unsafe { ops::$name(st, o) }
                }
            )*

            /// The fast variant of a reserved byte.
            #[cfg_attr(any(debug_assertions, target_family = "wasm"), inline(never))]
            #[cfg_attr(all(not(debug_assertions), not(target_family = "wasm")), inline(always))]
            pub unsafe fn RESERVED(st: &mut St, o: Fast) -> Ctl {
                // SAFETY: as above.
                unsafe { reserved(st, o) }
            }
        }

        /// The generic bodies of the `match` driver, one function each, so a bail costs only
        /// the frame of the instruction it re-runs (and a nested interpreter entry under it
        /// only that frame), never the frames of every generic body. Not `#[cold]`: the
        /// [`GENERIC_FIRST`] opcodes reach theirs on every execution.
        #[expect(non_snake_case, reason = "bodies are named after their opcodes")]
        mod generic_body {
            use super::*;

            $(
                #[doc = concat!("The generic variant of `", stringify!($name), "`.")]
                #[inline(never)]
                pub unsafe fn $name(st: &mut St) -> Ctl {
                    let o = Narrow::of(st);
                    // SAFETY: as for the threaded handlers.
                    unsafe { ops::$name(st, o) }
                }
            )*

            /// The generic variant of a reserved byte.
            #[cold]
            #[inline(never)]
            pub unsafe fn RESERVED(st: &mut St) -> Ctl {
                let o = Narrow::of(st);
                // SAFETY: as above.
                unsafe { reserved(st, o) }
            }
        }

        /// The bodies of prefixed instructions, one function each (see
        /// [`generic_body`]).
        #[expect(non_snake_case, reason = "bodies are named after their opcodes")]
        mod wide_body {
            use super::*;

            $(
                #[doc = concat!("`", stringify!($name), "` with wide operands.")]
                #[cold]
                #[inline(never)]
                pub unsafe fn $name(st: &mut St, o: WideOps) -> Ctl {
                    // SAFETY: as for the threaded handlers, with the widened operands.
                    unsafe { ops::$name(st, o) }
                }
            )*

            /// A reserved core byte after a widening prefix.
            #[cold]
            #[inline(never)]
            pub unsafe fn RESERVED(st: &mut St, o: WideOps) -> Ctl {
                // SAFETY: as above.
                unsafe { reserved(st, o) }
            }
        }

        /// Handlers of the step-reenter table.
        #[cfg(not(target_family = "wasm"))]
        #[expect(non_snake_case, reason = "handlers are named after their opcodes")]
        mod stepping {
            use super::*;

            $( stepping_handler!($name, ops::$name); )*
            stepping_handler!(RESERVED, reserved);
        }

        /// Handlers of the quick-run table.
        #[cfg(not(target_family = "wasm"))]
        #[expect(non_snake_case, reason = "handlers are named after their opcodes")]
        mod quick_run {
            use super::*;

            $( quick_run_handler!($name, ops::$name); )*
            quick_run_handler!(RESERVED, reserved);
        }

        /// Handlers of the recording table.
        #[cfg(not(target_family = "wasm"))]
        #[expect(non_snake_case, reason = "handlers are named after their opcodes")]
        mod recording {
            use super::*;

            $( recording_handler!($name, ops::$name); )*
            recording_handler!(RESERVED, reserved);
        }

        /// The recording table (`--record`, while one hot loop is recorded): every byte is
        /// logged, then runs its generic variant ([`crate::record`]); anchors are shown to
        /// the recorder and then run as the dispatch state says ([`recording_anchor`]).
        #[cfg(not(target_family = "wasm"))]
        pub static RECORDING: [Entry; 256] = {
            let mut table = [Entry(recording::RESERVED); 256];
            $( table[$num] = Entry(recording::$name); )*
            table[JLOOP as usize] = Entry(recording_anchor);
            table[JENTER as usize] = Entry(recording_anchor);
            table[JSTITCH as usize] = Entry(recording_anchor);
            table[JBASE as usize] = Entry(recording_anchor);
            table
        };

        /// The tracing table (`sys.settrace` & co. active): every byte leaves the driver
        /// before running, so [`execute`] runs the tracing hook first.
        #[cfg(not(target_family = "wasm"))]
        pub static TRACING: [Entry; 256] = [Entry(traced); 256];

        /// The threaded dispatch table: one handler per opcode byte, JIT anchors enter their
        /// trace, other reserved bytes raise. An opcode whose fast variant has no path that
        /// completes enters its generic handler directly, without the bail's hop: a call with
        /// keywords (`CALL_KW`: the binder, an allocation or a native call), a concatenation
        /// (`BUILD_STR` of two or more pieces, all Python emits), a native `__next__`, a raise,
        /// and the canonical attribute forms (`generic!` first).
        #[cfg(not(target_family = "wasm"))]
        pub static THREADED: [Entry; 256] = {
            let mut table = [Entry(threaded::RESERVED); 256];
            $( table[$num] = Entry(threaded::$name); )*
            table[Op::CALL_KW as usize] = Entry(generic::CALL_KW);
            table[Op::BUILD_STR as usize] = Entry(generic::BUILD_STR);
            table[Op::ITER_NEXT_NATIVE as usize] = Entry(generic::ITER_NEXT_NATIVE);
            table[Op::RAISE as usize] = Entry(generic::RAISE);
            table[Op::RERAISE as usize] = Entry(generic::RERAISE);
            table[Op::LOAD_ATTR as usize] = Entry(generic::LOAD_ATTR);
            table[Op::STORE_ATTR as usize] = Entry(generic::STORE_ATTR);
            table[Op::LOAD_METHOD as usize] = Entry(generic::LOAD_METHOD);
            table[JLOOP as usize] = Entry(anchor::<ANCHOR_ENTER>);
            table[JENTER as usize] = Entry(anchor::<ANCHOR_ENTER>);
            table[JSTITCH as usize] = Entry(anchor::<ANCHOR_ENTER>);
            table[JBASE as usize] = Entry(anchor::<ANCHOR_ENTER>);
            table
        };

        /// The step-reenter dispatch table (`--step-reenter` with the threaded driver);
        /// anchors run the instruction they replaced.
        #[cfg(not(target_family = "wasm"))]
        pub static STEPPING: [Entry; 256] = {
            let mut table = [Entry(stepping::RESERVED); 256];
            $( table[$num] = Entry(stepping::$name); )*
            table[JLOOP as usize] = Entry(anchor::<ANCHOR_SAVED>);
            table[JENTER as usize] = Entry(anchor::<ANCHOR_SAVED>);
            table[JSTITCH as usize] = Entry(anchor::<ANCHOR_SAVED>);
            table[JBASE as usize] = Entry(anchor::<ANCHOR_SAVED>);
            table
        };

        /// The quick-run table (the baseline tier's generic runs, `jit_api::quick_run_table`):
        /// each handler runs its instruction's fast variant first (the generic one on a bail)
        /// and continues with the next instruction while it is inside the run whose end the
        /// `dispatch` argument carries; anchors run the instruction they replaced.
        #[cfg(not(target_family = "wasm"))]
        pub static QUICK_RUN: [Entry; 256] = {
            let mut table = [Entry(quick_run::RESERVED); 256];
            $( table[$num] = Entry(quick_run::$name); )*
            table[JLOOP as usize] = Entry(run_anchor);
            table[JENTER as usize] = Entry(run_anchor);
            table[JSTITCH as usize] = Entry(run_anchor);
            table[JBASE as usize] = Entry(run_anchor);
            table
        };

        /// The `--cache-stats` table: every byte counts, then runs its threaded handler.
        #[cfg(not(target_family = "wasm"))]
        pub static COUNTING: [Entry; 256] = [Entry(counting); 256];

        /// The `--deopt-stress` table: quickened bytes run their canonical opcode at random,
        /// and JIT anchors enter their trace on the other side of the same coin.
        #[cfg(not(target_family = "wasm"))]
        pub static STRESS: [Entry; 256] = {
            let mut table = [Entry(threaded::RESERVED); 256];
            $( table[$num] = Entry(if is_quickened($num) { stressed } else { threaded::$name }); )*
            table[JLOOP as usize] = Entry(anchor::<ANCHOR_STRESS>);
            table[JENTER as usize] = Entry(anchor::<ANCHOR_STRESS>);
            table[JSTITCH as usize] = Entry(anchor::<ANCHOR_STRESS>);
            table[JBASE as usize] = Entry(anchor::<ANCHOR_STRESS>);
            table
        };

        /// The `loop { match }` driver from `st` (whose `pc` is the first instruction).
        /// With `STEP` it leaves after one instruction with [`STEP_EXIT`]; `MODE` is
        /// [`PLAIN`], [`COUNT`], [`DEOPT`] or [`RECORD`]. After every out-of-line step it
        /// leaves with [`STEP_EXIT`] when the thread wants another instantiation
        /// ([`recheck`]).
        ///
        /// Never inlined: [`execute`] runs for every call from Rust (callbacks of
        /// builtins), and an inlined instantiation would give it this driver's large stack
        /// frame and register saves even when the threaded driver runs.
        ///
        /// # Safety
        /// As [`execute`].
        #[inline(never)]
        pub unsafe fn run_match<const STEP: bool, const MODE: u8>(initial: St) -> u64 {
            // A local copy: the parameter lives behind a pointer, the copy can live in
            // registers. Only spill copies of it are passed to out-of-line code.
            let mut st = initial;
            let key = const { match_key(STEP, MODE) };
            loop {
                // SAFETY: as for the threaded handlers.
                let ctl = unsafe {
                    if MODE == RECORD {
                        let mut spill = st;
                        let ctl = record_step(&mut spill);
                        st = spill;
                        recheck(&st, ctl, key)
                    } else {
                        // A bail re-runs the instruction from its start in its frame: no state
                        // but these two words needs to survive the fast body (D8).
                        let (start, entry_base) = (st.pc, st.base);
                        st.ins = st.fetch();
                        let o = Fast::of(&st);
                        let mut byte = st.ins.op_byte();
                        if MODE == COUNT {
                            count_execution(st.th, byte);
                        } else if MODE == DEOPT {
                            byte = stress_byte(st.th, byte);
                        }
                        let outcome = match byte {
                            $(
                                $num => if GENERIC_FIRST[$num] {
                                    // The fast variant would only bail: the generic one runs
                                    // now, from the instruction's start (core word fetched),
                                    // on a spill copy. It never returns a bail or a deferred
                                    // poll; a raise settles below as for the fast bodies.
                                    let mut spill = st;
                                    let ctl = generic_body::$name(&mut spill);
                                    st = spill;
                                    recheck(&st, ctl, key)
                                } else {
                                    fast_body::$name(&mut st, o)
                                },
                            )*
                            _ => fast_body::RESERVED(&mut st, o),
                        };
                        match outcome {
                            Ctl::Next => Ctl::Next,
                            Ctl::Exit(BAIL) => {
                                let mut spill = St {
                                    pc: start.add(1),
                                    base: entry_base,
                                    kbase: kbase_of(entry_base),
                                    th: st.th,
                                    ins: start.read(),
                                };
                                let ctl = run_generic(&mut spill, byte);
                                st = spill;
                                recheck(&st, ctl, key)
                            }
                            Ctl::Exit(POLL_AFTER) => {
                                let mut spill = st;
                                let ctl = poll_spilled(&mut spill);
                                st = spill;
                                recheck(&st, ctl, key)
                            }
                            Ctl::Raise => {
                                let mut spill = st;
                                let ctl = settle_spilled(&mut spill, Ctl::Raise);
                                st = spill;
                                recheck(&st, ctl, key)
                            }
                            exit => exit,
                        }
                    }
                };
                if let Ctl::Exit(word) = ctl {
                    return word;
                }
                if STEP {
                    // SAFETY: `st.th` is the running thread.
                    unsafe {
                        (*st.th).pc = st.pc;
                        (*st.th).base = st.base;
                    }
                    return STEP_EXIT;
                }
            }
        }

        /// The generic variant of the instruction `st` starts (D8): `byte`'s body with generic
        /// operands, then the unwinder. Out of line, so the `match` loop's state stays in
        /// registers.
        ///
        /// # Safety
        /// `st` is a spill copy of the state at the start of the instruction (its core word
        /// fetched into `st.ins`, `st.pc` just past it) whose fast variant bailed.
        #[cold]
        #[inline(never)]
        unsafe fn run_generic(st: &mut St, byte: u8) -> Ctl {
            // SAFETY: caller contract.
            unsafe {
                let ctl = generic_by_byte(st, byte);
                settle(st, ctl)
            }
        }

        /// `byte`'s generic body on `st` (no unwinder).
        ///
        /// # Safety
        /// As [`run_generic`], for any instruction start.
        #[inline(always)]
        unsafe fn generic_by_byte(st: &mut St, byte: u8) -> Ctl {
            // SAFETY: caller contract.
            unsafe {
                match byte {
                    $( $num => generic_body::$name(st), )*
                    _ => generic_body::RESERVED(st),
                }
            }
        }

        /// One instruction of the `match` driver's record mode, on a spill copy whose `pc` is
        /// the instruction's start: the recorder's step, the generic variant, the recorder's
        /// outcome step, the unwinder. An instruction the recorder skips runs unrecorded. When
        /// no recording is active any more it runs nothing, leaves `st.pc` at the start and
        /// returns `Ctl::Next` ([`recheck`] then leaves the instance).
        ///
        /// # Safety
        /// As [`run_match`]; `st` is at an instruction boundary.
        #[inline(never)]
        unsafe fn record_step(st: &mut St) -> Ctl {
            let start = st.pc;
            // SAFETY: caller contract.
            unsafe {
                st.ins = st.fetch();
                if !record::before(st) {
                    if record::recording(st) {
                        // The recorder skips this instruction: it runs unrecorded.
                        let ctl = generic_by_byte(st, st.ins.op_byte());
                        return settle(st, ctl);
                    }
                    st.pc = start;
                    return Ctl::Next;
                }
                let o = Narrow::of(st);
                let ctl = record::enter_recorded_method(st, o).unwrap_or_else(|| generic_by_byte(st, st.ins.op_byte()));
                record::after(st, ctl);
                settle(st, ctl)
            }
        }

        /// Runs a `WIDE`- or `WIDE32`-prefixed instruction with the core opcode's wide body.
        /// `start` is the prefix's address; `st.ins` is the prefix and `st.pc` follows it.
        ///
        /// # Safety
        /// `st` is a running handler's state at a widening prefix of verified code.
        #[cold]
        #[inline(never)]
        pub unsafe fn run_wide(st: &mut St, start: *const Ins) -> Ctl {
            let prefix = st.ins;
            // SAFETY: the verifier guarantees an extension word for WIDE32 and a core for either prefix.
            let wide = unsafe {
                if prefix.op_byte() == abi::Op::WIDE32 as u8 {
                    let extension = st.fetch();
                    Wide::new32(prefix, extension, st.fetch())
                } else {
                    Wide::new(prefix, st.fetch())
                }
            };
            let core = wide.core();
            st.ins = core;
            let o = WideOps::new(wide, start);
            // `--cache-stats` counts the core opcode of a wide instruction too (the drivers
            // count only the prefix byte), except under step-reenter (caches.md §5).
            // SAFETY: `st.th` is the running thread.
            unsafe {
                let vm = VmThread::from_thread(st.th);
                if vm.config().cache_stats && !vm.config().step_reenter {
                    count_execution(st.th, core.op_byte());
                }
            }
            // SAFETY: as for the threaded handlers, with the widened operands.
            unsafe {
                match core.op_byte() {
                    $( $num => wide_body::$name(st, o), )*
                    _ => wide_body::RESERVED(st, o),
                }
            }
        }
    };
}

for_each_op!(drivers);

/// Warm handlers (D8) of the opcodes whose threaded fast handler runs only a hot body: the
/// full fast body, reached by that handler's bail (or a fused successor's), bailing in turn
/// to the generic variant.
#[cfg(not(target_family = "wasm"))]
#[expect(non_snake_case, reason = "handlers are named after their opcodes")]
mod warm {
    use super::*;

    threaded_handler!(@def [] JS_UNARY, ops::JS_UNARY, [generic::JS_UNARY]);
    threaded_handler!(@def [] JS_BINOP_K, ops::JS_BINOP_K, [generic::JS_BINOP_K]);
    threaded_handler!(@def [] JS_BR_CMP, ops::JS_BR_CMP, [generic::JS_BR_CMP]);
    threaded_handler!(@def [] JS_BINOP_NUMERIC, ops::JS_BINOP_NUMERIC, [generic::JS_BINOP_NUMERIC]);
}

/// Runs bytecode from `pc` in the frame at `base` with the thread's driver until a handler
/// leaves (`Ctl::Exit`): returns the exit word. Re-enters after every [`STEP_EXIT`], so the
/// whole interpreter state between instructions is `(th.pc, th.base)`, the frames and the
/// heap (D7). While a tracing function is active (`trace`), every instruction is preceded by
/// `trace::before_instruction` and runs alone ([`trace_step`]).
///
/// # Safety
/// `th` is a live `VmThread`'s thread; the frame at `base` is complete and `pc` is an
/// instruction start of its function's code.
pub unsafe fn execute(th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64 {
    // A native entry can go straight from the C ABI to compiled code, without saving every
    // threaded-handler register only to switch ABIs again: an anchored entry through its slot
    // (`claim` does ENTER's work), and a bound JS callback whose function has a baseline
    // record (promise jobs, timers, listeners, getters) through that record's compiled
    // ENTER, as a compiled caller would. A decline has run nothing. Never bypass an
    // instrumented or replacement entry handler.
    #[cfg(not(target_family = "wasm"))]
    unsafe {
        let vm = VmThread::from_thread_ptr(th);
        let byte = pc.read().op_byte();
        // Without an engine there is no anchor and no baseline record.
        let compiled_js = byte == Op::ENTER as u8 && (*vm).jit_engine_ptr().is_some() && {
            let code = code::running_code_at(kbase_of(base));
            !code.baseline().is_null() && code.has_flags(compiler::CodeFlags::JS)
        };
        if (byte == JENTER || compiled_js)
            && (*vm).match_key() == KEY_PLAIN
            && (*vm).config().driver == Driver::Threaded
            && likely((*th).pending_poll() & Thread::POLL_CPU_PROFILE == 0)
            && core::ptr::fn_addr_eq(
                (*(*vm).dispatch_table().add(usize::from(byte))).0,
                THREADED[usize::from(byte)].0,
            )
        {
            let word = if compiled_js {
                (*th).pc = pc;
                (*th).base = base;
                jit_api::engine(th).and_then(|engine| engine.resume_baseline(th, BaselineEntry::NativeCall))
            } else {
                jit_api::fast_enter(th, pc, base, kbase_of(base))
            };
            if let Some(word) = word {
                return match word {
                    // The baseline body left for the interpreter at the published
                    // instruction: run it there instead of offering it straight back.
                    EXIT_CONTINUE | RESTART if compiled_js => {
                        cold_path();
                        run_activation(th, vm, (*th).pc, (*th).base)
                    }
                    EXIT_CONTINUE | RESTART => resume_activation(th, vm),
                    EXIT_RAISE => resume_raised(th, vm),
                    _ => word,
                };
            }
        }
    }
    // SAFETY: no code ran on a declined fast entry.
    unsafe { execute_normal(th, pc, base) }
}

/// Leave the cold interpreter transition out of the native-to-compiled entry's prologue:
/// calling a `rust-preserve-none` handler saves every C callee-saved register.
#[cfg(not(target_family = "wasm"))]
#[inline(never)]
unsafe fn resume_activation(th: *mut Thread, vm: *mut VmThread) -> u64 {
    // SAFETY: the compiled exit published a complete frame and an instruction boundary.
    unsafe {
        let (base, pc) = ((*th).base, (*th).pc);
        let ins = pc.read();
        let byte = ins.op_byte();
        // Entry traces often finish exactly at their root RETURN. The exit has already
        // materialized its result slot: return to C without saving all registers to enter
        // the interpreter for a single instruction. Respect hooks installed inside the call.
        if (byte == Op::RETURN as u8 || byte == Op::RETURN_NONE as u8)
            && (*vm).match_key() == KEY_PLAIN
            && core::ptr::fn_addr_eq((*(*vm).dispatch_table().add(byte as usize)).0, THREADED[byte as usize].0)
        {
            let ret = abi::FrameRet::from_value(crate::frame::header(base, abi::RET_SLOT));
            let info = abi::FrameInfo::from_value(crate::frame::header(base, abi::INFO_SLOT));
            let value = if byte == Op::RETURN as u8 { base.add(ins.a()).read() } else { Value::NONE };
            if let Some(word) = crate::frame::native_return(&mut *th, ret, info, value) {
                return word;
            }
        }
        if let Some(action) = trace_exit_floor(th) {
            return match action {
                Anchor::Exit(word) => word,
                Anchor::Raise => resume_raised(th, vm),
                _ => run_activation(th, vm, (*th).pc, (*th).base),
            };
        }
        run_activation(th, vm, pc, base)
    }
}

/// Resume an exceptional exit from compiled code inside this same driver.
///
/// # Safety
/// The exception and the instruction that raised it are published in `th`.
#[cfg(not(target_family = "wasm"))]
#[cold]
unsafe fn resume_raised(th: *mut Thread, vm: *mut VmThread) -> u64 {
    // SAFETY: the published base, pc and their instruction start are live (caller contract).
    unsafe {
        let mut st = St { th, base: (*th).base, pc: (*th).pc, kbase: kbase_of((*th).base), ins: Ins::from_bits(0) };
        loop {
            match unwind(&mut st) {
                Ctl::Exit(word) => return word,
                Ctl::Raise => {}
                _ => return run_activation(th, vm, st.pc, st.base),
            }
        }
    }
}

/// The general entry with recording suspension and profiler hooks.
///
/// [`execute`] for a VM without a JIT engine: no anchor and no baseline record can be at
/// `pc`, so the interpreter's activation starts directly (`frame::Start::Interpreted`).
///
/// # Safety
/// As [`execute`]; `th`'s VM has no JIT engine.
#[inline(always)]
pub(crate) unsafe fn execute_interpreted(th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64 {
    // SAFETY: caller contract.
    unsafe { execute_normal(th, pc, base) }
}

/// # Safety
/// As [`execute`].
#[inline(always)]
unsafe fn execute_normal(th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64 {
    // SAFETY: the handler receives a linked thread from its VM driver.
    let vm = unsafe { VmThread::from_thread_ptr(th) };
    // An activation is a frame change: native code (or startup, for the outermost frame) ran
    // up to here, so a pending request charges the caller of the frame it enters.
    // SAFETY: this is the complete frame at the instruction boundary in the caller contract.
    unsafe {
        if (*th).pending_poll() & Thread::POLL_CPU_PROFILE != 0 {
            cold_path();
            cpu_profile::sample_requested(th, base, pc, Charge::Caller);
        }
    }
    // A JIT recording belongs to the activation that started it: native code calling back
    // into Python (a nested `execute`, run by the instruction being recorded) suspends it,
    // the nested code runs on the normal dispatch state, and the recording resumes when it
    // returns.
    // SAFETY: caller contract; nothing else uses the state between instructions.
    let suspended = unsafe { (*vm).suspend_jit_recording() };
    // SAFETY: caller contract.
    let word = unsafe { run_activation(th, vm, pc, base) };
    if suspended {
        // SAFETY: as above.
        unsafe { (*vm).resume_jit_recording() };
    }
    word
}

/// The re-entry loop of [`execute`].
///
/// # Safety
/// As [`execute`]; `vm` is `th`'s interpreter.
#[inline(never)]
unsafe fn run_activation(
    th: *mut Thread,
    vm: *mut VmThread,
    mut pc: *const Ins,
    mut base: *mut Value,
) -> u64 {
    loop {
        // SAFETY: caller contract; the configuration, the table and the key are read between
        // instructions, when nothing else uses the state.
        let word = unsafe {
            if (*vm).local.trace.active() {
                cold_path();
                trace_step(th, pc, base)
            } else {
                run_from(th, pc, base)
            }
        };
        if word != STEP_EXIT {
            return word;
        }
        // SAFETY: a step exit published the next instruction and its frame.
        unsafe {
            pc = (*th).pc;
            base = (*th).base;
        }
    }
}

/// Runs from `pc` in the frame at `base` with the thread's dispatch state (its table, or the
/// `run_match` instantiation its key names) until a handler leaves.
///
/// # Safety
/// As [`execute`].
#[inline(always)]
unsafe fn run_from(th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64 {
    // SAFETY: caller contract.
    unsafe {
        let vm = VmThread::from_thread(th);
        let kbase = kbase_of(base);
        match vm.config().driver {
            #[cfg(not(target_family = "wasm"))]
            Driver::Threaded => {
                let table = vm.dispatch_table();
                let ins = pc.read();
                ((*table.add(usize::from(ins.op_byte()))).0)(pc.add(1), base, kbase, table, th, ins)
            }
            Driver::Match => {
                let st = St {
                    pc,
                    base,
                    kbase,
                    th,
                    ins: Ins::from_bits(0),
                };
                match vm.match_key() {
                    KEY_PLAIN => run_match::<false, PLAIN>(st),
                    KEY_COUNT => run_match::<false, COUNT>(st),
                    KEY_DEOPT => run_match::<false, DEOPT>(st),
                    KEY_RECORD => run_match::<false, RECORD>(st),
                    KEY_STEP_DEOPT => run_match::<true, DEOPT>(st),
                    KEY_STEP_RECORD => run_match::<true, RECORD>(st),
                    _ => run_match::<true, PLAIN>(st),
                }
            }
        }
    }
}

/// One traced instruction: publishes it, calls `trace::before_instruction`, then runs the
/// instruction it names alone (its `STEPPING` handler, or the step `match` driver), or
/// unwinds the exception the hook raised there.
///
/// # Safety
/// As [`execute`].
#[cold]
#[inline(never)]
unsafe fn trace_step(th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64 {
    // SAFETY: caller contract.
    unsafe {
        (*th).pc = pc;
        (*th).base = base;
        // Code that has not run yet is materialised before its first event, so the tracing
        // hook sees its `ENTER` as for any other code (`code::LAZY_ENTRY`).
        let step = if pc.read().op_byte() == code::LAZY_ENTRY
            && Value::from_bits(code::materialise_entry(th)).is_err()
        {
            Step::Raise
        } else {
            trace::before_instruction(th, pc, base)
        };
        match step {
            Step::Run(at) => {
                let vm = VmThread::from_thread(th);
                let kbase = kbase_of(base);
                match vm.config().driver {
                    #[cfg(not(target_family = "wasm"))]
                    Driver::Threaded => {
                        let ins = at.read();
                        let table = STEPPING.as_ptr();
                        ((*table.add(usize::from(ins.op_byte()))).0)(
                            at.add(1),
                            base,
                            kbase,
                            table,
                            th,
                            ins,
                        )
                    }
                    Driver::Match => {
                        let st = St {
                            pc: at,
                            base,
                            kbase,
                            th,
                            ins: Ins::from_bits(0),
                        };
                        if vm.match_key() == KEY_STEP_DEOPT {
                            run_match::<true, DEOPT>(st)
                        } else {
                            run_match::<true, PLAIN>(st)
                        }
                    }
                }
            }
            Step::Raise => {
                let mut st = St {
                    pc,
                    base,
                    kbase: kbase_of(base),
                    th,
                    ins: Ins::from_bits(0),
                };
                if let Ctl::Exit(word) = settle(&mut st, Ctl::Raise) {
                    word
                } else {
                    (*th).pc = st.pc;
                    (*th).base = st.base;
                    STEP_EXIT
                }
            }
        }
    }
}

/// Runs exactly the one instruction at `pc` in the frame at `base`.
///
/// It runs the instruction's [`STEPPING`] handler, or the step `match` driver, and returns
/// [`STEP_EXIT`] with the next boundary
/// published in `(th.pc, th.base)`, or the driver's exit word when control left the driver
/// (an exception out of an `ENTRY` frame, a return from it): the stepping entry of a JIT
/// trace's generic fallback (`CALLG`, [`crate::jit_api`]).
///
/// # Safety
/// `th` is the running thread; the frame at `base` is complete, its slots hold the state at
/// the instruction boundary `pc` (an instruction start of its function's code).
#[cfg(not(target_family = "wasm"))]
pub unsafe extern "C" fn x2_jit_step(th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64 {
    // SAFETY: caller contract.
    unsafe {
        (*th).pc = pc;
        (*th).base = base;
        let vm = VmThread::from_thread(th);
        let kbase = kbase_of(base);
        match vm.config().driver {
            Driver::Threaded => {
                let ins = pc.read();
                let table = STEPPING.as_ptr();
                ((*table.add(usize::from(ins.op_byte()))).0)(pc.add(1), base, kbase, table, th, ins)
            }
            Driver::Match => {
                let st = St {
                    pc,
                    base,
                    kbase,
                    th,
                    ins: Ins::from_bits(0),
                };
                // Anchors in the stepped instruction run their saved instruction (as the
                // threaded `STEPPING` table's do): no trace is entered from inside a trace.
                let outer = core::mem::replace(&mut vm.local.jit_stepping, true);
                let word = if vm.config().quicken == crate::state::Quicken::DeoptStress {
                    run_match::<true, DEOPT>(st)
                } else {
                    run_match::<true, PLAIN>(st)
                };
                VmThread::from_thread(th).local.jit_stepping = outer;
                word
            }
        }
    }
}

/// What [`x2_jit_step_frames`] returns when its step ended in the driver at another boundary
/// than the recorded one: the frames stay real, the trace leaves through its step exit and
/// the engine continues the driver at the published `(th.pc, th.base)`.
#[cfg(not(target_family = "wasm"))]
pub const STEP_ELSEWHERE: u64 = u64::MAX - 7;

/// Links (`link`) or unlinks the handled-exception entries of the coroutines running in the
/// `GEN` frames among the `frames` innermost frames from `base`: linked outermost first.
///
/// # Safety
/// The `frames` innermost frames from `base` are complete; slot 0 of each `GEN` one is its
/// coroutine.
#[cfg(not(target_family = "wasm"))]
unsafe fn link_inline_bodies(vm: &VmThread, base: *mut Value, frames: u64, link: bool) {
    use crate::frame::header;
    use abi::{CALLER_BASE_SLOT, CallerBase, FrameKind, FrameRet, RET_SLOT};
    if frames == 0 {
        return;
    }
    // SAFETY: caller contract.
    unsafe {
        let caller = CallerBase::from_value(header(base, CALLER_BASE_SLOT)).base();
        let body = (FrameRet::from_value(header(base, RET_SLOT)).kind() == FrameKind::Gen)
            .then(|| crate::generator::AnyGen::downcast(base.read()))
            .flatten();
        if link {
            link_inline_bodies(vm, caller, frames - 1, link);
            if let Some(body) = body {
                vm.push_handled(body.exc());
            }
        } else {
            if let Some(body) = body {
                vm.pop_handled(body.exc());
            }
            link_inline_bodies(vm, caller, frames - 1, link);
        }
    }
}

/// Whether a frame object exists for one of the `frames` innermost frames from `base`
/// (`sys._getframe`, a traceback entry, `cr_frame`): it reads its frame on the stack, so the
/// frame must stay there.
///
/// # Safety
/// As [`link_inline_bodies`].
#[cfg(not(target_family = "wasm"))]
unsafe fn inline_frames_observed(vm: &VmThread, mut base: *mut Value, frames: u64) -> bool {
    use crate::frame::{INFO_FRAME_OBJECT, header};
    use abi::{CALLER_BASE_SLOT, CallerBase, FrameInfo, FrameKind, FrameRet, INFO_SLOT, RET_SLOT};
    for _ in 0..frames {
        // SAFETY: caller contract.
        let observed = unsafe {
            let info = FrameInfo::from_value(header(base, INFO_SLOT));
            match FrameRet::from_value(header(base, RET_SLOT)).kind() {
                FrameKind::Py | FrameKind::Entry => info.flags() & INFO_FRAME_OBJECT != 0,
                FrameKind::Cont => crate::traceback::has_cont_frame_objects(vm),
                FrameKind::Gen => crate::generator::AnyGen::downcast(base.read())
                    .is_some_and(|body| !body.frame().is_none()),
            }
        };
        if observed {
            return true;
        }
        // SAFETY: caller contract.
        base = unsafe { CallerBase::from_value(header(base, CALLER_BASE_SLOT)).base() };
    }
    false
}

/// [`x2_jit_step`] of the instruction at `pc` in the innermost of the `frames` frames a trace
/// inlined above its loop frame: the trace wrote their headers and live slots as its exit
/// there would restore them (the `CALLG` of an inlined frame, jit-ir.md §5.5).
///
/// For the step the frames are real: the recursion depth and the high-water mark cover them
/// and the coroutine of every inline async body has its handled-exception entry linked. When
/// the step ends at `next` in the same frame they are the trace's again (entries unlinked, the
/// depth back) and [`STEP_EXIT`] returns; at any other boundary in the driver, or when the
/// step made a frame object for one of them (which reads its frame on the stack), they stay
/// and [`STEP_ELSEWHERE`] returns; a driver exit word returns as it is.
///
/// # Safety
/// As [`x2_jit_step`]; the `frames` innermost frames from `base` are complete, slot 0 of each
/// `GEN` one is its running coroutine, and the recursion limit and the value stack have room
/// for them (the trace's entry check).
#[cfg(not(target_family = "wasm"))]
pub unsafe extern "C" fn x2_jit_step_frames(
    th: *mut Thread,
    pc: *const Ins,
    base: *mut Value,
    next: *const Ins,
    frames: u64,
) -> u64 {
    // SAFETY: caller contract.
    unsafe {
        link_inline_bodies(VmThread::from_thread(th), base, frames, true);
        (*th).depth += frames as u32;
        crate::frame::note_top(&mut *th, crate::frame::frame_top(base));
        let word = x2_jit_step(th, pc, base);
        if word != STEP_EXIT {
            return word;
        }
        if (*th).pc != next
            || (*th).base != base
            || inline_frames_observed(VmThread::from_thread(th), base, frames)
        {
            return STEP_ELSEWHERE;
        }
        link_inline_bodies(VmThread::from_thread(th), base, frames, false);
        (*th).depth -= frames as u32;
        STEP_EXIT
    }
}
