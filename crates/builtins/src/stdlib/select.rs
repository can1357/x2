//! Native `select` module: `select()`, `poll` objects, `kqueue`/`kevent` (macOS) and `epoll`
//! (Linux), following CPython's `Modules/selectmodule.c`.
//!
//! Every wait runs with the GIL released and retries `EINTR` after servicing the poll bits
//! (PEP 475), recomputing the remaining timeout, so Python signal handlers run and may raise
//! while a call blocks.

use core::ffi::c_int;
use std::time::{Duration, Instant};

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, call, int, list, string, tuple,
};
use vm::VmThread;

use super::posix::fd::file_descriptor;
use super::socket::{check_signals, last_error, os_error, remaining, time_ns};
use crate::stdlib::release;

#[cfg(target_os = "linux")]
mod epoll;
#[cfg(target_os = "macos")]
mod kqueue;
mod poll;

#[cfg(target_os = "linux")]
pub use epoll::EPOLL_TYPE;
#[cfg(target_os = "macos")]
pub use kqueue::{KEVENT_TYPE, KQUEUE_TYPE, after_fork_child};
pub use poll::POLL_TYPE;

const MODULE_DOC: &str = "This module supports asynchronous I/O on multiple file descriptors.\n\n*** IMPORTANT NOTICE ***\nOn Windows, only sockets are supported; on Unix, all file descriptors.";

#[cfg(target_os = "macos")]
static CONSTANTS: &[(&str, i64)] = &[
    // macOS ABI values, as CPython 3.14.6 exposes them (KQ_NOTE_PCTRLMASK is signed there).
    ("KQ_EV_ADD", 1),
    ("KQ_EV_CLEAR", 32),
    ("KQ_EV_DELETE", 2),
    ("KQ_EV_DISABLE", 8),
    ("KQ_EV_ENABLE", 4),
    ("KQ_EV_EOF", 32768),
    ("KQ_EV_ERROR", 16384),
    ("KQ_EV_FLAG1", 8192),
    ("KQ_EV_ONESHOT", 16),
    ("KQ_EV_SYSFLAGS", 61440),
    ("KQ_FILTER_AIO", -3),
    ("KQ_FILTER_PROC", -5),
    ("KQ_FILTER_READ", -1),
    ("KQ_FILTER_SIGNAL", -6),
    ("KQ_FILTER_TIMER", -7),
    ("KQ_FILTER_VNODE", -4),
    ("KQ_FILTER_WRITE", -2),
    ("KQ_NOTE_ATTRIB", 8),
    ("KQ_NOTE_CHILD", 4),
    ("KQ_NOTE_DELETE", 1),
    ("KQ_NOTE_EXEC", 536_870_912),
    ("KQ_NOTE_EXIT", 2_147_483_648),
    ("KQ_NOTE_EXTEND", 4),
    ("KQ_NOTE_FORK", 1_073_741_824),
    ("KQ_NOTE_LINK", 16),
    ("KQ_NOTE_LOWAT", 1),
    ("KQ_NOTE_PCTRLMASK", -1_048_576),
    ("KQ_NOTE_PDATAMASK", 1_048_575),
    ("KQ_NOTE_RENAME", 32),
    ("KQ_NOTE_REVOKE", 64),
    ("KQ_NOTE_TRACK", 1),
    ("KQ_NOTE_TRACKERR", 2),
    ("KQ_NOTE_WRITE", 2),
    ("PIPE_BUF", libc::PIPE_BUF as i64),
    ("POLLERR", libc::POLLERR as i64),
    ("POLLHUP", libc::POLLHUP as i64),
    ("POLLIN", libc::POLLIN as i64),
    ("POLLNVAL", libc::POLLNVAL as i64),
    ("POLLOUT", libc::POLLOUT as i64),
    ("POLLPRI", libc::POLLPRI as i64),
    ("POLLRDBAND", libc::POLLRDBAND as i64),
    ("POLLRDNORM", libc::POLLRDNORM as i64),
    ("POLLWRBAND", libc::POLLWRBAND as i64),
    ("POLLWRNORM", libc::POLLWRNORM as i64),
];

#[cfg(target_os = "linux")]
static CONSTANTS: &[(&str, i64)] = &[
    ("EPOLLERR", libc::EPOLLERR as i64),
    // CPython exposes the unsigned event bit.
    ("EPOLLET", libc::EPOLLET as u32 as i64),
    ("EPOLLEXCLUSIVE", libc::EPOLLEXCLUSIVE as i64),
    ("EPOLLHUP", libc::EPOLLHUP as i64),
    ("EPOLLIN", libc::EPOLLIN as i64),
    ("EPOLLMSG", libc::EPOLLMSG as i64),
    ("EPOLLONESHOT", libc::EPOLLONESHOT as i64),
    ("EPOLLOUT", libc::EPOLLOUT as i64),
    ("EPOLLPRI", libc::EPOLLPRI as i64),
    ("EPOLLRDBAND", libc::EPOLLRDBAND as i64),
    ("EPOLLRDHUP", libc::EPOLLRDHUP as i64),
    ("EPOLLRDNORM", libc::EPOLLRDNORM as i64),
    ("EPOLLWAKEUP", libc::EPOLLWAKEUP as i64),
    ("EPOLLWRBAND", libc::EPOLLWRBAND as i64),
    ("EPOLLWRNORM", libc::EPOLLWRNORM as i64),
    ("EPOLL_CLOEXEC", libc::EPOLL_CLOEXEC as i64),
    ("PIPE_BUF", libc::PIPE_BUF as i64),
    ("POLLERR", libc::POLLERR as i64),
    ("POLLHUP", libc::POLLHUP as i64),
    ("POLLIN", libc::POLLIN as i64),
    // `libc` lacks POLLMSG; glibc header value.
    ("POLLMSG", 0x400),
    ("POLLNVAL", libc::POLLNVAL as i64),
    ("POLLOUT", libc::POLLOUT as i64),
    ("POLLPRI", libc::POLLPRI as i64),
    ("POLLRDBAND", libc::POLLRDBAND as i64),
    ("POLLRDHUP", libc::POLLRDHUP as i64),
    ("POLLRDNORM", libc::POLLRDNORM as i64),
    ("POLLWRBAND", libc::POLLWRBAND as i64),
    ("POLLWRNORM", libc::POLLWRNORM as i64),
];

/// Creates the native `select` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    poll::install(vm)?;
    #[cfg(target_os = "macos")]
    kqueue::install(vm)?;
    #[cfg(target_os = "linux")]
    epoll::install(vm)?;
    let module = crate::module::new(vm, "select")?;
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let error = vm.rt.ty(BuiltinType::OSError).value(&vm.rt);
    crate::module::add(vm, module, "error", error)?;
    for &(name, number) in CONSTANTS {
        let value = int::from_i64(&mut vm.rt, number)?;
        crate::module::add(vm, module, name, value)?;
    }
    #[cfg(target_os = "macos")]
    for (name, key) in [("kqueue", &KQUEUE_TYPE), ("kevent", &KEVENT_TYPE)] {
        let ty = vm.registered_type(key).expect("select type").value(&vm.rt);
        crate::module::add(vm, module, name, ty)?;
    }
    #[cfg(target_os = "linux")]
    {
        let ty = vm
            .registered_type(&EPOLL_TYPE)
            .expect("epoll type")
            .value(&vm.rt);
        crate::module::add(vm, module, "epoll", ty)?;
    }
    for function in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, function)?;
    }
    Ok(module)
}

/// Converts an iterable to a tuple like `PySequence_Fast`, replacing `TypeError`.
fn sequence(rt: &mut Rt, value: Value, message: &'static str) -> PyResult<Gc<tuple::Tuple>> {
    if let Some(items) = Gc::<tuple::Tuple>::exact(value) {
        return Ok(items);
    }
    let class = rt.ty(BuiltinType::Tuple).value(rt);
    match call::call(rt, class, &[value], Value::NONE) {
        Ok(items) => Ok(Gc::<tuple::Tuple>::downcast(items).expect("tuple() result")),
        Err(error) => {
            if rt.catch(Exc::TypeError) {
                return Err(rt.raise(Exc::TypeError, message));
            }
            Err(error)
        }
    }
}

/// Converts a seconds timeout, replacing a `TypeError` with the select-family message.
fn seconds_timeout(rt: &mut Rt, value: Value) -> PyResult<i64> {
    match time_ns(rt, value, 1_000_000_000) {
        Ok(nanoseconds) => Ok(nanoseconds),
        Err(error) => {
            if rt.catch(Exc::TypeError) {
                return Err(super::socket::timeout_type_error(rt, value));
            }
            Err(error)
        }
    }
}

/// A monotonic deadline `nanoseconds` from now; `None` if it does not fit an `Instant`.
fn deadline_after(nanoseconds: i64) -> Option<Instant> {
    Instant::now().checked_add(Duration::from_nanos(nanoseconds.max(0) as u64))
}

/// Milliseconds for `poll`-style calls, rounding up like `_PyTime_ROUND_TIMEOUT`.
fn milliseconds(nanoseconds: i64) -> c_int {
    nanoseconds
        .saturating_add(1_000_000 - 1)
        .div_euclid(1_000_000)
        .clamp(0, i64::from(c_int::MAX)) as c_int
}

/// A descriptor list of `select()`: the original objects and their descriptors.
struct Watched {
    objects: Gc<tuple::Tuple>,
    descriptors: Vec<c_int>,
}

fn watched(rt: &mut Rt, value: Value) -> PyResult<Watched> {
    let objects = sequence(rt, value, "arguments 1-3 must be sequences")?;
    let mut descriptors = Vec::with_capacity(tuple::len(objects));
    for index in 0..tuple::len(objects) {
        let descriptor = file_descriptor(rt, tuple::item(objects, index))?;
        if descriptor >= libc::FD_SETSIZE as c_int {
            return Err(rt.raise(Exc::ValueError, "filedescriptor out of range in select()"));
        }
        descriptors.push(descriptor);
    }
    Ok(Watched {
        objects,
        descriptors,
    })
}

fn fill(set: &mut libc::fd_set, watched: &Watched, highest: &mut c_int) {
    // SAFETY: set is a writable fd_set.
    unsafe { libc::FD_ZERO(set) };
    for &descriptor in &watched.descriptors {
        // SAFETY: descriptor is within 0..FD_SETSIZE, checked when converted.
        unsafe { libc::FD_SET(descriptor, set) };
        *highest = (*highest).max(descriptor);
    }
}

fn ready(rt: &mut Rt, set: &libc::fd_set, watched: &Watched) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).expect("list");
    for (index, &descriptor) in watched.descriptors.iter().enumerate() {
        // SAFETY: descriptor is within 0..FD_SETSIZE and set is initialized.
        if unsafe { libc::FD_ISSET(descriptor, set) } {
            list::append(rt, items, tuple::item(watched.objects, index))?;
        }
    }
    Ok(result)
}

fn select(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let timeout = match args.get(3) {
        Some(&value) if !value.is_none() => {
            let nanoseconds = seconds_timeout(rt, value)?;
            if nanoseconds < 0 {
                return Err(rt.raise(Exc::ValueError, "timeout must be non-negative"));
            }
            Some(nanoseconds)
        }
        _ => None,
    };
    let lists = [
        watched(rt, args[0])?,
        watched(rt, args[1])?,
        watched(rt, args[2])?,
    ];
    let deadline = timeout.and_then(deadline_after);
    let mut wait = timeout;
    let signal = if wait == Some(0) {
        None
    } else {
        let signal = release::interrupt_signal(rt);
        if signal.is_some() {
            check_signals(rt)?;
        }
        signal
    };
    let wake_fd = signal
        .as_deref()
        .and_then(|signal| signal.wake_fd())
        .filter(|&fd| fd >= 0 && (fd as usize) < libc::FD_SETSIZE);
    let slice_fallback = signal.is_some() && wake_fd.is_none();
    let fallback_ns = i64::from(release::FALLBACK_SLICE_MS) * 1_000_000;
    // SAFETY: fd_set is a plain bit array, valid when zeroed.
    let mut sets: [libc::fd_set; 3] = unsafe { core::mem::zeroed() };
    loop {
        let mut highest = -1;
        for (set, watched) in sets.iter_mut().zip(&lists) {
            fill(set, watched, &mut highest);
        }
        if let Some(fd) = wake_fd {
            // SAFETY: `fd` is within `0..FD_SETSIZE` and `sets[0]` was initialised by `fill`.
            unsafe { libc::FD_SET(fd, &mut sets[0]) };
            highest = highest.max(fd);
        }
        let step = if slice_fallback {
            Some(wait.map_or(fallback_ns, |left| left.min(fallback_ns)))
        } else {
            wait
        };
        let mut interval = step.map(|nanoseconds| {
            let microseconds = nanoseconds.saturating_add(1000 - 1).div_euclid(1000);
            libc::timeval {
                tv_sec: (microseconds / 1_000_000) as libc::time_t,
                tv_usec: (microseconds % 1_000_000) as libc::suseconds_t,
            }
        });
        let mut syscall = || {
            let [read, write, except] = &mut sets;
            // SAFETY: the three sets and the optional timeval are writable for the call.
            release::check(unsafe {
                libc::select(
                    highest + 1,
                    read,
                    write,
                    except,
                    interval
                        .as_mut()
                        .map_or(core::ptr::null_mut(), core::ptr::from_mut),
                )
            })
        };
        // A zero timeout cannot block: releasing the GIL around it would only let another
        // thread take it (ADR 0211), as `poll(0)` does not.
        let result = if step == Some(0) {
            syscall()
        } else {
            release::released(rt, syscall)
        };
        match result {
            Ok(count) => {
                // SAFETY: `fd` is within `0..FD_SETSIZE` and `sets[0]` is initialised.
                if let Some(fd) = wake_fd
                    && unsafe { libc::FD_ISSET(fd, &sets[0]) }
                {
                    check_signals(rt)?;
                    if let Some(signal) = signal.as_deref() {
                        signal.drain_if_idle();
                    }
                    if count > 1 {
                        break;
                    }
                } else if count == 0 && slice_fallback {
                    check_signals(rt)?;
                } else {
                    break;
                }
            }
            Err(libc::EINTR) => check_signals(rt)?,
            Err(code) => return Err(os_error(rt, code)),
        }
        if let Some(deadline) = deadline {
            if let Some(left) = remaining(deadline) {
                wait = Some(left);
            } else {
                for set in &mut sets {
                    // SAFETY: set is a writable fd_set.
                    unsafe { libc::FD_ZERO(set) };
                }
                break;
            }
        }
    }
    let read = ready(rt, &sets[0], &lists[0])?;
    let write = ready(rt, &sets[1], &lists[1])?;
    let except = ready(rt, &sets[2], &lists[2])?;
    tuple::from_slice(rt, &[read, write, except])
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method(
        "select",
        NativeFn::Positional {
            min: 3,
            max: 4,
            f: select,
        },
    ),
    MethodDef::method("poll", NativeFn::NoArgs(poll::new_poll)),
];
