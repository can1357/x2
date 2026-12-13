//! Native `_multiprocessing`: `SemLock` over POSIX named semaphores (`sem_open(3)`), and
//! `sem_unlink`, as CPython's `semaphore.c` implements them on Unix.
//!
//! A `SemLock` is a recursive mutex (`kind` 0) or a counting semaphore (`kind` 1). macOS has
//! no `sem_timedwait` and no working `sem_getvalue`: there a timed acquire polls with
//! `sem_trywait` and sleeps of up to 20 ms (CPython's `sem_timedwait_save`), `_get_value`
//! raises `NotImplementedError`, and `release` checks over-release only for `maxvalue == 1`
//! (`flags['HAVE_BROKEN_SEM_GETVALUE']`). A wait interrupted by a signal runs the Python
//! signal handlers and resumes, or raises what they raised.
//!
//! The ports of the `multiprocessing` package's modules (ADR 0217) are its submodules:
//! [`pool`].

use core::cell::Cell;
use core::ffi::{c_int, c_uint};
use std::ffi::CString;

use abi::Value;
use objects::string::{self, Str};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, buffer, bytes, dict,
    float, int, intern, native, number, typeops,
};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};
use super::release::{self, Detached};

pub mod pool;
pub mod popen_fork;
pub mod util;

/// Registry identity of `_multiprocessing.SemLock`.
pub static SEM_LOCK: TypeKey = TypeKey::new("_multiprocessing.SemLock");

const RECURSIVE_MUTEX: c_int = 0;
const SEMAPHORE: c_int = 1;

/// `SEM_VALUE_MAX`.
#[cfg(target_os = "macos")]
const SEM_VALUE_MAX: i64 = 32767;
/// `SEM_VALUE_MAX`.
#[cfg(not(target_os = "macos"))]
const SEM_VALUE_MAX: i64 = 2_147_483_647;

/// Whether `sem_getvalue` is unusable (`HAVE_BROKEN_SEM_GETVALUE`).
const BROKEN_GETVALUE: bool = cfg!(target_os = "macos");

/// The payload of a `SemLock`.
struct SemLock {
    handle: *mut libc::sem_t,
    last_tid: Cell<u64>,
    count: Cell<i32>,
    maxvalue: c_int,
    kind: c_int,
    name: Option<String>,
}

// SAFETY: no GC references; destruction closes the semaphore handle.
unsafe impl native::NativeObject for SemLock {}

impl Drop for SemLock {
    fn drop(&mut self) {
        if self.handle != libc::SEM_FAILED {
            // SAFETY: the handle came from `sem_open` and is closed once.
            unsafe { libc::sem_close(self.handle) };
        }
    }
}

fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn os_error(rt: &mut Rt, number: c_int) -> Raised {
    crate::stdlib::posix::fd::raise_errno(rt, number, Value::NONE)
}

fn thread_id() -> u64 {
    // SAFETY: `pthread_self` has no preconditions.
    unsafe { libc::pthread_self() as u64 }
}

fn payload<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a SemLock> {
    native::get::<SemLock>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!("invalid native payload for '{}'", rt.type_name(*this)),
        )
    })
}

/// CPython's `ISMINE`.
fn is_mine(lock: &SemLock) -> bool {
    lock.count.get() > 0 && lock.last_tid.get() == thread_id()
}

/// Runs the Python signal handlers after an interrupted wait (`PyErr_CheckSignals`).
fn check_signals(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: native methods receive their VmThread's runtime.
    unsafe { VmThread::from_rt(rt) }.service_poll()
}

/// A `str` argument converted by clinic's `str` converter (strict UTF-8, no NUL).
fn c_string(rt: &mut Rt, function: &str, argument: &str, value: Value) -> PyResult<CString> {
    let Some(text) = Gc::<Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() {argument} must be str, not {}",
                rt.arg_type_name(value)
            ),
        ));
    };
    if string::code_points(text).any(|code| (0xd800..=0xdfff).contains(&code)) {
        let codec = intern::intern_static(rt, "utf-8")?;
        string::encode_builtin(rt, text, codec, Value::MISSING)?;
    }
    CString::new(text.to_string()).map_err(|_| rt.raise(Exc::ValueError, "embedded null character"))
}

fn new_object(
    rt: &mut Rt,
    class: Gc<Type>,
    handle: *mut libc::sem_t,
    kind: c_int,
    maxvalue: c_int,
    name: Option<String>,
) -> PyResult<Value> {
    native::alloc(
        rt,
        class,
        SemLock {
            handle,
            last_tid: Cell::new(0),
            count: Cell::new(0),
            maxvalue,
            kind,
            name,
        },
    )
}

static NEW: Signature = Signature {
    name: "SemLock",
    qualified: "SemLock",
    params: &["kind", "value", "maxvalue", "name", "unlink"],
    positional_only: 0,
    positional: 5,
    required: 5,
};

fn sem_lock_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("SemLock class");
    if args.len() > NEW.params.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("SemLock() takes at most 5 arguments ({} given)", args.len()),
        ));
    }
    let [kind, value, maxvalue, name, unlink] = clinic::bind(rt, &NEW, args, names)?;
    let kind = clinic::c_int(rt, kind, 0)?;
    let value = clinic::c_int(rt, value, 0)?;
    let maxvalue = clinic::c_int(rt, maxvalue, 0)?;
    let c_name = c_string(rt, "SemLock", "argument 'name'", name)?;
    let unlink = clinic::flag(rt, unlink, false)?;
    if kind != RECURSIVE_MUTEX && kind != SEMAPHORE {
        return Err(rt.raise(Exc::ValueError, "unrecognized kind"));
    }
    // SAFETY: the name is NUL-terminated; mode and value are promoted for the variadic ABI.
    let handle = unsafe {
        libc::sem_open(
            c_name.as_ptr(),
            libc::O_CREAT | libc::O_EXCL,
            0o600 as c_uint,
            value as c_uint,
        )
    };
    if handle == libc::SEM_FAILED {
        return Err(os_error(rt, errno()));
    }
    // SAFETY: the name is NUL-terminated.
    if unlink && unsafe { libc::sem_unlink(c_name.as_ptr()) } < 0 {
        let error = os_error(rt, errno());
        // SAFETY: the handle was just opened and is closed once.
        unsafe { libc::sem_close(handle) };
        return Err(error);
    }
    let name = (!unlink).then(|| c_name.to_string_lossy().into_owned());
    new_object(rt, class, handle, kind, maxvalue, name)
}

/// The deadline `timeout` seconds from now (CPython's rounding).
fn deadline(rt: &mut Rt, timeout: Value) -> PyResult<libc::timespec> {
    let Some(mut seconds) = float::value(rt, timeout).or_else(|| {
        number::index(rt, timeout)
            .ok()
            .and_then(|value| int::to_f64(rt, value).ok())
    }) else {
        rt.clear_exception();
        return Err(rt.raise(
            Exc::TypeError,
            format!("must be real number, not {}", rt.type_name(timeout)),
        ));
    };
    if seconds < 0.0 {
        seconds = 0.0;
    }
    let mut now = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    // SAFETY: `now` is writable; the time zone is not asked for.
    if unsafe { libc::gettimeofday(&raw mut now, core::ptr::null_mut()) } < 0 {
        return Err(os_error(rt, errno()));
    }
    let whole = seconds as i64;
    let nanos = (1e9 * (seconds - whole as f64) + 0.5) as i64;
    let mut sec = now.tv_sec + whole;
    #[cfg_attr(
        target_os = "linux",
        expect(clippy::useless_conversion, reason = "`suseconds_t` is `i32` on macOS")
    )]
    let mut nsec = i64::from(now.tv_usec) * 1000 + nanos;
    sec += nsec / 1_000_000_000;
    nsec %= 1_000_000_000;
    Ok(libc::timespec {
        tv_sec: sec as libc::time_t,
        tv_nsec: nsec as _,
    })
}

/// A semaphore handle for a wait running without the GIL: POSIX semaphores are made for
/// concurrent use, and the `SemLock` owning the handle stays alive (its caller holds it)
/// until the wait returns.
type Semaphore = Detached<*mut libc::sem_t>;

/// `sem_timedwait` with the GIL released, where the platform has it; 0 or the errno of the
/// failure.
#[cfg(not(target_os = "macos"))]
fn timed_wait(
    rt: &mut Rt,
    semaphore: &mut Semaphore,
    deadline: &libc::timespec,
) -> PyResult<c_int> {
    Ok(release::interruptible(rt, || {
        let handle = *semaphore.get_mut();
        // SAFETY: a live semaphore handle and a valid deadline.
        let result = unsafe { libc::sem_timedwait(handle, deadline) };
        if result < 0 { release::errno() } else { 0 }
    }))
}

/// CPython's `sem_timedwait_save` for platforms without `sem_timedwait`: poll with
/// `sem_trywait`, sleeping up to 20 ms between attempts with the GIL released, and take the
/// GIL back to run the signal handlers after each sleep. Returns 0 or the errno of the
/// failure (`ETIMEDOUT` at the deadline).
#[cfg(target_os = "macos")]
fn timed_wait(
    rt: &mut Rt,
    semaphore: &mut Semaphore,
    deadline: &libc::timespec,
) -> PyResult<c_int> {
    let deadline_usec = deadline.tv_nsec / 1000;
    let deadline_sec = deadline.tv_sec;
    let mut delay: i64 = 0;
    loop {
        // `Some`: the wait ended with this result.
        let ended = release::released(rt, || {
            let handle = *semaphore.get_mut();
            // SAFETY: a live semaphore handle.
            if unsafe { libc::sem_trywait(handle) } == 0 {
                return Some(0);
            }
            let number = release::errno();
            if number != libc::EAGAIN {
                return Some(number);
            }
            let mut now = libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            };
            // SAFETY: `now` is writable.
            if unsafe { libc::gettimeofday(&raw mut now, core::ptr::null_mut()) } < 0 {
                return Some(release::errno());
            }
            let (now_sec, now_usec) = (now.tv_sec, i64::from(now.tv_usec));
            if deadline_sec < now_sec || (deadline_sec == now_sec && deadline_usec <= now_usec) {
                return Some(libc::ETIMEDOUT);
            }
            let difference = (deadline_sec - now_sec) * 1_000_000 + (deadline_usec - now_usec);
            delay = delay.min(20_000).min(difference);
            let mut pause = libc::timeval {
                tv_sec: (delay / 1_000_000) as libc::time_t,
                tv_usec: (delay % 1_000_000) as _,
            };
            // SAFETY: no descriptor sets; `pause` is writable.
            let slept = unsafe {
                libc::select(
                    0,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    &raw mut pause,
                )
            };
            if slept < 0 {
                let number = release::errno();
                if number != libc::EINTR {
                    return Some(number);
                }
            }
            None
        });
        if let Some(number) = ended {
            return Ok(number);
        }
        check_signals(rt)?;
        delay += 1000;
    }
}

static ACQUIRE: Signature = Signature {
    name: "acquire",
    qualified: "acquire",
    params: &["block", "timeout"],
    positional_only: 0,
    positional: 2,
    required: 0,
};

fn acquire(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [block, timeout] = clinic::bind(rt, &ACQUIRE, args, names)?;
    let blocking = clinic::flag(rt, block, true)?;
    let lock = payload(rt, &this)?;
    acquire_lock(rt, lock, blocking, timeout)
}

fn acquire_lock(rt: &mut Rt, lock: &SemLock, blocking: bool, timeout: Value) -> PyResult<Value> {
    if lock.kind == RECURSIVE_MUTEX && is_mine(lock) {
        lock.count.set(lock.count.get() + 1);
        return Ok(Value::TRUE);
    }
    let until = if timeout.is_missing() || timeout.is_none() {
        None
    } else {
        Some(deadline(rt, timeout)?)
    };
    // Without blocking first: no system call that sleeps.
    let mut failure = loop {
        // SAFETY: a live semaphore handle.
        if unsafe { libc::sem_trywait(lock.handle) } == 0 {
            break 0;
        }
        let number = errno();
        if number != libc::EINTR {
            break number;
        }
        check_signals(rt)?;
    };
    if failure == libc::EAGAIN && blocking {
        // SAFETY: see `Semaphore`.
        let mut semaphore = unsafe { Detached::new(lock.handle) };
        // The waits run with the GIL released; an interrupted one runs the signal handlers
        // with the GIL and resumes (PEP 475), as in CPython; `_x2.interrupt` interrupts them
        // too (ADR 0209).
        failure = loop {
            let number = match &until {
                None => release::interruptible(rt, || {
                    let handle = *semaphore.get_mut();
                    // SAFETY: a live semaphore handle.
                    if unsafe { libc::sem_wait(handle) } == 0 {
                        0
                    } else {
                        release::errno()
                    }
                }),
                Some(until) => timed_wait(rt, &mut semaphore, until)?,
            };
            if number != libc::EINTR {
                break number;
            }
            check_signals(rt)?;
        };
    }
    match failure {
        0 => {
            lock.count.set(lock.count.get() + 1);
            lock.last_tid.set(thread_id());
            Ok(Value::TRUE)
        }
        libc::EAGAIN | libc::ETIMEDOUT => Ok(Value::FALSE),
        number => Err(os_error(rt, number)),
    }
}

fn release(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    release_lock(rt, lock)
}

fn release_lock(rt: &mut Rt, lock: &SemLock) -> PyResult<Value> {
    if lock.kind == RECURSIVE_MUTEX {
        if !is_mine(lock) {
            return Err(rt.raise(
                Exc::AssertionError,
                "attempt to release recursive lock not owned by thread",
            ));
        }
        if lock.count.get() > 1 {
            lock.count.set(lock.count.get() - 1);
            return Ok(Value::NONE);
        }
    } else if BROKEN_GETVALUE {
        // Only `maxvalue == 1` is checked, with a probe that undoes itself.
        // SAFETY: a live semaphore handle.
        if lock.maxvalue == 1 && unsafe { libc::sem_trywait(lock.handle) } == 0 {
            // SAFETY: as above.
            if unsafe { libc::sem_post(lock.handle) } < 0 {
                return Err(os_error(rt, errno()));
            }
            return Err(rt.raise(Exc::ValueError, "semaphore or lock released too many times"));
        }
        if lock.maxvalue == 1 && errno() != libc::EAGAIN {
            return Err(os_error(rt, errno()));
        }
    } else {
        let value = semaphore_value(rt, lock)?;
        if value >= lock.maxvalue {
            return Err(rt.raise(Exc::ValueError, "semaphore or lock released too many times"));
        }
    }
    // SAFETY: a live semaphore handle.
    if unsafe { libc::sem_post(lock.handle) } < 0 {
        return Err(os_error(rt, errno()));
    }
    lock.count.set(lock.count.get() - 1);
    Ok(Value::NONE)
}

/// `sem_getvalue`, where it works.
#[cfg(not(target_os = "macos"))]
fn semaphore_value(rt: &mut Rt, lock: &SemLock) -> PyResult<c_int> {
    let mut value: c_int = 0;
    // SAFETY: a live semaphore handle; `value` is writable.
    if unsafe { libc::sem_getvalue(lock.handle, &raw mut value) } < 0 {
        return Err(os_error(rt, errno()));
    }
    Ok(value)
}

/// `sem_getvalue` is unusable here (`HAVE_BROKEN_SEM_GETVALUE`).
#[cfg(target_os = "macos")]
fn semaphore_value(rt: &mut Rt, _lock: &SemLock) -> PyResult<c_int> {
    Err(rt.raise(Exc::NotImplementedError, objects::ErrArg::Empty))
}

fn count(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    Ok(Value::int(i64::from(lock.count.get())).expect("C int"))
}

fn mine(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    Ok(Value::from_bool(is_mine(lock)))
}

fn get_value(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    // Some implementations count waiting threads as a negative value.
    let value = semaphore_value(rt, lock)?.max(0);
    Ok(Value::int(i64::from(value)).expect("C int"))
}

fn is_zero(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    if BROKEN_GETVALUE {
        // SAFETY: a live semaphore handle.
        if unsafe { libc::sem_trywait(lock.handle) } < 0 {
            let number = errno();
            if number == libc::EAGAIN {
                return Ok(Value::TRUE);
            }
            return Err(os_error(rt, number));
        }
        // SAFETY: as above.
        if unsafe { libc::sem_post(lock.handle) } < 0 {
            return Err(os_error(rt, errno()));
        }
        return Ok(Value::FALSE);
    }
    Ok(Value::from_bool(semaphore_value(rt, lock)? == 0))
}

fn after_fork(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    lock.count.set(0);
    Ok(Value::NONE)
}

fn enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    acquire_lock(rt, lock, true, Value::NONE)
}

fn exit(rt: &mut Rt, this: Value, _args: &[Value]) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    release_lock(rt, lock)
}

/// `_rebuild(handle, kind, maxvalue, name)`: reopens the named semaphore (in a child), or
/// adopts the inherited handle when it has no name (after `fork`).
fn rebuild(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("SemLock class");
    let handle = number::index(rt, args[0])?;
    let handle = int::to_i64(handle).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C unsigned long",
        )
    })?;
    let kind = clinic::c_int(rt, args[1], 0)?;
    let maxvalue = clinic::c_int(rt, args[2], 0)?;
    let name = if args[3].is_none() {
        None
    } else {
        Some(c_string(rt, "_rebuild", "argument 4", args[3])?)
    };
    let handle = match &name {
        Some(c_name) => {
            // SAFETY: the name is NUL-terminated; opening an existing semaphore.
            let opened = unsafe { libc::sem_open(c_name.as_ptr(), 0) };
            if opened == libc::SEM_FAILED {
                return Err(os_error(rt, errno()));
            }
            opened
        }
        // An unnamed rebuild adopts the handle inherited across `fork`, as CPython does.
        None => handle as usize as *mut libc::sem_t,
    };
    let name = name.map(|c_name| c_name.to_string_lossy().into_owned());
    new_object(rt, class, handle, kind, maxvalue, name)
}

fn handle(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    int::from_i128(rt, lock.handle as usize as i128)
}

fn kind(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    Ok(Value::int(i64::from(lock.kind)).expect("C int"))
}

fn maxvalue(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    Ok(Value::int(i64::from(lock.maxvalue)).expect("C int"))
}

fn name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = payload(rt, &this)?;
    match &lock.name {
        Some(name) => {
            let name = name.clone();
            string::from_str(rt, &name)
        }
        None => Ok(Value::NONE),
    }
}

static SEM_UNLINK: Signature = Signature {
    name: "sem_unlink",
    qualified: "_multiprocessing.sem_unlink",
    params: &["name"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn sem_unlink(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [name] = clinic::bind(rt, &SEM_UNLINK, args, names)?;
    let c_name = c_string(rt, "sem_unlink", "argument", name)?;
    // SAFETY: the name is NUL-terminated.
    if unsafe { libc::sem_unlink(c_name.as_ptr()) } < 0 {
        return Err(os_error(rt, errno()));
    }
    Ok(Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(sem_lock_new)),
    MethodDef::method("acquire", NativeFn::Keywords(acquire))
        .with_doc("Acquire the semaphore/lock."),
    MethodDef::method("release", NativeFn::NoArgs(release)).with_doc("Release the semaphore/lock."),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter)).with_doc("Enter the semaphore/lock."),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 0,
            max: 3,
            f: exit,
        },
    )
    .with_doc("Exit the semaphore/lock."),
    MethodDef::method("_count", NativeFn::NoArgs(count))
        .with_doc("Num of `acquire()`s minus num of `release()`s for this process."),
    MethodDef::method("_is_mine", NativeFn::NoArgs(mine))
        .with_doc("Whether the lock is owned by this thread."),
    MethodDef::method("_get_value", NativeFn::NoArgs(get_value))
        .with_doc("Get the value of the semaphore."),
    MethodDef::method("_is_zero", NativeFn::NoArgs(is_zero))
        .with_doc("Return whether semaphore has value zero."),
    MethodDef::method("_after_fork", NativeFn::NoArgs(after_fork))
        .with_doc("Rezero the net acquisition count after fork()."),
    MethodDef::class_method(
        "_rebuild",
        NativeFn::Positional {
            min: 4,
            max: 4,
            f: rebuild,
        },
    ),
    MethodDef::getter("handle", handle),
    MethodDef::getter("kind", kind),
    MethodDef::getter("maxvalue", maxvalue),
    MethodDef::getter("name", name),
];

const FRAME_BUFSIZE: usize = 64 * 1024;

/// On an interruptible thread with a blocking descriptor, waits in `poll([fd, wake_fd])`
/// before blocking I/O so `_x2.interrupt` wakes it (ADR 0206).
fn wait_fd_interruptible(rt: &mut Rt, fd: c_int, events: i16) -> PyResult<()> {
    if fd < 0 {
        return Ok(());
    }
    let Some(signal) = release::interrupt_signal(rt) else {
        return Ok(());
    };
    // SAFETY: scalar fcntl query on descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 && flags & libc::O_NONBLOCK == 0 {
        let _ = release::poll_fd_interruptible(rt, fd, events, None, &signal)?;
    }
    Ok(())
}

/// Writes a length-prefixed `multiprocessing.connection.Connection` frame (`!i` or `-1` + `!Q`
/// header followed by `buf`) to `fd` in a single GIL-released `writev`/`write` loop.
fn send_frame(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let fd = clinic::c_int(rt, args[0], 0)?;
    buffer::with_raw_export(rt, args[1], |rt, span| {
        let total_len = span.nbytes();
        let mut header = [0u8; 12];
        let header_len: usize = if total_len > 0x7fff_ffff {
            header[0..4].copy_from_slice(&(-1_i32).to_be_bytes());
            header[4..12].copy_from_slice(&(total_len as u64).to_be_bytes());
            12
        } else {
            header[0..4].copy_from_slice(&(total_len as i32).to_be_bytes());
            4
        };
        let mut header_off: usize = 0;
        let mut body_off: usize = 0;
        let span_addr = span.as_ptr() as usize;
        let interruptible = release::interrupt_signal(rt).is_some();
        while header_off < header_len || body_off < total_len {
            if interruptible {
                wait_fd_interruptible(rt, fd, libc::POLLOUT)?;
            }
            let outcome = release::syscall(rt, || {
                loop {
                    let n = if header_off < header_len {
                        let h_rem = header_len - header_off;
                        let b_rem = total_len - body_off;
                        if b_rem > 0 {
                            let iov = [
                                libc::iovec {
                                    iov_base: header
                                        .as_ptr()
                                        .wrapping_add(header_off)
                                        .cast_mut()
                                        .cast(),
                                    iov_len: h_rem,
                                },
                                libc::iovec {
                                    iov_base: (span_addr as *const u8)
                                        .wrapping_add(body_off)
                                        .cast_mut()
                                        .cast(),
                                    iov_len: b_rem,
                                },
                            ];
                            // SAFETY: `header` is live on the stack and `span` is pinned for
                            // the full extent of `with_raw_export`.
                            unsafe { libc::writev(fd, iov.as_ptr(), 2) }
                        } else {
                            // SAFETY: `header` is live for `h_rem` bytes.
                            unsafe {
                                libc::write(
                                    fd,
                                    header.as_ptr().wrapping_add(header_off).cast(),
                                    h_rem,
                                )
                            }
                        }
                    } else {
                        let b_rem = total_len - body_off;
                        // SAFETY: `span` is pinned for `total_len` bytes.
                        unsafe {
                            libc::write(
                                fd,
                                (span_addr as *const u8).wrapping_add(body_off).cast(),
                                b_rem,
                            )
                        }
                    };
                    if n < 0 {
                        return Err(release::errno());
                    }
                    let mut wrote = n as usize;
                    if header_off < header_len {
                        let h_take = wrote.min(header_len - header_off);
                        header_off += h_take;
                        wrote -= h_take;
                    }
                    body_off += wrote;
                    if (header_off >= header_len && body_off >= total_len) || interruptible {
                        return Ok(());
                    }
                }
            })?;
            if let Err(code) = outcome {
                return Err(os_error(rt, code));
            }
        }
        Ok(Value::NONE)
    })
}

/// Reads a length-prefixed `multiprocessing.connection.Connection` frame (`!i` or `-1` + `!Q`
/// header followed by payload) from `fd` in a single GIL-released read loop, returning `bytes`
/// or `None` when the frame exceeds `maxsize`.
fn recv_frame(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let fd = clinic::c_int(rt, args[0], 0)?;
    let maxsize: Option<u64> = if args.len() < 2 || args[1].is_none() {
        None
    } else {
        let idx = number::index(rt, args[1])?;
        let Some(val) = int::to_i64(idx) else {
            return Err(rt.raise(Exc::OverflowError, "maxlength out of range"));
        };
        if val < 0 {
            return Err(rt.raise(Exc::ValueError, "negative maxlength"));
        }
        Some(val as u64)
    };

    enum Phase {
        Header4(usize),
        Header8(usize),
        Payload { size: usize, read: usize },
    }
    enum FrameRead {
        Continue,
        Bytes(Vec<u8>),
        TooLong,
        Eof,
        Truncated,
    }

    let mut phase = Phase::Header4(0);
    let mut header4 = [0u8; 4];
    let mut header8 = [0u8; 8];
    let mut buf: Vec<u8> = Vec::new();
    let interruptible = release::interrupt_signal(rt).is_some();

    let finished = loop {
        if interruptible {
            wait_fd_interruptible(rt, fd, libc::POLLIN)?;
        }
        let outcome = release::syscall(rt, || {
            loop {
                match &mut phase {
                    Phase::Header4(got) => {
                        let rem = 4 - *got;
                        // SAFETY: `header4[*got..4]` is writable for `rem` bytes.
                        let n = unsafe {
                            libc::read(fd, header4.as_mut_ptr().add(*got).cast(), rem)
                        };
                        if n < 0 {
                            return Err(release::errno());
                        }
                        if n == 0 {
                            return Ok(if *got == 0 {
                                FrameRead::Eof
                            } else {
                                FrameRead::Truncated
                            });
                        }
                        *got += n as usize;
                        if *got == 4 {
                            let raw = i32::from_be_bytes(header4);
                            if raw == -1 {
                                phase = Phase::Header8(0);
                            } else if raw <= 0 {
                                return Ok(FrameRead::Bytes(Vec::new()));
                            } else {
                                let size = raw as u64;
                                if maxsize.is_some_and(|max| size > max) {
                                    return Ok(FrameRead::TooLong);
                                }
                                phase = Phase::Payload {
                                    size: size as usize,
                                    read: 0,
                                };
                            }
                        }
                    }
                    Phase::Header8(got) => {
                        let rem = 8 - *got;
                        // SAFETY: `header8[*got..8]` is writable for `rem` bytes.
                        let n = unsafe {
                            libc::read(fd, header8.as_mut_ptr().add(*got).cast(), rem)
                        };
                        if n < 0 {
                            return Err(release::errno());
                        }
                        if n == 0 {
                            return Ok(if *got == 0 {
                                FrameRead::Eof
                            } else {
                                FrameRead::Truncated
                            });
                        }
                        *got += n as usize;
                        if *got == 8 {
                            let size = u64::from_be_bytes(header8);
                            if maxsize.is_some_and(|max| size > max) {
                                return Ok(FrameRead::TooLong);
                            }
                            if size == 0 {
                                return Ok(FrameRead::Bytes(Vec::new()));
                            }
                            let Ok(size) = usize::try_from(size) else {
                                return Err(libc::ENOMEM);
                            };
                            phase = Phase::Payload { size, read: 0 };
                        }
                    }
                    Phase::Payload { size, read } => {
                        let want = (*size - *read).min(FRAME_BUFSIZE);
                        buf.reserve(want);
                        // SAFETY: `buf.reserve(want)` guarantees `want` writable spare bytes
                        // starting at `buf.as_mut_ptr().add(*read)`; `buf.len() == *read`.
                        let n = unsafe {
                            libc::read(fd, buf.as_mut_ptr().add(*read).cast(), want)
                        };
                        if n < 0 {
                            return Err(release::errno());
                        }
                        if n == 0 {
                            return Ok(if *read == 0 {
                                FrameRead::Eof
                            } else {
                                FrameRead::Truncated
                            });
                        }
                        let n = n as usize;
                        *read += n;
                        // SAFETY: `libc::read` initialized the `n` bytes just appended.
                        unsafe { buf.set_len(*read) };
                        if *read == *size {
                            return Ok(FrameRead::Bytes(core::mem::take(&mut buf)));
                        }
                    }
                }
                if interruptible {
                    return Ok(FrameRead::Continue);
                }
            }
        })?;
        match outcome {
            Ok(FrameRead::Continue) => continue,
            other => break other,
        }
    };

    match finished {
        Ok(FrameRead::Bytes(data)) => bytes::from_bytes(rt, &data),
        Ok(FrameRead::TooLong) => Ok(Value::NONE),
        Ok(FrameRead::Eof) => Err(rt.raise(Exc::EOFError, objects::ErrArg::Empty)),
        Ok(FrameRead::Truncated) => Err(rt.raise(Exc::OSError, "got end of file during message")),
        Ok(FrameRead::Continue) => unreachable!(),
        Err(code) => Err(os_error(rt, code)),
    }
}

/// Zero-timeout readability check on a single descriptor with the GIL held (ADR 0211).
/// Returns `True`/`False`, or `None` on macOS when `fd >= FD_SETSIZE` or `EBADF` so the
/// caller falls back to the selector path.
fn poll_fd_zero(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let fd = clinic::c_int(rt, args[0], 0)?;
    if fd < 0 {
        return Err(rt.raise(Exc::ValueError, format!("Invalid file descriptor: {fd}")));
    }
    #[cfg(target_os = "macos")]
    {
        if fd >= libc::FD_SETSIZE as c_int {
            return Ok(Value::NONE);
        }
        loop {
            // SAFETY: `rfds` is zeroed and initialized before `select`; `0 <= fd < FD_SETSIZE`.
            let rc = unsafe {
                let mut rfds: libc::fd_set = core::mem::zeroed();
                libc::FD_ZERO(&raw mut rfds);
                libc::FD_SET(fd, &raw mut rfds);
                let mut tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                };
                libc::select(
                    fd + 1,
                    &raw mut rfds,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    &raw mut tv,
                )
            };
            if rc >= 0 {
                return Ok(Value::from_bool(rc > 0));
            }
            let err = errno();
            if err == libc::EINTR {
                check_signals(rt)?;
                continue;
            }
            if err == libc::EBADF {
                return Ok(Value::NONE);
            }
            return Err(os_error(rt, err));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        loop {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is one writable `pollfd` for the duration of the call.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
            if rc >= 0 {
                return Ok(Value::from_bool(rc > 0));
            }
            let err = errno();
            if err == libc::EINTR {
                check_signals(rt)?;
                continue;
            }
            return Err(os_error(rt, err));
        }
    }
}

static MODULE_METHODS: &[MethodDef] = &[
    MethodDef::method("sem_unlink", NativeFn::Keywords(sem_unlink)),
    MethodDef::method(
        "_send_frame",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: send_frame,
        },
    ),
    MethodDef::method(
        "_recv_frame",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: recv_frame,
        },
    ),
    MethodDef::method(
        "_poll_fd_zero",
        NativeFn::Positional {
            min: 1,
            max: 1,
            f: poll_fd_zero,
        },
    ),
];

fn install(vm: &mut VmThread) -> PyResult<Gc<Type>> {
    if let Some(class) = vm.registered_type(&SEM_LOCK) {
        return Ok(class);
    }
    let class = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "SemLock",
            module: "_multiprocessing",
            doc: Some("Semaphore/Mutex type"),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: METHODS,
        },
        &[],
    )?;
    // A class constant, entered before the type is used anywhere (no cache to invalidate).
    let maximum = Value::int(SEM_VALUE_MAX).expect("SEM_VALUE_MAX");
    let key = intern::intern_static(&mut vm.rt, "SEM_VALUE_MAX")?;
    let namespace = Gc::<dict::Dict>::exact(class.dict.get()).expect("type namespace");
    dict::setitem(&mut vm.rt, namespace, key, maximum)?;
    vm.register_type(&SEM_LOCK, class);
    Ok(class)
}

/// Creates the native `_multiprocessing` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let class = install(vm)?;
    let module = crate::module::new(vm, "_multiprocessing")?;
    let value = class.value(&vm.rt);
    crate::module::add(vm, module, "SemLock", value)?;
    for def in MODULE_METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    let flags = dict::new(&mut vm.rt)?;
    let table = Gc::<dict::Dict>::exact(flags).expect("dict");
    let names: &[&'static str] = if BROKEN_GETVALUE {
        &["HAVE_SEM_OPEN", "HAVE_BROKEN_SEM_GETVALUE"]
    } else {
        &["HAVE_SEM_OPEN", "HAVE_SEM_TIMEDWAIT"]
    };
    for &name in names {
        let key = intern::intern_static(&mut vm.rt, name)?;
        dict::setitem(&mut vm.rt, table, key, Value::int(1).expect("one"))?;
    }
    crate::module::add(vm, module, "flags", flags)?;
    Ok(module)
}
