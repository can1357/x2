//! The trace recorder (`docs/contracts/jit-ir.md` §3.5, ADR 0061): the core of
//! LuaJIT's `lj_record.c` on x2's interpreter.
//!
//! **Hooks.** A hot loop's trip hands its anchor to [`TraceRecorder`] (the engine's
//! [`TraceCompiler`]), which starts a [`Recorder`] and switches the thread to the recording
//! dispatch state. From then on every instruction of the loop frame passes through
//! [`RecordSink::before`] (operands are read and type-guarded from the slots as they are
//! before the instruction runs) and, once the interpreter ran it, [`RecordSink::after`]
//! (outcomes the trace specialises on: branch direction, comparison results, whether integer
//! arithmetic stayed in range).
//!
//! **Slot map** (LuaJIT `J->slot`): one IR reference per frame slot relative to the loop
//! frame's BASE. The first typed read of a slot emits `SLOAD` with a type guard on the value's
//! runtime kind ([`Recorder::get`]); values the trace only moves are loaded unguarded as `val`
//! ([`Recorder::get_val`]) and unboxed (guarded) when a typed use appears. Slots holding `True`,
//! `False` or `None` read as the constants after a guard on the exact value. Inlined frames
//! get a base offset into the same slot space ([`Recorder::baseslot`]).
//!
//! **Snapshots.** Every guard of one bytecode instruction shares one snapshot of the state
//! before the instruction (taken lazily at the first guard, LuaJIT's `needsnap`): the slots the
//! trace changed that are live at the instruction (`compiler::live_sets`), an unmodified
//! `SLOAD` of its own slot left out. A snapshot's exit re-executes the instruction in the
//! interpreter. Slot writes of an instruction come after its guards.
//!
//! **Ending** (LuaJIT `lj_record_stop` and its aborts): control back at the header in the loop
//! frame closes the trace with a snapshot at the header and a `POLL` guard (the loop
//! optimiser later adds `LOOP`, the copied body and the `PHI`s); an exception, leaving the loop
//! body or the loop frame, an inner loop, entering a Python frame, a nested driver, an
//! unsupported instruction (coroutines) or [`MAX_INSTRUCTIONS`] instructions abort it.
//! Instructions without a lowering run in the interpreter through `CALLG` ([`generic`]).

mod access;
mod arith;
mod calls;
mod case_eq;
mod consume;
mod control;
mod coro;
mod divisor;
mod encode_len;
mod fill;
mod fixed_dict;
mod format_length;
mod fresh_function;
mod generic;
pub(crate) mod header;
mod inherit;
pub(crate) mod iter;
mod iter_first;
mod job;
mod join;
mod js;
mod js_locals;
mod map_sum;
mod set_probe;
mod slice_use;
mod split_count;
mod split_join;
mod str_order;
mod table_iter;
mod unstable;

use core::any::Any;
use core::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use abi::{
    CALLER_BASE_SLOT, CallerBase, Ctl, FRAME_HEADER_SLOTS, FUNC_SLOT, FrameInfo, FrameKind,
    FrameRet, INFO_SLOT, Ins, Kind, Op, Operands, RET_SLOT, Role, St, Thread, Value, Wide,
};
use compiler::opflags::{
    JS_BR_CMP_CONST, JS_BR_IF_TRUE, JS_OP_INSTANCEOF, JS_UNARY_BOOL, JS_UNARY_NOT,
    JS_UNARY_TOSTRING, RAISE_EXC, RAISE_JS, YIELD_DELEGATED,
};
use compiler::{CodeFlags, ExceptionEntry, Intrinsic, LiveSets};
use gc::Roots;
use objects::Gc;
use objects::string::Str;
use vm::VmThread;
use vm::code::Code;
use vm::cpu_profile::Charge;
use vm::function::{Function, frame_function};
use vm::generator::{AnyGen, GenKind, GenState, INFO_FEED_RESUMER};
use vm::jit_api::{AnchorKind, JSTITCH, JitEngine, RecordSink, is_anchor};
use vm::js_runtime;
use vm::quicken::core_word;
use vm::state::{JIT_DUMP_IR, JIT_DUMP_TRACE};

use crate::engine::{Engine, Knobs, TraceCompiler, TraceStart};
use crate::ir::ops::{SLOAD_I32, SLOAD_PARENT, SLOAD_TYPECHECK, XLOAD_VALUE, XLOAD_WIDTH};
use crate::ir::{
    Field, FrameData, IrBuf, IrIns, IrOp, IrRef, IrType, REF_BIAS, SNAP_SYNC, SnapEntry, dump,
    verify,
};
use crate::opt::loop_::{self, LoopError};
use crate::opt::mem::Mem;
use crate::opt::{Folded, Opt, OptFlags};
use crate::opt::{dce, narrow, pair, sink};

pub use crate::trace::Abort;
use crate::trace::SampleSite;
pub(crate) use divisor::refuse as refuse_divisor;
pub(crate) use js::control::array_items_left;

/// The result of a recording step: an [`Abort`] stops the recording.
pub type RecResult<T> = Result<T, Abort>;

/// Bytecode instructions after which a recording aborts (`trace too long`).
pub const MAX_INSTRUCTIONS: u32 = vm::record::MAX_INSTRUCTIONS;

/// The instruction being recorded, decoded from the canonical words.
#[derive(Clone, Copy, Debug)]
pub struct Insn {
    /// The canonical opcode.
    pub op: Op,
    /// The form in place in the execution copy (`op` when the byte is not an opcode).
    pub form: Op,
    /// Field A.
    pub a: usize,
    /// Field B (0 for AD instructions).
    pub b: usize,
    /// Field C (0 for AD instructions).
    pub c: usize,
    /// Field D, unsigned (0 for ABC instructions).
    pub d: u32,
    /// Field D sign-extended, or the X word as a jump displacement for instructions whose X
    /// word is a jump; 0 otherwise.
    pub sd: i64,
    /// The X word's bits (0 when the instruction has none).
    pub x: u32,
    /// Word offset of the instruction's first word (the `WIDE` prefix when there is one).
    pub pc: u32,
    /// Word offset of the next instruction.
    pub next: u32,
}

impl Insn {
    /// The word offset a jump of this instruction lands on.
    pub const fn target(&self) -> u32 {
        (self.next as i64 + self.sd) as u32
    }
}

/// True for the byte of a Python arithmetic opcode (`0x70..=0xbc` with a low nibble of at
/// most `0x0c`): the `JavaScript` opcodes in the gaps (`0x7d..=0x7f`, `0x8d..=0x8f`, …) are not.
pub(crate) const fn is_arith_byte(byte: u8) -> bool {
    matches!(byte, 0x70..=0xbc) && (byte & 0x0f) <= 0x0c
}

/// What [`RecordSink::after`] still has to record for the instruction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Pending {
    /// Nothing: `before` recorded it completely.
    Done,
    /// A control-flow or move instruction ([`control::after`]).
    Control,
    /// Arithmetic, unary or comparison ([`arith::after`]).
    Arith,
    /// `ITER_NEXT`: the loop's jump must have been taken.
    IterNext,
    /// `ITER_NEXT` recorded as exhausted (`iter::iter_next` proved it): control must fall
    /// through to the next instruction.
    IterEnd,
    /// A `JavaScript` comparison, truth test, `typeof` or branch ([`js::after`]).
    Js,
}

/// How `after` turns the operands `before` prepared into guards.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    /// Nothing prepared.
    None,
    /// The truth of the operand is known (a constant or a kind that is always true).
    Known(bool),
    /// The operand is true when `x != y` (`y` the zero of its type).
    Test,
    /// A numeric comparison or operation on `int` operands (`flt` false) or `flt` ones.
    Numeric {
        /// Both operands are `flt`.
        flt: bool,
    },
    /// An identity comparison of the boxed operands.
    Identity,
    /// An identity comparison of the boxed operands that holds when they differ: `!=` settled
    /// by the identity fallback (`arith::guard_identity_equality`).
    Distinct,
    /// A binary operator on ints beyond the immediate range: the boxed operands go to the
    /// big-int lowering (`access::int_binary`).
    BigInt,
    /// Exact low and high result words. `magnitude` is an optional u32 header word:
    /// zero for signed i128, two for a positive product above i128::MAX.
    IntWords { magnitude: Option<IrRef> },
    /// `**` with a `float` base of these bits when the recording met it (`arith::flt_pow`
    /// decides by it whether the inline half-integer power applies).
    Power(u64),
    /// The `JavaScript` truth of a float: its magnitude `x` is ordered and greater than
    /// `y` (zero). Both signs of zero and `NaN` are false.
    FloatTruth,
}

/// The operands `before` prepared for `after`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Scratch {
    /// First operand.
    pub(crate) x: IrRef,
    /// Second operand.
    pub(crate) y: IrRef,
    /// How to use them.
    pub(crate) mode: Mode,
}

impl Scratch {
    /// Nothing prepared.
    const EMPTY: Self = Self {
        x: IrRef::NONE_OPERAND,
        y: IrRef::NONE_OPERAND,
        mode: Mode::None,
    };
}

/// How [`Recorder::before`] or [`Recorder::after`] ended.
enum Step {
    /// Recorded; the caller runs the instruction (from `before`) or continues (from `after`).
    Record,
    /// Not recorded (it runs inside the instruction being recorded).
    Skip,
    /// The recording ends.
    Stop(End),
}

/// How a recording ended.
enum End {
    /// The loop closed: the trace is complete.
    Closed,
    /// Given up.
    Abort(Abort),
}

/// A complete recording, for the backend.
#[derive(Debug)]
pub struct Finished {
    /// The trace's IR.
    pub ir: IrBuf,
    /// The anchor it was recorded from.
    pub start: TraceStart,
    /// The heap values its IR embeds (`KOBJ` constants), to root for the trace's life.
    pub roots: Vec<Value>,
    /// The loop frame's slots (`Value` bits, `framesize` of them) when the recording
    /// started: the state the recorded iteration started from.
    pub entry_slots: Vec<u64>,
    /// The loop frame's slots when the loop closed: the state after the recorded iteration.
    pub exit_slots: Vec<u64>,
    /// The recorded iteration before loop optimisation: ends with the loop snapshot and the
    /// `POLL`, exiting to the header (equal to `ir` when the loop optimisation failed).
    pub plain: IrBuf,
    /// Why the loop optimisation failed (`ir` is then the plain trace), `None` when `ir` loops
    /// or is a side trace.
    pub loop_error: Option<LoopError>,
    /// The highest slot extent (exclusive, relative to the loop BASE) an inlined frame
    /// reached, its next frame's header words included: the trace entry checks the stack for
    /// it, with the snapshots' extents.
    pub max_top: u32,
    /// The deepest inline depth reached: the trace entry checks the recursion limit for it.
    pub max_frames: u32,
    /// The first snapshot in effect in the loop body (the loop snapshot, which covers `LOOP`
    /// and the body's first instructions); exits through lower snapshots leave in the
    /// pre-roll. `None` without `LOOP`.
    pub body_snap: Option<u32>,
    /// How the trace ends.
    pub link: Link,
    /// Inner loops unrolled into a root loop trace (`(code, header)`), so a hot exit inside
    /// one retires the flattened nest even when the inner loop never handed its trip over.
    pub unrolled_inners: Vec<(Gc<Code>, u32)>,
}

/// How a finished trace ends (jit.md §14; LuaJIT's link types).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Link {
    /// The trace loops (`LOOP`): it has no tail.
    Loop,
    /// The last snapshot is at an instruction of the root frame, without frame markers (a
    /// side trace's anchor or start, an entry trace's loop header, a loop trace whose loop
    /// optimisation failed): the tail links to the trace anchored there, if any, else exits
    /// to the interpreter.
    Stop,
    /// The last snapshot is at the root frame's `RETURN` (`LJ_TRLINK_RETURN`): the tail exits
    /// and the interpreter returns.
    Return,
    /// Up-recursion (`LJ_TRLINK_UPREC`): the last snapshot is at word 1 of the trace's own
    /// function in a new innermost inlined frame (depth >= 1); the tail materialises the
    /// frames and continues at the trace's own entry with that frame's base.
    UpRec,
    /// The trace ends before a call it does not record through (`LJ_TRLINK_STITCH`, jit.md
    /// §15): the last snapshot is the state before the call, the tail exits to the
    /// interpreter, and the word offset given (the instruction after the call, same frame)
    /// is the continuation where a stitch trace starts.
    Stitch(u32),
    /// A cross-frame link (jit.md §14.1, a generalised [`Link::UpRec`]): the final
    /// snapshot is at the innermost callee's entry or compiled loop header. The tail
    /// materialises the frames and enters the given trace with the callee's BASE.
    Call(u32),
    /// A return into a caller whose resume pc has a live trace (jit.md §14.1, LuaJIT
    /// `LJ_TRLINK_DOWNREC` across traces): the last snapshot is at the caller's resume pc with
    /// slots relative to the caller's base, the result in its `ret_dst`; the tail pops the frame
    /// and jumps to `target`.
    DownRec {
        /// The caller's trace; 0 for this trace's own start (the caller resumes at it).
        target: u32,
        /// The caller's base is `k` slots below this frame's (the call window).
        k: u32,
    },
    /// A return to an instruction that cannot carry a trace anchor (jit.md §14.1): the tail
    /// pops the frame and exits through the final snapshot in the caller's frame.
    DownExit {
        /// The caller's base is `k` slots below this frame's (the call window).
        k: u32,
        /// The caller's code.
        code: Gc<Code>,
    },
    /// A generator call link (jit.md §11 "Generator recursion"): the trace's last IR is the
    /// `gen_push` helper, which pushed a generator's `GEN` frame above the loop frame and set
    /// `th.base` to it; the last snapshot holds loop-frame slots only. The tail writes it
    /// relative to the current BASE, then `BASE := th.base`, and jumps to the given trace (a
    /// loop trace of the generator's code at its resume pc).
    GenCall(u32),
    /// A job-ending tail (jit.md §15.1): the trace's last IR is a helper call that ended the
    /// job of the root frame, a JS coroutine's job frame, at its own `await` or `return`
    /// (`record::job`), guarded by the last snapshot (the helper's decline, before that
    /// instruction). The tail writes nothing back and branches to the address the helper
    /// returned: the next job's trace, its frame active at the same BASE, or the return to
    /// the job driver. The word offset is the await's resume point, a stitch point.
    JobEnd(Option<u32>),
}

/// What turns a finished recording into an installed trace: optimisation and assembly.
pub trait Backend {
    /// Optimises and assembles `trace` and installs it through [`Engine::install_trace`];
    /// its trace id.
    ///
    /// # Errors
    /// The abort that gave the trace up.
    fn install(&self, engine: &Engine, trace: Finished) -> Result<u32, Abort>;
}

/// Most back edges a recording follows to one loop header without a trace (LuaJIT's `loopunroll`).
///
/// The count is per loop: a short inner loop entered again in each iteration of the loop
/// around it gets the full count; the trace's length bounds the total.
pub const LOOP_UNROLL: u32 = 15;

/// Back edges a side trace follows to the header of an untraced loop outside its root's
/// loop before it stops there for that loop's own root trace (`Recorder::step`'s
/// `short_untraced`): a loop of one or two passes per arrival through an exit is covered, a
/// longer one gets its root trace.
pub const OUTER_LOOP_UNROLL: u32 = 2;

/// Most iterations of a small counted root loop the strip unroll records in one group.
const STRIP_GROUP: usize = 4;
/// Instructions a strip group may record before its last iteration starts.
const STRIP_BUDGET: usize = 48;
/// FNV-1a over instruction addresses: a recorded iteration's path ([`strip_admits`]).
const STRIP_PATH_SEED: u64 = 0xcbf2_9ce4_8422_2325;
const STRIP_PATH_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Whether the strip unroll records another iteration of a root loop whose recorded
/// iterations went the paths `paths` (one or more) in `count` instructions.
///
/// The loop optimisation copies the whole group as the loop body, so the group must hold a
/// whole number of periods of the paths: a branch on `i & 1` recorded three times gives a
/// body whose first copy expects the parity the pre-roll's first iteration had, which the
/// fourth iteration never has. The period is the shortest one the recorded paths repeat
/// with; the group grows to the next multiple of it, up to [`STRIP_GROUP`], when every
/// iteration but its last fits [`STRIP_BUDGET`] at the recorded average. A group past its
/// budget estimate that is not yet a whole number of periods completes within twice the
/// budget.
fn strip_admits(paths: &[u64], count: u32) -> bool {
    let done = paths.len();
    if done == 0 {
        return false;
    }
    let period = (1..=done)
        .find(|&p| (p..done).all(|i| paths[i] == paths[i - p]))
        .unwrap_or(done);
    let whole = done % period == 0;
    let target = if whole { done + period } else { done.div_ceil(period) * period };
    if target > STRIP_GROUP {
        return false;
    }
    let count = count as usize;
    if !whole {
        return count <= 2 * STRIP_BUDGET;
    }
    (target - 1) * count <= STRIP_BUDGET * done
}

/// Most identity guards a recording emits to forward loads ([`Recorder::tell_apart`]).
pub const IDENTITY_GUARDS: usize = 128;

/// The abort of a loop whose identity guards ([`Recorder::tell_apart`]) are not loop
/// invariant: the engine records it without them at its next trip.
pub const VARYING_IDENTITY: &str = "identity guard varies in the loop";

/// The abort of a loop root recorded from the `UNPACK` at its header whose own `ITER_NEXT`
/// then fused the row past that `UNPACK` (the site quickened during the recording): the
/// interpreter no longer reaches the header, so the engine re-arms the word after it, where
/// fused loops are anchored, to trip at the next back edge (no penalty).
pub const FUSED_HEADER: &str = "loop header fused into its ITER_NEXT";

/// The abort of a root loop recording that reaches the anchor of a loop nested in its own,
/// with a live trace, which every iteration of its loop passes: such a root would only hand
/// each iteration on to that trace. The engine gives the header up at once; the inner
/// trace's exits record the rest of the outer body back to its anchor instead (one
/// transition per outer iteration).
pub const ENTERS_INNER_TRACE: &str = "outer loop runs into its inner loop's trace";

/// A root loop recording that entered with a slot holding a constant-typed value (a bool,
/// `null`) its iteration replaced (`record::unstable`): recorded once more, from another
/// iteration, before the trace stays a plain one.
pub const UNSTABLE_ENTRY: &str = "loop entered with a value its iterations change";

/// Why a recording entering a code without live sets ends: the analysis refuses it, or it is
/// too large for one (`compiler::MAX_SET_WORDS`). The engine gives such a start up at once.
pub const NO_LIVE_SETS: &str = "no live sets";

/// `FrameData` flag bit 15 (jit-ir.md §5.2) marking an inlined `CONT` frame.
///
/// Its return word has `FrameKind::Cont` and the other flag bits are its `FrameInfo` flags.
/// Interpreter `FrameInfo` flags of the frames a trace inlines never use bit 15.
pub const FRAME_CONT: u16 = 0x8000;

/// Saved words a constructor continuation keeps below its header (`None`, then the instance).
const INIT_SAVED_SLOTS: usize = 2;

/// Saved words a `CONT_CONTEXT` frame keeps below its header (the previous context).
const CONTEXT_SAVED_SLOTS: usize = 1;

/// Saved words a `CONT_FILTER` frame keeps below its header (the item the predicate tests).
const FILTER_SAVED_SLOTS: usize = 1;

/// Saved words a `CONT_WITH_ENTER` frame keeps below its header (the bound `__exit__`).
const WITH_ENTER_SAVED_SLOTS: usize = 1;

/// The `map`/`filter` step an inlined frame's function runs for (`vm::dunder::iter_call`):
/// the interpreter's `CONT_MAP` or `CONT_FILTER` frame above the loop's `ITER_NEXT`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IterCallKind {
    /// `map(f, it)`: the result is the loop's item.
    Map,
    /// `filter(f, it)`: the item (the frame's saved word) when the result is true, else the
    /// `ITER_NEXT` again.
    Filter,
}
/// Generators a recording tells apart from the ones it resumes later
/// (`Recorder::push_gen_frame`): each pair costs a guard.
const RESUMED_MAX: usize = 4;

/// Most share (percent) of a trace's recorded instructions that may be `CALLG` steps, each
/// weighted [`CALLG_WEIGHT`]; a trace beyond it is not installed (`mostly fallback`;
/// `X2_JIT_CALLGMAX` overrides it).
///
/// With [`CALLG_WEIGHT`] 4 a root or entry trace is refused when its other instructions number
/// fewer than 4 per step.
pub const CALLG_MAX_PERCENT: u64 = 50;

/// Weight of one `CALLG` step against one natively recorded instruction in the
/// [`CALLG_MAX_PERCENT`] share (the cost of its nested stepping run).
pub const CALLG_WEIGHT: u64 = 4;

/// Most inlined frames a trace holds (LuaJIT `LJ_MAX_JFRAME` plays this role): room for a
/// chain of async functions and the wrappers between them (an event's dispatch through a
/// runner, a context scope and a timeout race is 12 deep). What bounds a trace's size is its
/// instruction budget and the spill area, not this count.
pub const MAX_INLINE_DEPTH: usize = 16;

/// Most frames of one function active at once on the inline stack, the loop frame included
/// (LuaJIT's `recunroll`, which is 2): deeper recursion ends the recording.
///
/// With 5, a trace covers the four bottom levels of a tree recursion without a frame (ADR
/// 0162): on x86-64, 3 against 2 took `fib` from 3108 M to 1964 M instructions and
/// `binary_trees` from 2003 M to 1569 M; on arm64, 5 against 3 takes binarytrees 15 13 %
/// (Python) and 7 % (JavaScript) fewer cycles. 6 and more cost more in compilation and code
/// than they save (the paths double with each level).
pub const MAX_RECURSION: usize = 5;

/// Most bytecode instructions the interpreter may run nested inside one recorded instruction.
///
/// That is a `CALLG` of a native consumer stepping a generator or calling a Python function, all of
/// it under the recording dispatch, where no trace is entered): past it the recording ends and
/// the nested run goes on at full speed.
pub const NESTED_MAX: u32 = 50_000;

/// The inline-stack depth of an entry trace's own function at which a self call closes the trace.
///
/// The root frame counts, so 5 means the fifth self call: a pass inlines four levels below the
/// root and closes with an up-recursion link. With 1, the root's base-case exit is taken before
/// the return continuations have traces, which leaves every call to the interpreter. A self
/// call below this depth is inlined in every kind of trace ([`MAX_RECURSION`]).
pub const UPREC_DEPTH: usize = 5;

/// Where the result of a frame pushed above the current frame's top goes
/// ([`Recorder::push_above_frame`], the interpreter's `frame::AfterCall`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AboveResult {
    /// Into the caller's register (a `PY` frame with this `ret_dst`).
    Write(usize),
    /// Nowhere (a `CONT` frame with `CONT_DISCARD`: a property setter, `__setitem__`).
    Discard,
    /// An operator's special method (`vm::dunder::operator_step`): a `CONT_OPERATOR` frame
    /// with these `FrameInfo` flags keeping the operands `a` and `b` in its two saved words.
    /// Its `RETURN` guards a result other than `NotImplemented` (an exit re-runs the `RETURN`
    /// in the interpreter, whose continuation goes on with the protocol) and writes `dst`.
    Operator {
        /// The instruction's destination register.
        dst: usize,
        /// The frame's `FrameInfo` flags.
        flags: u16,
        /// The left operand.
        a: IrRef,
        /// The right operand.
        b: IrRef,
    },
    /// The Python callable of `Context.run` (ADR 0121): a `CONT_CONTEXT` frame keeping the
    /// context current before the call in its saved word; its `RETURN` exits the context
    /// (`CONTEXT_EXIT`) and writes `dst`.
    Context {
        /// The instruction's destination register.
        dst: usize,
        /// The context current before the call (`CONTEXT_ENTER`'s result).
        previous: IrRef,
    },
    /// The Python function of a `map`/`filter` step (`vm::dunder::start_iter_call`): a
    /// `CONT_MAP` or `CONT_FILTER` frame on the item (the args), the filter's keeping the item
    /// in its saved word; its `RETURN` makes the loop's item (to `dst`) and takes the back
    /// edge, or (a false predicate) runs the `ITER_NEXT` again.
    IterCall {
        /// The `ITER_NEXT`'s A.
        dst: usize,
        /// Which step.
        kind: IterCallKind,
    },
    /// The listener of `EventEmitter.prototype.emit` (`vm::emit`): a `CONT_EMIT` frame with
    /// these `FrameInfo` flags, the receiver and the arguments read from the caller's call
    /// window; its `RETURN` guards a nullish result (else the interpreter's continuation
    /// runs `addCatch`) and writes `true` to `dst`.
    Emit {
        /// The call's A.
        dst: usize,
        /// The frame's `FrameInfo` flags.
        flags: u16,
    },
    /// A context manager's Python `__enter__` (`vm::dunder::start_with_enter`): a
    /// `CONT_WITH_ENTER` frame keeping the bound `__exit__` in its saved word; its `RETURN`
    /// writes the exit to `dst` and its result to `dst + 1`.
    WithEnter {
        /// The `WITH_ENTER`'s A.
        dst: usize,
        /// The bound `__exit__`.
        exit: IrRef,
    },
}

/// How an inlined frame's parameters are bound.
#[derive(Clone, Copy)]
enum Binding<'a> {
    /// In the caller's call window at this slot (the interpreter's call handlers).
    Window(usize),
    /// Above the caller's top, from these refs (`frame::enter_py_above`).
    Above(&'a [IrRef], AboveResult),
}

/// The caller a return link goes to ([`Recorder::return_target`]).
struct ReturnTarget {
    /// The return link for the caller's resume pc.
    link: Link,
    /// The caller's base is `k` slots below the returning frame's.
    k: u32,
    /// The returning frame's return word.
    ret_bits: u64,
    /// The caller's code.
    code: Gc<Code>,
    /// The caller's resume pc (a word offset in `code`).
    resume: u32,
    /// The caller register the result goes to.
    ret_dst: usize,
    /// The returning frame is a class call's `__init__` (`CONT_INIT`): its result must be
    /// `None`, and the call's value is the instance kept below its header.
    init: bool,
    /// The `PY` frame must hand any frame object off through the interpreter.
    guard_frame_object: bool,
    /// The returning frame is a generator's `GEN` frame resumed by a `SEND`: its info word,
    /// guarded, and its object is finished before the frame goes.
    gen_info: Option<u64>,
}

/// A caller's continuation links to its live trace, or exits at an anchorless instruction.
fn return_link(code: Gc<Code>, resume: u32, k: u32, target: Option<u32>) -> Option<Link> {
    match target {
        Some(target) => Some(Link::DownRec { target, k }),
        None if crate::engine::anchorless(code, resume) => Some(Link::DownExit { k, code }),
        None => None,
    }
}

#[derive(Clone, Copy)]
enum ConstructorReturn {
    Python(IrRef),
    JavaScript(IrRef),
}

/// An inlined callee with loops of its own whose recording links to its entry trace `id`
/// should its path reach a loop ([`Recorder::close_loop_link`]).
struct LoopLink {
    /// The frame count with the callee's frame pushed.
    depth: usize,
    id: u32,
    /// The first IR ref and the slot map at the callee's `ENTER`.
    point: Option<(IrRef, Vec<IrRef>)>,
    /// The instruction before `point` then: the IR below `point` is still the one recorded
    /// up to the callee's `ENTER` while it is unchanged (no rollback below `point` since).
    before: Option<IrIns>,
    /// The callee's frame (function, base slot, return pc): still the frame at `depth`.
    frame: (Value, usize, u32),
    /// The recording's instruction count at `point`: past [`LOOP_LINK_BUDGET`] more inside
    /// the callee, the recording links instead.
    count: u32,
}

/// A plain call made inside inlined frames by a recording that has no loop-frame call to end
/// before (a side trace that starts inside inlined frames, [`Recorder::seed_frames`]): a
/// failure deeper inside the callee (a loop it cannot record through, `new CodeRuns(src)`
/// under `lexToNested`'s side traces) rolls back to the call and ends the trace there, the
/// caller frames written back, so the interpreter makes the call
/// ([`Recorder::close_before_call`]); without it the whole side trace was given up.
struct CallPoint {
    /// The frame count with the callee's frame pushed (at least 2: the caller is inlined).
    depth: usize,
    /// The caller's call instruction, which the interpreter executes again.
    call_pc: u32,
    /// The first IR ref and the slot map at the start of the call instruction, before its
    /// binder wrote the callee's parameters over the call window ([`Recorder::call_start`]).
    point: (IrRef, Vec<IrRef>),
    /// The instruction before `point` then (as [`LoopLink::before`]).
    before: Option<IrIns>,
    /// The callee's frame (function, base slot, return pc): still the frame at `depth`.
    frame: (Value, usize, u32),
}

/// Most instructions a recording follows inside a callee with loops and an entry trace
/// ([`LoopLink`]) before it links to that entry trace instead: the early return of a cache
/// check takes a few, while a long path through a large function only grows the trace
/// (side traces of the Markdown table painter grew to 16 KB).
pub const LOOP_LINK_BUDGET: u32 = 48;

/// Most instructions a recording follows inside such callees in all ([`LOOP_LINK_BUDGET`]
/// each): copies of an unrolled loop body that each inline one (a cold stitch trace through a
/// 50-row paint loop grew to 600 exits and 32 KB) link once they add up past it.
pub const LOOP_LINK_TOTAL: u32 = 4 * LOOP_LINK_BUDGET;

/// An inlined frame while recording (LuaJIT's frame link in the slot map): the callee's
/// header data, and the caller's state to restore when the callee returns.
/// The call that started an inline JS async function body ([`InlineFrame::eager`]).
#[derive(Clone, Copy)]
struct EagerCall {
    /// The call's window (its B): the coroutine is kept in the window's spare header word
    /// (`vm::generator::task_saved_slot`) while the body's frame runs.
    window: usize,
    /// The `FrameInfo` flags of the `GEN` frame `resume_for_js_call` pushes for the call.
    flags: u16,
    /// The coroutine is not made yet: nothing can observe it while the body runs on the
    /// trace, so it is made where the body first suspends ([`Recorder::eager_yield`]) or by
    /// the exit that rebuilds the frame (`trace::EAGER_LAZY`); a body that returns without
    /// suspending never has one.
    lazy: bool,
}

struct InlineFrame {
    /// The callee's BASE relative to the loop BASE.
    base_slot: usize,
    /// Actual closure, restored into FUNC_SLOT when dynamic.
    function: IrRef,
    /// Non-generator frame marker: the static function or the dynamic closure's fixed code.
    marker: IrRef,
    /// The callee function.
    value: Value,
    /// The caller's resume pc: the word after the call (a word offset in the caller's code).
    ret_pc: u32,
    /// The caller register that receives the result.
    ret_dst: u16,
    /// `FrameInfo.nargs` of the callee frame.
    nargs: u16,
    /// The caller's code.
    caller_code: Gc<Code>,
    /// Live sets of the caller's code.
    caller_live: std::sync::Arc<LiveSets>,
    /// The caller's base in the slot map.
    caller_baseslot: usize,
    /// The caller's BASE.
    caller_base: *mut Value,
    /// The word offset of the caller's previous instruction.
    caller_last: Option<u32>,
    /// A class/function construction continuation and its newly allocated receiver.
    instance: Option<ConstructorReturn>,
    /// For an inlined generator body (jit-ir.md §5.8): the generator object. Its slots live in
    /// the object's image, not on the value stack; `ret_pc` is the consumer's `ITER_NEXT`, which
    /// exits re-execute.
    generator: Option<IrRef>,
    /// A frame pushed above its caller's top whose result is dropped (a `CONT_DISCARD` frame).
    discard: bool,
    /// An operator's `CONT_OPERATOR` frame: its `FrameInfo` flags; the operands are its saved
    /// words, its result must not be `NotImplemented`.
    operator: Option<u16>,
    /// A frame of the parent exit a side trace starts in ([`Recorder::seed_frames`]): its
    /// slots are in memory (the head wrote the parent's entries there), so they may be loaded.
    seeded: bool,
    /// For an inlined generator body: the object was `Created` when the body was entered (it
    /// starts at its `ENTER`, its handled-exception entry empty).
    created: bool,
    /// For an async generator's body inlined by a `SEND` driving an `async_generator_asend`
    /// awaitable this trace made (`coro::asend_send`): the awaitable, whose step its plain
    /// `YIELD` completes.
    asend: Option<IrRef>,
    /// A `Context.run` callee's `CONT_CONTEXT` frame (ADR 0121): its saved word is the context
    /// current before the call, which its `RETURN` restores.
    context: bool,
    /// For an inlined generator body: an asyncio task step's coroutine (ADR 0121) resumed by
    /// its consumer's `CALL_EX` of `Context.run(step)`; its `YIELD` and `RETURN` end the step
    /// (`TASK_STEP_FINISH`) with the context the consumer keeps in its saved register.
    task: bool,
    /// The function of a `map`/`filter` step: a `CONT_MAP`/`CONT_FILTER` frame called by the
    /// caller's `ITER_NEXT` (narrow: its X word at `ret_pc - 1`).
    iter_call: Option<IterCallKind>,
    /// The listener of an `emit` call (`CONT_EMIT`): its `FrameInfo` flags. The caller's call
    /// window holds the receiver and the arguments its continuation reads.
    emit: Option<u16>,
    /// For an inlined generator body: resumed by JS `g.next()` (`vm::generator::resume_js_next`,
    /// chosen by the callee: `Generator.prototype.next` of a JS generator), whose `YIELD` and
    /// `RETURN` give `{ value, done }`, rather than by a stepping call
    /// (`resume_from_call`) or another consumer.
    js_next: bool,
    /// A context manager's `__enter__` (`CONT_WITH_ENTER`): its saved word is the bound
    /// `__exit__`, which its `RETURN` writes with the result.
    with_enter: bool,
    /// A JS async function's body started in the driver by the call being recorded
    /// ([`Recorder::push_eager_frame`]): a `GEN` frame above the caller's whose slot 0 is
    /// the coroutine; its first `await` or its `RETURN` ends the call with the driver
    /// promise.
    eager: Option<EagerCall>,
}

impl InlineFrame {
    /// The word at which the collector sees this frame's caller suspended.
    fn suspend_pc(&self) -> u32 {
        if self.generator.is_some() {
            self.ret_pc
        } else {
            self.ret_pc.saturating_sub(1)
        }
    }

    /// The `FrameData` flags of the frame's marker: 0 for a `PY` frame, otherwise a continuation
    /// id with [`FRAME_CONT`].
    const fn data_flags(&self) -> u16 {
        if let Some(eager) = self.eager {
            // (No `FRAME_CONT`: an exit builds a `GEN` frame, `exit::restore`.)
            eager.flags
        } else if let Some(instance) = self.instance {
            match instance {
                ConstructorReturn::Python(_) => vm::frame::CONT_INIT | FRAME_CONT,
                ConstructorReturn::JavaScript(_) => vm::frame::CONT_JS_NEW | FRAME_CONT,
            }
        } else if self.discard {
            vm::frame::CONT_DISCARD | FRAME_CONT
        } else if let Some(flags) = self.operator {
            flags | FRAME_CONT
        } else if self.context {
            vm::frame::CONT_CONTEXT | FRAME_CONT
        } else if let Some(kind) = self.iter_call {
            match kind {
                IterCallKind::Map => vm::frame::CONT_MAP | FRAME_CONT,
                IterCallKind::Filter => vm::frame::CONT_FILTER | FRAME_CONT,
            }
        } else if let Some(flags) = self.emit {
            flags | FRAME_CONT
        } else if self.with_enter {
            vm::frame::CONT_WITH_ENTER | FRAME_CONT
        } else {
            0
        }
    }

    /// The argument count of the frame's snapshot marker; an inline async body's `GEN` frame
    /// has none, and the word says whether the exit makes its coroutine.
    const fn data_nargs(&self) -> u16 {
        match self.eager {
            Some(eager) if eager.lazy => crate::trace::EAGER_LAZY,
            Some(_) => 0,
            None => self.nargs,
        }
    }

    /// The caller slots below the frame's header that its exits restore whatever their
    /// liveness: a constructor's two saved words (`None`, the instance), a
    /// `CONT_OPERATOR` frame's (the operands).
    const fn saved_slots(&self) -> usize {
        if self.instance.is_some() || self.operator.is_some() {
            INIT_SAVED_SLOTS
        } else if self.context {
            CONTEXT_SAVED_SLOTS
        } else if matches!(self.iter_call, Some(IterCallKind::Filter)) {
            FILTER_SAVED_SLOTS
        } else if self.with_enter {
            WITH_ENTER_SAVED_SLOTS
        } else {
            0
        }
    }

    /// True for a frame whose return or unwinding the interpreter continues as a plain call's
    /// (no `Context.run` exit, no `map`/`filter` step): one a call link's tail may write.
    const fn plain_return(&self) -> bool {
        !self.context
            && self.iter_call.is_none()
            && self.emit.is_none()
            && !self.with_enter
            && self.eager.is_none()
    }
}

/// The state of one recording in progress (LuaJIT `jit_State` while recording).
pub struct Recorder {
    /// The anchor.
    start: TraceStart,
    /// The IR so far.
    ir: IrBuf,
    /// FOLD/CSE state.
    opt: Opt,
    /// The loop frame's code.
    code: Gc<Code>,
    /// Live sets of `code`.
    live: std::sync::Arc<LiveSets>,
    /// Whether a collection can clear eligible JS fixed slots in this VM.
    prune_js_locals: bool,
    /// Eligible fixed slots of the physical root, zero when that code has no mask.
    js_fixed_root: usize,
    /// Most recent collecting publication that could clear each fixed root slot, and
    /// most recent CALLG (which may overwrite any slot). Used only on eligible roots.
    js_cleared_at: Vec<IrRef>,
    js_step: IrRef,
    /// The loop frame's BASE.
    frame_base: *mut Value,
    /// The current frame's BASE (the loop frame's, or an inlined callee's).
    cur_base: *mut Value,
    /// `th.depth` of the loop frame.
    depth: u32,
    /// The driver floor of the loop frame's driver.
    native_sp: *const u8,
    /// Word offset of the loop header.
    header: u32,
    /// Word offset of the back edge that tripped the counter.
    latch: u32,
    /// The slot map: one ref per slot relative to the loop BASE (`IrRef(0)`: none yet).
    slots: Vec<IrRef>,
    /// Per root temporary, the latest `SLOAD` assigned back to the slot it read. A
    /// collection may have cleared the old contents in between; the assignment must
    /// survive snapshots and `CALLG` write-back. A later load has fresh memory provenance.
    reassigned_loads: Vec<IrRef>,
    /// Base of the current frame in the slot map (0 for the loop frame).
    baseslot: usize,
    /// The inlined frames, outermost first: each keeps its caller's state.
    frames: Vec<InlineFrame>,
    /// A side trace (from a parent exit): no loop, it ends at an anchor or at its start.
    side: bool,
    /// A sibling root (`Engine::sibling_tail`): a root loop recorded at an anchor another
    /// root holds, through that anchor's saved instruction.
    sibling: bool,
    /// A function-entry trace: it ends at its frame's `RETURN`, at a loop header of its
    /// frame, or links back to its own entry from a self-recursive call.
    entry: bool,
    /// A continuation (stitch) trace (jit.md §15): it starts after a call the trace before it
    /// ended at, and ends like an entry trace (a loop header, its frame's `RETURN`, the next
    /// stitch point).
    stitch: bool,
    /// A loop, side or continuation trace of a generator fed by a native consumer
    /// (`generator::consume`): its `YIELD` hands the item to the sink and the loop goes on
    /// (`iter::feed_yield`).
    fed: bool,
    /// The engine's triage switches (`X2_JIT_NOINLINE`, `X2_JIT_NOSINK`).
    knobs: Knobs,
    /// How the trace ends, once it closed.
    link: Link,
    /// The instruction being recorded entered the trace's own function past the unroll
    /// limit (or a function with a live entry trace that is not inlined): the trace closes
    /// with [`Link::UpRec`] (or [`Link::Call`] to `link_call`).
    uprec: bool,
    /// The entry trace a [`Link::Call`] goes to.
    link_call: Option<u32>,
    /// The first IR ref and the slot map when the callee of the loop-frame call being recorded
    /// through (the outermost inlined frame, not a generator body) reached its `ENTER`: a
    /// failure inside the callee rolls back to here and links to the callee's entry trace
    /// ([`Self::close_call`]).
    push_point: Option<(IrRef, Vec<IrRef>)>,
    /// Inlined callees with loops of their own and a live entry trace, innermost last: a
    /// failure inside one (its path reached a loop the trace cannot record through) rolls back
    /// to its `ENTER` and links to its entry trace, as a call link made at the call would
    /// have ([`Self::close_loop_link`]).
    loop_links: Vec<LoopLink>,
    /// Plain calls inside inlined frames without a loop-frame call, innermost last
    /// ([`CallPoint`]).
    call_points: Vec<CallPoint>,
    /// The first IR ref, the slot map and the instruction below that ref at the start of the
    /// call instruction being recorded in an inlined frame, for the [`CallPoint`] its callee's
    /// frame takes. The interpreter makes the call again from there, so the state must
    /// predate the binder: a `*args` tuple, a keyword or a bound receiver it wrote into the
    /// call window is not an argument of the call.
    call_start: Option<(IrRef, Vec<IrRef>, Option<IrIns>)>,
    /// Instructions recorded inside [`LoopLink`] callees so far ([`LOOP_LINK_TOTAL`]).
    loop_link_spent: u32,
    /// For seeded generator bodies ([`Self::seed_generators`]): the word offsets at which the
    /// interpreter resumes the chain, level by level (each consuming instruction, then the
    /// innermost body's exit pc).
    chain: Vec<u32>,
    /// The levels of `chain` the interpreter has passed ([`Self::catch_up`]).
    chain_at: usize,
    /// A side trace recorded its own start a second time (it had no trace to link to there).
    passed_start: bool,
    /// Back edges followed through loops without a trace, per loop header (its address in
    /// the execution copy): each unrolled loop gets [`LOOP_UNROLL`] of them.
    unrolled: Vec<(usize, u32)>,
    /// Inner loops unrolled into a root loop recording (`(code, header)`), excluding the
    /// root's own strip-unrolled header and `BOUNDED_LOOPS` code.
    unrolled_inners: Vec<(Gc<Code>, u32)>,
    /// The path of the root loop iteration being recorded (a hash of the instruction
    /// addresses it went through), and those of the iterations already recorded: the strip
    /// unroll keeps the group a whole number of periods of the paths ([`strip_admits`]).
    strip_path: u64,
    strip_paths: Vec<u64>,
    /// The loop-frame call (or generator step) being recorded through: its callee or its
    /// generator body is inlined, or about to be. A failure inside it stitches the trace
    /// there ([`Link::Stitch`]).
    call_insn: Option<Insn>,
    /// A loop-frame instruction that raised and is recorded as `CALLG`: recording continues at
    /// its handler, where the step's boundary is recorded.
    raised: Option<Insn>,
    /// The first IR ref of the loop frame's instruction being recorded.
    insn_start: IrRef,
    /// The slot map before the loop frame's instruction being recorded.
    insn_slots: Vec<IrRef>,
    /// The handler pc of the loop frame an exception raised natively was recorded unwinding to
    /// ([`Self::raise_caught`]): the interpreter's unwinding lands there next.
    caught: Option<u32>,
    /// A raise caught in the loop frame recorded as elided (jit.md §11 "Elided exceptions"):
    /// until the handler's `EXC_LEAVE`, every snapshot is the raising instruction's, so an
    /// exit raises it in the interpreter.
    elided: Option<Elided>,
    /// The pure run being recorded ([`Self::begin_run`]): until it ends every snapshot is the
    /// one taken at its start, so its exits run the whole run again.
    run: Option<Run>,
    /// A guarded diamond waiting for its observed arm to reach the join.
    diamond: Option<control::Diamond>,
    /// What the recorder skips after a `JavaScript` branch recorded as straight-line IR
    /// (`js::diamond`), while the interpreter runs the successor it took.
    js_skip: Option<js::diamond::Skip>,
    /// The raise being recorded is elided: `access::raised_by` builds no exception.
    eliding: bool,
    /// The exception instance the last instruction constructed natively
    /// ([`Self::constructed_exception`]), for a `RAISE` of it right after.
    new_exception: Option<NewException>,
    /// For a one-argument `CALL` being recorded: how its argument, a leaf iterator, was
    /// exhausted before the call ran (`next(it)` raising; the call releases it).
    call_arg_end: Option<iter::End>,
    /// The fresh object the last loop-frame producer left in a register, for a consumer that
    /// fuses with it ([`Self::take_fresh`]).
    fresh: Option<Fresh>,
    /// The address of the object each heap ref read from a frame slot held when the recording
    /// read it ([`Self::get`]): what tells two object refs apart for the identity guards of
    /// [`Self::tell_apart`].
    objects: Vec<(IrRef, IrIns, usize)>,
    /// The identity guards [`Self::tell_apart`] has emitted.
    identity_guards: Vec<IrRef>,
    /// Exact header fields of seeded SSA values until the first possible mutation.
    parent_headers: Vec<(IrRef, Field, u64)>,
    /// Inline field identities proven across the direct edge, in the child trace's SSA.
    parent_children: Vec<(IrRef, u16, IrRef)>,
    /// RegExp `exec` match arrays kept virtual (`NEWMATCH`), whose reads the recording takes
    /// from the positions the search left until anything else uses the array
    /// ([`js::regexp_match`]).
    pub(crate) virtual_matches: Vec<js::regexp_match::VirtualMatch>,
    /// A side trace's loop-frame slots whose type its parent exit fixed (the exit writes them
    /// boxed as that type): their first loads need no type check. Dropped once the frame
    /// may have changed under the trace (a `CALLG`, a collecting publication).
    parent_types: Vec<(usize, IrType)>,
    /// The instruction being recorded has emitted a store or a call that may store: a guard
    /// emitted now would exit to the instruction's start with that effect done.
    stored: bool,
    /// A guarded string producer whose only consumer may be builtin `len`.
    split_count: Option<split_count::Candidate>,
    /// An unescaped JS Map/Set iterator followed by its branded `next` and `.value`.
    iter_first: Option<iter_first::Candidate>,
    /// A guarded `str.lower`/`upper`/`casefold` (or JS `toLowerCase`/`toUpperCase`) whose
    /// only consumer may be an equality ([`case_eq`]).
    case_eq: Option<case_eq::Candidate>,
    /// A str slice whose only consumer may be an equality or a length ([`slice_use`]).
    slice_use: Option<slice_use::Candidate>,
    /// A JS BigInt or Python int product whose only use is a remainder.
    product_mod: Option<js::bigint::ProductMod>,
    /// The widest value (bits) each recorded big-int operator call saw (`opt::bigfuse`).
    pub(crate) int_widths: Vec<(IrRef, u64)>,
    /// A BigInt sign-test diamond awaiting its immediately following MOVE or ADD.
    sign_adjust: Option<js::bigint::SignAdjust>,
    /// A guarded `str.split(old)` whose only consumer may be a builtin join.
    split_join: Option<split_join::Candidate>,
    /// A guarded UTF-8 `str.encode` whose only consumer may be builtin `len`.
    encode_len: Option<encode_len::Candidate>,
    /// A straight-line repeated-list slice store with a snapshot before the literal.
    fill_slice: Option<fill::Plan>,
    /// The group the instruction being recorded joined ([`Self::fuse_previous`]): its own
    /// fresh result belongs to that group.
    fused: Option<Group>,
    /// The state before an inlined frame's `CALL` whose result the next instruction's
    /// `GET_ITER` reads (`range(n)` in a callee or generator body): the group a fresh
    /// result of it has ([`Self::set_fresh`]); the loop frame's own group stays as it is.
    inner_group: Option<Group>,
    /// The highest slot extent (exclusive, relative to the loop BASE) an inlined frame reached:
    /// its base, frame size and the next frame's header words.
    max_top: u32,
    /// The deepest inline depth reached.
    max_frames: u32,
    /// The first snapshot in effect in the loop body, once the loop is optimised.
    body_snap: Option<u32>,
    /// The handler state of the instruction being recorded (as `before` saw it).
    st: St,
    /// The instruction between `before` and `after`.
    insn: Option<Insn>,
    /// Word offset of the instruction being recorded.
    pc: u32,
    /// The instruction's snapshot is not taken yet.
    needsnap: bool,
    /// What `after` still records.
    pending: Pending,
    /// The instruction runs through `CALLG`.
    generic: bool,
    /// Operands prepared for `after`.
    scratch: Scratch,
    /// Bytecode instructions recorded.
    count: u32,
    /// Of those, the ones recorded as `CALLG` steps.
    callgs: u32,
    /// The generators whose bodies this recording resumed inline, each with its object's
    /// bits at that time ([`Self::push_gen_frame`] guards a later one distinct from them).
    resumed: Vec<(IrRef, u64)>,
    /// Instructions run nested inside the instruction being recorded ([`NESTED_MAX`]).
    nested: u32,
    /// Where a `BUILD_SLICE` being recorded goes on (after its fused subscript, or its next).
    slice_next: u32,
    /// The add, store and successor PCs of a dict increment emitted at its GET_ITEM.
    dict_increment: Option<(u32, u32, u32)>,
    /// A counter miss's GET_ITEM pushed the frame of its `__missing__` (whose whole body
    /// returns zero, which the emitted counter step already counts): its instructions run
    /// unrecorded until the loop frame resumes at the add.
    increment_missing: bool,
    /// The instructions recorded as `CALLG` steps (opcode, and the callee for calls), kept
    /// for `--jit-dump=trace` only.
    callg_ops: Option<Vec<String>>,
    /// What the last `CALLG` step inside inlined frames left in their memory
    /// ([`Self::close_frames`]): the step itself and, by slot-map index, the ref whose value
    /// each slot holds (`NONE_OPERAND`: unknown). It stands while that `CALLG` is the trace's
    /// last and nothing after it is a call point ([`Self::frames_in_memory`]).
    step_memory: Option<(IrRef, Vec<IrRef>)>,
    /// The snapshot being taken is a `CALLG` step's own: entries the memory already holds
    /// are `NORESTORE` ([`Self::snap_step`]).
    marks_memory: bool,
    /// The callee of the call instruction being recorded as `CALLG`, described.
    callee: Option<String>,
    /// Word offset of the previous instruction of the loop frame.
    last: Option<u32>,
    /// Whether the CPU sampler runs (`--cpu-prof`): each frame change gets a `PROF`
    /// ([`Self::profile_point`]).
    profiled: bool,
    /// Heap values the IR embeds, shared with [`TraceRecorder`]'s live roots: the collector
    /// reports them while the recorder itself is borrowed (a collection inside `before` or
    /// `after`).
    roots: Rc<RefCell<Vec<Value>>>,
    /// The loop frame's slots when the recording started.
    entry_slots: Vec<u64>,
    /// The loop frame's slots when the loop closed.
    exit_slots: Vec<u64>,
    /// The plain trace, set when the loop closed.
    plain: Option<IrBuf>,
    /// Why the loop optimisation failed.
    loop_error: Option<LoopError>,
    /// Iterations recorded past the header after a type instability (`unstable`).
    instunroll: u32,
    /// The loop snapshot's slot types at the last type instability (`unstable`).
    unstable_types: Vec<(u32, IrType)>,
    /// Generators this trace made (`calls::new_generator`) whose bodies it has not entered
    /// yet: the object's ref and the (image slot, value) pairs it stored into the image.
    fresh_gens: Vec<(IrRef, Vec<(usize, IrRef)>)>,
    /// The loop-frame `GET_ITER` a generator-expression consumer starts at (`consume.rs`).
    mark: Option<consume::Mark>,
    /// A generator the recording left unmade for the consumer right after its `CALL`.
    deferred_gen: Option<consume::DeferredGen>,
    /// The consumer call whose generator body is being recorded inline.
    consumer: Option<consume::Consumer>,
    /// The snapshot every guard takes instead of the current state (an inlined consumer's
    /// exits resume before its mark).
    snap_override: Option<SnapParts>,
    /// Transient snapshot map, reused once its entries have been copied to the IR.
    snap_entries: Vec<SnapEntry>,
    /// The versions this recording depends on instead of guarding them (`crate::deps`): the
    /// constant, its version field and the version, checked again after every `CALLG` or
    /// `CALLS` ([`Self::recheck_dependencies`]).
    dependencies: Vec<(IrRef, Field, u32)>,
    /// A `CALLG` or `CALLS` was emitted since the dependencies were last checked.
    deps_stale: bool,
    /// The recording relies on no backing cell having shrunk instead of checking each typed
    /// array view's bounds (`js::typed`): a loop root that calls reads the flag again.
    view_bounds: bool,
    /// The constant cells of `const` bindings whose contents the recording holds as
    /// constants (`crate::deps`): a loop root that calls compares them again.
    pinned_cells: Vec<(IrRef, Value)>,
    /// The dict entries the recording loads under a layout dependency (`crate::deps`): a
    /// loop root that calls checks each entry again ([`access::guard_entries_in_place`]), not
    /// the dict's keys version, which a key appended elsewhere changes.
    layout_slots: Vec<access::EntryPlace>,
    /// Instruction addresses whose native trace body refused at run time
    /// (`calls::may_trace_native`), shared by every recording of the engine.
    refused_natives: Rc<RefCell<HashSet<usize>>>,
    /// Handler addresses where a recording gave an elided raise up because the handler
    /// observed the exception ([`Self::observed`]): a raise caught there is recorded natively
    /// from then on. Shared by every recording of the engine.
    observing_handlers: Rc<RefCell<HashSet<usize>>>,
}

impl core::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Recorder")
            .field("header", &self.header)
            .field("latch", &self.latch)
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

/// Maps an IR buffer overflow to the abort LuaJIT reports for it.
fn full<T>(result: Result<T, crate::ir::IrError>) -> RecResult<T> {
    result.map_err(|_| Abort("trace too long"))
}

/// The `SLOAD` literal of slot-map index `index`.
fn slot_literal(index: usize) -> RecResult<u16> {
    u16::try_from(index)
        .ok()
        .filter(|&slot| slot < 0x8000)
        .ok_or(Abort("slot out of range"))
}

/// The IR type a typed read of `value` gets.
pub(crate) fn value_type(value: Value) -> IrType {
    match value.kind() {
        Kind::Int => IrType::INT,
        Kind::Float => IrType::FLT,
        Kind::Bool => {
            if value.as_bool() {
                IrType::TRUE
            } else {
                IrType::FALSE
            }
        }
        Kind::None => IrType::NONE,
        Kind::Special => IrType::VAL,
        kind => IrType::of_heap_kind(kind).unwrap_or(IrType::VAL),
    }
}

/// True for the constant-only types `none`, `false` and `true`.
const fn is_kpri(t: IrType) -> bool {
    matches!(t.base(), IrType::NONE | IrType::FALSE | IrType::TRUE)
}

impl Recorder {
    /// Whether this recording may use dependencies instead of version guards.
    pub(crate) fn allows_dependencies(&self) -> bool {
        !self.knobs.nodeps
    }

    /// A recording of the loop `start` in the frame running `code`, or the abort refusing it.
    fn new(
        id: u32,
        vm: &VmThread,
        start: &TraceStart,
        knobs: Knobs,
        flags: OptFlags,
        describe: bool,
    ) -> RecResult<Self> {
        let entry = start.kind == AnchorKind::Entry;
        let code = start.code;
        // (An entry trace of resumable code starts at the first resumption of a fresh object,
        // its `RESUME` next; it ends at a `YIELD` through `stitch` and at the `RETURN` as other
        // entry traces do, `return_target` linking only into a resuming `SEND`.)
        if !code.has_flags(CodeFlags::OPTIMIZED) {
            return Err(Abort("code without OPTIMIZED"));
        }
        let live = live_of(code)?;
        let side = start.parent.is_some();
        // SAFETY: the recording's thread has its engine registered for its life.
        let sibling = unsafe { Engine::of(vm) }.is_some_and(|engine| engine.records_sibling(start));
        let stitch = start.kind == AnchorKind::Stitch;
        if stitch && code.loops().contains(&start.anchor) {
            // The loop's own anchor takes over there.
            return Err(Abort("stitch at a loop header"));
        }
        // SAFETY: the engine passes the anchor's live frame, whose header is complete.
        let info = unsafe { vm::frame::header(start.base, INFO_SLOT) };
        // (A side trace of a fed loop's trace runs in the same fed frame. So does a
        // continuation after a call in a fed generator, json_encode's `quote(key) + ":"` in
        // `",".join(...)`: its `YIELD` feeds the sink and it runs on to the loop's anchor, so
        // it is no fragment; its fed guard sends other arrivals back to the interpreter.)
        let fed = !entry
            && code.is_resumable()
            && FrameInfo::from_value(info).flags() & INFO_FEED_RESUMER != 0;
        // An entry trace starts after `ENTER`, which the engine performs at entry.
        let first = if entry {
            start.anchor + 1
        } else {
            start.anchor
        };
        let latch = if side || entry || stitch {
            first
        } else if start.latch.is_null() {
            return Err(Abort("loop without a back edge"));
        } else {
            // SAFETY: the engine passes a header and a latch of `code`'s execution copy.
            unsafe { code.pc_of(start.latch) }
        };
        let (parent, exit) = match start.parent {
            Some(parent) => (
                u16::try_from(parent.trace).map_err(|_| Abort("parent trace number too large"))?,
                u16::try_from(parent.exit).map_err(|_| Abort("parent exit number too large"))?,
            ),
            None => (0, 0),
        };
        let mut opt = Opt::with_flags(flags);
        opt.set_mem(Box::new(Mem::new(crate::helpers::table())));
        let mut recorder = Self {
            start: *start,
            ir: IrBuf::new(id, start.anchor, parent, exit),
            opt,
            code,
            live,
            prune_js_locals: !vm.config().js_keep_dead_locals,
            js_fixed_root: if !vm.config().js_keep_dead_locals && code.js_local_sets().is_some() {
                code.nlocals()
            } else {
                0
            },
            js_cleared_at: Vec::new(),
            js_step: IrRef::NONE_OPERAND,
            frame_base: start.base,
            cur_base: start.base,
            depth: vm.rt.thread().depth,
            native_sp: vm.driver_native_sp(),
            header: first,
            latch,
            slots: Vec::new(),
            reassigned_loads: Vec::new(),
            baseslot: 0,
            frames: Vec::new(),
            side,
            sibling,
            entry,
            stitch,
            fed,
            knobs,
            link: Link::Stop,
            uprec: false,
            link_call: None,
            push_point: None,
            loop_links: Vec::new(),
            call_points: Vec::new(),
            call_start: None,
            loop_link_spent: 0,
            chain: Vec::new(),
            chain_at: 0,
            passed_start: false,
            unrolled: Vec::new(),
            unrolled_inners: Vec::new(),
            strip_path: STRIP_PATH_SEED,
            strip_paths: Vec::new(),
            call_insn: None,
            raised: None,
            insn_start: IrRef::FIRST,
            insn_slots: Vec::new(),
            fresh: None,
            objects: Vec::new(),
            identity_guards: Vec::new(),
            parent_headers: Vec::new(),
            parent_children: Vec::new(),
            virtual_matches: Vec::new(),
            parent_types: Vec::new(),
            stored: false,
            inner_group: None,
            split_count: None,
            iter_first: None,
            case_eq: None,
            slice_use: None,
            product_mod: None,
            int_widths: Vec::new(),
            sign_adjust: None,
            split_join: None,
            encode_len: None,
            fill_slice: None,
            fused: None,
            caught: None,
            elided: None,
            run: None,
            diamond: None,
            js_skip: None,
            eliding: false,
            new_exception: None,
            call_arg_end: None,
            max_top: 0,
            max_frames: 0,
            body_snap: None,
            st: St {
                pc: core::ptr::null(),
                base: start.base,
                kbase: code.kbase(),
                th: core::ptr::null_mut(),
                ins: Ins::from_bits(0),
            },
            insn: None,
            pc: first,
            needsnap: true,
            pending: Pending::Done,
            generic: false,
            scratch: Scratch::EMPTY,
            count: 0,
            callgs: 0,
            resumed: Vec::new(),
            nested: 0,
            slice_next: 0,
            dict_increment: None,
            increment_missing: false,
            callg_ops: describe.then(Vec::new),
            step_memory: None,
            marks_memory: false,
            callee: None,
            last: None,
            profiled: vm::cpu_profile::active(),
            roots: Rc::new(RefCell::new(vec![code.value(&vm.rt)])),
            // SAFETY: the loop frame is live and has `framesize` slots.
            entry_slots: unsafe { frame_slots(start.base, code.framesize()) },
            exit_slots: Vec::new(),
            plain: None,
            loop_error: None,
            instunroll: 0,
            unstable_types: Vec::new(),
            fresh_gens: Vec::new(),
            mark: None,
            deferred_gen: None,
            consumer: None,
            snap_override: None,
            snap_entries: Vec::new(),
            dependencies: Vec::new(),
            deps_stale: false,
            view_bounds: false,
            pinned_cells: Vec::new(),
            layout_slots: Vec::new(),
            refused_natives: Rc::default(),
            observing_handlers: Rc::default(),
        };
        // Snapshot 0: the header with nothing changed, covering the first instruction (the
        // loop optimisation copies the iteration from snapshot 1 on).
        let mut snap_pc = first;
        if let Some(parent) = start.parent
            && let Some(exit_pc) = recorder.seed_frames(vm, parent)?
        {
            // Seeded generator bodies: the trace starts at the exit pc of the innermost one.
            snap_pc = exit_pc;
            recorder.pc = exit_pc;
        }
        // The parent exit's sunk objects, replayed (jit-ir.md §5.11).
        let inherited = match start.parent {
            Some(parent) => recorder.inherit(vm, parent)?,
            None => None,
        };
        if inherited.is_some() {
            recorder.rebind_inherited_functions();
        }
        recorder.take_snapshot(snap_pc, 0)?;
        if let Some(inherited) = &inherited {
            recorder.inherited(inherited, snap_pc)?;
            recorder.rebind_inherited_functions();
        }
        if fed {
            // Entered only while a native consumer feeds the generator.
            iter::guard_fed(&mut recorder)?;
        }
        Ok(recorder)
    }

    /// For a side trace whose parent exit is inside inlined frames (LuaJIT's side traces keep
    /// the parent's frames virtual): the exit snapshot's frames, outermost first, become the
    /// recording's inlined frames, so their `RETURN`s pop them in the trace and its
    /// snapshots carry their markers. The exit wrote their slots relative to the loop BASE
    /// (the slow restore also built them in memory, where the interpreter runs now: the
    /// innermost frame's base is the current one).
    ///
    /// # Errors
    /// `side trace in a continuation frame` for a frame other than a plain call's, a class's
    /// `__init__` or a discarded call's (an operator dunder), `side trace in a generator
    /// body` for an exit with both function and generator frames, `parent trace flushed`,
    /// what [`Code::live_sets`] refuses, or what [`Self::seed_generators`] refuses.
    ///
    /// For an exit inside inlined generator bodies, nothing unless the start asks for seeded
    /// generators ([`TraceStart::seed_generators`], [`Self::seed_generators`]): then the exit
    /// pc in the innermost body, where the recording starts.
    fn seed_frames(
        &mut self,
        vm: &VmThread,
        parent: crate::trace::ParentExit,
    ) -> RecResult<Option<u32>> {
        // SAFETY: the recording's thread has its engine registered for its life.
        let engine = unsafe { Engine::of(vm) }.ok_or(Abort("no engine"))?;
        let trace = engine
            .trace(parent.trace)
            .ok_or(Abort("parent trace flushed"))?;
        let snapshot = trace
            .snapshots
            .get(parent.exit as usize)
            .ok_or(Abort("parent trace flushed"))?;
        if !snapshot.generators.is_empty() && !snapshot.frames.is_empty() {
            return Err(Abort("side trace in a generator body"));
        }
        if !snapshot.generators.is_empty() && self.start.seed_generators {
            let records = snapshot.generators.clone();
            let exit_pc = snapshot.pc;
            return self.seed_generators(vm, &records, exit_pc).map(Some);
        }
        self.parent_types = snapshot.typed.iter().map(|&(slot, t)| (slot as usize, t)).collect();
        if snapshot.frames.is_empty() {
            return Ok(None);
        }
        if snapshot.kind == crate::trace::ExitKind::Guard {
            self.seed_parent_values(snapshot)?;
            if let Some(facts) = trace.headers.get() {
                let from = facts.partition_point(|fact| fact.exit < parent.exit);
                let floor = snapshot.frames[0].base_slot;
                for fact in facts[from..].iter().take_while(|fact| fact.exit == parent.exit) {
                    let Some(owner) = self.parent_object(fact.slot, floor)? else { continue };
                    match fact.known {
                        header::Known::Header(field, bits) => self.parent_headers.push((owner, field, bits)),
                        header::Known::Child { index, slot } => {
                            if let Some(child) = self.parent_object(slot, floor)? {
                                self.parent_children.push((owner, index, child));
                            }
                        }
                    }
                }
            }
        }
        let frames = snapshot.frames.clone();
        for frame in frames {
            let init = frame.flags == vm::frame::CONT_INIT | FRAME_CONT;
            let js_new = frame.flags == vm::frame::CONT_JS_NEW | FRAME_CONT;
            let discard = frame.flags == vm::frame::CONT_DISCARD | FRAME_CONT;
            // Any other continuation frame of the recorder's is an operator's (`CONT_OPERATOR`).
            let context = frame.flags == vm::frame::CONT_CONTEXT | FRAME_CONT;
            let with_enter = frame.flags == vm::frame::CONT_WITH_ENTER | FRAME_CONT;
            let iter_call = if frame.flags == vm::frame::CONT_MAP | FRAME_CONT {
                Some(IterCallKind::Map)
            } else if frame.flags == vm::frame::CONT_FILTER | FRAME_CONT {
                Some(IterCallKind::Filter)
            } else {
                None
            };
            let emit = (frame.flags & FRAME_CONT != 0
                && vm::frame::cont_id(frame.flags & !FRAME_CONT) == vm::frame::CONT_EMIT
                && frame.flags & vm::frame::CONT_EMIT_LISTENERS == 0)
                .then_some(frame.flags & !FRAME_CONT);
            let other = frame.flags & FRAME_CONT != 0
                && !context
                && !with_enter
                && iter_call.is_none()
                && emit.is_none();
            let operator = (other && !init && !js_new && !discard).then_some(frame.flags & !FRAME_CONT);
            // The body of an inline async call (a `GEN` frame the parent's exit rebuilt,
            // its coroutine in slot 0): the call's window names its saved word.
            let eager = if frame.eager() {
                let wide = u32::from(frame.flags & vm::generator::INFO_ITER_WIDE != 0);
                let call = frame
                    .ret_pc
                    .checked_sub(2 + wide)
                    .and_then(|start| decode(self.code, start))
                    .ok_or(Abort("side trace in an async body without its call"))?;
                Some(EagerCall { window: call.b, flags: frame.flags, lazy: frame.eager_lazy() })
            } else {
                None
            };
            let known = init
                || js_new
                || discard
                || with_enter
                || operator.is_some()
                || iter_call.is_some()
                || emit.is_some()
                || eager.is_some();
            if frame.flags != 0 && !known {
                return Err(Abort("side trace in a continuation frame"));
            }
            let base_slot = frame.base_slot as usize;
            // The side head writes the dynamic header value among the parent's ordinary
            // entries. Load it at entry, while it is live; never specialize on the closure
            // from the recording run. The parent guarded its code and type.
            let (value, function, marker) = if let Some(value) = frame.function.constant() {
                let r = self.kobj(value)?;
                (value, r, r)
            } else {
                let slot = base_slot.checked_add_signed(FUNC_SLOT).ok_or(Abort("malformed dynamic frame"))?;
                // SAFETY: the full parent restore populated this frame's header.
                let value = unsafe { self.frame_base.add(slot).read() };
                let code = frame.function.code().ok_or(Abort("dynamic frame without code"))?;
                if Gc::<Function>::exact(value).is_none_or(|func| func.code() != code) {
                    return Err(Abort("dynamic frame changed while recording"));
                }
                let r = self.emit(IrOp::SLOAD, IrType::FUNC, slot_literal(slot)?, SLOAD_PARENT)?;
                (value, r, self.kobj(code.value(&vm.rt))?)
            };
            let callee = Gc::<Function>::exact(value).ok_or(Abort("callee is not a function"))?;
            let code = callee.code();
            if !code.has_flags(CodeFlags::OPTIMIZED) || (code.is_resumable() && eager.is_none()) {
                return Err(Abort("callee without OPTIMIZED"));
            }
            let live = live_of(code)?;
            // A class call's `__init__` frame: the instance, the call's value, is the second
            // of the two saved words below its header (the exit restored both).
            // The two saved words below a continuation's header (the exit restored them): the
            // slot map holds them, so this side trace's snapshots restore them too. For a class
            // call's `__init__` the second is the instance, the call's value; for an operator
            // they are the operands.
            let instance = if init || js_new || operator.is_some() {
                let saved = base_slot
                    .checked_sub(FRAME_HEADER_SLOTS + INIT_SAVED_SLOTS + self.baseslot)
                    .ok_or(Abort("side trace in a continuation frame"))?;
                self.get_val(saved)?;
                let second = self.get_val(saved + 1)?;
                if init {
                    Some(ConstructorReturn::Python(second))
                } else {
                    js_new.then_some(ConstructorReturn::JavaScript(second))
                }
            } else {
                None
            };
            if iter_call == Some(IterCallKind::Filter) {
                // The filter's item, its saved word (the exit restored it).
                let saved = base_slot
                    .checked_sub(FRAME_HEADER_SLOTS + FILTER_SAVED_SLOTS + self.baseslot)
                    .ok_or(Abort("side trace in a continuation frame"))?;
                self.get_val(saved)?;
            }
            // SAFETY: the slow restore built every inlined frame of the exit in the value
            // stack at the loop BASE plus its base slot.
            let base = unsafe { self.frame_base.add(base_slot) };
            self.frames.push(InlineFrame {
                base_slot,
                function,
                marker,
                value,
                ret_pc: frame.ret_pc,
                ret_dst: frame.ret_dst,
                nargs: if eager.is_some() { 0 } else { frame.nargs },
                caller_code: self.code,
                caller_live: core::mem::replace(&mut self.live, live),
                caller_baseslot: self.baseslot,
                caller_base: self.cur_base,
                caller_last: None,
                instance,
                generator: None,
                discard,
                operator,
                seeded: true,
                created: false,
                asend: None,
                context: false,
                task: false,
                iter_call,
                emit,
                js_next: false,
                with_enter,
                eager,
            });
            self.code = code;
            self.baseslot = base_slot;
            self.cur_base = base;
            let extent = base_slot + code.framesize() + FRAME_HEADER_SLOTS;
            self.max_top = self.max_top.max(u32::try_from(extent).unwrap_or(u32::MAX));
        }
        self.max_frames = self.depth();
        // Every live slot of the seeded frames is loaded now, at the entry, right after the
        // head wrote them: the value stack above the loop frame's top is no frame the
        // collector scans, so nothing may be read from it later. Their snapshots list them
        // from here on (only the loop frame's unchanged slots are left to memory).
        let count = self.frames.len();
        for level in 0..count {
            let (code, live_pc) = match self.frames.get(level + 1) {
                Some(inner) => (inner.caller_code, inner.ret_pc),
                None => (self.code, self.header),
            };
            let base = self.frames[level].base_slot;
            let live = match self.frames.get(level + 1) {
                Some(inner) => inner.caller_live.index_of(live_pc).map(|row| (true, row)),
                None => self.live.index_of(live_pc).map(|row| (false, row)),
            };
            let suspended = self.frames.get(level + 1).map_or(live_pc, InlineFrame::suspend_pc);
            let fixed = js_local_row(self.prune_js_locals, &code, suspended);
            for relative in 0..code.framesize() {
                let reg = u32::try_from(relative).map_err(|_| Abort("slot out of range"))?;
                let is_live = match live {
                    Some((true, row)) => self.frames[level + 1].caller_live.contains(row, reg),
                    Some((false, row)) => self.live.contains(row, reg),
                    None => true,
                };
                let index = base + relative;
                let known = self
                    .slots
                    .get(index)
                    .is_some_and(|&r| r != IrRef::NONE_OPERAND);
                // (An inline async body's coroutine, its slot 0, whatever the liveness;
                // one the parent had not made is not there when this trace is entered.)
                let forced = relative == 0 && self.frames[level].eager.is_some_and(|eager| !eager.lazy);
                if relative == 0 && self.frames[level].eager.is_some_and(|eager| eager.lazy) {
                    continue;
                }
                if known
                    || (!forced
                        && (!is_live
                            || (relative < code.nlocals()
                                && fixed.is_some_and(|(sets, row)| !sets.needs_input(row, reg)))))
                {
                    continue;
                }
                let literal = slot_literal(index)?;
                let loaded = self.emit(IrOp::SLOAD, IrType::VAL, literal, 0)?;
                self.put(index, loaded);
            }
            // The coroutine an inline async call keeps in its window's saved word, when the
            // caller is an inlined frame too (the loop frame's stays in memory).
            if level > 0 && let Some(eager) = self.frames[level].eager.filter(|eager| !eager.lazy) {
                let frame = &self.frames[level];
                let index = frame.caller_baseslot
                    + vm::generator::task_saved_slot(eager.window, usize::from(frame.ret_dst));
                if self.slots.get(index).is_none_or(|&r| r == IrRef::NONE_OPERAND) {
                    let literal = slot_literal(index)?;
                    let loaded = self.emit(IrOp::SLOAD, IrType::VAL, literal, 0)?;
                    self.put(index, loaded);
                }
            }
        }
        // The interpreter's depth counts the frames the restore built.
        self.depth = self.depth.saturating_sub(self.depth());
        self.st.base = self.cur_base;
        self.st.kbase = self.code.kbase();
        Ok(None)
    }

    /// Seeds the generator frames of a parent exit inside inlined generator bodies (jit.md
    /// §11 step C), outermost first: `G1` is the generator in the loop frame's slot B of its
    /// consuming `ITER_NEXT`/`SEND` (an `SLOAD` the parent's exit proved), each next one the
    /// generator in the previous one's image slot B of its consuming instruction (an image
    /// `ALOAD`, after the head wrote the parent's image entries). Every body's slot map
    /// starts empty: its slots load from the image. The interpreter, after the exit's full
    /// restore, resumes the chain; the recording catches up with it ([`Self::catch_up`])
    /// and starts at the exit pc `exit_pc` of the innermost body.
    ///
    /// # Errors
    /// `generator chain moved` when the records do not form one chain of suspended
    /// generators (each suspended at the next one's consuming instruction, the innermost at
    /// `exit_pc`), or what [`Code::live_sets`] refuses.
    fn seed_generators(
        &mut self,
        vm: &VmThread,
        records: &[crate::trace::GenRecord],
        exit_pc: u32,
    ) -> RecResult<u32> {
        let moved = Abort("generator chain moved");
        let mut chain = Vec::with_capacity(records.len() + 1);
        let mut previous: Option<AnyGen> = None;
        for (index, record) in records.iter().enumerate() {
            let suspend = records.get(index + 1).map_or(exit_pc, |next| next.resume);
            if record.suspend != suspend || self.frames.len() >= MAX_INLINE_DEPTH {
                return Err(moved);
            }
            let consumer = decode(self.code, record.resume).ok_or(moved)?;
            if !matches!(
                consumer.op,
                Op::ITER_NEXT | Op::SEND | Op::CALL | Op::CALL_METHOD
            ) {
                return Err(moved);
            }
            // The generator object and its ref: the exit's restore wrote the loop frame's
            // slots and every image, so the runtime values are the ones the head stores.
            let (value, g) = match previous {
                None => {
                    // A call without arguments steps the receiver of the bound
                    // `generator.__next__` in its callee slot (`calls::generator_step`); a
                    // method call (`g.send(x)`, JS `g.next()`) its receiver in B.
                    let stepped = consumer.op == Op::CALL && consumer.c == 0;
                    let slot = if stepped {
                        consumer.b.checked_sub(2).ok_or(moved)?
                    } else {
                        consumer.b
                    };
                    if slot >= self.code.framesize() {
                        return Err(moved);
                    }
                    // SAFETY: the loop frame is live and the slot is below its frame size.
                    let held = unsafe { *self.frame_base.add(slot) };
                    let literal = slot_literal(self.baseslot + slot)?;
                    let loaded = self.emit(IrOp::SLOAD, IrType::OBJ, literal, SLOAD_PARENT)?;
                    if stepped {
                        let (_, receiver) = calls::generator_step(&vm.rt, held).ok_or(moved)?;
                        let field = Field::MethodSelf as u16;
                        let g = self.emit(IrOp::FLOAD, IrType::OBJ, loaded.0, field)?;
                        (receiver, g)
                    } else {
                        (held, loaded)
                    }
                }
                Some(outer) => {
                    // Only the image below its live top is traced (and so valid).
                    if consumer.b >= outer.nslots().min(outer.image_top()) {
                        return Err(moved);
                    }
                    // SAFETY: B is within the suspended generator's live image.
                    let value = unsafe { *outer.slots().add(consumer.b) };
                    let outer_ref = self.generator().ok_or(moved)?;
                    let at = access::gen_slot(self, outer_ref, consumer.b)?;
                    let g = self.emit(IrOp::ALOAD, IrType::OBJ, at.0, 0)?;
                    (value, g)
                }
            };
            let object = AnyGen::downcast(value).ok_or(moved)?;
            if !matches!(object.kind(), GenKind::Generator | GenKind::Coroutine)
                || object.state() != GenState::Suspended
                || object.pc() != record.suspend
                || !object.can_inline_image()
            {
                return Err(moved);
            }
            let code = object.func().code();
            if !code.has_flags(CodeFlags::OPTIMIZED) {
                return Err(Abort("generator without OPTIMIZED"));
            }
            let live = live_of(code)?;
            let ret_dst = u16::try_from(consumer.a).map_err(|_| Abort("slot out of range"))?;
            let base_slot = self.baseslot + self.code.framesize() + FRAME_HEADER_SLOTS;
            // (The recording's handler state is not set yet at the start: the runtime comes
            // from `vm`.)
            let function_value = object.func().value(&vm.rt);
            // The object's own function (a closure of the code, not the one seen here): the
            // body's globals and free variables are read through it.
            let function = self.emit(IrOp::FLOAD, IrType::FUNC, g.0, Field::GenFunc as u16)?;
            // The parent inlined this body with its handled-exception entry empty
            // ([`Self::guard_gen_exc_empty`]) and never fills it.
            if !object.exc().value().is_none() {
                return Err(moved);
            }
            self.frames.push(InlineFrame {
                base_slot,
                function,
                marker: function,
                value: function_value,
                ret_pc: record.resume,
                ret_dst,
                nargs: 0,
                caller_code: self.code,
                caller_live: core::mem::replace(&mut self.live, live),
                caller_baseslot: self.baseslot,
                // Set by the catch-up: the interpreter frame the consumer runs in.
                caller_base: core::ptr::null_mut(),
                caller_last: None,
                instance: None,
                generator: Some(g),
                discard: false,
                operator: None,
                seeded: true,
                created: false,
                asend: None,
                context: false,
                task: false,
                iter_call: None,
                emit: None,
                // As the parent recorded it: a method call resumes a JS generator only
                // through `g.next()` (a stepping call takes Python generators).
                js_next: consumer.op == Op::CALL_METHOD && code.has_flags(CodeFlags::JS),
                with_enter: false,
                eager: None,
            });
            // The parent's exit raised the image top only to the extent at this body's
            // suspension: every slot from there up is dead and gets `None` (as
            // `push_gen_frame` seeds dead slots), so a later snapshot or `YIELD` of this
            // recording whose top is higher writes the whole gap (§10.4).
            let top = code.live_top(record.suspend).min(code.framesize());
            for slot in top..code.framesize() {
                self.put(base_slot + slot, IrRef::NONE);
            }
            self.code = code;
            self.baseslot = base_slot;
            chain.push(record.resume);
            previous = Some(object);
        }
        chain.push(exit_pc);
        self.chain = chain;
        self.chain_at = 0;
        self.cur_base = core::ptr::null_mut();
        Ok(exit_pc)
    }

    /// One step of the interpreter resuming the seeded generator chain (`chain`): the
    /// consuming `ITER_NEXT`/`SEND` of each level, re-executed, is skipped, and the frame it
    /// runs in becomes the next seeded frame's caller; at the innermost body's exit pc the
    /// recording proper starts (`None`: record the instruction).
    ///
    /// # Safety
    /// As [`Self::before`].
    unsafe fn catch_up(&mut self, st: &St) -> Option<Step> {
        let moved = |why: &'static str| Some(Step::Stop(End::Abort(Abort(why))));
        let level = self.chain_at;
        let expected = *self.chain.get(level)?;
        // SAFETY: caller contract; only plain fields are read.
        let vm = unsafe { VmThread::from_thread_ref(st.th) };
        if vm.driver_native_sp() != self.native_sp {
            return moved("generator chain moved: another driver");
        }
        if level == 0 && st.base != self.frame_base {
            return moved("generator chain moved: another frame");
        }
        // The code a level runs: the loop frame's, then each seeded body's.
        let code_of = |level: usize| {
            if level == 0 {
                self.start.code
            } else {
                self.frames
                    .get(level)
                    .map_or(self.code, |inner| inner.caller_code)
            }
        };
        if let Some(previous) = level.checked_sub(1)
            && self
                .frames
                .get(previous)
                .is_some_and(|frame| frame.caller_base == st.base)
        {
            // The previous level's frame again: its consuming instruction dispatched once more
            // (an instruction that quickens itself re-dispatches in its new form), which still
            // resumes the next level.
            let previous_code = code_of(previous);
            // SAFETY: that frame runs `previous_code`; `st.pc - 1` is its instruction's first
            // word.
            let at = unsafe { previous_code.pc_of(st.pc.wrapping_sub(1)) };
            if self.chain.get(previous) == Some(&at) {
                return Some(Step::Skip);
            }
            return moved("generator chain moved: another pc");
        }
        let code = code_of(level);
        // SAFETY: a running frame's header holds its function.
        let function = unsafe { vm::frame::header(st.base, FUNC_SLOT) };
        if Gc::<Function>::exact(function).is_none_or(|function| function.code() != code) {
            return moved("generator chain moved: another code");
        }
        // SAFETY: the frame runs `code`; `st.pc - 1` is its instruction's first word.
        let offset = unsafe { code.pc_of(st.pc.wrapping_sub(1)) };
        if offset != expected {
            return moved("generator chain moved: another pc");
        }
        self.chain_at += 1;
        if let Some(frame) = self.frames.get_mut(level) {
            frame.caller_base = st.base;
            return Some(Step::Skip);
        }
        self.cur_base = st.base;
        self.st.base = st.base;
        self.st.kbase = self.code.kbase();
        None
    }

    // ── the interface of the per-opcode modules ─────────────────────────────────────────

    /// A restored object in a seeded frame, or an unchanged fixed input in the
    /// physical root frame whose tag the parent guarded.
    fn parent_object(&mut self, slot: u16, floor: u32) -> RecResult<Option<IrRef>> {
        let index = usize::from(slot);
        let mut r = self.slots.get(index).copied().unwrap_or_default();
        if r == IrRef::NONE_OPERAND && u32::from(slot) < floor {
            r = self.emit(IrOp::SLOAD, IrType::OBJ, slot, 0)?;
            self.put(index, r);
        }
        Ok((r != IrRef::NONE_OPERAND && !r.is_const() && self.ir.ty(r).base() == IrType::OBJ).then_some(r))
    }

    /// The trace's IR (constants are interned through it; reads are free).
    pub const fn ir(&mut self) -> &mut IrBuf {
        &mut self.ir
    }

    /// Emits `op t op1 op2` through FOLD and CSE; a guard (`t` with `GUARD`) takes the
    /// instruction's snapshot first. `IrRef(0)` when the instruction folded away (only nil
    /// instructions do).
    ///
    /// # Errors
    /// `trace too long` when the buffer is full; `guard always fails` when FOLD proves the
    /// guard can never hold.
    pub fn emit(&mut self, op: IrOp, t: IrType, op1: u16, op2: u16) -> RecResult<IrRef> {
        let op2 = if op == IrOp::SLOAD && usize::from(op1) < self.js_fixed_root {
            op2 | crate::ir::ops::SLOAD_GC_LOCAL
        } else {
            op2
        };
        if !self.virtual_matches.is_empty() {
            // Any instruction that uses a virtual match array (a store into it, a call it
            // reaches, a box that lets it escape) may change what its elements read later.
            js::regexp_match::forget_used(self, op, op1, op2);
        }
        if !self.parent_children.is_empty() {
            if !header::preserves(op) {
                self.parent_children.clear();
            } else if op == IrOp::ISTORE {
                let at = self.ir.ins(IrRef(op1));
                self.parent_children.retain(|&(_, i, _)| at.op() == IrOp::IREF && at.op2 != i);
            } else if op == IrOp::ILOAD {
                let at = self.ir.ins(IrRef(op1));
                if at.op() == IrOp::IREF
                    && let Some(&(_, _, value)) = self.parent_children.iter()
                        .find(|&&(owner, i, _)| owner == at.ref1() && i == at.op2)
                {
                    if t.base() == IrType::OBJ { return Ok(value); }
                    if t.base() == IrType::VAL { return self.boxed(value); }
                }
            }
        }
        if !self.parent_headers.is_empty() {
            if !header::preserves(op) {
                self.parent_headers.clear();
            } else if op == IrOp::FLOAD && !t.is_guard()
                && let Some(&(_, field, bits)) = self.parent_headers.iter()
                    .find(|&&(obj, field, _)| obj.0 == op1 && field as u16 == op2)
            {
                match (field, t.base()) {
                    (Field::HdrType, IrType::PTR) => return full(self.ir.kptr(bits)),
                    (Field::HdrAux, IrType::U32) => return full(self.ir.k32(IrType::U32, bits as u32)),
                    _ => {}
                }
            }
        }
        if op == IrOp::ERRCHK && self.generator().is_some() {
            // An exception raised in a generator body unwinds in its frame: the raise exit
            // pushes the bodies as the running frames their consumers' resumes push (ADR
            // 0117), which needs real bodies only and the state as it is now (not an inlined
            // consumer's mark or an elided raise's state).
            if !self.bodies_run_at_exits() || self.snap_override.is_some() || self.elided.is_some()
            {
                return Err(Abort("raising helper in a generator body"));
            }
            let snap = self.snapshot_layout(self.pc, true, Vec::new())?;
            self.max_top = self.max_top.max(u32::from(snap.top));
            self.max_frames = self.max_frames.max(self.depth());
            full(
                self.ir
                    .snapshot(snap.pc, snap.top, snap.depth, snap.layout, &snap.entries),
            )?;
            self.needsnap = true;
        } else if op == IrOp::ERRCHK {
            // The exit kind is per snapshot: an `ERRCHK` starts a snapshot of its own (the
            // same state) and is its only guard; the instruction's next guard takes another.
            self.take_snapshot(self.pc, 0)?;
            self.needsnap = true;
        } else if t.is_guard() {
            self.snap()?;
        }
        if matches!(op, IrOp::ILOAD | IrOp::ALOAD) {
            self.tell_apart(IrIns::new(op, t, op1, op2))?;
        }
        if op.is_memory_store() || op.is_atomic() || matches!(op, IrOp::CALLS | IrOp::CALLG) {
            self.stored = true;
        }
        let keeps = op == IrOp::CALLS
            && crate::helpers::table()
                .get(usize::from(op2))
                .is_some_and(|info| info.effects.keeps_versions());
        if matches!(op, IrOp::CALLG | IrOp::CALLS)
            && !keeps
            && (!self.dependencies.is_empty()
                || self.view_bounds
                || !self.pinned_cells.is_empty()
                || !self.layout_slots.is_empty())
        {
            // Code the call runs may change what the trace depends on (not a helper that
            // stores only into sets or an iterator's state).
            self.deps_stale = true;
        }
        let before = self.ir.nins();
        match full(self.opt.emit(&mut self.ir, op, t, op1, op2))? {
            Folded::Ref(r) => {
                if r >= before && self.js_fixed_root != 0 && op.is_call_point() {
                    self.note_js_publication(r);
                }
                Ok(r)
            }
            Folded::Drop => Ok(IrRef::NONE_OPERAND),
            Folded::Fail(_) => Err(Abort("guard always fails")),
        }
    }

    /// Notes that the recording depends on the version `version` of field `field` of the
    /// heap constant `constant` (`crate::deps` registered it instead of a guard).
    pub fn note_dependency(&mut self, constant: IrRef, field: Field, version: u32) {
        let dependency = (constant, field, version);
        if !self.dependencies.contains(&dependency) {
            self.dependencies.push(dependency);
        }
    }

    /// Notes that the recording loads the dict entry `place` under a layout dependency.
    pub(crate) fn note_layout_slot(&mut self, place: access::EntryPlace) {
        if !self.layout_slots.contains(&place) {
            self.layout_slots.push(place);
        }
    }

    /// Notes that the recording holds the contents `value` of the constant cell `cell` as a
    /// constant (`access::load_cell`, under a dependency on the cell).
    pub(crate) fn note_pinned_cell(&mut self, cell: IrRef, value: Value) {
        if !self.pinned_cells.contains(&(cell, value)) {
            self.pinned_cells.push((cell, value));
        }
    }

    /// Notes that the recording relies on no backing cell having shrunk (`js::typed`).
    pub(crate) const fn note_view_bounds(&mut self) {
        self.view_bounds = true;
    }

    /// Guards every dependency's version again (`FLOAD field == K32`), every pinned `const`
    /// cell's contents (`note_pinned_cell`), and that no backing
    /// cell shrank when the views rely on it, at the loop root's
    /// header `pc` (its snapshot), when a `CALLG` or `CALLS` was recorded since: the call may
    /// have changed one while the trace runs, which no invalidation stops. Within an
    /// iteration every use after the first such call is guarded anyway (`deps::depend`
    /// refuses from there), so only the next iteration's uses before its first call need
    /// this check, which the copied loop body makes at the end of each iteration.
    fn recheck_dependencies(&mut self, pc: u32) -> RecResult<()> {
        self.deps_stale = false;
        self.pc = pc;
        self.needsnap = true;
        let dependencies = self.dependencies.clone();
        for (constant, field, version) in dependencies {
            let loaded = self.emit(IrOp::FLOAD, IrType::U32, constant.0, field as u16)?;
            let expected = full(self.ir.k32(IrType::U32, version))?;
            self.guard(IrOp::EQ, loaded, expected)?;
        }
        let layout_slots = self.layout_slots.clone();
        access::guard_entries_in_place(self, &layout_slots)?;
        for (cell, value) in self.pinned_cells.clone() {
            let loaded = self.emit(IrOp::FLOAD, IrType::VAL, cell.0, Field::CellContents as u16)?;
            let expected = self.kval(value)?;
            self.guard(IrOp::EQ, loaded, expected)?;
        }
        if self.view_bounds {
            // The typed array views of the next iteration are not checked: no cell shrank.
            let flag = access::kptr(self, vm::js_runtime::buffers::bounds_shrunk_flag() as usize)?;
            let shrunk = self.emit(IrOp::XLOAD, IrType::U8, flag.0, crate::ir::ops::XLOAD_VOLATILE)?;
            let zero = full(self.ir.k32(IrType::U8, 0))?;
            self.guard(IrOp::EQ, shrunk, zero)?;
        }
        Ok(())
    }

    /// Emits the guard compare `op a b`.
    ///
    /// # Errors
    /// As [`Self::emit`].
    pub fn guard(&mut self, op: IrOp, a: IrRef, b: IrRef) -> RecResult<()> {
        self.emit(op, IrType::NIL.guarded(), a.0, b.0).map(drop)
    }

    /// Guards that the helper call `result` did not decline (`NE result MISSING`), for a
    /// helper whose `MISSING` only means it declined these inputs. The guard gets its own
    /// snapshot, flagged [`crate::ir::snap::SNAP_DECLINED`]: a side trace starting at its exit
    /// would record the same call, so the engine grows no start chain there.
    pub fn guard_accepted(&mut self, result: IrRef) -> RecResult<()> {
        let missing = self.kval(Value::MISSING)?;
        self.take_snapshot(self.pc, crate::ir::snap::SNAP_DECLINED)?;
        self.needsnap = false;
        self.guard(IrOp::NE, result, missing)?;
        self.needsnap = true;
        Ok(())
    }

    /// Guards apart the objects that keep the load `load` (about to be emitted) from being
    /// forwarded (`opt::mem::alias_blockers`): when a store to the same slot of another
    /// object ref lies between the load and an earlier access to its location, and the
    /// recording saw both refs hold different objects, a guard `NE a b` per such pair lets
    /// the memory optimiser forward the load. In a loop over fixed objects the guards are
    /// loop invariant, and the loads become loop-carried values. An exit of such a guard
    /// (the two refs are one object this time) re-executes the instruction.
    ///
    /// Only a root loop speculates so ([`TraceStart::apart`]), and only on objects that stay
    /// the same over its iterations: [`Self::close`] gives the recording up
    /// ([`VARYING_IDENTITY`]) when such a guard is not loop invariant, and the loop is recorded
    /// without them from then on (a linked list's nodes are two objects in one iteration and
    /// one in the next: the guard would exit over and over).
    ///
    /// Nothing is guarded when a pair is not known to differ, after a store of the
    /// instruction being recorded, or past [`IDENTITY_GUARDS`] guards in the trace.
    fn tell_apart(&mut self, load: IrIns) -> RecResult<()> {
        if !self.start.apart
            || self.stored
            || self.identity_guards.len() >= IDENTITY_GUARDS
            || self.objects.len() < 2
        {
            return Ok(());
        }
        let pairs = crate::opt::mem::alias_blockers(&self.ir, crate::helpers::table(), load);
        if pairs.is_empty() {
            return Ok(());
        }
        let differ = pairs.iter().all(|&(a, b)| {
            matches!((self.object_address(a), self.object_address(b)), (Some(x), Some(y)) if x != y)
        });
        if !differ {
            return Ok(());
        }
        for (a, b) in pairs {
            let guard = self.emit(IrOp::NE, IrType::NIL.guarded(), a.0, b.0)?;
            self.identity_guards.push(guard);
        }
        Ok(())
    }

    /// Replay-based BigInt fusion needs the complete trace's uses and maps.
    /// Run before DCE and loop copying so the ordinary passes see only the
    /// fused arithmetic and the newly shortened live ranges.
    fn finish_arithmetic(&mut self) {
        self.finish_arithmetic_of(false);
    }

    /// [`Self::finish_arithmetic`] for a trace that closes as a loop (`looping`): its fused
    /// big-int regions repeat, so they pay off on narrower operands.
    fn finish_arithmetic_of(&mut self, looping: bool) {
        if !self.knobs.nosink {
            if let Some(map) = crate::opt::bigfuse::fuse(&mut self.ir, &self.int_widths, looping) {
                // Keep the recorder's refs naming the same instructions.
                let remap = |r: IrRef| match r.0.checked_sub(crate::ir::REF_BIAS) {
                    Some(i) if usize::from(i) < map.len() => map[usize::from(i)],
                    _ => r,
                };
                let dropped = IrRef(crate::ir::REF_BIAS);
                self.identity_guards.retain_mut(|r| {
                    *r = remap(*r);
                    *r != dropped
                });
                let ir = &self.ir;
                self.int_widths.retain_mut(|(r, _)| {
                    *r = remap(*r);
                    *r != dropped && ir.op(*r) != IrOp::XLOAD
                });
            }
            crate::opt::bigint::fuse(&mut self.ir);
        }
        dce::dce(&mut self.ir);
    }

    /// Packs the finished trace's square roots and divisions two at a time (`opt::pair`, ADR
    /// 0171) unless `X2_JIT_NOPAIR`: before sinking, while the buffer still has its chains,
    /// so that sinking and store deferral see the instructions in their final order.
    fn pair_operations(&mut self) {
        if !self.knobs.nopair {
            pair::pair(&mut self.ir);
        }
    }

    /// Takes the instruction's snapshot (the state before it) unless already taken.
    ///
    /// # Errors
    /// `trace too long` when the snapshot map is full.
    pub fn snap(&mut self) -> RecResult<()> {
        if self.needsnap {
            self.take_snapshot(self.pc, 0)?;
            self.needsnap = false;
        }
        Ok(())
    }

    /// Starts a pure run at the loop-frame instruction being recorded, unless one is going:
    /// until it ends, every snapshot is the state before that instruction. A run lasts while
    /// the instructions recorded only compute registers from exact builtin values (no effect
    /// outside the frame, nothing that runs Python), so an exit may run them all again; a
    /// consumer (`BUILD_STR`) may then drop what only the run's own instructions used.
    ///
    /// # Errors
    /// `trace too long` when the slot map cannot be read.
    pub fn begin_run(&mut self) -> RecResult<()> {
        if self.run.is_none() && self.frames.is_empty() && self.elided.is_none() {
            let snap = self.snapshot_parts(self.pc)?;
            self.run = Some(Run {
                start: self.ir.nins(),
                snap,
            });
        }
        Ok(())
    }

    /// The first IR ref of the pure run being recorded, if any.
    pub fn run_start(&self) -> Option<IrRef> {
        self.run.as_ref().map(|run| run.start)
    }

    /// Ends the pure run being recorded, if any.
    pub fn end_run(&mut self) {
        self.run = None;
    }

    /// A frame local is still represented by a trace-created cell. An opaque helper
    /// must not expose the physical frame before that binding has been written back.
    pub(crate) fn has_recorded_cell(&self) -> bool {
        self.ir.chain(IrOp::NEWCELL).0 != 0 && self.slots.iter().any(|&slot| {
            !slot.is_const() && self.ir.op(slot) == IrOp::NEWCELL
        })
    }

    /// A helper which inspects guest frames needs their actual slots, not just a
    /// published PC. CALLG (or a stitch) materializes them before handing off.
    pub(crate) fn has_virtual_js_locals(&self) -> bool {
        self.prune_js_locals
            && (self.code.js_local_sets().is_some()
                || self.frames.iter().any(|frame| frame.caller_code.js_local_sets().is_some()))
    }

    /// How many slots of the slot map hold `r`.
    pub fn slots_holding(&self, r: IrRef) -> usize {
        self.slots.iter().filter(|&&slot| slot == r).count()
    }

    /// Makes every slot of the slot map holding `old` hold `new`: an object of this trace
    /// that only slots refer to, replaced by an equal one the guest cannot tell apart.
    pub(crate) fn replace_held(&mut self, old: IrRef, new: IrRef) {
        for index in 0..self.slots.len() {
            if self.slots[index] == old {
                self.put(index, new);
            }
        }
    }

    /// True when the JavaScript `insn`, which keeps a pure run going ([`Self::continues_run`]),
    /// starts one ([`Self::begin_run`]): int arithmetic (index computations), a cell read or a
    /// pure string method's load. Guards up to the run's end then exit to the state before it
    /// and the interpreter computes its registers again, so no snapshot holds the intermediate
    /// values (indices, character codes), which compiled code then neither boxes nor keeps.
    /// Float arithmetic starts none: its exits keep their own resume points, so the side
    /// traces of a value changing type count against separate sites.
    fn starts_run(&self, insn: &Insn) -> bool {
        let int = |value: Value| value.is_int();
        self.code.has_flags(CodeFlags::JS)
            && match insn.op {
                Op::JS_BINOP => int(self.value(insn.b)) && int(self.value(insn.c)),
                Op::JS_BINOP_K => int(self.value(insn.b)) && self.code.consts().get(insn.c).copied().is_some_and(int),
                Op::LOAD_CELL | Op::JS_LOAD_METHOD => true,
                _ => false,
            }
    }

    /// True when `insn` keeps a pure run going: it writes only registers, from constants or
    /// exact builtin values (ints, floats, bools, `None`, strs), and jumps only forward.
    /// JavaScript also reads cells, number elements of typed arrays and a string's code units.
    fn continues_run(&self, insn: &Insn) -> bool {
        let primitive = vm::js_runtime::js_leaf_primitive;
        let js = self.code.has_flags(CodeFlags::JS);
        let name_is = |name, expected: &[u8]| {
            objects::Gc::<objects::string::Str>::exact(name)
                .is_some_and(|s| objects::string::narrow_units(&s) == Some(expected))
        };
        let builtin = |slot: usize| {
            matches!(
                self.value(slot).kind(),
                Kind::Int | Kind::BigInt | Kind::Float | Kind::Bool | Kind::None | Kind::Str
            )
        };
        match insn.op {
            Op::LOAD_CONST | Op::LOAD_SMALLINT | Op::LOAD_NONE | Op::LOAD_BOOL | Op::MOVE => true,
            Op::JMP => insn.target() > insn.pc,
            Op::BR_TRUE | Op::BR_FALSE => insn.target() > insn.pc && builtin(insn.a),
            Op::JS_UNARY => insn.c == JS_UNARY_TOSTRING as usize && primitive(self.value(insn.b)),
            Op::JS_BINOP => primitive(self.value(insn.b)) && primitive(self.value(insn.c)),
            Op::JS_BINOP_K => {
                primitive(self.value(insn.b))
                    && self.code.consts().get(insn.c).copied().is_some_and(primitive)
            }
            Op::JS_BR_TRUTHY => insn.target() > insn.pc && primitive(self.value(insn.a)),
            Op::LOAD_GLOBAL if js => self.code.global_sites().get(insn.d as usize)
                .is_some_and(|site| name_is(site.name, b"String")),
            Op::JS_LOAD_METHOD => self.value(insn.b).is_str()
                && self.code.attr_sites().get(insn.c).is_some_and(|site| {
                    [b"padStart".as_slice(), b"padEnd", b"charCodeAt", b"codePointAt"]
                        .iter()
                        .any(|name| name_is(site.name, name))
                }),
            Op::LOAD_CELL => js,
            Op::JS_GET_ELEM if js => {
                self.value(insn.c).is_int()
                    && vm::js_runtime::buffers::typed_array(&self.value(insn.b))
                        .is_some_and(|array| !array.kind().is_bigint())
            }
            Op::CALL if js => insn.c == 1 && insn.b.checked_sub(2)
                .is_some_and(|callee| calls::string_conversion(self, self.value(callee), insn.b).is_some()),
            Op::CALL_METHOD if js => self.value(insn.b).is_str()
                && insn.b.checked_sub(2).is_some_and(|callee| {
                    use vm::js_runtime::JsLeaf::{StringCharCodeAt, StringCodePointAt, StringPadEnd, StringPadStart};
                    match vm::js_runtime::JsLeaf::of(self.value(callee)) {
                        Some(StringPadStart | StringPadEnd) => true,
                        // An index converts without a callback.
                        Some(StringCharCodeAt | StringCodePointAt) => {
                            insn.c <= 1 && (insn.c == 0 || primitive(self.value(insn.b + 1)))
                        }
                        _ => false,
                    }
                }),
            Op::ADDVV
            | Op::SUBVV
            | Op::MULVV
            | Op::TRUEDIVVV
            | Op::FLOORDIVVV
            | Op::MODVV
            | Op::LSHIFTVV
            | Op::RSHIFTVV
            | Op::ANDVV
            | Op::XORVV
            | Op::ORVV => builtin(insn.b) && builtin(insn.c),
            Op::ADDVK
            | Op::SUBVK
            | Op::MULVK
            | Op::TRUEDIVVK
            | Op::FLOORDIVVK
            | Op::MODVK
            | Op::LSHIFTVK
            | Op::RSHIFTVK
            | Op::ANDVK
            | Op::XORVK
            | Op::ORVK => builtin(insn.b),
            Op::ADDKV
            | Op::SUBKV
            | Op::MULKV
            | Op::TRUEDIVKV
            | Op::FLOORDIVKV
            | Op::MODKV
            | Op::LSHIFTKV
            | Op::RSHIFTKV
            | Op::ANDKV
            | Op::XORKV
            | Op::ORKV => builtin(insn.c),
            Op::FORMAT_VALUE => builtin(insn.b) && (insn.x & 4 == 0 || self.value(insn.c).is_str()),
            Op::BUILD_STR => true,
            _ => false,
        }
    }

    /// Takes a snapshot of the slot map as it is now, resuming at word offset `pc` of the
    /// current frame, for the instruction's following guards: an instruction whose effect
    /// already happened (a generator step) must not be re-executed by its exits.
    ///
    /// # Errors
    /// `trace too long` when the snapshot map is full.
    pub fn snap_after(&mut self, pc: u32) -> RecResult<()> {
        self.take_snapshot(pc, 0)?;
        self.needsnap = false;
        Ok(())
    }

    /// Takes a `SNAP_SYNC` snapshot resuming at word offset `pc` (after `CALLG`): exits
    /// through it restore nothing.
    ///
    /// # Errors
    /// `trace too long` when the snapshot map is full.
    pub fn sync_snap(&mut self, pc: u32) -> RecResult<()> {
        let top = self.top(pc, 0)?;
        full(self.ir.snapshot(pc, top, 0, SNAP_SYNC, &[]))?;
        self.needsnap = false;
        Ok(())
    }

    /// The typed value of slot `slot` of the current frame: its ref, or an `SLOAD` guarded on
    /// the runtime kind of the value; a `val` ref is unboxed (guarded). `True`, `False` and
    /// `None` read as their constants.
    ///
    /// # Errors
    /// As [`Self::emit`].
    pub fn get(&mut self, slot: usize) -> RecResult<IrRef> {
        let r = self.typed_slot(slot)?;
        let value = self.value(slot);
        self.note_object(r, value);
        Ok(r)
    }

    /// Runtime witness for a typed heap ref (including cells loaded through closures).
    /// A witness only selects a speculation: emitted identity guards prove it.
    fn note_object(&mut self, r: IrRef, value: Value) {
        if value.is_heap() && !r.is_const() && self.ir.ty(r).is_heap() {
            let noted = (r, self.ir.ins(r), value.addr());
            if self.objects.last() != Some(&noted) {
                self.objects.push(noted);
            }
        }
    }

    fn object_address(&self, r: IrRef) -> Option<usize> {
        if self.ir.op(r) == IrOp::KOBJ {
            return Some(self.ir.payload(r) as usize);
        }
        // After an IR rollback the same ref may denote a different instruction.
        let now = self.ir.ins(r);
        self.objects.iter().rev().find_map(|&(object, ins, address)| {
            (object == r && (ins.o, ins.t, ins.op1, ins.op2) == (now.o, now.t, now.op1, now.op2))
                .then_some(address)
        })
    }

    /// [`Self::get`] without the note of the object read.
    fn typed_slot(&mut self, slot: usize) -> RecResult<IrRef> {
        let value = self.value(slot);
        let index = self.baseslot + slot;
        let existing = self.slots.get(index).copied().unwrap_or_default();
        if existing != IrRef::NONE_OPERAND {
            let t = self.ir.ty(existing);
            if is_kpri(t) {
                return Ok(IrBuf::kpri(t));
            }
            if t.base() == IrType::I64 {
                // A wide int (jit-ir.md §2.1) read typed: the immediate it holds now
                // (narrowed, guarded), or its boxed big int; the slot keeps the `i64`.
                if value.is_int() {
                    return access::narrow(self, existing);
                }
                let boxed = access::box_wide(self, existing)?;
                let t = value_type(value);
                if t == IrType::VAL || is_kpri(t) {
                    return Ok(boxed);
                }
                return self.emit(IrOp::UNBOX, t.guarded(), boxed.0, 0);
            }
            if t.base() != IrType::VAL {
                return Ok(existing);
            }
            return self.unbox(index, existing, value);
        }
        let t = value_type(value);
        if let Some(g) = self.generator() {
            let loaded = self.image_load(g, slot)?;
            self.put(index, loaded);
            return self.unbox(index, loaded, value);
        }
        let lit = self.load_literal(index)?;
        if t == IrType::VAL {
            let loaded = self.emit(IrOp::SLOAD, IrType::VAL, lit, 0)?;
            self.put(index, loaded);
            return self.unbox(index, loaded, value);
        }
        let parent = self.parent_types.iter().find(|&&(slot, ty)| {
            slot == index && (ty == t || (ty == IrType::I32 && t == IrType::INT))
        });
        let loaded = if let Some(&(_, ty)) = parent {
            let flags = if ty == IrType::I32 {
                SLOAD_PARENT | SLOAD_I32
            } else {
                SLOAD_PARENT
            };
            self.emit(IrOp::SLOAD, t, lit, flags)?
        } else {
            self.emit(IrOp::SLOAD, t.guarded(), lit, SLOAD_TYPECHECK)?
        };
        self.put(index, loaded);
        Ok(if is_kpri(t) { IrBuf::kpri(t) } else { loaded })
    }

    /// The value of slot `slot` of the current frame for a use that only moves it: its ref of
    /// any type, or an unguarded `val` `SLOAD`.
    ///
    /// # Errors
    /// As [`Self::emit`].
    pub fn get_val(&mut self, slot: usize) -> RecResult<IrRef> {
        let index = self.baseslot + slot;
        let existing = self.slots.get(index).copied().unwrap_or_default();
        if existing != IrRef::NONE_OPERAND {
            let t = self.ir.ty(existing);
            return Ok(if is_kpri(t) { IrBuf::kpri(t) } else { existing });
        }
        let loaded = if let Some(g) = self.generator() {
            self.image_load(g, slot)?
        } else if let Some(&(_, ty)) = self.parent_types.iter().find(|&&(s, _)| s == index) {
            let lit = self.load_literal(index)?;
            let (t, flags) = if ty == IrType::I32 {
                (IrType::INT, SLOAD_PARENT | SLOAD_I32)
            } else {
                (ty, SLOAD_PARENT)
            };
            self.emit(IrOp::SLOAD, t, lit, flags)?
        } else {
            let lit = self.load_literal(index)?;
            self.emit(IrOp::SLOAD, IrType::VAL, lit, 0)?
        };
        self.put(index, loaded);
        Ok(loaded)
    }

    /// The ref slot `slot` of the current frame holds in the slot map, without loading or
    /// unboxing it: `None` when the trace has neither read nor written it.
    pub fn peek(&self, slot: usize) -> Option<IrRef> {
        let r = self
            .slots
            .get(self.baseslot + slot)
            .copied()
            .unwrap_or_default();
        (r != IrRef::NONE_OPERAND).then_some(r)
    }

    /// The `val` in image slot `slot` of the generator `g` whose body is being recorded.
    fn image_load(&mut self, g: IrRef, slot: usize) -> RecResult<IrRef> {
        if self.is_virtual_body() {
            // An inlined consumer's body has no object: every slot it reads is in the map.
            return Err(Abort("consumer body reads an unknown slot"));
        }
        let at = access::gen_slot(self, g, slot)?;
        self.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)
    }

    /// Slot `slot` of the current frame now holds `r`.
    pub fn set(&mut self, slot: usize, r: IrRef) {
        if self.frames.is_empty()
            && let Some(temp) = slot.checked_sub(self.code.nlocals())
            && let Some(load) = self.own_load(slot, r)
        {
            if self.reassigned_loads.len() <= temp {
                self.reassigned_loads.resize(temp + 1, IrRef::NONE_OPERAND);
            }
            // A recording rollback need not undo this: retaining a write-back is safe.
            self.reassigned_loads[temp] = self.reassigned_loads[temp].max(load);
        }
        self.put(self.baseslot + slot, r);
    }

    /// The runtime value of slot `slot` of the current frame (before the instruction when
    /// called from `before`).
    pub fn value(&self, slot: usize) -> Value {
        // SAFETY: verified operands name slots of the running frame, which is live while the
        // recording runs in it.
        unsafe { *self.cur_base.add(slot) }
    }

    /// The handler state of the instruction being recorded, as `before` saw it.
    pub const fn st(&self) -> &St {
        &self.st
    }

    /// Inlined frames below the loop frame.
    pub const fn depth(&self) -> u32 {
        self.frames.len() as u32
    }

    /// The function ref of the current inlined frame; `None` in the loop frame,
    /// whose function is read from its header.
    pub fn inlined_function(&self) -> Option<IrRef> {
        self.frames.last().map(|frame| frame.function)
    }

    /// The generator object whose body is being recorded (the current frame is an inlined
    /// generator frame), if any.
    fn generator(&self) -> Option<IrRef> {
        self.frames.last().and_then(|frame| frame.generator)
    }

    /// True when the instruction being recorded (an `ITER_NEXT`, a `SEND` to a generator
    /// delegate, a `next(g)` `CALL` or a JS `g.next()` `CALL_METHOD`) may record a
    /// generator's body ([`Self::push_gen_frame`]): it runs in the loop frame or in an
    /// inlined generator body nested only in generator bodies, with room for one more.
    ///
    /// An asyncio task step's coroutine (ADR 0121) may also be resumed by the `CALL_EX` of an
    /// inlined function frame; generator bodies then sit above those function frames.
    pub fn can_push_gen(&self) -> bool {
        let Some(insn) = self.insn else {
            return false;
        };
        let shape = match self
            .frames
            .iter()
            .position(|frame| frame.generator.is_some())
        {
            None => self.frames.is_empty() || insn.op == Op::CALL_EX,
            Some(first) => {
                self.frames[first..]
                    .iter()
                    .all(|frame| frame.generator.is_some())
                    && (first == 0 || self.frames[first].task)
            }
        };
        self.consumer.is_none()
            && self.frames.len() < MAX_INLINE_DEPTH
            && shape
            && matches!(
                insn.op,
                Op::ITER_NEXT | Op::SEND | Op::CALL | Op::CALL_METHOD | Op::CALL_EX
            )
    }

    /// Marks the generator body just pushed ([`Self::push_gen_frame`]) as an asyncio task
    /// step's coroutine (ADR 0121).
    pub fn mark_task_step(&mut self) {
        if let Some(frame) = self.frames.last_mut() {
            frame.task = true;
        }
    }

    /// Ends the asyncio task step whose coroutine body (resumed by the `CALL_EX` at word
    /// offset `call` of the current frame, result register `ret_dst`) just yielded (`kind`
    /// 0) or returned (1) the boxed `value`: `TASK_STEP_FINISH` with the context the
    /// `CALL_EX` keeps in its saved register, then `None` in its result register.
    fn finish_task_step(
        &mut self,
        call: u32,
        ret_dst: u16,
        value: IrRef,
        kind: i64,
    ) -> RecResult<()> {
        let insn = decode(self.code, call).ok_or(Abort("undecodable instruction"))?;
        let previous =
            self.get_val(vm::generator::task_saved_slot(insn.b, usize::from(ret_dst)))?;
        let previous = self.boxed(previous)?;
        let kind = self.ki64(kind)?;
        crate::helpers::call(
            self,
            crate::helpers::TASK_STEP_FINISH,
            &[previous, value, kind],
        )?;
        self.set(usize::from(ret_dst), IrRef::NONE);
        Ok(())
    }

    /// Records that the generator `g` was made by the instruction being recorded with the
    /// image slots `params` (slot, value) stored: entering its body reads them from the map.
    pub fn note_fresh_gen(&mut self, g: IrRef, params: Vec<(usize, IrRef)>) {
        // (A ref a rolled-back recording made before names this object now.)
        self.fresh_gens.retain(|(made, _)| *made != g);
        self.fresh_gens.push((g, params));
    }

    /// Enters the body of the generator `g` (its value `g_value`, an exact generator suspended
    /// at a `YIELD`) for the `ITER_NEXT` or `SEND` being recorded (jit-ir.md §5.8): its
    /// slots are read from the object's image, its next `YIELD` suspends it as the
    /// interpreter would and hands the item to the `ITER_NEXT`'s A. The caller has emitted
    /// the guards on the object (`access::gen_frame_guards`).
    ///
    /// # Errors
    /// The abort when the body is not recorded: no generator, not suspended, no `OPTIMIZED`
    /// code or live sets.
    pub fn push_gen_frame(&mut self, g: IrRef, g_value: Value) -> RecResult<()> {
        let insn = self.insn.ok_or(Abort("generator outside an instruction"))?;
        if !self.can_push_gen() {
            return Err(Abort("generator body in an inlined frame"));
        }
        // An enclosing body's generator is running: resuming it is the interpreter's
        // "generator already executing" (the trace never marks the objects running).
        let enclosing: Vec<IrRef> = self
            .frames
            .iter()
            .filter_map(|frame| frame.generator)
            .collect();
        for outer in enclosing {
            self.guard(IrOp::NE, g, outer)?;
        }
        // So are the generators resumed one after the other (two `next()` calls of a loop
        // body): told apart, each one's image slots and state stay known across the other's
        // suspension, and what a body never writes is loaded once per trace.
        let address = g_value.to_bits();
        let others: Vec<IrRef> = self
            .resumed
            .iter()
            .filter(|&&(other, other_address)| other != g && other_address != address)
            .map(|&(other, _)| other)
            .collect();
        for other in others {
            self.guard(IrOp::NE, g, other)?;
        }
        if self.resumed.len() < RESUMED_MAX && self.resumed.iter().all(|&(other, _)| other != g) {
            self.resumed.push((g, address));
        }
        let object = AnyGen::downcast(g_value).ok_or(Abort("not a generator"))?;
        if !object.can_inline_image() {
            return Err(Abort("generator image is not inlineable"));
        }
        // A fresh generator (`Created`) starts its body: `ENTER`, then `RESUME` takes `None`.
        if !matches!(
            object.kind(),
            GenKind::Generator | GenKind::Coroutine | GenKind::AsyncGenerator
        ) || !matches!(object.state(), GenState::Suspended | GenState::Created)
        {
            return Err(Abort("generator not suspended"));
        }
        let code = object.func().code();
        if !code.has_flags(CodeFlags::OPTIMIZED) {
            return Err(Abort("generator without OPTIMIZED"));
        }
        // The VM picks the resume protocol by the callee: a method call resumes a JS generator
        // only through `Generator.prototype.next` (`resume_js_next`), a Python one only
        // through a stepping call (`g.__next__()`, `g.send(x)`: `resume_from_call`).
        let js_next = insn.op == Op::CALL_METHOD && code.has_flags(CodeFlags::JS);
        // JS `g.next(v)` sends `v` to a suspended body (a fresh one ignores it); read in the
        // caller's frame, before the body's is entered.
        let argument = if insn.op == Op::CALL_METHOD
            && insn.c == 1
            && object.state() == GenState::Suspended
        {
            Some(self.get(insn.b + 1)?)
        } else {
            None
        };
        // The resume writes the sent value where the last suspension said: a `YIELD` names
        // its B, an exit's synthetic suspension at the same pc names none.
        let send = object.send_slot();
        let loaded = self.emit(IrOp::FLOAD, IrType::U32, g.0, Field::GenSendSlot as u16)?;
        let expected = full(self.ir.k32(IrType::U32, send))?;
        self.guard(IrOp::EQ, loaded, expected)?;
        if object.state() != GenState::Created {
            self.guard_gen_exc_empty(g, object, code)?;
        }
        let live = live_of(code)?;
        let ret_dst = u16::try_from(insn.a).map_err(|_| Abort("slot out of range"))?;
        // The body's slots get slot-map indices above the loop frame's; they stand for image
        // slots and never for value-stack slots.
        let base_slot = self.baseslot + self.code.framesize() + FRAME_HEADER_SLOTS;
        let function_value = object.func().value(access::runtime(self));
        // The object's own function, as `gen_frame_guards` loaded it (only its code is
        // guarded: every evaluation of the generator's `def` or expression makes another
        // closure), through which the body reads its globals and free variables.
        let function = self.emit(
            IrOp::FLOAD,
            IrType::FUNC.guarded(),
            g.0,
            Field::GenFunc as u16,
        )?;
        self.frames.push(InlineFrame {
            base_slot,
            function,
            value: function_value,
            marker: function,
            ret_pc: insn.pc,
            ret_dst,
            nargs: 0,
            caller_code: self.code,
            caller_live: core::mem::replace(&mut self.live, live),
            caller_baseslot: self.baseslot,
            caller_base: self.cur_base,
            caller_last: self.last.take(),
            instance: None,
            generator: Some(g),
            discard: false,
            operator: None,
            seeded: false,
            created: object.state() == GenState::Created,
            asend: None,
            context: false,
            task: false,
            iter_call: None,
            emit: None,
            js_next,
            with_enter: false,
            eager: None,
        });
        self.code = code;
        self.baseslot = base_slot;
        // The interpreter's frame of the generator is pushed by the instruction: `after`
        // adopts its base.
        self.cur_base = core::ptr::null_mut();
        self.slots.truncate(base_slot);
        // Every slot dead at the body's start gets the value the interpreter's frame holds
        // there (`ENTER`'s `UNBOUND` for a fresh body's locals, else `None`): each suspension
        // and exit then stores it, so an image whose top they raise holds no stale slot (the
        // collector traces every slot below the top).
        let created = object.state() == GenState::Created;
        let resume = self.live.index_of(object.pc());
        let unbound = self.kval(Value::UNBOUND)?;
        let first = if created {
            code.clear_start()
        } else {
            code.nlocals()
        };
        for slot in first..code.framesize() {
            let reg = u32::try_from(slot).map_err(|_| Abort("slot out of range"))?;
            let dead = created
                || resume.map_or_else(
                    || slot >= object.image_top(),
                    |row| !self.live.contains(row, reg),
                );
            if dead {
                let value = if created && slot < code.nlocals() {
                    unbound
                } else {
                    IrRef::NONE
                };
                self.put(base_slot + slot, value);
            }
        }
        // A generator this trace made (`calls::new_generator`): its image holds the object and
        // the arguments the trace stored, so the body reads them without loading.
        // (A rolled-back recording may have reused the ref: it must still be that object.)
        let unboxed = self.ir.ins(g);
        let call = self.ir.ins(IrRef(unboxed.op1));
        let made_here = unboxed.op() == IrOp::UNBOX
            && call.op() == IrOp::CALLA
            && call.op2 == crate::helpers::GEN_NEW.0;
        if let Some(position) = self
            .fresh_gens
            .iter()
            .position(|(made, _)| *made == g && made_here)
        {
            let (_, params) = self.fresh_gens.swap_remove(position);
            self.put(base_slot, g);
            for (slot, value) in params {
                self.put(base_slot + slot, value);
            }
        }
        // A bare JS iterator step and Python __next__ have distinct missing values.
        if send != vm::generator::NO_SEND_SLOT {
            let received = if let Some(argument) = argument {
                argument
            } else if (js_next || (insn.op == Op::ITER_NEXT
                && code.has_flags(CodeFlags::JS)
                && self.frames.last().is_some_and(|frame| frame.caller_code.has_flags(CodeFlags::JS))))
                && object.state() == GenState::Suspended
            {
                self.kval(Value::UNDEFINED)?
            } else {
                IrRef::NONE
            };
            self.put(base_slot + send as usize, received);
        }
        Ok(())
    }

    /// Guards the handled-exception entry of the resumed generator `g` (`object`, running
    /// `code`) empty. An inlined body runs with its own entry unlinked (an `EXC_ENTER` in it
    /// changes the resumer's top entry, its `EXC_LEAVE` restores it), so the entry must hold
    /// nothing: the object was not suspended inside an `except` clause. Its `RETURN` then
    /// leaves the entry as `retire` does, and exits link an empty entry. Code without
    /// handlers never fills the entry.
    fn guard_gen_exc_empty(&mut self, g: IrRef, object: AnyGen, code: Gc<Code>) -> RecResult<()> {
        if code.exceptions().is_empty() {
            return Ok(());
        }
        if !object.exc().value().is_none() {
            return Err(Abort("generator suspended in an except clause"));
        }
        let entry = self.emit(IrOp::FLOAD, IrType::VAL, g.0, Field::GenExc as u16)?;
        let none = self.kval(Value::NONE)?;
        self.guard(IrOp::EQ, entry, none)
    }

    fn js_iter_result(&mut self, item: IrRef, done: bool) -> RecResult<IrRef> {
        let rt = access::runtime_mut(self);
        let mut key = |text| objects::intern::intern_static(rt, text)
            .map_err(|_| { rt.clear_exception(); Abort("iterator result key") });
        let (value_key, done_key) = (key("value")?, key("done")?);
        let done = self.constant(Value::from_bool(done))?;
        fixed_dict::new(self, &[(value_key, item), (done_key, done)])
    }

    /// `YIELD` in an inlined generator body: the object is suspended as `suspend` leaves it
    /// (`access::gen_suspend`: the image slots live at the `YIELD`, the resume and yield pcs,
    /// the image top, the state, the barrier), the body's frame is left and the item goes to
    /// the consumer's `ITER_NEXT` A.
    fn yield_frame(&mut self, insn: &Insn) -> RecResult<()> {
        let g = self
            .generator()
            .ok_or(Abort("yield outside a generator body"))?;
        // An `await` inside an async generator's body suspends its consumer too.
        let asend = self.frames.last().and_then(|frame| frame.asend);
        if asend.is_some() && insn.c as u32 == YIELD_DELEGATED {
            return Err(Abort("await in an async generator body"));
        }
        let registered = AnyGen::downcast(self.value(0))
            .is_some_and(|object| object.flags() & vm::generator::FINALIZER_REGISTERED != 0);
        // A delegated `YIELD` (in a `yield from` loop) resumes at its `SEND`, the two words
        // before it, or after a `WIDE` one at its next instruction (the `JMP` back).
        let resume = if insn.c as u32 == YIELD_DELEGATED && insn.next == insn.pc + 1 {
            insn.pc - 2
        } else {
            insn.next
        };
        // Under a handler `suspend` registers the object for finalization (its cleanup runs
        // when it dies). Only in a try body, outside every `except` clause: the trace never
        // saves the body's handled exception, which its running frame holds while recording
        // (a resumed body starts with it guarded empty, a fresh one empty, and the recorded
        // path decides the rest; a body a side trace starts in began before the recording).
        let protected = self.code.handler_at(insn.pc).is_some();
        if protected {
            let seeded = self.frames.last().is_some_and(|frame| frame.seeded);
            let in_clause = AnyGen::downcast(self.value(0))
                .is_none_or(|object| !object.exc().value().is_none());
            if seeded || in_clause {
                return Err(Abort("yield under a handler"));
            }
            if registered && asend.is_none() {
                // Registered once: the flag stays set while the object lives.
                let flags = self.emit(IrOp::FLOAD, IrType::U32, g.0, Field::GenFlags as u16)?;
                let mask = full(
                    self.ir
                        .k32(IrType::U32, vm::generator::FINALIZER_REGISTERED),
                )?;
                let set = self.emit(IrOp::BAND, IrType::U32, flags.0, mask.0)?;
                self.guard(IrOp::EQ, set, mask)?;
            }
        }
        let item = self.get_val(insn.a)?;
        // A guard while building the virtual result must exit to the YIELD,
        // before committing suspension, not to an already-completed next call.
        let js_result = if self.frames.last().is_some_and(|f| f.js_next) {
            Some(self.js_iter_result(item, false)?)
        } else {
            None
        };
        // An int, float, bool or `None` holds no reference: keeping it in the image is
        // unobservable, and storing the register is cheaper than a constant.
        let immediate = matches!(
            self.ty(item).base(),
            IrType::INT | IrType::FLT | IrType::TRUE | IrType::FALSE | IrType::NONE
        );
        let item = self.boxed(item)?;
        let image_top = self.code.live_top(insn.pc).min(self.code.framesize());
        let base = self.baseslot;
        let live: Vec<(usize, IrRef)> = (base..self.slots.len().min(base + image_top))
            .filter_map(|slot| {
                let r = self.slots[slot];
                (r != IrRef::NONE_OPERAND).then_some((slot - base, r))
            })
            .collect();
        // As `suspend`: a temporary holding the item that is dead at the resume point is
        // stored `None`, so the suspended object does not keep the item alive.
        // (A the send slot B: every resumption writes it first.)
        let drop_item = !immediate
            && insn.a >= self.code.nlocals()
            && (insn.a == insn.b || insn.a >= self.code.live_top(resume))
            && insn.a < image_top;
        // The send slot B is written by every resumption before anything reads it, and this
        // `YIELD` is under no handler: a temporary there is dead in the image. `None` goes
        // there instead of its value, which for a wide int would be a new big int per yield.
        // (A local stays: `gi_frame.f_locals` shows it while the object is suspended.)
        let dead_send = insn.b != insn.a && insn.b >= self.code.nlocals();
        let mut stored = Vec::with_capacity(live.len() + 1);
        for (slot, r) in live {
            if drop_item && slot == insn.a {
                continue;
            }
            if dead_send && slot == insn.b {
                let none = self.kval(Value::NONE)?;
                stored.push((slot, none));
                continue;
            }
            stored.push((slot, self.boxed(r)?));
        }
        if drop_item {
            let none = self.kval(Value::NONE)?;
            stored.push((insn.a, none));
        }
        let top = u32::try_from(image_top).map_err(|_| Abort("slot out of range"))?;
        let send_slot = u32::try_from(insn.b).map_err(|_| Abort("slot out of range"))?;
        access::gen_suspend(self, g, resume, insn.pc, send_slot, top, &stored)?;
        let frame = self
            .frames
            .pop()
            .ok_or(Abort("yield outside a generator body"))?;
        self.code = frame.caller_code;
        self.live = frame.caller_live;
        self.baseslot = frame.caller_baseslot;
        self.cur_base = frame.caller_base;
        self.last = frame.caller_last;
        self.slots.truncate(frame.base_slot);
        // Back in the consumer: what is emitted until its next instruction (the asend's
        // registration and state) is at its resuming instruction, whose pc a helper publishes
        // (a collection there frees the consumer's slots by liveness at that pc).
        self.pc = frame.ret_pc;
        self.needsnap = true;
        if protected && !registered && asend.is_none() {
            // (The helper registers an object only once.)
            let object = self.boxed(g)?;
            crate::helpers::call(self, crate::helpers::GEN_REGISTER, &[object])?;
        }
        if frame.task {
            return self.finish_task_step(frame.ret_pc, frame.ret_dst, item, 0);
        }
        self.set(usize::from(frame.ret_dst), js_result.unwrap_or(item));
        if let Some(asend) = asend {
            coro::asend_yielded(self, asend, g, registered)?;
        }
        Ok(())
    }

    /// `RETURN`/`RETURN_NONE` in an inlined generator body (the interpreter's `finish`): the
    /// object is left finished as `retire` leaves it (image top 0, state `Finished`; no frame
    /// object, guarded on entry), the body's frame is left, and the resuming instruction goes
    /// on as `deliver` makes it: a `SEND` gets the value in A (control at its jump target), an
    /// `ITER_NEXT` is exhausted (control past it, A unwritten).
    ///
    /// The object's handled-exception entry is empty there: the body started fresh, its code
    /// has no handlers, or [`Self::push_gen_frame`] guarded the entry empty; and the `RETURN`
    /// is outside a handler (else the recording ends).
    fn gen_return(&mut self, insn: &Insn) -> RecResult<()> {
        let frame = self
            .frames
            .last()
            .ok_or(Abort("return outside a generator body"))?;
        let g = frame
            .generator
            .ok_or(Abort("return outside a generator body"))?;
        // An async generator's return raises `StopAsyncIteration` in its consumer.
        let asend = frame.asend;
        if self.code.handler_at(insn.pc).is_some() {
            return Err(Abort("generator returned under a handler"));
        }
        let resumer =
            decode(frame.caller_code, frame.ret_pc).ok_or(Abort("undecodable instruction"))?;
        // `next(g)`, `g.__next__()` and `g.send(x)` raise `StopIteration` at the call when
        // their generator returns; a JS `g.next()` gets `{ value, done: true }`.
        let js_next = frame.js_next;
        if resumer.op == Op::CALL || (resumer.op == Op::CALL_METHOD && !js_next) {
            return Err(Abort("generator returned to next()"));
        }
        let value = if insn.op == Op::RETURN {
            let value = self.get_val(insn.a)?;
            self.boxed(value)?
        } else {
            IrRef::NONE
        };
        let js_result = if js_next {
            Some(self.js_iter_result(value, true)?)
        } else { None };
        for (field, t, bits) in [
            (Field::GenImageTop, IrType::U32, 0),
            (Field::GenState, IrType::U8, GenState::Finished as u32),
        ] {
            let bits = full(self.ir.k32(t, bits))?;
            let at = self.emit(IrOp::FREF, IrType::PTR, g.0, field as u16)?;
            self.emit(IrOp::FSTORE, IrType::NIL, at.0, bits.0)?;
        }
        // A finished object needs no finalization (`retire`): one registered at recording (a
        // coroutine from its creation) is withdrawn; the helper checks the flag itself.
        let registered = AnyGen::downcast(self.value(0))
            .is_some_and(|object| object.flags() & vm::generator::FINALIZER_REGISTERED != 0);
        if registered {
            let object = self.boxed(g)?;
            crate::helpers::call(self, crate::helpers::GEN_WITHDRAW, &[object])?;
        }
        let frame = self
            .frames
            .pop()
            .ok_or(Abort("return outside a generator body"))?;
        self.code = frame.caller_code;
        self.live = frame.caller_live;
        self.baseslot = frame.caller_baseslot;
        self.cur_base = frame.caller_base;
        self.last = frame.caller_last;
        self.slots.truncate(frame.base_slot);
        // Back in the consumer, at its resuming instruction (see `yield_frame`): the
        // `StopAsyncIteration` helpers publish that pc.
        self.pc = frame.ret_pc;
        self.needsnap = true;
        if let Some(asend) = asend {
            return coro::asend_returned(self, asend, g, frame.ret_pc);
        }
        if frame.task {
            return self.finish_task_step(frame.ret_pc, frame.ret_dst, value, 1);
        }
        if let Some(result) = js_result {
            self.set(usize::from(frame.ret_dst), result);
        } else if resumer.op == Op::SEND {
            self.set(usize::from(frame.ret_dst), value);
        }
        Ok(())
    }

    /// Enters the inlined frame of the Python call the instruction being recorded makes
    /// (LuaJIT `lj_record_call`): the callee `function` runs at `window` in the current frame
    /// with `nargs` parameters already bound in the slot map (`window..window + nargs`);
    /// its result goes to the instruction's A register and the caller resumes after it.
    /// From here on, slot accesses address the callee's frame. The caller of this function
    /// has guarded the callee's identity and emitted every guard of the instruction.
    ///
    /// # Errors
    /// The abort when the call is not inlined: not an exact function of that fast arity, no
    /// `OPTIMIZED` code or live sets, too deep, or recursion beyond [`MAX_RECURSION`].
    pub fn push_frame(&mut self, function: Value, window: usize, nargs: usize) -> RecResult<()> {
        self.push(function, Binding::Window(window), nargs, None, None)
    }

    /// Enters the inlined `__init__` frame of a class call (the interpreter's
    /// `frame::enter_cont_init`): `init` runs at `window` = the call's B + 2 with `nargs`
    /// parameters bound there, `instance` (the new object) first. The frame is a `CONT_INIT`
    /// frame: its `RETURN` guards a `None` result, and the caller's A receives `instance`.
    /// The caller guards `function_ref`'s version before allocating `instance`.
    /// Exits rebuild it with the instance and `None` in the two saved words below its header
    /// (`window - 5`, `window - 6`).
    ///
    /// # Errors
    /// As [`Self::push_frame`]; `window` must leave room for the saved words.
    pub(super) fn push_init_frame(
        &mut self,
        init: Value,
        function_ref: IrRef,
        window: usize,
        nargs: usize,
        instance: IrRef,
    ) -> RecResult<()> {
        self.push_constructor(
            init,
            window,
            nargs,
            ConstructorReturn::Python(instance),
            function_ref,
        )
    }

    /// Inlines a JS constructor, preserving its receiver on exits inside its body.
    /// The caller already guarded the constructor's current function version.
    pub(super) fn push_js_new_frame(
        &mut self,
        function: Value,
        function_ref: IrRef,
        window: usize,
        nargs: usize,
        receiver: IrRef,
    ) -> RecResult<()> {
        self.push_constructor(
            function,
            window,
            nargs,
            ConstructorReturn::JavaScript(receiver),
            function_ref,
        )
    }

    fn push_constructor(
        &mut self,
        function: Value,
        window: usize,
        nargs: usize,
        result: ConstructorReturn,
        function_ref: IrRef,
    ) -> RecResult<()> {
        if window < FRAME_HEADER_SLOTS + INIT_SAVED_SLOTS {
            return Err(Abort("malformed call window"));
        }
        self.push(
            function, Binding::Window(window), nargs, Some(result), Some(function_ref),
        )?;
        let (ConstructorReturn::Python(receiver) | ConstructorReturn::JavaScript(receiver)) = result;
        let base_slot = self.baseslot;
        self.put(base_slot - FRAME_HEADER_SLOTS - 2, IrRef::NONE);
        self.put(base_slot - FRAME_HEADER_SLOTS - 1, receiver);
        Ok(())
    }

    /// Enters the inlined frame of a Python function the instruction being recorded runs above
    /// the current frame's top (the interpreter's `frame::enter_py_above`: property getters and
    /// setters, special methods): `args` are its parameters, `after` says where its result
    /// goes. The caller of this function has guarded the function's identity.
    ///
    /// # Errors
    /// As [`Self::push_frame`].
    pub fn push_above_frame(
        &mut self,
        function: Value,
        args: &[IrRef],
        after: AboveResult,
    ) -> RecResult<()> {
        self.push(function, Binding::Above(args, after), args.len(), None, None)
    }

    /// [`Self::push_above_frame`] for a closure the caller has guarded by its code alone:
    /// `function_ref` is the live function, whose cells the frame reads.
    ///
    /// # Errors
    /// As [`Self::push_frame`].
    pub fn push_above_closure_frame(
        &mut self,
        function: Value,
        function_ref: IrRef,
        args: &[IrRef],
        after: AboveResult,
    ) -> RecResult<()> {
        self.push(function, Binding::Above(args, after), args.len(), None, Some(function_ref))
    }

    /// The current frame's top relative to its base (`frame::frame_top`): its frame size, or
    /// its `nargs` when larger.
    fn frame_top(&self) -> usize {
        let nargs = match self.frames.last() {
            Some(frame) => usize::from(frame.nargs),
            // SAFETY: the loop frame is live and its header is complete.
            None => FrameInfo::from_value(unsafe { vm::frame::header(self.frame_base, INFO_SLOT) })
                .nargs(),
        };
        self.code.framesize().max(nargs)
    }

    /// The body of [`Self::push_frame`], [`Self::push_init_frame`] (`instance`) and
    /// [`Self::push_above_frame`] (`Binding::Above`).
    fn push(
        &mut self,
        function: Value,
        binding: Binding<'_>,
        nargs: usize,
        instance: Option<ConstructorReturn>,
        guarded_function: Option<IrRef>,
    ) -> RecResult<()> {
        let insn = self.insn.ok_or(Abort("call outside an instruction"))?;
        if self.knobs.noinline {
            return Err(Abort("inlining switched off"));
        }
        // A plain call of an inlined frame with no loop-frame call to end before: the state
        // before the callee's frame, where a failure inside it can end the trace.
        let call_point = self.call_start.take().filter(|_| instance.is_none());
        // A call inside inlined generator bodies (ADR 0117): an exit inside the callee pushes
        // the bodies as the running frames their consumers' resumes push, which an async
        // generator stepped through an `asend` awaitable (its resume protocol) and a consumer's
        // virtual frame (`IrRef::NONE`) do not have.
        let in_body = self.generator().is_some();
        if in_body && !self.bodies_run_at_exits() {
            return Err(Abort("call in a generator body"));
        }
        let below_generators = self.frames.iter().any(|frame| frame.generator.is_some());
        let callee = Gc::<Function>::exact(function).ok_or(Abort("callee is not a function"))?;
        if callee.code().jit_policy().contains(vm::code::JitPolicy::NO_INLINE) {
            return Err(Abort("callee is not inlined (noInline)"));
        }
        if callee.entry().is_null() {
            return Err(Abort("callee code is deferred"));
        }
        // Every parameter slot (`*args` and `**kwargs` included) is bound in the window: the
        // fast arity, or a binding made at recording (`calls::inline_bound`).
        let params = callee.code();
        if params.is_resumable() || params.param_base() != 0 || params.param_count() != nargs {
            return Err(Abort("call needs the full binder"));
        }
        // The frame inlines the code the function has now: `f.__code__ = …` keeps the
        // function's identity (which the call guarded) and changes its `func.version` (a
        // dependency, or a guard in a loop trace, where code the trace calls may assign it:
        // without it a later iteration ran the old body and an exit inside it rebuilt the
        // frame on the new code).
        let function_ref = if let Some(guarded) = guarded_function {
            // A private construction, a code-guarded closure or a guarded constructor.
            guarded
        } else {
            let constant = self.kobj(function)?;
            let version = callee.version();
            crate::deps::guard_version(
                self, function, constant, Field::FuncVersion, version, version,
            )?;
            constant
        };
        let too_deep = self.frames.len() >= MAX_INLINE_DEPTH;
        // SAFETY: the loop frame is live and its header holds its function.
        let loop_function = unsafe { vm::frame::header(self.frame_base, FUNC_SLOT) };
        let active = self
            .frames
            .iter()
            .filter(|frame| frame.value == function)
            .count()
            + usize::from(loop_function == function);
        // A self call of an entry trace's function past the unroll limit links the trace to
        // its own entry (up-recursion); any other deep recursion is not recorded.
        // (A class call's `__init__` up-recurses too: the tail builds its `CONT_INIT` frame.)
        let uprec = self.entry && loop_function == function;
        // A call not inlined (too deep, recursion) links to the callee's entry trace when it
        // has one (jit.md §14.1); any other deep call is not recorded.
        let refused = too_deep || (active >= MAX_RECURSION && !uprec);
        // A recursive call at the unroll depth (its function already runs `UPREC_DEPTH` times
        // in the recording) links to the callee's live entry trace; so does a refused one.
        // Below that depth it is inlined, in side and continuation traces as in the entry
        // trace: the base cases of a tree recursion then run without frames or links.
        // (A class call's `__init__` frame links too: the tail builds it as the interpreter
        // does, and its return links back through the `CONT_INIT` continuation.)
        // So does a callee with a loop of its own: inlining it would end at its loop (a
        // stitch), while its entry trace already leads into the loop's trace.
        let has_loops = !callee.code().loops().is_empty();
        if below_generators && (refused || active > 0 || has_loops) && !self.calls_run_at_exits() {
            // A link inside generator bodies leaves through its last snapshot, whose exit
            // pushes the bodies as running frames (`compile`): only bodies an exit can push.
            return Err(Abort("call link in a generator body"));
        }
        let context = match binding {
            Binding::Above(_, AboveResult::Context { previous, .. }) => Some(previous),
            _ => None,
        };
        let iter_call = match binding {
            Binding::Above(_, AboveResult::IterCall { kind, .. }) => Some(kind),
            _ => None,
        };
        let emit = match binding {
            Binding::Above(_, AboveResult::Emit { flags, .. }) => Some(flags),
            _ => None,
        };
        let with_enter = match binding {
            Binding::Above(_, AboveResult::WithEnter { exit, .. }) => Some(exit),
            _ => None,
        };
        let plain = context.is_none()
            && iter_call.is_none()
            && emit.is_none()
            && with_enter.is_none()
            && self.frames.iter().all(InlineFrame::plain_return);
        // Above an inline async call's body a callee is still recorded along the path it
        // takes; only a link is out.
        let above_eager = !plain
            && context.is_none()
            && iter_call.is_none()
            && emit.is_none()
            && with_enter.is_none()
            && self.frames.iter().all(|frame| frame.plain_return() || frame.eager.is_some());
        if !plain && (refused || active > 0 || (has_loops && !above_eager)) {
            // A link's tail writes plain frame markers, not a `CONT_CONTEXT`, `CONT_MAP` or
            // `CONT_FILTER` frame.
            return Err(Abort(if too_deep {
                "call too deep"
            } else {
                "call link in a context frame"
            }));
        }
        // A callee with loops of its own is inlined along the path the call takes now (a
        // method returning early, before its loop, as a cache check does); only when that path
        // reaches one of its loops does the recording link to the callee's entry trace,
        // which already leads into the loop's trace ([`Self::close_loop_link`]). A loop nest,
        // which cannot end inside a callee, links at the call.
        let link_call = if refused
            || active >= UPREC_DEPTH
            || (has_loops && self.start.nest && !above_eager)
        {
            self.entry_trace(callee.code())
        } else {
            None
        };
        let loop_link = if link_call.is_none() && has_loops && !above_eager {
            self.entry_trace(callee.code())
        } else {
            None
        };
        if refused && link_call.is_none() {
            return Err(Abort(if too_deep {
                "call too deep"
            } else {
                "recursion"
            }));
        }
        let code = callee.code();
        if !code.has_flags(CodeFlags::OPTIMIZED) {
            return Err(Abort("callee without OPTIMIZED"));
        }
        let live = live_of(code)?;
        let ret_slot = match binding {
            Binding::Window(_) | Binding::Above(_, AboveResult::Discard) => insn.a,
            Binding::Above(
                _,
                AboveResult::Write(slot)
                | AboveResult::Operator { dst: slot, .. }
                | AboveResult::Context { dst: slot, .. }
                | AboveResult::IterCall { dst: slot, .. }
                | AboveResult::Emit { dst: slot, .. }
                | AboveResult::WithEnter { dst: slot, .. },
            ) => slot,
        };
        let operator = match binding {
            Binding::Above(_, AboveResult::Operator { flags, a, b, .. }) => Some((flags, a, b)),
            _ => None,
        };
        let ret_dst = u16::try_from(ret_slot).map_err(|_| Abort("slot out of range"))?;
        let nargs = u16::try_from(nargs).map_err(|_| Abort("too many arguments"))?;
        let window = match binding {
            Binding::Window(window) => {
                // Parameters the trace has not read yet are loaded now: the callee's frame never
                // is.
                for slot in window..window + usize::from(nargs) {
                    self.get_val(slot)?;
                }
                window
            }
            // `enter_py_above` / `enter_cont`: the frame starts past the caller's top, the
            // saved words and its header.
            Binding::Above(..) => {
                let saved = if operator.is_some() {
                    INIT_SAVED_SLOTS
                } else if context.is_some() {
                    CONTEXT_SAVED_SLOTS
                } else if iter_call == Some(IterCallKind::Filter) {
                    FILTER_SAVED_SLOTS
                } else if with_enter.is_some() {
                    WITH_ENTER_SAVED_SLOTS
                } else {
                    0
                };
                self.frame_top() + saved + FRAME_HEADER_SLOTS
            }
        };
        let discard = matches!(binding, Binding::Above(_, AboveResult::Discard));
        let base_slot = self.baseslot + window;
        if in_body {
            // An exit inside the callee pushes the body's frame too.
            let body = self.baseslot + self.code.framesize() + FRAME_HEADER_SLOTS;
            self.max_top = self.max_top.max(u32::try_from(body).unwrap_or(u32::MAX));
        }
        let marker = if function_ref.is_const() { function_ref } else { self.kobj(code.value(access::runtime(self)))? };
        self.frames.push(InlineFrame {
            base_slot,
            function: function_ref,
            value: function,
            marker,
            ret_pc: insn.next,
            ret_dst,
            nargs,
            caller_code: self.code,
            caller_live: core::mem::replace(&mut self.live, live),
            caller_baseslot: self.baseslot,
            caller_base: self.cur_base,
            caller_last: self.last.take(),
            instance,
            generator: None,
            discard,
            operator: operator.map(|(flags, ..)| flags),
            seeded: false,
            created: false,
            asend: None,
            context: context.is_some(),
            task: false,
            iter_call,
            emit,
            js_next: false,
            with_enter: with_enter.is_some(),
            eager: None,
        });
        self.code = code;
        self.baseslot = base_slot;
        self.cur_base = self.cur_base.wrapping_add(window);
        // The callee's slots past its parameters are its own from here on.
        self.slots.truncate(base_slot + usize::from(nargs));
        if let Binding::Above(args, _) = binding {
            self.slots.truncate(base_slot);
            for (index, &arg) in args.iter().enumerate() {
                self.put(base_slot + index, arg);
            }
        }
        if let Some((_, a, b)) = operator {
            // The operands, kept below the header for the interpreter's continuation.
            let saved = base_slot - FRAME_HEADER_SLOTS - INIT_SAVED_SLOTS;
            self.put(saved, a);
            self.put(saved + 1, b);
        }
        if let Some(previous) = context {
            // The previous context, kept below the header for the continuation's exit.
            self.put(
                base_slot - FRAME_HEADER_SLOTS - CONTEXT_SAVED_SLOTS,
                previous,
            );
        }
        if let Some(exit) = with_enter {
            // The bound `__exit__`, kept below the header for the continuation.
            self.put(base_slot - FRAME_HEADER_SLOTS - WITH_ENTER_SAVED_SLOTS, exit);
        }
        if let (Some(IterCallKind::Filter), Binding::Above(&[item], _)) = (iter_call, binding) {
            // The item the predicate tests, kept below the header for the continuation.
            self.put(base_slot - FRAME_HEADER_SLOTS - FILTER_SAVED_SLOTS, item);
        }
        let extent = base_slot + code.framesize() + FRAME_HEADER_SLOTS;
        self.max_top = self.max_top.max(u32::try_from(extent).unwrap_or(u32::MAX));
        self.max_frames = self.max_frames.max(self.depth());
        self.uprec = (uprec && active >= UPREC_DEPTH) || link_call.is_some();
        self.link_call = link_call;
        if let Some(id) = loop_link {
            self.loop_links.push(LoopLink {
                depth: self.frames.len(),
                id,
                point: None,
                before: None,
                frame: (function, base_slot, insn.next),
                count: 0,
            });
        }
        if let Some((point, slots, before)) = call_point {
            self.call_points.push(CallPoint {
                depth: self.frames.len(),
                call_pc: insn.pc,
                point: (point, slots),
                before,
                frame: (function, base_slot, insn.next),
            });
        }
        Ok(())
    }

    /// The current frame's base in the slot space of the loop frame.
    pub const fn baseslot(&self) -> usize {
        self.baseslot
    }

    /// The current frame's code.
    pub const fn code(&self) -> Gc<Code> {
        self.code
    }

    /// The address of word offset `pc` of the current frame's execution copy.
    pub fn pc_ptr(&self, pc: u32) -> *const Ins {
        self.code.at(pc)
    }

    /// A constant for the heap value `value` (`KOBJ` of its kind; `KVAL` for the rest),
    /// rooted for the recording and the trace.
    ///
    /// # Errors
    /// `trace too long` when the constants are full.
    pub fn kobj(&mut self, value: Value) -> RecResult<IrRef> {
        let Some(t) = IrType::of_heap_kind(value.kind()) else {
            return full(self.ir.kval(value.to_bits()));
        };
        // A short borrow: pushing allocates with Rust's allocator, never on the GC heap.
        let mut roots = self.roots.borrow_mut();
        if !roots.contains(&value) {
            roots.push(value);
        }
        drop(roots);
        full(self.ir.kobj(t, value.to_bits() & Value::PAYLOAD_MASK))
    }

    /// The constant of `value` with its precise type: `int`, `flt`, the fixed `None`/`False`/
    /// `True`, a heap kind ([`Self::kobj`]), or `KVAL` for specials.
    ///
    /// # Errors
    /// `trace too long` when the constants are full.
    pub fn constant(&mut self, value: Value) -> RecResult<IrRef> {
        match value.kind() {
            Kind::Int => full(self.ir.kint(value.as_int())),
            Kind::Float => full(self.ir.kflt(value.as_f64())),
            Kind::Bool => Ok(IrBuf::kbool(value.as_bool())),
            Kind::None => Ok(IrRef::NONE),
            Kind::Special => full(self.ir.kval(value.to_bits())),
            _ => self.kobj(value),
        }
    }

    /// `r` as a boxed `val`: itself when it is one, a `KVAL` for a constant, else `BOX`.
    ///
    /// # Errors
    /// As [`Self::emit`].
    pub fn boxed(&mut self, r: IrRef) -> RecResult<IrRef> {
        let t = self.ir.ty(r).base();
        if t == IrType::VAL {
            return Ok(r);
        }
        if t == IrType::I64 {
            // A wide int: `BOX` does not take `i64`.
            return access::box_wide(self, r);
        }
        if r.is_const() {
            let bits = self
                .ir
                .const_bits(r)
                .ok_or(Abort("constant without a value"))?;
            return full(self.ir.kval(bits));
        }
        self.emit(IrOp::BOX, IrType::VAL, r.0, 0)
    }

    /// The constant `KVAL` of `value`'s bits.
    ///
    /// # Errors
    /// `trace too long` when the constants are full.
    pub fn kval(&mut self, value: Value) -> RecResult<IrRef> {
        full(self.ir.kval(value.to_bits()))
    }

    /// The `int` constant `value` (a payload in the immediate range).
    ///
    /// # Errors
    /// `trace too long` when the constants are full.
    pub fn kint(&mut self, value: i64) -> RecResult<IrRef> {
        full(self.ir.kint(value))
    }

    /// The `flt` constant `value`.
    ///
    /// # Errors
    /// `trace too long` when the constants are full.
    pub fn kflt(&mut self, value: f64) -> RecResult<IrRef> {
        full(self.ir.kflt(value))
    }

    /// The raw `i64` constant `value`.
    ///
    /// # Errors
    /// `trace too long` when the constants are full.
    pub fn ki64(&mut self, value: i64) -> RecResult<IrRef> {
        full(self.ir.ki64(value))
    }

    /// The base type of `r`.
    pub fn ty(&self, r: IrRef) -> IrType {
        self.ir.ty(r).base()
    }

    /// Drops every slot ref (after `CALLG`, which may write any slot): later reads `SLOAD`
    /// again.
    pub fn forget_slots(&mut self) {
        self.parent_types.clear();
        self.slots.clear();
    }

    /// Whether the memory of the inlined frames is still as the last `CALLG` step in them left
    /// it ([`Self::step_memory`]): that step is the trace's last, no call point came after it
    /// (a helper may run code above the loop frame, a collection clears what no frame
    /// reports), and the trace is no loop (whose body's snapshots are copied for a later pass).
    fn frames_in_memory(&self) -> bool {
        let Some((callg, _)) = &self.step_memory else {
            return false;
        };
        !self.is_loop_root()
            && self.ir.chain(IrOp::CALLG) == *callg
            && (callg.0 + 1..self.ir.nins().0).all(|r| !self.ir.op(IrRef(r)).is_call_point())
    }

    /// `NORESTORE` when the snapshot being taken is a `CALLG` step's own and the memory of
    /// slot-map index `index` holds the value of `r` already (the ref the last step left
    /// there, or that slot's load after it), else no flag.
    fn held_in_memory(&self, index: usize, r: IrRef) -> u8 {
        let held = self.marks_memory
            && r != IrRef::NONE_OPERAND
            && self.step_memory.as_ref().is_some_and(|(_, slots)| {
                slots.get(index).is_some_and(|&kept| {
                    kept != IrRef::NONE_OPERAND && (kept == r || self.own_load(index, r) == Some(kept))
                })
            });
        if held { SnapEntry::NORESTORE } else { 0 }
    }

    /// Takes the snapshot a `CALLG` step inside inlined frames writes back, which no guard
    /// uses: what the frames' memory holds since the step before is not written again.
    ///
    /// # Errors
    /// `trace too long` when the snapshot map is full.
    pub(super) fn snap_step(&mut self) -> RecResult<()> {
        self.marks_memory = self.frames_in_memory();
        let taken = self.take_snapshot(self.pc, 0);
        self.marks_memory = false;
        self.needsnap = false;
        taken.map(|_| ())
    }

    /// Prepares a `CALLG` step inside the inlined frames (see [`generic`]): boxes the wide
    /// ints of the callers' slots and makes the coroutine of every inline async body that has
    /// none yet, so that the instruction's snapshot is one the step's code writes whole.
    ///
    /// # Errors
    /// The abort when a frame is one only an exit rebuilds (a generator body, a consumer's or
    /// an elided raise's state), or as [`Self::emit`].
    pub(super) fn open_frames(&mut self) -> RecResult<()> {
        if self.consumer.is_some()
            || self.deferred_gen.is_some()
            || self.elided.is_some()
            || self.snap_override.is_some()
            || self.frames.iter().any(|frame| frame.generator.is_some())
        {
            return Err(Abort("generic instruction in an inlined frame"));
        }
        for index in 0..self.baseslot.min(self.slots.len()) {
            let r = self.slots[index];
            if r != IrRef::NONE_OPERAND && self.ir.ty(r).base() == IrType::I64 {
                let boxed = access::box_wide(self, r)?;
                self.put(index, boxed);
                self.needsnap = true;
            }
        }
        for level in 0..self.frames.len() {
            if self.frames[level].eager.is_some_and(|eager| eager.lazy) {
                self.make_coroutine(level)?;
                // (The snapshot the helper's check took has the frame without it.)
                self.needsnap = true;
            }
        }
        Ok(())
    }

    /// Records the end of a `CALLG` step of the instruction at `pc` inside the inlined
    /// frames, which went on at `next` of the innermost one (see [`generic`]): the `CALLG`
    /// gets the distance, the loop frame's slots are forgotten, and the slots of the frame
    /// the step ran in that are live at `next` are loaded from the memory the step left.
    /// The frames between keep their refs: only a frame object can write a frame the
    /// instruction did not run in, and a step that made one leaves the trace.
    ///
    /// # Errors
    /// The abort for a step that went backwards or too far, or as [`Self::emit`].
    pub(super) fn close_frames(&mut self, pc: u32, next: u32) -> RecResult<()> {
        let distance = next
            .checked_sub(pc)
            .and_then(|distance| u16::try_from(distance).ok())
            .filter(|&distance| distance != 0 && distance < crate::ir::REF_BIAS)
            .ok_or(Abort("generic instruction in an inlined frame went backwards"))?;
        let callg = self.ir.chain(IrOp::CALLG);
        let step = self.ir.ins_mut(callg).ok_or(Abort("generic step without its CALLG"))?;
        step.op2 = distance;
        // The loop frame is real: anything may have written it.
        self.parent_types.clear();
        let first = self.frames.first().map_or(0, |frame| {
            frame.base_slot.saturating_sub(FRAME_HEADER_SLOTS + frame.saved_slots())
        });
        for slot in self.slots.iter_mut().take(first) {
            *slot = IrRef::NONE_OPERAND;
        }
        // What the step's snapshot listed is in the frames' memory now (written by this step
        // or held since the one before); a frame's function word is always written again.
        let mut memory = vec![IrRef::NONE_OPERAND; self.slots.len()];
        let snapno = self.ir.snaps().len().saturating_sub(1) as u32;
        for entry in self.ir.snap_values(snapno) {
            let index = entry.slot() as usize;
            if index >= first && index < memory.len() {
                memory[index] = self.slots[index];
            }
        }
        for frame in &self.frames {
            if let Some(header) = frame.base_slot.checked_add_signed(FUNC_SLOT)
                && let Some(word) = memory.get_mut(header)
            {
                *word = IrRef::NONE_OPERAND;
            }
        }
        // The frame the step ran in: what is live now, whoever wrote it. (Slot 0 of an async
        // body is its coroutine, which no instruction writes.)
        let code = self.code;
        let live = self.live.clone();
        let fixed = js_local_row(self.prune_js_locals, &code, next);
        let row = live.index_of(next);
        let base = self.baseslot;
        let eager = self.eager_body();
        for relative in usize::from(eager)..code.framesize() {
            let index = base + relative;
            let had = self.slots.get(index).is_some_and(|&r| r != IrRef::NONE_OPERAND);
            let js_fixed = fixed.filter(|_| relative < code.nlocals());
            let load = js_fixed.is_none_or(|(sets, row)| sets.needs_input(row, relative as u32))
                && match row {
                    Some(row) => live.contains(row, relative as u32),
                    None => had,
                };
            if index >= memory.len() {
                memory.resize(index + 1, IrRef::NONE_OPERAND);
            }
            memory[index] = IrRef::NONE_OPERAND;
            if load {
                let loaded = self.emit(IrOp::SLOAD, IrType::VAL, slot_literal(index)?, 0)?;
                self.put(index, loaded);
                memory[index] = loaded;
            } else if had {
                self.slots[index] = IrRef::NONE_OPERAND;
            }
        }
        self.step_memory = Some((callg, memory));
        Ok(())
    }

    /// The instruction runs through `CALLG`: `after` hands it to [`generic::after`].
    pub const fn note_generic(&mut self) {
        self.generic = true;
    }

    // ── internals ────────────────────────────────────────────────────────────────────────

    /// The `SLOAD` literal of slot-map index `index`. An inlined frame lives only in the
    /// trace (its slots are never written in memory while the trace runs), so every slot it
    /// reads has a ref: a load there is refused, except in a frame a side trace was seeded
    /// with, whose slots the parent's exit wrote.
    fn load_literal(&self, index: usize) -> RecResult<u16> {
        if let Some(frame) = self.frames.last() {
            // At side entry, seed_frames loaded every live input before anything can
            // collect. A JS fixed slot we subsequently forgot was dead; do not try to
            // reconstruct its old value from unreported memory behind a virtual frame.
            if !frame.seeded || (!self.ir.snaps().is_empty() && self.prune_js_locals
                && index - self.baseslot < self.code.nlocals()
                && self.code.js_local_sets().is_some())
            {
                return Err(Abort("unbound slot in an inlined frame"));
            }
        }
        slot_literal(index)
    }

    /// Writes the slot map.
    fn put(&mut self, index: usize, r: IrRef) {
        if self.slots.len() <= index {
            self.slots.resize(index + 1, IrRef::NONE_OPERAND);
        }
        self.slots[index] = r;
    }

    /// Unboxes the `val` ref `r` of slot-map index `index` to the kind of its runtime value
    /// `value`, updating the map.
    fn unbox(&mut self, index: usize, r: IrRef, value: Value) -> RecResult<IrRef> {
        let t = value_type(value);
        if t == IrType::VAL || is_kpri(t) {
            // Exact-value guard: the slot now reads as that constant.
            let k = self.constant(value)?;
            let bits = full(self.ir.kval(value.to_bits()))?;
            self.guard(IrOp::EQ, r, bits)?;
            if t != IrType::VAL {
                self.put(index, k);
            }
            return Ok(k);
        }
        let unboxed = self.emit(IrOp::UNBOX, t.guarded(), r.0, 0)?;
        self.put(index, unboxed);
        Ok(unboxed)
    }

    /// The snapshot extent at `pc` of the current frame for value entries up to `highest`
    /// (exclusive), relative to the loop BASE.
    fn top(&self, pc: u32, highest: u32) -> RecResult<u16> {
        let top = ((self.baseslot + self.code.live_top(pc)) as u32).max(highest);
        u16::try_from(top).map_err(|_| Abort("slot out of range"))
    }

    /// The `SLOAD` of `slot` that produced `r` (possibly through `UNBOX`).
    fn own_load(&self, slot: usize, mut r: IrRef) -> Option<IrRef> {
        if r.is_const() {
            return None;
        }
        let mut ins = self.ir.ins(r);
        if ins.op() == IrOp::UNBOX {
            r = ins.ref1();
            ins = self.ir.ins(r);
        }
        (ins.op() == IrOp::SLOAD && usize::from(ins.op1) == slot).then_some(r)
    }

    /// A dead binding has no SSA restore source. Do not write a sentinel to the frame:
    /// until the next collection it may still contain a perfectly valid old value.
    fn forget_dead_js_locals(&mut self, pc: u32) {
        let code = self.code;
        let Some((sets, row)) = js_local_row(self.prune_js_locals, &code, pc) else { return };
        let base = self.baseslot;
        if let Some(slots) = self.slots.get_mut(base..) {
            let end = slots.len().min(code.nlocals());
            sets.for_each_dead_input(row, end as u32, |slot| slots[slot as usize] = IrRef::NONE_OPERAND);
        }
    }

    /// The collector can invalidate only the slots not kept at the actual publication
    /// (possibly an earlier replay PC, or the physical root's inlined call). Rollbacks
    /// may leave a conservative extra restore; a newer load has fresh provenance.
    fn note_js_publication(&mut self, r: IrRef) {
        let ins = self.ir.ins(r);
        if ins.op() == IrOp::CALLG {
            self.js_step = self.js_step.max(r);
            return;
        }
        if !crate::helpers::collecting_publication(ins) { return; }
        // A collection may clear a JS fixed slot: its next load checks its tag again.
        self.parent_types.clear();
        let code = self.start.code;
        let Some(sets) = code.js_local_sets() else { return };
        let pc = crate::ir::snap::published_pc(&self.ir, r);
        let row = sets.row_containing(pc).filter(|_| (pc as usize) < code.canon().len());
        if self.js_cleared_at.is_empty() {
            self.js_cleared_at.resize(code.nlocals(), IrRef::NONE_OPERAND);
        }
        for (slot, last) in self.js_cleared_at.iter_mut().enumerate() {
            if row.is_none_or(|row| !sets.contains(row, slot as u32)) {
                *last = (*last).max(r);
            }
        }
    }

    /// An own SLOAD need not be written back if no step redefined it and no intervening
    /// GC could clear it. The finished IR (including optimized loops and their backedges)
    /// is also checked before installation.
    fn unmodified(&self, slot: usize, r: IrRef, clearable_fixed: bool) -> bool {
        let Some(load) = self.own_load(slot, r) else { return false };
        if clearable_fixed {
            return load > self.js_step
                && self.js_cleared_at.get(slot).is_none_or(|&last| load > last);
        }
        slot.checked_sub(self.start.code.nlocals())
            .and_then(|temp| self.reassigned_loads.get(temp))
            .is_none_or(|&last| load > last)
    }

    /// The source of a restored slot. An exact primitive is known from its type guard
    /// and has no dynamic machine value (unlike a general `bool`).
    fn snapshot_value(&self, r: IrRef) -> IrRef {
        let t = self.ir.ty(r);
        if t.is_prim() { IrBuf::kpri(t) } else { r }
    }

    /// Takes a snapshot of the slot map at word offset `pc` of the current frame with
    /// `flags` (jit-ir.md §5.2): the loop frame's changed live slots, then per inlined frame,
    /// outermost first, its frame marker and its changed live slots. A caller's slots are
    /// those below its callee's header that are live at its resume pc, its result register
    /// excluded; the current frame's are those live at `pc`.
    fn take_snapshot(&mut self, pc: u32, flags: u8) -> RecResult<u32> {
        if let Some(snap) = &self.snap_override {
            // Inside an inlined consumer: the state before its mark, which its exits run the
            // whole generator expression again from.
            return full(self.ir.snapshot(
                snap.pc,
                snap.top,
                snap.depth,
                flags | snap.layout,
                &snap.entries,
            ));
        }
        if let Some(elided) = &self.elided {
            // Inside an elided raise's handler: the state before the raise, at its instruction
            // in the frame it ran in.
            let snap = &elided.snap;
            return full(self.ir.snapshot(
                snap.pc,
                snap.top,
                snap.depth,
                flags | snap.layout,
                &snap.entries,
            ));
        }
        if let Some(run) = &self.run {
            // Inside a pure run: the state at its start, which its exits run again from.
            let snap = &run.snap;
            return full(self.ir.snapshot(
                snap.pc,
                snap.top,
                snap.depth,
                flags | snap.layout,
                &snap.entries,
            ));
        }
        let entries = core::mem::take(&mut self.snap_entries);
        let mut snap = self.snapshot_layout(pc, false, entries)?;
        let result = self.ir.snapshot(snap.pc, snap.top, snap.depth, flags | snap.layout, &snap.entries);
        snap.entries.clear();
        self.snap_entries = snap.entries;
        full(result)
    }

    /// The snapshot [`Self::take_snapshot`] takes at `pc` of the current frame with the slot
    /// map `slots` instead of the current one: an elided raise's, computed while its frames
    /// are still open.
    fn snapshot_with(&mut self, pc: u32, slots: Vec<IrRef>) -> RecResult<SnapParts> {
        let current = core::mem::replace(&mut self.slots, slots);
        let snap = self.snapshot_parts(pc);
        self.slots = current;
        snap
    }

    /// True when every inlined frame is a generator body an exit can push as a running frame
    /// (ADR 0117): an object's body (not an inlined consumer's virtual frame) whose consumer
    /// resumes it as a `SEND`, `ITER_NEXT` or `next(g)` would (not through an `asend`
    /// awaitable, whose resume protocol no exit builds).
    fn bodies_run_at_exits(&self) -> bool {
        self.frames
            .iter()
            .all(|frame| frame.generator.is_some_and(|g| g != IrRef::NONE) && frame.asend.is_none())
    }

    /// True when the inlined frames are generator bodies an exit can push as running frames
    /// ([`Self::bodies_run_at_exits`]), then only function frames called from the innermost
    /// one: the running layout of an exit inside a call made in a body (ADR 0117).
    fn calls_run_at_exits(&self) -> bool {
        let bodies = self
            .frames
            .iter()
            .take_while(|frame| frame.generator.is_some())
            .count();
        bodies > 0
            && self.frames[..bodies]
                .iter()
                .all(|frame| frame.generator != Some(IrRef::NONE) && frame.asend.is_none())
            && self.frames[bodies..]
                .iter()
                .all(|frame| frame.generator.is_none())
    }

    /// What [`Self::take_snapshot`] records at `pc`, but its flags.
    fn snapshot_parts(&self, pc: u32) -> RecResult<SnapParts> {
        self.snapshot_layout(pc, false, Vec::new())
    }

    /// [`Self::snapshot_parts`]; `raising` (an `ERRCHK` in a generator body) takes the running
    /// layout without a function frame above the innermost body (ADR 0117), whose raise
    /// unwinds in that body's pushed frame.
    fn snapshot_layout(&self, pc: u32, raising: bool, mut entries: Vec<SnapEntry>) -> RecResult<SnapParts> {
        let mut highest = 0;
        for level in 0..=self.frames.len() {
            let callee = self.frames.get(level);
            let saved = callee.map_or(0, InlineFrame::saved_slots);
            let (live, base, at, end, ret_dst) = match callee {
                // A `map`/`filter` step's caller goes on in the loop body, at its `ITER_NEXT`
                // or after the loop: the registers live at the `ITER_NEXT` (narrow, two
                // words), its A included (not written when the loop ends or the item is
                // rejected).
                // An `emit` listener's caller: its call window, which the continuation reads,
                // is live at the call (narrow, two words) and its A is written by the
                // continuation.
                Some(callee) if callee.iter_call.is_some() || callee.emit.is_some() => (
                    &callee.caller_live,
                    callee.caller_baseslot,
                    callee.ret_pc.saturating_sub(2),
                    callee.base_slot.saturating_sub(FRAME_HEADER_SLOTS + saved),
                    None,
                ),
                Some(callee) => (
                    &callee.caller_live,
                    callee.caller_baseslot,
                    callee.ret_pc,
                    callee.base_slot.saturating_sub(FRAME_HEADER_SLOTS + saved),
                    // The call's result register is written by the return, unless the callee
                    // raises into a handler of the caller covering the call: there the
                    // register keeps its value from before the call (tarfile's `tarinfo =
                    // None` before `fromtarfile` raises `EOFHeaderError`), so it is listed.
                    callee
                        .ret_pc
                        .checked_sub(1)
                        .is_none_or(|call| callee.caller_code.handler_at(call).is_none())
                        .then_some(usize::from(callee.ret_dst)),
                ),
                None => (&self.live, self.baseslot, pc, self.slots.len(), None),
            };
            // An asyncio task step's `CALL_EX` keeps the previous context in a spare header
            // word (ADR 0121), dead at the call by liveness but needed by the step's end.
            // An inline async call keeps its coroutine there while the body's frame runs.
            let eager_saved = callee.and_then(|callee| {
                let eager = callee.eager?;
                Some(base + vm::generator::task_saved_slot(eager.window, usize::from(callee.ret_dst)))
            });
            let task_saved = eager_saved.or_else(|| callee.filter(|callee| callee.task).and_then(|callee| {
                let call = decode(callee.caller_code, callee.ret_pc)?;
                Some(base + vm::generator::task_saved_slot(call.b, usize::from(callee.ret_dst)))
            }));
            let outer = level
                .checked_sub(1)
                .and_then(|outer| self.frames.get(outer));
            // An inlined generator body (always the innermost frame): its entries are image
            // slots of the object (jit-ir.md §5.8).
            let image = outer.is_some_and(|frame| frame.generator.is_some());
            let mut image_top = 0;
            if let Some(frame) = outer {
                if let Some(g) = frame.generator {
                    // The image extent at this generator's own suspend pc (`at`: the resuming
                    // `ITER_NEXT`/`SEND` of the next generator, or the snapshot pc); under a
                    // function frame inlined above the body, at the call (its last word, as
                    // the collector sees a caller), which a running exit pushes (ADR 0117).
                    let level_code = callee.map_or(self.code, |inner| inner.caller_code);
                    let calling = callee.is_some_and(|inner| inner.generator.is_none());
                    let suspend = if calling { at.saturating_sub(1) } else { at };
                    // A raise in the innermost body (`raising`) is unwound in the frame the exit
                    // pushes, at the raising instruction, whose collector set also holds the
                    // registers it reads and writes: the whole frame is restored (every body
                    // slot is mapped or valid in the image), so no slot above the live top is
                    // stale stack memory.
                    let extent = if raising && callee.is_none() {
                        level_code.framesize()
                    } else {
                        level_code.live_top(suspend)
                    };
                    let top = u16::try_from(extent).map_err(|_| Abort("slot out of range"))?;
                    image_top = u32::from(top);
                    let flags = consumer_flags(frame.caller_code, frame.ret_pc, frame.js_next);
                    entries.push(SnapEntry::consumed_generator(g, frame.ret_dst));
                    entries.push(SnapEntry(FrameData::new(frame.ret_pc, flags, top).0));
                } else {
                    let slot =
                        u32::try_from(frame.base_slot).map_err(|_| Abort("slot out of range"))?;
                    let data = FrameData::new(frame.ret_pc, frame.data_flags(), frame.data_nargs());
                    let marker = frame.marker;
                    entries.push(SnapEntry::frame(slot, marker, frame.ret_dst));
                    entries.push(SnapEntry(data.0));
                    if !frame.function.is_const() {
                        // Restore the function word like any other boxed slot. That gives
                        // it the same sink graph, alias identity and GC roots as a local.
                        let header = slot.checked_add_signed(FUNC_SLOT as i32)
                            .ok_or(Abort("malformed call window"))?;
                        entries.push(SnapEntry::new(header, frame.function, 0));
                        highest = highest.max(header + 1);
                    }
                }
            }
            let row = live.index_of(at);
            // A suspended caller is at the call, not its normal successor: its handler
            // may read a binding the normal continuation overwrites. Generator markers
            // already carry their consumer's instruction start.
            let level_code = callee.map_or(self.code, |inner| inner.caller_code);
            let suspended = callee.map_or(pc, InlineFrame::suspend_pc);
            let fixed = js_local_row(self.prune_js_locals, &level_code, suspended);
            // A generator body's image is listed up to its top, the call window of a function
            // frame inlined above it included (ADR 0117: the exit raises the image top, and
            // the collector traces every image slot below it; the pushes copy the image over
            // the window, whose header and arguments the stack entries then write).
            let stop = if image {
                base + image_top as usize
            } else {
                end
            };
            for slot in base..stop.min(self.slots.len()) {
                let r = self.slots[slot];
                if r == IrRef::NONE_OPERAND {
                    continue;
                }
                let relative = (slot - base) as u32;
                // Slot 0 of an inline async body is its coroutine, which the frame's
                // `YIELD`, `RETURN` and unwinding read whatever the liveness says.
                if relative == 0 && outer.is_some_and(|frame| frame.eager.is_some()) {
                    let held = self.held_in_memory(slot, r);
                    entries.push(SnapEntry::new(slot as u32, self.snapshot_value(r), held));
                    highest = slot as u32 + 1;
                    continue;
                }
                let js_fixed = fixed.is_some() && slot - base < level_code.nlocals();
                if js_fixed && fixed.is_some_and(|(sets, row)| !sets.needs_input(row, relative)) {
                    continue;
                }
                // Only the loop frame's slots stay in memory: an inlined frame's, a seeded
                // one's included, are listed whenever the map has them.
                if (level == 0 && self.unmodified(slot, r, js_fixed))
                    || (!image && !js_fixed && ret_dst == Some(slot - base))
                {
                    continue;
                }
                // Keep the same-slot SLOAD for the `unmodified` proof above, but never
                // ask an exit to recover its exact true/false/None from a register.
                // Such a load emits only a tag guard, not a native result.
                let r = self.snapshot_value(r);
                if image {
                    // An image's entries cover every mapped slot below its top, live or not:
                    // the exit raises `image_top`, and the collector traces each slot below
                    // it (the dead values `push_gen_frame` seeds included).
                    if relative < image_top {
                        entries.push(SnapEntry::new(relative, r, 0));
                    }
                    continue;
                }
                if !row.is_none_or(|row| live.contains(row, relative)) && task_saved != Some(slot) {
                    continue;
                }
                let held = if level == 0 { 0 } else { self.held_in_memory(slot, self.slots[slot]) };
                entries.push(SnapEntry::new(slot as u32, r, held));
                highest = slot as u32 + 1;
            }
            for slot in end..end + saved {
                let r = self.slots.get(slot).copied().unwrap_or(IrRef::NONE);
                let held = self.held_in_memory(slot, r);
                entries.push(SnapEntry::new(slot as u32, self.snapshot_value(r), held));
                highest = slot as u32 + 1;
            }
        }
        let (top, depth) = match self.frames.last() {
            // A generator body is not on the value stack: the extent is the consumer's, and
            // its marker is not a frame of the depth.
            // (Generator frames are open over the loop frame, all of them, or above inlined
            // function frames for an asyncio task step's coroutine (ADR 0121): the extent is the
            // consumer's frame at the outermost body's resuming instruction, and the function
            // frames below it are the depth.)
            Some(frame) if frame.generator.is_some() => {
                let first = self
                    .frames
                    .iter()
                    .position(|frame| frame.generator.is_some())
                    .unwrap_or(0);
                let outermost = self.frames.get(first).unwrap_or(frame);
                let consumer =
                    outermost.caller_baseslot + outermost.caller_code.live_top(outermost.ret_pc);
                let top = u32::try_from(consumer).map_err(|_| Abort("slot out of range"))?;
                let top =
                    u16::try_from(top.max(highest)).map_err(|_| Abort("slot out of range"))?;
                (top, first)
            }
            _ => (self.top(pc, highest)?, self.frames.len()),
        };
        // A function frame above inlined generator bodies (ADR 0117): the exit pushes the
        // generators as running frames, so the extent covers the innermost one's frame too.
        let innermost_body = self
            .frames
            .iter()
            .rposition(|frame| frame.generator.is_some_and(|g| g != IrRef::NONE));
        let running = innermost_body.is_some_and(|index| raising || index + 1 < self.frames.len());
        let top = match innermost_body {
            Some(index) if running => {
                let body = &self.frames[index];
                let code = self
                    .frames
                    .get(index + 1)
                    .map_or(self.code, |above| above.caller_code);
                let extent = body.base_slot + code.framesize() + FRAME_HEADER_SLOTS;
                top.max(u16::try_from(extent).map_err(|_| Abort("slot out of range"))?)
            }
            _ => top,
        };
        // A running exit makes every inlined generator frame a real frame.
        let depth = if running { self.frames.len() } else { depth };
        let depth = u8::try_from(depth).map_err(|_| Abort("call too deep"))?;
        Ok(SnapParts {
            pc,
            top,
            depth,
            layout: if running {
                crate::ir::snap::SNAP_GEN_RUNNING
            } else {
                0
            },
            entries,
        })
    }

    // ── recording steps ──────────────────────────────────────────────────────────────────

    /// The step before the instruction of `st` (core word fetched).
    ///
    /// # Safety
    /// `st` is a running handler's state at the start of an instruction; its thread is the
    /// recording's.
    unsafe fn before(&mut self, st: &St) -> Step {
        // SAFETY: caller contract.
        if self.insn.is_some() && !unsafe { self.enter_consumer(st) } {
            // Python run by the instruction being recorded (a native call's nested driver).
            self.nested += 1;
            if self.nested > NESTED_MAX {
                return Step::Stop(End::Abort(Abort("nested run too long")));
            }
            return Step::Skip;
        }
        // A pure run goes on only into an instruction recorded below that continues it: a
        // trace that closes, links or falls back here takes its snapshots as they are.
        let run = self.run.take();
        if self.chain_at < self.chain.len()
            // SAFETY: caller contract.
            && let Some(step) = unsafe { self.catch_up(st) }
        {
            return step;
        }
        if let Some(target) = self.caught.take() {
            // A raise recorded through inlined frames: the interpreter's unwinder must have
            // reached the same handler of the loop frame.
            // SAFETY: the loop frame runs `self.code`; `st.pc - 1` is its instruction start.
            let at_handler = st.base == self.frame_base
                && unsafe { self.code.pc_of(st.pc.wrapping_sub(1)) } == target;
            if !at_handler {
                return Step::Stop(End::Abort(Abort("exception left the handler")));
            }
        }
        if let Some(insn) = self.raised.take() {
            // The instruction that raised unwound to a handler of the loop frame.
            if st.base != self.frame_base {
                return Step::Stop(End::Abort(Abort("exception left the handler")));
            }
            // SAFETY: the loop frame runs `self.code`; `st.pc - 1` is its instruction start.
            let offset = unsafe { self.code.pc_of(st.pc.wrapping_sub(1)) };
            if let Err(abort) = self.handled(insn, offset) {
                return Step::Stop(End::Abort(abort));
            }
        }
        if let Some((add, store, _)) = self.dict_increment {
            if self.increment_missing {
                if st.base != self.cur_base {
                    return Step::Skip;
                }
                self.increment_missing = false;
            }
            // Do not close or link a trace between the bytecodes of the fused operation: they
            // are recorded through, an anchor at the add (the continuation of a `dict.get`
            // call) included.
            let pc = st.pc.wrapping_sub(1);
            if st.base == self.cur_base
                && let Some(offset) = self.code.offset_of(pc)
                && (offset == add || offset == store)
                && let Some(insn) = decode(self.code, offset)
            {
                self.insn = Some(insn);
                self.last = Some(offset);
                self.count += 1;
                return Step::Record;
            }
            return Step::Stop(End::Abort(Abort("dict increment path changed")));
        }
        // SAFETY: caller contract; only plain fields are read.
        let vm = unsafe { VmThread::from_thread_ref(st.th) };
        if vm.driver_native_sp() != self.native_sp {
            return self.fall_back(Abort("nested driver"));
        }
        if st.base != self.cur_base {
            return self.fall_back(Abort("call into Python: another frame runs"));
        }
        let start = st.pc.wrapping_sub(1);
        // SAFETY: the current frame runs `self.code`; `start` is its instruction's first word.
        let offset = unsafe { self.code.pc_of(start) };
        if let Some(skip) = self.js_skip {
            // Both successors are recorded already: the one the interpreter runs adds nothing,
            // up to the join, or to the `RETURN`, whose register gets the merged value.
            let ret = decode(self.code, offset).filter(|insn| insn.op == Op::RETURN);
            match (skip, ret) {
                (js::diamond::Skip::Join(join), _) if offset == join => {}
                (js::diamond::Skip::Return(value), Some(ret)) => self.set(ret.a, value),
                (js::diamond::Skip::Join(join), _)
                    if self.last.is_some_and(|last| offset > last) && offset < join =>
                {
                    return Step::Skip;
                }
                (js::diamond::Skip::Return(_), None) if self.last.is_some_and(|last| offset > last) => {
                    return Step::Skip;
                }
                _ => return Step::Stop(End::Abort(Abort("diamond arm left its join"))),
            }
            self.js_skip = None;
        }
        self.forget_dead_js_locals(offset);
        // Back at a loop root's header after a call that may have changed what the trace
        // depends on: the next iteration's uses before its first call are not guarded.
        if self.deps_stale
            && offset == self.header
            && self.frames.is_empty()
            && self.is_loop_root()
            && let Err(abort) = self.recheck_dependencies(offset)
        {
            return Step::Stop(End::Abort(abort));
        }
        // An armed stitch anchor (no trace yet) is recorded through: its saved instruction.
        // So is a stitch anchor with a trace inside an inlined frame: the continuation of a
        // call is no loop, and no trace links into another one from an inlined frame, so
        // ending there would give up every recording that inlines the function.
        let stitch_inlined = st.ins.op_byte() == JSTITCH && !self.frames.is_empty();
        let anchor = is_anchor(st.ins.op_byte()) && !self.armed(vm, offset) && !stitch_inlined;
        let backward = self.last.is_some_and(|last| offset <= last);
        // So is the anchor of a stitch trace in straight-line code (the continuation of a call
        // or of a return): the recording goes on to its frame's `RETURN`, its next call or a
        // loop header instead of ending with a link there, which would write every live value
        // back for the continuation to load and guard again.
        let anchor = anchor && (backward || !self.continuation(vm, offset));
        // A callee with an entry trace that is inlined only along a path that skips its loops
        // ([`LoopLink`]) has its loops, and those of everything it calls, neither recorded nor
        // unrolled: at the first back edge inside it, the recording links to its entry trace
        // as the call would have. (Unrolling short loops of such callees, as `small_trip` and
        // `inlined_short` would below, grew a cold stitch trace to 600 exits and 32 KB.)
        // So is a long path through one (past [`LOOP_LINK_BUDGET`] instructions), and past
        // [`LOOP_LINK_TOTAL`] instructions inside such callees in all.
        // A back edge or loop header of the current frame: not its `ENTER` (offset 0), which a
        // callee's first steps meet with `last` still the caller's call (or 0 again, at an
        // entry trace's `JENTER` over it).
        let loop_edge = offset != 0 && (backward || self.code.loops().contains(&offset));
        // Except a loop the engine knows to be short (its recordings left it: one pass and a
        // `return` from inside, blockTokens' `isBlankNewline(next)` on a text line), or the
        // first [`OUTER_LOOP_UNROLL`] passes of a side, entry or continuation recording
        // (`short_untraced`), which the recording unrolls within the budgets below: linking
        // there ended the trace in the callee's entry trace, whose return left the rest of the
        // caller's loop body (its continuation at a loop latch is never armed) to the
        // interpreter.
        let loop_edge = loop_edge
            && !(backward
                && ((self.side || self.entry || self.stitch) && self.unrolled_at(offset) < OUTER_LOOP_UNROLL
                    // SAFETY: the recording's thread has its engine registered for its life.
                    || unsafe { Engine::of(vm) }.is_some_and(|engine| engine.unroll_inner(self.code.at(offset)))));
        if !self.frames.is_empty() {
            let mut inside = false;
            let mut exceeded = false;
            for link in &self.loop_links {
                if link.depth <= self.frames.len() && link.point.is_some() {
                    inside = true;
                    exceeded |= loop_edge || self.count.saturating_sub(link.count) > LOOP_LINK_BUDGET;
                }
            }
            if inside {
                self.loop_link_spent += 1;
                exceeded |= self.loop_link_spent > LOOP_LINK_TOTAL;
            }
            if exceeded && self.loop_links.iter().any(|link| link.depth <= self.frames.len() && self.loop_link_valid(link)) {
                return self.fall_back(Abort("loop or long path of a linked callee"));
            }
        }
        // A root loop recording unrolls an inner loop whose trace runs only a few iterations
        // per entry, recording through its anchor (one trace for the loop nest).
        // A failed nest's replacement is an ordinary root. Even when the iterator now has
        // few items left, don't flatten the very loop whose hot exit retired that nest.
        let failed_inner = backward && self.is_loop_root()
            && (!self.frames.is_empty() || offset > self.header)
            // SAFETY: the recording's thread has its engine registered for its life.
            && unsafe { Engine::of(vm) }
                .is_some_and(|engine| engine.failed_inner(self.start.pc, self.code.at(offset)));
        let short_inner = anchor
            && backward
            && !failed_inner
            && self.frames.is_empty()
            && self.is_loop_root()
            && offset > self.header
            // SAFETY: the recording's thread has its engine registered for its life.
            && unsafe { Engine::of(vm) }
                .is_some_and(|engine| engine.short_inner_trace(self.code.at(offset)));
        // So does it an inner `for` loop whose iterator has only a few items left: a nest of
        // short loops (nbody's `advance`) becomes one trace. That holds for the loops of a
        // function the loop calls, too (ADR 0161): every loop of an inlined callee is nested
        // in the trace's own.
        // Code whose loops are all short (an array window body) unrolls in any recording.
        let bounded = self.code.jit_policy().contains(vm::code::JitPolicy::BOUNDED_LOOPS);
        let small_trip = backward && !failed_inner
            && (bounded
                || self.is_loop_root()
                || (!self.frames.is_empty() && (self.entry || self.stitch || self.side)))
            && if self.frames.is_empty() && !bounded {
                // Only a loop nested in the trace's own (an enclosing loop is left, not
                // unrolled).
                offset > self.header
            } else {
                self.consumer.is_none() && self.frames.iter().all(|frame| frame.generator.is_none())
            }
            && self.small_trip(offset);
        // A loop of an inlined callee that the engine knows to be short (its own recordings
        // keep leaving it, or it is blacklisted or retired for short runs: LuaJIT
        // `innerloopleft`) unrolls in any recording that inlines the callee, up to
        // `LOOP_UNROLL` back edges, instead of ending the recording before the call: an
        // early-exit scan (`for (…; i < len; …) if (…) return …`) whose counted distance says
        // nothing about its trip count.
        let inlined_short = backward
            && !failed_inner
            && !self.frames.is_empty()
            && self.consumer.is_none()
            && self.frames.iter().all(|frame| frame.generator.is_none())
            // SAFETY: the recording's thread has its engine registered for its life.
            && unsafe { Engine::of(vm) }.is_some_and(|engine| engine.unroll_inner(self.code.at(offset)));
        // An entry or continuation recording goes on through the header of a loop of its own
        // frame that the engine knows to be short (a trace of a few iterations per entry, or
        // one given up), unrolling it up to `LOOP_UNROLL` back edges, on to its frame's
        // `RETURN`: a small comprehension inside a small method becomes part of its trace.
        // Past the limit the recording closes at the header as before.
        // (Not in a generator resumed by Python: its loop's trace is where the generator call
        // links of a recursion through `yield from` run, so the continuation links into it.)
        let short_loop = (self.entry || self.stitch)
            && self.frames.is_empty()
            && (!self.code.is_resumable() || self.fed)
            && (backward || self.code.loops().contains(&offset))
            && self.unrolled_at(offset) < LOOP_UNROLL
            // SAFETY: the recording's thread has its engine registered for its life.
            && (bounded || unsafe { Engine::of(vm) }.is_some_and(|engine| {
                let at = self.code.at(offset);
                engine.short_inner_trace(at) || engine.unroll_inner(at)
            }));
        // So does a side trace or a root loop trace, through a loop of its own frame that has no
        // trace and that the engine knows to be short: its recordings left it (parseList's
        // continuation lines of an item: one or two passes per arrival) or it was given up.
        // Such a loop never gets a root trace of its own (its anchor only counts towards a long
        // activation, `LONG_LOOP_EDGES`), so stopping at its header would leave every arrival
        // to the interpreter, the rest of the outer body included, up to the outer loop's
        // anchor; and the outer loop's own recording would abort there ("inner loop") every
        // time. Past `LOOP_UNROLL` back edges the recording stops at the header as before.
        // A side trace also runs [`OUTER_LOOP_UNROLL`] passes of any other untraced loop
        // outside its root's loop before it stops at that loop's header for the loop's own
        // root trace (`outer_header`): arrivals through exits never pass that loop's anchor,
        // which counts only the back edges the interpreter runs, so a loop of one or two passes
        // per arrival (blockTokens' `while` over the next blank lines, entered from the exit of
        // the block extensions' loop) never trips and its arrivals stayed interpreted.
        // In an inlined callee, a side, entry or continuation recording runs
        // [`OUTER_LOOP_UNROLL`] passes of an untraced loop it does not know to be short yet
        // (a scan that returns from its first pass: `isBlankNewline(next)` on a text line, a
        // lazily built index of a source's backtick runs) instead of ending before the call:
        // that recording is made once, usually before the loop's own recordings show it short,
        // and its fall back left the callee's caller to the interpreter for good.
        let short_untraced = (backward || self.code.loops().contains(&offset))
            // SAFETY: the recording's thread has its engine registered for its life.
            && unsafe { Engine::of(vm) }.is_some_and(|engine| {
                if engine.trace_at(self.code, offset).is_some() {
                    return false;
                }
                let unrolled = self.unrolled_at(offset);
                if !self.frames.is_empty() {
                    return (self.side || self.entry || self.stitch)
                        && unrolled < OUTER_LOOP_UNROLL
                        && self.consumer.is_none()
                        && self.frames.iter().all(|frame| frame.generator.is_none());
                }
                if offset == self.header {
                    return false;
                }
                if (self.side || (self.is_loop_root() && !failed_inner))
                    && engine.unroll_inner(self.code.at(offset))
                {
                    return unrolled < LOOP_UNROLL;
                }
                self.side
                    && !bounded
                    && unrolled < OUTER_LOOP_UNROLL
                    && !self.in_root_loop(vm, offset)
                    && !self.encloses_root(vm, offset)
            });
        let short_inner = short_inner || small_trip || short_loop || inlined_short || short_untraced;
        // A side trace whose exit resumed at a compiled loop's own header records through
        // that anchor (its saved instruction) and links back to it when it comes round.
        // So does a sibling root at its anchor (`Engine::sibling_tail`).
        let own_start = (self.side || self.sibling) && self.count == 0 && offset == self.header;
        // An anchor inside an inlined generator body (the body's own loop, traced while a
        // native consumer fed it, or a stitch point) is recorded through like an untraced loop
        // header, its back edges unrolled: the consumer's trace cannot link into the body.
        let in_body = self.generator().is_some();
        // The fresh generator a loop-frame `SEND` entered, of the loop frame's own code
        // (recursion through `yield from`, nqueens), reaches a loop header with a live trace:
        // the trace ends with a generator call link into that trace, which runs the body in
        // its own frame (the recursion cannot be inlined).
        if anchor
            && in_body
            && let Some(target) = self.gen_call_target(vm, offset)
        {
            return match self.close_gen_call(offset, target) {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => self.fall_back(abort),
            };
        }
        let anchor = anchor && !short_inner && !own_start && !in_body;
        let inlined = !self.frames.is_empty();
        // A frame a loop link belongs to returned (or was dropped): its point is gone.
        while self.loop_links.last().is_some_and(|link| link.depth > self.frames.len()) {
            self.loop_links.pop();
        }
        while self.call_points.last().is_some_and(|point| point.depth > self.frames.len()) {
            self.call_points.pop();
        }
        if offset == 0
            && let Some(link) = self.loop_links.last_mut()
            && link.depth == self.frames.len()
            && link.point.is_none()
        {
            let point = self.ir.nins();
            link.before = (point.0 > 0).then(|| self.ir.ins(IrRef(point.0 - 1)));
            link.point = Some((point, self.slots.clone()));
            link.count = self.count;
        }
        if offset == 0
            && self.frames.len() == 1
            && self.frames[0].generator.is_none()
            && self.frames[0].plain_return()
        {
            // The callee of a loop-frame call starts: until the call returns, the trace can
            // still end here with a call link ([`Self::close_call`]).
            self.push_point = Some((self.ir.nins(), self.slots.clone()));
        }
        if offset == 0 && (inlined || (self.entry && self.count == 0)) {
            // `ENTER` (or the `JENTER` over it): of an entry trace's own frame, done by the
            // engine at entry; of an inlined callee, its locals become `UNBOUND` here. Either
            // way the interpreter runs it unrecorded.
            if inlined && let Err(abort) = self.enter_frame() {
                return self.fall_back(abort);
            }
            self.last = Some(0);
            return Step::Skip;
        }
        if self.count == 0 && !inlined && offset != self.header {
            // The interpreter went on elsewhere than the start the engine named (it resumed
            // from an exit, say): a trace recorded from here would skip its start.
            return Step::Stop(End::Abort(Abort("recording off its start")));
        }
        // A side trace runs through loops that have no trace (their back edges included) and
        // stops at the first compiled one (an anchor, normally the loop it left) or at its own
        // start, as LuaJIT's `rec_loop_interp` links side traces.
        // An entry trace stops at the first loop header of its frame (an anchor, a backward
        // jump's target, an entry of `Code::loops`): the loop gets its own root trace.
        let header = backward || self.code.loops().contains(&offset);
        // So does the header of a loop the baseline tier runs as a native numeric region: the
        // exit resumes in that code, which enters the region. Recording on would unroll the
        // loop until the trace grew too long.
        let region = self.side
            && !inlined
            && header
            // SAFETY: the recording's thread has its engine registered for its life.
            && unsafe { Engine::of(vm) }
                .and_then(Engine::baseline)
                .is_some_and(|tier| tier.has_js_region(self.code, offset));
        // Reaching the compiled loop of an ordinary callee need not rewind the
        // call and run it in baseline. The snapshot at the header already has
        // exactly the frames a call link materialises. Leave short-loop unrolling,
        // nest recordings and virtual or nonstandard continuations alone.
        if anchor && inlined && !self.start.nest && !self.knobs.noreclink
            && self.fill_slice.is_none() && self.inner_closable()
            // SAFETY: the running recorder's engine is registered for its lifetime.
            && let Some(engine) = unsafe { Engine::of(vm) }
            && let Some(id) = engine.trace_at(self.code, offset)
            && engine.trace(id).is_some_and(|trace| trace.kind == AnchorKind::Loop)
        {
            return match self.close_inner(offset, Link::Call(id)) {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        // A root loop recording that reaches, in its own frame, the anchor of another loop
        // with a live trace ends there and links into it (LuaJIT `LJ_TRLINK_ROOT`): the inner
        // loop's exit grows a side trace that runs the rest of the outer body back to this
        // trace's header.
        let root_link = self.is_loop_root()
            && anchor
            && offset != self.header
            // SAFETY: the recording's thread has its engine registered for its life.
            && unsafe { Engine::of(vm) }
                .is_some_and(|engine| engine.trace_at(self.code, offset).is_some());
        // A side trace back at its own start where no trace is anchored records the start
        // instruction once more (a `for` loop's `ITER_NEXT` on a fresh iterator jumps to its
        // loop's anchor, where the trace links) before it would close there with a tail.
        let through_start = self.side
            && !inlined
            && self.count > 0
            && offset == self.header
            && !anchor
            && !self.passed_start
            // SAFETY: the recording's thread has its engine registered for its life.
            && unsafe { Engine::of(vm) }
                .is_some_and(|engine| engine.trace_at(self.code, offset).is_none());
        if through_start {
            self.passed_start = true;
        }
        // Record up to four iterations of a small counted body in one trace.
        // Every latch is still guarded (including the scalar tail); the generated
        // loop's backedge poll is shared by the group. Budget the complete group,
        // so a call that expanded into a large body never gets duplicated. The group is a
        // whole number of periods of the iterations' paths ([`strip_admits`]): the loop body
        // copies the group, so a branch alternating with the counter (`i & 1`) in a group of
        // three would fail in the body's first copy at every entry.
        let crossing = !inlined && self.is_loop_root() && offset == self.header && backward
            && self.count > 0;
        if crossing {
            self.strip_paths.push(std::mem::replace(&mut self.strip_path, STRIP_PATH_SEED));
        }
        // Not a body of big-int operations: their limb loops dwarf what a group saves, and
        // a body with one copy of each fused region reuses that region's dead results'
        // storage (`opt::bigfuse::donate`).
        let strip = crossing
            && (self.unrolled_at(offset) as usize) < STRIP_GROUP - 1
            && strip_admits(&self.strip_paths, self.count)
            && self.trip_distance(offset).is_some_and(|distance| distance >= 4)
            && !crate::opt::bigfuse::records_fusable(&self.ir);
        // A side trace that reaches the header of a loop outside its root's loop (any loop,
        // under an entry or stitch root) stops there as an entry trace does: that loop gets
        // its own root trace. Unrolling it would record its iterations until the trace grew
        // too long, an abort that wastes the whole recording.
        // A loop around the root's own loop is recorded through, though: one of its
        // iterations leads back to the root's anchor, where the side trace links.
        let outer_header = self.side
            && !bounded
            && !inlined
            && header
            && !anchor
            && !short_untraced
            && offset != self.header
            && !self.in_root_loop(vm, offset)
            && !self.encloses_root(vm, offset);
        let closes = !inlined
            && self.count > 0
            && !strip
            && if self.entry || self.stitch {
                (anchor || header) && !short_loop
            } else {
                (offset == self.header && !through_start)
                    || (self.side && (anchor || region || outer_header))
                    || root_link
            };
        // A side trace follows the back edges of loops without a trace; a root loop trace
        // unrolls an inner loop the engine knows to be short (LuaJIT `innerloopleft`,
        // `loopunroll`).
        let in_generator = self.generator().is_some();
        let unrolls = strip || (!inlined || in_generator || small_trip || inlined_short || short_untraced)
            && backward
            && !anchor
            && (self.side
                || short_inner
                || in_generator
                || (self.is_loop_root() && !failed_inner
                    // SAFETY: the recording's thread has its engine registered for the
                    // recording's whole life.
                    && unsafe { Engine::of(vm) }
                        .is_some_and(|engine| engine.unroll_inner(self.code.at(offset)))));
        // A root loop whose types changed around the recorded iteration records another one
        // through its header instead of closing (`unstable::close_root`, ADR 0090).
        if closes && root_link && self.start.nest {
            // A loop nest closes its own loop or is nothing (ADR 0161): a trace that only
            // runs into another loop's trace covers none of the loops handed to it.
            return Step::Stop(End::Abort(Abort("loop nest does not close")));
        }
        if closes
            && root_link
            && !inlined
            && (self.header + 1..=self.latch).contains(&offset)
            && let Some(inner) = crate::baseline::loop_ranges(self.code.canon())
                .into_iter()
                .filter(|range| *range.start() == offset as usize)
                .map(|range| *range.end() as u32)
                .max()
            && crate::engine::loop_passes(self.code, self.header, self.latch, offset..=inner)
        {
            return Step::Stop(End::Abort(Abort(ENTERS_INNER_TRACE)));
        }
        if closes && self.fill_slice.is_some() {
            return Step::Stop(End::Abort(Abort("trace closes inside a slice fill")));
        }
        let instunroll = if closes {
            let closed = if self.side || self.entry || self.stitch || root_link {
                self.close_side(offset, Link::Stop).map(|()| true)
            } else {
                self.close_root()
            };
            match closed {
                Ok(true) => return Step::Stop(End::Closed),
                Ok(false) => true,
                Err(abort) => return Step::Stop(End::Abort(abort)),
            }
        } else {
            false
        };
        // An anchor byte is never recorded: it either closes (above) or ends the recording.
        let abort = if self.side && (anchor || region) && self.count == 0 {
            Some("side trace starts at a compiled loop")
        } else if (anchor && !strip) || (backward && !unrolls && !instunroll) {
            if !inlined && self.is_loop_root() && backward && !anchor && !unrolls && !instunroll {
                // An inner straight-line JS numeric region hides its loop counter from the
                // tracing engine, so an outer loop keeps aborting here instead of letting
                // the inner loop trace and link the outer loop back via a side trace.
                // SAFETY: the recording's thread has its engine registered for its life.
                if unsafe { Engine::of(vm) }
                    .and_then(Engine::baseline)
                    .is_some_and(|tier| tier.retire_js_region(self.code, offset, true))
                {
                    // SAFETY: `offset` is a live loop header of `self.code`.
                    unsafe { *self.code.loop_counter(offset) = 1 };
                }
            }
            Some("inner loop")
        } else if unrolls && self.unrolled_at(offset) >= LOOP_UNROLL {
            Some("loop unroll limit")
        } else if !inlined
            && !self.side
            && !self.entry
            && !self.stitch
            && !(self.header..=self.latch).contains(&offset)
        {
            Some("left the loop")
        } else if self.count >= MAX_INSTRUCTIONS {
            Some("trace too long")
        } else {
            None
        };
        if let Some(reason) = abort {
            // Inside an inlined callee this ends the call's recording (`call into Python`).
            return self.fall_back(Abort(reason));
        }
        let Some(mut insn) = decode(self.code, offset) else {
            return self.fall_back(Abort("undecodable instruction"));
        };
        // Recorded through an anchor (whatever word the dispatch hands over): the lowering sees
        // the instruction's own (possibly quickened) form, not the anchor's byte.
        // `st.ins` can already hold the saved byte; check the live execution word.
        // SAFETY: `start` is an instruction start of the recording's live frame.
        let saved = if is_anchor(unsafe { start.read() }.op_byte()) {
            // SAFETY: the recording's thread has its engine registered for its life.
            unsafe { Engine::of(vm) }.and_then(|engine| engine.saved_byte(start))
        } else {
            None
        };
        if let Some(saved) = saved {
            insn.form = Op::from_u8(saved).unwrap_or(insn.op);
        }
        if (self.side || self.entry || self.stitch)
            && !inlined
            && matches!(insn.op, Op::RETURN | Op::RETURN_NONE)
        {
            // A side or entry trace ends at the return of its frame: the interpreter runs the
            // `RETURN` (LuaJIT `LJ_TRLINK_RETURN`). A trace that would end before recording
            // anything does nothing but exit where it started.
            // The return target asks the thread's engine (the recording's first instruction
            // may be this `RETURN`).
            self.st = *st;
            // A trace of the return alone must pop the frame and continue in its caller.
            // An anchorable continuation may not have a trace yet.
            let caller = self.return_target();
            if self.count == 0 && caller.is_none() {
                // An entry trace of a function that only returns never pays.
                let reason = if self.entry {
                    "empty trace"
                } else {
                    "no return target yet"
                };
                return Step::Stop(End::Abort(Abort(reason)));
            }
            return match self.close_return(&insn, offset, caller) {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        if !inlined && self.is_loop_root() && matches!(insn.op, Op::RETURN | Op::RETURN_NONE) {
            // The loop frame returns: the recording left its loop (by `break`, or a loop exit
            // it followed) without coming back to the header.
            return Step::Stop(End::Abort(Abort("left the loop")));
        }
        if !inlined {
            // (A `SEND` the trace cannot record ends the trace before it as a call does, and so
            // does a `with` whose Python `__enter__` or `__exit__` cannot be inlined.)
            self.call_insn = matches!(
                insn.op,
                Op::CALL
                    | Op::CALL_KW
                    | Op::CALL_METHOD
                    | Op::CALL_EX
                    | Op::ITER_NEXT
                    | Op::SEND
                    | Op::WITH_ENTER
                    | Op::WITH_EXIT
            )
            .then_some(insn);
        }
        if !inlined {
            self.insn_start = self.ir.nins();
            self.insn_slots.clone_from(&self.slots);
            self.fused = None;
            self.push_point = None;
            self.track_mark(&insn, st);
        } else if self.consumer.is_none()
            && self
                .frames
                .iter()
                .all(|frame| frame.generator.is_none() && frame.plain_return())
        {
            // A generator-expression consumer may start in an inlined function's frame too.
            self.track_mark(&insn, st);
        }
        // A plain call of an inlined frame with no loop-frame call to end before: the state
        // before it, where a failure inside its callee can end the trace ([`CallPoint`]).
        self.call_start = (inlined
            && self.call_insn.is_none()
            && matches!(insn.op, Op::CALL | Op::CALL_METHOD | Op::CALL_KW))
        .then(|| {
            let point = self.ir.nins();
            let before = (point.0 > 0).then(|| self.ir.ins(IrRef(point.0 - 1)));
            (point, self.slots.clone(), before)
        });
        if inlined {
            self.inner_group = (insn.op == Op::CALL
                && decode(self.code, insn.next)
                    .is_some_and(|next| next.op == Op::GET_ITER && next.d as usize == insn.a))
            .then(|| Group {
                start: self.ir.nins(),
                slots: self.slots.clone(),
                pc: offset,
            });
        }
        if !inlined && !self.fed && insn.op == Op::YIELD && self.generator().is_none() {
            if (self.side || self.stitch) && !self.js_async_continuation() {
                // A side or continuation path of a generator resumed by Python that runs to
                // its `YIELD` is a fragment: entering and leaving it costs more than the few
                // instructions it covers.
                return Step::Stop(End::Abort(Abort("generator fragment")));
            }
            if self.count == 0 {
                // Nothing recorded before the `YIELD`: the trace would be empty.
                return Step::Stop(End::Abort(Abort("empty trace")));
            }
            // The loop frame suspends (a generator's loop resumed by Python): the trace ends
            // before the `YIELD`, whose tail exits to the interpreter to suspend it; a path
            // that does not yield stays a loop.
            // (A continuation root in a job frame ends the job itself: `record::job`.)
            let closed = match self.job_await(&insn) {
                Ok(false) => self.stitch(insn),
                ended => ended.map(drop),
            };
            return match closed {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        self.last = Some(offset);
        self.count += 1;
        if inlined || offset != self.header {
            // The root header itself starts every iteration: only the instructions after it
            // tell the iterations' paths apart.
            self.strip_path = (self.strip_path ^ self.code.at(offset).addr() as u64)
                .wrapping_mul(STRIP_PATH_PRIME);
        }
        if unrolls {
            let key = self.code.at(offset).addr();
            match self.unrolled.iter_mut().find(|(at, _)| *at == key) {
                Some((_, count)) => *count += 1,
                None => self.unrolled.push((key, 1)),
            }
            if self.is_loop_root()
                && !inlined
                && offset != self.header
                && !self.code.jit_policy().contains(vm::code::JitPolicy::BOUNDED_LOOPS)
                && !self
                    .unrolled_inners
                    .iter()
                    .any(|(code, at)| code.as_ptr() == self.code.as_ptr() && *at == offset)
            {
                self.unrolled_inners.push((self.code, offset));
            }
        }
        self.st = *st;
        if is_anchor(st.ins.op_byte()) && let Some(saved) = saved {
            // Recorded through an anchor: the per-opcode modules see the instruction's own
            // (possibly quickened) byte, not the anchor's.
            self.st.ins = Ins::from_bits((st.ins.bits() & !0xff) | u32::from(saved));
        }
        self.pc = offset;
        self.needsnap = true;
        self.stored = false;
        self.pending = Pending::Done;
        self.generic = false;
        self.scratch = Scratch::EMPTY;
        self.insn = Some(insn);
        self.nested = 0;
        let starts = !inlined && self.continues_run(&insn) && {
            self.run = run;
            self.run.is_none() && self.starts_run(&insn)
        };
        let recorded = (if starts { self.begin_run() } else { Ok(()) }).and_then(|()| self.record(&insn)).and_then(|()| {
            // An elided raise's handler runs only register work (jit.md §11): a step through
            // the interpreter or a call could observe the exception.
            if self.elided.is_some() && (self.generic || !self.frames.is_empty()) {
                return Err(self.observed());
            }
            Ok(())
        });
        if recorded.is_ok() && self.consumer_finished() {
            // A nested driver gives us the call's `after` itself. For a same-driver join,
            // the body's `RETURN` completes the call, so take its `after` instead.
            let same_driver = self
                .consumer
                .as_ref()
                .is_some_and(consume::Consumer::same_driver);
            return match self.finish_consumer() {
                Ok(()) if same_driver => Step::Record,
                Ok(()) => Step::Skip,
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        if self.generic {
            // A step through the interpreter ends a pure run: what it did is not in the IR.
            self.run = None;
        }
        if self.generic
            && self.callg_ops.is_some()
            && matches!(insn.op, Op::CALL | Op::CALL_KW | Op::CALL_METHOD)
        {
            self.callee = Some(self.describe_callee(&insn));
        } else if self.generic && self.callg_ops.is_some() && insn.op == Op::ITER_NEXT {
            self.callee = Some(access::runtime(self).type_name(self.value(insn.b)).to_string());
        }
        match recorded {
            Ok(()) if self.uprec => match self.close_uprec() {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => Step::Stop(End::Abort(abort)),
            },
            Ok(()) => Step::Record,
            // A generator step the trace cannot inline ends the trace before it.
            Err(_)
                if insn.op == Op::ITER_NEXT
                    && self.frames.is_empty()
                    && AnyGen::downcast(self.value(insn.b)).is_some() =>
            {
                self.call_insn = None;
                match self.stitch(insn) {
                    Ok(()) => Step::Stop(End::Closed),
                    Err(abort) => Step::Stop(End::Abort(abort)),
                }
            }
            Err(abort) => self.fall_back(abort),
        }
    }

    /// The step after `abort` ended the recording of an instruction. Inside a loop-frame call
    /// (or generator step) that cannot be recorded through, the trace ends before the call
    /// (jit.md §15, [`Link::Stitch`]): the interpreter makes the call at its normal cost, and
    /// the instruction after it becomes a stitch anchor. Otherwise the recording ends with
    /// `abort`.
    fn fall_back(&mut self, abort: Abort) -> Step {
        if self.fill_slice.is_some() {
            return Step::Stop(End::Abort(abort));
        }
        if self.callg_ops.is_some() {
            // (`--jit-dump=trace`: what ended a call's recording, before it stitches or links.)
            let code = Gc::<Str>::downcast(self.code.qualname());
            let name = code.map_or_else(|| "?".into(), |s| s.to_string());
            let op = self.insn.map(|insn| insn.form);
            // The functions of the inlined frames, outermost first (the loop frame's before
            // them), each marked when its frame is not a plain call's.
            let named = |code: &Gc<Code>| {
                Gc::<Str>::downcast(code.qualname()).map_or_else(|| "?".into(), |s| s.to_string())
            };
            let mut via = String::new();
            for (level, frame) in self.frames.iter().enumerate() {
                if level == 0 {
                    via.push_str(" in ");
                    via.push_str(&named(&frame.caller_code));
                }
                let code = self.frames.get(level + 1).map_or(self.code, |inner| inner.caller_code);
                let kind = if frame.eager.is_some() {
                    " (async)"
                } else if frame.generator.is_some() {
                    " (generator)"
                } else if frame.plain_return() {
                    ""
                } else {
                    " (continuation)"
                };
                via.push_str(" > ");
                via.push_str(&named(&code));
                via.push_str(kind);
            }
            eprintln!("[jit] fall back at pc {}: {} [{name} {op:?}]{via}", self.pc, abort.0);
        }
        if self.start.nest {
            // A loop nest is one loop or nothing (ADR 0161): no trace that ends before a call.
            return Step::Stop(End::Abort(abort));
        }
        // An inlined function's consumer whose body cannot be recorded: its frame is dropped
        // and the state is back at its mark, where the recording may end (below).
        let mut mark_stop = None;
        if self.consumer_nested() {
            match self.abandon_inner_consumer() {
                Ok(pc) => mark_stop = Some(pc),
                Err(abort) => return Step::Stop(End::Abort(abort)),
            }
        }
        if self
            .consumer
            .as_ref()
            .is_some_and(consume::Consumer::is_join)
        {
            return match self.rewind_consumer().and_then(|call| self.stitch(call)) {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        if self.consumer.is_some() {
            // An inlined consumer's body that cannot be recorded: the call goes to `CALLG`
            // and the rest of its run is not recorded.
            return match self.abandon_consumer() {
                Ok(()) => Step::Skip,
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        if self.deferred_gen.is_some() {
            // (Its register holds no object in the slot map: no snapshot may name it.)
            return Step::Stop(End::Abort(abort));
        }
        // The innermost inlined callee with loops whose recording failed links to its entry
        // trace at its start, as the call would have linked had its path been known.
        if let Some(index) = self.loop_links.iter().rposition(|link| self.loop_link_valid(link)) {
            let link = self.loop_links.swap_remove(index);
            self.loop_links.clear();
            self.call_insn = None;
            self.push_point = None;
            return match self.close_loop_link(link) {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        // A callee whose function has an entry trace is not ended before its call: the trace
        // links into that entry trace at the callee's start (polymorphic call sites: each
        // receiver's method gets its own side trace and link).
        if let Some(point) = self.push_point.take()
            && !self.frames.is_empty()
            && self.elided.is_none()
            && let Some(id) = self.entry_trace(self.callee_code())
        {
            self.call_insn = None;
            return match self.close_call(point, id) {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        // No loop-frame call to stitch before (none, or an `ITER_NEXT`): an abandoned
        // consumer's mark is a clean end (the interpreter makes the iterator, the generator
        // and the call).
        if let Some(pc) = mark_stop
            && self.call_insn.is_none_or(|call| call.op == Op::ITER_NEXT)
            && self.inner_closable()
        {
            self.call_insn = None;
            return match self.close_inner(pc, Link::Stop) {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        // No loop-frame call (a side trace that started inside inlined frames): the innermost
        // plain call made in them ends the trace before it, its callee to the interpreter.
        if self.call_insn.is_none()
            && let Some(index) = self.call_points.iter().rposition(|point| self.call_point_valid(point))
        {
            let point = self.call_points.swap_remove(index);
            self.call_points.clear();
            self.loop_links.clear();
            self.push_point = None;
            return match self.close_before_call(point) {
                Ok(()) => Step::Stop(End::Closed),
                Err(abort) => Step::Stop(End::Abort(abort)),
            };
        }
        let Some(call) = self.call_insn.take() else {
            return Step::Stop(End::Abort(abort));
        };
        if call.op == Op::ITER_NEXT {
            // An `ITER_NEXT` whose outcome the trace did not follow (the loop's end, say).
            return Step::Stop(End::Abort(abort));
        }
        match self.stitch(call) {
            Ok(()) => Step::Stop(End::Closed),
            Err(abort) => Step::Stop(End::Abort(abort)),
        }
    }

    /// Whether the recording may end inside its inlined frames ([`Self::close_inner`]):
    /// plain Python frames only (no generator body, whose image an exit writes only through
    /// generator records), no consumer, elided raise, pure run or overridden snapshot
    /// pending, and something recorded.
    fn inner_closable(&self) -> bool {
        !self.frames.is_empty()
            && self
                .frames
                .iter()
                .all(|frame| frame.generator.is_none() && frame.plain_return())
            && self.consumer.is_none()
            && self.deferred_gen.is_none()
            && self.elided.is_none()
            && self.snap_override.is_none()
            && self.run.is_none()
            && self.count > 0
    }

    /// Ends inside the innermost plain frame. At an abandoned consumer's mark the
    /// tail exits; at a compiled loop header it writes the same frames and links.
    fn close_inner(&mut self, pc: u32, link: Link) -> RecResult<()> {
        // SAFETY: the loop frame is live and has `framesize` slots.
        self.exit_slots = unsafe { frame_slots(self.frame_base, self.start.code.framesize()) };
        self.pc = pc;
        self.take_snapshot(pc, 0)?;
        self.needsnap = false;
        self.link = link;
        self.finish_arithmetic();
        self.pair_operations();
        if sink::ENABLED && !self.knobs.nosink {
            sink::sink(&mut self.ir);
        }
        self.plain = Some(self.ir.clone());
        Ok(())
    }

    /// Whether this records a continuation of a JS async function (from a resume point, or
    /// after a call a job made) or a side trace of a trace in one: the scheduler drives its
    /// frame, so it need not be a loop, and what it covers up to the next await or call is
    /// much of a job. (A side trace is entered from its parent's exit at no cost of its own:
    /// ending before the frame's `await` saves that exit's restore.)
    fn js_async_continuation(&self) -> bool {
        (self.stitch || self.side)
            && self.start.code.has_flags(CodeFlags::JS | CodeFlags::COROUTINE)
    }

    /// Ends the trace before the loop-frame instruction `call` (`LJ_TRLINK_STITCH`): its IR,
    /// the inlined frames and its slot writes are rolled back, and the final snapshot is the
    /// state before it, through which the tail exits to the interpreter.
    fn stitch(&mut self, call: Insn) -> RecResult<()> {
        if (self.side || self.stitch)
            && !self.fed
            && self.start.code.is_resumable()
            && !self.js_async_continuation()
        {
            // A side or continuation path of a generator resumed by Python that ends at a call
            // or generator step is a fragment: entering and leaving it costs more than the few
            // instructions it covers (nqueens before generator call links: 5% slower).
            return Err(Abort("generator fragment"));
        }
        // (A generator step the trace cannot inline ends it as well: the interpreter steps
        // the generator, then goes on at the loop's header anchor or, past the loop, at the
        // continuation of `next`.)
        // The rollback goes back to the start of the instruction's fused group when it joined
        // one (`fuse_previous`): the interpreter resumes at the group's first instruction.
        let resume = self.fused.as_ref().map_or(call.pc, |group| group.pc);
        if self.frames.first().map_or(self.pc, |outer| outer.ret_pc) == call.next
            && resume == self.header
        {
            // The trace would end before its first instruction. A continuation that starts with
            // a stitching call moves its stitch point past that call.
            if self.stitch
                // SAFETY: the recording's thread has its engine registered for its life.
                && let Some(engine) = unsafe { Engine::of(VmThread::from_thread(self.st.th)) }
            {
                engine.move_stitch(self.start.code, self.header, call.next);
            }
            return Err(Abort("empty trace"));
        }
        // The outermost inlined frame keeps the loop frame's state.
        if let Some(outer) = core::mem::take(&mut self.frames).into_iter().next() {
            self.code = outer.caller_code;
            self.live = outer.caller_live;
            self.baseslot = outer.caller_baseslot;
            self.cur_base = outer.caller_base;
        }
        self.ir.rollback(self.insn_start);
        self.slots.clone_from(&self.insn_slots);
        // SAFETY: the loop frame is live and has `framesize` slots.
        self.exit_slots = unsafe { frame_slots(self.frame_base, self.code.framesize()) };
        self.pc = resume;
        self.take_snapshot(resume, 0)?;
        self.needsnap = false;
        // A call right before a loop header needs no continuation trace: the loop's own anchor
        // takes over after the call.
        self.link = if self.code.loops().contains(&call.next) {
            Link::Stop
        } else {
            Link::Stitch(call.next)
        };
        self.finish_arithmetic();
        self.pair_operations();
        if sink::ENABLED && !self.knobs.nosink {
            sink::sink(&mut self.ir);
        }
        self.plain = Some(self.ir.clone());
        Ok(())
    }

    /// `insn` of the loop frame raised and a handler of the loop frame covers it: its
    /// recording is replaced by `CALLG` (the step raises and unwinds to the handler, as the
    /// interpreter did), whose boundary guards are recorded at the handler.
    fn raised(&mut self, insn: Insn) -> RecResult<()> {
        self.split_count = None; // Unwinding breaks the straight-line producer/consumer group.
        self.iter_first = None;
        self.product_mod = None;
        self.case_eq = None;
        self.slice_use = None;
        self.split_join = None;
        self.encode_len = None;
        if self.code.handler_at(insn.pc).is_none() || self.fused.is_some() {
            return Err(Abort("exception"));
        }
        if self.elided.is_some() {
            // A raise in the handler chains to the exception being handled, which the trace
            // never built.
            return Err(self.observed());
        }
        self.ir.rollback(self.insn_start);
        self.slots.clone_from(&self.insn_slots);
        self.pc = insn.pc;
        self.needsnap = true;
        self.stored = false;
        self.pending = Pending::Done;
        self.generic = false;
        self.scratch = Scratch::EMPTY;
        let entry = self.code.handler_at(insn.pc).ok_or(Abort("exception"))?;
        if let Some(saved) = self.elidable(self.code, &entry) {
            self.eliding = true;
            let raised = access::raise_natively(self, &insn);
            self.eliding = false;
            if raised?.is_some() {
                // The raise is proved (its guards are recorded); nothing builds the exception.
                let snap = self.snapshot_with(insn.pc, self.insn_slots.clone())?;
                return self.open_elided(self.code, &entry, snap, saved, None);
            }
        }
        if let Some(exception) = access::raise_natively(self, &insn)? {
            // Raised without the interpreter: the exception through `raise_caught` (the loop
            // frame's traceback entry at the instruction), to the handler.
            let entry = self.code.handler_at(insn.pc).ok_or(Abort("exception"))?;
            // SAFETY: the loop frame is live and its header holds its function.
            let function = unsafe { vm::frame::header(self.frame_base, FUNC_SLOT) };
            let handled = self.raise_caught(exception, function, insn.pc)?;
            self.set(entry.exc_dst as usize, handled);
            self.caught = Some(entry.target);
            return Ok(());
        }
        generic::callg(self, &insn)?;
        self.raised = Some(insn);
        Ok(())
    }

    /// Whether an exception the loop-frame handler `entry` of `code` takes is unobservable up
    /// to its `EXC_LEAVE` (jit.md §11 "Elided exceptions"): the handler's matching path binds
    /// no name and does only register work; the register `EXC_ENTER` saves the previous
    /// handled exception in, when it is. `None` under `X2_JIT_NOELIDE` and for a handler an
    /// earlier recording found observing ([`Self::observed`]).
    fn elidable(&self, code: Gc<Code>, entry: &ExceptionEntry) -> Option<usize> {
        if self.knobs.noelide || self.observes(code, entry) {
            return None;
        }
        let exc = entry.exc_dst as usize;
        let mut saved = None;
        let mut matched = None;
        let mut offset = entry.target;
        for _ in 0..32 {
            let insn = decode(code, offset)?;
            let reads = |slot: usize| slot == exc || saved == Some(slot);
            match insn.op {
                Op::EXC_ENTER if insn.d as usize == exc && saved.is_none() => saved = Some(insn.a),
                Op::EXC_MATCH if insn.b == exc && !reads(insn.c) => matched = Some(insn.a),
                Op::BR_FALSE if matched == Some(insn.a) => {}
                Op::EXC_LEAVE => {
                    let done = saved == Some(insn.a) && leaves_handler(code, insn.next);
                    return done.then_some(insn.a);
                }
                Op::NOP | Op::LOAD_GLOBAL | Op::LOAD_CONST | Op::LOAD_SMALLINT | Op::LOAD_NONE => {}
                Op::MOVE if !reads(insn.d as usize) => {}
                _ if is_arith_byte(insn.op as u8)
                    && !reads(insn.b)
                    && !reads(insn.c) => {}
                _ => return None,
            }
            offset = insn.next;
        }
        None
    }

    /// Whether the loop-frame handler `entry` of `code` is an `except E as name:` clause that
    /// reads nothing of the exception but `name.args` (or items of it) up to its `EXC_LEAVE`,
    /// then deletes `name` and leaves (jit.md §11 "Elided exceptions"): the register
    /// `EXC_ENTER` saves the previous handled exception in, and the clause's [`Bound`]. The
    /// traceback, context and frames the raise would build are then unobservable. `None`
    /// under `X2_JIT_NOELIDE` and for a handler an earlier recording found observing.
    fn args_elidable(&self, code: Gc<Code>, entry: &ExceptionEntry) -> Option<(usize, Bound)> {
        if self.knobs.noelide || self.observes(code, entry) {
            return None;
        }
        let exc = entry.exc_dst as usize;
        let mut saved = None;
        let mut matched = None;
        let mut local = None;
        let mut args: Vec<usize> = Vec::new();
        let mut admitted = Vec::new();
        let mut offset = entry.target;
        for _ in 0..32 {
            let insn = decode(code, offset)?;
            let (bound_to, saved_in, args_in) = (local, saved, args.clone());
            let holds = |slot: usize| slot == exc || bound_to == Some(slot);
            let reads =
                |slot: usize| holds(slot) || saved_in == Some(slot) || args_in.contains(&slot);
            // No instruction overwrites the exception's registers or the saved one.
            let keeps = |slot: usize| !reads(slot);
            match insn.op {
                Op::EXC_ENTER if insn.d as usize == exc && saved.is_none() => saved = Some(insn.a),
                Op::EXC_MATCH if insn.b == exc && !reads(insn.c) => matched = Some(insn.a),
                Op::BR_FALSE if matched == Some(insn.a) => {}
                Op::MOVE
                    if insn.d as usize == exc
                        && local.is_none()
                        && matched.is_some()
                        && insn.a < code.nlocals()
                        && keeps(insn.a) =>
                {
                    local = Some(insn.a);
                    admitted.push(insn.pc);
                }
                Op::LOAD_ATTR
                    if holds(insn.b)
                        && keeps(insn.a)
                        && code
                            .attr_sites()
                            .get(insn.c)
                            .and_then(|site| Gc::<objects::string::Str>::exact(site.name))
                            .is_some_and(|name| calls::text_is(name, "args")) =>
                {
                    args.push(insn.a);
                    admitted.push(insn.pc);
                }
                Op::GET_ITEM_K if args_in.contains(&insn.b) && !holds(insn.a) => {
                    // The item replaces whatever the register held (the args included).
                    args.retain(|&slot| slot != insn.a);
                    admitted.push(insn.pc);
                }
                Op::EXC_LEAVE => {
                    let local = local?;
                    let done =
                        saved == Some(insn.a) && leaves_bound_handler(code, insn.next, local);
                    return done.then_some((insn.a, Bound { local, admitted }));
                }
                Op::NOP | Op::LOAD_GLOBAL | Op::LOAD_CONST | Op::LOAD_SMALLINT | Op::LOAD_NONE
                    if keeps(insn.a) => {}
                Op::MOVE if !reads(insn.d as usize) && keeps(insn.a) => {}
                _ if is_arith_byte(insn.op as u8)
                    && !reads(insn.b)
                    && !reads(insn.c)
                    && keeps(insn.a) => {}
                _ => return None,
            }
            offset = insn.next;
        }
        None
    }

    /// [`Self::elidable`] for a JavaScript `catch` clause, which always unwraps the exception
    /// and usually binds it: whether the clause `entry` of `code` (run by `function`) leaves
    /// the exception `thrown` unobserved from its target to its `EXC_LEAVE`, on the one path
    /// `thrown` takes through it (jit.md §11 "Elided exceptions"); the register `EXC_ENTER`
    /// saves the previous handled exception in, when it does.
    ///
    /// `thrown` must be an instance of an exact Error class, which `JsUnwrapExc` gives back
    /// as it is. The path may move it between registers, test it with `instanceof` against
    /// a class (the two classes fix the outcome, and the branch on it is followed) and do
    /// register work that reads neither it nor the saved register. No register live after
    /// the `EXC_LEAVE` (by `live`, the live sets of `code`) may still hold it. A branch on
    /// anything else is not followed: the clause is then not elided.
    fn js_elidable(
        &self,
        code: Gc<Code>,
        live: &LiveSets,
        function: Value,
        entry: &ExceptionEntry,
        thrown: Value,
    ) -> Option<usize> {
        let rt = access::runtime(self);
        if self.knobs.noelide
            || self.observes(code, entry)
            || !js_runtime::exact_error_constructor(rt, rt.type_of(thrown).value(rt))
        {
            return None;
        }
        // SAFETY: the active recording's live runtime.
        let unwrap = unsafe { VmThread::from_rt_ref(rt) }.intrinsic(Intrinsic::JsUnwrapExc);
        let exc = entry.exc_dst as usize;
        let mut held = vec![(exc, Held::Thrown)];
        let mut saved = None;
        let mut offset = entry.target;
        for _ in 0..JS_CLAUSE_SCAN {
            let insn = decode(code, offset)?;
            offset = insn.next;
            let at = |slot: usize| Held::at(&held, slot);
            let reads = |slot: usize| saved == Some(slot) || at(slot) == Some(Held::Thrown);
            let written = match insn.op {
                Op::EXC_ENTER if insn.d as usize == exc && saved.is_none() => {
                    saved = Some(insn.a);
                    continue;
                }
                Op::EXC_LEAVE => {
                    let row = live.index_of(insn.next)?;
                    let escapes = held
                        .iter()
                        .any(|&(reg, what)| what == Held::Thrown && live.contains(row, reg as u32));
                    return (saved == Some(insn.a) && !escapes).then_some(insn.a);
                }
                Op::NOP => continue,
                Op::JMP if insn.target() > insn.pc => {
                    offset = insn.target();
                    continue;
                }
                Op::JS_BR_TRUTHY if insn.target() > insn.pc => {
                    let Some(Held::Value(test)) = at(insn.a).filter(|_| saved != Some(insn.a))
                    else {
                        return None;
                    };
                    if !test.is_bool() {
                        return None;
                    }
                    if test.as_bool() == (insn.b as u32 == JS_BR_IF_TRUE) {
                        offset = insn.target();
                    }
                    continue;
                }
                Op::CLEAR => {
                    let cleared = insn.a..insn.a + insn.d as usize;
                    if saved.is_some_and(|saved| cleared.contains(&saved)) {
                        return None;
                    }
                    held.retain(|(reg, _)| !cleared.contains(reg));
                    continue;
                }
                Op::LOAD_CONST => code.consts().get(insn.d as usize).copied().map(Held::Value),
                Op::LOAD_GLOBAL => {
                    let site = code.global_sites().get(insn.d as usize)?;
                    // SAFETY: `function` is the exact function in the header of the frame
                    // running `code`.
                    let function = unsafe { frame_function(function) };
                    let found = crate::helpers::global_lookup_now(
                        function.globals(),
                        function.builtins(),
                        site.name,
                    );
                    (!found.is_unbound()).then_some(Held::Value(found))
                }
                Op::LOAD_SMALLINT | Op::LOAD_NONE | Op::LOAD_BOOL | Op::LOAD_CELL => None,
                Op::MOVE if saved != Some(insn.d as usize) => at(insn.d as usize),
                Op::CALL
                    if insn.c == 1
                        && at(insn.b) == Some(Held::Thrown)
                        && insn.b.checked_sub(2).and_then(at) == Some(Held::Value(unwrap)) =>
                {
                    Some(Held::Thrown)
                }
                Op::JS_BINOP
                    if js::binop_op(&insn) == JS_OP_INSTANCEOF
                        && at(insn.b) == Some(Held::Thrown) =>
                {
                    let Some(Held::Value(ctor)) = at(insn.c) else {
                        return None;
                    };
                    let class = Gc::<objects::Type>::downcast(ctor)?;
                    if js_runtime::has_instance_override(rt, ctor) {
                        return None;
                    }
                    let outcome = js_runtime::instance_of_type(rt, thrown, class)?;
                    Some(Held::Value(Value::from_bool(outcome)))
                }
                Op::JS_BINOP if !reads(insn.b) && !reads(insn.c) => None,
                Op::JS_BINOP_K if !reads(insn.b) => None,
                Op::JS_UNARY if !reads(insn.b) => match (at(insn.b), insn.c as u32) {
                    (Some(Held::Value(test)), flags @ (JS_UNARY_NOT | JS_UNARY_BOOL))
                        if test.is_bool() =>
                    {
                        let outcome = test.as_bool() ^ (flags == JS_UNARY_NOT);
                        Some(Held::Value(Value::from_bool(outcome)))
                    }
                    _ => None,
                },
                _ => return None,
            };
            if saved == Some(insn.a) {
                return None;
            }
            held.retain(|&(reg, _)| reg != insn.a);
            held.extend(written.map(|what| (insn.a, what)));
        }
        None
    }

    /// How the loop-frame handler `entry` of `code` lets a raise of `exception` be elided
    /// ([`Self::elidable`]; [`Self::js_elidable`] with `live`, the code's live sets, for
    /// JavaScript code): the register its `EXC_ENTER` saves in, and for a `catch` clause the
    /// exception its registers are compared with.
    fn elision(
        &self,
        code: Gc<Code>,
        live: &LiveSets,
        entry: &ExceptionEntry,
        exception: Value,
    ) -> Option<(usize, Option<Value>)> {
        if !code.has_flags(CodeFlags::JS) {
            return self.elidable(code, entry).map(|saved| (saved, None));
        }
        // SAFETY: the loop frame is live and its header holds its function.
        let function = unsafe { vm::frame::header(self.frame_base, FUNC_SLOT) };
        self.js_elidable(code, live, function, entry, exception)
            .map(|saved| (saved, Some(exception)))
    }

    /// Opens the window of an elided raise the loop-frame handler `entry` of `code` takes:
    /// until the handler's `EXC_LEAVE` (register `saved`) every exit takes `snap`, the state
    /// before the raise, and the handler's exception register reads as a placeholder.
    ///
    /// A JavaScript `catch` clause (`thrown`, [`Self::js_elidable`]) got its exception from a
    /// `new` the raise dropped, which declines under an allocation observer: the window
    /// starts with the same check.
    fn open_elided(
        &mut self,
        code: Gc<Code>,
        entry: &ExceptionEntry,
        snap: SnapParts,
        saved: usize,
        thrown: Option<Value>,
    ) -> RecResult<()> {
        let exc_dst = entry.exc_dst as usize;
        self.set(exc_dst, IrRef::NONE);
        self.elided = Some(Elided {
            snap,
            exc_dst,
            saved,
            bound: None,
            handler: code.at(entry.target).addr(),
            thrown,
        });
        self.caught = Some(entry.target);
        if thrown.is_some() {
            self.needsnap = true;
            crate::helpers::guard_unobserved_allocs(self)?;
        }
        Ok(())
    }

    /// Whether an earlier recording gave up an elided raise into the handler `entry` of
    /// `code` because the handler observed the exception ([`Self::observed`]).
    fn observes(&self, code: Gc<Code>, entry: &ExceptionEntry) -> bool {
        self.observing_handlers
            .borrow()
            .contains(&code.at(entry.target).addr())
    }

    /// The abort of a recording whose elided raise turns out to be observed. The handler is
    /// noted first: the next recording raises there natively instead of giving up again.
    fn observed(&self) -> Abort {
        if let Some(elided) = &self.elided {
            self.observing_handlers.borrow_mut().insert(elided.handler);
        }
        Abort("elided exception observed")
    }

    /// The exception of the elided JavaScript `throw` whose `catch` clause is being recorded
    /// ([`Self::js_elidable`]). No IR value stands for it: a register holds it when the
    /// interpreter's register holds this value.
    pub(super) fn elided_exception(&self) -> Option<Value> {
        self.elided.as_ref().and_then(|elided| elided.thrown)
    }

    /// Whether the `CALL` `insn` is a `catch` clause's `JsUnwrapExc` of `thrown`.
    fn unwraps(&self, insn: &Insn, thrown: Value) -> bool {
        // SAFETY: the active recording's live runtime.
        let unwrap = unsafe { VmThread::from_rt_ref(access::runtime(self)) }
            .intrinsic(Intrinsic::JsUnwrapExc);
        insn.c == 1
            && self.value(insn.b) == thrown
            && insn
                .b
                .checked_sub(2)
                .is_some_and(|callee| self.value(callee) == unwrap)
    }

    /// [`Elided::unobserving`] for the JavaScript `catch` clause of `elided`, whose exception
    /// is `thrown`: whether `insn`, about to run, leaves it and the saved handled exception
    /// unobserved. Registers are judged by what they hold now, so copies need no tracking:
    /// `MOVE`, the clause's `JsUnwrapExc` call and the left operand of an `instanceof`
    /// against another register may read the exception; constant, global and cell loads,
    /// `CLEAR`, forward `JMP`s and the JavaScript operators and branches may run on other
    /// registers. Nothing may read or write the saved register.
    fn js_unobserving(&self, elided: &Elided, thrown: Value, insn: &Insn) -> bool {
        let reads = |slot: usize| slot == elided.saved || self.value(slot) == thrown;
        let admitted = match insn.op {
            Op::EXC_ENTER => return insn.d as usize == elided.exc_dst,
            Op::EXC_LEAVE => return insn.a == elided.saved,
            Op::NOP => return true,
            Op::JMP => return insn.target() > insn.pc,
            Op::JS_BR_TRUTHY => return !reads(insn.a),
            Op::JS_BR_CMP => {
                return !reads(insn.a)
                    && (insn.c as u32 & JS_BR_CMP_CONST != 0 || !reads(insn.b));
            }
            Op::CLEAR => return !(insn.a..insn.a + insn.d as usize).contains(&elided.saved),
            Op::LOAD_CONST
            | Op::LOAD_SMALLINT
            | Op::LOAD_NONE
            | Op::LOAD_BOOL
            | Op::LOAD_GLOBAL
            | Op::LOAD_CELL => true,
            Op::MOVE => insn.d as usize != elided.saved,
            Op::CALL => self.unwraps(insn, thrown),
            Op::JS_BINOP
                if js::binop_op(insn) == JS_OP_INSTANCEOF && self.value(insn.b) == thrown =>
            {
                !reads(insn.c)
            }
            Op::JS_BINOP => !reads(insn.b) && !reads(insn.c),
            Op::JS_BINOP_K | Op::JS_UNARY => !reads(insn.b),
            _ => false,
        };
        admitted && insn.a != elided.saved
    }

    /// `EXC_LEAVE` of an elided raise's handler: the window ends here, unless what follows
    /// can still reach the exception. That is the `RERAISE` of a `finally` or a cleanup for
    /// a Python handler, and for a JavaScript clause any register live from here on that
    /// still holds the exception.
    fn leave_elided(&mut self, insn: &Insn) -> RecResult<()> {
        let Some(elided) = &self.elided else {
            return Ok(());
        };
        let leaves = match (elided.thrown, &elided.bound) {
            (Some(thrown), _) => self.live.index_of(insn.next).is_some_and(|row| {
                (0..self.code.framesize()).all(|slot| {
                    self.value(slot) != thrown || !self.live.contains(row, slot as u32)
                })
            }),
            (None, Some(bound)) => leaves_bound_handler(self.code, insn.next, bound.local),
            (None, None) => leaves_handler(self.code, insn.next),
        };
        if !leaves {
            return Err(self.observed());
        }
        if let Some(elided) = self.elided.take()
            && elided.bound.is_some()
        {
            // The kept object is dead past the clause (its name is deleted next).
            self.set(elided.exc_dst, IrRef::NONE);
        }
        Ok(())
    }

    /// Whether the raise being recorded is elided (`access::raised_by` then builds nothing).
    pub(super) const fn eliding(&self) -> bool {
        self.eliding
    }

    /// Control is at word offset `offset` of the loop frame after `insn` raised: it must be
    /// the handler covering `insn`, where the `CALLG` step's boundary is recorded.
    fn handled(&mut self, insn: Insn, offset: u32) -> RecResult<()> {
        let handler = self.code.handler_at(insn.pc).map(|entry| entry.target);
        if handler != Some(offset) {
            return Err(Abort("exception left the handler"));
        }
        self.pc = insn.pc;
        generic::after(self, &insn, self.code.at(offset), self.frame_base)
    }

    /// `PROF` at a frame change at word `pc` of the innermost frame (`--cpu-prof`): its site
    /// lists the frames the sample charges, the innermost's caller at its call for an inlined
    /// `ENTER` ([`Charge::Caller`]), then the loop frame's word.
    fn profile_point(&mut self, pc: u32, charge: Charge) -> RecResult<()> {
        let mut frames = Vec::with_capacity(self.frames.len() + 1);
        frames.push((self.code, pc));
        for frame in self.frames.iter().rev() {
            // A call's last word lies in the call; a generator's consumer resumes at its `ITER_NEXT`.
            let at = if frame.generator.is_some() {
                frame.ret_pc
            } else {
                frame.ret_pc - 1
            };
            frames.push((frame.caller_code, at));
        }
        if charge == Charge::Caller && frames.len() > 1 {
            frames.remove(0);
        }
        let Some((root, root_pc)) = frames.pop() else {
            return Ok(());
        };
        let site = u16::try_from(self.ir.sample_sites.len())
            .ok()
            .filter(|&site| site < REF_BIAS)
            .ok_or(Abort("too many sample sites"))?;
        self.ir.sample_sites.push(SampleSite {
            inlined: frames.into_boxed_slice(),
            root_pc: root.at(root_pc),
        });
        self.emit(IrOp::PROF, IrType::NIL, site, 0)?;
        Ok(())
    }

    /// Records `insn` before it runs.
    fn record(&mut self, insn: &Insn) -> RecResult<()> {
        if let Some(elided) = &self.elided {
            let unobserved = match elided.thrown {
                Some(thrown) => self.js_unobserving(elided, thrown, insn),
                None => elided.unobserving(insn),
            };
            if !unobserved {
                return Err(self.observed());
            }
        }
        if self.profiled
            && let Some(charge) = vm::cpu_profile::frame_change(insn.form)
        {
            self.profile_point(insn.pc, charge)?;
        }
        let byte = insn.op as u8;
        if let Some(adjust) = self.sign_adjust.take()
            && adjust.consume(self, insn)?
        {
            return Ok(());
        }
        if fill::record(self, insn)? {
            return Ok(());
        }
        self.call_arg_end = (insn.op == Op::CALL && insn.c == 1)
            .then(|| iter::exhausted_of(access::runtime(self), self.value(insn.b)))
            .flatten();
        match insn.op {
            Op::NOP => Ok(()),
            // The only call a `catch` clause of an elided throw makes (`js_unobserving`): its
            // `JsUnwrapExc` of the exception, an exact Error instance, which it gives back.
            Op::CALL if self.elided_exception().is_some() => {
                let callee_slot = insn.b.checked_sub(2).ok_or(Abort("malformed call window"))?;
                let callee = self.value(callee_slot);
                let callee_ref = access::value_ref(self, callee_slot)?;
                calls::guard_identity(self, callee_ref, callee)?;
                self.set(insn.a, IrRef::NONE);
                Ok(())
            }
            Op::MOVE
            | Op::CLEAR
            | Op::LOAD_CONST
            | Op::LOAD_SMALLINT
            | Op::LOAD_NONE
            | Op::LOAD_BOOL
            | Op::LOAD_COMMON_CONST
            | Op::COPY_RANGE
            | Op::LOAD_LOCAL
            | Op::DELETE_LOCAL
            | Op::JMP
            | Op::BR_TRUE
            | Op::BR_FALSE
            | Op::BR_CMP_VV
            | Op::BR_CMP_VK
            | Op::NOT
            | Op::BOOL => control::before(self, insn),
            Op::POS
            | Op::NEG
            | Op::INVERT
            | Op::CMP_EQ
            | Op::CMP_NE
            | Op::CMP_LT
            | Op::CMP_LE
            | Op::CMP_GT
            | Op::CMP_GE
            | Op::CMP_IS
            | Op::CMP_IS_NOT
            | Op::CMP_IN
            | Op::CMP_NOT_IN
            | Op::CMP_K => arith::before(self, insn),
            _ if is_arith_byte(byte) => arith::before(self, insn),
            Op::JS_BINOP
            | Op::JS_BINOP_K
            | Op::JS_UNARY
            | Op::JS_BR_TRUTHY
            | Op::JS_BR_CMP
            | Op::JS_GET_PROP
            | Op::JS_SET_PROP
            | Op::JS_LOAD_METHOD
            | Op::JS_GET_ELEM
            | Op::JS_SET_ELEM => js::before(self, insn),
            Op::LOAD_GLOBAL => access::load_global(self, insn),
            Op::LOAD_ATTR => access::load_attr(self, insn),
            Op::STORE_ATTR => access::store_attr(self, insn),
            Op::WITH_ENTER => calls::with_enter(self, insn),
            Op::WITH_EXIT => calls::with_exit(self, insn),
            Op::LOAD_METHOD => access::load_method(self, insn),
            Op::LOAD_SUPER_METHOD => access::load_super_method(self, insn),
            Op::GET_ITEM | Op::GET_ITEM_K => access::get_item(self, insn),
            Op::SET_ITEM | Op::SET_ITEM_K => access::set_item(self, insn),
            Op::LOAD_CELL => access::load_cell(self, insn),
            Op::STORE_CELL => access::store_cell(self, insn),
            Op::MATCH_MAPPING | Op::MATCH_KEYS | Op::GET_LEN => fixed_dict::pattern(self, insn),
            Op::UNPACK => access::unpack(self, insn),
            Op::UNPACK_EX => access::unpack_ex(self, insn),
            Op::GET_ITER => iter::get_iter(self, insn),
            Op::ITER_NEXT => {
                let frames = self.frames.len();
                iter::iter_next(self, insn)?;
                // A generator body entered goes on in the body (its `YIELD` writes A and
                // returns to the loop frame), not at either outcome of the `ITER_NEXT`.
                if !self.generic && self.pending == Pending::Done && self.frames.len() == frames {
                    self.pending = Pending::IterNext;
                }
                Ok(())
            }
            Op::LIST_APPEND => access::list_append(self, insn),
            Op::LIST_EXTEND => access::list_extend(self, insn),
            Op::DICT_MERGE => access::dict_merge(self, insn),
            Op::SET_ADD => access::set_add(self, insn),
            Op::DICT_SET => access::dict_store(self, insn),
            Op::DEL_ITEM => access::del_item(self, insn),
            Op::FORMAT_VALUE => access::format_value(self, insn),
            Op::BUILD_STR => access::build_str(self, insn),
            Op::BUILD_TUPLE => access::build_tuple(self, insn),
            Op::BUILD_LIST => access::build_list(self, insn),
            Op::BUILD_DICT => fixed_dict::build(self, insn),
            Op::BUILD_DICT_SHAPE => fixed_dict::build_shape(self, insn),
            Op::MAKE_CELL => access::make_cell(self, insn),
            Op::MAKE_FUNCTION => access::make_function(self, insn),
            Op::CELL_REF => access::cell_reference(self, insn),
            Op::BUILD_SLICE => {
                // Where the interpreter goes on, judged before the instruction runs (a fused
                // subscript may overwrite the list slot, and the site verdict may change).
                self.slice_next = access::fused_slice(self, insn).unwrap_or(insn.next);
                access::build_slice(self, insn)
            }
            Op::CALL | Op::CALL_KW => calls::call(self, insn),
            Op::CALL_EX => calls::call_ex(self, insn),
            Op::CALL_METHOD if coro::agen_method_call(self, insn) => coro::agen_method(self, insn),
            Op::CALL_METHOD => calls::call_method(self, insn),
            Op::YIELD if self.consuming() => self.consumer_yield(insn),
            Op::RETURN | Op::RETURN_NONE if self.consuming() => self.consumer_return(),
            Op::YIELD if self.eager_body() => self.eager_yield(insn),
            Op::RETURN | Op::RETURN_NONE if self.eager_body() => self.eager_return(insn),
            Op::YIELD if self.generator().is_some() => self.yield_frame(insn),
            Op::YIELD if self.fed && self.frames.is_empty() && insn.c as u32 != YIELD_DELEGATED => {
                iter::feed_yield(self, insn)
            }
            Op::RETURN | Op::RETURN_NONE if self.generator().is_some() => self.gen_return(insn),
            Op::SEND if coro::drives_fresh_asend(self, insn) => coro::asend_send(self, insn),
            Op::SEND if coro::awaited_delegate(self, insn) => coro::awaited_send(self, insn),
            Op::SEND if coro::native_delegate(self, insn) => coro::native_send(self, insn),
            Op::SEND if coro::athrow_delegate(self, insn) => generic::callg(self, insn),
            Op::SEND => iter::send(self, insn),
            Op::RAISE if !self.frames.is_empty() => self.raise_through(insn),
            // A raise no handler of the trace's frame takes leaves the trace: an entry trace of
            // a function that raises out of itself records nothing worth installing.
            Op::RAISE if self.code.handler_at(insn.pc).is_none() => {
                Err(Abort("raise out of the frame"))
            }
            Op::RAISE => self.raise_here(insn),
            Op::EXC_ENTER if self.elided.is_some() => {
                // The previous handled exception stays installed: nothing reads it until
                // `EXC_LEAVE`, which restores it.
                self.set(insn.a, IrRef::NONE);
                Ok(())
            }
            Op::EXC_MATCH if self.elided.as_ref().is_some_and(|e| e.exc_dst == insn.b) => {
                control::exc_match_elided(self, insn)
            }
            Op::EXC_LEAVE if self.elided.as_ref().is_some_and(|e| e.saved == insn.a) => {
                self.leave_elided(insn)
            }
            Op::EXC_MATCH => control::exc_match(self, insn),
            Op::EXC_ENTER => control::exc_enter(self, insn),
            Op::EXC_LEAVE => control::exc_leave(self, insn),
            // The first resumption (an inlined fresh generator's, or the start of an entry
            // trace of resumable code): the handler writes `None`.
            Op::RESUME => {
                self.set(insn.a, IrRef::NONE);
                Ok(())
            }
            Op::GET_AWAITABLE => coro::get_awaitable(self, insn),
            Op::GET_AITER => coro::get_aiter(self, insn),
            Op::AITER_NEXT => coro::aiter_next(self, insn),
            Op::YIELD => Err(Abort("coroutine operation")),
            Op::RETURN | Op::RETURN_NONE if !self.frames.is_empty() => self.return_frame(insn),
            Op::RETURN | Op::RETURN_NONE => Err(Abort("loop frame left")),
            Op::ENTER if !self.frames.is_empty() => self.enter_frame(),
            Op::ENTER => Err(Abort("function entry")),
            _ => generic::callg(self, insn),
        }
    }

    /// The step after the instruction ran with outcome `ctl`, `st` being the state its body
    /// left.
    ///
    /// # Safety
    /// As [`RecordSink::after`]; `st.th` is the recording's thread.
    unsafe fn after(&mut self, st: &St, ctl: Ctl) -> Step {
        let Some(insn) = self.insn else {
            return Step::Skip;
        };
        if let Some((add, store, end)) = self.dict_increment {
            self.insn = None;
            let next = match insn.pc {
                pc if pc == store => end,
                pc if pc == add => store,
                _ => add,
            };
            if next == add && st.base != self.cur_base && ctl == Ctl::Next {
                // A counter miss entered `__missing__`: it returns zero to the add.
                self.increment_missing = true;
                return Step::Record;
            }
            if ctl != Ctl::Next || st.base != self.cur_base || st.pc != self.code.at(next) {
                return Step::Stop(End::Abort(Abort("dict increment path changed")));
            }
            if insn.pc == store {
                self.dict_increment = None;
            }
            return Step::Record;
        }
        if ctl == Ctl::Next
            && self.consumer.as_ref().is_some_and(consume::Consumer::is_join)
            && self.frames.last().is_some_and(|frame| st.base != frame.caller_base)
            // SAFETY: as in `before`; this instruction pushed the fed generator directly.
            && unsafe { self.enter_consumer(st) }
        {
            return Step::Skip;
        }
        if self
            .consumer
            .as_ref()
            .is_some_and(|consumer| !consumer.entered() && consumer.call_pc() == insn.pc)
            && let Err(abort) = self.abandon_consumer()
        {
            // The consumer's call completed without its body being recorded to its end.
            self.insn = None;
            return Step::Stop(End::Abort(abort));
        }
        // SAFETY: caller contract; only plain fields are read.
        if unsafe { VmThread::from_thread_ref(st.th) }.driver_native_sp() != self.native_sp {
            // The end of an instruction of another driver activation: a recording started in
            // a nested run (a `CALLG` whose recording stopped, `NESTED_MAX`) sees the outer
            // instruction finish, whose `before` it never saw.
            return Step::Stop(End::Abort(Abort("nested driver")));
        }
        // SAFETY: caller contract; only plain fields are read.
        let depth = unsafe { (*st.th).depth };
        let expected = self.depth + self.depth();
        if self.cur_base.is_null() && self.generator().is_some() {
            // The `ITER_NEXT` that entered a generator body: the interpreter's frame of the
            // generator is the one now running.
            self.cur_base = st.base;
        }
        // Control stays in the frame being recorded: the expected depth and base.
        let in_frame = st.base == self.cur_base;
        let result = if ctl == Ctl::Raise && self.caught.is_some() {
            // Recorded as `raise_caught`.
            Ok(())
        } else if ctl == Ctl::Raise {
            Err(Abort("exception"))
        } else if depth < expected {
            Err(Abort("loop frame left"))
        } else if depth != expected || !in_frame {
            Err(Abort(if self.generic {
                generic::entered_python(insn.op)
            } else {
                "call into Python: a recorded instruction entered a frame"
            }))
        } else {
            // SAFETY: the current frame runs `self.code`; `st.pc` is its next instruction.
            let next = unsafe { self.code.pc_of(st.pc) };
            self.finish_insn(&insn, st, next)
                .and_then(|()| fill::finish(self, next))
        };
        self.insn = None;
        match result {
            Ok(()) => {
                if self.frames.is_empty() {
                    self.call_insn = None;
                }
                if self.generic {
                    self.callgs += 1;
                    let callee = self.callee.take();
                    if let Some(ops) = &mut self.callg_ops {
                        ops.push(match callee {
                            Some(callee) => format!("{}({callee})", insn.op.name()),
                            None => insn.op.name().to_owned(),
                        });
                    }
                }
                Step::Record
            }
            Err(_) if ctl == Ctl::Raise && self.frames.is_empty() && self.fill_slice.is_none() => {
                self.call_insn = None;
                match self.raised(insn) {
                    Ok(()) => Step::Record,
                    Err(abort) => Step::Stop(End::Abort(abort)),
                }
            }
            // Nothing recorded so far serves: the loop restarts after the fused `UNPACK`.
            Err(abort) if abort.0 == FUSED_HEADER => Step::Stop(End::Abort(abort)),
            Err(abort) => self.fall_back(abort),
        }
    }

    /// Records what `insn` left for after it ran; `next` is the word offset control went to.
    fn finish_insn(&mut self, insn: &Insn, st: &St, next: u32) -> RecResult<()> {
        if let Some(diamond) = self.diamond.take() {
            diamond.advance(self, insn, next)?;
        }
        if self.generic {
            return generic::after(self, insn, st.pc, st.base);
        }
        match self.pending {
            // A slice fused with its subscript continues after the subscript.
            Pending::Done if insn.op == Op::BUILD_SLICE => {
                if next == self.slice_next {
                    Ok(())
                } else {
                    Err(Abort("slice outcome mismatch"))
                }
            }
            Pending::Done => Ok(()),
            Pending::Control => control::after(self, insn, next),
            Pending::Arith => arith::after(self, insn),
            Pending::Js => js::after(self, insn, next),
            Pending::IterNext if next == insn.target() => Ok(()),
            // A root loop recorded from the `UNPACK` at its header, whose own latch (this
            // instruction, in the loop frame, jumping to that header) now fuses the row past
            // it: a trace anchored at that header would never be entered.
            Pending::IterNext
                if self.frames.is_empty()
                    && self.is_loop_root()
                    && insn.pc == self.latch
                    && insn.target() == self.header
                    && self.skips_fused_unpack(insn, next) =>
            {
                Err(Abort(FUSED_HEADER))
            }
            Pending::IterNext if self.skips_fused_unpack(insn, next) => Ok(()),
            // A root loop trace whose own loop's iterator ran out (the `ITER_NEXT` jumps back
            // over the header) leaves the loop; an exhausted inner loop is passed through.
            Pending::IterEnd
                if next == insn.next
                    && self.frames.is_empty()
                    && self.is_loop_root()
                    && insn.target() <= self.header
                    && self.header <= insn.pc =>
            {
                Err(Abort("left the loop"))
            }
            Pending::IterEnd if next == insn.next => Ok(()),
            // (In a root loop trace, only a nested loop's: its own loop's ends the recording.)
            Pending::IterNext | Pending::IterEnd
                if self.frames.is_empty()
                    && (!self.is_loop_root() || insn.target() > self.header) =>
            {
                // An outcome the lowering did not expect: the instruction runs through `CALLG`.
                self.redo_generic(insn, next)
            }
            Pending::IterNext => Err(Abort("left the loop")),
            Pending::IterEnd => Err(Abort("iterator outcome mismatch")),
        }
    }

    /// True when the back edge into the loop header at `header` was taken by an `ITER_NEXT`
    /// whose iterator has few enough items left that the loop fits the unroll limit.
    fn small_trip(&self, header: u32) -> bool {
        let unrolled = u64::from(self.unrolled_at(header));
        self.trip_distance(header).is_some_and(|left| left as u64 + unrolled < u64::from(LOOP_UNROLL))
    }

    fn trip_distance(&self, header: u32) -> Option<usize> {
        let insn = decode(self.code, self.last?)?;
        if insn.op == Op::ITER_NEXT {
            iter::remaining(access::runtime(self), self.value(insn.b))
        } else {
            counted_latch_distance(self.code, &insn, header, |slot| self.value(slot))
        }
    }

    /// Whether word `offset` of the current frame's code lies in the loop a side trace's root
    /// trace runs: the root is a loop trace of this code, and `offset` is in the range from its
    /// anchor to the loop's farthest back edge.
    fn in_root_loop(&self, vm: &VmThread, offset: u32) -> bool {
        let Some(parent) = self.start.parent else {
            return false;
        };
        // SAFETY: the recording's thread has its engine registered for its life.
        let Some(trace) = unsafe { Engine::of(vm) }.and_then(|engine| engine.trace(parent.trace))
        else {
            return false;
        };
        let root = trace.root();
        if root.kind != AnchorKind::Loop || root.code != self.code {
            return false;
        }
        let (anchor, offset) = (root.anchor as usize, offset as usize);
        crate::baseline::loop_ranges(self.code.canon())
            .iter()
            .any(|range| *range.start() == anchor && range.contains(&offset))
    }

    /// Whether the loop of the current frame's code headed at word offset `offset` contains
    /// the anchor of a side trace's root loop trace.
    fn encloses_root(&self, vm: &VmThread, offset: u32) -> bool {
        let Some(parent) = self.start.parent else {
            return false;
        };
        // SAFETY: the recording's thread has its engine registered for its life.
        let Some(trace) = unsafe { Engine::of(vm) }.and_then(|engine| engine.trace(parent.trace))
        else {
            return false;
        };
        let root = trace.root();
        if root.kind != AnchorKind::Loop || root.code != self.code {
            return false;
        }
        let (anchor, offset) = (root.anchor as usize, offset as usize);
        crate::baseline::loop_ranges(self.code.canon())
            .iter()
            .any(|range| *range.start() == offset && range.contains(&anchor))
    }

    /// Back edges to the loop header at word offset `offset` of the current frame's code the
    /// recording has followed.
    fn unrolled_at(&self, offset: u32) -> u32 {
        let key = self.code.at(offset).addr();
        self.unrolled
            .iter()
            .find_map(|&(at, count)| (at == key).then_some(count))
            .unwrap_or(0)
    }

    /// True when the anchor at word offset `offset` of the current frame's code is an armed
    /// stitch anchor: patched, but without a trace.
    fn armed(&self, vm: &VmThread, offset: u32) -> bool {
        // SAFETY: the recording's thread has its engine registered for the recording's life.
        unsafe { Engine::of(vm) }.is_some_and(|engine| {
            // An armed anchor's entry names no installed trace (trace id 0).
            let traced = engine
                .trace_at(self.code, offset)
                .and_then(|id| engine.trace(id));
            traced.is_none() && engine.saved_byte(self.code.at(offset)).is_some()
        })
    }

    /// True when the anchor at word offset `offset` of the current frame's code, no loop
    /// header, holds a stitch trace: the continuation of a call or a return.
    fn continuation(&self, vm: &VmThread, offset: u32) -> bool {
        !self.code.loops().contains(&offset)
            // SAFETY: the recording's thread has its engine registered for the recording's life.
            && unsafe { Engine::of(vm) }.is_some_and(|engine| {
                engine
                    .trace_at(self.code, offset)
                    .and_then(|id| engine.trace(id))
                    .is_some_and(|trace| trace.kind == AnchorKind::Stitch)
            })
    }

    /// Records that the instruction being recorded left the fresh object `value`
    /// (described by `kind`) in register `slot`. Inside an inlined frame only a `range(…)`
    /// call whose result the next instruction's `GET_ITER` reads is kept (its group was taken
    /// before the call, [`Self::inner_group`]).
    pub fn set_fresh(&mut self, value: IrRef, slot: usize, kind: FreshKind) {
        let Some(insn) = self.insn else {
            self.fresh = None;
            return;
        };
        let group = if self.frames.is_empty() {
            self.fused.clone().unwrap_or_else(|| Group {
                start: self.insn_start,
                slots: self.insn_slots.clone(),
                pc: insn.pc,
            })
        } else {
            let inner = self
                .inner_group
                .take()
                .filter(|group| group.pc == insn.pc && matches!(kind, FreshKind::Range { .. }));
            let Some(group) = inner else {
                self.fresh = None;
                return;
            };
            group
        };
        self.fresh = Some(Fresh {
            value,
            slot,
            code: self.code,
            baseslot: self.baseslot,
            depth: self.frames.len(),
            end: self.ir.nins(),
            kind,
            group,
        });
    }

    /// The first IR ref of the pending fresh value's group (refs at or above it are rolled
    /// back by [`Self::fuse_previous`]), when a fresh value is pending.
    pub fn fresh_start(&self) -> Option<IrRef> {
        self.fresh.as_ref().map(|fresh| fresh.group.start)
    }

    /// What the fresh object `value` is, when the loop-frame instruction being recorded may
    /// fuse with its producer: nothing was emitted since it was made, no other register holds
    /// it, and its register is dead from `after` (the pc control goes on at) unless the
    /// consumer overwrites it (`overwrites`).
    pub fn take_fresh(
        &self,
        value: IrRef,
        after: u32,
        overwrites: Option<usize>,
    ) -> Option<FreshKind> {
        let fresh = self.fresh.as_ref()?;
        let same_frame = fresh.depth == self.frames.len()
            && fresh.baseslot == self.baseslot
            && fresh.code == self.code;
        if fresh.value != value || !same_frame || self.ir.nins() != fresh.end {
            return None;
        }
        // In an inlined frame the consumer is the producer's next instruction.
        if fresh.depth != 0
            && decode(self.code, fresh.group.pc).is_none_or(|producer| producer.next != self.pc)
        {
            return None;
        }
        let held_elsewhere = self
            .slots
            .iter()
            .enumerate()
            .any(|(slot, &r)| r == value && slot != fresh.baseslot + fresh.slot);
        let live = overwrites != Some(fresh.slot)
            && self.live.index_of(after).is_none_or(|row| {
                u32::try_from(fresh.slot).is_ok_and(|reg| self.live.contains(row, reg))
            });
        (!held_elsewhere && !live).then_some(fresh.kind)
    }

    /// Records the instruction being recorded together with the producer of the fresh object
    /// [`Self::take_fresh`] accepted: the producer's IR is rolled back, `emit` records the
    /// fused operation and every guard of the instruction with the slot map and pc of the
    /// producer's start (its exits run the whole run again: nothing in it is observable), and
    /// the registers the instructions in between wrote are kept. The caller writes the
    /// instruction's result after.
    ///
    /// # Errors
    /// What `emit` returns, or `trace too long`.
    pub fn fuse_previous<T>(
        &mut self,
        emit: impl FnOnce(&mut Self) -> RecResult<T>,
    ) -> RecResult<T> {
        let fresh = self.fresh.take().ok_or(Abort("nothing to fuse"))?;
        let group = fresh.group;
        let current = core::mem::replace(&mut self.slots, group.slots.clone());
        self.ir.rollback(group.start);
        let pc = self.pc;
        self.pc = group.pc;
        self.needsnap = true;
        // Even if emitting the replacement fails (e.g. the trace fills), stitching must
        // rewind the producer too: its allocation has already been removed from the IR.
        let result = emit(self);
        // The registers as the instructions since the producer left them, but none referring
        // to the rolled-back IR (those held the dropped copies, dead from here).
        let first_dropped = group.start;
        self.slots = current
            .into_iter()
            .enumerate()
            .map(|(slot, r)| {
                if !r.is_const() && r >= first_dropped && r < fresh.end {
                    group
                        .slots
                        .get(slot)
                        .copied()
                        .unwrap_or(IrRef::NONE_OPERAND)
                } else {
                    r
                }
            })
            .collect();
        self.pc = pc;
        self.needsnap = true;
        if fresh.depth == 0 {
            // (In an inlined frame the loop frame's instruction keeps its own group.)
            self.insn_start = group.start;
            self.insn_slots.clone_from(&group.slots);
            self.fused = Some(group);
        }
        result
    }

    /// The current frame's slots (frame-relative) whose slot-map ref is a wide int (`i64`,
    /// jit-ir.md §2.1): `CALLG` boxes them before its snapshot.
    pub fn wide_slots(&self) -> Vec<usize> {
        let base = self.baseslot;
        (base..self.slots.len())
            .filter(|&index| {
                let r = self.slots[index];
                r != IrRef::NONE_OPERAND && self.ir.ty(r).base() == IrType::I64
            })
            .map(|index| index - base)
            .collect()
    }

    /// True when slot `slot` of the current frame holds a wide int (`i64`) ref.
    pub fn holds_wide(&self, slot: usize) -> bool {
        self.slots
            .get(self.baseslot + slot)
            .is_some_and(|&r| r != IrRef::NONE_OPERAND && self.ir.ty(r).base() == IrType::I64)
    }

    /// How the argument of the one-argument `CALL` being recorded was exhausted before the
    /// call ran (its state after the call may differ: `next` releases the source).
    const fn call_arg_end(&self) -> Option<iter::End> {
        self.call_arg_end
    }

    /// The callee of the call `insn` for the `mostly fallback` diagnostic: a native function's
    /// name (with its receiver's type for a method), else the callee's type.
    fn describe_callee(&self, insn: &Insn) -> String {
        let callee = insn
            .b
            .checked_sub(2)
            .map_or(Value::NONE, |slot| self.value(slot));
        let rt = access::runtime(self);
        match objects::descr::native_entry(callee) {
            Some(objects::descr::NativeEntry::Bound { def, bound }) if bound.is_none() => {
                def.name.to_owned()
            }
            Some(objects::descr::NativeEntry::Bound { def, bound }) => {
                format!("{}.{}", rt.type_name(bound), def.name)
            }
            Some(objects::descr::NativeEntry::Unbound { def, .. }) => {
                let receiver = self.value(insn.b);
                format!("{}.{}", rt.type_name(receiver), def.name)
            }
            None => rt.type_name(callee).to_string(),
        }
    }

    /// The live entry trace of `code` a call may link to (jit.md §14.1); `None` under
    /// `X2_JIT_NORECLINK`.
    fn entry_trace(&self, code: Gc<Code>) -> Option<u32> {
        if self.knobs.noreclink {
            return None;
        }
        // SAFETY: the recording's thread has its engine registered for the recording's life.
        let engine = unsafe { Engine::of(VmThread::from_thread(self.st.th)) }?;
        let id = engine.trace_at(code, 0)?;
        engine
            .trace(id)
            .is_some_and(|trace| trace.kind == AnchorKind::Entry)
            .then_some(id)
    }

    /// True for a root loop recording (neither a side nor an entry trace).
    const fn is_loop_root(&self) -> bool {
        !self.side && !self.entry && !self.stitch
    }

    /// Records the loop-frame instruction `insn`, which went on at word offset `next`, again
    /// as `CALLG` (its recording assumed another outcome): its IR and slot writes are rolled
    /// back, the step is emitted and its boundary guarded at `next`.
    fn redo_generic(&mut self, insn: &Insn, next: u32) -> RecResult<()> {
        if self.fused.is_some() {
            // The rollback would drop the whole fused group, which the step does not redo.
            return Err(Abort("fused instruction redone"));
        }
        self.ir.rollback(self.insn_start);
        self.slots.clone_from(&self.insn_slots);
        self.pc = insn.pc;
        self.needsnap = true;
        self.stored = false;
        self.pending = Pending::Done;
        self.generic = false;
        self.scratch = Scratch::EMPTY;
        generic::callg(self, insn)?;
        generic::after(self, insn, self.code.at(next), self.frame_base)
    }

    /// True when the `ITER_NEXT` `insn` went on at `next` past the `UNPACK` at its target that
    /// it fused (the targets are written, the loop body starts after the `UNPACK`; jit.md §7).
    fn skips_fused_unpack(&self, insn: &Insn, next: u32) -> bool {
        decode(self.code, insn.target())
            .is_some_and(|unpack| unpack.op == Op::UNPACK && unpack.next == next)
    }

    /// Runs `insn` through `CALLG` from `after` (an outcome the trace cannot specialise on):
    /// the instruction's state goes back to memory, the interpreter runs it.
    fn generic_after(&mut self, insn: &Insn) -> RecResult<()> {
        generic::callg(self, insn)?;
        let (pc, base) = (self.code.at(insn.next), self.frame_base);
        generic::after(self, insn, pc, base)
    }

    /// Whether the current frame is the body of an inline JS async call
    /// ([`Self::push_eager_frame`]).
    fn eager_body(&self) -> bool {
        self.frames.last().is_some_and(|frame| frame.eager.is_some())
    }

    /// Enters the body of the JS async function `function` for the call being recorded, as
    /// the interpreter's in-driver start does (`vm::call::start_js_coroutine`): the body's
    /// frame starts above the caller's with `receiver` (or `undefined` with `implicit_this`)
    /// and `args` bound as its parameters, missing ones `undefined`. `typed` is the guarded
    /// function. The coroutine (the frame's slot 0, kept in the call window's spare header
    /// word too) is not made here ([`EagerCall::lazy`]): nothing reads it while the body
    /// runs on the trace.
    ///
    /// The frame is a `GEN` frame with `INFO_JS_ASYNC_RESUMER` at exits (`exit::restore`
    /// makes the coroutine and links its handled-exception entry); its first `await`
    /// ([`Self::eager_yield`]) or its `RETURN` ([`Self::eager_return`]) ends the call with the
    /// driver promise in A.
    ///
    /// # Errors
    /// The abort when the body is not recorded (the trace then ends before the call).
    pub(super) fn push_eager_frame(
        &mut self,
        function: Gc<Function>,
        typed: IrRef,
        receiver: Option<IrRef>,
        args: &[IrRef],
        implicit_this: bool,
    ) -> RecResult<()> {
        let insn = self.insn.ok_or(Abort("call outside an instruction"))?;
        if self.knobs.noinline {
            return Err(Abort("inlining switched off"));
        }
        if self.consumer.is_some()
            || self.deferred_gen.is_some()
            || self.frames.iter().any(|frame| frame.generator.is_some())
        {
            return Err(Abort("async call in a generator body"));
        }
        if self.frames.len() >= MAX_INLINE_DEPTH {
            return Err(Abort("call too deep"));
        }
        let code = function.code();
        if code.jit_policy().contains(vm::code::JitPolicy::NO_INLINE) {
            return Err(Abort("callee is not inlined (noInline)"));
        }
        if !code.has_flags(CodeFlags::OPTIMIZED) {
            return Err(Abort("callee without OPTIMIZED"));
        }
        let value = function.value(access::runtime(self));
        // SAFETY: the loop frame is live and its header holds its function.
        let loop_function = unsafe { vm::frame::header(self.frame_base, FUNC_SLOT) };
        if loop_function == value || self.frames.iter().any(|frame| frame.value == value) {
            return Err(Abort("recursion"));
        }
        // The call's core and X word follow at most one `WIDE` prefix
        // (`vm::generator::task_resumer_call`).
        let prefix = self.code.canon().get(insn.pc as usize).map_or(0, |word| word.prefix_words());
        let wide = match prefix {
            0 => 0,
            1 => vm::generator::INFO_ITER_WIDE,
            _ => return Err(Abort("async call with a wide prefix")),
        };
        if insn.b < FRAME_HEADER_SLOTS {
            return Err(Abort("malformed call window"));
        }
        let count = code.argcount();
        let this = if implicit_this {
            Some(match receiver {
                Some(receiver) => receiver,
                None => self.kval(Value::UNDEFINED)?,
            })
        } else {
            receiver
        };
        let offset = usize::from(this.is_some());
        if offset > count {
            return Err(Abort("malformed JS function"));
        }
        let live = live_of(code)?;
        let ret_dst = u16::try_from(insn.a).map_err(|_| Abort("slot out of range"))?;
        let window = self.code.framesize() + FRAME_HEADER_SLOTS;
        let base_slot = self.baseslot + window;
        let marker = if typed.is_const() {
            typed
        } else {
            self.kobj(code.value(access::runtime(self)))?
        };
        self.frames.push(InlineFrame {
            base_slot,
            function: typed,
            value,
            marker,
            ret_pc: insn.next,
            ret_dst,
            nargs: 0,
            caller_code: self.code,
            caller_live: core::mem::replace(&mut self.live, live),
            caller_baseslot: self.baseslot,
            caller_base: self.cur_base,
            caller_last: self.last.take(),
            instance: None,
            generator: None,
            discard: false,
            operator: None,
            seeded: false,
            created: false,
            asend: None,
            context: false,
            task: false,
            iter_call: None,
            emit: None,
            js_next: false,
            with_enter: false,
            eager: Some(EagerCall {
                window: insn.b,
                flags: vm::generator::INFO_JS_ASYNC_RESUMER | wide,
                lazy: true,
            }),
        });
        self.code = code;
        self.baseslot = base_slot;
        self.cur_base = self.cur_base.wrapping_add(window);
        self.slots.truncate(base_slot);
        // As `vm::generator::AnyGen::bind_args`: the receiver first.
        let first = base_slot + code.param_base();
        if let Some(this) = this {
            self.put(first, this);
        }
        let copied = args.len().min(count - offset);
        for (index, &arg) in args[..copied].iter().enumerate() {
            self.put(first + offset + index, arg);
        }
        if offset + copied < count {
            let undefined = self.kval(Value::UNDEFINED)?;
            for index in offset + copied..count {
                self.put(first + index, undefined);
            }
        }
        let extent = base_slot + code.framesize() + FRAME_HEADER_SLOTS;
        self.max_top = self.max_top.max(u32::try_from(extent).unwrap_or(u32::MAX));
        self.max_frames = self.max_frames.max(self.depth());
        Ok(())
    }

    /// The frame of an inline async call's body is left: the caller's state comes back and
    /// its A holds `promise`, the call's result.
    fn leave_eager_frame(&mut self, promise: IrRef) -> RecResult<()> {
        let frame = self.frames.pop().ok_or(Abort("loop frame left"))?;
        self.code = frame.caller_code;
        self.live = frame.caller_live;
        self.baseslot = frame.caller_baseslot;
        self.cur_base = frame.caller_base;
        self.last = frame.caller_last;
        self.slots.truncate(frame.base_slot);
        self.set(usize::from(frame.ret_dst), promise);
        Ok(())
    }

    /// Where the inline async body being recorded leaves its frame, its coroutine's
    /// handled-exception entry must be empty: the trace runs the body with the entry unlinked
    /// and never stores it.
    fn eager_leaves(&self) -> RecResult<EagerCall> {
        let eager = self
            .frames
            .last()
            .and_then(|frame| frame.eager)
            .ok_or(Abort("not an async body"))?;
        let object = AnyGen::downcast(self.value(0)).ok_or(Abort("async body without its coroutine"))?;
        if !object.exc().value().is_none() {
            return Err(Abort("async body left in a catch clause"));
        }
        Ok(eager)
    }

    /// The coroutine of the inline async body being recorded: made now when the trace has
    /// not made it yet (`JS_CORO_NEW`: running, its image empty), and from here on the
    /// frame's slot 0 and the call window's saved word, which exits restore.
    fn eager_coroutine(&mut self, eager: EagerCall) -> RecResult<IrRef> {
        if !eager.lazy {
            // (Typed: a side trace that starts in the body loads it from the frame.)
            return access::heap_ref(self, 0)?.ok_or(Abort("async body without its coroutine"));
        }
        self.make_coroutine(self.frames.len().saturating_sub(1))
    }

    /// Makes the coroutine of the inline async body in inlined frame `level`, which has none
    /// yet (`JS_CORO_NEW`: running, its image empty): from here on the frame's slot 0 and the
    /// call window's saved word.
    fn make_coroutine(&mut self, level: usize) -> RecResult<IrRef> {
        let frame = self.frames.get(level).ok_or(Abort("not an async body"))?;
        let eager = frame.eager.ok_or(Abort("not an async body"))?;
        let function = frame.function;
        let function = self.boxed(function)?;
        let made = crate::helpers::call(self, crate::helpers::natives::JS_CORO_NEW, &[function])?;
        let g = self.emit(IrOp::UNBOX, IrType::OBJ.guarded(), made.0, 0)?;
        let frame = &mut self.frames[level];
        frame.eager = Some(EagerCall { lazy: false, ..eager });
        let saved = frame.caller_baseslot
            + vm::generator::task_saved_slot(eager.window, usize::from(frame.ret_dst));
        let base = frame.base_slot;
        self.put(saved, g);
        self.put(base, g);
        Ok(g)
    }

    /// The first `await` of an inline async call's body (`YIELD … JS_AWAIT`), as the
    /// interpreter's `suspend` and `end_js_call` do it: the awaited value is guarded one
    /// whose await runs no guest code (an exact promise, or a primitive), the coroutine is
    /// suspended (the live slots into its image, whose capacity is guarded; the resume
    /// state), `JS_ASYNC_SUSPENDED` makes the driver promise and subscribes it, and the call
    /// gives the promise.
    fn eager_yield(&mut self, insn: &Insn) -> RecResult<()> {
        if insn.c as u32 != compiler::opflags::YIELD_JS_AWAIT {
            return Err(Abort("async body suspends in an iteration step"));
        }
        let eager = self.eager_leaves()?;
        let awaited = self.value(insn.a);
        let rt = access::runtime(self);
        if !vm::jit_api::awaits_quietly(rt, awaited) {
            return Err(Abort("await of a thenable"));
        }
        let promise_type = vm::jit_api::exact_promise_type(rt)
            .filter(|class| awaited.is_heap() && rt.type_of(awaited).as_ptr() == class.as_ptr());
        let value = match promise_type {
            Some(class) => {
                let object = access::heap_ref(self, insn.a)?
                    .ok_or(Abort("promise without a heap ref"))?;
                access::guard_type_is(self, object, class)?;
                self.boxed(object)?
            }
            None => {
                let value = self.get_val(insn.a)?;
                let value = self.boxed(value)?;
                let quiet = crate::helpers::call(
                    self,
                    crate::helpers::natives::JS_AWAITS_QUIETLY,
                    &[value],
                )?;
                let one = self.ki64(1)?;
                self.guard(IrOp::EQ, quiet, one)?;
                value
            }
        };
        let g = self.eager_coroutine(eager)?;
        let image_top = self.code.live_top(insn.pc).min(self.code.framesize());
        let top = u32::try_from(image_top).map_err(|_| Abort("slot out of range"))?;
        // The helper sized the image by what the function's suspensions needed so far
        // (`Code::async_image_slots`); a smaller one suspends in the interpreter, which grows
        // it and notes the size.
        let capacity = self.emit(IrOp::FLOAD, IrType::U32, g.0, Field::GenImageCapacity as u16)?;
        let needed = full(self.ir.k32(IrType::U32, top))?;
        self.guard(IrOp::UGE, capacity, needed)?;
        // Every slot below the top is traced once the object is suspended: a slot the body
        // never wrote holds `None`.
        let base = self.baseslot;
        let none = self.kval(Value::NONE)?;
        let mut stored = Vec::with_capacity(image_top);
        for slot in 0..image_top {
            let mapped = self
                .slots
                .get(base + slot)
                .copied()
                .filter(|&r| r != IrRef::NONE_OPERAND);
            let value = match mapped {
                Some(r) => self.boxed(r)?,
                None => none,
            };
            stored.push((slot, value));
        }
        let send_slot = u32::try_from(insn.b).map_err(|_| Abort("slot out of range"))?;
        access::gen_suspend(self, g, insn.next, insn.pc, send_slot, top, &stored)?;
        let object = self.boxed(g)?;
        let promise = crate::helpers::call(
            self,
            crate::helpers::natives::JS_ASYNC_SUSPENDED,
            &[object, value],
        )?;
        self.leave_eager_frame(promise)
    }

    /// `RETURN`/`RETURN_NONE` of an inline async call's body that never suspended, as the
    /// interpreter's `finish` and `end_js_call` do it: `JS_ASYNC_RETURNED` resolves a fresh
    /// promise with the value (declining, before any effect, a value whose resolution reads
    /// guest state), and the call gives the promise. No coroutine is needed: one the trace
    /// has not made never exists, and one a side trace found in the frame is dropped as it is
    /// (only the frame held it).
    fn eager_return(&mut self, insn: &Insn) -> RecResult<()> {
        self.eager_leaves()?;
        let value = if insn.op == Op::RETURN {
            // SAFETY: the recording's thread; only read.
            let vm = unsafe { VmThread::from_thread(self.st.th) };
            if !vm::jit_api::returns_quietly(vm, self.value(insn.a)) {
                return Err(Abort("async body returned an object"));
            }
            let value = self.get_val(insn.a)?;
            self.boxed(value)?
        } else {
            self.kval(Value::NONE)?
        };
        let promise = crate::helpers::call(
            self,
            crate::helpers::natives::JS_ASYNC_RETURNED,
            &[value],
        )?;
        self.guard_accepted(promise)?;
        self.leave_eager_frame(promise)
    }

    /// `ENTER` of an inlined frame: its non-parameter locals become `UNBOUND` (the stack check
    /// is the trace entry's, which covers `max_top`).
    fn enter_frame(&mut self) -> RecResult<()> {
        let unbound = self.kval(Value::UNBOUND)?;
        for slot in self.code.clear_start()..self.code.nlocals() {
            self.set(slot, unbound);
        }
        Ok(())
    }

    /// `RETURN`/`RETURN_NONE` of an inlined frame (LuaJIT `lj_record_ret`): the caller's state
    /// comes back, the callee's slots are gone and the caller's result register holds the
    /// value.
    fn return_frame(&mut self, insn: &Insn) -> RecResult<()> {
        let constructor = self.frames.last().and_then(|frame| frame.instance);
        let value = match (constructor, insn.op) {
            (Some(ConstructorReturn::Python(instance)), op) => {
                if op != Op::RETURN_NONE {
                    // A non-None return exits to the interpreter's TypeError check.
                    if !self.value(insn.a).is_none() {
                        return Err(Abort("__init__ returned a value"));
                    }
                    self.get(insn.a)?;
                }
                instance
            }
            (Some(ConstructorReturn::JavaScript(receiver)), Op::RETURN_NONE) => receiver,
            (Some(ConstructorReturn::JavaScript(receiver)), _) => {
                let result = self.get_val(insn.a)?;
                calls::js_new_result(self, receiver, result)?
            }
            (None, Op::RETURN_NONE) => IrRef::NONE,
            (None, _) => self.get_val(insn.a)?,
        };
        if insn.op == Op::RETURN && self.frames.last().is_some_and(|f| f.operator.is_some()) {
            // `NotImplemented` goes on with the protocol in the interpreter: the exit re-runs
            // the `RETURN` in the rebuilt `CONT_OPERATOR` frame.
            if self.value(insn.a).is_not_implemented() {
                return Err(Abort("operator returned NotImplemented"));
            }
            let boxed = self.boxed(value)?;
            let missing = self.kval(Value::NOT_IMPLEMENTED)?;
            self.guard(IrOp::NE, boxed, missing)?;
        }
        // An `emit` listener's call answers `true`; a non-nullish result goes on in the
        // interpreter (the exit re-runs the `RETURN` in the rebuilt `CONT_EMIT` frame, whose
        // continuation hands it to `addCatch`).
        let value = if self.frames.last().is_some_and(|frame| frame.emit.is_some()) {
            if insn.op == Op::RETURN {
                let result = self.value(insn.a);
                if !(result.is_undefined() || result.is_none()) {
                    return Err(Abort("listener returned a value"));
                }
                let boxed = self.boxed(value)?;
                let expected = self.kval(result)?;
                self.guard(IrOp::EQ, boxed, expected)?;
            }
            self.constant(Value::TRUE)?
        } else {
            value
        };
        if self.frames.last().is_some_and(|frame| frame.context) {
            // `Context.run`'s exit: the previous context is the frame's saved word.
            // (A slot-map index: the word lies below the frame's base, where the frame's own
            // registers do not reach.)
            let saved = self.baseslot - FRAME_HEADER_SLOTS - CONTEXT_SAVED_SLOTS;
            let previous = self
                .slots
                .get(saved)
                .copied()
                .filter(|&r| r != IrRef::NONE_OPERAND)
                .ok_or(Abort("context frame without its saved word"))?;
            let previous = self.boxed(previous)?;
            crate::helpers::call(self, crate::helpers::CONTEXT_EXIT, &[previous])?;
        }
        // A `map` step's result is the loop's item; a `filter` step's item (its saved word) is
        // when the predicate's result is true (guarded: the exit re-runs the `RETURN` in the
        // rebuilt `CONT_FILTER` frame, whose continuation tests it), else the `ITER_NEXT`
        // runs again.
        let iter_call = self.frames.last().and_then(|frame| frame.iter_call);
        let value = if iter_call == Some(IterCallKind::Filter) {
            let accepted = if insn.op == Op::RETURN_NONE {
                false
            } else {
                control::guard_result_truth(self, insn.a)?
            };
            let saved = self.baseslot - FRAME_HEADER_SLOTS - FILTER_SAVED_SLOTS;
            let item = self
                .slots
                .get(saved)
                .copied()
                .filter(|&r| r != IrRef::NONE_OPERAND)
                .ok_or(Abort("filter frame without its saved word"))?;
            accepted.then_some(item)
        } else {
            Some(value)
        };
        // An `__enter__`'s exit, its saved word, goes to the `WITH_ENTER`'s A with the result.
        // (A frame a side trace starts in has it in memory, where the parent's exit wrote it.)
        let entered = self.frames.last().filter(|frame| frame.with_enter).map(|frame| frame.seeded);
        let entered_exit = match entered {
            Some(seeded) => {
                let saved = self.baseslot - FRAME_HEADER_SLOTS - WITH_ENTER_SAVED_SLOTS;
                let known = self.slots.get(saved).copied().filter(|&r| r != IrRef::NONE_OPERAND);
                Some(match known {
                    Some(exit) => exit,
                    None if seeded => {
                        let lit = self.load_literal(saved)?;
                        self.emit(IrOp::SLOAD, IrType::VAL, lit, 0)?
                    }
                    None => return Err(Abort("with frame without its saved word")),
                })
            }
            None => None,
        };
        let frame = self.frames.pop().ok_or(Abort("loop frame left"))?;
        self.code = frame.caller_code;
        self.live = frame.caller_live;
        self.baseslot = frame.caller_baseslot;
        self.cur_base = frame.caller_base;
        self.last = frame.caller_last;
        self.slots.truncate(frame.base_slot);
        match value {
            Some(value) if let Some(exit) = entered_exit => {
                self.set(usize::from(frame.ret_dst), exit);
                self.set(usize::from(frame.ret_dst) + 1, value);
            }
            Some(value) if !frame.discard => self.set(usize::from(frame.ret_dst), value),
            Some(_) => {}
            // A rejected `filter` item: the interpreter runs the `ITER_NEXT` again, which is
            // no back edge.
            None => self.last = None,
        }
        Ok(())
    }

    /// Constant code/offset pairs for the virtual prefix of an allocation-site stack.
    /// `published_pc` already identifies the outermost call in the physical loop frame.
    fn inline_stack_locations(&mut self, pc: u32) -> RecResult<IrRef> {
        let mut locations = Vec::with_capacity(2 * self.frames.len());
        let (mut code, mut pc) = (self.code, pc);
        for frame in self.frames.iter().rev() {
            locations.push(code.value(access::runtime(self)));
            locations.push(Value::int(i64::from(pc)).ok_or(Abort("pc out of range"))?);
            code = frame.caller_code;
            pc = frame.ret_pc - 1;
        }
        // SAFETY: the recording is stopped and each code is rooted by its live frame.
        let rt = unsafe { &mut VmThread::from_thread(self.st.th).rt };
        let tuple = objects::tuple::from_slice(rt, &locations).map_err(|_| Abort("stack locations"))?;
        self.kobj(tuple)
    }

    fn native_raise(insn: &Insn, instance: bool, class: bool) -> bool {
        match insn.c as u32 {
            RAISE_EXC => instance || class,
            // JS wraps non-exceptions, including classes, instead of instantiating them.
            flags if flags == (RAISE_EXC | RAISE_JS) => instance,
            _ => false,
        }
    }

    /// `RAISE A` of an exception instance or of a class [`Self::raised_class`] accepts (no
    /// cause) in inlined frames whose call in the loop frame a handler covers, no inlined
    /// frame having one.
    ///
    /// When the handler cannot observe the exception ([`Self::elision`]) and the raise needs
    /// no object (a class whose call only allocates, or an instance the instruction before
    /// constructed that way, whose construction is dropped), the raise is elided (jit.md §11):
    /// the inlined frames are left with nothing built, and until `EXC_LEAVE` every exit is
    /// the state before the raise (or the construction) in the raising frame. Otherwise the
    /// exception's exact type is guarded (a class is constructed, `NEW_DIRECT`), each inlined
    /// frame's locals (its `nlocals` slots, the copy the unwinder makes for its traceback
    /// entry) put in one tuple, then the `raise_through` helper
    /// (`vm::unwind::raise_through_shared`: chaining, one entry per frame, the loop frame's
    /// entry). Either way every inlined frame is left and the handler's `exc_dst` written,
    /// and recording goes on at the handler, where the interpreter's unwinding lands.
    ///
    /// # Errors
    /// `exception` for any other raise (a cause, a handler in an inlined frame, a
    /// continuation or generator frame, and unless elided a cell frame or a locals mapping).
    fn raise_through(&mut self, insn: &Insn) -> RecResult<()> {
        let exception = self.value(insn.a);
        let rt = access::runtime(self);
        let class = self.raised_class(exception);
        let instance = rt.has_type_flags(exception, objects::TypeFlags::BASE_EXC_SUBCLASS)
            && Gc::<objects::Type>::downcast(exception).is_none();
        let plain = self.frames.iter().all(|frame| {
            frame.generator.is_none()
                && frame.operator.is_none()
                && frame.instance.is_none()
                && frame.plain_return()
        });
        if !Self::native_raise(insn, instance, class.is_some()) || !plain {
            return Err(Abort("unsupported raised value or continuation"));
        }
        // A caller's pc is the one the unwinder publishes for it: the call's last word.
        let call_pc = |frame: &InlineFrame| frame.ret_pc - 1;
        let outer = self.frames.first().ok_or(Abort("exception"))?;
        let outer_pc = call_pc(outer);
        let outer_code = outer.caller_code;
        let caught = self.code.handler_at(insn.pc).is_none()
            && self.frames[1..]
                .iter()
                .all(|frame| frame.caller_code.handler_at(call_pc(frame)).is_none());
        let Some(entry) = outer_code.handler_at(outer_pc).filter(|_| caught) else {
            return Err(Abort("no enclosing loop-frame handler"));
        };
        if let Some((saved, thrown)) =
            self.elision(outer_code, &outer.caller_live, &entry, exception)
        {
            let snap = if let Some(new) = self.raised_new(insn) {
                // The construction goes with the raise: an exit replays both.
                self.ir.rollback(new.mark);
                Some(self.snapshot_with(new.pc, new.slots)?)
            } else if let Some(class) = class.filter(|&class| calls::droppable_exception(rt, class))
            {
                self.guard_raised_class(insn.a, class)?;
                Some(self.snapshot_with(insn.pc, self.slots.clone())?)
            } else {
                None
            };
            if let Some(snap) = snap {
                self.leave_inlined()?;
                return self.open_elided(outer_code, &entry, snap, saved, thrown);
            }
        }
        if let Some((saved, bound)) = self.args_elidable(outer_code, &entry)
            && let Some(new) = self.raised_new(insn)
        {
            // The handler reads only the exception's `args`: its construction stays (it ran
            // no Python), the raise (traceback, context, unwinding) goes. An exit runs both
            // again from before the construction; nothing else holds the object.
            let exception = new.value;
            let snap = self.snapshot_with(new.pc, new.slots)?;
            self.leave_inlined()?;
            let exc_dst = entry.exc_dst as usize;
            self.set(exc_dst, exception);
            self.elided = Some(Elided {
                snap,
                exc_dst,
                saved,
                bound: Some(bound),
                handler: outer_code.at(entry.target).addr(),
                thrown: None,
            });
            self.caught = Some(entry.target);
            return Ok(());
        }
        // Constant function/PC pairs live in a shared shape. Where identity varies
        // (a closure traced by code), place the live function before its locals
        // in the existing locals tuple; no extra tuple allocation at the raise.
        let mut shape = Vec::with_capacity(self.frames.len() * 2 + 1);
        let mut values = Vec::new();
        let (mut pc, mut code, mut base) = (insn.pc, self.code, self.baseslot);
        for frame in self.frames.iter().rev() {
            // Free cells are reached through the function’s closure, already retained
            // in the traceback shape. Only frame-owned cells need extra slot handling.
            if code.cells().iter().any(|cell| cell.source.local_slot().is_some()) || code.locals_slot().is_some() {
                return Err(Abort("unwind frame owns cells or a locals mapping"));
            }
            if !frame.function.is_const() {
                values.push(frame.function);
            }
            let fixed = js_local_row(self.prune_js_locals, &code, pc);
            for slot in base..base + code.nlocals() {
                if fixed.is_some_and(|(sets, row)| !sets.needs_input(row, (slot - base) as u32)) {
                    values.push(full(self.ir.kval(Value::UNBOUND.to_bits()))?);
                    continue;
                }
                let r = self.slots.get(slot).copied().unwrap_or(IrRef::NONE_OPERAND);
                if r == IrRef::NONE_OPERAND {
                    return Err(Abort("missing traceback local"));
                }
                values.push(r);
            }
            shape.push(if frame.function.is_const() { frame.value } else { Value::NONE });
            shape.push(Value::int(i64::from(pc)).ok_or(Abort("pc out of range"))?);
            (pc, code, base) = (call_pc(frame), frame.caller_code, frame.caller_baseslot);
        }
        shape.push(Value::int(i64::from(outer_pc)).ok_or(Abort("pc out of range"))?);
        let raised = self.raised_value(insn, class)?;
        // SAFETY: the recording's thread is stopped between two instructions; no other borrow
        // of its runtime is live here. The functions are rooted by the frames that run them.
        let rt_mut = unsafe { &mut VmThread::from_thread(self.st.th).rt };
        let shape = objects::tuple::from_slice(rt_mut, &shape).map_err(|_| Abort("exception"))?;
        let shape = self.kobj(shape)?;
        let locals = self.locals_tuple(&values)?;
        let handled = crate::helpers::call(
            self,
            crate::helpers::RAISE_THROUGH,
            &[raised, shape, locals],
        )?;
        let unbound = self.kval(Value::UNBOUND)?;
        self.guard(IrOp::NE, handled, unbound)?;
        self.leave_inlined()?;
        self.set(entry.exc_dst as usize, handled);
        self.caught = Some(entry.target);
        Ok(())
    }

    /// Leaves every inlined frame for the loop frame (a raise unwinding to its handler).
    fn leave_inlined(&mut self) -> RecResult<()> {
        let outer = core::mem::take(&mut self.frames)
            .into_iter()
            .next()
            .ok_or(Abort("exception"))?;
        self.code = outer.caller_code;
        self.live = outer.caller_live;
        self.baseslot = outer.caller_baseslot;
        self.cur_base = outer.caller_base;
        self.last = outer.caller_last;
        self.slots.truncate(outer.base_slot);
        Ok(())
    }

    /// `RAISE A` (no cause) in the loop frame, which a handler of the frame covers, of an
    /// exception instance or of a class [`Self::raised_class`] accepts.
    ///
    /// Elided (jit.md §11) when the handler cannot observe the exception
    /// ([`Self::elision`]) and the raise needs no object: a class whose call only allocates,
    /// or an instance the instruction before constructed that way into a register dead at the
    /// handler, whose construction is dropped; until `EXC_LEAVE` every exit is the state
    /// before the raise (or the construction). Otherwise the exception (its exact type
    /// guarded, or the class constructed) goes through the `raise_caught` helper, as a raise
    /// [`access::raise_natively`] builds does. Any other raise is a `CALLG` step.
    fn raise_here(&mut self, insn: &Insn) -> RecResult<()> {
        let entry = self.code.handler_at(insn.pc).ok_or(Abort("exception"))?;
        let exception = self.value(insn.a);
        let rt = access::runtime(self);
        let class = self.raised_class(exception);
        let instance = rt.has_type_flags(exception, objects::TypeFlags::BASE_EXC_SUBCLASS)
            && Gc::<objects::Type>::downcast(exception).is_none();
        if !Self::native_raise(insn, instance, class.is_some()) {
            return generic::callg(self, insn);
        }
        if let Some((saved, thrown)) = self.elision(self.code, &self.live, &entry, exception) {
            let reg = u32::try_from(insn.a).map_err(|_| Abort("slot out of range"))?;
            let dead = self
                .live
                .index_of(entry.target)
                .is_some_and(|row| !self.live.contains(row, reg));
            let snap = if let Some(new) = self.raised_new(insn).filter(|_| dead) {
                // The construction goes with the raise: an exit replays both. The register
                // keeps its value from before (dead at the handler).
                self.ir.rollback(new.mark);
                let before = new
                    .slots
                    .get(new.slot)
                    .copied()
                    .unwrap_or(IrRef::NONE_OPERAND);
                self.put(new.slot, before);
                self.insn_slots.clone_from(&self.slots);
                Some(self.snapshot_with(new.pc, new.slots)?)
            } else if let Some(class) = class.filter(|&class| calls::droppable_exception(rt, class))
            {
                self.guard_raised_class(insn.a, class)?;
                Some(self.snapshot_with(insn.pc, self.insn_slots.clone())?)
            } else {
                None
            };
            if let Some(snap) = snap {
                return self.open_elided(self.code, &entry, snap, saved, thrown);
            }
        }
        let raised = self.raised_value(insn, class)?;
        // SAFETY: the loop frame is live and its header holds its function.
        let function = unsafe { vm::frame::header(self.frame_base, FUNC_SLOT) };
        let handled = self.raise_caught(raised, function, insn.pc)?;
        self.set(entry.exc_dst as usize, handled);
        self.caught = Some(entry.target);
        Ok(())
    }

    /// The class `value` when `RAISE` of it constructs its instance without running Python:
    /// a `BaseException` subclass whose metatype is exactly `type` and which has a direct
    /// constructor (`objects::typeops::direct_construct`, what `NEW_DIRECT` calls).
    fn raised_class(&self, value: Value) -> Option<Gc<objects::Type>> {
        let rt = access::runtime(self);
        let class = Gc::<objects::Type>::downcast(value)?;
        let direct = rt.type_of(value) == rt.ty(objects::BuiltinType::Type)
            && class.has_flags(objects::TypeFlags::BASE_EXC_SUBCLASS)
            && objects::typeops::direct_construct(rt, class).is_some();
        direct.then_some(class)
    }

    /// Guards that R[`slot`] is `class` at its current version (which fixes its constructor);
    /// the class's constant.
    fn guard_raised_class(&mut self, slot: usize, class: Gc<objects::Type>) -> RecResult<IrRef> {
        let value = class.value(access::runtime(self));
        let held = self.get_val(slot)?;
        calls::guard_identity(self, held, value)?;
        let class_ref = self.kobj(value)?;
        let version = class.version.get();
        crate::deps::guard_version(
            self,
            value,
            class_ref,
            crate::ir::Field::TypeVersion,
            version,
            version,
        )?;
        Ok(class_ref)
    }

    /// The exception `RAISE A` raises, a `val`: R[A] with its exact type guarded, or for a
    /// `class` ([`Self::raised_class`]) its guarded instance, constructed by `NEW_DIRECT`.
    fn raised_value(&mut self, insn: &Insn, class: Option<Gc<objects::Type>>) -> RecResult<IrRef> {
        if let Some(class) = class {
            let class_ref = self.guard_raised_class(insn.a, class)?;
            let allocates = objects::exceptions::allocates_only(access::runtime(self), class);
            let flags = if allocates {
                crate::helpers::NEW_DIRECT_ALLOCATES
            } else {
                0
            };
            let nargs = access::ki64(self, flags)?;
            let none = self.kval(Value::NONE)?;
            let instance = crate::helpers::call(
                self,
                crate::helpers::NEW_DIRECT,
                &[class_ref, nargs, none, none],
            )?;
            let unbound = self.kval(Value::UNBOUND)?;
            self.guard(IrOp::NE, instance, unbound)?;
            return Ok(instance);
        }
        let ty = access::runtime(self).type_of(self.value(insn.a));
        let raised = access::heap_ref(self, insn.a)?.ok_or(Abort("exception"))?;
        access::guard_type_is(self, raised, ty)?;
        self.boxed(raised)
    }

    /// Notes that the `CALL` `insn` being recorded constructs an exception instance whose
    /// call only allocates (`NEW_DIRECT`, from IR ref `mark` on) into its A register, as
    /// `value`: a `RAISE` of that register right after may drop it with the raise.
    pub(super) fn constructed_exception(&mut self, insn: &Insn, mark: IrRef, value: IrRef) {
        self.new_exception = Some(NewException {
            value,
            slot: self.baseslot + insn.a,
            mark,
            end: self.ir.nins(),
            pc: insn.pc,
            next: insn.next,
            count: self.count,
            slots: self.slots.clone(),
        });
    }

    /// The exception the instruction right before `insn`, a `RAISE A` without cause in the
    /// same frame (JavaScript's `throw` included: it raises an exception instance as it is),
    /// constructed into R[A] ([`Self::constructed_exception`]), with nothing recorded since.
    fn raised_new(&self, insn: &Insn) -> Option<NewException> {
        let flags = insn.c as u32;
        self.new_exception
            .as_ref()
            .filter(|new| {
                (flags == RAISE_EXC || flags == (RAISE_EXC | RAISE_JS))
                    && new.slot == self.baseslot + insn.a
                    && new.next == insn.pc
                    && new.count + 1 == self.count
                    && new.end == self.ir.nins()
                    && self.slots.get(new.slot) == Some(&new.value)
            })
            .cloned()
    }

    /// A new tuple (`NEWTUPLE`) of the boxed `values`, the empty tuple for none: the inlined
    /// frames' locals a raise hands to the traceback (it escapes there).
    fn locals_tuple(&mut self, values: &[IrRef]) -> RecResult<IrRef> {
        if values.is_empty() {
            let empty = access::runtime(self).shared().consts.empty_tuple;
            return self.kobj(empty);
        }
        let mut boxed = Vec::with_capacity(values.len());
        for &value in values {
            boxed.push(self.boxed(value)?);
        }
        let width = u16::try_from(values.len()).map_err(|_| Abort("tuple too wide"))?;
        let tuple = self.emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), width, 0)?;
        let first = self.emit(
            IrOp::FREF,
            IrType::PTR,
            tuple.0,
            crate::ir::Field::TupleItem0 as u16,
        )?;
        for (index, value) in (0_i64..).zip(boxed) {
            let offset = self.ki64(index)?;
            let at = self.emit(IrOp::AREF, IrType::PTR, first.0, offset.0)?;
            self.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
        }
        Ok(tuple)
    }

    /// The `raise_caught` helper raising the exception `raised` (a `val`) in the loop frame,
    /// which runs `function`, at word offset `pc`, and its `UNBOUND` guard; the exception for
    /// the loop frame's handler.
    fn raise_caught(&mut self, raised: IrRef, function: Value, pc: u32) -> RecResult<IrRef> {
        let function = self.kobj(function)?;
        let pc = self.kval(Value::int(i64::from(pc)).ok_or(Abort("pc out of range"))?)?;
        let handled =
            crate::helpers::call(self, crate::helpers::RAISE_CAUGHT, &[raised, function, pc])?;
        let unbound = self.kval(Value::UNBOUND)?;
        self.guard(IrOp::NE, handled, unbound)?;
        Ok(handled)
    }

    /// Closes a side or entry trace at word offset `pc` of its root frame (an anchor, a loop
    /// header, its start again, a `RETURN`) with `link`: the final snapshot is the state before
    /// that instruction, through which the trace ends; the interpreter resumes there or the
    /// tail enters the trace anchored there.
    fn close_side(&mut self, pc: u32, link: Link) -> RecResult<()> {
        self.link = link;
        // SAFETY: the loop frame is live and has `framesize` slots.
        self.exit_slots = unsafe { frame_slots(self.frame_base, self.code.framesize()) };
        self.pc = pc;
        self.take_snapshot(pc, 0)?;
        self.needsnap = false;
        self.finish_arithmetic();
        narrow::narrow(&mut self.ir);
        dce::dce(&mut self.ir);
        self.pair_operations();
        if sink::ENABLED && !self.knobs.nosink {
            sink::sink(&mut self.ir);
        }
        self.plain = Some(self.ir.clone());
        Ok(())
    }

    /// Closes a side, entry or stitch trace at the `RETURN` `insn` (word offset `offset`) of
    /// its root frame: guards on the return word and caller's base, then a return link
    /// whose snapshot restores the result in the caller (jit.md §14.1), or a plain `Return`
    /// tail if the return path cannot be linked.
    fn close_return(
        &mut self,
        insn: &Insn,
        offset: u32,
        caller: Option<ReturnTarget>,
    ) -> RecResult<()> {
        let Some(caller) = caller else {
            if self.job_return(insn)? {
                return Ok(());
            }
            return self.close_side(offset, Link::Return);
        };
        // The guards exit to the `RETURN` itself (its own snapshot, not the previous
        // instruction's, whose effect already happened).
        self.pc = offset;
        self.needsnap = true;
        if caller.init && insn.op == Op::RETURN && !self.value(insn.a).is_none() {
            // `__init__` returning a value raises in the continuation.
            return self.close_side(offset, Link::Return);
        }
        let result = if insn.op == Op::RETURN {
            self.get_val(insn.a)?
        } else {
            IrRef::NONE
        };
        let result = self.boxed(result)?;
        // The return word (resume pc and kind), the caller's base and its function.
        let word = |rec: &mut Self, base: IrRef, slot: isize, t: IrType| -> RecResult<IrRef> {
            let offset = rec.ki64(slot as i64 * 8)?;
            let at = rec.emit(IrOp::ADD, IrType::PTR, base.0, offset.0)?;
            rec.emit(IrOp::XLOAD, t, at.0, XLOAD_WIDTH)
        };
        let ret = word(self, IrRef::BASE, RET_SLOT, IrType::I64)?;
        let ret_bits = self.ki64(caller.ret_bits as i64)?;
        self.guard(IrOp::EQ, ret, ret_bits)?;
        let caller_base = word(self, IrRef::BASE, CALLER_BASE_SLOT, IrType::PTR)?;
        let below = self.ki64(-(i64::from(caller.k) * 8))?;
        let expected = self.emit(IrOp::ADD, IrType::PTR, IrRef::BASE.0, below.0)?;
        self.guard(IrOp::EQ, caller_base, expected)?;
        // No guard on the caller's function: the return word's pc lies in the caller's code,
        // which fixes it, and the target trace guards what it reads through the function as
        // at its anchor. A generator expression is a new closure at every evaluation
        // (json_encode's `quote(key)` returning into one: an identity guard failed at every
        // call and grew a side trace per closure).
        let result = if caller.init {
            // A return pc with kind CONT doesn't prove the continuation id or that the
            // frame is still unmaterialized. Guard the live flags and destination before
            // reading CONT_INIT's saved instance. The high nargs field is irrelevant.
            let low = if cfg!(target_endian = "little") { 0 } else { 4 };
            let offset = self.ki64(INFO_SLOT as i64 * 8 + low)?;
            let at = self.emit(IrOp::ADD, IrType::PTR, IrRef::BASE.0, offset.0)?;
            let state = self.emit(IrOp::XLOAD, IrType::U32, at.0, 2 | crate::ir::ops::XLOAD_VOLATILE)?;
            let expected = FrameInfo::new(caller.ret_dst as u16, vm::frame::CONT_INIT, 0);
            let expected = full(self.ir.k32(IrType::U32, expected.to_value().to_bits() as u32))?;
            self.guard(IrOp::EQ, state, expected)?;
            let none = self.kval(Value::NONE)?;
            self.guard(IrOp::EQ, result, none)?;
            let offset = self.ki64(-((FRAME_HEADER_SLOTS as i64 + 1) * 8))?;
            let at = self.emit(IrOp::ADD, IrType::PTR, IrRef::BASE.0, offset.0)?;
            self.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WIDTH)?
        } else {
            result
        };
        if caller.guard_frame_object {
            // A Python frame with a frame object hands its locals over in the interpreter.
            let info = word(self, IrRef::BASE, INFO_SLOT, IrType::I64)?;
            let mask = FrameInfo::new(0, vm::frame::INFO_FRAME_OBJECT, 0).to_value();
            let mask = self.ki64(mask.to_bits().cast_signed())?;
            let object = self.emit(IrOp::BAND, IrType::I64, info.0, mask.0)?;
            let zero = self.ki64(0)?;
            self.guard(IrOp::EQ, object, zero)?;
        }
        if let Some(info_bits) = caller.gen_info {
            // A `SEND`'s generator (the info word fixes the resumer kind and `ret_dst`): its
            // object, without a frame object (whose locals `finish` would keep), is finished
            // as the interpreter's `finish` does; the tail pops the frame.
            let info = word(self, IrRef::BASE, INFO_SLOT, IrType::I64)?;
            let expected = self.ki64(info_bits.cast_signed())?;
            self.guard(IrOp::EQ, info, expected)?;
            let object = self.get(0)?;
            let frame = self.emit(IrOp::FLOAD, IrType::VAL, object.0, Field::GenFrame as u16)?;
            let none = self.kval(Value::NONE)?;
            self.guard(IrOp::EQ, frame, none)?;
            let object = self.boxed(object)?;
            crate::helpers::call(self, crate::helpers::GEN_RETIRE, &[object])?;
        }
        // SAFETY: the loop frame is live and has `framesize` slots.
        self.exit_slots = unsafe { frame_slots(self.frame_base, self.code.framesize()) };
        let slot = u32::try_from(caller.ret_dst).map_err(|_| Abort("slot out of range"))?;
        let top = (caller.code.live_top(caller.resume) as u32).max(slot + 1);
        let top = u16::try_from(top).map_err(|_| Abort("slot out of range"))?;
        // This tail materializes in the existing physical caller, not in the trace's
        // root. Do not install the returned object in a dead fixed binding there.
        let dead = caller.ret_dst < caller.code.nlocals()
            && js_local_row(self.prune_js_locals, &caller.code, caller.resume)
                .is_some_and(|(sets, row)| !sets.needs_input(row, slot));
        let entries = [SnapEntry::new(slot, result, 0)];
        full(self.ir.snapshot(caller.resume, top, 0, 0, if dead { &[] } else { &entries }))?;
        self.needsnap = false;
        self.link = caller.link;
        self.finish_arithmetic();
        narrow::narrow(&mut self.ir);
        dce::dce(&mut self.ir);
        self.pair_operations();
        if sink::ENABLED && !self.knobs.nosink {
            sink::sink(&mut self.ir);
        }
        self.plain = Some(self.ir.clone());
        Ok(())
    }

    /// The caller the root frame can return to in machine code (jit.md §14.1): optimized
    /// Python code whose resume pc is traced or cannot carry an anchor. The caller may be
    /// a running generator. Returns `None` under `X2_JIT_NORECLINK`.
    fn return_target(&self) -> Option<ReturnTarget> {
        if self.knobs.noreclink || self.fed {
            return None;
        }
        // SAFETY: the root frame is live and its header is complete.
        let (ret, info, caller_base) = unsafe {
            (
                vm::frame::header(self.frame_base, RET_SLOT),
                vm::frame::header(self.frame_base, INFO_SLOT),
                vm::frame::header(self.frame_base, CALLER_BASE_SLOT),
            )
        };
        let ret_word = FrameRet::from_value(ret);
        let info_bits = info;
        let info = FrameInfo::from_value(info);
        // An exact match excludes a materialized constructor; close_return emits the
        // same guard for later runs of a trace that records an unmaterialized one.
        let init = ret_word.kind() == FrameKind::Cont && info.flags() == vm::frame::CONT_INIT;
        // A generator's or coroutine's frame resumed by a Python `SEND` (no resumer flag)
        // returns into the `SEND`'s jump target (`generator::deliver`); one resumed otherwise
        // returns through its object.
        let in_gen = ret_word.kind() == FrameKind::Gen && info.flags() == 0;
        if in_gen != self.code.is_resumable()
            || (ret_word.kind() != FrameKind::Py && !init && !in_gen)
        {
            return None;
        }
        let caller_base = CallerBase::from_value(caller_base).base();
        if caller_base.is_null() || caller_base >= self.frame_base {
            return None;
        }
        // SAFETY: a `PY` frame's caller is a live frame with a complete header, below it.
        let function = unsafe { vm::frame::header(caller_base, FUNC_SLOT) };
        let code = Gc::<Function>::exact(function)?.code();
        // This is an existing caller frame, not an inlined frame that must be rebuilt.
        // Its cells remain in place; the return snapshot writes only the call's result.
        if !code.has_flags(CodeFlags::OPTIMIZED) {
            return None;
        }
        // A return from a `SEND`'s generator continues at the `SEND`'s jump target, encoded in
        // its X word, the word before the return word's pc.
        let resume_pc = if in_gen {
            // SAFETY: a `SEND` resumer's return word is the word after its X word.
            unsafe {
                let next = ret_word.pc();
                next.offset(next.sub(1).read().x_displacement())
            }
        } else {
            ret_word.pc()
        };
        // SAFETY: both pcs are words of the caller's code.
        let resume = unsafe { code.pc_of(resume_pc) };
        // SAFETY: both bases lie in the value stack, the caller's below this frame's.
        let k = unsafe { self.frame_base.offset_from(caller_base) };
        let k = u32::try_from(k).ok()?;
        // A return into the code and pc a continuation recording starts at links to the trace
        // itself (down-recursion, LuaJIT `LJ_TRLINK_DOWNREC`): target 0. Not a side trace's:
        // its start is its head, which writes its parent exit's values, and its code relies on
        // the parent's guards.
        let own = code == self.start.code && resume == self.header && self.stitch;
        // SAFETY: the recording's thread has its engine registered for its life.
        let engine = unsafe { Engine::of(VmThread::from_thread(self.st.th)) }?;
        let trace = if own {
            Some(0)
        } else {
            engine.trace_at(code, resume).filter(|&id| engine.trace(id).is_some())
        };
        let link = return_link(code, resume, k, trace).or_else(|| {
            // A blacklisted continuation cannot become a link target, just like
            // an anchorless word. Pop into the interpreter at the caller instead
            // of repeatedly recording an empty RETURN and blacklisting its exit.
            (code.has_flags(CodeFlags::JS) && engine.is_blacklisted(resume_pc))
                .then_some(Link::DownExit { k, code })
        })?;
        let down_exit = matches!(link, Link::DownExit { .. });
        let has_cells = !code.cells().is_empty();
        let guard_frame_object = ret_word.kind() == FrameKind::Py && (down_exit || has_cells);
        if guard_frame_object && info.flags() & vm::frame::INFO_FRAME_OBJECT != 0 {
            return None;
        }
        Some(ReturnTarget {
            link,
            k,
            ret_bits: ret.to_bits(),
            code,
            resume,
            ret_dst: info.ret_dst(),
            init,
            guard_frame_object,
            gen_info: in_gen.then_some(info_bits.to_bits()),
        })
    }

    /// Closes an entry trace whose call entered its own function past the unroll limit
    /// (`LJ_TRLINK_UPREC`): the new frame's `ENTER` (its locals `UNBOUND`), then the final
    /// snapshot at the callee's word 1 with every frame marker; the tail materialises the
    /// frames and continues at the trace's own entry (or, with `link_call`, at the callee's
    /// entry trace).
    fn close_uprec(&mut self) -> RecResult<()> {
        self.enter_frame()?;
        // SAFETY: the loop frame is live and has `framesize` slots.
        self.exit_slots = unsafe { frame_slots(self.frame_base, self.start.code.framesize()) };
        self.pc = 1;
        self.take_snapshot(1, 0)?;
        self.needsnap = false;
        self.link = self.link_call.map_or(Link::UpRec, Link::Call);
        self.finish_arithmetic();
        self.pair_operations();
        if sink::ENABLED && !self.knobs.nosink {
            sink::sink(&mut self.ir);
        }
        self.plain = Some(self.ir.clone());
        Ok(())
    }

    /// The code of the outermost inlined frame (frames are not empty).
    fn callee_code(&self) -> Gc<Code> {
        self.frames
            .get(1)
            .map_or(self.code, |inner| inner.caller_code)
    }

    /// Ends the recording at the start of the outermost inlined frame's callee with a call
    /// link into its entry trace `id` (jit.md §14.1): the IR and the slot map go back to
    /// `point` (the callee's `ENTER`, [`Self::push_point`]), the frames it entered since are
    /// dropped, then the trace closes as [`Self::close_uprec`] does. The callee's own guards
    /// before its frame (identity, method lookup) stay: another callee exits there.
    fn close_call(&mut self, point: (IrRef, Vec<IrRef>), id: u32) -> RecResult<()> {
        while self.frames.len() > 1 {
            let frame = self.frames.pop().ok_or(Abort("loop frame left"))?;
            self.code = frame.caller_code;
            self.live = frame.caller_live;
            self.baseslot = frame.caller_baseslot;
            self.cur_base = frame.caller_base;
            self.last = frame.caller_last;
        }
        let (start, slots) = point;
        self.ir.rollback(start);
        self.slots = slots;
        self.link_call = Some(id);
        self.close_uprec()
    }

    /// Whether the recording can still end before the call of `point`
    /// ([`Self::close_before_call`]): the IR below its point is unchanged, its callee's frame
    /// is still the one at its depth, the frames below it return plainly (no generator body),
    /// and nothing that a rollback before the call would orphan is pending.
    fn call_point_valid(&self, point: &CallPoint) -> bool {
        let (start, _) = &point.point;
        let unchanged = self.ir.nins() >= *start
            && (start.0 == 0 || point.before.is_some_and(|before| {
                let now = self.ir.ins(IrRef(start.0 - 1));
                (now.o, now.t, now.op1, now.op2) == (before.o, before.t, before.op1, before.op2)
            }));
        unchanged
            && point.depth >= 2
            && self.frames.get(point.depth - 1).is_some_and(|frame| {
                (frame.value, frame.base_slot, frame.ret_pc) == point.frame
            })
            && self.frames[..point.depth - 1]
                .iter()
                .all(|frame| frame.generator.is_none() && frame.plain_return())
            && self.consumer.is_none()
            && self.deferred_gen.is_none()
            && self.elided.is_none()
            && self.run.is_none()
            && self.snap_override.is_none()
            && self.count > 0
    }

    /// Ends the recording before the call of `point` ([`CallPoint`]): the callee's frame and
    /// those above it go, the IR and the slot map are rolled back to the state before the
    /// call, and the final snapshot writes the caller frames back, resuming at the call.
    fn close_before_call(&mut self, point: CallPoint) -> RecResult<()> {
        let CallPoint { depth, call_pc, point: (start, slots), .. } = point;
        while self.frames.len() >= depth {
            let frame = self.frames.pop().ok_or(Abort("loop frame left"))?;
            self.code = frame.caller_code;
            self.live = frame.caller_live;
            self.baseslot = frame.caller_baseslot;
            self.cur_base = frame.caller_base;
            self.last = frame.caller_last;
        }
        self.ir.rollback(start);
        self.slots = slots;
        self.close_inner(call_pc, Link::Stop)
    }

    /// Whether `link` can still close the recording ([`Self::close_loop_link`]): its point was
    /// taken, the IR below it is unchanged, its callee's frame is still the one at its depth,
    /// every frame up to it returns plainly (no generator body), and no state that a
    /// rollback to the callee's `ENTER` would orphan is pending (a consumer, a deferred
    /// generator, an elided raise, a pure run, an overridden snapshot).
    fn loop_link_valid(&self, link: &LoopLink) -> bool {
        let Some((point, _)) = &link.point else { return false };
        let unchanged = self.ir.nins() >= *point
            && (point.0 == 0 || link.before.is_some_and(|before| {
                let now = self.ir.ins(IrRef(point.0 - 1));
                (now.o, now.t, now.op1, now.op2) == (before.o, before.t, before.op1, before.op2)
            }));
        unchanged
            && link.depth >= 1
            && self.frames.get(link.depth - 1).is_some_and(|frame| {
                (frame.value, frame.base_slot, frame.ret_pc) == link.frame
            })
            && self.frames[..link.depth]
                .iter()
                .all(|frame| frame.generator.is_none() && frame.plain_return())
            && self.consumer.is_none()
            && self.deferred_gen.is_none()
            && self.elided.is_none()
            && self.run.is_none()
            && self.snap_override.is_none()
    }

    /// [`Self::close_call`] for the inlined callee of `link`: the frames it entered are
    /// dropped, the IR and the slot map go back to its `ENTER`, and the trace closes with a
    /// call link into its entry trace.
    fn close_loop_link(&mut self, link: LoopLink) -> RecResult<()> {
        let (start, slots) = link.point.ok_or(Abort("loop link without its entry point"))?;
        while self.frames.len() > link.depth {
            let frame = self.frames.pop().ok_or(Abort("loop frame left"))?;
            self.code = frame.caller_code;
            self.live = frame.caller_live;
            self.baseslot = frame.caller_baseslot;
            self.cur_base = frame.caller_base;
            self.last = frame.caller_last;
        }
        self.ir.rollback(start);
        self.slots = slots;
        self.link_call = Some(link.id);
        self.close_uprec()
    }

    /// The generator call link the header at word offset `offset` of an inlined generator
    /// body ends the recording with ([`Self::close_gen_call`]): the target trace anchored
    /// there, its room and its inlined frames. Only for the body of a generator the loop
    /// frame's `SEND` resumed fresh (`Created`) whose code is the loop frame's (recursion
    /// through `yield from`); not under `X2_JIT_NORECLINK`.
    fn gen_call_target(&self, vm: &VmThread, offset: u32) -> Option<(u32, u32, u32)> {
        let [frame] = self.frames.as_slice() else {
            return None;
        };
        if self.knobs.noreclink
            || frame.generator.is_none()
            || !frame.created
            || frame.caller_code != self.code
            || decode(frame.caller_code, frame.ret_pc)?.op != Op::SEND
        {
            return None;
        }
        // SAFETY: the recording's thread has its engine registered for its life.
        let engine = unsafe { Engine::of(vm) }?;
        let id = engine.trace_at(self.code, offset)?;
        let target = engine.trace(id)?;
        let frames = target.max_frames.get();
        (frames <= 0xff).then(|| (id, target.room(), frames))
    }

    /// Ends the recording at the header `offset` of the fresh generator body the loop frame's
    /// `SEND` entered, with a generator call link into the loop trace `target` anchored there
    /// (jit.md §11 "Generator recursion"): the object is suspended there as an exit would
    /// leave it (every image slot below the header's live top stored, slots the body never
    /// wrote above its parameters `UNBOUND`; resume and yield pc the header, no send slot),
    /// then `gen_push` pushes it as the `SEND`'s `GEN` frame (its failure, no room or the
    /// recursion limit, exits at the header inside the body: the interpreter re-executes the
    /// `SEND`), and the last snapshot is the loop frame's state at the `SEND`, which the tail
    /// writes before it continues in `target` on the new frame.
    fn close_gen_call(&mut self, offset: u32, target: (u32, u32, u32)) -> RecResult<()> {
        let (id, room, frames) = target;
        let frame = self.frames.last().ok_or(Abort("loop frame left"))?;
        let g = frame.generator.ok_or(Abort("loop frame left"))?;
        let resumer =
            decode(frame.caller_code, frame.ret_pc).ok_or(Abort("undecodable instruction"))?;
        let ret = frame.caller_code.at(resumer.next).addr();
        let packed = u64::from(frame.ret_dst) | (u64::from(frames) << 24) | (u64::from(room) << 32);
        self.pc = offset;
        self.needsnap = true;
        let image_top = self.code.live_top(offset).min(self.code.framesize());
        let bound = self.code.param_base() + self.code.param_count();
        let base = self.baseslot;
        let unbound = self.kval(Value::UNBOUND)?;
        let mut stored = Vec::with_capacity(image_top);
        for slot in 0..image_top {
            let r = self.slots.get(base + slot).copied().unwrap_or_default();
            if r != IrRef::NONE_OPERAND {
                stored.push((slot, self.boxed(r)?));
            } else if slot >= bound {
                stored.push((slot, unbound));
            }
        }
        let top = u32::try_from(image_top).map_err(|_| Abort("slot out of range"))?;
        access::gen_suspend(
            self,
            g,
            offset,
            offset,
            vm::generator::NO_SEND_SLOT,
            top,
            &stored,
        )?;
        let object = self.boxed(g)?;
        let ret = access::kptr(self, ret)?;
        let packed = self.ki64(packed.cast_signed())?;
        let pushed = crate::helpers::call(
            self,
            crate::helpers::GEN_PUSH,
            &[IrRef::BASE, object, ret, packed],
        )?;
        let null = access::kptr(self, 0)?;
        self.guard(IrOp::NE, pushed, null)?;
        let frame = self.frames.pop().ok_or(Abort("loop frame left"))?;
        self.code = frame.caller_code;
        self.live = frame.caller_live;
        self.baseslot = frame.caller_baseslot;
        self.cur_base = frame.caller_base;
        self.last = frame.caller_last;
        self.slots.truncate(frame.base_slot);
        self.link = Link::GenCall(id);
        // SAFETY: the loop frame is live and has `framesize` slots.
        self.exit_slots = unsafe { frame_slots(self.frame_base, self.code.framesize()) };
        self.pc = frame.ret_pc;
        self.take_snapshot(frame.ret_pc, 0)?;
        self.needsnap = false;
        self.finish_arithmetic();
        self.pair_operations();
        if sink::ENABLED && !self.knobs.nosink {
            sink::sink(&mut self.ir);
        }
        self.plain = Some(self.ir.clone());
        Ok(())
    }

    /// Closes the loop at the header: the loop snapshot (the state after one iteration), then
    /// the loop optimisation ([`loop_::optimize`]: `LOOP`, the body ending in the `POLL`, the
    /// `PHI`s); when it fails the trace stays plain, the `POLL` after the loop snapshot exiting
    /// to the header.
    fn close(&mut self) -> RecResult<()> {
        // SAFETY: the loop frame is live and has `framesize` slots.
        self.exit_slots = unsafe { frame_slots(self.frame_base, self.code.framesize()) };
        self.pc = self.header;
        let back = self.take_snapshot(self.header, 0)?;
        self.needsnap = false;
        // Unrolling fills the first CALLG's unchanged slots from the backedge map.
        // The pre-roll may have computed wide values *after* that step. Box the
        // live ones under the original backedge snapshot, before copying the loop.
        if self.ir.chain(IrOp::CALLG) != IrRef::NONE_OPERAND
            && !self.ir.snap_entries(back).iter().any(|entry| entry.is_frame())
        {
            let mut changed = false;
            for i in 0..self.ir.snap_entries(back).len() {
                let entry = self.ir.snap_entries(back)[i];
                if self.ir.ty(entry.value()).base() == IrType::I64 {
                    let boxed = access::box_wide(self, entry.value())?;
                    self.put(entry.slot() as usize, boxed);
                    changed = true;
                }
            }
            if changed {
                self.take_snapshot(self.header, 0)?;
                self.needsnap = false;
            }
        }
        // Dead code goes before the loop optimisation copies it (LuaJIT runs `lj_opt_dce`
        // first too).
        self.finish_arithmetic_of(true);
        let mut plain = self.ir.clone();
        full(plain.emit(IrOp::POLL, IrType::NIL.guarded(), 0, 0))?;
        // SAFETY: the recording's thread is paused at the loop header; its runtime (and its
        // heap) stays at its final address for every trace compiled against it.
        let observed =
            unsafe { objects::Rt::from_thread_ref(self.st.th) }.heap().alloc_observed_addr() as u64;
        let virtual_strings = sink::ENABLED
            && !self.knobs.nosink
            && !vm::tracemalloc::is_tracing()
            && format_length::specialize(&mut self.ir, observed)?;
        // (A ref a rollback dropped may name another instruction now: watching it too only
        // gives the speculation up sooner.)
        let nins = self.ir.nins();
        let watch: Vec<IrRef> = self
            .identity_guards
            .iter()
            .copied()
            .filter(|&r| r < nins && self.ir.op(r) == IrOp::NE && self.ir.ins(r).t.is_guard())
            .collect();
        let code = self.start.code;
        let fixed = if self.prune_js_locals { code.js_local_sets() } else { None };
        match loop_::optimize_watching(&mut self.ir, &mut self.opt, &watch, fixed) {
            Ok(()) => {
                self.link = Link::Loop;
            }
            Err(LoopError::Full) => return Err(Abort("trace too long")),
            // Without a loop every guard runs in every iteration.
            Err(_) if !watch.is_empty() => return Err(Abort(VARYING_IDENTITY)),
            Err(error) => {
                if self.callg_ops.is_some() {
                    // (`--jit-dump=trace`: why the trace stays one plain iteration.)
                    eprintln!("[jit] plain loop at pc {}: {}", self.header, error.reason());
                }
                if self.start.nest {
                    return Err(Abort("loop nest does not close"));
                }
                self.loop_error = Some(error);
                if virtual_strings {
                    // The plain tail writes real objects back to the frame.
                    self.ir = plain.clone();
                } else {
                    full(self.ir.emit(IrOp::POLL, IrType::NIL.guarded(), 0, 0))?;
                }
            }
        }
        narrow::narrow(&mut self.ir);
        if self.link == Link::Loop {
            self.body_snap = self.ir.snapshot_at(self.ir.chain(IrOp::LOOP));
        }
        dce::dce(&mut self.ir);
        self.pair_operations();
        if sink::ENABLED && !self.knobs.nosink {
            sink::sink(&mut self.ir);
            if virtual_strings
                && self
                    .ir
                    .inst_refs()
                    .any(|r| self.ir.op(r) == IrOp::VSTR && !crate::ir::sunk::is_sunk(&self.ir, r))
            {
                // A loop transformation introduced a use not present in the recorded
                // iteration. Never issue a snapshot-only recipe as an executable value.
                self.ir = plain.clone();
                self.body_snap = None;
                self.link = Link::Stop;
            }
        }
        // After sinking: an exit computing a sunk fused output again reads the region's
        // inputs (`opt::bigfuse::donate`).
        if self.link == Link::Loop && !self.knobs.nosink {
            crate::opt::bigfuse::donate(&mut self.ir);
        }
        // Stores the loop body repeats move to its exits (jit-ir.md §5.10; nothing without a
        // `LOOP`).
        crate::opt::defer::defer_stores(&mut self.ir);
        self.plain = Some(plain);
        Ok(())
    }
}

/// A fresh object a loop-frame instruction left in register `slot` (a new slice copy), with
/// what it is a copy of: a consumer that is its only user may compute its own result from
/// the source directly and drop the copy ([`Recorder::fuse_previous`]).
#[derive(Clone, Debug)]
struct Fresh {
    /// The object.
    value: IrRef,
    /// The register holding it (relative to `baseslot`).
    slot: usize,
    /// The code of the frame it was made in.
    code: Gc<Code>,
    /// That frame's base in the slot map.
    baseslot: usize,
    /// That frame's inline depth (0: the loop frame).
    depth: usize,
    /// The IR length right after it was produced: a consumer fuses only when nothing was
    /// emitted since.
    end: IrRef,
    /// What it is.
    kind: FreshKind,
    /// The instructions it took, from the first: rolled back together when it is fused.
    group: Group,
}

/// What a [`Fresh`] object is: a copy of `seq[start:stop]` (or `seq[slice]`), in order or
/// reversed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FreshKind {
    /// `seq[start:stop]`.
    Slice(SliceSource),
    /// `seq[start:stop][::-1]`.
    Reversed(SliceSource),
    /// `p0 + p1 + …` of exact strs, `len` parts (2..=4).
    Concat {
        /// The parts, the first `len` of them used.
        parts: [ConcatPart; 4],
        /// How many parts there are.
        len: u8,
    },
    /// `range(…)` of immediate ints in the call window's registers `first..first + count`
    /// (read again at the group's start after a fusion, the callee's identity guarded again:
    /// the rollback drops the call's guard).
    Range {
        /// The callee register (`range`).
        callee: usize,
        /// The first argument register.
        first: usize,
        /// How many arguments (1 to 3).
        count: u8,
    },
    /// An exact unary `map` immediately followed by `sum`; the source and guards precede
    /// the removable allocation, so even overlapping call windows can be replayed.
    MapSum {
        /// The original exact sequence.
        source: IrRef,
        /// Canonical operation implemented by the whole callback.
        body: Op,
        /// The literal of a binary operation, zero otherwise.
        literal: i64,
        /// PC of the only eligible consumer.
        consumer: u32,
    },
    /// `seq[slice]` of a slice object (int or `None` start/stop, no step) in a register.
    SliceBy {
        /// The register and ref of the sequence.
        seq: (usize, IrRef),
        /// The register and ref of the slice object.
        slice: (usize, IrRef),
    },
}

/// A part of a fused string concatenation: a register read again at the group's start, or a
/// ref that is stable across the rollback (a constant, or made before the group).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConcatPart {
    /// A register of the loop frame.
    Reg(usize),
    /// A ref made before the group (or a constant).
    Ref(IrRef),
}

/// The operands of a slice copy `seq[start:stop]`: registers (read again at the group's
/// start after a fusion) and their refs when it was made (to compare bounds).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SliceSource {
    /// The register and ref of the sequence.
    pub seq: (usize, IrRef),
    /// The start part (an int or `None`): its register, if not a literal, and its ref.
    pub start: (Option<usize>, IrRef),
    /// The stop part (an int or `None`): its register, if not a literal, and its ref.
    pub stop: (Option<usize>, IrRef),
}

/// The start of a run of loop-frame instructions recorded as one: its first IR ref, the slot
/// map before it and its pc (where the run's exits resume).
#[derive(Clone, Debug)]
struct Group {
    start: IrRef,
    slots: Vec<IrRef>,
    pc: u32,
}

/// Instructions [`Recorder::js_elidable`] follows through a `catch` clause before giving up.
const JS_CLAUSE_SCAN: usize = 64;

/// What [`Recorder::js_elidable`] knows a register of the clause to hold.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Held {
    /// The elided exception.
    Thrown,
    /// This value: a constant, a global as it resolves now, or an `instanceof` outcome.
    Value(Value),
}

impl Held {
    /// What `held` records for register `slot`.
    fn at(held: &[(usize, Self)], slot: usize) -> Option<Self> {
        held.iter()
            .find(|&&(reg, _)| reg == slot)
            .map(|&(_, what)| what)
    }
}

/// An elided raise ([`Recorder::elided`]): the snapshot of the state before it and its
/// handler's registers.
#[derive(Clone, Debug)]
struct Elided {
    /// The snapshot every exit until `EXC_LEAVE` takes: the raising instruction (or the
    /// construction of its exception just before) with the state before it, in its frame.
    snap: SnapParts,
    /// The handler's `exc_dst`.
    exc_dst: usize,
    /// The register `EXC_ENTER` saves the previous handled exception in.
    saved: usize,
    /// A clause `except E as name:` that only reads `name.args` ([`Recorder::args_elidable`]):
    /// the exception object is kept (without traceback, context or unwinding), and `exc_dst`
    /// holds it.
    bound: Option<Bound>,
    /// The handler's address in the execution copy (what `Recorder::observing_handlers`
    /// notes).
    handler: usize,
    /// For a JavaScript `catch` clause ([`Recorder::js_elidable`]): the exception the
    /// interpreter raised under the recording, which the clause's registers are compared
    /// with.
    thrown: Option<Value>,
}

/// The handler of an elided raise whose exception is kept for its `args`
/// ([`Recorder::args_elidable`]).
#[derive(Clone, Debug)]
struct Bound {
    /// The local the clause binds the exception to.
    local: usize,
    /// The word offsets of the clause's instructions that read the exception or its `args`
    /// (the binding `MOVE`, `LOAD_ATTR … args`, `GET_ITEM_K` of the args).
    admitted: Vec<u32>,
}

impl Elided {
    /// Whether `insn`, run in the handler of the elided raise, leaves the exception and the
    /// saved handled exception unobserved: what [`Recorder::elidable`] (or
    /// [`Recorder::args_elidable`]) admits on the path it checked, wherever control goes (a
    /// later `except` clause, a forward jump).
    fn unobserving(&self, insn: &Insn) -> bool {
        let local = self.bound.as_ref().map(|bound| bound.local);
        if self
            .bound
            .as_ref()
            .is_some_and(|bound| bound.admitted.contains(&insn.pc))
        {
            return true;
        }
        let reads = |slot: usize| slot == self.exc_dst || slot == self.saved || Some(slot) == local;
        match insn.op {
            Op::EXC_ENTER => insn.d as usize == self.exc_dst,
            Op::EXC_MATCH => insn.b == self.exc_dst && !reads(insn.c),
            Op::EXC_LEAVE => insn.a == self.saved,
            Op::BR_FALSE | Op::BR_TRUE => !reads(insn.a),
            Op::JMP => insn.target() > insn.pc,
            Op::NOP | Op::LOAD_GLOBAL | Op::LOAD_CONST | Op::LOAD_SMALLINT | Op::LOAD_NONE => true,
            Op::MOVE => !reads(insn.d as usize),
            _ => is_arith_byte(insn.op as u8) && !reads(insn.b) && !reads(insn.c),
        }
    }
}

/// A pure run ([`Recorder::begin_run`]): its first IR ref and the snapshot at its start.
#[derive(Clone, Debug)]
struct Run {
    /// The first IR ref recorded in it.
    start: IrRef,
    /// The state before its first instruction.
    snap: SnapParts,
}

/// Whether the instruction at word offset `next` of `code`, right after an `EXC_LEAVE`, ends
/// the handler with the exception done: the `JMP` past the `try` statement that closes an
/// `except` clause, not the `RERAISE` of a `finally` or a cleanup.
fn leaves_handler(code: Gc<Code>, next: u32) -> bool {
    decode(code, next).is_some_and(|insn| insn.op == Op::JMP)
}

/// Whether the instructions at word offset `next` of `code`, right after the `EXC_LEAVE` of
/// an `except E as name:` clause, are the clause's cleanup of `name` (register `local`:
/// `LOAD_NONE`, `DELETE_LOCAL`) and then leave the handler ([`leaves_handler`]).
fn leaves_bound_handler(code: Gc<Code>, next: u32, local: usize) -> bool {
    let Some(clear) = decode(code, next).filter(|insn| insn.op == Op::LOAD_NONE && insn.a == local)
    else {
        return false;
    };
    let Some(delete) =
        decode(code, clear.next).filter(|insn| insn.op == Op::DELETE_LOCAL && insn.a == local)
    else {
        return false;
    };
    leaves_handler(code, delete.next)
}

/// A snapshot without the flags of the guard that takes it ([`Recorder::snapshot_parts`]).
#[derive(Clone, Debug)]
struct SnapParts {
    /// Its word offset in the innermost frame.
    pc: u32,
    /// Its extent relative to the loop BASE.
    top: u16,
    /// Its inline depth.
    depth: u8,
    /// The flags its layout needs (`SNAP_GEN_RUNNING`, ADR 0117), whatever guard takes it.
    layout: u8,
    /// Its entries.
    entries: Vec<SnapEntry>,
}

/// An exception instance a `CALL` constructed natively ([`Recorder::constructed_exception`]):
/// only its result register holds it, so a `RAISE` of that register right after may drop the
/// construction with the raise.
#[derive(Clone, Debug)]
struct NewException {
    /// The instance.
    value: IrRef,
    /// The slot-map index of the register holding it.
    slot: usize,
    /// The first IR ref of the construction (after the class's guards).
    mark: IrRef,
    /// The IR length right after it.
    end: IrRef,
    /// The `CALL`'s word offset.
    pc: u32,
    /// The word offset after the `CALL`.
    next: u32,
    /// [`Recorder::count`] at the `CALL`.
    count: u32,
    /// The slot map before the `CALL`.
    slots: Vec<IrRef>,
}

/// The abort reason for IR that fails validation, naming the rule (`invalid IR: <rule>`); one
/// string per distinct rule message, kept for the thread's life.
fn invalid_ir(error: &verify::VerifyError) -> &'static str {
    thread_local! {
        static REASONS: RefCell<std::collections::HashSet<&'static str>> =
            RefCell::new(std::collections::HashSet::new());
    }
    let text = format!("invalid IR: {}", error.message);
    REASONS.with_borrow_mut(|reasons| {
        if let Some(&reason) = reasons.get(text.as_str()) {
            return reason;
        }
        let reason: &'static str = Box::leak(text.into_boxed_str());
        reasons.insert(reason);
        reason
    })
}

/// The `Value` bits of the `count` slots of the frame at `base`.
///
/// # Safety
/// The frame at `base` is live and has at least `count` slots.
unsafe fn frame_slots(base: *mut Value, count: usize) -> Vec<u64> {
    (0..count)
        // SAFETY: caller contract.
        .map(|slot| unsafe { (*base.add(slot)).to_bits() })
        .collect()
}

/// The `FrameInfo` flags of the `GEN` frame that the consuming instruction at word offset
/// `pc` of `code` (a `SEND`, a `next(g)` `CALL`, a `g.__next__()`/`g.send(x)` or JS
/// `g.next()` `CALL_METHOD`, an `ITER_NEXT`, or an asyncio task step's `CALL_EX`, after a
/// `WIDE` prefix or not) pushes when it resumes a generator
/// (`vm::generator::resume_from_send`, `resume_from_call`, `resume_js_next`,
/// `resume_from_iter`, `resume_for_task`); `js_next` is the protocol the callee selected for
/// a method call ([`InlineFrame::js_next`]).
fn consumer_flags(code: Gc<Code>, pc: u32, js_next: bool) -> u16 {
    let canon = code.canon();
    let prefix = canon.get(pc as usize).map_or(0, |word| word.prefix_words());
    let op = canon.get(pc as usize + prefix).and_then(|word| word.op());
    let wide = match prefix {
        0 => 0,
        1 => vm::generator::INFO_ITER_WIDE,
        _ => vm::generator::INFO_ITER_WIDE32,
    };
    match op {
        Some(Op::SEND) => 0,
        Some(Op::CALL_METHOD) if js_next => {
            vm::generator::INFO_JS_NEXT | vm::generator::INFO_CALL_RESUMER | wide
        }
        Some(Op::CALL | Op::CALL_METHOD) => vm::generator::INFO_CALL_RESUMER | wide,
        Some(Op::CALL_EX) => vm::generator::INFO_TASK_RESUMER | wide,
        _ => vm::generator::INFO_ITER_RESUMER | wide,
    }
}

/// Fixed-slot row at a running instruction or a suspended caller's call word. Its
/// input bits govern restoration; its collector bits govern the physical slot's
/// survival during execution. An unknown PC retains the conservative policy.
fn js_local_row(prune: bool, code: &Code, pc: u32) -> Option<(&LiveSets, usize)> {
    if !prune {
        return None;
    }
    let sets = code.js_local_sets()?;
    if pc as usize >= code.canon().len() {
        return None;
    }
    Some((sets, sets.row_containing(pc)?))
}

/// The live sets of `code` (a code the recording enters), shared with the code's own cache.
///
/// # Errors
/// [`NO_LIVE_SETS`] when the analysis refuses the code.
fn live_of(code: Gc<Code>) -> RecResult<std::sync::Arc<LiveSets>> {
    code.shared_live_sets().ok_or(Abort(NO_LIVE_SETS))
}

/// Distance to the bound of a taken relational latch on two immediate integers. This is a shaping hint,
/// not a proof of trip count: a changing bound or non-unit step still records every
/// comparison and the normal per-header unroll limit still applies.
pub(crate) fn counted_latch_distance(code: Gc<Code>, insn: &Insn, header: u32, slot: impl Fn(usize) -> Value) -> Option<usize> {
    use compiler::opflags::*;
    if insn.target() != header {
        return None;
    }
    let flags = insn.c as u32;
    let constant = match insn.op {
        Op::JS_BR_CMP if matches!((flags & JS_BR_CMP_MAX) >> 1,
            JS_BR_CMP_LT | JS_BR_CMP_LE | JS_BR_CMP_GT | JS_BR_CMP_GE) => flags & JS_BR_CMP_CONST != 0,
        Op::BR_CMP_VV | Op::BR_CMP_VK if matches!(abi::CmpFlags::from_u8(insn.c as u8)?.op(),
            abi::CmpOp::Lt | abi::CmpOp::Le | abi::CmpOp::Gt | abi::CmpOp::Ge) => insn.op == Op::BR_CMP_VK,
        _ => return None,
    };
    let a = slot(insn.a);
    let b = if constant { *code.consts().get(insn.b)? } else { slot(insn.b) };
    (a.is_int() && b.is_int()).then(|| a.as_int().abs_diff(b.as_int()) as usize)
}

/// Decodes the instruction at word offset `offset` of `code` from its canonical words.
pub(crate) fn decode(code: Gc<Code>, offset: u32) -> Option<Insn> {
    let canon = code.canon();
    let at = offset as usize;
    let (core, wide, prefix) = Wide::split(canon.get(at..)?)?;
    let op = core.op()?;
    let info = op.info();
    let (a, b, c, d, d_role) = match (info.operands, wide) {
        (Operands::Abc { .. }, Some(w)) => (w.a(), w.b(), w.c(), 0, Role::Unused),
        (Operands::Abc { .. }, None) => (core.a(), core.b(), core.c(), 0, Role::Unused),
        (Operands::Ad { d, .. }, Some(w)) => (w.a(), 0, 0, w.d() as u32, d),
        (Operands::Ad { d, .. }, None) => (core.a(), 0, 0, core.d() as u32, d),
    };
    let mut sd = if d_role.is_signed() {
        match wide {
            Some(w) => w.sd() as i64,
            None => core.sd() as i64,
        }
    } else {
        0
    };
    let x_words = op.x_words();
    let x = if x_words > 0 {
        let word = *canon.get(at + prefix + 1)?;
        if info.x == Some(Role::Jump) {
            sd = word.x_displacement() as i64;
        }
        word.bits()
    } else {
        0
    };
    // SAFETY: `offset` is an instruction start of `code`'s execution copy.
    let byte = unsafe { (*core_word(code.at(offset))).op_byte() };
    let form = Op::from_u8(byte).unwrap_or(op);
    Some(Insn {
        op,
        form,
        a,
        b,
        c,
        d,
        sd,
        x,
        pc: offset,
        next: offset + (prefix + 1 + x_words) as u32,
    })
}

/// The recorder registered as the engine's [`TraceCompiler`]: one recording at a time, the
/// finished traces handed to the [`Backend`].
#[derive(Default)]
pub struct TraceRecorder {
    /// The recording in progress.
    active: RefCell<Option<Box<Recorder>>>,
    /// Recordings started (trace numbers count from 1).
    traces: Cell<u32>,
    /// Optimiser and assembler, once registered.
    backend: OnceCell<Box<dyn Backend>>,
    /// Finished traces nothing installed (no backend), for inspection.
    finished: RefCell<Vec<Finished>>,
    /// Aborts so far: the anchor's word offset and the reason.
    aborts: RefCell<Vec<(u32, &'static str)>>,
    /// The active recording's roots ([`Recorder`]'s `roots`), reported to the collector:
    /// readable while the recording itself is mutably borrowed, so a collection inside
    /// `before`/`after` keeps them alive. Borrowed only briefly, never across an allocation.
    live_roots: RefCell<Option<Rc<RefCell<Vec<Value>>>>>,
    /// Instruction addresses whose native trace body refused at run time, for every
    /// recording ([`Recorder`]'s `refused_natives`).
    refused_natives: Rc<RefCell<HashSet<usize>>>,
    /// Handlers that observed an exception a recording had elided, for every recording
    /// ([`Recorder`]'s `observing_handlers`).
    observing_handlers: Rc<RefCell<HashSet<usize>>>,
}

impl core::fmt::Debug for TraceRecorder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TraceRecorder")
            .field("traces", &self.traces.get())
            .field("recording", &self.active.borrow().is_some())
            .finish_non_exhaustive()
    }
}

impl TraceRecorder {
    /// Registers the optimiser and assembler; the one already registered keeps its place.
    ///
    /// # Errors
    /// The backend given, when one is registered already.
    pub fn set_backend(&self, backend: Box<dyn Backend>) -> Result<(), Box<dyn Backend>> {
        self.backend.set(backend)
    }

    /// True while a recording is active.
    pub fn recording(&self) -> bool {
        self.active
            .try_borrow()
            .map_or(true, |active| active.is_some())
    }

    /// Whether aborting can acquire the recorder's mutable state.
    pub(crate) fn can_abort(&self) -> bool {
        self.active.try_borrow_mut().is_ok()
            && self.live_roots.try_borrow_mut().is_ok()
            && self.aborts.try_borrow_mut().is_ok()
    }

    /// The finished traces no backend installed, emptied.
    pub fn take_finished(&self) -> Vec<Finished> {
        core::mem::take(&mut *self.finished.borrow_mut())
    }

    /// The aborts so far: the anchor's word offset and the reason.
    pub fn aborts(&self) -> Vec<(u32, &'static str)> {
        self.aborts.borrow().clone()
    }

    /// Ends the recording: restores the dispatch state, then installs the trace or reports
    /// the abort to the engine.
    ///
    /// # Safety
    /// `th` is the recording's thread, running a handler of the recording dispatch state.
    unsafe fn stop(&self, th: *mut Thread, end: End) {
        let Some(recorder) = self.active.borrow_mut().take() else {
            return;
        };
        // SAFETY: caller contract.
        let vm = unsafe { VmThread::from_thread(th) };
        vm.jit_recording_changed();
        // SAFETY: the engine owns this recorder and outlives the call.
        let Some(engine) = (unsafe { Engine::of(vm) }) else {
            return;
        };
        let start = recorder.start;
        let reason = match end {
            End::Closed => match self.complete(engine, *recorder) {
                Ok(()) => {
                    *self.live_roots.borrow_mut() = None;
                    return;
                }
                Err(reason) => reason,
            },
            End::Abort(reason) => reason,
        };
        *self.live_roots.borrow_mut() = None;
        if reason == crate::introspect::inline_ir::CAPTURED {
            engine.abort(&start, reason);
            return;
        }
        if engine.options().dump() & JIT_DUMP_TRACE != 0 {
            let code = Gc::<Str>::downcast(start.code.qualname());
            eprintln!("[jit] recording failed [{} pc {}]: {}", code.map_or_else(|| "?".into(), |s| s.to_string()), start.anchor, reason.0);
        }
        self.aborts.borrow_mut().push((start.anchor, reason.0));
        engine.abort(&start, reason);
    }

    /// A closed recording: verify, dump, then install through the backend or keep it.
    fn complete(&self, engine: &Engine, recorder: Recorder) -> Result<(), Abort> {
        // A trace that mostly steps the interpreter (`CALLG`) costs more than it saves.
        let most = recorder.knobs.callgmax.unwrap_or(CALLG_MAX_PERCENT);
        let verify = recorder.knobs.verify;
        // A `CALLG` step costs several interpreted instructions (a nested stepping run and its
        // boundary checks): it weighs `CALLG_WEIGHT` in the share.
        // A side or stitch trace replaces an exit's interpreted path, which runs the same steps
        // anyway: it is refused only when it is nothing but steps.
        let callgs = u64::from(recorder.callgs) * CALLG_WEIGHT;
        let others = u64::from(recorder.count.saturating_sub(recorder.callgs));
        let refused = if recorder.count == 0 {
            // A bare link (a side trace at a `RETURN` linking into its caller's trace) runs
            // no step at all.
            false
        } else if recorder.side || recorder.stitch {
            others == 0
        } else {
            most < 100 && callgs * 100 > (others + callgs) * most
        };
        if refused {
            if engine.options().dump() & JIT_DUMP_TRACE != 0 {
                let mut ops = recorder.callg_ops.clone().unwrap_or_default();
                ops.sort_unstable();
                eprintln!(
                    "[jit] mostly fallback: {} of {} instructions: {}",
                    recorder.callgs,
                    recorder.count,
                    ops.join(" ")
                );
            }
            return Err(Abort("mostly fallback"));
        }
        let Recorder {
            ir,
            start,
            prune_js_locals,
            roots,
            entry_slots,
            exit_slots,
            plain,
            loop_error,
            max_top,
            max_frames,
            body_snap,
            link,
            unrolled_inners,
            ..
        } = recorder;
        if verify && let Err(error) = verify::verify(&ir, Some(crate::helpers::table())) {
            if engine.options().dump() & JIT_DUMP_IR != 0 {
                eprint!("[jit] invalid IR: {error}\n{}", dump::dump(&ir));
            }
            return Err(Abort(invalid_ir(&error)));
        }
        let plain = plain.ok_or(Abort("loop not closed"))?;
        if prune_js_locals && let Some(sets) = start.code.js_local_sets() {
            let returning = matches!(link, Link::DownRec { .. } | Link::DownExit { .. });
            let words = start.code.canon().len();
            js_locals::check(&ir, sets, words, returning)?;
            // The backend may install the plain iteration if it cannot allocate PHIs.
            if link == Link::Loop {
                js_locals::check(&plain, sets, words, false)?;
            }
        }
        let roots = roots.borrow().clone();
        let trace = Finished {
            ir,
            start,
            roots,
            entry_slots,
            exit_slots,
            plain,
            loop_error,
            max_top,
            max_frames,
            body_snap,
            link,
            unrolled_inners,
        };
        if let Some(backend) = self.backend.get() {
            let code = trace.start.code;
            let began = std::time::Instant::now();
            let installed = backend.install(engine, trace).map(drop);
            if installed == Err(crate::introspect::inline_ir::CAPTURED) {
                return installed;
            }
            let nanos = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
            engine.tally(code, |counters| {
                counters.compile_nanos = counters.compile_nanos.saturating_add(nanos);
                counters.installed += u64::from(installed.is_ok());
            });
            installed
        } else {
            if engine.options().dump() & JIT_DUMP_IR != 0 {
                let text = dump::dump(&trace.ir);
                crate::listing::write_stdout(&format!("[jit] ir\n{text}"));
            }
            self.finished.borrow_mut().push(trace);
            Err(Abort("no backend"))
        }
    }
}

impl RecordSink for TraceRecorder {
    unsafe fn before(&self, st: &St) -> bool {
        // A nested activation inside the recorder's own `before`/`after` (busy: borrowed)
        // records nothing.
        let Ok(mut active) = self.active.try_borrow_mut() else {
            return false;
        };
        let step = match active.as_deref_mut() {
            // SAFETY: caller contract.
            Some(recorder) => unsafe { recorder.before(st) },
            None => return false,
        };
        drop(active);
        match step {
            Step::Record => true,
            Step::Skip => false,
            Step::Stop(end) => {
                // SAFETY: caller contract.
                unsafe { self.stop(st.th, end) };
                false
            }
        }
    }

    unsafe fn after(&self, st: &St, ctl: Ctl) {
        let Ok(mut active) = self.active.try_borrow_mut() else {
            return;
        };
        let step = match active.as_deref_mut() {
            // SAFETY: caller contract.
            Some(recorder) => unsafe { recorder.after(st, ctl) },
            None => return,
        };
        drop(active);
        if let Step::Stop(end) = step {
            // SAFETY: caller contract.
            unsafe { self.stop(st.th, end) };
        }
    }

    fn follows_nested(&self) -> bool {
        // An inlined consumer's call (`consume.rs`) runs its generator in a nested activation,
        // whose instructions are the body being recorded.
        self.active.try_borrow().is_ok_and(|active| {
            active.as_deref().is_some_and(|recorder| {
                recorder
                    .consumer
                    .as_ref()
                    .is_some_and(|consumer| !consumer.entered())
            })
        })
    }
}

impl TraceCompiler for TraceRecorder {
    fn start(&self, engine: &Engine, vm: &mut VmThread, start: &TraceStart) -> Result<(), Abort> {
        if self.recording() {
            return Ok(());
        }
        let id = self.traces.get() + 1;
        self.traces.set(id);
        let options = engine.options();
        let describe = options.dump() & JIT_DUMP_TRACE != 0;
        let mut recorder = Recorder::new(id, vm, start, options.knobs(), options.opt(), describe)?;
        recorder.refused_natives = Rc::clone(&self.refused_natives);
        recorder.observing_handlers = Rc::clone(&self.observing_handlers);
        *self.live_roots.borrow_mut() = Some(Rc::clone(&recorder.roots));
        *self.active.borrow_mut() = Some(Box::new(recorder));
        vm.jit_recording_changed();
        Ok(())
    }

    fn record_sink(&self) -> Option<&dyn RecordSink> {
        // Mutably borrowed means a recording is active (`before`/`after` are running): asked
        // from a nested activation, never a panic.
        let active = self
            .active
            .try_borrow()
            .map_or(true, |active| active.is_some());
        active.then_some(self as &dyn RecordSink)
    }

    fn abort(&self, engine: &Engine, vm: &mut VmThread, reason: Abort) {
        let stopped = self.active.borrow_mut().take();
        if let Some(recorder) = stopped {
            *self.live_roots.borrow_mut() = None;
            self.aborts
                .borrow_mut()
                .push((recorder.start.anchor, reason.0));
            vm.jit_recording_changed();
            engine.abort(&recorder.start, reason);
        }
    }

    fn report_roots(&self, roots: &mut Roots<'_>) {
        // Not through `active`: a collection can run inside `before`/`after`, which hold it
        // mutably borrowed (x86-64 `--jit-stress` panicked here).
        if let Ok(live) = self.live_roots.try_borrow()
            && let Some(live) = live.as_ref()
            && let Ok(values) = live.try_borrow()
        {
            roots.values(&values);
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use core::fmt::Write as _;

    use super::{Link, Op, return_link};

    #[test]
    fn return_link_uses_anchorless_caller_words() {
        let mut interpreter = vm::Interpreter::new(vm::VmConfig::default())
            .unwrap_or_else(|err| panic!("start-up: {err}"));
        let vm = interpreter.main_context_mut();
        let mut source = String::from("def caller():\n    yield from ()\n");
        for slot in 0..=256 {
            writeln!(source, "    s{slot} = {slot}").expect("write to String");
        }
        source.push_str("    yield s256\n");
        let unit = vm::source::compile(
            vm,
            source.as_bytes(),
            "<return-link>",
            &compiler::Options::default(),
        )
        .expect("compile caller");
        let code = vm.load_code(&unit.children[0]).expect("load caller");
        let pc = |op| {
            let offset = code
                .canon()
                .iter()
                .position(|ins| ins.op() == Some(op))
                .unwrap_or_else(|| panic!("caller has no {op:?}"));
            u32::try_from(offset).expect("caller word offset")
        };
        let k = 12;
        for op in [Op::YIELD, Op::SEND, Op::WIDE] {
            assert_eq!(
                return_link(code, pc(op), k, None),
                Some(Link::DownExit { k, code })
            );
        }
        let resume = pc(Op::RETURN_NONE);
        assert_eq!(return_link(code, resume, k, None), None);
        for target in [0, 42] {
            assert_eq!(
                return_link(code, resume, k, Some(target)),
                Some(Link::DownRec { k, target })
            );
        }
    }
}
