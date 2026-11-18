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
use super::release;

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
    // glibc's STREAMS ioctls (`<bits/stropts.h>`), which `libc` lacks; CPython has them
    // where `<stropts.h>` exists.
    ("I_ATMARK", 21279),
    ("I_CANPUT", 21282),
    ("I_CKBAND", 21277),
    ("I_FDINSERT", 21264),
    ("I_FIND", 21259),
    ("I_FLUSH", 21253),
    ("I_FLUSHBAND", 21276),
    ("I_GETBAND", 21278),
    ("I_GETCLTIME", 21281),
    ("I_GETSIG", 21258),
    ("I_GRDOPT", 21255),
    ("I_GWROPT", 21268),
    ("I_LINK", 21260),
    ("I_LIST", 21269),
    ("I_LOOK", 21252),
    ("I_NREAD", 21249),
    ("I_PEEK", 21263),
    ("I_PLINK", 21270),
    ("I_POP", 21251),
    ("I_PUNLINK", 21271),
    ("I_PUSH", 21250),
    ("I_RECVFD", 21262),
    ("I_SENDFD", 21265),
    ("I_SETCLTIME", 21280),
    ("I_SETSIG", 21257),
    ("I_SRDOPT", 21254),
    ("I_STR", 21256),
    ("I_SWROPT", 21267),
    ("I_UNLINK", 21261),
];

static METHODS: &[MethodDef] = &[
    MethodDef::method("fcntl", NativeFn::Keywords(fcntl)),
    MethodDef::method("ioctl", NativeFn::Keywords(ioctl)),
    MethodDef::method("flock", NativeFn::Keywords(flock)),
    MethodDef::method("lockf", NativeFn::Keywords(lockf)),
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
        if value.is_bool() {
            // SAFETY: native functions run on the runtime embedded in a `VmThread`.
            let vm = unsafe { VmThread::from_rt(rt) };
            let category = vm.rt.ty(objects::BuiltinType::RuntimeWarning).value(&vm.rt);
            vm.warn(category, "bool is used as a file descriptor", 1)?;
        }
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
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{}.fileno() must return an int, not {}",
                    rt.type_name(value),
                    rt.type_name(result)
                ),
            ));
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

/// Runs a system call with the GIL released, retrying `EINTR` after signal handlers
/// (PEP 475), as CPython does for every call of this module; `Ok(Err(errno))` reports the
/// failure.
fn retry(rt: &mut Rt, mut call: impl FnMut() -> c_int + Send) -> PyResult<Result<c_int, c_int>> {
    release::syscall(rt, || release::check(call()))
}

/// [`retry`], raising `OSError` for the failure.
fn retried(rt: &mut Rt, call: impl FnMut() -> c_int + Send) -> PyResult<c_int> {
    retry(rt, call)?.map_err(|error| os_error(rt, error))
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
            let result = retried(rt, || unsafe { libc::fcntl(fd, code, value as c_int) })?;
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
        let result = retried(rt, || unsafe { libc::ioctl(fd, request, value) })?;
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
    mut call: impl FnMut(*mut u8) -> c_int + Send,
) -> PyResult<Value> {
    let length = data.len();
    if length <= BUFFER_SIZE {
        let mut buffer = [0_u8; BUFFER_SIZE + GUARD.len()];
        buffer[..length].copy_from_slice(data);
        buffer[length..length + GUARD.len()].copy_from_slice(GUARD);
        retried(rt, || call(buffer.as_mut_ptr()))?;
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
    retried(rt, || call(buffer.as_mut_ptr()))?;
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
    let pinned = buffer::get(rt, arg, BufferFlags::WRITABLE)?.detach();
    let Some(mut raw) = pinned.as_raw_mut() else {
        pinned.release(rt);
        return Ok(None);
    };
    // SAFETY: the export stays pinned (and writable by this call alone) until it is released
    // below, after the call; this is its only slice.
    let data = unsafe { raw.as_mut_slice() };
    let length = data.len();
    let result = if length <= BUFFER_SIZE {
        let mut copy = [0_u8; BUFFER_SIZE + GUARD.len()];
        copy[..length].copy_from_slice(data);
        copy[length..length + GUARD.len()].copy_from_slice(GUARD);
        // SAFETY: the copy is writable for the argument plus the guard.
        let outcome = retry(rt, || unsafe {
            libc::ioctl(fd, request, copy.as_mut_ptr())
        });
        if matches!(outcome, Ok(Ok(_))) {
            data.copy_from_slice(&copy[..length]);
        }
        outcome.map(|outcome| (outcome, copy[length..length + GUARD.len()] != GUARD[..]))
    } else {
        // SAFETY: the pinned export is writable for its whole length.
        retry(rt, || unsafe {
            libc::ioctl(fd, request, data.as_mut_ptr())
        })
        .map(|outcome| (outcome, false))
    };
    pinned.release(rt);
    let (outcome, clobbered) = result?;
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
    // `LOCK_EX`/`LOCK_SH` wait for another holder, possibly a thread of this process.
    // SAFETY: flock takes scalars.
    retried(rt, || unsafe { libc::flock(fd, code) })?;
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
    // `F_SETLKW` waits for another holder.
    // SAFETY: `lock` is a valid flock for the locking command.
    retried(rt, || unsafe { libc::fcntl(fd, command, &raw mut lock) })?;
    Ok(Value::NONE)
}
