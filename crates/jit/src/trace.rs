//! Traces as the runtime holds them (docs/contracts/jit-ir.md §7.5).
//!
//! A trace has its machine code, the anchor it is entered from, the runtime snapshots its
//! exits restore and the objects it embeds; this module also keeps the trace lifecycle's
//! penalty and blacklist state (LuaJIT `lj_trace.c`).
//!
//! **Snapshots.** Exit `k` of a trace restores entry `k` of [`Trace::snapshots`], an
//! [`ExitSnapshot`]: the post-register-allocation form of the IR snapshot the assembler
//! builds. Each [`RestoreEntry`] names a frame slot (relative to the loop frame's BASE), where
//! the value is at the exit ([`Loc`]: a register or spill slot of the [`ExitState`], or a
//! constant) and how to box it ([`BoxType`]). [`FrameRecord`]s describe inlined frames
//! (outermost first), whose four header words the exit writes as `frame::enter_py` would.
//!
//! **Penalties** (LuaJIT `penalty_pc`, lj_trace.c:380-411). A start that aborts gets a slot in
//! a 64-entry cache keyed by the anchor's address: the first abort re-arms the anchor's hot
//! counter at [`PENALTY_MIN`]; each further abort doubles the value and adds up to
//! [`PENALTY_RNDBITS`] random bits; above [`PENALTY_MAX`] the anchor is blacklisted and never
//! starts a trace again (no bytecode rewrite: the hot path stays identical).
//!
//! [`ExitState`]: crate::exit::ExitState

use core::cell::{Cell, RefCell};
use std::rc::Rc;

use abi::{FRAME_HEADER_SLOTS, Kind, Value};
use gc::{CollectionKind, Roots};
use objects::Gc;
use vm::code::Code;
use vm::function::Function;
use vm::jit_api::{AnchorKind, EntrySlot};

/// A set of exit numbers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExitSet(Vec<u64>);

impl ExitSet {
    /// The empty set.
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// Adds exit `exitno`.
    pub fn insert(&mut self, exitno: u32) {
        let word = exitno as usize / 64;
        if self.0.len() <= word {
            self.0.resize(word + 1, 0);
        }
        self.0[word] |= 1 << (exitno % 64);
    }

    /// Removes exit `exitno`.
    pub fn remove(&mut self, exitno: u32) {
        if let Some(word) = self.0.get_mut(exitno as usize / 64) {
            *word &= !(1 << (exitno % 64));
        }
    }

    /// Whether the set holds exit `exitno`.
    pub fn contains(&self, exitno: u32) -> bool {
        self.0
            .get(exitno as usize / 64)
            .is_some_and(|word| word & (1 << (exitno % 64)) != 0)
    }
}

impl FromIterator<u32> for ExitSet {
    fn from_iter<I: IntoIterator<Item = u32>>(exits: I) -> Self {
        let mut set = Self::default();
        exits.into_iter().for_each(|exitno| set.insert(exitno));
        set
    }
}

/// How an exit resumes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExitKind {
    /// A guard failed: restore the snapshot, resume at its pc (the interpreter re-executes the
    /// guarded instruction).
    Guard,
    /// A loop link's poll guard, or another failing check sharing its tail snapshot.
    /// Restore the link's destination state; never patch this exit to bypass the poll.
    LinkPoll,
    /// After a generic interpreter step (`CALLG`): the state is already in memory; resume at
    /// the published `(th.pc, th.base)` without restoring.
    Sync,
    /// A helper raised (`ERRCHK`): restore the snapshot, then unwind the pending exception
    /// from its pc.
    Raise,
}

/// Where a restored value is at the exit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Loc {
    /// A general register: its `ExitState::gpr` index (contract register numbering 0..=31).
    Gpr(u8),
    /// A floating-point register: its `ExitState::fpr` index (contract numbering minus 32).
    Fpr(u8),
    /// A spill slot of the trace's spill area (1..=255; slot 0 belongs to the exit stubs).
    Spill(u16),
    /// A constant: the raw 64-bit word, interpreted by the entry's [`BoxType`].
    Const(u64),
    /// A sunk allocation the exit materialises: an index into [`ExitSnapshot::sunk`] (the
    /// entry's type is [`BoxType::Value`]).
    Sunk(u16),
}

/// How the raw word of a restored value becomes a `Value` (docs/contracts/jit-ir.md §2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BoxType {
    /// Already a NaN-boxed `Value`.
    Value,
    /// An immediate int as its 47-bit payload shifted left by 17.
    Int,
    /// A signed 32-bit integer in the low 32 bits of a 64-bit word (upper 32 bits
    /// unspecified); exits sign-extend and box as an immediate int without allocating.
    I32,
    /// An `f64` (NaNs canonicalised).
    Float,
    /// A bool as 0 or 1.
    Bool,
    /// A heap object's raw address, boxed with this kind's tag.
    Ptr(Kind),
    /// A wide int (`i64`, jit-ir.md §2.1): an immediate int when it fits the immediate range,
    /// else a fresh big int (`exit::restore` allocates it; no fast exit block or side-trace
    /// head handles one).
    Wide,
}

/// One restored slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RestoreEntry {
    /// The slot, relative to the loop frame's BASE.
    pub slot: u32,
    /// How to box the raw word.
    pub ty: BoxType,
    /// Where the raw word is.
    pub loc: Loc,
}

/// The function in an inlined frame header. A fresh function's *code* is fixed;
/// its identity, like any other snapshot value, is restored into the header's `FUNC_SLOT`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrameCallee {
    /// An identity-guarded function, rooted by the trace.
    Constant(Value),
    /// The rooted construction code. The associated value entry supplies the function.
    Fresh(Gc<Code>),
}

impl FrameCallee {
    /// The exact function for a static frame, never an exemplar of a fresh frame.
    pub const fn constant(self) -> Option<Value> {
        match self {
            Self::Constant(value) => Some(value),
            Self::Fresh(_) => None,
        }
    }

    /// The code the frame is running.
    pub fn code(self) -> Option<Gc<Code>> {
        match self {
            Self::Constant(value) => Gc::<Function>::exact(value).map(|function| function.code()),
            Self::Fresh(code) => Some(code),
        }
    }
}

/// `nargs` of the frame of an inline JS async call's body ([`FrameRecord::eager`], whose
/// `GEN` frame has none) whose coroutine the exit makes ([`FrameRecord::eager_lazy`]).
pub const EAGER_LAZY: u16 = 1;

/// One inlined frame of a snapshot (docs/contracts/jit-ir.md §5.2 frame marker).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FrameRecord {
    /// The callee's BASE relative to the loop frame's BASE (the caller's call window `B`).
    pub base_slot: u32,
    /// How to restore the actual function in the header.
    pub function: FrameCallee,
    /// The caller's resume pc: the word after the call's X word, as a word offset in the
    /// caller's code.
    pub ret_pc: u32,
    /// The caller register that receives the result.
    pub ret_dst: u16,
    /// `FrameInfo` flags.
    pub flags: u16,
    /// Arguments passed.
    pub nargs: u16,
}

impl FrameRecord {
    /// Whether the frame is the body of an inline JS async call
    /// (`record::Recorder::push_eager_frame`): the `GEN` frame the call's in-driver start
    /// pushes, which only [`crate::exit::restore`] rebuilds (it links the coroutine's
    /// handled-exception entry).
    pub const fn eager(&self) -> bool {
        self.flags & (crate::record::FRAME_CONT | vm::generator::INFO_JS_ASYNC_RESUMER)
            == vm::generator::INFO_JS_ASYNC_RESUMER
    }

    /// Whether the body's coroutine does not exist yet ([`EAGER_LAZY`] in `nargs`): nothing
    /// could observe it on the trace, and the exit makes it with the frame.
    pub const fn eager_lazy(&self) -> bool {
        self.eager() && self.nargs == EAGER_LAZY
    }

    /// The kind of the frame's return word and its `FrameInfo`, as [`crate::exit::restore`]
    /// and a `CALLG` step in the frame write them: a `CONT` frame for a continuation marker
    /// (jit-ir.md §5.7), the `GEN` frame of an inline async body (which has no argument
    /// count: the marker's word says who makes its coroutine), else a `PY` frame.
    pub const fn header(&self) -> (abi::FrameKind, abi::FrameInfo) {
        let eager = self.eager();
        let (kind, flags) = if self.flags & crate::record::FRAME_CONT != 0 {
            (abi::FrameKind::Cont, self.flags & !crate::record::FRAME_CONT)
        } else if eager {
            (abi::FrameKind::Gen, self.flags)
        } else {
            (abi::FrameKind::Py, self.flags)
        };
        let nargs = if eager { 0 } else { self.nargs as u32 };
        (kind, abi::FrameInfo::new(self.ret_dst, flags, nargs))
    }

    /// One past the frame's last slot, relative to the loop frame's BASE: `base_slot +
    /// max(framesize, nargs)`, the extent a frame push raises the high-water mark to
    /// (`vm::frame::frame_top`).
    pub fn top(&self) -> u32 {
        let framesize = self.function.code().map_or(0, |code| code.framesize());
        let slots = u32::try_from(framesize)
            .unwrap_or(u32::MAX)
            .max(u32::from(self.nargs));
        self.base_slot.saturating_add(slots)
    }
}

/// The highest [`FrameRecord::top`] of `frames` (0 without frames).
///
/// The high-water mark must cover it once machine code or an exit has written them as real
/// frames, since the code running in each (the interpreter, or a trace entered there) writes
/// any slot below its top without raising the mark (docs/contracts/gc.md, "G1 and frames").
pub fn frames_top(frames: &[FrameRecord]) -> u32 {
    frames.iter().map(FrameRecord::top).max().unwrap_or(0)
}

/// One generation of machine code: the traces installed between two flushes, counted while
/// any of them runs on a thread's native stack (docs/design/threads.md §7.5).
#[derive(Debug, Default)]
pub struct Generation {
    /// Entries of the generation's traces on the native stacks of all threads.
    pub running: Cell<u32>,
    /// Entries of this generation's traces on parked native stacks.
    pub parked: Cell<u32>,
    /// Set when a flush retired the generation while some of its entries were running.
    pub retired: Cell<bool>,
}

/// The state one exit restores.
#[derive(Clone, Debug)]
pub struct ExitSnapshot {
    /// The resume pc: a word offset in the innermost frame's code.
    pub pc: u32,
    /// How the exit resumes.
    pub kind: ExitKind,
    /// This guard exits when an exact `dict.get` recorded missing finds a key instead.
    pub dict_get_miss: bool,
    /// This guard exits when a value the recording speculated on (a divisor) is another one.
    pub speculated: bool,
    /// This guard exits when a helper declined (returned `MISSING`) for inputs it would decline
    /// again: a side trace started at it records the same call (`SNAP_DECLINED`).
    pub declined: bool,
    /// This guard tests a branch's outcome; the exit resumes on the path the trace did not take
    /// (`SNAP_BRANCH`).
    pub branch: bool,
    /// This exit leaves a loop trace in its pre-roll (the first, peeled pass, before `LOOP`):
    /// a guard on a value the loop does not change fails there, at the pass the trace was
    /// entered for, and never in the body.
    pub preroll: bool,
    /// The highest slot extent (exclusive) over all frames, relative to the loop BASE.
    pub top: u32,
    /// Inlined frames, outermost first (none at depth 0).
    pub frames: Vec<FrameRecord>,
    /// Restored slots; slots not listed already hold their value.
    pub entries: Vec<RestoreEntry>,
    /// Objects this exit materialises (jit-ir.md §5.6), in `SINK`-entry order.
    pub sunk: Vec<SunkRecord>,
    /// The inlined generator frames the exit writes back (jit-ir.md §5.8), outermost first:
    /// the first is consumed by the loop frame, each next one by the body of the one before.
    /// When the exit leaves inside a generator body, `pc` is the exit pc in the innermost
    /// one's code.
    pub generators: Vec<GenRecord>,
    /// Stores the trace delayed to its exits (jit-ir.md §5.10), written before the slots.
    pub stores: Vec<StoreRecord>,
    /// One past the highest spill slot the exiting trace's tree may have written (its own and
    /// its ancestors'): a side trace's head clears the ones it does not use itself, so the
    /// conservative scan of the spill area keeps no dead object of the parent alive.
    pub spill_top: u16,
    /// The loop frame's slots this guard exit leaves holding a value of a known IR type: the
    /// int, float and heap entries it restores, and the slots the trace loaded with a type
    /// check before it and leaves as they were. A side trace's first loads of them need no
    /// type check ([`crate::asm::snap::exit_snapshots`]). Exits leaving the same slots share
    /// one list.
    pub typed: std::sync::Arc<[(u32, crate::ir::IrType)]>,
}

/// The largest margin collections clear above the high-water mark (2 KB;
/// `JitEngine::stack_margin`, gc.md "G1 and the high-water mark"): a side trace's head leaves
/// the slots it writes above its loop frame to that margin unless they reach further, then it
/// raises the mark itself ([`ExitSnapshot::head_raises`]).
pub(crate) const HEAD_MARGIN_MAX: u32 = 256;

impl ExitSnapshot {
    /// Whether a side trace's head raises the high-water mark over the `written` slots
    /// ([`Self::head_extent`]) itself instead of leaving them to the collectors' margin
    /// ([`HEAD_MARGIN_MAX`]).
    pub const fn head_raises(written: u32) -> bool {
        written > HEAD_MARGIN_MAX
    }

    /// One past the highest value-stack slot (relative to the loop BASE) a side trace's head
    /// writes for this exit when the slots lie above the loop frame (its inlined frames' slots,
    /// and the inherit slots when the side trace `inherits`): the high-water mark covers them
    /// before the stores, as any write above the loop frame's top must (the side trace loads
    /// them at once, but a frame pushed there later would scan what they leave). 0 when the
    /// head writes only the loop frame's slots.
    pub fn head_extent(&self, inherits: bool) -> u32 {
        let inherited = if inherits {
            crate::ir::inherit::inherit_entries(self)
        } else {
            Vec::new()
        };
        if self.frames.is_empty() && inherited.is_empty() {
            return 0;
        }
        self.entries
            .iter()
            .chain(&inherited)
            .map(|entry| entry.slot + 1)
            .max()
            .unwrap_or(0)
    }

    /// Whether the exit resumes inside running generator frames (ADR 0117): the generators are
    /// pushed as the frames their consumers' resumes push, and `frames` are the function
    /// frames above the innermost one.
    pub fn running(&self) -> bool {
        self.generators
            .first()
            .is_some_and(|generator| generator.running)
    }

    /// Whether a side trace's head of this exit calls `x2_jit_unsink_handler` first: it
    /// materialises the sunk objects and boxes the wide ints (which may allocate big ints)
    /// into their slots, and makes the delayed stores that name a sunk object
    /// ([`StoreRecord::names_sunk`]); the head stores none of those (docs/contracts/jit.md
    /// §10.4).
    pub fn unsinks(&self) -> bool {
        !self.sunk.is_empty()
            || self
                .entries
                .iter()
                .chain(
                    self.generators
                        .iter()
                        .flat_map(|generator| &generator.slots),
                )
                .any(|entry| entry.ty == BoxType::Wide)
    }
}

/// A store delayed to a trace exit (jit-ir.md §5.10). Restoring a heap edge requires a
/// barrier; restoring a list length or dict mutation counter does not.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct StoreRecord {
    /// The object stored into ([`Loc::Sunk`]: one this exit materialises).
    pub object: Loc,
    /// Where in it.
    pub target: crate::ir::sunk::SunkTarget,
    /// The value ([`Loc::Sunk`]: one this exit materialises).
    pub value: Loc,
    /// How to box the value for `Value` memory; `None` stores the raw word (raw fields).
    pub ty: Option<BoxType>,
}

impl StoreRecord {
    /// Whether the object or the value is one the exit materialises: the exit (or a head's
    /// unsink call) makes the store after materialising it, never machine code.
    pub const fn names_sunk(&self) -> bool {
        matches!(self.object, Loc::Sunk(_)) || matches!(self.value, Loc::Sunk(_))
    }

    /// Whether this delayed write may add edges, apart from list/dict entries already
    /// covered by their on-trace indexed barrier. Unknown/raw pointer fields stay conservative.
    pub(crate) const fn needs_barrier(&self) -> bool {
        if let crate::ir::sunk::SunkTarget::Field(field) = self.target
            && field.is_item_metadata()
        {
            return false;
        }
        match (self.ty, self.value) {
            (Some(BoxType::Int | BoxType::Float | BoxType::Bool), _) => false,
            (Some(BoxType::Value), Loc::Const(bits)) => Value::from_bits(bits).is_heap(),
            _ => true,
        }
    }
}

/// An inlined generator frame an exit writes back (jit-ir.md §5.8).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GenRecord {
    /// The generator object: its location and boxing (`slot` unused, 0).
    pub object: RestoreEntry,
    /// The consumer's `ITER_NEXT` pc (a word offset in the code that consumes it: the loop
    /// frame's for the first record, the previous record's body otherwise); the first
    /// record's is published as the resume point, so the interpreter re-executes it and
    /// resumes the chain.
    pub resume: u32,
    /// Where the generator is suspended (a word offset in its own code): the next record's
    /// `resume` for a generator that consumes another, the exit pc for the innermost one, or
    /// the instruction after its last `YIELD` for one the exit leaves outside.
    pub suspend: u32,
    /// The body's live image top at its `suspend` pc (for a generator that consumes another,
    /// at its resuming `ITER_NEXT`/`SEND`; a `SEND`'s sent-value slot is among `slots`, as
    /// `None`).
    pub image_top: u32,
    /// The image slots to write, with `slot` = the image slot index.
    pub slots: Vec<RestoreEntry>,
    /// The consuming instruction's A: where the generator's `GEN` frame delivers (a running
    /// exit's push, ADR 0117).
    pub ret_dst: u16,
    /// The `FrameInfo` flags of the `GEN` frame the consumer's resume pushes (`SEND`: 0,
    /// `ITER_NEXT`: `INFO_ITER_RESUMER`, with `INFO_ITER_WIDE` after a `WIDE` prefix).
    pub flags: u16,
    /// The exit pushes the generator as a running frame instead of suspending it (every record
    /// of a [`ExitSnapshot::running`] snapshot; `suspend` is then unused).
    pub running: bool,
}

/// An allocation the trace sank, materialised by an exit (jit-ir.md §5.6).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SunkRecord {
    /// What to allocate.
    pub kind: SunkKind,
    /// The stores to replay into it, in replay order: inline values by index, then the
    /// other stores in instruction order.
    pub stores: Vec<SunkWrite>,
}

/// The allocation of a [`SunkRecord`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SunkKind {
    /// `NEWTUPLE n`: an exact tuple of `n` items.
    Tuple(u16),
    /// `NEWDICT`: an exact dict; its entries are replayed in insertion order.
    Dict,
    /// `NEWCOMPACTDICT`: the rooted frozen template supplies its shape, keys, and slot count.
    CompactDict(Value),
    /// `NEWSTR`: a distinct exact str with the contents of this trace-rooted constant.
    String(Value),
    /// `NEWSTRJOIN`: a fresh inline width-1 string of the recorded length and ASCII status.
    JoinedString(u16),

    /// `NEWCELL`: an empty closure cell; stores restore its contents.
    Cell,
    /// `NEWLIST n`: an exact list of length `n`.
    List(u16),
    /// `NEWOBJ`: an instance of `class` (a `KOBJ` type, rooted by the trace) with `slots`
    /// inline values.
    Object {
        /// The class.
        class: Value,
        /// Inline slots the trace stores into.
        slots: u16,
    },
    /// `NEWBIGINT`: a heap integer of this type (a `KOBJ`, rooted by the trace) holding 0
    /// inline; its replayed `int.low`/`int.high` stores set the payload.
    BigInt(Value),
    /// `NEWTYPED`: a zeroed, fixed-length typed array with inline storage.
    TypedArray {
        /// The rooted native constructor type.
        class: Value,
        /// The kind and length of the inline view.
        spec: u16,
    },
    /// A compact format plan and its exact scalar inputs, materialised only on exit.
    Format {
        /// Rooted tuple describing literal strings and formatting words.
        plan: Value,
        /// Input locations in plan order (unused tail entries are constants).
        args: [SunkValue; 4],
    },
    /// A fused big-int region's output (jit-ir.md §2.1): output `output` (node `node`) of
    /// the exit site at `site` (`helpers::bigint::FusedSite::exit`, owned by the trace's
    /// site) computed again from the region's operands, which the record's stores list in
    /// input order (`SunkTarget::Item(k)`; nothing is stored into the int).
    FusedInt {
        /// The exit site's address.
        site: usize,
        /// The output of the exit site.
        output: u8,
        /// Its node in the site's shape.
        node: u8,
    },
    /// A Python method of this trace-rooted function. Store replay restores `__self__`.
    Method(Value),
    /// `NEWFUNC`: a new function object, `make_function` of these arguments.
    Function {
        /// The code constant (rooted by the trace).
        code: Value,
        /// The spec constant's int payload.
        spec: i64,
        /// The parent function and the two window values, in `make_function`'s order (never
        /// other sunk objects: the sink pass keeps call arguments real).
        args: [SunkValue; 3],
    },
    /// `NEWMATCH`: the RegExp `exec` match array of this compiled payload (a `KOBJ`, rooted by
    /// the trace) on `subject` from the integer `last_index`, made again
    /// (`vm::js_runtime::regexp_match_array_at`).
    Match {
        /// The compiled payload.
        payload: Value,
        /// The string subject (never another sunk object).
        subject: SunkValue,
        /// The boxed integer `lastIndex` the search started from.
        last_index: SunkValue,
    },
    /// `NEWITER` of a range iterator: an exhausted `range_iterator` of step 1 (the stores
    /// set its current value and remaining count).
    RangeIter,
    /// `NEWITER`: a fresh list (or tuple) iterator at index 0 over `sequence`.
    Iter {
        /// A tuple iterator (else a list iterator).
        tuple: bool,
        /// The iterated sequence (an exact list or tuple; may be another sunk object).
        sequence: SunkValue,
    },
}

/// A value a sunk allocation is made from: how to box it and where it is at the exit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SunkValue {
    /// How to box it.
    pub ty: BoxType,
    /// Where it is ([`Loc::Sunk`]: another sunk object of the same exit).
    pub loc: Loc,
}

/// One store a materialised object replays.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SunkWrite {
    /// Where it writes.
    pub target: crate::ir::sunk::SunkTarget,
    /// How to box the value for `Value` memory; `None` stores the raw word (raw fields).
    pub ty: Option<BoxType>,
    /// Where the value is at the exit ([`Loc::Sunk`]: another sunk object of the same exit,
    /// stored as itself whatever `ty` says).
    pub loc: Loc,
}

/// Where [`crate::Engine::install_trace`] anchors a trace.
#[derive(Clone, Copy, Debug)]
pub struct TraceSpec {
    /// The code object the trace starts in.
    pub code: Gc<Code>,
    /// The anchor's word offset in `code` (a loop header, or 0 for an entry trace).
    pub anchor: u32,
    /// Loop or function-entry trace.
    pub kind: AnchorKind,
}

/// Where a `PROF` instruction is in the program (`--cpu-prof`): the frames its recording had
/// inlined there, innermost first (code and word offset; a caller at its call), and the word
/// of the loop frame. Its codes stay alive with the trace's inlined functions.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SampleSite {
    /// The inlined frames, innermost first.
    pub inlined: Box<[(Gc<Code>, u32)]>,
    /// The loop frame's word: the instruction, or the call that entered the outermost
    /// inlined frame.
    pub root_pc: *const abi::Ins,
}

/// The signature of [`sample`], which `PROF` calls.
pub type SampleFn = unsafe extern "C" fn(*mut abi::Thread, *mut Value, *const SampleSite);

/// `PROF` found the CPU sampler's request pending: samples the frames of `site` above the
/// loop frame at `base` ([`vm::cpu_profile::sample_inlined`]). Called from trace code, which
/// keeps the registers it needs live around the call.
///
/// # Safety
/// `th` is the running thread, holding the GIL; `base` is the trace's loop frame and `site`
/// one of the trace's [`Trace::samples`].
pub unsafe extern "C" fn sample(th: *mut abi::Thread, base: *mut Value, site: *const SampleSite) {
    // SAFETY: caller contract.
    unsafe {
        let site = &*site;
        vm::cpu_profile::sample_inlined(th, &site.inlined, base, site.root_pc);
    }
}

/// What an assembler returns from [`crate::Engine::install_trace`]'s closure: where it put
/// the trace in the reservation's buffer, and what only exists after register allocation.
#[derive(Clone, Debug)]
pub struct Placed {
    /// Buffer offset of the trace's first byte.
    pub start: usize,
    /// Buffer offset of the entry `x2_jit_enter` branches to.
    pub entry: usize,
    /// Offset of exit stub 0 from the trace's first byte (for side-trace exit patching).
    pub exit_stubs: usize,
    /// Referenced, eligible exits which may acquire a native restore block.
    pub fast_exits: ExitSet,
    /// The snapshot of each exit, by exit number.
    pub snapshots: Vec<ExitSnapshot>,
    /// Every heap value the machine code embeds; rooted for the trace's life.
    pub roots: Vec<Value>,
    /// The sites the code's `PROF` instructions name, by number; the code holds their
    /// addresses.
    pub samples: Box<[SampleSite]>,
    /// The fused big-int regions the code's `INT_FUSEDn` calls name by address.
    pub fused: Box<[crate::ir::FusedSiteRef]>,
}

/// Writable metadata for a detached restore block. Its counter's address is embedded in
/// machine code; the trace (also in a retired generation) owns the allocation.
#[derive(Debug, Default)]
pub(crate) struct FastSlot {
    pub counter: Cell<u32>,
    pub tail: Cell<u64>,
    /// Loop destination and original return jump for a fast tail linked in place.
    pub loop_link: Cell<Option<(u32, [u8; crate::engine::ENTRY_PATCH_BYTES])>>,
    /// The block's first byte and length, for crash reports (`crate::crash`).
    pub block: Cell<(usize, usize)>,
}

/// Where a trace's loop and trailing data lie, as offsets from its first byte: what a
/// disassembly marks without the trace's listing (`crate::crash`). Set once by `jit::compile`
/// after installation.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CodeLayout {
    /// The loop's first instruction (`None` without `LOOP`).
    pub loop_start: Option<usize>,
    /// The same-frame tail link's patchable poll, from the first byte.
    pub(crate) stop_link_poll: Option<usize>,
    /// The data after the exit stubs (a constant pool, the far exit-handler literal).
    pub data: Option<usize>,
}

/// One installed trace.
#[derive(Debug)]
pub struct Trace {
    /// Its number (1-based; 0 is no trace).
    pub id: u32,
    /// The code object it starts in (rooted).
    pub code: Gc<Code>,
    /// The anchor's word offset in `code`.
    pub anchor: u32,
    /// Loop or function-entry trace.
    pub kind: AnchorKind,
    /// The address `x2_jit_enter` branches to.
    pub entry: *const u8,
    /// The first byte of its machine code.
    pub start: *const u8,
    /// Bytes of machine code.
    pub len: usize,
    /// Offset of exit stub 0 from `start`.
    pub exit_stubs: usize,
    /// The snapshot of each exit.
    pub snapshots: Vec<ExitSnapshot>,
    /// Eligible exits not yet tried for promotion.
    pub(crate) pending_fast: RefCell<ExitSet>,
    /// Allocated on first promotion; a zero tail means the exit has no block.
    pub(crate) fast_slots: core::cell::OnceCell<Box<[FastSlot]>>,
    /// Exits taken, by exit number.
    pub exit_counts: Vec<Cell<u32>>,
    /// Heap values the machine code embeds (rooted).
    roots: Box<[Value]>,
    /// The fused big-int regions the code names by address (`opt::bigfuse`), owned for the
    /// machine code; their held values are roots ([`Self::report_fused`]).
    fused: Box<[crate::ir::FusedSiteRef]>,
    /// A minor has reported the immutable constants: every heap value in `roots` is old.
    constants_promoted: Cell<bool>,
    /// The sites its `PROF` instructions sample (`--cpu-prof`); the code holds their addresses.
    pub samples: Box<[SampleSite]>,
    /// The highest slot extent of any snapshot or inlined frame, relative to the loop BASE:
    /// what an entry checks against the value stack's end.
    pub max_top: Cell<u32>,
    /// The most inlined frames of any snapshot or recording point: what an entry checks
    /// against the recursion limit.
    pub max_frames: Cell<u32>,
    /// The value-stack room and frames every way into this trace guarantees when it starts
    /// (docs/contracts/jit.md §14 "Room"): a root's room when it was installed (activations
    /// entered then, and every link into it, checked at least that), for a side trace its
    /// parent's floor and its own need. A side trace that needs more than its parent's floor
    /// checks it in its head. Set by `jit::compile` at installation.
    pub floor: Cell<(u32, u32)>,
    /// Whether a link jumps straight to this root's entry (`link_in`): its later widening no
    /// longer covers what those links checked.
    pub linked_in: Cell<bool>,
    /// What every jump into this root's entry guarantees (value-stack room, frames), when the
    /// entry's first bytes may be overwritten with a jump: no loop back edge lands in them.
    /// The engine then makes the links into a retired root leave at its entry or continue in
    /// its successor (docs/contracts/jit.md §10.5 "Retired roots"). `None` for a side trace
    /// or when a back edge lands there. Set by `jit::compile` at installation.
    pub entry_link: Cell<Option<(u32, u32)>>,
    /// Entries so far.
    pub entries: Cell<u64>,
    /// The parent exit of a side trace (`None` for a root trace).
    pub parent: Option<ParentExit>,
    /// Side traces retain their original root, even after a new root takes its anchor.
    /// A root has no reference to itself; links from parents to children use ids.
    pub(crate) tree_root: Option<Rc<Trace>>,
    /// True once links into this retired root have been cut to exit 0.
    pub(crate) entry_cut: Cell<bool>,
    /// Header words already checked by this trace on direct inlined guard edges.
    pub(crate) headers: core::cell::OnceCell<Box<[crate::record::header::Fact]>>,
    /// By exit number, whether the exit resumes at a `RETURN` or `RETURN_NONE` of the trace's
    /// code in the loop frame (filled at the first slow exit that asks).
    returns_at: core::cell::OnceCell<Box<[bool]>>,
    /// The side trace each exit links to (0: none), by exit number.
    pub linked: Vec<Cell<u32>>,
    /// Side-trace starts given up, by exit number.
    pub side_aborts: Vec<Cell<u8>>,
    /// The heap's allocation clock when each exit last turned hot (0: never), by exit number:
    /// where its next hot count starts (`Engine::start_side`'s pacing, [`TRIP_WINDOW_BYTES`]).
    ///
    /// [`TRIP_WINDOW_BYTES`]: crate::engine::TRIP_WINDOW_BYTES
    pub hot_clock: Vec<Cell<u64>>,
    /// Doublings of each exit's window earned by hot counts refused for spreading over more
    /// than their window, by exit number (`Engine`'s `widened_window`).
    pub hot_slow: Vec<Cell<u8>>,
    /// The heap's allocation clock when the trace was installed: where its exits' first hot
    /// counts start.
    pub installed_at: Cell<u64>,
    /// Entries counted by the engine's short-run rule (since the trace tree last grew).
    pub runs: Cell<u64>,
    /// Of those, the total modelled run time and the interpreter's estimated time for the
    /// same work, in picoseconds (`Engine::note_run`).
    pub window: Cell<(u64, u64)>,
    /// Measured entries since installation, and their total modelled run time in nanoseconds
    /// (the average run length a root recording asks for to unroll a short inner loop).
    pub timed: Cell<(u64, u64)>,
    /// The frame slot of a loop trace's iterator (its loop is a `for` whose latch is an
    /// `ITER_NEXT`), whose progress over a measured run counts the run's iterations; `None`
    /// for another loop. Found at the first measured entry.
    pub iter_slot: core::cell::OnceCell<Option<u16>>,
    /// The frame slots a root loop trace loads as `int` (typed `SLOAD`s), set by
    /// `jit::compile`: one that holds a big int at an exit back at the anchor retires the root,
    /// whose re-recording reads it as a wide int.
    pub int_slots: core::cell::OnceCell<Box<[u16]>>,
    /// The frame slots a root loop trace carries around its loop as a recurrence on
    /// themselves (accumulators), set by `jit::compile`: one that holds a value of another
    /// type than the trace loads when its type check's exit turns hot retires the root once
    /// for retraining.
    pub carried_slots: core::cell::OnceCell<Box<[CarriedSlot]>>,
    /// The frame slots whose type a root loop trace checks before its loop and before writing
    /// them (a loop's item: a typed `SLOAD`, or an `UNBOX` of an untyped one; not a slot of
    /// [`Self::carried_slots`]), set by `jit::compile`: when
    /// such a check's exit turns hot on a value of another type (the items of this run of the
    /// loop are floats, the recording's were ints), the root is retired once per anchor for
    /// retraining, as for [`Self::carried_slots`].
    pub item_slots: core::cell::OnceCell<Box<[CarriedSlot]>>,
    /// The fast-entry slot of a root trace (`None` for side traces): its `untimed` count is
    /// the entries still to run without timing (the trace proved itself), made by the
    /// anchor without calling the engine (docs/contracts/jit.md §10.7).
    pub slot: Option<Box<EntrySlot>>,
    /// The tail exit of a trace without `LOOP` (its last snapshot), set after installation.
    pub tail: Cell<Option<u32>>,
    /// The guarded destination of a tail link that polls, cleared if the link is cut.
    pub link_poll_target: Cell<Option<u32>>,
    /// The same-frame tail link now exits because its destination was blacklisted.
    pub(crate) tail_unlinked: Cell<bool>,
    /// Distinct side variants attached to this root, including ones whose links are now unpatched.
    pub(crate) side_sites: RefCell<Vec<SideSite>>,
    /// Total side installs (including replacements), which still occupy machine-code space.
    pub(crate) side_installs: Cell<usize>,
    /// Machine-code bytes installed by those side traces, including exit stubs.
    pub side_bytes: Cell<usize>,
    /// The stitch point a stitch-ended trace's tail leads to: the word after the call the
    /// interpreter makes (docs/contracts/jit.md §15), set once after installation.
    pub stitch: Cell<Option<u32>>,
    /// True when the trace's tail is its root frame's `RETURN` (a return continuation may be
    /// armed in the caller, docs/contracts/jit.md §14.1), set once after installation.
    pub returns: Cell<bool>,
    /// True when the trace's tail links back to its own start (up- or down-recursion) or into
    /// another trace, so a run may span other traces' work; cleared when that link is cut.
    pub self_link: Cell<bool>,
    /// True when that link is to the trace's own start (up- or down-recursion).
    pub recursive: Cell<bool>,
    /// The code of the caller's frame for a non-self return link (docs/contracts/jit.md
    /// §14.1), rooted by the engine even if no trace starts there. Set once after installation.
    pub tail_code: Cell<Option<Gc<Code>>>,
    /// For each resume pc of the root frame, the recorded work (IR instructions) before the
    /// last exit that resumes there, and the work of the whole trace: what an exit at that pc
    /// saved the interpreter (the engine's profitability rule), set once after installation.
    pub work: core::cell::OnceCell<Work>,
    /// The machine-code generation the trace belongs to (set at installation).
    pub generation: Rc<Generation>,
    /// Where its loop and data lie ([`CodeLayout`]).
    pub layout: core::cell::OnceCell<CodeLayout>,
    /// Its listing, kept when the run builds listings ([`crate::Engine::wants_listings`]) for
    /// crash reports (`crate::crash`).
    pub(crate) listing: core::cell::OnceCell<crate::listing::Listing>,
    /// The installed IR, before register allocation, when requested by `retain`.
    pub(crate) ir: core::cell::OnceCell<crate::ir::IrBuf>,
    /// The recorded IR before the loop optimisation, when requested by `retain`.
    pub(crate) plain: core::cell::OnceCell<crate::ir::IrBuf>,
    /// How the installed IR ends.
    pub(crate) link: core::cell::OnceCell<crate::record::Link>,
    /// Whether a plain loop's tail enters its own anchor through the frame.
    pub(crate) own_tail: Cell<bool>,
    /// The recorder's room, before a side trace or another link widens this root.
    pub(crate) recorded_extent: Cell<(u32, u32)>,
}

/// A frame slot whose type a root loop trace checks before its loop: one it carries around
/// its loop as a recurrence on itself ([`Trace::carried_slots`]) or another one it loads
/// there ([`Trace::item_slots`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CarriedSlot {
    /// The slot, relative to the loop frame's BASE.
    pub slot: u16,
    /// The type the trace's first load of the slot checks.
    pub loaded: crate::ir::IrType,
    /// The exit (= snapshot) of that check, in the loop frame: up to it the trace has not
    /// written the slot.
    pub exit: u32,
}

/// The exit a side trace grows from: trace `trace`, exit number `exit`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct ParentExit {
    /// The parent trace.
    pub trace: u32,
    /// Its exit (= snapshot) number.
    pub exit: u32,
}

/// One parent's guard specialized at a resume instruction and inlined-frame depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SideSite {
    /// Resume instruction address, distinguishing equal offsets in different inlinees.
    pub(crate) pc: usize,
    /// Inlined-frame depth, distinguishing recursive or unrolled callers.
    pub(crate) depth: usize,
    /// The guard owning this variant; replacing its link does not add a variant.
    pub(crate) parent: ParentExit,
}

/// A trace's recorded work ([`Trace::work`]): `(resume pc, work before it)` pairs sorted by
/// pc, and the whole trace's work, in IR instructions.
pub type Work = (Box<[(u32, u32)]>, u32);

impl Trace {
    pub(crate) fn fast_slot(&self, exitno: u32) -> Option<&FastSlot> {
        self.fast_slots.get()?.get(exitno as usize).filter(|slot| slot.tail.get() != 0)
    }

    /// Whether `exitno` is the tail of a root loop trace compiled without `LOOP` (and not
    /// `own_tail`): its side trace runs after its fast exit block restores the frame and
    /// checks polls, so the side trace has no head and links through `link_fast_tail`.
    pub(crate) fn is_plain_loop_tail(&self, exitno: u32) -> bool {
        self.parent.is_none()
            && self.kind == AnchorKind::Loop
            && !self.own_tail.get()
            && self.tail_code.get().is_none()
            && self.tail.get() == Some(exitno)
    }

    /// Whether exit `exitno` resumes at a `RETURN` or `RETURN_NONE` of the trace's code, with
    /// no inlined frames.
    pub(crate) fn resumes_at_return(&self, exitno: u32) -> bool {
        let returns = self.returns_at.get_or_init(|| {
            let canon = self.code.canon();
            self.snapshots
                .iter()
                .map(|snapshot| {
                    snapshot.frames.is_empty()
                        && canon.get(snapshot.pc as usize).is_some_and(|ins| {
                            matches!(ins.op(), Some(abi::Op::RETURN | abi::Op::RETURN_NONE))
                        })
                })
                .collect()
        });
        returns.get(exitno as usize).copied().unwrap_or(false)
    }

    /// The snapshot's exit kind, treating a cut link's poll as an ordinary guard exit.
    pub(crate) fn exit_kind(&self, exitno: usize) -> ExitKind {
        let kind = self.snapshots[exitno].kind;
        if kind == ExitKind::LinkPoll
            && self.tail_unlinked.get()
            && self.tail.get() == Some(exitno as u32)
        {
            ExitKind::Guard
        } else {
            kind
        }
    }

    pub(crate) fn rearm_exit(&self, exitno: u32, count: u32) {
        if let Some(slot) = self.fast_slot(exitno) {
            slot.counter.set(count);
        }
    }

    /// A trace anchored as `spec` whose machine code (`placed`) was committed at
    /// `[start, start + len)` and is entered at `entry`.
    pub fn new(
        id: u32,
        spec: TraceSpec,
        placed: Placed,
        entry: *const u8,
        start: *const u8,
        len: usize,
    ) -> Self {
        let max_top = placed
            .snapshots
            .iter()
            .map(|snapshot| {
                let frames = snapshot
                    .frames
                    .iter()
                    .map(|frame| frame.base_slot)
                    .max()
                    .unwrap_or(0);
                snapshot.top.max(frames)
            })
            .max()
            .unwrap_or(0);
        // A running exit pushes its generators as frames too (ADR 0117).
        let max_frames = placed
            .snapshots
            .iter()
            .map(|snapshot| {
                let generators = if snapshot.running() {
                    snapshot.generators.len()
                } else {
                    0
                };
                (snapshot.frames.len() + generators) as u32
            })
            .max()
            .unwrap_or(0);
        Self {
            id,
            code: spec.code,
            anchor: spec.anchor,
            kind: spec.kind,
            entry,
            start,
            len,
            exit_stubs: placed.exit_stubs,
            pending_fast: RefCell::new(placed.fast_exits),
            fast_slots: core::cell::OnceCell::new(),
            exit_counts: placed.snapshots.iter().map(|_| Cell::new(0)).collect(),
            linked: placed.snapshots.iter().map(|_| Cell::new(0)).collect(),
            side_aborts: placed.snapshots.iter().map(|_| Cell::new(0)).collect(),
            hot_clock: placed.snapshots.iter().map(|_| Cell::new(0)).collect(),
            hot_slow: placed.snapshots.iter().map(|_| Cell::new(0)).collect(),
            installed_at: Cell::new(0),
            snapshots: placed.snapshots,
            roots: placed.roots.into_boxed_slice(),
            constants_promoted: Cell::new(false),
            samples: placed.samples,
            fused: placed.fused,
            max_top: Cell::new(max_top),
            max_frames: Cell::new(max_frames),
            floor: Cell::new((0, 0)),
            linked_in: Cell::new(false),
            entry_link: Cell::new(None),
            entries: Cell::new(0),
            parent: None,
            tree_root: None,
            entry_cut: Cell::new(false),
            headers: core::cell::OnceCell::new(),
            returns_at: core::cell::OnceCell::new(),
            runs: Cell::new(0),
            window: Cell::new((0, 0)),
            timed: Cell::new((0, 0)),
            iter_slot: core::cell::OnceCell::new(),
            int_slots: core::cell::OnceCell::new(),
            carried_slots: core::cell::OnceCell::new(),
            item_slots: core::cell::OnceCell::new(),
            slot: None,
            tail: Cell::new(None),
            link_poll_target: Cell::new(None),
            tail_unlinked: Cell::new(false),
            side_sites: RefCell::default(),
            side_installs: Cell::new(0),
            side_bytes: Cell::new(0),
            stitch: Cell::new(None),
            returns: Cell::new(false),
            self_link: Cell::new(false),
            recursive: Cell::new(false),
            tail_code: Cell::new(None),
            work: core::cell::OnceCell::new(),
            generation: Rc::default(),
            layout: core::cell::OnceCell::new(),
            listing: core::cell::OnceCell::new(),
            ir: core::cell::OnceCell::new(),
            plain: core::cell::OnceCell::new(),
            link: core::cell::OnceCell::new(),
            own_tail: Cell::new(false),
            recorded_extent: Cell::new((0, 0)),
        }
    }

    /// The tree used for progress and profitability decisions at exits.
    pub(crate) fn root(&self) -> &Self {
        self.tree_root.as_deref().unwrap_or(self)
    }

    /// Heap constants embedded in the installed machine code.
    pub fn roots(&self) -> &[Value] {
        &self.roots
    }

    /// Reports strongly held constants. A minor promotes all ordinary objects it reaches
    /// from roots; the constants are immutable language values, never resizable GC buffers.
    /// Later minors need only the ordinary barriers on writes to those old objects. Majors
    /// (including their final rescan and verifier reports) always walk the whole slice.
    pub(crate) fn report_constants(&self, roots: &mut Roots<'_>) {
        if roots.kind() == CollectionKind::Minor {
            if self.constants_promoted.get() {
                return;
            }
            self.constants_promoted.set(true);
        }
        roots.values(&self.roots);
    }

    /// Reports the values the fused big-int regions' sites hold (every collection: they
    /// change with every run).
    pub(crate) fn report_fused(&self, roots: &mut Roots<'_>) {
        for site in &self.fused {
            site.0.report(roots);
        }
    }

    /// Raises the extent an entry checks to cover `top` slots and `frames` inlined frames
    /// the recording reached (frames without a snapshot of their own included).
    pub fn widen_extent(&self, top: u32, frames: u32) {
        self.max_top.set(self.max_top.get().max(top));
        self.max_frames.set(self.max_frames.get().max(frames));
        self.sync_slot();
    }

    /// The room and frames a link that jumps straight to this root's entry must check or
    /// guarantee: its room now (at least its floor; a side trace that needs more than its
    /// parent's floor checks it in its own head).
    pub fn link_in(&self) -> (u32, u32) {
        self.linked_in.set(true);
        (self.room(), self.max_frames.get())
    }

    /// Whether this root guarantees `need` (room, frames) at its start: widened for its later
    /// entries while no link into it relies on its room, else within its floor.
    pub fn covers(&self, need: (u32, u32)) -> bool {
        if self.linked_in.get() {
            let (top, frames) = self.floor.get();
            need.0 <= top && need.1 <= frames
        } else {
            self.widen_extent(need.0, need.1);
            true
        }
    }

    /// The value-stack slots from BASE an entry must have room for: the deepest snapshot or
    /// inlined frame, and for an entry trace its own frame and the next frame's header
    /// (`ENTER`'s check, which the trace's entry replaces).
    pub fn room(&self) -> u32 {
        let frame = match self.kind {
            AnchorKind::Entry => (self.code.framesize() + FRAME_HEADER_SLOTS) as u32,
            AnchorKind::Loop | AnchorKind::Stitch => 0,
        };
        self.max_top.get().max(frame)
    }

    /// Copies the room an entry checks into the fast-entry slot.
    pub fn sync_slot(&self) {
        if let Some(slot) = &self.slot {
            slot.extent.set(self.room());
            slot.frames.set(self.max_frames.get());
        }
    }

    /// The recorded work (IR instructions) an exit resuming at word `pc` of the root frame
    /// covered, or the whole trace's for other resume points.
    pub fn work_before(&self, pc: Option<u32>) -> u32 {
        let Some((exits, total)) = self.work.get() else {
            return 0;
        };
        pc.and_then(|pc| {
            exits
                .binary_search_by_key(&pc, |&(at, _)| at)
                .ok()
                .map(|index| exits[index].1)
        })
        .unwrap_or(*total)
    }

    /// Entries so far, through the engine and through the fast-entry slot.
    pub fn all_entries(&self) -> u64 {
        self.entries.get() + self.slot.as_ref().map_or(0, |slot| slot.entries.get())
    }

    /// Exits taken through exit `k`.
    pub fn exits(&self, k: usize) -> u32 {
        self.exit_counts.get(k).map_or(0, Cell::get)
    }
}

/// Slots of the penalty cache (LuaJIT `PENALTY_SLOTS`).
pub const PENALTY_SLOTS: usize = 64;
/// The hot count of an anchor after its first abort (LuaJIT `PENALTY_MIN`).
pub const PENALTY_MIN: u32 = 36 * 2;
/// Above this penalty the anchor is blacklisted (LuaJIT `PENALTY_MAX`).
pub const PENALTY_MAX: u32 = 60000;
/// Random bits added at each further abort (LuaJIT `PENALTY_RNDBITS`).
pub const PENALTY_RNDBITS: u32 = 4;

/// Why a trace start was given up (LuaJIT's `TraceError`, kept as a short text).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Abort(pub &'static str);

/// The outcome of [`Penalties::penalize`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Penalty {
    /// Re-arm the anchor's hot counter with this count.
    Rearm(u16),
    /// Never start a trace at this anchor again.
    Blacklist,
}

/// One penalty cache slot.
#[derive(Clone, Copy, Debug)]
struct PenaltySlot {
    /// The anchor's address (0: unused).
    anchor: usize,
    /// The current penalty.
    value: u16,
    /// The last abort.
    reason: Abort,
}

/// The penalty cache; see the module docs.
#[derive(Clone, Debug)]
pub struct Penalties {
    /// The slots.
    slots: [PenaltySlot; PENALTY_SLOTS],
    /// The slot the next new anchor takes (round robin).
    next: usize,
}

impl Default for Penalties {
    fn default() -> Self {
        Self::new()
    }
}

impl Penalties {
    /// An empty cache.
    pub const fn new() -> Self {
        Self {
            slots: [PenaltySlot {
                anchor: 0,
                value: 0,
                reason: Abort(""),
            }; PENALTY_SLOTS],
            next: 0,
        }
    }

    /// Records an abort at `anchor`; `random` supplies the random bits (LuaJIT's PRNG).
    pub fn penalize(&mut self, anchor: usize, reason: Abort, random: u64) -> Penalty {
        let index = if let Some(index) = self.slots.iter().position(|slot| slot.anchor == anchor) {
            let bits = (random & ((1 << PENALTY_RNDBITS) - 1)) as u32;
            let value = (u32::from(self.slots[index].value) << 1) + bits;
            if value > PENALTY_MAX {
                self.slots[index] = PenaltySlot {
                    anchor: 0,
                    value: 0,
                    reason,
                };
                return Penalty::Blacklist;
            }
            self.slots[index].value = value as u16;
            index
        } else {
            let index = self.next;
            self.next = (self.next + 1) % PENALTY_SLOTS;
            self.slots[index].anchor = anchor;
            self.slots[index].value = PENALTY_MIN as u16;
            index
        };
        self.slots[index].reason = reason;
        Penalty::Rearm(self.slots[index].value)
    }

    /// The last abort recorded for `anchor`, while it has a slot.
    pub fn reason(&self, anchor: usize) -> Option<Abort> {
        self.slots
            .iter()
            .find(|slot| slot.anchor == anchor && anchor != 0)
            .map(|slot| slot.reason)
    }

    /// Forgets the penalties of the anchors `keep` rejects (those of dead code objects).
    pub fn retain(&mut self, keep: impl Fn(usize) -> bool) {
        for slot in &mut self.slots {
            if slot.anchor != 0 && !keep(slot.anchor) {
                *slot = PenaltySlot { anchor: 0, value: 0, reason: Abort("") };
            }
        }
    }

    /// Forgets every penalty (a full flush).
    pub const fn clear(&mut self) {
        *self = Self::new();
    }
}

#[cfg(test)]
mod tests {
    use super::{Abort, PENALTY_MAX, PENALTY_MIN, PENALTY_SLOTS, Penalties, Penalty};

    #[test]
    fn penalties_double_until_the_anchor_is_blacklisted() {
        let mut cache = Penalties::new();
        let reason = Abort("NYI");
        assert_eq!(
            cache.penalize(0x1000, reason, 0),
            Penalty::Rearm(PENALTY_MIN as u16)
        );
        let mut expected = PENALTY_MIN;
        let mut aborts = 1;
        while let Penalty::Rearm(value) = cache.penalize(0x1000, reason, 0b1011) {
            expected = expected * 2 + 0b1011;
            assert_eq!(u32::from(value), expected);
            assert!(expected <= PENALTY_MAX);
            aborts += 1;
        }
        // 72 → 155 → 321 → … → 41,739 → blacklisted at the next doubling.
        assert_eq!(aborts, 10);
        assert_eq!(
            cache.reason(0x1000),
            None,
            "a blacklisted anchor leaves the cache"
        );
    }

    #[test]
    fn slots_are_reused_round_robin() {
        let mut cache = Penalties::new();
        for anchor in 1..=PENALTY_SLOTS {
            cache.penalize(anchor * 16, Abort("first"), 0);
        }
        assert_eq!(cache.reason(16), Some(Abort("first")));
        cache.penalize(0x9990, Abort("new"), 0);
        assert_eq!(cache.reason(16), None, "the oldest slot was taken over");
        assert_eq!(cache.reason(0x9990), Some(Abort("new")));
        cache.clear();
        assert_eq!(cache.reason(0x9990), None);
    }
}
