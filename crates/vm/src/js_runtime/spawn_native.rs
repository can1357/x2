//! `internal:spawn`: the natives behind `Bun.spawn`, `Bun.spawnSync`, `Bun.Terminal` and the
//! IPC channel (`lib/ts/internal/bun/spawn.ts`), and `internal:runtime`: the natives behind
//! `Bun.gc`, `Bun.sleepSync` and `Bun.unsafe`.
//!
//! Processes start with `posix_spawn` (all signals default and unblocked; on macOS every
//! descriptor not mapped closes, `POSIX_SPAWN_CLOEXEC_DEFAULT`), or with `fork`/`execve`
//! when the child must take a controlling terminal or change its user or group, which
//! `posix_spawn` cannot do. The child's descriptor `i` is `fds[i]` duplicated there (sources
//! that are themselves targets are first moved above the table), `-1` leaves descriptors 0-2
//! inherited and higher ones closed. Failures come back as negative errnos for the TS layer
//! to turn into Bun's errors; only argument mistakes raise.
//!
//! Every native has a [`NativeSig`]: the typed entry calls the boxed body, so the two agree by
//! construction. Effects are conservative: each one changes kernel state, so none is pure.

use core::ffi::{c_char, c_int};
use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Exc, Gc, MethodDef, NativeFn, NativeSig, PyResult, Raised, Rt, SigArg, SigEffects, SigRet};

use super::reactor::{self, ERROR, EXITED, HANGUP, Poller, READABLE, WRITABLE};
use super::{JS_ERROR_TYPE, add_natives, arg, buffers, int_value, is_callable, rust_text, throw, type_error, vm_of};
use crate::VmThread;
use crate::registry::StateKey;

static SPAWN_MODULE: StateKey = StateKey::new("js.internal_spawn");
static RUNTIME_MODULE: StateKey = StateKey::new("js.internal_runtime");

/// A JS `Error` for a kernel failure outside the errno protocol (creating a kqueue).
pub(super) fn os_error(rt: &mut Rt, error: io::Error, syscall: &str) -> Raised {
    throw(rt, &JS_ERROR_TYPE, Exc::OSError, format_args!("{syscall}: {error}"))
}

pub(super) fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

/// `-errno` of the last failure as a JS number.
pub(super) fn failure() -> Value {
    int_value(-i64::from(errno()))
}

/// An integral JS number in `i32`'s range.
pub(super) fn int_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<i32> {
    let number = if value.is_int() {
        Some(value.as_int())
    } else if value.is_float() && value.as_f64().fract() == 0.0 && value.as_f64().abs() < 9.0e15 {
        Some(value.as_f64() as i64)
    } else {
        None
    };
    number
        .and_then(|number| i32::try_from(number).ok())
        .ok_or_else(|| type_error(rt, format_args!("internal:spawn: {what} must be an int32")))
}

pub(super) fn string_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<CString> {
    let Some(text) = Gc::<Str>::downcast(value) else {
        return Err(type_error(rt, format_args!("internal:spawn: {what} must be a string")));
    };
    CString::new(rust_text(text)).map_err(|_| type_error(rt, format_args!("internal:spawn: {what} contains a NUL")))
}

fn list_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<Gc<List>> {
    Gc::<List>::downcast(value).ok_or_else(|| type_error(rt, format_args!("internal:spawn: {what} must be an array")))
}

fn strings_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<Vec<CString>> {
    let items = list_arg(rt, value, what)?;
    let mut out = Vec::with_capacity(list::len(items));
    for index in 0..list::len(items) {
        let item = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
        out.push(string_arg(rt, item, what)?);
    }
    Ok(out)
}

fn bytes_arg(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    buffers::with_source(rt, value, |_, bytes| Ok(bytes.to_vec()))
}

fn pair(rt: &mut Rt, a: i64, b: i64) -> PyResult<Value> {
    list::from_slice(rt, &[int_value(a), int_value(b)])
}

/// Defines a typed entry over boxed `Value` arguments that runs the boxed body.
macro_rules! value_entry {
    ($entry:ident, $body:path, $($a:ident),*) => {
        extern "C" fn $entry(th: *mut abi::Thread, $($a: Value),*) -> Value {
            // SAFETY: compiled code calls typed entries with the running thread.
            let rt = unsafe { Rt::from_thread(th) };
            $body(rt, Value::NONE, &[$($a),*]).unwrap_or(Value::ERR)
        }
    };
}
pub(super) use value_entry;

/// A sig over `Value` arguments returning a `Value` that may raise.
pub(super) const fn value_sig(entry: *const (), args: &'static [SigArg]) -> NativeSig {
    NativeSig {
        entry,
        thread: true,
        args,
        ret: SigRet::Value,
        effects: SigEffects::WRITES.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
    }
}

pub(super) const V1: &[SigArg] = &[SigArg::Value];
pub(super) const V2: &[SigArg] = &[SigArg::Value, SigArg::Value];
pub(super) const V3: &[SigArg] = &[SigArg::Value, SigArg::Value, SigArg::Value];
const V8: &[SigArg] = &[SigArg::Value; 8];
const V10: &[SigArg] = &[SigArg::Value; 10];

pub(super) const fn positional(name: &'static str, count: u16, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: count, max: count, f })
}

// ---------------------------------------------------------------------------------------
// Spawning.
// ---------------------------------------------------------------------------------------

/// Everything a child needs, prepared before it starts (the fork path allocates nothing).
struct Plan {
    path: CString,
    argv: Vec<CString>,
    envp: Vec<CString>,
    cwd: Option<CString>,
    fds: Vec<RawFd>,
    detached: bool,
    uid: Option<libc::uid_t>,
    gid: Option<libc::gid_t>,
    pty: RawFd,
    /// A cgroup directory the child moves itself into before exec (Linux), or -1.
    cgroup: RawFd,
}

/// Marks the errno of a failure to enter the cgroup (`spawn` returns `-(errno | CGROUP_FAILURE)`).
const CGROUP_FAILURE: c_int = 0x1_0000;

fn pointers(strings: &[CString]) -> Vec<*const c_char> {
    strings.iter().map(|s| s.as_ptr()).chain(core::iter::once(core::ptr::null())).collect()
}

unsafe extern "C" {
    fn posix_spawn_file_actions_addchdir_np(actions: *mut libc::posix_spawn_file_actions_t, path: *const c_char) -> c_int;
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(actions: *mut libc::posix_spawn_file_actions_t, fd: c_int) -> c_int;
}

#[cfg(target_os = "macos")]
const SPAWN_SETSID: c_int = 0x0400;
#[cfg(target_os = "macos")]
const SPAWN_CLOEXEC_DEFAULT: c_int = 0x4000;
#[cfg(target_os = "linux")]
const SPAWN_SETSID: c_int = 0x80;

/// Moves sources that are also targets above the descriptor table: `(sources, temporaries)`.
fn stage_sources(fds: &[RawFd]) -> Result<(Vec<RawFd>, Vec<RawFd>), i32> {
    let floor = c_int::try_from(fds.len()).unwrap_or(c_int::MAX).max(3);
    let mut sources = Vec::with_capacity(fds.len());
    let mut temporaries = Vec::new();
    for &fd in fds {
        if fd >= 0 && fd < floor {
            // SAFETY: duplicates a descriptor the caller owns, close-on-exec.
            let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, floor) };
            if copy < 0 {
                let error = errno();
                close_all(&temporaries);
                return Err(error);
            }
            temporaries.push(copy);
            sources.push(copy);
        } else {
            sources.push(fd);
        }
    }
    Ok((sources, temporaries))
}

fn close_all(fds: &[RawFd]) {
    for &fd in fds {
        // SAFETY: closes descriptors this module created.
        unsafe { libc::close(fd) };
    }
}

/// Starts the child: its pid, or the errno of the failure.
fn start(plan: &Plan) -> Result<libc::pid_t, i32> {
    let (sources, temporaries) = stage_sources(&plan.fds)?;
    let argv = pointers(&plan.argv);
    let envp = pointers(&plan.envp);
    let result = if plan.pty >= 0 || plan.cgroup >= 0 || plan.uid.is_some() || plan.gid.is_some() {
        fork_exec(plan, &sources, &argv, &envp)
    } else {
        posix_spawn(plan, &sources, &argv, &envp)
    };
    close_all(&temporaries);
    result
}

fn posix_spawn(plan: &Plan, sources: &[RawFd], argv: &[*const c_char], envp: &[*const c_char]) -> Result<libc::pid_t, i32> {
    // SAFETY: the attribute and action objects are initialized before use and destroyed
    // after; every pointer handed to posix_spawn lives in `plan`, `argv` or `envp`.
    unsafe {
        let mut attr: libc::posix_spawnattr_t = core::mem::zeroed();
        let mut actions: libc::posix_spawn_file_actions_t = core::mem::zeroed();
        libc::posix_spawnattr_init(&raw mut attr);
        libc::posix_spawn_file_actions_init(&raw mut actions);
        let mut defaults: libc::sigset_t = core::mem::zeroed();
        libc::sigfillset(&raw mut defaults);
        libc::sigdelset(&raw mut defaults, libc::SIGKILL);
        libc::sigdelset(&raw mut defaults, libc::SIGSTOP);
        let mut mask: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&raw mut mask);
        libc::posix_spawnattr_setsigdefault(&raw mut attr, &raw const defaults);
        libc::posix_spawnattr_setsigmask(&raw mut attr, &raw const mask);
        let mut flags = libc::POSIX_SPAWN_SETSIGDEF | libc::POSIX_SPAWN_SETSIGMASK;
        #[cfg(target_os = "macos")]
        {
            flags |= SPAWN_CLOEXEC_DEFAULT;
        }
        if plan.detached {
            flags |= SPAWN_SETSID;
        }
        let mut status = libc::posix_spawnattr_setflags(&raw mut attr, flags as _);
        for (target, &source) in sources.iter().enumerate() {
            if status != 0 {
                break;
            }
            let target = target as c_int;
            if source >= 0 {
                status = libc::posix_spawn_file_actions_adddup2(&raw mut actions, source, target);
            } else if target < 3 {
                #[cfg(target_os = "macos")]
                {
                    status = posix_spawn_file_actions_addinherit_np(&raw mut actions, target);
                }
            }
        }
        if status == 0
            && let Some(cwd) = &plan.cwd
        {
            status = posix_spawn_file_actions_addchdir_np(&raw mut actions, cwd.as_ptr());
        }
        let mut pid: libc::pid_t = 0;
        if status == 0 {
            status = libc::posix_spawn(
                &raw mut pid,
                plan.path.as_ptr(),
                &raw const actions,
                &raw const attr,
                argv.as_ptr().cast::<*mut c_char>(),
                envp.as_ptr().cast::<*mut c_char>(),
            );
        }
        libc::posix_spawn_file_actions_destroy(&raw mut actions);
        libc::posix_spawnattr_destroy(&raw mut attr);
        if status == 0 { Ok(pid) } else { Err(status) }
    }
}

/// The fork path: a controlling terminal, or another user or group.
fn fork_exec(plan: &Plan, sources: &[RawFd], argv: &[*const c_char], envp: &[*const c_char]) -> Result<libc::pid_t, i32> {
    let mut report = [0 as c_int; 2];
    if open_pipe(&mut report) != 0 {
        return Err(errno());
    }
    let cwd = plan.cwd.as_ref().map_or(core::ptr::null(), |cwd| cwd.as_ptr());
    // SAFETY: the child calls only async-signal-safe functions on memory prepared before the
    // fork, then execs or exits.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // SAFETY: as above.
        unsafe { child(plan, sources, argv, envp, cwd, report[1]) }
    }
    let fork_error = errno();
    // SAFETY: the parent closes its copy of the report pipe's write end.
    unsafe { libc::close(report[1]) };
    if pid < 0 {
        // SAFETY: closes the read end.
        unsafe { libc::close(report[0]) };
        return Err(fork_error);
    }
    let mut code: c_int = 0;
    let got = loop {
        // SAFETY: reads at most 4 bytes into a live int.
        let got = unsafe { libc::read(report[0], (&raw mut code).cast(), 4) };
        if got < 0 && errno() == libc::EINTR {
            continue;
        }
        break got;
    };
    // SAFETY: closes the read end.
    unsafe { libc::close(report[0]) };
    if got == 4 {
        reactor::reap(pid, true);
        return Err(code);
    }
    Ok(pid)
}

/// The child side of [`fork_exec`]; never returns.
unsafe fn child(
    plan: &Plan,
    sources: &[RawFd],
    argv: &[*const c_char],
    envp: &[*const c_char],
    cwd: *const c_char,
    report: c_int,
) -> ! {
    /// Reports `errno` (with `flag`) through the pipe and exits.
    fn fail_with(report: c_int, flag: c_int) -> ! {
        let code: c_int = errno() | flag;
        // SAFETY: async-signal-safe write and exit.
        unsafe {
            libc::write(report, (&raw const code).cast(), 4);
            libc::_exit(127)
        }
    }
    fn fail(report: c_int) -> ! {
        fail_with(report, 0)
    }
    // SAFETY: async-signal-safe calls in the forked child.
    unsafe {
        let mut mask: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&raw mut mask);
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const mask, core::ptr::null_mut());
        for signal in 1..32 {
            if signal != libc::SIGKILL && signal != libc::SIGSTOP {
                libc::signal(signal, libc::SIG_DFL);
            }
        }
        if plan.cgroup >= 0 {
            let procs = libc::openat(plan.cgroup, c"cgroup.procs".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if procs < 0 || libc::write(procs, b"0".as_ptr().cast(), 1) != 1 {
                fail_with(report, CGROUP_FAILURE);
            }
            libc::close(procs);
        }
        if (plan.detached || plan.pty >= 0) && libc::setsid() < 0 {
            fail(report);
        }
        if plan.pty >= 0 && libc::ioctl(plan.pty, libc::TIOCSCTTY as _, 0) < 0 {
            fail(report);
        }
        if let Some(gid) = plan.gid
            && libc::setgid(gid) < 0
        {
            fail(report);
        }
        if let Some(uid) = plan.uid
            && libc::setuid(uid) < 0
        {
            fail(report);
        }
        for (target, &source) in sources.iter().enumerate() {
            if source >= 0 && libc::dup2(source, target as c_int) < 0 {
                fail(report);
            }
        }
        if !cwd.is_null() && libc::chdir(cwd) < 0 {
            fail(report);
        }
        libc::execve(plan.path.as_ptr(), argv.as_ptr().cast(), envp.as_ptr().cast());
        fail(report)
    }
}

/// A close-on-exec pipe: 0 or -1.
fn open_pipe(fds: &mut [c_int; 2]) -> c_int {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: a live two-int array.
        unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: a live two-int array; the flags go on fresh descriptors.
        unsafe {
            if libc::pipe(fds.as_mut_ptr()) < 0 {
                return -1;
            }
            libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        }
        0
    }
}

/// `spawn(path, argv, envp, cwd, fds, detached, uid, gid, ptySlave, cgroup)`: the child's
/// pid, or `-errno` (`-(errno | 0x10000)` when entering the cgroup failed). `cwd`, `uid` and
/// `gid` are `null`/`undefined` when not given; `ptySlave` and `cgroup` (a directory
/// descriptor) are -1 when not.
fn spawn(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = string_arg(rt, arg(args, 0), "path")?;
    let argv = strings_arg(rt, arg(args, 1), "argv")?;
    let envp = strings_arg(rt, arg(args, 2), "envp")?;
    let cwd = match arg(args, 3) {
        value if value.is_none() || value.is_undefined() => None,
        value => Some(string_arg(rt, value, "cwd")?),
    };
    let items = list_arg(rt, arg(args, 4), "fds")?;
    let mut fds = Vec::with_capacity(list::len(items));
    for index in 0..list::len(items) {
        fds.push(int_arg(rt, list::item_at(items, index).unwrap_or(Value::UNDEFINED), "fds")?);
    }
    let detached = arg(args, 5) == Value::TRUE;
    let id = |rt: &mut Rt, value: Value, what| -> PyResult<Option<u32>> {
        if value.is_none() || value.is_undefined() { Ok(None) } else { Ok(Some(int_arg(rt, value, what)? as u32)) }
    };
    let uid = id(rt, arg(args, 6), "uid")?;
    let gid = id(rt, arg(args, 7), "gid")?;
    let pty = int_arg(rt, arg(args, 8), "ptySlave")?;
    let cgroup = int_arg(rt, arg(args, 9), "cgroup")?;
    let plan = Plan { path, argv, envp, cwd, fds, detached, uid, gid, pty, cgroup };
    Ok(match start(&plan) {
        Ok(pid) => int_value(i64::from(pid)),
        Err(code) => int_value(-i64::from(code)),
    })
}

value_entry!(spawn_entry, spawn, a, b, c, d, e, f, g, h, i, j);
static SPAWN_SIG: NativeSig = value_sig(spawn_entry as *const (), V10);

/// `kill(pid, signal)`: 0 or `-errno`.
extern "C" fn kill_entry(pid: i32, signal: i32) -> i32 {
    // SAFETY: plain syscall.
    if unsafe { libc::kill(pid, signal) } < 0 { -errno() } else { 0 }
}

fn kill(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pid = int_arg(rt, arg(args, 0), "pid")?;
    let signal = int_arg(rt, arg(args, 1), "signal")?;
    Ok(int_value(i64::from(kill_entry(pid, signal))))
}

static KILL_SIG: NativeSig = NativeSig {
    entry: kill_entry as *const (),
    thread: false,
    args: &[SigArg::I32, SigArg::I32],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

// ---------------------------------------------------------------------------------------
// Descriptors.
// ---------------------------------------------------------------------------------------

/// `pipe()`: `[readEnd, writeEnd]` (close-on-exec), or `-errno`.
fn pipe(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let mut fds = [0; 2];
    if open_pipe(&mut fds) != 0 {
        return Ok(failure());
    }
    pair(rt, i64::from(fds[0]), i64::from(fds[1]))
}

value_entry!(pipe_entry, pipe,);
static PIPE_SIG: NativeSig = value_sig(pipe_entry as *const (), &[]);

/// `socketpair()`: two connected close-on-exec stream sockets, or `-errno`.
fn socketpair(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let mut fds = [0; 2];
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(target_os = "macos")]
    let kind = libc::SOCK_STREAM;
    // SAFETY: a live two-int array.
    if unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()) } < 0 {
        return Ok(failure());
    }
    #[cfg(target_os = "macos")]
    for fd in fds {
        // SAFETY: flags on fresh descriptors.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let one: c_int = 1;
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, (&raw const one).cast(), 4);
        }
    }
    pair(rt, i64::from(fds[0]), i64::from(fds[1]))
}

value_entry!(socketpair_entry, socketpair,);
static SOCKETPAIR_SIG: NativeSig = value_sig(socketpair_entry as *const (), &[]);

/// Closes `fd`: 0 or `-errno`.
pub(super) extern "C" fn close_entry(fd: i32) -> i32 {
    // SAFETY: the caller owns `fd`.
    if unsafe { libc::close(fd) } < 0 { -errno() } else { 0 }
}

/// `close(fd)`: 0 or `-errno`.
fn close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    Ok(int_value(i64::from(close_entry(fd))))
}

static CLOSE_SIG: NativeSig = NativeSig {
    entry: close_entry as *const (),
    thread: false,
    args: &[SigArg::I32],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

/// Ends the sending side of the socket `fd`: 0 or `-errno`.
pub(super) extern "C" fn shutdown_entry(fd: i32) -> i32 {
    // SAFETY: plain syscall on a caller-owned socket.
    if unsafe { libc::shutdown(fd, libc::SHUT_WR) } < 0 { -errno() } else { 0 }
}

/// `shutdownWrite(fd)`: ends the sending side of a socket; 0 or `-errno`.
fn shutdown_write(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    Ok(int_value(i64::from(shutdown_entry(fd))))
}

static SHUTDOWN_SIG: NativeSig = NativeSig {
    entry: shutdown_entry as *const (),
    thread: false,
    args: &[SigArg::I32],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

extern "C" fn dup_entry(fd: i32) -> i32 {
    // SAFETY: duplicates a caller-owned descriptor, close-on-exec.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 { -errno() } else { copy }
}

/// `dup(fd)`: a close-on-exec duplicate, or `-errno`.
fn dup(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    Ok(int_value(i64::from(dup_entry(fd))))
}

static DUP_SIG: NativeSig = NativeSig {
    entry: dup_entry as *const (),
    thread: false,
    args: &[SigArg::I32],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

/// Makes `fd` non-blocking (`on`) or blocking: 0 or `-errno`.
pub(super) extern "C" fn nonblocking_entry(fd: i32, on: bool) -> i32 {
    // SAFETY: flag changes on a caller-owned descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return -errno();
        }
        let flags = if on { flags | libc::O_NONBLOCK } else { flags & !libc::O_NONBLOCK };
        if libc::fcntl(fd, libc::F_SETFL, flags) < 0 { -errno() } else { 0 }
    }
}

/// `setNonblocking(fd, on)`: 0 or `-errno`.
fn set_nonblocking(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    Ok(int_value(i64::from(nonblocking_entry(fd, arg(args, 1) == Value::TRUE))))
}

static NONBLOCKING_SIG: NativeSig = NativeSig {
    entry: nonblocking_entry as *const (),
    thread: false,
    args: &[SigArg::I32, SigArg::Bool],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

/// `open(path, flags, mode)`: a close-on-exec descriptor, or `-errno`.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = string_arg(rt, arg(args, 0), "path")?;
    let flags = int_arg(rt, arg(args, 1), "flags")?;
    let mode = int_arg(rt, arg(args, 2), "mode")?;
    // SAFETY: a live C string.
    let fd = unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC, mode as libc::c_uint) };
    Ok(if fd < 0 { failure() } else { int_value(i64::from(fd)) })
}

value_entry!(open_entry, open, a, b, c);
static OPEN_SIG: NativeSig = value_sig(open_entry as *const (), V3);

/// `read(fd, max)`: a `Uint8Array` of the bytes read, `null` at end of file, or `-errno`
/// (`-EAGAIN` when nothing is ready).
fn read(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    let max = usize::try_from(int_arg(rt, arg(args, 1), "max")?).unwrap_or(0).max(1);
    let mut buffer = vec![0u8; max];
    let got = loop {
        // SAFETY: reads into a live buffer of `max` bytes.
        let got = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), max) };
        if got < 0 && errno() == libc::EINTR {
            continue;
        }
        break got;
    };
    if got < 0 {
        // A terminal master reports a closed slave as EIO: that is its end of file.
        return Ok(if errno() == libc::EIO { Value::NONE } else { failure() });
    }
    if got == 0 {
        return Ok(Value::NONE);
    }
    buffer.truncate(got as usize);
    buffers::uint8_from_vec(rt, buffer)
}

value_entry!(read_entry, read, a, b);
static READ_SIG: NativeSig = value_sig(read_entry as *const (), V2);

/// `write(fd, bytes, offset)`: the bytes written from `offset` on, or `-errno`.
fn write(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    let offset = usize::try_from(int_arg(rt, arg(args, 2), "offset")?).unwrap_or(0);
    let written = buffers::with_source(rt, arg(args, 1), |_, bytes| {
        let rest = bytes.get(offset..).unwrap_or(&[]);
        if rest.is_empty() {
            return Ok(0);
        }
        loop {
            // SAFETY: writes from a live, pinned span.
            let done = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
            if done < 0 && errno() == libc::EINTR {
                continue;
            }
            return Ok(if done < 0 { -i64::from(errno()) } else { done as i64 });
        }
    })?;
    Ok(int_value(written))
}

value_entry!(write_entry, write, a, b, c);
static WRITE_SIG: NativeSig = value_sig(write_entry as *const (), V3);

extern "C" fn isatty_entry(fd: i32) -> bool {
    // SAFETY: plain query.
    unsafe { libc::isatty(fd) == 1 }
}

/// `isatty(fd)`.
fn isatty(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    Ok(Value::from_bool(isatty_entry(fd)))
}

static ISATTY_SIG: NativeSig = NativeSig {
    entry: isatty_entry as *const (),
    thread: false,
    args: &[SigArg::I32],
    ret: SigRet::Bool,
    effects: SigEffects::READS,
};

// ---------------------------------------------------------------------------------------
// The reactor (`reactor.rs`).
// ---------------------------------------------------------------------------------------

fn callback_arg(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if is_callable(rt, value) { Ok(value) } else { Err(type_error(rt, "internal:spawn: callback must be a function")) }
}

fn token_arg(rt: &mut Rt, value: Value) -> PyResult<u64> {
    u64::try_from(int_arg(rt, value, "token")?).map_err(|_| type_error(rt, "internal:spawn: bad token"))
}

/// `watch(fd, events, callback)`: a token; `callback(bits)` runs as a macrotask while `fd`
/// is ready for `events` (`1` readable, `2` writable; reports add `4` hang-up, `8` error).
fn watch(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    let events = int_arg(rt, arg(args, 1), "events")?;
    let callback = callback_arg(rt, arg(args, 2))?;
    let token = reactor::watch_fd(vm_of(rt), fd, events & (READABLE | WRITABLE), callback)?;
    Ok(int_value(token as i64))
}

value_entry!(watch_entry, watch, a, b, c);
static WATCH_SIG: NativeSig = value_sig(watch_entry as *const (), V3);

/// `watchExit(pid, callback)`: a token; `callback(status)` runs once the child exited and
/// was reaped, with `[code | null, signal, errno, ...rusage]`.
fn watch_exit(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pid = int_arg(rt, arg(args, 0), "pid")?;
    let callback = callback_arg(rt, arg(args, 1))?;
    let token = reactor::watch_exit(vm_of(rt), pid, callback)?;
    Ok(int_value(token as i64))
}

value_entry!(watch_exit_entry, watch_exit, a, b);
static WATCH_EXIT_SIG: NativeSig = value_sig(watch_exit_entry as *const (), V2);

/// `setEvents(token, events)`.
fn set_events(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let token = token_arg(rt, arg(args, 0))?;
    let events = int_arg(rt, arg(args, 1), "events")?;
    reactor::set_events(vm_of(rt), token, events & (READABLE | WRITABLE))?;
    Ok(Value::UNDEFINED)
}

value_entry!(set_events_entry, set_events, a, b);
static SET_EVENTS_SIG: NativeSig = value_sig(set_events_entry as *const (), V2);

/// `setRef(token, referenced)`.
fn set_ref(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let token = token_arg(rt, arg(args, 0))?;
    reactor::set_ref(vm_of(rt), token, arg(args, 1) == Value::TRUE)?;
    Ok(Value::UNDEFINED)
}

value_entry!(set_ref_entry, set_ref, a, b);
static SET_REF_SIG: NativeSig = value_sig(set_ref_entry as *const (), V2);

/// `unwatch(token)`.
fn unwatch(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let token = token_arg(rt, arg(args, 0))?;
    reactor::unwatch(vm_of(rt), token)?;
    Ok(Value::UNDEFINED)
}

value_entry!(unwatch_entry, unwatch, a);
static UNWATCH_SIG: NativeSig = value_sig(unwatch_entry as *const (), V1);

// ---------------------------------------------------------------------------------------
// spawnSync.
// ---------------------------------------------------------------------------------------

const T_EXIT: u64 = 1;
const T_STDIN: u64 = 2;
const T_STDOUT: u64 = 3;
const T_STDERR: u64 = 4;

/// The state of a synchronous run, all Rust data so the wait runs without the GIL.
struct SyncRun {
    pid: libc::pid_t,
    poller: Poller,
    stdin: Option<(RawFd, Vec<u8>, usize)>,
    outputs: [Option<RawFd>; 2],
    collected: [Vec<u8>; 2],
    deadline: Option<Instant>,
    max_buffer: Option<usize>,
    kill_signal: c_int,
    status: Option<reactor::ExitStatus>,
    timed_out: bool,
    /// 1 when stdout, 2 when stderr went past `max_buffer`.
    over: u8,
}

/// What one wait step ended with.
enum Step {
    Done,
    Interrupted,
    Failed(io::Error),
}

impl SyncRun {
    fn finished(&self) -> bool {
        self.status.is_some() && self.stdin.is_none() && self.outputs.iter().all(Option::is_none)
    }

    fn close_stdin(&mut self) {
        if let Some((fd, _, _)) = self.stdin.take() {
            let _ = self.poller.set_interest(fd, T_STDIN, WRITABLE, 0);
            close_all(&[fd]);
        }
    }

    fn close_output(&mut self, index: usize) {
        if let Some(fd) = self.outputs[index].take() {
            let _ = self.poller.set_interest(fd, T_STDOUT + index as u64, READABLE, 0);
            close_all(&[fd]);
        }
    }

    fn kill(&mut self) {
        if self.status.is_none() {
            kill_entry(self.pid, self.kill_signal);
        }
    }

    fn drain(&mut self, index: usize) {
        let Some(fd) = self.outputs[index] else { return };
        let mut chunk = [0u8; 65536];
        loop {
            // SAFETY: reads into a live stack buffer.
            let got = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if got < 0 {
                match errno() {
                    libc::EINTR => continue,
                    libc::EAGAIN => return,
                    _ => break,
                }
            }
            if got == 0 {
                break;
            }
            self.collected[index].extend_from_slice(&chunk[..got as usize]);
            if let Some(max) = self.max_buffer
                && self.collected[index].len() > max
                && self.over == 0
            {
                self.over = index as u8 + 1;
                self.kill();
                return;
            }
        }
        self.close_output(index);
    }

    fn feed(&mut self) {
        let Some((fd, bytes, offset)) = self.stdin.as_mut() else { return };
        while *offset < bytes.len() {
            let rest = &bytes[*offset..];
            // SAFETY: writes from a live buffer.
            let done = unsafe { libc::write(*fd, rest.as_ptr().cast(), rest.len()) };
            if done < 0 {
                match errno() {
                    libc::EINTR => continue,
                    libc::EAGAIN => return,
                    _ => break,
                }
            }
            *offset += done as usize;
        }
        self.close_stdin();
    }

    /// Waits and handles events until the run finished or a signal arrived.
    fn step(&mut self) -> Step {
        while !self.finished() {
            if self.status.is_some() && (self.timed_out || self.over != 0) {
                // A killed run stops waiting for end of file: a grandchild may hold the pipes.
                self.drain(0);
                self.drain(1);
                self.close_output(0);
                self.close_output(1);
                self.close_stdin();
                break;
            }
            let timeout = match self.deadline {
                Some(deadline) if !self.timed_out => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    i32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
                }
                _ => -1,
            };
            let events = match self.poller.wait(timeout) {
                Ok(events) => events,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => return Step::Interrupted,
                Err(error) => return Step::Failed(error),
            };
            if !self.timed_out && self.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                self.timed_out = true;
                self.kill();
            }
            for (token, bits) in events {
                match token {
                    T_EXIT if bits & EXITED != 0 => match reactor::reap(self.pid, false) {
                        Some(status) => self.status = Some(status),
                        None => {
                            if let Ok(reactor::ExitWatch::AlreadyExited) = self.poller.rearm_exit(self.pid, T_EXIT) {
                                self.status = reactor::reap(self.pid, true);
                            }
                        }
                    },
                    T_STDIN if bits & (WRITABLE | HANGUP | ERROR) != 0 => self.feed(),
                    T_STDOUT | T_STDERR if bits & (READABLE | HANGUP | ERROR) != 0 => {
                        self.drain((token - T_STDOUT) as usize);
                    }
                    _ => {}
                }
            }
        }
        Step::Done
    }
}

/// `runSync(pid, stdinFd, stdinBytes, stdoutFd, stderrFd, timeoutMs, maxBuffer,
/// killSignal)`: waits for the child without running any JS, writing `stdinBytes` to
/// `stdinFd` and collecting `stdoutFd`/`stderrFd` (each -1 when not piped; every given
/// descriptor is closed). A `timeoutMs` or `maxBuffer` of -1 is none; past either the child
/// gets `killSignal` and its pipes are read only until it is gone. Returns `[status,
/// stdout, stderr, timedOut, maxBufferStream]`: the exit status as `watchExit` reports it,
/// the collected bytes (`undefined` for an unpiped stream), and 0, 1 (stdout) or 2 (stderr).
fn run_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pid = int_arg(rt, arg(args, 0), "pid")?;
    let stdin_fd = int_arg(rt, arg(args, 1), "stdinFd")?;
    let stdin_bytes = match arg(args, 2) {
        value if value.is_none() || value.is_undefined() => Vec::new(),
        value => bytes_arg(rt, value)?,
    };
    let stdout_fd = int_arg(rt, arg(args, 3), "stdoutFd")?;
    let stderr_fd = int_arg(rt, arg(args, 4), "stderrFd")?;
    let timeout = int_arg(rt, arg(args, 5), "timeoutMs")?;
    let max_buffer = match arg(args, 6) {
        value if value.is_int() => usize::try_from(value.as_int()).ok(),
        value if value.is_float() && value.as_f64() >= 0.0 => Some(value.as_f64() as usize),
        _ => None,
    };
    let kill_signal = int_arg(rt, arg(args, 7), "killSignal")?;
    let vm = vm_of(rt);
    let piped = stdin_fd >= 0 || stdout_fd >= 0 || stderr_fd >= 0;
    let status = if !piped && timeout < 0 {
        // Nothing to pump: block in wait4 with the GIL released.
        vm.allow_threads(move || reactor::reap(pid, true))
    } else {
        let mut run = SyncRun {
            pid,
            poller: Poller::new().map_err(|error| os_error(&mut vm.rt, error, "kqueue"))?,
            stdin: None,
            outputs: [None, None],
            collected: [Vec::new(), Vec::new()],
            deadline: (timeout >= 0).then(|| Instant::now() + Duration::from_millis(timeout as u64)),
            max_buffer,
            kill_signal,
            status: None,
            timed_out: false,
            over: 0,
        };
        let setup = (|| -> io::Result<()> {
            match run.poller.add_exit(pid, T_EXIT)? {
                reactor::ExitWatch::Registered => {}
                reactor::ExitWatch::AlreadyExited => run.status = reactor::reap(pid, true),
            }
            if stdin_fd >= 0 {
                if stdin_bytes.is_empty() {
                    close_all(&[stdin_fd]);
                } else {
                    nonblocking_entry(stdin_fd, true);
                    run.poller.set_interest(stdin_fd, T_STDIN, 0, WRITABLE)?;
                    run.stdin = Some((stdin_fd, stdin_bytes, 0));
                }
            }
            for (index, fd) in [stdout_fd, stderr_fd].into_iter().enumerate() {
                if fd >= 0 {
                    nonblocking_entry(fd, true);
                    run.poller.set_interest(fd, T_STDOUT + index as u64, 0, READABLE)?;
                    run.outputs[index] = Some(fd);
                }
            }
            Ok(())
        })();
        if let Err(error) = setup {
            kill_entry(pid, libc::SIGKILL);
            reactor::reap(pid, true);
            run.close_stdin();
            run.close_output(0);
            run.close_output(1);
            return Err(os_error(&mut vm.rt, error, "spawnSync"));
        }
        loop {
            let (back, step) = vm.allow_threads(move || {
                let step = run.step();
                (run, step)
            });
            run = back;
            match step {
                Step::Done => break,
                Step::Interrupted => {
                    if let Err(raised) = vm.service_poll() {
                        kill_entry(pid, libc::SIGKILL);
                        reactor::reap(pid, true);
                        run.close_stdin();
                        run.close_output(0);
                        run.close_output(1);
                        return Err(raised);
                    }
                }
                Step::Failed(error) => {
                    kill_entry(pid, libc::SIGKILL);
                    reactor::reap(pid, true);
                    run.close_stdin();
                    run.close_output(0);
                    run.close_output(1);
                    return Err(os_error(&mut vm.rt, error, "spawnSync"));
                }
            }
        }
        let status = run.status.take();
        let [out, err] = core::mem::take(&mut run.collected);
        let rt = &mut vm.rt;
        let stdout = if stdout_fd >= 0 { buffers::uint8_from_vec(rt, out)? } else { Value::UNDEFINED };
        let stdout_root = stdout;
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, stdout_root);
            let stderr = if stderr_fd >= 0 { buffers::uint8_from_vec(rt, err)? } else { Value::UNDEFINED };
            let status = reactor::exit_value(rt, &status.unwrap_or_default())?;
            list::from_slice(rt, &[status, stdout_root, stderr, Value::from_bool(run.timed_out), int_value(i64::from(run.over))])
        });
    };
    let status = reactor::exit_value(&mut vm.rt, &status.unwrap_or_default())?;
    list::from_slice(&mut vm.rt, &[status, Value::UNDEFINED, Value::UNDEFINED, Value::FALSE, int_value(0)])
}

value_entry!(run_sync_entry, run_sync, a, b, c, d, e, f, g, h);
static RUN_SYNC_SIG: NativeSig = value_sig(run_sync_entry as *const (), V8);

// ---------------------------------------------------------------------------------------
// Terminals.
// ---------------------------------------------------------------------------------------

/// `openpty(cols, rows)`: `[master, slave]`, both close-on-exec, with Bun's cooked defaults
/// on the slave; or `-errno`.
fn openpty(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let cols = int_arg(rt, arg(args, 0), "cols")?;
    let rows = int_arg(rt, arg(args, 1), "rows")?;
    let mut master: c_int = -1;
    let mut slave: c_int = -1;
    let size = libc::winsize { ws_row: rows as u16, ws_col: cols as u16, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: live out-pointers; name and termios are optional.
    let done = unsafe { libc::openpty(&raw mut master, &raw mut slave, core::ptr::null_mut(), core::ptr::null_mut(), (&raw const size).cast_mut()) };
    if done != 0 {
        return Ok(failure());
    }
    // SAFETY: configures the fresh descriptors.
    unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
        let mut t: libc::termios = core::mem::zeroed();
        if libc::tcgetattr(slave, &raw mut t) == 0 {
            t.c_iflag = libc::ICRNL | libc::IXON | libc::IXANY | libc::IMAXBEL | libc::BRKINT | libc::IUTF8;
            t.c_oflag = libc::OPOST | libc::ONLCR;
            t.c_cflag = libc::CREAD | libc::CS8 | libc::HUPCL;
            t.c_lflag = libc::ICANON
                | libc::ISIG
                | libc::IEXTEN
                | libc::ECHO
                | libc::ECHOE
                | libc::ECHOK
                | libc::ECHOKE
                | libc::ECHOCTL;
            t.c_cc[libc::VEOF] = 4;
            t.c_cc[libc::VEOL] = 0;
            t.c_cc[libc::VERASE] = 0x7f;
            t.c_cc[libc::VWERASE] = 23;
            t.c_cc[libc::VKILL] = 21;
            t.c_cc[libc::VREPRINT] = 18;
            t.c_cc[libc::VINTR] = 3;
            t.c_cc[libc::VQUIT] = 0x1c;
            t.c_cc[libc::VSUSP] = 26;
            t.c_cc[libc::VSTART] = 17;
            t.c_cc[libc::VSTOP] = 19;
            t.c_cc[libc::VLNEXT] = 22;
            t.c_cc[libc::VDISCARD] = 15;
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            libc::cfsetispeed(&raw mut t, libc::B38400);
            libc::cfsetospeed(&raw mut t, libc::B38400);
            libc::tcsetattr(slave, libc::TCSANOW, &raw const t);
        }
    }
    pair(rt, i64::from(master), i64::from(slave))
}

value_entry!(openpty_entry, openpty, a, b);
static OPENPTY_SIG: NativeSig = value_sig(openpty_entry as *const (), V2);

extern "C" fn resize_entry(fd: i32, cols: i32, rows: i32) -> i32 {
    let size = libc::winsize { ws_row: rows as u16, ws_col: cols as u16, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: a live winsize record.
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &raw const size) } < 0 { -errno() } else { 0 }
}

/// `resize(fd, cols, rows)`: 0 or `-errno`.
fn resize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    let cols = int_arg(rt, arg(args, 1), "cols")?;
    let rows = int_arg(rt, arg(args, 2), "rows")?;
    Ok(int_value(i64::from(resize_entry(fd, cols, rows))))
}

static RESIZE_SIG: NativeSig = NativeSig {
    entry: resize_entry as *const (),
    thread: false,
    args: &[SigArg::I32, SigArg::I32, SigArg::I32],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

/// `termios(fd)`: `[iflag, oflag, cflag, lflag]`, or `-errno`.
fn termios(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    // SAFETY: an all-zero termios is valid; tcgetattr fills it.
    let mut t: libc::termios = unsafe { core::mem::zeroed() };
    // SAFETY: a live termios record.
    if unsafe { libc::tcgetattr(fd, &raw mut t) } < 0 {
        return Ok(failure());
    }
    let flags = [t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag].map(|flag| int_value(flag as i64));
    list::from_slice(rt, &flags)
}

value_entry!(termios_entry, termios, a);
static TERMIOS_SIG: NativeSig = value_sig(termios_entry as *const (), V1);

extern "C" fn set_termios_entry(fd: i32, which: i32, value: f64) -> i32 {
    // SAFETY: an all-zero termios is valid; tcgetattr fills it.
    let mut t: libc::termios = unsafe { core::mem::zeroed() };
    // SAFETY: a live termios record.
    if unsafe { libc::tcgetattr(fd, &raw mut t) } < 0 {
        return -errno();
    }
    let value = value as u64 as libc::tcflag_t;
    match which {
        0 => t.c_iflag = value,
        1 => t.c_oflag = value,
        2 => t.c_cflag = value,
        3 => t.c_lflag = value,
        _ => return -libc::EINVAL,
    }
    // SAFETY: a live termios record.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const t) } < 0 { -errno() } else { 0 }
}

/// `setTermios(fd, which, value)`: sets one flag word (0 input, 1 output, 2 control,
/// 3 local); 0 or `-errno`.
fn set_termios(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    let which = int_arg(rt, arg(args, 1), "which")?;
    let value = arg(args, 2);
    let value = if value.is_int() { value.as_int() as f64 } else if value.is_float() { value.as_f64() } else { 0.0 };
    Ok(int_value(i64::from(set_termios_entry(fd, which, value))))
}

static SET_TERMIOS_SIG: NativeSig = NativeSig {
    entry: set_termios_entry as *const (),
    thread: false,
    args: &[SigArg::I32, SigArg::I32, SigArg::F64],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

/// The modes descriptors had before their first raw switch (libuv's `orig_termios`).
static ORIGINAL_MODES: LazyLock<Mutex<HashMap<RawFd, libc::termios>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

extern "C" fn tty_mode_entry(fd: i32, raw: bool) -> i32 {
    let mut originals = ORIGINAL_MODES.lock().expect("terminal modes");
    // SAFETY: an all-zero termios is valid; tcgetattr fills it.
    let mut current: libc::termios = unsafe { core::mem::zeroed() };
    // SAFETY: a live termios record.
    if unsafe { libc::tcgetattr(fd, &raw mut current) } < 0 {
        return -errno();
    }
    let original = *originals.entry(fd).or_insert(current);
    let mut t = original;
    if raw {
        t.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
        t.c_oflag |= libc::ONLCR;
        t.c_cflag |= libc::CS8;
        t.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
        t.c_cc[libc::VMIN] = 1;
        t.c_cc[libc::VTIME] = 0;
    }
    // SAFETY: a live termios record.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const t) } < 0 { -errno() } else { 0 }
}

/// `setTtyMode(fd, raw)`: libuv's raw mode, or back to the mode before the first switch;
/// 0 or `-errno`.
fn set_tty_mode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    Ok(int_value(i64::from(tty_mode_entry(fd, arg(args, 1) == Value::TRUE))))
}

static TTY_MODE_SIG: NativeSig = NativeSig {
    entry: tty_mode_entry as *const (),
    thread: false,
    args: &[SigArg::I32, SigArg::Bool],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

/// Forgets the saved mode of a closed terminal descriptor.
extern "C" fn forget_tty_entry(fd: i32) {
    ORIGINAL_MODES.lock().expect("terminal modes").remove(&fd);
}

fn forget_tty(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    forget_tty_entry(fd);
    Ok(Value::UNDEFINED)
}

static FORGET_TTY_SIG: NativeSig = NativeSig {
    entry: forget_tty_entry as *const (),
    thread: false,
    args: &[SigArg::I32],
    ret: SigRet::Void,
    effects: SigEffects::WRITES,
};

static SPAWN_FUNCTIONS: &[MethodDef] = &[
    positional("spawn", 10, spawn).with_sig(&SPAWN_SIG),
    positional("kill", 2, kill).with_sig(&KILL_SIG),
    positional("pipe", 0, pipe).with_sig(&PIPE_SIG),
    positional("socketpair", 0, socketpair).with_sig(&SOCKETPAIR_SIG),
    positional("close", 1, close).with_sig(&CLOSE_SIG),
    positional("shutdownWrite", 1, shutdown_write).with_sig(&SHUTDOWN_SIG),
    positional("dup", 1, dup).with_sig(&DUP_SIG),
    positional("setNonblocking", 2, set_nonblocking).with_sig(&NONBLOCKING_SIG),
    positional("open", 3, open).with_sig(&OPEN_SIG),
    positional("read", 2, read).with_sig(&READ_SIG),
    positional("write", 3, write).with_sig(&WRITE_SIG),
    positional("isatty", 1, isatty).with_sig(&ISATTY_SIG),
    positional("watch", 3, watch).with_sig(&WATCH_SIG),
    positional("watchExit", 2, watch_exit).with_sig(&WATCH_EXIT_SIG),
    positional("setEvents", 2, set_events).with_sig(&SET_EVENTS_SIG),
    positional("setRef", 2, set_ref).with_sig(&SET_REF_SIG),
    positional("unwatch", 1, unwatch).with_sig(&UNWATCH_SIG),
    positional("runSync", 8, run_sync).with_sig(&RUN_SYNC_SIG),
    positional("openpty", 2, openpty).with_sig(&OPENPTY_SIG),
    positional("resize", 3, resize).with_sig(&RESIZE_SIG),
    positional("termios", 1, termios).with_sig(&TERMIOS_SIG),
    positional("setTermios", 3, set_termios).with_sig(&SET_TERMIOS_SIG),
    positional("setTtyMode", 2, set_tty_mode).with_sig(&TTY_MODE_SIG),
    positional("forgetTty", 1, forget_tty).with_sig(&FORGET_TTY_SIG),
];

/// The `internal:spawn` module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(super) fn spawn_module(vm: &mut VmThread) -> PyResult<Value> {
    module(vm, &SPAWN_MODULE, SPAWN_FUNCTIONS)
}

pub(super) fn module(vm: &mut VmThread, key: &'static StateKey, functions: &'static [MethodDef]) -> PyResult<Value> {
    let cached = vm.state(key);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let module = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(module).expect("fresh dict");
    add_natives(&mut vm.rt, storage, functions)?;
    vm.set_state(key, module);
    Ok(module)
}

// ---------------------------------------------------------------------------------------
// `internal:runtime`.
// ---------------------------------------------------------------------------------------

/// The bytes the heap's live objects occupy: used small-object slots, large objects and the
/// external memory they own (JSC's `heap.size()`).
pub(super) fn heap_size(rt: &Rt) -> usize {
    let usage = rt.heap().usage();
    usage.class_used_bytes.iter().sum::<usize>() + usage.large_bytes + rt.heap().stats().external_bytes
}

/// Runs Python's `gc.collect()` (`full`) or `gc.collect(0)` and returns [`heap_size`].
///
/// # Errors
/// What the collection's callbacks raise.
pub(super) fn collect_garbage(vm: &mut VmThread, full: bool) -> PyResult<usize> {
    let module = super::name(&mut vm.rt, "gc")?;
    let gc = crate::import::import_module(vm, module)?;
    let collect = super::name(&mut vm.rt, "collect")?;
    let collect = objects::attribute::getattr(&mut vm.rt, gc, collect)?;
    let generation = int_value(if full { 2 } else { 0 });
    objects::call::call(&mut vm.rt, collect, &[generation], Value::NONE)?;
    Ok(heap_size(&vm.rt))
}

/// `gc(force)`: a full collection when `force`, else a young one; the heap size after it.
// No sig: the collection runs finalizers and weak-reference callbacks (guest code).
fn gc(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let size = collect_garbage(vm_of(rt), arg(args, 0) == Value::TRUE)?;
    Ok(int_value(size as i64))
}

extern "C" fn heap_size_entry(th: *mut abi::Thread) -> f64 {
    // SAFETY: compiled code calls typed entries with the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    heap_size(rt) as f64
}

/// `heapSize()`: [`heap_size`].
fn heap_size_native(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(super::number_value(heap_size(rt) as f64))
}

static HEAP_SIZE_SIG: NativeSig = NativeSig {
    entry: heap_size_entry as *const (),
    thread: true,
    args: &[],
    ret: SigRet::F64,
    effects: SigEffects::READS,
};

/// `sleepSync(ms)`: blocks the thread for `ms` (a number the caller validated) with the
/// GIL released.
fn sleep_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let ms = int_arg(rt, arg(args, 0), "ms")?;
    let ms = u64::try_from(ms).unwrap_or(0);
    vm_of(rt).allow_threads(move || std::thread::sleep(Duration::from_millis(ms)));
    Ok(Value::UNDEFINED)
}

value_entry!(sleep_sync_entry, sleep_sync, a);
static SLEEP_SYNC_SIG: NativeSig = value_sig(sleep_sync_entry as *const (), V1);

/// The process's memory footprint in bytes: macOS's `phys_footprint`, Linux's resident set.
extern "C" fn memory_footprint_entry() -> f64 {
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct VmInfo {
            words: [u64; 40],
        }
        unsafe extern "C" {
            fn task_info(task: u32, flavor: i32, info: *mut VmInfo, count: *mut u32) -> i32;
            static mach_task_self_: u32;
        }
        const TASK_VM_INFO: i32 = 22;
        // `phys_footprint` is the 19th 64-bit field of `task_vm_info_data_t`.
        const PHYS_FOOTPRINT: usize = 18;
        let mut info = VmInfo { words: [0; 40] };
        let mut count = (core::mem::size_of::<VmInfo>() / 4) as u32;
        // SAFETY: a live, large enough record and its size in natural words.
        let done = unsafe { task_info(mach_task_self_, TASK_VM_INFO, &raw mut info, &raw mut count) };
        if done != 0 { 0.0 } else { info.words[PHYS_FOOTPRINT] as f64 }
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(text) = std::fs::read_to_string("/proc/self/statm") else { return 0.0 };
        let resident: f64 = text.split_whitespace().nth(1).and_then(|n| n.parse().ok()).unwrap_or(0.0);
        // SAFETY: plain query.
        resident * unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as f64
    }
}

/// `memoryFootprint()`: the footprint, `undefined` when the platform cannot tell.
fn memory_footprint(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let bytes = memory_footprint_entry();
    Ok(if bytes == 0.0 { Value::UNDEFINED } else { super::number_value(bytes) })
}

value_entry!(memory_footprint_value_entry, memory_footprint,);
static MEMORY_FOOTPRINT_SIG: NativeSig = NativeSig {
    entry: memory_footprint_value_entry as *const (),
    thread: true,
    args: &[],
    ret: SigRet::Value,
    effects: SigEffects::READS,
};

/// `heapReport()`: the heap's usage and counters as text (`Bun.unsafe.mimallocDump`).
fn heap_report(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let usage = rt.heap().usage();
    let stats = rt.heap().stats();
    let mut text = String::from("heap stats:\n");
    let used: usize = usage.class_used_bytes.iter().sum();
    let arenas: usize = usage.class_arenas.iter().sum();
    text.push_str(&format!("  small objects: {used} bytes in {arenas} arenas\n"));
    text.push_str(&format!("  large objects: {} ({} bytes, {} cached)\n", usage.large_objects, usage.large_bytes, usage.large_cached_bytes));
    text.push_str(&format!("  side tables: {} bytes, collector: {} bytes\n", usage.side_bytes, usage.collector_bytes));
    text.push_str(&format!("  external: {} bytes\n", stats.external_bytes));
    text.push_str(&format!("  allocated: {} objects, {} bytes\n", stats.objects_allocated, stats.bytes_allocated));
    text.push_str(&format!(
        "  collections: {} ({} minor, {} major), {} objects freed\n",
        stats.collections, stats.minor_collections, stats.major_collections, stats.objects_collected
    ));
    super::new_str(rt, &text)
}

value_entry!(heap_report_entry, heap_report,);
static HEAP_REPORT_SIG: NativeSig = NativeSig {
    entry: heap_report_entry as *const (),
    thread: true,
    args: &[],
    ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

/// `gcAggressionLevel(level)`: `level` is a number or `undefined`; the previous level.
fn gc_aggression_level(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let level = arg(args, 0);
    let level = if level.is_int() {
        i32::try_from(level.as_int()).ok()
    } else if level.is_float() && level.as_f64().is_finite() {
        Some(level.as_f64() as i32)
    } else {
        None
    };
    let previous = super::host::gc_aggression(vm_of(rt), level)?;
    Ok(int_value(i64::from(previous)))
}

value_entry!(gc_aggression_entry, gc_aggression_level, a);
static GC_AGGRESSION_SIG: NativeSig = value_sig(gc_aggression_entry as *const (), V1);

/// `setJitDeferral(scale)`: multiplies the hot thresholds counters are armed with from now
/// on (JSC's startup JIT deferral scale; the caller validated `scale >= 1`).
fn set_jit_deferral(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let scale = arg(args, 0);
    let scale = if scale.is_int() { scale.as_int() as f64 } else if scale.is_float() { scale.as_f64() } else { 1.0 };
    crate::hot::set_threshold_scale(vm_of(rt), scale);
    Ok(Value::UNDEFINED)
}

value_entry!(set_jit_deferral_entry, set_jit_deferral, a);
static SET_JIT_DEFERRAL_SIG: NativeSig = value_sig(set_jit_deferral_entry as *const (), V1);

static RUNTIME_FUNCTIONS: &[MethodDef] = &[
    super::color::METHOD,
    super::wyhash::METHOD,
    positional("gc", 1, gc),
    positional("heapSize", 0, heap_size_native).with_sig(&HEAP_SIZE_SIG),
    positional("sleepSync", 1, sleep_sync).with_sig(&SLEEP_SYNC_SIG),
    positional("memoryFootprint", 0, memory_footprint).with_sig(&MEMORY_FOOTPRINT_SIG),
    positional("heapReport", 0, heap_report).with_sig(&HEAP_REPORT_SIG),
    positional("gcAggressionLevel", 1, gc_aggression_level).with_sig(&GC_AGGRESSION_SIG),
    positional("setJitDeferral", 1, set_jit_deferral).with_sig(&SET_JIT_DEFERRAL_SIG),
];

/// The `internal:runtime` module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(super) fn runtime_module(vm: &mut VmThread) -> PyResult<Value> {
    module(vm, &RUNTIME_MODULE, RUNTIME_FUNCTIONS)
}
