//! The baseline tier: a per-function template compiler (docs/design/baseline-tier.md, ADR
//! 0083).
//!
//! A compiled code object keeps the interpreter's frames exactly: every instruction's result
//! is in its slot when the next instruction starts, so control moves between machine code and
//! the interpreter at any instruction boundary with a jump. Each instruction is an inline
//! template or a *generic step*, a call of the interpreter's one-instruction entry
//! (`vm::jit_api::x2_jit_step`) followed by a check that control fell through.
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

use core::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use abi::{Ins, Thread, Value};
use gc::Roots;
use objects::{BuiltinType, Gc};
use vm::VmThread;
use vm::code::Code;
use vm::frame::kbase_of;
use vm::jit_api::{EnterFn, EntrySlot, NOT_ENTERED, STEP_EXIT, x2_jit_step};

use crate::mcode::McodeArea;

#[cfg(target_arch = "aarch64")]
mod arm64;
#[cfg(target_arch = "aarch64")]
use arm64 as isa;
#[cfg(target_arch = "x86_64")]
mod x64;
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
/// instructions, at kernel level (the call and the register reload, measured 12 on a micro
/// loop, plus what the run handlers lose against the threaded ones in branch prediction and
/// code layout: x2-w17 runs 31 more per generic instruction on dict_churn, about 45 on
/// deltablue, where most runs are one instruction long).
pub const RUN_COST: usize = 30;

/// Machine instructions each further instruction of a generic run costs more than in the
/// interpreter, at kernel level (as [`RUN_COST`]; 0 on a micro loop of ten-instruction runs).
pub const RUN_STEP_COST: usize = 10;

/// Machine instructions an interpreted caller pays to call a compiled function and get its
/// return back (the entry anchor's claim and activation frame, the return's transfer and
/// `exit_continue`), more than an interpreted call.
pub const TRANSITION_COST: usize = 60;

/// Machine instructions a template saves over the interpreter's handler, about.
pub const TEMPLATE_GAIN: usize = 6;

/// Inline-cache misses after which a code object is compiled again from its current
/// quickened state (design §7.4).
pub const RECOMPILE_MISSES: u32 = 1024;

/// Recompilations of one code object before its misses stay generic steps.
pub const MAX_RECOMPILES: u8 = 3;

/// One in this many generic steps leaves for the interpreter under `--baseline-stress`.
const STRESS_ODDS: u64 = 8;

/// The per-thread words the machine code reads through its tier register (`x19`/`r12`).
#[repr(C)]
#[derive(Debug)]
pub struct Shared {
    /// Activations running; first, so a slot's `running` pointer is the block's address.
    pub running: Cell<u32>,
    /// The driver exit word a [`STEP_LEAVE`] carries.
    pub word: Cell<u64>,
    /// The `decline` cell every slot points at (never set: entries always run).
    pub decline: Cell<usize>,
    /// Set while a flush waits for the running activations.
    pub flush_pending: Cell<bool>,
    /// The `--baseline-stress` generator (xorshift64).
    pub rng: Cell<u64>,
    /// `--baseline-stress`.
    pub stress: bool,
    /// The quick-run table ([`vm::jit_api::quick_run_table`]), loaded into each activation.
    pub quick: *const abi::Entry,
    /// `--jit-dump=trace`: the runtime stubs count activations and exits.
    pub count_transitions: bool,
    /// Activations entered from the interpreter (counted with [`Self::count_transitions`]).
    pub entries: Cell<u64>,
    /// Exits to the interpreter or the driver (counted with [`Self::count_transitions`]).
    pub exits: Cell<u64>,
}

impl Shared {
    /// Whether `--baseline-stress` sends this step to the interpreter.
    fn stress_coin(&self) -> bool {
        let mut x = self.rng.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng.set(x);
        x % STRESS_ODDS == 0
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
    #[expect(dead_code, reason = "owns the storage `map` points into")]
    map_storage: Box<[u32]>,
    /// The code object.
    code: Gc<Code>,
    /// The function-entry anchor's slot.
    slot: Box<EntrySlot>,
    /// The slots of loop headers the engine anchored to this code (OSR entries, design
    /// §9.2), boxed so they stay put.
    osr: RefCell<Vec<Box<EntrySlot>>>,
    /// Inline-cache misses of the current machine code (the templates count them).
    misses: Box<Cell<u32>>,
    /// Recompilations so far ([`MAX_RECOMPILES`]).
    recompiles: Cell<u8>,
    /// The execution copy's opcode bytes the current machine code was compiled from.
    compiled_from: RefCell<Box<[u8]>>,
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
}

/// A function's code before it is placed: words, the map (offsets in bytes) and the branches
/// that reach the runtime stubs.
#[derive(Debug)]
pub struct Assembled {
    /// The machine code, in bytes.
    pub bytes: Vec<u8>,
    /// Code offset per execution-copy word (0: none).
    pub map: Vec<u32>,
    /// Branches to the runtime: their byte offset and target.
    pub far: Vec<(usize, Far)>,
    /// The instructions compiled as generic steps: word offset and (quickened) opcode.
    pub generic: Vec<(usize, abi::Op)>,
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
        }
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
}

impl RuntimeOffsets {
    /// The stubs of the block placed at `base`.
    pub const fn at(self, base: *const u8) -> Runtime {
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
    /// Whether the build has hot counters ([`vm::hot::COUNTERS`]).
    pub counters: bool,
    /// `--deopt-stress`: call sites take the generic step, whose quickened forms the
    /// stress mode poisons at random.
    pub deopt: bool,
    /// The address of the `list_iterator` type.
    pub list_iterator: usize,
    /// The address of the `range_iterator` type.
    pub range_iterator: usize,
    /// The address of the `tuple_iterator` type.
    pub tuple_iterator: usize,
    /// `--baseline-stress`: generic steps go through [`step`], which flips the stress coin.
    pub stress: bool,
    /// The address of the code's inline-cache miss counter (a `Cell<u32>`, [`Record`]).
    pub misses: usize,
    /// `--jit-dump=trace`: the address of the step counters (`[Cell<u64>; 512]`: generic
    /// steps by opcode byte, then template misses by opcode byte).
    pub step_counts: Option<usize>,
}

impl Input<'_> {
    /// The opcode of the execution copy's word `pc` (quickened, or `None` for an anchor
    /// byte).
    pub fn exec_op(&self, pc: usize) -> Option<abi::Op> {
        // SAFETY: `pc` is inside the execution copy, which lives as long as the code; the
        // word is read by value (quickening rewrites it in place between instructions).
        unsafe { self.code.at(pc as u32).read() }.op()
    }

    /// The execution-copy address of word `pc`, relative to `KBASE`.
    pub const fn pc_delta(&self, pc: usize) -> i64 {
        (self.words + pc * 4) as i64 - self.kbase as i64
    }
}

/// The words of the instruction at word `pc` of `canon` (its `WIDE` prefix and X word
/// included), or `None` for a malformed stream.
pub fn instruction_len(canon: &[Ins], pc: usize) -> Option<usize> {
    let ins = canon.get(pc)?;
    let op = ins.op()?;
    if op == abi::Op::WIDE {
        return instruction_len(canon, pc + 1).map(|len| len + 1);
    }
    Some(1 + usize::from(op.info().x.is_some()))
}

/// The tier's mutable state.
#[derive(Debug, Default)]
struct State {
    /// The machine-code area, mapped at the first compilation.
    area: Option<McodeArea>,
    /// The runtime stubs of the area, emitted after it was mapped or flushed.
    runtime: Option<Runtime>,
    /// Records by code object address.
    records: HashMap<usize, Box<Record>>,
    /// Records taken off their code by a flush while activations ran: freed with the area.
    retired: Vec<Box<Record>>,
    /// Code objects (addresses) that failed to compile: not tried again before a flush.
    refused: HashSet<usize>,
    /// Set when the area could not be mapped: nothing is compiled any more.
    failed: bool,
}

/// The baseline tier of one thread; see the module docs.
#[derive(Debug)]
pub struct Tier {
    /// The words the machine code reads.
    shared: Box<Shared>,
    /// Records, area, runtime.
    state: RefCell<State>,
    /// `--baseline-maxmcode`.
    maxmcode: usize,
    /// `--deopt-stress` ([`Input::deopt`]).
    deopt: bool,
    /// `--baseline=always`: every code object is compiled, whatever its generic share.
    always: bool,
    /// [`Input::list_iterator`].
    list_iterator: usize,
    /// [`Input::range_iterator`].
    range_iterator: usize,
    /// [`Input::tuple_iterator`].
    tuple_iterator: usize,
    /// `--jit-dump=trace`: a line per compiled code object, step counts at the flush.
    dump: bool,
    /// The step counters of [`Input::step_counts`].
    step_counts: Box<[Cell<u64>]>,
    /// Set by the last refusal that only the caller's tier caused (not remembered).
    retry: Cell<bool>,
}

impl Tier {
    /// The tier `vm`'s configuration asks for, if this host has a backend.
    pub fn new(vm: &VmThread) -> Option<Self> {
        if !vm.baseline_enabled() || !isa::SUPPORTED {
            return None;
        }
        let config = vm.config();
        Some(Self {
            shared: Box::new(Shared {
                running: Cell::new(0),
                word: Cell::new(0),
                decline: Cell::new(0),
                flush_pending: Cell::new(false),
                rng: Cell::new(config.deopt_seed | 1),
                stress: config.baseline_stress,
                quick: vm::jit_api::quick_run_table(),
                count_transitions: config.jit_dump & vm::state::JIT_DUMP_TRACE != 0,
                entries: Cell::new(0),
                exits: Cell::new(0),
            }),
            state: RefCell::new(State::default()),
            maxmcode: config.baseline_maxmcode,
            deopt: config.quicken == vm::state::Quicken::DeoptStress,
            always: config.baseline == vm::state::Baseline::Always,
            list_iterator: vm.rt.ty(BuiltinType::ListIterator).as_ptr().addr(),
            range_iterator: vm.rt.ty(BuiltinType::RangeIterator).as_ptr().addr(),
            tuple_iterator: vm.rt.ty(BuiltinType::TupleIterator).as_ptr().addr(),
            dump: config.jit_dump & vm::state::JIT_DUMP_TRACE != 0,
            step_counts: (0..512).map(|_| Cell::new(0)).collect(),
            retry: Cell::new(false),
        })
    }

    /// Whether `code` has machine code.
    pub fn is_compiled(&self, code: Gc<Code>) -> bool {
        self.state
            .borrow()
            .records
            .contains_key(&code.as_ptr().addr())
    }

    /// Compiles `code`, whose entry counter tripped in the frame at `base`, and returns its
    /// function-entry slot, or `None` when it cannot be compiled (too large, not run yet, no
    /// machine-code memory, a flush pending) or runs faster interpreted. When the caller runs
    /// interpreted, every call pays [`TRANSITION_COST`], which the templates must save too.
    ///
    /// # Safety
    /// `base` is the running thread's live frame of `code`.
    pub unsafe fn compile_entry(
        &self,
        code: Gc<Code>,
        base: *mut Value,
    ) -> Option<*const EntrySlot> {
        // SAFETY: caller contract; a caller frame's function keeps its code alive.
        let interpreted_caller = unsafe { vm::frame::caller_of(base) }.is_none_or(|(caller, _)| {
            // SAFETY: as above.
            unsafe { vm::code::running_code_at(kbase_of(caller)) }
                .baseline()
                .is_null()
        });
        self.compile_for(code, false, interpreted_caller)
    }

    /// [`Self::compile_entry`] and the OSR compile; `looping`: a loop trip asks (the code was entered rarely), so only
    /// its loops count for the refusal rule, else every instruction does (a frequently
    /// called function runs its set-up code on every call).
    /// `interpreted_caller`: add [`TRANSITION_COST`] to the generic runs' cost.
    fn compile_for(
        &self,
        code: Gc<Code>,
        looping: bool,
        interpreted_caller: bool,
    ) -> Option<*const EntrySlot> {
        let key = code.as_ptr().addr();
        if self.shared.flush_pending.get() {
            return None;
        }
        {
            let state = self.state.borrow();
            if let Some(record) = state.records.get(&key) {
                return Some(&raw const *record.slot);
            }
            if state.failed || state.refused.contains(&key) {
                return None;
            }
        }
        self.retry.set(false);
        let compiled = self.compile_new(code, looping, interpreted_caller);
        if compiled.is_none() && !self.retry.get() {
            self.state.borrow_mut().refused.insert(key);
        }
        compiled
    }

    /// [`Self::compile_for`] for a code object without a record.
    fn compile_new(
        &self,
        code: Gc<Code>,
        looping: bool,
        interpreted_caller: bool,
    ) -> Option<*const EntrySlot> {
        if !code.is_materialised() || code.canon().len() > MAX_WORDS || code.canon().is_empty() {
            return None;
        }
        let runtime = self.runtime()?;
        let misses = Box::new(Cell::new(0));
        let input = Input {
            code,
            canon: code.canon(),
            kbase: code.kbase().addr(),
            words: code.at(0).addr(),
            counters: vm::hot::COUNTERS,
            deopt: self.deopt,
            list_iterator: self.list_iterator,
            range_iterator: self.range_iterator,
            tuple_iterator: self.tuple_iterator,
            stress: self.shared.stress,
            misses: (&raw const *misses).addr(),
            step_counts: self.dump.then(|| self.step_counts.as_ptr().addr()),
        };
        if switches_generators(&input) {
            return None;
        }
        let assembled = isa::assemble(&input)?;
        // A loop trip counts the instructions inside loops when the code has loops (its set-up
        // code runs once), an entry trip all of them; `--baseline=always` compiles everything
        // (the test mode).
        let loops = if looping {
            loop_ranges(code.canon())
        } else {
            Vec::new()
        };
        let counted = |pc: usize| loops.is_empty() || loops.iter().any(|range| range.contains(&pc));
        let instructions = (0..assembled.map.len())
            .filter(|&pc| assembled.map[pc] != 0 && counted(pc))
            .count();
        let generic = assembled
            .generic
            .iter()
            .filter(|&&(pc, _)| counted(pc))
            .count();
        // A run starts at a generic instruction no generic instruction falls through to.
        let ends: HashSet<usize> = assembled
            .generic
            .iter()
            .filter_map(|&(pc, _)| instruction_len(code.canon(), pc).map(|len| pc + len))
            .collect();
        let runs = assembled
            .generic
            .iter()
            .filter(|&&(pc, _)| counted(pc) && !ends.contains(&pc))
            .count();
        let cost = runs * RUN_COST + (generic - runs) * RUN_STEP_COST;
        let transition = if interpreted_caller {
            TRANSITION_COST
        } else {
            0
        };
        let saving = (instructions - generic) * TEMPLATE_GAIN;
        let interpreted = !self.always && cost + transition > saving;
        // Refused only for its caller's tier: tried again at a later entry trip, when the
        // caller may be compiled.
        self.retry.set(interpreted && cost <= saving);
        if self.dump {
            let name = Gc::<objects::string::Str>::downcast(code.qualname())
                .map_or_else(|| "?".to_owned(), |name| name.to_string());
            let generic: Vec<String> = assembled
                .generic
                .iter()
                .map(|(pc, op)| format!("{pc}:{op:?}"))
                .collect();
            eprintln!(
                "[baseline] {} {name}: {} words, {} bytes, generic [{}]",
                if interpreted { "interpret" } else { "compile" },
                code.canon().len(),
                assembled.bytes.len(),
                generic.join(" ")
            );
        }
        if interpreted {
            return None;
        }
        let start = self.place(&assembled, &runtime)?;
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
            entries: Cell::new(0),
            // `running` is `Shared`'s first field: the stubs find the block through it.
            running: shared.cast::<Cell<u32>>(),
            decline: &raw const self.shared.decline,
            flush_pending: &raw const self.shared.flush_pending,
            direct: Some(direct),
        });
        let record = Box::new(Record {
            start,
            entry: start.wrapping_add(map_storage[0] as usize),
            words: code.at(0),
            nbytes: (code.canon().len() * size_of::<Ins>()) as u64,
            map: map_storage.as_ptr(),
            map_storage,
            code,
            slot,
            osr: RefCell::new(Vec::new()),
            misses,
            recompiles: Cell::new(0),
            compiled_from: RefCell::new(exec_bytes(code)),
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
            match McodeArea::new(self.maxmcode) {
                Ok(area) => state.area = Some(area),
                Err(_) => {
                    state.failed = true;
                    return None;
                }
            }
        }
        let (code, offsets) = isa::runtime(&raw const *self.shared)?;
        let area = state.area.as_mut()?;
        let base = write_code(area, &code)?;
        let runtime = offsets.at(base);
        state.runtime = Some(runtime);
        Some(runtime)
    }

    /// Places `assembled` in the area, links its runtime branches and returns its start.
    fn place(&self, assembled: &Assembled, runtime: &Runtime) -> Option<*const u8> {
        let mut state = self.state.borrow_mut();
        let area = state.area.as_mut()?;
        let mut reservation = area.reserve().ok()?;
        let len = assembled.bytes.len();
        let start = reservation.hi().addr().checked_sub(len)?;
        let buffer = reservation.buffer();
        let at = buffer.len().checked_sub(len)?;
        let code = &mut buffer[at..];
        code.copy_from_slice(&assembled.bytes);
        for &(offset, far) in &assembled.far {
            if !isa::link(code, offset, start + offset, runtime.target(far).addr()) {
                return None;
            }
        }
        reservation.commit(at).ok()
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
        let vm = unsafe { VmThread::from_thread(th) };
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

    /// Compiles `code`, which has a record, again from its current quickened state (its
    /// inline caches kept missing): the record, its slots and `kbase[-9]` stay where they
    /// are and point at the new machine code; running frames move to it at their next
    /// transfer. False when the limit is reached or the new code cannot be built.
    pub fn recompile(&self, code: Gc<Code>) -> bool {
        let key = code.as_ptr().addr();
        let misses = {
            let state = self.state.borrow();
            let Some(record) = state.records.get(&key) else {
                return false;
            };
            if record.recompiles.get() >= MAX_RECOMPILES || self.shared.flush_pending.get() {
                return false;
            }
            record.misses.set(0);
            // Only a site that quickened to another form since compilation gains from a new
            // compilation; despecialised sites (back to canonical) would lose their templates.
            let now = exec_bytes(code);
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
            *record.compiled_from.borrow_mut() = now;
            (&raw const *record.misses).addr()
        };
        let Some(runtime) = self.runtime() else {
            return false;
        };
        let input = Input {
            code,
            canon: code.canon(),
            kbase: code.kbase().addr(),
            words: code.at(0).addr(),
            counters: vm::hot::COUNTERS,
            deopt: self.deopt,
            list_iterator: self.list_iterator,
            range_iterator: self.range_iterator,
            tuple_iterator: self.tuple_iterator,
            stress: self.shared.stress,
            misses,
            step_counts: self.dump.then(|| self.step_counts.as_ptr().addr()),
        };
        let Some(assembled) = isa::assemble(&input) else {
            return false;
        };
        let Some(start) = self.place(&assembled, &runtime) else {
            return false;
        };
        let mut state = self.state.borrow_mut();
        let Some(record) = state.records.get_mut(&key) else {
            return false;
        };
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
        true
    }

    /// The OSR slot of the loop header at word `offset` of `code`, compiling the code first;
    /// `None` when it cannot be compiled or no instruction starts there.
    pub fn osr_slot(&self, code: Gc<Code>, offset: u32) -> Option<*const EntrySlot> {
        let entry = self.compile_for(code, true, false)?;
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
        // SAFETY: the entry slot is the live record's.
        let entry = unsafe { &*entry };
        let slot = Box::new(EntrySlot {
            pc,
            mcode: record.start.wrapping_add(at as usize),
            enter: entry.enter,
            extent: Cell::new(entry.extent.get()),
            frames: Cell::new(0),
            untimed: Cell::new(u32::MAX),
            entry: false,
            entries: Cell::new(0),
            running: entry.running,
            decline: entry.decline,
            flush_pending: entry.flush_pending,
            direct: entry.direct,
        });
        let pointer = &raw const *slot;
        record.osr.borrow_mut().push(slot);
        Some(pointer)
    }

    /// Drops every record: codes stop pointing at their machine code and entry slots now,
    /// the area is emptied when no activation runs (else when the last one leaves). The
    /// engine unpatches the anchors first.
    pub fn flush(&self) {
        if self.dump {
            self.dump_steps();
        }
        {
            let mut state = self.state.borrow_mut();
            let records: Vec<Box<Record>> =
                state.records.drain().map(|(_, record)| record).collect();
            for record in records {
                record.code.set_baseline(core::ptr::null());
                if record.code.jit_slot(record.code.at(0)) == &raw const *record.slot {
                    record.code.set_jit_entry(core::ptr::null());
                }
                state.retired.push(record);
            }
            state.refused.clear();
        }
        if self.shared.running.get() == 0 {
            self.free_code();
        } else {
            self.shared.flush_pending.set(true);
        }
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
        state.runtime = None;
        if let Some(area) = state.area.as_mut() {
            area.flush();
        }
        self.shared.flush_pending.set(false);
    }

    /// Thread switch (docs/design/threads.md): stores the outgoing thread's per-thread words
    /// (the pending exit word, the stress generator) into `out` and loads the incoming
    /// thread's from `incoming` (zeros for a thread that never ran).
    pub fn switch_thread_words(&self, out: &mut [u64], incoming: &[u64]) {
        if let ([word, rng], [next_word, next_rng]) = (out, incoming) {
            *word = self.shared.word.get();
            *rng = self.shared.rng.get();
            self.shared.word.set(*next_word);
            // xorshift never leaves 0: a fresh thread starts from a nonzero state.
            self.shared.rng.set(*next_rng | 1);
        }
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

/// Whether the code is a generator or coroutine body, or switches generator frames
/// (`ITER_NEXT_GEN`, `SEND`, `YIELD`): every such switch would be a generic step and a transfer
/// in baseline code, slower than the interpreter's own handlers, so such code stays
/// interpreted.
fn switches_generators(input: &Input<'_>) -> bool {
    if input.code.is_resumable() {
        return true;
    }
    let mut pc = 0;
    while pc < input.canon.len() {
        let canonical = input.canon[pc].op();
        let quick = input.exec_op(pc);
        if matches!(canonical, Some(abi::Op::SEND | abi::Op::YIELD))
            || quick == Some(abi::Op::ITER_NEXT_GEN)
        {
            return true;
        }
        match instruction_len(input.canon, pc) {
            Some(len) => pc += len,
            None => return true,
        }
    }
    false
}

/// The word ranges of `canon`'s loops: from each backward jump's target to the jump.
fn loop_ranges(canon: &[Ins]) -> Vec<core::ops::RangeInclusive<usize>> {
    let mut ranges = Vec::new();
    let mut pc = 0;
    while pc < canon.len() {
        let Some(len) = instruction_len(canon, pc) else {
            break;
        };
        let displacement = match canon[pc].op() {
            Some(abi::Op::JMP | abi::Op::BR_TRUE | abi::Op::BR_FALSE) => Some(canon[pc].sd()),
            Some(abi::Op::BR_CMP_VV | abi::Op::BR_CMP_VK | abi::Op::ITER_NEXT) => {
                canon.get(pc + 1).map(|word| word.x_displacement())
            }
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

/// The opcode bytes of `code`'s execution copy, word by word.
fn exec_bytes(code: Gc<Code>) -> Box<[u8]> {
    (0..code.canon().len())
        .map(|pc| {
            // SAFETY: `pc` is inside the execution copy, which lives as long as the code;
            // each word is read by value.
            unsafe { code.at(pc as u32).read() }.op_byte()
        })
        .collect()
}

/// Writes `code` at the top of `area`'s free space and returns its first byte.
fn write_code(area: &mut McodeArea, code: &[u8]) -> Option<*const u8> {
    let mut reservation = area.reserve().ok()?;
    let buffer = reservation.buffer();
    let at = buffer.len().checked_sub(code.len())?;
    buffer[at..].copy_from_slice(code);
    reservation.commit(at).ok()
}

/// An inline cache of the running code kept missing ([`RECOMPILE_MISSES`]): compiles the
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
        let vm = VmThread::from_thread(th);
        let code = vm::code::running_code_at(kbase_of(base));
        if let Some(engine) = crate::Engine::of(vm)
            && let Some(tier) = engine.baseline()
        {
            tier.recompile(code);
        }
        (*th).pc = pc;
        (*th).base = base;
        STEP_TRANSFER
    }
}

/// The safepoint of a completed backward jump whose hot counter tripped or found a poll
/// pending: publishes the jump at `latch` in the frame at `base`, services both
/// (`vm::hot::service`, as the interpreter's `poll_then_next`) and reports whether baseline
/// code continues at `target` ([`STEP_NEXT`]); a raise leaves with `EXIT_RAISE` at the latch.
///
/// # Safety
/// As [`step`]; the jump to `target` has completed.
pub unsafe extern "C" fn service(
    shared: *const Shared,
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
            (*shared).word.set(vm::jit_api::EXIT_RAISE);
            return STEP_LEAVE;
        }
        (*th).pc = target;
        (*th).base = base;
        if VmThread::from_thread(th).baseline_allowed {
            STEP_NEXT
        } else {
            STEP_TRANSFER
        }
    }
}

/// A back edge reached the loop header `header`, which carries a trace's anchor: runs the
/// trace from the frame at `base` (its fast entry, else the engine) and reports where control
/// went: [`STEP_NEXT`] when it declined (baseline code runs the header), a transfer to the
/// boundary the trace left at, or a driver word.
///
/// # Safety
/// As [`step`]; the frame's slots hold the state at the boundary `header`.
pub unsafe extern "C" fn enter_trace(
    shared: *const Shared,
    th: *mut Thread,
    header: *const Ins,
    base: *mut Value,
    _unused: *const Ins,
) -> u64 {
    // SAFETY: caller contract.
    unsafe {
        (*th).pc = header;
        (*th).base = base;
        let word = match vm::jit_api::fast_enter(th, header, base, kbase_of(base)) {
            Some(word) => word,
            None => match vm::jit_api::engine(th) {
                Some(engine) => engine.enter(th, header, base),
                None => NOT_ENTERED,
            },
        };
        match word {
            NOT_ENTERED => STEP_NEXT,
            vm::jit_api::EXIT_CONTINUE => STEP_TRANSFER,
            vm::jit_api::RESTART => {
                (*th).pc = header;
                (*th).base = base;
                STEP_INTERPRET
            }
            word => {
                (*shared).word.set(word);
                STEP_LEAVE
            }
        }
    }
}

/// The generic step: runs the instruction at `pc` of the frame at `base` in the interpreter
/// (`x2_jit_step`) and reports where control went ([`STEP_NEXT`] when it fell through to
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
        if word != STEP_EXIT {
            (*shared).word.set(word);
            return STEP_LEAVE;
        }
        let vm = VmThread::from_thread(th);
        if (*shared).stress && (*shared).stress_coin() {
            return STEP_INTERPRET;
        }
        if (*th).pc == next && (*th).base == base && vm.baseline_allowed {
            STEP_NEXT
        } else {
            STEP_TRANSFER
        }
    }
}
