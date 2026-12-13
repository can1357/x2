//! `asyncio.base_events`: the port of the pinned library's `asyncio/base_events.py` (ADR
//! 0217, roadmap 3.19).
//!
//! `BaseEventLoop` is a `#[native(py, open)]` class: its state is the upstream instance
//! attributes (`_ready` a `collections.deque` of handles, `_scheduled` a `heapq` list of
//! timer handles, `_closed`, `_stopping`, `_debug`, ...), and the loop core is Rust:
//! `call_soon`, `call_later`, `call_at`, `call_soon_threadsafe`, `_run_once`,
//! `run_forever`, `run_until_complete`, `stop`, `close`, the task and future factories, the
//! async-generator hooks, the exception-handler accessors and the debug switches. Every
//! `self.method()` of the source is a protocol call, so a subclass's override runs.
//! What stays Python, in `base_events/members.py` (the class takes them from the members'
//! `BaseEventLoop` holder): every coroutine method (`create_connection`, `create_server`,
//! `sock_sendfile`, `shutdown_asyncgens`, ...), `__del__` (its default captures
//! `warnings.warn`), `_do_shutdown` (runs in a thread), `default_exception_handler` and
//! `call_exception_handler` (logging with `exc_info`), `_getaddrinfo_debug`,
//! `_check_sendfile_params` and `_log_subprocess`; the module functions `_set_reuseport`,
//! `_ipaddr_info`, `_interleave_addrinfos`, `_set_nodelay` and `_check_ssl_socket`; and the
//! classes `_SendfileFallbackProtocol` and `Server`. `_format_handle`, `_format_pipe` and
//! `_run_until_complete_cb` are Rust.
//!
//! A handle created in debug mode records the stack from the innermost Python frame on, so
//! the natives here delete none of the `_source_traceback` entries upstream's own frames add.

use objects::compare::RichOp;
use objects::list::{self, List};
use objects::number::{self, BinOp};
use objects::{Exc, MethodDef, NativeFn, call as calls, compare, intern, tuple};
use vm::binding::protocol;
use vm::binding::Signature;
use vm::binding::{Gc, PyResult, Rt, This, Value, native};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::events::{Handle, TimerHandle, call_spread, exact_handle, module_attr};
use super::support::{
    self, ModuleFn, bind_name, bind_natives, call, call_method, finally, get, globals, handling,
    import, import_sibling, is_exception, isinstance, kwnames, lookup, names, not_implemented,
    read, set, small, str_tuple, take_holders, truthy,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.base_events",
    doc: Some(DOC),
    imports: &[],
    natives: &[],
    exec,
};

/// `asyncio.base_events.__doc__`.
const DOC: &str = "Base implementation of event loop.\n\nThe event loop can be broken up into a multiplexer (the part\nresponsible for notifying us of I/O events) and the event loop proper,\nwhich wraps a multiplexer with functionality for scheduling callbacks,\nimmediately or at a given time in the future.\n\nWhenever a public API takes a callback, subsequent positional\narguments will be passed to the callback if/when it is called.  This\navoids the proliferation of trivial lambdas implementing closures.\nKeyword arguments for the callback are not supported; this is a\nconscious design decision, leaving the door open for keyword arguments\nto modify the meaning of the API call itself.\n";

/// The members file's `BaseEventLoop` holder, while the Rust class is built.
static HOLDERS: StateKey = StateKey::new("asyncio.base_events.holders");

/// The function `name` of the members' holder `class`.
fn held(rt: &mut Rt, class: &'static str, name: &'static str) -> PyResult<Value> {
    support::held(rt, &HOLDERS, class, name)
}

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "collections",
    "contextvars",
    "concurrent",
    "errno",
    "heapq",
    "itertools",
    "math",
    "os",
    "socket",
    "stat",
    "subprocess",
    "sys",
    "threading",
    "time",
    "traceback",
    "warnings",
    "weakref",
    "ssl",
    "constants",
    "coroutines",
    "events",
    "exceptions",
    "futures",
    "protocols",
    "sslproto",
    "staggered",
    "tasks",
    "timeouts",
    "transports",
    "trsock",
    "logger",
    "__all__",
    "_MIN_SCHEDULED_TIMER_HANDLES",
    "_MIN_CANCELLED_TIMER_HANDLES_FRACTION",
    "_HAS_IPv6",
    "MAXIMUM_SELECT_TIMEOUT",
    "_format_handle",
    "_format_pipe",
    "_set_reuseport",
    "_ipaddr_info",
    "_interleave_addrinfos",
    "_run_until_complete_cb",
    "_set_nodelay",
    "_check_ssl_socket",
    "_SendfileFallbackProtocol",
    "Server",
    "BaseEventLoop",
];

names! {
    TIMER_CANCELLED_COUNT = "_timer_cancelled_count";
    CLOSED = "_closed";
    STOPPING = "_stopping";
    READY = "_ready";
    SCHEDULED = "_scheduled";
    DEFAULT_EXECUTOR = "_default_executor";
    INTERNAL_FDS = "_internal_fds";
    THREAD_ID = "_thread_id";
    CLOCK_RESOLUTION = "_clock_resolution";
    EXCEPTION_HANDLER = "_exception_handler";
    OLD_AGEN_HOOKS = "_old_agen_hooks";
    SLOW_CALLBACK_DURATION = "slow_callback_duration";
    CURRENT_HANDLE = "_current_handle";
    TASK_FACTORY = "_task_factory";
    ORIGIN_TRACKING_ENABLED = "_coroutine_origin_tracking_enabled";
    ORIGIN_TRACKING_SAVED_DEPTH = "_coroutine_origin_tracking_saved_depth";
    ASYNCGENS = "_asyncgens";
    ASYNCGENS_SHUTDOWN_CALLED = "_asyncgens_shutdown_called";
    EXECUTOR_SHUTDOWN_CALLED = "_executor_shutdown_called";
    DEBUG = "_debug";
    SELECTOR = "_selector";
    DEQUE = "deque";
    GET_CLOCK_INFO = "get_clock_info";
    RESOLUTION = "resolution";
    IS_DEBUG_MODE = "_is_debug_mode";
    SET_DEBUG = "set_debug";
    WEAK_SET = "WeakSet";
    CLASS = "__class__";
    DUNDER_NAME = "__name__";
    DUNDER_SELF = "__self__";
    FUTURE = "Future";
    TASK = "Task";
    LOOP_KEYWORD = "loop";
    CONTEXT_KEYWORD = "context";
    DISCARD = "discard";
    ADD = "add";
    ACLOSE = "aclose";
    CREATE_TASK = "create_task";
    CALL_SOON_THREADSAFE = "call_soon_threadsafe";
    SOURCE = "source";
    WARN = "warn";
    IS_RUNNING = "is_running";
    IS_CLOSED = "is_closed";
    GET_DEBUG = "get_debug";
    CHECK_CLOSED = "_check_closed";
    CHECK_RUNNING = "_check_running";
    CHECK_THREAD = "_check_thread";
    CHECK_CALLBACK = "_check_callback";
    CHECK_DEFAULT_EXECUTOR = "_check_default_executor";
    CALL_SOON_INNER = "_call_soon";
    CALL_AT = "call_at";
    TIME_METHOD = "time";
    MONOTONIC = "monotonic";
    GET_IDENT = "get_ident";
    GET_RUNNING_LOOP = "_get_running_loop";
    SET_RUNNING_LOOP = "_set_running_loop";
    GET_ASYNCGEN_HOOKS = "get_asyncgen_hooks";
    SET_ASYNCGEN_HOOKS = "set_asyncgen_hooks";
    FIRSTITER = "firstiter";
    FINALIZER = "finalizer";
    FIRSTITER_HOOK = "_asyncgen_firstiter_hook";
    FINALIZER_HOOK = "_asyncgen_finalizer_hook";
    SET_ORIGIN_TRACKING = "_set_coroutine_origin_tracking";
    GET_ORIGIN_DEPTH = "get_coroutine_origin_tracking_depth";
    SET_ORIGIN_DEPTH = "set_coroutine_origin_tracking_depth";
    DEBUG_STACK_DEPTH = "DEBUG_STACK_DEPTH";
    RUN_FOREVER = "run_forever";
    RUN_FOREVER_SETUP = "_run_forever_setup";
    RUN_FOREVER_CLEANUP = "_run_forever_cleanup";
    RUN_ONCE = "_run_once";
    ISFUTURE = "isfuture";
    ENSURE_FUTURE = "ensure_future";
    LOG_DESTROY_PENDING = "_log_destroy_pending";
    ADD_DONE_CALLBACK = "add_done_callback";
    REMOVE_DONE_CALLBACK = "remove_done_callback";
    DONE = "done";
    CANCELLED_METHOD = "cancelled";
    EXCEPTION_METHOD = "exception";
    RESULT = "result";
    STOP = "stop";
    GET_LOOP = "_get_loop";
    CLEAR = "clear";
    SHUTDOWN = "shutdown";
    WAIT = "wait";
    DEBUG_LOG = "debug";
    WARNING_LOG = "warning";
    ISCOROUTINE = "iscoroutine";
    ISCOROUTINEFUNCTION = "_iscoroutinefunction";
    CANCELLED_ATTR = "_cancelled";
    WHEN = "_when";
    SCHEDULED_ATTR = "_scheduled";
    RUN = "_run";
    SELECT = "select";
    PROCESS_EVENTS = "_process_events";
    HEAPPUSH = "heappush";
    HEAPPOP = "heappop";
    HEAPIFY = "heapify";
    ULP = "ulp";
    HANDLE_CLASS = "Handle";
    TIMER_HANDLE_CLASS = "TimerHandle";
    THREAD_SAFE_HANDLE = "_ThreadSafeHandle";
    WRITE_TO_SELF = "_write_to_self";
    ADD_CALLBACK = "_add_callback";
    FUTURES_ATTR = "futures";
    THREAD_POOL_EXECUTOR = "ThreadPoolExecutor";
    THREAD_NAME_PREFIX = "thread_name_prefix";
    SUBMIT = "submit";
    WRAP_FUTURE = "wrap_future";
    PIPE = "PIPE";
    STDOUT = "STDOUT";
}

/// `asyncio.events.Handle` and `TimerHandle`, read through the module `events` is when
/// unpatched.
static EVENTS_HANDLE: protocol::Global = protocol::Global::new("asyncio.events", "Handle");
static EVENTS_TIMER_HANDLE: protocol::Global = protocol::Global::new("asyncio.events", "TimerHandle");

globals! { "asyncio.base_events":
    COLLECTIONS = "collections";
    CONCURRENT = "concurrent";
    HEAPQ = "heapq";
    MATH = "math";
    SYS = "sys";
    THREADING = "threading";
    TIME = "time";
    WARNINGS = "warnings";
    WEAKREF = "weakref";
    CONSTANTS = "constants";
    COROUTINES = "coroutines";
    EVENTS = "events";
    FUTURES = "futures";
    TASKS = "tasks";
    SUBPROCESS = "subprocess";
    LOGGER = "logger";
    MIN_SCHEDULED = "_MIN_SCHEDULED_TIMER_HANDLES";
    MIN_CANCELLED_FRACTION = "_MIN_CANCELLED_TIMER_HANDLES_FRACTION";
    MAXIMUM_SELECT_TIMEOUT = "MAXIMUM_SELECT_TIMEOUT";
    FORMAT_HANDLE = "_format_handle";
    RUN_UNTIL_COMPLETE_CB = "_run_until_complete_cb";
}

// ── helpers ──────────────────────────────────────────────────────────────────────────────

/// A new `str` from Rust text.
fn text(rt: &mut Rt, value: &str) -> PyResult<Value> {
    objects::string::from_str(rt, value)
}

/// `str(value)` as Rust text.
fn to_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = objects::repr::to_str(rt, value)?;
    let shown = Gc::<objects::string::Str>::downcast(shown).expect("str() returns a str");
    Ok(format!("{}", *shown))
}

/// `repr(value)` as Rust text.
fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = objects::repr::repr(rt, value)?;
    let shown = Gc::<objects::string::Str>::downcast(shown).expect("repr() returns a str");
    Ok(format!("{}", *shown))
}

/// Whether `value` is an exact `collections.deque`, whose methods no subclass replaces.
fn exact_deque(rt: &mut Rt, value: Value) -> bool {
    support::vm_of(rt).is_registered_exact(value, &crate::stdlib::collections::DEQUE)
}

/// `ready.append(handle)`.
fn append_ready(rt: &mut Rt, ready: Value, handle: Value) -> PyResult<()> {
    if exact_deque(rt, ready) {
        return crate::stdlib::collections::deque_append(rt, ready, handle);
    }
    protocol::call_method(rt, ready, &APPEND, &[handle], Value::NONE).map(drop)
}

names! {
    APPEND = "append";
    POPLEFT = "popleft";
}

/// `len(ready)`.
fn ready_len(rt: &mut Rt, ready: Value) -> PyResult<usize> {
    if exact_deque(rt, ready) {
        return Ok(crate::stdlib::collections::deque_len(rt, ready));
    }
    objects::container::len(rt, ready)
}

/// `ready.popleft()`.
fn ready_popleft(rt: &mut Rt, ready: Value) -> PyResult<Value> {
    if exact_deque(rt, ready) {
        return crate::stdlib::collections::deque_popleft(rt, ready);
    }
    protocol::call_method(rt, ready, &POPLEFT, &[], Value::NONE)
}

/// `heapq.<name>(*args)` through the module's current `heapq`.
fn heap(rt: &mut Rt, owner: Value, name: &'static vm::binding::Name, args: &[Value]) -> PyResult<Value> {
    let heapq = HEAPQ.get_for(rt, owner)?;
    protocol::call_method(rt, heapq, name, args, Value::NONE)
}

/// `len(value)` as a Python int.
fn length(rt: &mut Rt, value: Value) -> PyResult<usize> {
    objects::container::len(rt, value)
}


// ── BaseEventLoop ────────────────────────────────────────────────────────────────────────

/// `asyncio.base_events.BaseEventLoop`.
pub(crate) struct BaseEventLoop;

#[native(py, open, module = "asyncio.base_events", firstlineno = 421, bases = ["asyncio.events.AbstractEventLoop"], fields = ["_asyncgens", "_asyncgens_shutdown_called", "_clock_resolution", "_closed", "_coroutine_origin_tracking_enabled", "_coroutine_origin_tracking_saved_depth", "_current_handle", "_debug", "_default_executor", "_exception_handler", "_executor_shutdown_called", "_internal_fds", "_old_agen_hooks", "_ready", "_scheduled", "_stopping", "_task_factory", "_thread_id", "_timer_cancelled_count", "slow_callback_duration"])]
impl BaseEventLoop {
    fn __init__(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        set(rt, this, &TIMER_CANCELLED_COUNT, small(0))?;
        set(rt, this, &CLOSED, Value::FALSE)?;
        set(rt, this, &STOPPING, Value::FALSE)?;
        let collections = COLLECTIONS.get_for(rt, this)?;
        let ready = protocol::call_method(rt, collections, &DEQUE, &[], Value::NONE)?;
        set(rt, this, &READY, ready)?;
        let scheduled = list::from_slice(rt, &[])?;
        set(rt, this, &SCHEDULED, scheduled)?;
        set(rt, this, &DEFAULT_EXECUTOR, Value::NONE)?;
        set(rt, this, &INTERNAL_FDS, small(0))?;
        // Identifier of the thread running the event loop, or None if the
        // event loop is not running
        set(rt, this, &THREAD_ID, Value::NONE)?;
        let time = TIME.get_for(rt, this)?;
        let monotonic = text(rt, "monotonic")?;
        let info = protocol::call_method(rt, time, &GET_CLOCK_INFO, &[monotonic], Value::NONE)?;
        let resolution = get(rt, info, &RESOLUTION)?;
        set(rt, this, &CLOCK_RESOLUTION, resolution)?;
        set(rt, this, &EXCEPTION_HANDLER, Value::NONE)?;
        let coroutines = COROUTINES.get_for(rt, this)?;
        let debug = protocol::call_method(rt, coroutines, &IS_DEBUG_MODE, &[], Value::NONE)?;
        let found = protocol::method(rt, this, &SET_DEBUG)?;
        if found.is(Self::PY_SET_DEBUG) {
            Self::set_debug_mode(rt, this, debug)?;
        } else {
            found.call(rt, &[debug], Value::NONE)?;
        }
        // The preserved state of async generator hooks.
        set(rt, this, &OLD_AGEN_HOOKS, Value::NONE)?;
        // In debug mode, if the execution of a callback or a step of a task
        // exceed this duration in seconds, the slow callback/task is logged.
        let duration = Value::from_f64(0.1);
        set(rt, this, &SLOW_CALLBACK_DURATION, duration)?;
        set(rt, this, &CURRENT_HANDLE, Value::NONE)?;
        set(rt, this, &TASK_FACTORY, Value::NONE)?;
        set(rt, this, &ORIGIN_TRACKING_ENABLED, Value::FALSE)?;
        set(rt, this, &ORIGIN_TRACKING_SAVED_DEPTH, Value::NONE)?;
        // A weak set of all asynchronous generators that are
        // being iterated by the loop.
        let weakref = WEAKREF.get_for(rt, this)?;
        let asyncgens = protocol::call_method(rt, weakref, &WEAK_SET, &[], Value::NONE)?;
        set(rt, this, &ASYNCGENS, asyncgens)?;
        // Set to True when `loop.shutdown_asyncgens` is called.
        set(rt, this, &ASYNCGENS_SHUTDOWN_CALLED, Value::FALSE)?;
        // Set to True when `loop.shutdown_default_executor` is called.
        set(rt, this, &EXECUTOR_SHUTDOWN_CALLED, Value::FALSE)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let class = get(rt, this, &CLASS)?;
        let name = get(rt, class, &DUNDER_NAME)?;
        let name = to_text(rt, name)?;
        let running = Self::running(rt, this)?;
        let running = to_text(rt, running)?;
        let closed = Self::closed(rt, this)?;
        let closed = to_text(rt, closed)?;
        let debug = Self::debug(rt, this)?;
        let debug = to_text(rt, debug)?;
        text(rt, &format!("<{name} running={running} closed={closed} debug={debug}>"))
    }

    #[native(doc = "Create a Future object attached to the loop.")]
    fn create_future(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let futures = FUTURES.get_for(rt, this)?;
        let class = get(rt, futures, &FUTURE)?;
        if crate::stdlib::asyncio::is_native_future_class(rt, class) {
            return crate::stdlib::asyncio::new_native_future(rt, this);
        }
        let names = kwnames(rt, &[&LOOP_KEYWORD])?;
        calls::call(rt, class, &[this], names)
    }

    #[native(signature = "(self, coro, **kwargs)", doc = "Schedule or begin executing a coroutine object.\n\nReturn a task object.\n")]
    fn create_task(this: This, rt: &mut Rt, coro: Value, kwargs: Value) -> PyResult<Value> {
        Self::new_task(rt, this.value(), coro, kwargs)
    }

    #[native(doc = "Set a task factory that will be used by loop.create_task().\n\nIf factory is None the default task factory will be set.\n\nIf factory is a callable, it should have a signature matching\n'(loop, coro, **kwargs)', where 'loop' will be a reference to the\nactive event loop, 'coro' will be a coroutine object, and **kwargs\nwill be arbitrary keyword arguments that should be passed on to\nTask.  The callable must return a Task.\n")]
    fn set_task_factory(this: This, rt: &mut Rt, factory: Value) -> PyResult<()> {
        if !factory.is_none() && !crate::functions::callable(rt, factory) {
            return Err(rt.raise(Exc::TypeError, "task factory must be a callable or None"));
        }
        set(rt, this.value(), &TASK_FACTORY, factory)
    }

    #[native(doc = "Return a task factory, or None if the default one is in use.")]
    fn get_task_factory(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &TASK_FACTORY)
    }

    #[native(signature = "(self, sock, protocol, waiter=None, *, extra=None, server=None)", doc = "Create socket transport.")]
    fn _make_socket_transport(_this: This, rt: &mut Rt, _sock: Value, _protocol: Value, _waiter: Option<Value>, _extra: Option<Value>, _server: Option<Value>) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, rawsock, protocol, sslcontext, waiter=None, *, server_side=False, server_hostname=None, extra=None, server=None, ssl_handshake_timeout=None, ssl_shutdown_timeout=None, call_connection_made=True, context=None)", doc = "Create SSL transport.")]
    fn _make_ssl_transport(_this: This, rt: &mut Rt, _rawsock: Value, _protocol: Value, _sslcontext: Value, _waiter: Option<Value>, _server_side: Option<Value>, _server_hostname: Option<Value>, _extra: Option<Value>, _server: Option<Value>, _ssl_handshake_timeout: Option<Value>, _ssl_shutdown_timeout: Option<Value>, _call_connection_made: Option<Value>, _context: Option<Value>) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, sock, protocol, address=None, waiter=None, extra=None)", doc = "Create datagram transport.")]
    fn _make_datagram_transport(_this: This, rt: &mut Rt, _sock: Value, _protocol: Value, _address: Option<Value>, _waiter: Option<Value>, _extra: Option<Value>) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, pipe, protocol, waiter=None, extra=None)", doc = "Create read pipe transport.")]
    fn _make_read_pipe_transport(_this: This, rt: &mut Rt, _pipe: Value, _protocol: Value, _waiter: Option<Value>, _extra: Option<Value>) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, pipe, protocol, waiter=None, extra=None)", doc = "Create write pipe transport.")]
    fn _make_write_pipe_transport(_this: This, rt: &mut Rt, _pipe: Value, _protocol: Value, _waiter: Option<Value>, _extra: Option<Value>) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(attr)]
    fn _make_subprocess_transport(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_make_subprocess_transport")
    }

    #[native(signature = "(self)", doc = "Write a byte to self-pipe, to wake up the event loop.\n\nThis may be called from a different thread.\n\nThe subclass is responsible for implementing the self-pipe.\n")]
    fn _write_to_self(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, event_list)", doc = "Process selector events.")]
    fn _process_events(_this: This, rt: &mut Rt, _event_list: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    fn _check_closed(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::check_closed(rt, this.value())
    }

    fn _check_default_executor(this: This, rt: &mut Rt) -> PyResult<()> {
        let called = get(rt, this.value(), &EXECUTOR_SHUTDOWN_CALLED)?;
        if truthy(rt, called)? {
            return Err(rt.raise(Exc::RuntimeError, "Executor shutdown has been called"));
        }
        Ok(())
    }

    fn _asyncgen_finalizer_hook(this: This, rt: &mut Rt, agen: Value) -> PyResult<()> {
        let this = this.value();
        let asyncgens = get(rt, this, &ASYNCGENS)?;
        call_method(rt, asyncgens, &DISCARD, &[agen])?;
        let closed = Self::closed(rt, this)?;
        if !truthy(rt, closed)? {
            let create_task = get(rt, this, &CREATE_TASK)?;
            let closing = call_method(rt, agen, &ACLOSE, &[])?;
            call_method(rt, this, &CALL_SOON_THREADSAFE, &[create_task, closing])?;
        }
        Ok(())
    }

    fn _asyncgen_firstiter_hook(this: This, rt: &mut Rt, agen: Value) -> PyResult<()> {
        let this = this.value();
        let called = get(rt, this, &ASYNCGENS_SHUTDOWN_CALLED)?;
        if truthy(rt, called)? {
            let shown = repr_text(rt, agen)?;
            let message = text(rt, &format!("asynchronous generator {shown} was scheduled after loop.shutdown_asyncgens() call"))?;
            let warnings = WARNINGS.get_for(rt, this)?;
            let category = rt.ty(objects::BuiltinType::ResourceWarning).value(rt);
            let names = kwnames(rt, &[&SOURCE])?;
            let warn = get(rt, warnings, &WARN)?;
            calls::call(rt, warn, &[message, category, this], names)?;
        }
        let asyncgens = get(rt, this, &ASYNCGENS)?;
        call_method(rt, asyncgens, &ADD, &[agen]).map(drop)
    }

    #[native(attr)]
    fn shutdown_asyncgens(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "shutdown_asyncgens")
    }

    #[native(attr)]
    fn shutdown_default_executor(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "shutdown_default_executor")
    }

    #[native(attr)]
    fn _do_shutdown(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_do_shutdown")
    }

    fn _check_running(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::check_running(rt, this.value())
    }

    #[native(doc = "Prepare the run loop to process events.\n\nThis method exists so that custom event loop subclasses (e.g., event loops\nthat integrate a GUI event loop with Python's event loop) have access to all the\nloop setup logic.\n")]
    fn _run_forever_setup(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::setup(rt, this.value())
    }

    #[native(doc = "Clean up after an event loop finishes the looping over events.\n\nThis method exists so that custom event loop subclasses (e.g., event loops\nthat integrate a GUI event loop with Python's event loop) have access to all the\nloop cleanup logic.\n")]
    fn _run_forever_cleanup(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::cleanup(rt, this.value())
    }

    #[native(doc = "Run until stop() is called.")]
    fn run_forever(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::forever(rt, this.value())
    }

    #[native(doc = "Run until the Future is done.\n\nIf the argument is a coroutine, it is wrapped in a Task.\n\nWARNING: It would be disastrous to call run_until_complete()\nwith the same coroutine twice -- it would wrap it in two\ndifferent Tasks and that can't be good.\n\nReturn the Future's result, or raise its exception.\n")]
    fn run_until_complete(this: This, rt: &mut Rt, future: Value) -> PyResult<Value> {
        Self::until_complete(rt, this.value(), future)
    }

    #[native(doc = "Stop running the event loop.\n\nEvery callback already scheduled will still run.  This simply\ninforms run_forever to stop looping after a complete iteration.\n")]
    fn stop(this: This, rt: &mut Rt) -> PyResult<()> {
        set(rt, this.value(), &STOPPING, Value::TRUE)
    }

    #[native(doc = "Close the event loop.\n\nThis clears the queues and shuts down the executor,\nbut does not wait for the executor to finish.\n\nThe event loop must not be running.\n")]
    fn close(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::close_loop(rt, this.value())
    }

    #[native(doc = "Returns True if the event loop was closed.")]
    fn is_closed(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &CLOSED)
    }

    #[native(attr)]
    fn __del__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "__del__")
    }

    #[native(doc = "Returns True if the event loop is running.")]
    fn is_running(this: This, rt: &mut Rt) -> PyResult<Value> {
        let thread = get(rt, this.value(), &THREAD_ID)?;
        Ok(Value::from_bool(!thread.is_none()))
    }

    #[native(doc = "Return the time according to the event loop's clock.\n\nThis is a float expressed in seconds since an epoch, but the\nepoch, precision, accuracy and drift are unspecified and may\ndiffer per event loop.\n")]
    fn time(this: This, rt: &mut Rt) -> PyResult<Value> {
        Self::monotonic(rt, this.value())
    }

    #[native(signature = "(self, delay, callback, *args, context=None)", doc = "Arrange for a callback to be called at a given time.\n\nReturn a Handle: an opaque object with a cancel() method that\ncan be used to cancel the call.\n\nThe delay can be an int or float, expressed in seconds.  It is\nalways relative to the current time.\n\nEach callback will be called exactly once.  If two callbacks\nare scheduled for exactly the same time, it is undefined which\nwill be called first.\n\nAny positional arguments after the callback will be passed to\nthe callback when it is called.\n")]
    fn call_later(this: This, rt: &mut Rt, delay: Value, callback: Value, context: Option<Value>, args: &[Value]) -> PyResult<Value> {
        let this = this.value();
        if delay.is_none() {
            return Err(rt.raise(Exc::TypeError, "delay must not be None"));
        }
        let now = Self::now(rt, this)?;
        let when = number::binary_op(rt, BinOp::Add, now, delay)?;
        let context = context.unwrap_or(Value::NONE);
        let found = protocol::method(rt, this, &CALL_AT)?;
        if found.is(Self::PY_CALL_AT) {
            let args = tuple::from_slice(rt, args)?;
            return Self::schedule_at(rt, this, when, callback, args, context);
        }
        let names = kwnames(rt, &[&CONTEXT_KEYWORD])?;
        let callable = found.callable();
        if found.receiver() == Value::NO_SELF {
            return call_spread(rt, callable, &[when, callback], args, &[context], names);
        }
        call_spread(rt, callable, &[found.receiver(), when, callback], args, &[context], names)
    }

    #[native(signature = "(self, when, callback, *args, context=None)", doc = "Like call_later(), but uses an absolute time.\n\nAbsolute time corresponds to the event loop's time() method.\n")]
    fn call_at(this: This, rt: &mut Rt, when: Value, callback: Value, context: Option<Value>, args: &[Value]) -> PyResult<Value> {
        let args = tuple::from_slice(rt, args)?;
        Self::schedule_at(rt, this.value(), when, callback, args, context.unwrap_or(Value::NONE))
    }

    #[native(signature = "(self, callback, *args, context=None)", doc = "Arrange for a callback to be called as soon as possible.\n\nThis operates as a FIFO queue: callbacks are called in the\norder in which they are registered.  Each callback will be\ncalled exactly once.\n\nAny positional arguments after the callback will be passed to\nthe callback when it is called.\n")]
    fn call_soon(this: This, rt: &mut Rt, callback: Value, context: Option<Value>, args: &[Value]) -> PyResult<Value> {
        let args = tuple::from_slice(rt, args)?;
        Self::soon(rt, this.value(), callback, args, context.unwrap_or(Value::NONE))
    }

    fn _check_callback(this: This, rt: &mut Rt, callback: Value, method: Value) -> PyResult<()> {
        Self::check_callback(rt, this.value(), callback, method)
    }

    fn _call_soon(this: This, rt: &mut Rt, callback: Value, args: Value, context: Value) -> PyResult<Value> {
        Self::queue_handle(rt, this.value(), callback, args, context)
    }

    #[native(doc = "Check that the current thread is the thread running the event loop.\n\nNon-thread-safe methods of this class make this assumption and will\nlikely behave incorrectly when the assumption is violated.\n\nShould only be called when (self._debug == True).  The caller is\nresponsible for checking this condition for performance reasons.\n")]
    fn _check_thread(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::check_thread(rt, this.value())
    }

    #[native(signature = "(self, callback, *args, context=None)", doc = "Like call_soon(), but thread-safe.")]
    fn call_soon_threadsafe(this: This, rt: &mut Rt, callback: Value, context: Option<Value>, args: &[Value]) -> PyResult<Value> {
        let this = this.value();
        Self::check_closed_through(rt, this)?;
        if Self::debug_flag(rt, this)? {
            let method = text(rt, "call_soon_threadsafe")?;
            Self::check_callback_through(rt, this, callback, method)?;
        }
        let args = tuple::from_slice(rt, args)?;
        let events = EVENTS.get_for(rt, this)?;
        let class = get(rt, events, &THREAD_SAFE_HANDLE)?;
        let handle = call(rt, class, &[callback, args, this, context.unwrap_or(Value::NONE)])?;
        let ready = get(rt, this, &READY)?;
        append_ready(rt, ready, handle)?;
        call_method(rt, this, &WRITE_TO_SELF, &[])?;
        Ok(handle)
    }

    #[native(signature = "(self, executor, func, *args)")]
    fn run_in_executor(this: This, rt: &mut Rt, executor: Value, func: Value, args: &[Value]) -> PyResult<Value> {
        let this = this.value();
        Self::check_closed_through(rt, this)?;
        if Self::debug_flag(rt, this)? {
            let method = text(rt, "run_in_executor")?;
            Self::check_callback_through(rt, this, func, method)?;
        }
        let mut executor = executor;
        if executor.is_none() {
            executor = get(rt, this, &DEFAULT_EXECUTOR)?;
            // Only check when the default executor is being used
            call_method(rt, this, &CHECK_DEFAULT_EXECUTOR, &[])?;
            if executor.is_none() {
                let concurrent = CONCURRENT.get_for(rt, this)?;
                let futures = get(rt, concurrent, &FUTURES_ATTR)?;
                let class = get(rt, futures, &THREAD_POOL_EXECUTOR)?;
                let prefix = text(rt, "asyncio")?;
                let names = kwnames(rt, &[&THREAD_NAME_PREFIX])?;
                executor = calls::call(rt, class, &[prefix], names)?;
                set(rt, this, &DEFAULT_EXECUTOR, executor)?;
            }
        }
        let submit = get(rt, executor, &SUBMIT)?;
        let submitted = call_spread(rt, submit, &[func], args, &[], Value::NONE)?;
        let futures = FUTURES.get_for(rt, this)?;
        let wrap = get(rt, futures, &WRAP_FUTURE)?;
        let names = kwnames(rt, &[&LOOP_KEYWORD])?;
        calls::call(rt, wrap, &[submitted, this], names)
    }

    fn set_default_executor(this: This, rt: &mut Rt, executor: Value) -> PyResult<()> {
        let this = this.value();
        let concurrent = CONCURRENT.get_for(rt, this)?;
        let futures = get(rt, concurrent, &FUTURES_ATTR)?;
        let class = get(rt, futures, &THREAD_POOL_EXECUTOR)?;
        if !isinstance(rt, executor, class)? {
            return Err(rt.raise(Exc::TypeError, "executor must be ThreadPoolExecutor instance"));
        }
        set(rt, this, &DEFAULT_EXECUTOR, executor)
    }

    #[native(attr)]
    fn _getaddrinfo_debug(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_getaddrinfo_debug")
    }

    #[native(attr)]
    fn getaddrinfo(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "getaddrinfo")
    }

    #[native(attr)]
    fn getnameinfo(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "getnameinfo")
    }

    #[native(attr)]
    fn sock_sendfile(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "sock_sendfile")
    }

    #[native(attr)]
    fn _sock_sendfile_native(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_sock_sendfile_native")
    }

    #[native(attr)]
    fn _sock_sendfile_fallback(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_sock_sendfile_fallback")
    }

    #[native(attr)]
    fn _check_sendfile_params(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_check_sendfile_params")
    }

    #[native(attr)]
    fn _connect_sock(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_connect_sock")
    }

    #[native(attr)]
    fn create_connection(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "create_connection")
    }

    #[native(attr)]
    fn _create_connection_transport(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_create_connection_transport")
    }

    #[native(attr)]
    fn sendfile(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "sendfile")
    }

    #[native(attr)]
    fn _sendfile_native(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_sendfile_native")
    }

    #[native(attr)]
    fn _sendfile_fallback(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_sendfile_fallback")
    }

    #[native(attr)]
    fn start_tls(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "start_tls")
    }

    #[native(attr)]
    fn create_datagram_endpoint(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "create_datagram_endpoint")
    }

    #[native(attr)]
    fn _ensure_resolved(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_ensure_resolved")
    }

    #[native(attr)]
    fn _create_server_getaddrinfo(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_create_server_getaddrinfo")
    }

    #[native(attr)]
    fn create_server(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "create_server")
    }

    #[native(attr)]
    fn connect_accepted_socket(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "connect_accepted_socket")
    }

    #[native(attr)]
    fn connect_read_pipe(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "connect_read_pipe")
    }

    #[native(attr)]
    fn connect_write_pipe(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "connect_write_pipe")
    }

    #[native(attr)]
    fn _log_subprocess(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "_log_subprocess")
    }

    #[native(attr)]
    fn subprocess_shell(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "subprocess_shell")
    }

    #[native(attr)]
    fn subprocess_exec(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "subprocess_exec")
    }

    #[native(doc = "Return an exception handler, or None if the default one is in use.\n")]
    fn get_exception_handler(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &EXCEPTION_HANDLER)
    }

    #[native(doc = "Set handler as the new event loop exception handler.\n\nIf handler is None, the default exception handler will\nbe set.\n\nIf handler is a callable object, it should have a\nsignature matching '(loop, context)', where 'loop'\nwill be a reference to the active event loop, 'context'\nwill be a dict object (see `call_exception_handler()`\ndocumentation for details about context).\n")]
    fn set_exception_handler(this: This, rt: &mut Rt, handler: Value) -> PyResult<()> {
        if !handler.is_none() && !crate::functions::callable(rt, handler) {
            let shown = repr_text(rt, handler)?;
            return Err(rt.raise(Exc::TypeError, format!("A callable object or None is expected, got {shown}")));
        }
        set(rt, this.value(), &EXCEPTION_HANDLER, handler)
    }

    #[native(attr)]
    fn default_exception_handler(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "default_exception_handler")
    }

    #[native(attr)]
    fn call_exception_handler(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseEventLoop", "call_exception_handler")
    }

    #[native(doc = "Add a Handle to _ready.")]
    fn _add_callback(this: This, rt: &mut Rt, handle: Value) -> PyResult<()> {
        Self::add_callback(rt, this.value(), handle)
    }

    #[native(doc = "Like _add_callback() but called from a signal handler.")]
    fn _add_callback_signalsafe(this: This, rt: &mut Rt, handle: Value) -> PyResult<()> {
        let this = this.value();
        let found = protocol::method(rt, this, &ADD_CALLBACK)?;
        if found.is(Self::PY__ADD_CALLBACK) {
            Self::add_callback(rt, this, handle)?;
        } else {
            found.call(rt, &[handle], Value::NONE)?;
        }
        call_method(rt, this, &WRITE_TO_SELF, &[]).map(drop)
    }

    #[native(doc = "Notification that a TimerHandle has been cancelled.")]
    fn _timer_handle_cancelled(this: This, rt: &mut Rt, handle: Value) -> PyResult<()> {
        Self::timer_handle_cancelled(rt, this.value(), handle)
    }

    #[native(doc = "Run one full iteration of the event loop.\n\nThis calls all currently ready callbacks, polls for I/O,\nschedules the resulting callbacks, and finally schedules\n'call_later' callbacks.\n")]
    fn _run_once(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::run_once(rt, this.value())
    }

    fn _set_coroutine_origin_tracking(this: This, rt: &mut Rt, enabled: Value) -> PyResult<()> {
        Self::origin_tracking(rt, this.value(), enabled)
    }

    fn get_debug(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &DEBUG)
    }

    fn set_debug(this: This, rt: &mut Rt, enabled: Value) -> PyResult<()> {
        Self::set_debug_mode(rt, this.value(), enabled)
    }
}

/// The loop type (and version) whose instances' `_check_closed`, `_call_soon` and
/// `get_debug` are `BaseEventLoop`'s, with the field of their `__dict__` (`-1`: none): what
/// [`stock_loop`] checks a loop against. Set by [`stock_loop`] when the probe finds them.
static STOCK_LOOP: StateKey = StateKey::new("asyncio.base_events.stock_loop");

/// Whether `this`'s `_check_closed`, `_call_soon` and `get_debug` are `BaseEventLoop`'s own,
/// unshadowed: `call_soon` then reads `_closed` and `_debug` and queues the handle without
/// those calls. Cached per loop type version ([`STOCK_LOOP`]).
fn stock_loop(rt: &mut Rt, this: Value) -> PyResult<bool> {
    let ty = rt.type_of(this);
    let version = ty.version.get();
    if version == 0 {
        return Ok(false);
    }
    let type_value = ty.value(rt);
    if let Some(cached) = Gc::<tuple::Tuple>::exact(support::vm_of(rt).state(&STOCK_LOOP))
        && tuple::item(cached, 0) == type_value
        && tuple::item(cached, 1) == small(i64::from(version))
    {
        let field = tuple::item(cached, 2).as_int();
        return Ok(u32::try_from(field).map_or(true, |field| objects::instance::field(rt, this, field).is_unbound()));
    }
    let mut shadow_field = None;
    for (name, def) in [
        (&CHECK_CLOSED, BaseEventLoop::PY__CHECK_CLOSED),
        (&CALL_SOON_INNER, BaseEventLoop::PY__CALL_SOON),
        (&GET_DEBUG, BaseEventLoop::PY_GET_DEBUG),
    ] {
        let key = name.get(rt)?;
        let objects::attrs::MethodPlan::Method { type_version, function, shadow } = objects::attrs::probe_method(rt, this, key)? else {
            return Ok(false);
        };
        let own = objects::descr::native_def(function).is_some_and(|found| core::ptr::eq(found, def));
        if type_version != version || !own {
            return Ok(false);
        }
        let field = match shadow {
            objects::attrs::ShadowCheck::None => -1,
            objects::attrs::ShadowCheck::NoDict { field } => i64::from(field),
            objects::attrs::ShadowCheck::NoDictAndUnset { .. } => return Ok(false),
        };
        if shadow_field.is_some_and(|seen| seen != field) {
            return Ok(false);
        }
        shadow_field = Some(field);
    }
    if rt.type_of(this).version.get() != version {
        return Ok(false);
    }
    let field = shadow_field.unwrap_or(-1);
    let entry = tuple::from_slice(rt, &[type_value, small(i64::from(version)), small(field)])?;
    support::vm_of(rt).set_state(&STOCK_LOOP, entry);
    Ok(u32::try_from(field).map_or(true, |field| objects::instance::field(rt, this, field).is_unbound()))
}

impl BaseEventLoop {
    /// `self._closed`.
    fn closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let found = protocol::method(rt, this, &IS_CLOSED)?;
        if found.is(Self::PY_IS_CLOSED) {
            return get(rt, this, &CLOSED);
        }
        found.call(rt, &[], Value::NONE)
    }

    /// `self.is_running()`.
    fn running(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let found = protocol::method(rt, this, &IS_RUNNING)?;
        if found.is(Self::PY_IS_RUNNING) {
            let thread = get(rt, this, &THREAD_ID)?;
            return Ok(Value::from_bool(!thread.is_none()));
        }
        found.call(rt, &[], Value::NONE)
    }

    /// `self.get_debug()`.
    fn debug(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let found = protocol::method(rt, this, &GET_DEBUG)?;
        if found.is(Self::PY_GET_DEBUG) {
            return get(rt, this, &DEBUG);
        }
        found.call(rt, &[], Value::NONE)
    }

    /// `if self._debug:`.
    fn debug_flag(rt: &mut Rt, this: Value) -> PyResult<bool> {
        let debug = get(rt, this, &DEBUG)?;
        truthy(rt, debug)
    }

    /// `BaseEventLoop._check_closed`.
    fn check_closed(rt: &mut Rt, this: Value) -> PyResult<()> {
        let closed = get(rt, this, &CLOSED)?;
        if truthy(rt, closed)? {
            return Err(rt.raise(Exc::RuntimeError, "Event loop is closed"));
        }
        Ok(())
    }

    /// `self._check_closed()`.
    pub(super) fn check_closed_through(rt: &mut Rt, this: Value) -> PyResult<()> {
        let found = protocol::method(rt, this, &CHECK_CLOSED)?;
        if found.is(Self::PY__CHECK_CLOSED) {
            return Self::check_closed(rt, this);
        }
        found.call(rt, &[], Value::NONE).map(drop)
    }

    /// `BaseEventLoop._check_running`.
    fn check_running(rt: &mut Rt, this: Value) -> PyResult<()> {
        let running = Self::running(rt, this)?;
        if truthy(rt, running)? {
            return Err(rt.raise(Exc::RuntimeError, "This event loop is already running"));
        }
        let events = EVENTS.get_for(rt, this)?;
        let current = protocol::call_method(rt, events, &GET_RUNNING_LOOP, &[], Value::NONE)?;
        if !current.is_none() {
            return Err(rt.raise(Exc::RuntimeError, "Cannot run the event loop while another loop is running"));
        }
        Ok(())
    }

    /// `BaseEventLoop._check_callback`.
    fn check_callback(rt: &mut Rt, this: Value, callback: Value, method: Value) -> PyResult<()> {
        let coroutines = COROUTINES.get_for(rt, this)?;
        let coroutine = protocol::call_method(rt, coroutines, &ISCOROUTINE, &[callback], Value::NONE)?;
        let coroutine = truthy(rt, coroutine)? || {
            let coroutines = COROUTINES.get_for(rt, this)?;
            let function = protocol::call_method(rt, coroutines, &ISCOROUTINEFUNCTION, &[callback], Value::NONE)?;
            truthy(rt, function)?
        };
        if coroutine {
            let method = to_text(rt, method)?;
            return Err(rt.raise(Exc::TypeError, format!("coroutines cannot be used with {method}()")));
        }
        if !crate::functions::callable(rt, callback) {
            let method = to_text(rt, method)?;
            let shown = repr_text(rt, callback)?;
            return Err(rt.raise(Exc::TypeError, format!("a callable object was expected by {method}(), got {shown}")));
        }
        Ok(())
    }

    /// `self._check_callback(callback, method)`.
    fn check_callback_through(rt: &mut Rt, this: Value, callback: Value, method: Value) -> PyResult<()> {
        let found = protocol::method(rt, this, &CHECK_CALLBACK)?;
        if found.is(Self::PY__CHECK_CALLBACK) {
            return Self::check_callback(rt, this, callback, method);
        }
        found.call(rt, &[callback, method], Value::NONE).map(drop)
    }

    /// `BaseEventLoop._check_thread`.
    fn check_thread(rt: &mut Rt, this: Value) -> PyResult<()> {
        let owner = get(rt, this, &THREAD_ID)?;
        if owner.is_none() {
            return Ok(());
        }
        let threading = THREADING.get_for(rt, this)?;
        let current = protocol::call_method(rt, threading, &GET_IDENT, &[], Value::NONE)?;
        let owner = get(rt, this, &THREAD_ID)?;
        if compare::compare_bool(rt, current, owner, RichOp::Ne)? {
            return Err(rt.raise(
                Exc::RuntimeError,
                "Non-thread-safe operation invoked on an event loop other than the current one",
            ));
        }
        Ok(())
    }

    /// `self._check_thread()`.
    fn check_thread_through(rt: &mut Rt, this: Value) -> PyResult<()> {
        let found = protocol::method(rt, this, &CHECK_THREAD)?;
        if found.is(Self::PY__CHECK_THREAD) {
            return Self::check_thread(rt, this);
        }
        found.call(rt, &[], Value::NONE).map(drop)
    }

    /// `BaseEventLoop.create_task`.
    pub(super) fn new_task(rt: &mut Rt, this: Value, coro: Value, kwargs: Value) -> PyResult<Value> {
        Self::check_closed_through(rt, this)?;
        let factory = get(rt, this, &TASK_FACTORY)?;
        if !factory.is_none() {
            return call_with_kwargs(rt, factory, &[this, coro], kwargs);
        }
        let tasks = TASKS.get_for(rt, this)?;
        let class = get(rt, tasks, &TASK)?;
        // tasks.Task(coro, loop=self, **kwargs)
        let given = Gc::<objects::dict::Dict>::downcast(kwargs).map_or(0, objects::dict::len);
        if given == 0 {
            if crate::stdlib::asyncio::is_native_task_class(rt, class) {
                return crate::stdlib::asyncio::new_native_task(rt, coro, this);
            }
            let names = kwnames(rt, &[&LOOP_KEYWORD])?;
            return calls::call(rt, class, &[coro, this], names);
        }
        let loop_key = LOOP_KEYWORD.get(rt)?;
        let kwargs = with_keyword(rt, kwargs, loop_key, this)?;
        call_with_kwargs(rt, class, &[coro], kwargs)
    }

    /// `BaseEventLoop.get_debug()` as a truth value, for `_asyncio` when `get_debug` is unoverridden.
    pub(crate) fn debug_value(rt: &mut Rt, this: Value) -> PyResult<bool> {
        let debug = get(rt, this, &DEBUG)?;
        truthy(rt, debug)
    }

    /// `BaseEventLoop.time`.
    fn monotonic(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let time = TIME.get_for(rt, this)?;
        protocol::call_method(rt, time, &MONOTONIC, &[], Value::NONE)
    }

    /// `self.time()`.
    fn now(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let found = protocol::method(rt, this, &TIME_METHOD)?;
        if found.is(Self::PY_TIME) {
            return Self::monotonic(rt, this);
        }
        found.call(rt, &[], Value::NONE)
    }

    /// `BaseEventLoop.call_at` with `args` as a tuple.
    fn schedule_at(rt: &mut Rt, this: Value, when: Value, callback: Value, args: Value, context: Value) -> PyResult<Value> {
        if when.is_none() {
            return Err(rt.raise(Exc::TypeError, "when cannot be None"));
        }
        Self::check_closed_through(rt, this)?;
        if Self::debug_flag(rt, this)? {
            Self::check_thread_through(rt, this)?;
            let method = text(rt, "call_at")?;
            Self::check_callback_through(rt, this, callback, method)?;
        }
        let events = EVENTS.get_for(rt, this)?;
        let class = module_attr(rt, events, &EVENTS_TIMER_HANDLE, &TIMER_HANDLE_CLASS)?;
        let timer = TimerHandle::make(rt, class, when, callback, args, this, context, None)?;
        let scheduled = get(rt, this, &SCHEDULED)?;
        heap(rt, this, &HEAPPUSH, &[scheduled, timer])?;
        set(rt, timer, &SCHEDULED_ATTR, Value::TRUE)?;
        Ok(timer)
    }

    /// `BaseEventLoop.call_soon` with `args` as a tuple.
    pub(crate) fn soon(rt: &mut Rt, this: Value, callback: Value, args: Value, context: Value) -> PyResult<Value> {
        if stock_loop(rt, this)? {
            // `_check_closed`, the debug test, `_call_soon` and its handle's `get_debug`.
            Self::check_closed(rt, this)?;
            let debug = get(rt, this, &DEBUG)?;
            let debug = truthy(rt, debug)?;
            if debug {
                Self::check_thread_through(rt, this)?;
                let method = text(rt, "call_soon")?;
                Self::check_callback_through(rt, this, callback, method)?;
            }
            let events = EVENTS.get_for(rt, this)?;
            let class = module_attr(rt, events, &EVENTS_HANDLE, &HANDLE_CLASS)?;
            let handle = Handle::make(rt, class, callback, args, this, context, Some(debug))?;
            let ready = get(rt, this, &READY)?;
            append_ready(rt, ready, handle)?;
            return Ok(handle);
        }
        Self::check_closed_through(rt, this)?;
        if Self::debug_flag(rt, this)? {
            Self::check_thread_through(rt, this)?;
            let method = text(rt, "call_soon")?;
            Self::check_callback_through(rt, this, callback, method)?;
        }
        let found = protocol::method(rt, this, &CALL_SOON_INNER)?;
        if found.is(Self::PY__CALL_SOON) {
            return Self::queue_handle(rt, this, callback, args, context);
        }
        found.call(rt, &[callback, args, context], Value::NONE)
    }

    /// `BaseEventLoop._call_soon`.
    fn queue_handle(rt: &mut Rt, this: Value, callback: Value, args: Value, context: Value) -> PyResult<Value> {
        let events = EVENTS.get_for(rt, this)?;
        let class = module_attr(rt, events, &EVENTS_HANDLE, &HANDLE_CLASS)?;
        let handle = Handle::make(rt, class, callback, args, this, context, None)?;
        let ready = get(rt, this, &READY)?;
        append_ready(rt, ready, handle)?;
        Ok(handle)
    }

    /// `BaseEventLoop._add_callback`.
    pub(super) fn add_callback(rt: &mut Rt, this: Value, handle: Value) -> PyResult<()> {
        let cancelled = get(rt, handle, &CANCELLED_ATTR)?;
        if !truthy(rt, cancelled)? {
            let ready = get(rt, this, &READY)?;
            append_ready(rt, ready, handle)?;
        }
        Ok(())
    }

    /// `BaseEventLoop._timer_handle_cancelled`.
    pub(super) fn timer_handle_cancelled(rt: &mut Rt, this: Value, handle: Value) -> PyResult<()> {
        let scheduled = get(rt, handle, &SCHEDULED_ATTR)?;
        if truthy(rt, scheduled)? {
            let count = get(rt, this, &TIMER_CANCELLED_COUNT)?;
            let count = number::inplace_op(rt, BinOp::Add, count, small(1))?;
            set(rt, this, &TIMER_CANCELLED_COUNT, count)?;
        }
        Ok(())
    }

    /// `BaseEventLoop.set_debug`.
    fn set_debug_mode(rt: &mut Rt, this: Value, enabled: Value) -> PyResult<()> {
        set(rt, this, &DEBUG, enabled)?;
        let running = Self::running(rt, this)?;
        if truthy(rt, running)? {
            let tracking = get(rt, this, &SET_ORIGIN_TRACKING)?;
            call_method(rt, this, &CALL_SOON_THREADSAFE, &[tracking, enabled])?;
        }
        Ok(())
    }

    /// `BaseEventLoop._set_coroutine_origin_tracking`.
    fn origin_tracking(rt: &mut Rt, this: Value, enabled: Value) -> PyResult<()> {
        let current = get(rt, this, &ORIGIN_TRACKING_ENABLED)?;
        if truthy(rt, enabled)? == truthy(rt, current)? {
            return Ok(());
        }
        let sys = SYS.get_for(rt, this)?;
        if truthy(rt, enabled)? {
            let depth = protocol::call_method(rt, sys, &GET_ORIGIN_DEPTH, &[], Value::NONE)?;
            set(rt, this, &ORIGIN_TRACKING_SAVED_DEPTH, depth)?;
            let constants = CONSTANTS.get_for(rt, this)?;
            let depth = get(rt, constants, &DEBUG_STACK_DEPTH)?;
            let sys = SYS.get_for(rt, this)?;
            protocol::call_method(rt, sys, &SET_ORIGIN_DEPTH, &[depth], Value::NONE)?;
        } else {
            let depth = get(rt, this, &ORIGIN_TRACKING_SAVED_DEPTH)?;
            protocol::call_method(rt, sys, &SET_ORIGIN_DEPTH, &[depth], Value::NONE)?;
        }
        set(rt, this, &ORIGIN_TRACKING_ENABLED, enabled)
    }

    /// `self._set_coroutine_origin_tracking(enabled)`.
    fn origin_tracking_through(rt: &mut Rt, this: Value, enabled: Value) -> PyResult<()> {
        let found = protocol::method(rt, this, &SET_ORIGIN_TRACKING)?;
        if found.is(Self::PY__SET_COROUTINE_ORIGIN_TRACKING) {
            return Self::origin_tracking(rt, this, enabled);
        }
        found.call(rt, &[enabled], Value::NONE).map(drop)
    }

    /// `BaseEventLoop._run_forever_setup`.
    fn setup(rt: &mut Rt, this: Value) -> PyResult<()> {
        Self::check_closed_through(rt, this)?;
        let found = protocol::method(rt, this, &CHECK_RUNNING)?;
        if found.is(Self::PY__CHECK_RUNNING) {
            Self::check_running(rt, this)?;
        } else {
            found.call(rt, &[], Value::NONE)?;
        }
        let debug = get(rt, this, &DEBUG)?;
        Self::origin_tracking_through(rt, this, debug)?;
        let sys = SYS.get_for(rt, this)?;
        let hooks = protocol::call_method(rt, sys, &GET_ASYNCGEN_HOOKS, &[], Value::NONE)?;
        set(rt, this, &OLD_AGEN_HOOKS, hooks)?;
        let threading = THREADING.get_for(rt, this)?;
        let ident = protocol::call_method(rt, threading, &GET_IDENT, &[], Value::NONE)?;
        set(rt, this, &THREAD_ID, ident)?;
        let firstiter = get(rt, this, &FIRSTITER_HOOK)?;
        let finalizer = get(rt, this, &FINALIZER_HOOK)?;
        let names = kwnames(rt, &[&FIRSTITER, &FINALIZER])?;
        let sys = SYS.get_for(rt, this)?;
        let set_hooks = get(rt, sys, &SET_ASYNCGEN_HOOKS)?;
        calls::call(rt, set_hooks, &[firstiter, finalizer], names)?;
        let events = EVENTS.get_for(rt, this)?;
        protocol::call_method(rt, events, &SET_RUNNING_LOOP, &[this], Value::NONE).map(drop)
    }

    /// `BaseEventLoop._run_forever_cleanup`.
    fn cleanup(rt: &mut Rt, this: Value) -> PyResult<()> {
        set(rt, this, &STOPPING, Value::FALSE)?;
        set(rt, this, &THREAD_ID, Value::NONE)?;
        let events = EVENTS.get_for(rt, this)?;
        protocol::call_method(rt, events, &SET_RUNNING_LOOP, &[Value::NONE], Value::NONE)?;
        Self::origin_tracking_through(rt, this, Value::FALSE)?;
        // Restore any pre-existing async generator hooks.
        let hooks = get(rt, this, &OLD_AGEN_HOOKS)?;
        if !hooks.is_none() {
            let sys = SYS.get_for(rt, this)?;
            let set_hooks = get(rt, sys, &SET_ASYNCGEN_HOOKS)?;
            let items = objects::typeops::sequence_tuple(rt, hooks)?;
            let items = Gc::<tuple::Tuple>::exact(items).expect("a tuple");
            let len = tuple::len(items);
            abi::rooted(rt, len, |rt, held| {
                for index in 0..len {
                    held.set(index, tuple::item(items, index));
                }
                calls::call(rt, set_hooks, held, Value::NONE)
            })?;
            set(rt, this, &OLD_AGEN_HOOKS, Value::NONE)?;
        }
        Ok(())
    }

    /// `BaseEventLoop.run_forever`.
    fn forever(rt: &mut Rt, this: Value) -> PyResult<()> {
        let found = protocol::method(rt, this, &RUN_FOREVER_SETUP)?;
        if found.is(Self::PY__RUN_FOREVER_SETUP) {
            Self::setup(rt, this)?;
        } else {
            found.call(rt, &[], Value::NONE)?;
        }
        finally(
            rt,
            |rt| loop {
                let found = protocol::method(rt, this, &RUN_ONCE)?;
                if found.is(Self::PY__RUN_ONCE) {
                    Self::run_once(rt, this)?;
                } else {
                    found.call(rt, &[], Value::NONE)?;
                }
                let stopping = get(rt, this, &STOPPING)?;
                if truthy(rt, stopping)? {
                    return Ok(());
                }
            },
            |rt| {
                let found = protocol::method(rt, this, &RUN_FOREVER_CLEANUP)?;
                if found.is(Self::PY__RUN_FOREVER_CLEANUP) {
                    return Self::cleanup(rt, this);
                }
                found.call(rt, &[], Value::NONE).map(drop)
            },
        )
    }

    /// `BaseEventLoop.run_until_complete`.
    fn until_complete(rt: &mut Rt, this: Value, future: Value) -> PyResult<Value> {
        Self::check_closed_through(rt, this)?;
        let found = protocol::method(rt, this, &CHECK_RUNNING)?;
        if found.is(Self::PY__CHECK_RUNNING) {
            Self::check_running(rt, this)?;
        } else {
            found.call(rt, &[], Value::NONE)?;
        }
        let futures = FUTURES.get_for(rt, this)?;
        let is_future = protocol::call_method(rt, futures, &ISFUTURE, &[future], Value::NONE)?;
        let new_task = !truthy(rt, is_future)?;
        let tasks = TASKS.get_for(rt, this)?;
        let ensure = get(rt, tasks, &ENSURE_FUTURE)?;
        let names = kwnames(rt, &[&LOOP_KEYWORD])?;
        let future = calls::call(rt, ensure, &[future, this], names)?;
        if new_task {
            // An exception is raised if the future didn't complete, so there
            // is no need to log the "destroy pending task" message
            set(rt, future, &LOG_DESTROY_PENDING, Value::FALSE)?;
        }
        let callback = RUN_UNTIL_COMPLETE_CB.get_for(rt, this)?;
        call_method(rt, future, &ADD_DONE_CALLBACK, &[callback])?;
        let ran = finally(
            rt,
            |rt| {
                let outcome = protocol::method(rt, this, &RUN_FOREVER).and_then(|found| {
                    if found.is(Self::PY_RUN_FOREVER) {
                        Self::forever(rt, this)
                    } else {
                        found.call(rt, &[], Value::NONE).map(drop)
                    }
                });
                if outcome.is_ok() {
                    return Ok(());
                }
                let exc = rt.take_exception();
                let consumed = abi::rooted(rt, 1, |rt, held| {
                    held.set(0, exc);
                    let consumed = handling(rt, exc, |rt| -> PyResult<()> {
                        if new_task {
                            let done = call_method(rt, future, &DONE, &[])?;
                            if truthy(rt, done)? {
                                let cancelled = call_method(rt, future, &CANCELLED_METHOD, &[])?;
                                if !truthy(rt, cancelled)? {
                                    // The coroutine raised a BaseException. Consume the exception
                                    // to not log a warning, the caller doesn't have access to the
                                    // local task.
                                    call_method(rt, future, &EXCEPTION_METHOD, &[])?;
                                }
                            }
                        }
                        Ok(())
                    });
                    (consumed, held[0])
                });
                match consumed {
                    (Ok(()), exc) => Err(rt.raise_value(exc)),
                    (Err(_), exc) => Err(support::chain(rt, exc)),
                }
            },
            |rt| {
                let callback = RUN_UNTIL_COMPLETE_CB.get_for(rt, this)?;
                call_method(rt, future, &REMOVE_DONE_CALLBACK, &[callback]).map(drop)
            },
        );
        ran?;
        let done = call_method(rt, future, &DONE, &[])?;
        if !truthy(rt, done)? {
            return Err(rt.raise(Exc::RuntimeError, "Event loop stopped before Future completed."));
        }
        call_method(rt, future, &RESULT, &[])
    }

    /// `BaseEventLoop.close`.
    fn close_loop(rt: &mut Rt, this: Value) -> PyResult<()> {
        let running = Self::running(rt, this)?;
        if truthy(rt, running)? {
            return Err(rt.raise(Exc::RuntimeError, "Cannot close a running event loop"));
        }
        let closed = get(rt, this, &CLOSED)?;
        if truthy(rt, closed)? {
            return Ok(());
        }
        if Self::debug_flag(rt, this)? {
            let logger = LOGGER.get_for(rt, this)?;
            let format = text(rt, "Close %r")?;
            protocol::call_method(rt, logger, &DEBUG_LOG, &[format, this], Value::NONE)?;
        }
        set(rt, this, &CLOSED, Value::TRUE)?;
        let ready = get(rt, this, &READY)?;
        if exact_deque(rt, ready) {
            crate::stdlib::collections::deque_clear(rt, ready)?;
        } else {
            protocol::call_method(rt, ready, &CLEAR, &[], Value::NONE)?;
        }
        let scheduled = get(rt, this, &SCHEDULED)?;
        protocol::call_method(rt, scheduled, &CLEAR, &[], Value::NONE)?;
        set(rt, this, &EXECUTOR_SHUTDOWN_CALLED, Value::TRUE)?;
        let executor = get(rt, this, &DEFAULT_EXECUTOR)?;
        if !executor.is_none() {
            set(rt, this, &DEFAULT_EXECUTOR, Value::NONE)?;
            let names = kwnames(rt, &[&WAIT])?;
            let shutdown = get(rt, executor, &SHUTDOWN)?;
            calls::call(rt, shutdown, &[Value::FALSE], names)?;
        }
        Ok(())
    }

    /// `BaseEventLoop._run_once`.
    pub(super) fn run_once(rt: &mut Rt, this: Value) -> PyResult<()> {
        let scheduled = get(rt, this, &SCHEDULED)?;
        let sched_count = length(rt, scheduled)?;
        let minimum = MIN_SCHEDULED.get_for(rt, this)?;
        let count = objects::int::from_i64(rt, i64::try_from(sched_count).unwrap_or(i64::MAX))?;
        let mut purge = compare::compare_bool(rt, count, minimum, RichOp::Gt)?;
        if purge {
            let cancelled = get(rt, this, &TIMER_CANCELLED_COUNT)?;
            let fraction = number::binary_op(rt, BinOp::TrueDiv, cancelled, count)?;
            let limit = MIN_CANCELLED_FRACTION.get_for(rt, this)?;
            purge = compare::compare_bool(rt, fraction, limit, RichOp::Gt)?;
        }
        if purge {
            // Remove delayed calls that were cancelled if their number
            // is too high
            let kept = list::from_slice(rt, &[])?;
            let kept_list = Gc::<List>::exact(kept).expect("a new list");
            let scheduled = get(rt, this, &SCHEDULED)?;
            let iterator = objects::container::iter(rt, scheduled)?;
            while let Some(handle) = objects::container::next(rt, iterator)? {
                let cancelled = get(rt, handle, &CANCELLED_ATTR)?;
                if truthy(rt, cancelled)? {
                    set(rt, handle, &SCHEDULED_ATTR, Value::FALSE)?;
                } else {
                    list::append(rt, kept_list, handle)?;
                }
            }
            heap(rt, this, &HEAPIFY, &[kept])?;
            set(rt, this, &SCHEDULED, kept)?;
            set(rt, this, &TIMER_CANCELLED_COUNT, small(0))?;
        } else {
            // Remove delayed calls that were cancelled from head of queue.
            loop {
                let scheduled = get(rt, this, &SCHEDULED)?;
                if !truthy(rt, scheduled)? {
                    break;
                }
                let head = objects::container::getitem(rt, scheduled, small(0))?;
                let cancelled = get(rt, head, &CANCELLED_ATTR)?;
                if !truthy(rt, cancelled)? {
                    break;
                }
                let count = get(rt, this, &TIMER_CANCELLED_COUNT)?;
                let count = number::inplace_op(rt, BinOp::Sub, count, small(1))?;
                set(rt, this, &TIMER_CANCELLED_COUNT, count)?;
                let scheduled = get(rt, this, &SCHEDULED)?;
                let handle = heap(rt, this, &HEAPPOP, &[scheduled])?;
                set(rt, handle, &SCHEDULED_ATTR, Value::FALSE)?;
            }
        }

        let mut timeout = Value::NONE;
        let ready = get(rt, this, &READY)?;
        let pending = ready_len(rt, ready)? != 0;
        let stopping = get(rt, this, &STOPPING)?;
        if pending || truthy(rt, stopping)? {
            timeout = small(0);
        } else {
            let scheduled = get(rt, this, &SCHEDULED)?;
            if truthy(rt, scheduled)? {
                // Compute the desired timeout.
                let head = objects::container::getitem(rt, scheduled, small(0))?;
                let when = get(rt, head, &WHEN)?;
                let now = Self::now(rt, this)?;
                timeout = number::binary_op(rt, BinOp::Sub, when, now)?;
                let maximum = MAXIMUM_SELECT_TIMEOUT.get_for(rt, this)?;
                if compare::compare_bool(rt, timeout, maximum, RichOp::Gt)? {
                    timeout = maximum;
                } else if compare::compare_bool(rt, timeout, small(0), RichOp::Lt)? {
                    timeout = small(0);
                }
            }
        }

        let selector = get(rt, this, &SELECTOR)?;
        let event_list = protocol::call_method(rt, selector, &SELECT, &[timeout], Value::NONE)?;
        call_method(rt, this, &PROCESS_EVENTS, &[event_list])?;

        // Handle 'later' callbacks that are ready.
        let now = Self::now(rt, this)?;
        // Ensure that `end_time` is strictly increasing
        // when the clock resolution is too small.
        let resolution = get(rt, this, &CLOCK_RESOLUTION)?;
        let end_time = if now.is_float() && resolution.is_float() {
            let current = now.as_f64();
            Value::from_f64(current + resolution.as_f64().max(ulp(current)))
        } else {
            let math = MATH.get_for(rt, this)?;
            let step = protocol::call_method(rt, math, &ULP, &[now], Value::NONE)?;
            let larger = if compare::compare_bool(rt, step, resolution, RichOp::Gt)? { step } else { resolution };
            number::binary_op(rt, BinOp::Add, now, larger)?
        };
        loop {
            let scheduled = get(rt, this, &SCHEDULED)?;
            if !truthy(rt, scheduled)? {
                break;
            }
            let handle = objects::container::getitem(rt, scheduled, small(0))?;
            let when = get(rt, handle, &WHEN)?;
            if compare::compare_bool(rt, when, end_time, RichOp::Ge)? {
                break;
            }
            let scheduled = get(rt, this, &SCHEDULED)?;
            let handle = heap(rt, this, &HEAPPOP, &[scheduled])?;
            set(rt, handle, &SCHEDULED_ATTR, Value::FALSE)?;
            let ready = get(rt, this, &READY)?;
            append_ready(rt, ready, handle)?;
        }

        // This is the only place where callbacks are actually *called*.
        // All other places just add them to ready.
        // Note: We run all currently scheduled callbacks, but not any
        // callbacks scheduled by callbacks run this time around --
        // they will be run the next time (after another I/O poll).
        // Use an idiom that is thread-safe without using locks.
        let ready = get(rt, this, &READY)?;
        let ntodo = ready_len(rt, ready)?;
        for _ in 0..ntodo {
            let ready = get(rt, this, &READY)?;
            let handle = ready_popleft(rt, ready)?;
            let exact = exact_handle(rt, handle);
            let cancelled = match exact.map(|fields| objects::instance::field(rt, handle, fields[4])) {
                Some(cancelled) if !cancelled.is_unbound() => cancelled,
                _ => get(rt, handle, &CANCELLED_ATTR)?,
            };
            if truthy(rt, cancelled)? {
                continue;
            }
            if Self::debug_flag(rt, this)? {
                Self::run_timed(rt, this, handle)?;
            } else if exact.is_some() {
                Handle::run(rt, handle)?;
            } else {
                run_handle(rt, handle)?;
            }
        }
        Ok(())
    }

    /// The debug-mode run of `handle` in `_run_once`: the slow-callback warning.
    fn run_timed(rt: &mut Rt, this: Value, handle: Value) -> PyResult<()> {
        finally(
            rt,
            |rt| {
                set(rt, this, &CURRENT_HANDLE, handle)?;
                let t0 = Self::now(rt, this)?;
                run_handle(rt, handle)?;
                let t1 = Self::now(rt, this)?;
                let dt = number::binary_op(rt, BinOp::Sub, t1, t0)?;
                let slow = get(rt, this, &SLOW_CALLBACK_DURATION)?;
                if compare::compare_bool(rt, dt, slow, RichOp::Ge)? {
                    let format_handle = FORMAT_HANDLE.get_for(rt, this)?;
                    let shown = call(rt, format_handle, &[handle])?;
                    let logger = LOGGER.get_for(rt, this)?;
                    let message = text(rt, "Executing %s took %.3f seconds")?;
                    protocol::call_method(rt, logger, &WARNING_LOG, &[message, shown, dt], Value::NONE)?;
                }
                Ok(())
            },
            |rt| set(rt, this, &CURRENT_HANDLE, Value::NONE),
        )
    }
}

/// `handle._run()`; `Handle`'s own runs without a call.
fn run_handle(rt: &mut Rt, handle: Value) -> PyResult<()> {
    let found = protocol::method(rt, handle, &RUN)?;
    if found.is(Handle::PY__RUN) {
        return Handle::run(rt, handle);
    }
    found.call(rt, &[], Value::NONE).map(drop)
}

/// `math.ulp(x)` of a finite or infinite float.
fn ulp(x: f64) -> f64 {
    if x.is_nan() || x.is_infinite() {
        return if x.is_nan() { x } else { f64::INFINITY };
    }
    let x = x.abs();
    if x == f64::MAX {
        return x - f64::from_bits(x.to_bits() - 1);
    }
    f64::from_bits(x.to_bits() + 1) - x
}

/// `kwargs` (a dict, or `None` for none) with `key=value` added in front of its entries, as
/// `f(coro, loop=self, **kwargs)` passes them; a `TypeError` when `kwargs` names `key` too.
fn with_keyword(rt: &mut Rt, kwargs: Value, key: Value, value: Value) -> PyResult<Value> {
    let merged = objects::dict::new(rt)?;
    let entries = Gc::<objects::dict::Dict>::exact(merged).expect("a new dict");
    objects::dict::setitem(rt, entries, key, value)?;
    if let Some(given) = Gc::<objects::dict::Dict>::downcast(kwargs) {
        let mut cursor = 0;
        while let Some((name, item)) = objects::dict::next_item(given, &mut cursor) {
            if objects::dict::lookup(rt, entries, name)?.is_some() {
                let shown = to_text(rt, name)?;
                return Err(rt.raise(Exc::TypeError, format!("Task() got multiple values for keyword argument '{shown}'")));
            }
            objects::dict::setitem(rt, entries, name, item)?;
        }
    }
    Ok(merged)
}

/// `callable(*head, **kwargs)` (`kwargs` a dict, or `None`).
fn call_with_kwargs(rt: &mut Rt, callable: Value, head: &[Value], kwargs: Value) -> PyResult<Value> {
    let Some(given) = Gc::<objects::dict::Dict>::downcast(kwargs) else {
        return calls::call(rt, callable, head, Value::NONE);
    };
    let count = objects::dict::len(given);
    abi::rooted(rt, head.len() + count + 1, |rt, held| {
        for (index, &value) in head.iter().enumerate() {
            held.set(index, value);
        }
        let mut cursor = 0;
        let mut index = 0;
        let mut keys = Vec::with_capacity(count);
        while let Some((name, item)) = objects::dict::next_item(given, &mut cursor) {
            held.set(head.len() + index, item);
            keys.push(name);
            index += 1;
        }
        // The keys stay alive in `given`.
        let kwnames = if keys.is_empty() { Value::NONE } else { tuple::from_slice(rt, &keys)? };
        let total = head.len() + index;
        held.set(total, kwnames);
        calls::call(rt, callable, &held[..total], kwnames)
    })
}

// ── module functions ─────────────────────────────────────────────────────────────────────

static FORMAT_HANDLE_FN: ModuleFn<1> = ModuleFn { signature: Signature { qualname: "_format_handle", receiver: false, params: &["handle"], positional_only: 0, positional: 1, defaults: 0, var_positional: false, var_keyword: false } };
static FORMAT_PIPE_FN: ModuleFn<1> = ModuleFn { signature: Signature { qualname: "_format_pipe", receiver: false, params: &["fd"], positional_only: 0, positional: 1, defaults: 0, var_positional: false, var_keyword: false } };
static RUN_UNTIL_COMPLETE_CB_FN: ModuleFn<1> = ModuleFn { signature: Signature { qualname: "_run_until_complete_cb", receiver: false, params: &["fut"], positional_only: 0, positional: 1, defaults: 0, var_positional: false, var_keyword: false } };

static FORMAT_FUNCTIONS: [MethodDef; 2] = [
    MethodDef::method("_format_handle", NativeFn::Keywords(format_handle)).with_doc("_format_handle(handle)\n--\n\n"),
    MethodDef::method("_format_pipe", NativeFn::Keywords(format_pipe)).with_doc("_format_pipe(fd)\n--\n\n"),
];
static RUN_UNTIL_COMPLETE_FUNCTIONS: [MethodDef; 1] = [
    MethodDef::method("_run_until_complete_cb", NativeFn::Keywords(run_until_complete_cb)).with_doc("_run_until_complete_cb(fut)\n--\n\n"),
];

fn format_handle(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = FORMAT_HANDLE_FN.bind(rt, args, names)?;
    let [handle] = bound.params;
    let callback = get(rt, handle, &CALLBACK)?;
    let owner = support::get_opt(rt, callback, &DUNDER_SELF)?.unwrap_or(Value::NONE);
    let tasks = TASKS.get_for(rt, module)?;
    let task = get(rt, tasks, &TASK)?;
    if isinstance(rt, owner, task)? {
        // format the task
        let owner = get(rt, callback, &DUNDER_SELF)?;
        return objects::repr::repr(rt, owner);
    }
    objects::repr::to_str(rt, handle)
}

names! {
    CALLBACK = "_callback";
}

fn format_pipe(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = FORMAT_PIPE_FN.bind(rt, args, names)?;
    let [fd] = bound.params;
    let subprocess = SUBPROCESS.get_for(rt, module)?;
    let pipe = get(rt, subprocess, &PIPE)?;
    if compare::compare_bool(rt, fd, pipe, RichOp::Eq)? {
        return text(rt, "<pipe>");
    }
    let subprocess = SUBPROCESS.get_for(rt, module)?;
    let stdout = get(rt, subprocess, &STDOUT)?;
    if compare::compare_bool(rt, fd, stdout, RichOp::Eq)? {
        return text(rt, "<stdout>");
    }
    objects::repr::repr(rt, fd)
}

fn run_until_complete_cb(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = RUN_UNTIL_COMPLETE_CB_FN.bind(rt, args, names)?;
    let [fut] = bound.params;
    let cancelled = call_method(rt, fut, &CANCELLED_METHOD, &[])?;
    if !truthy(rt, cancelled)? {
        let exc = call_method(rt, fut, &EXCEPTION_METHOD, &[])?;
        if !exc.is_none() && (is_exception(rt, exc, Exc::SystemExit) || is_exception(rt, exc, Exc::KeyboardInterrupt)) {
            // Issue #22429: run_forever() already finished, no need to
            // stop it.
            return Ok(Value::NONE);
        }
    }
    let futures = FUTURES.get_for(rt, module)?;
    let event_loop = protocol::call_method(rt, futures, &GET_LOOP, &[fut], Value::NONE)?;
    call_method(rt, event_loop, &STOP, &[])?;
    Ok(Value::NONE)
}

// ── the module body ──────────────────────────────────────────────────────────────────────

/// Builds `asyncio.base_events` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let collections = import(vm, "collections")?;
    bind_name(vm, target, "collections", collections)?;
    let contextvars = import(vm, "contextvars")?;
    bind_name(vm, target, "contextvars", contextvars)?;
    // import collections.abc
    import(vm, "collections.abc")?;
    // import concurrent.futures
    import(vm, "concurrent.futures")?;
    let concurrent = import(vm, "concurrent")?;
    bind_name(vm, target, "concurrent", concurrent)?;
    for (name, module) in [
        ("errno", "errno"),
        ("heapq", "heapq"),
        ("itertools", "itertools"),
        ("math", "math"),
        ("os", "os"),
        ("socket", "socket"),
        ("stat", "stat"),
        ("subprocess", "subprocess"),
        ("sys", "sys"),
        ("threading", "threading"),
        ("time", "time"),
        ("traceback", "traceback"),
        ("warnings", "warnings"),
        ("weakref", "weakref"),
    ] {
        let imported = import(vm, module)?;
        bind_name(vm, target, name, imported)?;
    }
    // try: import ssl
    // except ImportError: ssl = None
    let ssl = match import(vm, "ssl") {
        Ok(ssl) => ssl,
        Err(_) if vm.rt.catch(Exc::ImportError) => Value::NONE,
        Err(raised) => return Err(raised),
    };
    bind_name(vm, target, "ssl", ssl)?;
    for (name, dotted) in [
        ("constants", "asyncio.constants"),
        ("coroutines", "asyncio.coroutines"),
        ("events", "asyncio.events"),
        ("exceptions", "asyncio.exceptions"),
        ("futures", "asyncio.futures"),
        ("protocols", "asyncio.protocols"),
        ("sslproto", "asyncio.sslproto"),
        ("staggered", "asyncio.staggered"),
        ("tasks", "asyncio.tasks"),
        ("timeouts", "asyncio.timeouts"),
        ("transports", "asyncio.transports"),
        ("trsock", "asyncio.trsock"),
    ] {
        import_sibling(vm, target, name, dotted)?;
    }
    let log = import(vm, "asyncio.log")?;
    let logger = read(&mut vm.rt, log, "logger")?;
    bind_name(vm, target, "logger", logger)?;

    let all = str_tuple(&mut vm.rt, &["BaseEventLoop", "Server"])?;
    bind_name(vm, target, "__all__", all)?;
    // Minimum number of _scheduled timer handles before cleanup of
    // cancelled handles is performed.
    bind_name(vm, target, "_MIN_SCHEDULED_TIMER_HANDLES", small(100))?;
    // Minimum fraction of _scheduled timer handles that are cancelled
    // before cleanup of cancelled handles is performed.
    bind_name(vm, target, "_MIN_CANCELLED_TIMER_HANDLES_FRACTION", Value::from_f64(0.5))?;
    let socket = lookup(vm, target, "socket")?;
    let inet6 = intern::intern_static(&mut vm.rt, "AF_INET6")?;
    let has_ipv6 = objects::attribute::getattr_opt(&mut vm.rt, socket, inet6)?.is_some();
    bind_name(vm, target, "_HAS_IPv6", Value::from_bool(has_ipv6))?;
    // Maximum timeout passed to select to avoid OS limitations
    bind_name(vm, target, "MAXIMUM_SELECT_TIMEOUT", small(24 * 3600))?;
    bind_natives(vm, target, &FORMAT_FUNCTIONS)?;
    bind_natives(vm, target, &RUN_UNTIL_COMPLETE_FUNCTIONS)?;

    members::instantiate(vm, target, &members::ASYNCIO__BASE_EVENTS)?;
    take_holders(vm, target, &HOLDERS, &["BaseEventLoop"])?;
    let class = BaseEventLoop::PY.create(vm, target)?;
    vm.set_state(&HOLDERS, Value::UNBOUND);
    bind_name(vm, target, "BaseEventLoop", class)
}
