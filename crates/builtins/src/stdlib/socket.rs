//! Native `_socket` module: BSD sockets for CPython's unchanged `socket.py` and its users.
//!
//! The socket object follows CPython's `Modules/socketmodule.c`: a timeout of `-1`
//! nanoseconds means blocking, `0` non-blocking, and a positive value waits with `poll`
//! before each attempt. Every wait and every `EINTR` services the poll bits, so Python
//! signal handlers run (and may raise) while a call blocks. Waits, transfers, resolver calls,
//! `shutdown` and `close` run with the GIL released (`release`), as CPython brackets them
//! with `Py_BEGIN_ALLOW_THREADS`.

use std::ffi::CStr;
use std::time::Instant;

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, call, dict, int, intern,
    number, string, tuple,
};
use vm::{StateKey, TypeKey, VmThread};

use crate::stdlib::release;

mod address;
mod constants;
mod message;
mod object;
mod resolver;

pub use object::SOCKET_TYPE;

/// Registry identity of `socket.herror`.
pub static HERROR_TYPE: TypeKey = TypeKey::new("socket.herror");
/// Registry identity of `socket.gaierror`.
pub static GAIERROR_TYPE: TypeKey = TypeKey::new("socket.gaierror");

/// The interpreter's default timeout in nanoseconds (an int; unbound means none, blocking): per
/// interpreter, as CPython's module state.
static DEFAULT_TIMEOUT: StateKey = StateKey::new("socket.default_timeout");

const MODULE_DOC: &str =
    "Implementation module for socket operations.\n\nSee the socket module for documentation.";

/// Creates the native `_socket` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    for (key, name) in [(&HERROR_TYPE, "herror"), (&GAIERROR_TYPE, "gaierror")] {
        if vm.registered_type(key).is_none() {
            let class = os_error_subclass(vm, name)?;
            vm.register_type(key, class);
        }
    }
    let socket = object::install(vm)?;
    // CPython creates `_socket.socket` with `PyType_FromSpec`: a (GC-tracked) heap type.
    socket.native_heap.set(true);
    let module = crate::module::new(vm, "_socket")?;
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let socket = socket.value(&vm.rt);
    crate::module::add(vm, module, "socket", socket)?;
    crate::module::add(vm, module, "SocketType", socket)?;
    let os_error = vm.rt.ty(BuiltinType::OSError).value(&vm.rt);
    crate::module::add(vm, module, "error", os_error)?;
    let timeout = vm.rt.ty(BuiltinType::TimeoutError).value(&vm.rt);
    crate::module::add(vm, module, "timeout", timeout)?;
    for (key, name) in [(&HERROR_TYPE, "herror"), (&GAIERROR_TYPE, "gaierror")] {
        let class = vm
            .registered_type(key)
            .expect("socket exception")
            .value(&vm.rt);
        crate::module::add(vm, module, name, class)?;
    }
    crate::module::add(vm, module, "has_ipv6", Value::TRUE)?;
    for &(name, number) in constants::CONSTANTS {
        let value = int::from_i64(&mut vm.rt, number)?;
        crate::module::add(vm, module, name, value)?;
    }
    for function in resolver::FUNCTIONS
        .iter()
        .chain(address::FUNCTIONS)
        .chain(message::FUNCTIONS)
        .chain(FUNCTIONS)
    {
        crate::module::native(&mut vm.rt, module, function)?;
    }
    Ok(module)
}

/// Creates a mutable `OSError` subclass in module `socket`, as `PyErr_NewException` does.
fn os_error_subclass(vm: &mut VmThread, name: &'static str) -> PyResult<Gc<Type>> {
    let base = vm.rt.ty(BuiltinType::OSError).value(&vm.rt);
    let bases = tuple::from_slice(&mut vm.rt, &[base])?;
    let namespace = dict::new(&mut vm.rt)?;
    let dictionary = Gc::<dict::Dict>::downcast(namespace).expect("exception namespace");
    let key = intern::intern_static(&mut vm.rt, "__module__")?;
    let module = intern::intern_static(&mut vm.rt, "socket")?;
    dict::setitem(&mut vm.rt, dictionary, key, module)?;
    let name = intern::intern_static(&mut vm.rt, name)?;
    let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
    let class = call::call(
        &mut vm.rt,
        metaclass,
        &[name, bases, namespace],
        Value::NONE,
    )?;
    Ok(Gc::<Type>::downcast(class).expect("exception class"))
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_socket initialized")
}

/// Raises `sys.audit(event, *args)` for the socket audit events.
fn audit(rt: &mut Rt, event: &str, args: &[Value]) -> PyResult<()> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    crate::sys::audit(unsafe { VmThread::from_rt(rt) }, event, args)
}

/// Runs pending signal handlers and other poll services, like `PyErr_CheckSignals`.
pub(super) fn check_signals(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.service_poll()
}

/// The calling thread's `errno`.
pub(super) fn errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// Raises the errno-selected `OSError` subclass, as CPython's `set_error` does.
pub(super) fn os_error(rt: &mut Rt, code: i32) -> Raised {
    crate::stdlib::posix::fd::raise_errno(rt, code, Value::NONE)
}

/// Raises `OSError` from the current `errno`.
pub(super) fn last_error(rt: &mut Rt) -> Raised {
    os_error(rt, errno())
}

/// Raises `TimeoutError('timed out')`.
fn timeout_error(rt: &mut Rt) -> Raised {
    rt.raise(Exc::TimeoutError, "timed out")
}

/// Raises `class(code, message)` for an `OSError` subclass.
fn raise_coded(rt: &mut Rt, class: Gc<Type>, code: i32, message: &str) -> Raised {
    let built = (|| {
        let text = string::from_str(rt, message)?;
        let number = int::from_i64(rt, i64::from(code))?;
        call::call(rt, class.value(rt), &[number, text], Value::NONE)
    })();
    match built {
        Ok(exception) => rt.raise_value(exception),
        Err(error) => error,
    }
}

/// A failed `getaddrinfo`/`getnameinfo`: its `EAI_*` status and the `errno` read right after
/// the call, which `EAI_SYSTEM` reports.
#[derive(Clone, Copy)]
struct GaiFailure {
    status: i32,
    errno: i32,
}

impl GaiFailure {
    /// Captures a failing resolver status with the calling thread's `errno`; call it in the
    /// closure that made the resolver call, before the GIL is taken back.
    fn new(status: i32) -> Self {
        Self {
            status,
            errno: errno(),
        }
    }
}

/// Raises `socket.gaierror` for a failed `getaddrinfo`/`getnameinfo`, or `OSError` for
/// `EAI_SYSTEM`.
fn gai_error(rt: &mut Rt, failure: GaiFailure) -> Raised {
    let code = failure.status;
    if code == libc::EAI_SYSTEM {
        return os_error(rt, failure.errno);
    }
    // SAFETY: gai_strerror returns a static NUL-terminated message for every status.
    let message = unsafe { CStr::from_ptr(libc::gai_strerror(code)) }.to_string_lossy();
    let class = registered(rt, &GAIERROR_TYPE);
    raise_coded(rt, class, code, &message)
}

/// Raises `socket.herror` for a resolver `h_errno` value.
fn h_error(rt: &mut Rt, code: i32) -> Raised {
    // SAFETY: hstrerror returns a static NUL-terminated message for every value.
    let message = unsafe { CStr::from_ptr(libc::hstrerror(code)) }.to_string_lossy();
    let class = registered(rt, &HERROR_TYPE);
    raise_coded(rt, class, code, &message)
}

/// The running interpreter's default timeout in nanoseconds (`-1` for none).
fn default_timeout(rt: &mut Rt) -> i64 {
    // SAFETY: native code receives the `Rt` prefix of its `VmThread`.
    let value = unsafe { VmThread::from_rt(rt) }.state(&DEFAULT_TIMEOUT);
    int::to_i64(value).unwrap_or(-1)
}

/// Converts a timeout object like CPython's `socket_parse_timeout` (ceiling to nanoseconds).
fn parse_timeout(rt: &mut Rt, value: Value) -> PyResult<i64> {
    if value.is_none() {
        return Ok(-1);
    }
    let nanoseconds = time_ns(rt, value, 1_000_000_000)?;
    if nanoseconds < 0 {
        return Err(rt.raise(Exc::ValueError, "Timeout value out of range"));
    }
    Ok(nanoseconds)
}

/// Converts a number of `unit`-nanosecond units to nanoseconds like
/// `_PyTime_FromSecondsObject` with `_PyTime_ROUND_TIMEOUT`.
///
/// Non-numbers raise `TypeError`, which callers may replace with their own message.
pub(super) fn time_ns(rt: &mut Rt, value: Value, unit: i64) -> PyResult<i64> {
    super::time::object_to_ns(rt, value, unit, super::time::Round::Timeout)
}

/// The `TypeError` of `select`-family timeouts that are neither numbers nor `None`.
pub(super) fn timeout_type_error(rt: &mut Rt, value: Value) -> objects::Raised {
    rt.raise(
        Exc::TypeError,
        format!(
            "timeout must be a real number or None, not {}",
            rt.type_name(value)
        ),
    )
}

/// Renders a nanosecond timeout as Python's `float` seconds, or `None`.
fn timeout_value(nanoseconds: i64) -> Value {
    if nanoseconds < 0 {
        Value::NONE
    } else {
        Value::from_f64(nanoseconds as f64 / 1e9)
    }
}

/// Converts an argument like the `PyArg` `i` format (`int` via `__index__`).
pub(super) fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let integer = number::index(rt, value)?;
    let Some(number) = int::to_i64(integer) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        ));
    };
    i32::try_from(number).map_err(|_| {
        rt.raise(
            Exc::OverflowError,
            if number > 0 {
                "signed integer is greater than maximum"
            } else {
                "signed integer is less than minimum"
            },
        )
    })
}

/// Converts an argument like the `PyArg` `n` format (`Py_ssize_t`).
fn ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let integer = number::index(rt, value)?;
    int::to_i64(integer)
        .and_then(|number| isize::try_from(number).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })
}

/// Converts an argument like the `PyArg` `I` format: any integer, truncated to 32 bits.
pub(super) fn u32_mask(rt: &mut Rt, value: Value) -> PyResult<u32> {
    let integer = number::index(rt, value)?;
    Ok(match int::to_i64(integer) {
        Some(number) => number as u32,
        None => int::with_big(integer, |big| {
            let digits = big.to_u32_digits();
            let low = digits.1.first().copied().unwrap_or(0);
            if digits.0 == num_bigint::Sign::Minus {
                low.wrapping_neg()
            } else {
                low
            }
        }),
    })
}

/// Converts a non-negative integer no larger than `limit` (CPython's unsigned converters).
pub(super) fn unsigned(rt: &mut Rt, value: Value, limit: u64, target: &str) -> PyResult<u64> {
    let integer = number::index(rt, value)?;
    if int::is_negative(integer) {
        return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
    }
    int::to_i64(integer)
        .map(|number| number as u64)
        .filter(|&number| number <= limit)
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                format!("Python int too large for C {target}"),
            )
        })
}

/// Encodes a `str` with the filesystem encoding (`surrogateescape`), or `None` for others.
fn fs_encode(rt: &mut Rt, value: Value) -> PyResult<Option<Vec<u8>>> {
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        return Ok(None);
    };
    let errors = intern::intern_static(rt, "surrogateescape")?;
    string::encode(rt, text, Value::MISSING, errors).map(Some)
}

/// Decodes bytes with the filesystem encoding (`surrogateescape`).
fn fs_decode(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    let errors = intern::intern_static(rt, "surrogateescape")?;
    objects::bytes::decode(rt, data, Value::MISSING, errors)
}

/// Binds vectorcall arguments to `parameters`, as `PyArg_ParseTupleAndKeywords` does.
///
/// Missing optional parameters stay `Value::MISSING`.
pub(super) fn bind<const N: usize>(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
) -> PyResult<[Value; N]> {
    let keywords = Gc::<tuple::Tuple>::downcast(names);
    let count = keywords.map_or(0, tuple::len);
    let positional = args.len() - count;
    if args.len() > N {
        let quantity = if required == N { "exactly" } else { "at most" };
        let plural = if N == 1 { "" } else { "s" };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes {quantity} {N} argument{plural} ({} given)",
                args.len()
            ),
        ));
    }
    let mut values = Value::padded::<N>(&args[..positional]);
    for index in 0..count {
        let key = tuple::item(keywords.expect("keyword tuple"), index);
        let Some(slot) = parameters
            .iter()
            .position(|parameter| crate::module::name_is(key, parameter))
        else {
            let key = Gc::<string::Str>::downcast(key).expect("keyword str");
            return Err(rt.raise(
                Exc::TypeError,
                format!("{function}() got an unexpected keyword argument '{}'", *key),
            ));
        };
        if !values[slot].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {function}() given by name ('{}') and position ({})",
                    parameters[slot],
                    slot + 1
                ),
            ));
        }
        values[slot] = args[positional + index];
    }
    if let Some(index) = (0..required).find(|&index| values[index].is_missing()) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() missing required argument '{}' (pos {})",
                parameters[index],
                index + 1
            ),
        ));
    }
    Ok(values)
}

/// Marks a new descriptor close-on-exec where the kernel call could not do it atomically.
pub(super) fn set_cloexec(descriptor: i32) -> Result<(), i32> {
    // SAFETY: F_GETFD has no variadic operand; the OS validates the descriptor.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    // SAFETY: F_SETFD consumes this scalar flags argument.
    if flags < 0 || unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0
    {
        return Err(errno());
    }
    Ok(())
}

/// Waits until `descriptor` is ready, like CPython's `internal_select` for one socket; a
/// negative `nanoseconds` waits without limit. Runs without the GIL (no heap access).
///
/// Returns `Ok(true)` when ready, `Ok(false)` on timeout, `Err(errno)` when `poll` fails.
fn wait_ready(
    descriptor: i32,
    writing: bool,
    connect: bool,
    nanoseconds: i64,
) -> Result<bool, i32> {
    let mut events = if writing { libc::POLLOUT } else { libc::POLLIN };
    if connect {
        events |= libc::POLLERR;
    }
    let mut entry = libc::pollfd {
        fd: descriptor,
        events,
        revents: 0,
    };
    let milliseconds = if nanoseconds < 0 {
        -1
    } else {
        nanoseconds
            .saturating_add(1_000_000 - 1)
            .div_euclid(1_000_000)
            .min(i64::from(i32::MAX)) as i32
    };
    // SAFETY: entry is one writable pollfd for the duration of the call.
    let result = unsafe { libc::poll(&raw mut entry, 1, milliseconds) };
    match result {
        0 => Ok(false),
        count if count > 0 => Ok(true),
        _ => Err(errno()),
    }
}

/// Why a socket call failed after its retries.
enum Failure {
    /// The timeout elapsed (CPython's `SOCK_TIMEOUT_ERR`).
    Timeout,
    /// The call failed with this `errno`.
    Errno(i32),
}

/// Remaining time until a monotonic deadline, or `None` once it has passed.
pub(super) fn remaining(deadline: Instant) -> Option<i64> {
    deadline
        .checked_duration_since(Instant::now())
        .map(|left| i64::try_from(left.as_nanos()).unwrap_or(i64::MAX))
}

impl Failure {
    fn raise(self, rt: &mut Rt) -> Raised {
        match self {
            Self::Timeout => timeout_error(rt),
            Self::Errno(code) => os_error(rt, code),
        }
    }

    const fn code(&self) -> i32 {
        match *self {
            Self::Timeout => libc::EWOULDBLOCK,
            Self::Errno(code) => code,
        }
    }
}

/// Reads the C `h_errno` of the last `gethostby*` call.
fn h_errno() -> i32 {
    #[cfg(target_os = "linux")]
    {
        unsafe extern "C" {
            fn __h_errno_location() -> *mut libc::c_int;
        }
        // SAFETY: glibc returns this thread's valid h_errno slot.
        unsafe { *__h_errno_location() }
    }
    #[cfg(not(target_os = "linux"))]
    {
        unsafe extern "C" {
            static h_errno: libc::c_int;
        }
        // SAFETY: the resolver's global h_errno is a plain int, read after the call.
        unsafe { h_errno }
    }
}

fn getdefaulttimeout(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(timeout_value(default_timeout(rt)))
}

fn setdefaulttimeout(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let timeout = parse_timeout(rt, value)?;
    let stored = int::from_i64(rt, timeout)?;
    // SAFETY: native code receives the `Rt` prefix of its `VmThread`.
    unsafe { VmThread::from_rt(rt) }.set_state(&DEFAULT_TIMEOUT, stored);
    Ok(Value::NONE)
}

/// `_socket.close(fd)` (CPython's `socket_close`): closes with the GIL released and does not
/// retry `EINTR`.
fn close(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let descriptor = c_int(rt, value)?;
    let closed = release::released(rt, || {
        // SAFETY: close validates this scalar descriptor in the operating system.
        release::check(unsafe { libc::close(descriptor) })
    });
    if let Err(code) = closed
        && code != libc::ECONNRESET
    {
        return Err(os_error(rt, code));
    }
    Ok(Value::NONE)
}

fn dup(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let descriptor = c_int(rt, value)?;
    // SAFETY: F_DUPFD_CLOEXEC duplicates a scalar descriptor; the OS validates it.
    let copy = unsafe { libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(last_error(rt));
    }
    int::from_i64(rt, i64::from(copy))
}

/// Closes descriptors a failed `socketpair` still owns, forgetting any wrapper's copy.
fn discard_pair(wrapped: &[Value], descriptors: [i32; 2]) {
    for value in wrapped {
        if let Some(sock) = objects::native::get::<object::Socket>(value) {
            sock.fd.set(-1);
        }
    }
    for descriptor in descriptors {
        // SAFETY: socketpair created these descriptors and no live object owns them now.
        unsafe { libc::close(descriptor) };
    }
}

fn socketpair(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let family = match args.first() {
        Some(&value) => c_int(rt, value)?,
        None => libc::AF_UNIX,
    };
    let kind = match args.get(1) {
        Some(&value) => c_int(rt, value)?,
        None => libc::SOCK_STREAM,
    };
    let proto = match args.get(2) {
        Some(&value) => c_int(rt, value)?,
        None => 0,
    };
    let mut descriptors = [0; 2];
    // SAFETY: descriptors is writable for the two returned descriptors.
    let result = unsafe {
        libc::socketpair(
            family,
            kind | object::CLOEXEC_TYPE,
            proto,
            descriptors.as_mut_ptr(),
        )
    };
    if result < 0 {
        return Err(last_error(rt));
    }
    if object::CLOEXEC_TYPE == 0 {
        for descriptor in descriptors {
            if let Err(code) = set_cloexec(descriptor) {
                discard_pair(&[], descriptors);
                return Err(os_error(rt, code));
            }
        }
    }
    let first = match object::wrap(rt, descriptors[0], family, kind, proto) {
        Ok(first) => first,
        Err(error) => {
            discard_pair(&[], descriptors);
            return Err(error);
        }
    };
    let second = match object::wrap(rt, descriptors[1], family, kind, proto) {
        Ok(second) => second,
        Err(error) => {
            discard_pair(&[first], descriptors);
            return Err(error);
        }
    };
    tuple::from_slice(rt, &[first, second])
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("getdefaulttimeout", NativeFn::NoArgs(getdefaulttimeout)),
    MethodDef::method("setdefaulttimeout", NativeFn::OneArg(setdefaulttimeout)),
    MethodDef::method("close", NativeFn::OneArg(close)),
    MethodDef::method(
        "socketpair",
        NativeFn::Positional {
            min: 0,
            max: 3,
            f: socketpair,
        },
    ),
    MethodDef::method("dup", NativeFn::OneArg(dup)),
];
