//! `asyncio.selector_events`: the port of the pinned library's `asyncio/selector_events.py`
//! (ADR 0217, roadmap 3.19).
//!
//! `BaseSelectorEventLoop` is a `#[native(py, open)]` class over `BaseEventLoop`: its
//! constructor, the self-pipe (`_make_self_pipe`, `_read_from_self`, `_write_to_self`,
//! `_close_self_pipe`), the selector registration (`_add_reader`, `_remove_reader`,
//! `_add_writer`, `_remove_writer` and the public `add_*`/`remove_*`), `_process_events`,
//! `_ensure_fd_no_transport`, `close`, `_stop_serving` and the transport factories are Rust,
//! calling the selector, the sockets and every overridable method through the protocol.
//! What stays Python, in `selector_events/members.py`: the coroutine methods (`sock_recv`,
//! `sock_sendall`, `sock_connect`, `sock_accept`, ...) with the callbacks they register
//! (`_sock_recv`, `_sock_read_done`, `_sock_sendall`, `_sock_connect_cb`, ...), the server
//! side (`_start_serving`, `_accept_connection` and its defaults read from `constants`),
//! `_make_ssl_transport`, `_test_selector_event` and the transport classes
//! `_SelectorTransport`, `_SelectorSocketTransport` and `_SelectorDatagramTransport`.

use objects::number::{self, BinOp};
use objects::{Exc, call as calls, intern, tuple};
use vm::binding::protocol::{self, Found};
use vm::binding::{Gc, PyResult, Rt, This, Value, native};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::base_events::BaseEventLoop;
use super::support::{
    self, bind_name, call, call_method, get, globals, handling, import, import_sibling, kwnames,
    lookup, names, read, set, small, str_tuple, take_holders, truthy,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.selector_events",
    doc: Some("Event loop using a selector and related classes.\n\nA selector is a \"notify-when-ready\" multiplexer.  For a subclass which\nalso includes support for signal handling, see the unix_events sub-module.\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The members file's `BaseSelectorEventLoop` holder, while the Rust class is built.
static HOLDERS: StateKey = StateKey::new("asyncio.selector_events.holders");

/// The function `name` of the members' holder `class`.
fn held(rt: &mut Rt, class: &'static str, name: &'static str) -> PyResult<Value> {
    support::held(rt, &HOLDERS, class, name)
}

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "collections",
    "errno",
    "functools",
    "itertools",
    "os",
    "selectors",
    "socket",
    "warnings",
    "weakref",
    "ssl",
    "base_events",
    "constants",
    "events",
    "futures",
    "protocols",
    "sslproto",
    "transports",
    "trsock",
    "logger",
    "_HAS_SENDMSG",
    "SC_IOV_MAX",
    "_test_selector_event",
    "BaseSelectorEventLoop",
    "_SelectorTransport",
    "_SelectorSocketTransport",
    "_SelectorDatagramTransport",
];

names! {
    INIT = "__init__";
    CLOSE = "close";
    CLASS = "__class__";
    DUNDER_NAME = "__name__";
    DEBUG_LOG = "debug";
    DEFAULT_SELECTOR = "DefaultSelector";
    WEAK_VALUE_DICTIONARY = "WeakValueDictionary";
    SELECTOR = "_selector";
    TRANSPORTS = "_transports";
    SSOCK = "_ssock";
    CSOCK = "_csock";
    INTERNAL_FDS = "_internal_fds";
    DEBUG = "_debug";
    MAKE_SELF_PIPE = "_make_self_pipe";
    CLOSE_SELF_PIPE = "_close_self_pipe";
    READ_FROM_SELF = "_read_from_self";
    PROCESS_SELF_DATA = "_process_self_data";
    SOCKETPAIR = "socketpair";
    SETBLOCKING = "setblocking";
    FILENO = "fileno";
    RECV = "recv";
    SEND = "send";
    CONTEXT_KEYWORD = "context";
    EXC_INFO = "exc_info";
    GET = "get";
    IS_CLOSING = "is_closing";
    GET_MAP = "get_map";
    REGISTER = "register";
    MODIFY = "modify";
    UNREGISTER = "unregister";
    EVENTS_ATTR = "events";
    DATA = "data";
    FILEOBJ = "fileobj";
    EVENT_READ = "EVENT_READ";
    EVENT_WRITE = "EVENT_WRITE";
    CANCEL = "cancel";
    CANCELLED = "_cancelled";
    ADD_READER_INNER = "_add_reader";
    ADD_WRITER_INNER = "_add_writer";
    REMOVE_READER_INNER = "_remove_reader";
    REMOVE_WRITER_INNER = "_remove_writer";
    ENSURE_FD_NO_TRANSPORT = "_ensure_fd_no_transport";
    ADD_CALLBACK = "_add_callback";
    IS_RUNNING = "is_running";
    IS_CLOSED = "is_closed";
    HANDLE = "Handle";
    SUPPRESS_CONTEXT = "__suppress_context__";
}

globals! { "asyncio.selector_events":
    SELECTORS = "selectors";
    SOCKET = "socket";
    WEAKREF = "weakref";
    EVENTS = "events";
    LOGGER = "logger";
    SOCKET_TRANSPORT = "_SelectorSocketTransport";
    DATAGRAM_TRANSPORT = "_SelectorDatagramTransport";
}

/// The selector event a registration is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Read,
    Write,
}

/// A new `str` from Rust text.
fn text(rt: &mut Rt, value: &str) -> PyResult<Value> {
    objects::string::from_str(rt, value)
}

/// `repr(value)` as Rust text.
fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = objects::repr::repr(rt, value)?;
    let shown = Gc::<objects::string::Str>::downcast(shown).expect("repr() returns a str");
    Ok(format!("{}", *shown))
}

/// `a, b = pair`.
fn unpack_pair(rt: &mut Rt, pair: Value) -> PyResult<(Value, Value)> {
    let items = objects::typeops::sequence_tuple(rt, pair)?;
    let items = Gc::<tuple::Tuple>::exact(items).expect("a tuple");
    match tuple::len(items) {
        2 => Ok((tuple::item(items, 0), tuple::item(items, 1))),
        count if count > 2 => Err(rt.raise(Exc::ValueError, "too many values to unpack (expected 2)")),
        count => Err(rt.raise(Exc::ValueError, format!("not enough values to unpack (expected 2, got {count})"))),
    }
}

/// `found(*head, *rest)`.
fn call_found(rt: &mut Rt, found: &Found, head: &[Value], rest: &[Value]) -> PyResult<Value> {
    let receiver = found.receiver();
    let count = usize::from(receiver != Value::NO_SELF) + head.len() + rest.len();
    abi::rooted(rt, count, |rt, held| {
        let mut index = 0;
        if receiver != Value::NO_SELF {
            held.set(0, receiver);
            index = 1;
        }
        for &value in head.iter().chain(rest) {
            held.set(index, value);
            index += 1;
        }
        calls::call(rt, found.callable(), held, Value::NONE)
    })
}

/// `selectors.EVENT_READ` or `selectors.EVENT_WRITE` through the module's current
/// `selectors`.
fn event_flag(rt: &mut Rt, owner: Value, side: Side) -> PyResult<Value> {
    let selectors = SELECTORS.get_for(rt, owner)?;
    get(rt, selectors, if side == Side::Read { &EVENT_READ } else { &EVENT_WRITE })
}

// ── BaseSelectorEventLoop ────────────────────────────────────────────────────────────────

/// `asyncio.selector_events.BaseSelectorEventLoop`.
pub(crate) struct BaseSelectorEventLoop;

#[native(py, open, module = "asyncio.selector_events", firstlineno = 53, bases = ["asyncio.base_events.BaseEventLoop"], fields = ["_csock", "_selector", "_ssock", "_transports"], doc = "Selector event loop.\n\nSee events.EventLoop for API specification.\n")]
impl BaseSelectorEventLoop {
    #[native(signature = "(self, selector=None)")]
    fn __init__(this: This, rt: &mut Rt, selector: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let found = protocol::super_method(rt, Self::PY, Self::PY___INIT__, this, &INIT)?;
        found.call(rt, &[], Value::NONE)?;
        let selector = match selector {
            Some(selector) if !selector.is_none() => selector,
            _ => {
                let selectors = SELECTORS.get_for(rt, this)?;
                protocol::call_method(rt, selectors, &DEFAULT_SELECTOR, &[], Value::NONE)?
            }
        };
        let class = get(rt, selector, &CLASS)?;
        let name = get(rt, class, &DUNDER_NAME)?;
        let logger = LOGGER.get_for(rt, this)?;
        let format = text(rt, "Using selector: %s")?;
        protocol::call_method(rt, logger, &DEBUG_LOG, &[format, name], Value::NONE)?;
        set(rt, this, &SELECTOR, selector)?;
        call_method(rt, this, &MAKE_SELF_PIPE, &[])?;
        let weakref = WEAKREF.get_for(rt, this)?;
        let transports = protocol::call_method(rt, weakref, &WEAK_VALUE_DICTIONARY, &[], Value::NONE)?;
        set(rt, this, &TRANSPORTS, transports)
    }

    #[native(signature = "(self, sock, protocol, waiter=None, *, extra=None, server=None, context=None)")]
    fn _make_socket_transport(this: This, rt: &mut Rt, sock: Value, protocol: Value, waiter: Option<Value>, extra: Option<Value>, server: Option<Value>, context: Option<Value>) -> PyResult<Value> {
        let this = this.value();
        Self::ensure_fd_no_transport_through(rt, this, sock)?;
        let class = SOCKET_TRANSPORT.get_for(rt, this)?;
        let names = kwnames(rt, &[&CONTEXT_KEYWORD])?;
        let none = Value::NONE;
        calls::call(
            rt,
            class,
            &[this, sock, protocol, waiter.unwrap_or(none), extra.unwrap_or(none), server.unwrap_or(none), context.unwrap_or(none)],
            names,
        )
    }

    #[native(attr)]
    fn _make_ssl_transport(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_make_ssl_transport")
    }

    #[native(signature = "(self, sock, protocol, address=None, waiter=None, extra=None)")]
    fn _make_datagram_transport(this: This, rt: &mut Rt, sock: Value, protocol: Value, address: Option<Value>, waiter: Option<Value>, extra: Option<Value>) -> PyResult<Value> {
        let this = this.value();
        Self::ensure_fd_no_transport_through(rt, this, sock)?;
        let class = DATAGRAM_TRANSPORT.get_for(rt, this)?;
        let none = Value::NONE;
        call(rt, class, &[this, sock, protocol, address.unwrap_or(none), waiter.unwrap_or(none), extra.unwrap_or(none)])
    }

    fn close(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::close_loop(rt, this.value())
    }

    fn _close_self_pipe(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let ssock = get(rt, this, &SSOCK)?;
        let fileno = call_method(rt, ssock, &FILENO, &[])?;
        Self::remove_reader_through(rt, this, fileno)?;
        let ssock = get(rt, this, &SSOCK)?;
        call_method(rt, ssock, &CLOSE, &[])?;
        set(rt, this, &SSOCK, Value::NONE)?;
        let csock = get(rt, this, &CSOCK)?;
        call_method(rt, csock, &CLOSE, &[])?;
        set(rt, this, &CSOCK, Value::NONE)?;
        let count = get(rt, this, &INTERNAL_FDS)?;
        let count = number::inplace_op(rt, BinOp::Sub, count, small(1))?;
        set(rt, this, &INTERNAL_FDS, count)
    }

    fn _make_self_pipe(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        // A self-socket, really. :-)
        let socket = SOCKET.get_for(rt, this)?;
        let pair = protocol::call_method(rt, socket, &SOCKETPAIR, &[], Value::NONE)?;
        let (ssock, csock) = unpack_pair(rt, pair)?;
        set(rt, this, &SSOCK, ssock)?;
        set(rt, this, &CSOCK, csock)?;
        let ssock = get(rt, this, &SSOCK)?;
        call_method(rt, ssock, &SETBLOCKING, &[Value::FALSE])?;
        let csock = get(rt, this, &CSOCK)?;
        call_method(rt, csock, &SETBLOCKING, &[Value::FALSE])?;
        let count = get(rt, this, &INTERNAL_FDS)?;
        let count = number::inplace_op(rt, BinOp::Add, count, small(1))?;
        set(rt, this, &INTERNAL_FDS, count)?;
        let ssock = get(rt, this, &SSOCK)?;
        let fileno = call_method(rt, ssock, &FILENO, &[])?;
        let reader = get(rt, this, &READ_FROM_SELF)?;
        call_method(rt, this, &ADD_READER_INNER, &[fileno, reader]).map(drop)
    }

    fn _process_self_data(_this: This, _rt: &mut Rt, _data: Value) -> PyResult<()> {
        Ok(())
    }

    fn _read_from_self(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        loop {
            let step = (|| -> PyResult<bool> {
                let ssock = get(rt, this, &SSOCK)?;
                let data = call_method(rt, ssock, &RECV, &[small(4096)])?;
                if !truthy(rt, data)? {
                    return Ok(false);
                }
                call_method(rt, this, &PROCESS_SELF_DATA, &[data])?;
                Ok(true)
            })();
            match step {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(_) if rt.catch(Exc::InterruptedError) => {}
                Err(_) if rt.catch(Exc::BlockingIOError) => return Ok(()),
                Err(raised) => return Err(raised),
            }
        }
    }

    fn _write_to_self(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::write_to_self(rt, this.value())
    }

    #[native(attr)]
    fn _start_serving(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_start_serving")
    }

    #[native(attr)]
    fn _accept_connection(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_accept_connection")
    }

    #[native(attr)]
    fn _accept_connection2(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_accept_connection2")
    }

    fn _ensure_fd_no_transport(this: This, rt: &mut Rt, fd: Value) -> PyResult<()> {
        Self::ensure_fd_no_transport(rt, this.value(), fd)
    }

    #[native(signature = "(self, fd, callback, *args, context=None)")]
    fn _add_reader(this: This, rt: &mut Rt, fd: Value, callback: Value, context: Option<Value>, args: &[Value]) -> PyResult<Value> {
        let args = tuple::from_slice(rt, args)?;
        Self::add_handler(rt, this.value(), fd, callback, args, context.unwrap_or(Value::NONE), Side::Read)
    }

    fn _remove_reader(this: This, rt: &mut Rt, fd: Value) -> PyResult<Value> {
        Self::remove_handler(rt, this.value(), fd, Side::Read).map(Value::from_bool)
    }

    #[native(signature = "(self, fd, callback, *args, context=None)")]
    fn _add_writer(this: This, rt: &mut Rt, fd: Value, callback: Value, context: Option<Value>, args: &[Value]) -> PyResult<Value> {
        let args = tuple::from_slice(rt, args)?;
        Self::add_handler(rt, this.value(), fd, callback, args, context.unwrap_or(Value::NONE), Side::Write)
    }

    #[native(doc = "Remove a writer callback.")]
    fn _remove_writer(this: This, rt: &mut Rt, fd: Value) -> PyResult<Value> {
        Self::remove_handler(rt, this.value(), fd, Side::Write).map(Value::from_bool)
    }

    #[native(signature = "(self, fd, callback, *args)", doc = "Add a reader callback.")]
    fn add_reader(this: This, rt: &mut Rt, fd: Value, callback: Value, args: &[Value]) -> PyResult<()> {
        let this = this.value();
        Self::ensure_fd_no_transport_through(rt, this, fd)?;
        let found = protocol::method(rt, this, &ADD_READER_INNER)?;
        if found.is(Self::PY__ADD_READER) {
            let args = tuple::from_slice(rt, args)?;
            return Self::add_handler(rt, this, fd, callback, args, Value::NONE, Side::Read).map(drop);
        }
        call_found(rt, &found, &[fd, callback], args).map(drop)
    }

    #[native(doc = "Remove a reader callback.")]
    fn remove_reader(this: This, rt: &mut Rt, fd: Value) -> PyResult<Value> {
        let this = this.value();
        Self::ensure_fd_no_transport_through(rt, this, fd)?;
        Self::remove_reader_through(rt, this, fd)
    }

    #[native(signature = "(self, fd, callback, *args)", doc = "Add a writer callback..")]
    fn add_writer(this: This, rt: &mut Rt, fd: Value, callback: Value, args: &[Value]) -> PyResult<()> {
        let this = this.value();
        Self::ensure_fd_no_transport_through(rt, this, fd)?;
        let found = protocol::method(rt, this, &ADD_WRITER_INNER)?;
        if found.is(Self::PY__ADD_WRITER) {
            let args = tuple::from_slice(rt, args)?;
            return Self::add_handler(rt, this, fd, callback, args, Value::NONE, Side::Write).map(drop);
        }
        call_found(rt, &found, &[fd, callback], args).map(drop)
    }

    #[native(doc = "Remove a writer callback.")]
    fn remove_writer(this: This, rt: &mut Rt, fd: Value) -> PyResult<Value> {
        let this = this.value();
        Self::ensure_fd_no_transport_through(rt, this, fd)?;
        Self::remove_writer_through(rt, this, fd)
    }

    #[native(attr)]
    fn sock_recv(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "sock_recv")
    }

    #[native(attr)]
    fn _sock_read_done(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_read_done")
    }

    #[native(attr)]
    fn _sock_recv(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_recv")
    }

    #[native(attr)]
    fn sock_recv_into(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "sock_recv_into")
    }

    #[native(attr)]
    fn _sock_recv_into(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_recv_into")
    }

    #[native(attr)]
    fn sock_recvfrom(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "sock_recvfrom")
    }

    #[native(attr)]
    fn _sock_recvfrom(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_recvfrom")
    }

    #[native(attr)]
    fn sock_recvfrom_into(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "sock_recvfrom_into")
    }

    #[native(attr)]
    fn _sock_recvfrom_into(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_recvfrom_into")
    }

    #[native(attr)]
    fn sock_sendall(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "sock_sendall")
    }

    #[native(attr)]
    fn _sock_sendall(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_sendall")
    }

    #[native(attr)]
    fn sock_sendto(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "sock_sendto")
    }

    #[native(attr)]
    fn _sock_sendto(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_sendto")
    }

    #[native(attr)]
    fn sock_connect(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "sock_connect")
    }

    #[native(attr)]
    fn _sock_connect(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_connect")
    }

    #[native(attr)]
    fn _sock_write_done(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_write_done")
    }

    #[native(attr)]
    fn _sock_connect_cb(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_connect_cb")
    }

    #[native(attr)]
    fn sock_accept(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "sock_accept")
    }

    #[native(attr)]
    fn _sock_accept(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sock_accept")
    }

    #[native(attr)]
    fn _sendfile_native(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "BaseSelectorEventLoop", "_sendfile_native")
    }

    fn _process_events(this: This, rt: &mut Rt, event_list: Value) -> PyResult<()> {
        Self::process_events(rt, this.value(), event_list)
    }

    fn _stop_serving(this: This, rt: &mut Rt, sock: Value) -> PyResult<()> {
        let this = this.value();
        let fileno = call_method(rt, sock, &FILENO, &[])?;
        Self::remove_reader_through(rt, this, fileno)?;
        call_method(rt, sock, &CLOSE, &[]).map(drop)
    }
}

impl BaseSelectorEventLoop {
    /// `BaseSelectorEventLoop.close`.
    fn close_loop(rt: &mut Rt, this: Value) -> PyResult<()> {
        let running = call_method(rt, this, &IS_RUNNING, &[])?;
        if truthy(rt, running)? {
            return Err(rt.raise(Exc::RuntimeError, "Cannot close a running event loop"));
        }
        let closed = call_method(rt, this, &IS_CLOSED, &[])?;
        if truthy(rt, closed)? {
            return Ok(());
        }
        call_method(rt, this, &CLOSE_SELF_PIPE, &[])?;
        let found = protocol::super_method(rt, Self::PY, Self::PY_CLOSE, this, &CLOSE)?;
        found.call(rt, &[], Value::NONE)?;
        let selector = get(rt, this, &SELECTOR)?;
        if !selector.is_none() {
            call_method(rt, selector, &CLOSE, &[])?;
            set(rt, this, &SELECTOR, Value::NONE)?;
        }
        Ok(())
    }

    /// `BaseSelectorEventLoop._write_to_self`.
    fn write_to_self(rt: &mut Rt, this: Value) -> PyResult<()> {
        // This may be called from a different thread, possibly after
        // _close_self_pipe() has been called or even while it is
        // running.  Guard for self._csock being None or closed.  When
        // a socket is closed, send() raises OSError (with errno set to
        // EBADF, but let's not rely on the exact error code).
        let csock = get(rt, this, &CSOCK)?;
        if csock.is_none() {
            return Ok(());
        }
        let byte = objects::bytes::from_bytes(rt, b"\0")?;
        match call_method(rt, csock, &SEND, &[byte]) {
            Ok(_) => Ok(()),
            Err(_) if rt.pending_matches(Exc::OSError) => {
                let exc = rt.take_exception();
                abi::rooted(rt, 1, |rt, held| {
                    held.set(0, exc);
                    handling(rt, exc, |rt| {
                        let debug = get(rt, this, &DEBUG)?;
                        if truthy(rt, debug)? {
                            let logger = LOGGER.get_for(rt, this)?;
                            let message = text(rt, "Fail to write a null byte into the self-pipe socket")?;
                            let names = kwnames(rt, &[&EXC_INFO])?;
                            let method = get(rt, logger, &DEBUG_LOG)?;
                            calls::call(rt, method, &[message, Value::TRUE], names)?;
                        }
                        Ok(())
                    })
                })
            }
            Err(raised) => Err(raised),
        }
    }

    /// `BaseSelectorEventLoop._ensure_fd_no_transport`.
    fn ensure_fd_no_transport(rt: &mut Rt, this: Value, fd: Value) -> PyResult<()> {
        let mut fileno = fd;
        let int = rt.ty(objects::BuiltinType::Int).value(rt);
        if !support::isinstance(rt, fileno, int)? {
            let converted = call_method(rt, fileno, &FILENO, &[]).and_then(|number| calls::call(rt, int, &[number], Value::NONE));
            match converted {
                Ok(number) => fileno = number,
                Err(_)
                    if rt.pending_matches(Exc::AttributeError)
                        || rt.pending_matches(Exc::TypeError)
                        || rt.pending_matches(Exc::ValueError) =>
                {
                    // This code matches selectors._fileobj_to_fd function.
                    rt.clear_exception();
                    let shown = repr_text(rt, fd)?;
                    let _ = rt.raise(Exc::ValueError, format!("Invalid file object: {shown}"));
                    // `raise ... from None`.
                    let error = rt.exception_value();
                    set(rt, error, &SUPPRESS_CONTEXT, Value::TRUE)?;
                    return Err(rt.raise_value(error));
                }
                Err(raised) => return Err(raised),
            }
        }
        let transports = get(rt, this, &TRANSPORTS)?;
        let transport = call_method(rt, transports, &GET, &[fileno])?;
        if truthy(rt, transport)? {
            let closing = call_method(rt, transport, &IS_CLOSING, &[])?;
            if !truthy(rt, closing)? {
                let fd = repr_text(rt, fd)?;
                let shown = repr_text(rt, transport)?;
                return Err(rt.raise(Exc::RuntimeError, format!("File descriptor {fd} is used by transport {shown}")));
            }
        }
        Ok(())
    }

    /// `self._ensure_fd_no_transport(fd)`.
    fn ensure_fd_no_transport_through(rt: &mut Rt, this: Value, fd: Value) -> PyResult<()> {
        let found = protocol::method(rt, this, &ENSURE_FD_NO_TRANSPORT)?;
        if found.is(Self::PY__ENSURE_FD_NO_TRANSPORT) {
            return Self::ensure_fd_no_transport(rt, this, fd);
        }
        found.call(rt, &[fd], Value::NONE).map(drop)
    }

    /// `_add_reader` (`side` read) or `_add_writer`.
    fn add_handler(rt: &mut Rt, this: Value, fd: Value, callback: Value, args: Value, context: Value, side: Side) -> PyResult<Value> {
        BaseEventLoop::check_closed_through(rt, this)?;
        let events = EVENTS.get_for(rt, this)?;
        let class = get(rt, events, &HANDLE)?;
        let names = kwnames(rt, &[&CONTEXT_KEYWORD])?;
        let handle = calls::call(rt, class, &[callback, args, this, context], names)?;
        let selector = get(rt, this, &SELECTOR)?;
        let map = call_method(rt, selector, &GET_MAP, &[])?;
        let key = call_method(rt, map, &GET, &[fd])?;
        let flag = event_flag(rt, this, side)?;
        if key.is_none() {
            let data = match side {
                Side::Read => tuple::from_slice(rt, &[handle, Value::NONE])?,
                Side::Write => tuple::from_slice(rt, &[Value::NONE, handle])?,
            };
            let selector = get(rt, this, &SELECTOR)?;
            call_method(rt, selector, &REGISTER, &[fd, flag, data])?;
        } else {
            let mask = get(rt, key, &EVENTS_ATTR)?;
            let data = get(rt, key, &DATA)?;
            let (reader, writer) = unpack_pair(rt, data)?;
            let mask = number::binary_op(rt, BinOp::Or, mask, flag)?;
            let data = match side {
                Side::Read => tuple::from_slice(rt, &[handle, writer])?,
                Side::Write => tuple::from_slice(rt, &[reader, handle])?,
            };
            let selector = get(rt, this, &SELECTOR)?;
            call_method(rt, selector, &MODIFY, &[fd, mask, data])?;
            let previous = if side == Side::Read { reader } else { writer };
            if !previous.is_none() {
                call_method(rt, previous, &CANCEL, &[])?;
            }
        }
        Ok(handle)
    }

    /// `_remove_reader` (`side` read) or `_remove_writer`.
    fn remove_handler(rt: &mut Rt, this: Value, fd: Value, side: Side) -> PyResult<bool> {
        let closed = call_method(rt, this, &IS_CLOSED, &[])?;
        if truthy(rt, closed)? {
            return Ok(false);
        }
        let selector = get(rt, this, &SELECTOR)?;
        let map = call_method(rt, selector, &GET_MAP, &[])?;
        let key = call_method(rt, map, &GET, &[fd])?;
        if key.is_none() {
            return Ok(false);
        }
        let mask = get(rt, key, &EVENTS_ATTR)?;
        let data = get(rt, key, &DATA)?;
        let (reader, writer) = unpack_pair(rt, data)?;
        let flag = event_flag(rt, this, side)?;
        let inverted = number::unary_op(rt, number::UnaryOp::Invert, flag)?;
        let mask = number::inplace_op(rt, BinOp::And, mask, inverted)?;
        let selector = get(rt, this, &SELECTOR)?;
        if !truthy(rt, mask)? {
            call_method(rt, selector, &UNREGISTER, &[fd])?;
        } else {
            let data = match side {
                Side::Read => tuple::from_slice(rt, &[Value::NONE, writer])?,
                Side::Write => tuple::from_slice(rt, &[reader, Value::NONE])?,
            };
            call_method(rt, selector, &MODIFY, &[fd, mask, data])?;
        }
        let removed = if side == Side::Read { reader } else { writer };
        if removed.is_none() {
            return Ok(false);
        }
        call_method(rt, removed, &CANCEL, &[])?;
        Ok(true)
    }

    /// `self._remove_reader(fd)`.
    fn remove_reader_through(rt: &mut Rt, this: Value, fd: Value) -> PyResult<Value> {
        let found = protocol::method(rt, this, &REMOVE_READER_INNER)?;
        if found.is(Self::PY__REMOVE_READER) {
            return Self::remove_handler(rt, this, fd, Side::Read).map(Value::from_bool);
        }
        found.call(rt, &[fd], Value::NONE)
    }

    /// `self._remove_writer(fd)`.
    fn remove_writer_through(rt: &mut Rt, this: Value, fd: Value) -> PyResult<Value> {
        let found = protocol::method(rt, this, &REMOVE_WRITER_INNER)?;
        if found.is(Self::PY__REMOVE_WRITER) {
            return Self::remove_handler(rt, this, fd, Side::Write).map(Value::from_bool);
        }
        found.call(rt, &[fd], Value::NONE)
    }

    /// `self._add_callback(handle)`.
    fn add_callback_through(rt: &mut Rt, this: Value, handle: Value) -> PyResult<()> {
        let found = protocol::method(rt, this, &ADD_CALLBACK)?;
        if found.is(BaseEventLoop::PY__ADD_CALLBACK) {
            return BaseEventLoop::add_callback(rt, this, handle);
        }
        found.call(rt, &[handle], Value::NONE).map(drop)
    }

    /// `BaseSelectorEventLoop._process_events`.
    pub(super) fn process_events(rt: &mut Rt, this: Value, event_list: Value) -> PyResult<()> {
        if let Some(items) = Gc::<objects::list::List>::exact(event_list)
            && objects::list::len(items) == 0
        {
            return Ok(());
        }
        let read_flag = event_flag(rt, this, Side::Read)?;
        let write_flag = event_flag(rt, this, Side::Write)?;
        let iterator = objects::container::iter(rt, event_list)?;
        while let Some(event) = objects::container::next(rt, iterator)? {
            let (key, mask) = unpack_pair(rt, event)?;
            let fileobj = get(rt, key, &FILEOBJ)?;
            let data = get(rt, key, &DATA)?;
            let (reader, writer) = unpack_pair(rt, data)?;
            for (flag, handle, side) in [(read_flag, reader, Side::Read), (write_flag, writer, Side::Write)] {
                let hit = number::binary_op(rt, BinOp::And, mask, flag)?;
                if !truthy(rt, hit)? || handle.is_none() {
                    continue;
                }
                let cancelled = get(rt, handle, &CANCELLED)?;
                if truthy(rt, cancelled)? {
                    match side {
                        Side::Read => Self::remove_reader_through(rt, this, fileobj)?,
                        Side::Write => Self::remove_writer_through(rt, this, fileobj)?,
                    };
                } else {
                    Self::add_callback_through(rt, this, handle)?;
                }
            }
        }
        Ok(())
    }
}

// ── the module body ──────────────────────────────────────────────────────────────────────

/// Builds `asyncio.selector_events` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(&mut vm.rt, &["BaseSelectorEventLoop"])?;
    bind_name(vm, target, "__all__", all)?;
    for name in ["collections", "errno", "functools", "itertools", "os", "selectors", "socket", "warnings", "weakref"] {
        let imported = import(vm, name)?;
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
        ("base_events", "asyncio.base_events"),
        ("constants", "asyncio.constants"),
        ("events", "asyncio.events"),
        ("futures", "asyncio.futures"),
        ("protocols", "asyncio.protocols"),
        ("sslproto", "asyncio.sslproto"),
        ("transports", "asyncio.transports"),
        ("trsock", "asyncio.trsock"),
    ] {
        import_sibling(vm, target, name, dotted)?;
    }
    let log = import(vm, "asyncio.log")?;
    let logger = read(&mut vm.rt, log, "logger")?;
    bind_name(vm, target, "logger", logger)?;

    // _HAS_SENDMSG = hasattr(socket.socket, 'sendmsg')
    let socket = lookup(vm, target, "socket")?;
    let class = read(&mut vm.rt, socket, "socket")?;
    let sendmsg = intern::intern_static(&mut vm.rt, "sendmsg")?;
    let mut has_sendmsg = objects::attribute::getattr_opt(&mut vm.rt, class, sendmsg)?.is_some();
    bind_name(vm, target, "_HAS_SENDMSG", Value::from_bool(has_sendmsg))?;
    if has_sendmsg {
        let os = lookup(vm, target, "os")?;
        let sysconf = read(&mut vm.rt, os, "sysconf")?;
        let name = objects::string::from_str(&mut vm.rt, "SC_IOV_MAX")?;
        match call(&mut vm.rt, sysconf, &[name]) {
            Ok(limit) => bind_name(vm, target, "SC_IOV_MAX", limit)?,
            Err(_) if vm.rt.catch(Exc::OSError) => {
                // Fallback to send
                has_sendmsg = false;
                bind_name(vm, target, "_HAS_SENDMSG", Value::from_bool(has_sendmsg))?;
            }
            Err(raised) => return Err(raised),
        }
    }
    if !has_sendmsg {
        // The source binds no SC_IOV_MAX then.
        let key = intern::intern_static(&mut vm.rt, "SC_IOV_MAX")?;
        objects::dict::remove(&mut vm.rt, target.namespace, key)?;
    }

    members::instantiate(vm, target, &members::ASYNCIO__SELECTOR_EVENTS)?;
    // The transports follow the loop class in the module: they wait in the namespace.
    take_holders(vm, target, &HOLDERS, &["BaseSelectorEventLoop"])?;
    let class = BaseSelectorEventLoop::PY.create(vm, target)?;
    vm.set_state(&HOLDERS, Value::UNBOUND);
    bind_name(vm, target, "BaseSelectorEventLoop", class)
}
