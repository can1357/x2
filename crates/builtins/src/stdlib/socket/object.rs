//! The `_socket.socket` type: descriptor state, timeouts and the data-transfer methods.

use core::cell::Cell;
use core::ffi::c_int;
use std::time::{Duration, Instant};

use abi::Value;
use objects::buffer::{self, RawSlice, RawSliceMut};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, bytes, int, native,
    number, repr, string, tuple, typeops,
};
use vm::{TypeKey, VmThread};

use super::address::{self, SockAddr, small};
use super::{
    Failure, audit, bind, c_int as c_int_arg, check_signals, default_timeout, errno, last_error,
    os_error, parse_timeout, remaining, set_cloexec, ssize, timeout_error, timeout_value,
    wait_ready,
};
use crate::stdlib::release;

/// Registry identity of `_socket.socket`.
pub static SOCKET_TYPE: TypeKey = TypeKey::new("_socket.socket");

const SOCKET_DOC: &str = "socket(family=AF_INET, type=SOCK_STREAM, proto=0) -> socket object\nsocket(family=-1, type=-1, proto=-1, fileno=None) -> socket object\n\nOpen a socket of the given type.  The family argument specifies the\naddress family; it defaults to AF_INET.  The type argument specifies\nwhether this is a stream (SOCK_STREAM, this is the default)\nor datagram (SOCK_DGRAM) socket.  The protocol argument defaults to 0,\nspecifying the default protocol.  Keyword arguments are accepted.\nThe socket is created as non-inheritable.\n\nWhen a fileno is passed in, family, type and proto are auto-detected,\nunless they are explicitly set.\n\nA socket object represents one endpoint of a network connection.\n\nMethods of socket objects (keyword arguments not allowed):\n\n_accept() -- accept connection, returning new socket fd and client address\nbind(addr) -- bind the socket to a local address\nclose() -- close the socket\nconnect(addr) -- connect the socket to a remote address\nconnect_ex(addr) -- connect, return an error code instead of an exception\ndup() -- return a new socket fd duplicated from fileno()\nfileno() -- return underlying file descriptor\ngetpeername() -- return remote address [*]\ngetsockname() -- return local address\ngetsockopt(level, optname[, buflen]) -- get socket options\ngettimeout() -- return timeout or None\nlisten([n]) -- start listening for incoming connections\nrecv(buflen[, flags]) -- receive data\nrecv_into(buffer[, nbytes[, flags]]) -- receive data (into a buffer)\nrecvfrom(buflen[, flags]) -- receive data and sender's address\nrecvfrom_into(buffer[, nbytes, [, flags]])\n  -- receive data and sender's address (into a buffer)\nsendall(data[, flags]) -- send all data\nsend(data[, flags]) -- send data, may not send all of it\nsendto(data[, flags], addr) -- send data to a given address\nsetblocking(bool) -- set or clear the blocking I/O flag\ngetblocking() -- return True if socket is blocking, False if non-blocking\nsetsockopt(level, optname, value[, optlen]) -- set socket options\nsettimeout(None | float) -- set or clear the timeout\nshutdown(how) -- shut down traffic in one or both directions\n\n [*] not available on all platforms!";

/// The native state of one socket object (CPython's `PySocketSockObject`).
pub(super) struct Socket {
    /// The descriptor, or `-1` once closed or detached.
    pub(super) fd: Cell<c_int>,
    /// The address family.
    pub(super) family: Cell<c_int>,
    /// The socket type, without the Linux `SOCK_NONBLOCK`/`SOCK_CLOEXEC` bits.
    pub(super) kind: Cell<c_int>,
    /// The protocol number.
    pub(super) proto: Cell<c_int>,
    /// Timeout in nanoseconds: `-1` blocking, `0` non-blocking, positive waits.
    pub(super) timeout: Cell<i64>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        let descriptor = self.fd.replace(-1);
        if descriptor >= 0 {
            // SAFETY: the socket owns this descriptor; closing it runs no Python code.
            unsafe { libc::close(descriptor) };
        }
    }
}

// SAFETY: Socket holds integers only; Drop closes only its own descriptor, without Python.
unsafe impl native::NativeObject for Socket {}

/// Registers `_socket.socket` once per interpreter.
pub(super) fn install(vm: &mut VmThread) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm.registered_type(&SOCKET_TYPE) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "socket",
            module: "_socket",
            doc: Some(SOCKET_DOC),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: METHODS,
        },
        &[],
    )?;
    vm.register_type(&SOCKET_TYPE, ty);
    Ok(ty)
}

/// The socket payload of `this`, or `TypeError` for a foreign receiver.
pub(super) fn state<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a Socket> {
    native::get::<Socket>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "descriptor requires a '_socket.socket' object but received a '{}'",
                rt.type_name(*this)
            ),
        )
    })
}

/// Sets or clears `O_NONBLOCK`, like CPython's `internal_setblocking`.
fn set_blocking(descriptor: c_int, block: bool) -> Result<(), c_int> {
    // SAFETY: F_GETFL has no variadic operand; the OS validates the descriptor.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags < 0 {
        return Err(errno());
    }
    let wanted = if block {
        flags & !libc::O_NONBLOCK
    } else {
        flags | libc::O_NONBLOCK
    };
    // SAFETY: F_SETFL consumes this scalar flags argument.
    if wanted != flags && unsafe { libc::fcntl(descriptor, libc::F_SETFL, wanted) } < 0 {
        return Err(errno());
    }
    Ok(())
}

/// The `SOCK_CLOEXEC` bit for `socket`/`socketpair` where the kernel supports it.
#[cfg(target_os = "linux")]
pub(super) const CLOEXEC_TYPE: c_int = libc::SOCK_CLOEXEC;
/// The `SOCK_CLOEXEC` bit for `socket`/`socketpair` where the kernel supports it.
#[cfg(not(target_os = "linux"))]
pub(super) const CLOEXEC_TYPE: c_int = 0;

/// Fills a socket's state, like CPython's `init_sockobject`.
pub(super) fn initialize(
    rt: &mut Rt,
    sock: &Socket,
    descriptor: c_int,
    family: c_int,
    kind: c_int,
    proto: c_int,
) -> PyResult<()> {
    sock.fd.set(descriptor);
    sock.family.set(family);
    #[cfg(target_os = "linux")]
    sock.kind
        .set(kind & !(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC));
    #[cfg(not(target_os = "linux"))]
    sock.kind.set(kind);
    sock.proto.set(proto);
    #[cfg(target_os = "linux")]
    if kind & libc::SOCK_NONBLOCK != 0 {
        sock.timeout.set(0);
        return Ok(());
    }
    let timeout = default_timeout(rt);
    sock.timeout.set(timeout);
    if timeout >= 0 {
        set_blocking(descriptor, false).map_err(|code| os_error(rt, code))?;
    }
    Ok(())
}

/// Wraps an open descriptor in a new `_socket.socket` (CPython's `new_sockobject`).
pub(super) fn wrap(
    rt: &mut Rt,
    descriptor: c_int,
    family: c_int,
    kind: c_int,
    proto: c_int,
) -> PyResult<Value> {
    let ty = super::registered(rt, &SOCKET_TYPE);
    let object = native::alloc(rt, ty, closed_socket())?;
    let sock = native::get::<Socket>(&object).expect("socket payload");
    initialize(rt, sock, descriptor, family, kind, proto)?;
    Ok(object)
}

const fn closed_socket() -> Socket {
    Socket {
        fd: Cell::new(-1),
        family: Cell::new(libc::AF_INET),
        kind: Cell::new(libc::SOCK_STREAM),
        proto: Cell::new(0),
        timeout: Cell::new(-1),
    }
}

/// Retries `attempt` like CPython's `sock_call_ex`: wait for readiness (timeout mode, and
/// always for `connect`), call, retry `EINTR` after running signal handlers, and retry
/// `EWOULDBLOCK` while time remains. The wait and every `attempt` run with the GIL released;
/// `attempt` gets the descriptor read afresh before each call (another thread may close the
/// socket meanwhile) and follows the rules of [`release::released`].
pub(super) fn call_ex<T: Send>(
    rt: &mut Rt,
    sock: &Socket,
    writing: bool,
    connect: bool,
    timeout: i64,
    mut attempt: impl FnMut(c_int) -> Result<T, c_int> + Send,
) -> PyResult<Result<T, Failure>> {
    let has_timeout = timeout > 0;
    let deadline = has_timeout
        .then(|| Instant::now().checked_add(Duration::from_nanos(timeout as u64)))
        .flatten();
    let signal = if timeout == 0 {
        None
    } else {
        release::interrupt_signal(rt)
    };
    loop {
        if has_timeout || connect || (timeout < 0 && signal.is_some()) {
            let descriptor = sock.fd.get();
            let ready = if let Some(signal) = signal.as_deref() {
                if descriptor < 0 {
                    Ok(true)
                } else {
                    let mut events = if writing { libc::POLLOUT } else { libc::POLLIN };
                    if connect {
                        events |= libc::POLLERR;
                    }
                    release::poll_fd_interruptible(rt, descriptor, events, deadline, signal)?
                }
            } else {
                let interval = match deadline {
                    Some(deadline) => remaining(deadline),
                    None => Some(timeout),
                };
                match interval {
                    None => Ok(false),
                    // A closed socket counts as ready, as in CPython's `internal_select`.
                    Some(_) if descriptor < 0 => Ok(true),
                    Some(interval) => {
                        release::released(rt, || wait_ready(descriptor, writing, connect, interval))
                    }
                }
            };
            match ready {
                Ok(true) => {}
                Ok(false) => return Ok(Err(Failure::Timeout)),
                Err(libc::EINTR) => {
                    check_signals(rt)?;
                    continue;
                }
                Err(code) => return Ok(Err(Failure::Errno(code))),
            }
        }
        let code = loop {
            let descriptor = sock.fd.get();
            match release::released(rt, || attempt(descriptor)) {
                Ok(value) => return Ok(Ok(value)),
                Err(libc::EINTR) => check_signals(rt)?,
                Err(code) => break code,
            }
        };
        if sock.timeout.get() > 0 && (code == libc::EWOULDBLOCK || code == libc::EAGAIN) {
            continue;
        }
        return Ok(Err(Failure::Errno(code)));
    }
}

/// Runs `attempt` with the socket's own timeout, raising on failure (`sock_call`).
pub(super) fn sock_call<T: Send>(
    rt: &mut Rt,
    sock: &Socket,
    writing: bool,
    attempt: impl FnMut(c_int) -> Result<T, c_int> + Send,
) -> PyResult<T> {
    let timeout = sock.timeout.get();
    match call_ex(rt, sock, writing, false, timeout, attempt)? {
        Ok(value) => Ok(value),
        Err(failure) => Err(failure.raise(rt)),
    }
}

/// Caller flags under which a `MSG_DONTWAIT` attempt is not the call itself made early:
/// `MSG_WAITALL` would return short, and a `MSG_PEEK` loop consumes nothing, so holding the
/// GIL across it could keep a producer thread of this process waiting.
const NOT_QUICK: c_int = libc::MSG_PEEK | libc::MSG_WAITALL;

/// Whether `send` honours `MSG_DONTWAIT` on a blocking socket. Darwin's does not when the
/// send buffer has no room at all (it waits, for stream and datagram sockets alike), so a
/// quick attempt there could block with the GIL held while the draining thread waits for it:
/// `sendall` chunks then take the released path only.
const SEND_DONTWAIT: bool = !cfg!(target_vendor = "apple");

/// [`call_ex`] for a receive or a send that `MSG_DONTWAIT` makes non-blocking (ADR 0211).
/// When the socket would wait (blocking, or with a timeout) and `flags` allow it, the call is
/// first made with `MSG_DONTWAIT` and the GIL held: data already there is received, and room
/// already there filled, without letting another thread take the GIL for a call that cannot
/// block. Its error is the call's (a pending error such as `ECONNRESET` is reported once, so
/// it is never retried); only when it would block (or was interrupted) does the call go
/// through [`call_ex`] as before, with the GIL released for the readiness wait and the call.
/// `attempt` receives the descriptor and the flags to add to its own.
fn call_quick<T: Send>(
    rt: &mut Rt,
    sock: &Socket,
    writing: bool,
    timeout: i64,
    flags: c_int,
    mut attempt: impl FnMut(c_int, c_int) -> Result<T, c_int> + Send,
) -> PyResult<Result<T, Failure>> {
    let descriptor = sock.fd.get();
    if timeout != 0 && flags & NOT_QUICK == 0 && descriptor >= 0 {
        match attempt(descriptor, libc::MSG_DONTWAIT) {
            Ok(value) => return Ok(Ok(value)),
            Err(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => {}
            Err(libc::EINTR) => check_signals(rt)?,
            Err(code) => return Ok(Err(Failure::Errno(code))),
        }
    }
    call_ex(rt, sock, writing, false, timeout, |fd| attempt(fd, 0))
}

/// Pins a `w*` argument before converting flags/count. Only acquisition errors
/// are translated to the socket method's `TypeError`; conversion and syscall
/// errors inside the pin propagate unchanged.
fn with_writable<T>(
    rt: &mut Rt,
    target: Value,
    function: &str,
    body: impl FnOnce(&mut Rt, RawSliceMut) -> PyResult<T>,
) -> PyResult<T> {
    match buffer::with_writable_export(rt, target, |rt, span| Ok(body(rt, span))) {
        Ok(result) => result,
        Err(_) if rt.pending_matches(Exc::TypeError) || rt.pending_matches(Exc::BufferError) => {
            rt.clear_exception();
            Err(rt.raise(
                Exc::TypeError,
                format!("{function}() argument 1 must be read-write bytes-like object, not {}", rt.type_name(target)),
            ))
        }
        Err(error) => Err(error),
    }
}

fn new(rt: &mut Rt, class: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("socket.__new__ class");
    native::alloc(rt, class, closed_socket())
}

/// Reads an `int` socket option, returning `errno` on failure.
fn int_option(descriptor: c_int, level: c_int, name: c_int) -> Result<c_int, c_int> {
    let mut value: c_int = 0;
    let mut length = size_of::<c_int>() as libc::socklen_t;
    // SAFETY: value and length are writable and describe an int-sized option buffer.
    let result = unsafe {
        libc::getsockopt(
            descriptor,
            level,
            name,
            (&raw mut value).cast(),
            &raw mut length,
        )
    };
    if result < 0 { Err(errno()) } else { Ok(value) }
}

fn optional_int(rt: &mut Rt, value: Value, default: c_int) -> PyResult<c_int> {
    if value.is_missing() {
        Ok(default)
    } else {
        c_int_arg(rt, value)
    }
}

fn init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let [family, kind, proto, fileno] = bind(
        rt,
        "socket",
        args,
        names,
        ["family", "type", "proto", "fileno"],
        0,
    )?;
    let mut family = optional_int(rt, family, -1)?;
    let mut kind = optional_int(rt, kind, -1)?;
    let mut proto = optional_int(rt, proto, -1)?;
    audit(
        rt,
        "socket.__new__",
        &[
            this,
            small(i64::from(family)),
            small(i64::from(kind)),
            small(i64::from(proto)),
        ],
    )?;
    let descriptor = if fileno.is_missing() || fileno.is_none() {
        if family == -1 {
            family = libc::AF_INET;
        }
        if kind == -1 {
            kind = libc::SOCK_STREAM;
        }
        if proto == -1 {
            proto = 0;
        }
        // SAFETY: socket takes scalar arguments; the kernel validates them.
        let descriptor = unsafe { libc::socket(family, kind | CLOEXEC_TYPE, proto) };
        if descriptor < 0 {
            return Err(last_error(rt));
        }
        if CLOEXEC_TYPE == 0
            && let Err(code) = set_cloexec(descriptor)
        {
            // SAFETY: the descriptor was created above and is not shared yet.
            unsafe { libc::close(descriptor) };
            return Err(os_error(rt, code));
        }
        descriptor
    } else {
        let integer = number::index(rt, fileno)?;
        let Some(number) = int::to_i64(integer) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            ));
        };
        if number < 0 {
            return Err(rt.raise(Exc::ValueError, "negative file descriptor"));
        }
        let Ok(descriptor) = c_int::try_from(number) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            ));
        };
        // CPython validates every descriptor this way: a bad descriptor or a non-socket
        // fails even when the family is given.
        let mut address = SockAddr::empty();
        // SAFETY: address is a writable sockaddr_storage with its length.
        let result =
            unsafe { libc::getsockname(descriptor, address.as_mut_ptr(), &raw mut address.len) };
        if result == 0 {
            if family == -1 {
                family = address.family();
            }
        } else {
            let code = errno();
            if family == -1 || code == libc::EBADF || code == libc::ENOTSOCK {
                return Err(os_error(rt, code));
            }
        }
        if kind == -1 {
            kind = int_option(descriptor, libc::SOL_SOCKET, libc::SO_TYPE)
                .map_err(|code| os_error(rt, code))?;
        }
        if proto == -1 {
            #[cfg(target_os = "linux")]
            {
                proto = int_option(descriptor, libc::SOL_SOCKET, libc::SO_PROTOCOL)
                    .map_err(|code| os_error(rt, code))?;
            }
            #[cfg(not(target_os = "linux"))]
            {
                proto = 0;
            }
        }
        descriptor
    };
    // SAFETY: `this` is the live socket. `initialize` takes ownership even on a later error.
    unsafe { gc::Heap::clear_finalizer_inert(objects::object_of(this).expect("socket")) };
    initialize(rt, sock, descriptor, family, kind, proto)?;
    Ok(Value::NONE)
}

fn socket_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let text = format!(
        "<socket object, fd={}, family={}, type={}, proto={}>",
        sock.fd.get(),
        sock.family.get(),
        sock.kind.get(),
        sock.proto.get()
    );
    string::from_str(rt, &text)
}

fn finalize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Some(sock) = native::get::<Socket>(&this) else {
        return Ok(Value::NONE);
    };
    if sock.fd.get() < 0 {
        return Ok(Value::NONE);
    }
    let warned = (|| {
        let rendered = repr::repr(rt, this)?;
        let rendered = Gc::<string::Str>::downcast(rendered).expect("repr string");
        let message = format!("unclosed {}", *rendered);
        // SAFETY: native entry points receive the executing thread's linked runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let category = vm.rt.ty(BuiltinType::ResourceWarning).value(&vm.rt);
        crate::stdlib::warnings::warn_with_source(vm, category, &message, 1, this)
    })();
    if warned.is_err() {
        let is_warning = rt.pending_matches(Exc::Warning);
        let exception = rt.take_exception();
        if is_warning {
            let message = if let Ok(rendered) = repr::repr(rt, this) {
                let rendered = Gc::<string::Str>::downcast(rendered).expect("repr string");
                format!("Exception ignored while finalizing socket {}", *rendered)
            } else {
                rt.clear_exception();
                "Exception ignored while finalizing socket".to_owned()
            };
            rt.report_unraisable(exception, Value::NONE, &message);
        }
    }
    let descriptor = sock.fd.replace(-1);
    if descriptor >= 0 {
        // SAFETY: the socket owned this descriptor; EINTR is deliberately not retried.
        unsafe { libc::close(descriptor) };
    }
    Ok(Value::NONE)
}

/// Accepts one connection as a close-on-exec descriptor, returning `errno` on failure.
fn accept_raw(descriptor: c_int, address: &mut SockAddr, family: c_int) -> Result<c_int, c_int> {
    #[cfg(target_os = "linux")]
    {
        // An `AF_ALG` socket accepts no address (the kernel aborts the call): CPython passes
        // none and returns `None` for it.
        let (name, length) = if family == libc::AF_ALG {
            address.len = 0;
            (core::ptr::null_mut(), core::ptr::null_mut())
        } else {
            (address.as_mut_ptr(), &raw mut address.len)
        };
        // SAFETY: name/length are null or address's writable storage and its length.
        let accepted = unsafe { libc::accept4(descriptor, name, length, libc::SOCK_CLOEXEC) };
        if accepted < 0 {
            Err(errno())
        } else {
            Ok(accepted)
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = family;
        // SAFETY: address is writable sockaddr storage with its length.
        let accepted =
            unsafe { libc::accept(descriptor, address.as_mut_ptr(), &raw mut address.len) };
        if accepted < 0 {
            return Err(errno());
        }
        if let Err(code) = set_cloexec(accepted) {
            // SAFETY: the descriptor was accepted above and is not shared yet.
            unsafe { libc::close(accepted) };
            return Err(code);
        }
        Ok(accepted)
    }
}

fn accept(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let family = sock.family.get();
    let (descriptor, address) = sock_call(rt, sock, false, |fd| {
        let mut address = SockAddr::empty();
        accept_raw(fd, &mut address, family).map(|accepted| (accepted, address))
    })?;
    let address = match address::to_python(rt, &address) {
        Ok(address) => address,
        Err(error) => {
            // SAFETY: the accepted descriptor is owned here and not shared yet.
            unsafe { libc::close(descriptor) };
            return Err(error);
        }
    };
    tuple::from_slice(rt, &[small(i64::from(descriptor)), address])
}

fn bind_address(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let address = address::parse_for(rt, sock, value, "bind")?;
    audit(rt, "socket.bind", &[this, value])?;
    // SAFETY: address holds len initialized bytes of a sockaddr.
    if unsafe { libc::bind(sock.fd.get(), address.as_ptr(), address.len) } < 0 {
        return Err(last_error(rt));
    }
    Ok(Value::NONE)
}

/// `socket.close()` (CPython's `sock_close`): closes with the GIL released and does not retry
/// `EINTR`.
fn close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let descriptor = sock.fd.replace(-1);
    descriptor_gone(rt, this);
    if descriptor >= 0 {
        let closed = release::released(rt, || {
            // SAFETY: the socket owned this descriptor and has forgotten it.
            release::check(unsafe { libc::close(descriptor) })
        });
        if let Err(code) = closed
            && code != libc::ECONNRESET
        {
            return Err(os_error(rt, code));
        }
    }
    Ok(Value::NONE)
}

/// Completes a non-blocking connect by reading `SO_ERROR` (CPython's `sock_connect_impl`).
fn connect_finished(descriptor: c_int) -> Result<(), c_int> {
    match int_option(descriptor, libc::SOL_SOCKET, libc::SO_ERROR)? {
        0 | libc::EISCONN => Ok(()),
        code => Err(code),
    }
}

/// Connects like CPython's `internal_connect` (`connect` and the completion wait run with the
/// GIL released); returns the error code instead of raising when `raise` is false.
fn internal_connect(
    rt: &mut Rt,
    sock: &Socket,
    address: &SockAddr,
    raise: bool,
) -> PyResult<c_int> {
    let descriptor = sock.fd.get();
    // On an interruptible blocking socket, make connect non-blocking for the handshake so
    // `call_ex` waits on `poll([socket, wake_fd])` and restores blocking mode afterwards.
    let temp_nonblock = descriptor >= 0
        && sock.timeout.get() < 0
        && release::interrupt_signal(rt).is_some()
        && {
            check_signals(rt)?;
            set_blocking(descriptor, false).is_ok()
        };
    let restore = |sock: &Socket| {
        if temp_nonblock && sock.fd.get() == descriptor {
            let _ = set_blocking(descriptor, true);
        }
    };
    let connected = release::released(rt, || {
        // SAFETY: address holds len initialized bytes of a sockaddr.
        release::check(unsafe { libc::connect(descriptor, address.as_ptr(), address.len) })
    });
    let Err(code) = connected else {
        restore(sock);
        return Ok(0);
    };
    let wait = if code == libc::EINTR {
        if let Err(raised) = check_signals(rt) {
            restore(sock);
            return Err(raised);
        }
        sock.timeout.get() != 0
    } else {
        (sock.timeout.get() > 0 || temp_nonblock) && code == libc::EINPROGRESS
    };
    if !wait {
        restore(sock);
        return if raise {
            Err(os_error(rt, code))
        } else {
            Ok(code)
        };
    }
    let timeout = sock.timeout.get();
    let result = call_ex(rt, sock, true, true, timeout, connect_finished);
    restore(sock);
    match result? {
        Ok(()) => Ok(0),
        Err(failure) if raise => Err(failure.raise(rt)),
        Err(failure) => Ok(failure.code()),
    }
}

fn connect(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let address = address::parse_for(rt, sock, value, "connect")?;
    audit(rt, "socket.connect", &[this, value])?;
    internal_connect(rt, sock, &address, true)?;
    Ok(Value::NONE)
}

fn connect_ex(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let address = address::parse_for(rt, sock, value, "connect_ex")?;
    audit(rt, "socket.connect", &[this, value])?;
    let code = internal_connect(rt, sock, &address, false)?;
    Ok(small(i64::from(code)))
}

/// `finalize` on a descriptorless socket returns before calling Python. An override may not.
fn descriptor_gone(rt: &mut Rt, this: Value) {
    let base = super::registered(rt, &SOCKET_TYPE);
    if rt.type_of(this).slot(objects::Slot::Del) == base.slot(objects::Slot::Del) {
        // SAFETY: the live receiver has no descriptor and still uses the native finalizer.
        // Reinitialization, class assignment and replacing that slot all clear the hint.
        unsafe { gc::Heap::mark_finalizer_inert(objects::object_of(this).expect("socket")) };
    }
}

fn detach(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let fd = sock.fd.replace(-1);
    descriptor_gone(rt, this);
    Ok(small(i64::from(fd)))
}

fn fileno(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    Ok(small(i64::from(sock.fd.get())))
}

fn name_of(rt: &mut Rt, this: Value, peer: bool) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let mut address = SockAddr::empty();
    // SAFETY: address is writable sockaddr storage with its length.
    let result = unsafe {
        if peer {
            libc::getpeername(sock.fd.get(), address.as_mut_ptr(), &raw mut address.len)
        } else {
            libc::getsockname(sock.fd.get(), address.as_mut_ptr(), &raw mut address.len)
        }
    };
    if result < 0 {
        return Err(last_error(rt));
    }
    address::to_python_for(rt, sock, &address)
}

fn getsockname(rt: &mut Rt, this: Value) -> PyResult<Value> {
    name_of(rt, this, false)
}

fn getpeername(rt: &mut Rt, this: Value) -> PyResult<Value> {
    name_of(rt, this, true)
}

fn getsockopt(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let level = c_int_arg(rt, args[0])?;
    let name = c_int_arg(rt, args[1])?;
    let Some(&length) = args.get(2) else {
        let value = int_option(sock.fd.get(), level, name).map_err(|code| os_error(rt, code))?;
        return Ok(small(i64::from(value)));
    };
    let length = c_int_arg(rt, length)?;
    if length <= 0 || length > 1024 {
        return Err(rt.raise(Exc::OSError, "getsockopt buflen out of range"));
    }
    let mut data = vec![0_u8; length as usize];
    let mut size = length as libc::socklen_t;
    // SAFETY: data is writable for size bytes.
    let result = unsafe {
        libc::getsockopt(
            sock.fd.get(),
            level,
            name,
            data.as_mut_ptr().cast(),
            &raw mut size,
        )
    };
    if result < 0 {
        return Err(last_error(rt));
    }
    bytes::from_bytes(rt, &data[..(size as usize).min(data.len())])
}

/// `setsockopt(level, option, value: int | buffer)` or `(level, option, None, optlen)`
/// with CPython 3.15's argument checks.
fn setsockopt(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let descriptor = sock.fd.get();
    if args.len() < 3 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "setsockopt() takes at least 3 arguments ({} given)",
                args.len()
            ),
        ));
    }
    if args.len() > 4 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "setsockopt() takes at most 4 arguments ({} given)",
                args.len()
            ),
        ));
    }
    let level = c_int_arg(rt, args[0])?;
    let name = c_int_arg(rt, args[1])?;
    let value = args[2];
    let length = match args.get(3) {
        Some(&length) => Some(super::u32_mask(rt, length)?),
        None => None,
    };
    if length.is_none() && value.is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            "setsockopt() requires 4 arguments when the third argument is None",
        ));
    }
    if length.is_some() && !value.is_none() {
        let ty = rt.type_of(value);
        let type_name = typeops::fully_qualified_name(rt, ty)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "setsockopt() only takes 4 arguments when the third argument is None (got {type_name})"
            ),
        ));
    }
    let result = if value.is_int_or_bool()
        || value.is_bigint()
        || rt.type_of(value).slot(objects::Slot::Index).is_some()
    {
        let flag = c_int_arg(rt, value)?;
        // SAFETY: flag is a readable int of the declared size.
        unsafe {
            libc::setsockopt(
                descriptor,
                level,
                name,
                (&raw const flag).cast(),
                size_of::<c_int>() as libc::socklen_t,
            )
        }
    } else if let Some(length) = length {
        // SAFETY: a null option value with a length is the documented NULL form.
        unsafe { libc::setsockopt(descriptor, level, name, core::ptr::null(), length) }
    } else if rt.type_of(value).buffer_ops().is_some() {
        let data = buffer::to_vec(rt, value)?;
        // SAFETY: data is readable for its length.
        unsafe {
            libc::setsockopt(
                descriptor,
                level,
                name,
                data.as_ptr().cast(),
                data.len() as libc::socklen_t,
            )
        }
    } else {
        let ty = rt.type_of(value);
        let type_name = typeops::fully_qualified_name(rt, ty)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("socket option should be int, bytes-like object or None (got {type_name})"),
        ));
    };
    if result < 0 {
        return Err(last_error(rt));
    }
    Ok(Value::NONE)
}

fn listen(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let backlog = match args.first() {
        Some(&value) => c_int_arg(rt, value)?.max(0),
        None => libc::SOMAXCONN.min(128),
    };
    // SAFETY: listen takes scalar arguments; the kernel validates them.
    if unsafe { libc::listen(sock.fd.get(), backlog) } < 0 {
        return Err(last_error(rt));
    }
    Ok(Value::NONE)
}

/// Allocates an uninitialized receive buffer, raising `MemoryError` when impossible.
fn receive_buffer(rt: &mut Rt, size: usize) -> PyResult<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(size)
        .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
    Ok(data)
}

fn flags_argument(rt: &mut Rt, args: &[Value], index: usize) -> PyResult<c_int> {
    match args.get(index) {
        Some(&value) if !value.is_missing() => c_int_arg(rt, value),
        _ => Ok(0),
    }
}

fn buffer_size(rt: &mut Rt, value: Value, function: &str) -> PyResult<usize> {
    let size = ssize(rt, value)?;
    usize::try_from(size).map_err(|_| {
        rt.raise(
            Exc::ValueError,
            format!("negative buffersize in {function}"),
        )
    })
}

fn recv(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let size = buffer_size(rt, args[0], "recv")?;
    let flags = flags_argument(rt, args, 1)?;
    let mut data = receive_buffer(rt, size)?;
    let timeout = sock.timeout.get();
    let count = call_quick(rt, sock, false, timeout, flags, |fd, quick| {
        let spare = data.spare_capacity_mut();
        // SAFETY: spare is writable for size bytes; recv initializes the bytes it reports.
        release::check_size(unsafe {
            libc::recv(fd, spare.as_mut_ptr().cast(), size, flags | quick)
        })
    })?
    .map_err(|failure| failure.raise(rt))?;
    // SAFETY: recv initialized count <= size bytes of the reserved storage.
    unsafe { data.set_len(count) };
    bytes::from_bytes(rt, &data)
}

fn recvfrom(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let size = buffer_size(rt, args[0], "recvfrom")?;
    let flags = flags_argument(rt, args, 1)?;
    let mut data = receive_buffer(rt, size)?;
    let timeout = sock.timeout.get();
    let (count, address) = call_quick(rt, sock, false, timeout, flags, |fd, quick| {
        let mut address = SockAddr::empty();
        let spare = data.spare_capacity_mut();
        // SAFETY: spare is writable for size bytes and address is writable sockaddr storage.
        let result = unsafe {
            libc::recvfrom(
                fd,
                spare.as_mut_ptr().cast(),
                size,
                flags | quick,
                address.as_mut_ptr(),
                &raw mut address.len,
            )
        };
        release::check_size(result).map(|count| (count, address))
    })?
    .map_err(|failure| failure.raise(rt))?;
    // SAFETY: recvfrom initialized count <= size bytes of the reserved storage.
    unsafe { data.set_len(count) };
    let data = bytes::from_bytes(rt, &data)?;
    let address = address::to_python(rt, &address)?;
    tuple::from_slice(rt, &[data, address])
}

/// `recv_into(buffer[, nbytes[, flags]])`: receives into the pinned buffer with the GIL
/// released.
fn recv_into(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let [target, nbytes, flags] = bind(
        rt,
        "recv_into",
        args,
        names,
        ["buffer", "nbytes", "flags"],
        1,
    )?;
    let received = with_writable(rt, target, "recv_into", |rt, mut output| {
        let capacity = output.nbytes();
        let requested = if nbytes.is_missing() {
            0
        } else {
            ssize(rt, nbytes)?
        };
        let flags = flags_argument(rt, &[flags], 0)?;
        if requested < 0 {
            return Err(rt.raise(Exc::ValueError, "negative buffersize in recv_into"));
        }
        let length = if requested == 0 {
            capacity
        } else if capacity < requested as usize {
            return Err(rt.raise(Exc::ValueError, "buffer too small for requested bytes"));
        } else {
            requested as usize
        };
        let timeout = sock.timeout.get();
        call_quick(rt, sock, false, timeout, flags, |fd, quick| {
            // SAFETY: output is writable for its length, which bounds `length`.
            release::check_size(unsafe {
                libc::recv(fd, output.as_mut_ptr().cast(), length, flags | quick)
            })
        })
    })?;
    let count = received.map_err(|failure| failure.raise(rt))?;
    int::from_i64(rt, count as i64)
}

fn recvfrom_into(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let [target, nbytes, flags] = bind(
        rt,
        "recvfrom_into",
        args,
        names,
        ["buffer", "nbytes", "flags"],
        1,
    )?;
    let received = with_writable(rt, target, "recvfrom_into", |rt, mut output| {
        let capacity = output.nbytes();
        let requested = if nbytes.is_missing() {
            0
        } else {
            ssize(rt, nbytes)?
        };
        let flags = flags_argument(rt, &[flags], 0)?;
        if requested < 0 {
            return Err(rt.raise(Exc::ValueError, "negative buffersize in recvfrom_into"));
        }
        let length = if requested == 0 {
            capacity
        } else if requested as usize > capacity {
            return Err(rt.raise(
                Exc::ValueError,
                "nbytes is greater than the length of the buffer",
            ));
        } else {
            requested as usize
        };
        let timeout = sock.timeout.get();
        call_quick(rt, sock, false, timeout, flags, |fd, quick| {
            let mut address = SockAddr::empty();
            // SAFETY: output is writable for its length, which bounds `length`, and address
            // is writable sockaddr storage.
            let result = unsafe {
                libc::recvfrom(
                    fd,
                    output.as_mut_ptr().cast(),
                    length,
                    flags | quick,
                    address.as_mut_ptr(),
                    &raw mut address.len,
                )
            };
            release::check_size(result).map(|count| (count, address))
        })
    })?;
    let (count, address) = received.map_err(|failure| failure.raise(rt))?;
    let count = int::from_i64(rt, count as i64)?;
    let address = address::to_python(rt, &address)?;
    tuple::from_slice(rt, &[count, address])
}

/// Sends `data` once (CPython's `sock_send_impl`), with the GIL released.
fn send_once(
    rt: &mut Rt,
    sock: &Socket,
    data: RawSlice,
    flags: c_int,
    timeout: i64,
) -> PyResult<Result<usize, Failure>> {
    call_ex(rt, sock, true, false, timeout, move |fd| {
        // SAFETY: callers hold the contiguous export pinned until the call returns.
        release::check_size(unsafe { libc::send(fd, data.as_ptr().cast(), data.nbytes(), flags) })
    })
}

/// `send(data[, flags])`: sends from the pinned buffer with the GIL released.
fn send(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let sent = buffer::with_raw_export(rt, args[0], |rt, data| {
        let flags = flags_argument(rt, args, 1)?;
        let timeout = sock.timeout.get();
        send_once(rt, sock, data, flags, timeout)
    })?;
    let count = sent.map_err(|failure| failure.raise(rt))?;
    int::from_i64(rt, count as i64)
}

/// `sendall(data[, flags])`: sends from the pinned buffer until done.
fn sendall(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    buffer::with_raw_export(rt, args[0], |rt, data| {
        let flags = flags_argument(rt, args, 1)?;
        send_all(rt, sock, data, flags)
    })?;
    Ok(Value::NONE)
}

/// The loop of CPython's `sock_sendall`: one deadline for the whole send, and signal handlers
/// run between chunks (a send interrupted by a signal may succeed partially). Each chunk is
/// first offered with the GIL held ([`call_quick`]) where `send` honours `MSG_DONTWAIT`
/// ([`SEND_DONTWAIT`]): a partial quick send only shortens what the loop sends next. A single
/// `send` stays a single blocking call, since a quick attempt could return short where the
/// blocking call sends everything.
fn send_all(rt: &mut Rt, sock: &Socket, data: RawSlice, flags: c_int) -> PyResult<()> {
    let timeout = sock.timeout.get();
    let deadline = (timeout > 0)
        .then(|| Instant::now().checked_add(Duration::from_nanos(timeout as u64)))
        .flatten();
    let mut offset = 0;
    loop {
        let interval = match deadline {
            Some(deadline) => match remaining(deadline) {
                Some(left) if left > 0 => left,
                _ => return Err(timeout_error(rt)),
            },
            None => timeout,
        };
        let rest = data.suffix(offset);
        let send = move |fd, quick| {
            // SAFETY: the caller holds the contiguous export pinned until the call returns.
            release::check_size(unsafe {
                libc::send(fd, rest.as_ptr().cast(), rest.nbytes(), flags | quick)
            })
        };
        let sent = if SEND_DONTWAIT {
            call_quick(rt, sock, true, interval, flags, send)?
        } else {
            call_ex(rt, sock, true, false, interval, move |fd| send(fd, 0))?
        };
        match sent {
            Ok(count) => offset += count,
            Err(failure) => return Err(failure.raise(rt)),
        }
        check_signals(rt)?;
        if offset >= data.nbytes() {
            return Ok(());
        }
    }
}

fn sendto(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let (data, flags, target) = match *args {
        [data, target] => (data, 0, target),
        [data, flags, target] => (data, c_int_arg(rt, flags)?, target),
        _ => {
            return Err(rt.raise(
                Exc::TypeError,
                format!("sendto() takes 2 or 3 arguments ({} given)", args.len()),
            ));
        }
    };
    let sent = buffer::with_raw_export(rt, data, |rt, payload| {
        let address = address::parse_for(rt, sock, target, "sendto")?;
        audit(rt, "socket.sendto", &[this, target])?;
        let timeout = sock.timeout.get();
        call_ex(rt, sock, true, false, timeout, move |fd| {
            // SAFETY: payload is readable for its length; address holds len initialized
            // bytes of a sockaddr.
            release::check_size(unsafe {
                libc::sendto(
                    fd,
                    payload.as_ptr().cast(),
                    payload.nbytes(),
                    flags,
                    address.as_ptr(),
                    address.len,
                )
            })
        })
    })?;
    let count = sent.map_err(|failure| failure.raise(rt))?;
    int::from_i64(rt, count as i64)
}

fn setblocking(rt: &mut Rt, this: Value, flag: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let block = number::truthy(rt, flag)?;
    sock.timeout.set(if block { -1 } else { 0 });
    set_blocking(sock.fd.get(), block).map_err(|code| os_error(rt, code))?;
    Ok(Value::NONE)
}

fn getblocking(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    Ok(Value::from_bool(sock.timeout.get() != 0))
}

fn settimeout(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let timeout = parse_timeout(rt, value)?;
    sock.timeout.set(timeout);
    set_blocking(sock.fd.get(), timeout < 0).map_err(|code| os_error(rt, code))?;
    Ok(Value::NONE)
}

fn gettimeout(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    Ok(timeout_value(sock.timeout.get()))
}

/// `shutdown(how)` (CPython's `sock_shutdown`), with the GIL released and no `EINTR` retry.
fn shutdown(rt: &mut Rt, this: Value, how: Value) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let how = c_int_arg(rt, how)?;
    let descriptor = sock.fd.get();
    let done = release::released(rt, || {
        // SAFETY: shutdown takes scalar arguments; the kernel validates them.
        release::check(unsafe { libc::shutdown(descriptor, how) })
    });
    if let Err(code) = done {
        return Err(os_error(rt, code));
    }
    Ok(Value::NONE)
}

fn family(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(state(rt, &this)?.family.get())))
}

fn kind(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(state(rt, &this)?.kind.get())))
}

fn proto(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(state(rt, &this)?.proto.get())))
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(init)),
    MethodDef::method("__repr__", NativeFn::NoArgs(socket_repr)),
    MethodDef::method("__del__", NativeFn::NoArgs(finalize)),
    MethodDef::method("_accept", NativeFn::NoArgs(accept)).with_doc(
        "_accept() -> (integer, address info)\n\nWait for an incoming connection.  Return a new socket file descriptor\nrepresenting the connection, and the address of the client.\nFor IP sockets, the address info is a pair (hostaddr, port).",
    ),
    MethodDef::method("bind", NativeFn::OneArg(bind_address)).with_doc(
        "bind(address)\n\nBind the socket to a local address.  For IP sockets, the address is a\npair (host, port); the host must refer to the local host. For raw packet\nsockets the address is a tuple (ifname, proto [,pkttype [,hatype [,addr]]])",
    ),
    MethodDef::method("close", NativeFn::NoArgs(close))
        .with_trace(|rt, this, args, names| {
            // Closing a live descriptor releases the GIL.
            if !args.is_empty() || !names.is_none() || native::get::<Socket>(&this)?.fd.get() >= 0 {
                return None;
            }
            Some(close(rt, this))
        })
        .with_doc("close()\n\nClose the socket.  It cannot be used after this call."),
    MethodDef::method("connect", NativeFn::OneArg(connect)).with_doc(
        "connect(address)\n\nConnect the socket to a remote address.  For IP sockets, the address\nis a pair (host, port).",
    ),
    MethodDef::method("connect_ex", NativeFn::OneArg(connect_ex)).with_doc(
        "connect_ex(address) -> errno\n\nThis is like connect(address), but returns an error code (the errno value)\ninstead of raising an exception when an error occurs.",
    ),
    MethodDef::method("detach", NativeFn::NoArgs(detach))
        .with_trace(|rt, this, args, names| {
            (args.is_empty() && names.is_none()).then(|| detach(rt, this))
        })
        .with_doc(
            "detach()\n\nClose the socket object without closing the underlying file descriptor.\nThe object cannot be used after this call, but the file descriptor\ncan be reused for other purposes.  The file descriptor is returned.",
        ),
    MethodDef::method("fileno", NativeFn::NoArgs(fileno))
        .with_doc("fileno() -> integer\n\nReturn the integer file descriptor of the socket."),
    MethodDef::method("getpeername", NativeFn::NoArgs(getpeername)).with_doc(
        "getpeername() -> address info\n\nReturn the address of the remote endpoint.  For IP sockets, the address\ninfo is a pair (hostaddr, port).",
    ),
    MethodDef::method("getsockname", NativeFn::NoArgs(getsockname)).with_doc(
        "getsockname() -> address info\n\nReturn the address of the local endpoint. The format depends on the\naddress family. For IPv4 sockets, the address info is a pair\n(hostaddr, port). For IPv6 sockets, the address info is a 4-tuple\n(hostaddr, port, flowinfo, scope_id).",
    ),
    MethodDef::method("getsockopt", NativeFn::Positional { min: 2, max: 3, f: getsockopt }).with_doc(
        "getsockopt(level, option[, buffersize]) -> value\n\nGet a socket option.  See the Unix manual for level and option.\nIf a nonzero buffersize argument is given, the return value is a\nstring of that length; otherwise it is an integer.",
    ),
    MethodDef::method("setsockopt", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: setsockopt }).with_doc(
        "setsockopt(level, option, value: int)\nsetsockopt(level, option, value: buffer)\nsetsockopt(level, option, None, optlen: int)\n\nSet a socket option.  See the Unix manual for level and option.\nThe value argument can either be an integer, a string buffer, or\nNone, optlen.",
    ),
    MethodDef::method("listen", NativeFn::Positional { min: 0, max: 1, f: listen }).with_doc(
        "listen([backlog])\n\nEnable a server to accept connections.  If backlog is specified, it must be\nat least 0 (if it is lower, it is set to 0); it specifies the number of\nunaccepted connections that the system will allow before refusing new\nconnections. If not specified, a default reasonable value is chosen.",
    ),
    MethodDef::method("recv", NativeFn::Positional { min: 1, max: 2, f: recv }).with_doc(
        "recv(buffersize[, flags]) -> data\n\nReceive up to buffersize bytes from the socket.  For the optional flags\nargument, see the Unix manual.  When no data is available, block until\nat least one byte is available or until the remote end is closed.  When\nthe remote end is closed and all data is read, return the empty string.",
    ),
    #[cfg(target_os = "linux")]
    MethodDef::method("sendmsg_afalg", NativeFn::Keywords(super::message::sendmsg_afalg)).with_doc(
        "sendmsg_afalg([msg], *, op[, iv[, assoclen[, flags=MSG_MORE]]])\n\nSet operation mode, IV and length of associated data for an AF_ALG\noperation socket.",
    ),
    MethodDef::method("recv_into", NativeFn::Keywords(recv_into)).with_doc(
        "recv_into(buffer, [nbytes[, flags]]) -> nbytes_read\n\nA version of recv() that stores its data into a buffer rather than creating\na new string.  Receive up to buffersize bytes from the socket.  If buffersize\nis not specified (or 0), receive up to the size available in the given buffer.\n\nSee recv() for documentation about the flags.",
    ),
    MethodDef::method("recvfrom", NativeFn::Positional { min: 1, max: 2, f: recvfrom }).with_doc(
        "recvfrom(buffersize[, flags]) -> (data, address info)\n\nLike recv(buffersize, flags) but also return the sender's address info.",
    ),
    MethodDef::method("recvfrom_into", NativeFn::Keywords(recvfrom_into)).with_doc(
        "recvfrom_into(buffer[, nbytes[, flags]]) -> (nbytes, address info)\n\nLike recv_into(buffer[, nbytes[, flags]]) but also return the sender's address info.",
    ),
    MethodDef::method("send", NativeFn::Positional { min: 1, max: 2, f: send }).with_doc(
        "send(data[, flags]) -> count\n\nSend a data string to the socket.  For the optional flags\nargument, see the Unix manual.  Return the number of bytes\nsent; this may be less than len(data) if the network is busy.",
    ),
    MethodDef::method("sendall", NativeFn::Positional { min: 1, max: 2, f: sendall }).with_doc(
        "sendall(data[, flags])\n\nSend a data string to the socket.  For the optional flags\nargument, see the Unix manual.  This calls send() repeatedly\nuntil all data is sent.  If an error occurs, it's impossible\nto tell how much data has been sent.",
    ),
    MethodDef::method("sendto", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: sendto }).with_doc(
        "sendto(data[, flags], address) -> count\n\nLike send(data, flags) but allows specifying the destination address.\nFor IP sockets, the address is a pair (hostaddr, port).",
    ),
    MethodDef::method("setblocking", NativeFn::OneArg(setblocking)).with_doc(
        "setblocking(flag)\n\nSet the socket to blocking (flag is true) or non-blocking (false).\nsetblocking(True) is equivalent to settimeout(None);\nsetblocking(False) is equivalent to settimeout(0.0).",
    ),
    MethodDef::method("getblocking", NativeFn::NoArgs(getblocking)).with_doc(
        "getblocking()\n\nReturns True if socket is in blocking mode, or False if it\nis in non-blocking mode.",
    ),
    MethodDef::method("settimeout", NativeFn::OneArg(settimeout)).with_doc(
        "settimeout(timeout)\n\nSet a timeout on socket operations.  'timeout' can be a float,\ngiving in seconds, or None.  Setting a timeout of None disables\nthe timeout feature and is equivalent to setblocking(1).\nSetting a timeout of zero is the same as setblocking(0).",
    ),
    MethodDef::method("gettimeout", NativeFn::NoArgs(gettimeout)).with_doc(
        "gettimeout() -> timeout\n\nReturns the timeout in seconds (float) associated with socket\noperations. A timeout of None indicates that timeouts on socket\noperations are disabled.",
    ),
    MethodDef::method("shutdown", NativeFn::OneArg(shutdown)).with_doc(
        "shutdown(flag)\n\nShut down the reading side of the socket (flag == SHUT_RD), the writing side\nof the socket (flag == SHUT_WR), or both ends (flag == SHUT_RDWR).",
    ),
    MethodDef::method("sendmsg", NativeFn::Positional { min: 1, max: 4, f: super::message::sendmsg }).with_doc(
        "sendmsg(buffers[, ancdata[, flags[, address]]]) -> count\n\nSend normal and ancillary data to the socket, gathering the\nnon-ancillary data from a series of buffers and concatenating it into\na single message.",
    ),
    MethodDef::method("recvmsg", NativeFn::Positional { min: 1, max: 3, f: super::message::recvmsg }).with_doc(
        "recvmsg(bufsize[, ancbufsize[, flags]]) -> (data, ancdata, msg_flags, address)\n\nReceive normal data (up to bufsize bytes) and ancillary data from the\nsocket.",
    ),
    MethodDef::method("recvmsg_into", NativeFn::Positional { min: 1, max: 3, f: super::message::recvmsg_into }).with_doc(
        "recvmsg_into(buffers[, ancbufsize[, flags]]) -> (nbytes, ancdata, msg_flags, address)\n\nReceive normal data and ancillary data from the socket, scattering the\nnon-ancillary data into a series of buffers.",
    ),
    MethodDef::getter("family", family).with_doc("the socket family"),
    MethodDef::getter("type", kind).with_doc("the socket type"),
    MethodDef::getter("proto", proto).with_doc("the socket protocol"),
    MethodDef::getter("timeout", gettimeout).with_doc("the socket timeout"),
];
