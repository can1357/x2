//! `asyncio.runners`: the port of the pinned library's `asyncio/runners.py` (ADR 0217,
//! roadmap 3.19).
//!
//! `Runner` is a `#[native(py, open)]` class and `run` and `_cancel_all_tasks` are Rust.
//! `Runner.run` stays Python in `runners/members.py` (it defines the coroutine function
//! `_wrap_awaitable` for awaitables that are not coroutines), and so does the enumeration
//! `_State`.

use objects::{Exc, MethodDef, NativeFn, call as calls};
use vm::binding::protocol;
use vm::binding::Signature;
use vm::binding::{PyResult, Rt, This, Value, native};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::support::{
    self, ModuleFn, bind_name, bind_natives, call, call_method, finally, get, globals, import,
    import_sibling, kwnames, names, passed, set, small, str_tuple, take_holders, truthy,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort { name: "asyncio.runners", doc: None, imports: &[], natives: &[], exec };

/// The members file's `Runner` holder, while the Rust class is built.
static HOLDERS: StateKey = StateKey::new("asyncio.runners.holders");

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "contextvars",
    "enum",
    "functools",
    "inspect",
    "threading",
    "signal",
    "coroutines",
    "events",
    "exceptions",
    "tasks",
    "constants",
    "_State",
    "Runner",
    "run",
    "_cancel_all_tasks",
];

names! {
    STATE = "_state";
    DEBUG = "_debug";
    LOOP_FACTORY = "_loop_factory";
    LOOP = "_loop";
    CONTEXT = "_context";
    INTERRUPT_COUNT = "_interrupt_count";
    SET_EVENT_LOOP = "_set_event_loop";
    CREATED = "CREATED";
    INITIALIZED = "INITIALIZED";
    CLOSED = "CLOSED";
    LAZY_INIT = "_lazy_init";
    CLOSE = "close";
    RUN = "run";
    RUN_UNTIL_COMPLETE = "run_until_complete";
    SHUTDOWN_ASYNCGENS = "shutdown_asyncgens";
    SHUTDOWN_DEFAULT_EXECUTOR = "shutdown_default_executor";
    THREAD_JOIN_TIMEOUT = "THREAD_JOIN_TIMEOUT";
    SET_EVENT_LOOP_FN = "set_event_loop";
    NEW_EVENT_LOOP = "new_event_loop";
    SET_DEBUG = "set_debug";
    COPY_CONTEXT = "copy_context";
    DONE = "done";
    CANCEL = "cancel";
    CANCELLED = "cancelled";
    EXCEPTION = "exception";
    CALL_SOON_THREADSAFE = "call_soon_threadsafe";
    GET_RUNNING_LOOP = "_get_running_loop";
    DEBUG_KEYWORD = "debug";
    LOOP_FACTORY_KEYWORD = "loop_factory";
    ALL_TASKS = "all_tasks";
    GATHER = "gather";
    RETURN_EXCEPTIONS = "return_exceptions";
    CALL_EXCEPTION_HANDLER = "call_exception_handler";
    MESSAGE = "message";
    TASK = "task";
}

globals! { "asyncio.runners":
    STATE_CLASS = "_State";
    EVENTS = "events";
    CONTEXTVARS = "contextvars";
    CONSTANTS = "constants";
    TASKS = "tasks";
    RUNNER = "Runner";
    CANCEL_ALL_TASKS = "_cancel_all_tasks";
}

/// `_State.<name>`.
fn state(rt: &mut Rt, owner: Value, name: &'static vm::binding::Name) -> PyResult<Value> {
    let class = STATE_CLASS.get_for(rt, owner)?;
    get(rt, class, name)
}

/// `asyncio.runners.Runner`.
pub(crate) struct Runner;

#[native(py, open, module = "asyncio.runners", firstlineno = 21,
         fields = ["_context", "_debug", "_interrupt_count", "_loop", "_loop_factory", "_set_event_loop", "_state"],
         doc = "A context manager that controls event loop life cycle.\n\nThe context manager always creates a new event loop,\nallows to run async functions inside it,\nand properly finalizes the loop at the context manager exit.\n\nIf debug is True, the event loop will be run in debug mode.\nIf loop_factory is passed, it is used for new event loop creation.\n\nasyncio.run(main(), debug=True)\n\nis a shortcut for\n\nwith asyncio.Runner(debug=True) as runner:\n    runner.run(main())\n\nThe run() method can be called multiple times within the runner's\ncontext.\n\nThis can be useful for interactive console (e.g. IPython),\nunittest runners, console tools, -- everywhere when async code\nis called from existing sync framework and where the preferred single\nasyncio.run() call doesn't work.\n\n")]
impl Runner {
    #[native(signature = "(self, *, debug=None, loop_factory=None)")]
    fn __init__(this: This, rt: &mut Rt, debug: Option<Value>, loop_factory: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let created = state(rt, this, &CREATED)?;
        set(rt, this, &STATE, created)?;
        set(rt, this, &DEBUG, debug.unwrap_or(Value::NONE))?;
        set(rt, this, &LOOP_FACTORY, loop_factory.unwrap_or(Value::NONE))?;
        set(rt, this, &LOOP, Value::NONE)?;
        set(rt, this, &CONTEXT, Value::NONE)?;
        set(rt, this, &INTERRUPT_COUNT, small(0))?;
        set(rt, this, &SET_EVENT_LOOP, Value::FALSE)
    }

    fn __enter__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        Self::lazy_init_through(rt, this)?;
        Ok(this)
    }

    fn __exit__(this: This, rt: &mut Rt, exc_type: Value, exc_val: Value, exc_tb: Value) -> PyResult<()> {
        let _ = (exc_type, exc_val, exc_tb);
        let this = this.value();
        let found = protocol::method(rt, this, &CLOSE)?;
        if found.is(Self::PY_CLOSE) {
            return Self::close_runner(rt, this);
        }
        found.call(rt, &[], Value::NONE).map(drop)
    }

    #[native(doc = "Shutdown and close event loop.")]
    fn close(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::close_runner(rt, this.value())
    }

    #[native(doc = "Return embedded event loop.")]
    fn get_loop(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        Self::lazy_init_through(rt, this)?;
        get(rt, this, &LOOP)
    }

    #[native(attr)]
    fn run(rt: &mut Rt) -> PyResult<Value> {
        support::held(rt, &HOLDERS, "Runner", "run")
    }

    fn _lazy_init(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::lazy_init(rt, this.value())
    }

    fn _on_sigint(this: This, rt: &mut Rt, signum: Value, frame: Value, main_task: Value) -> PyResult<()> {
        let _ = (signum, frame);
        let this = this.value();
        let count = get(rt, this, &INTERRUPT_COUNT)?;
        let count = objects::number::inplace_op(rt, objects::number::BinOp::Add, count, small(1))?;
        set(rt, this, &INTERRUPT_COUNT, count)?;
        let count = get(rt, this, &INTERRUPT_COUNT)?;
        if objects::compare::compare_bool(rt, count, small(1), objects::compare::RichOp::Eq)? {
            let done = call_method(rt, main_task, &DONE, &[])?;
            if !truthy(rt, done)? {
                call_method(rt, main_task, &CANCEL, &[])?;
                // wakeup loop if it is blocked by select() with long timeout
                let event_loop = get(rt, this, &LOOP)?;
                let noop = objects::descr::new_native_function(rt, &NOOP, Value::NONE)?;
                call_method(rt, event_loop, &CALL_SOON_THREADSAFE, &[noop])?;
                return Ok(());
            }
        }
        Err(rt.raise(Exc::KeyboardInterrupt, objects::ErrArg::Empty))
    }
}

/// The `lambda: None` `_on_sigint` wakes the loop with.
static NOOP: MethodDef = MethodDef::method("<lambda>", NativeFn::NoArgs(noop));

fn noop(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

impl Runner {
    /// `self._lazy_init()`.
    fn lazy_init_through(rt: &mut Rt, this: Value) -> PyResult<()> {
        let found = protocol::method(rt, this, &LAZY_INIT)?;
        if found.is(Self::PY__LAZY_INIT) {
            return Self::lazy_init(rt, this);
        }
        found.call(rt, &[], Value::NONE).map(drop)
    }

    /// `Runner._lazy_init`.
    fn lazy_init(rt: &mut Rt, this: Value) -> PyResult<()> {
        let current = get(rt, this, &STATE)?;
        if current == state(rt, this, &CLOSED)? {
            return Err(rt.raise(Exc::RuntimeError, "Runner is closed"));
        }
        if current == state(rt, this, &INITIALIZED)? {
            return Ok(());
        }
        let factory = get(rt, this, &LOOP_FACTORY)?;
        if factory.is_none() {
            let events = EVENTS.get_for(rt, this)?;
            let made = protocol::call_method(rt, events, &NEW_EVENT_LOOP, &[], Value::NONE)?;
            set(rt, this, &LOOP, made)?;
            let installed = get(rt, this, &SET_EVENT_LOOP)?;
            if !truthy(rt, installed)? {
                // Call set_event_loop only once to avoid calling
                // attach_loop multiple times on child watchers
                let events = EVENTS.get_for(rt, this)?;
                let made = get(rt, this, &LOOP)?;
                protocol::call_method(rt, events, &SET_EVENT_LOOP_FN, &[made], Value::NONE)?;
                set(rt, this, &SET_EVENT_LOOP, Value::TRUE)?;
            }
        } else {
            let factory = get(rt, this, &LOOP_FACTORY)?;
            let made = call(rt, factory, &[])?;
            set(rt, this, &LOOP, made)?;
        }
        let debug = get(rt, this, &DEBUG)?;
        if !debug.is_none() {
            let event_loop = get(rt, this, &LOOP)?;
            let debug = get(rt, this, &DEBUG)?;
            call_method(rt, event_loop, &SET_DEBUG, &[debug])?;
        }
        let contextvars = CONTEXTVARS.get_for(rt, this)?;
        let context = protocol::call_method(rt, contextvars, &COPY_CONTEXT, &[], Value::NONE)?;
        set(rt, this, &CONTEXT, context)?;
        let initialized = state(rt, this, &INITIALIZED)?;
        set(rt, this, &STATE, initialized)
    }

    /// `Runner.close`.
    fn close_runner(rt: &mut Rt, this: Value) -> PyResult<()> {
        let current = get(rt, this, &STATE)?;
        if current != state(rt, this, &INITIALIZED)? {
            return Ok(());
        }
        let event_loop = get(rt, this, &LOOP)?;
        finally(
            rt,
            |rt| {
                let cancel_all = CANCEL_ALL_TASKS.get_for(rt, this)?;
                call(rt, cancel_all, &[event_loop])?;
                let closing = call_method(rt, event_loop, &SHUTDOWN_ASYNCGENS, &[])?;
                call_method(rt, event_loop, &RUN_UNTIL_COMPLETE, &[closing])?;
                let constants = CONSTANTS.get_for(rt, this)?;
                let timeout = get(rt, constants, &THREAD_JOIN_TIMEOUT)?;
                let shutdown = call_method(rt, event_loop, &SHUTDOWN_DEFAULT_EXECUTOR, &[timeout])?;
                call_method(rt, event_loop, &RUN_UNTIL_COMPLETE, &[shutdown]).map(drop)
            },
            |rt| {
                let installed = get(rt, this, &SET_EVENT_LOOP)?;
                if truthy(rt, installed)? {
                    let events = EVENTS.get_for(rt, this)?;
                    protocol::call_method(rt, events, &SET_EVENT_LOOP_FN, &[Value::NONE], Value::NONE)?;
                }
                call_method(rt, event_loop, &CLOSE, &[])?;
                set(rt, this, &LOOP, Value::NONE)?;
                let closed = state(rt, this, &CLOSED)?;
                set(rt, this, &STATE, closed)
            },
        )
    }
}

// ── module functions ─────────────────────────────────────────────────────────────────────

static RUN_FN: ModuleFn<3> = ModuleFn {
    signature: Signature { qualname: "run", receiver: false, params: &["main", "debug", "loop_factory"], positional_only: 0, positional: 1, defaults: 0b110, var_positional: false, var_keyword: false },
};
static CANCEL_ALL_TASKS_FN: ModuleFn<1> = ModuleFn {
    signature: Signature { qualname: "_cancel_all_tasks", receiver: false, params: &["loop"], positional_only: 0, positional: 1, defaults: 0, var_positional: false, var_keyword: false },
};

static RUN_FUNCTIONS: [MethodDef; 1] = [MethodDef::method("run", NativeFn::Keywords(run)).with_doc("run(main, *, debug=None, loop_factory=None)\n--\n\nExecute the coroutine and return the result.\n\nThis function runs the passed coroutine, taking care of\nmanaging the asyncio event loop, finalizing asynchronous\ngenerators and closing the default executor.\n\nThis function cannot be called when another asyncio event loop is\nrunning in the same thread.\n\nIf debug is True, the event loop will be run in debug mode.\nIf loop_factory is passed, it is used for new event loop creation.\n\nThis function always creates a new event loop and closes it at the end.\nIt should be used as a main entry point for asyncio programs, and should\nideally only be called once.\n\nThe executor is given a timeout duration of 5 minutes to shutdown.\nIf the executor hasn't finished within that duration, a warning is\nemitted and the executor is closed.\n\nExample:\n\n    async def main():\n        await asyncio.sleep(1)\n        print('hello')\n\n    asyncio.run(main())\n")];
static CANCEL_FUNCTIONS: [MethodDef; 1] = [MethodDef::method("_cancel_all_tasks", NativeFn::Keywords(cancel_all_tasks)).with_doc("_cancel_all_tasks(loop)\n--\n\n")];

fn run(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = RUN_FN.bind(rt, args, names)?;
    let [main, debug, loop_factory] = bound.params;
    let events = EVENTS.get_for(rt, module)?;
    let running = protocol::call_method(rt, events, &GET_RUNNING_LOOP, &[], Value::NONE)?;
    if !running.is_none() {
        // fail fast with short traceback
        return Err(rt.raise(Exc::RuntimeError, "asyncio.run() cannot be called from a running event loop"));
    }
    let class = RUNNER.get_for(rt, module)?;
    let names = kwnames(rt, &[&DEBUG_KEYWORD, &LOOP_FACTORY_KEYWORD])?;
    let runner = calls::call(rt, class, &[passed(debug).unwrap_or(Value::NONE), passed(loop_factory).unwrap_or(Value::NONE)], names)?;
    support::with_block(rt, runner, |rt| call_method(rt, runner, &RUN, &[main]))
        .map(|result| result.unwrap_or(Value::NONE))
}

fn cancel_all_tasks(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = CANCEL_ALL_TASKS_FN.bind(rt, args, names)?;
    let [event_loop] = bound.params;
    let tasks = TASKS.get_for(rt, module)?;
    let to_cancel = protocol::call_method(rt, tasks, &ALL_TASKS, &[event_loop], Value::NONE)?;
    if !truthy(rt, to_cancel)? {
        return Ok(Value::NONE);
    }
    let iterator = objects::container::iter(rt, to_cancel)?;
    while let Some(task) = objects::container::next(rt, iterator)? {
        call_method(rt, task, &CANCEL, &[])?;
    }
    let items = objects::typeops::sequence_tuple(rt, to_cancel)?;
    let tasks = TASKS.get_for(rt, module)?;
    let gather = get(rt, tasks, &GATHER)?;
    let names = kwnames(rt, &[&RETURN_EXCEPTIONS])?;
    let items_tuple = vm::binding::Gc::<objects::tuple::Tuple>::exact(items).expect("a tuple");
    let gathered = super::events::call_spread(rt, gather, &[], objects::tuple::as_slice(&items_tuple), &[Value::TRUE], names)?;
    call_method(rt, event_loop, &RUN_UNTIL_COMPLETE, &[gathered])?;
    let iterator = objects::container::iter(rt, to_cancel)?;
    while let Some(task) = objects::container::next(rt, iterator)? {
        let cancelled = call_method(rt, task, &CANCELLED, &[])?;
        if truthy(rt, cancelled)? {
            continue;
        }
        let exception = call_method(rt, task, &EXCEPTION, &[])?;
        if !exception.is_none() {
            let context = objects::dict::new(rt)?;
            let entries = vm::binding::Gc::<objects::dict::Dict>::exact(context).expect("a new dict");
            let message = objects::string::from_str(rt, "unhandled exception during asyncio.run() shutdown")?;
            let key = MESSAGE.get(rt)?;
            objects::dict::setitem(rt, entries, key, message)?;
            let exception = call_method(rt, task, &EXCEPTION, &[])?;
            let key = EXCEPTION.get(rt)?;
            objects::dict::setitem(rt, entries, key, exception)?;
            let key = TASK.get(rt)?;
            objects::dict::setitem(rt, entries, key, task)?;
            call_method(rt, event_loop, &CALL_EXCEPTION_HANDLER, &[context])?;
        }
    }
    Ok(Value::NONE)
}

// ── the module body ──────────────────────────────────────────────────────────────────────

/// Builds `asyncio.runners` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(&mut vm.rt, &["Runner", "run"])?;
    bind_name(vm, target, "__all__", all)?;
    for name in ["contextvars", "enum", "functools", "inspect", "threading", "signal"] {
        let imported = import(vm, name)?;
        bind_name(vm, target, name, imported)?;
    }
    for (name, dotted) in [
        ("coroutines", "asyncio.coroutines"),
        ("events", "asyncio.events"),
        ("exceptions", "asyncio.exceptions"),
        ("tasks", "asyncio.tasks"),
        ("constants", "asyncio.constants"),
    ] {
        import_sibling(vm, target, name, dotted)?;
    }
    members::instantiate(vm, target, &members::ASYNCIO__RUNNERS)?;
    take_holders(vm, target, &HOLDERS, &["Runner"])?;
    let class = Runner::PY.create(vm, target)?;
    vm.set_state(&HOLDERS, Value::UNBOUND);
    bind_name(vm, target, "Runner", class)?;
    bind_natives(vm, target, &RUN_FUNCTIONS)?;
    bind_natives(vm, target, &CANCEL_FUNCTIONS)
}
