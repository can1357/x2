//! The JIT engine of one thread (LuaJIT `lj_trace.c`).
//!
//! It owns the trace table, the anchor side table, the penalty and blacklist state of trace
//! starts, machine-code memory, entering traces and servicing their exits, flushing, and the
//! `--jit*` options.
//!
//! **Lifecycle.** A hot-counter trip ([`JitEngine::loop_trip`], [`JitEngine::entry_trip`]) of
//! an anchor without a trace,
//! not blacklisted, while the engine is not inhibited by tracing, hands a [`TraceStart`] to
//! the registered [`TraceCompiler`] (the recorder; without one, trips only count). A native
//! call back into the interpreter while recording suspends the recording until it returns.
//! The compiler installs the trace it built ([`Engine::install_trace`]) or returns an
//! [`Abort`], which the engine turns into a penalty or a blacklist entry ([`Engine::abort`],
//! [`crate::trace::Penalties`]).
//!
//! **Side traces.** An exit that keeps firing (`hotexit`) and resumes the interpreter at a
//! non-anchor instruction starts a side recording there ([`TraceStart::parent`]); the side
//! trace runs until the first anchor it reaches and leaves through its last snapshot there, so
//! the interpreter enters the linked trace. [`Engine::install_side_trace`] patches the
//! parent's exit to jump into it.
//!
//! **Install** patches the anchor byte first (refusals leave nothing behind), reserves the
//! area's free space, lets the assembler write the trace, commits it, and records the trace
//! and its anchor with the saved byte. A full area flushes every trace and retries once.
//!
//! **Enter** ([`JitEngine::enter`]) looks the anchor up, declines while inhibited, while a
//! flush is pending, on the `--jit-stress` coin, or when the value stack or recursion limit
//! has no room for the trace's deepest snapshot; otherwise it runs `x2_jit_enter`. Exits come
//! back through [`crate::exit::x2_jit_exit`] to [`Engine::exit`]. Exit number
//! `snapshots.len()` of every trace is its *step exit*: after a `CALLG` whose
//! `x2_jit_step` left the driver, the trace leaves with the step's word in `x0`/`rax`, which
//! the engine returns unchanged (nothing to restore or publish).
//!
//! **Exits back to the anchor** (an entry guard failing, or a guard of the loop's first
//! instruction) would re-enter the same trace at once and fail again forever: the engine
//! remembers the anchor (`decline_once`) and the next entry attempt there runs the anchored
//! instruction in the interpreter instead (LuaJIT exits to `startins`, never to `JLOOP`). When
//! such an exit has fired `hotexit` times, the trace is retired: its anchor is unpatched and
//! penalised like an aborted start (re-recorded later, blacklisted after repeated failures).
//!
//! **Retraining.** A root loop whose guard shows that the program changed its ways for good
//! (a `dict.get` recorded missing now hits, a speculated divisor varies, an accumulator the
//! loop carries changed type) is retired once per anchor and recorded again at its next
//! arrival (`Engine::retrain`), instead of growing a side trace every pass runs through.
//!
//! **Flush** unpatches every anchor and forgets every trace and penalty; the machine code is
//! freed at once, or, while a trace is on the native stack (it called back into Python), when
//! the outermost entry returns: until then no trace is entered or installed.
//!
//! **Blacklisting** keys anchors by their execution-copy address (as LuaJIT keys penalties by
//! bytecode address); a code object allocated at a freed one's address can inherit its
//! blacklisting, which costs speed, never correctness.
//!
//! The engine keeps its state behind `Cell`/`RefCell` and never holds a borrow across a call
//! that can run Python or enter a trace (`vm::jit_api` module docs).

use core::any::Any;
use core::cell::{Cell, OnceCell, RefCell};
use core::hash::{BuildHasherDefault, Hasher};
use core::hint::cold_path;
use core::ptr::NonNull;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use abi::{
    CALLER_BASE_SLOT, CallerBase, FUNC_SLOT, FrameInfo, FrameKind, FrameRet, GcHeader, Handler,
    INFO_SLOT, Ins, Op, RET_SLOT, Thread, Value,
};
use gc::{CollectionKind, Liveness, Roots};
use objects::string::Str;
use objects::{Exc, Gc};
use vm::code::{Code, JitPolicy};
use vm::frame::kbase_of;
use vm::function::Function;
use vm::jit_api::{
    AnchorKind, BaselineEntry, CallbackLoopCoverage, CodeCounters, EXIT_CONTINUE, EXIT_RAISE, EntrySlot,
    JitEngine, NOT_ENTERED, PatchError, RESTART, RecordSink, patch_anchor, patch_baseline_anchor,
    unpatch_anchor,
};
use vm::state::{JIT_DUMP_ASM, JIT_DUMP_BC, JIT_DUMP_TRACE};
use vm::{VmConfig, VmThread};

use crate::entry::x2_jit_enter;
use crate::exit::{ExitState, restore};
use crate::introspect::events::Event;
use crate::mcode::{McodeArea, McodeError, Reservation};
use crate::opt::OptFlags;
use crate::trace::{
    Abort, ExitKind, Generation, ParentExit, Penalties, Penalty, Placed, Trace, TraceSpec,
};

/// LuaJIT's default `hotexit`: exits taken before an exit is hot (a side-trace candidate).
pub const DEFAULT_HOTEXIT: u32 = 10;

/// The `ExitState::gpr` index of the result register (`x0` / `rax`) at a trace's step exit.
const STEP_RESULT_INDEX: usize = 0;

/// The abort an assembler returns when the trace does not fit the free space: the engine
/// flushes every trace and retries once.
pub const MCODE_FULL: Abort = Abort("machine-code area full");

/// The engine's options, initially from [`VmConfig`] and the environment.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Options {
    /// `--jit-stress`: entries are refused on a seeded coin, every exit is hot at once.
    pub stress: bool,
    /// The seed of the engine's random numbers (penalty bits, the stress coin).
    pub seed: u64,
    dump: Cell<u8>,
    retain: Cell<u8>,
    hotexit: Cell<u32>,
    maxmcode: Cell<usize>,
    knobs: Cell<Knobs>,
    opt: Cell<OptFlags>,
}

impl Options {
    /// The options `config` asks for, with the environment's [`Knobs`].
    pub fn new(config: &VmConfig) -> Self {
        let knobs = Knobs::from_env();
        Self {
            stress: config.jit_stress,
            dump: Cell::new(config.jit_dump),
            retain: Cell::new(0),
            hotexit: Cell::new(if config.jit_stress { 1 } else { DEFAULT_HOTEXIT }),
            maxmcode: Cell::new(config.jit_maxmcode),
            seed: knobs.stress_seed.unwrap_or(config.deopt_seed),
            knobs: Cell::new(knobs),
            opt: Cell::new(OptFlags::ALL),
        }
    }

    /// The `--jit-dump` print bits.
    pub fn dump(&self) -> u8 {
        self.dump.get()
    }

    /// Replaces the `--jit-dump` print bits.
    pub fn set_dump(&self, bits: u8) {
        self.dump.set(bits);
    }

    /// Bits selecting the IR and listings kept for newly installed traces.
    pub fn retain(&self) -> u8 {
        self.retain.get()
    }

    /// Replaces the IR and listing retention bits.
    pub fn set_retain(&self, bits: u8) {
        self.retain.set(bits);
    }

    /// The current triage switches.
    pub fn knobs(&self) -> Knobs {
        self.knobs.get()
    }

    /// Replaces the triage switches.
    pub fn set_knobs(&self, knobs: Knobs) {
        self.knobs.set(knobs);
    }

    /// The optimiser passes enabled for the next recording.
    pub fn opt(&self) -> OptFlags {
        self.opt.get()
    }

    /// Replaces the optimiser passes enabled for the next recording.
    pub fn set_opt(&self, flags: OptFlags) {
        self.opt.set(flags);
    }

    /// Exits taken before an exit is hot.
    pub fn hotexit(&self) -> u32 {
        self.hotexit.get()
    }

    /// Sets the hot-exit threshold.
    pub fn set_hotexit(&self, threshold: u32) {
        self.hotexit.set(threshold);
    }

    /// Bytes of machine code a newly reserved area may hold.
    pub fn maxmcode(&self) -> usize {
        self.maxmcode.get()
    }

    /// Sets the machine-code limit for the next area; flush to replace the current area.
    pub fn set_maxmcode(&self, bytes: usize) {
        self.maxmcode.set(bytes);
    }
}

/// Triage switches that turn pieces of the JIT off, read once from the environment when the
/// engine starts (set to anything but empty or `0`; `X2_JIT_VEC` defaults on and turns off on `0`
/// or empty).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Knobs {
    /// `X2_JIT_NOSIDE`: no side traces.
    pub noside: bool,
    /// `X2_JIT_NOENTRY`: no function-entry traces.
    pub noentry: bool,
    /// `X2_JIT_NOFAST`: no fast exit blocks (every exit goes through the handler).
    pub nofast: bool,
    /// `X2_JIT_NOFRAMESIDE`: no side traces from exits with inlined frames.
    pub noframeside: bool,
    /// `X2_JIT_NOSUNKSIDE`: no side traces from exits with sunk objects.
    pub nosunkside: bool,
    /// `X2_JIT_NONEST`: a short loop's first trip is not handed to the loop around it.
    pub nonest: bool,
    /// `X2_JIT_NOINLINE`: the recorder inlines no calls.
    pub noinline: bool,
    /// `X2_JIT_NOSINK`: no allocation sinking.
    pub nosink: bool,
    /// `X2_JIT_NOPAIR`: square roots and divisions are not packed in pairs.
    pub nopair: bool,
    /// `X2_JIT_VEC`: AArch64 NEON / x86-64 SSE2 loop and bounded SLP vectorization
    /// (default on; set `X2_JIT_VEC=0` or `-vec` to disable).
    pub vec: bool,
    /// `X2_JIT_NOELIDE`: the recorder elides no raises (exceptions caught in the trace).
    pub noelide: bool,
    /// `X2_JIT_NOSTITCH`: no stitch points are armed (stitch-ended traces still end there).
    pub nostitch: bool,
    /// `X2_JIT_NODIRECT`: fast entries call the trampoline instead of the direct entry.
    pub nodirect: bool,
    /// `X2_JIT_NORECLINK`: no trace-to-trace call or return links, no return continuations
    /// (docs/contracts/jit.md §14.1).
    pub noreclink: bool,
    /// `X2_JIT_NODEPS`: recordings guard every version instead of depending on objects
    /// (`crate::deps`).
    pub nodeps: bool,
    /// `X2_JIT_TRACEMAX=N`: no trace (root or side) is installed after the first `N`.
    pub tracemax: Option<u64>,
    /// `X2_JIT_SKIPTRACE=N`: the `N`th install (counted like `X2_JIT_TRACEMAX`) is refused,
    /// every other one goes ahead (bisection of a trace whose presence matters).
    pub skiptrace: Option<u64>,
    /// `X2_JIT_SIDEMAX=N`: no side trace is installed after the first `N`.
    pub sidemax: Option<u64>,
    /// `X2_JIT_FASTMAX=N`: traces with an id above `N` get no fast exit blocks (bisection).
    pub fastmax: Option<u64>,
    /// `X2_JIT_IR_PICOS=N`: the interpreter's estimated cost per recorded IR instruction
    /// instead of [`IR_PICOS`].
    pub ir_picos: Option<u64>,
    /// `X2_JIT_CALLGMAX=P`: the recorder's quality gate, the largest share (percent) of a
    /// trace's recorded instructions that may run as `CALLG` steps (the recorder's default
    /// when unset).
    pub callgmax: Option<u64>,
    /// `X2_JIT_SHORT_NANOS=N`: the short-run limit (modelled nanoseconds) instead of
    /// [`SHORT_RUN_NANOS`].
    pub short_nanos: Option<u64>,
    /// `X2_JIT_STRESS_SEED=N`: the seed of the engine's random numbers (the `--jit-stress`
    /// coin) instead of `--deopt-seed`'s.
    pub stress_seed: Option<u64>,
    /// `X2_JIT_TRIP_WINDOW=N`: the allocation window (bytes) of a JavaScript anchor's hot
    /// count instead of [`TRIP_WINDOW_BYTES`]; `0` turns the pacing off.
    pub trip_window: Option<u64>,
    /// `X2_JIT_VERIFY`: every closed recording's IR goes through `ir::verify::verify` before
    /// its install (always in debug builds).
    pub verify: bool,
}

impl Default for Knobs {
    fn default() -> Self {
        Self {
            noside: false,
            noentry: false,
            nofast: false,
            noframeside: false,
            nosunkside: false,
            nonest: false,
            noinline: false,
            nosink: false,
            nopair: false,
            vec: true,
            noelide: false,
            nostitch: false,
            nodirect: false,
            noreclink: false,
            nodeps: false,
            tracemax: None,
            skiptrace: None,
            sidemax: None,
            fastmax: None,
            ir_picos: None,
            callgmax: None,
            short_nanos: None,
            stress_seed: None,
            trip_window: None,
            verify: false,
        }
    }
}

impl Knobs {
    /// The switches the environment sets.
    pub fn from_env() -> Self {
        let on = |name: &str| {
            std::env::var_os(name).is_some_and(|value| !value.is_empty() && value != "0")
        };
        let default_on = |name: &str| {
            std::env::var_os(name).is_none_or(|value| !value.is_empty() && value != "0")
        };
        let number = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
        };
        Self {
            noside: on("X2_JIT_NOSIDE"),
            noentry: on("X2_JIT_NOENTRY"),
            nofast: on("X2_JIT_NOFAST"),
            noframeside: on("X2_JIT_NOFRAMESIDE"),
            nosunkside: on("X2_JIT_NOSUNKSIDE"),
            nonest: on("X2_JIT_NONEST"),
            noinline: on("X2_JIT_NOINLINE"),
            nosink: on("X2_JIT_NOSINK"),
            nopair: on("X2_JIT_NOPAIR"),
            vec: default_on("X2_JIT_VEC"),
            noelide: on("X2_JIT_NOELIDE"),
            nostitch: on("X2_JIT_NOSTITCH"),
            nodirect: on("X2_JIT_NODIRECT"),
            noreclink: on("X2_JIT_NORECLINK"),
            nodeps: on("X2_JIT_NODEPS"),
            short_nanos: number("X2_JIT_SHORT_NANOS"),
            tracemax: number("X2_JIT_TRACEMAX"),
            skiptrace: number("X2_JIT_SKIPTRACE"),
            sidemax: number("X2_JIT_SIDEMAX"),
            fastmax: number("X2_JIT_FASTMAX"),
            callgmax: number("X2_JIT_CALLGMAX"),
            ir_picos: number("X2_JIT_IR_PICOS"),
            stress_seed: number("X2_JIT_STRESS_SEED"),
            trip_window: number("X2_JIT_TRIP_WINDOW"),
            verify: cfg!(debug_assertions) || on("X2_JIT_VERIFY"),
        }
    }
}

/// Counters of engine events (`--jit-dump=trace` prints them as they happen).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Stats {
    /// Loop trips seen.
    pub loop_trips: u64,
    /// Function-entry trips seen.
    pub entry_trips: u64,
    /// Starts handed to the compiler.
    pub starts: u64,
    /// Starts or installs given up.
    pub aborts: u64,
    /// Anchors blacklisted.
    pub blacklisted: u64,
    /// Traces installed.
    pub installed: u64,
    /// Trace entries.
    pub entries: u64,
    /// Entries declined at a patched anchor (stress coin, no room, inhibited, flush pending).
    pub declined: u64,
    /// Exits taken (step exits apart).
    pub exits: u64,
    /// Exits through a `CALLG` step's exit: control left the step's driver, which a pending
    /// poll can make it do; kept out of `exits`, which measured runs read (§10.5).
    pub step_exits: u64,
    /// Exits that became hot.
    pub hot_exits: u64,
    /// Traces retired because their exits back to the anchor kept firing.
    pub retired: u64,
    /// Side-trace recordings started from hot exits.
    pub side_starts: u64,
    /// Flushes.
    pub flushes: u64,
    /// Traces invalidated because an object they depend on changed (`crate::deps`).
    pub invalidated: u64,
    /// Retired roots whose entry became a jump to their anchor's new root (`adopt_links`).
    pub links_moved: u64,
    /// Retired roots whose entry was cut: links into them leave there (`cut_entry`).
    pub links_cut: u64,
}

impl Stats {
    /// Events that can change a root's availability or the code at its native entry.
    const fn link_changes(&self) -> [u64; 4] {
        [
            self.retired,
            self.invalidated,
            self.links_moved,
            self.links_cut,
        ]
    }
}

/// A machine-code generation a flush retired while entries of it ran (docs/design/threads.md
/// §7.5): kept until its count drops to zero ([`Engine::reap`]).
pub(crate) struct RetiredGeneration {
    /// Its entry count (the one its slots and running entries update).
    pub(crate) generation: Rc<Generation>,
    /// Its traces, for the exits of its running entries.
    pub(crate) traces: Vec<Rc<Trace>>,
    /// Its machine code, unmapped when the generation is freed.
    pub(crate) _area: Option<McodeArea>,
}

/// The frame slot of the iterator of the `for` loop whose header is word `anchor` of `code`:
/// operand B of the `ITER_NEXT` latch that branches back to it; `None` for another loop.
fn loop_iterator_slot(code: Gc<Code>, anchor: u32) -> Option<u16> {
    let canon = code.canon();
    let mut at = 0_u32;
    while let Some(ins) = canon.get(at as usize) {
        let op = ins.op()?;
        if op == Op::ITER_NEXT && backward_target(code, at) == Some(anchor) {
            return u16::try_from(ins.b()).ok();
        }
        at += 1 + op.x_words() as u32;
    }
    None
}

/// The progress of the iterator of `trace`'s `for` loop in the frame at `base`: the
/// iterator's address and the items it has handed out, counted so that the difference over a
/// run is the run's iterations (a range iterator's remaining count runs down, a sequence
/// iterator's index up, a list reverse iterator's down through its wrap below 0). `None` for
/// another loop or iterator kind.
///
/// # Safety
/// `base` is a live frame of `trace`'s code.
unsafe fn loop_progress(trace: &Trace, base: *mut Value) -> Option<(usize, u64)> {
    if trace.kind != AnchorKind::Loop || trace.parent.is_some() {
        return None;
    }
    let slot = (*trace
        .iter_slot
        .get_or_init(|| loop_iterator_slot(trace.code, trace.anchor)))?;
    // SAFETY: caller contract: the frame has the code's `framesize` slots, the iterator's
    // among them.
    let value = unsafe { base.add(usize::from(slot)).read() };
    if let Some(iterator) = Gc::<objects::range::RangeIter>::downcast(value) {
        let at = iterator.as_ptr().cast::<u8>();
        // SAFETY: a live range iterator; its remaining count is a `Value` at that offset.
        let remaining = unsafe {
            at.add(objects::range::RangeIter::REMAINING_OFFSET)
                .cast::<Value>()
                .read()
        };
        return remaining
            .is_int()
            .then(|| (at.addr(), u64::MAX - remaining.as_int().unsigned_abs()));
    }
    let iterator = Gc::<objects::seqiter::SeqIter>::downcast(value)?;
    let at = iterator.as_ptr().cast::<u8>();
    // SAFETY: a live sequence iterator; its next index is a `usize` at that offset.
    let index = unsafe {
        at.add(objects::seqiter::SeqIter::INDEX_OFFSET)
            .cast::<usize>()
            .read()
    };
    if iterator.ty().builtin.get() == Some(objects::BuiltinType::ListReverseIterator) {
        // Its index counts down and wraps from 0 to `usize::MAX` after the last item.
        return Some((at.addr(), u64::MAX - index.wrapping_add(1) as u64));
    }
    Some((at.addr(), index as u64))
}

/// Recordings between two scratch releases ([`release_scratch`]).
#[cfg(target_vendor = "apple")]
const SCRATCH_RECORDINGS: u32 = 32;

#[cfg(target_vendor = "apple")]
unsafe extern "C" {
    /// `<malloc/malloc.h>`: frees unused pages of `zone` (null: every zone) until `goal`
    /// bytes were released (0: as many as possible); the bytes released.
    fn malloc_zone_pressure_relief(zone: *mut libc::malloc_zone_t, goal: usize) -> usize;
}

/// Returns the pages the freed scratch of recordings (IR copies, slot maps, assembler
/// buffers) left in the allocator to the system every [`SCRATCH_RECORDINGS`] recordings
/// (`ended` counts them): macOS malloc keeps them resident otherwise, and they add to every
/// later peak. Counted, not measured: asking the allocator how much is free walks every zone
/// (19% of an asyncio re-import benchmark when done after each recording).
#[cfg(target_vendor = "apple")]
fn release_scratch(ended: &Cell<u32>) {
    let count = ended.get() + 1;
    if count < SCRATCH_RECORDINGS {
        ended.set(count);
        return;
    }
    ended.set(0);
    // SAFETY: a null zone relieves every zone; nothing else runs on this thread.
    unsafe { malloc_zone_pressure_relief(core::ptr::null_mut(), 0) };
}

/// [`release_scratch`] elsewhere: the system allocators there return large frees themselves.
#[cfg(not(target_vendor = "apple"))]
const fn release_scratch(_ended: &Cell<u32>) {}

/// The loop header the instruction at word offset `at` of `code` branches back to (a jump at
/// or before `at`), or `None` for any other instruction (a `WIDE` form included).
fn backward_target(code: Gc<Code>, at: u32) -> Option<u32> {
    jump_target(code, at).filter(|&target| target <= at)
}

/// The word offset the instruction at word offset `at` of `code` may jump to, or `None` for
/// an instruction without a jump operand (a `WIDE` form included).
fn jump_target(code: Gc<Code>, at: u32) -> Option<u32> {
    use abi::{Operands, Role};
    let canon = code.canon();
    let first = *canon.get(at as usize)?;
    let op = first.op()?;
    let info = op.info();
    let displacement = if info.x == Some(Role::Jump) {
        canon.get(at as usize + 1)?.x_displacement()
    } else if let Operands::Ad { d: Role::Jump, .. } = info.operands {
        first.sd()
    } else {
        return None;
    };
    let next = i64::from(at) + 1 + op.x_words() as i64;
    u32::try_from(next + displacement as i64).ok()
}

/// The last back edge to the loop header at word offset `header` of `code` (its latch).
fn loop_latch(code: Gc<Code>, header: u32) -> Option<u32> {
    let canon = code.canon();
    let mut at = header;
    let mut latch = None;
    while let Some(&first) = canon.get(at as usize) {
        let Some(op) = first.op() else { break };
        if jump_target(code, at) == Some(header) {
            latch = Some(at);
        }
        at += 1 + op.x_words() as u32;
    }
    latch
}

/// Whether every path through the loop of `code` headed at word offset `header` (its back
/// edges at or before `latch`) passes through the words `inner` (a loop nested in it, whose
/// test may come first): no path from the header that avoids them comes back to the header.
/// Paths that leave the loop, and exception edges, do not count.
pub(crate) fn loop_passes(code: Gc<Code>, header: u32, latch: u32, inner: core::ops::RangeInclusive<u32>) -> bool {
    let canon = code.canon();
    let mut seen = vec![false; canon.len()];
    let mut work = vec![header];
    while let Some(at) = work.pop() {
        let Some(&first) = canon.get(at as usize) else { continue };
        let Some(op) = first.op() else { return false };
        let next = at + 1 + op.x_words() as u32;
        let target = jump_target(code, at);
        let successors = [(op != Op::JMP).then_some(next), target];
        for successor in successors.into_iter().flatten() {
            if successor == header {
                return false;
            }
            if inner.contains(&successor) || successor < header || successor > latch {
                continue;
            }
            let visited = &mut seen[successor as usize];
            if !*visited {
                *visited = true;
                work.push(successor);
            }
        }
    }
    true
}

/// What is known of the iterations a loop has left ([`iterations_left`]).
enum Left {
    /// A counted latch's distance to its bound.
    Counted(usize),
    /// The items a `for` loop's iterator will still yield, and those it has yielded when
    /// that is known.
    Items { left: usize, consumed: Option<usize> },
}

/// The iterations the loop at word `anchor` of `code`, closed by the back edge at word
/// `latch`, has left in the live frame at `base`: a relational latch on two immediate
/// integers, or a `for` iterator whose remaining items are known without running code
/// (`record::iter::remaining`). `None` otherwise.
fn iterations_left(vm: &VmThread, code: Gc<Code>, anchor: u32, latch: u32, base: *mut Value) -> Option<Left> {
    // SAFETY: `base` is the live frame for this code; operands are verified slots.
    let slot_value = |slot: usize| unsafe { base.add(slot).read() };
    if let Some(insn) = crate::record::decode(code, latch)
        && matches!(insn.op, Op::JS_BR_CMP | Op::BR_CMP_VV | Op::BR_CMP_VK)
    {
        return crate::record::counted_latch_distance(code, &insn, anchor, slot_value).map(Left::Counted);
    }
    // A fused for/unpack is anchored just past its original header.
    let slot = loop_iterator_slot(code, anchor).or_else(|| loop_iterator_slot(code, anchor.checked_sub(1)?))?;
    let iterator = slot_value(usize::from(slot));
    let left = crate::record::iter::remaining(&vm.rt, iterator)?;
    Some(Left::Items { left, consumed: crate::record::iter::consumed(&vm.rt, iterator) })
}

/// Whether at most one more iteration of the root loop of `start` runs in its frame: a
/// counted latch one step from failing, a `for` iterator with one item left.
fn loop_ends(vm: &VmThread, start: &TraceStart) -> bool {
    loop_left(vm, start).is_some_and(|left| left < 2)
}

/// The iterations the root loop of `start` has left in its frame, when they are known: a
/// relational latch on two immediate integers, a `for` over a sized iterator or a dense
/// JavaScript array.
fn loop_left(vm: &VmThread, start: &TraceStart) -> Option<usize> {
    let latch = start.code.offset_of(start.latch)?;
    match iterations_left(vm, start.code, start.anchor, latch, start.base) {
        Some(Left::Counted(left) | Left::Items { left, .. }) => Some(left),
        // A JavaScript `for … of` over a plain array steps an array value iterator.
        None => loop_iterator_slot(start.code, start.anchor).and_then(|slot| {
            // SAFETY: `start.base` is the live frame of the loop's code; the iterator
            // operand of its `ITER_NEXT` is a verified slot.
            let iterator = unsafe { start.base.add(usize::from(slot)).read() };
            crate::record::array_items_left(&vm.rt, iterator)
        }),
    }
}

/// The header of the innermost loop of `code` that contains the words `first..=last`: the
/// greatest target at or before `first` of a backward jump at or after `last`.
fn enclosing_loop(code: Gc<Code>, first: u32, last: u32) -> Option<u32> {
    let canon = code.canon();
    let mut innermost = None;
    let mut at = 0_u32;
    while let Some(ins) = canon.get(at as usize) {
        let op = ins.op()?;
        if at >= last
            && let Some(header) = backward_target(code, at)
            && header <= first
            && innermost.is_none_or(|found| header > found)
        {
            innermost = Some(header);
        }
        at += 1 + op.x_words() as u32;
    }
    innermost
}

/// Whether the exit `snapshot` inside inlined generator bodies can start a seeded side trace
/// (docs/contracts/jit.md §11 step C): no generator image slot holding a sunk object, no
/// delayed stores but those naming one, no inlined function frames, and a chain of generators
/// each suspended where the next one resumes, the innermost at the exit (none left by a
/// `YIELD` inside the trace). The head's unsink call materialises the sunk objects (before the
/// head writes the images, as `exit::restore` does), makes those stores and boxes the wide
/// ints, in slots or images.
fn seedable(snapshot: &crate::trace::ExitSnapshot) -> bool {
    let chained = snapshot
        .generators
        .windows(2)
        .all(|pair| pair[0].suspend == pair[1].resume)
        && snapshot
            .generators
            .last()
            .is_some_and(|innermost| innermost.suspend == snapshot.pc);
    snapshot.generators.iter().all(|generator| {
        generator
            .slots
            .iter()
            .all(|entry| !matches!(entry.loc, crate::trace::Loc::Sunk(_)))
    }) && snapshot
        .stores
        .iter()
        .all(crate::trace::StoreRecord::names_sunk)
        && snapshot.frames.is_empty()
        && chained
}

/// A hot anchor handed to the [`TraceCompiler`].
#[derive(Clone, Copy, Debug)]
pub struct TraceStart {
    /// The code object.
    pub code: Gc<Code>,
    /// Loop or function entry.
    pub kind: AnchorKind,
    /// The anchor's word offset in `code`.
    pub anchor: u32,
    /// The anchor's address in the execution copy.
    pub pc: *const Ins,
    /// The back edge that closed the loop (null for an entry).
    pub latch: *const Ins,
    /// The frame the anchor runs in.
    pub base: *mut Value,
    /// For a side trace: the exit it grows from (its start is that exit's resume pc).
    pub parent: Option<ParentExit>,
    /// For a side trace of an exit inside inlined generator bodies: the recording keeps the
    /// suspended generators virtual, seeded from the exit's snapshot, and the exit links to
    /// the trace's head (docs/contracts/jit.md §11, step C); false everywhere else.
    pub seed_generators: bool,
    /// A loop whose trip a short inner loop handed it (ADR 0161): the recording must close as
    /// one loop with that nest unrolled, and aborts where it would otherwise stitch.
    pub nest: bool,
    /// The recording may guard two object refs apart to forward loads past stores
    /// (`Recorder::tell_apart`): a root loop no such recording of which was given up.
    pub apart: bool,
}

/// Whether function entries start root recordings (docs/contracts/jit.md §14); off until the
/// recorder, the backends' up-recursion links and the engine are all in.
pub const ENTRY_TRACES: bool = true;

/// The most back edges a nest recording waits for its loop's iterator to have an item left
/// ([`Engine::nest_waits`]).
const NEST_WAITS: u8 = 4;

/// Side-trace starts given up at one exit before it never starts one again (LuaJIT
/// `tryside`).
pub const SIDE_MAX_ABORTS: u8 = 4;

/// Abort reasons that give an anchor up at their second occurrence in a row instead of
/// climbing the penalty ladder: retrying fallback, raising, or blocking paths rarely helps.
const QUICK_GIVE_UP: [&str; 3] = ["mostly fallback", "exception", "GIL released"];

/// Recordings given up in one code object without any installed trace before it records no
/// more.
pub const CODE_FAILURE_BUDGET: u32 = 12;

/// [`CODE_FAILURE_BUDGET`] for a code object with installed traces.
pub const PRODUCTIVE_FAILURE_BUDGET: u32 = 48;

/// Exits of a side trace at its own start before it is unlinked or its whole tree is retired.
pub const UNLINK_START_EXITS: u32 = 1024;

/// Whether exits inside inlined generator bodies start seeded side traces.
///
/// Those keep the generators virtual and are linked to the exit
/// (docs/contracts/jit.md §11 step C), instead
/// of side traces after the full restore (step B); on once the recorder seeds them.
pub const SEED_GENERATORS: bool = true;

/// Side traces that may start at the same pc one below the other (a guard at a loop header
/// rejecting one more receiver class each: richards' scheduler over four task classes).
pub const START_CHAIN_MAX: usize = 4;

/// Side traces one root trace's tree may grow (LuaJIT `maxside`).
pub const MAX_SIDE: usize = 100;

/// Side traces per resume instruction in one tree.
const MAX_SITE_SIDES: usize = 2;

/// Side traces per `RETURN` in one tree: a caller guard that fails there returns into another
/// caller, and each side trace is a return link into one more caller's continuation. An
/// accessor read from many places (a reactive `computed`'s `() => node.read()`) returns into
/// as many continuations; past the limit every return into another caller is a slow exit
/// back at the `RETURN` (17 k per scenarios.tsx run with two links per site).
const MAX_RETURN_SITE_SIDES: usize = 8;

/// Machine code a root spends on side traces before it stops recording more exits: at least
/// this much, or [`SIDE_BYTES_PER_ROOT_BYTE`] times the root's own code (`Engine::side_budget`).
const MAX_SIDE_BYTES: usize = 128 * 1024;

/// The side-trace budget per byte of the root's own code. A side trace runs on from its exit
/// in the root's inlined frames to the root's anchor, so it inlines about as deep as the root
/// does and is about as large: the marked lexer's `blockTokens` loop (17 KB, a dozen inlined
/// frames) grew side traces of 6 to 30 KB, and 128 KiB was used up after five to twenty of
/// them. Its exits left over (an `inlineQueue.push` that grows the array, about four per
/// document, with a sunk object in 6 to 8 inlined frames, so no fast exit block either) took
/// slow exits for good. [`MAX_SIDE`] still bounds the count.
const SIDE_BYTES_PER_ROOT_BYTE: usize = 32;

/// The most machine code any root spends on side traces.
const MAX_SIDE_BYTES_SCALED: usize = 1 << 20;


/// Retirements of one anchor's traces before the anchor is blacklisted for the run.
pub const MAX_RETIRES: u8 = 3;

/// Sibling root recordings started at one loop header ([`Engine::sibling_tail`]) before it
/// gets none: a recording that aborts (the pass left the loop, say) may be tried once more.
const SIBLING_TRIES: u8 = 2;

/// A kind of retraining of a root loop ([`Engine::take_retrain`]), as a bit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Retrain(u8);

impl Retrain {
    /// A `dict.get` recorded missing now hits, or a speculated divisor varies.
    const TABLE: Self = Self(1);
    /// A slot the loop carries changed type.
    const CARRIED: Self = Self(2);
    /// The loop's items changed type.
    const ITEM: Self = Self(4);
}

/// Back edges (or entries) an anchor that tripped while a module was being imported waits
/// before its next trip ([`Engine::waits_for_import`]).
pub const IMPORT_TRIP_EDGES: u16 = 1000;

/// Trips one anchor makes while a module is being imported before it records anyway: a loop
/// that runs this long at import time is no initialisation loop.
pub const IMPORT_TRIP_WAITS: u8 = 4;

/// Back edges a JavaScript loop header waits after its first hot count before it records
/// ([`Engine::waits_first_trip`]).
pub const FIRST_TRIP_EDGES: u16 = 1000;

/// Machine instructions the baseline tier spends compiling a code object, about: this many
/// per word of bytecode (templates, their encoding, the re-entry slots of its return points)
/// plus [`FLOOR_COST_BASE`]. Fits 36K for 4 words, 75K for 21 and 302K for 96, and errs high
/// for longer code (358K for 176) (arm64, `jit.compileBaseline` on `call`'s `f` and `main`,
/// two typed-array micro functions).
pub const FLOOR_COST_PER_WORD: usize = 2800;

/// The fixed part of a compilation's cost ([`FLOOR_COST_PER_WORD`]).
pub const FLOOR_COST_BASE: usize = 29_000;

/// Machine instructions a call from baseline code saves over one from the interpreter, about:
/// the interpreter's call and the transition into the callee's machine code (`call.js` runs
/// its first thousand iterations 100 to 250 instructions slower each in the interpreter).
pub const CALL_GAIN: usize = 150;

/// The modelled run time below which a root-trace entry is a *short run*, in nanoseconds.
///
/// Run times are never measured with a clock (the engine's decisions must not depend on the
/// machine's load): a run is modelled from what it did, counted exactly ([`Engine::note_run`]:
/// [`RUN_ENTRY_PICOS`], [`SLOW_EXIT_PICOS`] per slow exit, [`TRACE_IR_PICOS`] per IR
/// instruction of recorded work). The run includes exits, side traces and links. The limit is
/// about twice the cost of a fast entry and a fast exit, so a shorter run saves less than it
/// costs; `X2_JIT_SHORT_NANOS` overrides it ([`Knobs::short_nanos`]).
pub const SHORT_RUN_NANOS: u64 = 10;

/// [`SHORT_RUN_NANOS`] for a coroutine or async-generator fragment that does not link back
/// to itself.
pub const RECURSIVE_SHORT_NANOS: u64 = 25;

/// The average modelled run time (nanoseconds) at or below which a loop trace counts as a
/// short inner loop ([`Engine::short_inner_trace`]): a handful of iterations.
pub const SHORT_INNER_NANOS: u64 = 60;

/// Fast exits through a `Return` tail between two slow ones, each of which arms the
/// continuation of the caller it returns to (callers differ from call to call).
pub const RETURN_REARM: u32 = 1024;

/// Arrivals at a repaired tail before recording again.
///
/// A linked root's profiling window can take [`LINKED_RUN_MIN_ENTRIES`] samples, one per
/// [`SAMPLE_GAP`] intervening entries. Leave several such windows for traffic spread across
/// callees, rather than rebuilding the tree while some of those paths still run interpreted.
const BLACKLIST_TAIL_WARMUP: u32 = 32_768;

/// Bytes the heap may allocate while a JavaScript anchor counts its trip (a loop's
/// `--jit-hotloop` back edges, a function's entries past its baseline warm-up, a stitch's
/// [`JS_STITCH_WARMUP`] arrivals, an exit's hot count) for the trip to start a recording;
/// `X2_JIT_TRIP_WINDOW` overrides it ([`Knobs::trip_window`]).
///
/// Hot counters never decay, so in a long-running application code that runs a few dozen
/// times per user action trips sooner or later, and its trace is recorded, compiled and
/// installed for runs too rare to pay that back: an interactive coding assistant (pi) installed
/// about 90 traces per turn at its eighth turn, 14 ms of each 185 ms turn, almost all of them
/// for anchors whose second hot count spread over more than one turn's 40 MB of allocation,
/// while the counts of what its first turn records mostly took a few MB. Allocation is the
/// clock: it advances with the program's work, not with the machine's load. An anchor whose
/// count took longer is armed again instead, so a count that later comes fast enough records.
/// A count starts at the anchor's last trip, a stitch's arming, a side exit's trace install, or
/// for a loop's or entry's first count where the code's counters were armed
/// ([`Code::counters_armed_mib`]). An entry's count, about eleven times a loop's, gets as many
/// times this window ([`scaled_window`]), so both need the same rate of events per byte: held
/// to a loop's window, the marked lexer's entries spread their counts over 10 to 64 windows
/// and made 98 of its 167 refused trips in 2,000 documents. Only for JavaScript code under
/// the baseline tier, which runs what is not traced.
pub const TRIP_WINDOW_BYTES: u64 = 16 << 20;

/// Doublings of [`TRIP_WINDOW_BYTES`] an anchor or exit earns by counting slowly: each count
/// refused for spreading over more than its window widens the next one's ([`widened_window`]),
/// up to this many doublings (64×, 1 GiB). Code that keeps coming back at a steady rate is hot,
/// however much the program allocates meanwhile: the marked lexer allocates 0.7 MB per 2.5 KB
/// document, so an exit taken four times per document spread each hot count of 256 over
/// 45 MB and was refused for good (1,244 refused counts per 1,000 documents, 318 exits per
/// document resuming in the interpreter; 9.1 M instructions per document against 7.5 M
/// without the window). Rare code (an interactive session's once-a-turn paths) still waits
/// its refusals out first, a count of hot trips each.
pub const TRIP_WINDOW_DOUBLINGS: u8 = 6;

/// Doublings one refused count may add to the next one's window ([`widened_window`]).
pub const TRIP_WINDOW_STEP: u8 = 2;

/// [`TRIP_WINDOW_BYTES`] (or its override `window`) widened by `slow` doublings.
const fn paced_window(window: u64, slow: u8) -> u64 {
    let doublings = if slow < TRIP_WINDOW_DOUBLINGS { slow } else { TRIP_WINDOW_DOUBLINGS };
    window.saturating_mul(1 << doublings)
}

/// The window of a count of `events` events, `window` being the one of a count of `per` (a
/// loop's `--jit-hotloop` back edges): as many times wider as the count is longer, never
/// narrower.
const fn scaled_window(window: u64, events: u16, per: u16) -> u64 {
    if events <= per || per == 0 {
        window
    } else {
        window.saturating_mul(events as u64) / per as u64
    }
}

/// The doublings of the next count's window after a count that spread over `elapsed` bytes was
/// refused under `slow` doublings: at least one more, and as many as make the window hold a
/// quarter more than that count's spread, up to [`TRIP_WINDOW_STEP`] at once. A count that
/// came at a steady rate then trips the next time (the marked lexer's exits spread each count
/// over two to three windows, and waited out two refusals where one now does), while code
/// whose counts spread over far more still climbs a refusal per step.
const fn widened_window(window: u64, slow: u8, elapsed: u64) -> u8 {
    let wanted = elapsed.saturating_add(elapsed / 4);
    let most = slow.saturating_add(TRIP_WINDOW_STEP);
    let mut next = slow.saturating_add(1);
    while next < most && next < TRIP_WINDOW_DOUBLINGS && paced_window(window, next) < wanted {
        next += 1;
    }
    next
}

/// Back edges a loop whose recordings left it twice must run in one activation before it is
/// recorded again (`LOOP_UNROLL` + 1).
pub const LONG_LOOP_EDGES: u16 = 16;

/// What the interpreter spends per recorded IR instruction, in picoseconds (about 2 ns per
/// bytecode instruction, about 3 IR instructions each); `X2_JIT_IR_PICOS` overrides it.
pub const IR_PICOS: u64 = 700;

/// What a trace spends per IR instruction of its recorded work, in picoseconds (a third of
/// the interpreter's: helper calls, which weigh as [`crate::compile::CALL_WORK`] more, cost
/// both the same).
pub const TRACE_IR_PICOS: u64 = 230;

/// The modelled cost of one root-trace run's entry and its leaving through a fast exit block
/// (or a link), in picoseconds.
pub const RUN_ENTRY_PICOS: u64 = 5_000;

/// [`RUN_ENTRY_PICOS`] for a run of a trace without `LOOP` that ends back in the interpreter
/// in its own frame.
///
/// That is its tail exit, or a side exit, through a fast exit block, and the
/// interpreter's dispatch of the resume instruction), in picoseconds. Fitted on x2-w24
/// (instructions retired): an entry trace of a one-attribute getter (12 IR instructions)
/// costs 104 instructions per call more than the interpreter, one of 17 IR instructions saves
/// 59; the model's break-even between them is at 7.1 ns.
pub const ROUND_TRIP_PICOS: u64 = 7_000;

/// The modelled cost of one unsink call of a fast exit block, in picoseconds.
///
/// A fast exit block of a snapshot with sunk objects calls into Rust to materialise them
/// (`exit::x2_jit_unsink`) before it returns to the interpreter: work no slow exit counts,
/// since the handler never runs ([`Engine::note_unsink`]). Fitted on w-linux builds of main (instructions
/// retired, x86-64): about 870 a call beside the allocations the interpreter makes too (the
/// handler's register save and restore, the trace lookup, the frame's publication, the
/// rooting and the replayed stores), against about 1,100 for a slow exit
/// ([`SLOW_EXIT_PICOS`]).
pub const UNSINK_PICOS: u64 = 80_000;

/// The modelled cost of one slow exit (the exit handler, `exit::restore` and the engine's
/// accounting), in picoseconds.
pub const SLOW_EXIT_PICOS: u64 = 100_000;

/// A run of a trace without `LOOP` this long (modelled nanoseconds) is never a short run:
/// such runs did real work (helper-heavy traces, or links that looped).
pub const LONG_RUN_NANOS: u64 = 150;

/// The modelled run time of a loop trace's run whose iterations cannot be counted (a `while`
/// loop, an iterator other than a range's or a sequence's): a long run, never judged short.
pub const UNMEASURED_LOOP_NANOS: u64 = 10_000;

/// [`SHORT_RUN_MIN_ENTRIES`] for entry and stitch traces, whose call, return and
/// continuation links (docs/contracts/jit.md §14.1, §15) form over more entries.
pub const LINKED_RUN_MIN_ENTRIES: u64 = 256;

/// Slow exits through one exit no side trace can grow from (an exit inside an inlined
/// generator body, with inlined frames, or given up) before the tree may be retired for it.
pub const DEAD_END_EXITS: u64 = 4096;

/// Slow (sampled) entries from an interpreted Python call site before arming its
/// continuation ([`Engine::note_interpreted_call`]).
pub const CALLER_ARM_ENTRIES: u32 = 64;

/// JavaScript startup reaches many different continuations of the same hot callee. Count
/// arrivals at the caller before compiling the continuation and its potential side tree.
const JS_STITCH_WARMUP: u16 = 256;

/// Guard hits before recording another path through JavaScript code. Its baseline
/// tier handles cold variants without paying to optimize and install a side tree.
const JS_GUARD_WARMUP: u32 = 128;

/// Minimum fresh arrivals at a continuation before retrying a stitch that made no progress.
pub const STITCH_RETRY_ARRIVALS: u16 = 512;

const NO_PROGRESS: Abort = Abort("exits keep returning to the anchor");

/// Retrains a stitch whose tail no longer has a root to link to.
const TAIL_TARGET_BLACKLISTED: Abort = Abort("its tail target was blacklisted");

/// Retires a bare return link that returns into more callers than its `RETURN` may link
/// ([`MAX_RETURN_SITE_SIDES`]).
const MANY_CALLERS: Abort = Abort("returns into more callers than it links");

/// Hot-counter trips of a loop in code without `OPTIMIZED` before the baseline tier compiles it.
///
/// Such code is a module or class body, which never traces: a loop that runs once at import is not worth
/// compiling a module body for.
pub const UNOPTIMIZED_TIER_TRIPS: u32 = 16;

/// Flushes because an object held by a trace died, after which traces hold their constants
/// strongly (a program whose traced objects keep dying would otherwise keep losing them).
pub const WEAK_FLUSH_MAX: u32 = 32;

/// Measured runs at the start of a window before measuring is sampled ([`SAMPLE_GAP`]).
pub const TIMED_RUN_HEAD: u64 = 16;

/// Entries made unmeasured through the fast slot between two measured ones while a window is
/// measured: a measured entry goes through the engine, which costs more than a short trace
/// run.
pub const SAMPLE_GAP: u32 = 15;

/// Entries of a root trace (since its tree last grew) before the short-run rule may retire it.
pub const SHORT_RUN_MIN_ENTRIES: u64 = 64;

/// Entries a root trace runs untimed after a window of mostly long runs, before the next
/// window (or until a side trace joins its tree).
pub const UNTIMED_ENTRIES: u32 = 4096;

/// Slots of the engine's direct-mapped anchor cache (a power of two).
const ANCHOR_CACHE: usize = 256;

/// What turns hot anchors into traces: the recorder and assembler.
pub trait TraceCompiler {
    /// A hot anchor: record and assemble a trace for it and install it through
    /// [`Engine::install_trace`] (now or later, when the recording completes), or give up.
    fn start(&self, engine: &Engine, vm: &mut VmThread, start: &TraceStart) -> Result<(), Abort>;

    /// The recorder the recording dispatch state reports to while a recording is active.
    fn record_sink(&self) -> Option<&dyn RecordSink>;

    /// Gives up the active recording, if any, for `reason` (tracing switched on): the start
    /// is penalised through
    /// [`Engine::abort`] and [`VmThread::jit_recording_changed`] is called.
    fn abort(&self, engine: &Engine, vm: &mut VmThread, reason: Abort);

    /// Reports the heap objects an active recording holds as collector roots.
    fn report_roots(&self, roots: &mut Roots<'_>);

    /// The compiler as `Any`, for tests and its own crate to reach its concrete type.
    fn as_any(&self) -> &dyn Any;
}

/// The hasher of the engine's maps, keyed by anchor addresses and trace ids, which entries
/// and exits look up: one multiply, folded (`std`'s default `SipHash` costs several times as
/// much on this path).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WordHasher(u64);

impl Hasher for WordHasher {
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }

    fn write_u64(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    fn write_u32(&mut self, word: u32) {
        self.write_u64(u64::from(word));
    }

    fn write_usize(&mut self, word: usize) {
        self.write_u64(word as u64);
    }
}

/// A map with [`WordHasher`].
pub(crate) type WordMap<K, V> = HashMap<K, V, BuildHasherDefault<WordHasher>>;

/// One patched anchor.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AnchorEntry {
    /// The trace entered here.
    pub(crate) trace: u32,
    /// The code object (rooted by the trace).
    pub(crate) code: Gc<Code>,
    /// The anchor's word offset.
    pub(crate) offset: u32,
    /// The instruction byte the anchor replaced (kept current by quickening).
    pub(crate) saved: u8,
}

/// The engine's mutable state.
pub(crate) struct State {
    /// Installed traces in id order. Retirement unpatches an anchor but cannot remove
    /// its trace: other machine code may still link into it until the generation ends.
    pub(crate) traces: Vec<Rc<Trace>>,
    /// The id at index zero of this generation (never reset or reused by a flush).
    pub(crate) first_id: u32,
    /// Patched anchors by execution-copy address.
    pub(crate) anchors: WordMap<usize, AnchorEntry>,
    /// The penalty cache.
    pub(crate) penalties: Penalties,
    /// Blacklisted anchor addresses.
    pub(crate) blacklist: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// Retirements so far, by anchor address.
    pub(crate) retires: WordMap<usize, u8>,
    /// The kinds of retraining each anchor had ([`Engine::take_retrain`]), by anchor address.
    retrains: WordMap<usize, Retrain>,
    /// Loop anchors retired because their runs were short (few iterations per entry).
    pub(crate) short_loops: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// Loop headers whose first hot trip was handed to the enclosing loop
    /// ([`Engine::defer_to_enclosing`]): their next trip records them.
    pub(crate) deferred: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// Loop headers handed such a trip: recorded as a nest ([`TraceStart::nest`]), and their
    /// trace retired when a guard inside the nest turns hot.
    pub(crate) nests: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// Loop headers whose nest recording aborted or was retired: no trip is handed to them
    /// again.
    pub(crate) no_nest: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// For a nest retired at a hot guard, the particular inner header where it exited.
    /// An ordinary replacement root may still unroll other, stable inner loops.
    failed_inner: WordMap<usize, usize>,
    /// Loop headers a recording of which was given up for an identity guard that is not
    /// loop invariant (`record::VARYING_IDENTITY`): they are recorded without such guards.
    pub(crate) no_apart: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// Exits (trace, exit) of root loops in their pre-roll that reject most of the root's
    /// entries ([`Engine::note_sibling_exit`]): a side trace of one back at the root's anchor
    /// links to the anchor's sibling root, not to the root that rejected the pass.
    sibling_exits: HashSet<(u32, u32)>,
    /// By anchored loop header: its sibling root (`Engine::install_root`), the loop traced on
    /// the passes the anchored root's pre-roll rejects. At most one per header.
    siblings: WordMap<usize, u32>,
    /// By loop header: the sibling recordings started there (at most `SIBLING_TRIES`).
    sibling_tries: WordMap<usize, u8>,
    /// By loop header: the loops (code and anchor offset) that handed it their trip, which
    /// become nest roots in turn when its nest fails. The codes are rooted.
    pub(crate) handed: WordMap<usize, Vec<(Gc<Code>, u32)>>,
    /// By nest header: starts put off because the loop's own iterator had run out.
    pub(crate) nest_waits: WordMap<usize, u8>,
    /// Innermost loops of failed nests ([`Engine::nest_failed`]): ordinary loops whose next
    /// recording starts, like a nest's, at a back edge with an item left.
    pub(crate) prompt: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// Armed stitch anchors by address: arrivals left and whether disarming should give
    /// the continuation back to an existing baseline re-entry slot.
    pub(crate) armed: WordMap<usize, (u16, bool)>,
    /// A stitch retired for returning to its own anchor. Until a replacement installs,
    /// rearming it requires fresh heat at the continuation itself.
    pub(crate) stalled_stitches: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// Side traces installed so far (the `X2_JIT_SIDEMAX` limit).
    pub(crate) side_installs: u64,
    /// Code objects (addresses) with at least one installed trace.
    pub(crate) productive: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// Recordings given up and traces retired, by code object address.
    pub(crate) failures: WordMap<usize, u32>,
    /// Code objects (addresses) whose recordings wasted too much time: no more starts.
    pub(crate) barren: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// Entry and stitch traces installed so far: the link targets a re-recording could reach.
    pub(crate) link_targets: u64,
    /// Anchors retired as unprofitable, with `link_targets` at that time: re-recorded only
    /// once a new link target exists (else it would record the same trace again).
    pub(crate) unprofitable: WordMap<usize, (u64, u8)>,
    /// Loop anchors' recordings given up with "left the loop", by anchor address.
    pub(crate) left: WordMap<usize, u8>,
    /// Loop anchors whose next recording waits for [`LONG_LOOP_EDGES`] back edges in the
    /// frame at this base (a long-running activation, not a few iterations per call).
    pub(crate) watched: WordMap<usize, usize>,
    /// Trips each anchor made while a module was being imported ([`IMPORT_TRIP_WAITS`]).
    pub(crate) import_waits: WordMap<usize, u8>,
    /// Loop anchors whose first trip waited ([`FIRST_TRIP_EDGES`]).
    pub(crate) first_waits: HashSet<usize, BuildHasherDefault<WordHasher>>,
    /// The heap's allocation clock at each paced anchor's last trip or arming, by anchor
    /// address ([`TRIP_WINDOW_BYTES`]), and the doublings of its window that its counts refused
    /// for spreading over more than their window earned ([`widened_window`]).
    pub(crate) trip_clock: WordMap<usize, (u64, u8)>,
    /// Machine-code memory, mapped at the first install.
    pub(crate) mcode: Option<McodeArea>,
    /// Set when mapping failed: no trace is installed any more.
    pub(crate) mcode_failed: bool,
    /// Event counters.
    pub(crate) stats: Stats,
}

impl State {
    fn next_id(&self) -> u32 {
        self.first_id + self.traces.len() as u32
    }

    fn trace(&self, id: u32) -> Option<&Rc<Trace>> {
        self.traces.get(id.wrapping_sub(self.first_id) as usize)
    }

    /// Drops what the state remembers of the dead code objects `dead` ([`KeyedCode`]): the
    /// per-anchor and per-code entries keyed by the addresses they occupied, which a new code
    /// object allocated there would otherwise inherit. Anchors, their armed stitches and the
    /// codes that handed a nest their trips are kept: they root their code, which is live.
    fn forget_codes(&mut self, dead: &DeadCodes) {
        let gone = |pc: &usize| dead.holds_word(*pc);
        self.penalties.retain(|anchor| !dead.holds_word(anchor));
        self.blacklist.retain(|pc| !gone(pc));
        self.retires.retain(|pc, _| !gone(pc));
        self.retrains.retain(|pc, _| !gone(pc));
        self.short_loops.retain(|pc| !gone(pc));
        self.deferred.retain(|pc| !gone(pc));
        self.nests.retain(|pc| !gone(pc));
        self.no_nest.retain(|pc| !gone(pc));
        self.failed_inner.retain(|pc, inner| !gone(pc) && !gone(inner));
        self.no_apart.retain(|pc| !gone(pc));
        self.siblings.retain(|pc, _| !gone(pc));
        self.sibling_tries.retain(|pc, _| !gone(pc));
        self.handed.retain(|pc, _| !gone(pc));
        self.nest_waits.retain(|pc, _| !gone(pc));
        self.prompt.retain(|pc| !gone(pc));
        self.stalled_stitches.retain(|pc| !gone(pc));
        self.unprofitable.retain(|pc, _| !gone(pc));
        self.left.retain(|pc, _| !gone(pc));
        self.watched.retain(|pc, _| !gone(pc));
        self.import_waits.retain(|pc, _| !gone(pc));
        self.first_waits.retain(|pc| !gone(pc));
        self.trip_clock.retain(|pc, _| !gone(pc));
        self.productive.retain(|code| !dead.holds_code(*code));
        self.failures.retain(|code, _| !dead.holds_code(*code));
        self.barren.retain(|code| !dead.holds_code(*code));
    }
}

/// A code object whose addresses key per-anchor or per-code engine state: its own address
/// and its execution copy's words, `[words, words_end)` ([`Engine::note_code`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyedCode {
    /// The code object's address.
    pub(crate) code: usize,
    /// The execution copy's first word.
    pub(crate) words: usize,
    /// One past its last byte.
    pub(crate) words_end: usize,
}

/// Code objects that died, ordered for lookups by address ([`State::forget_codes`]).
pub(crate) struct DeadCodes {
    /// Execution-copy ranges, by start (they never overlap).
    words: Vec<(usize, usize)>,
    /// Code object addresses, ascending.
    codes: Vec<usize>,
}

impl DeadCodes {
    fn new(dead: &[KeyedCode]) -> Self {
        let mut words: Vec<(usize, usize)> = dead.iter().map(|code| (code.words, code.words_end)).collect();
        words.sort_unstable();
        let mut codes: Vec<usize> = dead.iter().map(|code| code.code).collect();
        codes.sort_unstable();
        Self { words, codes }
    }

    /// Whether `pc` lies in a dead code's execution copy.
    pub(crate) fn holds_word(&self, pc: usize) -> bool {
        let after = self.words.partition_point(|&(start, _)| start <= pc);
        after.checked_sub(1).is_some_and(|at| pc < self.words[at].1)
    }

    /// Whether `code` is a dead code object's address.
    pub(crate) fn holds_code(&self, code: usize) -> bool {
        self.codes.binary_search(&code).is_ok()
    }
}

/// The JIT engine of one interpreter; see the module docs.
pub struct Engine {
    /// The options.
    pub(crate) options: Options,
    /// Traces, anchors, penalties, machine code.
    pub(crate) state: RefCell<State>,
    /// The largest [`crate::trace::ExitSnapshot::head_extent`] of every side trace assembled
    /// so far within `trace::HEAD_MARGIN_MAX`, never lowered (`JitEngine::stack_margin`).
    pub(crate) head_margin: Cell<u32>,
    /// Cleared while the interpreter starts up (`JitEngine::set_recording_allowed`): trips
    /// start no recordings then.
    pub(crate) recording_allowed: Cell<bool>,
    /// The sibling root being recorded ([`Engine::start_sibling`]): its anchor's address and
    /// the anchored root it is the sibling of.
    sibling_recording: Cell<Option<(usize, u32)>>,
    /// The current machine-code generation: its `running` counts the entries of its traces
    /// on the native stack of every thread (parked threads' entries stay counted until they
    /// return, docs/design/threads.md §7.5).
    pub(crate) generation: RefCell<Rc<Generation>>,
    /// Generations a flush retired while entries of them ran: their machine code, traces and
    /// exit counters stay until those entries return ([`Engine::reap`]).
    pub(crate) retired: RefCell<Vec<RetiredGeneration>>,
    /// The part of `running` that belongs to parked threads: `running - parked` are the
    /// running thread's own entries ([`JitEngine::park_thread`]).
    pub(crate) parked: Cell<u32>,
    /// A flush is waiting for the running entries to return.
    pub(crate) flush_pending: Cell<bool>,
    /// A side trace found the machine-code area full; the next trip flushes
    /// ([`Self::full_flush`]).
    pub(crate) area_full: Cell<bool>,
    /// Slow entries of entry traces from interpreted callers, by the caller's resume address
    /// ([`Engine::note_interpreted_call`]).
    pub(crate) caller_hits: RefCell<WordMap<usize, u32>>,
    /// Trips of loops in code without `OPTIMIZED`, by header address ([`UNOPTIMIZED_TIER_TRIPS`]).
    pub(crate) unoptimized_trips: RefCell<WordMap<usize, u32>>,
    /// The random state (xorshift64*).
    pub(crate) rng: Cell<u64>,
    /// The recorder and assembler, once registered.
    pub(crate) compiler: OnceCell<Box<dyn TraceCompiler>>,
    /// Recently entered anchors by address bits: the entry path's lookup without hashing.
    pub(crate) anchor_cache: RefCell<Vec<Option<CachedAnchor>>>,
    /// Recordings since the last scratch release (`release_scratch`).
    pub(crate) scratch_recordings: Cell<u32>,
    /// The original bytes of each linked parent exit, by `(trace << 32) | exit`, restored
    /// when the side trace is unlinked.
    pub(crate) exit_links: RefCell<WordMap<u64, Vec<Patch>>>,
    /// The retired roots of each anchor address: other traces may still jump into them until
    /// a new root at the anchor takes those links over ([`Engine::adopt_links`]) or a flush.
    pub(crate) superseded: RefCell<WordMap<usize, Vec<u32>>>,
    /// The runtime constants of the inline allocation fast path (jit-ir.md §3.6), set when
    /// the engine is installed for a thread.
    pub(crate) alloc_fast: Cell<Option<crate::asm::AllocFast>>,
    /// The fast-entry slot tables of loop anchors, by code object address: the code points at
    /// the table ([`Code::set_jit_loops`]) until the next flush.
    pub(crate) loop_slots: RefCell<WordMap<usize, LoopSlots>>,
    /// The recording in progress: its code object's address and its start pc.
    pub(crate) recording: Cell<Option<(usize, usize)>>,
    /// When the recording in progress began ([`crate::perf::now`]), for its marker span; 0
    /// without marker spans.
    pub(crate) recording_began: Cell<u64>,
    /// Flushes because an object a trace held died ([`WEAK_FLUSH_MAX`]).
    pub(crate) weak_flushes: Cell<u32>,
    /// Installs, aborts and compile time by code object address
    /// ([`JitEngine::code_counters`]); entries of dead code objects go in `sweep_weak`.
    pub(crate) code_counters: RefCell<WordMap<usize, CodeCounters>>,
    /// The code objects whose addresses may key engine or baseline state, by code address
    /// ([`Self::note_code`]); `sweep_weak` moves the dead ones to `dead_codes`.
    pub(crate) keyed_codes: RefCell<WordMap<usize, KeyedCode>>,
    /// Dead code objects whose state is still to be forgotten ([`Self::forget_dead_codes`]):
    /// the state was in use when the collector found them dead.
    pub(crate) dead_codes: RefCell<Vec<KeyedCode>>,
    /// The objects each trace depends on and the traces' validity cells (`crate::deps`).
    pub(crate) deps: crate::deps::Deps,
    /// The baseline tier (`--baseline`, docs/design/baseline-tier.md); its function-entry
    /// anchors are entries of `state.anchors` with [`BASELINE_ANCHOR`] as their trace.
    pub(crate) baseline: Option<crate::baseline::Tier>,
    /// The event queue and attached callbacks of `_jit` (`crate::introspect::events`).
    pub(crate) events: crate::introspect::events::Queue,
    /// The armed capture and its record (`crate::introspect::inline_ir`).
    pub(crate) capture: crate::introspect::inline_ir::Capture,
}

/// The trace id of an anchor that belongs to the baseline tier (a compiled function's entry):
/// no trace, never a link target.
pub(crate) const BASELINE_ANCHOR: u32 = u32::MAX;

/// Bytes written at a buffer offset of a trace's code.
pub(crate) type Patch = (usize, Vec<u8>);

/// Bytes of a root's entry that a jump written over it replaces (`jmp rel32`; one `b`): a
/// loop whose first instruction lies within them keeps its entry.
pub(crate) const ENTRY_PATCH_BYTES: usize = if cfg!(target_arch = "x86_64") { 5 } else { 4 };

/// Encodes a direct jump for patching committed trace code.
fn jump_patch(from: usize, target: usize) -> Result<[u8; ENTRY_PATCH_BYTES], crate::asm::AsmError> {
    #[cfg(target_arch = "aarch64")]
    {
        crate::asm::arm64::patch_fast_tail(from as u64, target as u64).map(u32::to_le_bytes)
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::asm::x64::patch_fast_tail(from as u64, target as u64)
    }
}

/// A code object and the fast-entry slot table of its loop anchors.
pub(crate) type LoopSlots = (Gc<Code>, Box<[Cell<*const EntrySlot>]>);

/// One slot of the anchor cache.
#[derive(Clone, Debug)]
pub(crate) struct CachedAnchor {
    pc: usize,
    saved: u8,
    target: AnchorTarget,
}

#[derive(Clone, Debug)]
pub(crate) enum AnchorTarget {
    Trace(Rc<Trace>),
    Baseline,
    Armed,
}

impl core::fmt::Debug for Engine {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Engine")
            .field("options", &self.options)
            .field("stats", &self.stats())
            .field("running", &self.running())
            .finish_non_exhaustive()
    }
}

/// Registers an engine for `vm` when its configuration asks for one; true when it did.
///
/// `--jit=on` and `--jit-stress` ask for one. It gets the trace recorder
/// ([`crate::record::TraceRecorder`]) and the host's assembler ([`crate::compile::Compiler`]).
pub fn install(vm: &mut VmThread) -> bool {
    install_with(vm, Some(Box::new(crate::compile::Compiler)))
}

/// Registers an engine with the trace recorder but no assembler; true when it registered one.
///
/// As [`install`], the configuration decides. Finished recordings stay with the recorder
/// (`TraceRecorder::take_finished`), for tests of the recorder.
pub fn install_without_backend(vm: &mut VmThread) -> bool {
    install_with(vm, None)
}

/// Registers an engine whose recorder hands finished traces to `backend`.
fn install_with(vm: &mut VmThread, backend: Option<Box<dyn crate::record::Backend>>) -> bool {
    crate::introspect::register(vm);
    let config = vm.config();
    crate::perf::init(config.jit_perf);
    let tracing = config.jit || config.jit_stress;
    let baseline = crate::baseline::Tier::new(vm);
    if !tracing && baseline.is_none() {
        return false;
    }
    let mut engine = Engine::new(config);
    engine.baseline = baseline;
    if engine.options.stress {
        engine.dump_trace(format_args!("stress seed {}", engine.options.seed));
    }
    let (function_version, function_watch) = vm.function_creation_words();
    engine.alloc_fast.set(Some(crate::asm::AllocFast {
        heap: core::ptr::from_ref(vm.rt.heap()),
        tuple_type: vm.rt.ty(objects::BuiltinType::Tuple).as_ptr().addr() as u64,
        list_type: vm.rt.ty(objects::BuiltinType::List).as_ptr().addr() as u64,
        dict_type: vm.rt.ty(objects::BuiltinType::Dict).as_ptr().addr() as u64,
        function_type: vm.rt.ty(objects::BuiltinType::Function).as_ptr().addr() as u64,
        dunder_name: vm.rt.name(objects::Name::DunderName).to_bits(),
        function_version: function_version.addr() as u64,
        function_watch: function_watch.addr() as u64,
    }));
    // Without `--jit` the engine serves only the baseline tier: no recorder, so no trip
    // starts a recording.
    if tracing {
        if backend.is_none() {
            // Nothing installs a trace: a loop nest's recording would never cover its loops.
            let mut knobs = engine.options.knobs();
            knobs.nonest = true;
            engine.options.set_knobs(knobs);
        }
        let recorder = crate::record::TraceRecorder::default();
        if let Some(backend) = backend {
            let _ = recorder.set_backend(backend);
        }
        let _ = engine.set_compiler(Box::new(recorder));
    }
    vm.rt.set_jit_dep_hook(crate::deps::on_change);
    vm.set_jit_engine(Box::new(engine));
    true
}

impl Engine {
    /// An engine with the options of `config`, no traces and no compiler.
    pub fn new(config: &VmConfig) -> Self {
        let options = Options::new(config);
        Self {
            rng: Cell::new(options.seed | 1),
            options,
            state: RefCell::new(State {
                traces: Vec::new(),
                first_id: 1,
                anchors: WordMap::default(),
                penalties: Penalties::new(),
                blacklist: HashSet::default(),
                retires: WordMap::default(),
                retrains: WordMap::default(),
                short_loops: HashSet::default(),
                deferred: HashSet::default(),
                nests: HashSet::default(),
                no_nest: HashSet::default(),
                failed_inner: WordMap::default(),
                no_apart: HashSet::default(),
                sibling_exits: HashSet::default(),
                siblings: WordMap::default(),
                sibling_tries: WordMap::default(),
                handed: WordMap::default(),
                nest_waits: WordMap::default(),
                prompt: HashSet::default(),
                armed: WordMap::default(),
                stalled_stitches: HashSet::default(),
                side_installs: 0,
                productive: HashSet::default(),
                failures: WordMap::default(),
                barren: HashSet::default(),
                link_targets: 0,
                unprofitable: WordMap::default(),
                left: WordMap::default(),
                watched: WordMap::default(),
                import_waits: WordMap::default(),
                first_waits: HashSet::default(),
                trip_clock: WordMap::default(),
                mcode: None,
                mcode_failed: false,
                stats: Stats::default(),
            }),
            head_margin: Cell::new(0),
            recording_allowed: Cell::new(true),
            generation: RefCell::new(Rc::default()),
            retired: RefCell::new(Vec::new()),
            parked: Cell::new(0),
            flush_pending: Cell::new(false),
            sibling_recording: Cell::new(None),
            area_full: Cell::new(false),
            caller_hits: RefCell::new(WordMap::default()),
            unoptimized_trips: RefCell::new(WordMap::default()),
            compiler: OnceCell::new(),
            anchor_cache: RefCell::new(vec![None; ANCHOR_CACHE]),
            scratch_recordings: Cell::new(0),
            exit_links: RefCell::new(WordMap::default()),
            superseded: RefCell::new(WordMap::default()),
            alloc_fast: Cell::new(None),
            loop_slots: RefCell::new(WordMap::default()),
            recording: Cell::new(None),
            recording_began: Cell::new(0),
            weak_flushes: Cell::new(0),
            code_counters: RefCell::new(WordMap::default()),
            keyed_codes: RefCell::new(WordMap::default()),
            dead_codes: RefCell::new(Vec::new()),
            deps: crate::deps::Deps::new(),
            baseline: None,
            events: crate::introspect::events::Queue::default(),
            capture: crate::introspect::inline_ir::Capture::default(),
        }
    }

    /// The engine registered for `vm`, if it is an [`Engine`].
    ///
    /// # Safety
    /// The caller does not drop `vm`'s interpreter or replace its engine while using the result.
    pub unsafe fn of<'a>(vm: &VmThread) -> Option<&'a Self> {
        let engine = vm.jit_engine_ptr()?;
        // SAFETY: a registered engine is a live box owned by the interpreter (caller contract).
        unsafe { &*engine.as_ptr() }.as_any().downcast_ref()
    }

    /// Registers the recorder and assembler; the one already registered keeps its place.
    pub fn set_compiler(
        &self,
        compiler: Box<dyn TraceCompiler>,
    ) -> Result<(), Box<dyn TraceCompiler>> {
        self.compiler.set(compiler)
    }

    /// The registered recorder and assembler, if any.
    pub fn compiler(&self) -> Option<&dyn TraceCompiler> {
        self.compiler.get().map(|compiler| &**compiler)
    }

    /// Widens the margin collections clear above the mark to a side-trace head's `extent`,
    /// before its code can run.
    pub fn note_head_extent(&self, extent: u32) {
        if extent > self.head_margin.get() {
            self.head_margin.set(extent);
        }
    }

    /// The runtime constants of the inline allocation fast path (`None` before installation).
    pub const fn alloc_fast(&self) -> Option<crate::asm::AllocFast> {
        self.alloc_fast.get()
    }

    /// The options.
    pub const fn options(&self) -> &Options {
        &self.options
    }

    /// Whether to build listings: printing, assembly retention, or profiler hooks.
    pub fn wants_listings(&self) -> bool {
        self.options.dump() & (JIT_DUMP_ASM | JIT_DUMP_BC) != 0
            || self.options.retain() & JIT_DUMP_ASM != 0
            || crate::perf::enabled()
    }

    /// Publishes the listing of the installed trace `id` ([`crate::listing::publish`]) and
    /// keeps it with the trace (`crate::crash` reads it).
    pub fn publish_listing(&self, id: u32, listing: crate::listing::Listing) {
        let Some(trace) = self.trace(id) else {
            return;
        };
        // SAFETY: the trace's code was committed at `[start, start + len)` and stays mapped
        // until the area is flushed, which cannot happen during this call.
        let bytes = unsafe { core::slice::from_raw_parts(trace.start, trace.len) };
        crate::listing::publish(&listing, bytes, self.options.dump());
        let _ = trace.listing.set(listing);
    }

    /// The installed traces of the current generation in id order and the event counters;
    /// `None` while the state is mutably borrowed (`crate::crash`, which may run in the middle
    /// of an install).
    pub(crate) fn try_traces(&self) -> Option<(Vec<Rc<Trace>>, Stats)> {
        let state = self.state.try_borrow().ok()?;
        Some((state.traces.clone(), state.stats))
    }

    /// The traces of the retired generations still kept for their running entries; `None`
    /// while those are mutably borrowed (`crate::crash`).
    pub(crate) fn try_retired_traces(&self) -> Option<Vec<Rc<Trace>>> {
        let retired = self.retired.try_borrow().ok()?;
        Some(
            retired
                .iter()
                .flat_map(|generation| generation.traces.iter().cloned())
                .collect(),
        )
    }

    /// The recording in progress: its code object's address and its start pc's address.
    pub(crate) const fn recording(&self) -> Option<(usize, usize)> {
        self.recording.get()
    }

    /// Ends the marker span of the recording in progress, named `name()`.
    fn mark_recording(&self, name: impl FnOnce() -> String) {
        let began = self.recording_began.replace(0);
        if began != 0 {
            crate::perf::span(began, &name());
        }
    }

    /// The event counters so far.
    pub fn stats(&self) -> Stats {
        self.state.borrow().stats
    }

    /// The dependency table (`crate::deps`).
    pub const fn deps(&self) -> &crate::deps::Deps {
        &self.deps
    }

    /// Invalidates the traces that depend on the object at address `object`, which changed
    /// (`crate::deps`): their validity cells fail; a root trace's anchor is unpatched and
    /// re-armed with a penalty (no retirement is counted), and the entry of a root without a
    /// loop (whose recording relied on that) jumps to its exit 0; a side trace is unlinked
    /// from its parent exit, which may grow a new side trace. An entry that cannot be patched
    /// flushes every trace. A change of a dict that keeps its entries (`change`: an append, a
    /// key's attributes) invalidates only the traces that relied on its key set, not those
    /// that load its entries (`crate::deps::LAYOUT`).
    pub(crate) fn invalidate(&self, object: usize, change: objects::JitDepChange) {
        for id in self.deps.take_change(object, change) {
            let Some(trace) = self.trace(id) else {
                continue;
            };
            self.count(|stats| &mut stats.invalidated);
            self.dump_trace(format_args!("invalidate trace {id}: a dependency changed"));
            if trace.parent.is_some() {
                if !self.unlink_side(&trace, false) {
                    self.dump_event(format_args!(
                        "flush (invalidated side trace {id} cannot be unlinked)"
                    ), || Event::Flush {
                        reason: format!("invalidated side trace {id} cannot be unlinked"),
                        traces: self.state.borrow().traces.len(),
                    });
                    self.release_all();
                    self.count(|stats| &mut stats.flushes);
                    return;
                }
                continue;
            }
            if !self.patch_entry_exit(&trace) {
                self.dump_event(format_args!(
                    "flush (the entry of invalidated trace {id} cannot be patched)"
                ), || Event::Flush {
                    reason: format!("the entry of invalidated trace {id} cannot be patched"),
                    traces: self.state.borrow().traces.len(),
                });
                self.release_all();
                self.count(|stats| &mut stats.flushes);
                return;
            }
            let pc = trace.code.at(trace.anchor).addr();
            let entry = {
                let mut state = self.state.borrow_mut();
                match state.anchors.get(&pc) {
                    Some(entry) if entry.trace == id => state.anchors.remove(&pc),
                    _ => None,
                }
            };
            let Some(entry) = entry else {
                continue;
            };
            self.forget_anchor(pc);
            unpatch_anchor(entry.code, entry.offset, entry.saved);
            self.unpublish_slot(&trace);
            // Its entry jumps to its exit 0 now: the links into it leave there (through a
            // fast exit block from the next one on), until the anchor's next root adopts them
            // as it adopts a retired root's (`adopt_links`).
            self.superseded.borrow_mut().entry(pc).or_default().push(id);
            self.release_anchor_exits(&trace);
            let random = self.random();
            let penalty = {
                let mut state = self.state.borrow_mut();
                let penalty = state
                    .penalties
                    .penalize(pc, crate::deps::DEP_CHANGED, random);
                if penalty == Penalty::Blacklist {
                    state.blacklist.insert(pc);
                    state.stats.blacklisted += 1;
                }
                penalty
            };
            let count = match penalty {
                Penalty::Rearm(count) => count,
                Penalty::Blacklist => u16::MAX,
            };
            self.park(trace.code, trace.kind, trace.anchor, count);
            if penalty == Penalty::Blacklist {
                self.unlink_blacklisted_tails(pc);
            }
        }
    }

    /// A closed numeric region occupies a loop only while no recording is requested.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn js_region_allowed(&self, vm: &VmThread, code: Gc<Code>) -> bool {
        let config = vm.config();
        vm.baseline_allowed
            && self.recording_allowed.get()
            && !self.flush_pending.get()
            && self.recording.get().is_none()
            && !self.options.stress
            && !config.baseline_stress
            && !config.gc_stress
            && config.gc_at.is_none()
            && !config.js_keep_dead_locals
            && config.thread_stress.is_none()
            && config.quicken != vm::state::Quicken::DeoptStress
            && config.record == vm::state::Record::Off
            && !self.capture.wants(code)
            && !self.events.active()
            && self.options.retain() == 0
            && self.options.dump() & (vm::state::JIT_DUMP_IR | JIT_DUMP_ASM | JIT_DUMP_BC) == 0
            && !code.jit_policy().contains(JitPolicy::MANAGED_LOOP_TRACES)
    }

    /// The baseline tier, when `--baseline` asked for one.
    pub const fn baseline(&self) -> Option<&crate::baseline::Tier> {
        self.baseline.as_ref()
    }

    /// A function-entry trip of `code` with the baseline tier on: compiles it and makes its
    /// entry the tier's anchor (design §9.1). True when the code runs baseline code from now
    /// on (compiled now or before); false leaves the trip to the trace policy.
    fn baseline_trip(
        &self,
        vm: &VmThread,
        tier: &crate::baseline::Tier,
        code: Gc<Code>,
        base: *mut Value,
    ) -> bool {
        self.note_code(code);
        self.reclaim_baseline(vm, tier);
        let pc = code.at(0).addr();
        if self.flush_pending.get() {
            return false;
        }
        let anchored = self
            .state
            .borrow()
            .anchors
            .get(&pc)
            .map(|anchor| anchor.trace == BASELINE_ANCHOR);
        if let Some(baseline) = anchored {
            if baseline && self.compiler.get().is_none() {
                // Nothing else wants this counter's trips: they only cost the compiled code.
                // SAFETY: the counter lives in the code's K block, which lives as long as it.
                unsafe { *code.entry_counter() = u16::MAX };
            }
            return baseline;
        }
        // SAFETY: the entry trip passes the running frame of `code`.
        let Some(slot) = (unsafe { tier.compile_entry(self, code, base) }) else {
            // SAFETY: the counter lives in the code's K block, which lives as long as it.
            unsafe { *code.entry_counter() = tier.refused_entries() };
            return false;
        };
        let Ok(saved) = patch_anchor(code, 0, AnchorKind::Entry) else {
            return false;
        };
        self.state.borrow_mut().anchors.insert(
            pc,
            AnchorEntry {
                trace: BASELINE_ANCHOR,
                code,
                offset: 0,
                saved,
            },
        );
        self.forget_anchor(pc);
        code.set_jit_entry(slot);
        self.baseline_reentry(tier, code);
        true
    }

    /// A body-entry anchor keeps the baseline floor and the entry trace independent:
    /// the interpreter executes ENTER (so it can record), and an entry trace still owns
    /// word zero. A trace at word one, e.g. a loop, also takes precedence.
    fn install_floor(&self, vm: &VmThread, tier: &crate::baseline::Tier, code: Gc<Code>) -> bool {
        self.note_code(code);
        if !self.recording_allowed.get() || self.flush_pending.get() || code.canon().len() < 2 {
            return false;
        }
        self.reclaim_baseline(vm, tier);
        let fresh = !tier.is_compiled(code);
        if !fresh && self.state.borrow().anchors.contains_key(&code.at(1).addr()) { return false; }
        let Some(slot) = tier.floor_slot(self, code) else { return false };
        if !self.state.borrow().anchors.contains_key(&code.at(1).addr()) {
            self.baseline_anchor(code, 1, slot);
        }
        if fresh { self.baseline_reentry(tier, code); }
        fresh
    }

    /// A loop trip of the header at word `offset` of `code` that started no recording: the
    /// running frame and later arrivals move to baseline code at the header (design §9.2)
    /// through a `JLOOP` anchor with the tier's OSR slot.
    fn baseline_osr(&self, vm: &VmThread, tier: &crate::baseline::Tier, code: Gc<Code>, offset: u32) {
        self.note_code(code);
        self.reclaim_baseline(vm, tier);
        let pc = code.at(offset).addr();
        if self.flush_pending.get() {
            return;
        }
        if self.state.borrow().anchors.contains_key(&pc) {
            self.park_baseline_loop(code, offset);
            return;
        }
        let Some(slot) = tier.osr_slot(self, code, offset) else {
            self.park_baseline_loop(code, offset);
            return;
        };
        self.baseline_anchor(code, offset, slot);
        self.baseline_reentry(tier, code);
    }

    /// Parks the hot counter of the loop header at word `offset` of `code` when the engine
    /// does not trace it (`--jit=off`, or a blacklisted header): the tier anchored or refused
    /// the loop, and further trips would only cost every thousandth back edge a service call.
    fn park_baseline_loop(&self, code: Gc<Code>, offset: u32) {
        if self.compiler.get().is_none() || self.gave_up_root(code, code.at(offset)) {
            // SAFETY: the counter lives in the code's K block, which lives as long as it.
            unsafe { *code.loop_counter(offset) = u16::MAX };
        }
    }

    /// Anchors the tier's entry slot `slot` at word `offset` of `code` (a loop header or a
    /// re-entry point), unless the word cannot carry an anchor.
    fn baseline_anchor(&self, code: Gc<Code>, offset: u32, slot: *const EntrySlot) {
        let pc = code.at(offset).addr();
        let Ok(saved) = patch_baseline_anchor(code, offset) else {
            return;
        };
        self.state.borrow_mut().anchors.insert(
            pc,
            AnchorEntry {
                trace: BASELINE_ANCHOR,
                code,
                offset,
                saved,
            },
        );
        self.forget_anchor(pc);
        let mut tables = self.loop_slots.borrow_mut();
        let (_, table) = tables.entry(code.as_ptr().addr()).or_insert_with(|| {
            let len = code.jit_slots_len();
            let table: Box<[Cell<*const EntrySlot>]> =
                (0..len).map(|_| Cell::new(core::ptr::null())).collect();
            code.set_jit_loops(table.as_ptr(), len);
            (code, table)
        });
        table[code.jit_slot_index(code.at(offset))].set(slot);
    }

    /// Publishes baseline slots at call returns and JS suspension continuations,
    /// leaving any installed trace in control of its boundary.
    pub(crate) fn baseline_reentry(&self, tier: &crate::baseline::Tier, code: Gc<Code>) {
        self.note_code(code);
        if self.flush_pending.get() {
            return;
        }
        use crate::baseline::Reentry;
        for point in tier.reentry_points(code) {
            let offset = point.offset();
            if self
                .state
                .borrow()
                .anchors
                .contains_key(&code.at(offset).addr())
            {
                continue;
            }
            let slot = match point {
                Reentry::Return(_) => tier.osr_slot(self, code, offset),
                Reentry::Resume(_) => tier.resume_slot(code, offset),
            };
            if let Some(slot) = slot {
                self.baseline_anchor(code, offset, slot);
            }
        }
    }

    fn reclaim_baseline(&self, vm: &VmThread, tier: &crate::baseline::Tier) {
        tier.release_pending();
        if let Some(window) = tier.cold_window() {
            self.dump_trace(format_args!("evict baseline (machine-code area full): {} bytes", window.len()));
            self.release_baseline(vm, Some(window));
        }
    }

    /// Unpatch all baseline anchors before retiring the area. Running and parked
    /// activations retain the old records and code until their last return.
    fn release_baseline(&self, vm: &VmThread, window: Option<core::ops::Range<usize>>) {
        let Some(tier) = &self.baseline else {
            return;
        };
        let anchors: Vec<AnchorEntry> = {
            let mut state = self.state.borrow_mut();
            state.anchors.extract_if(|_, anchor| {
                anchor.trace == BASELINE_ANCHOR && window.as_ref().is_none_or(|w| tier.in_window(anchor.code, w))
            }).map(|(_, anchor)| anchor).collect()

        };
        for anchor in anchors {
            let at = anchor.code.at(anchor.offset);
            self.forget_anchor(at.addr());
            unpatch_anchor(anchor.code, anchor.offset, anchor.saved);
            if window.is_some() && anchor.offset == 0 {
                // The old compiled caller may have parked this entry at u16::MAX.
                // SAFETY: the collected anchor retains the code and its counter.
                unsafe { *anchor.code.entry_counter() = tier.entry_threshold };
            }
            if window.is_some() && anchor.code.loops().binary_search(&anchor.offset).is_ok() {
                let threshold = vm::hot::scaled(vm, vm::hot::rearm(vm.config(), true));
                // SAFETY: a collected anchor keeps its code and backedge counter live.
                unsafe { *anchor.code.loop_counter(anchor.offset) = threshold };
            }
            if anchor.offset != 0
                && let Some((_, table)) = self.loop_slots.borrow().get(&anchor.code.as_ptr().addr())
            {
                table[anchor.code.jit_slot_index(at)].set(core::ptr::null());
            }
        }
        tier.retire(window);
    }

    /// The installed trace `id`.
    pub fn trace(&self, id: u32) -> Option<Rc<Trace>> {
        self.state.borrow().trace(id).cloned()
    }

    /// The trace anchored at word `offset` of `code`, if one is installed (an armed stitch
    /// anchor has none).
    pub fn trace_at(&self, code: Gc<Code>, offset: u32) -> Option<u32> {
        let pc = code.at(offset).addr();
        self.state
            .borrow()
            .anchors
            .get(&pc)
            .map(|anchor| anchor.trace)
            .filter(|&trace| trace != 0 && trace != BASELINE_ANCHOR)
    }

    /// Whether the instruction at `pc` of `caller` is a `CALL` that runs another function with
    /// an entry trace: its callee in the frame at `base`, a bound method's function, or the
    /// function a JS reference call (`Intrinsic::JsReferenceCall`) forwards to. A call of
    /// `caller` itself is not one: recursion has its own links (jit.md §14.1).
    ///
    /// # Safety
    /// `pc` is an instruction start of the code running in the live frame at `base`, whose
    /// slots are written.
    unsafe fn calls_traced_entry(&self, vm: &VmThread, caller: Gc<Code>, pc: *const Ins, base: *mut Value) -> bool {
        // SAFETY: caller contract.
        let word = unsafe { pc.read() };
        let byte = word.op_byte();
        let op = if vm::jit_api::is_anchor(byte) {
            self.saved_byte(pc).and_then(Op::from_u8)
        } else {
            Op::from_u8(byte)
        };
        let Some(slot) = word.b().checked_sub(2).filter(|_| op.map(Op::canonical) == Some(Op::CALL)) else {
            return false;
        };
        // SAFETY: a verified `CALL`'s callee register and argument window lie in its frame.
        let callee = unsafe { base.add(slot).read() };
        let callee = if word.c() >= 2 && callee == vm.intrinsic(compiler::Intrinsic::JsReferenceCall) {
            // SAFETY: as above; the window has the function first.
            unsafe { base.add(word.b()).read() }
        } else {
            Gc::<objects::descr::BoundMethod>::downcast(callee).map_or(callee, |method| method.function())
        };
        Gc::<Function>::exact(callee).is_some_and(|function| {
            function.code() != caller
                && self
                    .trace_at(function.code(), 0)
                    .and_then(|id| self.trace(id))
                    .is_some_and(|entry| entry.kind == AnchorKind::Entry)
        })
    }

    /// A live root loop at word `offset` of `code` other than the root `root`: the trace
    /// anchored there or the anchor's sibling root ([`Self::sibling_tail`]).
    pub(crate) fn sibling_of(&self, code: Gc<Code>, offset: u32, root: u32) -> Option<u32> {
        let pc = code.at(offset).addr();
        let sibling = self.state.borrow().siblings.get(&pc).copied();
        self.trace_at(code, offset).into_iter().chain(sibling).find(|&id| {
            id != root
                && self.deps.valid(id)
                && self.trace(id).is_some_and(|trace| {
                    trace.parent.is_none() && trace.kind == AnchorKind::Loop && !trace.generation.retired.get()
                })
        })
    }

    /// The trace the tail of the recording `start` links to when it stops at word `offset` of
    /// its root frame (docs/contracts/jit.md §14): the trace anchored there; for a side trace
    /// of a sibling exit ([`Self::note_sibling_exit`]) back at its root's anchor, the
    /// anchor's other root, if any (else the tail exits there, [`Self::sibling_tail`]).
    pub(crate) fn stop_target(&self, start: &TraceStart, offset: u32) -> Option<u32> {
        if let Some(parent) = start.parent
            && self.state.borrow().sibling_exits.contains(&(parent.trace, parent.exit))
            && let Some(parent) = self.trace(parent.trace)
            && parent.root().code == start.code
            && parent.root().anchor == offset
        {
            return self.sibling_of(start.code, offset, parent.root().id);
        }
        self.trace_at(start.code, offset)
    }

    /// Notes exit `exitno` of the root loop `trace` as a sibling exit when it is hot, leaves
    /// in the pre-roll inside the loop and rejects most entries: the passes it rejects run a
    /// guard on a value the loop does not change (`matchRows` recorded at a blank row, whose
    /// blank test fails for every pass over another row). Its side trace stops at the anchor
    /// instead of linking back into the root that rejects them, and a sibling root recorded
    /// there on such a pass ([`Self::sibling_tail`]) loops over them.
    fn note_sibling_exit(&self, trace: &Trace, exitno: u32, snapshot: &crate::trace::ExitSnapshot, count: u32) {
        if trace.parent.is_some()
            || trace.kind != AnchorKind::Loop
            || trace.tail.get().is_some()
            || !snapshot.preroll
            || snapshot.kind != ExitKind::Guard
            || !snapshot.frames.is_empty()
            || !snapshot.generators.is_empty()
            || snapshot.pc == trace.anchor
            || u64::from(count).saturating_mul(2) <= trace.all_entries()
            || self.options.knobs().noside
        {
            return;
        }
        let inside = loop_latch(trace.code, trace.anchor).is_some_and(|latch| snapshot.pc <= latch);
        if inside && self.state.borrow_mut().sibling_exits.insert((trace.id, exitno)) {
            self.dump_trace(format_args!("sibling exit {exitno} of trace {}", trace.id));
        }
    }

    /// The tail of the side trace `side` of a sibling exit of `root` ran at the root's anchor,
    /// the loop frame restored: the pass is one the root rejects. With a sibling root there
    /// now, the side trace is unlinked, so the exit records it again and links its tail to
    /// that root; without, a sibling root is recorded from this pass, once or twice per anchor
    /// (`SIBLING_TRIES`). It is not anchored: only these tails enter it.
    fn sibling_tail(&self, vm: &mut VmThread, side: &Trace, root: &Trace) {
        if self.sibling_of(root.code, root.anchor, root.id).is_some() {
            self.unlink_side(side, false);
            return;
        }
        let pc = root.code.at(root.anchor);
        if self.state.borrow().sibling_tries.get(&pc.addr()).is_some_and(|&tries| tries >= SIBLING_TRIES) {
            // No sibling root here: the exit is an ordinary one again, its side trace
            // recorded anew to link back into the root.
            if let Some(parent) = side.parent {
                self.state.borrow_mut().sibling_exits.remove(&(parent.trace, parent.exit));
            }
            self.unlink_side(side, false);
            return;
        }
        if vm.jit_local.inhibited.get()
            || self.flush_pending.get()
            || self.recording.get().is_some()
            || !self.recording_allowed.get()
        {
            return;
        }
        let Some(compiler) = self.compiler.get() else {
            return;
        };
        if compiler.record_sink().is_some() {
            return;
        }
        let Some(latch) = loop_latch(root.code, root.anchor) else {
            return;
        };
        let apart = {
            let mut state = self.state.borrow_mut();
            *state.sibling_tries.entry(pc.addr()).or_insert(0) += 1;
            !state.no_apart.contains(&pc.addr())
        };
        let start = TraceStart {
            code: root.code,
            kind: AnchorKind::Loop,
            anchor: root.anchor,
            pc,
            latch: root.code.at(latch),
            base: vm.rt.thread().base,
            parent: None,
            seed_generators: false,
            nest: false,
            apart,
        };
        self.sibling_recording.set(Some((pc.addr(), root.id)));
        self.count(|stats| &mut stats.starts);
        self.dump_event(
            format_args!("start sibling of trace {} at pc {}", root.id, root.anchor),
            || Event::Start {
                code: start.code, pc: start.anchor, trace_kind: "loop", parent: None,
            },
        );
        self.began_recording(&start);
        if let Err(reason) = compiler.start(self, vm, &start) {
            self.abort(&start, reason);
        }
    }

    /// Whether the recording `start` is a sibling root's ([`Self::sibling_tail`]).
    pub(crate) fn records_sibling(&self, start: &TraceStart) -> bool {
        start.parent.is_none() && self.sibling_recording.get().is_some_and(|(pc, _)| pc == start.pc.addr())
    }

    /// True when the loop anchored at `header` (a loop header in its code's execution copy)
    /// is known to be short: blacklisted, retired for short runs, or its recordings left the
    /// loop (LuaJIT `innerloopleft`: the latest one, or twice, after which it waits for a long
    /// activation, `LONG_LOOP_EDGES`); a recording may then unroll it instead of aborting or
    /// stopping at it.
    pub fn unroll_inner(&self, header: *const Ins) -> bool {
        let state = self.state.borrow();
        let pc = header.addr();
        state.blacklist.contains(&pc)
            || state.short_loops.contains(&pc)
            || state.left.get(&pc).is_some_and(|&left| left >= 2)
            || state
                .penalties
                .reason(pc)
                .is_some_and(|reason| reason.0 == "left the loop")
    }

    /// True when the loop anchored at `header` has a trace whose timed runs (at least
    /// [`SHORT_RUN_MIN_ENTRIES`]) average at most [`SHORT_INNER_NANOS`] plus 2 ns per IR
    /// instruction of the trace: a handful of iterations per entry, so a root recording of an
    /// enclosing loop may unroll it instead of aborting at its anchor.
    pub fn short_inner_trace(&self, header: *const Ins) -> bool {
        let trace = {
            let state = self.state.borrow();
            state
                .anchors
                .get(&header.addr())
                .and_then(|anchor| state.trace(anchor.trace).cloned())
        };
        trace.is_some_and(|trace| {
            let (runs, nanos) = trace.timed.get();
            // A handful of passes over its recorded path (modelled run times, `note_run`).
            let limit =
                SHORT_INNER_NANOS + 2 * u64::from(trace.work_before(None)) * TRACE_IR_PICOS / 1000;
            // (A loop in generator code leaves at each `YIELD`: its runs are short whatever
            // the loop's length.)
            trace.kind == AnchorKind::Loop
                && !trace.code.is_resumable()
                && runs >= SHORT_RUN_MIN_ENTRIES
                && nanos / runs <= limit
        })
    }

    /// The unroll of `inner` inside `outer` already produced a root with a hot exit
    /// inside that loop. A replacement root should link into it instead.
    pub(crate) fn failed_inner(&self, outer: *const Ins, inner: *const Ins) -> bool {
        self.state.borrow().failed_inner.get(&outer.addr()) == Some(&inner.addr())
    }

    /// The reason the last recording at the anchor at `pc` was given up for, while the anchor
    /// is penalized.
    pub(crate) fn last_abort(&self, pc: *const Ins) -> Option<Abort> {
        self.state.borrow().penalties.reason(pc.addr())
    }

    /// Whether the anchor at `pc` will never start a trace again.
    pub fn is_blacklisted(&self, pc: *const Ins) -> bool {
        self.state.borrow().blacklist.contains(&pc.addr())
    }

    /// Notes that `code`'s addresses (its own and its execution copy's words) may now key
    /// engine or baseline state, so that this state goes when the code dies (`sweep_weak`)
    /// instead of being inherited by the next code object allocated there. Every way into
    /// that state passes here first (trips, parks, stitches, side starts, baseline tier
    /// calls), which also forgets the state of codes found dead since.
    pub(crate) fn note_code(&self, code: Gc<Code>) {
        self.forget_dead_codes();
        let address = code.as_ptr().addr();
        // Never borrowed across a collection: `sweep_weak` always finds it free.
        let mut codes = self.keyed_codes.borrow_mut();
        codes.entry(address).or_insert_with(|| {
            let words = code.at(0).addr();
            KeyedCode { code: address, words, words_end: words + code.canon().len() * size_of::<Ins>() }
        });
    }

    /// Forgets the state of the dead code objects in `dead_codes`, unless the state is in use
    /// (then the next [`Self::note_code`] does).
    pub(crate) fn forget_dead_codes(&self) {
        let Ok(mut pending) = self.dead_codes.try_borrow_mut() else {
            return;
        };
        if pending.is_empty() {
            return;
        }
        let dead = DeadCodes::new(&pending);
        let (Ok(mut state), Ok(mut callers), Ok(mut trips)) = (
            self.state.try_borrow_mut(),
            self.caller_hits.try_borrow_mut(),
            self.unoptimized_trips.try_borrow_mut(),
        ) else {
            return;
        };
        if self.baseline.as_ref().is_some_and(|tier| !tier.forget_codes(|code| dead.holds_code(code))) {
            return;
        }
        state.forget_codes(&dead);
        callers.retain(|pc, _| !dead.holds_word(*pc));
        trips.retain(|pc, _| !dead.holds_word(*pc));
        pending.clear();
    }

    /// A barren code object cannot start another recording until a trace flush. Its hot
    /// sites must not park in the interpreter merely because that particular PC has not
    /// separately accumulated a blacklist entry.
    fn gave_up_root(&self, code: Gc<Code>, pc: *const Ins) -> bool {
        let state = self.state.borrow();
        state.blacklist.contains(&pc.addr()) || state.barren.contains(&code.as_ptr().addr())
    }

    /// Bytes of machine code committed.
    pub fn mcode_used(&self) -> usize {
        self.state
            .borrow()
            .mcode
            .as_ref()
            .map_or(0, McodeArea::used)
    }

    /// Finds the guarded native entry a loop or link poll can resume in the same native
    /// frame. Servicing the poll can run Python, change stack limits, or allow another thread
    /// to retire a root, unlink a side trace or flush the generation.
    fn poll_destination(
        &self,
        source: &Trace,
        (id, offset): (u32, u32),
        vm: &VmThread,
        base: *mut Value,
        link_changes: [u64; 4],
    ) -> Option<*const u8> {
        let th = vm.rt.thread();
        if th.base != base
            || vm.jit_local.inhibited.get()
            || self.flush_pending.get()
            || source.generation.retired.get()
        {
            return None;
        }
        let state = self.state.borrow();
        let dest = state.trace(id)?;
        let pc = dest.code.at(dest.anchor);
        if dest.anchor != offset || th.pc != pc {
            return None;
        }
        let mut child = source;
        while let Some(parent) = child.parent {
            let up = state.trace(parent.trace)?;
            if up.linked.get(parent.exit as usize)?.get() != child.id {
                return None;
            }
            child = up;
        }
        // A baked link can still reach an already-retired root. Follow it as-is unless
        // servicing the poll could have changed one of these roots or patched its entry.
        if state.stats.link_changes() != link_changes
            && (state.anchors.get(&pc.addr())?.trace != id
                || (child.id != id
                    && state
                        .anchors
                        .get(&child.code.at(child.anchor).addr())?
                        .trace
                        != child.id))
        {
            return None;
        }
        let (top, frames) = dest.floor.get();
        (base.wrapping_add(top as usize) <= th.stack_end
            && th.depth.saturating_add(frames) <= th.recursion_limit())
        .then_some(dest.entry)
    }

    fn exit_threshold(&self, trace: &Trace, exitno: u32) -> u32 {
        if trace.tail_unlinked.get() && trace.tail.get() == Some(exitno) {
            return self.options.hotexit().max(BLACKLIST_TAIL_WARMUP);
        }
        // Entry guards are judged after a short window: train their primary
        // alternative before that window can retire the entry as a mismatch.
        let entry_guard = trace.parent.is_none() && trace.kind == AnchorKind::Entry && exitno == 0;
        if self.baseline.is_some()
            && !self.options.stress
            && !entry_guard
            && trace.tail.get() != Some(exitno)
            && trace.code.has_flags(compiler::CodeFlags::JS)
        {
            self.options.hotexit().max(JS_GUARD_WARMUP)
        } else {
            self.options.hotexit()
        }
    }

    /// Try each eligible stub once, only after repeat use. Counters live with their trace
    /// so native entries in a retired generation never outlive their storage. An exit whose
    /// wide ints in `state` are big ints gets no block: the block would leave each time.
    fn promote_exit(
        &self,
        trace: &Trace,
        exitno: u32,
        state: &ExitState,
        (count, hotexit): (u32, u32),
    ) -> bool {
        if !trace.pending_fast.borrow().contains(exitno)
            || trace.linked[exitno as usize].get() != 0
            || self.flush_pending.get()
        {
            return false;
        }
        trace.pending_fast.borrow_mut().remove(exitno);
        let snapshot = &trace.snapshots[exitno as usize];
        let big = |entry: &crate::trace::RestoreEntry| {
            entry.ty == crate::trace::BoxType::Wide
                // SAFETY: `state` is the exit handler's, with the trace's spill area live.
                && Value::int(unsafe { state.raw(entry.loc) }.cast_signed()).is_none()
        };
        if snapshot.entries.iter().any(big)
            || snapshot.generators.iter().any(|generator| generator.slots.iter().any(big))
        {
            return false;
        }
        let slots = trace.fast_slots.get_or_init(|| {
            (0..trace.snapshots.len()).map(|_| crate::trace::FastSlot::default()).collect()
        });
        let slot = &slots[exitno as usize];
        let Some((block, len, tail)) = self.state.borrow_mut().mcode.as_mut().and_then(|area| {
            crate::compile::install_fast(area, trace, exitno, &slot.counter).ok()
        }) else { return false };
        slot.tail.set(tail);
        slot.block.set((block.addr(), len));
        slot.counter.set(hotexit.saturating_sub(count).max(1));
        if trace.parent.is_some() {
            trace.root().side_bytes.update(|bytes| bytes + len);
        }
        self.dump_trace(format_args!("install fast exit {exitno} of trace {}, {len} bytes", trace.id));
        if self.wants_listings() {
            let listing = crate::listing::Listing::fast_exit(trace, exitno);
            // SAFETY: this was just committed, and the GIL excludes area mutation here.
            let bytes = unsafe { core::slice::from_raw_parts(block, len) };
            crate::listing::publish(&listing, bytes, self.options.dump());
        }
        true
    }

    /// Both slow dispatch and entry use this slot: fetching just the byte need not clone
    /// the trace, and entry need not probe the tables again to distinguish anchor kinds.
    fn anchor<T>(&self, pc: usize, read: impl FnOnce(&CachedAnchor) -> T) -> Option<T> {
        let mut cache = self.anchor_cache.borrow_mut();
        let slot = &mut cache[(pc >> 2) & (ANCHOR_CACHE - 1)];
        if let Some(hit) = slot && hit.pc == pc {
            return Some(read(hit));
        }
        cold_path();
        let state = self.state.borrow();
        let entry = state.anchors.get(&pc)?;
        let target = match entry.trace {
            0 => AnchorTarget::Armed,
            BASELINE_ANCHOR => AnchorTarget::Baseline,
            id => AnchorTarget::Trace(Rc::clone(state.trace(id)?)),
        };
        Some(read(slot.insert(CachedAnchor { pc, saved: entry.saved, target })))
    }

    /// Drops the anchor at address `pc` from the anchor cache (it changed or went away).
    pub(crate) fn forget_anchor(&self, pc: usize) {
        let slot = (pc >> 2) & (ANCHOR_CACHE - 1);
        let mut cache = self.anchor_cache.borrow_mut();
        if cache[slot].as_ref().is_some_and(|entry| entry.pc == pc) {
            cache[slot] = None;
        }
    }

    /// The machine-code area is full: flushes every trace and goes on compiling (LuaJIT's
    /// `lj_trace_flushall` on `maxmcode`). Hot code comes back within its loop's hotness
    /// count; there is no trace-count limit and no point after which compiling stops, so a
    /// long-lived program keeps a working set of traces (docs/contracts/jit.md §10.5
    /// "Capacity").
    pub(crate) fn full_flush(&self, why: &str) {
        self.area_full.set(false);
        // (The summary of the traces this flush drops, as the final flush prints its own.)
        self.dump_summary();
        let traces = self.event_trace_count();
        self.release_all();
        self.count(|stats| &mut stats.flushes);
        self.dump_event(format_args!("flush ({why})"), || Event::Flush { reason: why.to_owned(), traces });
    }

    /// Refuses an install beyond the `X2_JIT_TRACEMAX` / `X2_JIT_SIDEMAX` bisection limits.
    fn under_limits(&self, side: bool) -> Result<(), Abort> {
        let knobs = self.options.knobs();
        let state = self.state.borrow();
        if knobs
            .tracemax
            .is_some_and(|max| state.stats.installed >= max)
        {
            return Err(Abort("trace limit (X2_JIT_TRACEMAX)"));
        }
        if knobs
            .skiptrace
            .is_some_and(|skip| state.stats.installed + 1 == skip)
        {
            // Counted as installed, so the later installs keep their numbers.
            drop(state);
            self.count(|stats| &mut stats.installed);
            return Err(Abort("trace skipped (X2_JIT_SKIPTRACE)"));
        }
        if side && knobs.sidemax.is_some_and(|max| state.side_installs >= max) {
            return Err(Abort("side trace limit (X2_JIT_SIDEMAX)"));
        }
        Ok(())
    }

    /// How many traces above `trace` in its tree start at its start pc, one below the other
    /// (`START_CHAIN_MAX`).
    fn start_chain(&self, trace: &Rc<Trace>) -> usize {
        let mut chain = 0;
        let mut below = Rc::clone(trace);
        while let Some(up) = below.parent.and_then(|up| self.trace(up.trace))
            && up.code == below.code
            && up.anchor == below.anchor
        {
            chain += 1;
            below = up;
        }
        chain
    }

    /// Makes the entry of the invalidated root `trace` jump to its exit stub 0, so links from
    /// other traces into it (and its own recursion links) leave there (`crate::deps`). Exit 0
    /// is the recording's first snapshot, before any code: it resumes at the start (word 1 of
    /// an entry trace, whose entry performs `ENTER`), or a little later when the recording
    /// folded the first instructions into constants (a stitch trace's `LOAD_CONST`). False
    /// when it restores anything but constants, or the code cannot be patched.
    fn patch_entry_exit(&self, trace: &Trace) -> bool {
        let restores = trace.snapshots.first().is_none_or(|exit0| {
            !exit0
                .entries
                .iter()
                .all(|entry| matches!(entry.loc, crate::trace::Loc::Const(_)))
                || !exit0.frames.is_empty()
                || !exit0.sunk.is_empty()
                || !exit0.generators.is_empty()
                || !exit0.stores.is_empty()
        });
        if restores {
            return false;
        }
        self.redirect_entry(trace, trace.start.wrapping_add(trace.exit_stubs))
    }

    /// Writes a jump to `target` over the entry of the root `trace` (`ENTRY_PATCH_BYTES`).
    /// False when the target is out of range or the code cannot be patched.
    fn redirect_entry(&self, trace: &Trace, target: *const u8) -> bool {
        let Ok(bytes) = jump_patch(trace.entry.addr(), target.addr()) else {
            return false;
        };
        let mut state = self.state.borrow_mut();
        let Some(area) = state.mcode.as_mut() else {
            return false;
        };
        let Ok(mut guard) = area.patch() else {
            return false;
        };
        guard.write(trace.entry.cast_mut(), &bytes).is_ok()
    }

    /// Cuts the links into the retired root `trace`: its entry jumps to its exit 0, so a trace
    /// whose tail links into it (a stitch or side trace at its anchor, a call or return link,
    /// its own recursion) leaves there with the state the link wrote, instead of running a
    /// tree whose runs end in exits that cost more than interpreting. Those exits restore and
    /// continue without counting or growing anything ([`Trace::entry_cut`]). Nothing happens
    /// when the trace was not retired, a loop's back edge lands in its entry, or its exit 0
    /// restores more than constants: the links then keep running its code.
    pub(crate) fn cut_entry(&self, trace: &Trace) {
        let pc = trace.code.at(trace.anchor).addr();
        let retired = self
            .superseded
            .borrow()
            .get(&pc)
            .is_some_and(|roots| roots.contains(&trace.id));
        if !retired || trace.entry_link.get().is_none() || !self.patch_entry_exit(trace) {
            return;
        }
        trace.entry_cut.set(true);
        self.count(|stats| &mut stats.links_cut);
        self.dump_trace(format_args!("cut the links into trace {}", trace.id));
    }

    /// Turns same-frame links to these retired roots back into counted exits.
    fn unlink_blacklisted_tails(&self, pc: usize) {
        let superseded = self.superseded.borrow();
        let Some(roots) = superseded.get(&pc) else { return };
        let mut state = self.state.borrow_mut();
        let State { traces, mcode, .. } = &mut *state;
        let Some(area) = mcode.as_mut() else { return };
        let Ok(mut patch) = area.patch() else { return };
        let knobs = self.options.knobs();
        let hotexit = self.options.hotexit().max(BLACKLIST_TAIL_WARMUP);
        for source in traces {
            if let Some(exitno) = source.tail.get()
                && let Some(target) = source.link_poll_target.get()
                && roots.contains(&target)
                && let Some(poll) = source.layout.get().and_then(|layout| layout.stop_link_poll)
            {
                let index = exitno as usize;
                let from = source.start.wrapping_add(poll);
                let stub = source.start.addr() + source.exit_stubs + index * crate::target::EXIT_STUB_BYTES;
                // The poll takes this same exit before the tail overwrites any live values.
                if let Ok(bytes) = jump_patch(from.addr(), stub)
                    && patch.write(from.cast_mut(), &bytes).is_ok()
                {
                    source.link_poll_target.set(None);
                    source.self_link.set(false);
                    if !knobs.nofast
                        && knobs.fastmax.is_none_or(|max| u64::from(source.id) <= max)
                        && crate::compile::fast_eligible(&source.snapshots[index], ExitKind::Guard)
                    {
                        source.pending_fast.borrow_mut().insert(exitno);
                    }
                    source.tail_unlinked.set(true);
                    source.exit_counts[index].set(0);
                    source.hot_clock[index].set(self.allocated());
                    self.dump_trace(format_args!(
                        "unlink tail {exitno} of trace {} from trace {target}", source.id
                    ));
                }
            }
            if let Some(slots) = source.fast_slots.get() {
                for (index, slot) in slots.iter().enumerate() {
                    if slot.tail.get() == 0 {
                        continue;
                    }
                    let Some((target, original)) = slot.loop_link.get() else { continue };
                    if !roots.contains(&target) {
                        continue;
                    }
                    if patch.write(slot.tail.get() as *mut u8, &original).is_err() {
                        continue;
                    }
                    slot.loop_link.set(None);
                    slot.counter.set(hotexit);
                    let exitno = index as u32;
                    let is_tail = source.tail.get() == Some(exitno);
                    if is_tail {
                        source.tail_unlinked.set(true);
                    }
                    source.exit_counts[index].set(0);
                    source.hot_clock[index].set(self.allocated());
                    self.dump_trace(format_args!(
                        "unlink {} {exitno} of trace {} from trace {target}",
                        if is_tail { "tail" } else { "exit" },
                        source.id
                    ));
                }
            }
        }
    }

    /// Whether root `root` still holds its anchor (it is neither retired nor invalidated).
    fn holds_anchor(&self, root: &Trace) -> bool {
        self.state
            .borrow()
            .anchors
            .get(&root.code.at(root.anchor).addr())
            .is_some_and(|entry| entry.trace == root.id)
    }

    /// Whether exit `exitno` of `trace` resumes in its loop frame at its tree root's anchor
    /// (an entry root's entry guards included), not through its tail: the exits that take the
    /// slow path while the root holds the anchor, so that the interpreter runs the anchored
    /// instruction before the tree is entered there again (`decline_once`). Not a side
    /// trace's exit at its own start that made no progress (outside a `RETURN`): the start
    /// chain's give-up (`UNLINK_START_EXITS`) still counts those.
    fn back_at_anchor(trace: &Trace, exitno: u32) -> bool {
        let root = trace.root();
        trace.tail.get() != Some(exitno)
            && trace.code == root.code
            && trace.snapshots.get(exitno as usize).is_some_and(|snapshot| {
                snapshot.kind == ExitKind::Guard
                    && snapshot.frames.is_empty()
                    && snapshot.generators.is_empty()
                    && (snapshot.pc == root.anchor
                        || (trace.parent.is_none()
                            && trace.kind == AnchorKind::Entry
                            && exitno == 0))
                    && !(trace.parent.is_some()
                        && snapshot.pc == trace.anchor
                        && !trace.resumes_at_return(exitno))
            })
    }

    /// The anchor of root `root` no longer enters its tree (the root was retired or
    /// invalidated), but links into the root still run it (a caller's call or return link, a
    /// stitch tail, a side trace of another tree that ends at the anchor) until a new root of
    /// the anchor adopts them. The tree's exits back at that anchor need the slow path no more:
    /// the next entry attempt there runs the anchored instruction or enters the anchor's next
    /// root, never this tree. Each such exit a fast exit block can restore gets one at its next
    /// exit, which never comes back to the engine (`Engine::exit`). Without it every one of
    /// them was a slow exit for good: a retired loop entered through its links (72 k per
    /// lexer run at `TextStops.textLength`), an invalidated stitch (81 k at `askStartFrom`).
    fn release_anchor_exits(&self, root: &Trace) {
        let tree: Vec<Rc<Trace>> = self
            .state
            .borrow()
            .traces
            .iter()
            .filter(|trace| trace.root().id == root.id)
            .cloned()
            .collect();
        for trace in tree {
            let mut pending = trace.pending_fast.borrow_mut();
            for (exitno, snapshot) in trace.snapshots.iter().enumerate() {
                let exitno = exitno as u32;
                if Self::back_at_anchor(&trace, exitno)
                    && trace.fast_slot(exitno).is_none()
                    && crate::compile::fast_eligible(snapshot, snapshot.kind)
                {
                    pending.insert(exitno);
                }
            }
        }
    }

    /// Moves the links into the retired roots of `trace`'s anchor to `trace`, a root just
    /// installed there (its floor is set): each retired root's entry becomes a jump to
    /// `trace`'s entry, which has the same contract (the state in memory at the anchor, as a
    /// link wrote it). Only where every jump into the retired entry guarantees the room and
    /// frames `trace` relies on (its floor; jit.md §14 "Room") and no loop back edge lands in
    /// the patch; the other retired roots keep their code (or their cut).
    pub(crate) fn adopt_links(&self, trace: &Trace) {
        if trace.parent.is_some() {
            return;
        }
        let pc = trace.code.at(trace.anchor).addr();
        // A sibling root takes no links: they belong to the anchor's own roots.
        if self.state.borrow().siblings.get(&pc) == Some(&trace.id) {
            return;
        }
        let retired: Vec<u32> = self
            .superseded
            .borrow()
            .get(&pc)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        let floor = trace.floor.get();
        for id in retired {
            let Some(old) = self.trace(id) else {
                continue;
            };
            let Some(room) = old.entry_link.get() else {
                continue;
            };
            if id == trace.id || old.kind != trace.kind || floor.0 > room.0 || floor.1 > room.1 {
                continue;
            }
            if self.redirect_entry(&old, trace.entry) {
                // Those links rely on this root's room as it is now.
                trace.link_in();
                self.count(|stats| &mut stats.links_moved);
                self.dump_trace(format_args!(
                    "move the links into trace {id} to trace {}",
                    trace.id
                ));
            }
        }
    }

    /// Unlinks direct side traces of already-installed inner loops that `outer` unrolled when
    /// those side traces were recorded before `outer` existed, passed through `outer`'s anchor
    /// and linked back to the inner loop (trapping execution inside the inner loop tree).
    pub(crate) fn unlink_bypassing_sides(&self, outer: &Trace) {
        if outer.parent.is_some() || outer.kind != AnchorKind::Loop || outer.tail.get().is_some() {
            return;
        }
        let Some(outer_latch) = loop_latch(outer.code, outer.anchor)
            .or_else(|| outer.anchor.checked_sub(1).and_then(|h| loop_latch(outer.code, h)))
        else {
            return;
        };
        let candidates: Vec<(Rc<Trace>, u32, Rc<Trace>)> = {
            let state = self.state.borrow();
            let mut inners: Vec<Rc<Trace>> = Vec::new();
            for trace in &state.traces {
                if trace.parent.is_some()
                    || trace.kind != AnchorKind::Loop
                    || trace.id == outer.id
                    || trace.code != outer.code
                    || trace.anchor <= outer.anchor
                    || trace.anchor > outer_latch
                {
                    continue;
                }
                let anchor_pc = trace.code.at(trace.anchor).addr();
                if state
                    .anchors
                    .get(&anchor_pc)
                    .is_none_or(|entry| entry.trace != trace.id)
                {
                    continue;
                }
                let Some(inner_latch) = loop_latch(trace.code, trace.anchor).or_else(|| {
                    trace
                        .anchor
                        .checked_sub(1)
                        .and_then(|h| loop_latch(trace.code, h))
                }) else {
                    continue;
                };
                let unrolled = outer.snapshots.iter().any(|snap| {
                    snap.frames.is_empty()
                        && snap.generators.is_empty()
                        && snap.pc >= trace.anchor
                        && snap.pc <= inner_latch
                });
                if unrolled {
                    inners.push(Rc::clone(trace));
                }
            }
            if inners.is_empty() {
                return;
            }
            let mut sides = Vec::new();
            for inner in &inners {
                for trace in &state.traces {
                    let Some(parent) = trace.parent else { continue };
                    if parent.trace != inner.id || trace.code != outer.code {
                        continue;
                    }
                    if inner
                        .linked
                        .get(parent.exit as usize)
                        .is_none_or(|linked| linked.get() != trace.id)
                    {
                        continue;
                    }
                    let loops_back = trace.snapshots.last().is_some_and(|snap| {
                        snap.frames.is_empty()
                            && snap.generators.is_empty()
                            && snap.pc == inner.anchor
                    });
                    let bypassed = loops_back
                        && trace.snapshots.iter().any(|snap| {
                            snap.frames.is_empty()
                                && snap.generators.is_empty()
                                && snap.pc == outer.anchor
                        });
                    if bypassed {
                        sides.push((Rc::clone(inner), parent.exit, Rc::clone(trace)));
                    }
                }
            }
            sides
        };
        for (inner, exit, side) in candidates {
            if self.unlink_side_with_reason(&side, false, "enclosing loop installed")
                && let Some(clock) = inner.hot_clock.get(exit as usize)
            {
                clock.set(self.allocated());
            }
        }
    }

    /// Unlinks side trace `side` from its parent exit (the exit's original code comes back);
    /// with `give_up` that exit is given up for side traces: the side trace's own start keeps
    /// failing, so it cannot handle what the parent's guard sends it (LuaJIT unpatches such
    /// exits too). Without, the exit counts towards a new side trace (an invalidated one).
    /// False when the code could not be patched (the side trace may still be entered).
    pub(crate) fn unlink_side(&self, side: &Trace, give_up: bool) -> bool {
        self.unlink_side_with_reason(side, give_up, "invalidated")
    }

    fn unlink_side_with_reason(&self, side: &Trace, give_up: bool, reason: &str) -> bool {
        let Some(parent) = side.parent else {
            return true;
        };
        let Some(parent_trace) = self.trace(parent.trace) else {
            return true;
        };
        let key = (u64::from(parent.trace) << 32) | u64::from(parent.exit);
        let Some(writes) = self.exit_links.borrow_mut().remove(&key) else {
            return true;
        };
        {
            let mut state = self.state.borrow_mut();
            let Some(area) = state.mcode.as_mut() else {
                return false;
            };
            let Ok(mut guard) = area.patch() else {
                return false;
            };
            for (address, bytes) in writes {
                if guard
                    .write(address as *mut u8, &bytes)
                    .is_err()
                {
                    return false;
                }
            }
        }
        if let Some(linked) = parent_trace.linked.get(parent.exit as usize) {
            linked.set(0);
        }
        if parent_trace.is_plain_loop_tail(parent.exit) {
            parent_trace.self_link.set(false);
        }
        if !give_up {
            parent_trace.rearm_exit(parent.exit, self.exit_threshold(&parent_trace, parent.exit).max(1));
            self.dump_trace(format_args!(
                "unlink side trace {} from trace {} exit {} ({reason})",
                side.id, parent.trace, parent.exit
            ));
            return true;
        }
        if let Some(aborts) = parent_trace.side_aborts.get(parent.exit as usize) {
            aborts.set(SIDE_MAX_ABORTS);
        }
        parent_trace.rearm_exit(parent.exit, u32::MAX);
        self.dump_trace(format_args!(
            "unlink side trace {} from trace {} exit {} (its start keeps exiting)",
            side.id, parent.trace, parent.exit
        ));
        true
    }

    /// Points `trace`'s code at its fast-entry slot (docs/contracts/jit.md §10.7): the
    /// code's entry slot, or the loop-slot table cell its anchor hashes to (created on first
    /// use; a colliding loop's entries keep going through the engine).
    fn publish_slot(&self, trace: &Trace) {
        let Some(slot) = &trace.slot else {
            return;
        };
        let pointer: *const EntrySlot = &raw const **slot;
        let code = trace.code;
        match trace.kind {
            AnchorKind::Entry => code.set_jit_entry(pointer),
            AnchorKind::Loop | AnchorKind::Stitch => {
                let mut tables = self.loop_slots.borrow_mut();
                let (_, table) = tables.entry(code.as_ptr().addr()).or_insert_with(|| {
                    // A cell per instruction: stitch anchors of loop-free code (fib's two call
                    // sites) shared the single hot-counter slot.
                    let len = code.jit_slots_len();
                    let table: Box<[Cell<*const EntrySlot>]> =
                        (0..len).map(|_| Cell::new(core::ptr::null())).collect();
                    code.set_jit_loops(table.as_ptr(), len);
                    (code, table)
                });
                table[code.jit_slot_index(slot.pc)].set(pointer);
            }
        }
    }

    /// Takes `trace`'s fast-entry slot off its code, if the code still points at it.
    pub(crate) fn unpublish_slot(&self, trace: &Trace) {
        let Some(slot) = &trace.slot else {
            return;
        };
        let pointer: *const EntrySlot = &raw const **slot;
        let code = trace.code;
        match trace.kind {
            AnchorKind::Entry => {
                if code.jit_slot(slot.pc) == pointer {
                    code.set_jit_entry(core::ptr::null());
                }
            }
            AnchorKind::Loop | AnchorKind::Stitch => {
                if let Some((_, table)) = self.loop_slots.borrow().get(&code.as_ptr().addr()) {
                    let cell = &table[code.jit_slot_index(slot.pc)];
                    if cell.get() == pointer {
                        cell.set(core::ptr::null());
                    }
                }
            }
        }
    }

    /// Sets the hot count of the anchor at word `anchor` of `code` of kind `kind` to `count`:
    /// the code's loop or entry counter, or an armed stitch anchor's countdown.
    pub(crate) fn park(&self, code: Gc<Code>, kind: AnchorKind, anchor: u32, count: u16) {
        self.note_code(code);
        match kind {
            AnchorKind::Loop => {
                // A header the trace engine gave up belongs to the baseline tier: its next
                // trip hands it over (`loop_trip`).
                let count = if count == u16::MAX
                    && self.baseline.is_some()
                    && self.compiler.get().is_some()
                    && self.gave_up_root(code, code.at(anchor))
                {
                    1
                } else {
                    count
                };
                // SAFETY: the counter lives in the code's K block, which lives as long as it.
                unsafe { *code.loop_counter(anchor) = count };
            }
            AnchorKind::Entry => {
                // An entry the trace engine gave up (blacklisted) belongs to the baseline
                // tier: its next entry trips once more, and `entry_trip` compiles it.
                let count = if count == u16::MAX
                    && self.baseline.is_some()
                    && self.compiler.get().is_some()
                    && self.gave_up_root(code, code.at(0))
                {
                    1
                } else {
                    count
                };
                // SAFETY: as above.
                unsafe { *code.entry_counter() = count };
            }
            AnchorKind::Stitch => {
                // An armed anchor costs an engine call per arrival: one that has to wait is
                // disarmed instead; its stitch tail arms it again later (`RETURN_REARM`).
                let pc = code.at(anchor).addr();
                let armed = self.state.borrow().armed.contains_key(&pc);
                if armed && count > 0 {
                    self.disarm(pc);
                }
            }
        }
    }

    /// Arms the stitch point at word `cont` of `code` (docs/contracts/jit.md §15): patches
    /// `JSTITCH` there without a trace, so arrivals count down to a continuation recording.
    /// A baseline return slot gives way to the trace stitch.
    /// Nothing when the word is already traced/armed, blacklisted, or cannot be patched.
    fn arm_stitch(&self, code: Gc<Code>, cont: u32) {
        self.note_code(code);
        let pc = code.at(cont).addr();
        // A loop header's own anchor takes over there. A baseline-only body
        // must keep its continuation slot rather than arming a doomed trace.
        if code.loops().contains(&cont) || code.jit_policy().contains(JitPolicy::NO_TRACE) {
            return;
        }
        // Nor at the latch of a loop without a trace (a call that ends the loop body, its
        // continuation the `ITER_NEXT`): an anchor there stops that back edge's hot counter,
        // so the loop itself would never be recorded (deltablue's `for constraint in plan:
        // constraint.execute()` ran 1.8 M calls from the interpreter).
        if let Some(header) = backward_target(code, cont)
            && code.loops().contains(&header)
            && self.trace_at(code, header).is_none()
        {
            return;
        }
        let baseline = {
            let state = self.state.borrow();
            if self.options.knobs().nostitch || state.blacklist.contains(&pc) {
                return;
            }
            match state.anchors.get(&pc) {
                Some(entry) if entry.trace == BASELINE_ANCHOR => Some(entry.saved),
                Some(_) => return,
                None => None,
            }
        };
        if let Some(saved) = baseline {
            // Remove the floor's fast entry as well as its byte: all arrivals at the
            // stitch, including compiled returns, must count down in enter_armed.
            unpatch_anchor(code, cont, saved);
            if let Some((_, table)) = self.loop_slots.borrow().get(&code.as_ptr().addr()) {
                table[code.jit_slot_index(code.at(cont))].set(core::ptr::null());
            }
        }
        let Ok(saved) = patch_anchor(code, cont, AnchorKind::Stitch) else {
            return;
        };
        {
            let mut state = self.state.borrow_mut();
            state.anchors.insert(
                pc,
                AnchorEntry {
                    trace: 0,
                    code,
                    offset: cont,
                    saved,
                },
            );
            let count = u16::try_from(self.options.hotexit().max(1)).unwrap_or(u16::MAX);
            let minimum = if state.stalled_stitches.contains(&pc) {
                STITCH_RETRY_ARRIVALS
            } else if !self.options.stress && code.has_flags(compiler::CodeFlags::JS) {
                JS_STITCH_WARMUP
            } else {
                1
            };
            state.armed.insert(pc, (count.max(minimum), baseline.is_some()));
        }
        if self.trip_window(code).is_some() {
            let now = self.allocated();
            self.state.borrow_mut().trip_clock.entry(pc).or_insert((0, 0)).0 = now;
        }
        self.forget_anchor(pc);
        self.dump_trace(format_args!("arm stitch at pc {cont}"));
    }

    /// Arms the resume point of every `await` of `code`, the body of a JS async function that
    /// a trace runs (docs/contracts/jit.md §15 "Continuation roots"): the jobs that resume
    /// its coroutine arrive there, and count down to a continuation recording.
    pub(crate) fn arm_resumes(&self, code: Gc<Code>) {
        if !code.has_flags(compiler::CodeFlags::JS | compiler::CodeFlags::COROUTINE) {
            return;
        }
        let words = code.canon();
        let mut pc = 0;
        while let Some(len) = crate::baseline::instruction_len(words, pc) {
            let ins = words[pc + words[pc].prefix_words()];
            if ins.op() == Some(Op::YIELD)
                && ins.c() as u32 == compiler::opflags::YIELD_JS_AWAIT
                && pc + len < words.len()
            {
                self.arm_stitch(code, (pc + len) as u32);
            }
            pc += len;
        }
    }

    /// Whether a bare return link out of the frame at `base` should wait for its caller's
    /// continuation to get a trace: the caller is Python code whose resume word has none yet
    /// and can still be armed (not a `YIELD`/`SEND`/`WIDE` word, which carry no anchor, nor
    /// blacklisted, and stitching is on). A continuation that can never be armed would keep
    /// the link waiting forever (`json_encode`'s `encode` returning into the list generator
    /// expression's `YIELD`: 19 k hot exits per run).
    ///
    /// # Safety
    /// `base` is a live frame's base on the running thread's value stack.
    unsafe fn waits_for_continuation(&self, base: *mut Value) -> bool {
        // SAFETY: caller contract.
        let Some((code, offset)) = (unsafe { return_continuation(base) }) else {
            return false;
        };
        if code.jit_policy().contains(JitPolicy::NO_TRACE)
            || self.trace_at(code, offset).is_some()
            || self.options.knobs().nostitch
            || self.options.knobs().noreclink
            || self
                .state
                .borrow()
                .blacklist
                .contains(&code.at(offset).addr())
        {
            return false;
        }
        !anchorless(code, offset)
    }

    /// Arms a stitch point at the resume pc of the caller of the frame at `base`, which a
    /// trace's hot `Return` tail returns from (docs/contracts/jit.md §14.1): the code after
    /// the call is then traced as a continuation. Nothing unless the caller is Python code
    /// (`FrameKind::Py`) that runs a function, and, when `only` is given, runs that code.
    ///
    /// # Safety
    /// `base` is a live frame's base on the running thread's value stack.
    unsafe fn arm_return_continuation(&self, base: *mut Value, only: Option<Gc<Code>>) {
        // SAFETY: caller contract.
        let Some((code, offset)) = (unsafe { return_continuation(base) }) else {
            return;
        };
        if only.is_none_or(|only| only == code) {
            self.arm_stitch(code, offset);
        }
    }

    /// Moves the stitch point at word `from` of `code` to word `to` (docs/contracts/jit.md
    /// §15): the continuation at `from` starts with a call that stitches again, so it is
    /// blacklisted and disarmed, and the word after that call (`to`) is armed instead, so
    /// chains of calls still get continuation traces. For the recorder, before it gives up
    /// such a start.
    pub fn move_stitch(&self, code: Gc<Code>, from: u32, to: u32) {
        self.note_code(code);
        let pc = code.at(from).addr();
        {
            let mut state = self.state.borrow_mut();
            if state.blacklist.insert(pc) {
                state.stats.blacklisted += 1;
            }
        }
        self.disarm(pc);
        self.arm_stitch(code, to);
    }

    /// Removes the armed stitch anchor at address `pc`: its instruction comes back, or the
    /// baseline return slot when the compiled caller already has one at this continuation.
    fn disarm(&self, pc: usize) {
        let (entry, promoted) = {
            let mut state = self.state.borrow_mut();
            let promoted = state.armed.remove(&pc).is_some_and(|(_, promoted)| promoted);
            let entry = match state.anchors.get(&pc) {
                Some(entry) if entry.trace == 0 => state.anchors.remove(&pc),
                _ => None,
            };
            (entry, promoted)
        };
        if let Some(entry) = entry {
            self.forget_anchor(pc);
            unpatch_anchor(entry.code, entry.offset, entry.saved);
            if promoted && !self.flush_pending.get()
                && let Some(tier) = &self.baseline
                && tier.is_compiled(entry.code)
                && let Some(slot) = tier.osr_slot(self, entry.code, entry.offset)
            {
                self.baseline_anchor(entry.code, entry.offset, slot);
            }
        }
    }

    /// An arrival at the armed stitch anchor `pc` in the frame at `base`: counts down, and at
    /// zero starts the continuation recording; [`RESTART`] when it started, else
    /// [`NOT_ENTERED`].
    ///
    /// # Safety
    /// As [`JitEngine::enter`].
    unsafe fn enter_armed(&self, th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64 {
        let start = {
            let mut state = self.state.borrow_mut();
            let Some(entry) = state.anchors.get(&pc.addr()).copied() else {
                return NOT_ENTERED;
            };
            let Some((left, _)) = state.armed.get_mut(&pc.addr()) else {
                return NOT_ENTERED;
            };
            if entry.trace != 0 || *left > 1 {
                *left = left.saturating_sub(1);
                return NOT_ENTERED;
            }
            // Parked until the recording installs, aborts (penalty) or blacklists.
            *left = u16::MAX;
            TraceStart {
                code: entry.code,
                kind: AnchorKind::Stitch,
                anchor: entry.offset,
                pc,
                latch: core::ptr::null(),
                base,
                parent: None,
                seed_generators: false,
                nest: false,
                apart: false,
            }
        };
        // A continuation at a `RETURN` records nothing but a return link into the trace at the
        // resume point of the caller its frame returns to (json_encode's `return quote(value)`
        // into a generator expression). Until that continuation has a trace, it is armed in
        // turn and this anchor waits, disarmed (the callee's `Return` tail arms it again),
        // instead of recording an abort that would blacklist it.
        if start
            .code
            .canon()
            .get(start.anchor as usize)
            .is_some_and(|ins| matches!(ins.op(), Some(Op::RETURN | Op::RETURN_NONE)))
            // SAFETY: caller contract: `base` is the anchor's live frame.
            && unsafe { self.waits_for_continuation(base) || returns_to_native(base) }
        {
            // SAFETY: as above.
            unsafe { self.arm_return_continuation(base, None) };
            self.disarm(pc.addr());
            return NOT_ENTERED;
        }
        // SAFETY: caller contract; nothing else borrows the interpreter state here.
        let vm = unsafe { VmThread::from_thread(th) };
        self.trip(vm, &start);
        let recording = self
            .compiler
            .get()
            .is_some_and(|compiler| compiler.record_sink().is_some());
        if recording { RESTART } else { NOT_ENTERED }
    }

    /// The next random word (xorshift64*).
    fn random(&self) -> u64 {
        let mut x = self.rng.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng.set(x);
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Reports an unstructured `--jit-dump=trace` line.
    pub(crate) fn dump_trace(&self, text: core::fmt::Arguments<'_>) {
        self.dump_event(text, || Event::Note);
    }

    /// Mirrors a diagnostic into the queue without changing what stderr prints.
    fn dump_event(&self, text: core::fmt::Arguments<'_>, event: impl FnOnce() -> Event) -> Option<u64> {
        if self.options.dump() & JIT_DUMP_TRACE != 0 {
            eprintln!("[jit] {text}");
        }
        self.events.active().then(|| self.events.push(text.to_string(), event()))
    }

    fn event_trace_count(&self) -> usize {
        if self.events.active() { self.state.borrow().traces.len() } else { 0 }
    }

    /// Prints the `--jit-dump=trace` summary before a flush: the recording counts, then a line
    /// per trace (where it starts, whether its anchor enters it, its entry and exit counts and
    /// its modelled average run).
    fn dump_summary(&self) {
        if self.options.dump() & JIT_DUMP_TRACE == 0 && !self.events.active() {
            return;
        }
        let state = self.state.borrow();
        self.dump_trace(format_args!(
            "summary {} starts, {} installs, {} aborts",
            state.stats.starts, state.stats.installed, state.stats.aborts,
        ));
        for trace in &state.traces {
            let name = Gc::<Str>::downcast(trace.code.qualname())
                .map_or_else(|| "?".to_owned(), |name| name.to_string());
            let start = if let Some(parent) = trace.parent {
                format!("side of {}.{}", parent.trace, parent.exit)
            } else {
                let live = state
                    .anchors
                    .get(&trace.code.at(trace.anchor).addr())
                    .is_some_and(|anchor| anchor.trace == trace.id);
                format!("{:?}{}", trace.kind, if live { "" } else { " (retired)" })
            };
            let (timed, nanos) = trace.timed.get();
            let exits: u64 = trace
                .exit_counts
                .iter()
                .map(|count| u64::from(count.get()))
                .sum();
            let fast = trace.all_entries() - trace.entries.get();
            // The busiest slow exits, as `exit:count`.
            let mut busiest: Vec<(usize, u32)> = trace
                .exit_counts
                .iter()
                .enumerate()
                .map(|(exit, count)| (exit, count.get()))
                .filter(|&(_, count)| count > 0)
                .collect();
            busiest.sort_unstable_by_key(|&(_, count)| core::cmp::Reverse(count));
            let busiest: Vec<String> = busiest
                .iter()
                .take(3)
                .map(|(exit, count)| format!("{exit}:{count}"))
                .collect();
            self.dump_trace(format_args!(
                "summary trace {} {start} at {name} pc {}: {} bytes, {} slow entries, \
                 {fast} fast entries, {timed} measured (avg {} model ns), {exits} counted exits \
                 [{}]",
                trace.id,
                trace.anchor,
                trace.len,
                trace.entries.get(),
                nanos.checked_div(timed).unwrap_or(0),
                busiest.join(" "),
            ));
        }
    }

    /// Counts one more event in the stats.
    pub(crate) fn count(&self, field: fn(&mut Stats) -> &mut u64) {
        *field(&mut self.state.borrow_mut().stats) += 1;
    }

    /// A trip of the anchor `start`: hands it to the compiler unless it is traced already,
    /// blacklisted, or the engine is inhibited.
    fn trip(&self, vm: &mut VmThread, start: &TraceStart) {
        self.note_code(start.code);
        // A flush that waited for running traces (entered directly, so nothing told the
        // engine when they left) completes at the next trip with none on the stack.
        self.reap();
        if self.flush_pending.get() && self.running() == 0 {
            self.free_code();
        }
        if self.area_full.get() && self.running() == 0 {
            self.full_flush("machine-code area full");
        }
        // A trace entered in this driver activation is still running: the interpreter only
        // steps its `CALLG`s here, and a recording would return into machine code: no trips
        // then. Traces entered in outer activations wait for this one (a helper of theirs
        // called a function: a native's callback, a non-inlined call) to end, and a
        // recording ends or aborts at its root frame's return or raise: it may record.
        let nested = self.running() <= vm.jit_local.floor_running.get();
        if vm.jit_local.inhibited.get()
            || self.flush_pending.get()
            || (self.running() > self.parked.get() && !nested)
            || !self.recording_allowed.get()
        {
            return;
        }
        {
            let state = self.state.borrow();
            let pc = start.pc.addr();
            // An armed stitch anchor has no trace yet: it starts its own recording.
            if state.mcode_failed
                || state.blacklist.contains(&pc)
                || state
                    .anchors
                    .get(&pc)
                    .is_some_and(|anchor| anchor.trace != 0 && anchor.trace != BASELINE_ANCHOR)
            {
                return;
            }
            // A loop whose recordings left it twice records only once an activation runs it
            // for `LONG_LOOP_EDGES` back edges: the counter is armed with that count and the
            // frame noted; the next trip in the same frame records.
            if start.kind == AnchorKind::Loop
                && state.left.get(&pc).is_some_and(|&left| left >= 2)
                && state.watched.get(&pc) != Some(&start.base.addr())
            {
                drop(state);
                self.state
                    .borrow_mut()
                    .watched
                    .insert(pc, start.base.addr());
                self.park(start.code, start.kind, start.anchor, LONG_LOOP_EDGES);
                return;
            }
            // Retired as unprofitable and nothing new to link to: the same trace again.
            if state
                .unprofitable
                .get(&pc)
                .is_some_and(|&(targets, _)| targets == state.link_targets)
            {
                drop(state);
                self.park(start.code, start.kind, start.anchor, u16::MAX);
                return;
            }
        }
        let Some(compiler) = self.compiler.get() else {
            return;
        };
        // A trip in a nested activation while a recording is active (a step or native call of
        // the recording ran Python) starts nothing: the counter comes back later.
        if self.recording.get().is_some() {
            return;
        }
        if self.is_barren(start.code) {
            self.park(start.code, start.kind, start.anchor, u16::MAX);
            return;
        }
        if self.waits_for_import(vm, start)
            || self.waits_first_trip(vm, start)
            || self.ends_soon(vm, start)
            || !self.trips_in_window(vm, start)
        {
            return;
        }
        // A trace that could never anchor here (a `WIDE`-prefixed header, as in a frame of
        // more than 256 registers, a `YIELD` or a `SEND`) is not recorded: installing it
        // would fail only after the whole recording.
        if start.parent.is_none()
            && !self.state.borrow().anchors.contains_key(&start.pc.addr())
            && vm::jit_api::anchor_refused(start.code, start.anchor).is_some()
        {
            self.dump_trace(format_args!("blacklist at pc {}: anchor cannot be patched", start.anchor));
            {
                let mut state = self.state.borrow_mut();
                if state.blacklist.insert(start.pc.addr()) {
                    state.stats.blacklisted += 1;
                }
            }
            self.park(start.code, start.kind, start.anchor, u16::MAX);
            return;
        }
        self.count(|stats| &mut stats.starts);
        self.dump_event(
            format_args!("start {} at pc {}", kind_name(start.kind), start.anchor),
            || Event::Start {
                code: start.code, pc: start.anchor, trace_kind: kind_name(start.kind), parent: None,
            },
        );
        self.began_recording(start);
        if let Err(reason) = compiler.start(self, vm, start) {
            self.abort(start, reason);
        }
    }

    /// Whether the root loop recording of `start` would leave its loop before it could close:
    /// at most one more iteration runs in this frame (a counted latch one step from failing,
    /// a `for` iterator with one item left). The trip then takes that recording's abort
    /// (`left the loop`: its penalty, the nest given up, the count of recordings that left)
    /// without recording: trips that keep landing at the loop's end (a baseline frame's)
    /// come back at the penalties' varying counts, as before.
    fn ends_soon(&self, vm: &VmThread, start: &TraceStart) -> bool {
        if start.kind != AnchorKind::Loop || start.parent.is_some() || start.latch.is_null() {
            return false;
        }
        let ends = loop_ends(vm, start);
        if ends {
            self.dump_trace(format_args!("wait at pc {}: loop ends", start.anchor));
            self.abort(start, Abort("left the loop"));
        }
        ends
    }

    /// Whether the loop trip of `start` should leave `code` without its baseline floor for now
    /// (design §9.2): the trip records nothing and the floor would not pay for itself before
    /// the next trip decides again.
    ///
    /// - The loop ends ([`Self::ends_soon`]): at most one more iteration runs here. An
    ///   enclosing loop or later calls compile the code at their own trips.
    /// - The first trip of a driver loop waits ([`Self::waits_first_trip`]): a loop whose body
    ///   calls out spends its time in the callees, which run their own machine code, and its
    ///   own instructions and calls over the [`FIRST_TRIP_EDGES`] wait save less than
    ///   compiling the whole code costs ([`TEMPLATE_GAIN`] per instruction and [`CALL_GAIN`]
    ///   per call of one pass, against [`FLOOR_COST_PER_WORD`]). A loop that runs on trips
    ///   again after the wait, and compiles then.
    ///
    /// [`TEMPLATE_GAIN`]: crate::baseline::TEMPLATE_GAIN
    fn floor_waits(&self, vm: &VmThread, start: &TraceStart) -> bool {
        if start.kind != AnchorKind::Loop || start.parent.is_some() || start.latch.is_null() {
            return false;
        }
        if loop_ends(vm, start) {
            return true;
        }
        if !self.first_trip_due(vm, start) {
            return false;
        }
        let Some(latch) = start.code.offset_of(start.latch) else {
            return false;
        };
        let canon = start.code.canon();
        let (mut pc, mut instructions, mut calls) = (start.anchor as usize, 0, 0);
        while pc <= latch as usize {
            let Some(len) = crate::baseline::instruction_len(canon, pc) else {
                return false;
            };
            let core = canon[pc + canon[pc].prefix_words()].op();
            calls += usize::from(matches!(core, Some(Op::CALL | Op::CALL_KW | Op::CALL_METHOD | Op::CALL_EX)));
            instructions += 1;
            pc += len;
        }
        let pass = instructions * crate::baseline::TEMPLATE_GAIN + calls * CALL_GAIN;
        calls != 0 && pass * usize::from(FIRST_TRIP_EDGES) < FLOOR_COST_BASE + canon.len() * FLOOR_COST_PER_WORD
    }

    /// Whether `code` gave up so many recordings that it starts no more
    /// ([`CODE_FAILURE_BUDGET`]).
    fn is_barren(&self, code: Gc<Code>) -> bool {
        self.state.borrow().barren.contains(&code.as_ptr().addr())
    }

    /// Whether the trip of `start` waits because a module is being imported; the anchor is
    /// then parked for [`IMPORT_TRIP_EDGES`] more back edges or entries.
    ///
    /// Loops and functions that run while a module body executes (enum and dataclass
    /// construction, `re` compilation, table building) mostly stop within a few hundred
    /// passes, far fewer than a recording and its machine code take to pay back: `import
    /// asyncio` started 58 recordings and installed 36 traces, 9% of its instructions
    /// (w43-linux). An anchor that keeps tripping during an import records at its
    /// [`IMPORT_TRIP_WAITS`]th trip. Counted, never timed.
    fn waits_for_import(&self, vm: &mut VmThread, start: &TraceStart) -> bool {
        if start.kind == AnchorKind::Stitch || !importing(vm) {
            return false;
        }
        {
            let mut state = self.state.borrow_mut();
            let waits = state.import_waits.entry(start.pc.addr()).or_insert(0);
            if *waits >= IMPORT_TRIP_WAITS {
                return false;
            }
            *waits += 1;
        }
        self.park(start.code, start.kind, start.anchor, IMPORT_TRIP_EDGES);
        self.dump_trace(format_args!(
            "wait at pc {}: a module is being imported",
            start.anchor
        ));
        true
    }

    /// Whether the first trip of a root loop waits instead of recording: its anchor is parked
    /// for [`FIRST_TRIP_EDGES`] more back edges and records at its next trip.
    ///
    /// A recording and its machine code cost about as much as thousands of iterations of the
    /// baseline code that runs the loop meanwhile, so a loop that stops within a thousand more
    /// passes (a program's set-up, a driver loop in code compiled afresh) is never recorded,
    /// while a loop that runs long or often loses a thousand iterations. The trip has already
    /// installed the baseline floor and tried a numeric region. Only in the code's first
    /// activation (a function called again runs its loops' traces at once), under the
    /// baseline tier at the default `--jit-hotloop` (a chosen threshold keeps its meaning), and
    /// not for a nest, which an inner loop's own trip handed over. Every JavaScript loop waits;
    /// a Python loop waits only when it is known to end within the wait and nothing encloses
    /// it ([`Self::ends_within_wait`]): a Python helper whose loops run a hundred passes on its
    /// first call (`textwrap.wrap` splitting and filling one paragraph) recorded and compiled
    /// two roots, about 120 µs against 28 µs for the whole call without the tracing tier, while
    /// holding back a long loop lost its first thousand passes in the interpreter (each of
    /// `raise_frames`' passes raises through four frames: waiting doubled the row, and
    /// `str_methods`' too).
    fn waits_first_trip(&self, vm: &VmThread, start: &TraceStart) -> bool {
        if !self.first_trip_due(vm, start) || !self.state.borrow_mut().first_waits.insert(start.pc.addr()) {
            return false;
        }
        self.park(start.code, start.kind, start.anchor, vm::hot::scaled(vm, FIRST_TRIP_EDGES));
        self.dump_trace(format_args!("wait at pc {}: first trip", start.anchor));
        true
    }

    /// Whether the trip of `start` is its loop's first and waits ([`Self::waits_first_trip`]).
    fn first_trip_due(&self, vm: &VmThread, start: &TraceStart) -> bool {
        // Entries since the code's counters were armed: `ENTER` counts the entry counter down
        // in the interpreter and in baseline code alike.
        let armed = vm::hot::scaled(vm, vm::hot::rearm(vm.config(), false));
        // SAFETY: the code of a tripping anchor has its K block, whose header holds the counter.
        let entries = armed.wrapping_sub(unsafe { *start.code.entry_counter() });
        start.kind == AnchorKind::Loop
            && start.parent.is_none()
            && !start.nest
            && entries <= 1
            && self.baseline.is_some()
            && !self.options.stress
            && vm.config().jit_hotloop == vm::state::DEFAULT_JIT_HOTLOOP
            && !self.state.borrow().first_waits.contains(&start.pc.addr())
            && (start.code.has_flags(compiler::CodeFlags::JS) || self.ends_within_wait(vm, start))
    }

    /// Whether the root loop of `start` is known to end within [`FIRST_TRIP_EDGES`] passes and
    /// runs only once in its activation: no other loop of its code encloses it (an inner loop
    /// comes back with its outer loop's every pass, and holding it back would hand the outer
    /// loop a worse trace tree: a typed-array kernel's 28-pass rows lost 25%).
    fn ends_within_wait(&self, vm: &VmThread, start: &TraceStart) -> bool {
        let Some(latch) = start.code.offset_of(start.latch) else {
            return false;
        };
        enclosing_loop(start.code, start.anchor, latch + 1).is_none()
            && loop_left(vm, start).is_some_and(|left| left < usize::from(vm::hot::scaled(vm, FIRST_TRIP_EDGES)))
    }

    /// The allocation window of a hot count in `code` ([`TRIP_WINDOW_BYTES`]), or `None` when
    /// its trips are not paced: code other than JavaScript, no baseline tier, `--jit-stress`,
    /// or a window of 0.
    fn trip_window(&self, code: Gc<Code>) -> Option<u64> {
        let window = self.options.knobs().trip_window.unwrap_or(TRIP_WINDOW_BYTES);
        (window != 0
            && self.baseline.is_some()
            && !self.options.stress
            && code.has_flags(compiler::CodeFlags::JS))
        .then_some(window)
    }

    /// The heap's allocation clock: bytes allocated since the heap was created.
    fn allocated(&self) -> u64 {
        self.alloc_fast.get().map_or(0, |fast| {
            // SAFETY: the runtime's heap never moves and outlives its engine; the GIL holder
            // reads it.
            unsafe { &*fast.heap }.stats().bytes_allocated
        })
    }

    /// The calls an entry counts past its baseline warm-up before it trips, as `entry_trip`
    /// arms it.
    fn entry_count(vm: &VmThread) -> u16 {
        let config = vm.config();
        vm::hot::scaled(vm, config.hot_func.saturating_sub(vm::hot::rearm(config, false)).max(1))
    }

    /// Whether the trip of `start` came within its allocation window of where its hot count
    /// started ([`TRIP_WINDOW_BYTES`]), or its trips are not paced. Otherwise the anchor is
    /// armed again with its threshold and the trip starts nothing; either way the next count
    /// starts now.
    fn trips_in_window(&self, vm: &mut VmThread, start: &TraceStart) -> bool {
        let Some(window) = self.trip_window(start.code) else {
            return true;
        };
        let loop_count = vm::hot::scaled(vm, vm::hot::rearm(vm.config(), true));
        let entry_count = Self::entry_count(vm);
        // An entry's count is many times a loop's: its window is as many times wider, so that
        // both kinds need the same rate of events per byte allocated to trip.
        let window = match start.kind {
            AnchorKind::Entry => scaled_window(window, entry_count, loop_count),
            AnchorKind::Loop | AnchorKind::Stitch => window,
        };
        let now = self.allocated();
        let (armed, slow) = {
            let mut state = self.state.borrow_mut();
            let entry = state.trip_clock.entry(start.pc.addr()).or_insert((u64::MAX, 0));
            let armed = core::mem::replace(&mut entry.0, now);
            // Counts spread too widely widen the next one's window (`widened_window`).
            let slow = entry.1;
            (armed, slow)
        };
        // A first count started where the code's counters were armed, in MiB modulo 2^16.
        let elapsed = if armed == u64::MAX {
            u64::from(((now >> 20) as u16).wrapping_sub(start.code.counters_armed_mib())) << 20
        } else {
            now.saturating_sub(armed)
        };
        if elapsed <= paced_window(window, slow) {
            return true;
        }
        if let Some(entry) = self.state.borrow_mut().trip_clock.get_mut(&start.pc.addr()) {
            entry.1 = widened_window(window, slow, elapsed);
        }
        match start.kind {
            AnchorKind::Loop => self.park(start.code, start.kind, start.anchor, loop_count),
            AnchorKind::Entry => self.park(start.code, start.kind, start.anchor, entry_count),
            AnchorKind::Stitch => {
                if let Some((left, _)) = self.state.borrow_mut().armed.get_mut(&start.pc.addr()) {
                    *left = JS_STITCH_WARMUP;
                }
            }
        }
        self.dump_trace(format_args!(
            "slow trip at pc {}: {elapsed} bytes allocated since armed",
            start.anchor,
        ));
        false
    }

    /// Notes that a recording of `start` begins (its time is accounted when it ends).
    fn began_recording(&self, start: &TraceStart) {
        self.note_code(start.code);
        if crate::perf::wants_markers() {
            self.recording_began.set(crate::perf::now());
        }
        // A side trace linked into its parent's exit stub is unlinked by an invalidation;
        // one entered through the fast exit block's tail (an exit inside inlined generator
        // bodies, see `install_side_trace`) checks its dependencies.
        // A root, a loop's included: an invalidation patches its entry to exit 0; a change
        // made by code the loop itself calls is caught by the recorder's guards after each
        // such call (`Recorder::recheck_dependencies`).
        let entry = match start.parent {
            None => crate::deps::Entry::Patched,
            Some(parent) => {
                let restore_link = !start.seed_generators
                    && self.trace(parent.trace).is_some_and(|trace| {
                        trace
                            .snapshots
                            .get(parent.exit as usize)
                            .is_some_and(|snapshot| !snapshot.generators.is_empty())
                    });
                if restore_link {
                    crate::deps::Entry::Checked
                } else {
                    crate::deps::Entry::Unlinked
                }
            }
        };
        self.deps.begin(entry);
        // Exposed: a crash snapshot turns the address back into the code object.
        self.recording
            .set(Some((start.code.as_ptr().expose_provenance(), start.pc.addr())));
    }

    /// A recording ended: an install makes its code productive; a give-up of the recording
    /// started at `pc` counts as one of its code's failures, and a code object past its
    /// failure budget ([`CODE_FAILURE_BUDGET`], [`PRODUCTIVE_FAILURE_BUDGET`] once it has an
    /// installed trace) starts no more recordings. Counted, never timed: the same program
    /// makes the same decisions on any machine load.
    fn ended_recording(&self, pc: usize, installed: bool) {
        let Some((code, start)) = self.recording.get() else {
            return;
        };
        if !installed && start != pc {
            return;
        }
        self.recording.set(None);
        release_scratch(&self.scratch_recordings);
        if installed {
            self.state.borrow_mut().productive.insert(code);
            return;
        }
        let failures = {
            let mut state = self.state.borrow_mut();
            let failures = state.failures.entry(code).or_insert(0);
            *failures = failures.saturating_add(1);
            let failures = *failures;
            let budget = if state.productive.contains(&code) {
                PRODUCTIVE_FAILURE_BUDGET
            } else {
                CODE_FAILURE_BUDGET
            };
            (failures >= budget && state.barren.insert(code)).then_some(failures)
        };
        if let Some(failures) = failures {
            self.dump_trace(format_args!(
                "no more recordings in this code ({failures} given up)"
            ));
        }
    }

    /// Updates the [`CodeCounters`] of `code`.
    pub(crate) fn tally(&self, code: Gc<Code>, update: impl FnOnce(&mut CodeCounters)) {
        update(self.code_counters.borrow_mut().entry(code.header_ptr().addr().get()).or_default());
    }

    /// Gives up the trace start `start` for `reason`: re-arms the anchor's hot counter with
    /// its penalty, or blacklists the anchor (LuaJIT `penalty_pc`).
    pub fn abort(&self, start: &TraceStart, reason: Abort) {
        if reason == crate::introspect::inline_ir::CAPTURED {
            if self.recording.get().is_some_and(|(_, pc)| pc == start.pc.addr()) {
                self.recording.set(None);
                release_scratch(&self.scratch_recordings);
            }
            self.deps.begin(crate::deps::Entry::Patched);
            return;
        }
        if self.recording.get().is_some_and(|(_, pc)| pc == start.pc.addr()) {
            self.capture.abort(start, reason);
        }
        self.ended_recording(start.pc.addr(), false);
        if self.records_sibling(start) {
            // The anchored root keeps its anchor: no penalty, no park.
            self.sibling_recording.set(None);
            self.state.borrow_mut().stats.aborts += 1;
            self.dump_event(
                format_args!("abort sibling at pc {}: {}", start.anchor, reason.0),
                || Event::Abort {
                    code: start.code, pc: start.anchor, reason: reason.0, penalty: 0, blacklisted: false,
                },
            );
            return;
        }
        if let Some(parent) = start.parent {
            self.abort_side(start, parent, reason);
            return;
        }
        if reason.0 == crate::record::FUSED_HEADER && start.kind == AnchorKind::Loop {
            // The loop's `ITER_NEXT` quickened while the recording ran and now writes its rows
            // past the `UNPACK` at the header: its back edges land on the next word, where a
            // fused loop is anchored. That word trips at the next back edge; no penalty.
            self.state.borrow_mut().stats.aborts += 1;
            self.park(start.code, start.kind, start.anchor + 1, 1);
            self.mark_recording(|| format!("abort at pc {}: {}", start.anchor, reason.0));
            self.dump_event(
                format_args!("abort at pc {}: {} (retry at pc {})", start.anchor, reason.0, start.anchor + 1),
                || Event::Abort {
                    code: start.code, pc: start.anchor, reason: reason.0, penalty: 1, blacklisted: false,
                },
            );
            return;
        }
        if reason.0 == crate::record::VARYING_IDENTITY {
            // The loop is recorded without identity guards from now on (as a nest still).
            self.state.borrow_mut().no_apart.insert(start.pc.addr());
        } else if start.nest {
            // A nest that is not one straight loop: the loops that handed it their trips are
            // tried as nests in turn; this loop takes the abort's penalty and is recorded
            // as any other loop from now on.
            self.dump_trace(format_args!("loop nest at pc {} given up", start.anchor));
            self.nest_failed(start.pc.addr());
        }
        self.tally(start.code, |counters| counters.aborts += 1);
        let random = self.random();
        let penalty = {
            let mut state = self.state.borrow_mut();
            state.stats.aborts += 1;
            // A start with nothing to record (a stitch continuation that is itself a call
            // that stitches) never gets better: give it up at once.
            let previous = state.penalties.reason(start.pc.addr());
            // A function whose entry always raises out of its frame never gets an entry trace.
            // A code too large for live sets (`compiler::MAX_SET_WORDS`) never gets them.
            let penalty = if reason.0 == "empty trace"
                || reason.0 == crate::record::ENTERS_INNER_TRACE
                || reason.0 == crate::record::NO_LIVE_SETS
                || (reason.0 == "raise out of the frame" && start.kind == AnchorKind::Entry)
                || (QUICK_GIVE_UP.contains(&reason.0) && previous == Some(reason))
            {
                Penalty::Blacklist
            } else {
                state.penalties.penalize(start.pc.addr(), reason, random)
            };
            if penalty == Penalty::Blacklist {
                state.blacklist.insert(start.pc.addr());
                state.stats.blacklisted += 1;
            }
            penalty
        };
        let count = match penalty {
            Penalty::Rearm(count) => count,
            Penalty::Blacklist => u16::MAX,
        };
        self.park(start.code, start.kind, start.anchor, count);
        if reason.0 == "left the loop" {
            let mut state = self.state.borrow_mut();
            let left = state.left.entry(start.pc.addr()).or_insert(0);
            *left = left.saturating_add(1);
            state.watched.remove(&start.pc.addr());
        }
        if penalty == Penalty::Blacklist && start.kind == AnchorKind::Stitch {
            self.disarm(start.pc.addr());
        }
        self.mark_recording(|| format!("abort at pc {}: {}", start.anchor, reason.0));
        self.dump_event(
            format_args!(
                "abort at pc {}: {} ({})",
                start.anchor,
                reason.0,
                match penalty {
                    Penalty::Rearm(_) => "penalty",
                    Penalty::Blacklist => "blacklisted",
                }
            ),
            || Event::Abort {
                code: start.code, pc: start.anchor, reason: reason.0,
                penalty: u32::from(count), blacklisted: penalty == Penalty::Blacklist,
            },
        );
    }

    /// Gives up a side-trace start at `parent` (LuaJIT `penalty_pc` of an exit): its exit
    /// counter starts over, and after [`SIDE_MAX_ABORTS`] give-ups the exit never starts a
    /// side trace again.
    fn abort_side(&self, start: &TraceStart, parent: ParentExit, reason: Abort) {
        let trace = self.trace(parent.trace);
        let mut blacklisted = false;
        let mut penalty = 0;
        if let Some(trace) = &trace
            && let Some(aborts) = trace.side_aborts.get(parent.exit as usize)
        {
            // Two tries are enough for a generator fragment (seeded and restored) or a
            // path that repeatedly gives up at a blocking call.
            let weight = if matches!(reason.0, "generator fragment" | "GIL released") {
                2
            } else {
                1
            };
            aborts.set(aborts.get().saturating_add(weight));
            blacklisted = aborts.get() >= SIDE_MAX_ABORTS;
            if let Some(counter) = trace.exit_counts.get(parent.exit as usize) {
                counter.set(0);
            }
            penalty = self.exit_threshold(trace, parent.exit).max(1);
            trace.rearm_exit(parent.exit, penalty);
        }
        if let Some(trace) = &trace {
            self.tally(trace.code, |counters| counters.aborts += 1);
        }
        {
            let mut state = self.state.borrow_mut();
            state.stats.aborts += 1;
            if blacklisted {
                state.stats.blacklisted += 1;
            }
        }
        self.mark_recording(|| {
            format!(
                "abort side trace of {}/{}: {}",
                parent.trace, parent.exit, reason.0
            )
        });
        self.dump_side_abort(start.code, start.anchor, parent, reason.0, penalty, blacklisted);
    }

    /// Report a real side abort or a refused side start using the same trace event.
    fn dump_side_abort(&self, code: Gc<Code>, pc: u32, parent: ParentExit, reason: &'static str, penalty: u32, blacklisted: bool) {
        self.dump_event(
            format_args!(
                "abort side trace of trace {} exit {}: {} ({})",
                parent.trace,
                parent.exit,
                reason,
                if blacklisted { "blacklisted" } else { "penalty" }
            ),
            || Event::Abort { code, pc, reason, penalty, blacklisted },
        );
    }

    /// Stop trying this exit without starting a recording, and report why.
    fn refuse_side(&self, trace: &Trace, parent: ParentExit, pc: u32, reason: &'static str) {
        if let Some(aborts) = trace.side_aborts.get(parent.exit as usize) {
            aborts.set(SIDE_MAX_ABORTS);
        }
        trace.rearm_exit(parent.exit, u32::MAX);
        self.dump_side_abort(trace.code, pc, parent, reason, 0, true);
    }

    /// Installs the trace `spec` whose machine code `assemble` writes, and returns its id.
    ///
    /// `assemble` gets the open reservation (code must end at its `hi`, all of it inside its
    /// buffer) and the trace id (for the exit stubs), and returns where it placed the code and
    /// the exits' snapshots and embedded roots ([`Placed`]). It must not allocate on the GC
    /// heap, run Python or call back into the engine; the values it embeds stay rooted by the
    /// caller until it returns. On an abort nothing is left patched; the abort is
    /// returned (callers pass it to [`Self::abort`]).
    pub fn install_trace(
        &self,
        spec: TraceSpec,
        assemble: &mut dyn FnMut(&mut Reservation<'_>, u32) -> Result<Placed, Abort>,
    ) -> Result<u32, Abort> {
        self.install_root(spec, assemble, true)
    }

    /// Installs an explicit root replacement without flushing linked code or its dependencies.
    pub(crate) fn install_replacement_trace(
        &self,
        spec: TraceSpec,
        assemble: &mut dyn FnMut(&mut Reservation<'_>, u32) -> Result<Placed, Abort>,
    ) -> Result<u32, Abort> {
        self.install_root(spec, assemble, false)
    }

    fn install_root(
        &self,
        spec: TraceSpec,
        assemble: &mut dyn FnMut(&mut Reservation<'_>, u32) -> Result<Placed, Abort>,
        rollover: bool,
    ) -> Result<u32, Abort> {
        if self.flush_pending.get() {
            return Err(Abort("flush pending"));
        }
        self.under_limits(false)?;
        if !self.deps.pending_valid() {
            return Err(crate::deps::DEP_CHANGED);
        }
        let pc = spec.code.at(spec.anchor).addr();
        if spec.kind == AnchorKind::Loop
            && let Some((at, of)) = self.sibling_recording.get()
            && at == pc
        {
            return self.install_sibling(spec, assemble, of);
        }
        // A baseline-tier anchor gives way: the trace patches its own byte.
        let baseline = self
            .state
            .borrow()
            .anchors
            .get(&pc)
            .copied()
            .filter(|anchor| anchor.trace == BASELINE_ANCHOR);
        if let Some(anchor) = baseline {
            self.state.borrow_mut().anchors.remove(&pc);
            self.forget_anchor(pc);
            unpatch_anchor(anchor.code, anchor.offset, anchor.saved);
            if anchor.offset != 0
                && let Some((_, table)) = self.loop_slots.borrow().get(&anchor.code.as_ptr().addr())
            {
                table[anchor.code.jit_slot_index(anchor.code.at(anchor.offset))]
                    .set(core::ptr::null());
            }
        }
        // An armed stitch anchor is patched already and gets its first trace.
        let armed = match self.state.borrow().anchors.get(&pc) {
            Some(anchor) if anchor.trace == 0 => Some(anchor.saved),
            Some(_) => return Err(Abort("anchor has a trace")),
            None => None,
        };
        let saved = match armed {
            Some(saved) => saved,
            None => patch_anchor(spec.code, spec.anchor, spec.kind).map_err(|error| {
                Abort(match error {
                    PatchError::NotAnAnchor => "anchor is not a loop header",
                    PatchError::Wide => "anchor is a wide instruction",
                    PatchError::NotMaterialised => "anchor code has not run",
                    PatchError::AlreadyPatched => "anchor is patched already",
                    PatchError::Unsupported => "anchor instruction cannot carry a trace",
                })
            })?,
        };
        let mut outcome = self.assemble_into_area(assemble);
        if rollover && matches!(outcome, Err(MCODE_FULL)) {
            self.full_flush("machine-code area full");
            outcome = self.assemble_into_area(assemble);
        }
        let (id, placed, entry, start, len) = match outcome {
            Ok(placed) => placed,
            Err(reason) => {
                if armed.is_none() {
                    unpatch_anchor(spec.code, spec.anchor, saved);
                }
                return Err(reason);
            }
        };
        let (code, anchor, kind) = (spec.code, spec.anchor, spec.kind);
        self.deps.adopt(id);
        let mut trace = Trace::new(id, spec, placed, entry, start, len);
        trace.installed_at.set(self.allocated());
        let generation = Rc::clone(&self.generation.borrow());
        trace.generation = Rc::clone(&generation);
        trace.slot = Some(Box::new(EntrySlot {
            pc: code.at(anchor),
            mcode: entry,
            enter: x2_jit_enter,
            extent: Cell::new(0),
            frames: Cell::new(0),
            untimed: Cell::new(0),
            entry: kind == AnchorKind::Entry,
            trace: true,
            entries: Cell::new(0),
            running: core::ptr::from_ref(&generation.running),
            flush_pending: core::ptr::from_ref(&generation.retired),
            direct: (!self.options.knobs().nodirect).then(direct_entry),
        }));
        trace.sync_slot();
        let trace = Rc::new(trace);
        {
            let mut state = self.state.borrow_mut();
            debug_assert_eq!(id, state.next_id());
            state.traces.push(Rc::clone(&trace));
            state.anchors.insert(
                pc,
                AnchorEntry {
                    trace: id,
                    code,
                    offset: anchor,
                    saved,
                },
            );
            state.armed.remove(&pc);
            if kind == AnchorKind::Stitch {
                state.stalled_stitches.remove(&pc);
            }
            state.stats.installed += 1;
            if kind != AnchorKind::Loop {
                state.link_targets += 1;
            }
        }
        // An armed stitch may already be cached at this address.
        self.forget_anchor(pc);
        self.ended_recording(pc, true);
        self.publish_slot(&trace);
        self.dump_event(
            format_args!("install trace {id}: {} at pc {anchor}, {} exits, {len} bytes", kind_name(kind), trace.snapshots.len()),
            || Event::Install {
                trace: id, trace_kind: kind_name(kind), code, pc: anchor,
                exits: trace.snapshots.len(), bytes: len, link: None,
            },
        );
        self.mark_recording(|| format!("record trace {id}: {} at pc {anchor}", kind_name(kind)));
        Ok(id)
    }

    /// Installs the sibling root of the root `of` ([`Engine::sibling_tail`]) at its anchor
    /// without the anchor: the anchored root keeps it, and side traces of its sibling exits
    /// link to this one.
    fn install_sibling(
        &self,
        spec: TraceSpec,
        assemble: &mut dyn FnMut(&mut Reservation<'_>, u32) -> Result<Placed, Abort>,
        of: u32,
    ) -> Result<u32, Abort> {
        let pc = spec.code.at(spec.anchor).addr();
        // A full area flushes at the next trip; the abort that follows ends this recording.
        let (id, placed, entry, start, len) = self.assemble_into_area(assemble)?;
        let (code, anchor, kind) = (spec.code, spec.anchor, spec.kind);
        self.deps.adopt(id);
        let mut trace = Trace::new(id, spec, placed, entry, start, len);
        trace.installed_at.set(self.allocated());
        trace.generation = Rc::clone(&self.generation.borrow());
        let trace = Rc::new(trace);
        {
            let mut state = self.state.borrow_mut();
            debug_assert_eq!(id, state.next_id());
            state.traces.push(Rc::clone(&trace));
            state.siblings.insert(pc, id);
            state.stats.installed += 1;
        }
        self.sibling_recording.set(None);
        self.ended_recording(pc, true);
        self.dump_event(
            format_args!("install trace {id}: sibling of trace {of} at pc {anchor}, {} exits, {len} bytes", trace.snapshots.len()),
            || Event::Install {
                trace: id, trace_kind: kind_name(kind), code, pc: anchor,
                exits: trace.snapshots.len(), bytes: len, link: None,
            },
        );
        self.mark_recording(|| format!("record trace {id}: sibling at pc {anchor}"));
        Ok(id)
    }

    /// Installs a side trace of exit `parent` whose machine code `assemble` writes (as for
    /// [`Self::install_trace`], with the parent exit's state stored into the frame by the
    /// trace's head), and patches the parent's exit to jump into it; its id. `start` identifies
    /// the recording and its resume instruction, which can belong to an inlined callee.
    /// A seeded side inside generator bodies keeps them virtual (§11 step C) and links like
    /// any other. A full area aborts without flushing (the parent may be on the
    /// native stack) and leaves the flush to the next trip ([`Self::area_full`]).
    pub fn install_side_trace(
        &self,
        parent: ParentExit,
        start: &TraceStart,
        assemble: &mut dyn FnMut(&mut Reservation<'_>, u32) -> Result<Placed, Abort>,
    ) -> Result<u32, Abort> {
        if self.flush_pending.get() {
            return Err(Abort("flush pending"));
        }
        self.under_limits(true)?;
        if !self.deps.pending_valid() || !self.deps.valid(parent.trace) {
            return Err(crate::deps::DEP_CHANGED);
        }
        let parent_trace = self
            .trace(parent.trace)
            .ok_or(Abort("parent trace flushed"))?;
        let linked = parent_trace
            .linked
            .get(parent.exit as usize)
            .ok_or(Abort("no such parent exit"))?;
        if linked.get() != 0 {
            return Err(Abort("parent exit is linked already"));
        }
        let (id, placed, entry, first, len) =
            self.assemble_into_area(assemble).inspect_err(|&error| {
                if error == MCODE_FULL {
                    self.area_full.set(true);
                }
            })?;
        let start_pc = start.anchor;
        let spec = TraceSpec {
            code: start.code,
            anchor: start_pc,
            kind: AnchorKind::Loop,
        };
        self.deps.adopt(id);
        let mut trace = Trace::new(id, spec, placed, entry, first, len);
        trace.generation = Rc::clone(&self.generation.borrow());
        trace.parent = Some(parent);
        trace.tree_root = Some(Rc::clone(parent_trace.tree_root.as_ref().unwrap_or(&parent_trace)));
        trace.installed_at.set(self.allocated());
        let trace = Rc::new(trace);
        {
            let mut state = self.state.borrow_mut();
            debug_assert_eq!(id, state.next_id());
            state.traces.push(Rc::clone(&trace));
            state.side_installs += 1;
        }
        self.ended_recording(0, true);
        // An exit inside inlined generator bodies, or a plain-loop root's tail, is not
        // patched directly: its side trace starts after the full restore (fast exit block,
        // which also checks polls). The fast block jumps into it instead of returning (and
        // never takes the slow path again); without a block, generator exits redirect at the
        // root's anchor.
        let plain_loop_tail = parent_trace.is_plain_loop_tail(parent.exit);
        let restore_link = plain_loop_tail
            || (!start.seed_generators
                && parent_trace
                    .snapshots
                    .get(parent.exit as usize)
                    .is_some_and(|snapshot| !snapshot.generators.is_empty()));
        if !restore_link {
            self.link_exit(&parent_trace, parent.exit, entry)?;
        } else if self.link_fast_tail(&parent_trace, parent.exit, entry)? {
            parent_trace.rearm_exit(parent.exit, u32::MAX);
            if plain_loop_tail {
                parent_trace.self_link.set(true);
            }
        }
        linked.set(id);
        // The tree grew: its root's short-run account starts over.
        let root = parent_trace.root();
        let depth = parent_trace.snapshots.get(parent.exit as usize).map_or(0, |snapshot| snapshot.frames.len());
        let site = crate::trace::SideSite { pc: start.pc.addr(), depth, parent };
        let mut sites = root.side_sites.borrow_mut();
        if !sites.contains(&site) {
            sites.push(site);
        }
        drop(sites);
        root.side_installs.update(|count| count + 1);
        root.side_bytes.update(|bytes| bytes + len);
        root.runs.set(0);
        root.window.set((0, 0));
        if let Some(slot) = &root.slot {
            slot.untimed.set(0);
        }
        self.count(|stats| &mut stats.installed);
        self.dump_event(
            format_args!(
                "install side trace {id} of trace {} exit {} at pc {start_pc}, {} exits, {len} bytes",
                parent.trace, parent.exit, trace.snapshots.len()
            ),
            || Event::Install {
                trace: id, trace_kind: "side", code: start.code, pc: start_pc,
                exits: trace.snapshots.len(), bytes: len, link: None,
            },
        );
        self.mark_recording(|| {
            format!(
                "record side trace {id} of {}/{} at pc {start_pc}",
                parent.trace, parent.exit
            )
        });
        Ok(id)
    }

    /// Patches exit `exitno` of `trace` to jump to `target` instead of the exit handler
    /// (LuaJIT `lj_asm_patchexit`).
    fn link_exit(&self, trace: &Trace, exitno: u32, target: *const u8) -> Result<(), Abort> {
        let origin = trace.start.addr() as u64;
        let target = target.addr() as u64;
        #[cfg(target_arch = "x86_64")]
        let writes: Vec<(usize, Vec<u8>)> =
            crate::asm::x64::patch_exit(origin, trace.exit_stubs, exitno, target)
                .map_err(|error| Abort(error.reason()))?
                .into_iter()
                .map(|(offset, bytes)| (origin as usize + offset, bytes.to_vec()))
                .collect();
        #[cfg(target_arch = "aarch64")]
        let writes: Vec<(usize, Vec<u8>)> = {
            // SAFETY: the trace's code is committed at `[start, start + len)` and stays mapped
            // until a flush, which cannot happen during this call.
            let code = unsafe { core::slice::from_raw_parts(trace.start, trace.len) };
            crate::asm::arm64::patch_exit(code, origin, trace.exit_stubs, exitno, target)
                .map_err(|error| Abort(error.reason()))?
                .into_iter()
                .map(|(offset, word)| (origin as usize + offset, word.to_le_bytes().to_vec()))
                .collect()
        };
        self.apply_link(trace, exitno, writes)
    }

    /// Patches the return of exit `exitno`'s fast exit block in `trace` to jump to `target`:
    /// the block restores everything, then enters the side trace instead of the interpreter.
    /// `Ok(false)` when the exit has no fast exit block.
    fn link_fast_tail(&self, trace: &Trace, exitno: u32, target: *const u8) -> Result<bool, Abort> {
        let Some(slot) = trace.fast_slot(exitno) else { return Ok(false) };
        let tail = slot.tail.get();
        let target = target.addr() as u64;
        #[cfg(target_arch = "x86_64")]
        let bytes = crate::asm::x64::patch_fast_tail(tail, target)
            .map_err(|error| Abort(error.reason()))?
            .to_vec();
        #[cfg(target_arch = "aarch64")]
        let bytes = crate::asm::arm64::patch_fast_tail(tail, target)
            .map_err(|error| Abort(error.reason()))?
            .to_le_bytes()
            .to_vec();
        self.apply_link(trace, exitno, vec![(tail as usize, bytes)])?;
        Ok(true)
    }

    /// Links a fast tail to another root, remembering its return jump for blacklisting.
    fn link_loop_tail(&self, source: &Trace, exitno: u32, target: &Trace) -> bool {
        let Some(slot) = source.fast_slot(exitno) else { return false };
        let from = slot.tail.get() as usize;
        let Ok(bytes) = jump_patch(from, target.entry.addr()) else { return false };
        let mut state = self.state.borrow_mut();
        let Some(area) = state.mcode.as_mut() else { return false };
        let Ok(mut patch) = area.patch() else { return false };
        let original = slot.loop_link.get().map_or_else(
            // SAFETY: `fast_slot` names a committed block in the current generation.
            || unsafe { (from as *const [u8; ENTRY_PATCH_BYTES]).read() },
            |(_, original)| original,
        );
        if patch.write(from as *mut u8, &bytes).is_err() {
            return false;
        }
        slot.loop_link.set(Some((target.id, original)));
        true
    }

    /// Links a hot non-tail fast exit block resuming at another live root's loop or stitch
    /// anchor straight into that root's entry when this trace guarantees the target's room.
    /// The fast exit block checks polls before jumping, and blacklisting the target unlinks it.
    fn link_anchor_exit(
        &self,
        trace: &Trace,
        exitno: u32,
        snapshot: &crate::trace::ExitSnapshot,
    ) -> bool {
        if self.flush_pending.get()
            || snapshot.kind != ExitKind::Guard
            || !snapshot.frames.is_empty()
            || !snapshot.generators.is_empty()
            || trace
                .linked
                .get(exitno as usize)
                .is_none_or(|linked| linked.get() != 0)
            || trace
                .fast_slot(exitno)
                .is_none_or(|slot| slot.loop_link.get().is_some())
        {
            return false;
        }
        let root = trace.root();
        let pc = trace.code.at(snapshot.pc);
        if pc == root.code.at(root.anchor) || pc == trace.code.at(trace.anchor) {
            return false;
        }
        let Some(target) = self
            .trace_at(trace.code, snapshot.pc)
            .and_then(|id| self.trace(id))
        else {
            return false;
        };
        if !matches!(target.kind, AnchorKind::Loop | AnchorKind::Stitch)
            || target.id == trace.id
            || target.id == root.id
        {
            return false;
        }
        let need = (target.room(), target.max_frames.get());
        let fits = if trace.parent.is_some() || self.running() > 1 {
            let floor = trace.floor.get();
            need.0 <= floor.0 && need.1 <= floor.1
        } else {
            trace.covers(need)
        };
        if !fits || !self.link_loop_tail(trace, exitno, &target) {
            return false;
        }
        target.link_in();
        trace.rearm_exit(exitno, u32::MAX);
        self.dump_trace(format_args!(
            "link exit {exitno} of trace {} to trace {}",
            trace.id, target.id
        ));
        true
    }

    /// Makes the root loop trace `id`, installed without `LOOP` and ending at its own anchor,
    /// a loop: its tail's fast exit block, which writes the state back to the frame, enters
    /// the trace again instead of leaving, so every pass runs the trace's slot loads and
    /// guards once more (its `POLL` still leaves for a pending poll). `false` when the tail
    /// has no fast exit block: the trace then leaves at the header after every pass.
    fn link_own_tail(&self, trace: &Trace, exitno: u32) -> bool {
        let id = trace.id;
        let at_anchor = trace.parent.is_none()
            && trace.kind == AnchorKind::Loop
            && trace.tail_code.get().is_none()
            && trace
                .snapshots
                .get(exitno as usize)
                .is_some_and(|snapshot| snapshot.frames.is_empty() && snapshot.pc == trace.anchor);
        let linked = at_anchor
            && self
                .link_fast_tail(trace, exitno, trace.entry)
                .unwrap_or(false);
        if linked {
            self.dump_trace(format_args!(
                "link tail {exitno} of trace {id} to its own start"
            ));
        }
        linked
    }

    /// Writes the patch `writes` (`(absolute address, bytes)`) linking exit
    /// `exitno` of `trace`, keeping the replaced bytes for `unlink_side`.
    fn apply_link(
        &self,
        trace: &Trace,
        exitno: u32,
        writes: Vec<(usize, Vec<u8>)>,
    ) -> Result<(), Abort> {
        let mut original = Vec::with_capacity(writes.len());
        {
            let mut state = self.state.borrow_mut();
            let area = state.mcode.as_mut().ok_or(Abort("no machine-code memory"))?;
            // A side link may patch the body or a detached block. Validate all the absolute
            // addresses against this generation before changing any of them.
            for (address, bytes) in &writes {
                if !area.contains(*address) || !address.checked_add(bytes.len() - 1).is_some_and(|end| area.contains(end)) {
                    return Err(Abort("exit patch outside committed code"));
                }
                // SAFETY: both endpoints are in the area's contiguous committed range.
                let old = unsafe { core::slice::from_raw_parts(*address as *const u8, bytes.len()) };
                original.push((*address, old.to_vec()));
            }
            let mut guard = area.patch().map_err(|_| Abort("machine-code protection failed"))?;
            for (address, bytes) in writes {
                guard.write(address as *mut u8, &bytes).map_err(|_| Abort("exit patch outside committed code"))?;
            }
        }
        let key = (u64::from(trace.id) << 32) | u64::from(exitno);
        self.exit_links.borrow_mut().insert(key, original);
        Ok(())
    }

    /// Reserves the free space, runs `assemble` in it and commits; the trace's id, placement,
    /// entry, first byte and length.
    fn assemble_into_area(
        &self,
        assemble: &mut dyn FnMut(&mut Reservation<'_>, u32) -> Result<Placed, Abort>,
    ) -> Result<(u32, Placed, *const u8, *const u8, usize), Abort> {
        let mut state = self.state.borrow_mut();
        if state.mcode_failed {
            return Err(Abort("no machine-code memory"));
        }
        if state.mcode.is_none() {
            match McodeArea::new(self.options.maxmcode()) {
                Ok(area) => state.mcode = Some(area),
                Err(error) => {
                    state.mcode_failed = true;
                    self.dump_trace(format_args!("{error}"));
                    return Err(Abort("no machine-code memory"));
                }
            }
        }
        let id = state.next_id();
        // The area leaves the state while the assembler runs, so the state is not borrowed
        // then: a collection reports the engine's roots through it (`report_roots`).
        let Some(mut area) = state.mcode.take() else {
            return Err(Abort("no machine-code memory"));
        };
        drop(state);
        let result = Self::assemble_in(&mut area, id, assemble);
        self.state.borrow_mut().mcode = Some(area);
        result
    }

    /// [`Self::assemble_into_area`] in `area`, taken out of the state; a trace that does not
    /// fit grows the area and is assembled again before the caller sees [`MCODE_FULL`].
    fn assemble_in(
        area: &mut McodeArea,
        id: u32,
        assemble: &mut dyn FnMut(&mut Reservation<'_>, u32) -> Result<Placed, Abort>,
    ) -> Result<(u32, Placed, *const u8, *const u8, usize), Abort> {
        loop {
            match Self::assemble_once(area, id, assemble) {
                Err(MCODE_FULL) if area.grow() => {}
                result => return result,
            }
        }
    }

    /// One attempt of [`Self::assemble_in`] in the area's usable free space.
    fn assemble_once(
        area: &mut McodeArea,
        id: u32,
        assemble: &mut dyn FnMut(&mut Reservation<'_>, u32) -> Result<Placed, Abort>,
    ) -> Result<(u32, Placed, *const u8, *const u8, usize), Abort> {
        let mut reservation = match area.reserve() {
            Ok(reservation) => reservation,
            Err(McodeError::Full) => return Err(MCODE_FULL),
            Err(_) => return Err(Abort("machine-code protection failed")),
        };
        let size = reservation.buffer().len();
        let placed = assemble(&mut reservation, id)?;
        let (start, entry) = (placed.start, placed.entry);
        if start > entry || entry >= size || placed.exit_stubs >= size - start {
            return Err(Abort("assembler returned offsets outside its code"));
        }
        let lo = reservation.lo();
        let first = reservation.commit(start).map_err(|_| MCODE_FULL)?;
        Ok((
            id,
            placed,
            lo.wrapping_add(entry).cast_const(),
            first,
            size - start,
        ))
    }

    /// Unpatches every anchor and forgets every trace and penalty (machine code is freed
    /// when no trace runs; see the module docs).
    fn release_all(&self) {
        if crate::perf::wants_markers() {
            crate::perf::span(crate::perf::now(), "flush");
        }
        let anchors = {
            let mut state = self.state.borrow_mut();
            let mut anchors = core::mem::take(&mut state.anchors);
            // The baseline tier's anchors are not traces: a trace flush keeps them.
            state.anchors = anchors
                .iter()
                .filter(|(_, anchor)| anchor.trace == BASELINE_ANCHOR)
                .map(|(&pc, &anchor)| (pc, anchor))
                .collect();
            anchors.retain(|_, anchor| anchor.trace != BASELINE_ANCHOR);
            anchors
        };
        self.anchor_cache.borrow_mut().fill(None);
        for anchor in anchors.values() {
            unpatch_anchor(anchor.code, anchor.offset, anchor.saved);
        }
        {
            let mut state = self.state.borrow_mut();
            state.penalties.clear();
            state.armed.clear();
            state.stalled_stitches.clear();
            // Code addresses may be reused once the traces stop rooting their code.
            state.failures.clear();
            state.productive.clear();
            state.barren.clear();
            state.unprofitable.clear();
            state.left.clear();
            state.watched.clear();
            state.deferred.clear();
            state.nests.clear();
            state.no_nest.clear();
            state.failed_inner.clear();
            state.no_apart.clear();
            state.sibling_exits.clear();
            state.siblings.clear();
            state.sibling_tries.clear();
            state.handed.clear();
            state.nest_waits.clear();
            state.prompt.clear();
            state.trip_clock.clear();
        }
        self.caller_hits.borrow_mut().clear();
        self.deps.flush();
        self.free_code();
    }

    /// Retires `trace` for `reason` (a root trace that costs more than it saves): unpatches
    /// its anchor so it is never entered again there (running entries finish normally; its
    /// code and metadata stay until the next flush, and other traces' links still jump into
    /// it until a new root of the anchor adopts them, [`Self::adopt_links`], or its entry is
    /// cut, [`Self::cut_entry`]) and penalises the anchor, so it is re-recorded later; a
    /// `permanent` retirement, or the [`MAX_RETIRES`]th of an anchor, blacklists it and turns
    /// same-frame tail links into its retired roots back into exits for the run.
    pub(crate) fn retire(&self, trace: &Trace, reason: Abort, permanent: bool) {
        let pc = trace.code.at(trace.anchor);
        let replacing = reason == crate::introspect::inline_ir::REPLACED
            || reason == TAIL_TARGET_BLACKLISTED;
        let (entry, retires) = {
            let mut state = self.state.borrow_mut();
            if state
                .anchors
                .get(&pc.addr())
                .is_none_or(|entry| entry.trace != trace.id)
            {
                return;
            }
            let entry = state.anchors.remove(&pc.addr());
            drop(state);
            self.forget_anchor(pc.addr());
            let mut state = self.state.borrow_mut();
            if trace.kind == AnchorKind::Stitch && reason == NO_PROGRESS {
                state.stalled_stitches.insert(pc.addr());
            }
            let retires = if replacing {
                0
            } else {
                let retires = state.retires.entry(pc.addr()).or_insert(0);
                *retires = retires.saturating_add(1);
                *retires
            };
            (entry, retires)
        };
        let Some(entry) = entry else {
            return;
        };
        unpatch_anchor(entry.code, entry.offset, entry.saved);
        self.unpublish_slot(trace);
        self.superseded
            .borrow_mut()
            .entry(pc.addr())
            .or_default()
            .push(trace.id);
        self.release_anchor_exits(trace);
        self.count(|stats| &mut stats.retired);
        self.dump_event(
            format_args!("retire trace {}: {}", trace.id, reason.0),
            || Event::Retire { trace: trace.id, reason: reason.0, permanent },
        );
        if replacing {
            if trace.kind == AnchorKind::Stitch {
                self.arm_stitch(trace.code, trace.anchor);
                if let Some((left, _)) = self.state.borrow_mut().armed.get_mut(&pc.addr()) {
                    *left = 1;
                }
            } else {
                self.park(trace.code, trace.kind, trace.anchor, 1);
            }
            return;
        }
        if permanent || retires >= MAX_RETIRES {
            {
                let mut state = self.state.borrow_mut();
                state.blacklist.insert(pc.addr());
                state.stats.blacklisted += 1;
            }
            self.park(trace.code, trace.kind, trace.anchor, u16::MAX);
            self.dump_trace(format_args!("blacklist anchor at pc {}", trace.anchor));
            self.unlink_blacklisted_tails(pc.addr());
            return;
        }
        let start = TraceStart {
            code: trace.code,
            kind: trace.kind,
            anchor: trace.anchor,
            pc,
            latch: core::ptr::null(),
            base: core::ptr::null_mut(),
            parent: None,
            seed_generators: false,
            nest: false,
            apart: false,
        };
        self.abort(&start, reason);
    }

    /// Whether the root loop anchored at address `pc` may be retrained for `kind` (and notes
    /// that it is): once per kind, so one kind of change (an accumulator that became a float
    /// in each call's first pass) does not use up another's (the items that became floats
    /// later), and only while the anchor has retired fewer than `MAX_RETIRES - 1` traces, so
    /// a retraining never brings it to the blacklist.
    fn take_retrain(&self, pc: usize, kind: Retrain) -> bool {
        let mut state = self.state.borrow_mut();
        let retires = state.retires.get(&pc).copied().unwrap_or(0);
        let done = state.retrains.entry(pc).or_insert(Retrain(0));
        if done.0 & kind.0 != 0 || retires.saturating_add(1) >= MAX_RETIRES {
            return false;
        }
        done.0 |= kind.0;
        true
    }

    /// [`Self::retire`] for a root trace whose guard showed that the program changed its ways
    /// (a table that was filled is now updated, a speculated divisor varies): the anchor's
    /// next arrival records again, without the wait of its penalty. Meanwhile the interpreter
    /// runs the loop, calls included, and every function the trace inlined counts entries: a
    /// wait would let their entry anchors trip first (with the baseline tier their threshold
    /// is the lower one), and the loop, recorded last, would end at a link into an entry
    /// trace instead of inlining the call. The give-up is still counted, so an anchor that
    /// keeps retraining is blacklisted as any other.
    fn retrain(&self, trace: &Trace, reason: Abort) {
        let pc = trace.code.at(trace.anchor);
        let anchored = self
            .state
            .borrow()
            .anchors
            .get(&pc.addr())
            .is_some_and(|entry| entry.trace == trace.id);
        self.retire(trace, reason, false);
        if anchored && !self.is_blacklisted(pc) {
            self.park(trace.code, trace.kind, trace.anchor, 1);
        }
    }

    /// Drops the traces and empties the machine-code area. When entries of the current
    /// generation still run (a thread parked inside a trace's helper call, docs/design/
    /// threads.md §7.5), the generation is retired instead: every way into its code from
    /// outside closed (`close_generation`), its area, traces and exit counters kept aside
    /// until those entries return ([`Self::reap`]), and a new generation starts with a fresh
    /// area at once. When a way in cannot be closed, the flush waits for the entries
    /// (`flush_pending`), as without generations.
    fn free_code(&self) {
        let busy = self.generation.borrow().running.get() > 0;
        if busy && !self.close_generation() {
            self.generation.borrow().retired.set(true);
            self.flush_pending.set(true);
            return;
        }
        // Codes stop pointing at slots and tables before they are freed (the traces root
        // the codes until `traces` is cleared below).
        let mut state = self.state.borrow_mut();
        for trace in &state.traces {
            self.unpublish_slot(trace);
        }
        for (code, _) in self.loop_slots.borrow_mut().drain().map(|(_, entry)| entry) {
            code.set_jit_loops(core::ptr::null(), 0);
        }
        self.exit_links.borrow_mut().clear();
        self.superseded.borrow_mut().clear();
        self.deps.release();
        state.first_id = state.next_id();
        if busy {
            let traces = core::mem::take(&mut state.traces);
            let generation = core::mem::take(&mut *self.generation.borrow_mut());
            generation.retired.set(true);
            let area = state.mcode.take();
            drop(state);
            self.retired.borrow_mut().push(RetiredGeneration {
                generation,
                traces,
                _area: area,
            });
        } else {
            state.traces.clear();
            if let Some(area) = state.mcode.as_mut() {
                if area.size() == self.options.maxmcode() {
                    area.flush();
                } else {
                    state.mcode = None;
                }
            }
        }
        self.flush_pending.set(false);
    }

    /// Closes every way into the current generation's code from outside it, so a retired
    /// generation is only left, never entered: root traces without a loop (whose entries may
    /// rely on dependencies, `crate::deps`) jump from their entry to their exit 0, side traces
    /// are unlinked from their parents' exits. False when some trace could not be closed.
    fn close_generation(&self) -> bool {
        let traces = self.state.borrow().traces.clone();
        traces.iter().all(|trace| {
            if trace.parent.is_some() {
                self.unlink_side(trace, false)
            } else {
                trace.kind == AnchorKind::Loop || self.patch_entry_exit(trace)
            }
        })
    }

    /// Trace entries on the native stacks of every thread, in every generation.
    pub(crate) fn running(&self) -> u32 {
        let retired: u32 = self
            .retired
            .borrow()
            .iter()
            .map(|old| old.generation.running.get())
            .sum();
        self.generation.borrow().running.get() + retired
    }

    /// Frees the retired generations none of whose entries runs any more (unmapping their
    /// machine code).
    fn reap(&self) {
        if self.retired.borrow().is_empty() {
            return;
        }
        let freed: Vec<RetiredGeneration> = {
            let mut retired = self.retired.borrow_mut();
            let (free, keep) = core::mem::take(&mut *retired)
                .into_iter()
                .partition(|old| old.generation.running.get() == 0);
            *retired = keep;
            free
        };
        drop(freed);
    }

    /// A trace of a retired generation by id (an exit of code still on some stack).
    pub(crate) fn retired_trace(&self, id: u32) -> Option<Rc<Trace>> {
        self.retired
            .borrow()
            .iter()
            .flat_map(|old| old.traces.iter())
            .find(|trace| trace.id == id)
            .cloned()
    }

    /// The Rust half of an exit of trace `id` through exit `exitno`; see
    /// [`crate::exit::x2_jit_exit`].
    ///
    /// # Safety
    /// As [`crate::exit::x2_jit_exit`].
    pub(crate) unsafe fn exit(
        &self,
        th: *mut Thread,
        state: &ExitState,
        id: u32,
        exitno: u32,
        resume: &mut *const u8,
    ) -> u64 {
        let current = self.trace(id);
        let retired = current.is_none();
        let trace = current.or_else(|| self.retired_trace(id));
        if let Some(trace) = &trace
            && exitno as usize == trace.snapshots.len()
        {
            // The step exit: `x2_jit_step` left its driver (a return or an exception out of
            // an `ENTRY` frame, or a poll to service); the state is in memory and its word is in
            // the result register.
            self.count(|stats| &mut stats.step_exits);
            // (A step in inlined frames that ended at another boundary than the recorded one
            // left them real: the driver goes on there.)
            return match state.gpr[STEP_RESULT_INDEX] {
                crate::exit::STEP_ELSEWHERE => EXIT_CONTINUE,
                word => word,
            };
        }
        let Some(trace) = trace.filter(|trace| (exitno as usize) < trace.snapshots.len()) else {
            // SAFETY: caller contract; nothing else borrows the interpreter state here.
            let vm = unsafe { VmThread::from_thread(th) };
            let _ = vm
                .rt
                .raise(Exc::SystemError, "x2: exit of an unknown trace");
            return EXIT_RAISE;
        };
        let snapshot = &trace.snapshots[exitno as usize];
        if retired || (exitno == 0 && trace.entry_cut.get()) {
            // A trace of a retired generation, still on a stack: restore and leave, nothing
            // grows from it or is patched into it any more. So does a link into a retired
            // root whose entry was cut (`cut_entry`): the interpreter goes on at its anchor,
            // from the next link on through a fast exit block that never comes back here
            // (`release_anchor_exits` made exit 0 eligible).
            if !retired {
                self.promote_exit(&trace, exitno, state, (0, u32::MAX));
            }
            if snapshot.kind != ExitKind::Sync {
                let code = if trace.tail.get() == Some(exitno) {
                    trace.tail_code.get().unwrap_or(trace.code)
                } else {
                    trace.code
                };
                // SAFETY: as below: the trace was entered with room for its snapshots, and
                // `state` is its exit handler's.
                if !unsafe { restore(th, code, state.base(), state, snapshot) } {
                    return EXIT_RAISE;
                }
            }
            return if snapshot.kind == ExitKind::Raise {
                EXIT_RAISE
            } else {
                EXIT_CONTINUE
            };
        }
        // An exit taken only because a poll is pending: a fast exit block that diverted to
        // this handler with its hot count not run down to zero (it tests the poll word's
        // trace bits), or a `POLL` at a loop header or link. When a signal, a GIL
        // hand-off or overdue collector work arrives depends on the OS or the allocator's
        // schedule (which the code cache's hits change), not on the program: such an exit
        // feeds no counter, no hot exit, no retirement and no run model (§10.5
        // "Determinism"). It restores as the block would and services the poll; after a
        // `POLL` the run goes on in the trace as one run. Collector work alone
        // (`POLL_WEAKREF`) makes no trace code leave: it is serviced below at an exit taken
        // anyway. (Write barriers a collection armed are taken by the blocks themselves.)
        // SAFETY: caller contract: `th` is the running thread.
        let polled = unsafe { (*th).pending_poll() } & Thread::TRACE_POLL_BITS != 0;
        let fast_count = trace.fast_slot(exitno).map(|slot| slot.counter.get());
        let diverted = polled && fast_count.is_some_and(|left| left != 0);
        // The link's wide stores share its poll stub. If one needs to box a big int, the
        // link would have left even without a poll, so the tail exit still counts.
        let link_poll = polled
            && trace.exit_kind(exitno as usize) == ExitKind::LinkPoll
            && snapshot
                .entries
                .iter()
                .filter(|entry| entry.ty == crate::trace::BoxType::Wide)
                // SAFETY: these are the exiting trace's saved registers and spills.
                .all(|entry| Value::int(unsafe { state.raw(entry.loc) }.cast_signed()).is_some());
        let loop_poll = polled
            && trace.parent.is_none()
            && trace.kind == AnchorKind::Loop
            && snapshot.frames.is_empty()
            && snapshot.generators.is_empty()
            && snapshot.pc == trace.anchor
            && !(trace.tail_unlinked.get() && trace.tail.get() == Some(exitno));
        if diverted || loop_poll || link_poll {
            if snapshot.kind != ExitKind::Sync {
                let code = if trace.tail.get() == Some(exitno) {
                    trace.tail_code.get().unwrap_or(trace.code)
                } else {
                    trace.code
                };
                // SAFETY: as below.
                if !unsafe { restore(th, code, state.base(), state, snapshot) } {
                    return EXIT_RAISE;
                }
            }
            if snapshot.kind == ExitKind::Raise {
                return EXIT_RAISE;
            }
            let dest = if link_poll {
                trace.link_poll_target.get()
            } else {
                loop_poll.then_some(trace.id)
            };
            // A framed loop link restores the callee; its native destination
            // expects that BASE, not the outer trace's. Keep the expected base
            // across the poll so a change by its callback still rejects re-entry.
            let continuation = dest.map(|id| {
                (
                    id,
                    // SAFETY: restore just published the destination on this thread.
                    unsafe { (*th).base },
                    vm::gil::current_thread_state(),
                    self.state.borrow().stats.link_changes(),
                )
            });
            // SAFETY: caller contract; nothing else borrows the interpreter state here.
            let vm = unsafe { VmThread::from_thread(th) };
            if vm.rt.thread().pending_poll() != 0 && !Self::service_poll(vm) {
                return EXIT_RAISE;
            }
            // A loop or link poll restarts at the destination's guards without making
            // another interpreter entry (including through a fast slot) or ending this run.
            if let Some((id, destination_base, thread, changes)) = continuation
                && thread == vm::gil::current_thread_state()
                && let Some(entry) =
                    self.poll_destination(&trace, (id, snapshot.pc), vm, destination_base, changes)
            {
                *resume = entry;
            }
            return EXIT_CONTINUE;
        }
        // A hot exit that resumes at another tree's loop anchor (an outer loop leaving into
        // its inner loop's trace, where no side trace may start), not run down by a fast
        // block: that anchor would enter its trace at once, so the exit enters it itself.
        if !polled
            && fast_count != Some(0)
            && snapshot.frames.is_empty()
            // SAFETY: a snapshot without frames resumes at an instruction of the trace's code.
            && vm::jit_api::is_anchor(unsafe { trace.code.at(snapshot.pc).read() }.op_byte())
            // SAFETY: caller contract.
            && let Some(word) = unsafe { self.exit_into_anchor(th, state, &trace, exitno, resume) }
        {
            return word;
        }
        // The exit's fast exit block ran its hot count down to zero (read before any re-arm).
        let fast_zero = fast_count == Some(0);
        let counter = &trace.exit_counts[exitno as usize];
        counter.set(counter.get().saturating_add(1));
        // The final snapshot of a trace without `LOOP` has its own exit handling.
        let tail = trace.tail.get() == Some(exitno);
        let root = trace.root();
        // A cold restore that used to be handled entirely in machine code is not a
        // hot return notification. In particular it must not arm a caller's stitch.
        let warming = trace.pending_fast.borrow().contains(exitno);
        let hotexit = self.exit_threshold(&trace, exitno);
        // Tried once, at the third exit, or at the next exit after the exit became eligible
        // later (`release_anchor_exits`).
        let promoted = counter.get() >= self.options.hotexit().clamp(1, 3)
            && self.promote_exit(&trace, exitno, state, (counter.get(), hotexit));
        // An exit back at the anchor of a tree that no longer holds it: its root was retired
        // or invalidated, and only links into it still run it (`release_anchor_exits`).
        let released = Self::back_at_anchor(&trace, exitno) && !self.holds_anchor(root);
        let mut tail_side = false;
        let mut call_tail = false;
        let mut plain_loop_tail = false;
        if tail {
            // The interpreter makes the call the trace stopped at: the word after it is a
            // stitch point once the tail is hot (a fast tail counted down to zero, or
            // `hotexit` slow ones; docs/contracts/jit.md §15).
            let hot_tail = fast_zero || counter.get() >= hotexit;
            // The tail of an entry or stitch root at a loop header of its own frame (recorded
            // before that loop had a trace, so not linked to it): once the loop has a trace,
            // the tail's fast exit block, which writes the state back, jumps straight into it
            // (deltablue's `satisfy` stitches into its `while pending` loop: 927 k tail exits).
            let loop_tail = trace.parent.is_none()
                && trace.kind != AnchorKind::Loop
                && trace.tail_code.get().is_none()
                && snapshot.frames.is_empty()
                && trace.code.loops().contains(&snapshot.pc);
            // A root loop trace compiled without `LOOP` (e.g. a rotating multi-yield generator
            // whose state changes each iteration) ends at its own anchor through a fast exit
            // block; once hot, grow a side trace at its tail to keep the cycle compiled.
            plain_loop_tail = trace.is_plain_loop_tail(exitno)
                && trace.fast_slot(exitno).is_some()
                && snapshot.frames.is_empty()
                && snapshot.generators.is_empty()
                && snapshot.sunk.is_empty()
                && snapshot.pc == trace.anchor
                && trace
                    .linked
                    .get(exitno as usize)
                    .is_some_and(|linked| linked.get() == 0)
                && trace
                    .side_aborts
                    .get(exitno as usize)
                    .is_some_and(|aborts| aborts.get() < SIDE_MAX_ABORTS);
            let mut linked = false;
            if loop_tail
                && hot_tail
                && let Some(target) = self
                    .trace_at(trace.code, snapshot.pc)
                    .and_then(|target| self.trace(target))
                && target.kind == AnchorKind::Loop
                && target.id != trace.id
            {
                // The jump skips the loop trace's own entry checks: this root guarantees the
                // loop's value-stack room and frames (same frame, same BASE), as `jit::compile`
                // makes a root cover the links it knows when it installs: its entry checks
                // them from now on, unless links into this root already rely on its room
                // (jit.md §14 "Room"); then only a loop that fits its floor is linked.
                linked = trace.covers(target.link_in()) && self.link_loop_tail(&trace, exitno, &target);
                if linked {
                    self.dump_trace(format_args!(
                        "link tail {exitno} of trace {id} to trace {}",
                        target.id
                    ));
                }
            }
            // A `Return` tail comes back now and then: each time it arms the continuation of
            // the caller it returns to, and different calls return to different callers. A
            // loop tail too, until its loop has a trace to link to.
            let grow_return = trace.returns.get() && !self.options.knobs().noreclink
                // SAFETY: the exit's BASE is the returning frame, live on the value stack.
                && !unsafe { Self::site_full(root, trace.code, (trace.code.at(snapshot.pc), snapshot.frames.len()), state.base()) };
            let grow_tail = loop_tail || plain_loop_tail || trace.tail_unlinked.get();
            let rearm = if grow_return
                || trace.stitch.get().is_some()
                || (grow_tail && !linked)
            {
                RETURN_REARM
            } else {
                u32::MAX
            };
            if promoted && trace.own_tail.get() && self.link_own_tail(&trace, exitno) {
                trace.rearm_exit(exitno, u32::MAX);
            } else if !promoted || hot_tail {
                trace.rearm_exit(exitno, rearm);
            }
            if let Some(cont) = trace.stitch.get()
                && hot_tail
            {
                self.arm_stitch(trace.code, cont);
            }
            if grow_return && (!warming || hot_tail) {
                // Once the continuation it returns to has a trace, the hot tail grows a side
                // trace at the `RETURN`: a bare return link into that trace (and, through its
                // caller guard's exit, into the other callers' continuations), so recursion
                // whose base case is the recorded path (binary_trees' `check`) returns in
                // machine code instead of through the interpreter.
                // SAFETY: the exit's BASE is the returning frame, live on the value stack.
                if let Some((code, offset)) = unsafe { return_continuation(state.base()) } {
                    self.arm_stitch(code, offset);
                    tail_side = hot_tail
                        && snapshot.kind == ExitKind::Guard
                        && snapshot.frames.is_empty()
                        && snapshot.sunk.is_empty()
                        && snapshot.generators.is_empty()
                        && self.trace_at(code, offset).is_some();
                }
            }
            // An entry or stitch trace that stops at the header of a loop without a trace (a
            // short loop whose own recordings leave it, a comprehension over two items) ends
            // there at every call, also when other traces' calls link into it, retired or
            // not: once that tail is hot it grows a side trace, which runs the untraced loop
            // through to the trace's next stop (deltablue's `inputs()`: 964 k tail exits).
            tail_side = tail_side
                || (hot_tail
                    && grow_tail
                    && trace.exit_kind(exitno as usize) == ExitKind::Guard
                    && snapshot.sunk.is_empty()
                    && snapshot.generators.is_empty());
            // The hot tail of a trace that ended before a call: a side trace may grow at the
            // call, decided below from the callee the restored frame holds.
            call_tail = hot_tail
                && trace.stitch.get().is_some()
                && trace.exit_kind(exitno as usize) == ExitKind::Guard
                && snapshot.frames.is_empty()
                && snapshot.sunk.is_empty()
                && snapshot.generators.is_empty();
        } else if fast_zero {
            // The fast exit block counted the exit hot: re-arm it, and let the exit be hot.
            counter.set(counter.get().max(hotexit));
            trace.rearm_exit(exitno, hotexit.max(1));
        }
        let hot = !tail && counter.get() == hotexit;
        {
            let mut stats = self.state.borrow_mut();
            stats.stats.exits += 1;
            // SAFETY: caller contract; this only updates the running attachment's counter.
            let local = unsafe { &VmThread::from_thread_ref(th).jit_local };
            local.trace_exits.set(local.trace_exits.get() + 1);
            if hot {
                stats.stats.hot_exits += 1;
            }
        }
        let event = if hot {
            self.dump_event(
                format_args!("hot exit {exitno} of trace {id}"),
                || Event::Exit { trace: id, exit: exitno, count: counter.get(), side_started: false },
            )
        } else {
            None
        };
        if snapshot.kind != ExitKind::Sync {
            // A return link's tail snapshot lies in the caller's code (§14.1).
            let code = if tail {
                trace.tail_code.get().unwrap_or(trace.code)
            } else {
                trace.code
            };
            // SAFETY: caller contract: the trace was entered with room for its deepest
            // snapshot (`enter`), and `state` is its exit handler's.
            if !unsafe { restore(th, code, state.base(), state, snapshot) } {
                // Materialising a sunk object raised (out of memory).
                return EXIT_RAISE;
            }
        }
        if snapshot.kind == ExitKind::Raise {
            return EXIT_RAISE;
        }
        let anchor = trace.code.at(trace.anchor);
        // SAFETY: caller contract; the resume point is published.
        let resume = unsafe { (*th).pc };
        // A trace that ended before a call (its recording could not follow the callee, a
        // function without an entry trace then) hands every pass to the interpreter for that
        // call. Once the callee has an entry trace, a recording made now would not end there:
        // it follows the callee or links into that trace. The hot tail grows a side trace at
        // the call, which records exactly that.
        // SAFETY: caller contract; nothing else borrows the interpreter state here.
        let vm = unsafe { VmThread::from_thread(th) };
        // SAFETY: restore published the frame the call is made in at the trace's BASE, and
        // the tail resumes at the call.
        let tail_side = tail_side || (call_tail && unsafe { self.calls_traced_entry(vm, trace.code, resume, state.base()) });
        if released {
            // The anchor enters another root or none: nothing to decline, grow or retire, and
            // the exit's fast exit block (promoted above) need not come back.
            trace.rearm_exit(exitno, u32::MAX);
            if vm.rt.thread().pending_poll() != 0 && !Self::service_poll(vm) {
                return EXIT_RAISE;
            }
            return EXIT_CONTINUE;
        }
        // A hot non-tail exit resuming at another live root's loop or stitch anchor:
        // `start_side` will not record at another tree's anchor, so link its fast exit block
        // straight to that root when this trace guarantees the target's room.
        if !tail
            && (fast_zero || counter.get() >= hotexit)
            && snapshot.frames.is_empty()
            && snapshot.generators.is_empty()
            && snapshot.kind == ExitKind::Guard
            // SAFETY: a snapshot without frames resumes at an instruction of the trace's code.
            && vm::jit_api::is_anchor(unsafe { trace.code.at(snapshot.pc).read() }.op_byte())
        {
            if self.link_anchor_exit(&trace, exitno, snapshot) {
                if vm.rt.thread().pending_poll() != 0 && !Self::service_poll(vm) {
                    return EXIT_RAISE;
                }
                return EXIT_CONTINUE;
            }
            let pc = trace.code.at(snapshot.pc);
            if fast_zero
                && pc != root.code.at(root.anchor)
                && pc != trace.code.at(trace.anchor)
                && self.trace_at(trace.code, snapshot.pc).is_some()
            {
                trace.rearm_exit(exitno, RETURN_REARM);
            }
        }
        // The tail of a sibling exit's side trace, back at its root's anchor on a pass the root
        // rejects: it links to the anchor's sibling root, or one is recorded from this pass.
        if tail
            && snapshot.frames.is_empty()
            && let Some(parent) = trace.parent
            && self.state.borrow().sibling_exits.contains(&(parent.trace, parent.exit))
        {
            let root = trace.root();
            if root.code == trace.code && resume == root.code.at(root.anchor) {
                self.sibling_tail(vm, &trace, &root);
                if vm.rt.thread().pending_poll() != 0 && !Self::service_poll(vm) {
                    return EXIT_RAISE;
                }
                return EXIT_CONTINUE;
            }
        }
        // Exits with inlined frames start side traces that keep the frames virtual (the head
        // stores their slots, docs/contracts/jit.md §10.5; sunk objects are materialised by
        // the head, `exit::x2_jit_unsink`, a sunk closure running in a frame among them, which
        // the side trace then loads from its slot); a generator frame the head cannot hand over.
        let recordable = !tail
            && snapshot.kind == ExitKind::Guard
            && (snapshot.frames.is_empty() || !self.options.knobs().noframeside)
            && snapshot.frames.iter().all(|frame| frame.function.constant().is_some() ||
                frame.base_slot.checked_add_signed(FUNC_SLOT as i32).is_some_and(|slot|
                    snapshot.entries.iter().any(|e| e.slot == slot)))
            && (snapshot.sunk.is_empty() || !self.options.knobs().nosunkside)
            && snapshot.generators.is_empty()
            // A head makes delayed stores (jit-ir.md §5.10; those naming a sunk object in its
            // unsink call, `exit::x2_jit_unsink`) unless their value is a wide int.
            && snapshot
                .stores
                .iter()
                .all(|store| store.ty != Some(crate::trace::BoxType::Wide));
        // (Wide ints are boxed by the head's unsink call, which may allocate a big int:
        // `ExitSnapshot::unsinks`.)
        // An exit inside inlined generator bodies of a root loop trace: its side trace starts
        // after the full restore, at the consumer's `ITER_NEXT` where the exit resumes; the
        // exit's fast block enters it (`link_fast_tail`), or at the root's anchor the engine
        // does at the next entry attempt (`redirect`).
        let restore_side = !tail
            && snapshot.kind == ExitKind::Guard
            && snapshot.frames.is_empty()
            && !snapshot.generators.is_empty()
            // (Wide ints: the full restore boxes them; the fast block that enters the side
            // trace boxes those in the immediate range and leaves the others to the handler.)
            && (trace.parent.is_none() || (SEED_GENERATORS && seedable(snapshot)))
            && trace.kind == AnchorKind::Loop
            && trace.code.offset_of(resume).is_some();
        // A side trace leaving where it started made no progress: a side trace of that exit
        // would record the same thing again.
        // (A tail exit there ran the trace's whole path: that is progress.)
        // Except at a `RETURN`: its first guards check the caller (fib's two call sites), so a
        // failing one starts a side trace that links to the other caller's continuation.
        // (An exit inside inlined generator bodies made progress even when it resumes at the
        // side trace's start, the consumer's `ITER_NEXT`: the chain advanced.)
        // A side trace that starts inside inlined frames (its parent exit's frames) leaves
        // where it started when the exit has the same frames and pc (asyncio gather: 200
        // chained side traces of one helper's guard at its own start).
        let root_start =
            !tail && trace.parent.is_none() && snapshot.frames.is_empty() && resume == anchor;
        let side_start = !tail
            && snapshot.generators.is_empty()
            && trace.parent.is_some_and(|parent| {
                if snapshot.frames.is_empty() {
                    return resume == anchor;
                }
                self.trace(parent.trace).is_some_and(|up| {
                    up.snapshots.get(parent.exit as usize).is_some_and(|start| {
                        start.pc == snapshot.pc && start.frames == snapshot.frames
                    })
                })
            });
        // Only a return to the start needs this exception. A restored exit into the loop
        // frame resumes at its snapshot pc, whose instruction the trace knows; elsewhere, at
        // an anchor the word holds its patch, and its saved byte tells whether it is a RETURN.
        let in_frame = snapshot.kind != ExitKind::Sync
            && snapshot.frames.is_empty()
            && snapshot.generators.is_empty();
        let returns = (root_start || side_start)
            && if in_frame {
                trace.resumes_at_return(exitno)
            } else {
                // SAFETY: restore published the resume instruction.
                let byte = unsafe { resume.read() }.op_byte();
                let op = if vm::jit_api::is_anchor(byte) {
                    self.saved_byte(resume).and_then(Op::from_u8)
                } else {
                    Op::from_u8(byte)
                };
                matches!(op, Some(Op::RETURN | Op::RETURN_NONE))
            };
        let no_progress = side_start && !returns;
        if trace.kind == AnchorKind::Entry && trace.parent.is_none() && exitno == 0 {
            self.note_entry_guard_exit(&trace);
        }
        // Progress, independent of any clock: an exit of any trace of the tree that resumes
        // at its root's anchor makes the interpreter run that instruction before a trace may
        // be entered there again (LuaJIT exits to `startins`). Otherwise the root's guard and
        // a side trace's guard at the same start can bounce forever without executing it
        // (richards: two task classes at the scheduler's header). Such exits get no fast
        // exit block (`compile.rs`), so they all come here. A tail exit too: a stitch trace
        // whose path ends where it started (x86-64 `jit_pipeline_throw`: an empty stitch trace
        // at a `YIELD` re-entered itself for good).
        if snapshot.frames.is_empty() && resume == root.code.at(root.anchor) {
            vm.jit_local.decline_once.set(resume.addr());
        }
        // A side trace's guard at its own start that fails on a value its recording did not
        // see (another receiver class at a polymorphic header) grows a side trace there in
        // turn, which records that value's path: up to `START_CHAIN_MAX` deep.
        // Not at a helper's decline (`SNAP_DECLINED`): the next link would record the same
        // call, which declines the same way (a chain of copies, each running the helper).
        let start_chain = no_progress
            && recordable
            && !snapshot.declined
            && self.start_chain(&trace) < START_CHAIN_MAX;
        let exhausted_start = no_progress && !start_chain;
        if hot {
            self.note_sibling_exit(&trace, exitno, snapshot, counter.get());
        }
        if hot && snapshot.speculated {
            // The value the recording speculated on varies (a divisor, an absent key's
            // filter bit): the instruction (where the exit resumes) no longer speculates.
            crate::record::refuse_divisor(resume.addr());
        }
        // SAFETY: restore published this exit's live frame and its slots above.
        if hot && let Some(inner) = unsafe { self.nest_left(&trace, snapshot, vm, state.base(), recordable) } {
            // A guard inside an unrolled loop of a flattened nest turned hot: the nest is
            // not one straight path, and side traces would multiply it. Its loops get their
            // own traces instead (ADR 0161).
            self.dump_trace(format_args!(
                "loop nest at pc {} left at exit {exitno}: pc {} with {} frames",
                trace.anchor,
                snapshot.pc,
                snapshot.frames.len()
            ));
            self.state.borrow_mut().failed_inner.insert(anchor.addr(), inner);
            self.retire(&trace, Abort("loop nest left its path"), false);
            self.nest_failed(anchor.addr());
        } else if hot
            && (snapshot.dict_get_miss || snapshot.speculated)
            && trace.kind == AnchorKind::Loop
            && trace.parent.is_none()
            && trace.tail.get().is_none()
            && self.take_retrain(anchor.addr(), Retrain::TABLE)
        {
            // Filling a table often precedes updating it. A side trace would run the
            // miss-root lookup on every later hit before doing the lookup again. Allow a
            // fresh root once per anchor; persistently mixed keys get normal side traces.
            // A wrong divisor speculation likewise: the fresh root divides in its loop body
            // instead of leaving it through the guard and a side trace at every pass.
            let reason = if snapshot.speculated {
                "speculated value varies"
            } else {
                "dict.get miss guard became hot"
            };
            self.retrain(&trace, Abort(reason));
        } else if hot
            && trace.kind == AnchorKind::Loop
            && trace.parent.is_none()
            // SAFETY: restore published the loop frame at the trace's BASE.
            && unsafe { carried_retyped(&trace, exitno, state.base()) }
            && self.take_retrain(anchor.addr(), Retrain::CARRIED)
        {
            // The same failure at every pass from now on (a JS sum that left the int range
            // is a float for good), and a side trace there would run the rest of each
            // iteration from its own loads and guards back to the root's failing check
            // (`s += i * 1048576` over 2e7 items: 87 ms against 14 ms with a float sum from
            // the start). Retrained instead, once per anchor: a type that changes again
            // gets the side trace, so alternating types cannot keep recording.
            self.retrain(&trace, Abort("a loop-carried slot changed type"));
        } else if hot
            && trace.kind == AnchorKind::Loop
            && trace.parent.is_none()
            // SAFETY: restore published the loop frame at the trace's BASE.
            && unsafe { item_retyped(&trace, exitno, state.base()) }
            && self.take_retrain(anchor.addr(), Retrain::ITEM)
        {
            // The loop runs over items of another type than its recording saw (ints in the
            // first run, floats from then on): the pre-roll's check fails at every pass,
            // and a side trace there would run each iteration and link back to the failing
            // root (spectral-norm's `sum(u_j / f(i, j) for j, u_j in enumerate(u))`: 4.4 ns
            // per item against 1.45 ns recorded on floats). Retrained once per anchor, as a
            // carried slot is: items whose type varies again get side traces.
            self.retrain(&trace, Abort("a loop's item changed type"));
        } else if no_progress {
            if start_chain && counter.get() >= hotexit {
                self.start_side(vm, &trace, exitno, snapshot, resume, (true, event));
            }
            // Once hot, a start that cannot grow a side trace counts down to the same
            // limit in its fast exit block. A later slow exit must not restart the budget.
            if exhausted_start && fast_zero && !hot {
                counter.set(counter.get().max(UNLINK_START_EXITS));
            }
            let exits = counter.get();
            if exits >= UNLINK_START_EXITS {
                if exhausted_start
                    && root.kind == AnchorKind::Loop
                    && root.tail.get().is_none()
                    && u64::from(exits) * 4 >= root.all_entries().saturating_mul(3)
                    && !self.state.borrow().anchors.contains_key(&resume.addr())
                {
                    // Most entries fall all the way out of this tree. Unlinking just the
                    // last side trace would leave the other failing guards on the path.
                    self.retire(root, Abort("exits keep exhausting a side trace chain"), false);
                    self.cut_entry(root);
                } else {
                    self.unlink_side(&trace, true);
                }
            } else if exhausted_start && hot {
                trace.rearm_exit(exitno, UNLINK_START_EXITS - exits);
            }
        } else if root_start && !returns {
            // Back at the anchor (its instruction runs before the trace may be entered here
            // again, above): retire a trace whose exits keep coming back without progress.
            // Only when most entries end so: a loop whose first guard rejects one kind of item
            // (deltablue's `for constraint in plan` entered on an `Edit`) still runs the
            // other entries well.
            // A loop trace first grows a side trace there (LuaJIT): it records the iteration
            // the guard rejected from the header and links back to the trace. Retired only
            // once that is given up.
            let exits = u64::from(counter.get());
            if restore_side
                && let Some(side) = trace.linked.get(exitno as usize).map(Cell::get)
                && side != 0
            {
                vm.jit_local.redirect.set(Some((anchor.addr(), side)));
            }
            // So does a stitch root whose first guard rejects the arrivals (a branch on the
            // call's result taken the other way: blockTokens' `isBlankNewline` loop, 35 k exits
            // per lexer run): its side trace records that path from the stitch point. (An
            // entry trace's entry guards are judged by `note_entry_guard_exit` instead.)
            let side = (recordable || restore_side)
                && matches!(trace.kind, AnchorKind::Loop | AnchorKind::Stitch)
                && trace
                    .side_aborts
                    .get(exitno as usize)
                    .is_some_and(|aborts| aborts.get() < SIDE_MAX_ABORTS);
            // (A `POLL` exit never gets here: it counts nowhere, above. Whether a poll is
            // pending at another exit depends on the collector's schedule, so it decides
            // nothing here either, §10.5 "Determinism".)
            // A slot the root loads as an `int` now holds a big int (an accumulator crossed
            // 2**46): the root's guard would fail at every pass from now on, and a side trace
            // there would run each iteration through that failure and back. Retired instead:
            // its re-recording reads the slot as a wide int (`i64`) from the start (WideInt
            // `cross`: 4387 M instructions against 1691 M interpreted on x2-w20).
            let widened = counter.get() >= hotexit
                && trace.int_slots.get().is_some_and(|slots| {
                    slots.iter().any(|&slot| {
                        // SAFETY: the exit restored the loop frame at its BASE, whose slots
                        // the root loads.
                        unsafe { state.base().add(usize::from(slot)).read() }.is_bigint()
                    })
                });
            if widened {
                self.retire(&trace, Abort("an int slot became a big int"), false);
            } else if side && counter.get() >= hotexit {
                self.start_side(vm, &trace, exitno, snapshot, resume, (true, event));
            } else if exits >= u64::from(hotexit)
                && exits.saturating_mul(4) >= trace.all_entries().saturating_mul(3)
            {
                self.retire(&trace, NO_PROGRESS, false);
            }
        } else if counter.get() >= hotexit
            && recordable
            && root.kind == AnchorKind::Stitch
            && resume == root.code.at(root.anchor)
            && !self.options.knobs().noreclink
            && trace.resumes_at_return(exitno)
            // SAFETY: the exit restored and published the returning frame at its BASE.
            && unsafe { Self::site_full(root, trace.code, (resume, 0), state.base()) }
        {
            // A bare return link (a stitch at the `RETURN` after a call, which the callee's
            // return link enters) that returns into more callers than its site may link: every
            // return into another caller came back here through the slow path, which declines
            // the anchor so that the interpreter runs the `RETURN` (a reactive `computed`'s
            // `() => node.read()`: 36 k per engine.tsx run). Retired for good: its links keep
            // running the callers it links, and the others leave at the `RETURN` through fast
            // exit blocks (`release_anchor_exits`).
            self.retire(root, MANY_CALLERS, true);
        } else if counter.get() >= hotexit && recordable {
            // An exit that resumes at a `RETURN` of a recursive call returns into the same
            // code: the code after that call becomes a continuation, the target of a return
            // link from here (fib). Other callers are armed by `Return` tails only: arming
            // every caller of a hot return exit made raytrace slower.
            let returns = !self.options.knobs().noreclink
                && trace.resumes_at_return(exitno)
                // SAFETY: the exit restored and published the returning frame at its BASE.
                && !unsafe { Self::site_full(root, trace.code, (resume, 0), state.base()) };
            // A trace that is a bare return link (it starts at the `RETURN`: a side trace, or a
            // root stitch after a call, which a callee's return link enters) whose caller guard
            // fails returns into another caller: its side trace would be a return link too, into
            // that caller's continuation. Until that has a trace, the continuation is armed and
            // the exit waits `RETURN_REARM` more exits instead of recording an abort
            // (json_encode's `quote` returns into a generator expression and into `encode`,
            // whose `return quote(value)` returns into two generator expressions). A
            // continuation that can never be armed does not wait (`waits_for_continuation`):
            // the side trace can pop the frame and exit at an anchorless caller word, or
            // give up if no return link is possible.
            // Returning to a native caller cannot link into another trace. Keep this
            // exit available to a later bytecode caller instead of repeatedly trying
            // (then permanently blacklisting) an empty return recording.
            // SAFETY: the exit restored and published the returning frame at its BASE.
            let native = returns && unsafe { returns_to_native(state.base()) };
            let waits = native || (returns && (resume == anchor || trace.code.has_flags(compiler::CodeFlags::JS))
                // SAFETY: as above.
                && unsafe { self.waits_for_continuation(state.base()) });
            if waits {
                // SAFETY: the exit restored and published the returning frame at its BASE.
                if !native { unsafe { self.arm_return_continuation(state.base(), None) }; }
                counter.set(0);
                trace.rearm_exit(exitno, RETURN_REARM);
            } else {
                if returns {
                    // SAFETY: the exit restored and published the returning frame at its BASE.
                    unsafe { self.arm_return_continuation(state.base(), Some(trace.code)) };
                }
                // A side trace's exit back at its root's anchor after the side trace's progress
                // (a loop root's side trace that recorded the loop's last pass, its guard on the
                // loop condition failing at every other pass: blockTokens' `lineStarts.push`
                // loop, 23 k exits per lexer run) starts there after the full restore, as the
                // root's own exits there do: it records through the anchor and links back to
                // the root when it comes round, instead of every such pass running one
                // iteration in the interpreter.
                let back_at_root = trace.parent.is_some()
                    && snapshot.frames.is_empty()
                    && snapshot.generators.is_empty()
                    && matches!(root.kind, AnchorKind::Loop | AnchorKind::Stitch)
                    && resume == root.code.at(root.anchor);
                self.start_side(
                    vm,
                    &trace,
                    exitno,
                    snapshot,
                    resume,
                    ((returns && resume == anchor) || back_at_root, event),
                );
            }
        } else if counter.get() >= hotexit && restore_side {
            // An exit inside inlined generator bodies resuming at the consumer's `ITER_NEXT`
            // (not the anchor): the side trace starts there, after the restore.
            self.start_side(vm, &trace, exitno, snapshot, resume, (true, event));
        }
        if tail_side {
            if trace.tail_unlinked.get()
                && trace.parent.is_none()
                && trace.kind == AnchorKind::Stitch
                && !self.options.knobs().noside
                && !self.flush_pending.get()
                && self.holds_anchor(&trace)
            {
                // Its old sides were recorded to return to the retired loop too.
                self.retire(&trace, TAIL_TARGET_BLACKLISTED, false);
                self.cut_entry(&trace);
            } else {
                self.start_side(vm, &trace, exitno, snapshot, resume, (plain_loop_tail, event));
            }
        }
        // Tail exits and exhausted side starts keep the budgets chosen above.
        let side_given_up = !tail
            && !exhausted_start
            && (!(recordable || restore_side)
                || self.options.knobs().noside
                || trace
                    .side_aborts
                    .get(exitno as usize)
                    .is_some_and(|aborts| aborts.get() >= SIDE_MAX_ABORTS));
        if side_given_up {
            // Nothing will grow here: the fast exit block need not come back.
            trace.rearm_exit(exitno, u32::MAX);
            // A tree that most entries leave through such an exit, and through the slow
            // handler, costs more than it runs (generators: an exit inside an inlined generator
            // body on every item): retired.
            // Only count the trace's slow exits (one item path per exit in a branchy
            // pipeline) for an inlined generator that did not reach a continuation.
            if !snapshot.generators.is_empty()
                && !self.state.borrow().anchors.contains_key(&resume.addr())
            {
                let exits: u64 = trace.exit_counts.iter().map(|count| u64::from(count.get())).sum();
                if exits >= DEAD_END_EXITS
                    && self.state.borrow().trace(id).is_some()
                    && exits.saturating_mul(4) >= root.all_entries().saturating_mul(3)
                {
                    self.retire(
                        root,
                        Abort("exits keep leaving where nothing can grow"),
                        false,
                    );
                    // Links into it would run its code to those exits at every pass.
                    self.cut_entry(root);
                }
            }
        }
        if vm.rt.thread().pending_poll() != 0 && !Self::service_poll(vm) {
            return EXIT_RAISE;
        }
        EXIT_CONTINUE
    }

    /// Exit `exitno` of `trace` into the trace anchored where it resumes (see `exit`): counts
    /// the exit, restores it, and claims the anchor's fast-entry slot as the interpreter's
    /// anchor would (`EntrySlot::try_claim`: its room, decline and timing checks), setting
    /// `resume` to that trace's entry; when the claim fails the interpreter goes on at the
    /// anchor. `None`, having done nothing, unless the exit is a hot guard exit into the loop
    /// frame at a loop anchor whose trace slot is published, outside the exiting tree's own
    /// anchors, with no flush, stress or entry inhibition under way.
    ///
    /// # Safety
    /// As [`crate::exit::x2_jit_exit`].
    #[inline(never)]
    unsafe fn exit_into_anchor(
        &self,
        th: *mut Thread,
        state: &ExitState,
        trace: &Trace,
        exitno: u32,
        resume: &mut *const u8,
    ) -> Option<u64> {
        let snapshot = &trace.snapshots[exitno as usize];
        let pc = trace.code.at(snapshot.pc);
        if !snapshot.frames.is_empty()
            || !snapshot.generators.is_empty()
            || snapshot.kind != ExitKind::Guard
            || trace.tail.get() == Some(exitno)
        {
            return None;
        }
        let counter = &trace.exit_counts[exitno as usize];
        let root = trace.root();
        if counter.get() < self.exit_threshold(trace, exitno)
            || self.options.stress
            || self.flush_pending.get()
            || pc == root.code.at(root.anchor)
            || pc == trace.code.at(trace.anchor)
        {
            return None;
        }
        let open = |vm: &VmThread| {
            // SAFETY: caller contract: the slot table holds live slots of the trace's code.
            unsafe { trace.code.jit_slot(pc).as_ref() }.filter(|slot| {
                slot.trace
                    && !slot.entry
                    && slot.pc == pc
                    && slot.untimed.get() != 0
                    && vm.jit_local.decline_once.get() != pc.addr()
                    && !vm.jit_local.inhibited.get()
            })
        };
        // SAFETY: caller contract.
        let vm = unsafe { VmThread::from_thread_ref(th) };
        open(vm)?;
        counter.set(counter.get().saturating_add(1));
        self.state.borrow_mut().stats.exits += 1;
        let exits = &vm.jit_local.trace_exits;
        exits.set(exits.get() + 1);
        // SAFETY: caller contract: the trace was entered with room for its snapshots, and
        // `state` is its exit handler's.
        if !unsafe { restore(th, trace.code, state.base(), state, snapshot) } {
            return Some(EXIT_RAISE);
        }
        // (Looked up again: restoring may allocate.)
        // SAFETY: caller contract; restore published the loop frame at the anchor.
        if let Some(slot) = open(vm)
            && unsafe { slot.try_claim(th, pc, state.base(), trace.code) }
        {
            *resume = slot.mcode;
        }
        Some(EXIT_CONTINUE)
    }

    /// Services the pending poll at an exit (`VmThread::service_poll`); false when it raised.
    /// When a poll arrives depends on the allocator's schedule or the OS, so the slow exits
    /// of the Python it runs are kept out of the measured run around the exit, as the poll's
    /// own exit is (§10.5 "Determinism").
    fn service_poll(vm: &mut VmThread) -> bool {
        let before = vm.jit_local.trace_exits.get();
        let serviced = vm.service_eval_breaker().is_ok();
        vm.jit_local.trace_exits.set(before);
        serviced
    }

    /// Accounts one exit of entry trace `trace` through its entry guards (snapshot 0): once
    /// [`SHORT_RUN_MIN_ENTRIES`] entries have run, more than half of them failing the entry
    /// guards (and no side trace taking them) retires the trace and blacklists its anchor.
    fn note_entry_guard_exit(&self, trace: &Trace) {
        let entries = trace.all_entries();
        let failed = trace
            .exit_counts
            .first()
            .map_or(0, |count| u64::from(count.get()));
        if entries >= SHORT_RUN_MIN_ENTRIES && failed * 2 > entries {
            self.retire(trace, Abort("most entries fail the entry guards"), true);
        }
    }

    /// Counts a slow entry of an entry trace whose frame at `base` an interpreted caller made:
    /// at [`CALLER_ARM_ENTRIES`] (JavaScript: [`JS_STITCH_WARMUP`]) from one site, the code after the call becomes a stitch
    /// point, so the callee's returns can link into a trace there and the caller's code after
    /// the call stops running interpreted (a fragment entered from the interpreter millions of
    /// times makes its return site traced).
    ///
    /// # Safety
    /// `base` is a live frame's base on the running thread's value stack.
    unsafe fn note_interpreted_call(&self, base: *mut Value) {
        if self.options.knobs().noreclink {
            return;
        }
        // SAFETY: caller contract.
        let Some((code, offset)) = (unsafe { return_continuation(base) }) else {
            return;
        };
        let pc = code.at(offset).addr();
        let hits = {
            let mut callers = self.caller_hits.borrow_mut();
            let hits = callers.entry(pc).or_insert(0);
            *hits = hits.saturating_add(1);
            *hits
        };
        // This runs at every slow entry: the code is noted once, with its site's first hit
        // (the entry goes with the code, so a later hit's code is noted already).
        if hits == 1 {
            self.note_code(code);
        }
        let threshold = if code.has_flags(compiler::CodeFlags::JS) && !self.options.stress {
            u32::from(JS_STITCH_WARMUP)
        } else {
            CALLER_ARM_ENTRIES
        };
        if hits == threshold {
            self.arm_stitch(code, offset);
            // A caller trace that ended at this call with a stitch was recorded before
            // the callee had an entry trace: re-recorded now, it links into it
            // (`Link::Call`) instead of leaving to the interpreter for every call.
            let stitched: Vec<Rc<Trace>> = self
                .state
                .borrow()
                .traces
                .iter()
                .filter(|trace| {
                    trace.code == code && trace.stitch.get() == Some(offset)
                })
                .cloned()
                .collect();
            for trace in stitched {
                if let Some(parent) = trace.parent {
                    // A continuation can run up to its loop header and grow a side trace
                    // there *before* the callee has an entry. That side ends at the call too.
                    // Re-record it, not the whole caller; ignore superseded children of the
                    // same parent exit so we never unpatch a newer link by mistake.
                    if self.trace(parent.trace).is_some_and(|up| {
                        up.linked.get(parent.exit as usize).is_some_and(|id| id.get() == trace.id)
                    }) {
                        self.unlink_side(&trace, false);
                    }
                } else {
                    self.retire(&trace, Abort("its call now has a trace to link to"), false);
                }
            }
        }
    }

    /// Enters `side`, the side trace of an exit inside inlined generator bodies that starts
    /// at the anchor the interpreter just reached after that exit's restore (`redirect`).
    ///
    /// # Safety
    /// As [`JitEngine::enter`], with `side` starting at the anchor of the frame at `base`.
    unsafe fn enter_redirected(&self, th: *mut Thread, side: &Trace, base: *mut Value) -> u64 {
        // Its floor: what its parent exit's ways in guarantee, and its own and its link
        // target's needs (jit.md §14 "Room").
        let (top, frames) = side.floor.get();
        // SAFETY: caller contract: `th` is the running thread.
        let room = unsafe {
            let th = &*th;
            base.wrapping_add(side.room().max(top) as usize) <= th.stack_end
                && th.depth.saturating_add(side.max_frames.get().max(frames))
                    <= th.recursion_limit()
        };
        // SAFETY: caller contract: `th` is the running thread.
        let inhibited = unsafe { VmThread::from_thread_ref(th) }
            .jit_local
            .inhibited
            .get();
        if inhibited || self.flush_pending.get() || !room {
            self.count(|stats| &mut stats.declined);
            return NOT_ENTERED;
        }
        side.entries.set(side.entries.get() + 1);
        self.count(|stats| &mut stats.entries);
        let running = &side.generation.running;
        running.set(running.get() + 1);
        // SAFETY: the side trace's code is committed and stays mapped while `running` is
        // non-zero; `th`/`base` are the anchor's frame (caller contract).
        let word = unsafe { x2_jit_enter(th, base, side.entry, kbase_of(base)) };
        running.set(running.get() - 1);
        word
    }

    /// Counts one unsink call (`exit::x2_jit_unsink` materialised the sunk objects of exit
    /// `exitno` of `trace`) against the run being measured, when the call is a fast exit
    /// block's on the way back to the interpreter from that run's own tree.
    ///
    /// Not a side trace's head (the exit is linked: the run goes on in the side trace), not
    /// the tail of a trace that links into other machine code, and not an exit of another
    /// tree the run linked into: a linked run's model covers its own pass only, so what the
    /// code it links to costs or saves is that tree's account.
    pub(crate) fn note_unsink(&self, vm: &VmThread, trace: &Trace, exitno: u32) {
        let local = &vm.jit_local;
        let Some(measured) = local.measured.get() else {
            return;
        };
        let linked = trace
            .linked
            .get(exitno as usize)
            .is_none_or(|side| side.get() != 0);
        let links_on = trace.tail.get() == Some(exitno) && trace.self_link.get();
        if !linked && !links_on && trace.root().id == measured {
            local.unsinks.set(local.unsinks.get() + 1);
        }
    }

    /// Accounts one measured entry of root `trace` that left the root frame at word `resume`
    /// (if it did), took `slow` slow exits, made `unsunk` unsink calls and, for a `for` loop,
    /// made `iterations` passes; at the end of a window, retires the trace when its runs cost
    /// more than the interpreter would have.
    ///
    /// Runs are modelled, never timed (the engine's decisions must not depend on the
    /// machine's load): the work is the recorded IR before the exit the run took
    /// ([`Trace::work_before`]) plus, for a loop, its iterations over the loop's half of the
    /// trace; the run costs [`RUN_ENTRY_PICOS`], [`SLOW_EXIT_PICOS`] per slow exit and
    /// [`TRACE_IR_PICOS`] per IR instruction of that work, the interpreter [`IR_PICOS`]. A loop
    /// whose iterations cannot be counted (no range or sequence iterator) counts as a long
    /// run ([`UNMEASURED_LOOP_NANOS`]). Judged on window averages: a looping trace is
    /// unprofitable when its average run is below [`SHORT_RUN_NANOS`]; a trace without `LOOP`
    /// (entry, stitch, a loop root that did not close) when its runs cost more than the
    /// interpreter would for the same work, unless the average is [`LONG_RUN_NANOS`] or more
    /// (it made more than one recorded pass). Windows are counted since the tree last grew.
    /// Each unsink call of a run whose work is counted takes [`UNSINK_PICOS`] off what the
    /// window saved (not onto the run's time, which says how long the run was).
    fn note_run(
        &self,
        trace: &Trace,
        resume: Option<u32>,
        slow: u64,
        unsunk: u64,
        iterations: Option<u64>,
    ) {
        let knobs = self.options.knobs();
        let looping = trace.kind == AnchorKind::Loop && trace.tail.get().is_none();
        let before = u64::from(trace.work_before(resume));
        let linked_loop = trace.kind == AnchorKind::Loop && trace.self_link.get() && !looping;
        let work = if looping {
            iterations.map(|n| {
                before.saturating_add(n.saturating_mul(u64::from(trace.work_before(None))) / 2)
            })
        } else if linked_loop && let Some(n) = iterations {
            // A bound call can close the loop through a callee entry and a return
            // continuation rather than a local LOOP. Credit only *measured* additional
            // passes, not the (unknown) work in the linked traces.
            Some(before.saturating_add(n.saturating_sub(1).saturating_mul(u64::from(trace.work_before(None)))))
        } else {
            Some(before)
        };
        // A run of a trace without `LOOP` that ends back in the interpreter in its own frame
        // (its tail or a side exit through a fast block, then the interpreter's dispatch of
        // the resume instruction) costs a round trip, not a link's jump.
        let entry = if looping || resume.is_none() {
            RUN_ENTRY_PICOS
        } else {
            ROUND_TRIP_PICOS
        };
        let picos = work.map_or(UNMEASURED_LOOP_NANOS * 1000, |work| {
            entry + slow * SLOW_EXIT_PICOS + work * TRACE_IR_PICOS
        });
        // (A run whose work cannot be counted adds the same to both sides.)
        let interpreted = work.map_or(picos, |work| {
            work.saturating_mul(knobs.ir_picos.unwrap_or(IR_PICOS))
        });
        let (timed, total) = trace.timed.get();
        trace
            .timed
            .set((timed + 1, total.saturating_add(picos / 1000)));
        let runs = trace.runs.get() + 1;
        trace.runs.set(runs);
        // In picoseconds: a few-nanosecond run rounded down at every run hid its cost.
        let (spent, saved) = trace.window.get();
        // A fast exit block that materialises sunk objects leaves through Rust without a
        // slow exit: without this a trace leaving so at every entry looked free (a chain of
        // async generators: 41% and 77% more instructions than the interpreter).
        let unsunk = work.map_or(0, |_| unsunk.saturating_mul(UNSINK_PICOS));
        let (spent, saved) = (
            spent.saturating_add(picos),
            saved.saturating_add(interpreted).saturating_sub(unsunk),
        );
        trace.window.set((spent, saved));
        // Function and continuation traces get a longer first window: they pay off only once
        // their call, return and continuation links form, which takes a while.
        let window = if (trace.kind == AnchorKind::Loop && !linked_loop) || trace.parent.is_some() {
            SHORT_RUN_MIN_ENTRIES
        } else {
            LINKED_RUN_MIN_ENTRIES
        };
        if runs < window {
            // Past the first `TIMED_RUN_HEAD` runs, sampled: the next entries go through the
            // fast slot, unmeasured (a measured entry is a slow entry through the engine).
            if runs >= TIMED_RUN_HEAD
                && !self.options.stress
                && let Some(slot) = &trace.slot
            {
                slot.untimed.set(SAMPLE_GAP);
            }
            return;
        }
        let average = spent / runs / 1000;
        // A loop is short by its modelled run (iterations counted, or a long run).
        // Synchronous generators can yield after every item, so judge non-recursive
        // fragments by the work saved rather than requiring a longer run. Keep the
        // minimum for coroutine and async-generator fragments. For other non-loops,
        // the model covers only the work before their tail links to another pass or trace.
        let looping = trace.tail.get().is_none();
        // A call link can use a cheap entry prologue as the bridge to its
        // compiled loop. Its measured IR excludes all loop work; retiring the
        // bridge would route every linked caller back through the dispatcher.
        let loop_bridge = trace.kind == AnchorKind::Entry && trace.linked_in.get()
            && trace.self_link.get() && trace.link_poll_target.get().is_some_and(|target|
                self.trace(target).is_some_and(|target| target.kind == AnchorKind::Loop));
        // The jobs that resume a JS coroutine enter its continuation's trace straight from
        // the job driver, which also runs the await or return it ends at: the alternative
        // is a tier transfer per job, so only what the run itself costs counts.
        let continuation = trace.kind == AnchorKind::Stitch
            && trace.parent.is_none()
            && resumes_await(trace.code, trace.anchor);
        let short = if continuation {
            spent > saved.saturating_mul(2).saturating_add(runs.saturating_mul(ROUND_TRIP_PICOS))
        } else if looping && !trace.code.is_resumable() {
            average < knobs.short_nanos.unwrap_or(SHORT_RUN_NANOS)
        } else if trace.code.is_resumable() && !trace.recursive.get() {
            spent > saved
                || (!trace.code.has_flags(compiler::CodeFlags::GENERATOR)
                    && average < RECURSIVE_SHORT_NANOS)
        } else {
            average < LONG_RUN_NANOS && spent > saved
        };
        if short && !loop_bridge {
            self.dump_trace(format_args!(
                "short window of trace {}: {runs} runs, avg {average} ns, spent {} ns, \
                 saved {} ns",
                trace.id,
                spent / 1000,
                saved / 1000
            ));
            let again = {
                let pc = trace.code.at(trace.anchor).addr();
                let mut state = self.state.borrow_mut();
                if trace.kind == AnchorKind::Loop {
                    state.short_loops.insert(pc);
                }
                let targets = state.link_targets;
                let entry = state.unprofitable.entry(pc).or_insert((targets, 0));
                *entry = (targets, entry.1.saturating_add(1));
                entry.1 >= 2
            };
            // Not for good the first time: a re-recording (once a new link target exists) may
            // link where this one exited. The second unprofitable trace ends it.
            self.retire(
                trace,
                Abort("trace runs are shorter than entering costs"),
                again,
            );
        } else {
            // Proved itself: skip the clock for a while, then measure a new window.
            trace.runs.set(0);
            trace.window.set((0, 0));
            if !self.options.stress
                && let Some(slot) = &trace.slot
            {
                slot.untimed.set(UNTIMED_ENTRIES);
            }
        }
    }

    /// Records inner loops unrolled into an installed root loop trace (`outer`), so a hot
    /// exit inside one retires the flattened nest and lets the inner loop trace on its own
    /// even when the outer loop tripped before the inner loop handed its trip over.
    pub(crate) fn note_unrolled_inners(&self, outer: usize, inners: &[(Gc<Code>, u32)]) {
        let mut state = self.state.borrow_mut();
        if state.no_nest.contains(&outer) {
            return;
        }
        state.nests.insert(outer);
        for &(code, anchor) in inners {
            state.deferred.insert(code.at(anchor).addr());
        }
        let handed = state.handed.entry(outer).or_default();
        for &(code, anchor) in inners {
            if !handed
                .iter()
                .any(|(existing, at)| existing.as_ptr() == code.as_ptr() && *at == anchor)
            {
                handed.push((code, anchor));
            }
        }
    }

    /// The nest of the loop header at address `outer` cannot be one trace (its recording
    /// aborted, or a guard inside its trace turned hot): the loops that handed it their trips
    /// are recorded as nests of their own at their next back edge, innermost traces last, so
    /// the largest part of the nest that is one straight loop still becomes one trace.
    fn nest_failed(&self, outer: usize) {
        let inner = {
            let mut state = self.state.borrow_mut();
            state.nests.remove(&outer);
            state.no_nest.insert(outer);
            state.nest_waits.remove(&outer);
            state.handed.remove(&outer).unwrap_or_default()
        };
        for (code, anchor) in inner {
            let pc = code.at(anchor).addr();
            {
                let mut state = self.state.borrow_mut();
                if state.blacklist.contains(&pc)
                    || state.anchors.get(&pc).is_some_and(|a| a.trace != BASELINE_ANCHOR)
                    || state.no_nest.contains(&pc)
                {
                    continue;
                }
                // A loop that was handed trips itself has loops inside: a nest. An
                // innermost loop is an ordinary loop, recorded at its next back edge with
                // an item left.
                if state.handed.contains_key(&pc) {
                    state.nests.insert(pc);
                } else {
                    state.prompt.insert(pc);
                }
            }
            if let Some(tier) = &self.baseline {
                tier.retire_js_region(code, anchor, false);
            }
            // SAFETY: the counter lives in the code's K block; `handed` rooted the code.
            unsafe { *code.loop_counter(anchor) = 1 };
        }
    }

    /// True when a nest recording of the `for` loop at word `anchor` of `code` should wait
    /// for the loop's next back edge: its iterator in the frame at `base` has no item left,
    /// so the recorded pass would leave the loop instead of closing it. At most
    /// [`NEST_WAITS`] times per header.
    ///
    /// `base` is the live frame of `code` whose loop tripped.
    fn nest_waits(&self, vm: &VmThread, code: Gc<Code>, anchor: u32, base: *mut Value) -> bool {
        let Some(slot) = loop_iterator_slot(code, anchor)
            .or_else(|| loop_iterator_slot(code, anchor.checked_sub(1)?))
        else {
            return false;
        };
        // SAFETY: the interpreter passes the tripping loop's live frame, which has the
        // code's `framesize` slots.
        let iterator = unsafe { base.add(usize::from(slot)).read() };
        if crate::record::iter::remaining(&vm.rt, iterator) != Some(0) {
            return false;
        }
        let pc = code.at(anchor).addr();
        let mut state = self.state.borrow_mut();
        let waits = state.nest_waits.entry(pc).or_insert(0);
        if *waits >= NEST_WAITS {
            return false;
        }
        *waits += 1;
        drop(state);
        // SAFETY: the counter lives in the code's K block, which lives as long as it.
        unsafe { *code.loop_counter(anchor) = 1 };
        true
    }

    /// The inner header at which `snapshot` shows the nest root `trace` is not one
    /// straight path: the exit is inside one of the short loops the nest unrolled (a loop
    /// that handed its trip on, [`Self::defer_to_enclosing`]), in the frame it leaves or in a
    /// frame below it. Its trip count or a branch in its body varies, and side traces there
    /// would each repeat the rest of the unrolled nest. A guard of the root loop's own body
    /// grows a side trace like any trace's.
    ///
    /// # Safety
    /// For an exit with no inlined frames, `base` is the live restored trace frame.
    unsafe fn nest_left(
        &self,
        trace: &Trace,
        snapshot: &crate::trace::ExitSnapshot,
        vm: &VmThread,
        base: *mut Value,
        recordable: bool,
    ) -> Option<usize> {
        if trace.kind != AnchorKind::Loop || trace.parent.is_some() {
            return None;
        }
        let state = self.state.borrow();
        if !state.nests.contains(&trace.code.at(trace.anchor).addr()) {
            return None;
        }
        // Dict layouts change as tables grow, independent of the inner loop's trip count.
        // Keep the unrolled sites separate and let the normal, bounded side-trace policy
        // handle a changed layout rather than combining all sites in a standalone loop.
        if recordable && !self.options.knobs().noside {
            if snapshot.dict_get_miss {
                return None;
            }
            if snapshot.frames.is_empty() && snapshot.generators.is_empty() {
                let dict_item = || {
                    let words = trace.code.canon();
                    let pc = snapshot.pc as usize;
                    let (core, wide, _) = abi::Wide::split(words.get(pc..)?)?;
                    let receiver = wide.map_or_else(|| core.b(), abi::Wide::b);
                    let slot = match core.op()? {
                        Op::GET_ITEM | Op::GET_ITEM_K => objects::Slot::GetItem,
                        Op::SET_ITEM | Op::SET_ITEM_K => objects::Slot::SetItem,
                        _ => return None,
                    };
                    // SAFETY: the verified instruction's receiver is live in the restored
                    // frame at its resume pc.
                    let value = unsafe { base.add(receiver).read() };
                    Gc::<objects::dict::Dict>::exact(value)
                        .or_else(|| objects::dict::base_slot(&vm.rt, value, slot))
                };
                if dict_item().is_some() {
                    return None;
                }
            }
        }
        // The header of the loop containing `pc` of `code` that handed its trip on (the
        // root's own loop apart).
        let in_short_loop = |code: Gc<Code>, pc: u32, own: Option<u32>| {
            let canon = code.canon();
            let mut at = 0_u32;
            while let Some(ins) = canon.get(at as usize) {
                let op = ins.op()?;
                if at >= pc
                    && let Some(header) = backward_target(code, at)
                    && header <= pc
                    && own != Some(header)
                    // (A fused `for a, b in …` loop trips after the `UNPACK` at its header.)
                    && let Some(inner) = [header, header + 1].into_iter()
                        .map(|offset| code.at(offset).addr())
                        .find(|inner| state.deferred.contains(inner))
                {
                    return Some(inner);
                }
                at += 1 + op.x_words() as u32;
            }
            None
        };
        // Each frame's position: where the frame above it returns to, the exit's pc for the
        // innermost.
        let mut code = trace.code;
        let mut own = Some(trace.anchor);
        for frame in &snapshot.frames {
            if let Some(inner) = in_short_loop(code, frame.ret_pc.saturating_sub(1), own) {
                return Some(inner);
            }
            code = frame.function.code()?;
            own = None;
        }
        in_short_loop(code, snapshot.pc, own)
    }

    /// Hands the first hot trip of a short `for` loop to the loop around it (ADR 0161): true
    /// when the loop at word `anchor` of `code` is not to be recorded now.
    ///
    /// A `for` loop whose iterator has fewer than `LOOP_UNROLL` items left, inside another
    /// loop of its code or in a function called from a loop, is better part of that loop's
    /// trace (the recorder unrolls it there) than a trace of its own that every pass of the
    /// outer loop enters and leaves. So its first trip arms the enclosing loop's counter to
    /// trip at its next back edge instead of recording. Once per header: if the enclosing
    /// loop's recording does not cover it (it aborts, or the loop is longer than it looked),
    /// its next trip records it as before.
    ///
    /// `base` is the live frame of `code` whose loop tripped; `latch` is in `code`'s
    /// execution copy (or null).
    fn defer_to_enclosing(
        &self,
        vm: &VmThread,
        code: Gc<Code>,
        anchor: u32,
        latch: *const Ins,
        base: *mut Value,
    ) -> bool {
        if self.compiler.get().is_none()
            || self.options.knobs().nonest
            || self.recording.get().is_some()
            || latch.is_null()
        {
            return false;
        }
        let pc = code.at(anchor).addr();
        {
            let state = self.state.borrow();
            if state.deferred.contains(&pc)
                || state.blacklist.contains(&pc)
                || state.anchors.contains_key(&pc)
            {
                return false;
            }
        }
        let Some(latch) = code.offset_of(latch) else {
            return false;
        };
        let limit = crate::record::LOOP_UNROLL as usize;
        let short = match iterations_left(vm, code, anchor, latch, base) {
            Some(Left::Counted(distance)) => distance < limit,
            Some(Left::Items { left, consumed }) => {
                left < limit && consumed.is_none_or(|done| done + left < limit)
            }
            None => false,
        };
        if !short { return false; }
        // The innermost loop of the code around this one, else the innermost loop of the
        // caller around the call.
        let outer = enclosing_loop(code, anchor.saturating_sub(1), latch + 1)
            .map(|header| (code, header))
            .or_else(|| {
                // SAFETY: `base` is a live frame's base (above).
                let (caller, resume) = unsafe { return_continuation(base) }?;
                enclosing_loop(caller, resume.checked_sub(1)?, resume)
                    .map(|header| (caller, header))
            });
        let Some((outer_code, outer)) = outer else {
            return false;
        };
        if !outer_code.has_flags(compiler::CodeFlags::OPTIMIZED) {
            // (Module and class bodies never trace.)
            return false;
        }
        let outer_pc = outer_code.at(outer).addr();
        {
            let mut state = self.state.borrow_mut();
            if state.blacklist.contains(&outer_pc)
                || state.anchors.contains_key(&outer_pc)
                || state.no_nest.contains(&outer_pc)
            {
                return false;
            }
            state.deferred.insert(pc);
            state.nests.insert(outer_pc);
            state
                .handed
                .entry(outer_pc)
                .or_default()
                .push((code, anchor));
        }
        self.dump_trace(format_args!(
            "defer loop at pc {anchor} to the loop at pc {outer}"
        ));
        // SAFETY: the counter lives in the code's K block, which lives as long as it.
        unsafe { *outer_code.loop_counter(outer) = 1 };
        true
    }

    /// The machine code `root`'s tree may spend on side traces: [`MAX_SIDE_BYTES`], or
    /// [`SIDE_BYTES_PER_ROOT_BYTE`] times the root's own code up to [`MAX_SIDE_BYTES_SCALED`].
    fn side_budget(root: &Trace) -> usize {
        root.len
            .saturating_mul(SIDE_BYTES_PER_ROOT_BYTE)
            .clamp(MAX_SIDE_BYTES, MAX_SIDE_BYTES_SCALED)
    }

    /// Count distinct specialized exits at this site, not replacements of the same exit.
    fn site_sides(root: &Trace, (pc, depth): (*const Ins, usize)) -> usize {
        root.side_sites.borrow().iter().filter(|site| (site.pc, site.depth) == (pc.addr(), depth)).count()
    }

    /// Side traces `root`'s tree may install resuming inside the inlined `frames`, at `pc`
    /// of the innermost: [`MAX_SITE_SIDES`] for each copy of the site in the root, whose
    /// strip-unrolled body repeats an inlined callee once per recorded iteration with exits
    /// of its own. Inside a window body (`JitPolicy::BOUNDED_LOOPS`), whose loop any trace
    /// of the tree unrolls, as many as it may unroll iterations. (The loop frame's own sites
    /// keep [`MAX_SITE_SIDES`]: a polymorphic header grows chains there, `site_full`.)
    fn site_limit(root: &Trace, pc: *const Ins, frames: &[crate::trace::FrameRecord]) -> usize {
        let depth = frames.len();
        let copies = root
            .snapshots
            .iter()
            .filter(|snapshot| {
                snapshot.frames.len() == depth
                    && snapshot
                        .frames
                        .last()
                        .map_or(Some(root.code), |frame| frame.function.code())
                        .is_some_and(|code| code.at(snapshot.pc) == pc)
            })
            .count();
        // The body after `LOOP` copies the recorded iterations, with exits of its own: one
        // copy of the site in each.
        let copies = if root.layout.get().is_some_and(|layout| layout.loop_start.is_some()) {
            copies.div_ceil(2)
        } else {
            copies
        };
        let window = frames.iter().any(|frame| {
            frame
                .function
                .code()
                .is_some_and(|code| code.jit_policy().contains(vm::code::JitPolicy::BOUNDED_LOOPS))
        });
        let copies = if window { copies.max(crate::record::LOOP_UNROLL as usize) } else { copies.max(1) };
        MAX_SITE_SIDES * copies
    }

    /// Whether `root`'s tree used its [`MAX_SITE_SIDES`] side traces resuming at `pc` of
    /// `code`, or its [`MAX_RETURN_SITE_SIDES`] at a `RETURN` (return links into other
    /// callers). Return links of a frame returning into its own code are exempt: recursion
    /// needs one per self-call (binarytrees' `createTree` returns into both of its calls and
    /// into `main`), those are few, and [`MAX_SIDE`] and `MAX_SIDE_BYTES` still bound the tree.
    ///
    /// # Safety
    /// `base` is the published base of the frame running `code` at `pc`.
    unsafe fn site_full(root: &Trace, code: Gc<Code>, (pc, depth): (*const Ins, usize), base: *mut Value) -> bool {
        let sides = Self::site_sides(root, (pc, depth));
        if sides < MAX_SITE_SIDES {
            return false;
        }
        let at_return = code
            .offset_of(pc)
            .and_then(|at| code.canon().get(at as usize))
            .is_some_and(|ins| matches!(ins.op(), Some(Op::RETURN | Op::RETURN_NONE)));
        if !at_return {
            return true;
        }
        // SAFETY: caller contract.
        if unsafe { return_continuation(base) }.is_some_and(|(caller, _)| caller == code) {
            return false;
        }
        sides >= MAX_RETURN_SITE_SIDES
    }

    /// Starts recording a side trace of the hot exit `exitno` of `trace`, which resumed the
    /// interpreter at `resume` in the loop frame (LuaJIT `trace_hotside`): unless the exit is
    /// linked or blacklisted already, resumes at another trace's anchor (the interpreter enters
    /// that trace at once; `restored`: an exit inside inlined generator bodies or back to the
    /// root's own anchor, the root's or one of its side traces' after their progress, whose
    /// side trace starts at `resume` in the loop frame after the full restore and runs through
    /// that anchor), or the engine cannot record now.
    fn start_side(
        &self,
        vm: &mut VmThread,
        trace: &Trace,
        exitno: u32,
        snapshot: &crate::trace::ExitSnapshot,
        resume: *const Ins,
        (restored, event): (bool, Option<u64>),
    ) {
        let exit = exitno as usize;
        let blacklisted = trace
            .side_aborts
            .get(exit)
            .is_none_or(|aborts| aborts.get() >= SIDE_MAX_ABORTS);
        let linked = trace
            .linked
            .get(exit)
            .is_none_or(|linked| linked.get() != 0);
        // SAFETY: the resume pc is an instruction start of the trace's code.
        let byte = unsafe { resume.read() }.op_byte();
        // An exit inside inlined frames that resumes at a callee loop's anchor still grows
        // a side trace: it records on in those frames (through the loop, or into its trace
        // with a call link) where the exit would materialise them and enter that trace
        // from the interpreter at every pass.
        let tree_root = trace.root();
        let at_anchor = snapshot.frames.is_empty()
            && (!restored
                || (resume != trace.code.at(trace.anchor)
                    && (!snapshot.generators.is_empty()
                        || resume != tree_root.code.at(tree_root.anchor))))
            && vm::jit_api::is_anchor(byte)
            && byte != vm::jit_api::JBASE;
        if blacklisted
            || linked
            || at_anchor
            || self.options.knobs().noside
            || vm.jit_local.inhibited.get()
            || self.flush_pending.get()
        {
            return;
        }
        if self.state.borrow().trace(trace.id).is_none() {
            return;
        }
        // Paced as root trips are (`trips_in_window`): an exit whose hot count spread over
        // more than its window counts again from zero.
        if let Some(window) = self.trip_window(trace.code)
            && let Some(clock) = trace.hot_clock.get(exit)
        {
            let now = self.allocated();
            let armed = match clock.replace(now) {
                0 => trace.installed_at.get(),
                armed => armed,
            };
            let slow = trace.hot_slow.get(exit).map_or(0, Cell::get);
            let elapsed = now.saturating_sub(armed);
            if elapsed > paced_window(window, slow) {
                if let Some(cell) = trace.hot_slow.get(exit) {
                    cell.set(widened_window(window, slow, elapsed));
                }
                if let Some(counter) = trace.exit_counts.get(exit) {
                    counter.set(0);
                }
                trace.rearm_exit(exitno, self.exit_threshold(trace, exitno).max(1));
                self.dump_trace(format_args!(
                    "slow hot exit {exitno} of trace {}: {} bytes allocated since armed",
                    trace.id,
                    elapsed
                ));
                return;
            }
        }
        let root = trace.root();
        // A branch exit's side is another path through the body, not one more variant of the
        // access at its site; the tree budgets below bound those.
        // Restored generator exits start at the consumer, not the inner guard. They
        // have their own chain accounting and retirement below.
        let parent = ParentExit { trace: trace.id, exit: exitno };
        let site = crate::trace::SideSite { pc: resume.addr(), depth: snapshot.frames.len(), parent };
        let site_full = snapshot.generators.is_empty()
            && !snapshot.branch
            && !root.side_sites.borrow().contains(&site)
            && if snapshot.frames.is_empty() {
                // SAFETY: the exit restored the outermost frame at the thread's BASE.
                unsafe { Self::site_full(root, trace.code, (resume, 0), vm.rt.thread().base) }
            } else {
                Self::site_sides(root, (resume, snapshot.frames.len()))
                    >= Self::site_limit(root, resume, &snapshot.frames)
            };
        let budget = if site_full {
            Some("side trace site budget")
        } else if root.side_installs.get() >= MAX_SIDE {
            Some("side trace count budget")
        } else if root.side_bytes.get() >= Self::side_budget(root) {
            Some("side trace byte budget")
        } else {
            None
        };
        if let Some(reason) = budget {
            self.refuse_side(trace, parent, snapshot.pc, reason);
            return;
        }
        // In generator code the recorder refuses the fragments that would only run to the
        // next `YIELD` or stitch before a `SEND`/`ITER_NEXT` ("generator fragment"); paths
        // that close at the loop anchor, call-link into a child generator or return-link stay.
        // A side trace starting at a `RETURN` records nothing but a return link: without
        // those it would be empty, so the exit is given up.
        let returns = self.options.knobs().noreclink
            && snapshot.frames.is_empty()
            && trace
                .code
                .canon()
                .get(snapshot.pc as usize)
                .is_some_and(|ins| matches!(ins.op(), Some(Op::RETURN | Op::RETURN_NONE)));
        if returns {
            self.refuse_side(trace, parent, snapshot.pc, "side trace needs a return link");
            return;
        }
        let Some(compiler) = self.compiler.get() else {
            return;
        };
        if compiler.record_sink().is_some() {
            return;
        }
        let start = TraceStart {
            code: trace.code,
            kind: AnchorKind::Loop,
            // After the full restore the start is the resume pc in the loop frame (an exit
            // inside generator bodies has its snapshot pc in the innermost body's code).
            anchor: if restored {
                trace.code.offset_of(resume).unwrap_or(trace.anchor)
            } else {
                snapshot.pc
            },
            pc: resume,
            latch: core::ptr::null(),
            // The loop frame's BASE: the slow restore published the innermost inlined frame,
            // which the side trace keeps virtual.
            base: vm.rt.thread().base.wrapping_sub(
                snapshot
                    .frames
                    .last()
                    .map_or(0, |frame| frame.base_slot as usize),
            ),
            parent: Some(parent),
            // Half the attempts seeded; an exit whose seeded recordings keep aborting gets
            // its last ones after the full restore (step B).
            seed_generators: SEED_GENERATORS
                && restored
                && !snapshot.generators.is_empty()
                && seedable(snapshot)
                && trace
                    .side_aborts
                    .get(exit)
                    .is_some_and(|aborts| aborts.get() < SIDE_MAX_ABORTS / 2),
            nest: false,
            apart: false,
        };
        if self.is_barren(trace.code) {
            return;
        }
        if !snapshot.generators.is_empty() && self.unrolls_generator_chain(trace, start.anchor) {
            return;
        }
        self.count(|stats| &mut stats.side_starts);
        self.events.side_started(event);
        self.dump_event(
            format_args!("start side trace of trace {} exit {exitno} at pc {}", trace.id, snapshot.pc),
            || Event::Start {
                code: start.code, pc: start.anchor, trace_kind: "side",
                parent: Some((parent.trace, parent.exit)),
            },
        );
        self.began_recording(&start);
        if let Err(reason) = compiler.start(self, vm, &start) {
            self.abort(&start, reason);
        }
    }
}

impl Engine {
    /// Whether a side trace about to start at word `pc` from an exit inside the generator
    /// bodies that `trace`'s tree inlines would unroll a generator chain one level further;
    /// the tree's root is then retired for good.
    ///
    /// A loop in generator code that iterates a chain of generators deeper than its trace
    /// inlined (a sieve: each filter over the previous one) fails the innermost body's guards
    /// at every level below, and each failure grows a side trace at the same pc one level
    /// further down: recursion unrolled through side traces, entered from
    /// the interpreter at every level for every item (26 traces and 300 KB for a chain of
    /// 1000 on w43-linux, 12 to 17% slower than the interpreter). Once [`START_CHAIN_MAX`]
    /// such side traces of one tree start at the same pc, the tree is that: no resume link
    /// keeps such a chain in machine code yet (ADR 0092 links `yield from` only).
    fn unrolls_generator_chain(&self, trace: &Trace, pc: u32) -> bool {
        let root = trace.root();
        if !root.code.is_resumable() {
            return false;
        }
        let sides: Vec<Rc<Trace>> = self
            .state
            .borrow()
            .traces
            .iter()
            .filter(|side| side.parent.is_some() && side.code == root.code && side.anchor == pc)
            .cloned()
            .collect();
        let chain = sides
            .iter()
            .filter(|side| {
                // Started inside generator bodies: its parent exit writes generators back.
                let seeded = side.parent.is_some_and(|up| {
                    self.trace(up.trace).is_some_and(|parent| {
                        parent
                            .snapshots
                            .get(up.exit as usize)
                            .is_some_and(|snapshot| !snapshot.generators.is_empty())
                    })
                });
                seeded && side.root().id == root.id
            })
            .count();
        if chain < START_CHAIN_MAX {
            return false;
        }
        self.retire(
            root,
            Abort("a generator chain deeper than its trace"),
            true,
        );
        true
    }
}

/// Whether a module is being imported: some frame on the Python stack runs a module or class
/// body (code without `OPTIMIZED`) in the globals of a module the import system is
/// initialising.
///
/// Such a module's `__spec__` has a true `_initializing` (CPython's
/// `importlib._bootstrap._is_initializing`): `vm::import` and `importlib` set it while they
/// run the module's body. A body that runs otherwise is the program, not an import, whatever
/// its `__name__`: the script, `runpy` and `-m` (no spec, or one not initialising), `exec` of
/// source in any namespace, `importlib.reload`, an embedder's module function.
fn importing(vm: &mut VmThread) -> bool {
    let Some(spec_key) = Gc::<Str>::exact(vm.rt.name(objects::Name::Spec)) else {
        return false;
    };
    // Interned before the walk: nothing allocates while the specs are held.
    let Ok(flag_key) = objects::intern::intern_static(&mut vm.rt, "_initializing") else {
        vm.rt.clear_exception();
        return false;
    };
    let specs: Vec<Value> = vm
        .python_frames()
        .filter(|frame| {
            !frame
                .function
                .code()
                .has_flags(compiler::CodeFlags::OPTIMIZED)
        })
        .filter_map(|frame| {
            Gc::<objects::dict::Dict>::downcast(frame.function.globals())
                .and_then(|globals| objects::dict::get_str(globals, spec_key))
        })
        .collect();
    specs.into_iter().any(|spec| {
        // The spec's own attribute (no descriptor, no Python): the flag is a plain bool.
        if let Ok(flag) = objects::attrs::instance_attribute(&mut vm.rt, spec, flag_key) {
            flag == Some(Value::TRUE)
        } else {
            vm.rt.clear_exception();
            false
        }
    })
}

/// The direct entry stub ([`crate::entry::x2_jit_enter_direct`]) as the handler type the
/// threaded anchor tail-calls.
fn direct_entry() -> Handler {
    let stub = crate::entry::x2_jit_enter_direct as unsafe extern "C" fn();
    // SAFETY: the stub takes the handler arguments in their `rust-preserve-none` registers
    // and returns through `vm::jit_api::jit_resume` under the handler's contract
    // (docs/contracts/jit.md §10.7); only its declared Rust signature differs.
    unsafe { core::mem::transmute::<unsafe extern "C" fn(), Handler>(stub) }
}

/// The name of an anchor kind in dumps.

/// Whether word `offset` of `code` is where a job resumes a JS coroutine: the instruction
/// after an `await`'s `YIELD`.
pub(crate) fn resumes_await(code: Gc<Code>, offset: u32) -> bool {
    if !code.has_flags(compiler::CodeFlags::JS | compiler::CodeFlags::COROUTINE) {
        return false;
    }
    let words = code.canon();
    let mut pc = 0;
    while pc < offset as usize
        && let Some(len) = crate::baseline::instruction_len(words, pc)
    {
        let ins = words[pc + words[pc].prefix_words()];
        if pc + len == offset as usize {
            return ins.op() == Some(Op::YIELD)
                && ins.c() as u32 == compiler::opflags::YIELD_JS_AWAIT;
        }
        pc += len;
    }
    false
}

pub(crate) const fn kind_name(kind: AnchorKind) -> &'static str {
    match kind {
        AnchorKind::Loop => "loop",
        AnchorKind::Entry => "entry",
        AnchorKind::Stitch => "stitch",
    }
}

/// Whether this canonical instruction cannot carry a trace anchor (`vm::jit_api::patch_anchor`).
pub(crate) fn anchorless(code: Gc<Code>, offset: u32) -> bool {
    code.canon()
        .get(offset as usize)
        .is_some_and(|ins| matches!(ins.op(), Some(Op::YIELD | Op::SEND | Op::WIDE | Op::WIDE32)))
}

/// Whether exit `exitno` of the root loop `trace` is the type check of a slot its loop
/// carries as a recurrence on itself ([`Trace::carried_slots`]) which now holds a value of
/// another type (by the recorder's own mapping, `record::value_type`): the check fails at
/// every pass until the slot's type changes back. Not an `int` slot holding a big int:
/// that one is the wide-int rule's (`Trace::int_slots`).
///
/// # Safety
/// `base` is the loop frame's BASE, restored by this exit.
unsafe fn carried_retyped(trace: &Trace, exitno: u32, base: *mut Value) -> bool {
    // SAFETY: forwarded caller contract.
    unsafe { retyped(trace.carried_slots.get().map(|slots| &**slots), exitno, base) }
}

/// Whether exit `exitno` of the root loop `trace` is the type check, before the loop, of a
/// slot it had not written yet ([`Trace::item_slots`]: a loop's item read at the header)
/// which now holds a value of another type: this run of the loop has items of another type
/// than the recorded run (ints, then floats), and the check fails at every pass of it. As
/// for [`carried_retyped`], not an `int` slot holding a big int.
///
/// # Safety
/// `base` is the loop frame's BASE, restored by this exit.
unsafe fn item_retyped(trace: &Trace, exitno: u32, base: *mut Value) -> bool {
    // SAFETY: forwarded caller contract.
    unsafe { retyped(trace.item_slots.get().map(|slots| &**slots), exitno, base) }
}

/// Whether one of `slots` checked at exit `exitno` holds a value of another type than it
/// checks.
///
/// # Safety
/// `base` is the loop frame's BASE, restored by this exit.
unsafe fn retyped(
    slots: Option<&[crate::trace::CarriedSlot]>,
    exitno: u32,
    base: *mut Value,
) -> bool {
    slots.is_some_and(|slots| {
        slots.iter().filter(|checked| checked.exit == exitno).any(|checked| {
            // SAFETY: caller contract; the slot is below the loop frame's size.
            let value = unsafe { base.add(usize::from(checked.slot)).read() };
            crate::record::value_type(value) != checked.loaded
                && !(checked.loaded == crate::ir::IrType::INT && value.is_bigint())
        })
    })
}

/// A callback entered by the native driver has no caller bytecode continuation.
///
/// # Safety
/// `base` is a live frame's base on the running thread's value stack.
unsafe fn returns_to_native(base: *mut Value) -> bool {
    // SAFETY: caller supplies the live returning frame.
    unsafe { FrameRet::from_value(base.offset(RET_SLOT).read()).kind() == FrameKind::Entry }
}

/// The code and word offset the frame returns to, when it has a bytecode caller.
///
/// # Safety
/// `base` is a live frame's base on the running thread's value stack.
unsafe fn return_continuation(base: *mut Value) -> Option<(Gc<Code>, u32)> {
    // SAFETY: caller contract: a frame's four header words lie below its base.
    let (ret, caller_base, info) = unsafe {
        (
            FrameRet::from_value(base.offset(RET_SLOT).read()),
            CallerBase::from_value(base.offset(CALLER_BASE_SLOT).read()).base(),
            FrameInfo::from_value(base.offset(INFO_SLOT).read()),
        )
    };
    // A class call's `__init__` returns through a `CONT_INIT` continuation frame into the
    // caller's resume point, as a plain frame does (the recorder links it the same way).
    let plain = ret.kind() == FrameKind::Py
        || (ret.kind() == FrameKind::Cont && info.flags() == vm::frame::CONT_INIT);
    // A generator frame resumed by a Python `SEND` (`yield from`): its return jumps to the
    // `SEND`'s target (`generator::deliver`), the code after the delegation.
    let sent = ret.kind() == FrameKind::Gen
        && info.flags()
            & (vm::frame::INFO_NATIVE_RESUMER
                | vm::generator::INFO_ITER_RESUMER
                | vm::generator::INFO_CALL_RESUMER
                | vm::generator::INFO_FEED_RESUMER
                | vm::generator::INFO_TASK_RESUMER
                | vm::generator::INFO_JS_ASYNC_RESUMER)
            == 0;
    if !(plain || sent) || caller_base.is_null() {
        return None;
    }
    // SAFETY: the frame's caller is a live frame with a header.
    let function = unsafe { caller_base.offset(FUNC_SLOT).read() };
    let code = Gc::<Function>::exact(function)?.code();
    let resume = ret.pc();
    let resume = if sent {
        // SAFETY: a `SEND`'s resume pc follows its X word, which holds the jump displacement.
        unsafe { resume.offset(resume.sub(1).read().x_displacement()) }
    } else {
        resume
    };
    Some((code, code.offset_of(resume)?))
}

impl JitEngine for Engine {
    fn loop_trip(
        &self,
        vm: &mut VmThread,
        code: Gc<Code>,
        header: *const Ins,
        latch: *const Ins,
        base: *mut Value,
    ) {
        self.count(|stats| &mut stats.loop_trips);
        self.note_code(code);
        // The interpreter passes a loop header of `code`'s execution copy.
        let anchor = ((header.addr() - code.at(0).addr()) / size_of::<Ins>()) as u32;
        if !code.has_flags(compiler::CodeFlags::OPTIMIZED)
            || code.jit_policy().contains(JitPolicy::NO_TRACE)
        {
            // Module and class bodies (and code under `JitPolicy::NO_TRACE`) never trace (the recorder refuses them): no recording
            // start (each cost an attempt at import). The tier takes a loop that keeps
            // tripping; without the tier the counter parks.
            let Some(tier) = &self.baseline else {
                // SAFETY: the counter lives in the code's K block, which lives as long as it.
                unsafe { *code.loop_counter(anchor) = u16::MAX };
                return;
            };
            let trips = {
                let mut counts = self.unoptimized_trips.borrow_mut();
                let trips = counts.entry(header.addr()).or_insert(0);
                *trips = trips.saturating_add(1);
                *trips
            };
            if trips >= UNOPTIMIZED_TIER_TRIPS {
                self.baseline_osr(vm, tier, code, anchor);
            }
            return;
        }
        if let Some(tier) = &self.baseline
            && self.compiler.get().is_some() && !self.options.stress
            && self.recording.get().is_none() && !tier.is_compiled(code)
            && !self.floor_waits(vm, &TraceStart {
                code,
                kind: AnchorKind::Loop,
                anchor,
                pc: header,
                latch,
                base,
                parent: None,
                seed_generators: false,
                nest: self.state.borrow().nests.contains(&header.addr()),
                apart: false,
            })
        {
            self.install_floor(vm, tier, code);
        }
        // Give a compiled numeric CFG one OSR attempt before recording one linear
        // path through it. A failed guard runs the ordinary latch, whose next trip
        // still goes to the recorder (the baseline anchor now exists).
        #[cfg(target_arch = "aarch64")]
        if let Some(tier) = &self.baseline
            && self.js_region_allowed(vm, code)
            && tier.has_js_region(code, anchor)
            && !self.state.borrow().anchors.contains_key(&header.addr())
        {
            self.baseline_osr(vm, tier, code, anchor);
            if self.state.borrow().anchors.contains_key(&header.addr()) { return; }
        }
        let deferred = self.defer_to_enclosing(vm, code, anchor, latch, base);
        let (nest, prompt, apart) = {
            let state = self.state.borrow();
            (
                !deferred && state.nests.contains(&header.addr()),
                !deferred && state.prompt.contains(&header.addr()),
                !state.no_apart.contains(&header.addr()),
            )
        };
        let deferred = deferred || ((nest || prompt) && self.nest_waits(vm, code, anchor, base));
        if prompt && !deferred {
            self.state.borrow_mut().prompt.remove(&header.addr());
        }
        let start = TraceStart {
            code,
            kind: AnchorKind::Loop,
            anchor,
            pc: header,
            latch,
            base,
            parent: None,
            seed_generators: false,
            // The trip a short inner loop handed over: record the nest as one loop.
            nest,
            apart,
        };
        if !deferred {
            self.trip(vm, &start);
        }
        // With the JIT on, the tier takes a loop only when the trace engine gave its header up
        // (blacklisted) or the code is compiled already, as at function entries.
        if let Some(tier) = &self.baseline
            && self.recording.get().is_none()
            && (self.compiler.get().is_none()
                || self.gave_up_root(code, header)
                || tier.is_compiled(code))
        {
            self.baseline_osr(vm, tier, code, anchor);
        }
    }

    fn entry_trip(&self, vm: &mut VmThread, code: Gc<Code>, base: *mut Value) {
        self.count(|stats| &mut stats.entry_trips);
        self.note_code(code);
        // (A generator or coroutine trips at its first resume, `ENTER` at word 0 in its `GEN`
        // frame; its entry trace ends at a `YIELD`, the recorder's stitch.)
        let traces = ENTRY_TRACES
            && !self.options.knobs().noentry
            && code.has_flags(compiler::CodeFlags::OPTIMIZED)
            && !code.jit_policy().contains(JitPolicy::NO_TRACE);
        if traces && self.compiler.get().is_some() && !self.options.stress
            && self.recording.get().is_none() && let Some(tier) = &self.baseline
            && !self.gave_up_root(code, code.at(0))
        {
            // Eager mode historically offers the first entry to the tracer. Installing
            // a floor there must not delay that offer by a full hot_func interval.
            self.install_floor(vm, tier, code);
            let first = vm::hot::rearm(vm.config(), false);
            let remaining = vm.config().hot_func.saturating_sub(first);
            if tier.take_entry_warmup(code)
                && vm.config().baseline == vm::state::Baseline::On && remaining != 0
            {
                // SAFETY: each compiled code owns a unique entry counter in its K block.
                unsafe { *code.entry_counter() = vm::hot::scaled(vm, remaining) };
                return;
            }
        }
        // With the JIT on, a function's entry records a trace first; the baseline tier takes
        // the functions entry traces do not apply to and those the JIT gave up (a
        // blacklisted entry, see `park`), as with the JIT off.
        if let Some(tier) = &self.baseline {
            let gave_up = self.gave_up_root(code, code.at(0));
            if (!traces || self.compiler.get().is_none() || gave_up)
                && (self.baseline_trip(vm, tier, code, base) || gave_up)
            {
                // Preserve the tier's refusal countdown. Asking the tracer to park a
                // barren code again would wrongly rearm its entry immediately.
                return;
            }
        }
        if !traces {
            // No entry traces (yet, or ever for module and class bodies): park the counter so
            // the code rarely trips again.
            // SAFETY: the counter lives in the code's K block, which lives as long as it.
            unsafe { *code.entry_counter() = u16::MAX };
            return;
        }
        let start = TraceStart {
            code,
            kind: AnchorKind::Entry,
            anchor: 0,
            pc: code.at(0),
            latch: core::ptr::null(),
            base,
            parent: None,
            seed_generators: false,
            nest: false,
            apart: false,
        };
        self.trip(vm, &start);
    }

    unsafe fn enter(&self, th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64 {
        let trace = match self.anchor(pc.addr(), |entry| entry.target.clone()) {
            Some(AnchorTarget::Trace(trace)) => trace,
            Some(AnchorTarget::Baseline) => {
                let tier = self.baseline.as_ref().expect("baseline anchor");
                // SAFETY: caller contract; only the baseline tier installs these anchors.
                return unsafe { tier.enter(th, pc, base) };
            }
            // SAFETY: caller contract.
            Some(AnchorTarget::Armed) => return unsafe { self.enter_armed(th, pc, base) },
            None => return NOT_ENTERED,
        };
        // SAFETY: caller contract. The local borrow ends before entering native code.
        let local = unsafe { &VmThread::from_thread_ref(th).jit_local };
        if let Some((at, side)) = local.redirect.get()
            && at == pc.addr()
        {
            local.redirect.set(None);
            if local.decline_once.get() == pc.addr() {
                local.decline_once.set(0);
            }
            if let Some(side) = self.trace(side) {
                // SAFETY: caller contract.
                return unsafe { self.enter_redirected(th, &side, base) };
            }
        }
        if local.decline_once.get() == pc.addr() {
            local.decline_once.set(0);
            self.count(|stats| &mut stats.declined);
            return NOT_ENTERED;
        }
        // An entry trace starts after `ENTER`: its stack check is part of the room check
        // (`Trace::room`), and `ENTER`'s other work is done below (docs/contracts/jit.md §14).
        // SAFETY: caller contract: `th` is the running thread.
        let room = unsafe {
            let th = &*th;
            base.wrapping_add(trace.room() as usize) <= th.stack_end
                && th.depth.saturating_add(trace.max_frames.get()) <= th.recursion_limit()
        };
        let stressed = self.options.stress && self.random() & 1 == 0;
        if local.inhibited.get() || self.flush_pending.get() || !room || stressed {
            self.count(|stats| &mut stats.declined);
            return NOT_ENTERED;
        }
        if trace.kind == AnchorKind::Entry {
            // SAFETY: the frame fits the value stack (checked above); `th` is the running
            // thread (caller contract).
            unsafe { vm::jit_api::enter_frame(th, trace.code, base) };
            // SAFETY: the frame at `base` was just entered, its header complete.
            unsafe { self.note_interpreted_call(base) };
        }
        trace.entries.set(trace.entries.get() + 1);
        self.count(|stats| &mut stats.entries);
        let running = &trace.generation.running;
        running.set(running.get() + 1);
        // A trace that proved itself is not measured for a while (`note_run`): those entries
        // normally go through its fast-entry slot without reaching the engine. A measured run
        // counts its slow exits and, for a `for` loop, its iterations.
        let untimed = trace.slot.as_ref().map_or(0, |slot| slot.untimed.get());
        let began = (untimed == 0).then(|| {
            (
                local.trace_exits.get(),
                // SAFETY: `base` is the anchor's live frame (caller contract).
                unsafe { loop_progress(&trace, base) },
            )
        });
        let unsunk = local.unsinks.get();
        // Read now: the run may suspend or leave the frame.
        let item_run = began.is_some()
            && trace.kind == AnchorKind::Loop
            && trace.code.is_resumable()
            // SAFETY: `base` is the anchor's live frame (caller contract), its header complete.
            && FrameInfo::from_value(unsafe { base.offset(INFO_SLOT).read() }).flags()
                & vm::generator::INFO_FEED_RESUMER
                == 0;
        let outer = local.measured.replace(began.is_some().then_some(trace.id));
        // SAFETY: the trace's code is committed and stays mapped while `running` is
        // non-zero; `th`/`base` are the anchor's frame (caller contract), `kbase` its K base.
        let word = unsafe { x2_jit_enter(th, base, trace.entry, kbase_of(base)) };
        // SAFETY: the native activation returned; the caller owns this thread block.
        let local = unsafe { &VmThread::from_thread_ref(th).jit_local };
        local.measured.set(outer);
        running.set(running.get() - 1);
        match began {
            Some((exits, progress)) => {
                // (Not the exits of Python run by the polls serviced meanwhile.)
                let slow = local.trace_exits.get().saturating_sub(exits);
                // The iterations of a `for` loop whose iterator stayed the same object.
                // SAFETY: as above; the frame is still live (a run returns to its anchor's
                // frame or leaves it through an exit that published it).
                let iterations = progress
                    .zip(unsafe { loop_progress(&trace, base) })
                    .filter(|(before, after)| before.0 == after.0)
                    .map(|(before, after)| after.1.saturating_sub(before.1));
                // A run in a generator's own frame that Python resumed ends at that frame's
                // next `YIELD` at the latest: when its loop's passes cannot be counted it is
                // the pass that left, not a long run (a chain of generators over one function
                // enters the loop's trace at every level for every item: 12 to 17% slower
                // than the interpreter, and never judged).
                let iterations = iterations.or_else(|| item_run.then_some(0));
                // Where the run left the root frame (`None`: elsewhere, or a raise).
                // SAFETY: caller contract: `th` is the running thread.
                let (left, left_base) = unsafe { ((*th).pc, (*th).base) };
                let first = trace.code.at(0).addr();
                let resume = (word == EXIT_CONTINUE && left_base == base && left.addr() >= first)
                    .then(|| u32::try_from((left.addr() - first) / size_of::<Ins>()).ok())
                    .flatten();
                let unsunk = local.unsinks.get().saturating_sub(unsunk);
                self.note_run(&trace, resume, slow, unsunk, iterations);
            }
            None => {
                if let Some(slot) = &trace.slot {
                    slot.untimed.set(untimed.saturating_sub(1));
                }
            }
        }
        self.reap();
        if self.flush_pending.get() && self.running() == 0 {
            self.free_code();
        }
        word
    }

    fn saved_byte(&self, pc: *const Ins) -> Option<u8> {
        self.anchor(pc.addr(), |entry| entry.saved)
    }

    fn set_saved_byte(&self, pc: *const Ins, byte: u8) -> bool {
        self.forget_anchor(pc.addr());
        self.state
            .borrow_mut()
            .anchors
            .get_mut(&pc.addr())
            .map(|anchor| anchor.saved = byte)
            .is_some()
    }

    fn record_sink(&self) -> Option<&dyn RecordSink> {
        self.compiler.get()?.record_sink()
    }

    fn inhibit(&self, vm: &mut VmThread) {
        vm.jit_local.inhibited.set(true);
        if let Some(compiler) = self.compiler.get() {
            compiler.abort(self, vm, Abort("tracing started"));
        }
    }

    fn resume(&self, vm: &mut VmThread) {
        vm.jit_local.inhibited.set(false);
    }

    fn stack_margin(&self) -> usize {
        self.head_margin.get() as usize
    }

    fn has_running_trace(&self) -> bool {
        self.running() > self.parked.get()
    }

    unsafe fn resume_baseline(&self, th: *mut Thread, from: BaselineEntry) -> Option<u64> {
        if self.options.stress {
            cold_path();
            return None;
        }
        unsafe { self.baseline.as_ref()?.resume(th, from) }
    }

    fn running_traces(&self) -> u32 {
        self.running()
    }

    fn service_introspect(&self, vm: &mut VmThread) -> objects::PyResult<()> {
        self.events.service(vm)
    }

    fn report_roots(&self, roots: &mut Roots<'_>, explicit: bool) {
        self.events.report_roots(roots);
        self.capture.report_roots(roots);
        // In an explicit major collection (`gc.collect()`) the traces' constants are held
        // weakly, as CPython's version guards hold nothing: an object that dies takes the
        // traces with it (`sweep_weak`), so `gc.collect()` sees no JIT-private strong roots.
        // Automatic collections hold them strongly (a flush there could cost an allocating
        // program its traces again and again), as do collections while a trace runs or a
        // recording is under way (their code could not be dropped), and all once constants
        // died too often.
        let weak = explicit
            && roots.kind() == CollectionKind::Major
            && self.running() == 0
            && self.recording.get().is_none()
            && self.weak_flushes.get() < WEAK_FLUSH_MAX
            && self
                .compiler
                .get()
                .is_none_or(|compiler| compiler.record_sink().is_none());
        let state = self.state.borrow();
        // Each part names itself to the verifier's search for a bad root.
        for trace in &state.traces {
            roots.object(trace.code.as_ptr());
            if let Some(code) = trace.tail_code.get() {
                roots.object(code.as_ptr());
            }
            if !weak {
                trace.report_constants(roots);
            }
            trace.report_fused(roots);
            roots.label(|_| format!("JIT trace {}'s code object or constants", trace.id));
        }
        // Every patched word must outlive its anchor: armed stitch anchors (a return
        // continuation in a caller) have no trace holding their code.
        for (code, _) in state.handed.values().flatten() {
            roots.object(code.as_ptr());
        }
        for anchor in state.anchors.values() {
            roots.object(anchor.code.as_ptr());
        }
        roots.label(|_| "a JIT anchor's code object".to_owned());
        drop(state);
        // Retired generations' code still runs on some stack: its constants stay strong.
        for trace in self
            .retired
            .borrow()
            .iter()
            .flat_map(|old| old.traces.iter())
        {
            roots.object(trace.code.as_ptr());
            if let Some(code) = trace.tail_code.get() {
                roots.object(code.as_ptr());
            }
            trace.report_constants(roots);
            trace.report_fused(roots);
            roots.label(|_| format!("retired JIT trace {}'s code object or constants", trace.id));
        }
        if let Some(compiler) = self.compiler.get() {
            compiler.report_roots(roots);
            roots.label(|_| "the trace recorder's live values".to_owned());
        }
        if let Some(tier) = &self.baseline {
            tier.report_roots(roots);
            roots.label(|_| "the baseline tier".to_owned());
        }
    }

    fn sweep_weak(&self, liveness: &Liveness<'_>) {
        if let Ok(mut counters) = self.code_counters.try_borrow_mut() {
            // The keys are headers of code objects, which never move.
            counters.retain(|&addr, _| {
                NonNull::new(addr as *mut GcHeader)
                    .is_some_and(|object| liveness.is_object_live(object))
            });
        }
        // The state keyed by dead code objects' addresses goes before they are freed and the
        // addresses reused (at once, or at the next `note_code` if the state is in use).
        if let (Ok(mut codes), Ok(mut dead)) = (self.keyed_codes.try_borrow_mut(), self.dead_codes.try_borrow_mut()) {
            codes.retain(|&addr, code| {
                let live = NonNull::new(addr as *mut GcHeader)
                    .is_some_and(|object| liveness.is_object_live(object));
                if !live {
                    dead.push(*code);
                }
                live
            });
        }
        self.forget_dead_codes();
        if liveness.kind() != CollectionKind::Major {
            return;
        }
        let dead = {
            let Ok(state) = self.state.try_borrow() else {
                return;
            };
            state
                .traces
                .iter()
                .any(|trace| trace.roots().iter().any(|&value| !liveness.is_live(value)))
        };
        if dead {
            // `report_roots` held the constants weakly, so no trace runs: the code is freed
            // now, before the dead objects are.
            self.weak_flushes.set(self.weak_flushes.get() + 1);
            let traces = self.event_trace_count();
            self.release_all();
            self.dump_event(format_args!("flush (an object a trace held died)"), || Event::Flush {
                reason: "an object a trace held died".to_owned(), traces,
            });
        }
    }

    fn flush(&self, vm: &mut VmThread) {
        self.dump_summary();
        let traces = self.event_trace_count();
        self.release_all();
        self.release_baseline(vm, None);
        self.count(|stats| &mut stats.flushes);
        self.dump_event(format_args!("flush"), || Event::Flush { reason: "requested".to_owned(), traces });
    }

    fn release_pending(&self) {
        self.reap();
        if self.flush_pending.get() && self.running() == 0 {
            self.free_code();
        }
        if let Some(tier) = &self.baseline {
            tier.release_pending();
        }
    }

    fn park_thread(&self, vm: &VmThread) {
        let local = &vm.jit_local;
        debug_assert!(local.parked_trace.get().is_none());
        debug_assert!(local.parked_trace_overflow.borrow().is_empty());
        let park = |generation: &Generation| {
            let running = generation.running.get();
            let mine = running - generation.parked.get();
            if mine == 0 {
                return;
            }
            generation.parked.set(running);
            let entries = (core::ptr::from_ref(generation).addr(), mine);
            if local.parked_trace.get().is_none() {
                local.parked_trace.set(Some(entries));
            } else {
                local.parked_trace_overflow.borrow_mut().push(entries);
            }
            self.parked.set(self.parked.get() + mine);
        };
        park(&self.generation.borrow());
        for old in self.retired.borrow().iter() {
            park(&old.generation);
        }
        if let Some(tier) = &self.baseline {
            tier.park_thread(local);
        }
    }

    fn resume_thread(&self, vm: &VmThread) {
        let local = &vm.jit_local;
        if let Some(first) = local.parked_trace.take() {
            let current = self.generation.borrow();
            let retired = self.retired.borrow();
            let resume = |(identity, count)| {
                let generation: &Generation = if Rc::as_ptr(&current).addr() == identity {
                    &current
                } else {
                    &retired
                        .iter()
                        .find(|old| Rc::as_ptr(&old.generation).addr() == identity)
                        .expect("parked activations keep their generation alive")
                        .generation
                };
                generation.parked.set(generation.parked.get() - count);
                self.parked.set(self.parked.get() - count);
            };
            resume(first);
            for entries in local.parked_trace_overflow.borrow_mut().drain(..) {
                resume(entries);
            }
        }
        if let Some(tier) = &self.baseline {
            tier.resume_thread(local);
        }
    }

    fn after_fork_child(&self, vm: &VmThread) {
        debug_assert!(vm.jit_local.parked_trace.get().is_none());
        let discard = |generation: &Generation| {
            generation
                .running
                .set(generation.running.get() - generation.parked.take());
        };
        discard(&self.generation.borrow());
        for old in self.retired.borrow().iter() {
            discard(&old.generation);
        }
        self.parked.set(0);
        if let Some(tier) = &self.baseline {
            tier.after_fork_child(&vm.jit_local);
        }
        self.release_pending();
    }

    fn is_recording(&self) -> bool {
        self.recording.get().is_some()
    }

    fn abort_recording(&self, vm: &mut VmThread, reason: &'static str) {
        // As `inhibit`: the recorder stops, penalises the start and refreshes the dispatch.
        if self.recording.get().is_some()
            && let Some(compiler) = self.compiler.get()
        {
            compiler.abort(self, vm, Abort(reason));
        }
    }

    fn set_recording_allowed(&self, allowed: bool) {
        // `--jit-stress` records start-up code too: its coverage is the point.
        self.recording_allowed.set(allowed || self.options.stress);
    }

    fn callback_loop_coverage(&self, kernel: Gc<Code>, callback: Gc<Code>) -> CallbackLoopCoverage {
        let mut coverage = CallbackLoopCoverage::default();
        if self.flush_pending.get() {
            return coverage;
        }
        let state = self.state.borrow();
        for &header in kernel.loops() {
            // Retirement removes the anchor, not necessarily the trace. A baseline
            // or armed stitch anchor has no corresponding entry in `traces`.
            let Some(trace) = state.anchors.get(&kernel.at(header).addr())
                .and_then(|anchor| state.trace(anchor.trace))
            else {
                continue;
            };
            if trace.code != kernel || trace.kind != AnchorKind::Loop || trace.parent.is_some()
                || trace.generation.retired.get() || !self.deps.valid(trace.id)
                || trace.tail.get().is_some()
            {
                continue;
            }
            // A trace without LOOP has a tail at its last snapshot. Require positive
            // evidence from this root itself, not a linked side or entry: a frame of the
            // callback in one of its exits, or for a trivial inline with no exit in its
            // body (`(_, i) => i`) the callback's code among its roots, or a function of it.
            // The kernel's body makes no function, so they are there only for the guard of
            // an inlined call: a closure's code (`guard_closure_code`) or a top-level
            // function's identity, never as incidental constants.
            let framed = trace.max_frames.get() != 0 && trace.snapshots.iter().any(|exit| {
                exit.frames.iter().any(|frame| frame.function.code() == Some(callback))
            });
            let guarded = || trace.roots().iter().any(|&root| {
                Gc::<Code>::downcast(root) == Some(callback)
                    || Gc::<vm::function::Function>::exact(root).is_some_and(|function| function.code() == callback)
            });
            if framed || guarded() {
                coverage.productive = true;
                coverage.entries = coverage.entries.saturating_add(trace.all_entries());
            }
        }
        coverage
    }

    fn code_counters(&self, code: Gc<Code>) -> CodeCounters {
        self.code_counters
            .borrow()
            .get(&code.header_ptr().addr().get())
            .copied()
            .unwrap_or_default()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{TRIP_WINDOW_DOUBLINGS, paced_window, scaled_window, widened_window};

    const W: u64 = 16 << 20;

    /// A refused count widens the next window to hold its own spread with a quarter to spare,
    /// two doublings at most per refusal and never past the cap; a count just over its window
    /// still earns one doubling.
    #[test]
    fn a_refused_count_widens_the_next_window_to_its_spread() {
        // Just over the window: one doubling, as before.
        assert_eq!(widened_window(W, 0, W + 1), 1);
        // 2.3 windows (the lexer's exits): four windows at once, so a steady second count fits.
        let next = widened_window(W, 0, W * 23 / 10);
        assert_eq!(next, 2);
        assert!(paced_window(W, next) >= W * 23 / 10);
        // 1.7 windows wants 2.1 with the margin: two doublings, not one.
        assert_eq!(widened_window(W, 0, W * 17 / 10), 2);
        // Far more spread: two doublings per refusal, a count of hot trips each.
        assert_eq!(widened_window(W, 0, 40 * W), 2);
        assert_eq!(widened_window(W, 2, 40 * W), 4);
        assert_eq!(widened_window(W, 4, 40 * W), 6);
        // At the cap the count stays refused, its window no wider.
        let capped = widened_window(W, TRIP_WINDOW_DOUBLINGS, 1000 * W);
        assert_eq!(paced_window(W, capped), paced_window(W, TRIP_WINDOW_DOUBLINGS));
        assert_eq!(widened_window(W, 5, 1000 * W), 6);
    }

    /// An entry's count of 11,488 calls gets eleven loop windows; a count no longer than a
    /// loop's keeps the loop's window.
    #[test]
    fn a_longer_count_gets_a_proportionally_wider_window() {
        assert_eq!(scaled_window(W, 11_488, 1024), W * 11_488 / 1024);
        assert_eq!(scaled_window(W, 1024, 1024), W);
        assert_eq!(scaled_window(W, 256, 1024), W);
        assert_eq!(scaled_window(W, 100, 0), W);
    }
}
