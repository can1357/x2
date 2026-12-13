//! The baseline tier: a per-function template compiler (docs/design/baseline-tier.md, ADR
//! 0083).
//!
//! A compiled code object keeps the interpreter's frames exactly: every instruction's result
//! is in its slot when the next instruction starts, so control moves between machine code and
//! the interpreter at any instruction boundary with a jump. Each instruction is an inline
//! template or a *generic step*, a call of the interpreter's one-instruction entry
//! (`vm::jit_api::x2_jit_step`) followed by a check that control fell through.
//! JS arithmetic and branches use boxed-value guards before native integer or floating-point
//! instructions. Shape-sensitive property templates share the interpreter's live cache checks;
//! a miss runs the original opcode with no store or coercion already performed. Literal allocation
//! consumes a no-GC grant if available and otherwise publishes the original frame before allocating.
//!
//! **Records.** A compiled code object has a [`Record`] (start, execution copy, a dense map from
//! instruction words to code offsets) whose address its K block holds at `kbase[-9]`
//! ([`Code::baseline`]). Every move to another frame or to an unknown pc of the same frame goes
//! through the *transfer* routine: it reloads `KBASE` from the frame's function and jumps to
//! the record's code for the pc, or leaves for the interpreter when there is none or the
//! thread's [`VmThread::baseline_allowed`] is false (tracing, monitoring, a recording).
//!
//! **Activations.** Interpreted callers enter through the engine's function-entry anchor,
//! whose [`EntrySlot`] belongs to this tier: the threaded anchor tail-calls the slot's direct
//! entry with its handler registers, other drivers call the slot's trampoline. Calls and
//! returns between compiled functions stay inside one activation. `Shared::running` counts the
//! activations; the machine code is freed only when none runs.
//!
//! **Lifetime.** The tier owns its own [`McodeArea`]. A flush clears every `kbase[-9]` and
//! entry slot at once and frees the area when no activation runs, else when the last one
//! leaves.

use core::cell::{BorrowError, Cell, RefCell};
use fast_hash::{FastMap, FastSet};
use core::hint::cold_path;
use core::ops::Range;

use abi::{Ins, JIT_OPCODES, Op, Thread, Value};
use gc::Roots;
use objects::{BuiltinType, Gc, Rt, dict, to_abi};
use vm::VmThread;
use vm::code::Code;
use vm::cpu_profile::Charge;
use vm::dunder::iter_rows;
use vm::frame::kbase_of;
use vm::jit_api::{BaselineEntry, EnterFn, EntrySlot, JitEngine, NOT_ENTERED, STEP_EXIT, x2_jit_step};

use crate::mcode::{CODE_ALIGN, McodeArea};

#[cfg(target_arch = "aarch64")]
pub(crate) mod arm64;
mod js;
mod plan;
#[cfg(target_arch = "aarch64")]
use arm64 as isa;
#[cfg(target_arch = "x86_64")]
pub(crate) mod x64;
#[cfg(target_arch = "x86_64")]
use x64 as isa;

/// [`step`]: control fell through to the next instruction of the same frame.
pub const STEP_NEXT: u64 = 0;
/// [`step`]: control went elsewhere; the published boundary is where the transfer goes.
pub const STEP_TRANSFER: u64 = 1;
/// [`step`]: the driver must leave with the word in [`Shared::word`].
pub const STEP_LEAVE: u64 = 2;
/// [`step`]: continue in the interpreter at the published boundary (`--baseline-stress`).
pub const STEP_INTERPRET: u64 = 3;

/// Code objects with more instruction words than this are not compiled.
pub const MAX_WORDS: usize = 16 * 1024;

/// Machine instructions a generic run costs more than the interpreter running the same
/// instructions, at kernel level.
///
/// That is the call and the register reload, measured 12 on a micro
/// loop, plus what the run handlers lose against the threaded ones in branch prediction and
/// code layout: x2-w17 runs 31 more per generic instruction on `dict_churn`, about 45 on
/// deltablue, where most runs are one instruction long), less the 9 the handlers' `RUN_STOP`
/// saves at the stop (x2-w22).
pub const RUN_COST: usize = 22;

/// Machine instructions each further instruction of a generic run costs more than in the
/// interpreter, at kernel level (as [`RUN_COST`]; 0 on a micro loop of ten-instruction runs).
pub const RUN_STEP_COST: usize = 10;

/// Machine instructions an interpreted caller pays to call a compiled function and get its
/// return back, more than an interpreted call.
///
/// That covers the entry anchor's claim and activation frame, the return's transfer and
/// `exit_continue`), more than an interpreted call.
pub const TRANSITION_COST: usize = 60;

/// Machine instructions a template saves over the interpreter's handler, about.
pub const TEMPLATE_GAIN: usize = 6;

/// Entries after which a code object refused only because its caller ran interpreted is
/// considered again (its entry counter is set to this).
pub const RETRY_ENTRIES: u16 = 1024;

/// Retries ([`RETRY_ENTRIES`] apart) of a code object refused for its interpreted callers
/// before its entry counter is parked for good.
pub const MAX_DEFERRALS: u8 = 8;

/// Inline-cache misses after which a code object is compiled again from its current
/// quickened state (design §7.4).
pub const RECOMPILE_MISSES: u32 = 1024;

/// Recompilations of one code object before its misses stay generic steps.
pub const MAX_RECOMPILES: u8 = 3;

/// Inline-cache misses per canonical word of a code object before it is compiled again, when
/// that is more than [`RECOMPILE_MISSES`]: a recompilation costs about its size, and a big
/// function's sites keep quickening for longer (`TermBackend.#compose`, 2199 words, was
/// compiled again three times in 60 frames of pi's TUI bench at a flat 1024).
pub const RECOMPILE_MISSES_PER_WORD: u32 = 8;

/// The miss counter's start for `code`: the templates recompile when the count crosses
/// [`RECOMPILE_MISSES`] (wrapping), so a code object bigger than `RECOMPILE_MISSES /
/// RECOMPILE_MISSES_PER_WORD` words starts that much further below it.
fn miss_start(code: Gc<Code>) -> u32 {
    let words = u32::try_from(code.canon().len()).unwrap_or(u32::MAX);
    RECOMPILE_MISSES.wrapping_sub(RECOMPILE_MISSES.max(words.saturating_mul(RECOMPILE_MISSES_PER_WORD)))
}

/// One in this many generic steps leaves for the interpreter under `--baseline-stress`.
const STRESS_ODDS: u64 = 8;

/// The shared state the machine code reads through its tier register (`x19`; `rbx` on
/// x86-64).
#[repr(C)]
#[derive(Debug)]
pub struct Shared {
    /// Activations running; first, so a slot's `running` pointer is the block's address.
    pub running: Cell<u32>,
    /// Canonical, strongly interned typeof result for uniform primitive tag cases.
    typeof_words: [Cell<u64>; 16],
    /// Actual trace entries from compiled code (`--jit-dump=trace`).
    trace_entries: Cell<u64>,
    /// Set while a flush waits for the running activations.
    pub flush_pending: Cell<bool>,
    /// `--baseline-stress`.
    pub stress: bool,
    /// The quick-run table ([`vm::jit_api::quick_run_table`]), loaded into each activation.
    pub quick: *const abi::Entry,
    /// `--jit-dump=trace`: the runtime stubs count activations and exits.
    pub count_transitions: bool,
    /// The trace engine runs (`--jit`): only it patches `JLOOP` and `JSTITCH` anchor bytes,
    /// so without it the runtime transfer skips their tests.
    pub traces: bool,
    /// Activations entered from the interpreter (counted with [`Self::count_transitions`]).
    pub entries: Cell<u64>,
    /// Exits to the interpreter or the driver (counted with [`Self::count_transitions`]).
    pub exits: Cell<u64>,
    /// `Object.prototype`'s address and the JS global object's bits, zero until the first
    /// `in` leaf call ([`js::has_in`]) publishes them: the `in` template probes the first
    /// and leaves the second (lazily loaded names) to the leaf. Both live as long as the
    /// runtime, and objects never move.
    pub js_in_words: [Cell<u64>; 2],
    /// The stable address of this runtime's nullable GC card-cache base.
    card_cache: *const *const u64,
}

/// Whether `--baseline-stress` sends this step to the interpreter.
fn stress_coin(vm: &VmThread) -> bool {
    let rng = &vm.jit_local.baseline_rng;
    let mut x = rng.get();
    if x == 0 {
        x = vm.config().deopt_seed | 1;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    rng.set(x);
    x.is_multiple_of(STRESS_ODDS)
}

/// One numeric region of compiled code (`arm64::region`): its loop header and how its
/// bindings went. A region whose bindings keep failing ([`Self::retired`]) costs a call per
/// pass of its header, and makes the side traces that reach the header stop there instead
/// of linking around the loop; once retired, the header runs as an ordinary loop.
#[cfg(target_arch = "aarch64")]
#[derive(Debug, Default)]
#[repr(C)]
pub(crate) struct RegionState {
    /// Set once the region is retired; the machine code tests this byte at the header.
    retired: Cell<bool>,
    /// The loop header's word.
    header: u32,
    /// Bindings that failed for a lasting reason (not the transient engine policy).
    rejects: Cell<u32>,
    /// Bindings that entered the region.
    entered: Cell<u32>,
    /// Whether the region contains an internal multi-block CFG branch.
    branchy: bool,
}

#[cfg(target_arch = "aarch64")]
impl RegionState {
    /// Failed bindings before a region is judged; then it is retired while failures
    /// outnumber entries [`Self::RETIRE_RATIO`] to one.
    const RETIRE_REJECTS: u32 = 32;
    const RETIRE_RATIO: u32 = 16;

    pub(crate) fn new(header: u32, branchy: bool) -> Self {
        Self { header, branchy, ..Self::default() }
    }

    pub(crate) const fn header(&self) -> u32 {
        self.header
    }

    /// The address of the retired flag, which the region's header tests.
    pub(crate) fn retired_flag(&self) -> usize {
        self.retired.as_ptr().addr()
    }

    pub(crate) fn note_entry(&self) {
        self.entered.set(self.entered.get().saturating_add(1));
    }

    pub(crate) fn note_reject(&self) {
        let rejects = self.rejects.get().saturating_add(1);
        self.rejects.set(rejects);
        if rejects >= Self::RETIRE_REJECTS && rejects / Self::RETIRE_RATIO > self.entered.get() {
            self.retired.set(true);
        }
    }
}

/// The machine code of one compiled code object; `kbase[-9]` points here.
#[repr(C)]
#[derive(Debug)]
pub struct Record {
    /// First byte of the function's machine code (offsets in `map` are relative to it).
    pub start: *const u8,
    /// The code of word 0 (`ENTER`), where compiled callers' calls land.
    pub entry: *const u8,
    /// Word 0 of the code's execution copy.
    pub words: *const Ins,
    /// Bytes of the execution copy.
    pub nbytes: u64,
    /// Code offset per execution-copy word (0: no instruction starts there).
    pub map: *const u32,
    /// The storage `map` points into.
    map_storage: Box<[u32]>,
    /// Bytes of machine code from `start`.
    len: usize,
    /// Bytes of the instructions' section from `start` (the slow paths follow).
    hot: usize,
    /// Offset of the constant pool from `start` (`len` without one).
    pool: usize,
    /// Baseline JS slot state; allocated only for JS code and retained across recompiles.
    js_sites: Box<[js::Site]>,
    /// The class-call allocation plans, one per call site; retained across recompiles.
    new_plans: Box<[NewPlan]>,
    /// The code object.
    code: Gc<Code>,
    /// The function-entry anchor's slot.
    slot: Box<EntrySlot>,
    /// The slots of loop headers the engine anchored to this code (OSR entries, design
    /// §9.2), boxed so they stay put.
    #[expect(
        clippy::vec_box,
        reason = "machine code points at the slots: they must not move"
    )]
    osr: RefCell<Vec<Box<EntrySlot>>>,
    /// Inline-cache misses of the current machine code (the templates count them).
    misses: Box<Cell<u32>>,
    /// Recompilations so far ([`MAX_RECOMPILES`]).
    recompiles: Cell<u8>,
    /// The execution copy's opcode bytes the current machine code was compiled from.
    compiled_from: RefCell<Box<[u8]>>,
    /// Boundaries at which a return or async resumption can enter this record.
    reentry: RefCell<Box<[Reentry]>>,
    /// The instructions the current machine code runs as generic steps (word, opcode): a
    /// loop trip of compiled code is judged by them before its header is anchored.
    generic: RefCell<Box<[(usize, Op)]>>,
    /// The compile-or-interpret verdict of the whole code (as an entry trip counts it): an
    /// entry trip from an interpreted caller anchors the function's entry only when the
    /// templates also pay for that caller's transitions.
    entry_verdict: Cell<(usize, usize)>,
    /// The numeric regions of the current machine code, by header.
    #[cfg(target_arch = "aarch64")]
    js_regions: Box<[RegionState]>,
    /// The regions of superseded machine code, which a recompile can leave running (a helper
    /// call returns into the code that made it) and whose region entries read their state.
    #[cfg(target_arch = "aarch64")]
    superseded_regions: Vec<Box<[RegionState]>>,
    /// The headers of regions retired before the last recompile, which compiled them as
    /// ordinary loops.
    #[cfg(target_arch = "aarch64")]
    retired_regions: Vec<u32>,
    /// Only allocated for --jit-dump=trace. Indexed by canonical word and region event.
    #[cfg(target_arch = "aarch64")]
    js_region_counts: Box<[[Cell<u64>; 10]]>,
    /// Immutable canonical backedge ranges; a trace anchor on a header is checked live.
    loops: Box<[core::ops::RangeInclusive<usize>]>,
    /// A loop may install this floor before its first function-entry counter trip.
    /// Consume the shorter baseline warmup only on that trip, not on installation.
    entry_warmup_pending: Cell<bool>,
    /// Slot entries observed at the previous capacity sweep.
    previous_entries: Cell<u64>,
    /// Loop-trip verdicts already computed ([`Record::loop_verdict`]), until a recompilation.
    loop_verdicts: RefCell<Vec<(u64, u64, (usize, usize))>>,
}

impl Record {
    /// The cost and saving of the code for a loop trip at word `header` ([`verdict_of`]),
    /// remembered per set of loops around `header` and set of traced loops, which (with
    /// the map and the generic steps a recompilation replaces) decide it.
    fn loop_verdict(&self, header: usize) -> (usize, usize) {
        let judge = || {
            let v = verdict_of(self.code, &self.map_storage, &self.generic.borrow(), &self.loops, Some(header));
            (v.cost, v.saving)
        };
        if self.loops.len() > 64 {
            return judge();
        }
        let (mut around, mut traced) = (0_u64, 0_u64);
        for (index, range) in self.loops.iter().enumerate() {
            around |= u64::from(range.contains(&header)) << index;
            // SAFETY: every range starts at a canonical backedge target of this code.
            let byte = unsafe { self.code.at(*range.start() as u32).read() }.op_byte();
            traced |= u64::from(byte == vm::jit_api::JLOOP) << index;
        }
        if let Some(&(_, _, verdict)) =
            self.loop_verdicts.borrow().iter().find(|&&(a, t, _)| a == around && t == traced)
        {
            return verdict;
        }
        let verdict = judge();
        self.loop_verdicts.borrow_mut().push((around, traced, verdict));
        verdict
    }
    /// The code object.
    pub const fn code(&self) -> Gc<Code> {
        self.code
    }

    /// Bytes of machine code from [`Self::start`].
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the record has no machine code (never: a record is made for placed code).
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes of the instructions' section from [`Self::start`]: the slow paths follow.
    pub const fn hot(&self) -> usize {
        self.hot
    }

    /// Offset of the constant pool from [`Self::start`] ([`Self::len`] without one).
    pub const fn pool(&self) -> usize {
        self.pool
    }

    /// Code offset per execution-copy word (0: no instruction starts there).
    pub fn offsets(&self) -> &[u32] {
        &self.map_storage
    }
}

/// Detached values from one baseline record, safe to turn into guest objects.
pub(crate) struct Inspection {
    /// Address of the first byte of machine code.
    pub(crate) address: usize,
    /// The machine code, including its slow paths and constant pool.
    pub(crate) bytes: Box<[u8]>,
    /// Machine-code offset per bytecode word; zero means no start there.
    pub(crate) map: Vec<u32>,
    /// Size of the hot machine-code section.
    pub(crate) hot: usize,
    /// Offset of the constant pool.
    pub(crate) pool: usize,
    /// Generic instruction words and opcode names.
    pub(crate) generic: Vec<(usize, &'static str)>,
    /// Inline-cache misses in the current body.
    pub(crate) misses: usize,
    /// Number of recompilations attempted for the record.
    pub(crate) recompiles: usize,
    /// Bytecode words where a callee can return to baseline code.
    pub(crate) reentry: Vec<u32>,
}

/// The runtime stubs of the tier's area and the block they lie in.
#[derive(Clone, Copy, Debug)]
pub struct RuntimeBlock {
    /// The stubs.
    pub stubs: Runtime,
    /// The address of the block's first byte.
    pub start: usize,
    /// Its bytes.
    pub len: usize,
}

impl RuntimeBlock {
    /// Each stub's start, length and name in address order, each running up to the next stub
    /// (code before the first is `x2 baseline runtime`). Crash snapshots and the profiler
    /// hooks name runtime code by these.
    pub fn regions(&self) -> Vec<(u64, u64, &'static str)> {
        let (start, end) = (self.start as u64, (self.start + self.len) as u64);
        let mut stubs: Vec<(u64, &'static str)> = self
            .stubs
            .symbols()
            .into_iter()
            .filter(|&(address, _)| (start..end).contains(&address))
            .collect();
        stubs.sort_by_key(|&(address, _)| address);
        stubs.dedup_by_key(|&mut (address, _)| address);
        if stubs.first().is_none_or(|&(address, _)| address > start) {
            stubs.insert(0, (start, "x2 baseline runtime"));
        }
        stubs
            .iter()
            .enumerate()
            .map(|(index, &(address, name))| {
                let next = stubs.get(index + 1).map_or(end, |&(next, _)| next);
                (address, next - address, name)
            })
            .collect()
    }
}

/// Byte offsets of the [`Record`] fields the machine code reads.
pub mod record_offsets {
    use super::Record;

    /// [`Record::start`].
    pub const START: usize = core::mem::offset_of!(Record, start);
    /// [`Record::entry`].
    pub const ENTRY: usize = core::mem::offset_of!(Record, entry);
    /// [`Record::words`].
    pub const WORDS: usize = core::mem::offset_of!(Record, words);
    /// [`Record::nbytes`].
    pub const NBYTES: usize = core::mem::offset_of!(Record, nbytes);
    /// [`Record::map`].
    pub const MAP: usize = core::mem::offset_of!(Record, map);
}

/// Addresses of the per-area runtime stubs ([`isa::runtime`]).
#[derive(Clone, Copy, Debug)]
pub struct Runtime {
    /// The slot's direct entry (a `rust-preserve-none` handler).
    pub direct: *const u8,
    /// The slot's trampoline ([`EnterFn`]).
    pub trampoline: *const u8,
    /// Continue in the interpreter at a boundary.
    pub exit_continue: *const u8,
    /// Leave the driver with a word.
    pub exit_word: *const u8,
    /// Move to the code of a boundary.
    pub transfer: *const u8,
    /// After a generic step that did not fall through.
    pub leave: *const u8,
    /// Calls [`step`].
    pub step: *const u8,
    /// Calls [`service`].
    pub service: *const u8,
    /// Calls [`enter_trace`].
    pub enter_trace: *const u8,
    /// Calls [`recompile`].
    pub recompile: *const u8,
    /// A generic run: the first instruction's quick-run handler with the interpreter's
    /// registers (shared by every generic step of an area's functions).
    pub run: *const u8,
    /// [`Self::run`] for a word that may carry an anchor byte (its canonical word given).
    pub run_header: *const u8,
    /// [`Self::run_header`] for a word whose opcode has no quickened forms: under an anchor
    /// byte the canonical word runs, without asking the anchor's saved byte.
    pub run_canonical: *const u8,
    /// Calls [`sample`].
    pub sample: *const u8,
    /// Own-property and dense-element leaf stubs, shared by every compiled site.
    pub js_slots: [*const u8; 5],
    /// Plain and method-window JS positional frame pushes.
    pub js_calls: [*const u8; 2],
    /// Shared RETURN_NONE / RETURN continuations.
    #[cfg(target_arch = "aarch64")]
    pub returns: [*const u8; 2],
    /// The shared slow paths, by [`Cold`].
    pub cold: [*const u8; Cold::ALL.len()],
}

/// A function's code before it is placed: words, the map (offsets in bytes) and the branches
/// that reach the runtime stubs.
#[derive(Debug)]
pub struct Assembled {
    /// Headers with a closed numeric CFG which can take the first otherwise-recorded trip, in
    /// header order. The machine code holds the address of each state.
    #[cfg(target_arch = "aarch64")]
    js_regions: Box<[RegionState]>,
    /// The machine code, in bytes.
    pub bytes: Vec<u8>,
    /// Code offset per execution-copy word (0: none).
    pub map: Vec<u32>,
    /// Branches to the runtime: their byte offset and target.
    pub far: Vec<(usize, Far)>,
    /// The instructions compiled as generic steps: word offset and (quickened) opcode.
    pub generic: Vec<(usize, abi::Op)>,
    /// Bytes of the instructions' section (the slow paths follow), for `--jit-dump=trace`.
    pub hot: usize,
    /// Bytes before the constant pool (all of them without one): the listing prints the
    /// pool as data.
    pub pool: usize,
}

/// A runtime stub a function's code branches to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Far {
    /// [`Runtime::transfer`].
    Transfer,
    /// [`Runtime::exit_continue`].
    ExitContinue,
    /// [`Runtime::leave`].
    Leave,
    /// [`Runtime::step`].
    Step,
    /// [`Runtime::service`].
    Service,
    /// [`Runtime::enter_trace`].
    EnterTrace,
    /// [`Runtime::recompile`].
    Recompile,
    /// [`Runtime::exit_word`].
    ExitWord,
    /// [`Runtime::run`].
    Run,
    /// [`Runtime::run_header`].
    RunHeader,
    /// [`Runtime::run_canonical`].
    RunCanonical,
    /// [`Runtime::sample`].
    Sample,
    /// One of the four native slot probes.
    JsSlot(js::Slot),
    /// A plain call (false) or method call (true); returns only on a miss.
    JsCall(bool),
    /// Return from a guest frame; only an unsupported continuation comes back.
    #[cfg(target_arch = "aarch64")]
    Return(bool),
    /// A shared slow path.
    Cold(Cold),
}

/// A slow path shared by every compiled site (a stub after [`Runtime::js_calls`]) instead of
/// emitted at each: the site passes its own state in fixed registers, the stub does the work
/// and returns a status for the site's continuation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cold {
    /// A `JS_BINOP` of two heap operands: [`js::bigint_binop`] with the instruction published.
    Bigint,
    /// A JS `+` with a string operand: [`js::concat`] with the instruction published.
    Concat,
    /// An inline-cache miss: counts it, and at [`RECOMPILE_MISSES`] compiles the code again.
    IcMiss,
    /// [`Self::IcMiss`] of a given number of misses (a generic run of quickening instructions).
    Misses,
}

impl Cold {
    /// Every shared slow path, in the order of [`Runtime::cold`].
    pub const ALL: [Self; 4] = [Self::Bigint, Self::Concat, Self::IcMiss, Self::Misses];
}

impl Runtime {
    /// The address of `far`.
    pub const fn target(&self, far: Far) -> *const u8 {
        match far {
            Far::Transfer => self.transfer,
            Far::ExitContinue => self.exit_continue,
            Far::Leave => self.leave,
            Far::Step => self.step,
            Far::Service => self.service,
            Far::EnterTrace => self.enter_trace,
            Far::Recompile => self.recompile,
            Far::ExitWord => self.exit_word,
            Far::Run => self.run,
            Far::RunHeader => self.run_header,
            Far::RunCanonical => self.run_canonical,
            Far::Sample => self.sample,
            Far::JsSlot(slot) => self.js_slots[slot as usize],
            #[cfg(target_arch = "aarch64")]
            Far::Return(value) => self.returns[value as usize],
            Far::JsCall(method) => self.js_calls[method as usize],
            Far::Cold(cold) => self.cold[cold as usize],
        }
    }

    /// Each stub's address and name, for listings to name the branches that reach them and
    /// [`RuntimeBlock::regions`] to name the stubs.
    pub fn symbols(&self) -> Vec<(u64, &'static str)> {
        [
            (self.direct, "runtime direct"),
            (self.trampoline, "runtime trampoline"),
        ]
        .into_iter()
        .map(|(stub, name)| (stub.addr() as u64, name))
        .chain([
            (Far::Transfer, "runtime transfer"),
            (Far::ExitContinue, "runtime exit_continue"),
            (Far::Leave, "runtime leave"),
            (Far::Step, "runtime step"),
            (Far::Service, "runtime service"),
            (Far::EnterTrace, "runtime enter_trace"),
            (Far::Recompile, "runtime recompile"),
            (Far::ExitWord, "runtime exit_word"),
            (Far::Run, "runtime run"),
            (Far::RunHeader, "runtime run_header"),
            (Far::RunCanonical, "runtime run_canonical"),
            (Far::Sample, "runtime sample"),
            (Far::JsSlot(js::Slot::GetProp), "runtime js_get_prop"),
            (Far::JsSlot(js::Slot::SetProp), "runtime js_set_prop"),
            (Far::JsSlot(js::Slot::GetElem), "runtime js_get_elem"),
            (Far::JsSlot(js::Slot::SetElem), "runtime js_set_elem"),
            (Far::JsSlot(js::Slot::LoadMethod), "runtime js_load_method"),
            #[cfg(target_arch = "aarch64")]
            (Far::Return(false), "runtime return_none"),
            #[cfg(target_arch = "aarch64")]
            (Far::Return(true), "runtime return"),
            (Far::JsCall(false), "runtime js_call"),
            (Far::JsCall(true), "runtime js_call_method"),
            (Far::Cold(Cold::Bigint), "runtime bigint"),
            (Far::Cold(Cold::Concat), "runtime concat"),
            (Far::Cold(Cold::IcMiss), "runtime ic_miss"),
            (Far::Cold(Cold::Misses), "runtime misses"),
        ]
        .into_iter()
        .map(|(far, name)| (self.target(far).addr() as u64, name)))
        .collect()
    }
}

/// Byte offsets of the runtime stubs in the block [`isa::runtime`] emits.
#[derive(Clone, Copy, Debug)]
pub struct RuntimeOffsets {
    /// [`Runtime::direct`].
    pub direct: usize,
    /// [`Runtime::trampoline`].
    pub trampoline: usize,
    /// [`Runtime::exit_continue`].
    pub exit_continue: usize,
    /// [`Runtime::exit_word`].
    pub exit_word: usize,
    /// [`Runtime::transfer`].
    pub transfer: usize,
    /// [`Runtime::leave`].
    pub leave: usize,
    /// [`Runtime::step`].
    pub step: usize,
    /// [`Runtime::service`].
    pub service: usize,
    /// [`Runtime::enter_trace`].
    pub enter_trace: usize,
    /// [`Runtime::recompile`].
    pub recompile: usize,
    /// [`Runtime::run`].
    pub run: usize,
    /// [`Runtime::run_header`].
    pub run_header: usize,
    /// [`Runtime::run_canonical`].
    pub run_canonical: usize,
    /// [`Runtime::sample`].
    pub sample: usize,
    /// Offsets of the JS slot probes.
    pub js_slots: [usize; 5],
    /// Offsets of the positional frame push stubs.
    pub js_calls: [usize; 2],
    /// Offsets of the shared return paths.
    #[cfg(target_arch = "aarch64")]
    pub returns: [usize; 2],
    /// Offsets of the shared slow paths, by [`Cold`].
    pub cold: [usize; Cold::ALL.len()],
}

impl RuntimeOffsets {
    /// The stubs of the block placed at `base`.
    pub fn at(self, base: *const u8) -> Runtime {
        Runtime {
            direct: base.wrapping_add(self.direct),
            trampoline: base.wrapping_add(self.trampoline),
            exit_continue: base.wrapping_add(self.exit_continue),
            exit_word: base.wrapping_add(self.exit_word),
            transfer: base.wrapping_add(self.transfer),
            leave: base.wrapping_add(self.leave),
            step: base.wrapping_add(self.step),
            service: base.wrapping_add(self.service),
            enter_trace: base.wrapping_add(self.enter_trace),
            recompile: base.wrapping_add(self.recompile),
            run: base.wrapping_add(self.run),
            run_header: base.wrapping_add(self.run_header),
            run_canonical: base.wrapping_add(self.run_canonical),
            sample: base.wrapping_add(self.sample),
            js_slots: self.js_slots.map(|offset| base.wrapping_add(offset)),
            #[cfg(target_arch = "aarch64")]
            returns: self.returns.map(|offset| base.wrapping_add(offset)),
            js_calls: self.js_calls.map(|offset| base.wrapping_add(offset)),
            cold: self.cold.map(|offset| base.wrapping_add(offset)),
        }
    }
}

/// What a template compiler reads about the code object it compiles.
#[derive(Clone, Copy, Debug)]
pub struct Input<'a> {
    /// The code object.
    pub code: Gc<Code>,
    /// Its canonical words.
    pub canon: &'a [Ins],
    /// Its `KBASE`.
    pub kbase: usize,
    /// Word 0 of its execution copy.
    pub words: usize,
    /// The opcode byte of each execution-copy word, with the saved byte in place of an
    /// anchor byte ([`exec_bytes`]).
    pub exec: &'a [u8],
    /// Pinned JS named-access records, one per AttrCache; null outside JS code.
    js_sites: *const js::Site,
    /// The record's [`NewPlan`]s, one per call site; null without call sites.
    pub new_plans: *const NewPlan,
    /// Whether the build has hot counters ([`vm::hot::COUNTERS`]).
    pub counters: bool,
    /// Function-entry traces can replace an entry while this code remains installed.
    pub entry_traces: bool,
    /// Loop traces can be anchored at this code's loop headers (`--jit`): back edges test
    /// the header's anchor byte. Without the trace engine no anchor byte appears.
    pub loop_traces: bool,
    /// `--deopt-stress`: call sites take the generic step, whose quickened forms the
    /// stress mode poisons at random.
    pub deopt: bool,
    /// The address of the `list_iterator` type.
    pub list_iterator: usize,
    /// The runtime's heap (it never moves): templates allocate from its size-class cursors
    /// inline (gc.md "Inline allocation in compiled code").
    pub heap: *const gc::Heap,
    /// The address of the exact `dict` type (JS object literals).
    pub dict_type: usize,
    /// The address of the exact `list` type (list and array literals).
    pub list_type: usize,
    /// The address of the exact `tuple` type (tuple literals).
    pub tuple_type: usize,
    /// The addresses of the `int` and `float` types (the types of immediate ints and
    /// floats, whose method sites guard their version like a heap receiver's).
    pub numbers: (usize, usize),
    /// The address of the `range_iterator` type.
    pub range_iterator: usize,
    /// The address of the `tuple_iterator` type.
    pub tuple_iterator: usize,
    /// The address of the `range` type.
    pub range: usize,
    /// The address of the `generator` type.
    pub generator: usize,
    /// The address of the exact Python async generator type.
    pub async_generator: usize,
    /// The addresses of the `str_ascii_iterator` and `str_iterator` types.
    pub str_iterators: (usize, usize),
    /// `--baseline-stress`: generic steps go through [`step`], which flips the stress coin.
    pub stress: bool,
    /// The address of the code's inline-cache miss counter (a `Cell<u32>`, [`Record`]).
    pub misses: usize,
    /// `--jit-dump=trace`: the address of the step counters (`[Cell<u64>; 512]`: generic
    /// steps by opcode byte, then template misses by opcode byte).
    pub step_counts: Option<usize>,
    /// Whether the CPU sampler ran at compile time ([`vm::cpu_profile::active`]): the frame
    /// changes (`ENTER`, the returns, `YIELD`, `ITER_NEXT_GEN`) take its requested sample.
    pub profiled: bool,
    /// The code's loops and call returns ([`Shape`]).
    pub shape: &'a Shape,
    /// The headers of numeric regions an earlier compilation of the code retired
    /// ([`RegionState::retired`]): they are compiled as ordinary loops.
    #[cfg(target_arch = "aarch64")]
    pub retired_regions: &'a [u32],
}

impl Input<'_> {
    /// The opcode of the execution copy's word `pc` as it runs: quickened, the anchored
    /// instruction's under an anchor byte, `None` for an anchor without a saved byte.
    pub fn exec_op(&self, pc: usize) -> Option<abi::Op> {
        self.exec.get(pc).copied().and_then(Op::from_u8)
    }

    /// The execution-copy address of word `pc`, relative to `KBASE`.
    pub const fn pc_delta(&self, pc: usize) -> i64 {
        (self.words + pc * 4) as i64 - self.kbase as i64
    }
}

/// The words of the instruction at word `pc` of `canon` (prefix and X word included),
/// or `None` for an invalid core opcode or missing prefix words.
pub fn instruction_len(canon: &[Ins], pc: usize) -> Option<usize> {
    let prefix = canon.get(pc)?.prefix_words();
    let core = canon.get(pc + prefix)?;
    if core.prefix_words() != 0 {
        cold_path();
        return None;
    }
    Some(prefix + core.op()?.words())
}

/// The tier's mutable state.
#[derive(Debug, Default)]
struct State {
    /// The machine-code area, mapped at the first compilation.
    area: Option<McodeArea>,
    /// The runtime stubs of the area, emitted after it was mapped or flushed.
    runtime: Option<Runtime>,
    /// The block of `runtime`: its first byte's address and its bytes.
    runtime_block: (usize, usize),
    /// End of allocatable bodies, below the permanently resident runtime stubs.
    body_end: usize,
    /// Committed space available after a partial eviction; never written while retired activations run.
    reuse: Range<usize>,
    /// Records by code object address.
    records: FastMap<usize, Box<Record>>,
    /// Records taken off their code by a flush while activations ran: freed with the area.
    #[expect(
        clippy::vec_box,
        reason = "activations point at the records: they must not move"
    )]
    retired: Vec<Box<Record>>,
    /// Code objects (addresses) that failed to compile: not tried again before a flush.
    refused: FastSet<usize>,
    /// Code objects (addresses) refused only because their caller ran interpreted, with the
    /// entry trips from interpreted callers that refused them again without compiling; after
    /// [`MAX_DEFERRALS`] they are parked for good (their callers stayed interpreted).
    deferred: FastMap<usize, u8>,
    /// Loop headers (code object address, word) whose loops ran faster interpreted: their
    /// trips do not compile the code.
    refused_loops: FastSet<(usize, u32)>,
    /// Set when the area could not be mapped: nothing is compiled any more.
    failed: bool,
}

/// Who asks for a compilation, for the compile-or-interpret rule.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Caller {
    /// A genuinely hot function with a trace tier above it.
    Floor,
    /// A loop trip of a running frame (OSR) at this header word: only the loops around it
    /// count.
    Loop(u32),
    /// An entry trip whose caller runs interpreted: every call pays [`TRANSITION_COST`].
    Interpreted,
    /// An entry trip from Rust. Either tier is a fresh driver activation; a direct native
    /// call into its entry slot doesn't exit a running interpreter or baseline function.
    Native,
    /// An entry trip whose caller runs compiled code: staying interpreted would cost that
    /// caller [`TRANSITION_COST`] per call.
    Compiled,
}

/// The baseline tier of one thread; see the module docs.
#[derive(Debug)]
pub struct Tier {
    /// The activations on parked native stacks, included in `Shared::running`.
    parked: Cell<u32>,
    /// The words the machine code reads.
    shared: Box<Shared>,
    /// Records, area, runtime.
    state: RefCell<State>,
    /// `--baseline-maxmcode`.
    maxmcode: usize,
    /// A fitting function could not be placed. Recycle at a subsequent hot trip, never
    /// while the assembler owns a reservation or a record is borrowed.
    full: Cell<usize>,
    /// Materialized trace exits resumed from the PC map, for dump statistics.
    resumes: Cell<u64>,
    /// The tracing tier is enabled alongside this floor.
    entry_traces: bool,
    /// Entry countdown restored on capacity eviction (not on an explicit engine flush).
    pub(super) entry_threshold: u16,
    /// `--deopt-stress` ([`Input::deopt`]).
    deopt: bool,
    /// `--baseline=always`: every code object is compiled, whatever its generic share.
    always: bool,
    /// [`Input::list_iterator`].
    list_iterator: usize,
    /// [`Input::heap`].
    heap: *const gc::Heap,
    /// [`Input::dict_type`].
    dict_type: usize,
    /// [`Input::list_type`].
    list_type: usize,
    /// [`Input::tuple_type`].
    tuple_type: usize,
    /// [`Input::numbers`].
    numbers: (usize, usize),
    /// [`Input::range_iterator`].
    range_iterator: usize,
    /// [`Input::tuple_iterator`].
    tuple_iterator: usize,
    /// [`Input::range`].
    range: usize,
    /// [`Input::generator`].
    generator: usize,
    /// [`Input::async_generator`].
    async_generator: usize,
    /// [`Input::str_iterators`].
    str_iterators: (usize, usize),
    /// `--jit-dump=trace`: a line per compiled code object, step counts at the flush.
    dump: bool,
    /// The `--jit-dump` bits of listings (`asm`, `bc`) for [`crate::listing::publish`].
    listings: u8,
    /// The step counters of [`Input::step_counts`].
    step_counts: Box<[Cell<u64>]>,
    /// Set by the last refusal that only the caller's tier caused (not remembered).
    retry: Cell<bool>,
    /// Set when the last compilation was refused by the compile-or-interpret rule (not for
    /// a size limit or a lack of memory).
    verdict: Cell<bool>,
}

impl Tier {
    /// The tier `vm`'s configuration asks for, if this host has a backend.
    pub fn new(vm: &VmThread) -> Option<Self> {
        if !vm.baseline_enabled() || !isa::SUPPORTED {
            return None;
        }
        let config = vm.config();
        Some(Self {
            parked: Cell::new(0),
            shared: Box::new(Shared {
                running: Cell::new(0),
                typeof_words: core::array::from_fn(|_| Cell::new(0)),
                js_in_words: [Cell::new(0), Cell::new(0)],
                card_cache: core::ptr::from_ref(vm.rt.heap())
                    .cast::<u8>()
                    .wrapping_add(gc::Heap::CARD_CACHE_OFFSET)
                    .cast(),
                trace_entries: Cell::new(0),
                flush_pending: Cell::new(false),
                stress: config.baseline_stress,
                quick: vm::jit_api::quick_run_table(),
                count_transitions: config.jit_dump & vm::state::JIT_DUMP_TRACE != 0,
                traces: config.jit,
                entries: Cell::new(0),
                exits: Cell::new(0),
            }),
            state: RefCell::new(State::default()),
            maxmcode: config.baseline_maxmcode,
            full: Cell::new(0),
            resumes: Cell::new(0),
            entry_traces: config.jit,
            entry_threshold: vm::hot::rearm(config, false),
            deopt: config.quicken == vm::state::Quicken::DeoptStress,
            always: config.baseline == vm::state::Baseline::Always,
            list_iterator: vm.rt.ty(BuiltinType::ListIterator).as_ptr().addr(),
            heap: core::ptr::from_ref(vm.rt.heap()),
            dict_type: vm.rt.ty(BuiltinType::Dict).as_ptr().addr(),
            list_type: vm.rt.ty(BuiltinType::List).as_ptr().addr(),
            tuple_type: vm.rt.ty(BuiltinType::Tuple).as_ptr().addr(),
            numbers: (
                vm.rt.ty(BuiltinType::Int).as_ptr().addr(),
                vm.rt.ty(BuiltinType::Float).as_ptr().addr(),
            ),
            range_iterator: vm.rt.ty(BuiltinType::RangeIterator).as_ptr().addr(),
            tuple_iterator: vm.rt.ty(BuiltinType::TupleIterator).as_ptr().addr(),
            range: vm.rt.ty(BuiltinType::Range).as_ptr().addr(),
            generator: vm.rt.ty(BuiltinType::Generator).as_ptr().addr(),
            async_generator: vm.rt.ty(BuiltinType::AsyncGenerator).as_ptr().addr(),
            str_iterators: (
                vm.rt.ty(BuiltinType::StrAsciiIterator).as_ptr().addr(),
                vm.rt.ty(BuiltinType::StrIterator).as_ptr().addr(),
            ),
            dump: config.jit_dump & vm::state::JIT_DUMP_TRACE != 0,
            listings: config.jit_dump & (vm::state::JIT_DUMP_ASM | vm::state::JIT_DUMP_BC),
            step_counts: (0..512).map(|_| Cell::new(0)).collect(),
            retry: Cell::new(false),
            verdict: Cell::new(false),
        })
    }

    /// Select a contiguous batch of cold bodies. Score recent slot claims, not lifetime
    /// counts, so a formerly hot startup function does not pin the area forever. The
    /// window also reclaims dead machine code from earlier recompilations.
    pub(super) fn cold_window(&self) -> Option<Range<usize>> {
        let wanted = self.full.replace(0);
        if wanted == 0 { return None; }
        let state = self.state.borrow();
        let area = state.area.as_ref()?;
        let mut low = area.base().addr() + area.size() - area.used();
        let goal = wanted.max(self.maxmcode / 8).next_multiple_of(CODE_ALIGN);
        let mut bodies: Vec<_> = state.records.values().map(|r| {
            let n = r.osr.borrow().iter().fold(r.slot.entries.get(), |n, slot| n.wrapping_add(slot.entries.get()));
            (r.start.addr() & !(CODE_ALIGN - 1), n.wrapping_sub(r.previous_entries.replace(n)))
        }).collect();
        bodies.sort_unstable_by_key(|&(at, _)| at);
        let mut best = None;
        let mut hits = 0_u64;
        for (at, entries) in bodies.into_iter().chain([(state.body_end, 0)]) {
            if at - low >= goal {
                if best.as_ref().is_none_or(|(old, _)| hits <= *old) { best = Some((hits, low..at)); }
                low = at;
                hits = 0;
            }
            hits = hits.saturating_add(entries);
        }
        best.map(|(_, range)| range)
    }

    /// Whether `code` is one of the records the selected window will retire.
    pub(super) fn in_window(&self, code: Gc<Code>, window: &Range<usize>) -> bool {
        self.state.borrow().records.get(&code.as_ptr().addr()).is_some_and(|r| window.contains(&r.start.addr()))
    }

    /// Whether `code` has machine code.
    pub fn is_compiled(&self, code: Gc<Code>) -> bool {
        self.state
            .borrow()
            .records
            .contains_key(&code.as_ptr().addr())
    }

    /// Whether `code`'s baseline record runs the loop at `header` as a native numeric region
    /// (always false off arm64, which compiles none).
    pub(super) fn has_js_region(&self, code: Gc<Code>, header: u32) -> bool {
        #[cfg(target_arch = "aarch64")]
        return self.state.borrow().records.get(&code.as_ptr().addr()).is_some_and(|record| {
            record
                .js_regions
                .binary_search_by_key(&header, |region| region.header)
                .is_ok_and(|at| !record.js_regions[at].retired.get())
        });
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = (code, header);
            false
        }
    }

    /// Retires the baseline numeric region at `header` of `code` so the tracing JIT can own
    /// the loop (and link outer-loop side traces around it). With `only_linear`, multi-block
    /// numeric CFGs are kept. Returns whether an active region was retired.
    pub(crate) fn retire_js_region(&self, code: Gc<Code>, header: u32, only_linear: bool) -> bool {
        #[cfg(target_arch = "aarch64")]
        {
            let state = self.state.borrow();
            let Some(record) = state.records.get(&code.as_ptr().addr()) else {
                return false;
            };
            let Ok(at) = record.js_regions.binary_search_by_key(&header, |region| region.header)
            else {
                return false;
            };
            let region = &record.js_regions[at];
            if region.retired.get() || (only_linear && region.branchy) {
                return false;
            }
            region.retired.set(true);
            true
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = (code, header, only_linear);
            false
        }
    }

    /// Whether `code` has a baseline record, without panicking on a busy tier.
    pub(crate) fn try_is_compiled(&self, code: Gc<Code>) -> Result<bool, BorrowError> {
        Ok(self.state.try_borrow()?.records.contains_key(&code.as_ptr().addr()))
    }

    /// The current thread has a baseline activation on its native stack.
    pub(crate) fn has_running_activation(&self) -> bool {
        self.shared.running.get() > self.parked.get()
    }

    /// Whether an introspection flush can retire and, when enabled, dump its records.
    pub(crate) fn can_flush(&self) -> bool {
        self.state.try_borrow_mut().is_ok_and(|state| {
            !self.dump || state.records.values().all(|record| record.osr.try_borrow().is_ok())
        })
    }

    /// Whether introspection can compile or restore a baseline slot for the code at `code`.
    pub(crate) fn can_repatch(&self, code: usize) -> bool {
        self.state.try_borrow_mut().is_ok_and(|state| {
            state.records.get(&code).is_none_or(|record| {
                record.osr.try_borrow_mut().is_ok()
                    && record.generic.try_borrow().is_ok()
                    && record.reentry.try_borrow().is_ok()
            })
        })
    }

    pub(super) fn take_entry_warmup(&self, code: Gc<Code>) -> bool {
        self.state.borrow().records.get(&code.as_ptr().addr())
            .is_some_and(|record| record.entry_warmup_pending.replace(false))
    }

    /// Compiles `code`, whose entry counter tripped in the frame at `base`, and returns its
    /// function-entry slot, or `None` when it cannot be compiled (too large, not run yet, no
    /// machine-code memory, a flush pending) or runs faster interpreted. A caller running
    /// interpreted pays [`TRANSITION_COST`] per call, which the templates must save too; a
    /// compiled caller pays it when `code` stays interpreted. `engine` answers the saved
    /// bytes of anchored instructions.
    ///
    /// # Safety
    /// `base` is the running thread's live frame of `code`.
    pub unsafe fn compile_entry(
        &self,
        engine: &dyn JitEngine,
        code: Gc<Code>,
        base: *mut Value,
    ) -> Option<*const EntrySlot> {
        // SAFETY: caller contract: the frame's header words exist.
        let (ret, info) = unsafe {
            (
                abi::FrameRet::from_value(base.offset(abi::RET_SLOT).read()),
                abi::FrameInfo::from_value(base.offset(abi::INFO_SLOT).read()),
            )
        };
        // A generator frame resumed from Rust (`next()`, `all`, `sum`) is entered by the
        // native resumer on every resume, whatever tier the frame below runs in.
        let native =
            ret.kind() == abi::FrameKind::Gen && info.flags() & vm::frame::INFO_NATIVE_RESUMER != 0;
        // SAFETY: caller contract; a caller frame's function keeps its code alive.
        let interpreted_caller = native
            || unsafe { vm::frame::caller_of(base) }.is_none_or(|(caller, _)| {
                // SAFETY: as above.
                unsafe { vm::code::running_code_at(kbase_of(caller)) }
                    .baseline()
                    .is_null()
            });
        let caller = if ret.kind() == abi::FrameKind::Entry {
            Caller::Native
        } else if interpreted_caller {
            Caller::Interpreted
        } else {
            Caller::Compiled
        };
        let slot = self.compile_for(engine, code, caller, false)?;
        // Code with a traced loop is entered by compiled callers through its record only:
        // the entry anchor would send its interpreted callers through the tier too (see
        // `compile_new`). The counter restarts, so the anchor follows once no trace is left.
        if !self.always && self.state.borrow().records.get(&code.as_ptr().addr()).is_some_and(|r| has_traced_loop(code, &r.loops)) {
            self.retry.set(true);
            return None;
        }
        Some(slot)
    }

    /// The entry counter value after a refused [`Self::compile_entry`]: [`RETRY_ENTRIES`] when
    /// only the caller's tier refused it, else the largest (the code rarely trips again).
    pub const fn refused_entries(&self) -> u16 {
        if self.retry.get() {
            RETRY_ENTRIES
        } else {
            u16::MAX
        }
    }

    /// Compiles prepared and materialised `code` for an interpreted caller, ignoring the
    /// cost verdict. Returns its slot so the caller can publish an entry anchor.
    pub(crate) fn compile_now(
        &self,
        engine: &dyn JitEngine,
        code: Gc<Code>,
    ) -> Option<*const EntrySlot> {
        self.compile_for(engine, code, Caller::Interpreted, true)
    }

    /// Compiles `code`, the body of a JS async function a trace runs inline, unless it is
    /// compiled or runs faster interpreted: its entry counter never trips while every call
    /// is on a trace, yet its continuation runs each time a job resumes its coroutine.
    pub(crate) fn compile_resumed(&self, engine: &dyn JitEngine, code: Gc<Code>) {
        if !self.is_compiled(code) {
            let _ = self.compile_for(engine, code, Caller::Interpreted, false);
        }
    }

    /// Entry, floor and OSR compilations, with a possible explicit cost override.
    fn compile_for(
        &self,
        engine: &dyn JitEngine,
        code: Gc<Code>,
        caller: Caller,
        forced: bool,
    ) -> Option<*const EntrySlot> {
        let key = code.as_ptr().addr();
        let always = self.always || forced;
        self.retry.set(false);
        self.verdict.set(false);
        if self.shared.flush_pending.get() {
            self.retry.set(true);
            return None;
        }
        {
            let mut state = self.state.borrow_mut();
            if let Caller::Loop(header) = caller
                && state.refused_loops.contains(&(key, header))
            {
                return None;
            }
            // Code compiled for one loop (or its entry) runs another loop only when that
            // loop's own instructions pay too (a module body compiled for its first
            // comprehension ran every later loop's `LOAD_NAME`/`STORE_NAME` as generic steps:
            // +10% on ints_struct with the JIT on, w60-linux).
            if let Caller::Loop(header) = caller
                && !always
                && let Some(record) = state.records.get(&key)
            {
                let (cost, saving) = if record.loops.is_empty() {
                    record.entry_verdict.get()
                } else {
                    record.loop_verdict(header as usize)
                };
                if cost >= saving {
                    state.refused_loops.insert((key, header));
                    self.verdict.set(true);
                    return None;
                }
            }
            if let Some(record) = state.records.get(&key) {
                // Compiled from a loop trip: an interpreted caller would pay a transition per
                // call, which the templates must also save.
                let (cost, saving) = record.entry_verdict.get();
                let debit = usize::from(caller == Caller::Interpreted) * TRANSITION_COST;
                if matches!(caller, Caller::Interpreted | Caller::Native)
                    && !always
                    && (cost + debit >= saving || has_traced_loop(code, &record.loops))
                {
                    self.retry.set(cost < saving + TRANSITION_COST);
                    return None;
                }
                return Some(&raw const *record.slot);
            }
            if state.failed || (!forced && state.refused.contains(&key)) {
                return None;
            }
        }
        if matches!(caller, Caller::Interpreted | Caller::Native) && !always {
            let mut state = self.state.borrow_mut();
            if let Some(count) = state.deferred.get_mut(&key) {
                *count = count.saturating_add(1);
                self.retry.set(*count < MAX_DEFERRALS);
                return None;
            }
        }
        let compiled = self.compile_new(engine, code, caller, always);
        if forced {
            return compiled;
        }
        if self.retry.get() {
            // Lack of free code space does not mean this caller is unprofitable.
            if self.verdict.get() { self.state.borrow_mut().deferred.entry(key).or_insert(0); }
        } else if compiled.is_none() {
            let mut state = self.state.borrow_mut();
            match caller {
                Caller::Loop(header) if self.verdict.get() => {
                    state.refused_loops.insert((key, header));
                }
                _ => {
                    state.refused.insert(key);
                }
            }
        }
        compiled
    }

    /// The template compiler's input for `code` (its canonical words `canon`) with the
    /// execution bytes `exec` and the miss counter at `misses`.
    fn input<'a>(
        &self,
        code: Gc<Code>,
        (canon, shape): (&'a [Ins], &'a Shape),
        exec: &'a [u8],
        misses: usize,
        (js_sites, new_plans): (*const js::Site, *const NewPlan),
    ) -> Input<'a> {
        Input {
            code,
            canon,
            kbase: code.kbase().addr(),
            words: code.at(0).addr(),
            js_sites,
            new_plans,
            exec,
            counters: vm::hot::COUNTERS,
            entry_traces: self.entry_traces,
            loop_traces: self.entry_traces,
            deopt: self.deopt
                && !code.jit_policy().contains(vm::code::JitPolicy::NO_DEOPT_STRESS),
            list_iterator: self.list_iterator,
            heap: self.heap,
            dict_type: self.dict_type,
            list_type: self.list_type,
            tuple_type: self.tuple_type,
            numbers: self.numbers,
            range_iterator: self.range_iterator,
            tuple_iterator: self.tuple_iterator,
            range: self.range,
            generator: self.generator,
            async_generator: self.async_generator,
            str_iterators: self.str_iterators,
            stress: self.shared.stress,
            misses,
            step_counts: self.dump.then(|| self.step_counts.as_ptr().addr()),
            profiled: vm::cpu_profile::active(),
            shape,
            #[cfg(target_arch = "aarch64")]
            retired_regions: &[],
        }
    }

    /// [`Self::compile_for`] for a code object without a record.
    fn compile_new(
        &self,
        engine: &dyn JitEngine,
        code: Gc<Code>,
        caller: Caller,
        always: bool,
    ) -> Option<*const EntrySlot> {
        if !code.is_materialised() || code.canon().len() > MAX_WORDS || code.canon().is_empty() {
            return None;
        }
        let runtime = self.runtime()?;
        let misses = Box::new(Cell::new(miss_start(code)));
        let exec = exec_bytes(engine, code);
        let js_sites: Box<[js::Site]> = if code.has_flags(compiler::CodeFlags::JS) {
            code.attr_sites().iter().map(js::Site::new).collect()
        } else { Box::default() };
        let slots = if js_sites.is_empty() { core::ptr::null() } else { js_sites.as_ptr() };
        let new_plans: Box<[NewPlan]> = code.call_sites().iter().map(|_| NewPlan::new()).collect();
        let plans = if new_plans.is_empty() { core::ptr::null() } else { new_plans.as_ptr() };
        let shape = Shape::of(code.canon());
        let input = self.input(code, (code.canon(), &shape), &exec, (&raw const *misses).addr(), (slots, plans));
        let mut assembled = isa::assemble(&input)?;
        let header = match caller {
            Caller::Loop(header) => Some(header as usize),
            Caller::Interpreted | Caller::Native | Caller::Compiled | Caller::Floor => None,
        };
        let Shape { loops, returns } = shape;
        let judge = |header| verdict_of(code, &assembled.map, &assembled.generic, &loops, header);
        let Verdict { cost, saving } = judge(header);
        let entry_verdict = match header {
            Some(_) => {
                let whole = judge(None);
                (whole.cost, whole.saving)
            }
            None => (cost, saving),
        };
        let (debit, credit) = match caller {
            Caller::Loop(_) | Caller::Native | Caller::Floor => (0, 0),
            Caller::Interpreted => (TRANSITION_COST, 0),
            Caller::Compiled => (0, TRANSITION_COST),
        };
        // Machine code has to save something: a tie stays interpreted. An interpreted caller
        // of code with a traced loop enters that trace through the interpreter's anchor at
        // the loop header directly; through compiled code it would pay a tier transition and
        // the trace entry from a back edge per call (json_encode's `quote`: +4.7% cycles on
        // w54-linux at equal instructions).
        let interpreted = caller != Caller::Floor
            && !always
            && (cost + debit >= saving + credit
                || (matches!(caller, Caller::Interpreted | Caller::Native) && has_traced_loop(code, &loops)));
        self.verdict.set(interpreted);
        // Refused only for its caller's tier: a compiled caller's entry trip compiles it.
        self.retry
            .set(interpreted && matches!(caller, Caller::Interpreted | Caller::Native) && cost < saving + TRANSITION_COST);
        let events = if interpreted {
            None
        } else {
            engine.as_any().downcast_ref::<crate::engine::Engine>()
                .map(|engine| &engine.events)
                .filter(|queue| queue.active())
        };
        if self.dump || events.is_some() {
            let generic = core::fmt::from_fn(|f| {
                for (index, (pc, op)) in assembled.generic.iter().enumerate() {
                    if index != 0 {
                        write!(f, " ")?;
                    }
                    write!(f, "{pc}:{op:?}")?;
                }
                Ok(())
            });
            let report = |text: core::fmt::Arguments<'_>| {
                if self.dump {
                    eprintln!("[baseline] {text}");
                }
                if let Some(queue) = events {
                    queue.push(text.to_string(), crate::introspect::events::Event::Baseline {
                        code,
                        words: code.canon().len(),
                        bytes: assembled.bytes.len(),
                        cost: cost + debit,
                        saving: saving + credit,
                        generic: assembled.generic.clone(),
                    });
                }
            };
            report(format_args!(
                "{} {}: {} words, {} bytes ({} hot), cost {cost}+{debit}, saving {saving}+{credit}, generic [{generic}]",
                if interpreted { "interpret" } else { "compile" },
                qualname(code),
                code.canon().len(),
                assembled.bytes.len(),
                assembled.hot,
            ));
        }
        if interpreted {
            return None;
        }
        let start = self.place(code, &mut assembled, &runtime)?;
        let (len, hot, pool) = (assembled.bytes.len(), assembled.hot, assembled.pool);
        // The anchor's entry: instruction 1, after `ENTER` (`claim` does `ENTER`'s work).
        let entry = *assembled.map.get(1).filter(|&&offset| offset != 0)?;
        let mcode = start.wrapping_add(entry as usize);
        let map_storage = assembled.map.into_boxed_slice();
        let shared = &raw const *self.shared;
        // SAFETY: the runtime's trampoline follows the `EnterFn` C ABI (its emitter's
        // contract) and lives in the area until the record is dropped with it.
        let enter = unsafe { core::mem::transmute::<*const u8, EnterFn>(runtime.trampoline) };
        // SAFETY: the direct stub takes the handler arguments in their `rust-preserve-none`
        // registers and leaves through the handler contract (its emitter's contract).
        let direct = unsafe { core::mem::transmute::<*const u8, abi::Handler>(runtime.direct) };
        let slot = Box::new(EntrySlot {
            pc: code.at(0),
            mcode,
            enter,
            extent: Cell::new(u32::try_from(code.framesize() + abi::FRAME_HEADER_SLOTS).ok()?),
            frames: Cell::new(0),
            untimed: Cell::new(u32::MAX),
            entry: true,
            trace: false,
            entries: Cell::new(0),
            // `running` is `Shared`'s first field: the stubs find the block through it.
            running: shared.cast::<Cell<u32>>(),
            flush_pending: &raw const self.shared.flush_pending,
            direct: Some(direct),
        });
        let record = Box::new(Record {
            start,
            entry: start.wrapping_add(map_storage[0] as usize),
            words: code.at(0),
            nbytes: size_of_val(code.canon()) as u64,
            map: map_storage.as_ptr(),
            map_storage,
            len,
            hot,
            pool,
            js_sites,
            new_plans,
            code,
            slot,
            osr: RefCell::new(Vec::new()),
            misses,
            recompiles: Cell::new(0),
            compiled_from: RefCell::new(exec),
            reentry: RefCell::new(reentry_points(code, &assembled.generic, &returns)),
            generic: RefCell::new(assembled.generic.into_boxed_slice()),
            entry_verdict: Cell::new(entry_verdict),
            #[cfg(target_arch = "aarch64")]
            js_region_counts: if self.dump && !assembled.js_regions.is_empty() {
                (0..code.canon().len()).map(|_| Default::default()).collect()
            } else { Box::default() },
            #[cfg(target_arch = "aarch64")]
            js_regions: assembled.js_regions,
            #[cfg(target_arch = "aarch64")]
            superseded_regions: Vec::new(),
            #[cfg(target_arch = "aarch64")]
            retired_regions: Vec::new(),
            loops: loops.into_boxed_slice(),
            entry_warmup_pending: Cell::new(caller == Caller::Floor),
            previous_entries: Cell::new(0),
            loop_verdicts: RefCell::new(Vec::new()),
        });
        code.set_baseline((&raw const *record).cast());
        let slot = &raw const *record.slot;
        self.state
            .borrow_mut()
            .records
            .insert(code.as_ptr().addr(), record);
        Some(slot)
    }

    /// The runtime stubs, emitting them into a fresh area first.
    fn runtime(&self) -> Option<Runtime> {
        let mut state = self.state.borrow_mut();
        if let Some(runtime) = state.runtime {
            return Some(runtime);
        }
        if state.area.is_none() {
            if let Ok(area) = McodeArea::new(self.maxmcode) {
                state.area = Some(area);
            } else {
                state.failed = true;
                return None;
            }
        }
        let (code, offsets) = isa::runtime(&raw const *self.shared)?;
        let area = state.area.as_mut()?;
        let base = write_code(area, &code)?;
        let runtime = offsets.at(base);
        if crate::perf::enabled() {
            let block = RuntimeBlock { stubs: runtime, start: base.addr(), len: code.len() };
            for (start, len, name) in block.regions() {
                // SAFETY: each region lies within the stubs just committed at `[base, base + len)`.
                let bytes = unsafe { core::slice::from_raw_parts(start as *const u8, len as usize) };
                crate::perf::code_loaded_bare(&format!("Trampoline: x2 {name}"), bytes);
            }
        }
        state.body_end = base.addr() & !(CODE_ALIGN - 1);
        state.runtime = Some(runtime);
        state.runtime_block = (base.addr(), code.len());
        Some(runtime)
    }

    /// Places `assembled` (compiled from `code`) in the area, links its runtime branches,
    /// publishes its listing ([`crate::listing::publish`]) and returns its start.
    fn place(&self, code: Gc<Code>, assembled: &mut Assembled, runtime: &Runtime) -> Option<*const u8> {
        let len = assembled.bytes.len();
        let link = |bytes: &mut [u8], start: usize| assembled.far.iter().all(|&(offset, far)| {
            isa::link(bytes, offset, start + offset, runtime.target(far).addr())
        });
        let start = {
            let mut state = self.state.borrow_mut();
            if state.reuse.len() >= len {
                let start = state.reuse.end - len;
                let area = state.area.as_mut()?;
                let ptr = area.base().with_addr(start);
                if !link(&mut assembled.bytes, start) { return None; }
                area.patch().ok()?.write(ptr.cast_mut(), &assembled.bytes).ok()?;
                state.reuse.end = start & !(CODE_ALIGN - 1);
                ptr
            } else {
                let area = state.area.as_mut()?;
                let mut reservation = match area.reserve_for(len) {
                    Ok(reservation) => reservation,
                    Err(crate::mcode::McodeError::Full) => {
                        if len <= self.maxmcode / 2 {
                            self.full.set(len);
                            self.retry.set(true);
                        }
                        return None;
                    }
                    Err(_) => return None,
                };
                let start = reservation.hi().addr().checked_sub(len)?;
                if !link(&mut assembled.bytes, start) { return None; }
                let buffer = reservation.buffer();
                let at = buffer.len().checked_sub(len)?;
                buffer[at..].copy_from_slice(&assembled.bytes);
                reservation.commit(at).ok()?
            }
        };
        if self.listings != 0 || crate::perf::enabled() {
            let listing =
                crate::listing::Listing::baseline(code, &assembled.map, runtime.symbols())
                    .with_data(assembled.pool);
            // SAFETY: the code was just committed at `[start, start + len)`; the area is not
            // flushed during this call.
            let bytes = unsafe { core::slice::from_raw_parts(start, len) };
            crate::listing::publish(&listing, bytes, self.listings);
        }
        Some(start)
    }

    /// Runs the function-entry anchor at `pc` (word 0 of a compiled code object) in the
    /// frame at `base` through the trampoline, as the engine's [`vm::jit_api::JitEngine::enter`]
    /// for an anchor of this tier; [`NOT_ENTERED`] when baseline code may not run now or the
    /// frame has no room.
    ///
    /// # Safety
    /// As [`vm::jit_api::JitEngine::enter`].
    pub unsafe fn enter(&self, th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64 {
        // SAFETY: caller contract: `th` is the running thread.
        let vm = unsafe { VmThread::from_thread_ref(th) };
        let slot = {
            let state = self.state.borrow();
            // SAFETY: an anchor's pc belongs to its code's execution copy, whose code the
            // frame at `base` runs (caller contract).
            let code = unsafe { vm::code::running_code_at(kbase_of(base)) };
            let Some(record) = state.records.get(&code.as_ptr().addr()) else {
                return NOT_ENTERED;
            };
            if record.slot.pc == pc {
                &raw const *record.slot
            } else {
                let osr = record.osr.borrow();
                match osr.iter().find(|slot| slot.pc == pc) {
                    Some(slot) => &raw const **slot,
                    None => return NOT_ENTERED,
                }
            }
        };
        if !vm.baseline_allowed || self.shared.flush_pending.get() {
            return NOT_ENTERED;
        }
        // SAFETY: the slot is the live record's (records are dropped only by a flush, which
        // does not run here).
        let slot = unsafe { &*slot };
        // SAFETY: caller contract: `th` is the running thread and `base` its frame.
        unsafe {
            let thread = &*th;
            if base.wrapping_add(slot.extent.get() as usize) > thread.stack_end {
                return NOT_ENTERED;
            }
            if slot.entry {
                let code = vm::code::running_code_at(kbase_of(base));
                vm::jit_api::enter_frame(th, code, base);
            }
            (*th).pc = pc;
            (*th).base = base;
        }
        slot.untimed.set(u32::MAX);
        slot.entries.set(slot.entries.get() + 1);
        // SAFETY: the trampoline runs the record's code from the slot's instruction (after
        // `ENTER` for the entry slot, whose work was done above); it returns an exit word
        // (`EXIT_CONTINUE` with the boundary published).
        let word = unsafe { (slot.enter)(th, base, slot.mcode, kbase_of(base)) };
        self.release_pending();
        word
    }

    /// Enter a bound callback or resume a trace exit using the current record:
    /// recompilation may have replaced its entry and PC map.
    /// # Safety
    /// The interpreter published the complete frame at `(*th).pc` and `(*th).base`.
    pub(super) unsafe fn resume(&self, th: *mut Thread, from: BaselineEntry) -> Option<u64> {
        let vm = unsafe { VmThread::from_thread_ref(th) };
        if !vm.baseline_allowed || self.shared.flush_pending.get() || self.shared.stress {
            cold_path();
            return None;
        }
        let (pc, base) = unsafe { ((*th).pc, (*th).base) };
        let kbase = unsafe { kbase_of(base) };
        let code = unsafe { vm::code::running_code_at(kbase) };
        let raw = code.baseline().cast::<Record>();
        let record = unsafe { raw.as_ref() }?;
        // A side recording, entry, stitch or installed loop anchor has priority.
        // In particular don't mask decline_once at a trace's own failing anchor.
        if vm::jit_api::is_anchor(unsafe { pc.read() }.op_byte()) { return None; }
        if base.wrapping_add(record.slot.extent.get() as usize) > vm.rt.th.stack_end { return None; }
        let target = match from {
            BaselineEntry::NativeCall => {
                debug_assert_eq!(pc, record.words);
                // Like a compiled caller, run ENTER itself: it clears fresh locals
                // and continues counting toward an entry trace. A trace immediately
                // after ENTER still gets first refusal via ordinary dispatch.
                if matches!(unsafe { pc.add(1).read() }.op_byte(), vm::jit_api::JLOOP | vm::jit_api::JSTITCH) {
                    return None;
                }
                record.slot.entries.set(record.slot.entries.get() + 1);
                record.entry
            }
            BaselineEntry::TraceExit => {
                let offset = code.offset_of(pc)? as usize;
                let at = *record.map_storage.get(offset)?;
                if at == 0 {
                    cold_path();
                    return None;
                }
                if self.dump {
                    cold_path();
                    self.resumes.set(self.resumes.get() + 1);
                }
                record.start.wrapping_add(at as usize)
            }
        };
        let enter = record.slot.enter;
        // The trampoline increments the area's running count before entering mcode;
        // don't hold a borrow of the record through reentry or capacity eviction.
        let word = unsafe { enter(th, base, target, kbase) };
        self.release_pending();
        Some(word)
    }

    /// Compiles `code`, which has a record, again from its current quickened state (its
    /// inline caches kept missing): the record, its slots and `kbase[-9]` stay where they
    /// are and point at the new machine code; running frames move to it at their next
    /// transfer. False when the limit is reached or the new code cannot be built. `engine`
    /// answers the saved bytes of anchored instructions.
    pub fn recompile(&self, engine: &dyn JitEngine, code: Gc<Code>) -> bool {
        let key = code.as_ptr().addr();
        let (misses, exec, slots) = {
            let state = self.state.borrow();
            let Some(record) = state.records.get(&key) else {
                return false;
            };
            if record.recompiles.get() >= MAX_RECOMPILES || self.shared.flush_pending.get() {
                return false;
            }
            record.misses.set(miss_start(code));
            // Only a site that quickened to another form since compilation gains from a new
            // compilation; despecialised sites (back to canonical) would lose their templates.
            let now = exec_bytes(engine, code);
            let gains =
                record
                    .compiled_from
                    .borrow()
                    .iter()
                    .zip(now.iter())
                    .any(|(&then, &now)| {
                        then != now && abi::Op::from_u8(now).is_some_and(|op| op != op.canonical())
                    });
            if !gains {
                return false;
            }
            record.recompiles.set(record.recompiles.get() + 1);
            record.compiled_from.borrow_mut().clone_from(&now);
            let slots = if record.js_sites.is_empty() { core::ptr::null() } else { record.js_sites.as_ptr() };
            let plans = if record.new_plans.is_empty() { core::ptr::null() } else { record.new_plans.as_ptr() };
            ((&raw const *record.misses).addr(), now, (slots, plans))
        };
        let Some(runtime) = self.runtime() else {
            return false;
        };
        let shape = Shape::of(code.canon());
        #[cfg(target_arch = "aarch64")]
        let retired = self.state.borrow().records.get(&key).map_or_else(Vec::new, |record| {
                let retired = record.js_regions.iter().filter(|region| region.retired.get());
                let mut headers: Vec<u32> = record.retired_regions.iter().copied()
                    .chain(retired.map(|region| region.header)).collect();
                headers.sort_unstable();
                headers.dedup();
                headers
            });
        #[cfg_attr(not(target_arch = "aarch64"), expect(unused_mut))]
        let mut input = self.input(code, (code.canon(), &shape), &exec, misses, slots);
        #[cfg(target_arch = "aarch64")]
        {
            input.retired_regions = &retired;
        }
        let Some(mut assembled) = isa::assemble(&input) else {
            return false;
        };
        let Some(start) = self.place(code, &mut assembled, &runtime) else {
            return false;
        };
        let mut state = self.state.borrow_mut();
        let Some(record) = state.records.get_mut(&key) else {
            return false;
        };
        let whole = verdict_of(code, &assembled.map, &assembled.generic, &record.loops, None);
        let map = assembled.map.into_boxed_slice();
        let entry = map.get(1).copied().unwrap_or(0);
        record.start = start;
        record.map = map.as_ptr();
        record.entry = start.wrapping_add(map[0] as usize);
        record.slot.mcode = start.wrapping_add(entry as usize);
        for slot in record.osr.get_mut() {
            let offset = (slot.pc.addr() - record.words.addr()) / size_of::<Ins>();
            slot.mcode = start.wrapping_add(map.get(offset).copied().unwrap_or(0) as usize);
        }
        record.map_storage = map;
        record.len = assembled.bytes.len();
        record.hot = assembled.hot;
        record.pool = assembled.pool;
        *record.reentry.get_mut() = reentry_points(code, &assembled.generic, &shape.returns);
        *record.generic.get_mut() = assembled.generic.into_boxed_slice();
        #[cfg(target_arch = "aarch64")]
        {
            // Profiling can change whether a recompile contains numeric regions.
            let old = core::mem::replace(&mut record.js_regions, assembled.js_regions);
            record.retired_regions = retired;
            if !old.is_empty() {
                record.superseded_regions.push(old);
            }
            if self.dump && !record.js_regions.is_empty() && record.js_region_counts.is_empty() {
                record.js_region_counts = (0..code.canon().len()).map(|_| Default::default()).collect();
            }
        }
        record.entry_verdict.set((whole.cost, whole.saving));
        record.loop_verdicts.get_mut().clear();
        true
    }

    /// Return and async-resume boundaries where the engine can publish slots.
    pub(super) fn reentry_points(&self, code: Gc<Code>) -> Vec<Reentry> {
        self.state
            .borrow()
            .records
            .get(&code.as_ptr().addr())
            .map_or_else(Vec::new, |record| record.reentry.borrow().to_vec())
    }

    /// PC-map entry for an already restored frame, including the next job in the
    /// persistent async driver. No ENTER, loop trip or compilation on resumption.
    pub(super) fn resume_slot(&self, code: Gc<Code>, offset: u32) -> Option<*const EntrySlot> {
        if crate::engine::anchorless(code, offset) { return None; }
        self.body_slot(code, offset)
    }

    /// The entry slot at word `offset` of `code` (a loop header, or a re-entry point after a
    /// call), compiling the code first as a loop trip asks (`engine` answers saved bytes);
    /// `None` when it cannot be compiled or no instruction starts there.
    pub fn osr_slot(
        &self,
        engine: &dyn JitEngine,
        code: Gc<Code>,
        offset: u32,
    ) -> Option<*const EntrySlot> {
        // YIELD, SEND and WIDE may have native PC-map entries for transfers,
        // but neither a loop trip nor a call return can patch an anchor on them.
        // Decline before rescoring the whole function, so the loop counter parks.
        if crate::engine::anchorless(code, offset) || (!self.always && yields_at_once(code, offset as usize)) {
            return None;
        }
        let c = self.compile_for(engine, code, Caller::Loop(offset), false);
        c?;
        let b = self.body_slot(code, offset);
        b
    }

    /// Compile a hot floor without replacing a trace entry. Word one is reached only
    /// after ENTER performed its normal stack checks, clears and counter trip.
    pub(super) fn floor_slot(&self, engine: &dyn JitEngine, code: Gc<Code>) -> Option<*const EntrySlot> {
        self.compile_for(engine, code, Caller::Floor, false)?;
        self.body_slot(code, 1)
    }

    fn body_slot(&self, code: Gc<Code>, offset: u32) -> Option<*const EntrySlot> {
        let state = self.state.borrow();
        let record = state.records.get(&code.as_ptr().addr())?;
        let pc = code.at(offset);
        if let Some(slot) = record.osr.borrow().iter().find(|slot| slot.pc == pc) {
            return Some(&raw const **slot);
        }
        if offset as usize >= code.canon().len() {
            return None;
        }
        // SAFETY: `map` has one entry per execution-copy word, and `offset` is one.
        let at = unsafe { *record.map.add(offset as usize) };
        if at == 0 {
            return None;
        }
        let entry = &record.slot;
        let slot = Box::new(EntrySlot {
            pc,
            mcode: record.start.wrapping_add(at as usize),
            enter: entry.enter,
            extent: Cell::new(entry.extent.get()),
            frames: Cell::new(0),
            untimed: Cell::new(u32::MAX),
            entry: false,
            trace: false,
            entries: Cell::new(0),
            running: entry.running,
            flush_pending: entry.flush_pending,
            direct: entry.direct,
        });
        let pointer = &raw const *slot;
        record.osr.borrow_mut().push(slot);
        Some(pointer)
    }

    /// Drops `code`'s record after the engine has unpatched its baseline anchors. Running
    /// machine code keeps the record's data alive until the area is reclaimed.
    pub(crate) fn drop_record(&self, code: Gc<Code>) -> Result<(), core::cell::BorrowMutError> {
        let mut state = self.state.try_borrow_mut()?;
        let Some(record) = state.records.remove(&code.as_ptr().addr()) else {
            return Ok(());
        };
        code.set_baseline(core::ptr::null());
        if code.jit_slot(code.at(0)) == &raw const *record.slot {
            code.set_jit_entry(core::ptr::null());
        }
        if self.shared.running.get() != 0 {
            state.retired.push(record);
        } else {
            state.retired.clear();
        }
        Ok(())
    }

    /// Unlink records after their anchors were removed. A full reset drops the area;
    /// capacity pressure keeps the runtime and records outside `window` intact.
    pub(super) fn retire(&self, window: Option<Range<usize>>) {
        self.full.set(0);
        if self.dump { self.dump_steps(); }
        {
            let mut state = self.state.borrow_mut();
            let State { records, retired, .. } = &mut *state;
            for (_, record) in records.extract_if(|_, r| window.as_ref().is_none_or(|w| w.contains(&r.start.addr()))) {
                record.code.set_baseline(core::ptr::null());
                if record.code.jit_slot(record.code.at(0)) == &raw const *record.slot {
                    record.code.set_jit_entry(core::ptr::null());
                }
                retired.push(record);
            }
            if window.is_none() {
                state.refused.clear();
                state.deferred.clear();
                state.refused_loops.clear();
            }
            state.reuse = window.unwrap_or_default();
        }
        self.shared.flush_pending.set(true);
        self.release_pending();
    }

    /// Prints the step counts (`--jit-dump=trace`): the opcodes most often run as generic
    /// steps or template misses.
    fn dump_steps(&self) {
        let mut rows: Vec<(u64, u64, u8)> = (0..=u8::MAX)
            .map(|byte| {
                let index = usize::from(byte);
                (
                    self.step_counts[index].get(),
                    self.step_counts[256 + index].get(),
                    byte,
                )
            })
            .filter(|&(generic, miss, _)| generic + miss > 0)
            .collect();
        eprintln!(
            "[baseline] transitions: {} entries from the interpreter, {} exits",
            self.shared.entries.get(),
            self.shared.exits.get()
        );
        let state = self.state.borrow();
        eprintln!("[baseline] trace transfers: {} entries, {} PC-map resumes", self.shared.trace_entries.get(), self.resumes.get());
        #[cfg(target_arch = "aarch64")]
        {
            let mut total = 0;
            for record in state.records.values() {
                for (pc, counts) in record.js_region_counts.iter().enumerate() {
                    if counts.iter().any(|n| n.get() != 0) {
                        let [entered, policy, scalar, view, trace, guard, poll, extent, length, method] = counts.each_ref().map(Cell::get);
                        total += entered;
                        eprintln!("[baseline] JS region {} pc {pc}: entered {entered}, rejected policy {policy} scalar {scalar} view {view} trace {trace} length {length} method {method}, checked {extent}, guard {guard}, poll {poll}", qualname(record.code));
                    }
                }
            }
            if total != 0 { eprintln!("[baseline] JS numeric region entries: {total}"); }
        }
        let instructions: usize = state.records.values()
            .map(|record| record.map_storage.iter().filter(|&&offset| offset != 0).count())
            .sum();
        eprintln!(
            "[baseline] area: {} functions, {instructions} bytecode instructions, {} installed bytes (including superseded code)",
            state.records.len(), state.area.as_ref().map_or(0, McodeArea::used)
        );
        let mut entered: Vec<(u64, u64, String)> = state.records
            .values()
            .map(|record| {
                let calls = record.slot.entries.get();
                let resumed: u64 = record
                    .osr
                    .borrow()
                    .iter()
                    .map(|slot| slot.entries.get())
                    .sum();
                (calls, resumed, qualname(record.code))
            })
            .filter(|&(calls, resumed, _)| calls + resumed > 0)
            .collect();
        entered.sort_unstable_by_key(|&(calls, resumed, _)| core::cmp::Reverse(calls + resumed));
        for (calls, resumed, name) in entered.into_iter().take(20) {
            eprintln!(
                "[baseline] entered {name}: {calls} calls, {resumed} at loop headers or after calls"
            );
        }
        rows.sort_unstable_by_key(|&(generic, miss, _)| core::cmp::Reverse(generic + miss));
        for (generic, miss, byte) in rows.into_iter().take(40) {
            let name =
                abi::Op::from_u8(byte).map_or_else(|| format!("{byte:#x}"), |op| format!("{op:?}"));
            eprintln!("[baseline] steps {name}: {generic} generic, {miss} template misses");
        }
    }

    /// Frees the area's code once a pending flush finds no activation running.
    pub fn release_pending(&self) {
        if self.shared.flush_pending.get() && self.shared.running.get() == 0 {
            self.free_code();
        }
    }

    /// Empties the area and drops the retired records (no activation runs).
    fn free_code(&self) {
        let mut state = self.state.borrow_mut();
        state.retired.clear();
        if state.reuse.is_empty() {
            state.runtime = None;
            if let Some(area) = state.area.as_mut() { area.flush(); }
        }
        self.shared.flush_pending.set(false);
    }

    /// Adds this attachment's baseline activations to the parked total.
    pub fn park_thread(&self, local: &vm::jit_api::JitLocal) {
        debug_assert_eq!(local.parked_baseline.get(), 0);
        let running = self.shared.running.get();
        let mine = running - self.parked.get();
        if mine != 0 {
            local.parked_baseline.set(mine);
            self.parked.set(running);
        }
    }

    /// Makes this attachment's baseline activations active again.
    pub fn resume_thread(&self, local: &vm::jit_api::JitLocal) {
        let count = local.parked_baseline.take();
        if count != 0 {
            self.parked.set(self.parked.get() - count);
        }
    }

    /// Drops only the baseline activations that belonged to vanished threads.
    pub fn after_fork_child(&self, local: &vm::jit_api::JitLocal) {
        debug_assert_eq!(local.parked_baseline.get(), 0);
        self.shared
            .running
            .set(self.shared.running.get() - self.parked.take());
    }

    /// Copies one installed record so a report can allocate guest objects after the borrow ends.
    pub(crate) fn inspect_code(&self, code: Gc<Code>) -> Result<Option<Inspection>, BorrowError> {
        let state = self.state.try_borrow()?;
        let Some(record) = state.records.get(&code.as_ptr().addr()) else {
            return Ok(None);
        };
        let generic = record.generic.try_borrow()?;
        let reentry = record.reentry.try_borrow()?;
        // SAFETY: the tier's area owns these committed bytes while its state is borrowed.
        let bytes = unsafe { core::slice::from_raw_parts(record.start, record.len) };
        Ok(Some(Inspection {
            address: record.start.addr(),
            bytes: Box::from(bytes),
            map: record.map_storage.to_vec(),
            hot: record.hot,
            pool: record.pool,
            generic: generic.iter().map(|&(word, op)| (word, op.name())).collect(),
            misses: record.misses.get().wrapping_sub(miss_start(record.code)) as usize,
            recompiles: usize::from(record.recompiles.get()),
            reentry: reentry.iter().map(|point| point.offset()).collect(),
        }))
    }

    /// Visits every record, the installed ones (`false`) and those a flush retired while
    /// activations ran (`true`), and returns the runtime stubs' block if the area has one:
    /// what a crash report reads (`crate::crash`). `None` without visiting while the state is
    /// mutably borrowed.
    pub fn inspect(
        &self,
        mut visit: impl FnMut(&Record, bool),
    ) -> Option<Option<RuntimeBlock>> {
        let state = self.state.try_borrow().ok()?;
        for record in state.records.values() {
            visit(record, false);
        }
        for record in &state.retired {
            visit(record, true);
        }
        let (start, len) = state.runtime_block;
        Some(state.runtime.map(|stubs| RuntimeBlock { stubs, start, len }))
    }

    /// Drops the refusals and deferrals of the code objects at the addresses `dead` accepts
    /// (dead ones: a new code object allocated there must not inherit them). False when the
    /// tier's state is in use. Records root their code, which is never dead.
    pub(crate) fn forget_codes(&self, dead: impl Fn(usize) -> bool) -> bool {
        let Ok(mut state) = self.state.try_borrow_mut() else {
            return false;
        };
        state.refused.retain(|&code| !dead(code));
        state.deferred.retain(|&code, _| !dead(code));
        state.refused_loops.retain(|&(code, _)| !dead(code));
        true
    }

    /// Reports the compiled code objects as collector roots (their records point into them).
    pub fn report_roots(&self, roots: &mut Roots<'_>) {
        let Ok(state) = self.state.try_borrow() else {
            return;
        };
        for record in state.records.values().chain(&state.retired) {
            roots.object(record.code.as_ptr());
        }
    }
}

/// The qualified name of `code`, for the dumps.
fn qualname(code: Gc<Code>) -> String {
    Gc::<objects::string::Str>::downcast(code.qualname())
        .map_or_else(|| "?".to_owned(), |name| name.to_string())
}

/// What machine code would cost and save against the interpreter, in machine instructions
/// per pass over the counted instructions (design §17 "Refusal rule").
struct Verdict {
    /// The generic runs' extra cost.
    cost: usize,
    /// The templates' saving.
    saving: usize,
}

/// The cost of the compiled map and generic steps. For a loop trip at the word
/// `header` only the instructions inside the loops around it count (all of them when none is
/// found; other loops may not have run yet, so their sites are not quickened). A `RERAISE`
/// counts as no generic step: it runs only while an exception propagates (the restore code
/// of every inlined comprehension ends with one).
fn verdict_of(
    code: Gc<Code>,
    map: &[u32],
    steps: &[(usize, Op)],
    ranges: &[core::ops::RangeInclusive<usize>],
    header: Option<usize>,
) -> Verdict {
    let around = header.filter(|h| ranges.iter().any(|r| r.contains(h)));
    // Per word: whether it counts. A word inside a loop whose header carries a trace anchor
    // (`JLOOP`) never does; else every word counts for the whole code (no header, or no
    // loops), and for a header only the words of the loops around it.
    let canon = code.canon();
    let words = map.len().max(canon.len());
    let mut counts = vec![header.is_none() || ranges.is_empty(); words];
    // SAFETY: every range starts at a canonical backedge target of this code.
    let is_traced = |range: &core::ops::RangeInclusive<usize>| {
        unsafe { code.at(*range.start() as u32).read() }.op_byte() == vm::jit_api::JLOOP
    };
    let clipped = |range: &core::ops::RangeInclusive<usize>| {
        let end = (*range.end()).min(words.saturating_sub(1));
        (*range.start() <= end).then(|| *range.start()..=end)
    };
    for range in ranges {
        if let Some(words) = clipped(range)
            && !is_traced(range)
            && around.is_none_or(|h| range.contains(&h))
        {
            counts[words].fill(true);
        }
    }
    // The traced loops' words never count, whichever loops contain them.
    for range in ranges {
        if let Some(words) = clipped(range)
            && is_traced(range)
        {
            counts[words].fill(false);
        }
    }
    let counted = |pc: usize| counts[pc];
    let mut instructions = (0..map.len()).filter(|&pc| map[pc] != 0 && counted(pc)).count();
    let (mut generic, mut runs, mut previous_end) = (0, 0, None);
    // Steps are emitted in bytecode order. Only the preceding generic instruction
    // can fall through to this one, even when that predecessor was excluded above.
    for &(pc, op) in steps {
        if counted(pc) {
            if op == Op::RERAISE { instructions -= 1; } else {
                generic += 1;
                runs += usize::from(previous_end != Some(pc));
            }
        }
        previous_end = instruction_len(canon, pc).map(|len| pc + len);
    }
    Verdict {
        cost: runs * RUN_COST + (generic - runs) * RUN_STEP_COST,
        saving: (instructions - generic) * TEMPLATE_GAIN,
    }
}

/// The instructions [`yields_at_once`] looks ahead.
const YIELD_HORIZON: usize = 8;

/// Whether an entry at word `offset` of `code` would leave again at once: the code is a
/// coroutine's or an async generator's, and the straight-line path from `offset` reaches
/// a `YIELD` that requires the generic step (no [`plan::yield_plan`]) within
/// [`YIELD_HORIZON`] instructions (the header of a loop around an `await`, or the return
/// point of a call just before one). Entering there costs two transitions for a few
/// instructions, so such loop headers and re-entry points get no anchor and stay interpreted
/// (ADR 0196).
fn yields_at_once(code: Gc<Code>, offset: usize) -> bool {
    if !code.is_resumable() || code.has_flags(compiler::CodeFlags::GENERATOR) {
        return false;
    }
    let canon = code.canon();
    let js = code.has_flags(compiler::CodeFlags::JS);
    let mut pc = offset;
    for _ in 0..YIELD_HORIZON {
        let Some(len) = instruction_len(canon, pc) else {
            return false;
        };
        let core = canon[pc + canon[pc].prefix_words()].op();
        match core {
            Some(Op::YIELD) => return plan::yield_plan(code, pc, len).is_none()
                && plan::job_yield_plan(code, pc, len).is_none(),
            // A JS `await`: the promise's step suspends at the `YIELD` after the `SEND`.
            Some(Op::SEND) => return js,
            None
            | Some(
                Op::JMP
                | Op::BR_TRUE
                | Op::BR_FALSE
                | Op::BR_CMP_VV
                | Op::BR_CMP_VK
                | Op::ITER_NEXT
                | Op::JS_BR_TRUTHY
                | Op::JS_BR_CMP
                | Op::RETURN
                | Op::RETURN_NONE,
            ) => return false,
            Some(_) => pc += len,
        }
    }
    false
}

/// Why control can arrive at a compiled instruction from the interpreter.
#[derive(Clone, Copy, Debug)]
pub(super) enum Reentry {
    Return(u32),
    Resume(u32),
}

impl Reentry {
    pub(super) const fn offset(self) -> u32 {
        match self {
            Self::Return(pc) | Self::Resume(pc) => pc,
        }
    }
}

/// Returns with templates, and the actual saved PCs of JS suspensions. `returns` marks the
/// words right after calls ([`Shape::returns`]).
fn reentry_points(code: Gc<Code>, generic: &[(usize, Op)], returns: &[bool]) -> Box<[Reentry]> {
    let generic = |pc: usize| generic.iter().any(|&(at, _)| at == pc);
    if !(code.is_resumable() && code.has_flags(compiler::CodeFlags::JS)) {
        return (0..returns.len())
            .filter(|&pc| returns[pc] && !generic(pc))
            .map(|pc| Reentry::Return(pc as u32))
            .collect();
    }
    let canon = code.canon();
    let mut points = Vec::new();
    let mut pc = 0;
    while let Some(&word) = canon.get(pc) {
        let Some(len) = instruction_len(canon, pc) else { break };
        let core = canon[pc + word.prefix_words()];
        pc += len;
        if pc >= canon.len() { break; }
        if core.op() == Some(Op::YIELD) {
            points.push(Reentry::Resume(pc as u32));
            // The raw-item job has already unpacked the iterator result and skips
            // the single-word JMP after this particular suspension.
            if matches!(core.c() as u32, compiler::opflags::YIELD_JS_AWAIT_CALL_ITEM | compiler::opflags::YIELD_JS_AWAIT_NEXT_ITEM)
                && canon[pc].op() == Some(Op::JMP) && pc + 1 < canon.len()
            {
                points.push(Reentry::Resume((pc + 1) as u32));
            }
        } else if returns[pc] && !generic(pc) {
            points.push(Reentry::Return(pc as u32));
        }
    }
    points.into_boxed_slice()
}

/// One decode of a code object's canonical words: what the compiler, the refusal rule and
/// the re-entry points need of its control flow.
#[derive(Debug)]
pub struct Shape {
    /// The word ranges of its loops: from each backward jump's target to the jump.
    pub loops: Vec<core::ops::RangeInclusive<usize>>,
    /// Per word: whether an instruction starts there right after a call instruction (`CALL`,
    /// `CALL_KW`, `CALL_METHOD`, `CALL_EX`, also behind a `WIDE` prefix), where a callee's
    /// return continues.
    pub returns: Vec<bool>,
}

impl Shape {
    /// The shape of `canon`.
    pub fn of(canon: &[Ins]) -> Self {
        /// What a word's opcode byte tells: the words of an unprefixed instruction (0: not
        /// one) and its [`Role`].
        const ROLES: [(u8, Role); 256] = {
            let mut roles = [(0, Role::Other); 256];
            let mut index = 0;
            while index < Op::ALL.len() {
                let op = Op::ALL[index];
                let role = match op {
                    Op::JMP | Op::BR_TRUE | Op::BR_FALSE => Role::Jump,
                    Op::BR_CMP_VV | Op::BR_CMP_VK | Op::ITER_NEXT | Op::JS_BR_TRUTHY
                    | Op::JS_BR_CMP => Role::Branch,
                    Op::CALL | Op::CALL_KW | Op::CALL_METHOD | Op::CALL_EX => Role::Call,
                    _ => Role::Other,
                };
                roles[op as usize] = (op.words() as u8, role);
                index += 1;
            }
            roles
        };
        let mut loops = Vec::new();
        let mut returns = vec![false; canon.len()];
        let mut pc = 0;
        while pc < canon.len() {
            let first = canon[pc];
            let (len, role) = match ROLES[usize::from(first.op_byte())] {
                (words, role) if first.prefix_words() == 0 && words != 0 => (usize::from(words), role),
                _ => {
                    let Some(len) = instruction_len(canon, pc) else {
                        break;
                    };
                    let core = canon[pc + first.prefix_words()].op_byte();
                    (len, ROLES[usize::from(core)].1.prefixed())
                }
            };
            let displacement = match role {
                Role::Jump => Some(first.sd()),
                Role::Branch => canon.get(pc + 1).map(|word| word.x_displacement()),
                Role::Call => {
                    if pc + len < canon.len() {
                        returns[pc + len] = true;
                    }
                    None
                }
                Role::Other => None,
            };
            if let Some(target) =
                displacement.and_then(|displacement| (pc + len).checked_add_signed(displacement))
                && target <= pc
            {
                loops.push(target..=pc);
            }
            pc += len;
        }
        Self { loops, returns }
    }
}

/// How [`Shape::of`] reads an instruction.
#[derive(Clone, Copy)]
enum Role {
    /// A jump by its signed D field.
    Jump,
    /// A branch by its X word's displacement.
    Branch,
    /// A call, after which a callee's return continues.
    Call,
    Other,
}

impl Role {
    /// The role of a `WIDE`-prefixed instruction with this core: only a call keeps it (a
    /// prefixed jump's displacement is not its prefix's D field or second word).
    const fn prefixed(self) -> Self {
        match self {
            Self::Call => Self::Call,
            _ => Self::Other,
        }
    }
}

/// The word ranges of `canon`'s loops: from each backward jump's target to the jump.
pub(crate) fn loop_ranges(canon: &[Ins]) -> Vec<core::ops::RangeInclusive<usize>> {
    let mut ranges = Vec::new();
    let mut pc = 0;
    while pc < canon.len() {
        let Some(len) = instruction_len(canon, pc) else {
            break;
        };
        let displacement = match canon[pc].op() {
            Some(abi::Op::JMP | abi::Op::BR_TRUE | abi::Op::BR_FALSE) => Some(canon[pc].sd()),
            Some(
                abi::Op::BR_CMP_VV
                | abi::Op::BR_CMP_VK
                | abi::Op::ITER_NEXT
                | abi::Op::JS_BR_TRUTHY
                | abi::Op::JS_BR_CMP,
            ) => canon.get(pc + 1).map(|word| word.x_displacement()),
            _ => None,
        };
        if let Some(target) =
            displacement.and_then(|displacement| (pc + len).checked_add_signed(displacement))
            && target <= pc
        {
            ranges.push(target..=pc);
        }
        pc += len;
    }
    ranges
}

/// Whether any previously decoded backedge header has a live trace anchor.
fn has_traced_loop(code: Gc<Code>, ranges: &[core::ops::RangeInclusive<usize>]) -> bool {
    ranges.iter().any(|range| {
        let pc = *range.start() as u32;
        // SAFETY: the loop header is in this code's live execution copy.
        unsafe { code.at(pc).read() }.op_byte() == vm::jit_api::JLOOP
    })
}

/// The opcode bytes of `code`'s execution copy, word by word, with the saved byte `engine`
/// keeps in place of each anchor byte (the instruction the anchor runs).
fn exec_bytes(engine: &dyn JitEngine, code: Gc<Code>) -> Box<[u8]> {
    (0..code.canon().len())
        .map(|pc| {
            let at = code.at(pc as u32);
            // SAFETY: `pc` is inside the execution copy, which lives as long as the code;
            // each word is read by value.
            let byte = unsafe { at.read() }.op_byte();
            if JIT_OPCODES.contains(&byte) {
                engine.saved_byte(at).unwrap_or(byte)
            } else {
                byte
            }
        })
        .collect()
}

/// Writes `code` at the top of `area`'s free space and returns its first byte.
fn write_code(area: &mut McodeArea, code: &[u8]) -> Option<*const u8> {
    let mut reservation = area.reserve_for(code.len()).ok()?;
    let buffer = reservation.buffer();
    let at = buffer.len().checked_sub(code.len())?;
    buffer[at..].copy_from_slice(code);
    reservation.commit(at).ok()
}

/// An inline cache of the running code kept missing ([`RECOMPILE_MISSES`]).
///
/// Compiles the
/// code again from its quickened state and continues at the instruction `pc` of the frame at
/// `base` through the transfer (the new code runs it).
///
/// # Safety
/// As [`step`]; nothing of the instruction at `pc` has run.
pub unsafe extern "C" fn recompile(
    _shared: *const Shared,
    th: *mut Thread,
    pc: *const Ins,
    base: *mut Value,
    _unused: *const Ins,
) -> u64 {
    // SAFETY: caller contract.
    unsafe {
        let vm = VmThread::from_thread_ref(th);
        let code = vm::code::running_code_at(kbase_of(base));
        if let Some(engine) = crate::Engine::of(vm)
            && let Some(tier) = engine.baseline()
            && tier.recompile(engine, code)
        {
            engine.baseline_reentry(tier, code);
        }
        (*th).pc = pc;
        (*th).base = base;
        STEP_TRANSFER
    }
}

/// The safepoint of a completed backward jump whose hot counter tripped or found a poll
/// pending.
///
/// Publishes the jump at `latch` in the frame at `base`, services both
/// (`vm::hot::service`, as the interpreter's `poll_then_next`) and reports whether baseline
/// code continues at `target` ([`STEP_NEXT`]); a raise leaves with `EXIT_RAISE` at the latch.
///
/// # Safety
/// As [`step`]; the jump to `target` has completed.
pub unsafe extern "C" fn service(
    _shared: *const Shared,
    th: *mut Thread,
    latch: *const Ins,
    base: *mut Value,
    target: *const Ins,
) -> u64 {
    // SAFETY: caller contract.
    unsafe {
        (*th).pc = latch;
        (*th).base = base;
        if Value::from_bits(vm::hot::service(th, target)).is_err() {
            VmThread::from_thread_ref(th)
                .jit_local
                .baseline_word
                .set(vm::jit_api::EXIT_RAISE);
            return STEP_LEAVE;
        }
        (*th).pc = target;
        (*th).base = base;
        if VmThread::from_thread_ref(th).baseline_allowed {
            STEP_NEXT
        } else {
            STEP_TRANSFER
        }
    }
}

/// Runs the trace at a loop header or function entry from the frame at `base`
/// (its fast entry, else the engine) and reports where control
/// went: [`STEP_NEXT`] when it declined (baseline code runs the header), a transfer to the
/// boundary the trace left at, or a driver word.
///
/// # Safety
/// As [`step`]; the frame's slots hold the state at `header`, `kbase` belongs to the
/// frame, and `loaded` is its live entry slot if the caller already looked it up, else null.
pub unsafe extern "C" fn enter_trace(
    shared: *const Shared,
    th: *mut Thread,
    header: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    loaded: *const EntrySlot,
) -> u64 {
    // SAFETY: caller contract. No safepoint separates the slot load from its claim.
    unsafe {
        let code = vm::code::running_code_at(kbase);
        let slot = if loaded.is_null() { code.jit_slot(header) } else { loaded };
        let word = if let Some(slot) = slot.as_ref()
            && slot.try_claim(th, header, base, code)
        {
            vm::jit_api::run_claimed(th, slot, base, kbase)
        } else {
            cold_path();
            // A successful claim publishes the boundary itself.
            (*th).pc = header;
            (*th).base = base;
            match vm::jit_api::engine(th) {
                Some(engine) => engine.enter(th, header, base),
                None => NOT_ENTERED,
            }
        };
        if word != NOT_ENTERED && (*shared).count_transitions {
            cold_path();
            (*shared).trace_entries.set((*shared).trace_entries.get() + 1);
        }
        match word {
            NOT_ENTERED => STEP_NEXT,
            vm::jit_api::EXIT_CONTINUE if (*th).pc == header && (*th).base == base => {
                if VmThread::from_thread_ref(th).baseline_allowed { STEP_NEXT } else { STEP_INTERPRET }
            }
            vm::jit_api::EXIT_CONTINUE => STEP_TRANSFER,
            vm::jit_api::RESTART => {
                (*th).pc = header;
                (*th).base = base;
                STEP_INTERPRET
            }
            word => {
                VmThread::from_thread_ref(th)
                    .jit_local
                    .baseline_word
                    .set(word);
                STEP_LEAVE
            }
        }
    }
}

/// The signature of [`enter_trace`] for the emitted call sites.
type TraceFn = unsafe extern "C" fn(
    *const Shared,
    *mut Thread,
    *const Ins,
    *mut Value,
    *const Value,
    *const EntrySlot,
) -> u64;

/// The CPU sampler's request found pending at a frame change of baseline code (`--cpu-prof`):
/// takes the sample at `pc` in the frame at `base`, charging that frame's caller when it was
/// just `entered` (`ENTER`, nothing ran in it yet), else the frame itself. Nothing is
/// published; baseline code goes on after the call.
///
/// # Safety
/// As [`step`]; the instruction at `pc` has not started.
pub unsafe extern "C" fn sample(
    _shared: *const Shared,
    th: *mut Thread,
    pc: *const Ins,
    base: *mut Value,
    entered: u64,
) {
    let charge = if entered != 0 { Charge::Caller } else { Charge::Running };
    // SAFETY: caller contract.
    unsafe { vm::cpu_profile::sample_requested(th, base, pc, charge) };
}

/// The signature of [`sample`], which the runtime stub of [`Far::Sample`] jumps to.
pub type SampleFn = unsafe extern "C" fn(*const Shared, *mut Thread, *const Ins, *mut Value, u64);

/// The generic step: runs the instruction at `pc` of the frame at `base` in the interpreter.
///
/// That is `x2_jit_step`; it reports where control went ([`STEP_NEXT`] when it fell through to
/// `next` in the same frame and baseline code may go on).
///
/// # Safety
/// Called only by baseline machine code: `shared` is the tier's, `th` the running thread,
/// `base` its frame (its slots at the boundary `pc`).
pub unsafe extern "C" fn step(
    shared: *const Shared,
    th: *mut Thread,
    pc: *const Ins,
    base: *mut Value,
    next: *const Ins,
) -> u64 {
    // SAFETY: caller contract.
    unsafe {
        let word = x2_jit_step(th, pc, base);
        let vm = VmThread::from_thread_ref(th);
        if word != STEP_EXIT {
            vm.jit_local.baseline_word.set(word);
            return STEP_LEAVE;
        }
        if (*shared).stress && stress_coin(vm) {
            return STEP_INTERPRET;
        }
        if (*th).pc == next && (*th).base == base && vm.baseline_allowed {
            STEP_NEXT
        } else {
            STEP_TRANSFER
        }
    }
}

/// `item in container` for the membership templates, without Python or allocation.
///
/// 1 or 0
/// when `container` is an exact `dict`, `set` or `frozenset` and `item` a key those settle
/// (`dict::lookup_fast`, `set::lookup_fast`, as the interpreter's `BR_CMP` handlers), else 2
/// (the generic step decides).
///
/// # Safety
/// `th` is the running thread.
pub unsafe extern "C" fn membership(th: *mut Thread, item: Value, container: Value) -> u64 {
    // SAFETY: caller contract; the probes neither allocate nor run Python.
    let rt = unsafe { objects::Rt::from_thread_ref(th) };
    // The first probe settles most lookups (the interpreter's fast variant), the full probe
    // sequence the rest (its generic variant).
    let found = match Gc::<objects::dict::Dict>::exact(container) {
        Some(map) => objects::dict::probe_first(rt, map, item)
            .or_else(|| objects::dict::lookup_fast(rt, map, item))
            .map(|found| found.is_some()),
        None => objects::set::probe_first(rt, container, item)
            .or_else(|| objects::set::lookup_fast(rt, container, item)),
    };
    found.map_or(2, u64::from)
}

/// The opcode byte an anchor at `at` saved, or `u64::MAX` without one.
///
/// The engine keeps it while the anchor's byte is in the execution copy. It serves the execution-byte guard of the call templates: a call site
/// that is also a re-entry point carries an anchor byte, and its saved byte tells whether the
/// site still runs the plan its template was compiled from. `u64::MAX` without one.
///
/// # Safety
/// `th` is the running thread; `at` is a word of a live code's execution copy.
pub unsafe extern "C" fn anchored_byte(th: *mut Thread, at: *const Ins) -> u64 {
    // SAFETY: caller contract.
    unsafe { vm::jit_api::engine(th) }
        .and_then(|engine| engine.saved_byte(at))
        .map_or(u64::MAX, u64::from)
}

/// Reads the constant key's current value without hashing; a miss trains the site in the VM.
///
/// # Safety
/// `site` is the verified constant-key instruction's record in the running code.
unsafe extern "C" fn dict_slot_get(
    _th: *mut Thread,
    site: *const vm::code::ItemCache,
    object: Value,
) -> u64 {
    let Some(map) = Gc::<objects::dict::Dict>::exact(object) else {
        return MISS;
    };
    // SAFETY: the guarded index is a live entry in this exact dictionary.
    unsafe { (*site).dict_index(map).map_or(MISS, |i| objects::dict::value_at(map, i).to_bits()) }
}

/// Writes the constant key's live entry with its GC barrier, or declines without mutation.
///
/// # Safety
/// As in `dict_slot_get`; `th` is the running thread and all operands are rooted.
unsafe extern "C" fn dict_slot_set(
    th: *mut Thread,
    site: *const vm::code::ItemCache,
    object: Value,
    value: Value,
) -> u64 {
    let Some(map) = Gc::<objects::dict::Dict>::exact(object) else {
        return MISS;
    };
    // SAFETY: the site's shape or keys version pins the entry and excludes watched dicts.
    unsafe {
        let Some(index) = (*site).dict_index(map) else { return MISS };
        objects::dict::set_value_at(objects::Rt::from_thread_ref(th), map, index, value);
    }
    Value::NONE.to_bits()
}

/// `container[key]` for the dict item templates, without Python or allocation.
///
/// The value when `container` is an exact dict or a dict subclass instance with dict's
/// `__getitem__` and `key` hashes and compares without Python and is present
/// (`dict::probe_first`, then `dict::lookup_fast`, as `GET_ITEM_DICT`), else `MISSING` (the
/// generic step decides: another container, a Python key, `__missing__`, `KeyError`).
///
/// # Safety
/// `th` is the running thread.
pub unsafe extern "C" fn dict_item(th: *mut Thread, container: Value, key: Value) -> u64 {
    // SAFETY: caller contract; the probes neither allocate nor run Python.
    let rt = unsafe { objects::Rt::from_thread_ref(th) };
    Gc::<objects::dict::Dict>::exact(container)
        .or_else(|| objects::dict::base_slot(rt, container, objects::Slot::GetItem))
        .and_then(|map| {
            objects::dict::probe_first(rt, map, key)
                .or_else(|| objects::dict::lookup_fast(rt, map, key))
                .flatten()
        })
        .unwrap_or(Value::MISSING)
        .to_bits()
}

/// `container[key] = value` for the `SET_ITEM_DICT` template (`dict::set_fast`).
///
/// As the interpreter's handler: `None` once stored, `MISSING` when `container` is neither an
/// exact dict nor a dict subclass instance with dict's `__setitem__`, or the key needs Python
/// (nothing changed), `ERR` when the store raised.
///
/// # Safety
/// `th` is the running thread with the instruction published; the values are rooted by the
/// frame.
pub unsafe extern "C" fn dict_store(
    th: *mut Thread,
    container: Value,
    key: Value,
    value: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { objects::Rt::from_thread(th) };
    let Some(map) = Gc::<objects::dict::Dict>::exact(container)
        .or_else(|| objects::dict::base_slot(rt, container, objects::Slot::SetItem))
    else {
        cold_path();
        return Value::MISSING.to_bits();
    };
    objects::dict::set_fast(rt, map, key, value)
        .map_or(Value::MISSING.to_bits(), objects::unit_to_abi)
}

/// `del container[key]` for the `DEL_ITEM` template (`dict::remove_fast`, one probe).
///
/// `None` once deleted, `MISSING` when `container` is no exact dict, the key needs Python or
/// is absent (nothing changed: the generic step raises `KeyError`).
///
/// # Safety
/// `th` is the running thread with the instruction published; the values are rooted by the
/// frame.
pub unsafe extern "C" fn dict_remove(th: *mut Thread, container: Value, key: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { objects::Rt::from_thread(th) };
    let Some(map) = Gc::<objects::dict::Dict>::exact(container) else {
        return Value::MISSING.to_bits();
    };
    match objects::dict::remove_fast(rt, map, key) {
        Some(true) => Value::NONE.to_bits(),
        _ => Value::MISSING.to_bits(),
    }
}

/// `list.append(item)` on the exact list `list` that has to grow, for the `LIST_APPEND` and
/// `list.append` templates (`list::append`); `ERR` when it raised.
///
/// # Safety
/// `th` is the running thread with the instruction published; `list` is an exact list; both
/// values are rooted by the frame.
pub unsafe extern "C" fn list_append(th: *mut Thread, list: Value, item: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { objects::Rt::from_thread(th) };
    let list = Gc::<objects::list::List>::exact(list).expect("the template checked an exact list");
    objects::unit_to_abi(objects::list::append(rt, list, item))
}

/// `iter(value)` for the `GET_ITER` template on an exact list, tuple, str or dict or a
/// `range` (`container::iter`, as the interpreter's generic path for builtin iterables);
/// `ERR` when it raised.
///
/// # Safety
/// `th` is the running thread with the instruction published; `value` is rooted by the frame.
pub unsafe extern "C" fn get_iter(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { objects::Rt::from_thread(th) };
    objects::to_abi(objects::container::iter(rt, value))
}

/// A non-raising leaf declined with no visible effect. Re-execute the original opcode.
const MISS: u64 = Value::ERR.to_bits();

/// The ISA has no floating remainder with Python's sign and signed-zero rules. The exact
/// number guards already converted any immediate integer, which fits in a double exactly.
extern "C" fn float_divmod<const REMAINDER: bool>(a: f64, b: f64) -> u64 {
    if b == 0.0 {
        return MISS;
    }
    let (q, r) = objects::float::divmod(a, b);
    Value::from_f64(if REMAINDER { r } else { q }).to_bits()
}

/// A generic heap object's comparison with `None` can use identity only when its
/// current rich-comparison slots decline. In particular, inherited `__ne__`
/// must still consult an overridden `__eq__`. This leaf does not run Python.
unsafe extern "C" fn declines_none(th: *mut Thread, object: Value, ne: u32) -> u64 {
    use objects::compare::{RichOp, identity_equality};
    // SAFETY: called from the running thread, without a safepoint.
    let rt = unsafe { Rt::from_thread_ref(th) };
    let op = if ne != 0 { RichOp::Ne } else { RichOp::Eq };
    u64::from(identity_equality(rt, object, Value::NONE, op).is_some())
}

/// Rare rich comparisons that do not run Python or collect. In particular, never coerce
/// a large int to double, and never reduce a subclass's rich result to bool. Result 2 is
/// a clean miss that leaves the original frame untouched.
extern "C" fn compare_scalar(a: Value, b: Value, id: u32) -> u64 {
    use objects::compare::RichOp;
    let Some(op) = abi::CmpOp::from_u8(id as u8).and_then(RichOp::from_cmp) else { return 2 };
    if objects::number::is_exact_number(a) && objects::number::is_exact_number(b) {
        return u64::from(objects::numeric::compare(a, b, op));
    }
    if let (Some(x), Some(y)) = (Gc::<objects::string::Str>::exact(a), Gc::<objects::string::Str>::exact(b)) {
        return u64::from(match op {
            RichOp::Eq => objects::string::eq(x, y),
            RichOp::Ne => !objects::string::eq(x, y),
            _ => op.holds(objects::string::compare(x, y)),
        });
    }
    2
}

/// The literal allocation leaf. It either produces a complete object without a safepoint or
/// declines, without publishing or consuming anything the normal constructor still needs.
unsafe extern "C" fn try_build_shape(
    th: *mut Thread,
    template: Value,
    items: *const Value,
    count: usize,
) -> u64 {
    let Some(template) = Gc::<dict::FrozenDict>::downcast(template) else {
        return MISS;
    };
    // SAFETY: The verified register window is readable, and this grant cannot run GC.
    let (rt, values) = unsafe { (Rt::from_thread(th), core::slice::from_raw_parts(items, count)) };
    dict::try_from_literal_template(rt, template, values).map_or(MISS, Value::to_bits)
}

/// The allocating path. TH has the instruction and frame published, so its constants and
/// register window remain rooted if the collector or a frame observer runs.
unsafe extern "C" fn build_shape(
    th: *mut Thread,
    template: Value,
    items: *const Value,
    count: usize,
) -> u64 {
    // SAFETY: Caller published TH and passes a verified stable register window.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: The rooted frame window is readable for count values through allocation.
    to_abi(unsafe { dict::from_literal_descriptor_window(rt, template, items, count) })
}

/// Allocates a nonempty tuple or inline list without refilling the grant.
///
/// # Safety
/// `th` is the live thread, and `items` points to `count` readable frame slots.
unsafe fn try_build_sequence(th: *mut Thread, items: *const Value, count: usize, tuple: bool) -> Option<Value> {
    let (size, payload) = plan::sequence_layout(tuple, count)?;
    let (kind, builtin) = if tuple {
        (abi::ObjKind::Tuple, BuiltinType::Tuple)
    } else {
        (abi::ObjKind::List, BuiltinType::List)
    };
    // SAFETY: caller contract; the grant cannot collect, re-enter, or raise.
    let rt = unsafe { Rt::from_thread(th) };
    let ty = rt.ty(builtin);
    let header = rt.heap_mut().try_alloc_granted(kind, ty.as_ptr().cast(), size)?;
    let object = header.as_ptr().cast::<u8>();
    // SAFETY: the freshly granted object has room for the planned fields and values.
    // It is young (no write barrier), and the verified source window is distinct.
    unsafe {
        let body = object.add(abi::GcHeader::SIZE).cast::<u64>();
        for (index, (word, relative)) in payload.words().enumerate() {
            let at = body.add(index);
            if relative {
                at.cast::<*mut Value>().write(object.add(word as usize).cast());
            } else {
                at.write(word);
            }
        }
        objects::layout::copy_values(items, object.add(payload.items_offset()).cast(), count);
    }
    Some(Value::heap(kind.exact_value_kind(), header.as_ptr()))
}

/// Tries to build an inline list from the active frame's window, returning `MISS` on a grant miss.
unsafe extern "C" fn try_build_list(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: the template passes the verified window without publishing.
    unsafe { try_build_sequence(th, items, count, false) }.map_or(MISS, Value::to_bits)
}

/// Tries to build a nonempty tuple from the active frame's window, returning `MISS` on a grant miss.
unsafe extern "C" fn try_build_tuple(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: the template passes the verified window without publishing.
    unsafe { try_build_sequence(th, items, count, true) }.map_or(MISS, Value::to_bits)
}

/// `BUILD_LIST` for its template: a new list of the `count` values at `items`
/// (`list::from_slice`, as the handler's `build_list`); `ERR` when it raised.
///
/// # Safety
/// `th` is the running thread with the instruction published; `items` is a register window
/// of the published frame.
pub unsafe extern "C" fn build_list(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract; stack slots never move.
    let (rt, items) = unsafe {
        (
            objects::Rt::from_thread(th),
            core::slice::from_raw_parts(items, count),
        )
    };
    objects::to_abi(objects::list::from_slice(rt, items))
}

/// `BUILD_TUPLE` for its template, as [`build_list`] (`tuple::from_slice`).
///
/// # Safety
/// As [`build_list`].
pub unsafe extern "C" fn build_tuple(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract; stack slots never move.
    let (rt, items) = unsafe {
        (
            objects::Rt::from_thread(th),
            core::slice::from_raw_parts(items, count),
        )
    };
    objects::to_abi(objects::tuple::from_slice(rt, items))
}

/// MAKE_CELL's noncollecting path. A failed grant leaves the source register untouched.
/// # Safety
/// `th` is live and `value` is rooted in the current frame or is UNBOUND.
pub unsafe extern "C" fn try_cell(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: live thread; the grant cannot collect, re-enter, or raise.
    let rt = unsafe { objects::Rt::from_thread(th) };
    let ty = rt.ty(objects::BuiltinType::Cell);
    let Some(header) = rt.heap_mut().try_alloc_granted(
        abi::ObjKind::Cell, ty.as_ptr().cast(), size_of::<vm::cell::ClosureCell>(),
    ) else { return MISS };
    // SAFETY: a successful grant is a fresh, zeroed cell of exactly this size and type.
    let cell = unsafe { Gc::<vm::cell::ClosureCell>::from_header(header) };
    vm::cell::set(rt, cell, value);
    cell.value(rt).to_bits()
}

/// `MAKE_FUNCTION` for its template, as the handler's `make_function` (`ops::calls`).
///
/// It makes a function of `code` with the running frame's globals and builtins, its defaults,
/// keyword defaults, annotations and type parameters, then its closure cells, from the
/// published frame's window that `spec` describes; `ERR` when an allocation raised.
///
/// # Safety
/// `th` is the running thread with the instruction published; `code` and `spec` are the
/// instruction's verified constants.
pub unsafe extern "C" fn make_function(th: *mut Thread, code: Value, spec: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    if vm::environment::is_env_spec(spec) {
        // SAFETY: caller contract: the published frame is the instruction's.
        return unsafe { vm::environment::make_function_published(th, code, spec) };
    }
    let code = Gc::<Code>::downcast(code).expect("MAKE_FUNCTION code constant");
    let spec = vm::code::window_spec(spec);
    // SAFETY: the published frame has a function and the window is inside its slots.
    let parent = unsafe {
        vm::function::frame_function(vm::frame::header(vm.rt.thread().base, abi::FUNC_SLOT))
    };
    let (globals, builtins) = (parent.globals(), parent.builtins());
    // Without optional inputs, the granted object first (`vm::function::try_new`): no
    // rooting, docstring or watcher work.
    let granted = if spec.inputs.is_empty() { vm::function::try_new(vm, code, globals, builtins) } else { None };
    let function = match granted {
        Some(function) => function,
        None => match vm::function::new(vm, code, globals, builtins) {
            Ok(function) => function,
            Err(_) => return Value::ERR.to_bits(),
        },
    };
    let mut offset = spec.base as usize;
    for (flag, field) in [
        (
            compiler::FunctionInputs::DEFAULTS,
            vm::function::FunctionField::Defaults,
        ),
        (
            compiler::FunctionInputs::KWDEFAULTS,
            vm::function::FunctionField::KwDefaults,
        ),
        (
            compiler::FunctionInputs::ANNOTATE,
            vm::function::FunctionField::Annotate,
        ),
        (
            compiler::FunctionInputs::TYPE_PARAMS,
            vm::function::FunctionField::TypeParams,
        ),
    ] {
        if spec.inputs.contains(flag) {
            // SAFETY: each present flag consumes one verified input slot of the frame.
            let value = unsafe { vm.rt.thread().base.add(offset).read() };
            if vm::function::init_input(&mut vm.rt, function, field, value).is_err() {
                return Value::ERR.to_bits();
            }
            offset += 1;
        }
    }
    if spec.cells != 0 {
        // SAFETY: the rest of the window holds the closure cells; the published frame roots
        // them and the tuple copies them before returning.
        let cells = unsafe {
            core::slice::from_raw_parts(vm.rt.thread().base.add(offset), spec.cells as usize)
        };
        let Ok(closure) = objects::tuple::from_slice(&mut vm.rt, cells) else {
            return Value::ERR.to_bits();
        };
        vm::function::init_field(&vm.rt, function, vm::function::FunctionField::Closure, closure);
    }
    function.value(&vm.rt).to_bits()
}

/// `EXC_MATCH` for its template: whether `exception` matches the class or flat tuple
/// `target` (`exc::exception_matches`, as the handler's `match_slow`), `TRUE`/`FALSE`, or
/// `ERR` when the target is invalid.
///
/// # Safety
/// `th` is the running thread with the instruction published; the values are rooted by the
/// frame.
pub unsafe extern "C" fn exc_match(th: *mut Thread, exception: Value, target: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    if let Ok(found) = vm::exc::exception_matches(vm, exception, target) {
        Value::from_bool(found).to_bits()
    } else {
        cold_path();
        Value::ERR.to_bits()
    }
}

/// [`iter_native`]: the iterator is exhausted (the loop falls through).
pub const ITER_EXHAUSTED: u64 = 0;
/// [`iter_native`]: the item is in the item register (the loop jumps to its body).
pub const ITER_ITEM: u64 = 1;
/// [`iter_native`]: the row is in the `UNPACK`'s targets (the loop continues after it).
pub const ITER_ROW: u64 = 2;
/// [`iter_native`]: no native next body; nothing happened (the generic step decides).
pub const ITER_MISS: u64 = 3;

/// The largest row [`iter_native`] writes into an `UNPACK`'s targets (the interpreter's
/// `FUSED_ROW`).
pub const FUSED_ROW: usize = 8;

/// The leaf steps of `ITER_NEXT_NATIVE` over a dict iterator, as the interpreter's handler
/// takes them before anything else.
///
/// A forward key or value iterator's next item to `*item`
/// (`dict::next_leaf`), or with `row` (two `UNPACK` targets, the item register dead after
/// them) a forward item iterator's next row there when it owns an exact dict.
/// [`ITER_ITEM`], [`ITER_ROW`], [`ITER_EXHAUSTED`], or [`ITER_MISS`] when
/// [`iter_native`] must decide (nothing changed). No allocation, no Python, nothing published.
///
/// # Safety
/// `iterator` is a dict iterator rooted by the frame; `item` is a register of the running
/// frame and `row` null or two registers of it.
pub unsafe extern "C" fn dict_leaf(
    _th: *mut Thread,
    iterator: Value,
    item: *mut Value,
    row: *mut Value,
) -> u64 {
    let Some(it) = Gc::<objects::dict::DictIter>::downcast(iterator) else {
        cold_path();
        return ITER_MISS;
    };
    if let Some(step) = objects::dict::next_leaf(it) {
        let Some(value) = step else {
            return ITER_EXHAUSTED;
        };
        // SAFETY: caller contract; stack slots need no barrier.
        unsafe { item.write(value) };
        return ITER_ITEM;
    }
    if row.is_null() {
        return ITER_MISS;
    }
    // SAFETY: the caller supplied two verified UNPACK registers.
    match unsafe { iter_rows::next_dict_items_into(it, row) } {
        Some(true) => ITER_ROW,
        Some(false) => ITER_EXHAUSTED,
        None => {
            cold_path();
            ITER_MISS
        }
    }
}

/// `ITER_NEXT_NATIVE` for its template, as the interpreter's handler runs it.
///
/// A forward dict key or value iterator steps without a call (`dict::next_leaf`); any other
/// iterator without a native next body is an [`ITER_MISS`]. With `row` (the `UNPACK` the
/// loop body starts with, `count` targets, the item register dead after it), a type with a
/// row writer writes the row there ([`ITER_ROW`]): short `enumerate`/`zip` rows through the leaf
/// step and others through the row writer. Otherwise the item goes to `*item` ([`ITER_ITEM`]).
/// Exhaustion (a `StopIteration` a source raised included) is [`ITER_EXHAUSTED`]; `ERR` when
/// the step raised (no register written).
///
/// # Safety
/// `th` is the running thread with the instruction published; `iterator` is rooted by the
/// frame; `item` is a register of the published frame and `row` null or `count <=`
/// [`FUSED_ROW`] registers of it.
pub unsafe extern "C" fn iter_native(
    th: *mut Thread,
    iterator: Value,
    item: *mut Value,
    row: *mut Value,
    count: usize,
) -> u64 {
    let dict_iterator = Gc::<objects::dict::DictIter>::downcast(iterator);
    if let Some(it) = dict_iterator
        && let Some(step) = objects::dict::next_leaf(it)
    {
        let Some(value) = step else {
            return ITER_EXHAUSTED;
        };
        // SAFETY: caller contract; stack slots need no barrier.
        unsafe { item.write(value) };
        return ITER_ITEM;
    }
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let rt = &vm.rt;
    let into = match objects::family_of(iterator) {
        None => return ITER_MISS,
        Some(abi::ObjKind::DictIter) => rt.type_of(iterator).iternext_into.get(),
        Some(abi::ObjKind::SeqIter | abi::ObjKind::RangeIter | abi::ObjKind::SetIter) => None,
        Some(_) => {
            let ty = rt.type_of(iterator);
            if ty.iternext.get().is_none() && ty.iternext_fast.get().is_none() {
                cold_path();
                return ITER_MISS;
            }
            ty.iternext_into.get()
        }
    };
    if into.is_some()
        && dict_iterator.is_none()
        && let Some(step) = iter_rows::next(vm, iterator)
    {
        let Some(values) = step else {
            return ITER_EXHAUSTED;
        };
        // SAFETY: caller contract; an accepted width requires only `count` registers.
        if !row.is_null() && unsafe { values.write_to(row, count) } {
            return ITER_ROW;
        }
        return if let Ok(value) = values.into_tuple(&mut vm.rt) {
            // SAFETY: caller contract; stack slots need no barrier.
            unsafe { item.write(value) };
            ITER_ITEM
        } else {
            cold_path();
            Value::ERR.to_bits()
        };
    }
    let rt = &mut vm.rt;
    if !row.is_null()
        && count <= FUSED_ROW
        && let Some(into) = into
        && let Some(result) = abi::rooted(rt, count, |rt, cells| match into(rt, iterator, cells) {
            None => None,
            Some(Ok(true)) => {
                // SAFETY: caller contract: `count` registers; stack slots need no barrier.
                unsafe { core::ptr::copy_nonoverlapping(cells.as_ptr(), row, count) };
                Some(ITER_ROW)
            }
            Some(Ok(false)) => Some(ITER_EXHAUSTED),
            Some(Err(_)) if rt.catch(objects::Exc::StopIteration) => Some(ITER_EXHAUSTED),
            Some(Err(_)) => Some(Value::ERR.to_bits()),
        })
    {
        return result;
    }
    match objects::container::next(rt, iterator) {
        Ok(Some(value)) => {
            // SAFETY: caller contract; stack slots need no barrier.
            unsafe { item.write(value) };
            ITER_ITEM
        }
        Ok(None) => ITER_EXHAUSTED,
        Err(_) => {
            cold_path();
            Value::ERR.to_bits()
        }
    }
}

/// The inline allocation of a class call's new instance, per call site.
///
/// An `Instance` without trailing fields or `__del__`, as `instance::new` makes it through
/// `Rt::alloc_uninit`, filled by [`allocate_instance_planned`] for the live class it
/// allocated for. Its template allocates
/// from `cursor` while the called class's version is `version` (versions are never reused,
/// so a match proves the same class and its layout; `u32::MAX` never matches).
#[repr(C)]
#[derive(Debug)]
pub struct NewPlan {
    /// The class version the plan was made for.
    pub version: Cell<u32>,
    /// The size class's cursor (`gc::Cursor`).
    pub cursor: Cell<usize>,
    /// The size class's slot bytes.
    pub bytes: Cell<usize>,
    /// The two header words of a fresh instance.
    pub header: [Cell<u64>; 2],
}

impl NewPlan {
    /// Byte offset of [`Self::version`], for templates.
    pub const VERSION_OFFSET: usize = core::mem::offset_of!(Self, version);
    /// Byte offset of [`Self::cursor`], for templates.
    pub const CURSOR_OFFSET: usize = core::mem::offset_of!(Self, cursor);
    /// Byte offset of [`Self::bytes`], for templates.
    pub const BYTES_OFFSET: usize = core::mem::offset_of!(Self, bytes);
    /// Byte offset of [`Self::header`], for templates.
    pub const HEADER_OFFSET: usize = core::mem::offset_of!(Self, header);

    /// An empty plan, which no class matches.
    const fn new() -> Self {
        Self {
            version: Cell::new(u32::MAX),
            cursor: Cell::new(0),
            bytes: Cell::new(0),
            header: [Cell::new(0), Cell::new(0)],
        }
    }
}

/// [`allocate_instance`], then the call site's [`NewPlan`] `plan` for `class`.
///
/// The plan is filled when the class's instances allocate as the plan does: an `Instance`
/// without trailing fields or `__del__`, not abstract, whose `object.__new__` accepts
/// `nargs` arguments, with a decided inline capacity.
///
/// # Safety
/// As [`allocate_instance`]; `plan` is the call site's plan in the running code's record.
pub unsafe extern "C" fn allocate_instance_planned(
    th: *mut Thread,
    class: Value,
    args: *const Value,
    nargs: usize,
    plan: *const NewPlan,
) -> u64 {
    // SAFETY: caller contract.
    let result = unsafe { allocate_instance(th, class, args, nargs) };
    if result == Value::ERR.to_bits() {
        cold_path();
        return result;
    }
    // SAFETY: caller contract.
    let (rt, plan) = unsafe { (objects::Rt::from_thread(th), &*plan) };
    let class = Gc::<objects::Type>::downcast(class).expect("the template checked a class plan");
    let object = rt.ty(objects::BuiltinType::Object);
    let accepts = nargs == 0
        || (class.slot(objects::Slot::New) == object.slot(objects::Slot::New)
            && class.slot(objects::Slot::Init) != object.slot(objects::Slot::Init));
    let version = class.version.get();
    if !accepts
        || version == 0
        || version == u32::MAX
        || class.layout().kind != Some(abi::ObjKind::Instance)
        || class.has_flags(objects::TypeFlags::HAS_FINALIZER)
        || class.has_flags(objects::TypeFlags::ABSTRACT)
    {
        return result;
    }
    let Some(layout) = objects::instance::fresh_layout(class).filter(|layout| layout.fields == 0) else {
        return result;
    };
    let Some(size_class) = gc::SizeClass::for_size(layout.size) else {
        return result;
    };
    let mut header = gc::Heap::header_words(class.as_ptr().cast(), abi::ObjKind::Instance, size_class.layout());
    header[1] |= u64::from(layout.aux(0)) << (8 * (abi::GcHeader::AUX_OFFSET - 8));
    plan.cursor.set(rt.heap().cursor_addr(size_class, abi::ObjKind::Instance).addr());
    plan.bytes.set(size_class.bytes());
    plan.header[0].set(header[0]);
    plan.header[1].set(header[1]);
    plan.version.set(version);
    result
}

/// A new instance of `class` for the class-call template; `ERR` when it raised.
///
/// `typeops::allocate_instance` runs `object.__new__` and uses the runtime's size-class
/// bump allocator, just as `call::class_from_frame` does. The template runs `__init__`
/// in a `CONT_INIT` frame with the `nargs` arguments at `args`.
///
/// # Safety
/// `th` is the running thread with the instruction published; `class` is a live class with
/// such a plan; `args` points at `nargs` values rooted by the frame.
pub unsafe extern "C" fn allocate_instance(
    th: *mut Thread,
    class: Value,
    args: *const Value,
    nargs: usize,
) -> u64 {
    // SAFETY: caller contract.
    let (rt, args) = unsafe {
        (
            objects::Rt::from_thread(th),
            core::slice::from_raw_parts(args, nargs),
        )
    };
    let class = Gc::<objects::Type>::downcast(class).expect("the template checked a class plan");
    objects::to_abi(objects::typeops::allocate_instance(
        rt,
        class,
        args,
        Value::NONE,
    ))
}
