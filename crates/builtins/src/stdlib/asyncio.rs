//! Native `_asyncio`: CPython's `Modules/_asynciomodule.c` (`Future`, `Task`, the running-loop
//! and current-task functions) over x2 instances (ADR 0111).
//!
//! `Future` and `Task` are `Instance`-family types whose C struct members are trailing fields,
//! so Python subclasses append theirs as for any class and the collector traces everything.
//! A field holding [`Value::UNBOUND`] is CPython's `NULL`. The C bit fields and the state live
//! in two small-int fields. The running loop and the running task are per-thread
//! native-module state (`asyncio.running_loop`, `asyncio.running_task`, keys declared in
//! `vm::coro` so the JavaScript runtime reads them too). `get_running_loop` and
//! `get_event_loop` finding no running loop first ask `vm::coro::asyncio_host_loop` (a
//! TypeScript-hosted thread's event loop; nothing in a Python-hosted one); native tasks are
//! found by `all_tasks` through a per-interpreter weak intrusive list
//! (`objects::weaklist`: two link fields in each task, as CPython's per-thread lists, which
//! hold no references).

use abi::Value;
use objects::weaklist::WeakListId;
use objects::{
    BuiltinType, ErrArg, Exc, Gc, InstanceLayout, MethodDef, Name, NativeFn, PyResult, Raised, Rt,
    Slot, Type, TypeFlags, attribute, attrs, call, compare, descr, dict, instance, intern, list,
    mro, number, repr, set, string, tuple, typeops,
};
use vm::coro::{ASYNCIO_RUNNING_LOOP, ASYNCIO_RUNNING_TASK};
use vm::generator::{self, AnyGen, GenKind, GenState, Sent, StepEnd, TaskStep};
use vm::{StateKey, TypeKey, VmThread};

use super::clinic::{self, Signature};
use super::contextvars;

/// Registry identity of `_asyncio.Future`.
pub static FUTURE_TYPE: TypeKey = TypeKey::new("_asyncio.Future");
/// Registry identity of `_asyncio.Task`.
pub static TASK_TYPE: TypeKey = TypeKey::new("_asyncio.Task");
/// Registry identity of `_asyncio.FutureIter`.
pub static FUTURE_ITER_TYPE: TypeKey = TypeKey::new("_asyncio.FutureIter");
static NATIVE_AWAITABLES: [&TypeKey; 2] = [&FUTURE_TYPE, &TASK_TYPE];
/// Registry identity of `_asyncio.TaskStepMethWrapper`.
pub static STEP_WRAPPER_TYPE: TypeKey = TypeKey::new("_asyncio.TaskStepMethWrapper");

/// The tuple of imported helpers and interned names (`H_*`, `N_*`).
static HELPERS: StateKey = StateKey::new("_asyncio.helpers");
/// The weak intrusive list of the registered native tasks (its id, a small int).
static TASKS: StateKey = StateKey::new("_asyncio.tasks");
/// The last task-name counter handed out (`Task-N`).
static NAME_COUNTER: StateKey = StateKey::new("_asyncio.name_counter");
/// The stock objects `BaseEventLoop.call_soon` runs on and the loop type checked against
/// them (`SOON_*`), resolved the first time a loop's `call_soon` is that function
/// ([`soon_parts`]); the loop part is replaced when another loop type (or version) comes.
static SOON: StateKey = StateKey::new("_asyncio.call_soon");

// Fields of a Future (and the head of a Task).
const F_LOOP: usize = 0;
const F_CALLBACK0: usize = 1;
const F_CONTEXT0: usize = 2;
const F_CALLBACKS: usize = 3;
const F_EXCEPTION: usize = 4;
const F_EXCEPTION_TB: usize = 5;
const F_RESULT: usize = 6;
const F_SOURCE_TB: usize = 7;
const F_CANCEL_MSG: usize = 8;
const F_CANCELLED_EXC: usize = 9;
const F_AWAITED_BY: usize = 10;
const F_STATE: usize = 11;
const F_FLAGS: usize = 12;
/// The `__dict__` field.
const DICT_FIELD: u16 = 13;
const FUTURE_FIELDS: u16 = 14;
// The fields a Task adds.
const T_FUT_WAITER: usize = 14;
const T_CORO: usize = 15;
const T_NAME: usize = 16;
const T_CONTEXT: usize = 17;
const T_NUM_CANCELS: usize = 18;
/// The registry links ([`TASKS`]): the next and the previous task.
const T_NEXT: usize = 19;
const T_PREV: usize = 20;
const TASK_FIELDS: u16 = 21;
// Fields of the helper objects.
const ITER_FUTURE: usize = 0;
const STEP_TASK: usize = 0;
const STEP_ARG: usize = 1;

// `fut_state`.
const PENDING: i64 = 0;
const CANCELLED: i64 = 1;
const FINISHED: i64 = 2;

// The C bit fields.
const LOG_TB: i64 = 1;
const BLOCKING: i64 = 2;
const AWAITED_BY_IS_SET: i64 = 4;
const IS_TASK: i64 = 8;
const MUST_CANCEL: i64 = 16;
const LOG_DESTROY_PENDING: i64 = 32;

// Helpers imported by `module_init`, then interned names.
const H_GET_EVENT_LOOP_POLICY: usize = 0;
const H_FUTURE_REPR: usize = 1;
const H_INVALID_STATE: usize = 2;
const H_CANCELLED_ERROR: usize = 3;
const H_TASK_REPR: usize = 4;
const H_TASK_GET_STACK: usize = 5;
const H_TASK_PRINT_STACK: usize = 6;
const H_ISCOROUTINE: usize = 7;
const H_EXTRACT_STACK: usize = 8;
const H_NON_ASYNCIO_TASKS: usize = 9;
const H_NON_ASYNCIO_EAGER: usize = 10;
const H_TYPECACHE: usize = 11;
const H_CONTEXT_KWNAMES: usize = 12;
const NAMES: [&str; 39] = [
    "call_soon",
    "get_debug",
    "get_event_loop",
    "cancel",
    "add_done_callback",
    "_asyncio_future_blocking",
    "get_loop",
    "_loop",
    "is_running",
    "throw",
    "send",
    "result",
    "done",
    "call_exception_handler",
    "add",
    "discard",
    "value",
    "PENDING",
    "CANCELLED",
    "FINISHED",
    "_check_closed",
    "_call_soon",
    "_closed",
    "_debug",
    "_ready",
    "events",
    "Handle",
    "_context",
    "_callback",
    "_args",
    "_cancelled",
    "_repr",
    "_source_traceback",
    "BaseEventLoop",
    "__name__",
    "BaseEventLoop.call_soon",
    "asyncio.base_events",
    "Handle.__init__",
    "asyncio.events",
];
const N_FIRST: usize = 13;
const N_CALL_SOON: usize = N_FIRST;
const N_GET_DEBUG: usize = N_FIRST + 1;
const N_GET_EVENT_LOOP: usize = N_FIRST + 2;
const N_CANCEL: usize = N_FIRST + 3;
const N_ADD_DONE_CALLBACK: usize = N_FIRST + 4;
const N_BLOCKING: usize = N_FIRST + 5;
const N_GET_LOOP: usize = N_FIRST + 6;
const N_LOOP: usize = N_FIRST + 7;
const N_IS_RUNNING: usize = N_FIRST + 8;
const N_THROW: usize = N_FIRST + 9;
const N_SEND: usize = N_FIRST + 10;
const N_RESULT: usize = N_FIRST + 11;
const N_DONE: usize = N_FIRST + 12;
const N_CALL_EXCEPTION_HANDLER: usize = N_FIRST + 13;
const N_ADD: usize = N_FIRST + 14;
const N_DISCARD: usize = N_FIRST + 15;
const N_VALUE: usize = N_FIRST + 16;
const N_PENDING: usize = N_FIRST + 17;
const N_CHECK_CLOSED: usize = N_FIRST + 20;
const N_CALL_SOON_INNER: usize = N_FIRST + 21;
const N_CLOSED: usize = N_FIRST + 22;
const N_DEBUG: usize = N_FIRST + 23;
const N_READY: usize = N_FIRST + 24;
const N_EVENTS: usize = N_FIRST + 25;
const N_HANDLE: usize = N_FIRST + 26;
const N_CONTEXT_ATTR: usize = N_FIRST + 27;
const N_CALLBACK: usize = N_FIRST + 28;
const N_ARGS: usize = N_FIRST + 29;
const N_CANCELLED_ATTR: usize = N_FIRST + 30;
const N_REPR: usize = N_FIRST + 31;
const N_SOURCE_TB: usize = N_FIRST + 32;
const N_BASE_EVENT_LOOP: usize = N_FIRST + 33;
const N_DUNDER_NAME: usize = N_FIRST + 34;
const Q_CALL_SOON: usize = N_FIRST + 35;
const Q_BASE_EVENTS: usize = N_FIRST + 36;
const Q_HANDLE_INIT: usize = N_FIRST + 37;
const Q_EVENTS: usize = N_FIRST + 38;
/// The `Handle` attributes `Handle.__init__` sets, in its order.
const HANDLE_SLOTS: [usize; 7] = [
    N_CONTEXT_ATTR,
    N_LOOP,
    N_CALLBACK,
    N_ARGS,
    N_CANCELLED_ATTR,
    N_REPR,
    N_SOURCE_TB,
];
// The parts of [`SOON`].
const SOON_CALL_SOON: usize = 0;
const SOON_CHECK_CLOSED: usize = 1;
const SOON_INNER: usize = 2;
const SOON_GET_DEBUG: usize = 3;
const SOON_GLOBALS: usize = 4;
const SOON_EVENTS: usize = 5;
const SOON_HANDLE: usize = 6;
const SOON_HANDLE_VERSION: usize = 7;
const SOON_HANDLE_META_VERSION: usize = 8;
/// The globals of `Handle.__init__`: the `events` module's dict.
const SOON_EVENTS_GLOBALS: usize = 9;
const SOON_FIELDS: usize = 10;
const SOON_LOOP_TYPE: usize = SOON_FIELDS + HANDLE_SLOTS.len();
const SOON_LOOP_VERSION: usize = SOON_LOOP_TYPE + 1;
const SOON_LOOP_SHADOW: usize = SOON_LOOP_TYPE + 2;
/// The keys version of the loop dict whose entries the codes that follow name ([`INLINE_ONLY`]
/// when none does; `0`: none cached; `-1`: the attributes are not plain instance values for
/// this loop type version).
const SOON_KEYS: usize = SOON_LOOP_TYPE + 3;
/// Where `_closed`, `_debug` and `_ready` are (the order of [`LOOP_STATE`]): a dict entry
/// index, or `-1 - index` for inline value `index`.
const SOON_STATE_AT: usize = SOON_LOOP_TYPE + 4;
const SOON_COUNT: usize = SOON_STATE_AT + LOOP_STATE.len();
/// [`SOON_KEYS`] when every attribute of [`LOOP_STATE`] is an inline value.
const INLINE_ONLY: i64 = 1 << 32;
/// The loop attributes `call_soon` reads.
const LOOP_STATE: [usize; 3] = [N_CLOSED, N_DEBUG, N_READY];
const HELPER_COUNT: usize = N_FIRST + NAMES.len();

/// Creates `_asyncio`: the types, then (as CPython's `module_exec` does after adding them,
/// since `asyncio` imports this module) the helpers from `asyncio`, `traceback` and `weakref`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_asyncio")?;
    let doc = string::from_str(&mut vm.rt, "Accelerator module for asyncio")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let future = install_type(
        vm,
        &FUTURE_TYPE,
        "Future",
        future_layout(FUTURE_FIELDS),
        TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
        FUTURE_METHODS,
        Some(DOC_FUTURE_INIT),
        &[],
    )?;
    let task = install_type(
        vm,
        &TASK_TYPE,
        "Task",
        future_layout(TASK_FIELDS),
        TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
        TASK_METHODS,
        Some(DOC_TASK_INIT),
        &[future],
    )?;
    install_type(
        vm,
        &FUTURE_ITER_TYPE,
        "FutureIter",
        instance::layout(1),
        TypeFlags::NONE,
        FUTURE_ITER_METHODS,
        None,
        &[],
    )?;
    vm::coro::register_native_send(vm::coro::NativeSend {
        ty: &FUTURE_ITER_TYPE,
        send: iter_am_send,
        ready: iter_ready,
        awaitables: &NATIVE_AWAITABLES,
        awaited: future_awaited,
        await_ready: future_ready,
    });
    install_type(
        vm,
        &STEP_WRAPPER_TYPE,
        "TaskStepMethWrapper",
        instance::layout(2),
        TypeFlags::NONE,
        STEP_WRAPPER_METHODS,
        None,
        &[],
    )?;
    let future_value = future.value(&vm.rt);
    crate::module::add(vm, module, "Future", future_value)?;
    let task_value = task.value(&vm.rt);
    crate::module::add(vm, module, "Task", task_value)?;
    for def in MODULE_FUNCTIONS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    let helpers = import_helpers(&mut vm.rt)?;
    vm.set_state(&HELPERS, helpers);
    if vm.state(&TASKS).is_unbound() {
        // Once per interpreter: a re-import keeps the tasks registered so far.
        let tasks = vm.rt.weak_list_new(T_NEXT, T_PREV);
        let index = i64::try_from(tasks.index()).expect("a few lists");
        vm.set_state(&TASKS, small(index));
    }
    vm.set_task_step_hooks(generator::TaskStepHooks {
        probe: probe_step,
        enter: enter_step,
        finish: finish_step,
        abandon: abandon_step,
    });
    if vm.state(&NAME_COUNTER).is_unbound() {
        vm.set_state(&NAME_COUNTER, small(0));
    }
    Ok(module)
}

/// The layout of a Future (or Task) with `fields` fields, the dict at [`DICT_FIELD`].
const fn future_layout(fields: u16) -> InstanceLayout {
    InstanceLayout {
        dict_field: DICT_FIELD,
        ..instance::layout(fields)
    }
}

#[expect(clippy::too_many_arguments, reason = "one static type description")]
fn install_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    layout: InstanceLayout,
    flags: TypeFlags,
    methods: &'static [MethodDef],
    doc: Option<&'static str>,
    bases: &[Gc<Type>],
) -> PyResult<Gc<Type>> {
    let class = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name,
            module: "_asyncio",
            doc,
            layout,
            flags,
            methods,
        },
        bases,
    )?;
    vm.register_type(key, class);
    Ok(class)
}

/// `module_init`: the helpers CPython's module state holds, then the interned names.
fn import_helpers(rt: &mut Rt) -> PyResult<Value> {
    rt.import_module("asyncio")?;
    let mut values = [Value::NONE; HELPER_COUNT];
    let events = rt.import_module("asyncio.events")?;
    values[H_GET_EVENT_LOOP_POLICY] = module_attr(rt, events, "_get_event_loop_policy")?;
    let base_futures = rt.import_module("asyncio.base_futures")?;
    values[H_FUTURE_REPR] = module_attr(rt, base_futures, "_future_repr")?;
    let exceptions = rt.import_module("asyncio.exceptions")?;
    values[H_INVALID_STATE] = module_attr(rt, exceptions, "InvalidStateError")?;
    values[H_CANCELLED_ERROR] = module_attr(rt, exceptions, "CancelledError")?;
    let base_tasks = rt.import_module("asyncio.base_tasks")?;
    values[H_TASK_REPR] = module_attr(rt, base_tasks, "_task_repr")?;
    values[H_TASK_GET_STACK] = module_attr(rt, base_tasks, "_task_get_stack")?;
    values[H_TASK_PRINT_STACK] = module_attr(rt, base_tasks, "_task_print_stack")?;
    let coroutines = rt.import_module("asyncio.coroutines")?;
    values[H_ISCOROUTINE] = module_attr(rt, coroutines, "iscoroutine")?;
    let traceback = rt.import_module("traceback")?;
    values[H_EXTRACT_STACK] = module_attr(rt, traceback, "extract_stack")?;
    let weak = rt.import_module("weakref")?;
    let weak_set = module_attr(rt, weak, "WeakSet")?;
    values[H_NON_ASYNCIO_TASKS] = call::call(rt, weak_set, &[], Value::NONE)?;
    values[H_NON_ASYNCIO_EAGER] = set::new(rt)?;
    values[H_TYPECACHE] = set::new(rt)?;
    let context = intern::intern_static(rt, "context")?;
    values[H_CONTEXT_KWNAMES] = tuple::from_slice(rt, &[context])?;
    for (index, text) in NAMES.iter().enumerate() {
        values[N_FIRST + index] = intern::intern_static(rt, text)?;
    }
    tuple::from_slice(rt, &values)
}

fn module_attr(rt: &mut Rt, module: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, module, key)
}

// ---- small helpers ------------------------------------------------------------------------

const fn small(value: i64) -> Value {
    Value::int(value).expect("small counters are immediate ints")
}

fn helper(rt: &mut Rt, index: usize) -> Value {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let helpers = unsafe { VmThread::from_rt(rt) }.state(&HELPERS);
    tuple::item(
        Gc::<tuple::Tuple>::exact(helpers).expect("_asyncio helpers installed"),
        index,
    )
}

fn helper_class(rt: &mut Rt, index: usize) -> Gc<Type> {
    let value = helper(rt, index);
    Gc::<Type>::downcast(value).expect("asyncio exception classes are classes")
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_asyncio initialized")
}

fn get(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("_asyncio instance").get(index)
}

fn put(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("_asyncio instance")
        .set(rt, index, value);
}

/// A field, `None` for `NULL`.
fn opt(rt: &Rt, this: Value, index: usize) -> Option<Value> {
    let value = get(rt, this, index);
    (!value.is_unbound()).then_some(value)
}

/// A field as Python sees it: `NULL` reads `None`.
fn or_none(rt: &Rt, this: Value, index: usize) -> Value {
    opt(rt, this, index).unwrap_or(Value::NONE)
}

fn int_field(rt: &Rt, this: Value, index: usize) -> i64 {
    let value = get(rt, this, index);
    if value.is_int() { value.as_int() } else { 0 }
}

fn flag(rt: &Rt, this: Value, bit: i64) -> bool {
    int_field(rt, this, F_FLAGS) & bit != 0
}

fn set_flag(rt: &Rt, this: Value, bit: i64, on: bool) {
    let flags = int_field(rt, this, F_FLAGS);
    let flags = if on { flags | bit } else { flags & !bit };
    put(rt, this, F_FLAGS, small(flags));
}

fn fut_state(rt: &Rt, this: Value) -> i64 {
    int_field(rt, this, F_STATE)
}

fn set_fut_state(rt: &Rt, this: Value, state: i64) {
    put(rt, this, F_STATE, small(state));
}

/// Keeps `fut` registered for finalization exactly while its finalizer has work: an exception
/// nobody retrieved, or a Task still pending that should report its destruction. Instances are
/// registered at allocation (the types have `__del__`); a subclass with its own `__del__`
/// stays registered (`withdraw_native_finalizer`).
fn refresh_finalizer(rt: &mut Rt, fut: Value) {
    let pending_task = flag(rt, fut, IS_TASK)
        && fut_state(rt, fut) == PENDING
        && flag(rt, fut, LOG_DESTROY_PENDING);
    if flag(rt, fut, LOG_TB) || pending_task {
        rt.register_finalizer(fut);
        return;
    }
    let base = if task_check(rt, fut) {
        registered(rt, &TASK_TYPE)
    } else {
        registered(rt, &FUTURE_TYPE)
    };
    objects::finalize::withdraw_native_finalizer(rt, fut, base);
}

/// Clears `_log_traceback` (the exception was retrieved), withdrawing a finalizer it needed.
fn clear_log_tb(rt: &mut Rt, fut: Value) {
    if flag(rt, fut, LOG_TB) {
        set_flag(rt, fut, LOG_TB, false);
        refresh_finalizer(rt, fut);
    }
}

/// `future_is_alive`: `__init__` ran.
fn alive(rt: &Rt, this: Value) -> bool {
    !get(rt, this, F_LOOP).is_unbound()
}

fn ensure_alive(rt: &mut Rt, this: Value) -> PyResult<()> {
    if alive(rt, this) {
        Ok(())
    } else {
        Err(rt.raise(Exc::RuntimeError, "Future object is not initialized."))
    }
}

fn invalid_state(rt: &mut Rt, message: impl Into<ErrArg>) -> Raised {
    let class = helper_class(rt, H_INVALID_STATE);
    rt.raise_class(class, message)
}

fn not_initialized_state(rt: &mut Rt) -> Raised {
    invalid_state(rt, "Future object is not initialized.")
}

fn cannot_delete(rt: &mut Rt, this: Value, name: &str) -> Raised {
    let type_name = rt.type_name(this);
    rt.raise(
        Exc::AttributeError,
        format!("attribute '{name}' of '{type_name}' objects cannot be deleted"),
    )
}

fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let text = repr::repr(rt, value)?;
    Ok(Gc::<string::Str>::downcast(text)
        .expect("repr returns str")
        .to_string())
}

fn int_value(rt: &mut Rt, value: i64) -> PyResult<Value> {
    objects::int::from_i64(rt, value)
}

fn count_value(rt: &mut Rt, count: usize) -> PyResult<Value> {
    int_value(rt, i64::try_from(count).unwrap_or(i64::MAX))
}

/// `obj.name(*args)` with an interned name from the helpers.
fn call_attr(
    rt: &mut Rt,
    obj: Value,
    name: usize,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let key = helper(rt, name);
    let method = attribute::getattr(rt, obj, key)?;
    call::call(rt, method, args, kwnames)
}

fn is_subclass_instance(rt: &mut Rt, value: Value, key: &'static TypeKey) -> bool {
    let class = registered(rt, key);
    mro::is_subtype(rt.type_of(value), class)
}

fn is_exact(rt: &mut Rt, value: Value, key: &'static TypeKey) -> bool {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.is_registered_exact(value, key)
}

/// `Future_CheckExact || Task_CheckExact`.
fn native_exact(rt: &mut Rt, value: Value) -> bool {
    is_exact(rt, value, &FUTURE_TYPE) || is_exact(rt, value, &TASK_TYPE)
}

/// `TaskOrFuture_Check` (a Task is a Future).
fn native_future(rt: &mut Rt, value: Value) -> bool {
    is_subclass_instance(rt, value, &FUTURE_TYPE)
}

fn task_check(rt: &mut Rt, value: Value) -> bool {
    is_subclass_instance(rt, value, &TASK_TYPE)
}

fn exception_class(value: Value) -> Option<Gc<Type>> {
    Gc::<Type>::downcast(value).filter(|class| class.has_flags(TypeFlags::BASE_EXC_SUBCLASS))
}

fn exception_instance(rt: &Rt, value: Value) -> bool {
    rt.type_of(value).has_flags(TypeFlags::BASE_EXC_SUBCLASS)
}

/// `PyErr_GivenExceptionMatches(value, class)`.
fn given_matches(rt: &Rt, value: Value, class: Gc<Type>) -> bool {
    let ty = Gc::<Type>::downcast(value).unwrap_or_else(|| rt.type_of(value));
    mro::is_subtype(ty, class)
}

fn pending_matches_class(rt: &Rt, class: Gc<Type>) -> bool {
    rt.exception_class()
        .is_some_and(|pending| mro::is_subtype(pending, class))
}

/// `_PyErr_ChainExceptions1(saved)`: an exception raised since becomes the pending one with
/// `saved` as its context; otherwise `saved` is raised again.
fn chain_exceptions(rt: &mut Rt, saved: Value) -> Raised {
    if !rt.is_pending() {
        return rt.raise_value(saved);
    }
    let current = rt.take_exception();
    if current != saved
        && vm::traceback::set_exception_field(rt, current, Name::Context, saved).is_err()
    {
        rt.clear_exception();
    }
    rt.raise_value(current)
}

/// `_PyGen_FetchStopIterationValue` after a failed send: the value of a pending
/// `StopIteration`, or the pending error.
fn fetch_stop_iteration(rt: &mut Rt) -> PyResult<Value> {
    if !rt.pending_matches(Exc::StopIteration) {
        return Err(rt.raised());
    }
    let stop = rt.take_exception();
    let key = helper(rt, N_VALUE);
    attribute::getattr(rt, stop, key)
}

/// `PyIter_Send(coro, None)`.
fn iter_send(rt: &mut Rt, coro: Value) -> PyResult<Sent> {
    if let Some(object) = AnyGen::downcast(coro)
        && object.kind() != GenKind::AsyncGenerator
    {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        return generator::send(unsafe { VmThread::from_rt(rt) }, object, Value::NONE);
    }
    let result = match rt.type_of(coro).slot(Slot::Next) {
        Some(next) => call::call_method_value(rt, next, coro, &[], Value::NONE),
        None => call_attr(rt, coro, N_SEND, &[Value::NONE], Value::NONE),
    };
    match result {
        Ok(value) => Ok(Sent::Yielded(value)),
        Err(_) => fetch_stop_iteration(rt).map(Sent::Returned),
    }
}

/// `coro.throw(exc)` with the result classified as `PyIter_Send` does.
fn coro_throw(rt: &mut Rt, coro: Value, exc: Value) -> PyResult<Sent> {
    if let Some(object) = AnyGen::downcast(coro)
        && object.kind() != GenKind::AsyncGenerator
    {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        return generator::throw_args(unsafe { VmThread::from_rt(rt) }, object, &[exc]);
    }
    match call_attr(rt, coro, N_THROW, &[exc], Value::NONE) {
        Ok(value) => Ok(Sent::Yielded(value)),
        Err(_) => fetch_stop_iteration(rt).map(Sent::Returned),
    }
}

fn running_loop(rt: &mut Rt) -> Option<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let running = unsafe { VmThread::from_rt(rt) }.state(&ASYNCIO_RUNNING_LOOP);
    (!running.is_unbound() && !running.is_none()).then_some(running)
}

/// `get_event_loop`: the running loop, else `_get_event_loop_policy().get_event_loop()`.
fn event_loop(rt: &mut Rt) -> PyResult<Value> {
    if let Some(running) = running_loop(rt) {
        return Ok(running);
    }
    if let Some(hosted) = host_loop(rt)? {
        return Ok(hosted);
    }
    let policy_of = helper(rt, H_GET_EVENT_LOOP_POLICY);
    let policy = call::call(rt, policy_of, &[], Value::NONE)?;
    call_attr(rt, policy, N_GET_EVENT_LOOP, &[], Value::NONE)
}

/// The loop the thread's embedding host provides when none is running
/// (`vm::coro::asyncio_host_loop`: a TypeScript-hosted thread's event loop); `None` in a
/// Python-hosted thread.
fn host_loop(rt: &mut Rt) -> PyResult<Option<Value>> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    vm::coro::asyncio_host_loop(unsafe { VmThread::from_rt(rt) })
}

/// The helper string `index`.
fn name_str(rt: &mut Rt, index: usize) -> Gc<string::Str> {
    Gc::<string::Str>::exact(helper(rt, index)).expect("interned name")
}

/// True when the string `value` spells the helper string `index`.
fn spells(rt: &mut Rt, value: Value, index: usize) -> bool {
    let expected = name_str(rt, index);
    Gc::<string::Str>::exact(value).is_some_and(|value| string::eq(value, expected))
}

/// True when `function` is a Python function whose code is `qualname` (a helper string) and
/// whose globals are the module named `module` (a helper string).
fn stock_function(rt: &mut Rt, function: Value, qualname: usize, module: usize) -> bool {
    let Some(function) = Gc::<vm::function::Function>::exact(function) else {
        return false;
    };
    let Some(globals) = Gc::<dict::Dict>::exact(function.globals()) else {
        return false;
    };
    let name_key = name_str(rt, N_DUNDER_NAME);
    let name = dict::get_str(globals, name_key).unwrap_or(Value::NONE);
    spells(rt, function.code().qualname(), qualname) && spells(rt, name, module)
}

/// The class attribute `name` (a helper string) of `class`, through its MRO.
fn class_attribute(rt: &mut Rt, class: Gc<Type>, name: usize) -> Option<Value> {
    let key = name_str(rt, name);
    mro::lookup(class, key)
}

/// The trailing field of the `__slots__` member `name` (a helper string) `class` declares.
fn member_index(rt: &mut Rt, class: Gc<Type>, name: usize) -> Option<i64> {
    let descriptor = class_attribute(rt, class, name)?;
    let (owner, field) = descr::member_field(descriptor)?;
    (owner == class).then_some(i64::from(field))
}

/// The stock part of [`SOON`] when `function` is asyncio's own `BaseEventLoop.call_soon`
/// (its code and its module's name): its class's `_check_closed`, `_call_soon` and
/// `get_debug`, its module's globals, the `events` module, `events.Handle` (whose call is the
/// plain `__init__` call of asyncio's `Handle.__init__`) with its class and metaclass
/// versions and its member fields; the loop part is left `None`.
fn resolve_soon(rt: &mut Rt, function: Value) -> PyResult<Option<[Value; SOON_COUNT]>> {
    if !stock_function(rt, function, Q_CALL_SOON, Q_BASE_EVENTS) {
        return Ok(None);
    }
    let globals_value =
        Gc::<vm::function::Function>::exact(function).map_or(Value::NONE, |f| f.globals());
    let Some(globals) = Gc::<dict::Dict>::exact(globals_value) else {
        return Ok(None);
    };
    let class_key = name_str(rt, N_BASE_EVENT_LOOP);
    let Some(class) = dict::get_str(globals, class_key).and_then(Gc::<Type>::downcast) else {
        return Ok(None);
    };
    let events_key = name_str(rt, N_EVENTS);
    let Some(events) = dict::get_str(globals, events_key) else {
        return Ok(None);
    };
    let methods = [N_CALL_SOON, N_CHECK_CLOSED, N_CALL_SOON_INNER, N_GET_DEBUG]
        .map(|name| class_attribute(rt, class, name));
    let [Some(own), Some(check_closed), Some(inner), Some(get_debug)] = methods else {
        return Ok(None);
    };
    let handle_key = helper(rt, N_HANDLE);
    let Some(handle) = attribute::getattr_opt(rt, events, handle_key)? else {
        return Ok(None);
    };
    let Some(handle_class) = Gc::<Type>::downcast(handle) else {
        return Ok(None);
    };
    let typeops::ClassCallPlan::PythonInit {
        class_version,
        metatype_version,
        init,
    } = typeops::class_call_plan(rt, handle_class)
    else {
        return Ok(None);
    };
    if own != function || !stock_function(rt, init, Q_HANDLE_INIT, Q_EVENTS) {
        return Ok(None);
    }
    let mut parts = [Value::NONE; SOON_COUNT];
    parts[..SOON_FIELDS].copy_from_slice(&[
        function,
        check_closed,
        inner,
        get_debug,
        globals_value,
        events,
        handle,
        small(i64::from(class_version)),
        small(i64::from(metatype_version)),
        Gc::<vm::function::Function>::exact(init).map_or(Value::NONE, |f| f.globals()),
    ]);
    for (offset, name) in HANDLE_SLOTS.into_iter().enumerate() {
        let Some(field) = member_index(rt, handle_class, name) else {
            return Ok(None);
        };
        parts[SOON_FIELDS + offset] = small(field);
    }
    Ok(Some(parts))
}

/// True when the instance dict of a loop (field `shadow` of the cached [`SOON`] loop part,
/// `-1`: instances have none) holds none of the four method names the fast path relies on.
fn methods_unshadowed(rt: &mut Rt, event_loop: Value, shadow: i64) -> bool {
    let Ok(field) = u32::try_from(shadow) else {
        return true;
    };
    let namespace = instance::field(rt, event_loop, field);
    if namespace.is_unbound() {
        return true;
    }
    let Some(namespace) = Gc::<dict::Dict>::exact(namespace) else {
        return false;
    };
    [N_CALL_SOON, N_CHECK_CLOSED, N_CALL_SOON_INNER, N_GET_DEBUG]
        .into_iter()
        .all(|name| {
            let key = name_str(rt, name);
            dict::get_str(namespace, key).is_none()
        })
}

/// The [`SOON`] parts when `event_loop`'s `call_soon`, `_check_closed`, `_call_soon` and
/// `get_debug` are `BaseEventLoop`'s: from the cache when its type and type version are the
/// cached ones (and its dict holds none of those names), else checked once with
/// `attrs::probe_method` and cached for this type version.
fn soon_parts(rt: &mut Rt, event_loop: Value) -> PyResult<Option<Gc<tuple::Tuple>>> {
    let ty = rt.type_of(event_loop);
    let version = ty.version.get();
    if version == 0 {
        return Ok(None);
    }
    let type_value = ty.value(rt);
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let cached = Gc::<tuple::Tuple>::exact(unsafe { VmThread::from_rt(rt) }.state(&SOON));
    if let Some(parts) = cached
        && tuple::item(parts, SOON_LOOP_TYPE) == type_value
        && tuple::item(parts, SOON_LOOP_VERSION) == small(i64::from(version))
        && loop_unshadowed(rt, event_loop, parts)
    {
        return Ok(Some(parts));
    }
    let key = helper(rt, N_CALL_SOON);
    let attrs::MethodPlan::Method {
        type_version,
        function,
        shadow,
    } = attrs::probe_method(rt, event_loop, key)?
    else {
        return Ok(None);
    };
    if type_version != version {
        return Ok(None);
    }
    // (A stack array: the native stack is scanned, a `Vec`'s buffer is not.)
    let mut parts = match cached {
        Some(cached) if tuple::item(cached, SOON_CALL_SOON) == function => {
            core::array::from_fn(|index| tuple::item(cached, index))
        }
        _ => match resolve_soon(rt, function)? {
            Some(parts) => parts,
            None => return Ok(None),
        },
    };
    for (name, part) in [
        (N_CHECK_CLOSED, SOON_CHECK_CLOSED),
        (N_CALL_SOON_INNER, SOON_INNER),
        (N_GET_DEBUG, SOON_GET_DEBUG),
    ] {
        let key = helper(rt, name);
        let same = matches!(
            attrs::probe_method(rt, event_loop, key)?,
            attrs::MethodPlan::Method { function: found, shadow: found_shadow, .. }
                if found == parts[part] && found_shadow == shadow
        );
        if !same {
            return Ok(None);
        }
    }
    let shadow = match shadow {
        attrs::ShadowCheck::None => -1,
        attrs::ShadowCheck::NoDict { field } => i64::from(field),
        attrs::ShadowCheck::NoDictAndUnset { .. } => return Ok(None),
    };
    parts[SOON_LOOP_TYPE] = type_value;
    parts[SOON_LOOP_VERSION] = small(i64::from(version));
    parts[SOON_LOOP_SHADOW] = small(shadow);
    parts[SOON_KEYS..SOON_COUNT].fill(small(0));
    let value = tuple::from_slice(rt, &parts)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&SOON, value);
    Ok(Gc::<tuple::Tuple>::exact(value))
}

/// True when the loop's dict holds none of the four method names: its keys are the ones
/// [`cache_loop_state`] saw (the same keys version), or a lookup finds none of them.
fn loop_unshadowed(rt: &mut Rt, event_loop: Value, parts: Gc<tuple::Tuple>) -> bool {
    let shadow = tuple::item(parts, SOON_LOOP_SHADOW).as_int();
    let keys = tuple::item(parts, SOON_KEYS).as_int();
    if keys != 0
        && let Ok(field) = u32::try_from(shadow)
        && let Some(namespace) = Gc::<dict::Dict>::exact(instance::field(rt, event_loop, field))
        && i64::from(namespace.keys_version.get()) == keys
    {
        return true;
    }
    methods_unshadowed(rt, event_loop, shadow)
}

/// `event_loop.<LOOP_STATE[which]>`: the loop dict's entry at the index cached for its keys
/// version, else `getattr`.
fn loop_state(
    rt: &mut Rt,
    event_loop: Value,
    parts: Gc<tuple::Tuple>,
    which: usize,
) -> PyResult<(Value, bool)> {
    let version = rt.type_of(event_loop).version.get();
    let keys = tuple::item(parts, SOON_KEYS).as_int();
    let code = tuple::item(parts, SOON_STATE_AT + which).as_int();
    if keys > 0 {
        // ([`soon_parts`] checked the loop's type version for this call.)
        let found = match (u32::try_from(code), u32::try_from(-1 - code)) {
            (Ok(index), _) => u32::try_from(keys)
                .ok()
                .and_then(|keys| attrs::dict_value(rt, event_loop, version, keys, index)),
            (_, Ok(index)) => instance::inline_value(event_loop, index),
            _ => None,
        };
        if let Some(value) = found {
            return Ok((value, true));
        }
    }
    let key = helper(rt, LOOP_STATE[which]);
    attribute::getattr(rt, event_loop, key).map(|value| (value, false))
}

/// Caches where the attributes of [`LOOP_STATE`] are in [`SOON`] when each is an inline
/// value or an entry of the loop's dict (no descriptor of its type in the way): the codes and
/// the dict's keys version; otherwise records (`-1`) that they are not, which [`soon_parts`]
/// forgets with the loop type version.
fn cache_loop_state(rt: &mut Rt, event_loop: Value, parts: Gc<tuple::Tuple>) -> PyResult<()> {
    let version = rt.type_of(event_loop).version.get();
    let mut keys = Some(INLINE_ONLY);
    let mut codes = [0_i64; LOOP_STATE.len()];
    for (which, name) in LOOP_STATE.into_iter().enumerate() {
        let key = helper(rt, name);
        match attrs::probe_load(rt, event_loop, key)? {
            attrs::LoadPlan::DictValue {
                type_version,
                keys_version,
                index,
            } if type_version == version
                && keys.is_some_and(|seen| seen == INLINE_ONLY || seen == i64::from(keys_version)) =>
            {
                keys = Some(i64::from(keys_version));
                codes[which] = i64::from(index);
            }
            attrs::LoadPlan::InlineValue {
                type_version,
                index,
            } if type_version == version => {
                codes[which] = -1 - i64::from(index);
            }
            _ => {
                keys = None;
                break;
            }
        }
    }
    let mut values: [Value; SOON_COUNT] = core::array::from_fn(|index| tuple::item(parts, index));
    values[SOON_KEYS] = small(keys.unwrap_or(-1));
    for (which, code) in codes.into_iter().enumerate() {
        values[SOON_STATE_AT + which] = small(code);
    }
    let value = tuple::from_slice(rt, &values)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&SOON, value);
    Ok(())
}

/// `loop.call_soon(func[, arg], context=ctx)` as asyncio's own Python code does it, without
/// running that code: when the loop's `call_soon`, `_check_closed`, `_call_soon` and
/// `get_debug` are `BaseEventLoop`'s ([`soon_parts`]), its `events.Handle` is asyncio's with
/// the class and metaclass versions seen then, the loop is open and not in debug mode, its
/// `_ready` is an exact deque, `ctx` is a context and no trace or profile function or
/// monitoring tool is active: the `Handle` with its seven members set as `Handle.__init__`
/// sets them, appended to `loop._ready`. False (nothing done) otherwise: the caller calls
/// `loop.call_soon`.
fn call_soon_stock(
    rt: &mut Rt,
    event_loop: Value,
    func: Value,
    arg: Option<Value>,
    ctx: Option<Value>,
) -> PyResult<bool> {
    let Some(context) = ctx.filter(|context| !context.is_none()) else {
        return Ok(false);
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    if unsafe { VmThread::from_rt(rt) }.tracing_active() {
        return Ok(false);
    }
    let Some(parts) = soon_parts(rt, event_loop)? else {
        return Ok(false);
    };
    // `_check_closed`, then the debug tests of `call_soon` and `Handle.__init__`.
    let mut cached = true;
    for which in 0..2 {
        let (value, hit) = loop_state(rt, event_loop, parts, which)?;
        cached &= hit;
        if value != Value::FALSE {
            return Ok(false);
        }
    }
    // `_call_soon`'s `events.Handle(callback, args, self, context)`.
    let globals =
        Gc::<dict::Dict>::exact(tuple::item(parts, SOON_GLOBALS)).expect("module globals");
    let events_key = name_str(rt, N_EVENTS);
    let events = tuple::item(parts, SOON_EVENTS);
    if dict::get_str(globals, events_key) != Some(events) {
        return Ok(false);
    }
    // `events.Handle`: the module's dict is `Handle.__init__`'s globals.
    let handle_key = name_str(rt, N_HANDLE);
    let handle = tuple::item(parts, SOON_HANDLE);
    let events_globals = Gc::<dict::Dict>::exact(tuple::item(parts, SOON_EVENTS_GLOBALS));
    if events_globals.and_then(|globals| dict::get_str(globals, handle_key)) != Some(handle) {
        return Ok(false);
    }
    let class = Gc::<Type>::downcast(handle).expect("a class");
    if small(i64::from(class.version.get())) != tuple::item(parts, SOON_HANDLE_VERSION)
        || small(i64::from(class.ty().version.get()))
            != tuple::item(parts, SOON_HANDLE_META_VERSION)
    {
        return Ok(false);
    }
    let (ready, hit) = loop_state(rt, event_loop, parts, 2)?;
    if !(cached && hit) && tuple::item(parts, SOON_KEYS).as_int() >= 0 {
        cache_loop_state(rt, event_loop, parts)?;
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    if !unsafe { VmThread::from_rt(rt) }.is_registered_exact(ready, &super::collections::DEQUE) {
        return Ok(false);
    }
    let args = match arg {
        Some(value) => tuple::from_slice(rt, &[value])?,
        None => tuple::from_slice(rt, &[])?,
    };
    let instance = typeops::allocate_instance(rt, class, &[], Value::NONE)?;
    let values = [
        context,
        event_loop,
        func,
        args,
        Value::FALSE,
        Value::NONE,
        Value::NONE,
    ];
    for (offset, value) in values.into_iter().enumerate() {
        let field = tuple::item(parts, SOON_FIELDS + offset).as_int();
        instance::set_field(rt, instance, u32::try_from(field).expect("a field"), value);
    }
    super::collections::deque_append(rt, ready, instance)?;
    Ok(true)
}

/// `get_debug`, for the protocol lookup of a loop's method.
static GET_DEBUG_NAME: vm::binding::Name = vm::binding::Name::new("get_debug");

/// `event_loop.get_debug()` as a truth value, without allocating a bound method when the
/// loop uses the ported `BaseEventLoop.get_debug`.
fn loop_get_debug(rt: &mut Rt, event_loop: Value) -> PyResult<bool> {
    let found = vm::binding::protocol::method(rt, event_loop, &GET_DEBUG_NAME)?;
    if found.is(super::asyncio_::base_events::BaseEventLoop::PY_GET_DEBUG) {
        return super::asyncio_::base_events::BaseEventLoop::debug_value(rt, event_loop);
    }
    let debug = found.call(rt, &[], Value::NONE)?;
    number::truthy(rt, debug)
}

/// `call_soon`, for the protocol lookup of a loop's method.
static CALL_SOON_NAME: vm::binding::Name = vm::binding::Name::new("call_soon");

/// `loop.call_soon(func[, arg][, context=ctx])`.
fn call_soon(
    rt: &mut Rt,
    event_loop: Value,
    func: Value,
    arg: Option<Value>,
    ctx: Option<Value>,
) -> PyResult<()> {
    if call_soon_stock(rt, event_loop, func, arg, ctx)? {
        return Ok(());
    }
    // One lookup, as `loop.call_soon(...)` does it.
    let found = vm::binding::protocol::method(rt, event_loop, &CALL_SOON_NAME)?;
    if found.is(super::asyncio_::base_events::BaseEventLoop::PY_CALL_SOON) {
        // The port's `BaseEventLoop.call_soon`, without binding a call.
        let args = match arg {
            Some(value) => tuple::from_slice(rt, &[value])?,
            None => tuple::from_slice(rt, &[])?,
        };
        let context = ctx.unwrap_or(Value::NONE);
        return super::asyncio_::base_events::BaseEventLoop::soon(rt, event_loop, func, args, context).map(drop);
    }
    let kwnames = if ctx.is_some() {
        helper(rt, H_CONTEXT_KWNAMES)
    } else {
        Value::NONE
    };
    let mut args = [func, Value::NONE, Value::NONE];
    let mut count = 1;
    for value in [arg, ctx].into_iter().flatten() {
        args[count] = value;
        count += 1;
    }
    found.call(rt, &args[..count], kwnames).map(drop)
}

/// `futures._get_loop`.
fn future_loop(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    if native_exact(rt, fut) {
        return Ok(or_none(rt, fut, F_LOOP));
    }
    let key = helper(rt, N_GET_LOOP);
    if let Some(get_loop) = attribute::getattr_opt(rt, fut, key)? {
        return call::call(rt, get_loop, &[], Value::NONE);
    }
    let key = helper(rt, N_LOOP);
    attribute::getattr(rt, fut, key)
}

/// `is_coroutine`: exact coroutines, then the type cache, then `asyncio.iscoroutine`.
fn is_coroutine(rt: &mut Rt, coro: Value) -> PyResult<bool> {
    if AnyGen::downcast(coro).is_some_and(|object| object.kind() == GenKind::Coroutine) {
        return Ok(true);
    }
    let cache = helper(rt, H_TYPECACHE);
    let ty = rt.type_of(coro).value(rt);
    if set::contains_any(rt, cache, ty)? {
        return Ok(true);
    }
    let check = helper(rt, H_ISCOROUTINE);
    let result = call::call(rt, check, &[coro], Value::NONE)?;
    if !number::truthy(rt, result)? {
        return Ok(false);
    }
    if set::len_any(cache).unwrap_or(0) < 100 {
        set::add_any(rt, cache, ty)?;
    }
    Ok(true)
}

// ---- the Future core ----------------------------------------------------------------------

/// `future_schedule_callbacks`.
fn schedule_callbacks(rt: &mut Rt, fut: Value) -> PyResult<()> {
    if task_check(rt, fut) {
        unregister_task(rt, fut);
    }
    if let Some(callback) = opt(rt, fut, F_CALLBACK0) {
        let context = opt(rt, fut, F_CONTEXT0);
        put(rt, fut, F_CALLBACK0, Value::UNBOUND);
        put(rt, fut, F_CONTEXT0, Value::UNBOUND);
        let event_loop = get(rt, fut, F_LOOP);
        if let Err(raised) = call_soon(rt, event_loop, callback, Some(fut), context) {
            put(rt, fut, F_CALLBACKS, Value::UNBOUND);
            return Err(raised);
        }
    }
    let Some(callbacks) = opt(rt, fut, F_CALLBACKS) else {
        return Ok(());
    };
    put(rt, fut, F_CALLBACKS, Value::UNBOUND);
    let callbacks = Gc::<list::List>::downcast(callbacks).expect("callback list");
    for index in 0..list::len(callbacks) {
        let Some(entry) = list::item_at(callbacks, index) else {
            break;
        };
        let entry = Gc::<tuple::Tuple>::downcast(entry).expect("callback pair");
        let (callback, context) = (tuple::item(entry, 0), tuple::item(entry, 1));
        let event_loop = get(rt, fut, F_LOOP);
        call_soon(rt, event_loop, callback, Some(fut), Some(context))?;
    }
    Ok(())
}

/// `future_init`.
fn future_init(rt: &mut Rt, fut: Value, event_loop: Value) -> PyResult<()> {
    if alive(rt, fut) {
        let ty = rt.type_of(fut);
        let name = typeops::fully_qualified_name(rt, ty)?;
        return Err(rt.raise(
            Exc::RuntimeError,
            format!("{name} object is already initialized"),
        ));
    }
    set_fut_state(rt, fut, PENDING);
    for bit in [LOG_TB, BLOCKING, AWAITED_BY_IS_SET, IS_TASK] {
        set_flag(rt, fut, bit, false);
    }
    let event_loop = if event_loop.is_none() || event_loop.is_missing() {
        self::event_loop(rt)?
    } else {
        event_loop
    };
    put(rt, fut, F_LOOP, event_loop);
    let debug = loop_get_debug(rt, event_loop)?;
    if debug {
        let extract = helper(rt, H_EXTRACT_STACK);
        let stack = call::call(rt, extract, &[], Value::NONE)?;
        put(rt, fut, F_SOURCE_TB, stack);
    }
    if !task_check(rt, fut) {
        refresh_finalizer(rt, fut);
    }
    Ok(())
}

/// `future_awaited_by_add`.
fn awaited_by_add(rt: &mut Rt, fut: Value, thing: Value) -> PyResult<()> {
    let Some(current) = opt(rt, fut, F_AWAITED_BY) else {
        put(rt, fut, F_AWAITED_BY, thing);
        return Ok(());
    };
    if flag(rt, fut, AWAITED_BY_IS_SET) {
        return set::add_any(rt, current, thing);
    }
    let both = set::new(rt)?;
    set::add_any(rt, both, thing)?;
    set::add_any(rt, both, current)?;
    put(rt, fut, F_AWAITED_BY, both);
    set_flag(rt, fut, AWAITED_BY_IS_SET, true);
    Ok(())
}

/// `future_awaited_by_discard`.
fn awaited_by_discard(rt: &mut Rt, fut: Value, thing: Value) -> PyResult<()> {
    let Some(current) = opt(rt, fut, F_AWAITED_BY) else {
        return Ok(());
    };
    if current == thing {
        put(rt, fut, F_AWAITED_BY, Value::UNBOUND);
        return Ok(());
    }
    if flag(rt, fut, AWAITED_BY_IS_SET) {
        let current = Gc::<set::Set>::downcast(current).expect("awaited-by set");
        set::discard(rt, current, thing)?;
    }
    Ok(())
}

/// `future_set_result`.
fn set_result(rt: &mut Rt, fut: Value, result: Value) -> PyResult<Value> {
    ensure_alive(rt, fut)?;
    if fut_state(rt, fut) != PENDING {
        return Err(invalid_state(rt, "invalid state"));
    }
    put(rt, fut, F_RESULT, result);
    set_fut_state(rt, fut, FINISHED);
    if flag(rt, fut, IS_TASK) {
        refresh_finalizer(rt, fut);
    }
    schedule_callbacks(rt, fut)?;
    Ok(Value::NONE)
}

/// `future_set_exception`.
fn set_exception(rt: &mut Rt, fut: Value, exc: Value) -> PyResult<Value> {
    if fut_state(rt, fut) != PENDING {
        return Err(invalid_state(rt, "invalid state"));
    }
    let mut exc_value = exc;
    if exception_class(exc).is_some() {
        exc_value = call::call(rt, exc, &[], Value::NONE)?;
        if fut_state(rt, fut) != PENDING {
            return Err(invalid_state(rt, "invalid state"));
        }
    }
    if !exception_instance(rt, exc_value) {
        return Err(rt.raise(Exc::TypeError, "invalid exception object"));
    }
    let stop = rt.ty(Exc::StopIteration.builtin());
    if given_matches(rt, exc_value, stop) {
        let message = string::from_str(
            rt,
            "StopIteration interacts badly with generators and cannot be raised into a Future",
        )?;
        let runtime_error = rt.ty(Exc::RuntimeError.builtin()).value(rt);
        let error = call::call(rt, runtime_error, &[message], Value::NONE)?;
        vm::traceback::set_exception_field(rt, error, Name::Cause, exc_value)?;
        vm::traceback::set_exception_field(rt, error, Name::SuppressContext, Value::TRUE)?;
        vm::traceback::set_exception_field(rt, error, Name::Context, exc_value)?;
        exc_value = error;
    }
    put(rt, fut, F_EXCEPTION, exc_value);
    let traceback = objects::exceptions::chain_field(exc_value, Name::Traceback)
        .filter(|tb| !tb.is_none())
        .unwrap_or(Value::UNBOUND);
    put(rt, fut, F_EXCEPTION_TB, traceback);
    set_fut_state(rt, fut, FINISHED);
    schedule_callbacks(rt, fut)?;
    set_flag(rt, fut, LOG_TB, true);
    refresh_finalizer(rt, fut);
    Ok(Value::NONE)
}

/// `create_cancelled_error`.
fn create_cancelled_error(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    if let Some(exc) = opt(rt, fut, F_CANCELLED_EXC) {
        put(rt, fut, F_CANCELLED_EXC, Value::UNBOUND);
        return Ok(exc);
    }
    let class = helper(rt, H_CANCELLED_ERROR);
    match opt(rt, fut, F_CANCEL_MSG).filter(|msg| !msg.is_none()) {
        Some(msg) => call::call(rt, class, &[msg], Value::NONE),
        None => call::call(rt, class, &[], Value::NONE),
    }
}

/// `future_set_cancelled_error`.
fn raise_cancelled(rt: &mut Rt, fut: Value) -> Raised {
    match create_cancelled_error(rt, fut) {
        Ok(exc) => rt.raise_value(exc),
        Err(raised) => raised,
    }
}

/// `future_get_result`: `Ok(Ok(result))`, or `Ok(Err(exception))` for a future that failed.
fn get_result(rt: &mut Rt, fut: Value) -> PyResult<Result<Value, Value>> {
    let state = fut_state(rt, fut);
    if state == CANCELLED {
        return Err(raise_cancelled(rt, fut));
    }
    if state != FINISHED {
        return Err(invalid_state(rt, "Result is not set."));
    }
    clear_log_tb(rt, fut);
    if let Some(exc) = opt(rt, fut, F_EXCEPTION) {
        let traceback = or_none(rt, fut, F_EXCEPTION_TB);
        vm::traceback::set_exception_field(rt, exc, Name::Traceback, traceback)?;
        put(rt, fut, F_EXCEPTION_TB, Value::UNBOUND);
        return Ok(Err(exc));
    }
    Ok(Ok(or_none(rt, fut, F_RESULT)))
}

/// `future_add_done_callback`.
fn add_done_callback(rt: &mut Rt, fut: Value, callback: Value, ctx: Value) -> PyResult<Value> {
    if !alive(rt, fut) {
        return Err(rt.raise(Exc::RuntimeError, "uninitialized Future object"));
    }
    if fut_state(rt, fut) != PENDING {
        let event_loop = get(rt, fut, F_LOOP);
        call_soon(rt, event_loop, callback, Some(fut), Some(ctx))?;
    } else if opt(rt, fut, F_CALLBACKS).is_none() && opt(rt, fut, F_CALLBACK0).is_none() {
        put(rt, fut, F_CALLBACK0, callback);
        put(rt, fut, F_CONTEXT0, ctx);
    } else {
        let pair = tuple::from_slice(rt, &[callback, ctx])?;
        if let Some(callbacks) = opt(rt, fut, F_CALLBACKS) {
            let callbacks = Gc::<list::List>::downcast(callbacks).expect("callback list");
            list::append(rt, callbacks, pair)?;
        } else {
            let callbacks = list::from_slice(rt, &[pair])?;
            put(rt, fut, F_CALLBACKS, callbacks);
        }
    }
    Ok(Value::NONE)
}

/// `future_cancel`; `msg` `None` is CPython's `NULL`.
fn cancel_future(rt: &mut Rt, fut: Value, msg: Option<Value>) -> PyResult<Value> {
    clear_log_tb(rt, fut);
    if fut_state(rt, fut) != PENDING {
        return Ok(Value::FALSE);
    }
    set_fut_state(rt, fut, CANCELLED);
    if flag(rt, fut, IS_TASK) {
        refresh_finalizer(rt, fut);
    }
    put(rt, fut, F_CANCEL_MSG, msg.unwrap_or(Value::UNBOUND));
    schedule_callbacks(rt, fut)?;
    Ok(Value::TRUE)
}

/// `Future.result()`.
fn future_result(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    if !alive(rt, fut) {
        return Err(not_initialized_state(rt));
    }
    match get_result(rt, fut)? {
        Ok(result) => Ok(result),
        Err(exc) => Err(rt.raise_value(exc)),
    }
}

// ---- Future methods -----------------------------------------------------------------------

fn future_new(rt: &mut Rt, class: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    instance::new(rt, Gc::<Type>::downcast(class).expect("__new__ class"))
}

static FUTURE_INIT_SIGNATURE: Signature = Signature {
    name: "Future",
    qualified: "Future",
    params: &["loop"],
    positional_only: 0,
    positional: 0,
    required: 0,
};

fn future_init_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [event_loop] = clinic::bind(rt, &FUTURE_INIT_SIGNATURE, args, names)?;
    future_init(rt, this, event_loop)?;
    Ok(Value::NONE)
}

fn future_exception(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !alive(rt, this) {
        return Err(not_initialized_state(rt));
    }
    let state = fut_state(rt, this);
    if state == CANCELLED {
        return Err(raise_cancelled(rt, this));
    }
    if state != FINISHED {
        return Err(invalid_state(rt, "Exception is not set."));
    }
    if let Some(exc) = opt(rt, this, F_EXCEPTION) {
        clear_log_tb(rt, this);
        return Ok(exc);
    }
    Ok(Value::NONE)
}

fn future_set_result(rt: &mut Rt, this: Value, result: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    set_result(rt, this, result)
}

fn future_set_exception(rt: &mut Rt, this: Value, exc: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    set_exception(rt, this, exc)
}

static ADD_DONE_CALLBACK_SIGNATURE: Signature = Signature {
    name: "add_done_callback",
    qualified: "add_done_callback",
    params: &["fn", "context"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn future_add_done_callback(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [callback, context] = clinic::bind(rt, &ADD_DONE_CALLBACK_SIGNATURE, args, names)?;
    let context = if context.is_missing() {
        contextvars::copy_current(rt)?
    } else {
        context
    };
    add_done_callback(rt, this, callback, context)
}

/// Entry `index` (a `(callback, context)` pair) of the callback list, if the list still has it.
fn listed_callback(rt: &Rt, this: Value, index: usize) -> Option<Value> {
    let callbacks = Gc::<list::List>::downcast(opt(rt, this, F_CALLBACKS)?)?;
    list::item_at(callbacks, index)
}

fn future_remove_done_callback(rt: &mut Rt, this: Value, callback: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    let cleared = if let Some(first) = opt(rt, this, F_CALLBACK0)
        && compare::eq(rt, first, callback)?
    {
        put(rt, this, F_CALLBACK0, Value::UNBOUND);
        put(rt, this, F_CONTEXT0, Value::UNBOUND);
        1
    } else {
        0
    };
    let Some(callbacks) = opt(rt, this, F_CALLBACKS) else {
        return count_value(rt, cleared);
    };
    let length = list::len(Gc::<list::List>::downcast(callbacks).expect("callback list"));
    if length == 0 {
        put(rt, this, F_CALLBACKS, Value::UNBOUND);
        return count_value(rt, cleared);
    }
    let kept = list::from_slice(rt, &[])?;
    let kept_list = Gc::<list::List>::downcast(kept).expect("list");
    let mut index = 0;
    while let Some(entry) = listed_callback(rt, this, index) {
        let entry_tuple = Gc::<tuple::Tuple>::downcast(entry).expect("callback pair");
        if !compare::eq(rt, tuple::item(entry_tuple, 0), callback)? {
            list::append(rt, kept_list, entry)?;
        }
        index += 1;
    }
    let kept_count = list::len(kept_list);
    let Some(current) = opt(rt, this, F_CALLBACKS).filter(|_| kept_count != 0) else {
        put(rt, this, F_CALLBACKS, Value::UNBOUND);
        return count_value(rt, length + cleared);
    };
    let current_length = list::len(Gc::<list::List>::downcast(current).expect("callback list"));
    if kept_count != current_length {
        put(rt, this, F_CALLBACKS, kept);
    }
    count_value(rt, current_length.saturating_sub(kept_count) + cleared)
}

static CANCEL_SIGNATURE: Signature = Signature {
    name: "cancel",
    qualified: "cancel",
    params: &["msg"],
    positional_only: 0,
    positional: 1,
    required: 0,
};

fn cancel_message_argument(rt: &mut Rt, args: &[Value], names: Value) -> PyResult<Value> {
    let [msg] = clinic::bind(rt, &CANCEL_SIGNATURE, args, names)?;
    Ok(if msg.is_missing() { Value::NONE } else { msg })
}

fn future_cancel(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let msg = cancel_message_argument(rt, args, names)?;
    ensure_alive(rt, this)?;
    cancel_future(rt, this, Some(msg))
}

fn future_cancelled(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        alive(rt, this) && fut_state(rt, this) == CANCELLED,
    ))
}

fn future_done(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        alive(rt, this) && fut_state(rt, this) != PENDING,
    ))
}

/// The trace body of `done()`: a state read, no Python.
fn trace_future_done(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    (args.is_empty() && names.is_none()).then(|| future_done(rt, this))
}

/// The trace body of `cancelled()`: a state read, no Python.
fn trace_future_cancelled(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    (args.is_empty() && names.is_none()).then(|| future_cancelled(rt, this))
}

fn future_get_loop(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    Ok(get(rt, this, F_LOOP))
}

fn future_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    let format = helper(rt, H_FUTURE_REPR);
    call::call(rt, format, &[this], Value::NONE)
}

/// `future_new_iter` (`__await__` and `__iter__`).
fn future_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    let class = registered(rt, &FUTURE_ITER_TYPE);
    let iterator = instance::new(rt, class)?;
    put(rt, iterator, ITER_FUTURE, this);
    Ok(iterator)
}

fn class_getitem(rt: &mut Rt, class: Value, item: Value) -> PyResult<Value> {
    crate::generics::alias(rt, class, item)
}

fn namespace_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    attrs::dict_get(rt, this)
}

fn namespace_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    if value.is_none() {
        return Err(rt.raise(Exc::TypeError, "cannot delete __dict__"));
    }
    attrs::dict_set(rt, this, value)
}

/// The `_PyType_Name` of `value`'s type: its name after the last dot.
fn short_type_name(rt: &Rt, value: Value) -> String {
    let name = rt.type_name(value).to_string();
    match name.rsplit_once('.') {
        Some((_, tail)) => tail.to_owned(),
        None => name,
    }
}

/// Calls `loop.call_exception_handler(context)` for a finalizer, reporting its failure as
/// unraisable; a missing handler is ignored, as in CPython.
fn call_exception_handler(rt: &mut Rt, event_loop: Value, context: Value) {
    let key = helper(rt, N_CALL_EXCEPTION_HANDLER);
    let Ok(handler) = attribute::getattr(rt, event_loop, key) else {
        rt.clear_exception();
        return;
    };
    if call::call(rt, handler, &[context], Value::NONE).is_ok() {
        return;
    }
    let exception = rt.take_exception();
    let text = repr_text(rt, handler).unwrap_or_else(|_| {
        rt.clear_exception();
        String::from("?")
    });
    rt.report_unraisable(
        exception,
        Value::NONE,
        &format!("Exception ignored while calling asyncio function {text}"),
    );
}

/// Builds the finalizer's context dict from `(key, value)` pairs, then
/// `source_traceback` when `fut` has one.
fn finalizer_context(
    rt: &mut Rt,
    fut: Value,
    entries: &[(&'static str, Value)],
) -> PyResult<Value> {
    let context = dict::new(rt)?;
    let mapping = Gc::<dict::Dict>::exact(context).expect("dict");
    for &(name, value) in entries {
        let key = intern::intern_static(rt, name)?;
        dict::setitem(rt, mapping, key, value)?;
    }
    if let Some(source) = opt(rt, fut, F_SOURCE_TB) {
        let key = intern::intern_static(rt, "source_traceback")?;
        dict::setitem(rt, mapping, key, source)?;
    }
    Ok(context)
}

/// `FutureObj_finalize`: reports an exception nobody retrieved.
fn finalize_future(rt: &mut Rt, fut: Value) {
    if !flag(rt, fut, LOG_TB) {
        return;
    }
    set_flag(rt, fut, LOG_TB, false);
    let Some(exception) = opt(rt, fut, F_EXCEPTION) else {
        return;
    };
    let message = format!("{} exception was never retrieved", short_type_name(rt, fut));
    let context = string::from_str(rt, &message).and_then(|message| {
        finalizer_context(
            rt,
            fut,
            &[
                ("message", message),
                ("exception", exception),
                ("future", fut),
            ],
        )
    });
    match context {
        Ok(context) => {
            let event_loop = get(rt, fut, F_LOOP);
            call_exception_handler(rt, event_loop, context);
        }
        Err(_) => rt.clear_exception(),
    }
}

fn future_del(rt: &mut Rt, this: Value) -> PyResult<Value> {
    finalize_future(rt, this);
    Ok(Value::NONE)
}

// ---- Future attributes --------------------------------------------------------------------

fn get_state(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    let offset = usize::try_from(fut_state(rt, this)).unwrap_or(0);
    Ok(helper(rt, N_PENDING + offset))
}

fn get_blocking(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        alive(rt, this) && flag(rt, this, BLOCKING),
    ))
}

fn set_blocking(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(cannot_delete(rt, this, "_asyncio_future_blocking"));
    };
    ensure_alive(rt, this)?;
    let blocking = number::truthy(rt, value)?;
    set_flag(rt, this, BLOCKING, blocking);
    Ok(())
}

fn get_loop_attr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(or_none(rt, this, F_LOOP))
}

fn get_callbacks(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    let first = opt(rt, this, F_CALLBACK0);
    let rest = opt(rt, this, F_CALLBACKS);
    let listed = rest
        .and_then(Gc::<list::List>::downcast)
        .map_or(0, list::len);
    if first.is_none() && listed == 0 {
        return Ok(Value::NONE);
    }
    let result = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::downcast(result).expect("list");
    if let Some(first) = first {
        let context = or_none(rt, this, F_CONTEXT0);
        let pair = tuple::from_slice(rt, &[first, context])?;
        list::append(rt, output, pair)?;
    }
    if let Some(rest) = rest {
        list::extend(rt, output, rest)?;
    }
    Ok(result)
}

fn get_result_attr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    Ok(or_none(rt, this, F_RESULT))
}

fn get_exception_attr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    Ok(or_none(rt, this, F_EXCEPTION))
}

fn get_log_traceback(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ensure_alive(rt, this)?;
    Ok(Value::from_bool(flag(rt, this, LOG_TB)))
}

fn set_log_traceback(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(cannot_delete(rt, this, "_log_traceback"));
    };
    if number::truthy(rt, value)? {
        return Err(rt.raise(Exc::ValueError, "_log_traceback can only be set to False"));
    }
    clear_log_tb(rt, this);
    Ok(())
}

fn get_source_traceback(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !alive(rt, this) {
        return Ok(Value::NONE);
    }
    Ok(or_none(rt, this, F_SOURCE_TB))
}

fn get_cancel_message(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(or_none(rt, this, F_CANCEL_MSG))
}

fn set_cancel_message(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(cannot_delete(rt, this, "_cancel_message"));
    };
    put(rt, this, F_CANCEL_MSG, value);
    Ok(())
}

fn get_awaited_by(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Some(current) = opt(rt, this, F_AWAITED_BY) else {
        return Ok(Value::NONE);
    };
    let frozen = rt.ty(BuiltinType::FrozenSet).value(rt);
    if flag(rt, this, AWAITED_BY_IS_SET) {
        return call::call(rt, frozen, &[current], Value::NONE);
    }
    let one = tuple::from_slice(rt, &[current])?;
    call::call(rt, frozen, &[one], Value::NONE)
}

// ---- FutureIter ---------------------------------------------------------------------------

const fn iter_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

/// `FutureIter_am_send`: yields the pending future once; a done future's result is returned
/// (every time, as CPython 3.15's does); an iterator without a future (after `throw()` or
/// `close()`) returns `None`. `SEND` steps the iterator through this directly
/// (`vm::coro::register_native_send`), without a `StopIteration`.
fn iter_am_send(rt: &mut Rt, this: Value, _sent: Value) -> PyResult<Sent> {
    let Some(fut) = opt(rt, this, ITER_FUTURE) else {
        return Ok(Sent::Returned(Value::NONE));
    };
    if fut_state(rt, fut) == PENDING {
        if !flag(rt, fut, BLOCKING) {
            set_flag(rt, fut, BLOCKING, true);
            return Ok(Sent::Yielded(fut));
        }
        return Err(rt.raise(Exc::RuntimeError, "await wasn't used with future"));
    }
    future_result(rt, fut).map(Sent::Returned)
}

/// True when [`iter_am_send`] now returns a result without raising: the future is finished
/// with a result (not an exception, not cancelled).
fn iter_ready(rt: &Rt, this: Value) -> bool {
    opt(rt, this, ITER_FUTURE).is_some_and(|fut| {
        alive(rt, fut) && fut_state(rt, fut) == FINISHED && opt(rt, fut, F_EXCEPTION).is_none()
    })
}

/// What `await fut` gives now for an exact `Future` or `Task` whose result is ready (finished
/// with a result): its result, with `__await__` and the first send's effects (the traceback
/// is no longer logged); `None`, with nothing done, otherwise.
fn future_awaited(rt: &mut Rt, fut: Value) -> Option<Value> {
    if !future_ready(rt, fut) {
        return None;
    }
    clear_log_tb(rt, fut);
    Some(or_none(rt, fut, F_RESULT))
}

/// True when `await fut` of an exact `Future` or `Task` now gives its result
/// ([`future_awaited`]): finished with a result, not an exception.
fn future_ready(rt: &Rt, fut: Value) -> bool {
    alive(rt, fut) && fut_state(rt, fut) == FINISHED && opt(rt, fut, F_EXCEPTION).is_none()
}

/// `FutureIter_iternext`: [`iter_am_send`], its result raised as `StopIteration`.
fn iter_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let empty = opt(rt, this, ITER_FUTURE).is_none();
    match iter_am_send(rt, this, Value::NONE)? {
        Sent::Yielded(fut) => Ok(fut),
        Sent::Returned(_) if empty => Err(rt.raise(Exc::StopIteration, ErrArg::Empty)),
        Sent::Returned(result) => Err(rt.raise(Exc::StopIteration, ErrArg::Value(result))),
    }
}

fn iter_send_method(rt: &mut Rt, this: Value, _value: Value) -> PyResult<Value> {
    iter_next(rt, this)
}

/// The exception `FutureIter.throw(type[, value[, traceback]])` raises.
fn throw_exception(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let kind = args[0];
    let value = args.get(1).copied().filter(|value| !value.is_none());
    let traceback = args.get(2).copied().filter(|tb| !tb.is_none());
    if let Some(tb) = traceback
        // SAFETY: native entry points receive the executing thread's linked runtime.
        && !unsafe { VmThread::from_rt(rt) }.is_registered_exact(tb, &vm::traceback::TRACEBACK_TYPE)
    {
        return Err(rt.raise(Exc::TypeError, "throw() third argument must be a traceback"));
    }
    let exception = if let Some(class) = exception_class(kind) {
        match value {
            Some(value) if mro::is_subtype(rt.type_of(value), class) => value,
            Some(value) => match Gc::<tuple::Tuple>::downcast(value) {
                Some(items) => call::call(rt, kind, tuple::as_slice(&items), Value::NONE)?,
                None => call::call(rt, kind, &[value], Value::NONE)?,
            },
            None => call::call(rt, kind, &[], Value::NONE)?,
        }
    } else if exception_instance(rt, kind) {
        if value.is_some() {
            return Err(rt.raise(
                Exc::TypeError,
                "instance exception may not have a separate value",
            ));
        }
        kind
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            "exceptions must be classes deriving BaseException or instances of such a class",
        ));
    };
    if let Some(tb) = traceback {
        vm::traceback::set_exception_field(rt, exception, Name::Traceback, tb)?;
    }
    Ok(exception)
}

fn iter_throw(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if args.len() > 1 {
        rt.warn(
            Exc::DeprecationWarning,
            "the (type, exc, tb) signature of throw() is deprecated, use the single-arg signature instead.",
            1,
        )?;
    }
    let exception = throw_exception(rt, args)?;
    put(rt, this, ITER_FUTURE, Value::UNBOUND);
    Err(rt.raise_value(exception))
}

fn iter_close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    put(rt, this, ITER_FUTURE, Value::UNBOUND);
    Ok(Value::NONE)
}

// ---- running loop and current task --------------------------------------------------------

fn not_running_loop(rt: &mut Rt, event_loop: Value) -> Raised {
    match repr_text(rt, event_loop) {
        Ok(text) => rt.raise(
            Exc::RuntimeError,
            format!("loop {text} is not the running loop"),
        ),
        Err(raised) => raised,
    }
}

/// True when `event_loop` is this thread's running loop (`NULL` matching nothing).
fn is_running_loop(rt: &mut Rt, event_loop: Value) -> bool {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.state(&ASYNCIO_RUNNING_LOOP) == event_loop
}

fn running_task(rt: &mut Rt) -> Option<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let task = unsafe { VmThread::from_rt(rt) }.state(&ASYNCIO_RUNNING_TASK);
    (!task.is_unbound()).then_some(task)
}

/// `enter_task`.
fn enter_task(rt: &mut Rt, event_loop: Value, task: Value) -> PyResult<()> {
    if !is_running_loop(rt, event_loop) {
        return Err(not_running_loop(rt, event_loop));
    }
    if let Some(current) = running_task(rt) {
        let task_text = repr_text(rt, task)?;
        let current_text = repr_text(rt, current)?;
        return Err(rt.raise(
            Exc::RuntimeError,
            format!(
                "Cannot enter into task {task_text} while another task {current_text} is being executed."
            ),
        ));
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&ASYNCIO_RUNNING_TASK, task);
    Ok(())
}

/// `leave_task`.
fn leave_task(rt: &mut Rt, event_loop: Value, task: Value) -> PyResult<()> {
    if !is_running_loop(rt, event_loop) {
        return Err(not_running_loop(rt, event_loop));
    }
    let current = running_task(rt);
    if current != Some(task) {
        let task_text = repr_text(rt, task)?;
        let current_text = repr_text(rt, current.unwrap_or(Value::NONE))?;
        return Err(rt.raise(
            Exc::RuntimeError,
            format!(
                "Invalid attempt to leave task {task_text} while task {current_text} is entered."
            ),
        ));
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&ASYNCIO_RUNNING_TASK, Value::UNBOUND);
    Ok(())
}

/// `swap_current_task`: the previous task, or `None`.
fn swap_current_task(rt: &mut Rt, event_loop: Value, task: Value) -> PyResult<Value> {
    if !is_running_loop(rt, event_loop) {
        return Err(not_running_loop(rt, event_loop));
    }
    let previous = running_task(rt).unwrap_or(Value::NONE);
    let stored = if task.is_none() { Value::UNBOUND } else { task };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&ASYNCIO_RUNNING_TASK, stored);
    Ok(previous)
}

// ---- the task registry --------------------------------------------------------------------

fn registry(rt: &mut Rt) -> WeakListId {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let tasks = unsafe { VmThread::from_rt(rt) }.state(&TASKS);
    WeakListId::from_index(usize::try_from(tasks.as_int()).expect("_asyncio task registry"))
}

fn next_counter(rt: &mut Rt, key: &'static StateKey) -> i64 {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let current = unsafe { VmThread::from_rt(rt) }.state(key);
    let next = if current.is_int() {
        current.as_int() + 1
    } else {
        1
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(key, small(next));
    next
}

/// `register_task` for a native task: linked into the registry, once.
fn register_task(rt: &mut Rt, task: Value) {
    let tasks = registry(rt);
    rt.weak_list_link(tasks, task);
}

/// `unregister_task` for a native task.
fn unregister_task(rt: &mut Rt, task: Value) {
    let tasks = registry(rt);
    rt.weak_list_unlink(tasks, task);
}

// ---- Task ---------------------------------------------------------------------------------

static TASK_INIT_SIGNATURE: Signature = Signature {
    name: "Task",
    qualified: "Task",
    params: &["coro", "loop", "name", "context", "eager_start"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

fn task_init_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [coro, event_loop, name, context, eager] =
        clinic::bind(rt, &TASK_INIT_SIGNATURE, args, names)?;
    let eager = clinic::flag(rt, eager, false)?;
    future_init(rt, this, event_loop)?;
    set_flag(rt, this, IS_TASK, true);
    if !is_coroutine(rt, coro)? {
        set_flag(rt, this, LOG_DESTROY_PENDING, false);
        refresh_finalizer(rt, this);
        let text = repr_text(rt, coro)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("a coroutine was expected, got {text}"),
        ));
    }
    let context = if context.is_missing() || context.is_none() {
        contextvars::copy_current(rt)?
    } else if contextvars::is_context(rt, context) {
        context
    } else {
        set_flag(rt, this, LOG_DESTROY_PENDING, false);
        refresh_finalizer(rt, this);
        let ty = rt.type_of(context);
        let type_name = typeops::fully_qualified_name(rt, ty)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("a contextvars.Context was expected, got {type_name}"),
        ));
    };
    put(rt, this, T_CONTEXT, context);
    put(rt, this, T_FUT_WAITER, Value::UNBOUND);
    set_flag(rt, this, MUST_CANCEL, false);
    set_flag(rt, this, LOG_DESTROY_PENDING, true);
    put(rt, this, T_NUM_CANCELS, small(0));
    put(rt, this, T_CORO, coro);
    let name = if name.is_missing() || name.is_none() {
        small(next_counter(rt, &NAME_COUNTER))
    } else if rt.is_exact(name, BuiltinType::Str) {
        name
    } else {
        repr::to_str(rt, name)?
    };
    put(rt, this, T_NAME, name);
    if eager {
        let event_loop = get(rt, this, F_LOOP);
        let running = call_attr(rt, event_loop, N_IS_RUNNING, &[], Value::NONE)?;
        if running == Value::TRUE {
            eager_start(rt, this)?;
            return Ok(Value::NONE);
        }
    }
    call_step_soon(rt, this, None)?;
    register_task(rt, this);
    Ok(Value::NONE)
}

/// `task_call_step_soon`: `loop.call_soon(TaskStepMethWrapper(task, arg), context=...)`.
fn call_step_soon(rt: &mut Rt, task: Value, arg: Option<Value>) -> PyResult<()> {
    let class = registered(rt, &STEP_WRAPPER_TYPE);
    let wrapper = instance::new(rt, class)?;
    put(rt, wrapper, STEP_TASK, task);
    put(rt, wrapper, STEP_ARG, arg.unwrap_or(Value::UNBOUND));
    let event_loop = get(rt, task, F_LOOP);
    let context = opt(rt, task, T_CONTEXT);
    call_soon(rt, event_loop, wrapper, None, context)
}

/// `task_set_error_soon`: schedules a step throwing `RuntimeError(message)`.
fn set_error_soon(rt: &mut Rt, task: Value, message: &str) -> PyResult<Value> {
    let message = string::from_str(rt, message)?;
    let class = rt.ty(Exc::RuntimeError.builtin()).value(rt);
    let error = call::call(rt, class, &[message], Value::NONE)?;
    call_step_soon(rt, task, Some(error))?;
    Ok(Value::NONE)
}

/// `task_step`: the step between `enter_task` and `leave_task`.
fn task_step(rt: &mut Rt, task: Value, exc: Option<Value>) -> PyResult<Value> {
    let event_loop = get(rt, task, F_LOOP);
    enter_task(rt, event_loop, task)?;
    if let Ok(result) = task_step_impl(rt, task, exc) {
        leave_task(rt, event_loop, task)?;
        Ok(result)
    } else {
        let saved = rt.take_exception();
        let _ = leave_task(rt, event_loop, task);
        Err(chain_exceptions(rt, saved))
    }
}

/// `task_step_impl`.
fn task_step_impl(rt: &mut Rt, task: Value, exc: Option<Value>) -> PyResult<Value> {
    if fut_state(rt, task) != PENDING {
        let task_text = repr_text(rt, task)?;
        let exc_text = repr_text(rt, exc.unwrap_or(Value::NONE))?;
        return Err(invalid_state(
            rt,
            format!("__step(): already done: {task_text} {exc_text}"),
        ));
    }
    let mut exc = exc;
    if flag(rt, task, MUST_CANCEL) {
        let cancelled = helper_class(rt, H_CANCELLED_ERROR);
        if exc.is_none_or(|exc| !given_matches(rt, exc, cancelled)) {
            exc = Some(create_cancelled_error(rt, task)?);
        }
        set_flag(rt, task, MUST_CANCEL, false);
    }
    put(rt, task, T_FUT_WAITER, Value::UNBOUND);
    let Some(coro) = opt(rt, task, T_CORO) else {
        return Err(rt.raise(Exc::RuntimeError, "uninitialized Task object"));
    };
    let sent = match exc {
        None => iter_send(rt, coro),
        Some(exc) => coro_throw(rt, coro, exc),
    };
    match sent {
        Ok(Sent::Yielded(result)) => handle_step_result(rt, task, result),
        Ok(Sent::Returned(result)) => {
            if flag(rt, task, MUST_CANCEL) {
                set_flag(rt, task, MUST_CANCEL, false);
                let msg = opt(rt, task, F_CANCEL_MSG);
                cancel_future(rt, task, msg)?;
            } else {
                set_result(rt, task, result)?;
            }
            Ok(Value::NONE)
        }
        Err(_) => step_failed(rt, task),
    }
}

/// The coroutine raised: the task is cancelled by a `CancelledError`, else it fails;
/// `KeyboardInterrupt` and `SystemExit` propagate.
fn step_failed(rt: &mut Rt, task: Value) -> PyResult<Value> {
    let cancelled = helper_class(rt, H_CANCELLED_ERROR);
    if pending_matches_class(rt, cancelled) {
        let exc = rt.take_exception();
        put(rt, task, F_CANCELLED_EXC, exc);
        return cancel_future(rt, task, None);
    }
    let exc = rt.take_exception();
    set_exception(rt, task, exc)?;
    let interrupt = rt.ty(Exc::KeyboardInterrupt.builtin());
    let exit = rt.ty(Exc::SystemExit.builtin());
    if given_matches(rt, exc, interrupt) || given_matches(rt, exc, exit) {
        return Err(rt.raise_value(exc));
    }
    Ok(Value::NONE)
}

/// `task_step_handle_result_impl`: what the coroutine yielded.
fn handle_step_result(rt: &mut Rt, task: Value, result: Value) -> PyResult<Value> {
    if result == task {
        let text = repr_text(rt, task)?;
        return set_error_soon(rt, task, &format!("Task cannot await on itself: {text}"));
    }
    if native_exact(rt, result) {
        if get(rt, result, F_LOOP) != get(rt, task, F_LOOP) {
            return different_loop(rt, task, result);
        }
        if !flag(rt, result, BLOCKING) {
            return yield_instead_of_yield_from(rt, task, result);
        }
        awaited_by_add(rt, result, task)?;
        set_flag(rt, result, BLOCKING, false);
        let wakeup = descr::new_native_function(rt, &TASK_WAKEUP, task)?;
        let context = or_none(rt, task, T_CONTEXT);
        add_done_callback(rt, result, wakeup, context)?;
        return wait_on(rt, task, result);
    }
    if result.is_none() {
        call_step_soon(rt, task, None)?;
        return Ok(Value::NONE);
    }
    let key = helper(rt, N_BLOCKING);
    if let Some(blocking) = attribute::getattr_opt(rt, result, key)?
        && !blocking.is_none()
    {
        return handle_future_like(rt, task, result, blocking);
    }
    let text = repr_text(rt, task)?;
    let result_text = repr_text(rt, result)?;
    if AnyGen::downcast(result).is_some_and(|object| object.kind() == GenKind::Generator) {
        return set_error_soon(
            rt,
            task,
            &format!(
                "yield was used instead of yield from for generator in task {text} with {result_text}"
            ),
        );
    }
    set_error_soon(rt, task, &format!("Task got bad yield: {result_text}"))
}

/// The yielded `result` is a Future-compatible object with `_asyncio_future_blocking` set.
fn handle_future_like(rt: &mut Rt, task: Value, result: Value, blocking: Value) -> PyResult<Value> {
    let blocking = number::truthy(rt, blocking)?;
    let result_loop = future_loop(rt, result)?;
    if result_loop != get(rt, task, F_LOOP) {
        return different_loop(rt, task, result);
    }
    if !blocking {
        return yield_instead_of_yield_from(rt, task, result);
    }
    if native_future(rt, result) {
        awaited_by_add(rt, result, task)?;
    }
    let key = helper(rt, N_BLOCKING);
    attribute::setattr(rt, result, key, Value::FALSE)?;
    let wakeup = descr::new_native_function(rt, &TASK_WAKEUP, task)?;
    let context = or_none(rt, task, T_CONTEXT);
    let kwnames = helper(rt, H_CONTEXT_KWNAMES);
    call_attr(rt, result, N_ADD_DONE_CALLBACK, &[wakeup, context], kwnames)?;
    wait_on(rt, task, result)
}

/// `task._fut_waiter = result`, then the cancellation a `cancel()` asked for meanwhile.
fn wait_on(rt: &mut Rt, task: Value, result: Value) -> PyResult<Value> {
    put(rt, task, T_FUT_WAITER, result);
    if flag(rt, task, MUST_CANCEL) {
        let msg = or_none(rt, task, F_CANCEL_MSG);
        let cancelled = call_attr(rt, result, N_CANCEL, &[msg], Value::NONE)?;
        if number::truthy(rt, cancelled)? {
            set_flag(rt, task, MUST_CANCEL, false);
        }
    }
    Ok(Value::NONE)
}

fn different_loop(rt: &mut Rt, task: Value, result: Value) -> PyResult<Value> {
    let text = repr_text(rt, task)?;
    let result_text = repr_text(rt, result)?;
    set_error_soon(
        rt,
        task,
        &format!("Task {text} got Future {result_text} attached to a different loop"),
    )
}

fn yield_instead_of_yield_from(rt: &mut Rt, task: Value, result: Value) -> PyResult<Value> {
    let text = repr_text(rt, task)?;
    let result_text = repr_text(rt, result)?;
    set_error_soon(
        rt,
        task,
        &format!("yield was used instead of yield from in task {text} with {result_text}"),
    )
}

/// `task_eager_start`: the first step runs now, with the task swapped in as current.
fn eager_start(rt: &mut Rt, task: Value) -> PyResult<()> {
    let event_loop = get(rt, task, F_LOOP);
    let previous = swap_current_task(rt, event_loop, task)?;
    register_task(rt, task);
    let context = get(rt, task, T_CONTEXT);
    // SAFETY: native entry points receive the executing thread's linked runtime.
    if contextvars::capi_context_enter(unsafe { VmThread::from_rt(rt) }, context).is_err() {
        let saved = rt.take_exception();
        set_flag(rt, task, LOG_DESTROY_PENDING, false);
        refresh_finalizer(rt, task);
        if swap_current_task(rt, event_loop, previous).is_err() {
            return Err(rt.raised());
        }
        unregister_task(rt, task);
        return Err(rt.raise_value(saved));
    }
    let stepped = task_step_impl(rt, task, None);
    let saved = stepped.is_err().then(|| rt.take_exception());
    let swapped = swap_current_task(rt, event_loop, previous)
        .is_err()
        .then(|| rt.take_exception());
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let exited = contextvars::capi_context_exit(unsafe { VmThread::from_rt(rt) }, context)
        .is_err()
        .then(|| rt.take_exception());
    if fut_state(rt, task) != PENDING {
        put(rt, task, T_CORO, Value::UNBOUND);
    }
    match exited.or(swapped).or(saved) {
        Some(exc) => Err(rt.raise_value(exc)),
        None => Ok(()),
    }
}

/// `task_wakeup`: the awaited future finished; step with its result or exception.
fn task_wakeup(rt: &mut Rt, task: Value, fut: Value) -> PyResult<Value> {
    if native_future(rt, fut) {
        awaited_by_discard(rt, fut, task)?;
    }
    if native_exact(rt, fut) {
        if let Ok(outcome) = get_result(rt, fut) {
            return match outcome {
                Ok(_) => task_step(rt, task, None),
                Err(exc) => task_step(rt, task, Some(exc)),
            };
        }
    } else if call_attr(rt, fut, N_RESULT, &[], Value::NONE).is_ok() {
        return task_step(rt, task, None);
    }
    let exc = rt.take_exception();
    task_step(rt, task, Some(exc))
}

static TASK_WAKEUP: MethodDef = MethodDef::method("task_wakeup", NativeFn::OneArg(task_wakeup));

fn task_cancel(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let msg = cancel_message_argument(rt, args, names)?;
    clear_log_tb(rt, this);
    if fut_state(rt, this) != PENDING {
        return Ok(Value::FALSE);
    }
    let requests = int_field(rt, this, T_NUM_CANCELS) + 1;
    put(rt, this, T_NUM_CANCELS, small(requests));
    if let Some(waiter) = opt(rt, this, T_FUT_WAITER) {
        let cancelled = call_attr(rt, waiter, N_CANCEL, &[msg], Value::NONE)?;
        if number::truthy(rt, cancelled)? {
            return Ok(Value::TRUE);
        }
    }
    set_flag(rt, this, MUST_CANCEL, true);
    put(rt, this, F_CANCEL_MSG, msg);
    Ok(Value::TRUE)
}

fn task_cancelling(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let requests = int_field(rt, this, T_NUM_CANCELS);
    int_value(rt, requests)
}

fn task_uncancel(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut requests = int_field(rt, this, T_NUM_CANCELS);
    if requests > 0 {
        requests -= 1;
        put(rt, this, T_NUM_CANCELS, small(requests));
        if requests == 0 {
            set_flag(rt, this, MUST_CANCEL, false);
        }
    }
    int_value(rt, requests)
}

static GET_STACK_SIGNATURE: Signature = Signature {
    name: "get_stack",
    qualified: "get_stack",
    params: &["limit"],
    positional_only: 0,
    positional: 0,
    required: 0,
};

static PRINT_STACK_SIGNATURE: Signature = Signature {
    name: "print_stack",
    qualified: "print_stack",
    params: &["limit", "file"],
    positional_only: 0,
    positional: 0,
    required: 0,
};

const fn or_default(value: Value) -> Value {
    if value.is_missing() {
        Value::NONE
    } else {
        value
    }
}

fn task_get_stack(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [limit] = clinic::bind(rt, &GET_STACK_SIGNATURE, args, names)?;
    let function = helper(rt, H_TASK_GET_STACK);
    call::call(rt, function, &[this, or_default(limit)], Value::NONE)
}

fn task_print_stack(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [limit, file] = clinic::bind(rt, &PRINT_STACK_SIGNATURE, args, names)?;
    let function = helper(rt, H_TASK_PRINT_STACK);
    call::call(
        rt,
        function,
        &[this, or_default(limit), or_default(file)],
        Value::NONE,
    )
}

fn task_set_result(rt: &mut Rt, _this: Value, _result: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::RuntimeError,
        "Task does not support set_result operation",
    ))
}

fn task_set_exception(rt: &mut Rt, _this: Value, _exc: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::RuntimeError,
        "Task does not support set_exception operation",
    ))
}

fn task_get_coro(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(or_none(rt, this, T_CORO))
}

fn task_get_context(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(or_none(rt, this, T_CONTEXT))
}

fn task_get_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Some(name) = opt(rt, this, T_NAME) else {
        return Ok(Value::NONE);
    };
    if !name.is_int() {
        return Ok(name);
    }
    let formatted = string::from_str(rt, &format!("Task-{}", name.as_int()))?;
    put(rt, this, T_NAME, formatted);
    Ok(formatted)
}

fn task_set_name(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let name = if rt.is_exact(value, BuiltinType::Str) {
        value
    } else {
        repr::to_str(rt, value)?
    };
    put(rt, this, T_NAME, name);
    Ok(Value::NONE)
}

fn task_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let format = helper(rt, H_TASK_REPR);
    call::call(rt, format, &[this], Value::NONE)
}

/// `TaskObj_finalize`: reports a task destroyed while pending, then `FutureObj_finalize`.
fn task_del(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if fut_state(rt, this) == PENDING && flag(rt, this, LOG_DESTROY_PENDING) {
        let context =
            string::from_str(rt, "Task was destroyed but it is pending!").and_then(|message| {
                finalizer_context(rt, this, &[("message", message), ("task", this)])
            });
        match context {
            Ok(context) => {
                let event_loop = get(rt, this, F_LOOP);
                call_exception_handler(rt, event_loop, context);
            }
            Err(_) => rt.clear_exception(),
        }
    }
    finalize_future(rt, this);
    Ok(Value::NONE)
}

fn get_log_destroy_pending(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(flag(rt, this, LOG_DESTROY_PENDING)))
}

fn set_log_destroy_pending(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(cannot_delete(rt, this, "_log_destroy_pending"));
    };
    let on = number::truthy(rt, value)?;
    set_flag(rt, this, LOG_DESTROY_PENDING, on);
    refresh_finalizer(rt, this);
    Ok(())
}

fn get_must_cancel(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(flag(rt, this, MUST_CANCEL)))
}

fn get_fut_waiter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(or_none(rt, this, T_FUT_WAITER))
}

// ---- task steps in the caller's driver (ADR 0121) ---------------------------------------

/// [`generator::TaskStepHooks::probe`]: `Context.run(step)` of a native task's plain step,
/// or `Context.run(wakeup, fut)` with `fut` an exact future finished with a result, whose
/// coroutine an exact `Created` or `Suspended` coroutine resumed with `None`, the task pending
/// without a cancellation request, its loop running and no task current.
fn probe_step(
    vm: &mut VmThread,
    callee: Value,
    positional: Value,
    keywords: Value,
) -> Option<TaskStep> {
    let context = contextvars::run_target(&vm.rt, callee)?;
    if !keywords.is_none() && Gc::<dict::Dict>::exact(keywords).is_none_or(|kw| dict::len(kw) != 0)
    {
        return None;
    }
    // The positional pack: an exact list (`BUILD_LIST`) or tuple.
    let args: [Value; 2] = if let Some(items) = Gc::<list::List>::exact(positional) {
        match list::len(items) {
            1 => [list::item_at(items, 0)?, Value::UNBOUND],
            2 => [list::item_at(items, 0)?, list::item_at(items, 1)?],
            _ => return None,
        }
    } else {
        match *tuple::as_slice(&Gc::<tuple::Tuple>::exact(positional)?) {
            [first] => [first, Value::UNBOUND],
            [first, second] => [first, second],
            _ => return None,
        }
    };
    let rt = &mut vm.rt;
    let (task, waking) = match args {
        [wrapper, second]
            if second.is_unbound()
                && is_exact(rt, wrapper, &STEP_WRAPPER_TYPE)
                && opt(rt, wrapper, STEP_ARG).is_none() =>
        {
            (get(rt, wrapper, STEP_TASK), Value::NONE)
        }
        [wakeup, fut] if !fut.is_unbound() => {
            let Some(descr::NativeEntry::Bound { def, bound }) = descr::native_entry(wakeup) else {
                return None;
            };
            if !core::ptr::eq(def, &TASK_WAKEUP) || !native_exact(rt, fut) || !future_ready(rt, fut)
            {
                return None;
            }
            (bound, fut)
        }
        _ => return None,
    };
    if !task_check(rt, task)
        || fut_state(rt, task) != PENDING
        || flag(rt, task, MUST_CANCEL)
        || running_task(rt).is_some()
    {
        return None;
    }
    let event_loop = get(rt, task, F_LOOP);
    if !is_running_loop(rt, event_loop) {
        return None;
    }
    let object = AnyGen::downcast(opt(rt, task, T_CORO)?)?;
    (object.kind() == GenKind::Coroutine
        && matches!(object.state(), GenState::Created | GenState::Suspended))
    .then_some(TaskStep {
        object,
        task,
        context,
        waking,
    })
}

/// [`generator::TaskStepHooks::enter`]: `Context.run`'s entry, a wake-up's handling of its
/// future (`task_wakeup`), `enter_task` and `task_step_impl` up to the send.
fn enter_step(vm: &mut VmThread, step: &TaskStep) -> PyResult<Value> {
    let previous = contextvars::run_enter(vm, step.context);
    if enter_entered_step(&mut vm.rt, step).is_err() {
        contextvars::run_exit(vm, previous);
        return Err(vm.rt.raised());
    }
    put(&vm.rt, step.task, T_FUT_WAITER, Value::UNBOUND);
    Ok(previous)
}

/// [`enter_step`] inside the entered context: the wake-up's future and `enter_task`.
fn enter_entered_step(rt: &mut Rt, step: &TaskStep) -> PyResult<()> {
    if !step.waking.is_none() {
        awaited_by_discard(rt, step.waking, step.task)?;
        // (Ready with a result: the probe checked; this clears its logged traceback.)
        let _ = get_result(rt, step.waking)?;
    }
    let event_loop = get(rt, step.task, F_LOOP);
    enter_task(rt, event_loop, step.task)
}

/// [`generator::TaskStepHooks::abandon`]: the running task left and the context exited back
/// to `previous`, with no bookkeeping (the task's coroutine runs again from the same step).
fn abandon_step(vm: &mut VmThread, previous: Value) {
    if let Some(task) = running_task(&mut vm.rt) {
        let event_loop = get(&vm.rt, task, F_LOOP);
        if leave_task(&mut vm.rt, event_loop, task).is_err() {
            vm.rt.clear_exception();
        }
    }
    contextvars::run_exit(vm, previous);
}

/// [`generator::TaskStepHooks::finish`]: `task_step_impl` after the send, `task_step`'s
/// `leave_task`, then `Context.run`'s exit.
fn finish_step(vm: &mut VmThread, previous: Value, end: StepEnd) -> PyResult<()> {
    let rt = &mut vm.rt;
    let Some(task) = running_task(rt) else {
        return Err(rt.raise(Exc::SystemError, "x2: task step without a running task"));
    };
    let stepped = match end {
        StepEnd::Yielded(result) => handle_step_result(rt, task, result),
        StepEnd::Returned(result) => {
            if flag(rt, task, MUST_CANCEL) {
                set_flag(rt, task, MUST_CANCEL, false);
                let msg = opt(rt, task, F_CANCEL_MSG);
                cancel_future(rt, task, msg)
            } else {
                set_result(rt, task, result)
            }
        }
        StepEnd::Raised => step_failed(rt, task),
    };
    let event_loop = get(rt, task, F_LOOP);
    let stepped = if stepped.is_ok() {
        leave_task(rt, event_loop, task)
    } else {
        let saved = rt.take_exception();
        let _ = leave_task(rt, event_loop, task);
        Err(chain_exceptions(rt, saved))
    };
    contextvars::run_exit(vm, previous);
    stepped
}

// ---- TaskStepMethWrapper ------------------------------------------------------------------

fn step_wrapper_call(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if Gc::<tuple::Tuple>::downcast(names).is_some_and(|names| tuple::len(names) != 0) {
        return Err(rt.raise(Exc::TypeError, "function takes no keyword arguments"));
    }
    if !args.is_empty() {
        return Err(rt.raise(Exc::TypeError, "function takes no positional arguments"));
    }
    let task = get(rt, this, STEP_TASK);
    let arg = opt(rt, this, STEP_ARG);
    task_step(rt, task, arg)
}

fn step_wrapper_self(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(or_none(rt, this, STEP_TASK))
}

// ---- module functions ---------------------------------------------------------------------

fn get_running_loop_private(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    Ok(running_loop(rt).unwrap_or(Value::NONE))
}

fn set_running_loop(rt: &mut Rt, _module: Value, event_loop: Value) -> PyResult<Value> {
    let stored = if event_loop.is_none() {
        Value::UNBOUND
    } else {
        event_loop
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&ASYNCIO_RUNNING_LOOP, stored);
    Ok(Value::NONE)
}

fn get_event_loop(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    event_loop(rt)
}

fn require_running_loop(rt: &mut Rt) -> PyResult<Value> {
    if let Some(running) = running_loop(rt) {
        return Ok(running);
    }
    host_loop(rt)?.ok_or_else(|| rt.raise(Exc::RuntimeError, "no running event loop"))
}

fn get_running_loop(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    require_running_loop(rt)
}

/// A one-parameter `(task)` or `(loop=None)` clinic signature.
const fn one_param(
    name: &'static str,
    param: &'static [&'static str],
    required: usize,
) -> Signature {
    Signature {
        name,
        qualified: name,
        params: param,
        positional_only: 0,
        positional: 1,
        required,
    }
}

static REGISTER_TASK_SIGNATURE: Signature = one_param("_register_task", &["task"], 1);
static REGISTER_EAGER_SIGNATURE: Signature = one_param("_register_eager_task", &["task"], 1);
static UNREGISTER_TASK_SIGNATURE: Signature = one_param("_unregister_task", &["task"], 1);
static UNREGISTER_EAGER_SIGNATURE: Signature = one_param("_unregister_eager_task", &["task"], 1);
static CURRENT_TASK_SIGNATURE: Signature = one_param("current_task", &["loop"], 0);
static ALL_TASKS_SIGNATURE: Signature = one_param("all_tasks", &["loop"], 0);

/// A `(loop, task)` clinic signature.
const fn loop_task(name: &'static str) -> Signature {
    Signature {
        name,
        qualified: name,
        params: &["loop", "task"],
        positional_only: 0,
        positional: 2,
        required: 2,
    }
}

static ENTER_TASK_SIGNATURE: Signature = loop_task("_enter_task");
static LEAVE_TASK_SIGNATURE: Signature = loop_task("_leave_task");
static SWAP_TASK_SIGNATURE: Signature = loop_task("_swap_current_task");

fn register_task_function(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [task] = clinic::bind(rt, &REGISTER_TASK_SIGNATURE, args, names)?;
    if task_check(rt, task) {
        register_task(rt, task);
    } else {
        let tasks = helper(rt, H_NON_ASYNCIO_TASKS);
        call_attr(rt, tasks, N_ADD, &[task], Value::NONE)?;
    }
    Ok(Value::NONE)
}

fn register_eager_task(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [task] = clinic::bind(rt, &REGISTER_EAGER_SIGNATURE, args, names)?;
    if task_check(rt, task) {
        register_task(rt, task);
    } else {
        let tasks = helper(rt, H_NON_ASYNCIO_EAGER);
        set::add_any(rt, tasks, task)?;
    }
    Ok(Value::NONE)
}

fn unregister_task_function(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [task] = clinic::bind(rt, &UNREGISTER_TASK_SIGNATURE, args, names)?;
    if task_check(rt, task) {
        unregister_task(rt, task);
    } else {
        let tasks = helper(rt, H_NON_ASYNCIO_TASKS);
        call_attr(rt, tasks, N_DISCARD, &[task], Value::NONE)?;
    }
    Ok(Value::NONE)
}

fn unregister_eager_task(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [task] = clinic::bind(rt, &UNREGISTER_EAGER_SIGNATURE, args, names)?;
    if task_check(rt, task) {
        unregister_task(rt, task);
    } else {
        let tasks = helper(rt, H_NON_ASYNCIO_EAGER);
        let tasks = Gc::<set::Set>::downcast(tasks).expect("eager task set");
        set::discard(rt, tasks, task)?;
    }
    Ok(Value::NONE)
}

fn enter_task_function(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [event_loop, task] = clinic::bind(rt, &ENTER_TASK_SIGNATURE, args, names)?;
    enter_task(rt, event_loop, task)?;
    Ok(Value::NONE)
}

fn leave_task_function(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [event_loop, task] = clinic::bind(rt, &LEAVE_TASK_SIGNATURE, args, names)?;
    leave_task(rt, event_loop, task)?;
    Ok(Value::NONE)
}

fn swap_current_task_function(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [event_loop, task] = clinic::bind(rt, &SWAP_TASK_SIGNATURE, args, names)?;
    swap_current_task(rt, event_loop, task)
}

fn loop_argument(rt: &mut Rt, event_loop: Value) -> PyResult<Value> {
    if event_loop.is_missing() || event_loop.is_none() {
        require_running_loop(rt)
    } else {
        Ok(event_loop)
    }
}

fn current_task(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [event_loop] = clinic::bind(rt, &CURRENT_TASK_SIGNATURE, args, names)?;
    let event_loop = loop_argument(rt, event_loop)?;
    if is_running_loop(rt, event_loop) {
        return Ok(running_task(rt).unwrap_or(Value::NONE));
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let task = unsafe { VmThread::from_rt(rt) }.thread_state_where(
        &ASYNCIO_RUNNING_LOOP,
        event_loop,
        &ASYNCIO_RUNNING_TASK,
    );
    Ok(task
        .filter(|task| !task.is_unbound())
        .unwrap_or(Value::NONE))
}

/// `add_one_task`: `task` joins `tasks` when it is pending on `event_loop`.
fn add_one_task(rt: &mut Rt, tasks: Value, task: Value, event_loop: Value) -> PyResult<()> {
    if is_exact(rt, task, &TASK_TYPE) {
        if fut_state(rt, task) == PENDING && get(rt, task, F_LOOP) == event_loop {
            set::add_any(rt, tasks, task)?;
        }
        return Ok(());
    }
    if call_attr(rt, task, N_DONE, &[], Value::NONE)? == Value::TRUE {
        return Ok(());
    }
    if future_loop(rt, task)? == event_loop {
        set::add_any(rt, tasks, task)?;
    }
    Ok(())
}

fn all_tasks(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [event_loop] = clinic::bind(rt, &ALL_TASKS_SIGNATURE, args, names)?;
    let event_loop = loop_argument(rt, event_loop)?;
    let candidates = list::from_slice(rt, &[])?;
    let candidate_list = Gc::<list::List>::downcast(candidates).expect("list");
    let eager = helper(rt, H_NON_ASYNCIO_EAGER);
    list::extend(rt, candidate_list, eager)?;
    let others = helper(rt, H_NON_ASYNCIO_TASKS);
    list::extend(rt, candidate_list, others)?;
    let tasks = registry(rt);
    let mut node = rt.weak_list_first(tasks);
    while let Some(task) = node {
        // The list holds the task from here on: a collection the append makes cannot unlink
        // it, so its link to the next one is read afterwards.
        list::append(rt, candidate_list, task)?;
        node = rt.weak_list_next(tasks, task);
    }
    let result = set::new(rt)?;
    let mut index = 0;
    while let Some(task) = list::item_at(candidate_list, index) {
        add_one_task(rt, result, task, event_loop)?;
        index += 1;
    }
    Ok(result)
}

fn future_add_to_awaited_by(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let (fut, waiter) = (args[0], args[1]);
    if native_future(rt, fut) && native_future(rt, waiter) {
        awaited_by_add(rt, fut, waiter)?;
    }
    Ok(Value::NONE)
}

fn future_discard_from_awaited_by(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let (fut, waiter) = (args[0], args[1]);
    if native_future(rt, fut) && native_future(rt, waiter) {
        awaited_by_discard(rt, fut, waiter)?;
    }
    Ok(Value::NONE)
}

// ---- definitions --------------------------------------------------------------------------

static FUTURE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(future_new)),
    MethodDef::method("__init__", NativeFn::Keywords(future_init_method)),
    MethodDef::method("__repr__", NativeFn::NoArgs(future_repr)),
    MethodDef::method("__del__", NativeFn::NoArgs(future_del)),
    MethodDef::method("__iter__", NativeFn::NoArgs(future_iter)),
    MethodDef::method("__await__", NativeFn::NoArgs(future_iter)),
    MethodDef::method("result", NativeFn::NoArgs(future_result)).with_doc(DOC_FUTURE_RESULT),
    MethodDef::method("exception", NativeFn::NoArgs(future_exception))
        .with_doc(DOC_FUTURE_EXCEPTION),
    MethodDef::method("set_result", NativeFn::OneArg(future_set_result))
        .with_doc(DOC_FUTURE_SET_RESULT),
    MethodDef::method("set_exception", NativeFn::OneArg(future_set_exception))
        .with_doc(DOC_FUTURE_SET_EXCEPTION),
    MethodDef::method(
        "add_done_callback",
        NativeFn::Keywords(future_add_done_callback),
    )
    .with_doc(DOC_FUTURE_ADD_DONE_CALLBACK),
    MethodDef::method(
        "remove_done_callback",
        NativeFn::OneArg(future_remove_done_callback),
    )
    .with_doc(DOC_FUTURE_REMOVE_DONE_CALLBACK),
    MethodDef::method("cancel", NativeFn::Keywords(future_cancel)).with_doc(DOC_FUTURE_CANCEL),
    MethodDef::method("cancelled", NativeFn::NoArgs(future_cancelled))
        .with_trace(trace_future_cancelled)
        .with_doc(DOC_FUTURE_CANCELLED),
    MethodDef::method("done", NativeFn::NoArgs(future_done))
        .with_trace(trace_future_done)
        .with_doc(DOC_FUTURE_DONE),
    MethodDef::method("get_loop", NativeFn::NoArgs(future_get_loop)).with_doc(DOC_FUTURE_GET_LOOP),
    MethodDef::method(
        "_make_cancelled_error",
        NativeFn::NoArgs(create_cancelled_error),
    )
    .with_doc(DOC_FUTURE_MAKE_CANCELLED_ERROR),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(class_getitem))
        .with_doc("Futures are generic over the type of their results"),
    MethodDef::getter("_state", get_state),
    MethodDef::getset("_asyncio_future_blocking", get_blocking, set_blocking),
    MethodDef::getter("_loop", get_loop_attr),
    MethodDef::getter("_callbacks", get_callbacks),
    MethodDef::getter("_result", get_result_attr),
    MethodDef::getter("_exception", get_exception_attr),
    MethodDef::getset("_log_traceback", get_log_traceback, set_log_traceback),
    MethodDef::getter("_source_traceback", get_source_traceback),
    MethodDef::getset("_cancel_message", get_cancel_message, set_cancel_message),
    MethodDef::getter("_asyncio_awaited_by", get_awaited_by),
    MethodDef::getset("__dict__", namespace_get, namespace_set),
];

static TASK_METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", NativeFn::Keywords(task_init_method)),
    MethodDef::method("__repr__", NativeFn::NoArgs(task_repr)),
    MethodDef::method("__del__", NativeFn::NoArgs(task_del)),
    MethodDef::method("set_result", NativeFn::OneArg(task_set_result))
        .with_doc(DOC_TASK_SET_RESULT),
    MethodDef::method("set_exception", NativeFn::OneArg(task_set_exception))
        .with_doc(DOC_TASK_SET_EXCEPTION),
    MethodDef::method("cancel", NativeFn::Keywords(task_cancel)).with_doc(DOC_TASK_CANCEL),
    MethodDef::method("cancelling", NativeFn::NoArgs(task_cancelling))
        .with_doc(DOC_TASK_CANCELLING),
    MethodDef::method("uncancel", NativeFn::NoArgs(task_uncancel)).with_doc(DOC_TASK_UNCANCEL),
    MethodDef::method("get_stack", NativeFn::Keywords(task_get_stack)).with_doc(DOC_TASK_GET_STACK),
    MethodDef::method("print_stack", NativeFn::Keywords(task_print_stack))
        .with_doc(DOC_TASK_PRINT_STACK),
    MethodDef::method(
        "_make_cancelled_error",
        NativeFn::NoArgs(create_cancelled_error),
    )
    .with_doc(DOC_TASK_MAKE_CANCELLED_ERROR),
    MethodDef::method("get_name", NativeFn::NoArgs(task_get_name)).with_doc(DOC_TASK_GET_NAME),
    MethodDef::method("set_name", NativeFn::OneArg(task_set_name)).with_doc(DOC_TASK_SET_NAME),
    MethodDef::method("get_coro", NativeFn::NoArgs(task_get_coro)).with_doc(DOC_TASK_GET_CORO),
    MethodDef::method("get_context", NativeFn::NoArgs(task_get_context))
        .with_doc(DOC_TASK_GET_CONTEXT),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(class_getitem))
        .with_doc("Tasks are generic over the return type of their wrapped coroutines"),
    MethodDef::getset(
        "_log_destroy_pending",
        get_log_destroy_pending,
        set_log_destroy_pending,
    ),
    MethodDef::getter("_must_cancel", get_must_cancel),
    MethodDef::getter("_coro", task_get_coro),
    MethodDef::getter("_fut_waiter", get_fut_waiter),
];

static FUTURE_ITER_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iter_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iter_next)),
    MethodDef::method("send", NativeFn::OneArg(iter_send_method)),
    MethodDef::method(
        "throw",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: iter_throw,
        },
    ),
    MethodDef::method("close", NativeFn::NoArgs(iter_close)),
];

static STEP_WRAPPER_METHODS: &[MethodDef] = &[
    MethodDef::method("__call__", NativeFn::Keywords(step_wrapper_call)),
    MethodDef::getter("__self__", step_wrapper_self),
];

static MODULE_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("current_task", NativeFn::Keywords(current_task)).with_doc(DOC_CURRENT_TASK),
    MethodDef::method("get_event_loop", NativeFn::NoArgs(get_event_loop))
        .with_doc(DOC_GET_EVENT_LOOP),
    MethodDef::method("get_running_loop", NativeFn::NoArgs(get_running_loop))
        .with_doc(DOC_GET_RUNNING_LOOP),
    MethodDef::method(
        "_get_running_loop",
        NativeFn::NoArgs(get_running_loop_private),
    )
    .with_doc(DOC_PRIVATE_GET_RUNNING_LOOP),
    MethodDef::method("_set_running_loop", NativeFn::OneArg(set_running_loop))
        .with_doc(DOC_SET_RUNNING_LOOP),
    MethodDef::method("_register_task", NativeFn::Keywords(register_task_function))
        .with_doc(DOC_REGISTER_TASK),
    MethodDef::method(
        "_register_eager_task",
        NativeFn::Keywords(register_eager_task),
    )
    .with_doc(DOC_REGISTER_EAGER_TASK),
    MethodDef::method(
        "_unregister_task",
        NativeFn::Keywords(unregister_task_function),
    )
    .with_doc(DOC_UNREGISTER_TASK),
    MethodDef::method(
        "_unregister_eager_task",
        NativeFn::Keywords(unregister_eager_task),
    )
    .with_doc(DOC_UNREGISTER_EAGER_TASK),
    MethodDef::method("_enter_task", NativeFn::Keywords(enter_task_function))
        .with_doc(DOC_ENTER_TASK),
    MethodDef::method("_leave_task", NativeFn::Keywords(leave_task_function))
        .with_doc(DOC_LEAVE_TASK),
    MethodDef::method(
        "_swap_current_task",
        NativeFn::Keywords(swap_current_task_function),
    )
    .with_doc(DOC_SWAP_CURRENT_TASK),
    MethodDef::method("all_tasks", NativeFn::Keywords(all_tasks)).with_doc(DOC_ALL_TASKS),
    MethodDef::method(
        "future_add_to_awaited_by",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: future_add_to_awaited_by,
        },
    )
    .with_doc(DOC_FUTURE_ADD_TO_AWAITED_BY),
    MethodDef::method(
        "future_discard_from_awaited_by",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: future_discard_from_awaited_by,
        },
    )
    .with_doc(DOC_FUTURE_DISCARD_FROM_AWAITED_BY),
];

// ---- docstrings (CPython 3.15.2 clinic) ---------------------------------------------------

const DOC_FUTURE_INIT: &str = "Future(*, loop=None)\n--\n\nThis class is *almost* compatible with concurrent.futures.Future.\n\n    Differences:\n\n    - result() and exception() do not take a timeout argument and\n      raise an exception when the future isn't done yet.\n\n    - Callbacks registered with add_done_callback() are always called\n      via the event loop's call_soon_threadsafe().\n\n    - This class is not compatible with the wait() and as_completed()\n      methods in the concurrent.futures package.";
const DOC_FUTURE_RESULT: &str = "result($self, /)\n--\n\nReturn the result this future represents.\n\nIf the future has been cancelled, raises CancelledError.  If the\nfuture's result isn't yet available, raises InvalidStateError.  If\nthe future is done and has an exception set, this exception is\nraised.";
const DOC_FUTURE_EXCEPTION: &str = "exception($self, /)\n--\n\nReturn the exception that was set on this future.\n\nThe exception (or None if no exception was set) is returned only if\nthe future is done.  If the future has been cancelled, raises\nCancelledError.  If the future isn't done yet, raises\nInvalidStateError.";
const DOC_FUTURE_SET_RESULT: &str = "set_result($self, result, /)\n--\n\nMark the future done and set its result.\n\nIf the future is already done when this method is called, raises\nInvalidStateError.";
const DOC_FUTURE_SET_EXCEPTION: &str = "set_exception($self, exception, /)\n--\n\nMark the future done and set an exception.\n\nIf the future is already done when this method is called, raises\nInvalidStateError.";
const DOC_FUTURE_ADD_DONE_CALLBACK: &str = "add_done_callback($self, fn, /, *, context=<unrepresentable>)\n--\n\nAdd a callback to be run when the future becomes done.\n\nThe callback is called with a single argument - the future object.\nIf the future is already done when this is called, the callback is\nscheduled with call_soon.";
const DOC_FUTURE_REMOVE_DONE_CALLBACK: &str = "remove_done_callback($self, fn, /)\n--\n\nRemove all instances of a callback from the \"call when done\" list.\n\nReturns the number of callbacks removed.";
const DOC_FUTURE_CANCEL: &str = "cancel($self, /, msg=None)\n--\n\nCancel the future and schedule callbacks.\n\nIf the future is already done or cancelled, return False.\nOtherwise, change the future's state to cancelled, schedule the\ncallbacks and return True.";
const DOC_FUTURE_CANCELLED: &str =
    "cancelled($self, /)\n--\n\nReturn True if the future was cancelled.";
const DOC_FUTURE_DONE: &str = "done($self, /)\n--\n\nReturn True if the future is done.\n\nDone means either that a result / exception are available, or that\nthe future was cancelled.";
const DOC_FUTURE_GET_LOOP: &str =
    "get_loop($self, /)\n--\n\nReturn the event loop the Future is bound to.";
const DOC_FUTURE_MAKE_CANCELLED_ERROR: &str = "_make_cancelled_error($self, /)\n--\n\nCreate the CancelledError to raise if the Future is cancelled.\n\nThis should only be called once when handling a cancellation since\nit erases the context exception value.";
const DOC_TASK_INIT: &str = "Task(coro, *, loop=None, name=None, context=None, eager_start=False)\n--\n\nA coroutine wrapped in a Future.";
const DOC_TASK_MAKE_CANCELLED_ERROR: &str = "_make_cancelled_error($self, /)\n--\n\nCreate the CancelledError to raise if the Task is cancelled.\n\nThis should only be called once when handling a cancellation since\nit erases the context exception value.";
const DOC_TASK_CANCEL: &str = "cancel($self, /, msg=None)\n--\n\nRequest that this task cancel itself.\n\nThis arranges for a CancelledError to be thrown into the\nwrapped coroutine on the next cycle through the event loop.\nThe coroutine then has a chance to clean up or even deny\nthe request using try/except/finally.\n\nUnlike Future.cancel, this does not guarantee that the\ntask will be cancelled: the exception might be caught and\nacted upon, delaying cancellation of the task or preventing\ncancellation completely.  The task may also return a value or\nraise a different exception.\n\nImmediately after this method is called, Task.cancelled() will\nnot return True (unless the task was already cancelled).  A\ntask will be marked as cancelled when the wrapped coroutine\nterminates with a CancelledError exception (even if cancel()\nwas not called).\n\nThis also increases the task's count of cancellation requests.";
const DOC_TASK_CANCELLING: &str = "cancelling($self, /)\n--\n\nReturn the count of the task's cancellation requests.\n\nThis count is incremented when .cancel() is called\nand may be decremented using .uncancel().";
const DOC_TASK_UNCANCEL: &str = "uncancel($self, /)\n--\n\nDecrement the task's count of cancellation requests.\n\nThis should be used by tasks that catch CancelledError\nand wish to continue indefinitely until they are cancelled again.\n\nReturns the remaining number of cancellation requests.";
const DOC_TASK_GET_STACK: &str = "get_stack($self, /, *, limit=None)\n--\n\nReturn the list of stack frames for this task's coroutine.\n\nIf the coroutine is not done, this returns the stack where it is\nsuspended.  If the coroutine has completed successfully or was\ncancelled, this returns an empty list.  If the coroutine was\nterminated by an exception, this returns the list of traceback\nframes.\n\nThe frames are always ordered from oldest to newest.\n\nThe optional limit gives the maximum number of frames to\nreturn; by default all available frames are returned.  Its\nmeaning differs depending on whether a stack or a traceback is\nreturned: the newest frames of a stack are returned, but the\noldest frames of a traceback are returned.  (This matches the\nbehavior of the traceback module.)\n\nFor reasons beyond our control, only one stack frame is\nreturned for a suspended coroutine.";
const DOC_TASK_PRINT_STACK: &str = "print_stack($self, /, *, limit=None, file=None)\n--\n\nPrint the stack or traceback for this task's coroutine.\n\nThis produces output similar to that of the traceback module,\nfor the frames retrieved by get_stack().  The limit argument\nis passed to get_stack().  The file argument is an I/O stream\nto which the output is written; by default output is written\nto sys.stderr.";
const DOC_TASK_SET_RESULT: &str = "set_result($self, result, /)\n--\n\n";
const DOC_TASK_SET_EXCEPTION: &str = "set_exception($self, exception, /)\n--\n\n";
const DOC_TASK_GET_CORO: &str = "get_coro($self, /)\n--\n\n";
const DOC_TASK_GET_CONTEXT: &str = "get_context($self, /)\n--\n\n";
const DOC_TASK_GET_NAME: &str = "get_name($self, /)\n--\n\n";
const DOC_TASK_SET_NAME: &str = "set_name($self, value, /)\n--\n\n";
const DOC_PRIVATE_GET_RUNNING_LOOP: &str = "_get_running_loop($module, /)\n--\n\nReturn the running event loop or None.\n\nThis is a low-level function intended to be used by event loops.\nThis function is thread-specific.";
const DOC_SET_RUNNING_LOOP: &str = "_set_running_loop($module, loop, /)\n--\n\nSet the running event loop.\n\nThis is a low-level function intended to be used by event loops.\nThis function is thread-specific.";
const DOC_GET_EVENT_LOOP: &str = "get_event_loop($module, /)\n--\n\nReturn an asyncio event loop.\n\nWhen called from a coroutine or a callback (e.g. scheduled with\ncall_soon or similar API), this function will always return the\nrunning event loop.\n\nIf there is no running event loop set, the function will return\nthe result of `get_event_loop_policy().get_event_loop()` call.";
const DOC_GET_RUNNING_LOOP: &str = "get_running_loop($module, /)\n--\n\nReturn the running event loop.  Raise a RuntimeError if there is none.\n\nThis function is thread-specific.";
const DOC_REGISTER_TASK: &str = "_register_task($module, /, task)\n--\n\nRegister a new task in asyncio as executed by loop.\n\nReturns None.";
const DOC_REGISTER_EAGER_TASK: &str = "_register_eager_task($module, /, task)\n--\n\nRegister a new task in asyncio as executed by loop.\n\nReturns None.";
const DOC_UNREGISTER_TASK: &str =
    "_unregister_task($module, /, task)\n--\n\nUnregister a task.\n\nReturns None.";
const DOC_UNREGISTER_EAGER_TASK: &str =
    "_unregister_eager_task($module, /, task)\n--\n\nUnregister a task.\n\nReturns None.";
const DOC_ENTER_TASK: &str = "_enter_task($module, /, loop, task)\n--\n\nEnter into task execution or resume suspended task.\n\nTask belongs to loop.\n\nReturns None.";
const DOC_LEAVE_TASK: &str = "_leave_task($module, /, loop, task)\n--\n\nLeave task execution or suspend a task.\n\nTask belongs to loop.\n\nReturns None.";
const DOC_SWAP_CURRENT_TASK: &str = "_swap_current_task($module, /, loop, task)\n--\n\nTemporarily swap in the supplied task and return the original one (or None).\n\nThis is intended for use during eager coroutine execution.";
const DOC_CURRENT_TASK: &str =
    "current_task($module, /, loop=None)\n--\n\nReturn a currently executed task.";
const DOC_ALL_TASKS: &str =
    "all_tasks($module, /, loop=None)\n--\n\nReturn a set of all tasks for the loop.";
const DOC_FUTURE_ADD_TO_AWAITED_BY: &str = "future_add_to_awaited_by($module, fut, waiter, /)\n--\n\nRecord that `fut` is awaited on by `waiter`.";
const DOC_FUTURE_DISCARD_FROM_AWAITED_BY: &str =
    "future_discard_from_awaited_by($module, fut, waiter, /)\n--\n\n";

// `_remote_debugging`'s inspector holds the GIL but has no Python thread state (ADR 0122).
// Inspect only shared runtime data; never allocate in the Python heap or run Python.

/// The per-thread key of the running event loop.
pub(crate) const fn remote_running_loop_key() -> &'static StateKey {
    &ASYNCIO_RUNNING_LOOP
}

/// The per-thread key of the running task.
pub(crate) const fn remote_running_task_key() -> &'static StateKey {
    &ASYNCIO_RUNNING_TASK
}

/// The registered native tasks, newest first.
pub(crate) fn remote_tasks(interp: &vm::Interpreter) -> Vec<Value> {
    let id = interp.state(&TASKS);
    let Some(index) = id
        .is_int()
        .then(|| usize::try_from(id.as_int()).ok())
        .flatten()
    else {
        return Vec::new();
    };
    let list = WeakListId::from_index(index);
    let rt = interp.shared();
    let mut tasks = Vec::new();
    let mut node = rt.weak_list_first(list);
    while let Some(task) = node {
        tasks.push(task);
        node = rt.weak_list_next(list, task);
    }
    tasks
}

/// Whether the native future `future` is a task (CPython's `task_is_task`).
pub(crate) fn remote_is_task(rt: &objects::RtShared, future: Value) -> bool {
    rt.fields(future)
        .is_some_and(|fields| remote_flag(fields, IS_TASK))
}

/// The task's coroutine (`UNBOUND` for none).
pub(crate) fn remote_task_coro(rt: &objects::RtShared, task: Value) -> Value {
    rt.fields(task).expect("_asyncio task").get(T_CORO)
}

/// The task's name field: a `str`, or the int of a `Task-N` name not formatted yet.
pub(crate) fn remote_task_name(rt: &objects::RtShared, task: Value) -> Value {
    rt.fields(task).expect("_asyncio task").get(T_NAME)
}

/// The future's event loop.
pub(crate) fn remote_task_loop(rt: &objects::RtShared, future: Value) -> Value {
    rt.fields(future).expect("_asyncio future").get(F_LOOP)
}

/// What awaits the native future `future`: one waiter, or a set of them (`true`).
pub(crate) fn remote_awaited_by(rt: &objects::RtShared, future: Value) -> (Option<Value>, bool) {
    let Some(fields) = rt.fields(future) else {
        return (None, false);
    };
    let awaited = fields.get(F_AWAITED_BY);
    (
        (!awaited.is_unbound()).then_some(awaited),
        remote_flag(fields, AWAITED_BY_IS_SET),
    )
}

fn remote_flag(fields: objects::layout::Fields, bit: i64) -> bool {
    let flags = fields.get(F_FLAGS);
    flags.is_int() && flags.as_int() & bit != 0
}

// ---- fast-path helpers for the `asyncio_*` ports ------------------------------------------

/// Whether `value` is a native `_asyncio.Future` or subclass (`Task` included); false if
/// `_asyncio` has not been initialized yet.
pub(crate) fn is_native_future(rt: &mut Rt, value: Value) -> bool {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let Some(class) = unsafe { VmThread::from_rt(rt) }.registered_type(&FUTURE_TYPE) else {
        return false;
    };
    mro::is_subtype(rt.type_of(value), class)
}

/// Whether `value` is an exact `_asyncio.Future` or exact `_asyncio.Task` (no Python
/// subclass overrides).
pub(crate) fn is_native_future_exact(rt: &mut Rt, value: Value) -> bool {
    native_exact(rt, value)
}

/// Whether `value` is an exact `_asyncio.Task`.
pub(crate) fn is_native_task_exact(rt: &mut Rt, value: Value) -> bool {
    is_exact(rt, value, &TASK_TYPE)
}

/// Whether `class` is the exact `_asyncio.Future` type.
pub(crate) fn is_native_future_class(rt: &mut Rt, class: Value) -> bool {
    let Some(ty) = Gc::<Type>::downcast(class) else {
        return false;
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(&FUTURE_TYPE)
        .is_some_and(|registered_ty| ty == registered_ty)
}

/// Whether `class` is the exact `_asyncio.Task` type.
pub(crate) fn is_native_task_class(rt: &mut Rt, class: Value) -> bool {
    let Some(ty) = Gc::<Type>::downcast(class) else {
        return false;
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(&TASK_TYPE)
        .is_some_and(|registered_ty| ty == registered_ty)
}

/// Allocates and initializes a native `_asyncio.Future(loop=event_loop)` directly.
pub(crate) fn new_native_future(rt: &mut Rt, event_loop: Value) -> PyResult<Value> {
    let class = registered(rt, &FUTURE_TYPE);
    let fut = instance::new(rt, class)?;
    future_init(rt, fut, event_loop)?;
    Ok(fut)
}

/// Allocates and initializes a native `_asyncio.Task(coro, loop=event_loop)` directly
/// (default `name=None`, `context=None`, `eager_start=False`).
pub(crate) fn new_native_task(rt: &mut Rt, coro: Value, event_loop: Value) -> PyResult<Value> {
    let class = registered(rt, &TASK_TYPE);
    let this = instance::new(rt, class)?;
    future_init(rt, this, event_loop)?;
    set_flag(rt, this, IS_TASK, true);
    if !is_coroutine(rt, coro)? {
        set_flag(rt, this, LOG_DESTROY_PENDING, false);
        refresh_finalizer(rt, this);
        let text = repr_text(rt, coro)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("a coroutine was expected, got {text}"),
        ));
    }
    let context = contextvars::copy_current(rt)?;
    put(rt, this, T_CONTEXT, context);
    put(rt, this, T_FUT_WAITER, Value::UNBOUND);
    set_flag(rt, this, MUST_CANCEL, false);
    set_flag(rt, this, LOG_DESTROY_PENDING, true);
    put(rt, this, T_NUM_CANCELS, small(0));
    put(rt, this, T_CORO, coro);
    let name_id = next_counter(rt, &NAME_COUNTER);
    put(rt, this, T_NAME, small(name_id));
    call_step_soon(rt, this, None)?;
    register_task(rt, this);
    Ok(this)
}

/// `fut.done()` for an exact native `_asyncio.Future` / `_asyncio.Task`.
pub(crate) fn native_future_done(rt: &Rt, fut: Value) -> bool {
    alive(rt, fut) && fut_state(rt, fut) != PENDING
}

/// `fut.cancelled()` for an exact native `_asyncio.Future` / `_asyncio.Task`.
pub(crate) fn native_future_cancelled(rt: &Rt, fut: Value) -> bool {
    alive(rt, fut) && fut_state(rt, fut) == CANCELLED
}

/// `fut.get_loop()` for an exact native `_asyncio.Future` / `_asyncio.Task`.
pub(crate) fn native_future_loop(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    future_get_loop(rt, fut)
}

/// `fut.exception()` for an exact native `_asyncio.Future` / `_asyncio.Task`.
pub(crate) fn native_future_exception(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    future_exception(rt, fut)
}

/// `fut.result()` for an exact native `_asyncio.Future` / `_asyncio.Task`.
pub(crate) fn native_future_result(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    future_result(rt, fut)
}

/// `fut._cancel_message` for an exact native `_asyncio.Future` / `_asyncio.Task`.
pub(crate) fn native_future_cancel_message(rt: &Rt, fut: Value) -> Value {
    or_none(rt, fut, F_CANCEL_MSG)
}

/// `fut._make_cancelled_error()` for an exact native `_asyncio.Future` / `_asyncio.Task`.
pub(crate) fn native_future_make_cancelled_error(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    create_cancelled_error(rt, fut)
}

/// `fut.add_done_callback(cb)` (capturing the current context) for an exact native Future/Task.
pub(crate) fn native_future_add_done_callback(
    rt: &mut Rt,
    fut: Value,
    callback: Value,
) -> PyResult<()> {
    let ctx = contextvars::copy_current(rt)?;
    add_done_callback(rt, fut, callback, ctx).map(drop)
}

/// `fut.set_result(result)` for an exact native `_asyncio.Future`.
pub(crate) fn native_future_set_result(rt: &mut Rt, fut: Value, result: Value) -> PyResult<()> {
    future_set_result(rt, fut, result).map(drop)
}

/// `fut._log_destroy_pending = False` for an exact native `_asyncio.Task`.
pub(crate) fn native_task_disable_log_destroy_pending(rt: &mut Rt, task: Value) {
    set_flag(rt, task, LOG_DESTROY_PENDING, false);
    refresh_finalizer(rt, task);
}

/// `future_add_to_awaited_by(fut, waiter)` for native futures/tasks.
pub(crate) fn native_awaited_by_add(rt: &mut Rt, fut: Value, waiter: Value) -> PyResult<()> {
    if is_native_future(rt, fut) && is_native_future(rt, waiter) {
        awaited_by_add(rt, fut, waiter)?;
    }
    Ok(())
}

/// `future_discard_from_awaited_by(fut, waiter)` for native futures/tasks.
pub(crate) fn native_awaited_by_discard(rt: &mut Rt, fut: Value, waiter: Value) -> PyResult<()> {
    if is_native_future(rt, fut) && is_native_future(rt, waiter) {
        awaited_by_discard(rt, fut, waiter)?;
    }
    Ok(())
}

/// `_asyncio._get_running_loop()` directly (`Value::NONE` if none).
pub(crate) fn native_get_running_loop(rt: &mut Rt) -> Value {
    running_loop(rt).unwrap_or(Value::NONE)
}

/// `_asyncio.get_running_loop()` directly.
pub(crate) fn native_require_running_loop(rt: &mut Rt) -> PyResult<Value> {
    require_running_loop(rt)
}

/// `_asyncio.get_event_loop()` directly.
pub(crate) fn native_get_event_loop(rt: &mut Rt) -> PyResult<Value> {
    event_loop(rt)
}

/// `_asyncio.current_task(loop)` directly (`event_loop` must not be `None`).
pub(crate) fn native_current_task(rt: &mut Rt, event_loop: Value) -> Value {
    if is_running_loop(rt, event_loop) {
        return running_task(rt).unwrap_or(Value::NONE);
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let task = unsafe { VmThread::from_rt(rt) }.thread_state_where(
        &ASYNCIO_RUNNING_LOOP,
        event_loop,
        &ASYNCIO_RUNNING_TASK,
    );
    task.filter(|task| !task.is_unbound()).unwrap_or(Value::NONE)
}

/// Whether `value` is the `_asyncio` module function at `index` in [`MODULE_FUNCTIONS`].
fn is_module_def(value: Value, index: usize, name: &str) -> bool {
    debug_assert_eq!(MODULE_FUNCTIONS[index].name, name);
    Gc::<descr::NativeFunction>::downcast(value)
        .is_some_and(|func| core::ptr::eq(func.def(), &MODULE_FUNCTIONS[index]))
}

pub(crate) fn is_current_task_fn(value: Value) -> bool {
    is_module_def(value, 0, "current_task")
}

pub(crate) fn is_get_event_loop_fn(value: Value) -> bool {
    is_module_def(value, 1, "get_event_loop")
}

pub(crate) fn is_get_running_loop_fn(value: Value) -> bool {
    is_module_def(value, 2, "get_running_loop")
}

pub(crate) fn is_get_running_loop_private_fn(value: Value) -> bool {
    is_module_def(value, 3, "_get_running_loop")
}

pub(crate) fn is_future_add_to_awaited_by_fn(value: Value) -> bool {
    is_module_def(value, 13, "future_add_to_awaited_by")
}

pub(crate) fn is_future_discard_from_awaited_by_fn(value: Value) -> bool {
    is_module_def(value, 14, "future_discard_from_awaited_by")
}
