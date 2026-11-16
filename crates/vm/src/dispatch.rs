//! The drivers (PLAN.md §2.7, D1, D6): every handler body in [`crate::ops`] wrapped three
//! ways, all generated from `abi::for_each_op!`:
//!
//! - [`THREADED`]: one `extern "rust-preserve-none"` handler per opcode taking
//!   `(pc, base, kbase, dispatch, th, ins)`. It runs the body's **fast variant** (D8,
//!   [`crate::operand::Fast`]) and `become`s the next instruction's handler through `dispatch`
//!   (the thread's copy of the table, so hooks can rewrite entries in place, D6). Every other
//!   outcome leaves by tail call to an out-of-line continuation: a bail (`slow::BAIL`) to the
//!   opcode's **generic variant** (`generic::NAME`: the same body with [`Narrow`] operands,
//!   slow paths called inline, the unwinder run in place), which re-runs the instruction from
//!   its first word; a raise to [`raised`]; a completed instruction with a poll pending
//!   (`slow::POLL_AFTER`) to [`poll_then_next`]. The fast handler therefore has no call and no
//!   stack frame on its paths, so it saves none of the pinned state registers.
//! - [`STEPPING`]: the same bodies, but after every instruction the handler publishes
//!   `th.pc`/`th.base` and leaves the driver with [`STEP_EXIT`]; [`execute`] rebuilds `KBASE`
//!   from the frame's function and re-enters. Used by `--step-reenter` (§2.10 item 2).
//! - [`COUNTING`] (`--cache-stats`): every entry counts the executed opcode byte, then
//!   `become`s the [`THREADED`] handler, which continues through the counting table.
//! - [`STRESS`] (`--deopt-stress`): the quickened bytes' entries flip the thread's seeded coin
//!   and run either the quickened handler or its canonical opcode's handler (same operands),
//!   so every quickened instruction's canonical fallback is exercised mid-stream.
//! - [`run_match`]: the `loop { match }` driver, instantiated for the step-reenter exit and for
//!   the plain, counting and stress modes ([`PLAIN`], [`COUNT`], [`DEOPT`]). It runs the fast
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
//! **WIDE.** The `WIDE` body calls [`run_wide`], which decodes the prefix and the core word
//! and runs the core opcode's body with [`WideOps`] operands: the same bodies, instantiated
//! for wide operands in this one cold function.
#![allow(
    clippy::needless_pass_by_ref_mut,
    reason = "handler bodies share one signature whether or not they move control"
)]

use abi::{Ctl, Entry, Ins, Op, St, Thread, Value, Wide, for_each_op};

use crate::frame::kbase_of;
use crate::operand::{Fast, Narrow, Operands, WideOps};
use crate::ops;
use crate::slow::{BAIL, POLL_AFTER, invalid_opcode, slow};
use crate::state::{Driver, Quicken, VmThread};
use crate::unwind::unwind;

/// Exit word of a step-reenter handler: "re-enter at `th.pc` in the frame at `th.base`".
/// No `Value` has these bits (tag 15 is reserved).
pub const STEP_EXIT: u64 = u64::MAX;

/// `run_match` mode: plain dispatch.
pub const PLAIN: u8 = 0;
/// `run_match` mode: count executions per opcode byte (`--cache-stats`).
pub const COUNT: u8 = 1;
/// `run_match` mode: run quickened bytes' canonical opcodes at random (`--deopt-stress`).
pub const DEOPT: u8 = 2;

/// Opcodes whose fast variant (D8) always bails: their first step calls out (a native call,
/// an allocation, a `generic!` before anything else). The `match` driver runs their generic
/// variant directly on a spill copy, without the fast attempt, the bail's rebuild of the
/// start state (`KBASE` from the frame) and [`run_generic`]'s second dispatch. The threaded
/// driver keeps its fast handlers: there a bail is a single tail call with the entry state.
const GENERIC_FIRST: [bool; 256] = {
    let ops = [
        // Native calls and calls that always go through the binder or a slow path.
        Op::CALL_NATIVE,
        Op::CALL_METHOD_NATIVE,
        Op::CALL_KW,
        Op::CALL_EX,
        // Canonical attribute forms (`generic!` first; their quickened forms stay fast).
        Op::LOAD_ATTR,
        Op::STORE_ATTR,
        Op::LOAD_METHOD,
        // Allocation and container mutation.
        Op::BUILD_LIST,
        Op::BUILD_TUPLE,
        Op::BUILD_SET,
        Op::BUILD_DICT,
        Op::BUILD_SLICE,
        Op::MAKE_FUNCTION,
        Op::GET_ITER,
        Op::LIST_APPEND,
        Op::LIST_EXTEND,
        Op::SET_ADD,
        Op::SET_UPDATE,
        Op::DICT_SET,
        Op::DICT_UPDATE,
        Op::SET_ITEM,
        Op::SET_ITEM_K,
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

/// Runs the unwinder until control settles: `Next` or `Exit`.
///
/// # Safety
/// `st` is a running handler's state.
#[inline(always)]
unsafe fn settle(st: &mut St, mut ctl: Ctl) -> Ctl {
    while ctl == Ctl::Raise {
        // SAFETY: caller contract; the pending exception is on `st.th`.
        ctl = unsafe { unwind(st) };
    }
    ctl
}

/// The body of every byte without an opcode, and of a `WIDE` prefix on `WIDE`: raises
/// `SystemError` (the verifier rejects both, so only corrupt code gets here).
///
/// # Safety
/// `st` is a running handler's state.
pub unsafe fn reserved(st: &mut St, o: impl Operands) -> Ctl {
    let byte = st.ins.op_byte();
    let _ = slow!(st, o, invalid_opcode(st.th, u32::from(byte)));
    Ctl::Raise
}

/// One fast threaded handler (D8): the body's fast variant, then `become` the next handler;
/// bails, raises and pending polls leave by tail call to their out-of-line continuations.
macro_rules! threaded_handler {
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
            let o = Fast::of(&st);
            // SAFETY: drivers enter with verified code and a live frame, every body leaves
            // `st` at an instruction boundary of verified code (or bails before any visible
            // effect), and `dispatch` has an entry for every opcode byte.
            unsafe {
                match $body(&mut st, o) {
                    Ctl::Next => {
                        let next = st.fetch();
                        become ((*dispatch.add(usize::from(next.op_byte()))).0)(
                            st.pc, st.base, st.kbase, dispatch, st.th, next,
                        )
                    }
                    Ctl::Exit(BAIL) => become generic::$name(pc, base, kbase, dispatch, th, ins),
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
macro_rules! generic_handler {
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
                    Ctl::Exit(word) => word,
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

/// The continuation of a fast handler that completed its instruction with a poll pending
/// (`slow::POLL_AFTER`; the instruction's `pc`/`base` are published): services the poll,
/// unwinds if it raised, then runs the next instruction.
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
    // SAFETY: `th` is the running thread with the completed instruction published.
    unsafe {
        let ctl = if VmThread::from_thread(th).service_poll().is_err() {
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

/// A completed instruction's pending poll in the `match` driver (`slow::POLL_AFTER`), on a
/// spill copy of the loop's state (see [`settle_spilled`]).
///
/// # Safety
/// `spill.th` is the running thread with the instruction published.
#[cold]
#[inline(never)]
unsafe fn poll_spilled(spill: &mut St) -> Ctl {
    // SAFETY: caller contract.
    let ctl = if unsafe { VmThread::from_thread(spill.th) }
        .service_poll()
        .is_err()
    {
        Ctl::Raise
    } else {
        Ctl::Next
    };
    // SAFETY: as above.
    unsafe { settle(spill, ctl) }
}

/// One step-reenter handler: body, unwinder, then leave the driver at the boundary.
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

/// Generates the handlers, tables and drivers from the opcode table.
macro_rules! drivers {
    ($( $(#[$attr:meta])* $num:literal $name:ident [ $($layout:tt)* ] ),* $(,)?) => {
        /// Fast handlers of the normal threaded table (D8).
        #[expect(non_snake_case, reason = "handlers are named after their opcodes")]
        mod threaded {
            use super::*;

            $( threaded_handler!($name, ops::$name); )*
            threaded_handler!(RESERVED, reserved);
        }

        /// Generic variants of the threaded handlers, reached by bails (D8).
        #[expect(non_snake_case, reason = "handlers are named after their opcodes")]
        mod generic {
            use super::*;

            $( generic_handler!($name, ops::$name); )*
            generic_handler!(RESERVED, reserved);
        }

        /// The fast bodies the `match` driver dispatches to. Inlined into the loop in optimised
        /// builds; separate functions in debug builds, where every inlined body would keep its
        /// own stack slots in the loop's frame (no slot sharing at `-O0`) and each nested
        /// interpreter entry would cost the frames of all 195 bodies.
        #[expect(non_snake_case, reason = "bodies are named after their opcodes")]
        mod fast_body {
            use super::*;

            $(
                #[doc = concat!("The fast variant of `", stringify!($name), "`.")]
                #[cfg_attr(debug_assertions, inline(never))]
                #[cfg_attr(not(debug_assertions), inline(always))]
                pub unsafe fn $name(st: &mut St, o: Fast) -> Ctl {
                    // SAFETY: as for the threaded handlers.
                    unsafe { ops::$name(st, o) }
                }
            )*

            /// The fast variant of a reserved byte.
            #[cfg_attr(debug_assertions, inline(never))]
            #[cfg_attr(not(debug_assertions), inline(always))]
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

        /// The bodies of `WIDE`-prefixed instructions, one function each (see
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

            /// A reserved core byte after a `WIDE` prefix.
            #[cold]
            #[inline(never)]
            pub unsafe fn RESERVED(st: &mut St, o: WideOps) -> Ctl {
                // SAFETY: as above.
                unsafe { reserved(st, o) }
            }
        }

        /// Handlers of the step-reenter table.
        #[expect(non_snake_case, reason = "handlers are named after their opcodes")]
        mod stepping {
            use super::*;

            $( stepping_handler!($name, ops::$name); )*
            stepping_handler!(RESERVED, reserved);
        }

        /// The threaded dispatch table: one handler per opcode byte, reserved bytes raise.
        pub static THREADED: [Entry; 256] = {
            let mut table = [Entry(threaded::RESERVED); 256];
            $( table[$num] = Entry(threaded::$name); )*
            table
        };

        /// The step-reenter dispatch table (`--step-reenter` with the threaded driver).
        pub static STEPPING: [Entry; 256] = {
            let mut table = [Entry(stepping::RESERVED); 256];
            $( table[$num] = Entry(stepping::$name); )*
            table
        };

        /// The `--cache-stats` table: every byte counts, then runs its threaded handler.
        pub static COUNTING: [Entry; 256] = [Entry(counting); 256];

        /// The `--deopt-stress` table: quickened bytes run their canonical opcode at random.
        pub static STRESS: [Entry; 256] = {
            let mut table = [Entry(threaded::RESERVED); 256];
            $( table[$num] = Entry(if is_quickened($num) { stressed } else { threaded::$name }); )*
            table
        };

        /// The `loop { match }` driver from `st` (whose `pc` is the first instruction).
        /// With `STEP` it leaves after one instruction with [`STEP_EXIT`]; `MODE` is
        /// [`PLAIN`], [`COUNT`] or [`DEOPT`].
        ///
        /// # Safety
        /// As [`execute`].
        pub unsafe fn run_match<const STEP: bool, const MODE: u8>(initial: St) -> u64 {
            // A local copy: the parameter lives behind a pointer, the copy can live in
            // registers. Only spill copies of it are passed to out-of-line code.
            let mut st = initial;
            loop {
                // SAFETY: as for the threaded handlers.
                let ctl = unsafe {
                    // A bail re-runs the instruction from its start in its frame: no state but
                    // these two words needs to survive the fast body (D8).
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
                                ctl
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
                            ctl
                        }
                        Ctl::Exit(POLL_AFTER) => {
                            let mut spill = st;
                            let ctl = poll_spilled(&mut spill);
                            st = spill;
                            ctl
                        }
                        Ctl::Raise => {
                            let mut spill = st;
                            let ctl = settle_spilled(&mut spill, Ctl::Raise);
                            st = spill;
                            ctl
                        }
                        exit => exit,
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
                let ctl = match byte {
                    $( $num => generic_body::$name(st), )*
                    _ => generic_body::RESERVED(st),
                };
                settle(st, ctl)
            }
        }

        /// Runs a `WIDE`-prefixed instruction: the core opcode's body with wide operands.
        /// `start` is the prefix's address; `st.ins` is the prefix and `st.pc` the core word.
        ///
        /// # Safety
        /// `st` is a running handler's state at a `WIDE` prefix of verified code.
        #[cold]
        #[inline(never)]
        pub unsafe fn run_wide(st: &mut St, start: *const Ins) -> Ctl {
            let prefix = st.ins;
            // SAFETY: the verifier guarantees a core word follows every prefix.
            let core = unsafe { st.fetch() };
            st.ins = core;
            let o = WideOps::new(Wide::new(prefix, core), start);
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

/// Runs bytecode from `pc` in the frame at `base` with the thread's driver until a handler
/// leaves (`Ctl::Exit`): returns the exit word. Re-enters after every [`STEP_EXIT`], so the
/// whole interpreter state between instructions is `(th.pc, th.base)`, the frames and the
/// heap (D7).
///
/// # Safety
/// `th` is a live `VmThread`'s thread; the frame at `base` is complete and `pc` is an
/// instruction start of its function's code.
pub unsafe fn execute(th: *mut Thread, mut pc: *const Ins, mut base: *mut Value) -> u64 {
    let vm = th.cast::<VmThread>();
    loop {
        // SAFETY: caller contract; the configuration and table are read between
        // instructions, when nothing else uses the state.
        let word = unsafe {
            let kbase = kbase_of(base);
            let config = *(*vm).config();
            match config.driver {
                Driver::Threaded => {
                    let table = (*vm).dispatch_table();
                    let ins = pc.read();
                    ((*table.add(usize::from(ins.op_byte()))).0)(
                        pc.add(1),
                        base,
                        kbase,
                        table,
                        th,
                        ins,
                    )
                }
                Driver::Match => {
                    let st = St {
                        pc,
                        base,
                        kbase,
                        th,
                        ins: Ins::from_bits(0),
                    };
                    let mode = if config.cache_stats {
                        COUNT
                    } else if config.quicken == Quicken::DeoptStress {
                        DEOPT
                    } else {
                        PLAIN
                    };
                    match (config.step_reenter, mode) {
                        // Execution counts are not collected under step-reenter (caches.md §5).
                        (true, DEOPT) => run_match::<true, DEOPT>(st),
                        (true, _) => run_match::<true, PLAIN>(st),
                        (false, COUNT) => run_match::<false, COUNT>(st),
                        (false, DEOPT) => run_match::<false, DEOPT>(st),
                        (false, _) => run_match::<false, PLAIN>(st),
                    }
                }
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
