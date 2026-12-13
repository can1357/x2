//! `internal:spawn`: the natives behind `Bun.spawn`, `Bun.spawnSync`, `Bun.Terminal` and the
//! IPC channel (`lib/ts/internal/bun/spawn.ts`), plus the descriptor primitives the runtime's
//! descriptor-based readers (stdin, fd streams, terminals, file sinks) share, and the natives
//! behind `Bun.gc`, `Bun.sleepSync` and `Bun.unsafe`.
//!
//! Children are libuv processes and pipes (ADR 0202; see [`process`] and [`sync`]), so the
//! same code serves macOS, Linux and Windows. The descriptor primitives below stay
//! descriptor-based: the descriptor reactor (`reactor`) polls them with `uv_poll_t`, and the
//! pseudo-terminal natives (`openpty` and friends) are Unix-only (a Windows terminal has no
//! pseudo-terminal to open here, so they report `-errno`).
//!
//! Failures come back as negative errnos for the TS layer to turn into Bun's errors; only
//! argument mistakes raise.

use core::ffi::c_int;
use std::ffi::CString;
use std::io;
#[cfg(unix)]
use std::os::fd::RawFd;
use std::sync::{LazyLock, Mutex};

use abi::Value;
use objects::list::{self, List};
use objects::string::Str;
use objects::{Exc, Gc, MethodDef, NativeSig, PyResult, Raised, Rt, SigArg, SigEffects, SigRet};

use super::reactor::{self, READABLE, WRITABLE};
use super::{JS_ERROR_TYPE, arg, buffers, int_value, is_callable, rust_text, throw, type_error, vm_of};
use crate::VmThread;
use crate::registry::StateKey;

pub(super) mod process;
pub(super) mod sync;

pub(in crate::js_runtime) use self::process::{Processes, dispatch};

static SPAWN_MODULE: StateKey = StateKey::new("js.internal_spawn");

/// A JS `Error` for a kernel failure outside the errno protocol (making a pipe, reading a
/// descriptor).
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

pub(super) fn string_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<CString> {
    let Some(text) = Gc::<Str>::downcast(value) else {
        return Err(type_error(rt, format_args!("internal:spawn: {what} must be a string")));
    };
    CString::new(rust_text(text)).map_err(|_| type_error(rt, format_args!("internal:spawn: {what} contains a NUL")))
}

pub(super) fn list_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<Gc<List>> {
    Gc::<List>::downcast(value).ok_or_else(|| type_error(rt, format_args!("internal:spawn: {what} must be an array")))
}

pub(super) fn strings_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<Vec<CString>> {
    let items = list_arg(rt, value, what)?;
    let mut out = Vec::with_capacity(list::len(items));
    for index in 0..list::len(items) {
        let item = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
        out.push(string_arg(rt, item, what)?);
    }
    Ok(out)
}

pub(super) fn bytes_arg(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    buffers::with_source(rt, value, |_, bytes| Ok(bytes.to_vec()))
}

/// How a child ended: its exit code, or the signal that ended it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ExitStatus {
    /// The exit code, `None` when a signal ended it.
    pub code: Option<i32>,
    /// The terminating signal (0 for a normal exit).
    pub signal: i32,
}

/// The JS form of an exit: `[code | null, signal, errno, ...16 rusage numbers]`. libuv reports
/// neither a reaping error nor resource usage, so those are 0.
pub(super) fn exit_value(rt: &mut Rt, status: ExitStatus) -> PyResult<Value> {
    let mut items = [int_value(0); 19];
    items[0] = status.code.map_or(Value::NONE, |code| int_value(i64::from(code)));
    items[1] = int_value(i64::from(status.signal));
    list::from_slice(rt, &items)
}

fn pair(rt: &mut Rt, a: i64, b: i64) -> PyResult<Value> {
    list::from_slice(rt, &[int_value(a), int_value(b)])
}

/// The errno flag of a failure to enter the cgroup (`spawn` returns `-(errno | CGROUP_FAILURE)`;
/// cgroups are Linux's).
#[cfg(target_os = "linux")]
pub(super) const CGROUP_FAILURE: c_int = 0x1_0000;

// The typed-entry trampoline is portable and lives in `native_entry`; these natives use it
// through here, as `node:net`'s do.
pub(super) use super::native_entry::{V1, V2, V3, positional, value_entry, value_sig};
// The natives-table builder and the argument coercions are portable and live in `native_entry`.
pub(super) use super::native_entry::{int_arg, natives_module as module};

const V4: &[SigArg] = &[SigArg::Value; 4];
const V9: &[SigArg] = &[SigArg::Value; 9];
const V12: &[SigArg] = &[SigArg::Value; 12];

// ---------------------------------------------------------------------------------------
// Descriptors.
// ---------------------------------------------------------------------------------------

/// A close-on-exec pipe: 0 or -1.
#[cfg(unix)]
pub(super) fn open_pipe(fds: &mut [c_int; 2]) -> c_int {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: a live two-int array.
        unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }
    }
    #[cfg(not(target_os = "linux"))]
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

/// `pipe()`: `[readEnd, writeEnd]` (close-on-exec), or `-errno`.
#[cfg(unix)]
fn pipe(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let mut fds = [0; 2];
    if open_pipe(&mut fds) != 0 {
        return Ok(failure());
    }
    pair(rt, i64::from(fds[0]), i64::from(fds[1]))
}

#[cfg(not(unix))]
fn pipe(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(unsupported())
}

value_entry!(pipe_entry, pipe,);
static PIPE_SIG: NativeSig = value_sig(pipe_entry as *const (), &[]);

/// `socketpair()`: two connected close-on-exec stream sockets, or `-errno`.
#[cfg(unix)]
fn socketpair(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let mut fds = [0; 2];
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let kind = libc::SOCK_STREAM;
    // SAFETY: a live two-int array.
    if unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()) } < 0 {
        return Ok(failure());
    }
    #[cfg(not(target_os = "linux"))]
    for fd in fds {
        // SAFETY: flags on fresh descriptors.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            #[cfg(target_os = "macos")]
            {
                let one: c_int = 1;
                libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, (&raw const one).cast(), 4);
            }
        }
    }
    pair(rt, i64::from(fds[0]), i64::from(fds[1]))
}

#[cfg(not(unix))]
fn socketpair(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(unsupported())
}

value_entry!(socketpair_entry, socketpair,);
static SOCKETPAIR_SIG: NativeSig = value_sig(socketpair_entry as *const (), &[]);

/// `-1`: an operation this platform does not provide.
#[cfg(not(unix))]
fn unsupported() -> Value {
    int_value(-1)
}

/// Closes `fd`: 0 or `-errno`.
#[cfg(unix)]
pub(super) extern "C" fn close_entry(fd: i32) -> i32 {
    // SAFETY: the caller owns `fd`.
    if unsafe { libc::close(fd) } < 0 { -errno() } else { 0 }
}

#[cfg(not(unix))]
pub(super) extern "C" fn close_entry(fd: i32) -> i32 {
    let _ = fd;
    -1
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
#[cfg(unix)]
pub(super) extern "C" fn shutdown_entry(fd: i32) -> i32 {
    // SAFETY: plain syscall on a caller-owned socket.
    if unsafe { libc::shutdown(fd, libc::SHUT_WR) } < 0 { -errno() } else { 0 }
}

#[cfg(not(unix))]
pub(super) extern "C" fn shutdown_entry(fd: i32) -> i32 {
    let _ = fd;
    -1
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

#[cfg(unix)]
extern "C" fn dup_entry(fd: i32) -> i32 {
    // SAFETY: duplicates a caller-owned descriptor, close-on-exec.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 { -errno() } else { copy }
}

#[cfg(not(unix))]
extern "C" fn dup_entry(fd: i32) -> i32 {
    let _ = fd;
    -1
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
#[cfg(unix)]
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

#[cfg(not(unix))]
pub(super) extern "C" fn nonblocking_entry(fd: i32, on: bool) -> i32 {
    let _ = (fd, on);
    -1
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
#[cfg(unix)]
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = string_arg(rt, arg(args, 0), "path")?;
    let flags = int_arg(rt, arg(args, 1), "flags")?;
    let mode = int_arg(rt, arg(args, 2), "mode")?;
    // SAFETY: a live C string.
    let fd = unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC, mode as libc::c_uint) };
    Ok(if fd < 0 { failure() } else { int_value(i64::from(fd)) })
}

#[cfg(not(unix))]
fn open(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(unsupported())
}

value_entry!(open_entry, open, a, b, c);
static OPEN_SIG: NativeSig = value_sig(open_entry as *const (), V3);

/// `read(fd, max)`: a `Uint8Array` of the bytes read, `null` at end of file, or `-errno`
/// (`-EAGAIN` when nothing is ready).
#[cfg(unix)]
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

#[cfg(not(unix))]
fn read(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::NONE)
}

value_entry!(read_entry, read, a, b);
static READ_SIG: NativeSig = value_sig(read_entry as *const (), V2);

/// `write(fd, bytes, offset)`: the bytes written from `offset` on, or `-errno`.
#[cfg(unix)]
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

#[cfg(not(unix))]
fn write(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(int_value(-1))
}

value_entry!(write_entry, write, a, b, c);
static WRITE_SIG: NativeSig = value_sig(write_entry as *const (), V3);

#[cfg(unix)]
extern "C" fn isatty_entry(fd: i32) -> bool {
    // SAFETY: plain query.
    unsafe { libc::isatty(fd) == 1 }
}

#[cfg(not(unix))]
extern "C" fn isatty_entry(fd: i32) -> bool {
    let _ = fd;
    false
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
// The descriptor reactor (`reactor`): readiness of a descriptor the runtime already owns.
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
    let fd = int_arg(rt, arg(args, 0), "fd")? as reactor::Descriptor;
    let events = int_arg(rt, arg(args, 1), "events")?;
    let callback = callback_arg(rt, arg(args, 2))?;
    let token = reactor::watch_fd(vm_of(rt), fd, events & (READABLE | WRITABLE), callback)?;
    Ok(int_value(token as i64))
}

value_entry!(watch_entry, watch, a, b, c);
static WATCH_SIG: NativeSig = value_sig(watch_entry as *const (), V3);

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
// Terminals (Unix pseudo-terminals; openpty and the termios family).
// ---------------------------------------------------------------------------------------

/// `openpty(cols, rows)`: `[master, slave]`, both close-on-exec, with Bun's cooked defaults
/// on the slave; or `-errno`.
#[cfg(unix)]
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
            #[cfg(not(target_os = "emscripten"))]
            let iutf8 = libc::IUTF8;
            #[cfg(target_os = "emscripten")]
            let iutf8 = 0;
            t.c_iflag = libc::ICRNL | libc::IXON | libc::IXANY | libc::IMAXBEL | libc::BRKINT | iutf8;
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

#[cfg(not(unix))]
fn openpty(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(unsupported())
}

value_entry!(openpty_entry, openpty, a, b);
static OPENPTY_SIG: NativeSig = value_sig(openpty_entry as *const (), V2);

#[cfg(unix)]
extern "C" fn resize_entry(fd: i32, cols: i32, rows: i32) -> i32 {
    let size = libc::winsize { ws_row: rows as u16, ws_col: cols as u16, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: a live winsize record.
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &raw const size) } < 0 { -errno() } else { 0 }
}

#[cfg(not(unix))]
extern "C" fn resize_entry(fd: i32, cols: i32, rows: i32) -> i32 {
    let _ = (fd, cols, rows);
    -1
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
#[cfg(unix)]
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

#[cfg(not(unix))]
fn termios(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(unsupported())
}

value_entry!(termios_entry, termios, a);
static TERMIOS_SIG: NativeSig = value_sig(termios_entry as *const (), V1);

#[cfg(unix)]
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

#[cfg(not(unix))]
extern "C" fn set_termios_entry(fd: i32, which: i32, value: f64) -> i32 {
    let _ = (fd, which, value);
    -1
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
#[cfg(unix)]
static ORIGINAL_MODES: LazyLock<Mutex<std::collections::HashMap<RawFd, libc::termios>>> = LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

#[cfg(unix)]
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

#[cfg(not(unix))]
extern "C" fn tty_mode_entry(fd: i32, raw: bool) -> i32 {
    let _ = (fd, raw);
    -1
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
#[cfg(unix)]
extern "C" fn forget_tty_entry(fd: i32) {
    ORIGINAL_MODES.lock().expect("terminal modes").remove(&fd);
}

#[cfg(not(unix))]
extern "C" fn forget_tty_entry(fd: i32) {
    let _ = fd;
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

// ---------------------------------------------------------------------------------------
// Async processes and their pipes (`process`), and spawnSync (`sync`).
// ---------------------------------------------------------------------------------------

value_entry!(spawn_entry, process::spawn, a, b, c, d, e, f, g, h, i);
static SPAWN_SIG: NativeSig = value_sig(spawn_entry as *const (), V9);

value_entry!(kill_entry, process::kill, a, b);
static KILL_SIG: NativeSig = value_sig(kill_entry as *const (), V2);

value_entry!(watch_exit_entry, process::watch_exit, a, b);
static WATCH_EXIT_SIG: NativeSig = value_sig(watch_exit_entry as *const (), V2);

value_entry!(process_ref_entry, process::process_ref, a, b);
static PROCESS_REF_SIG: NativeSig = value_sig(process_ref_entry as *const (), V2);

value_entry!(pipe_read_entry, process::pipe_read, a, b);
static PIPE_READ_SIG: NativeSig = value_sig(pipe_read_entry as *const (), V2);

value_entry!(pipe_read_stop_entry, process::pipe_read_stop, a);
static PIPE_READ_STOP_SIG: NativeSig = value_sig(pipe_read_stop_entry as *const (), V1);

value_entry!(pipe_write_entry, process::pipe_write, a, b, c);
static PIPE_WRITE_SIG: NativeSig = value_sig(pipe_write_entry as *const (), V3);

value_entry!(pipe_write_async_entry, process::pipe_write_async, a, b, c, d);
static PIPE_WRITE_ASYNC_SIG: NativeSig = value_sig(pipe_write_async_entry as *const (), V4);

value_entry!(pipe_ref_entry, process::pipe_ref, a, b);
static PIPE_REF_SIG: NativeSig = value_sig(pipe_ref_entry as *const (), V2);

value_entry!(pipe_close_entry, process::pipe_close, a);
static PIPE_CLOSE_SIG: NativeSig = value_sig(pipe_close_entry as *const (), V1);

value_entry!(pipe_fd_entry, process::pipe_fd, a);
static PIPE_FD_SIG: NativeSig = value_sig(pipe_fd_entry as *const (), V1);

value_entry!(pipe_open_entry, process::pipe_open, a, b);
static PIPE_OPEN_SIG: NativeSig = value_sig(pipe_open_entry as *const (), V2);

value_entry!(run_sync_entry, sync::run_sync, a, b, c, d, e, f, g, h, i, j, k, l);
static RUN_SYNC_SIG: NativeSig = value_sig(run_sync_entry as *const (), V12);

static SPAWN_FUNCTIONS: &[MethodDef] = &[
    positional("spawn", 9, process::spawn).with_sig(&SPAWN_SIG),
    positional("kill", 2, process::kill).with_sig(&KILL_SIG),
    positional("watchExit", 2, process::watch_exit).with_sig(&WATCH_EXIT_SIG),
    positional("processRef", 2, process::process_ref).with_sig(&PROCESS_REF_SIG),
    positional("pipeRead", 2, process::pipe_read).with_sig(&PIPE_READ_SIG),
    positional("pipeReadStop", 1, process::pipe_read_stop).with_sig(&PIPE_READ_STOP_SIG),
    positional("pipeWrite", 3, process::pipe_write).with_sig(&PIPE_WRITE_SIG),
    positional("pipeWriteAsync", 4, process::pipe_write_async).with_sig(&PIPE_WRITE_ASYNC_SIG),
    positional("pipeRef", 2, process::pipe_ref).with_sig(&PIPE_REF_SIG),
    positional("pipeClose", 1, process::pipe_close).with_sig(&PIPE_CLOSE_SIG),
    positional("pipeFd", 1, process::pipe_fd).with_sig(&PIPE_FD_SIG),
    positional("pipeOpen", 2, process::pipe_open).with_sig(&PIPE_OPEN_SIG),
    positional("runSync", 12, sync::run_sync).with_sig(&RUN_SYNC_SIG),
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
    positional("setEvents", 2, set_events).with_sig(&SET_EVENTS_SIG),
    positional("setRef", 2, set_ref).with_sig(&SET_REF_SIG),
    positional("unwatch", 1, unwatch).with_sig(&UNWATCH_SIG),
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
