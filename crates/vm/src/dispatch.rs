//! The drivers (PLAN.md §2.7, D1, D6): every handler body in [`crate::ops`] wrapped three
//! ways, all generated from `abi::for_each_op!`:
//!
//! - [`THREADED`]: one `extern "rust-preserve-none"` handler per opcode taking
//!   `(pc, base, kbase, dispatch, th, ins)`. It runs the body, settles a `Ctl::Raise` with
//!   the unwinder, then `become`s the next instruction's handler through `dispatch` (the
//!   thread's copy of the table, so hooks can rewrite entries in place, D6).
//! - [`STEPPING`]: the same bodies, but after every instruction the handler publishes
//!   `th.pc`/`th.base` and leaves the driver with [`STEP_EXIT`]; [`execute`] rebuilds `KBASE`
//!   from the frame's function and re-enters. Used by `--step-reenter` (§2.10 item 2).
//! - [`COUNTING`] (`--cache-stats`): every entry counts the executed opcode byte, then
//!   `become`s the [`THREADED`] handler, which continues through the counting table.
//! - [`STRESS`] (`--deopt-stress`): the quickened bytes' entries flip the thread's seeded coin
//!   and run either the quickened handler or its canonical opcode's handler (same operands),
//!   so every quickened instruction's canonical fallback is exercised mid-stream.
//! - [`run_match`]: the `loop { match }` driver, instantiated for the step-reenter exit and for
//!   the plain, counting and stress modes ([`PLAIN`], [`COUNT`], [`DEOPT`]).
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
use crate::operand::{Narrow, Operands, WideOps};
use crate::ops;
use crate::slow::{invalid_opcode, slow};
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

/// One threaded handler: body, unwinder, then `become` the next handler.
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
            let o = Narrow::of(&st);
            // SAFETY: drivers enter with verified code and a live frame, every body leaves
            // `st` at an instruction boundary of verified code, and `dispatch` has an entry
            // for every opcode byte.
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
        /// Handlers of the normal threaded table.
        #[expect(non_snake_case, reason = "handlers are named after their opcodes")]
        mod threaded {
            use super::*;

            $( threaded_handler!($name, ops::$name); )*
            threaded_handler!(RESERVED, reserved);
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
        pub unsafe fn run_match<const STEP: bool, const MODE: u8>(mut st: St) -> u64 {
            loop {
                // SAFETY: as for the threaded handlers.
                let ctl = unsafe {
                    st.ins = st.fetch();
                    let o = Narrow::of(&st);
                    let mut byte = st.ins.op_byte();
                    if MODE == COUNT {
                        count_execution(st.th, byte);
                    } else if MODE == DEOPT {
                        byte = stress_byte(st.th, byte);
                    }
                    let ctl = match byte {
                        $( $num => ops::$name(&mut st, o), )*
                        _ => reserved(&mut st, o),
                    };
                    settle(&mut st, ctl)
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
                    $( $num => ops::$name(st, o), )*
                    _ => reserved(st, o),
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
