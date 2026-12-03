//! The interface between the interpreter and a JIT engine (PLAN-2 J1; docs/contracts/jit.md §10).
//!
//! `vm` cannot depend on the `jit` crate, so the interpreter talks to it through
//! [`JitEngine`], a trait object the interpreter owns (`VmThread::set_jit_engine`). Nothing on an
//! interpreter hot path reads it: the engine is consulted only out of line, by hot-counter
//! trips ([`crate::hot`]), by the `J*` anchor bytes ([`JLOOP`], [`JENTER`]) a compiled trace
//! patches into the execution copy, by quickening when it rewrites a patched instruction, by
//! the recording dispatch state, when tracing switches, by the collector's root scan and at
//! teardown. A thread without an engine (the default, `--jit=off`) never reaches any of them.
//!
//! **Ownership.** The engine is boxed per interpreter and stored as a raw pointer, so its methods
//! take `&self` and may be re-entered: a trace can run Python (`CALLG`), which can reach
//! another anchor or trip while the outer [`JitEngine::enter`] is still on the native stack.
//! Engines keep their state behind `Cell`/`RefCell` and never hold a borrow across a call
//! that can run Python or enter a trace.
//!
//! **Anchors.** A trace is entered through the opcode byte of its start instruction: a loop
//! header gets [`JLOOP`], a code object's `ENTER` gets [`JENTER`]; the operands stay
//! canonical. [`patch_anchor`] writes the byte and returns the one it replaced (the
//! *saved* byte, possibly a quickened form), which the engine keeps; [`unpatch_anchor`]
//! puts it back. In the threaded tables the anchor entries of `THREADED`, `COUNTING` and
//! `STRESS` (on a coin) enter the trace; `STEPPING`, `RECORDING` and `TRACING` run the saved
//! instruction, as the `match` driver does in its step and record modes.
//!
//! **Exit words.** [`JitEngine::enter`] returns [`NOT_ENTERED`] when it declined (the
//! saved instruction runs instead), [`EXIT_CONTINUE`] when the trace left at an instruction
//! boundary published in `(th.pc, th.base)`, [`EXIT_RAISE`] when an exception is pending at
//! the published `th.pc`, or any other word: an exit word of the driver (a returned value's
//! bits or `ERR`), which the driver returns as if a handler had left with it.

use core::any::Any;
use core::cell::{Cell, RefCell};
use core::hint::{cold_path, unlikely};

#[cfg(not(target_family = "wasm"))]
use abi::Handler;
use abi::{Ins, JIT_OPCODES, Op, Thread, Value};
use gc::{Liveness, Roots};
use objects::{Gc, PyResult};

use crate::code::Code;
#[cfg(not(target_family = "wasm"))]
use crate::code::running_code_at;
#[cfg(not(target_family = "wasm"))]
use crate::frame::note_top;
use crate::state::VmThread;

/// Inline JS async calls of traces (`jit::record::Recorder::push_eager_frame`).
pub use crate::call::eager_frame_binding;
pub use crate::ops::plain_call_starts_coroutine;
pub use crate::generator::{adopt_traced_eager, alloc_traced_eager};
pub use crate::js_runtime::asyncfn::{
    awaits_quietly, exact_promise_type, returns_quietly, traced_eager_returned,
    traced_eager_suspended,
};
pub use crate::dispatch::STEP_EXIT;
#[cfg(not(target_family = "wasm"))]
pub use crate::dispatch::{RUN_STOP, jit_resume, x2_jit_step};
/// Guarded JavaScript site actions used by the interpreter and baseline tier.
pub mod js_cache {
    pub use crate::ops::js_cache::{
        PrototypeMethod, TypedIndex, dense_array_hint, instance_hint, prototype_method_hint, string_slot_hint,
        typed_index_hint, varying_plain_entry,
    };
    pub use crate::ops::js_cache::{
        get_elem_hit, get_prop_hit, get_prop_polymorphic, getter_hit, load_method_hit, load_method_tiered, load_named_method,
        set_elem_hit, set_prop_hit,
    };
    pub use crate::ops::js_cache::{
        dict_data_bits, dict_data_entry, dict_getter_bits, dict_getter_entry, has_property_hit, length_hint,
        proto_getter_bits, proto_getter_entry,
        array_data_bits, literal_elem_hint, native_data_bits, native_data_entry, string_index_hint,
    };
    pub use crate::ops::js_cache::{MetadataField, TypedMemberHint, typed_member_hint};
    pub use crate::ops::js_cache::{ArrayMemberHint, ArraySlot, array_member_hint};
}
pub use crate::ops::js::{fast_binop as js_fast_binop, fast_unary as js_fast_unary};
pub use crate::ops::{
    AUX_LIST_APPEND, AUX_NO_SELF, CLASS_PY_INIT, NATIVE_FUNCTION, NATIVE_ISINSTANCE,
    NATIVE_JS_CONTROL, NATIVE_JS_NEW_CLASS, NATIVE_JS_CONSTRUCTOR_RESULT, NATIVE_JS_PRIVATE, NATIVE_JS_UNWRAP, NATIVE_LEN, NATIVE_ORD, private_cached, private_write_cached, isinstance_cached, method_leaf_site,
    native_cached, native_method_site,
};

pub use crate::ops::{AUX_ASYNC_NEXT, marked_async_next};
pub use crate::ops::{MATH_LEAF_OFFSET, compiled_method_leaf};
pub use crate::js_runtime::CompiledLeaf;

/// The quick-run dispatch table (`dispatch::QUICK_RUN`, the baseline tier's generic runs).
///
/// Each handler runs its instruction (the fast variant first, the generic one on a bail) and
/// continues with the next one while control stays in the same frame between the instruction
/// and the end word the caller passes as `dispatch`; then it publishes the boundary and leaves
/// with [`STEP_EXIT`] or a driver exit word.
#[cfg(not(target_family = "wasm"))]
pub fn quick_run_table() -> *const abi::Entry {
    crate::dispatch::QUICK_RUN.as_ptr()
}
pub use crate::record::{RecordSink, TextSink};

/// The anchor byte of a compiled loop: patched over a loop header (the first byte of
/// [`JIT_OPCODES`]).
pub const JLOOP: u8 = *JIT_OPCODES.start();
/// The anchor byte of a compiled function entry: patched over a code object's `ENTER`.
pub const JENTER: u8 = JLOOP + 1;
/// The anchor byte of a stitch point: patched over the instruction after a call where a
/// trace ended to let the interpreter make the call (docs/contracts/jit.md §15).
pub const JSTITCH: u8 = JLOOP + 2;
/// Interpreter entry into a baseline PC map. Compiled transfers already consult that
/// map; unlike [`JSTITCH`], this byte must not cause them to enter another activation.
pub const JBASE: u8 = JLOOP + 3;

/// [`JitEngine::enter`]: the trace left at the instruction boundary published in
/// `(th.pc, th.base)`; the driver continues there.
pub const EXIT_CONTINUE: u64 = STEP_EXIT;
/// [`JitEngine::enter`]: the engine declined; the anchor runs its saved instruction. Like
/// [`EXIT_RAISE`], no `Value` has these bits (tag 15 is reserved; `slow::BAIL`).
pub const NOT_ENTERED: u64 = u64::MAX - 3;
/// [`JitEngine::enter`]: an exception is pending, raised at the published `th.pc` in the
/// frame at `th.base`; the driver unwinds from there.
pub const EXIT_RAISE: u64 = u64::MAX - 4;
/// [`JitEngine::enter`]: a recording started at this anchor; the anchor runs again through
/// the thread's current dispatch table (the recording one), so the recorder sees it.
pub const RESTART: u64 = u64::MAX - 5;
/// A job-ending trace tail (docs/contracts/jit.md §15.1): the trace that ran last ended the
/// job of the job driver's frame (`generator::traced_job_awaits`/`traced_job_returns`) and
/// left what follows to the driver: the frame is uncounted and its slots are not written
/// back. Only `generator::run_job_traces` receives it, for the frame it names in
/// [`JitLocal::job_trace`].
pub const EXIT_JOB_ENDED: u64 = u64::MAX - 8;

/// A live generation's identity and activation count on one parked native stack.
pub type ParkedTraceEntries = (usize, u32);

/// JIT state owned by one stable thread attachment.
#[repr(C)]
pub struct JitLocal {
    /// Driver exit word from a baseline helper.
    pub baseline_word: Cell<u64>,
    /// The baseline stress generator, seeded on the first use.
    pub baseline_rng: Cell<u64>,
    /// Anchor whose next entry must interpret its saved instruction.
    pub decline_once: Cell<usize>,
    /// Anchor address and side trace to enter on the next attempt at that anchor.
    pub redirect: Cell<Option<(usize, u32)>>,
    /// Whether tracing or monitoring prevents trace entry on this thread.
    pub inhibited: Cell<bool>,
    /// Root trace ID of the measured activation, if one is in progress.
    pub measured: Cell<Option<u32>>,
    /// Slow trace exits used by the model, excluding exits taken while servicing polls.
    pub trace_exits: Cell<u64>,
    /// Unsink calls counted by the model.
    pub unsinks: Cell<u64>,
    /// Parked trace activations of the first live generation on this native stack.
    pub parked_trace: Cell<Option<ParkedTraceEntries>>,
    /// Parked activations when this native stack spans multiple live generations.
    pub parked_trace_overflow: RefCell<Vec<ParkedTraceEntries>>,
    /// Parked baseline activations on this native stack.
    pub parked_baseline: Cell<u32>,
    /// The engine's running trace activations ([`JitEngine::running_traces`]) when the
    /// current driver activation started (`frame::run_nested`): more now means a trace was
    /// entered in this activation and still runs.
    pub floor_running: Cell<u32>,
    /// Set while the job driver steps the `await` or `return` a continuation trace ended at
    /// (`generator::run_job_traces`): the step's `leave_job` clears it and leaves the next
    /// job to that loop.
    pub job_step: Cell<bool>,
    /// The job driver's frame whose continuation traces `generator::run_job_traces` is
    /// running (the one it entered and those their tails hand over to) and takes
    /// [`EXIT_JOB_ENDED`] for; null otherwise.
    pub job_trace: Cell<*mut Value>,
    /// One recorder-selected implementation for the next narrow CALL_METHOD.
    /// The function is rooted by the internal builtin registry.
    pub recorded_method: Cell<Option<(usize, Value)>>,
}

impl JitLocal {
    /// Offset of the baseline driver exit word from this block.
    pub const BASELINE_WORD_OFFSET: usize = core::mem::offset_of!(Self, baseline_word);

    /// A thread attachment with no JIT activity yet.
    pub const fn new() -> Self {
        Self {
            baseline_word: Cell::new(0),
            baseline_rng: Cell::new(0),
            decline_once: Cell::new(0),
            redirect: Cell::new(None),
            inhibited: Cell::new(false),
            measured: Cell::new(None),
            trace_exits: Cell::new(0),
            unsinks: Cell::new(0),
            parked_trace: Cell::new(None),
            parked_trace_overflow: RefCell::new(Vec::new()),
            parked_baseline: Cell::new(0),
            floor_running: Cell::new(0),
            job_step: Cell::new(false),
            job_trace: Cell::new(core::ptr::null_mut()),
            recorded_method: Cell::new(None),
        }
    }
}

impl Default for JitLocal {
    fn default() -> Self {
        Self::new()
    }
}

/// What a trace is anchored at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnchorKind {
    /// A loop header (an entry of `Code::loops`), patched with [`JLOOP`].
    Loop,
    /// A code object's entry (word 0, `ENTER`), patched with [`JENTER`].
    Entry,
    /// A stitch point: the instruction after a call, patched with [`JSTITCH`].
    Stitch,
}

impl AnchorKind {
    /// The anchor byte this kind patches.
    pub const fn byte(self) -> u8 {
        match self {
            Self::Loop => JLOOP,
            Self::Entry => JENTER,
            Self::Stitch => JSTITCH,
        }
    }
}

/// Whether dispatch must recover an instruction saved under a tier's anchor.
#[inline(always)]
pub const fn is_anchor(byte: u8) -> bool {
    byte >= JLOOP && byte <= JBASE
}

/// Whether a published baseline boundary needs the compiled ENTER or a restored body PC.
#[derive(Clone, Copy)]
pub enum BaselineEntry {
    /// Rust has bound a new JS frame but has not run its ENTER.
    NativeCall,
    /// A trace has already materialized the interpreter frame.
    TraceExit,
}

/// What the interpreter calls in a JIT engine; see the module docs.
pub trait JitEngine {
    /// A loop's hot counter tripped: the back edge at `latch` reached the header `header` of
    /// `code`, running in the frame at `base` (`th.pc`/`th.base` are published at the back
    /// edge). Not called while a `--record` text recording is configured.
    fn loop_trip(
        &self,
        vm: &mut VmThread,
        code: Gc<Code>,
        header: *const Ins,
        latch: *const Ins,
        base: *mut Value,
    );

    /// A code object's entry counter tripped: `ENTER` of `code` ran in the frame at `base`.
    fn entry_trip(&self, vm: &mut VmThread, code: Gc<Code>, base: *mut Value);

    /// Runs the trace anchored at `pc` (an anchor byte of the frame at `base`'s code, its
    /// instruction published as `th.pc`/`th.base`) and returns an exit word (module docs).
    ///
    /// # Safety
    /// `th` is the running thread; `pc` and `base` are as described, at an instruction
    /// boundary of a driver whose handlers may continue from any published boundary.
    unsafe fn enter(&self, th: *mut Thread, pc: *const Ins, base: *mut Value) -> u64;

    /// The instruction byte the anchor at `pc` replaced, while it is patched.
    fn saved_byte(&self, pc: *const Ins) -> Option<u8>;

    /// Quickening rewrote the instruction anchored at `pc` to `byte`: the engine keeps it as
    /// the saved byte (the anchor stays). False when `pc` is not an anchor of this engine.
    fn set_saved_byte(&self, pc: *const Ins, byte: u8) -> bool;

    /// The recorder the recording dispatch state reports to while the engine records a
    /// trace; `None` when it does not record.
    fn record_sink(&self) -> Option<&dyn RecordSink>;

    /// Tracing or monitoring switched on (`sys.settrace` & co.): stop entering traces and
    /// abort any recording.
    fn inhibit(&self, vm: &mut VmThread);

    /// Tracing and monitoring switched off: traces may be entered again.
    fn resume(&self, vm: &mut VmThread);

    /// Whether a compiled trace is on the current mutator's native stack.
    ///
    /// A native call from its interpreter step can have trace-only roots in machine
    /// registers and spills, despite the bytecode call window being published.
    fn has_running_trace(&self) -> bool;

    /// Trace activations running on any thread's native stack, parked ones included.
    fn running_traces(&self) -> u32;

    /// Reports the heap objects the engine's traces hold (constants embedded in machine code,
    /// the code objects they start in) as collector roots.
    ///
    /// In an `explicit` collection (`gc.collect()`) the constants may be held weakly
    /// ([`Self::sweep_weak`]).
    fn report_roots(&self, roots: &mut Roots<'_>, explicit: bool);
    /// How many value-stack slots above the high-water mark machine code may have written
    /// since the last collection without raising it (side-trace heads, docs/contracts/gc.md
    /// "G1 and the high-water mark"): each collection clears that many slots above the mark it
    /// finds ([`frame::report_stack`](crate::frame::report_stack)).
    fn stack_margin(&self) -> usize {
        0
    }

    /// Enters installed baseline code at a fresh callback's ENTER or a trace exit's
    /// saved instruction. `None` declines without executing guest code.
    ///
    /// # Safety
    /// `th` owns the complete published frame at its `pc` and `base`.
    unsafe fn resume_baseline(&self, _th: *mut Thread, _from: BaselineEntry) -> Option<u64> { None }

    /// Drops the traces whose weakly held constants died in the collection that `liveness`
    /// describes, before anything is freed; must not allocate or run Python.
    fn sweep_weak(&self, liveness: &Liveness<'_>);

    /// Drops every trace: unpatches every anchor and frees all machine code.
    fn flush(&self, vm: &mut VmThread);

    /// The last running trace entry made through an [`EntrySlot`] returned while a flush was
    /// pending: the engine frees its machine code now.
    fn release_pending(&self);

    /// Accounts for the executing thread's native activations just before it releases the GIL.
    fn park_thread(&self, _vm: &VmThread) {}

    /// Removes the newly executing thread's native activations from the parked totals.
    fn resume_thread(&self, _vm: &VmThread) {}

    /// Drops the activation counts of vanished threads after fork, leaving the survivor's live.
    fn after_fork_child(&self, _vm: &VmThread) {}

    /// Whether the engine records a trace now (a GIL hand-off waits for the recording to end,
    /// docs/design/threads.md §7.3).
    fn is_recording(&self) -> bool {
        false
    }

    /// Gives up the recording in progress, if any, as an abort for `reason`: the running
    /// thread releases the GIL while other threads exist (docs/design/threads.md §7.3). Called
    /// between instructions or from inside one, never from the recorder's own hooks.
    fn abort_recording(&self, _vm: &mut VmThread, _reason: &'static str) {}

    /// Delivers queued introspection events to the attached callbacks.
    fn service_introspect(&self, _vm: &mut VmThread) -> PyResult<()> {
        Ok(())
    }

    /// Whether trips may start recordings: off while the interpreter starts up (`site`, `os`,
    /// the encodings: [`crate::program::run`] turns it off before its start-up steps and on
    /// before the target), so traces of start-up code nobody runs again are not compiled.
    /// Engines that always record keep the default, which does nothing.
    fn set_recording_allowed(&self, _allowed: bool) {}

    /// The engine's tallies for traces anchored in `code` (`bun:jsc`'s compile counters).
    fn code_counters(&self, _code: Gc<Code>) -> CodeCounters {
        CodeCounters::default()
    }

    /// Active closed native loops rooted in `kernel` that inlined `callback`.
    fn callback_loop_coverage(&self, _kernel: Gc<Code>, _callback: Gc<Code>) -> CallbackLoopCoverage {
        CallbackLoopCoverage::default()
    }

    /// The engine as `Any`, for its own crate to reach its concrete type.
    fn as_any(&self) -> &dyn Any;
}

/// What a JIT engine did for traces anchored in one code object ([`JitEngine::code_counters`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CodeCounters {
    /// Traces installed (root and side traces).
    pub installed: u64,
    /// Recordings and installs given up.
    pub aborts: u64,
    /// Nanoseconds spent optimising, assembling and installing finished recordings.
    pub compile_nanos: u64,
}

/// [`JitEngine::code_counters`] of `vm`'s engine; zeros without one.
pub fn code_counters(vm: &VmThread, code: Gc<Code>) -> CodeCounters {
    vm.jit_engine_ptr().map_or_else(CodeCounters::default, |engine| {
        // SAFETY: a registered engine is a live box owned by `vm`'s interpreter.
        unsafe { engine.as_ref() }.code_counters(code)
    })
}

/// A point-in-time observation of the installed root loops that inlined a callback.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CallbackLoopCoverage {
    /// At least one such loop is active, even if it has not been entered yet.
    pub productive: bool,
    /// Total slow and fast native entries of those loops, not iterations. Can fall
    /// when a trace retires or the engine flushes.
    pub entries: u64,
}

/// [`JitEngine::callback_loop_coverage`] of `vm`'s engine; no coverage without one.
pub fn callback_loop_coverage(vm: &VmThread, kernel: Gc<Code>, callback: Gc<Code>) -> CallbackLoopCoverage {
    if vm.jit_local.inhibited.get() {
        return CallbackLoopCoverage::default();
    }
    vm.jit_engine_ptr().map_or_else(CallbackLoopCoverage::default, |engine| {
        // SAFETY: a registered engine is a live box owned by `vm`'s interpreter.
        unsafe { engine.as_ref() }.callback_loop_coverage(kernel, callback)
    })
}

/// [`JitEngine::set_recording_allowed`] of `vm`'s engine, if one is registered.
pub fn set_recording_allowed(vm: &VmThread, allowed: bool) {
    if let Some(engine) = vm.jit_engine_ptr() {
        // SAFETY: a registered engine is a live box owned by `vm`'s interpreter.
        unsafe { engine.as_ref() }.set_recording_allowed(allowed);
    }
}

/// The engine of `th`'s interpreter, if one is registered.
///
/// # Safety
/// `th` is a live `VmThread`'s thread; the engine lives until its interpreter is dropped or
/// its engine replaced, which the caller does not do while it uses the result.
#[inline]
pub unsafe fn engine<'a>(th: *mut Thread) -> Option<&'a dyn JitEngine> {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread_ref(th) };
    let engine = vm.jit_engine_ptr()?;
    // SAFETY: a registered engine is a live box owned by the interpreter (caller contract).
    Some(unsafe { &*engine.as_ptr() })
}

/// The machine-code entry a trace is called through (`jit::entry::x2_jit_enter`): thread,
/// BASE, trace entry, KBASE; returns an exit word.
pub type EnterFn = unsafe extern "C" fn(*mut Thread, *mut Value, *const u8, *const Value) -> u64;

/// What an anchor needs to enter its trace without calling the engine (docs/contracts/jit.md
/// §10.7); the engine owns it and keeps it at a fixed address while the code points at it
/// ([`Code::jit_slot`]).
#[repr(C)]
#[derive(Debug)]
pub struct EntrySlot {
    /// The anchor's address in the execution copy (slots of loop anchors are found by a hash
    /// of it, so a lookup checks it).
    pub pc: *const Ins,
    /// The trace's machine-code entry.
    pub mcode: *const u8,
    /// The entry trampoline.
    pub enter: EnterFn,
    /// Value-stack slots from BASE the trace may touch (an entry's frame and header
    /// included).
    pub extent: Cell<u32>,
    /// The most inlined frames the trace pushes.
    pub frames: Cell<u32>,
    /// Entries this slot may still make before the engine sees one again (0: every entry
    /// goes through [`JitEngine::enter`]).
    pub untimed: Cell<u32>,
    /// True for a function-entry anchor: the entry does `ENTER`'s work first.
    pub entry: bool,
    /// True for a trace slot: a local decline forces its saved instruction to run.
    pub trace: bool,
    /// Entries made through the slot.
    pub entries: Cell<u64>,
    /// The engine's count of trace entries on the native stack.
    pub running: *const Cell<u32>,
    /// The engine's "free machine code once nothing runs" flag.
    pub flush_pending: *const Cell<bool>,
    /// The direct entry the threaded anchor tail-calls with its own arguments, the slot in
    /// place of `pc` (`jit::entry::x2_jit_enter_direct`, docs/contracts/jit.md §10.7); `None`
    /// enters through [`Self::enter`].
    #[cfg(not(target_family = "wasm"))]
    pub direct: Option<Handler>,
}

/// Enters the trace anchored at `start` through its [`EntrySlot`].
///
/// `None` when the engine must decide (no slot, a timed, declined or stressed entry, no
/// room), else the trace's exit word ([`JitEngine::enter`]'s words but [`NOT_ENTERED`]).
///
/// # Safety
/// `th` is the running thread; `start` is an anchor byte of the frame at `base`, whose KBASE
/// is `kbase`, at an instruction boundary of a driver whose handlers may continue from any
/// published boundary.
#[cfg(not(target_family = "wasm"))]
#[inline]
pub unsafe fn fast_enter(
    th: *mut Thread,
    start: *const Ins,
    base: *mut Value,
    kbase: *const Value,
) -> Option<u64> {
    // SAFETY: caller contract.
    let slot = unsafe { claim(th, start, base, kbase) };
    if slot.is_null() {
        return None;
    }
    // SAFETY: a claimed slot is live, and the entry is prepared (`claim`).
    Some(unsafe { run_claimed(th, &*slot, base, kbase) })
}

/// Claims an entry of the trace anchored at `start` through its [`EntrySlot`].
///
/// Does the checks and bookkeeping of [`fast_enter`] (`ENTER`'s work for an entry anchor,
/// the published anchor) without running the trace. Null when the engine must decide.
///
/// # Safety
/// As [`fast_enter`]; a non-null result must be entered at once.
#[cfg(not(target_family = "wasm"))]
#[inline]
pub unsafe fn claim(
    th: *mut Thread,
    start: *const Ins,
    base: *mut Value,
    kbase: *const Value,
) -> *const EntrySlot {
    // SAFETY: caller contract: `kbase` belongs to the running code; a non-null slot pointer
    // is the engine's live slot (cleared before the slot is freed); `th` is the running
    // thread.
    unsafe {
        let code = running_code_at(kbase);
        let pointer = code.jit_slot(start);
        match pointer.as_ref() {
            Some(slot) if slot.try_claim(th, start, base, code) => pointer,
            _ => core::ptr::null(),
        }
    }
}

#[cfg(not(target_family = "wasm"))]
impl EntrySlot {
    /// Checks and prepares an entry after the caller has loaded this slot.
    ///
    /// # Safety
    /// As [`claim`]; this is a live slot of `code`, the code of the frame at `base`.
    #[inline]
    pub unsafe fn try_claim(
        &self,
        th: *mut Thread,
        start: *const Ins,
        base: *mut Value,
        code: Gc<Code>,
    ) -> bool {
        let left = self.untimed.get();
        if left == 0 || self.pc != start {
            return false;
        }
        // SAFETY: caller contract; nothing here can run Python or invalidate the slot.
        unsafe {
            if self.trace
                && VmThread::from_thread_ref(th).jit_local.decline_once.get() == start.addr()
            {
                return false;
            }
            let thread = &*th;
            if base.wrapping_add(self.extent.get() as usize) > thread.stack_end
                || thread.depth.saturating_add(self.frames.get()) > thread.recursion_limit()
            {
                cold_path();
                return false;
            }
            self.untimed.set(left - 1);
            self.entries.set(self.entries.get() + 1);
            if self.entry {
                enter_frame(th, code, base);
            }
            (*th).pc = start;
            (*th).base = base;
        }
        true
    }
}

/// Runs the trace of the claimed `slot` through its trampoline and returns its exit word.
///
/// # Safety
/// `slot` was just claimed ([`claim`]) for the frame at `base` (KBASE `kbase`) on the running
/// thread `th`.
#[cfg(not(target_family = "wasm"))]
#[inline]
pub unsafe fn run_claimed(
    th: *mut Thread,
    slot: &EntrySlot,
    base: *mut Value,
    kbase: *const Value,
) -> u64 {
    // SAFETY: caller contract; the engine's cells outlive its slots.
    unsafe {
        let (running, flush_pending) = (&*slot.running, &*slot.flush_pending);
        running.set(running.get() + 1);
        let word = (slot.enter)(th, base, slot.mcode, kbase);
        running.set(running.get() - 1);
        if running.get() == 0
            && unlikely(flush_pending.get())
            && let Some(engine) = engine(th)
        {
            engine.release_pending();
        }
        word
    }
}

/// `ENTER`'s work for the frame at `base` running `code` whose room the caller checked.
///
/// The high-water mark covers the frame and the non-parameter locals are `UNBOUND` (as
/// `ops::control::ENTER`; a function-entry trace starts after it).
///
/// # Safety
/// `th` is the running thread; `base + framesize` lies inside the value stack.
#[cfg(not(target_family = "wasm"))]
pub unsafe fn enter_frame(th: *mut Thread, code: Gc<Code>, base: *mut Value) {
    // SAFETY: caller contract.
    unsafe {
        note_top(&mut *th, base.add(code.framesize()));
        let start = code.clear_start();
        let first = base.add(start);
        for index in 0..code.nlocals().saturating_sub(start) {
            // As in the interpreter's ENTER: keep the stores inline rather than calling
            // memset_pattern16 for the non-parameter locals of every function entry.
            first.add(index).write_volatile(Value::UNBOUND);
        }
    }
}

/// Why [`patch_anchor`] refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PatchError {
    /// The offset is not a loop header, nor the restart point after a header `UNPACK` that
    /// `ITER_NEXT` fuses ([`AnchorKind::Loop`]), or not word 0 ([`AnchorKind::Entry`]).
    NotAnAnchor,
    /// The instruction is `WIDE`-prefixed.
    Wide,
    /// The code has not run yet (its entry is the lazy byte, `code::LAZY_ENTRY`).
    NotMaterialised,
    /// The instruction is already an anchor.
    AlreadyPatched,
    /// The instruction cannot carry an anchor (`YIELD`, `SEND`: their bodies read their own
    /// word in the execution copy).
    Unsupported,
}

/// Patches the anchor byte of `kind` over the instruction at word `offset` of `code`'s
/// execution copy and returns the byte it replaced (the saved byte).
///
/// The engine that patches must answer [`JitEngine::saved_byte`] for the anchor until it
/// calls [`unpatch_anchor`]; running code picks the anchor up at its next dispatch.
pub fn patch_anchor(code: Gc<Code>, offset: u32, kind: AnchorKind) -> Result<u8, PatchError> {
    let valid = match kind {
        AnchorKind::Loop => code.loops().contains(&offset) || fused_loop_start(code, offset),
        AnchorKind::Entry => offset == 0,
        // The engine arms the word after a call (an instruction start by construction).
        AnchorKind::Stitch => offset > 0,
    };
    if !valid {
        return Err(PatchError::NotAnAnchor);
    }
    patch_byte(code, offset, kind.byte())
}

/// Patches a baseline body, loop or return PC-map entry, never the `ENTER` word.
pub fn patch_baseline_anchor(code: Gc<Code>, offset: u32) -> Result<u8, PatchError> {
    if offset == 0 {
        return Err(PatchError::NotAnAnchor);
    }
    patch_byte(code, offset, JBASE)
}

/// Why the instruction at word `offset` of `code` can never carry an anchor, whatever runs
/// before: a `WIDE`-prefixed one, or a `YIELD` or `SEND`. `None` when it may. An engine asks
/// before it records a trace that would anchor there.
pub fn anchor_refused(code: Gc<Code>, offset: u32) -> Option<PatchError> {
    match code.canon().get(offset as usize)?.op() {
        Some(Op::WIDE | Op::WIDE32) => Some(PatchError::Wide),
        Some(Op::YIELD | Op::SEND) => Some(PatchError::Unsupported),
        _ => None,
    }
}

fn patch_byte(code: Gc<Code>, offset: u32, byte: u8) -> Result<u8, PatchError> {
    if offset as usize >= code.canon().len() {
        return Err(PatchError::NotAnAnchor);
    }
    if let Some(refused) = anchor_refused(code, offset) {
        return Err(refused);
    }
    let word = code.at(offset).cast_mut();
    // SAFETY: `offset` is an instruction start inside the execution copy (a loop header or
    // word 0), which lives as long as `code`.
    let current = unsafe { word.read() };
    let saved = current.op_byte();
    if saved == crate::code::LAZY_ENTRY {
        return Err(PatchError::NotMaterialised);
    }
    if JIT_OPCODES.contains(&saved) {
        return Err(PatchError::AlreadyPatched);
    }
    let patched = Ins::from_bits((current.bits() & !0xff) | u32::from(byte));
    // SAFETY: as above; the execution copy is mutable (quickening rewrites it the same way).
    unsafe { word.write(patched) };
    Ok(saved)
}

/// Whether `offset` is where a loop whose header is an `UNPACK` of the iteration item really
/// restarts: `ITER_NEXT` fuses that `UNPACK` and jumps past it (`ops::iter_cached`), so the
/// back edge, the hot counter and every later dispatch reach the word after the header.
fn fused_loop_start(code: Gc<Code>, offset: u32) -> bool {
    offset > 0
        && code.loops().contains(&(offset - 1))
        && code
            .canon()
            .get(offset as usize - 1)
            .is_some_and(|ins| ins.op() == Some(Op::UNPACK))
}

/// Restores `saved` (from [`patch_anchor`], or as the engine updated it since) over the
/// anchor at word `offset` of `code`'s execution copy. Nothing when no anchor is there.
pub fn unpatch_anchor(code: Gc<Code>, offset: u32, saved: u8) {
    if offset as usize >= code.canon().len() {
        return;
    }
    let word = code.at(offset).cast_mut();
    // SAFETY: `offset` is inside the execution copy, which lives as long as `code`.
    unsafe {
        let current = word.read();
        if is_anchor(current.op_byte()) {
            word.write(Ins::from_bits((current.bits() & !0xff) | u32::from(saved)));
        }
    }
}
