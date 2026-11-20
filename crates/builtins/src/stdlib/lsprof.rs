//! Native `_lsprof`: the deterministic profiler behind `cProfile` and `profiling.tracing`,
//! ported from CPython 3.15's `Modules/_lsprof.c` (ADR 0076).
//!
//! As in CPython, an enabled `Profiler` claims `sys.monitoring` tool 2 (`PROFILER_ID`) and
//! registers its own `_pystart_callback`/`_pyreturn_callback`/... bound methods through the
//! public `sys.monitoring` functions, so another tool holding the id fails `enable()` with
//! `sys.monitoring`'s own `ValueError`. Entries are keyed by the identity of the code object
//! for Python functions and by the `MethodDef` for builtins (CPython's `m_ml`), so a method
//! descriptor and the bound builtin it converts to share one entry.
//!
//! CPython keeps entries in a rotating tree ordered by key address and `getstats()` walks it in
//! that order; here entries are kept in first-call order, which is just as arbitrary for
//! callers (`pstats` sorts) and deterministic across runs.

use core::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Instant;

use abi::Value;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, call,
    descr, int, intern, list, mro, native, number, object_of, repr, string,
};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};
use super::time::{Round, object_to_ns};

/// Registry identity of `_lsprof.Profiler`.
pub static PROFILER_TYPE: TypeKey = TypeKey::new("_lsprof.Profiler");
/// Registry identity of `_lsprof.profiler_entry`.
pub static ENTRY_TYPE: TypeKey = TypeKey::new("_lsprof.profiler_entry");
/// Registry identity of `_lsprof.profiler_subentry`.
pub static SUBENTRY_TYPE: TypeKey = TypeKey::new("_lsprof.profiler_subentry");

/// `PY_MONITORING_PROFILER_ID`.
const PROFILER_ID: i64 = 2;

const POF_ENABLED: u8 = 0x1;
const POF_SUBCALLS: u8 = 0x2;
const POF_BUILTINS: u8 = 0x4;

/// The identity an entry is keyed by: a code object, or a builtin's `MethodDef` (`m_ml`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    /// The address of a code object (the collector does not move objects).
    Code(usize),
    /// The address of a builtin's static definition.
    Def(usize),
}

/// `ProfilerSubEntry`: calls of one entry from one caller.
#[derive(Default)]
struct SubEntry {
    tt: i64,
    it: i64,
    callcount: i64,
    recursivecallcount: i64,
    recursion_level: i64,
}

/// `ProfilerEntry`: one function or builtin.
struct Entry {
    /// The code object, or the descriptive `str` of a builtin.
    user: Value,
    tt: i64,
    it: i64,
    callcount: i64,
    recursivecallcount: i64,
    recursion_level: i64,
    /// Callees by entry index, in first-call order.
    calls: Vec<(usize, SubEntry)>,
}

impl Entry {
    fn sub_entry(&mut self, callee: usize) -> Option<&mut SubEntry> {
        self.calls
            .iter_mut()
            .find(|(index, _)| *index == callee)
            .map(|(_, sub)| sub)
    }
}

/// `ProfilerContext`: one active call.
struct Context {
    t0: i64,
    subt: i64,
    entry: usize,
}

#[derive(Default)]
struct State {
    entries: Vec<Entry>,
    index: HashMap<Key, usize>,
    /// The active calls, innermost last (CPython's `currentProfilerContext` chain).
    contexts: Vec<Context>,
}

impl State {
    /// CPython's `Stop`: closes `context` (already popped) as a call of `entry`; `tt` is the
    /// elapsed time.
    fn stop(&mut self, flags: u8, context: &Context, entry: usize, tt: i64) {
        let it = tt - context.subt;
        let caller = self.contexts.last_mut().map(|previous| {
            previous.subt += tt;
            previous.entry
        });
        let callee = &mut self.entries[entry];
        callee.recursion_level -= 1;
        if callee.recursion_level == 0 {
            callee.tt += tt;
        } else {
            callee.recursivecallcount += 1;
        }
        callee.it += it;
        callee.callcount += 1;
        if flags & POF_SUBCALLS != 0
            && let Some(caller) = caller
            && let Some(sub) = self.entries[caller].sub_entry(entry)
        {
            sub.recursion_level -= 1;
            if sub.recursion_level == 0 {
                sub.tt += tt;
            } else {
                sub.recursivecallcount += 1;
            }
            sub.it += it;
            sub.callcount += 1;
        }
    }
}

/// The `Profiler` payload (`ProfilerObject`).
struct Profiler {
    state: RefCell<State>,
    flags: Cell<u8>,
    /// Calls of the external timer in progress (`activeTimers`).
    active_timers: Cell<u32>,
    /// The external timer, or `None` for the built-in perf counter.
    timer: Cell<Value>,
    timeunit: Cell<f64>,
    /// `sys.monitoring.MISSING`.
    missing: Cell<Value>,
}

// SAFETY: `trace` reports the timer, `MISSING` and every entry's user object; the payload
// owns only Rust memory.
unsafe impl native::NativeObject for Profiler {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.timer.get());
        tracer.value(self.missing.get());
        if let Ok(state) = self.state.try_borrow() {
            for entry in &state.entries {
                tracer.value(entry.user);
            }
        }
    }

    fn external_bytes(&self) -> usize {
        self.state.try_borrow().map_or(0, |state| {
            state.entries.capacity() * size_of::<Entry>()
                + state
                    .entries
                    .iter()
                    .map(|entry| entry.calls.capacity() * size_of::<(usize, SubEntry)>())
                    .sum::<usize>()
                + state.index.capacity() * size_of::<(Key, usize)>()
                + state.contexts.capacity() * size_of::<Context>()
        })
    }
}

fn profiler(value: &Value) -> &Profiler {
    native::get::<Profiler>(value).expect("method descriptor validates the receiver")
}

/// Stores a traced value in `cell`, with the write barrier of the profiler `this`.
fn store(rt: &Rt, this: Value, cell: &Cell<Value>, value: Value) {
    rt.barrier_object(object_of(this).expect("profiler object"));
    cell.set(value);
}

/// `PyTime_PerfCounterRaw`: nanoseconds of the monotonic clock `time.perf_counter` reads,
/// from an arbitrary origin.
fn perf_counter_ns() -> i64 {
    static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
    let elapsed = ORIGIN.elapsed().as_nanos();
    i64::try_from(elapsed).unwrap_or(i64::MAX)
}

/// The external timer's result as a `PyTime_t` (`CallExternalTimer` without the reporting).
fn external_time(rt: &mut Rt, timer: Value, timeunit: f64) -> PyResult<i64> {
    let result = call::call(rt, timer, &[], Value::NONE)?;
    if timeunit > 0.0 {
        // Integer ticks, scaled by `timeunit` in `getstats()` (`PyLong_AsInt64`).
        let ticks = number::index(rt, result)?;
        int::to_i64(ticks).ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int64_t",
            )
        })
    } else {
        // Seconds as a float (`_PyTime_FromSecondsObject(..., _PyTime_ROUND_FLOOR)`).
        object_to_ns(rt, result, 1_000_000_000, Round::Floor)
    }
}

/// CPython's `call_timer`: an external timer's failure is reported as unraisable and reads 0.
fn call_timer(rt: &mut Rt, this: Value) -> i64 {
    let payload = profiler(&this);
    let timer = payload.timer.get();
    if timer.is_none() {
        return perf_counter_ns();
    }
    payload.active_timers.set(payload.active_timers.get() + 1);
    let result = external_time(rt, timer, payload.timeunit.get()).unwrap_or_else(|_| {
        let shown = repr::repr(rt, timer).map_or_else(
            |_| {
                rt.clear_exception();
                "?".to_owned()
            },
            |shown| text(shown).unwrap_or_default(),
        );
        vm::traceback::write_unraisable_message(
            // SAFETY: native entry points receive the executing thread's linked runtime.
            unsafe { VmThread::from_rt(rt) },
            Value::NONE,
            &format!("Exception ignored while calling _lsprof timer {shown}"),
        );
        0
    });
    let payload = profiler(&this);
    payload.active_timers.set(payload.active_timers.get() - 1);
    result
}

/// The `str` of `text`, if it is one.
fn text(value: Value) -> Option<String> {
    Gc::<string::Str>::downcast(value).map(|text| text.to_string())
}

/// CPython's `normalizeUserObj` for a `builtin_function_or_method`: a descriptive string,
/// because keeping `__self__` alive is not wanted.
fn describe_builtin(rt: &mut Rt, function: Value) -> PyResult<Value> {
    let native = Gc::<descr::NativeFunction>::downcast(function).expect("builtin function");
    let name = native.def().name;
    let bound = native.bound();
    // `m_module`: the `__module__` the function reports (`None` stands for NULL).
    let module_attribute = intern::intern_static(rt, "__module__")?;
    let module = attribute::getattr_opt(rt, function, module_attribute)
        .unwrap_or_else(|_| {
            rt.clear_exception();
            None
        })
        .filter(|module| !module.is_none());
    if bound.is_none() || bound.is_unbound() {
        // A built-in function: `<module.name>`, or `<name>` for `builtins`.
        let module_name = module.and_then(|module| {
            text(module).or_else(|| {
                let dunder_name = rt.name(objects::Name::DunderName);
                let name = attribute::getattr_opt(rt, module, dunder_name).unwrap_or_else(|_| {
                    rt.clear_exception();
                    None
                });
                name.and_then(text)
            })
        });
        let label = match module_name {
            Some(module) if module != "builtins" => format!("<{module}.{name}>"),
            _ => format!("<{name}>"),
        };
        return string::from_str(rt, &label);
    }
    // A built-in method: `repr(getattr(type(__self__), __name__))` when the type has it.
    let key = string::from_str(rt, name)?;
    let key = Gc::<string::Str>::downcast(key).expect("str");
    if let Some(attribute) = mro::lookup(rt.type_of(bound), key) {
        match repr::repr(rt, attribute) {
            Ok(text) => return Ok(text),
            Err(_) => rt.clear_exception(),
        }
    }
    let label = match module.and_then(text) {
        Some(module) => format!("<built-in method {module}.{name}>"),
        None => format!("<built-in method {name}>"),
    };
    string::from_str(rt, &label)
}

/// True for a `builtin_function_or_method` (`PyCFunction_Check`).
fn is_builtin_function(rt: &Rt, value: Value) -> bool {
    Gc::<descr::NativeFunction>::downcast(value).is_some()
        && mro::base_chain(rt.type_of(value))
            .any(|class| class.builtin.get() == Some(BuiltinType::BuiltinFunction))
}

/// CPython's `ptrace_enter_call`.
fn enter_call(rt: &mut Rt, this: Value, key: Key, user: Value) -> PyResult<()> {
    let payload = profiler(&this);
    if payload.active_timers.get() != 0 {
        return Ok(());
    }
    let existing = payload.state.borrow().index.get(&key).copied();
    let entry = if let Some(entry) = existing {
        entry
    } else {
        // `normalizeUserObj`; a failure is dropped as CPython drops it (`POF_NOMEMORY`
        // aside, which cannot happen here).
        let user = if is_builtin_function(rt, user) {
            let Ok(user) = describe_builtin(rt, user) else {
                rt.clear_exception();
                return Ok(());
            };
            user
        } else {
            user
        };
        let payload = profiler(&this);
        rt.barrier_object(object_of(this).expect("profiler object"));
        let mut state = payload.state.borrow_mut();
        let entry = state.entries.len();
        state.entries.push(Entry {
            user,
            tt: 0,
            it: 0,
            callcount: 0,
            recursivecallcount: 0,
            recursion_level: 0,
            calls: Vec::new(),
        });
        state.index.insert(key, entry);
        entry
    };
    let payload = profiler(&this);
    let flags = payload.flags.get();
    {
        let mut state = payload.state.borrow_mut();
        let caller = state.contexts.last().map(|context| context.entry);
        state.contexts.push(Context {
            t0: 0,
            subt: 0,
            entry,
        });
        state.entries[entry].recursion_level += 1;
        if flags & POF_SUBCALLS != 0
            && let Some(caller) = caller
        {
            let calls = &mut state.entries[caller];
            if calls.sub_entry(entry).is_none() {
                calls.calls.push((entry, SubEntry::default()));
            }
            calls.sub_entry(entry).expect("just added").recursion_level += 1;
        }
    }
    native::sync_external::<Profiler>(rt, &this);
    let t0 = call_timer(rt, this);
    // The timer's own events are ignored and `clear()` refuses to run inside it, so the
    // context pushed above is still the innermost.
    if let Some(context) = profiler(&this).state.borrow_mut().contexts.last_mut() {
        context.t0 = t0;
    }
    Ok(())
}

/// CPython's `ptrace_leave_call`.
fn leave_call(rt: &mut Rt, this: Value, key: Key) {
    let payload = profiler(&this);
    if payload.active_timers.get() != 0 || payload.state.borrow().contexts.is_empty() {
        return;
    }
    let now = call_timer(rt, this);
    let payload = profiler(&this);
    let flags = payload.flags.get();
    let mut state = payload.state.borrow_mut();
    let Some(context) = state.contexts.pop() else {
        return;
    };
    if let Some(&entry) = state.index.get(&key) {
        state.stop(flags, &context, entry, now - context.t0);
    }
}

/// CPython's `flush_unmatched`: closes every active call.
fn flush_unmatched(rt: &mut Rt, this: Value) {
    while !profiler(&this).state.borrow().contexts.is_empty() {
        let now = call_timer(rt, this);
        let payload = profiler(&this);
        let flags = payload.flags.get();
        let mut state = payload.state.borrow_mut();
        if let Some(context) = state.contexts.pop() {
            state.stop(flags, &context, context.entry, now - context.t0);
        }
    }
}

/// `sys.monitoring`, or CPython's `RuntimeError` when it is gone.
fn monitoring(rt: &mut Rt) -> PyResult<Value> {
    crate::sys::get(rt, "monitoring")?
        .ok_or_else(|| rt.raise(Exc::RuntimeError, "lost sys.monitoring"))
}

/// `PyObject_CallMethod(object, name, ...)`.
fn call_method(rt: &mut Rt, object: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let name = intern::intern_static(rt, name)?;
    let method = attribute::getattr(rt, object, name)?;
    call::call(rt, method, args, Value::NONE)
}

/// `(event, callback method)` pairs CPython registers (`callback_table`).
const CALLBACKS: [(u32, &str); 9] = [
    (0, "_pystart_callback"),   // PY_START
    (1, "_pystart_callback"),   // PY_RESUME
    (14, "_pythrow_callback"),  // PY_THROW
    (2, "_pyreturn_callback"),  // PY_RETURN
    (3, "_pyreturn_callback"),  // PY_YIELD
    (13, "_pyreturn_callback"), // PY_UNWIND
    (4, "_ccall_callback"),     // CALL
    (16, "_creturn_callback"),  // C_RETURN
    (17, "_creturn_callback"),  // C_RAISE
];

const fn event_bit(event: u32) -> Value {
    Value::int(1_i64 << event).expect("event bits fit an int")
}

/// `setSubcalls`/`setBuiltins`.
fn set_flag(payload: &Profiler, flag: u8, on: bool) {
    let flags = payload.flags.get();
    payload
        .flags
        .set(if on { flags | flag } else { flags & !flag });
}

static ENABLE: Signature = Signature {
    name: "enable",
    qualified: "_lsprof.Profiler.enable",
    params: &["subcalls", "builtins"],
    positional_only: 0,
    positional: 2,
    required: 0,
};

/// `Profiler.enable(subcalls=True, builtins=True)`.
fn enable(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [subcalls, builtins] = clinic::bind(rt, &ENABLE, args, names)?;
    let subcalls = clinic::flag(rt, subcalls, true)?;
    let builtins = clinic::flag(rt, builtins, true)?;
    let payload = profiler(&this);
    set_flag(payload, POF_SUBCALLS, subcalls);
    set_flag(payload, POF_BUILTINS, builtins);
    let monitoring = monitoring(rt)?;
    let tool = Value::int(PROFILER_ID).expect("tool id");
    let tool_name = intern::intern_static(rt, "cProfile")?;
    call_method(rt, monitoring, "use_tool_id", &[tool, tool_name])?;
    let mut all_events = 0_i64;
    for (event, method) in CALLBACKS {
        let name = intern::intern_static(rt, method)?;
        let callback = attribute::getattr(rt, this, name)?;
        call_method(
            rt,
            monitoring,
            "register_callback",
            &[tool, event_bit(event), callback],
        )?;
        all_events |= 1 << event;
    }
    let events = Value::int(all_events).expect("event set");
    call_method(rt, monitoring, "set_events", &[tool, events])?;
    let payload = profiler(&this);
    payload.flags.set(payload.flags.get() | POF_ENABLED);
    Ok(Value::NONE)
}

/// `Profiler.disable()`.
fn disable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let payload = profiler(&this);
    if payload.active_timers.get() != 0 {
        return Err(rt.raise(
            Exc::RuntimeError,
            "cannot disable profiler in external timer",
        ));
    }
    if payload.flags.get() & POF_ENABLED != 0 {
        let monitoring = monitoring(rt)?;
        let tool = Value::int(PROFILER_ID).expect("tool id");
        for (event, _) in CALLBACKS {
            call_method(
                rt,
                monitoring,
                "register_callback",
                &[tool, event_bit(event), Value::NONE],
            )?;
        }
        let none = Value::int(0).expect("event set");
        call_method(rt, monitoring, "set_events", &[tool, none])?;
        call_method(rt, monitoring, "free_tool_id", &[tool])?;
        let payload = profiler(&this);
        payload.flags.set(payload.flags.get() & !POF_ENABLED);
        flush_unmatched(rt, this);
    }
    Ok(Value::NONE)
}

/// `Profiler.clear()`.
fn clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let payload = profiler(&this);
    if payload.active_timers.get() != 0 {
        return Err(rt.raise(Exc::RuntimeError, "cannot clear profiler in external timer"));
    }
    *payload.state.borrow_mut() = State::default();
    native::sync_external::<Profiler>(rt, &this);
    Ok(Value::NONE)
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_lsprof types")
}

/// `Profiler.getstats()`.
fn getstats(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let payload = profiler(&this);
    let factor = if payload.timer.get().is_none() || payload.timeunit.get() == 0.0 {
        1e-9
    } else {
        payload.timeunit.get()
    };
    let entry_type = registered(rt, &ENTRY_TYPE);
    let subentry_type = registered(rt, &SUBENTRY_TYPE);
    let result = list::from_slice(rt, &[])?;
    let result = Gc::<list::List>::downcast(result).expect("list");
    let count = payload.state.borrow().entries.len();
    for index in 0..count {
        let (user, callcount, reccount, tt, it, callees) = {
            let state = profiler(&this).state.borrow();
            let entry = &state.entries[index];
            let callees: Vec<_> = entry
                .calls
                .iter()
                .map(|(callee, sub)| {
                    (
                        state.entries[*callee].user,
                        sub.callcount,
                        sub.recursivecallcount,
                        sub.tt,
                        sub.it,
                    )
                })
                .collect();
            (
                entry.user,
                entry.callcount,
                entry.recursivecallcount,
                entry.tt,
                entry.it,
                callees,
            )
        };
        if callcount == 0 {
            continue;
        }
        let calls = if callees.is_empty() {
            Value::NONE
        } else {
            let sublist = list::from_slice(rt, &[])?;
            let target = Gc::<list::List>::downcast(sublist).expect("list");
            for (code, callcount, reccount, tt, it) in callees {
                let values = [
                    code,
                    int::from_i64(rt, callcount)?,
                    int::from_i64(rt, reccount)?,
                    Value::from_f64(factor * tt as f64),
                    Value::from_f64(factor * it as f64),
                ];
                let info = structseq::new(rt, subentry_type, &values)?;
                list::append(rt, target, info)?;
            }
            sublist
        };
        let values = [
            user,
            int::from_i64(rt, callcount)?,
            int::from_i64(rt, reccount)?,
            Value::from_f64(factor * tt as f64),
            Value::from_f64(factor * it as f64),
            calls,
        ];
        let info = structseq::new(rt, entry_type, &values)?;
        list::append(rt, result, info)?;
    }
    Ok(result.value(rt))
}

/// Binds exactly `N` positional arguments of a callback, with clinic's messages.
fn callback_args<const N: usize>(
    rt: &mut Rt,
    signature: &Signature,
    args: &[Value],
    names: Value,
) -> PyResult<[Value; N]> {
    clinic::bind(rt, signature, args, names)
}

const fn callback_signature(name: &'static str, params: &'static [&'static str]) -> Signature {
    Signature {
        name,
        qualified: name,
        params,
        positional_only: params.len(),
        positional: params.len(),
        required: params.len(),
    }
}

static PYSTART: Signature =
    callback_signature("_pystart_callback", &["code", "instruction_offset"]);
static PYTHROW: Signature = callback_signature(
    "_pythrow_callback",
    &["code", "instruction_offset", "exception"],
);
static PYRETURN: Signature = callback_signature(
    "_pyreturn_callback",
    &["code", "instruction_offset", "retval"],
);
static CCALL: Signature = callback_signature(
    "_ccall_callback",
    &["code", "instruction_offset", "callable", "self_arg"],
);
static CRETURN: Signature = callback_signature(
    "_creturn_callback",
    &["code", "instruction_offset", "callable", "self_arg"],
);

fn code_key(code: Value) -> Key {
    Key::Code(object_of(code).map_or(0, |object| object.as_ptr().addr()))
}

fn pystart_callback(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [code, _] = callback_args(rt, &PYSTART, args, names)?;
    enter_call(rt, this, code_key(code), code)?;
    Ok(Value::NONE)
}

fn pythrow_callback(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [code, _, _] = callback_args(rt, &PYTHROW, args, names)?;
    enter_call(rt, this, code_key(code), code)?;
    Ok(Value::NONE)
}

fn pyreturn_callback(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [code, _, _] = callback_args(rt, &PYRETURN, args, names)?;
    leave_call(rt, this, code_key(code));
    Ok(Value::NONE)
}

/// CPython's `get_cfunc_from_callable`: the builtin function a `CALL` targets, converting a
/// method descriptor called with a receiver into the bound builtin.
fn builtin_callee(rt: &mut Rt, this: Value, callable: Value, self_arg: Value) -> Option<Value> {
    if is_builtin_function(rt, callable) {
        return Some(callable);
    }
    let function = Gc::<descr::NativeFunction>::downcast(callable)?;
    if rt.type_of(callable).builtin.get() != Some(BuiltinType::MethodDescriptor)
        || self_arg == profiler(&this).missing.get()
    {
        return None;
    }
    let owner = function.owner()?;
    if !descr::receiver_fits(rt.type_of(self_arg), owner) {
        return None;
    }
    descr::new_native_function(rt, function.def(), self_arg)
        .inspect_err(|_| rt.clear_exception())
        .ok()
        .filter(|&method| is_builtin_function(rt, method))
}

fn def_key(callee: Value) -> Key {
    let def = descr::native_def(callee).expect("builtin function");
    Key::Def(core::ptr::from_ref(def).addr())
}

fn ccall_callback(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [_, _, callable, self_arg] = callback_args(rt, &CCALL, args, names)?;
    if profiler(&this).flags.get() & POF_BUILTINS != 0
        && let Some(callee) = builtin_callee(rt, this, callable, self_arg)
    {
        enter_call(rt, this, def_key(callee), callee)?;
    }
    Ok(Value::NONE)
}

fn creturn_callback(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [_, _, callable, self_arg] = callback_args(rt, &CRETURN, args, names)?;
    if profiler(&this).flags.get() & POF_BUILTINS != 0
        && let Some(callee) = builtin_callee(rt, this, callable, self_arg)
    {
        leave_call(rt, this, def_key(callee));
    }
    Ok(Value::NONE)
}

/// `Profiler.__new__` (`PyType_GenericNew`): an idle profiler with the built-in timer.
fn profiler_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("__new__ receives its class");
    native::alloc(
        rt,
        ty,
        Profiler {
            state: RefCell::new(State::default()),
            flags: Cell::new(0),
            active_timers: Cell::new(0),
            timer: Cell::new(Value::NONE),
            timeunit: Cell::new(0.0),
            missing: Cell::new(Value::NONE),
        },
    )
}

static INIT: Signature = Signature {
    name: "Profiler",
    qualified: "_lsprof.Profiler",
    params: &["timer", "timeunit", "subcalls", "builtins"],
    positional_only: 0,
    positional: 4,
    required: 0,
};

/// `Profiler.__init__(timer=None, timeunit=0.0, subcalls=True, builtins=True)`.
fn profiler_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [timer, timeunit, subcalls, builtins] = clinic::bind(rt, &INIT, args, names)?;
    let timeunit = if timeunit.is_missing() {
        0.0
    } else {
        number::as_f64(rt, timeunit)?
    };
    let subcalls = clinic::flag(rt, subcalls, true)?;
    let builtins = clinic::flag(rt, builtins, true)?;
    let payload = profiler(&this);
    if payload.active_timers.get() != 0 {
        return Err(rt.raise(
            Exc::RuntimeError,
            "cannot initialize profiler in external timer",
        ));
    }
    set_flag(payload, POF_SUBCALLS, subcalls);
    set_flag(payload, POF_BUILTINS, builtins);
    payload.timeunit.set(timeunit);
    // `timer=None` is the C default NULL: the built-in timer.
    let timer = if timer.is_missing() {
        Value::NONE
    } else {
        timer
    };
    store(rt, this, &payload.timer, timer);
    let monitoring = monitoring(rt)?;
    let name = intern::intern_static(rt, "MISSING")?;
    let missing = attribute::getattr(rt, monitoring, name)?;
    store(rt, this, &profiler(&this).missing, missing);
    Ok(Value::NONE)
}

const GETSTATS_DOC: &str = "getstats($self, /)\n--\n\nlist of profiler_entry objects.\n\ngetstats() -> list of profiler_entry objects\n\nReturn all information collected by the profiler.\nEach profiler_entry is a tuple-like object with the\nfollowing attributes:\n\n    code          code object\n    callcount     how many times this was called\n    reccallcount  how many times called recursively\n    totaltime     total time in this entry\n    inlinetime    inline time in this entry (not in subcalls)\n    calls         details of the calls\n\nThe calls attribute is either None or a list of\nprofiler_subentry objects:\n\n    code          called code object\n    callcount     how many times this is called\n    reccallcount  how many times this is called recursively\n    totaltime     total time spent in this call\n    inlinetime    inline time (not in further subcalls)";

const PROFILER_DOC: &str = "Profiler(timer=None, timeunit=0.0, subcalls=True, builtins=True)\n--\n\nBuild a profiler object using the specified timer function.\n\nThe default timer is a fast built-in one based on real time.\nFor custom timer functions returning integers, 'timeunit' can\nbe a float specifying a scale (that is, how long each integer unit\nis, in seconds).";

static PROFILER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(profiler_new)),
    MethodDef::method("__init__", NativeFn::Keywords(profiler_init)).with_doc(
        "__init__($self, /, *args, **kwargs)\n--\n\nInitialize self.  See help(type(self)) for accurate signature.",
    ),
    MethodDef::method("getstats", NativeFn::NoArgs(getstats)).with_doc(GETSTATS_DOC),
    MethodDef::method("enable", NativeFn::Keywords(enable)).with_doc(
        "enable($self, /, subcalls=True, builtins=True)\n--\n\nStart collecting profiling information.\n\n  subcalls\n    If True, also records for each function\n    statistics separated according to its current caller.\n  builtins\n    If True, records the time spent in\n    built-in functions separately from their caller.",
    ),
    MethodDef::method("disable", NativeFn::NoArgs(disable))
        .with_doc("disable($self, /)\n--\n\nStop collecting profiling information."),
    MethodDef::method("clear", NativeFn::NoArgs(clear))
        .with_doc("clear($self, /)\n--\n\nClear all profiling information collected so far."),
    MethodDef::method("_pystart_callback", NativeFn::Keywords(pystart_callback))
        .with_doc("_pystart_callback($self, code, instruction_offset, /)\n--\n\n"),
    MethodDef::method("_pythrow_callback", NativeFn::Keywords(pythrow_callback))
        .with_doc("_pythrow_callback($self, code, instruction_offset, exception, /)\n--\n\n"),
    MethodDef::method("_pyreturn_callback", NativeFn::Keywords(pyreturn_callback))
        .with_doc("_pyreturn_callback($self, code, instruction_offset, retval, /)\n--\n\n"),
    MethodDef::method("_ccall_callback", NativeFn::Keywords(ccall_callback)).with_doc(
        "_ccall_callback($self, code, instruction_offset, callable, self_arg, /)\n--\n\n",
    ),
    MethodDef::method("_creturn_callback", NativeFn::Keywords(creturn_callback)).with_doc(
        "_creturn_callback($self, code, instruction_offset, callable, self_arg,\n                  /)\n--\n\n",
    ),
];

static ENTRY_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("code", Some("code object or built-in function name")),
    StructSeqField::named("callcount", Some("how many times this was called")),
    StructSeqField::named("reccallcount", Some("how many times called recursively")),
    StructSeqField::named("totaltime", Some("total time in this entry")),
    StructSeqField::named(
        "inlinetime",
        Some("inline time in this entry (not in subcalls)"),
    ),
    StructSeqField::named("calls", Some("details of the calls")),
];

static SUBENTRY_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("code", Some("called code object or built-in function name")),
    StructSeqField::named("callcount", Some("how many times this is called")),
    StructSeqField::named(
        "reccallcount",
        Some("how many times this is called recursively"),
    ),
    StructSeqField::named("totaltime", Some("total time spent in this call")),
    StructSeqField::named("inlinetime", Some("inline time (not in further subcalls)")),
];

fn install_types(vm: &mut VmThread) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "Profiler",
            module: "_lsprof",
            doc: Some(PROFILER_DOC),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: PROFILER_METHODS,
        },
        &[],
    )?;
    vm.register_type(&PROFILER_TYPE, ty);
    for (key, name, fields) in [
        (&ENTRY_TYPE, "profiler_entry", ENTRY_FIELDS),
        (&SUBENTRY_TYPE, "profiler_subentry", SUBENTRY_FIELDS),
    ] {
        let ty = structseq::new_type(
            &mut vm.rt,
            &StructSeqSpec {
                name,
                module: "_lsprof",
                doc: None,
                fields,
                n_in_sequence: fields.len(),
                constructible: true,
            },
        )?;
        vm.register_type(key, ty);
    }
    Ok(())
}

/// Creates `_lsprof`, the accelerator behind `cProfile` and `profiling.tracing`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&PROFILER_TYPE).is_none() {
        install_types(vm)?;
    }
    let module = crate::module::new(vm, "_lsprof")?;
    let doc = string::from_str(&mut vm.rt, "Fast profiler")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (name, key) in [
        ("Profiler", &PROFILER_TYPE),
        ("profiler_entry", &ENTRY_TYPE),
        ("profiler_subentry", &SUBENTRY_TYPE),
    ] {
        let ty = vm.registered_type(key).expect("_lsprof type").value(&vm.rt);
        crate::module::add(vm, module, name, ty)?;
    }
    Ok(module)
}
