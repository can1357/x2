//! The event layer behind `sys.settrace`, `sys.setprofile` and `sys.monitoring`.
//!
//! # Mechanism
//!
//! Nothing in the normal dispatch tables checks for tracing. When the first tool or trace
//! function becomes active, [`VmThread::set_tracing`] makes every driver of the thread run
//! one instruction at a time and call [`before_instruction`] before each one; the unwinder
//! calls [`on_raise`], [`on_handled`] and [`on_unwind`]. Everything else is derived here
//! from the instruction about to run and the one the frame ran before it:
//!
//! - a **shadow stack** of the frames seen ([`TraceState`]): a frame base not on it is a new
//!   activation (`PY_START` at word 0, else `PY_RESUME`; `PY_THROW` when it appears in the
//!   unwinder first); `RETURN`/`RETURN_NONE` and `YIELD` emit `PY_RETURN`/`PY_YIELD` and pop
//!   it, as does `PY_UNWIND`;
//! - `LINE` when the instruction's line (position table) differs from the line of the
//!   previous instruction the frame ran (`ENTER` and `RESUME` have no line); the legacy
//!   `'line'` event also fires on a backward jump to the same line, as CPython's;
//! - `JUMP`, `BRANCH_LEFT`/`BRANCH_RIGHT` and `STOP_ITERATION` from the previous instruction's
//!   opcode and where control went (`ITER_NEXT` continuing is left, running out is right);
//! - `CALL` from the call instructions' operands, then `C_RETURN` at the frame's next
//!   instruction or `C_RAISE` in the unwinder when the callee was not a Python function or
//!   method;
//! - `INSTRUCTION` before every instruction, and once more at a call when the instruction
//!   after it starts another line: CPython follows a call with a result-consuming
//!   instruction of the call's line, where a debugger started inside the call stops.
//!
//! Callbacks run with event delivery off (`in_hook`), as CPython's. `sys.settrace` and
//! `sys.setprofile` are tools 7 and 6 of the same layer, translated to the legacy protocol
//! (the global function returns the local one, `f_trace`, `f_trace_lines`,
//! `f_trace_opcodes`). Offsets given to callbacks are `2 * word offset`, the `f_lasti` unit.
//!
//! # Roots
//!
//! [`TraceState`] and [`MonitoringSets`] hold no `Value` (G1). Values live in two Python
//! lists ([`Slot`]): the thread's (`sys.settrace`/`sys.setprofile` functions, shadow frame
//! objects, a pending call's callable), a per-thread state key; and the interpreter's
//! (`sys.monitoring` tool names and callbacks, `DISABLE`, `MISSING`, and the code objects
//! keyed in the local-event and `DISABLE` maps).
//!
//! # Threads
//!
//! As in CPython, the legacy trace and profile functions are per thread and `sys.monitoring`
//! is per interpreter: tool event sets live in [`MonitoringSets`] (`VmThread::monitoring`,
//! not swapped at a thread switch), whose generation a parked thread compares at its
//! switch-in ([`after_switch_in`]); `sys._settraceallthreads`/`_setprofileallthreads` write
//! every parked thread's function and adapter events directly.

use std::collections::{BTreeMap, BTreeSet};

use abi::{FUNC_SLOT, Ins, Op, Operands, Role, Thread, Value, Wide};
use compiler::{LiveSets, Location, Origin, Origins};
use objects::descr::{self, BoundMethod, NativeEntry};
use objects::list::{self, List};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, attribute, intern};

use crate::code::Code;
use crate::frame::header;
use crate::function::Function;
use crate::generator::{AnyGen, GenKind};
use crate::monitoring::{
    self, EVENT_COUNT, Event, PROFILE_TOOL, PUBLIC_TOOLS, TOOL_COUNT, TRACE_TOOL,
};
use crate::scratch::rooted;
use crate::state::VmThread;
use crate::{StateKey, traceback};

/// The thread's root list ([`Slot::is_shared`] false); a per-thread key.
static ROOTS: StateKey = StateKey::new("trace.roots");
/// The interpreter's root list ([`Slot::is_shared`] true).
static TOOLS: StateKey = StateKey::new("trace.tools");

/// No previous instruction in the frame (just entered, or after an exception or a jump).
const NO_PC: u32 = u32::MAX;

/// Thread root-list index of the first shadow frame's slots.
const SHADOW_BASE: usize = 3;
/// Length of the interpreter's root list.
const TOOLS_LEN: usize = 2 + PUBLIC_TOOLS + PUBLIC_TOOLS * EVENT_COUNT + 1;
/// Root-list slots per shadow frame: frame object, pending callable, pending first argument.
const SHADOW_SLOTS: usize = 3;

/// Events the `sys.settrace` adapter listens to.
const TRACE_EVENTS: u32 = Event::PyStart.bit()
    | Event::PyResume.bit()
    | Event::PyThrow.bit()
    | Event::PyReturn.bit()
    | Event::PyYield.bit()
    | Event::PyUnwind.bit()
    | Event::Raise.bit()
    | Event::StopIteration.bit()
    | Event::Line.bit()
    | Event::Instruction.bit();
/// Events the `sys.setprofile` adapter listens to (`CALL` brings `C_RETURN`/`C_RAISE`).
const PROFILE_EVENTS: u32 = Event::PyStart.bit()
    | Event::PyResume.bit()
    | Event::PyThrow.bit()
    | Event::PyReturn.bit()
    | Event::PyYield.bit()
    | Event::PyUnwind.bit()
    | Event::Call.bit();

/// A value in the thread's or the interpreter's root list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Slot {
    /// The `sys.settrace` function, or `None`.
    TraceFn,
    /// The `sys.setprofile` function, or `None`.
    ProfileFn,
    /// `sys.monitoring.DISABLE`.
    Disable,
    /// `sys.monitoring.MISSING`.
    Missing,
    /// The name of a claimed public tool, or `None`.
    ToolName(usize),
    /// A public tool's callback for an event (by bit index), or `None`.
    Callback(usize, usize),
    /// The list keeping code objects of the local-event and `DISABLE` maps alive.
    Codes,
    /// The frame object of a shadow frame, or `None`.
    Frame(usize),
    /// The callable of a shadow frame's pending non-Python call.
    PendingCallable(usize),
    /// The first argument of a shadow frame's pending non-Python call (`MISSING` if none).
    PendingArg(usize),
    /// What the generator frame that last returned under tracing returned: the value of the
    /// `StopIteration` its exhausted `for` loop reports.
    Returned,
}

impl Slot {
    /// True for the interpreter's slots (`sys.monitoring`), false for the thread's.
    const fn is_shared(self) -> bool {
        matches!(
            self,
            Self::Disable | Self::Missing | Self::ToolName(_) | Self::Callback(..) | Self::Codes
        )
    }

    /// The slot's index in its root list.
    const fn index(self) -> usize {
        match self {
            Self::TraceFn => 0,
            Self::ProfileFn => 1,
            Self::Returned => 2,
            Self::Disable => 0,
            Self::Missing => 1,
            Self::ToolName(tool) => 2 + tool,
            Self::Callback(tool, event) => 2 + PUBLIC_TOOLS + tool * EVENT_COUNT + event,
            Self::Codes => TOOLS_LEN - 1,
            Self::Frame(index) => SHADOW_BASE + index * SHADOW_SLOTS,
            Self::PendingCallable(index) => SHADOW_BASE + index * SHADOW_SLOTS + 1,
            Self::PendingArg(index) => SHADOW_BASE + index * SHADOW_SLOTS + 2,
        }
    }
}

/// A frame the event layer has seen enter (or found on the stack when tracing started).
#[derive(Clone, Copy, Debug)]
struct Shadow {
    /// The frame's `BASE`.
    base: *mut Value,
    /// Word offset of the last instruction it ran, or [`NO_PC`].
    prev_pc: u32,
    /// Line of the last instruction with a line it ran (0 before the first).
    prev_line: u32,
    /// A call of a callable that is not a Python function is in progress at `prev_pc`.
    pending: bool,
    /// Word offset of the last instruction that raised in the frame, a re-raise without a
    /// position aside, or [`NO_PC`]: CPython's cleanup handlers re-raise with the `lasti`
    /// they saved, so an exception leaving through one shows that instruction.
    raised: u32,
}

/// What the driver does after [`before_instruction`].
#[derive(Clone, Copy, Debug)]
pub enum Step {
    /// Run the instruction at this address of the same frame (the given one, or the target of
    /// an `f_lineno` jump).
    Run(*const Ins),
    /// A callback raised: the exception is pending, raised at the given instruction.
    Raise,
}

/// Per-thread tracing state, a field of [`VmThread`]; holds no `Value` (see the module docs).
#[derive(Debug)]
pub struct TraceState {
    /// Some tool has events: the drivers call [`before_instruction`].
    active: bool,
    /// A callback is running: no events are delivered.
    in_hook: bool,
    /// `f_trace` was assigned: frame objects of live frames are cached even when inactive.
    pin_frames: bool,
    /// Event sets of the legacy adapters, by `tool - PUBLIC_TOOLS` (the profile adapter, then
    /// the trace adapter); the public tools' sets are the interpreter's ([`MonitoringSets`]).
    adapters: [u32; TOOL_COUNT - PUBLIC_TOOLS],
    /// The [`MonitoringSets::generation`] `active` was last computed against.
    seen_generation: u64,
    /// `_settraceallthreads`/`_setprofileallthreads` changed `adapters` while the thread was
    /// parked: [`after_switch_in`] recomputes `active`.
    stale: bool,
    /// Stepping was turned on at a switch-in: the shadow stack is rebuilt before the first
    /// event ([`ensure_synced`]).
    unsynced: bool,
    /// The shadow frame stack, outermost first.
    frames: Vec<Shadow>,
    /// The event being delivered and its shadow frame (for the `f_lineno` setter).
    current: Option<(Event, usize)>,
    /// The word offset an `f_lineno` assignment asked to continue at.
    jump: Option<u32>,
    /// The `STOP_ITERATION` being delivered is one the legacy tracer reports.
    legacy_stop: bool,
    /// `sys.set_coroutine_origin_tracking_depth`: caller frames new coroutines record in
    /// `cr_origin` (0: off).
    coroutine_origin_depth: u32,
}

impl TraceState {
    /// The state of a thread that never traced.
    pub const fn new() -> Self {
        Self {
            active: false,
            in_hook: false,
            pin_frames: false,
            adapters: [0; TOOL_COUNT - PUBLIC_TOOLS],
            seen_generation: 0,
            stale: false,
            unsynced: false,
            frames: Vec::new(),
            current: None,
            jump: None,
            legacy_stop: false,
            coroutine_origin_depth: 0,
        }
    }

    /// True while some tool or trace function has events, so drivers step through
    /// [`before_instruction`].
    #[inline]
    pub const fn active(&self) -> bool {
        self.active
    }

    /// Where [`Self::active`] lives, for compiled code that must notice a tool switched on
    /// while it runs (a trace's array window, `js_runtime::window_observers`).
    pub const fn active_flag(&self) -> *const bool {
        &raw const self.active
    }
}

impl Default for TraceState {
    fn default() -> Self {
        Self::new()
    }
}

/// The interpreter's `sys.monitoring` event sets, a field of [`VmThread`] shared by its
/// threads (not swapped at a switch); holds no `Value`.
#[derive(Debug)]
pub struct MonitoringSets {
    /// Global event sets per public tool.
    global: [u32; PUBLIC_TOOLS],
    /// Local event sets per code object (keyed by the code's value bits) and public tool.
    local: BTreeMap<u64, [u32; PUBLIC_TOOLS]>,
    /// Locations a callback returned `DISABLE` for: (code bits, word offset, tool, event).
    disabled: BTreeSet<(u64, u32, u8, u8)>,
    /// Bumped by every change of `global` or `local`, so a parked thread knows at its
    /// switch-in whether to recompute whether it steps.
    generation: u64,
    /// CPython's global monitoring version, which C code passes to `PyMonitoring_EnterScope`:
    /// bumped when a public tool's global event set changes and by `restart_events()`.
    version: u64,
}

impl MonitoringSets {
    /// No tool has events.
    pub const fn new() -> Self {
        Self {
            global: [0; PUBLIC_TOOLS],
            local: BTreeMap::new(),
            disabled: BTreeSet::new(),
            generation: 0,
            version: 0,
        }
    }

    /// True while some public tool has global or local events.
    fn any(&self) -> bool {
        self.global.iter().any(|&events| events != 0)
            || self
                .local
                .values()
                .any(|sets| sets.iter().any(|&events| events != 0))
    }

    /// The global and local events of `tool` for the code keyed `key`.
    fn events(&self, tool: usize, key: u64) -> u32 {
        self.global[tool] | self.local.get(&key).map_or(0, |sets| sets[tool])
    }
}

impl Default for MonitoringSets {
    fn default() -> Self {
        Self::new()
    }
}

impl VmThread {
    /// True while `sys.settrace`, `sys.setprofile` or a `sys.monitoring` tool is active on this
    /// thread (fast paths that skip instructions or frames must then take the stepping path).
    #[inline]
    pub const fn tracing_active(&self) -> bool {
        self.local.trace.active()
    }

    /// The number of caller frames a new coroutine records as its `cr_origin`
    /// (`sys.get_coroutine_origin_tracking_depth()`); 0 when origin tracking is off.
    #[inline]
    pub const fn coroutine_origin_depth(&self) -> u32 {
        self.local.trace.coroutine_origin_depth
    }

    /// `sys.set_coroutine_origin_tracking_depth(depth)` for this thread (the caller checked
    /// `depth >= 0`).
    pub const fn set_coroutine_origin_depth(&mut self, depth: u32) {
        self.local.trace.coroutine_origin_depth = depth;
    }

    /// Turns event delivery to trace functions, profilers and `sys.monitoring` tools off
    /// (`suspended`) or back on, as while a trace callback runs; returns the previous state
    /// for the caller to restore. CPython's `PyThreadState_EnterTracing`/`LeaveTracing`, which
    /// `sys.audit` wraps around audit hooks.
    pub const fn suspend_events(&mut self, suspended: bool) -> bool {
        let previous = self.local.trace.in_hook;
        self.local.trace.in_hook = suspended;
        previous
    }
}

/// Creates the interpreter's root list (idempotent): `sys` calls it when it installs
/// `sys.monitoring`. Each thread's root list is made on first use ([`thread_roots`]).
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    if !vm.state(&TOOLS).is_unbound() {
        return Ok(());
    }
    let tools = list::from_slice(&mut vm.rt, &[Value::NONE; TOOLS_LEN])?;
    vm.set_state(&TOOLS, tools);
    let object = vm.rt.ty(BuiltinType::Object).value(&vm.rt);
    let disable = objects::call::call(&mut vm.rt, object, &[], Value::NONE)?;
    set_root(vm, Slot::Disable, disable);
    let missing = objects::call::call(&mut vm.rt, object, &[], Value::NONE)?;
    set_root(vm, Slot::Missing, missing);
    let codes = list::from_slice(&mut vm.rt, &[])?;
    set_root(vm, Slot::Codes, codes);
    Ok(())
}

/// The root list holding `slot`, if it exists yet.
fn roots(vm: &VmThread, slot: Slot) -> Option<Gc<List>> {
    let key = if slot.is_shared() { &TOOLS } else { &ROOTS };
    Gc::<List>::exact(vm.state(key))
}

/// The running thread's root list, made on first use.
fn thread_roots(vm: &mut VmThread) -> PyResult<Gc<List>> {
    if let Some(roots) = Gc::<List>::exact(vm.state(&ROOTS)) {
        return Ok(roots);
    }
    let roots = list::from_slice(&mut vm.rt, &[Value::NONE; SHADOW_BASE])?;
    vm.set_state(&ROOTS, roots);
    Ok(Gc::<List>::exact(roots).expect("a new list"))
}

/// The value in `slot` (`None` when unset).
pub(crate) fn root(vm: &VmThread, slot: Slot) -> Value {
    roots(vm, slot)
        .and_then(|roots| list::item_at(roots, slot.index()))
        .unwrap_or(Value::NONE)
}

/// Stores `value` in `slot`; the thread's list must exist for a value other than `None`
/// ([`thread_roots`]) and shadow slots must have been reserved ([`reserve`]).
pub(crate) fn set_root(vm: &mut VmThread, slot: Slot, value: Value) {
    let Some(roots) = roots(vm, slot) else {
        return;
    };
    let index = slot.index();
    if index < list::len(roots) {
        // SAFETY: `index` is below the list's length, checked just above.
        unsafe { list::set_item_unchecked(&vm.rt, roots, index, value) };
    }
}

/// Grows the thread's root list so `frames` shadow frames have slots.
fn reserve(vm: &mut VmThread, frames: usize) -> PyResult<()> {
    let roots = thread_roots(vm)?;
    while list::len(roots) < SHADOW_BASE + frames * SHADOW_SLOTS {
        list::append(&mut vm.rt, roots, Value::NONE)?;
    }
    Ok(())
}

/// Keeps `code` alive for as long as the interpreter's maps may name it.
fn keep_code(vm: &mut VmThread, code: Gc<Code>) -> PyResult<()> {
    let codes = Gc::<List>::exact(root(vm, Slot::Codes)).expect("installed code list");
    let value = code.value(&vm.rt);
    list::append(&mut vm.rt, codes, value)
}

/// The function a live frame runs.
fn function_of(base: *mut Value) -> Gc<Function> {
    // SAFETY: callers pass the base of a live frame, which has its header.
    Gc::<Function>::exact(unsafe { header(base, FUNC_SLOT) }).expect("frames hold functions")
}

/// The code a live frame runs.
fn code_of(base: *mut Value) -> Gc<Code> {
    function_of(base).code()
}

/// Map key of a code object.
fn code_key(vm: &VmThread, code: Gc<Code>) -> u64 {
    code.value(&vm.rt).to_bits()
}

/// Register `index` of the live frame at `base`.
const fn reg(base: *mut Value, index: usize) -> Value {
    // SAFETY: decoded operands of verified code name slots inside the live frame.
    unsafe { base.add(index).read() }
}

// ---------------------------------------------------------------------------------------
// Tool registrations (used by `sys.monitoring` and the legacy setters)
// ---------------------------------------------------------------------------------------

/// The global event set of `tool`: the interpreter's for a public tool, the running thread's
/// for a legacy adapter.
pub(crate) const fn global_events(vm: &VmThread, tool: usize) -> u32 {
    if tool < PUBLIC_TOOLS {
        vm.interpreter().monitoring.global[tool]
    } else {
        vm.local.trace.adapters[tool - PUBLIC_TOOLS]
    }
}

/// Replaces the global event set of `tool` and switches stepping on or off (other threads
/// follow at their next switch-in when `tool` is public).
pub(crate) fn set_global_events(vm: &mut VmThread, tool: usize, events: u32) {
    if tool < PUBLIC_TOOLS {
        let sets = &mut vm.shared_mut().monitoring;
        if sets.global[tool] != events {
            sets.version += 1;
        }
        sets.global[tool] = events;
        sets.generation += 1;
    } else {
        vm.local.trace.adapters[tool - PUBLIC_TOOLS] = events;
    }
    refresh(vm);
}

/// The local event set of public tool `tool` for `code`.
pub(crate) fn local_events(vm: &VmThread, code: Gc<Code>, tool: usize) -> u32 {
    vm.interpreter()
        .monitoring
        .local
        .get(&code_key(vm, code))
        .map_or(0, |events| events[tool])
}

/// Replaces the local event set of `tool` for `code`.
pub(crate) fn set_local_events(
    vm: &mut VmThread,
    code: Gc<Code>,
    tool: usize,
    events: u32,
) -> PyResult<()> {
    let key = code_key(vm, code);
    if !vm.interpreter().monitoring.local.contains_key(&key) {
        if events == 0 {
            return Ok(());
        }
        keep_code(vm, code)?;
        vm.shared_mut()
            .monitoring
            .local
            .insert(key, [0; PUBLIC_TOOLS]);
    }
    if let Some(sets) = vm.shared_mut().monitoring.local.get_mut(&key) {
        sets[tool] = events;
    }
    vm.shared_mut().monitoring.generation += 1;
    refresh(vm);
    Ok(())
}

/// Drops every local event of public tool `tool` (part of clearing the tool, which also
/// moves to a new [`monitoring_version`], as CPython's `_PyMonitoring_ClearToolId`).
pub(crate) fn clear_local_events(vm: &mut VmThread, tool: usize) {
    let sets = &mut vm.shared_mut().monitoring;
    for events in sets.local.values_mut() {
        events[tool] = 0;
    }
    sets.generation += 1;
    sets.version += 1;
    refresh(vm);
}

/// `sys.monitoring.restart_events()`: re-enables every `DISABLE`d location (and, through a
/// new [`monitoring_version`], every tool C code dropped from its `PyMonitoringState`s).
pub(crate) fn restart_events(vm: &mut VmThread) {
    let sets = &mut vm.shared_mut().monitoring;
    sets.disabled.clear();
    sets.version += 1;
}

/// The interpreter's monitoring version (CPython's `global_version`): C code refreshes the
/// `PyMonitoringState`s it keeps when this changes (`PyMonitoring_EnterScope`).
pub(crate) const fn monitoring_version(vm: &VmThread) -> u64 {
    vm.interpreter().monitoring.version
}

/// The public tools (bit per tool) whose global event set has any of `bits`.
pub(crate) fn global_tools(vm: &VmThread, bits: u32) -> u8 {
    let mut tools = 0;
    for (tool, &events) in vm.interpreter().monitoring.global.iter().enumerate() {
        if events & bits != 0 {
            tools |= 1 << tool;
        }
    }
    tools
}

/// Switches `event` off at word `offset` of `code` for `tool`.
pub(crate) fn disable_location(
    vm: &mut VmThread,
    code: Gc<Code>,
    offset: u32,
    tool: usize,
    event: Event,
) {
    if keep_code(vm, code).is_err() {
        // Without a root for the code the key could later name another code object.
        vm.rt.clear_exception();
        return;
    }
    let key = code_key(vm, code);
    vm.shared
        .get_mut()
        .monitoring
        .disabled
        .insert((key, offset, tool as u8, event as u8));
}

/// True when this thread has a legacy adapter or the interpreter a tool with events.
fn wants_events(vm: &VmThread) -> bool {
    vm.local.trace.adapters.iter().any(|&events| events != 0) || vm.interpreter().monitoring.any()
}

/// Brings the thread switched in up to date (`VmThread::activate_thread` calls it last):
/// `sys.monitoring` events another thread changed while it was parked, or a function
/// `_settraceallthreads`/`_setprofileallthreads` gave it, turn its stepping on or off.
/// Allocates nothing and runs no Python: the shadow stack is rebuilt before the first event
/// ([`ensure_synced`]).
pub(crate) fn after_switch_in(vm: &mut VmThread) {
    if vm.local.trace.seen_generation == vm.interpreter().monitoring.generation
        && !vm.local.trace.stale
    {
        return;
    }
    vm.local.trace.seen_generation = vm.interpreter().monitoring.generation;
    vm.local.trace.stale = false;
    let wanted = wants_events(vm);
    if wanted == vm.local.trace.active {
        return;
    }
    vm.local.trace.active = wanted;
    if wanted {
        vm.local.trace.unsynced = true;
    } else {
        vm.local.trace.unsynced = false;
        clear_shadow(vm, 0);
        vm.local.trace.pin_frames = false;
    }
    vm.set_tracing(wanted);
}

/// One execution's shadow frames, kept by its execution context while it is suspended
/// (ADR 0179): each execution of a thread has its own frames, so it has its own shadow stack.
#[derive(Debug, Default)]
pub(crate) struct ExecTrace {
    /// The shadow frames, outermost first.
    frames: Vec<Shadow>,
    /// Their root slots ([`SHADOW_SLOTS`] per frame): frame object, pending callable and
    /// argument. Reported by the context while it is suspended.
    values: Vec<Value>,
    /// Whether `frames` describe the execution's stack (stepping was on and synced when it was
    /// suspended, or it has not started yet); otherwise it is rebuilt before its next event.
    synced: bool,
}

impl ExecTrace {
    /// The shadow stack of an execution that has not started: no frames, and nothing to
    /// rebuild, so the events of its first frames are delivered.
    pub(crate) const fn fresh() -> Self {
        Self {
            frames: Vec::new(),
            values: Vec::new(),
            synced: true,
        }
    }

    /// Reports the frame objects and pending call values of the saved shadow frames.
    pub(crate) fn report(&self, roots: &mut gc::Roots<'_>) {
        roots.values(&self.values);
    }
}

/// Takes the running execution's shadow stack out of the thread's tracing state, for an
/// execution-context switch. Allocates nothing on the heap and runs no Python.
pub(crate) fn take_exec_trace(vm: &mut VmThread) -> ExecTrace {
    let frames = core::mem::take(&mut vm.local.trace.frames);
    let mut values = Vec::with_capacity(frames.len() * SHADOW_SLOTS);
    if let Some(roots) = roots(vm, Slot::Frame(0)) {
        for index in SHADOW_BASE..SHADOW_BASE + frames.len() * SHADOW_SLOTS {
            values.push(list::item_at(roots, index).unwrap_or(Value::NONE));
            if index < list::len(roots) {
                // SAFETY: `index` is below the list's length, checked just above.
                unsafe { list::set_item_unchecked(&vm.rt, roots, index, Value::NONE) };
            }
        }
    }
    let synced = vm.local.trace.active && !core::mem::replace(&mut vm.local.trace.unsynced, false);
    ExecTrace {
        frames,
        values,
        synced,
    }
}

/// Installs the shadow stack of the execution an execution-context switch resumes. One that
/// is out of date (taken while stepping was off, or not fitting the thread's root list) is
/// rebuilt before the next event instead. Allocates nothing on the heap and runs no Python.
pub(crate) fn restore_exec_trace(vm: &mut VmThread, saved: ExecTrace) {
    if !vm.local.trace.active {
        return;
    }
    let fits = roots(vm, Slot::Frame(0)).map_or(saved.values.is_empty(), |roots| {
        list::len(roots) >= SHADOW_BASE + saved.values.len()
    });
    if !saved.synced || !fits {
        vm.local.trace.unsynced = true;
        return;
    }
    if let Some(roots) = roots(vm, Slot::Frame(0)) {
        for (offset, &value) in saved.values.iter().enumerate() {
            // SAFETY: the list holds every saved slot, checked just above.
            unsafe { list::set_item_unchecked(&vm.rt, roots, SHADOW_BASE + offset, value) };
        }
    }
    vm.local.trace.frames = saved.frames;
}

/// Rebuilds the shadow stack of a thread whose stepping [`after_switch_in`] turned on, before
/// its first event.
fn ensure_synced(vm: &mut VmThread) -> PyResult<()> {
    if !vm.local.trace.unsynced {
        return Ok(());
    }
    vm.local.trace.unsynced = false;
    sync_shadow(vm)
}

/// Recomputes whether any tool has events and turns stepping on or off accordingly.
fn refresh(vm: &mut VmThread) {
    vm.local.trace.seen_generation = vm.interpreter().monitoring.generation;
    let wanted = wants_events(vm);
    if wanted == vm.local.trace.active {
        return;
    }
    vm.local.trace.active = wanted;
    vm.local.trace.unsynced = false;
    if wanted {
        if sync_shadow(vm).is_err() {
            vm.rt.clear_exception();
        }
    } else {
        clear_shadow(vm, 0);
        vm.local.trace.pin_frames = false;
    }
    vm.set_tracing(wanted);
}

/// Pops shadow frames down to `len`, clearing their root slots.
fn clear_shadow(vm: &mut VmThread, len: usize) {
    while vm.local.trace.frames.len() > len {
        let index = vm.local.trace.frames.len() - 1;
        set_root(vm, Slot::Frame(index), Value::NONE);
        set_root(vm, Slot::PendingCallable(index), Value::NONE);
        set_root(vm, Slot::PendingArg(index), Value::NONE);
        vm.local.trace.frames.pop();
    }
}

/// The live Python frames, outermost first: `(base, word offset)`.
fn live_frames(vm: &VmThread) -> Vec<(*mut Value, u32)> {
    let mut frames: Vec<_> = vm
        .python_frames()
        .map(|frame| (frame.base, frame.offset()))
        .collect();
    frames.reverse();
    frames
}

/// Makes the shadow stack match the frames on the stack while no instruction is observed:
/// keeps the common prefix (and the frame objects it holds) and adds the others, every
/// frame running at its current instruction (no events).
fn sync_shadow(vm: &mut VmThread) -> PyResult<()> {
    let live = live_frames(vm);
    let common = vm
        .local
        .trace
        .frames
        .iter()
        .zip(&live)
        .take_while(|(shadow, (base, _))| shadow.base == *base)
        .count();
    clear_shadow(vm, common);
    reserve(vm, live.len())?;
    for (index, &(base, offset)) in live.iter().enumerate() {
        let code = code_of(base);
        let offset = instruction_start(&code, offset);
        let shadow = Shadow {
            base,
            prev_pc: offset,
            prev_line: line_of(&code, offset),
            pending: false,
            raised: NO_PC,
        };
        // A kept frame's position is stale: it ran unobserved since it was last seen.
        if index < common {
            vm.local.trace.frames[index] = shadow;
        } else {
            vm.local.trace.frames.push(shadow);
        }
    }
    Ok(())
}

/// The start of the instruction holding word `offset` (a caller frame's PC is the X word of
/// the call it is in).
fn instruction_start(code: &Code, offset: u32) -> u32 {
    let mut start = 0;
    while let Some(decoded) = decode(code, start) {
        let next = start + decoded.len;
        if next > offset {
            break;
        }
        start = next;
    }
    start
}

/// The shadow index of the frame at `base`, searching from the innermost.
fn find(vm: &VmThread, base: *mut Value) -> Option<usize> {
    vm.local
        .trace
        .frames
        .iter()
        .rposition(|frame| frame.base == base)
}

// ---------------------------------------------------------------------------------------
// Instruction decoding
// ---------------------------------------------------------------------------------------

/// The canonical instruction at a word offset, with its operands and length in words.
#[derive(Clone, Copy, Debug)]
struct Decoded {
    op: Op,
    a: usize,
    b: usize,
    c: usize,
    /// Field D of an AD instruction.
    d: usize,
    len: u32,
}

/// Decodes the canonical (never quickened) instruction starting at word `offset`.
fn decode(code: &Code, offset: u32) -> Option<Decoded> {
    let canon = code.canon();
    let (core, wide, prefix) = Wide::split(canon.get(offset as usize..)?)?;
    let op = core.op()?;
    if let Some(wide) = wide {
        return Some(Decoded {
            op,
            a: wide.a(),
            b: wide.b(),
            c: wide.c(),
            d: wide.d(),
            len: (prefix + op.words()) as u32,
        });
    }
    Some(Decoded {
        op,
        a: core.a(),
        b: core.b(),
        c: core.c(),
        d: core.d(),
        len: op.words() as u32,
    })
}

/// True when `op` can transfer control (a jump operand or payload).
fn has_jump(op: Op) -> bool {
    let info = op.info();
    let operand = match info.operands {
        Operands::Abc { a, b, c } => a == Role::Jump || b == Role::Jump || c == Role::Jump,
        Operands::Ad { a, d } => a == Role::Jump || d == Role::Jump,
    };
    operand || info.x == Some(Role::Jump)
}

/// The word offset the jump of the instruction at `offset` targets (its D field or X word),
/// relative to the next instruction as encoded.
fn jump_target(code: &Code, offset: u32, decoded: Decoded) -> Option<u32> {
    let canon = code.canon();
    let (core, wide, prefix) = Wide::split(canon.get(offset as usize..)?)?;
    let core_at = offset as usize + prefix;
    let info = decoded.op.info();
    let displacement = if info.x == Some(Role::Jump) {
        canon.get(core_at + 1)?.x_displacement()
    } else if matches!(info.operands, Operands::Ad { d: Role::Jump, .. }) {
        wide.map_or_else(|| core.sd(), Wide::sd)
    } else {
        return None;
    };
    u32::try_from(i64::from(offset + decoded.len) + displacement as i64).ok()
}

/// The branches `BRANCH_LEFT`/`BRANCH_RIGHT` report, as `code.co_branches()` lists them.
///
/// Each is `(source, left, right)` word offsets. Left is the fall-through, except for a `for`
/// loop's `ITER_NEXT`, which continues the loop by jumping back.
pub fn branches(code: &Code) -> Vec<(u32, u32, u32)> {
    let mut found = Vec::new();
    let mut offset = 0;
    while let Some(decoded) = decode(code, offset) {
        let next = offset + decoded.len;
        let branch = has_jump(decoded.op)
            && !matches!(decoded.op, Op::JMP | Op::SEND | Op::TRY_COUNT_RANGE_BIT);
        if branch && let Some(target) = jump_target(code, offset, decoded) {
            if decoded.op == Op::ITER_NEXT {
                found.push((offset, target, next));
            } else {
                found.push((offset, next, target));
            }
        }
        offset = next;
    }
    found
}

/// The source line of the instruction at `offset` for line events: 0 for the prologue
/// (`ENTER`, `MAKE_CELL`, `RESUME`: CPython's code before `_co_firsttraceable` and its
/// `RESUME` start no line) and instructions without a position.
fn line_of(code: &Code, offset: u32) -> u32 {
    match decode(code, offset).map(|decoded| decoded.op) {
        Some(Op::ENTER | Op::MAKE_CELL | Op::RESUME) | None => 0,
        Some(_) => code.location(offset).line,
    }
}

/// An offset or line as an int.
fn small_int(value: u32) -> Value {
    Value::int(i64::from(value)).expect("code offsets fit an int")
}

// ---------------------------------------------------------------------------------------
// Driver and unwinder hooks
// ---------------------------------------------------------------------------------------

/// The tracing driver's hook before every instruction (D6).
///
/// Delivers the events due before the instruction at `pc` of the frame at `base` runs (see
/// the module docs) and says where to continue.
///
/// # Safety
/// `th` is a live `VmThread`'s thread with `th.pc == pc` and `th.base == base` published;
/// `base` is a live frame and `pc` an instruction start of its code.
pub unsafe fn before_instruction(th: *mut Thread, pc: *const Ins, base: *mut Value) -> Step {
    // SAFETY: caller contract; the driver holds no other borrow of the state between
    // instructions.
    let vm = unsafe { VmThread::from_thread(th) };
    if vm.local.trace.in_hook || !vm.local.trace.active {
        return Step::Run(pc);
    }
    if ensure_synced(vm).is_err() {
        return Step::Raise;
    }
    let code = code_of(base);
    // SAFETY: `pc` is an instruction start of this frame's code (caller contract).
    let offset = unsafe { code.pc_of(pc) };
    match instruction_events(vm, base, code, offset) {
        Ok(target) => Step::Run(code.at(target)),
        Err(_) => Step::Raise,
    }
}

/// True while shadow frame `index` still exists (a callback may have stopped tracing).
const fn alive(vm: &VmThread, index: usize) -> bool {
    vm.local.trace.active && index < vm.local.trace.frames.len()
}

/// The events before the instruction at `offset`; returns the offset to run.
fn instruction_events(
    vm: &mut VmThread,
    base: *mut Value,
    code: Gc<Code>,
    mut offset: u32,
) -> PyResult<u32> {
    let index = enter_frame(vm, base, &code, offset)?;
    loop {
        if !alive(vm, index) {
            return Ok(offset);
        }
        let shadow = vm.local.trace.frames[index];
        if shadow.pending {
            vm.local.trace.frames[index].pending = false;
            call_end(vm, index, Event::CReturn, shadow.prev_pc)?;
            if !alive(vm, index) {
                return Ok(offset);
            }
        }
        if shadow.prev_pc != NO_PC {
            transfer_events(vm, index, &code, shadow.prev_pc, offset)?;
            if !alive(vm, index) {
                return Ok(offset);
            }
        }
        let line = line_of(&code, offset);
        if shadow.prev_pc != NO_PC
            && line != 0
            && line != shadow.prev_line
            && decode(&code, shadow.prev_pc).is_some_and(|decoded| {
                matches!(
                    decoded.op,
                    Op::CALL | Op::CALL_KW | Op::CALL_METHOD | Op::CALL_EX
                )
            })
        {
            // CPython follows a call with an instruction of the call's line that consumes
            // the result (`POP_TOP`, a store, a test); x2's call writes its register
            // directly. The `INSTRUCTION` event that instruction gets (reported here at the
            // call, with the frame shown there) is what makes `breakpoint()` stop on its
            // own line.
            let resume = vm.rt.th.pc;
            vm.rt.th.pc = code.at(shadow.prev_pc);
            let delivered = emit(vm, Event::Instruction, index, shadow.prev_pc, &[]);
            vm.rt.th.pc = resume;
            delivered?;
            if !alive(vm, index) {
                return Ok(offset);
            }
        }
        let backward = shadow.prev_pc != NO_PC && offset <= shadow.prev_pc;
        vm.local.trace.frames[index].prev_pc = offset;
        if line != 0 {
            vm.local.trace.frames[index].prev_line = line;
            if line != shadow.prev_line {
                emit(vm, Event::Line, index, offset, &[small_int(line)])?;
            } else if backward {
                legacy_line(vm, index, offset)?;
            }
            if !alive(vm, index) {
                return Ok(offset);
            }
        } else if shadow.prev_pc != NO_PC
            && shadow.prev_line == 0
            && decode(&code, offset)
                .is_some_and(|decoded| matches!(decoded.op, Op::RETURN | Op::RETURN_NONE))
        {
            // The implicit return of an empty module sits on its prologue's line 0, a real
            // line in CPython, so it gets that line's event (pdb stops there).
            emit(vm, Event::Line, index, offset, &[small_int(0)])?;
            if !alive(vm, index) {
                return Ok(offset);
            }
        }
        if let Some(target) = vm.local.trace.jump.take() {
            offset = target;
            let frame = &mut vm.local.trace.frames[index];
            frame.prev_pc = NO_PC;
            frame.prev_line = line_of(&code, target);
            continue;
        }
        emit(vm, Event::Instruction, index, offset, &[])?;
        if !alive(vm, index) {
            return Ok(offset);
        }
        if let Some(decoded) = decode(&code, offset) {
            match decoded.op {
                Op::CALL | Op::CALL_KW | Op::CALL_METHOD | Op::CALL_EX => {
                    call_event(vm, index, base, offset, decoded)?;
                }
                Op::WITH_ENTER | Op::WITH_EXIT | Op::ASYNC_WITH_ENTER | Op::ASYNC_WITH_EXIT => {
                    with_call_event(vm, index, base, offset, decoded)?;
                }
                Op::RETURN | Op::RETURN_NONE => {
                    let value = if decoded.op == Op::RETURN {
                        reg(base, decoded.a)
                    } else {
                        Value::NONE
                    };
                    if code.is_resumable()
                        && AnyGen::downcast(reg(base, 0))
                            .is_some_and(|object| object.kind() == GenKind::Generator)
                    {
                        set_root(vm, Slot::Returned, value);
                    }
                    emit(vm, Event::PyReturn, index, offset, &[value])?;
                    if alive(vm, index) {
                        clear_shadow(vm, index);
                    }
                }
                Op::YIELD => {
                    emit(vm, Event::PyYield, index, offset, &[reg(base, decoded.a)])?;
                    // A jump from the yield's event abandons the yield: CPython continues at
                    // the new line instead of suspending.
                    if let Some(target) = vm.local.trace.jump.take()
                        && alive(vm, index)
                    {
                        offset = target;
                        let frame = &mut vm.local.trace.frames[index];
                        frame.prev_pc = NO_PC;
                        frame.prev_line = line_of(&code, target);
                        continue;
                    }
                    if alive(vm, index) {
                        clear_shadow(vm, index);
                    }
                }
                _ => {}
            }
        }
        return Ok(offset);
    }
}

/// Finds or pushes the shadow frame for `base` (delivering `PY_START`/`PY_RESUME` for a new
/// activation) and returns its index.
fn enter_frame(vm: &mut VmThread, base: *mut Value, code: &Code, offset: u32) -> PyResult<usize> {
    if let Some(index) = find(vm, base) {
        clear_shadow(vm, index + 1);
        return Ok(index);
    }
    let index = vm.local.trace.frames.len();
    reserve(vm, index + 1)?;
    let prev_line = if offset == 0 {
        0
    } else {
        line_of(code, offset - 1)
    };
    vm.local.trace.frames.push(Shadow {
        base,
        prev_pc: NO_PC,
        prev_line,
        pending: false,
        raised: NO_PC,
    });
    let event = if offset == 0 {
        Event::PyStart
    } else {
        Event::PyResume
    };
    emit(vm, event, index, offset, &[])?;
    Ok(index)
}

/// `JUMP`, `BRANCH_*` and `STOP_ITERATION` for the frame's previous instruction at `prev`,
/// which continued at `offset`. While they are delivered the frame shows `prev` (CPython
/// raises them inside that instruction), so `frame.f_lineno` is its line.
fn transfer_events(
    vm: &mut VmThread,
    index: usize,
    code: &Code,
    prev: u32,
    offset: u32,
) -> PyResult<()> {
    let resume = vm.rt.th.pc;
    vm.rt.th.pc = code.at(prev);
    let delivered = transfer_events_at(vm, index, code, prev, offset);
    vm.rt.th.pc = resume;
    delivered
}

/// The events of [`transfer_events`], with the frame published at `prev`.
fn transfer_events_at(
    vm: &mut VmThread,
    index: usize,
    code: &Code,
    prev: u32,
    offset: u32,
) -> PyResult<()> {
    let Some(decoded) = decode(code, prev) else {
        return Ok(());
    };
    // The counting probe always falls through when monitored; only the source
    // comprehension's branches and len call on that path are Python events.
    if decoded.op == Op::TRY_COUNT_RANGE_BIT || !has_jump(decoded.op) {
        return Ok(());
    }
    let fell_through = offset == prev + decoded.len;
    let base = vm.local.trace.frames[index].base;
    let destination = small_int(code.lasti(offset));
    match decoded.op {
        // A generated `JMP` without a position stands for no jump in CPython's layout.
        Op::JMP if code.location(prev) == Location::NONE => Ok(()),
        Op::JMP => emit(vm, Event::Jump, index, prev, &[destination]),
        Op::SEND => {
            // CPython reports only a generator or coroutine delegate's return (other
            // delegates, an `async_generator_asend` included, finish without an event).
            let generator = AnyGen::downcast(reg(base, decoded.b))
                .is_some_and(|object| object.kind() != GenKind::AsyncGenerator);
            if fell_through || !generator {
                return Ok(());
            }
            stop_iteration(vm, index, prev, reg(base, decoded.a), true)
        }
        Op::ITER_NEXT => {
            if code.twin_original().is_some() {
                if let Some((cp_is_left, cp_dst)) = code.twin_branch_event(prev, !fell_through) {
                    let event = if cp_is_left {
                        Event::BranchLeft
                    } else {
                        Event::BranchRight
                    };
                    emit(vm, event, index, prev, &[small_int(cp_dst)])?;
                }
                if !fell_through {
                    return Ok(());
                }
            } else if !fell_through {
                return emit(vm, Event::BranchLeft, index, prev, &[destination]);
            } else {
                emit(vm, Event::BranchRight, index, prev, &[destination])?;
            }
            let generator = AnyGen::downcast(reg(base, decoded.b))
                .is_some_and(|object| object.kind() == GenKind::Generator);
            // `StopIteration(value)` with the generator's return value; the legacy tracer
            // sees it as an `'exception'` only when that value is not `None` (CPython).
            let returned = root(vm, Slot::Returned);
            set_root(vm, Slot::Returned, Value::NONE);
            if generator && alive(vm, index) {
                stop_iteration(vm, index, prev, returned, !returned.is_none())?;
            }
            Ok(())
        }
        _ => {
            if code.twin_original().is_some() {
                let Some((cp_is_left, cp_dst)) = code.twin_branch_event(prev, fell_through) else {
                    return Ok(());
                };
                let event = if cp_is_left {
                    Event::BranchLeft
                } else {
                    Event::BranchRight
                };
                return emit(vm, event, index, prev, &[small_int(cp_dst)]);
            }
            let event = if fell_through {
                Event::BranchLeft
            } else {
                Event::BranchRight
            };
            emit(vm, event, index, prev, &[destination])
        }
    }
}

/// `STOP_ITERATION` at `offset` for a generator that returned `value` into its consumer
/// (`SEND`, or an exhausted `for` loop); with `legacy` the legacy tracer reports it as an
/// `'exception'` event.
fn stop_iteration(
    vm: &mut VmThread,
    index: usize,
    offset: u32,
    value: Value,
    legacy: bool,
) -> PyResult<()> {
    let code = code_of(vm.local.trace.frames[index].base);
    if tools_for(vm, Event::StopIteration, code) == 0 {
        return Ok(());
    }
    let class = vm.rt.ty(BuiltinType::StopIteration).value(&vm.rt);
    let one = [value];
    let args = if value.is_none() { &one[..0] } else { &one[..] };
    let exception = objects::call::call(&mut vm.rt, class, args, Value::NONE)?;
    rooted(vm, 1, |vm, slots| {
        slots.set(0, exception);
        vm.local.trace.legacy_stop = legacy;
        let result = emit(vm, Event::StopIteration, index, offset, &[exception]);
        vm.local.trace.legacy_stop = false;
        result
    })
}

/// `CALL` for the call instruction at `offset`; remembers a non-Python callee for
/// `C_RETURN`/`C_RAISE`.
fn call_event(
    vm: &mut VmThread,
    index: usize,
    base: *mut Value,
    offset: u32,
    decoded: Decoded,
) -> PyResult<()> {
    let missing = root(vm, Slot::Missing);
    let (b, count) = (decoded.b, decoded.c);
    let callable = reg(base, b - 2);
    let first = match decoded.op {
        Op::CALL_METHOD => {
            let receiver = reg(base, b);
            if !receiver.is_no_self() {
                receiver
            } else if count > 0 {
                reg(base, b + 1)
            } else {
                missing
            }
        }
        Op::CALL_EX => {
            let packed = reg(base, decoded.c);
            if let Some(items) = Gc::<Tuple>::exact(packed) {
                if tuple::len(items) > 0 {
                    tuple::item(items, 0)
                } else {
                    missing
                }
            } else if let Some(items) = Gc::<List>::exact(packed) {
                list::item_at(items, 0).unwrap_or(missing)
            } else {
                missing
            }
        }
        _ if count > 0 => reg(base, b),
        _ => missing,
    };
    // `C_RETURN`/`C_RAISE` follow only a call some tool saw: a tool switched on by the call
    // itself (`sys.setprofile(f)`) gets no `c_return` for it, as in CPython.
    let watched = tools_for(vm, Event::Call, code_of(base)) != 0;
    emit(vm, Event::Call, index, offset, &[callable, first])?;
    if watched && alive(vm, index) && !is_python_callable(callable) {
        set_root(vm, Slot::PendingCallable(index), callable);
        set_root(vm, Slot::PendingArg(index), first);
        vm.local.trace.frames[index].pending = true;
    }
    Ok(())
}

/// `CALL` for the context-manager method a `with` or `async with` calls (CPython's
/// `LOAD_SPECIAL` + `CALL`): `__enter__`/`__aenter__` at entry, `__exit__`/`__aexit__` on the
/// normal exit path (the exceptional path calls it without an event, as CPython's
/// `WITH_EXCEPT_START` does). The callable is the type's attribute and the first argument
/// the manager, as CPython reports them; `C_RETURN`/`C_RAISE` follow as for other calls.
fn with_call_event(
    vm: &mut VmThread,
    index: usize,
    base: *mut Value,
    offset: u32,
    decoded: Decoded,
) -> PyResult<()> {
    if tools_for(vm, Event::Call, code_of(base)) == 0 {
        return Ok(());
    }
    let (manager, special) = match decoded.op {
        Op::WITH_ENTER | Op::ASYNC_WITH_ENTER => {
            let special = if decoded.op == Op::WITH_ENTER {
                objects::Slot::Enter
            } else {
                objects::Slot::AEnter
            };
            (reg(base, decoded.d), special)
        }
        _ => {
            if !reg(base, decoded.c).is_none() {
                return Ok(());
            }
            // The exit register holds the bound method: its `__self__` is the manager.
            let self_name = intern::intern_static(&mut vm.rt, "__self__")?;
            let Some(manager) =
                attribute::getattr_opt(&mut vm.rt, reg(base, decoded.b), self_name)?
            else {
                return Ok(());
            };
            let special = if decoded.op == Op::WITH_EXIT {
                objects::Slot::Exit
            } else {
                objects::Slot::AExit
            };
            (manager, special)
        }
    };
    let Some(callable) = vm.rt.type_of(manager).slot(special) else {
        return Ok(());
    };
    emit(vm, Event::Call, index, offset, &[callable, manager])?;
    if alive(vm, index) && !is_python_callable(callable) {
        set_root(vm, Slot::PendingCallable(index), callable);
        set_root(vm, Slot::PendingArg(index), manager);
        vm.local.trace.frames[index].pending = true;
    }
    Ok(())
}

/// CPython's test for `C_RETURN`/`C_RAISE`: neither a Python function nor a bound method.
fn is_python_callable(callable: Value) -> bool {
    Gc::<Function>::exact(callable).is_some() || Gc::<BoundMethod>::downcast(callable).is_some()
}

/// `C_RETURN` or `C_RAISE` for shadow frame `index`'s pending call at `offset`.
fn call_end(vm: &mut VmThread, index: usize, event: Event, offset: u32) -> PyResult<()> {
    let callable = root(vm, Slot::PendingCallable(index));
    let first = root(vm, Slot::PendingArg(index));
    // The slots stay set (rooting both) until the event is delivered.
    let result = emit(vm, event, index, offset, &[callable, first]);
    if index < vm.local.trace.frames.len() {
        set_root(vm, Slot::PendingCallable(index), Value::NONE);
        set_root(vm, Slot::PendingArg(index), Value::NONE);
    }
    result
}

/// Runs `body` with the pending exception taken out (and rooted), then makes it pending
/// again. Returns false when `body` raised: its exception is then pending instead.
fn with_pending(
    vm: &mut VmThread,
    body: impl FnOnce(&mut VmThread, Value) -> PyResult<()>,
) -> bool {
    let last = vm.last_annotated();
    let exception = vm.rt.take_exception();
    let result = rooted(vm, 2, |vm, slots| {
        slots.set(0, exception);
        slots.set(1, last);
        body(vm, exception)
    });
    if result.is_err() {
        return false;
    }
    let _ = vm.rt.raise_value(exception);
    vm.set_last_annotated(last);
    true
}

/// The unwinder's hook when an exception is raised in, re-raised in or propagates into a frame.
///
/// For the frame at `base` (word offset `pc`) it delivers `PY_THROW` (a generator resumed by
/// `throw()`), `C_RAISE`, then `RAISE` or `RERAISE`. A callback that raises replaces the
/// pending exception.
pub fn on_raise(vm: &mut VmThread, base: *mut Value, pc: u32, reraise: bool) {
    if vm.local.trace.in_hook || !vm.local.trace.active {
        return;
    }
    let _ = vm.rt.exception_value();
    with_pending(vm, |vm, exception| {
        ensure_synced(vm)?;
        let index = if let Some(index) = find(vm, base) {
            clear_shadow(vm, index + 1);
            index
        } else {
            let index = vm.local.trace.frames.len();
            reserve(vm, index + 1)?;
            let line = line_of(&code_of(base), pc);
            vm.local.trace.frames.push(Shadow {
                base,
                prev_pc: pc,
                prev_line: line,
                pending: false,
                raised: NO_PC,
            });
            emit(vm, Event::PyThrow, index, pc, &[exception])?;
            index
        };
        if !alive(vm, index) {
            return Ok(());
        }
        if vm.local.trace.frames[index].pending {
            vm.local.trace.frames[index].pending = false;
            call_end(vm, index, Event::CRaise, pc)?;
            if !alive(vm, index) {
                return Ok(());
            }
        }
        if !reraise || line_of(&code_of(base), pc) != 0 {
            vm.local.trace.frames[index].raised = pc;
        }
        let event = if reraise {
            Event::Reraise
        } else {
            Event::Raise
        };
        emit(vm, event, index, pc, &[exception])
    });
}

/// The unwinder's hook when a handler of the frame at `base` takes the pending exception.
///
/// Delivers `EXCEPTION_HANDLED` for the exception raised at word offset `pc`. False when a
/// callback raised (its exception is pending; unwinding continues from `pc`).
pub fn on_handled(vm: &mut VmThread, base: *mut Value, pc: u32) -> bool {
    if vm.local.trace.in_hook || !vm.local.trace.active {
        return true;
    }
    let _ = vm.rt.exception_value();
    with_pending(vm, |vm, exception| {
        ensure_synced(vm)?;
        let Some(index) = find(vm, base) else {
            return Ok(());
        };
        let frame = &mut vm.local.trace.frames[index];
        frame.prev_pc = NO_PC;
        frame.pending = false;
        emit(vm, Event::ExceptionHandled, index, pc, &[exception])
    })
}

/// The unwinder's hook when the pending exception leaves the frame at `base` (word offset
/// `pc`): `PY_UNWIND`, then the frame leaves the shadow stack.
pub fn on_unwind(vm: &mut VmThread, base: *mut Value, pc: u32) {
    if vm.local.trace.in_hook || !vm.local.trace.active {
        return;
    }
    let _ = vm.rt.exception_value();
    with_pending(vm, |vm, exception| {
        ensure_synced(vm)?;
        let Some(index) = find(vm, base) else {
            return Ok(());
        };
        // Leaving through generated cleanup (no position), the frame shows the instruction
        // that raised, as CPython's `RERAISE` restoring the saved `lasti`.
        let raised = vm.local.trace.frames[index].raised;
        let at = if raised != NO_PC && line_of(&code_of(base), pc) == 0 {
            raised
        } else {
            pc
        };
        let result = emit(vm, Event::PyUnwind, index, at, &[exception]);
        if vm.local.trace.active {
            clear_shadow(vm, index.min(vm.local.trace.frames.len()));
        }
        result
    });
}

// ---------------------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------------------

/// The tools (bit per tool) with `event` enabled for `code`, globally or locally.
fn tools_for(vm: &VmThread, event: Event, code: Gc<Code>) -> u8 {
    let bit = match event {
        Event::CReturn | Event::CRaise => Event::Call.bit(),
        _ => event.bit(),
    };
    let key = code_key(vm, code);
    let mut tools = 0;
    for tool in 0..TOOL_COUNT {
        let events = if tool < PUBLIC_TOOLS {
            vm.interpreter().monitoring.events(tool, key)
        } else {
            vm.local.trace.adapters[tool - PUBLIC_TOOLS]
        };
        if events & bit != 0 {
            tools |= 1 << tool;
        }
    }
    tools
}

/// Calls `callback(*args)` with event delivery off.
pub(crate) fn call_hook(vm: &mut VmThread, callback: Value, args: &[Value]) -> PyResult<Value> {
    let outer = vm.local.trace.in_hook;
    vm.local.trace.in_hook = true;
    let result = objects::call::call(&mut vm.rt, callback, args, Value::NONE);
    vm.local.trace.in_hook = outer;
    result
}

/// Delivers `event` at word `offset` of shadow frame `index` to every tool that wants it,
/// highest tool first (the trace adapter, the profile adapter, then tools 5 to 0). `extra`
/// are the event's arguments after the code object and offset (for `LINE`: the line).
fn emit(
    vm: &mut VmThread,
    event: Event,
    index: usize,
    offset: u32,
    extra: &[Value],
) -> PyResult<()> {
    let code = code_of(vm.local.trace.frames[index].base);
    let tools = tools_for(vm, event, code);
    if tools == 0 {
        return Ok(());
    }
    let outer = vm.local.trace.current.replace((event, index));
    // A running generator's frame object reads its position from the published PC: while
    // `PY_RESUME` is delivered it shows the suspending `YIELD`, as CPython's frame shows the
    // yield's line at a resume ([`frame_offset`]), and while `PY_UNWIND` is the instruction
    // that raised ([`on_unwind`]).
    let resumed = matches!(event, Event::PyResume | Event::PyUnwind)
        && vm.local.trace.frames[index].base == vm.rt.th.base;
    let published = vm.rt.th.pc;
    if resumed {
        vm.rt.th.pc = code.at(frame_offset(vm, index, event, offset));
    }
    let result = deliver(vm, tools, event, index, code, offset, extra);
    if resumed {
        vm.rt.th.pc = published;
    }
    vm.local.trace.current = outer;
    result
}

/// The loop of [`emit`].
fn deliver(
    vm: &mut VmThread,
    tools: u8,
    event: Event,
    index: usize,
    code: Gc<Code>,
    offset: u32,
    extra: &[Value],
) -> PyResult<()> {
    let key = code_key(vm, code);
    for tool in (0..TOOL_COUNT).rev() {
        if tools & (1 << tool) == 0 || !alive(vm, index) {
            continue;
        }
        if vm
            .interpreter()
            .monitoring
            .disabled
            .contains(&(key, offset, tool as u8, event as u8))
        {
            continue;
        }
        match tool {
            TRACE_TOOL => legacy_trace(vm, event, index, offset, extra)?,
            PROFILE_TOOL => legacy_profile(vm, event, index, offset, extra)?,
            _ => {
                let code_value = code.value(&vm.rt);
                let mut args = [Value::NONE; 4];
                args[0] = code_value;
                let used = if event == Event::Line {
                    args[1] = extra[0];
                    2
                } else {
                    let byte_offset = if code.twin_original().is_some() {
                        match event {
                            Event::PyStart => code.entry_lasti(),
                            Event::PyResume => {
                                code.suspended_lasti(frame_offset(vm, index, event, offset))
                            }
                            _ => code.lasti(offset),
                        }
                    } else {
                        offset * 2
                    };
                    args[1] = small_int(byte_offset);
                    args[2..2 + extra.len()].copy_from_slice(extra);
                    2 + extra.len()
                };
                monitoring::fire(vm, tool, event, code, offset, &args[..used])?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// The legacy adapters (tools 6 and 7)
// ---------------------------------------------------------------------------------------

/// The frame object of shadow frame `index`, refreshed to `offset` (made and cached on first
/// use; a generator's frame is its `gi_frame`).
fn frame_for(vm: &mut VmThread, index: usize, offset: u32) -> PyResult<Value> {
    let base = vm.local.trace.frames[index].base;
    let code = code_of(base);
    // SAFETY: `base` is a live frame (it is on the shadow stack) and `offset` an
    // instruction of its code.
    let frame = unsafe { traceback::live_frame(vm, base, code.at(offset)) }?;
    if index < vm.local.trace.frames.len() {
        set_root(vm, Slot::Frame(index), frame);
    }
    Ok(frame)
}

/// Where a legacy event shows the frame: at a resume, the suspending `YIELD` (CPython's
/// frame resumes on the yield's line; x2's resume point may be the loop test after it),
/// except when the resume point is the `SEND` of a `yield from`, on that statement anyway.
fn frame_offset(vm: &VmThread, index: usize, event: Event, offset: u32) -> u32 {
    if event != Event::PyResume || offset == 0 {
        return offset;
    }
    let code = code_of(vm.local.trace.frames[index].base);
    match decode(&code, offset).map(|decoded| decoded.op) {
        Some(Op::SEND) => offset,
        _ => offset - 1,
    }
}

/// Assigns `frame.f_trace`, keeping any pending exception pending.
fn store_f_trace(vm: &mut VmThread, frame: Value, value: Value) -> PyResult<()> {
    let name = intern::intern_static(&mut vm.rt, "f_trace")?;
    attribute::setattr(&mut vm.rt, frame, name, value)
}

/// Stops legacy tracing after the trace function raised (CPython clears it and the
/// frame's `f_trace`); the exception stays pending.
fn drop_trace_function(vm: &mut VmThread, frame: Value) {
    set_root(vm, Slot::TraceFn, Value::NONE);
    vm.local.trace.adapters[TRACE_TOOL - PUBLIC_TOOLS] = 0;
    refresh(vm);
    with_pending(vm, |vm, _| store_f_trace(vm, frame, Value::NONE));
}

/// Calls a legacy trace function `function(frame, event, arg)`.
fn call_trace(
    vm: &mut VmThread,
    function: Value,
    frame: Value,
    event: &'static str,
    arg: Value,
) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, event)?;
    match call_hook(vm, function, &[frame, name, arg]) {
        Ok(result) => Ok(result),
        Err(raised) => {
            drop_trace_function(vm, frame);
            Err(raised)
        }
    }
}

/// What a local legacy trace event needs from the frame.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Always delivered.
    Always,
    /// Only with `f_trace_lines`.
    Lines,
    /// Only with `f_trace_opcodes`.
    Opcodes,
}

/// Delivers a local legacy event to the frame's `f_trace`, if it has one.
fn local_trace(
    vm: &mut VmThread,
    index: usize,
    offset: u32,
    event: &'static str,
    arg: Value,
    gate: Gate,
) -> PyResult<()> {
    let mut frame = root(vm, Slot::Frame(index));
    if frame.is_none() {
        if !code_of(vm.local.trace.frames[index].base).is_resumable() {
            return Ok(());
        }
        frame = frame_for(vm, index, offset)?;
    }
    let function = traceback::frame_trace(&vm.rt, frame);
    if function.is_none() {
        return Ok(());
    }
    let enabled = match gate {
        Gate::Always => true,
        Gate::Lines => traceback::frame_trace_lines(&vm.rt, frame),
        Gate::Opcodes => traceback::frame_trace_opcodes(&vm.rt, frame),
    };
    if !enabled {
        return Ok(());
    }
    let frame = frame_for(vm, index, offset)?;
    let result = call_trace(vm, function, frame, event, arg)?;
    if !result.is_none() {
        store_f_trace(vm, frame, result)?;
    }
    Ok(())
}

/// The legacy `'line'` event alone (a backward jump to the same line).
fn legacy_line(vm: &mut VmThread, index: usize, offset: u32) -> PyResult<()> {
    if vm.local.trace.adapters[TRACE_TOOL - PUBLIC_TOOLS] == 0 {
        return Ok(());
    }
    let code = code_of(vm.local.trace.frames[index].base);
    let key = code_key(vm, code);
    if vm.interpreter().monitoring.disabled.contains(&(
        key,
        offset,
        TRACE_TOOL as u8,
        Event::Line as u8,
    )) {
        return Ok(());
    }
    let outer = vm.local.trace.current.replace((Event::Line, index));
    let result = local_trace(vm, index, offset, "line", Value::NONE, Gate::Lines);
    vm.local.trace.current = outer;
    result
}

/// `(type, value, traceback)` of an exception, as the legacy `'exception'` event passes it.
fn exception_triple(vm: &mut VmThread, exception: Value) -> PyResult<Value> {
    let traceback = traceback::exception_field(&mut vm.rt, exception, Name::Traceback)?;
    let class = vm.rt.type_of(exception).value(&vm.rt);
    tuple::from_slice(&mut vm.rt, &[class, exception, traceback])
}

/// The `sys.settrace` adapter.
fn legacy_trace(
    vm: &mut VmThread,
    event: Event,
    index: usize,
    offset: u32,
    extra: &[Value],
) -> PyResult<()> {
    match event {
        Event::PyStart | Event::PyResume | Event::PyThrow => {
            let global = root(vm, Slot::TraceFn);
            if global.is_none() {
                return Ok(());
            }
            let frame = frame_for(vm, index, frame_offset(vm, index, event, offset))?;
            let result = call_trace(vm, global, frame, "call", Value::NONE)?;
            if !result.is_none() {
                store_f_trace(vm, frame, result)?;
            }
            Ok(())
        }
        Event::Line => local_trace(vm, index, offset, "line", Value::NONE, Gate::Lines),
        Event::Instruction => local_trace(vm, index, offset, "opcode", Value::NONE, Gate::Opcodes),
        Event::PyReturn | Event::PyYield => {
            local_trace(vm, index, offset, "return", extra[0], Gate::Always)
        }
        Event::PyUnwind => local_trace(vm, index, offset, "return", Value::NONE, Gate::Always),
        Event::Raise => legacy_exception(vm, index, offset, extra[0]),
        Event::StopIteration if vm.local.trace.legacy_stop => {
            legacy_exception(vm, index, offset, extra[0])
        }
        _ => Ok(()),
    }
}

/// The legacy `'exception'` event for `exception`.
fn legacy_exception(
    vm: &mut VmThread,
    index: usize,
    offset: u32,
    exception: Value,
) -> PyResult<()> {
    if root(vm, Slot::Frame(index)).is_none()
        && !code_of(vm.local.trace.frames[index].base).is_resumable()
    {
        return Ok(());
    }
    let frame = root(vm, Slot::Frame(index));
    if !frame.is_none() && traceback::frame_trace(&vm.rt, frame).is_none() {
        return Ok(());
    }
    let triple = exception_triple(vm, exception)?;
    rooted(vm, 1, |vm, slots| {
        slots.set(0, triple);
        local_trace(vm, index, offset, "exception", triple, Gate::Always)
    })
}

/// The object a `c_call` profile event reports: a method descriptor called with a receiver
/// is bound to it, as CPython's profiler shows `<built-in method m of T object>`.
fn profiled_callable(vm: &mut VmThread, callable: Value, first: Value) -> PyResult<Value> {
    let missing = root(vm, Slot::Missing);
    match descr::native_entry(callable) {
        Some(NativeEntry::Unbound { def, .. }) if first != missing => {
            descr::new_native_function(&mut vm.rt, def, first)
        }
        _ => Ok(callable),
    }
}

/// The `sys.setprofile` adapter.
fn legacy_profile(
    vm: &mut VmThread,
    event: Event,
    index: usize,
    offset: u32,
    extra: &[Value],
) -> PyResult<()> {
    let function = root(vm, Slot::ProfileFn);
    if function.is_none() {
        return Ok(());
    }
    let (name, arg) = match event {
        Event::PyStart | Event::PyResume | Event::PyThrow => ("call", Value::NONE),
        Event::PyReturn | Event::PyYield => ("return", extra[0]),
        Event::PyUnwind => ("return", Value::NONE),
        Event::Call | Event::CReturn | Event::CRaise => {
            if Gc::<descr::NativeFunction>::downcast(extra[0]).is_none() {
                return Ok(());
            }
            let name = match event {
                Event::Call => "c_call",
                Event::CReturn => "c_return",
                _ => "c_exception",
            };
            (name, extra[0])
        }
        _ => return Ok(()),
    };
    let frame = frame_for(vm, index, frame_offset(vm, index, event, offset))?;
    let name = intern::intern_static(&mut vm.rt, name)?;
    let arg = if matches!(event, Event::Call | Event::CReturn | Event::CRaise) {
        profiled_callable(vm, arg, extra[1])?
    } else {
        arg
    };
    if let Err(raised) = call_hook(vm, function, &[frame, name, arg]) {
        set_root(vm, Slot::ProfileFn, Value::NONE);
        vm.local.trace.adapters[PROFILE_TOOL - PUBLIC_TOOLS] = 0;
        refresh(vm);
        return Err(raised);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Frame objects (traceback.rs calls these)
// ---------------------------------------------------------------------------------------

/// The cached frame object of the live frame at `base` running `function`, if any.
///
/// Tracing (or an `f_trace` assignment) makes one; [`traceback::live_frame`] refreshes and
/// returns it so a frame has one identity while it is traced.
///
/// # Safety
/// `base` is the base of a live frame (its header words exist).
pub unsafe fn cached_frame(vm: &VmThread, base: *mut Value, function: Value) -> Option<Value> {
    if !vm.local.trace.active && !vm.local.trace.pin_frames {
        return None;
    }
    // SAFETY: caller contract: a live frame.
    if unsafe { header(base, FUNC_SLOT) } != function {
        return None;
    }
    let index = find(vm, base)?;
    if !vm.local.trace.active {
        // Calls and returns are not observed while inactive: trust only a matching prefix.
        let live = live_frames(vm);
        let matches = live.len() > index
            && vm.local.trace.frames[..=index]
                .iter()
                .zip(&live)
                .all(|(shadow, (live_base, _))| shadow.base == *live_base);
        if !matches {
            return None;
        }
    }
    let frame = root(vm, Slot::Frame(index));
    (!frame.is_none()).then_some(frame)
}

/// Records `frame` as the frame object of the live frame at `base` (see [`cached_frame`]).
pub fn remember_frame(vm: &mut VmThread, base: *mut Value, frame: Value) {
    if !vm.local.trace.active && !vm.local.trace.pin_frames {
        return;
    }
    if !vm.local.trace.active && sync_shadow(vm).is_err() {
        vm.rt.clear_exception();
        return;
    }
    if let Some(index) = find(vm, base) {
        set_root(vm, Slot::Frame(index), frame);
    }
}

/// Called after `frame.f_trace` (or `f_trace_lines`/`f_trace_opcodes`) is assigned.
///
/// From now on live frame objects keep their identity, and `frame` becomes its live frame's
/// cached object, so the trace function assigned before `sys.settrace` runs (as `bdb`
/// does) is found.
pub fn note_frame_trace(vm: &mut VmThread, frame: Value) {
    vm.local.trace.pin_frames = true;
    if !vm.local.trace.active && sync_shadow(vm).is_err() {
        vm.rt.clear_exception();
        return;
    }
    match frame_depth(vm, frame) {
        Ok(Some(index)) if index < vm.local.trace.frames.len() => {
            set_root(vm, Slot::Frame(index), frame);
        }
        Ok(_) => {}
        Err(_) => vm.rt.clear_exception(),
    }
}

/// The shadow index of a live function frame object: the length of its `f_back` chain.
/// `None` for generator frames (their objects are already unique) and dead frames.
fn frame_depth(vm: &mut VmThread, frame: Value) -> PyResult<Option<usize>> {
    let code_name = intern::intern_static(&mut vm.rt, "f_code")?;
    let code = attribute::getattr(&mut vm.rt, frame, code_name)?;
    let Some(code) = Gc::<Code>::downcast(code) else {
        return Ok(None);
    };
    if code.is_resumable() {
        return Ok(None);
    }
    let back_name = intern::intern_static(&mut vm.rt, "f_back")?;
    let mut depth = 0;
    let mut current = attribute::getattr(&mut vm.rt, frame, back_name)?;
    while !current.is_none() {
        depth += 1;
        current = attribute::getattr(&mut vm.rt, current, back_name)?;
    }
    let live = live_frames(vm);
    let Some(&(base, _)) = live.get(depth) else {
        return Ok(None);
    };
    Ok((code_of(base) == code).then_some(depth))
}

/// `frame.f_lineno = value`, the jump of a trace function.
///
/// Allowed only during a `'line'` (or jump) event of that frame; jumps where the target needs
/// state the current position does not have (a loop iterator, an exception handler's region)
/// raise `ValueError` (ADR 0027).
pub fn set_f_lineno(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    // SAFETY: frame objects exist only on runtimes `Interpreter::new` created.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(value) = value else {
        return Err(vm.rt.raise(Exc::AttributeError, "cannot delete attribute"));
    };
    if !value.is_int() {
        return Err(vm.rt.raise(Exc::ValueError, "lineno must be an integer"));
    }
    let current = vm
        .local
        .trace
        .current
        .filter(|&(_, index)| alive(vm, index) && root(vm, Slot::Frame(index)) == this);
    let Some((event, index)) = current else {
        return Err(vm.rt.raise(
            Exc::ValueError,
            "f_lineno can only be set in a trace function",
        ));
    };
    match event {
        Event::Line
        | Event::Jump
        | Event::BranchLeft
        | Event::BranchRight
        | Event::PyResume
        | Event::PyYield => {}
        Event::PyStart => {
            return Err(vm.rt.raise(
                Exc::ValueError,
                "can't jump from the 'call' trace event of a new frame",
            ));
        }
        Event::Call | Event::CReturn => {
            return Err(vm.rt.raise(Exc::ValueError, "can't jump during a call"));
        }
        _ => {
            return Err(vm
                .rt
                .raise(Exc::ValueError, "can only jump from a 'line' trace event"));
        }
    }
    let line = value.as_int();
    let base = vm.local.trace.frames[index].base;
    let code = code_of(base);
    if line < i64::from(code.first_line()) {
        return Err(vm.rt.raise(
            Exc::ValueError,
            format!("line {line} comes before the current code block"),
        ));
    }
    let starts = line_starts(&code);
    let Some(target_line) = starts
        .iter()
        .map(|&(_, at)| at)
        .filter(|&at| i64::from(at) >= line)
        .min()
    else {
        return Err(vm.rt.raise(
            Exc::ValueError,
            format!("line {line} comes after the current code block"),
        ));
    };
    let from = vm.local.trace.frames[index].prev_pc;
    if from == NO_PC {
        return Err(vm
            .rt
            .raise(Exc::ValueError, "can only jump from a 'line' trace event"));
    }
    let missing = "cannot find bytecode for specified line";
    let (Some(live), Some(origins)) = (code.live_sets(), code.origins()) else {
        return Err(vm.rt.raise(Exc::ValueError, missing));
    };
    let Some(source) = live.index_of(from) else {
        return Err(vm.rt.raise(Exc::ValueError, missing));
    };
    // CPython's stack check: of the instructions starting the line, the one whose stack
    // entries the current position has, the deepest first. Here every temporary live at the
    // target must be live here with the same origin (an iterator, a caught exception, a
    // context manager's exit, ...). A `for` loop's test after its body (`ITER_NEXT`) is no
    // target: CPython tests at the loop's start, so a jump to the `for` line starts it anew.
    let mut best: Option<(u32, usize)> = None;
    let mut refusal = None;
    for &(offset, at) in &starts {
        let op = decode(&code, offset).map(|decoded| decoded.op);
        let Some(target) = live
            .index_of(offset)
            .filter(|_| at == target_line && op != Some(Op::ITER_NEXT))
        else {
            continue;
        };
        let kept = |reg: u32| {
            let origin = origins.origin(target, reg);
            origin != Origin::Unknown
                && live.contains(source, reg)
                && origins.origin(source, reg) == origin
        };
        if temporaries(live, target).all(kept) {
            let depth = temporaries(live, target).count();
            if best.is_none_or(|(_, deepest)| depth > deepest) {
                best = Some((offset, depth));
            }
        } else if refusal.is_none() {
            refusal = Some(incompatible(live, &origins, target));
        }
    }
    let Some((target, _)) = best else {
        return Err(vm.rt.raise(Exc::ValueError, refusal.unwrap_or(missing)));
    };
    // What the jump leaves: a handler body's saved exception becomes the handled one again
    // (CPython pops the exception it kept on the stack), from the outermost handler left.
    let saved = |reg: &u32| origins.origin(source, *reg) == Origin::Op(Op::EXC_ENTER);
    let left = live.index_of(target).and_then(|target| {
        temporaries(live, source)
            .filter(saved)
            .find(|&reg| !live.contains(target, reg))
    });
    bind_unbound_locals(vm, base, &code)?;
    if let Some(saved) = left {
        vm.set_top_handled(reg(base, saved as usize));
    }
    vm.local.trace.jump = Some(target);
    crate::traceback::set_frame_offset(&vm.rt, this, target);
    Ok(())
}

/// The instructions that start a line, as CPython's `marklines`: `(offset, line)` wherever
/// the line differs from the last line seen before it in code order; instructions without a
/// line (the prologue, generated code) are skipped.
fn line_starts(code: &Code) -> Vec<(u32, u32)> {
    let mut starts = Vec::new();
    let mut last = 0;
    let mut offset = 0;
    while let Some(decoded) = decode(code, offset) {
        let line = line_of(code, offset);
        if line != 0 && line != last {
            starts.push((offset, line));
            last = line;
        }
        offset += decoded.len;
    }
    starts
}

/// The temporaries live on entry to instruction `index`, innermost (highest) last.
fn temporaries(live: &LiveSets, index: usize) -> impl Iterator<Item = u32> + '_ {
    live.registers(index).filter(|&reg| reg >= live.nlocals())
}

/// Why a jump to instruction `target` is refused, after CPython's description of the top of
/// the target's stack: the target's innermost live temporary.
fn incompatible(live: &LiveSets, origins: &Origins, target: usize) -> &'static str {
    match temporaries(live, target)
        .last()
        .map(|reg| origins.origin(target, reg))
    {
        Some(Origin::Op(Op::GET_ITER | Op::GET_AITER)) => "can't jump into the body of a for loop",
        Some(Origin::Caught | Origin::Op(Op::EXC_ENTER)) => {
            "can't jump into an 'except' block as there's no exception"
        }
        _ => "incompatible stacks",
    }
}

/// CPython 3.14 binds every unbound local to `None` before a jump and warns
/// (`RuntimeWarning: assigning None to N unbound locals`).
fn bind_unbound_locals(vm: &mut VmThread, base: *mut Value, code: &Code) -> PyResult<()> {
    let mut slots = Vec::new();
    for slot in 0..code.nlocals() {
        let name = code.slot_name(slot);
        let hidden = Gc::<objects::string::Str>::downcast(name)
            .is_some_and(|name| objects::string::code_points(name).next() == Some(u32::from('.')));
        let tuple = code.virtual_tuple(slot);
        let first = tuple.map_or(slot, |tuple| tuple.first as usize);
        if (!hidden || tuple.is_some()) && reg(base, first).is_unbound() {
            slots.push(slot);
        }
    }
    if slots.is_empty() {
        return Ok(());
    }
    let plural = if slots.len() == 1 { "" } else { "s" };
    let category = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
    vm.warn(
        category,
        &format!("assigning None to {} unbound local{plural}", slots.len()),
        1,
    )?;
    for slot in slots {
        let (first, len) = code.virtual_tuple(slot)
            .map_or((slot, 1), |tuple| (tuple.first as usize, tuple.len as usize));
        for index in first..first + len {
            // SAFETY: a fixed slot of the live frame; `None` is an immediate, so no barrier.
            unsafe { base.add(index).write(Value::NONE) };
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// The `sys` functions
// ---------------------------------------------------------------------------------------

/// The tracing functions of `sys`; the `sys` module installs them.
pub static SYS_METHODS: &[MethodDef] = &[
    MethodDef::method("settrace", NativeFn::OneArg(settrace)),
    MethodDef::method("gettrace", NativeFn::NoArgs(gettrace)),
    MethodDef::method("setprofile", NativeFn::OneArg(setprofile)),
    MethodDef::method("getprofile", NativeFn::NoArgs(getprofile)),
    MethodDef::method("_settraceallthreads", NativeFn::OneArg(settrace_all)),
    MethodDef::method("_setprofileallthreads", NativeFn::OneArg(setprofile_all)),
    MethodDef::method(
        "call_tracing",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: call_tracing,
        },
    ),
];

/// The interpreter state behind a `sys` function's runtime.
const fn vm_of(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: `sys` natives run only on runtimes `Interpreter::new` created.
    unsafe { VmThread::from_rt(rt) }
}

/// Installs (or with `None` removes) a legacy adapter's function.
fn set_adapter(
    vm: &mut VmThread,
    slot: Slot,
    tool: usize,
    events: u32,
    function: Value,
) -> PyResult<()> {
    install(vm)?;
    thread_roots(vm)?;
    set_root(vm, slot, function);
    vm.local.trace.adapters[tool - PUBLIC_TOOLS] = if function.is_none() { 0 } else { events };
    refresh(vm);
    Ok(())
}

/// [`set_adapter`] on every thread of the interpreter (`threading.settrace_all_threads`):
/// the running one now, each parked one at its next switch-in ([`after_switch_in`]).
fn set_adapter_all(
    vm: &mut VmThread,
    slot: Slot,
    tool: usize,
    events: u32,
    function: Value,
) -> PyResult<()> {
    set_adapter(vm, slot, tool, events, function)?;
    let roots_slot = ROOTS.assign_slot();
    for state in vm.parked_thread_states() {
        #[expect(
            clippy::needless_borrow,
            reason = "an implicit autoref through the raw pointer is denied by rustc"
        )]
        // SAFETY: the states are registered and parked, and only the GIL holder, this thread,
        // touches a parked state's per-thread values and local fields; no Python runs here.
        let existing = unsafe { (&(*state.as_ptr()).states).get(roots_slot).copied() };
        let roots = match existing.and_then(Gc::<List>::exact) {
            Some(roots) => roots,
            None if function.is_none() => continue,
            None => {
                // The new list is reachable from the parked state's table before the next
                // allocation; `function` is rooted by the caller's argument window.
                let roots = list::from_slice(&mut vm.rt, &[Value::NONE; SHADOW_BASE])?;
                // SAFETY: as above.
                let states = unsafe { &mut (*state.as_ptr()).states };
                if states.len() <= roots_slot {
                    states.resize(roots_slot + 1, Value::UNBOUND);
                }
                states[roots_slot] = roots;
                Gc::<List>::exact(roots).expect("a new list")
            }
        };
        // SAFETY: `slot` is a thread slot below `SHADOW_BASE`, inside the list.
        unsafe { list::set_item_unchecked(&vm.rt, roots, slot.index(), function) };
        // SAFETY: as above.
        let trace = unsafe {
            &mut (*crate::threads::ThreadState::context(state.as_ptr()))
                .local
                .trace
        };
        trace.adapters[tool - PUBLIC_TOOLS] = if function.is_none() { 0 } else { events };
        trace.stale = true;
    }
    Ok(())
}

fn settrace_all(rt: &mut Rt, _: Value, function: Value) -> PyResult<Value> {
    vm_of(rt).audit("sys.settrace", &[])?;
    set_adapter_all(vm_of(rt), Slot::TraceFn, TRACE_TOOL, TRACE_EVENTS, function)?;
    Ok(Value::NONE)
}

fn setprofile_all(rt: &mut Rt, _: Value, function: Value) -> PyResult<Value> {
    vm_of(rt).audit("sys.setprofile", &[])?;
    set_adapter_all(
        vm_of(rt),
        Slot::ProfileFn,
        PROFILE_TOOL,
        PROFILE_EVENTS,
        function,
    )?;
    Ok(Value::NONE)
}

fn settrace(rt: &mut Rt, _: Value, function: Value) -> PyResult<Value> {
    // CPython's `_PyEval_SetTrace` raises the audit event before installing anything.
    vm_of(rt).audit("sys.settrace", &[])?;
    set_adapter(vm_of(rt), Slot::TraceFn, TRACE_TOOL, TRACE_EVENTS, function)?;
    Ok(Value::NONE)
}

fn gettrace(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(root(vm_of(rt), Slot::TraceFn))
}

fn setprofile(rt: &mut Rt, _: Value, function: Value) -> PyResult<Value> {
    vm_of(rt).audit("sys.setprofile", &[])?;
    set_adapter(
        vm_of(rt),
        Slot::ProfileFn,
        PROFILE_TOOL,
        PROFILE_EVENTS,
        function,
    )?;
    Ok(Value::NONE)
}

fn getprofile(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(root(vm_of(rt), Slot::ProfileFn))
}

fn call_tracing(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (function, arguments) = (args[0], args[1]);
    let Some(arguments) = Gc::<Tuple>::downcast(arguments) else {
        let message = format!(
            "call_tracing() argument 2 must be tuple, not {}",
            rt.type_name(arguments)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    let vm = vm_of(rt);
    let items: Vec<Value> = (0..tuple::len(arguments))
        .map(|index| tuple::item(arguments, index))
        .collect();
    let outer = vm.local.trace.in_hook;
    vm.local.trace.in_hook = false;
    // The items stay referenced by the argument tuple, which the caller keeps alive.
    let result = objects::call::call(&mut vm.rt, function, &items, Value::NONE);
    vm.local.trace.in_hook = outer;
    result
}
