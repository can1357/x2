//! `sys.monitoring` (PEP 669): tool identifiers, event sets and callbacks.
//!
//! The event layer itself (which instruction raises which event, the shadow frame stack,
//! `DISABLE`d locations) lives in [`crate::trace`]; this module holds the event numbering,
//! the per-tool registrations and the native functions of the `sys.monitoring` namespace.
//! Tools 0-5 are open to Python code; tools 6 and 7 are the `sys.setprofile` and
//! `sys.settrace` adapters ([`crate::trace`]), as in CPython, and are invisible here except
//! in `_all_events()`. The C API's monitoring functions (`capi::monitoring`) read the tools'
//! global event sets and fire events through [`scope_version`], [`scope_tools`] and
//! [`fire_from_c`].
//!
//! Registrations are per thread (x2 runs one mutator per interpreter). Callbacks, tool names
//! and the two sentinels are kept in the rooted [`crate::trace`] root list, so no `Value`
//! lives in Rust heap memory (G1).

use abi::Value;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, descr, dict, int, intern, number, string,
};

use crate::code::Code;
use crate::state::VmThread;
use crate::trace::{self, Slot};

/// One `sys.monitoring` event; the discriminant is the bit index in an event set.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// A Python function starts (after its arguments are bound).
    PyStart = 0,
    /// A generator, coroutine or async generator resumes (not by `throw()`).
    PyResume = 1,
    /// A Python function returns.
    PyReturn = 2,
    /// A generator, coroutine or async generator yields.
    PyYield = 3,
    /// A call instruction is about to call.
    Call = 4,
    /// An instruction on a new line is about to run.
    Line = 5,
    /// An instruction is about to run.
    Instruction = 6,
    /// An unconditional jump was taken.
    Jump = 7,
    /// A conditional branch went left (did not jump; for `for` loops: continued).
    BranchLeft = 8,
    /// A conditional branch went right (jumped; for `for` loops: the iterator ran out).
    BranchRight = 9,
    /// A generator returned into a `for` loop or `yield from` without a real exception.
    StopIteration = 10,
    /// An exception was raised in (or propagated into) a frame.
    Raise = 11,
    /// An exception handler took an exception.
    ExceptionHandled = 12,
    /// A frame is left by an exception.
    PyUnwind = 13,
    /// A generator is resumed by `throw()`.
    PyThrow = 14,
    /// An exception is re-raised (`raise` in a handler, the end of `finally`).
    Reraise = 15,
    /// A callable that is not a Python function returned (needs `CALL`).
    CReturn = 16,
    /// A callable that is not a Python function raised (needs `CALL`).
    CRaise = 17,
    /// The 3.13 name for both branch directions; set as `BRANCH_LEFT | BRANCH_RIGHT`.
    Branch = 18,
}

/// Number of event bits (`BRANCH` is the last).
pub const EVENT_COUNT: usize = 19;
/// Number of tool identifiers, the two internal adapters included.
pub const TOOL_COUNT: usize = 8;
/// Number of tool identifiers Python code may use.
pub const PUBLIC_TOOLS: usize = 6;
/// The `sys.setprofile` adapter's tool.
pub const PROFILE_TOOL: usize = 6;
/// The `sys.settrace` adapter's tool.
pub const TRACE_TOOL: usize = 7;

/// The event names in bit order, as `sys.monitoring.events` spells them.
pub const EVENT_NAMES: [&str; EVENT_COUNT] = [
    "PY_START",
    "PY_RESUME",
    "PY_RETURN",
    "PY_YIELD",
    "CALL",
    "LINE",
    "INSTRUCTION",
    "JUMP",
    "BRANCH_LEFT",
    "BRANCH_RIGHT",
    "STOP_ITERATION",
    "RAISE",
    "EXCEPTION_HANDLED",
    "PY_UNWIND",
    "PY_THROW",
    "RERAISE",
    "C_RETURN",
    "C_RAISE",
    "BRANCH",
];

const ALL_EVENTS: u32 = (1 << EVENT_COUNT) - 1;
const C_EVENTS: u32 = (1 << Event::CReturn as u32) | (1 << Event::CRaise as u32);
const BRANCH_BIT: u32 = 1 << Event::Branch as u32;
const BRANCH_BOTH: u32 = (1 << Event::BranchLeft as u32) | (1 << Event::BranchRight as u32);
/// Events `set_local_events` accepts: everything up to `STOP_ITERATION`, and `BRANCH`.
const LOCAL_EVENTS: u32 = ((1 << (Event::StopIteration as u32 + 1)) - 1) | BRANCH_BIT;

impl Event {
    /// The event set bit of this event.
    #[inline]
    pub const fn bit(self) -> u32 {
        1 << self as u32
    }

    /// The event's `sys.monitoring.events` name.
    pub const fn name(self) -> &'static str {
        EVENT_NAMES[self as usize]
    }

    /// True for events a callback may switch off at one location by returning `DISABLE`.
    pub const fn is_local(self) -> bool {
        LOCAL_EVENTS & self.bit() != 0
    }
}

/// The functions of the `sys.monitoring` namespace.
pub static METHODS: &[MethodDef] = &[
    MethodDef::method(
        "use_tool_id",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: use_tool_id,
        },
    ),
    MethodDef::method("clear_tool_id", NativeFn::OneArg(clear_tool_id)),
    MethodDef::method("free_tool_id", NativeFn::OneArg(free_tool_id)),
    MethodDef::method("get_tool", NativeFn::OneArg(get_tool)),
    MethodDef::method(
        "register_callback",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: register_callback,
        },
    ),
    MethodDef::method("get_events", NativeFn::OneArg(get_events)),
    MethodDef::method(
        "set_events",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: set_events,
        },
    ),
    MethodDef::method(
        "get_local_events",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: get_local_events,
        },
    ),
    MethodDef::method(
        "set_local_events",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: set_local_events,
        },
    ),
    MethodDef::method("restart_events", NativeFn::NoArgs(restart_events)),
    MethodDef::method("_all_events", NativeFn::NoArgs(all_events)),
];

/// Builds the `sys.monitoring` module: the [`METHODS`], the tool constants, `DISABLE`,
/// `MISSING` and `events` (the namespace the caller built, holding the event bits).
pub fn new_module(vm: &mut VmThread, events: Value) -> PyResult<Value> {
    trace::install(vm)?;
    let name = intern::intern_static(&mut vm.rt, "sys.monitoring")?;
    let module = crate::module::new(&mut vm.rt, name)?;
    let value = module.value(&vm.rt);
    let namespace = crate::module::namespace(module);
    for def in METHODS {
        let function = descr::new_native_function(&mut vm.rt, def, value)?;
        let key = intern::intern_static(&mut vm.rt, def.name)?;
        dict::setitem(&mut vm.rt, namespace, key, function)?;
    }
    let constants = [
        ("DEBUGGER_ID", Value::int(0).expect("tool id")),
        ("COVERAGE_ID", Value::int(1).expect("tool id")),
        ("PROFILER_ID", Value::int(2).expect("tool id")),
        ("OPTIMIZER_ID", Value::int(5).expect("tool id")),
        ("DISABLE", trace::root(vm, Slot::Disable)),
        ("MISSING", trace::root(vm, Slot::Missing)),
        ("events", events),
    ];
    for (key, item) in constants {
        let key = intern::intern_static(&mut vm.rt, key)?;
        dict::setitem(&mut vm.rt, namespace, key, item)?;
    }
    Ok(value)
}

/// The interpreter state behind a `sys.monitoring` function's runtime.
const fn vm_of(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: these natives run only on runtimes `Interpreter::new` created.
    unsafe { VmThread::from_rt(rt) }
}

/// A C `int` argument (`TypeError` for non-integers, `OverflowError` past 32 bits).
fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

/// A tool identifier argument: `ValueError` outside `0..=5`.
fn tool_arg(rt: &mut Rt, value: Value) -> PyResult<usize> {
    let tool = c_int(rt, value)?;
    match usize::try_from(tool) {
        Ok(tool) if tool < PUBLIC_TOOLS => Ok(tool),
        _ => Err(rt.raise(
            Exc::ValueError,
            format!("invalid tool {tool} (must be between 0 and 5)"),
        )),
    }
}

/// `ValueError: tool N is not in use` unless `tool` was claimed.
fn check_in_use(vm: &mut VmThread, tool: usize) -> PyResult<()> {
    if trace::root(vm, Slot::ToolName(tool)).is_none() {
        return Err(vm
            .rt
            .raise(Exc::ValueError, format!("tool {tool} is not in use")));
    }
    Ok(())
}

/// An event set argument: validated and with `BRANCH` widened to both directions.
fn event_set_arg(rt: &mut Rt, value: Value, local: bool) -> PyResult<u32> {
    let events = c_int(rt, value)?;
    let mut bits = events as u32;
    if events < 0 || bits & !ALL_EVENTS != 0 {
        return Err(rt.raise(Exc::ValueError, format!("invalid event set {bits:#x}")));
    }
    // C_RETURN/C_RAISE ride on CALL: accepted only together with each other and CALL, then
    // implied by it.
    let call_events = C_EVENTS | Event::Call.bit();
    if bits & C_EVENTS != 0 && bits & call_events != call_events {
        return Err(rt.raise(
            Exc::ValueError,
            "cannot set C_RETURN or C_RAISE events independently",
        ));
    }
    bits &= !C_EVENTS;
    if local && bits & !LOCAL_EVENTS != 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("invalid local event set {bits:#x}"),
        ));
    }
    Ok(if bits & BRANCH_BIT != 0 {
        (bits & !BRANCH_BIT) | BRANCH_BOTH
    } else {
        bits
    })
}

fn use_tool_id(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let tool = tool_arg(rt, args[0])?;
    let name = args[1];
    if Gc::<string::Str>::downcast(name).is_none() {
        return Err(rt.raise(Exc::ValueError, "tool name must be a str"));
    }
    let vm = vm_of(rt);
    if !trace::root(vm, Slot::ToolName(tool)).is_none() {
        return Err(vm
            .rt
            .raise(Exc::ValueError, format!("tool {tool} is already in use")));
    }
    trace::set_root(vm, Slot::ToolName(tool), name);
    Ok(Value::NONE)
}

/// Drops every event and callback of `tool` (the name stays).
fn clear_tool(vm: &mut VmThread, tool: usize) {
    trace::set_global_events(vm, tool, 0);
    trace::clear_local_events(vm, tool);
    for event in 0..EVENT_COUNT {
        trace::set_root(vm, Slot::Callback(tool, event), Value::NONE);
    }
}

fn clear_tool_id(rt: &mut Rt, _: Value, tool: Value) -> PyResult<Value> {
    let tool = tool_arg(rt, tool)?;
    let vm = vm_of(rt);
    if !trace::root(vm, Slot::ToolName(tool)).is_none() {
        clear_tool(vm, tool);
    }
    Ok(Value::NONE)
}

fn free_tool_id(rt: &mut Rt, _: Value, tool: Value) -> PyResult<Value> {
    let tool = tool_arg(rt, tool)?;
    let vm = vm_of(rt);
    if !trace::root(vm, Slot::ToolName(tool)).is_none() {
        clear_tool(vm, tool);
        trace::set_root(vm, Slot::ToolName(tool), Value::NONE);
    }
    Ok(Value::NONE)
}

fn get_tool(rt: &mut Rt, _: Value, tool: Value) -> PyResult<Value> {
    let tool = tool_arg(rt, tool)?;
    Ok(trace::root(vm_of(rt), Slot::ToolName(tool)))
}

fn register_callback(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let tool = tool_arg(rt, args[0])?;
    let event = c_int(rt, args[1])?;
    let bits = event as u32;
    if event <= 0 || !bits.is_power_of_two() {
        return Err(rt.raise(
            Exc::ValueError,
            "The callback can only be set for one event at a time",
        ));
    }
    let index = bits.trailing_zeros() as usize;
    if index >= EVENT_COUNT {
        return Err(rt.raise(Exc::ValueError, format!("invalid event {event}")));
    }
    let vm = vm_of(rt);
    let previous = trace::root(vm, Slot::Callback(tool, index));
    trace::set_root(vm, Slot::Callback(tool, index), args[2]);
    Ok(previous)
}

fn get_events(rt: &mut Rt, _: Value, tool: Value) -> PyResult<Value> {
    let tool = tool_arg(rt, tool)?;
    let events = trace::global_events(vm_of(rt), tool);
    Ok(Value::int(i64::from(events)).expect("event sets fit an int"))
}

fn set_events(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let tool = tool_arg(rt, args[0])?;
    let events = event_set_arg(rt, args[1], false)?;
    let vm = vm_of(rt);
    check_in_use(vm, tool)?;
    trace::set_global_events(vm, tool, events);
    Ok(Value::NONE)
}

/// The code object argument of the local-event functions.
fn code_arg(rt: &mut Rt, value: Value) -> PyResult<Gc<Code>> {
    let code = Gc::<Code>::downcast(value)
        .ok_or_else(|| rt.raise(Exc::TypeError, "code must be a code object"))?;
    crate::code::prepare_rt(rt, code)?;
    Ok(code)
}

fn get_local_events(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let tool = tool_arg(rt, args[0])?;
    let code = code_arg(rt, args[1])?;
    let events = trace::local_events(vm_of(rt), code, tool);
    Ok(Value::int(i64::from(events)).expect("event sets fit an int"))
}

fn set_local_events(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let tool = tool_arg(rt, args[0])?;
    let code = code_arg(rt, args[1])?;
    let events = event_set_arg(rt, args[2], true)?;
    let vm = vm_of(rt);
    check_in_use(vm, tool)?;
    trace::set_local_events(vm, code, tool, events)?;
    Ok(Value::NONE)
}

fn restart_events(rt: &mut Rt, _: Value) -> PyResult<Value> {
    trace::restart_events(vm_of(rt));
    Ok(Value::NONE)
}

fn all_events(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    let result = dict::new(&mut vm.rt)?;
    let target = Gc::<dict::Dict>::exact(result).expect("dict::new returns a dict");
    for (index, name) in EVENT_NAMES.iter().enumerate() {
        let mut tools = 0_i64;
        for tool in 0..TOOL_COUNT {
            if trace::global_events(vm, tool) & (1 << index) != 0 {
                tools |= 1 << tool;
            }
        }
        if tools != 0 {
            let key = intern::intern_static(&mut vm.rt, name)?;
            dict::setitem(
                &mut vm.rt,
                target,
                key,
                Value::int(tools).expect("tool masks fit an int"),
            )?;
        }
    }
    Ok(result)
}

/// Calls tool `tool`'s callback for `event` with `args` (the code object first), if one is
/// registered. A `DISABLE` result switches the event off at `offset` of `code` for this tool,
/// or, for an event that is not local, unregisters the callback and raises `ValueError`.
pub(crate) fn fire(
    vm: &mut VmThread,
    tool: usize,
    event: Event,
    code: Gc<Code>,
    offset: u32,
    args: &[Value],
) -> PyResult<()> {
    let (slot, callback) = callback_of(vm, tool, event);
    if callback.is_none() {
        return Ok(());
    }
    let result = trace::call_hook(vm, callback, args)?;
    if result != trace::root(vm, Slot::Disable) {
        return Ok(());
    }
    if event.is_local() || matches!(event, Event::CReturn | Event::CRaise) {
        trace::disable_location(vm, code, offset, tool, event);
        return Ok(());
    }
    trace::set_root(vm, slot, Value::NONE);
    Err(vm.rt.raise(
        Exc::ValueError,
        format!("Cannot disable {} events. Callback removed.", event.name()),
    ))
}

/// Tool `tool`'s callback for `event` (`None` if none) and its slot: a branch direction
/// without its own callback uses the one registered for `BRANCH`.
fn callback_of(vm: &VmThread, tool: usize, event: Event) -> (Slot, Value) {
    let slot = Slot::Callback(tool, event as usize);
    let callback = trace::root(vm, slot);
    if callback.is_none() && matches!(event, Event::BranchLeft | Event::BranchRight) {
        let slot = Slot::Callback(tool, Event::Branch as usize);
        return (slot, trace::root(vm, slot));
    }
    (slot, callback)
}

// ---------------------------------------------------------------------------------------
// The C API (`cpython/monitoring.h`, CPython's `Python/instrumentation.c`)
// ---------------------------------------------------------------------------------------

/// The interpreter's monitoring version.
///
/// `PyMonitoring_EnterScope` refreshes the caller's `PyMonitoringState`s only when it differs
/// from the version the caller saw last. It moves when a tool's global event set changes, a
/// tool is cleared or freed, and at `restart_events()`.
pub const fn scope_version(vm: &VmThread) -> u64 {
    trace::monitoring_version(vm)
}

/// `PyMonitoringState.active` for event number `event`.
///
/// The tools (bit per tool) with the event in their global event set. `C_RETURN`/`C_RAISE`
/// follow `CALL` and `BRANCH` stands for either direction (CPython keeps no entry for these
/// three). The `sys.setprofile` and `sys.settrace` adapters take no events fired from C.
/// `None` for a number past `BRANCH`.
pub fn scope_tools(vm: &VmThread, event: u8) -> Option<u8> {
    let bits = if event == Event::CReturn as u8 || event == Event::CRaise as u8 {
        Event::Call.bit()
    } else if event == Event::Branch as u8 {
        BRANCH_BOTH
    } else if usize::from(event) < EVENT_COUNT {
        1 << event
    } else {
        return None;
    };
    Some(trace::global_tools(vm, bits))
}

/// Delivers an event C code fires (`_PyMonitoring_Fire*Event`).
///
/// Calls the callback of every tool in `*active`, highest tool first, with `args` (the
/// code-like object, then the offset or, for `LINE`, the line, then the event's argument). A
/// `DISABLE` result drops the tool from `*active` for an event up to `STOP_ITERATION`; for any
/// other event it unregisters the callback and raises `ValueError`, as CPython's
/// `capi_call_instrumentation`. The first error stops delivery.
pub fn fire_from_c(
    vm: &mut VmThread,
    active: &mut u8,
    event: Event,
    args: &[Value],
) -> PyResult<()> {
    let mut tools = *active;
    while tools != 0 {
        let tool = (u8::BITS - 1 - tools.leading_zeros()) as usize;
        tools ^= 1 << tool;
        if tool >= PUBLIC_TOOLS {
            // The legacy adapters register no callbacks (see `scope_tools`).
            continue;
        }
        let (_, callback) = callback_of(vm, tool, event);
        if callback.is_none() {
            continue;
        }
        if trace::call_hook(vm, callback, args)? != trace::root(vm, Slot::Disable) {
            continue;
        }
        if event as u8 <= Event::StopIteration as u8 {
            *active &= !(1 << tool);
            continue;
        }
        trace::set_root(vm, Slot::Callback(tool, event as usize), Value::NONE);
        return Err(vm.rt.raise(
            Exc::ValueError,
            format!("Cannot disable {} events. Callback removed.", event.name()),
        ));
    }
    Ok(())
}
