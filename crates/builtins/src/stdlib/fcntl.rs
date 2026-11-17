//! `fcntl`: `fcntl`, `ioctl`, `flock` and `lockf` on file descriptors (CPython's
//! `Modules/fcntlmodule.c`).

use core::ffi::{c_int, c_ulong};

use abi::Value;
use objects::buffer::{self, BufferFlags};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Slot, TypeFlags, attribute, bytes, call,
    int, intern, number, string,
};
use vm::VmThread;

use super::clinic::{self, Signature};

const MODULE_DOC: &str = "This module performs file control and I/O control on file\ndescriptors.  It is an interface to the fcntl() and ioctl() Unix\nroutines.  File descriptors can be obtained with the fileno() method of\na file or socket object.";

/// Largest buffer argument `fcntl` and `ioctl` copy (`FCNTL_BUFSZ`, `IOCTL_BUFSZ`).
const BUFFER_SIZE: usize = 1024;
/// Bytes after a copied `fcntl` buffer that detect a kernel overrun.
const GUARD: &[u8; 8] = b"\x00\xfa\x69\xc4\x67\xa3\x6c\x58";

/// Module constants on macOS (values from `libc`, except where noted).
#[cfg(target_os = "macos")]
static CONSTANTS: &[(&str, i64)] = &[
    // `FASYNC` is `O_ASYNC` in <sys/fcntl.h>.
    ("FASYNC", libc::O_ASYNC as i64),
    ("FD_CLOEXEC", libc::FD_CLOEXEC as i64),
    ("F_DUPFD", libc::F_DUPFD as i64),
    ("F_DUPFD_CLOEXEC", libc::F_DUPFD_CLOEXEC as i64),
    ("F_FULLFSYNC", libc::F_FULLFSYNC as i64),
    ("F_GETFD", libc::F_GETFD as i64),
    ("F_GETFL", libc::F_GETFL as i64),
    // Not in `libc`: value from CPython 3.14.6 on macOS.
    ("F_GETLEASE", 107),
    ("F_GETLK", libc::F_GETLK as i64),
    ("F_GETNOSIGPIPE", libc::F_GETNOSIGPIPE as i64),
    ("F_GETOWN", libc::F_GETOWN as i64),
    ("F_GETPATH", libc::F_GETPATH as i64),
    ("F_NOCACHE", libc::F_NOCACHE as i64),
    ("F_OFD_GETLK", libc::F_OFD_GETLK as i64),
    ("F_OFD_SETLK", libc::F_OFD_SETLK as i64),
    ("F_OFD_SETLKW", libc::F_OFD_SETLKW as i64),
    ("F_RDAHEAD", libc::F_RDAHEAD as i64),
    ("F_RDLCK", libc::F_RDLCK as i64),
    ("F_SETFD", libc::F_SETFD as i64),
    ("F_SETFL", libc::F_SETFL as i64),
    // Not in `libc`: value from CPython 3.14.6 on macOS.
    ("F_SETLEASE", 106),
    ("F_SETLK", libc::F_SETLK as i64),
    ("F_SETLKW", libc::F_SETLKW as i64),
    ("F_SETNOSIGPIPE", libc::F_SETNOSIGPIPE as i64),
    ("F_SETOWN", libc::F_SETOWN as i64),
    ("F_UNLCK", libc::F_UNLCK as i64),
    ("F_WRLCK", libc::F_WRLCK as i64),
    ("LOCK_EX", libc::LOCK_EX as i64),
    ("LOCK_NB", libc::LOCK_NB as i64),
    ("LOCK_SH", libc::LOCK_SH as i64),
    ("LOCK_UN", libc::LOCK_UN as i64),
];

/// Module constants with glibc (values from `libc`; the GNU extensions `libc` lacks carry
/// their `<bits/fcntl-linux.h>`/x86-64 values, as noted).
#[cfg(target_os = "linux")]
static CONSTANTS: &[(&str, i64)] = &[
    ("DN_ACCESS", 0x1),
    ("DN_ATTRIB", 0x20),
    ("DN_CREATE", 0x4),
    ("DN_DELETE", 0x8),
    ("DN_MODIFY", 0x2),
    ("DN_MULTISHOT", 0x8000_0000),
    ("DN_RENAME", 0x10),
    // `FASYNC` is `O_ASYNC`.
    ("FASYNC", libc::O_ASYNC as i64),
    ("FD_CLOEXEC", libc::FD_CLOEXEC as i64),
    ("FICLONE", libc::FICLONE as i64),
    ("FICLONERANGE", libc::FICLONERANGE as i64),
    ("F_ADD_SEALS", libc::F_ADD_SEALS as i64),
    ("F_DUPFD", libc::F_DUPFD as i64),
    ("F_DUPFD_CLOEXEC", libc::F_DUPFD_CLOEXEC as i64),
    // `<bits/fcntl-linux.h>` (not in `libc`).
    ("F_EXLCK", 4),
    ("F_GETFD", libc::F_GETFD as i64),
    ("F_GETFL", libc::F_GETFL as i64),
    ("F_GETLEASE", libc::F_GETLEASE as i64),
    ("F_GETLK", libc::F_GETLK as i64),
    // x86-64 glibc: the 64-bit lock commands equal the plain ones (not in `libc`).
    ("F_GETLK64", 5),
    ("F_GETOWN", libc::F_GETOWN as i64),
    ("F_GETOWN_EX", 16),
    ("F_GETPIPE_SZ", libc::F_GETPIPE_SZ as i64),
    ("F_GETSIG", 11),
    ("F_GET_FILE_RW_HINT", 1037),
    ("F_GET_RW_HINT", 1035),
    ("F_GET_SEALS", libc::F_GET_SEALS as i64),
    ("F_NOTIFY", libc::F_NOTIFY as i64),
    ("F_OFD_GETLK", libc::F_OFD_GETLK as i64),
    ("F_OFD_SETLK", libc::F_OFD_SETLK as i64),
    ("F_OFD_SETLKW", libc::F_OFD_SETLKW as i64),
    ("F_OWNER_PGRP", 2),
    ("F_OWNER_PID", 1),
    ("F_OWNER_TID", 0),
    ("F_RDLCK", libc::F_RDLCK as i64),
    ("F_SEAL_FUTURE_WRITE", libc::F_SEAL_FUTURE_WRITE as i64),
    ("F_SEAL_GROW", libc::F_SEAL_GROW as i64),
    ("F_SEAL_SEAL", libc::F_SEAL_SEAL as i64),
    ("F_SEAL_SHRINK", libc::F_SEAL_SHRINK as i64),
    ("F_SEAL_WRITE", libc::F_SEAL_WRITE as i64),
    ("F_SETFD", libc::F_SETFD as i64),
    ("F_SETFL", libc::F_SETFL as i64),
    ("F_SETLEASE", libc::F_SETLEASE as i64),
    ("F_SETLK", libc::F_SETLK as i64),
    ("F_SETLK64", 6),
    ("F_SETLKW", libc::F_SETLKW as i64),
    ("F_SETLKW64", 7),
    ("F_SETOWN", libc::F_SETOWN as i64),
    ("F_SETOWN_EX", 15),
    ("F_SETPIPE_SZ", libc::F_SETPIPE_SZ as i64),
    ("F_SETSIG", 10),
    ("F_SET_FILE_RW_HINT", 1038),
    ("F_SET_RW_HINT", 1036),
    ("F_SHLCK", 8),
    ("F_UNLCK", libc::F_UNLCK as i64),
    ("F_WRLCK", libc::F_WRLCK as i64),
    ("LOCK_EX", libc::LOCK_EX as i64),
    ("LOCK_MAND", 32),
    ("LOCK_NB", libc::LOCK_NB as i64),
    ("LOCK_READ", 64),
    ("LOCK_RW", 192),
    ("LOCK_SH", libc::LOCK_SH as i64),
    ("LOCK_UN", libc::LOCK_UN as i64),
    ("LOCK_WRITE", 128),
    ("RWH_WRITE_LIFE_EXTREME", 5),
    ("RWH_WRITE_LIFE_LONG", 4),
    ("RWH_WRITE_LIFE_MEDIUM", 3),
    ("RWH_WRITE_LIFE_NONE", 1),
    ("RWH_WRITE_LIFE_NOT_SET", 0),
    ("RWH_WRITE_LIFE_SHORT", 2),
];

static METHODS: &[MethodDef] = &[
    MethodDef::method("fcntl", NativeFn::Keywords(fcntl)).with_doc(FCNTL_FCNTL_DOC),
    MethodDef::method("ioctl", NativeFn::Keywords(ioctl)).with_doc(FCNTL_IOCTL_DOC),
    MethodDef::method("flock", NativeFn::Keywords(flock)).with_doc(FCNTL_FLOCK_DOC),
    MethodDef::method("lockf", NativeFn::Keywords(lockf)).with_doc(FCNTL_LOCKF_DOC),
];

/// Creates `fcntl`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "fcntl")?;
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for &(name, number) in CONSTANTS {
        let value = int::from_i64(&mut vm.rt, number)?;
        crate::module::add(vm, module, name, value)?;
    }
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(module)
}

/// The calling thread's `errno`.
fn errno() -> c_int {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// `OSError` for `errno`.
fn os_error(rt: &mut Rt, errno: c_int) -> Raised {
    crate::stdlib::posix::fd::raise_errno(rt, errno, Value::NONE)
}

/// Raises the `sys.audit` event `event` with `args`.
fn audit(rt: &mut Rt, event: &str, args: &[Value]) -> PyResult<()> {
    // SAFETY: native module calls receive their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::sys::audit(vm, event, args)
}

/// True for `int` and its subclasses (`PyLong_Check`).
fn is_int(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
}

/// True when `value` has `__index__` (`PyIndex_Check`).
fn has_index(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || rt.type_of(value).slot(Slot::Index).is_some()
}

fn too_large_for_int(rt: &mut Rt) -> Raised {
    rt.raise(
        Exc::OverflowError,
        "Python int too large to convert to C int",
    )
}

/// `PyObject_AsFileDescriptor`: an int, or the int an object's `fileno()` returns.
pub(crate) fn file_descriptor(rt: &mut Rt, value: Value) -> PyResult<c_int> {
    let number = if is_int(rt, value) {
        value
    } else {
        let name = intern::intern_static(rt, "fileno")?;
        let Some(method) = attribute::getattr_opt(rt, value, name)? else {
            return Err(rt.raise(
                Exc::TypeError,
                "argument must be an int, or have a fileno() method.",
            ));
        };
        let result = call::call(rt, method, &[], Value::NONE)?;
        if !is_int(rt, result) {
            return Err(rt.raise(Exc::TypeError, "fileno() returned a non-integer"));
        }
        result
    };
    let fd = int::to_i64(number)
        .and_then(|fd| c_int::try_from(fd).ok())
        .ok_or_else(|| too_large_for_int(rt))?;
    if fd < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("file descriptor cannot be a negative integer ({fd})"),
        ));
    }
    Ok(fd)
}

/// A positional-only signature of this module.
const fn signature(
    name: &'static str,
    qualified: &'static str,
    params: &'static [&'static str],
    required: usize,
) -> Signature {
    Signature {
        name,
        qualified,
        params,
        positional_only: params.len(),
        positional: params.len(),
        required,
    }
}

static FCNTL_SIGNATURE: Signature = signature("fcntl", "fcntl.fcntl", &["fd", "cmd", "arg"], 2);
static IOCTL_SIGNATURE: Signature = signature(
    "ioctl",
    "fcntl.ioctl",
    &["fd", "request", "arg", "mutate_flag"],
    2,
);
static FLOCK_SIGNATURE: Signature = signature("flock", "fcntl.flock", &["fd", "operation"], 2);
static LOCKF_SIGNATURE: Signature = signature(
    "lockf",
    "fcntl.lockf",
    &["fd", "cmd", "len", "start", "whence"],
    2,
);

/// An optional argument: `None` when absent.
fn given(value: Value) -> Option<Value> {
    (!value.is_missing()).then_some(value)
}

/// The bytes of a `str` (UTF-8, `s*`) or bytes-like argument.
fn argument_bytes(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        return string::encode(rt, text, Value::MISSING, Value::MISSING);
    }
    buffer::to_vec(rt, value)
}

/// True for the third-argument kinds `fcntl` and `ioctl` copy (str or a buffer exporter).
fn is_buffer_argument(rt: &Rt, value: Value) -> bool {
    rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) || rt.type_of(value).buffer_ops().is_some()
}

fn bad_third_argument(rt: &mut Rt, function: &str, value: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!(
            "{function}() argument 3 must be an integer, a bytes-like object, or a string, not {}",
            rt.type_name(value)
        ),
    )
}

/// Retries a system call interrupted by a signal.
fn retry(mut call: impl FnMut() -> c_int) -> Result<c_int, c_int> {
    loop {
        let result = call();
        if result != -1 {
            return Ok(result);
        }
        let error = errno();
        if error != libc::EINTR {
            return Err(error);
        }
    }
}

fn fcntl(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [fd, code, arg] = clinic::bind(rt, &FCNTL_SIGNATURE, args, names)?;
    let fd = file_descriptor(rt, fd)?;
    let code = clinic::c_int(rt, code, 0)?;
    let arg = given(arg);
    let number = int::from_i64(rt, i64::from(fd))?;
    let code_value = int::from_i64(rt, i64::from(code))?;
    audit(
        rt,
        "fcntl.fcntl",
        &[number, code_value, arg.unwrap_or(Value::NONE)],
    )?;
    match arg {
        Some(arg) if !has_index(rt, arg) => {
            if !is_buffer_argument(rt, arg) {
                return Err(bad_third_argument(rt, "fcntl", arg));
            }
            let data = argument_bytes(rt, arg)?;
            // SAFETY: `call` receives a buffer writable for the argument plus a guard.
            buffer_call(rt, &data, "fcntl", |buffer| unsafe {
                libc::fcntl(fd, code, buffer)
            })
        }
        _ => {
            // `I`: an unsigned int with no overflow check (the low 32 bits).
            let value = clinic::u32_mask(rt, arg.unwrap_or(Value::MISSING), 0)?;
            // SAFETY: an int third argument, as the command expects.
            let result = retry(|| unsafe { libc::fcntl(fd, code, value as c_int) })
                .map_err(|error| os_error(rt, error))?;
            int::from_i64(rt, i64::from(result))
        }
    }
}

fn ioctl(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [fd, request, arg, mutate] = clinic::bind(rt, &IOCTL_SIGNATURE, args, names)?;
    let fd = file_descriptor(rt, fd)?;
    if !is_int(rt, request) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "ioctl() argument 2 must be int, not {}",
                crate::stdlib::posixsubprocess::argument_type(rt, request)
            ),
        ));
    }
    // `unsigned long` with bitwise conversion: the low 64 bits.
    let request = (int::to_big(request) & num_bigint::BigInt::from(u64::MAX))
        .try_into()
        .unwrap_or(0_u64) as c_ulong;
    let arg = given(arg);
    let mutate = clinic::flag(rt, mutate, true)?;
    let number = int::from_i64(rt, i64::from(fd))?;
    let request_value = int::from_i128(rt, i128::from(request))?;
    audit(
        rt,
        "fcntl.ioctl",
        &[number, request_value, arg.unwrap_or(Value::NONE)],
    )?;
    let Some(arg) = arg.filter(|&arg| !has_index(rt, arg)) else {
        let value = match arg {
            Some(arg) => signed_int(rt, arg)?,
            None => 0,
        };
        // SAFETY: an int third argument, as the request expects.
        let result = retry(|| unsafe { libc::ioctl(fd, request, value) })
            .map_err(|error| os_error(rt, error))?;
        return int::from_i64(rt, i64::from(result));
    };
    if !is_buffer_argument(rt, arg) {
        return Err(bad_third_argument(rt, "ioctl", arg));
    }
    let immutable = rt.has_type_flags(arg, TypeFlags::BYTES_SUBCLASS)
        || rt.has_type_flags(arg, TypeFlags::STR_SUBCLASS);
    if mutate && !immutable {
        match mutable_ioctl(rt, fd, request, arg) {
            Ok(Some(result)) => return Ok(result),
            Ok(None) => {}
            Err(error) => {
                if !rt.pending_matches(Exc::BufferError) {
                    return Err(error);
                }
                let _ = rt.take_exception();
            }
        }
    }
    let data = argument_bytes(rt, arg)?;
    // SAFETY: `call` receives a buffer writable for the argument plus a guard.
    buffer_call(rt, &data, "ioctl", |buffer| unsafe {
        libc::ioctl(fd, request, buffer)
    })
}

/// The immutable-buffer form of `fcntl`/`ioctl` (3.15): up to 1024 bytes go through a stack
/// copy followed by the guard, longer arguments through a heap copy followed by a NUL. The
/// result is the buffer after the call; a clobbered guard or NUL raises `SystemError`.
fn buffer_call(
    rt: &mut Rt,
    data: &[u8],
    function: &str,
    mut call: impl FnMut(*mut u8) -> c_int,
) -> PyResult<Value> {
    let length = data.len();
    if length <= BUFFER_SIZE {
        let mut buffer = [0_u8; BUFFER_SIZE + GUARD.len()];
        buffer[..length].copy_from_slice(data);
        buffer[length..length + GUARD.len()].copy_from_slice(GUARD);
        retry(|| call(buffer.as_mut_ptr())).map_err(|error| os_error(rt, error))?;
        if buffer[length..length + GUARD.len()] != GUARD[..] {
            return Err(rt.raise(
                Exc::SystemError,
                format!(
                    "Possible stack corruption in {function}() due to buffer overflow. Provide an argument of sufficient size as determined by the operation."
                ),
            ));
        }
        return bytes::from_bytes(rt, &buffer[..length]);
    }
    let mut buffer = Vec::with_capacity(length + 1);
    buffer.extend_from_slice(data);
    buffer.push(0);
    retry(|| call(buffer.as_mut_ptr())).map_err(|error| os_error(rt, error))?;
    if buffer[length] != 0 {
        return Err(rt.raise(
            Exc::SystemError,
            format!(
                "Memory corruption in {function}() due to buffer overflow. Provide an argument of sufficient size as determined by the operation."
            ),
        ));
    }
    bytes::from_bytes(rt, &buffer[..length])
}

/// The mutable-buffer form of `ioctl`: the call sees (a guarded copy of, up to 1024 bytes)
/// the buffer and its changes are written back; `Ok(None)` when the export is not
/// contiguous.
fn mutable_ioctl(rt: &mut Rt, fd: c_int, request: c_ulong, arg: Value) -> PyResult<Option<Value>> {
    let (outcome, clobbered) = {
        let mut view = buffer::get(rt, arg, BufferFlags::WRITABLE)?;
        let Some(data) = view.as_mut_slice() else {
            return Ok(None);
        };
        let length = data.len();
        if length <= BUFFER_SIZE {
            let mut copy = [0_u8; BUFFER_SIZE + GUARD.len()];
            copy[..length].copy_from_slice(data);
            copy[length..length + GUARD.len()].copy_from_slice(GUARD);
            // SAFETY: the copy is writable for the argument plus the guard.
            let outcome = retry(|| unsafe { libc::ioctl(fd, request, copy.as_mut_ptr()) });
            if outcome.is_ok() {
                data.copy_from_slice(&copy[..length]);
            }
            (outcome, copy[length..length + GUARD.len()] != GUARD[..])
        } else {
            // SAFETY: the exported buffer is writable for its whole length.
            let outcome = retry(|| unsafe { libc::ioctl(fd, request, data.as_mut_ptr()) });
            (outcome, false)
        }
    };
    match outcome {
        Ok(_) if clobbered => Err(rt.raise(
            Exc::SystemError,
            "Possible stack corruption in ioctl() due to buffer overflow. Provide a writable buffer argument of sufficient size as determined by the operation.",
        )),
        Ok(result) => int::from_i64(rt, i64::from(result)).map(Some),
        Err(error) => Err(os_error(rt, error)),
    }
}

/// `i`: a C int with range errors `signed integer is greater than maximum`/`less than
/// minimum`.
fn signed_int(rt: &mut Rt, value: Value) -> PyResult<c_int> {
    let value = number::index(rt, value)?;
    match int::to_i64(value) {
        Some(number) if number > i64::from(c_int::MAX) => {
            Err(rt.raise(Exc::OverflowError, "signed integer is greater than maximum"))
        }
        Some(number) if number < i64::from(c_int::MIN) => {
            Err(rt.raise(Exc::OverflowError, "signed integer is less than minimum"))
        }
        Some(number) => Ok(number as c_int),
        None if int::is_negative(value) => {
            Err(rt.raise(Exc::OverflowError, "signed integer is less than minimum"))
        }
        None => Err(rt.raise(Exc::OverflowError, "signed integer is greater than maximum")),
    }
}

fn flock(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [fd, code] = clinic::bind(rt, &FLOCK_SIGNATURE, args, names)?;
    let fd = file_descriptor(rt, fd)?;
    let code = clinic::c_int(rt, code, 0)?;
    let number = int::from_i64(rt, i64::from(fd))?;
    let code_value = int::from_i64(rt, i64::from(code))?;
    audit(rt, "fcntl.flock", &[number, code_value])?;
    // SAFETY: flock takes scalars.
    retry(|| unsafe { libc::flock(fd, code) }).map_err(|error| os_error(rt, error))?;
    Ok(Value::NONE)
}

/// A C `long` argument: `__index__`, then the C range.
fn c_long_arg(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

fn lockf(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [fd, code, length, start, whence] = clinic::bind(rt, &LOCKF_SIGNATURE, args, names)?;
    let fd = file_descriptor(rt, fd)?;
    let code = clinic::c_int(rt, code, 0)?;
    let length = given(length);
    let start = given(start);
    let whence = clinic::c_int(rt, whence, 0)?;
    let number = int::from_i64(rt, i64::from(fd))?;
    let code_value = int::from_i64(rt, i64::from(code))?;
    let whence_value = int::from_i64(rt, i64::from(whence))?;
    audit(
        rt,
        "fcntl.lockf",
        &[
            number,
            code_value,
            length.unwrap_or(Value::NONE),
            start.unwrap_or(Value::NONE),
            whence_value,
        ],
    )?;
    let kind = if code == libc::LOCK_UN {
        libc::F_UNLCK
    } else if code & libc::LOCK_SH != 0 {
        libc::F_RDLCK
    } else if code & libc::LOCK_EX != 0 {
        libc::F_WRLCK
    } else {
        return Err(rt.raise(Exc::ValueError, "unrecognized lockf argument"));
    };
    let start = match start {
        Some(start) => c_long_arg(rt, start)?,
        None => 0,
    };
    let length = match length {
        Some(length) => c_long_arg(rt, length)?,
        None => 0,
    };
    // SAFETY: an all-zero flock is a valid lock description.
    let mut lock: libc::flock = unsafe { core::mem::zeroed() };
    lock.l_type = kind as _;
    lock.l_whence = whence as _;
    lock.l_start = start as libc::off_t;
    lock.l_len = length as libc::off_t;
    let command = if code & libc::LOCK_NB != 0 {
        libc::F_SETLK
    } else {
        libc::F_SETLKW
    };
    // SAFETY: `lock` is a valid flock for the locking command.
    retry(|| unsafe { libc::fcntl(fd, command, &raw mut lock) })
        .map_err(|error| os_error(rt, error))?;
    Ok(Value::NONE)
}

const FCNTL_FCNTL_DOC: &str = "fcntl($module, fd, cmd, arg=0, /)\n--\n\nPerform the operation cmd on file descriptor fd.\n\nThe values used for cmd are operating system dependent, and are\navailable as constants in the fcntl module, using the same names as used\nin the relevant C header files.  The argument arg is optional, and\ndefaults to 0; it may be an integer, a bytes-like object or a string.\nIf arg is given as a string, it will be encoded to binary using the\nUTF-8 encoding.\n\nIf the arg given is an integer or if none is specified, the result value\nis an integer corresponding to the return value of the fcntl() call in\nthe C code.\n\nIf arg is given as a bytes-like object, the return value of fcntl() is a\nbytes object of that length, containing the resulting value put in the\narg buffer by the operating system.";
const FCNTL_FLOCK_DOC: &str = "flock($module, fd, operation, /)\n--\n\nPerform the lock operation on file descriptor fd.\n\nSee the Unix manual page for flock(2) for details (On some systems, this\nfunction is emulated using fcntl()).";
const FCNTL_IOCTL_DOC: &str = "ioctl($module, fd, request, arg=0, mutate_flag=True, /)\n--\n\nPerform the operation request on file descriptor fd.\n\nThe values used for request are operating system dependent, and are\navailable as constants in the fcntl or termios library modules, using\nthe same names as used in the relevant C header files.\n\nThe argument arg is optional, and defaults to 0; it may be an integer, a\nbytes-like object or a string.  If arg is given as a string, it will be\nencoded to binary using the UTF-8 encoding.\n\nIf the arg given is an integer or if none is specified, the result value\nis an integer corresponding to the return value of the ioctl() call in\nthe C code.\n\nIf the argument is a mutable buffer (such as a bytearray) and the\nmutate_flag argument is true (default) then the buffer is (in effect)\npassed to the operating system and changes made by the OS will be\nreflected in the contents of the buffer after the call has returned.\nThe return value is the integer returned by the ioctl() system call.\n\nIf the argument is a mutable buffer and the mutable_flag argument is\nfalse, the behavior is as if an immutable buffer had been passed.\n\nIf the argument is an immutable buffer then a copy of the buffer is\npassed to the operating system and the return value is a bytes object of\nthe same length containing whatever the operating system put in the\nbuffer.";
const FCNTL_LOCKF_DOC: &str = "lockf($module, fd, cmd, len=0, start=0, whence=0, /)\n--\n\nA wrapper around the fcntl() locking calls.\n\nfd is the file descriptor of the file to lock or unlock, and operation\nis one of the following values:\n\n    LOCK_UN - unlock\n    LOCK_SH - acquire a shared lock\n    LOCK_EX - acquire an exclusive lock\n\nWhen operation is LOCK_SH or LOCK_EX, it can also be bitwise ORed with\nLOCK_NB to avoid blocking on lock acquisition.  If LOCK_NB is used and\nthe lock cannot be acquired, an OSError will be raised and the exception\nwill have an errno attribute set to EACCES or EAGAIN (depending on the\noperating system -- for portability, check for either value).\n\nlen is the number of bytes to lock, with the default meaning to lock to\nEOF.  start is the byte offset, relative to whence, to that the lock\nstarts.  whence is as with fileobj.seek(), specifically:\n\n    0 - relative to the start of the file (SEEK_SET)\n    1 - relative to the current buffer position (SEEK_CUR)\n    2 - relative to the end of the file (SEEK_END)";
