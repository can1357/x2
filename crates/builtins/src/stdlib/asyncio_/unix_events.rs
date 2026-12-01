//! `asyncio.unix_events`: the port of the pinned library's `asyncio/unix_events.py` (ADR
//! 0217, roadmap 3.19).
//!
//! `_UnixSelectorEventLoop` is a `#[native(py, open)]` class over `BaseSelectorEventLoop`: its
//! constructor (the child watcher), `close`, the self-pipe's signal numbers
//! (`_process_self_data`, `_handle_signal`), `_check_signal`, the pipe transport factories and
//! `_child_watcher_callback` are Rust; `_UnixDefaultEventLoopPolicy` is a Rust class whose
//! `_loop_factory` is the loop class. What stays Python, in `unix_events/members.py`:
//! `add_signal_handler` and `remove_signal_handler` (their `OSError` handling), the coroutine
//! methods (`create_unix_connection`, `create_unix_server`, `_sock_sendfile_native`, ...)
//! with the sendfile callbacks, `_stop_serving` (it unlinks the server's socket file), the
//! functions `_sighandler_noop`, `waitstatus_to_exitcode` and `can_use_pidfd`, and the
//! transport and child-watcher classes.

use objects::{Exc, call as calls};
use vm::binding::protocol;
use vm::binding::{Gc, PyResult, Rt, This, Value, native};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::support::{
    self, bind_name, call, call_method, get, globals, import, import_sibling, kwnames, lookup,
    names, read, set, str_tuple, take_holders, truthy,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.unix_events",
    doc: Some("Selector event loop for Unix with signal handling."),
    imports: &[],
    natives: &[],
    exec,
};

/// The members file's `_UnixSelectorEventLoop` holder, while the Rust class is built.
static HOLDERS: StateKey = StateKey::new("asyncio.unix_events.holders");
/// `_UnixSelectorEventLoop`, while `_UnixDefaultEventLoopPolicy` is built.
static LOOP_CLASS: StateKey = StateKey::new("asyncio.unix_events.loop_class");

/// The function `name` of the members' holder `class`.
fn held(rt: &mut Rt, class: &'static str, name: &'static str) -> PyResult<Value> {
    support::held(rt, &HOLDERS, class, name)
}

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "errno",
    "io",
    "itertools",
    "os",
    "selectors",
    "signal",
    "socket",
    "stat",
    "subprocess",
    "sys",
    "threading",
    "warnings",
    "base_events",
    "base_subprocess",
    "constants",
    "coroutines",
    "events",
    "exceptions",
    "futures",
    "selector_events",
    "tasks",
    "transports",
    "logger",
    "__all__",
    "_sighandler_noop",
    "waitstatus_to_exitcode",
    "_UnixSelectorEventLoop",
    "_UnixReadPipeTransport",
    "_UnixWritePipeTransport",
    "_UnixSubprocessTransport",
    "_PidfdChildWatcher",
    "_ThreadedChildWatcher",
    "can_use_pidfd",
    "_UnixDefaultEventLoopPolicy",
    "SelectorEventLoop",
    "_DefaultEventLoopPolicy",
    "EventLoop",
];

names! {
    INIT = "__init__";
    CLOSE = "close";
    CLEAR = "clear";
    SIGNAL_HANDLERS = "_signal_handlers";
    UNIX_SERVER_SOCKETS = "_unix_server_sockets";
    WATCHER = "_watcher";
    IS_FINALIZING = "is_finalizing";
    REMOVE_SIGNAL_HANDLER = "remove_signal_handler";
    HANDLE_SIGNAL = "_handle_signal";
    ADD_CALLBACK_SIGNALSAFE = "_add_callback_signalsafe";
    CANCELLED = "_cancelled";
    GET = "get";
    VALID_SIGNALS = "valid_signals";
    PROCESS_EXITED = "_process_exited";
    WARN = "warn";
    SOURCE = "source";
}

globals! { "asyncio.unix_events":
    SYS = "sys";
    SIGNAL = "signal";
    WARNINGS = "warnings";
    CAN_USE_PIDFD = "can_use_pidfd";
    PIDFD_WATCHER = "_PidfdChildWatcher";
    THREADED_WATCHER = "_ThreadedChildWatcher";
    READ_PIPE_TRANSPORT = "_UnixReadPipeTransport";
    WRITE_PIPE_TRANSPORT = "_UnixWritePipeTransport";
}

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

// ── _UnixSelectorEventLoop ───────────────────────────────────────────────────────────────

/// `asyncio.unix_events._UnixSelectorEventLoop`.
pub(crate) struct UnixSelectorEventLoop;

#[native(py, open, module = "asyncio.unix_events", firstlineno = 54, name = "_UnixSelectorEventLoop", bases = ["asyncio.selector_events.BaseSelectorEventLoop"], fields = ["_signal_handlers", "_unix_server_sockets", "_watcher"], doc = "Unix event loop.\n\nAdds signal handling and UNIX Domain Socket support to\nSelectorEventLoop.\n")]
impl UnixSelectorEventLoop {
    #[native(signature = "(self, selector=None)")]
    fn __init__(this: This, rt: &mut Rt, selector: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let found = protocol::super_method(rt, Self::PY, Self::PY___INIT__, this, &INIT)?;
        found.call(rt, &[selector.unwrap_or(Value::NONE)], Value::NONE)?;
        let handlers = objects::dict::new(rt)?;
        set(rt, this, &SIGNAL_HANDLERS, handlers)?;
        let sockets = objects::dict::new(rt)?;
        set(rt, this, &UNIX_SERVER_SOCKETS, sockets)?;
        let check = CAN_USE_PIDFD.get_for(rt, this)?;
        let usable = call(rt, check, &[])?;
        let watcher = if truthy(rt, usable)? { PIDFD_WATCHER.get_for(rt, this)? } else { THREADED_WATCHER.get_for(rt, this)? };
        let watcher = call(rt, watcher, &[])?;
        set(rt, this, &WATCHER, watcher)
    }

    fn close(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let found = protocol::super_method(rt, Self::PY, Self::PY_CLOSE, this, &CLOSE)?;
        found.call(rt, &[], Value::NONE)?;
        let sys = SYS.get_for(rt, this)?;
        let finalizing = call_method(rt, sys, &IS_FINALIZING, &[])?;
        if !truthy(rt, finalizing)? {
            let handlers = get(rt, this, &SIGNAL_HANDLERS)?;
            let signals = objects::list::from_slice(rt, &[])?;
            objects::list::extend(rt, Gc::<objects::list::List>::exact(signals).expect("a new list"), handlers)?;
            let iterator = objects::container::iter(rt, signals)?;
            while let Some(sig) = objects::container::next(rt, iterator)? {
                call_method(rt, this, &REMOVE_SIGNAL_HANDLER, &[sig])?;
            }
        } else {
            let handlers = get(rt, this, &SIGNAL_HANDLERS)?;
            if truthy(rt, handlers)? {
                let shown = repr_text(rt, this)?;
                let message = text(rt, &format!("Closing the loop {shown} on interpreter shutdown stage, skipping signal handlers removal"))?;
                let warnings = WARNINGS.get_for(rt, this)?;
                let warn = get(rt, warnings, &WARN)?;
                let category = rt.ty(objects::BuiltinType::ResourceWarning).value(rt);
                let names = kwnames(rt, &[&SOURCE])?;
                calls::call(rt, warn, &[message, category, this], names)?;
                let handlers = get(rt, this, &SIGNAL_HANDLERS)?;
                call_method(rt, handlers, &CLEAR, &[])?;
            }
        }
        Ok(())
    }

    fn _process_self_data(this: This, rt: &mut Rt, data: Value) -> PyResult<()> {
        let this = this.value();
        let iterator = objects::container::iter(rt, data)?;
        while let Some(signum) = objects::container::next(rt, iterator)? {
            if !truthy(rt, signum)? {
                // ignore null bytes written by _write_to_self()
                continue;
            }
            let found = protocol::method(rt, this, &HANDLE_SIGNAL)?;
            if found.is(Self::PY__HANDLE_SIGNAL) {
                Self::handle_signal(rt, this, signum)?;
            } else {
                found.call(rt, &[signum], Value::NONE)?;
            }
        }
        Ok(())
    }

    #[native(attr)]
    fn add_signal_handler(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "add_signal_handler")
    }

    #[native(doc = "Internal helper that is the actual signal handler.")]
    fn _handle_signal(this: This, rt: &mut Rt, sig: Value) -> PyResult<()> {
        Self::handle_signal(rt, this.value(), sig)
    }

    #[native(attr)]
    fn remove_signal_handler(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "remove_signal_handler")
    }

    #[native(doc = "Internal helper to validate a signal.\n\nRaise ValueError if the signal number is invalid or uncatchable.\nRaise RuntimeError if there is a problem setting up the handler.\n")]
    fn _check_signal(this: This, rt: &mut Rt, sig: Value) -> PyResult<()> {
        let this = this.value();
        let int = rt.ty(objects::BuiltinType::Int).value(rt);
        if !support::isinstance(rt, sig, int)? {
            let shown = repr_text(rt, sig)?;
            return Err(rt.raise(Exc::TypeError, format!("sig must be an int, not {shown}")));
        }
        let signal = SIGNAL.get_for(rt, this)?;
        let valid = call_method(rt, signal, &VALID_SIGNALS, &[])?;
        if !objects::container::contains(rt, valid, sig)? {
            let shown = to_text(rt, sig)?;
            return Err(rt.raise(Exc::ValueError, format!("invalid signal number {shown}")));
        }
        Ok(())
    }

    #[native(signature = "(self, pipe, protocol, waiter=None, extra=None)")]
    fn _make_read_pipe_transport(this: This, rt: &mut Rt, pipe: Value, protocol: Value, waiter: Option<Value>, extra: Option<Value>) -> PyResult<Value> {
        let this = this.value();
        let class = READ_PIPE_TRANSPORT.get_for(rt, this)?;
        call(rt, class, &[this, pipe, protocol, waiter.unwrap_or(Value::NONE), extra.unwrap_or(Value::NONE)])
    }

    #[native(signature = "(self, pipe, protocol, waiter=None, extra=None)")]
    fn _make_write_pipe_transport(this: This, rt: &mut Rt, pipe: Value, protocol: Value, waiter: Option<Value>, extra: Option<Value>) -> PyResult<Value> {
        let this = this.value();
        let class = WRITE_PIPE_TRANSPORT.get_for(rt, this)?;
        call(rt, class, &[this, pipe, protocol, waiter.unwrap_or(Value::NONE), extra.unwrap_or(Value::NONE)])
    }

    #[native(attr)]
    fn _make_subprocess_transport(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "_make_subprocess_transport")
    }

    fn _child_watcher_callback(_this: This, rt: &mut Rt, pid: Value, returncode: Value, transp: Value) -> PyResult<()> {
        let _ = pid;
        call_method(rt, transp, &PROCESS_EXITED, &[returncode]).map(drop)
    }

    #[native(attr)]
    fn create_unix_connection(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "create_unix_connection")
    }

    #[native(attr)]
    fn create_unix_server(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "create_unix_server")
    }

    #[native(attr)]
    fn _sock_sendfile_native(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "_sock_sendfile_native")
    }

    #[native(attr)]
    fn _sock_sendfile_native_impl(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "_sock_sendfile_native_impl")
    }

    #[native(attr)]
    fn _sock_sendfile_update_filepos(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "_sock_sendfile_update_filepos")
    }

    #[native(attr)]
    fn _sock_add_cancellation_callback(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "_sock_add_cancellation_callback")
    }

    #[native(attr)]
    fn _stop_serving(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_UnixSelectorEventLoop", "_stop_serving")
    }
}

impl UnixSelectorEventLoop {
    /// `_UnixSelectorEventLoop._handle_signal`.
    fn handle_signal(rt: &mut Rt, this: Value, sig: Value) -> PyResult<()> {
        let handlers = get(rt, this, &SIGNAL_HANDLERS)?;
        let handle = call_method(rt, handlers, &GET, &[sig])?;
        if handle.is_none() {
            return Ok(()); // Assume it's some race condition.
        }
        let cancelled = get(rt, handle, &CANCELLED)?;
        if truthy(rt, cancelled)? {
            call_method(rt, this, &REMOVE_SIGNAL_HANDLER, &[sig])?; // Remove it properly.
        } else {
            call_method(rt, this, &ADD_CALLBACK_SIGNALSAFE, &[handle])?;
        }
        Ok(())
    }
}

/// `asyncio.unix_events._UnixDefaultEventLoopPolicy`.
pub(crate) struct UnixDefaultEventLoopPolicy;

#[native(py, open, module = "asyncio.unix_events", name = "_UnixDefaultEventLoopPolicy", firstlineno = 1024,
         bases = ["asyncio.events._BaseDefaultEventLoopPolicy"], doc = "UNIX event loop policy")]
impl UnixDefaultEventLoopPolicy {
    #[native(attr)]
    fn _loop_factory(rt: &mut Rt) -> PyResult<Value> {
        let class = support::vm_of(rt).state(&LOOP_CLASS);
        if class.is_unbound() {
            return Err(rt.raise(Exc::SystemError, "_UnixSelectorEventLoop is not built"));
        }
        Ok(class)
    }
}

// ── the module body ──────────────────────────────────────────────────────────────────────

/// Builds `asyncio.unix_events` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    for name in ["errno", "io", "itertools", "os", "selectors", "signal", "socket", "stat", "subprocess", "sys", "threading", "warnings"] {
        let imported = import(vm, name)?;
        bind_name(vm, target, name, imported)?;
    }
    for (name, dotted) in [
        ("base_events", "asyncio.base_events"),
        ("base_subprocess", "asyncio.base_subprocess"),
        ("constants", "asyncio.constants"),
        ("coroutines", "asyncio.coroutines"),
        ("events", "asyncio.events"),
        ("exceptions", "asyncio.exceptions"),
        ("futures", "asyncio.futures"),
        ("selector_events", "asyncio.selector_events"),
        ("tasks", "asyncio.tasks"),
        ("transports", "asyncio.transports"),
    ] {
        import_sibling(vm, target, name, dotted)?;
    }
    let log = import(vm, "asyncio.log")?;
    let logger = read(&mut vm.rt, log, "logger")?;
    bind_name(vm, target, "logger", logger)?;
    let all = str_tuple(&mut vm.rt, &["SelectorEventLoop", "EventLoop"])?;
    bind_name(vm, target, "__all__", all)?;
    // `if sys.platform == 'win32': raise ImportError(...)`: x2 has no Windows build.

    members::instantiate(vm, target, &members::ASYNCIO__UNIX_EVENTS)?;
    take_holders(vm, target, &HOLDERS, &["_UnixSelectorEventLoop"])?;
    let class = UnixSelectorEventLoop::PY.create(vm, target)?;
    vm.set_state(&HOLDERS, Value::UNBOUND);
    bind_name(vm, target, "_UnixSelectorEventLoop", class)?;
    vm.set_state(&LOOP_CLASS, class);
    let policy = UnixDefaultEventLoopPolicy::PY.create(vm, target)?;
    vm.set_state(&LOOP_CLASS, Value::UNBOUND);
    bind_name(vm, target, "_UnixDefaultEventLoopPolicy", policy)?;
    let class = lookup(vm, target, "_UnixSelectorEventLoop")?;
    bind_name(vm, target, "SelectorEventLoop", class)?;
    bind_name(vm, target, "_DefaultEventLoopPolicy", policy)?;
    let selector_loop = lookup(vm, target, "SelectorEventLoop")?;
    bind_name(vm, target, "EventLoop", selector_loop)?;
    Ok(())
}
