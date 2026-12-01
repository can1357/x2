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
    Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, dict, float, int, intern,
    native, number, typeops,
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

static MODULE_METHODS: &[MethodDef] = &[MethodDef::method(
    "sem_unlink",
    NativeFn::Keywords(sem_unlink),
)];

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
