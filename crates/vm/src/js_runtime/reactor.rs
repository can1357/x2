//! Descriptor readiness and child-process exit on the JS host (ADR 0185).
//!
//! A [`Poller`] is one kernel readiness queue: a kqueue on macOS, an epoll instance on Linux.
//! It reports descriptors that became readable or writable (level-triggered, so data a
//! callback leaves unread is reported again) and children that exited: kqueue's
//! `EVFILT_PROC`/`NOTE_EXIT`, Linux's pidfd. A child whose pidfd cannot be opened (an old
//! kernel, no descriptors left) is waited for by a helper thread that only calls `waitid`
//! with `WNOWAIT` and posts the exit back; the child is always reaped on the owner thread.
//!
//! The host owns one [`Reactor`]: its watches on the thread's libuv loop (ADR 0202) and the JS
//! callback of each. A descriptor watch is a `uv_poll_t` (level-triggered too, hang-ups always
//! reported); exit watches share one poller whose queue descriptor a `uv_poll_t` watches, as
//! libuv has no exit watch for a child it did not spawn. Poll callbacks only note reports
//! during the host's loop turn; [`dispatch`] runs them after it, each as a macrotask followed by
//! a microtask checkpoint, after the due timers and before the immediates (Node's poll phase).
//! The poll handles are unreferenced on the libuv loop: a watch is referenced unless
//! unreferenced, and referenced watches keep the host alive through its own count.
//!
//! `spawnSync` uses a private poller with no JS callbacks (`spawn_native::run_sync`), so no
//! timer, immediate or I/O callback of the program runs while it waits.

use core::cell::RefCell;
use core::ffi::c_int;
use core::mem::{self, MaybeUninit};
use core::ptr::NonNull;
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};

use abi::Value;
use libuv_sys2 as uv;
use objects::list;
use objects::{PyResult, Rt};

use super::event_loop::{Loop, free_record, uv_error};
use super::{host, int_value};
use crate::VmThread;

/// Event bits passed to an I/O callback.
pub(super) const READABLE: i32 = 1;
pub(super) const WRITABLE: i32 = 2;
/// The peer closed (end of file on a read end, a closed reader on a write end).
pub(super) const HANGUP: i32 = 4;
pub(super) const ERROR: i32 = 8;
/// The token's process exited (never combined with the bits above).
pub(super) const EXITED: i32 = 16;

/// The token of the wake-up event; watches count from 1.
const WAKE: u64 = 0;

/// How a child ended, with its resource usage (`wait4`).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ExitStatus {
    /// The exit code, or `None` when a signal ended it.
    pub code: Option<i32>,
    /// The terminating signal (0 for a normal exit).
    pub signal: i32,
    /// `wait4`'s errno when the child could not be reaped (`ECHILD`: someone else did).
    pub errno: i32,
    pub rusage: [i64; 16],
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

/// Reaps `pid` without blocking: `Ok(None)` while it runs.
pub(super) fn reap(pid: libc::pid_t, block: bool) -> Option<ExitStatus> {
    let mut status = 0;
    // SAFETY: an all-zero `rusage` is valid.
    let mut usage: libc::rusage = unsafe { core::mem::zeroed() };
    loop {
        // SAFETY: the out-pointers are live locals.
        let got = unsafe { libc::wait4(pid, &raw mut status, if block { 0 } else { libc::WNOHANG }, &raw mut usage) };
        if got == 0 {
            return None;
        }
        if got < 0 {
            let error = errno();
            if error == libc::EINTR {
                continue;
            }
            return Some(ExitStatus { code: None, signal: 0, errno: error, rusage: [0; 16] });
        }
        break;
    }
    let micros = |t: libc::timeval| i64::from(t.tv_sec) * 1_000_000 + i64::from(t.tv_usec);
    let rusage = [
        micros(usage.ru_utime),
        micros(usage.ru_stime),
        usage.ru_maxrss as i64,
        usage.ru_ixrss as i64,
        usage.ru_idrss as i64,
        usage.ru_isrss as i64,
        usage.ru_minflt as i64,
        usage.ru_majflt as i64,
        usage.ru_nswap as i64,
        usage.ru_inblock as i64,
        usage.ru_oublock as i64,
        usage.ru_msgsnd as i64,
        usage.ru_msgrcv as i64,
        usage.ru_nsignals as i64,
        usage.ru_nvcsw as i64,
        usage.ru_nivcsw as i64,
    ];
    let (code, signal) = if libc::WIFSIGNALED(status) {
        (None, libc::WTERMSIG(status))
    } else {
        (Some(libc::WEXITSTATUS(status)), 0)
    };
    Some(ExitStatus { code, signal, errno: 0, rusage })
}

/// The JS form of an exit: `[code | null, signal, errno, ...16 rusage numbers]`.
pub(super) fn exit_value(rt: &mut Rt, status: &ExitStatus) -> PyResult<Value> {
    let mut items = Vec::with_capacity(19);
    items.push(status.code.map_or(Value::NONE, |code| int_value(i64::from(code))));
    items.push(int_value(i64::from(status.signal)));
    items.push(int_value(i64::from(status.errno)));
    items.extend(status.rusage.iter().map(|&n| int_value(n)));
    list::from_slice(rt, &items)
}

/// What an exit registration became.
pub(super) enum ExitWatch {
    /// The kernel reports the exit.
    Registered,
    /// The child already exited: report it on the next turn.
    AlreadyExited,
}

const READY_BATCH: usize = 64;

#[cfg(target_os = "macos")]
type RawEvent = libc::kevent;
#[cfg(target_os = "linux")]
type RawEvent = libc::epoll_event;

/// Stack storage for one kernel wait, independent of the managed heap.
struct RawEvents {
    items: [MaybeUninit<RawEvent>; READY_BATCH],
    len: usize,
}

impl RawEvents {
    const fn new() -> Self {
        Self { items: [MaybeUninit::uninit(); READY_BATCH], len: 0 }
    }

    fn wait(&mut self, fd: RawFd, timeout_ms: i32) -> io::Result<()> {
        self.len = 0;
        let buf = self.items.as_mut_ptr().cast::<RawEvent>();
        #[cfg(target_os = "linux")]
        // SAFETY: the buffer holds READY_BATCH output records.
        let got = unsafe { libc::epoll_wait(fd, buf, READY_BATCH as i32, timeout_ms) };
        #[cfg(target_os = "macos")]
        let got = {
            let spec;
            let timeout = if timeout_ms < 0 {
                core::ptr::null()
            } else {
                spec = libc::timespec {
                    tv_sec: libc::time_t::from(timeout_ms / 1000),
                    tv_nsec: libc::c_long::from(timeout_ms % 1000) * 1_000_000,
                };
                &raw const spec
            };
            // SAFETY: the buffer holds READY_BATCH output records, with no input changes.
            unsafe { libc::kevent(fd, core::ptr::null(), 0, buf, READY_BATCH as i32, timeout) }
        };
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        self.len = got as usize;
        Ok(())
    }

    fn items(&self) -> &[RawEvent] {
        // SAFETY: the kernel initialized the first `len` records.
        unsafe { core::slice::from_raw_parts(self.items.as_ptr().cast(), self.len) }
    }
}

fn merge_event(out: &mut Vec<(u64, i32)>, token: u64, bits: i32) {
    if let Some(entry) = out.iter_mut().find(|(t, _)| *t == token) {
        entry.1 |= bits;
    } else {
        out.push((token, bits));
    }
}

/// One kernel readiness queue.
pub(super) struct Poller {
    queue: OwnedFd,
    #[cfg(target_os = "linux")]
    wake: Arc<OwnedFd>,
    /// Exits seen by helper threads (Linux without a pidfd), by token.
    #[cfg(target_os = "linux")]
    exited: Arc<Mutex<Vec<u64>>>,
    /// pidfds by token (Linux).
    #[cfg(target_os = "linux")]
    pidfds: HashMap<u64, OwnedFd>,
}

#[cfg(target_os = "macos")]
fn kevent_change(queue: RawFd, ident: usize, filter: i16, flags: u16, fflags: u32, token: u64) -> io::Result<()> {
    let change = libc::kevent {
        ident,
        filter,
        flags,
        fflags,
        data: 0,
        udata: token as usize as *mut libc::c_void,
    };
    // SAFETY: one live change record, no output.
    let done = unsafe { libc::kevent(queue, &raw const change, 1, core::ptr::null_mut(), 0, core::ptr::null()) };
    if done < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

impl Poller {
    pub(super) fn new() -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: plain syscall; a kqueue is never inherited by children.
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a fresh descriptor this poller owns.
            let queue = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: setting a flag on an owned descriptor.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            kevent_change(fd, WAKE as usize, libc::EVFILT_USER, libc::EV_ADD | libc::EV_CLEAR, 0, WAKE)?;
            Ok(Self { queue })
        }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: plain syscalls on fresh descriptors.
            let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a fresh descriptor this poller owns.
            let queue = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: as above.
            let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            if wake < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: as above.
            let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(wake) });
            let poller = Self { queue, wake, exited: Arc::new(Mutex::new(Vec::new())), pidfds: HashMap::new() };
            poller.epoll(libc::EPOLL_CTL_ADD, poller.wake.as_raw_fd(), libc::EPOLLIN as u32, WAKE)?;
            Ok(poller)
        }
    }

    /// The descriptor that becomes readable when events are pending.
    pub(super) fn fd(&self) -> RawFd {
        self.queue.as_raw_fd()
    }

    #[cfg(target_os = "linux")]
    fn epoll(&self, op: i32, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        let mut event = libc::epoll_event { events, u64: token };
        // SAFETY: a live event record.
        if unsafe { libc::epoll_ctl(self.queue.as_raw_fd(), op, fd, &raw mut event) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Changes the interest of `fd` from `old` to `new` event bits (`READABLE | WRITABLE`).
    pub(super) fn set_interest(&self, fd: RawFd, token: u64, old: i32, new: i32) -> io::Result<()> {
        let old = old & (READABLE | WRITABLE);
        let new = new & (READABLE | WRITABLE);
        if old == new {
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            for (bit, filter) in [(READABLE, libc::EVFILT_READ), (WRITABLE, libc::EVFILT_WRITE)] {
                let ident = fd as usize;
                if new & bit != 0 && old & bit == 0 {
                    kevent_change(self.fd(), ident, filter, libc::EV_ADD, 0, token)?;
                } else if new & bit == 0 && old & bit != 0 {
                    // A closed descriptor already left the queue.
                    let _ = kevent_change(self.fd(), ident, filter, libc::EV_DELETE, 0, token);
                }
            }
            Ok(())
        }
        #[cfg(target_os = "linux")]
        {
            let mask = |bits: i32| {
                (if bits & READABLE != 0 { libc::EPOLLIN as u32 } else { 0 })
                    | (if bits & WRITABLE != 0 { libc::EPOLLOUT as u32 } else { 0 })
            };
            match (old, new) {
                (0, bits) => self.epoll(libc::EPOLL_CTL_ADD, fd, mask(bits), token),
                (_, 0) => {
                    let _ = self.epoll(libc::EPOLL_CTL_DEL, fd, 0, token);
                    Ok(())
                }
                (_, bits) => self.epoll(libc::EPOLL_CTL_MOD, fd, mask(bits), token),
            }
        }
    }

    /// Watches for the exit of the child `pid`.
    pub(super) fn add_exit(&mut self, pid: libc::pid_t, token: u64) -> io::Result<ExitWatch> {
        #[cfg(target_os = "macos")]
        {
            match kevent_change(
                self.fd(),
                pid as usize,
                libc::EVFILT_PROC,
                libc::EV_ADD | libc::EV_ONESHOT,
                libc::NOTE_EXIT,
                token,
            ) {
                Ok(()) => Ok(ExitWatch::Registered),
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(ExitWatch::AlreadyExited),
                Err(error) => Err(error),
            }
        }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: plain syscall.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as RawFd;
            if fd >= 0 {
                // SAFETY: a fresh descriptor (close-on-exec by default).
                let pidfd = unsafe { OwnedFd::from_raw_fd(fd) };
                self.epoll(libc::EPOLL_CTL_ADD, fd, libc::EPOLLIN as u32, token)?;
                self.pidfds.insert(token, pidfd);
                return Ok(ExitWatch::Registered);
            }
            if errno() == libc::ESRCH {
                return Ok(ExitWatch::AlreadyExited);
            }
            let exited = Arc::clone(&self.exited);
            let wake = Arc::clone(&self.wake);
            std::thread::Builder::new()
                .name("x2-child-wait".into())
                .spawn(move || {
                    loop {
                        // SAFETY: an all-zero siginfo is valid; WNOWAIT leaves the child for the owner.
                        let mut info: libc::siginfo_t = unsafe { core::mem::zeroed() };
                        // SAFETY: a live out-record.
                        let done = unsafe {
                            libc::waitid(libc::P_PID, pid as libc::id_t, &raw mut info, libc::WEXITED | libc::WNOWAIT)
                        };
                        if done == 0 || errno() != libc::EINTR {
                            break;
                        }
                    }
                    exited.lock().expect("child exit list").push(token);
                    signal_wake(wake.as_raw_fd());
                })?;
            Ok(ExitWatch::Registered)
        }
    }

    /// Re-arms an exit watch whose event came before the child could be reaped.
    pub(super) fn rearm_exit(&mut self, pid: libc::pid_t, token: u64) -> io::Result<ExitWatch> {
        #[cfg(target_os = "macos")]
        return self.add_exit(pid, token);
        // A pidfd stays readable (level-triggered); a helper thread already posted.
        #[cfg(target_os = "linux")]
        {
            let _ = pid;
            if !self.pidfds.contains_key(&token) {
                self.exited.lock().expect("child exit list").push(token);
            }
            Ok(ExitWatch::Registered)
        }
    }

    /// Drops an exit watch.
    pub(super) fn remove_exit(&mut self, pid: libc::pid_t, token: u64) {
        #[cfg(target_os = "macos")]
        {
            let _ = kevent_change(self.fd(), pid as usize, libc::EVFILT_PROC, libc::EV_DELETE, 0, token);
        }
        #[cfg(target_os = "linux")]
        {
            let _ = pid;
            if let Some(pidfd) = self.pidfds.remove(&token) {
                let _ = self.epoll(libc::EPOLL_CTL_DEL, pidfd.as_raw_fd(), 0, token);
            }
            self.exited.lock().expect("child exit list").retain(|&t| t != token);
        }
    }

    /// The events pending now, or within `timeout_ms` (`-1`: no limit): `(token, bits)`
    /// merged per token in arrival order. `Err(Interrupted)` on a signal.
    pub(super) fn wait(&self, timeout_ms: i32) -> io::Result<Vec<(u64, i32)>> {
        let mut out = Vec::new();
        self.wait_into(timeout_ms, &mut out)?;
        Ok(out)
    }

    fn wait_into(&self, timeout_ms: i32, out: &mut Vec<(u64, i32)>) -> io::Result<()> {
        let (timeout_ms, posted) = self.prepare_wait(timeout_ms, out);
        let mut raw = RawEvents::new();
        finish_wait(raw.wait(self.fd(), timeout_ms), posted)?;
        self.collect_events(&raw, out);
        Ok(())
    }

    /// Publishes posted exits before any kernel events; they preclude blocking.
    fn prepare_wait(&self, timeout_ms: i32, out: &mut Vec<(u64, i32)>) -> (i32, bool) {
        #[cfg(target_os = "linux")]
        if self.collect_exits(out) {
            return (0, true);
        }
        #[cfg(target_os = "macos")]
        let _ = out;
        (timeout_ms, false)
    }

    #[cfg(target_os = "linux")]
    fn collect_exits(&self, out: &mut Vec<(u64, i32)>) -> bool {
        let mut posted = self.exited.lock().expect("child exit list");
        let any = !posted.is_empty();
        for token in posted.drain(..) {
            merge_event(out, token, EXITED);
        }
        any
    }

    fn collect_events(&self, raw: &RawEvents, out: &mut Vec<(u64, i32)>) {
        #[cfg(target_os = "macos")]
        let _ = self;
        #[cfg(target_os = "linux")]
        for event in raw.items() {
            let token = event.u64;
            if token == WAKE {
                let mut count = 0u64;
                // SAFETY: reads 8 bytes into a live u64.
                unsafe { libc::read(self.wake.as_raw_fd(), (&raw mut count).cast(), 8) };
                self.collect_exits(out);
                continue;
            }
            if self.pidfds.contains_key(&token) {
                merge_event(out, token, EXITED);
                continue;
            }
            let flags = event.events;
            let mut bits = 0;
            if flags & libc::EPOLLIN as u32 != 0 {
                bits |= READABLE;
            }
            if flags & libc::EPOLLOUT as u32 != 0 {
                bits |= WRITABLE;
            }
            if flags & (libc::EPOLLHUP | libc::EPOLLRDHUP) as u32 != 0 {
                bits |= HANGUP;
            }
            if flags & libc::EPOLLERR as u32 != 0 {
                bits |= ERROR;
            }
            merge_event(out, token, bits);
        }
        #[cfg(target_os = "macos")]
        for event in raw.items() {
            let token = event.udata as usize as u64;
            if token == WAKE && event.filter == libc::EVFILT_USER {
                continue;
            }
            let eof = if event.flags & libc::EV_EOF != 0 { HANGUP } else { 0 };
            let error = if event.flags & libc::EV_ERROR != 0 { ERROR } else { 0 };
            match event.filter {
                libc::EVFILT_PROC => merge_event(out, token, EXITED),
                libc::EVFILT_READ => merge_event(out, token, READABLE | eof | error),
                libc::EVFILT_WRITE => merge_event(out, token, WRITABLE | eof | error),
                _ => {}
            }
        }
    }
}

fn finish_wait(result: io::Result<()>, posted: bool) -> io::Result<()> {
    if posted { Ok(()) } else { result }
}

/// Wakes a poller from a helper thread through its eventfd (Linux exits without a pidfd).
#[cfg(target_os = "linux")]
fn signal_wake(fd: RawFd) {
    let one = 1u64;
    // SAFETY: writes 8 bytes from a live u64 to an eventfd.
    unsafe { libc::write(fd, (&raw const one).cast(), 8) };
}

// ---------------------------------------------------------------------------------------
// The host's reactor.
// ---------------------------------------------------------------------------------------

/// The sink token of the exit queue's descriptor; watch tokens count from 1.
const EXITS: u64 = WAKE;

/// Reports libuv's callbacks noted during a loop turn, merged per token in arrival order,
/// for the next [`dispatch`]. Shared by the reactor and its poll handles (owner thread only).
#[derive(Default)]
struct Sink(RefCell<Vec<(u64, i32)>>);

impl Sink {
    fn push(&self, token: u64, bits: i32) {
        merge_event(&mut self.0.borrow_mut(), token, bits);
    }

    fn take(&self) -> Vec<(u64, i32)> {
        mem::take(&mut *self.0.borrow_mut())
    }

    fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
}

/// A libuv poll handle and where its callback reports (the handle first: libuv hands the
/// callback its address). Freed by its close callback.
#[repr(C)]
struct PollWatch {
    handle: uv::uv_poll_t,
    token: u64,
    sink: Rc<Sink>,
}

/// A poll handle on `fd` reporting to `sink` as `token`, unreferenced (the reactor counts
/// references itself) and not yet started.
fn open_poll(event_loop: Loop, fd: RawFd, token: u64, sink: &Rc<Sink>) -> io::Result<NonNull<PollWatch>> {
    // SAFETY: a plain query on a descriptor the caller owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: an all-zero handle is the state `uv_poll_init` starts from.
    let record = Box::new(PollWatch { handle: unsafe { mem::zeroed() }, token, sink: Rc::clone(sink) });
    let watch = Box::into_raw(record);
    // SAFETY: a fresh record that never moves until its close callback frees it.
    unsafe {
        let status = uv::uv_poll_init(event_loop.as_ptr(), &raw mut (*watch).handle, fd);
        if status < 0 {
            drop(Box::from_raw(watch));
            return Err(uv_error(status));
        }
        // `uv_poll_init` made the descriptor non-blocking; that stays its owner's choice.
        if flags >= 0 && flags & libc::O_NONBLOCK == 0 {
            libc::fcntl(fd, libc::F_SETFL, flags);
        }
        uv::uv_unref(watch.cast());
        Ok(NonNull::new_unchecked(watch))
    }
}

/// Starts (or changes, or stops for no event) what `poll` waits for. Hang-ups are always
/// reported.
fn set_interest(poll: NonNull<PollWatch>, events: i32) -> io::Result<()> {
    // SAFETY: a live poll handle of the owner thread.
    let handle = unsafe { &raw mut (*poll.as_ptr()).handle };
    let status = if events & (READABLE | WRITABLE) == 0 {
        // SAFETY: as above.
        unsafe { uv::uv_poll_stop(handle) }
    } else {
        let mut flags = uv::uv_poll_event_UV_DISCONNECT;
        if events & READABLE != 0 {
            flags |= uv::uv_poll_event_UV_READABLE;
        }
        if events & WRITABLE != 0 {
            flags |= uv::uv_poll_event_UV_WRITABLE;
        }
        // SAFETY: as above.
        unsafe { uv::uv_poll_start(handle, flags as c_int, Some(on_poll)) }
    };
    if status < 0 { Err(uv_error(status)) } else { Ok(()) }
}

/// Stops `poll` now and frees it at the loop's next turn.
fn close_poll(poll: NonNull<PollWatch>) {
    // SAFETY: a live poll handle, closed once.
    unsafe { uv::uv_close(poll.as_ptr().cast(), Some(free_record::<PollWatch>)) };
}

/// libuv's poll callback, inside the host's loop turn: notes the report for [`dispatch`]. On
/// an error libuv has stopped the handle; the report carries every bit, so the watch's
/// callback tries its read or write and meets the error.
unsafe extern "C" fn on_poll(handle: *mut uv::uv_poll_t, status: c_int, events: c_int) {
    // SAFETY: the handle is the first field of a live `PollWatch`.
    let watch = unsafe { &*handle.cast::<PollWatch>() };
    let bits = if status < 0 {
        READABLE | WRITABLE | HANGUP | ERROR
    } else {
        let events = events as uv::uv_poll_event;
        let mut bits = 0;
        if events & uv::uv_poll_event_UV_READABLE != 0 {
            bits |= READABLE;
        }
        if events & uv::uv_poll_event_UV_WRITABLE != 0 {
            bits |= WRITABLE;
        }
        if events & uv::uv_poll_event_UV_DISCONNECT != 0 {
            bits |= HANGUP;
        }
        bits
    };
    watch.sink.push(watch.token, bits);
}

enum Target {
    /// A descriptor, through its own poll handle.
    Fd { events: i32, poll: NonNull<PollWatch> },
    Exit { pid: libc::pid_t },
}

struct Watch {
    target: Target,
    callback: Value,
    frame: Value,
    refed: bool,
}

/// Child exits: a kernel queue ([`Poller`], libuv has no exit watch for children it did not
/// spawn) whose descriptor one poll handle watches. [`dispatch`] reads the queue.
struct Exits {
    poller: Poller,
    poll: NonNull<PollWatch>,
}

/// The host's watches on its libuv loop and their JS callbacks.
pub(in crate::js_runtime) struct Reactor {
    event_loop: Loop,
    watches: HashMap<u64, Watch>,
    next: u64,
    /// Referenced watches.
    refs: u32,
    sink: Rc<Sink>,
    exits: Option<Exits>,
}

impl Reactor {
    fn new(event_loop: Loop) -> Self {
        Self {
            event_loop,
            watches: HashMap::with_capacity(128),
            next: EXITS + 1,
            refs: 0,
            sink: Rc::default(),
            exits: None,
        }
    }

    /// Reports every callback.
    pub(in crate::js_runtime) fn trace(&self, tracer: &mut gc::Tracer) {
        for watch in self.watches.values() {
            tracer.value(watch.callback);
            tracer.value(watch.frame);
        }
    }

    /// Whether a referenced watch keeps the loop alive.
    pub(in crate::js_runtime) fn is_referenced(&self) -> bool {
        self.refs > 0
    }

    /// Whether any watch, referenced or not, could still run a callback.
    pub(in crate::js_runtime) fn has_watches(&self) -> bool {
        !self.watches.is_empty()
    }

    /// Whether reports wait for the next dispatch.
    pub(in crate::js_runtime) fn has_ready(&self) -> bool {
        !self.sink.is_empty()
    }

    fn token(&mut self) -> u64 {
        let token = self.next;
        self.next += 1;
        token
    }

    fn insert(&mut self, token: u64, target: Target, callback: Value, frame: Value) {
        self.watches.insert(token, Watch { target, callback, frame, refed: true });
        self.refs += 1;
    }

    /// The exit queue, made on first use.
    fn exits(&mut self) -> io::Result<&mut Exits> {
        if self.exits.is_none() {
            let poller = Poller::new()?;
            let poll = open_poll(self.event_loop, poller.fd(), EXITS, &self.sink)?;
            if let Err(error) = set_interest(poll, READABLE) {
                close_poll(poll);
                return Err(error);
            }
            self.exits = Some(Exits { poller, poll });
        }
        Ok(self.exits.as_mut().expect("made above"))
    }

    fn remove(&mut self, token: u64) -> Option<Watch> {
        let watch = self.watches.remove(&token)?;
        if watch.refed {
            self.refs -= 1;
        }
        match watch.target {
            Target::Fd { poll, .. } => close_poll(poll),
            Target::Exit { pid } => {
                if let Some(exits) = self.exits.as_mut() {
                    exits.poller.remove_exit(pid, token);
                }
            }
        }
        Some(watch)
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        for watch in self.watches.values() {
            if let Target::Fd { poll, .. } = watch.target {
                close_poll(poll);
            }
        }
        if let Some(exits) = &self.exits {
            close_poll(exits.poll);
        }
    }
}

/// This host's reactor, created on first use.
fn with_reactor<R>(vm: &mut VmThread, body: impl FnOnce(&mut Reactor) -> io::Result<R>) -> PyResult<R> {
    let event_loop = host::io_loop(vm)?;
    let hv = host::host_value(vm)?;
    let cell = host::reactor(&hv);
    if cell.borrow().is_none() {
        *cell.borrow_mut() = Some(Reactor::new(event_loop));
    }
    let outcome = body(cell.borrow_mut().as_mut().expect("reactor"));
    host::barrier(&vm.rt, hv);
    outcome.map_err(|error| super::spawn_native::os_error(&mut vm.rt, error, "watch"))
}

/// Watches `fd` for `events` (`READABLE | WRITABLE`); `callback(bits)` runs for each report.
///
/// # Errors
/// libuv's refusal (`EEXIST`: the descriptor is watched already) as a JS system error;
/// allocation failures.
pub(super) fn watch_fd(vm: &mut VmThread, fd: RawFd, events: i32, callback: Value) -> PyResult<u64> {
    let frame = host::async_frame(vm);
    let token = with_reactor(vm, |reactor| {
        let token = reactor.token();
        let poll = open_poll(reactor.event_loop, fd, token, &reactor.sink)?;
        if let Err(error) = set_interest(poll, events) {
            close_poll(poll);
            return Err(error);
        }
        reactor.insert(token, Target::Fd { events, poll }, callback, frame);
        Ok(token)
    })?;
    host::attach_running(vm)?;
    Ok(token)
}

/// Watches the exit of child `pid`; `callback(status)` runs once ([`exit_value`]) after the
/// child is reaped.
///
/// # Errors
/// As [`watch_fd`].
pub(super) fn watch_exit(vm: &mut VmThread, pid: libc::pid_t, callback: Value) -> PyResult<u64> {
    let frame = host::async_frame(vm);
    let token = with_reactor(vm, |reactor| {
        let token = reactor.token();
        match reactor.exits()?.poller.add_exit(pid, token)? {
            ExitWatch::Registered => {}
            ExitWatch::AlreadyExited => reactor.sink.push(token, EXITED),
        }
        reactor.insert(token, Target::Exit { pid }, callback, frame);
        Ok(token)
    })?;
    host::attach_running(vm)?;
    Ok(token)
}

/// Changes the events of an fd watch.
///
/// # Errors
/// As [`watch_fd`].
pub(super) fn set_events(vm: &mut VmThread, token: u64, events: i32) -> PyResult<()> {
    with_reactor(vm, |reactor| {
        let Some(Watch { target: Target::Fd { events: old, poll }, .. }) = reactor.watches.get_mut(&token) else {
            return Ok(());
        };
        if *old & (READABLE | WRITABLE) != events & (READABLE | WRITABLE) {
            set_interest(*poll, events)?;
        }
        *old = events;
        Ok(())
    })?;
    host::attach_running(vm)
}

/// References or unreferences a watch.
///
/// # Errors
/// Allocation failures.
pub(super) fn set_ref(vm: &mut VmThread, token: u64, refed: bool) -> PyResult<()> {
    with_reactor(vm, |reactor| {
        if let Some(watch) = reactor.watches.get_mut(&token)
            && watch.refed != refed
        {
            watch.refed = refed;
            if refed {
                reactor.refs += 1;
            } else {
                reactor.refs -= 1;
            }
        }
        Ok(())
    })
}

/// Drops a watch (an unknown token is ignored).
///
/// # Errors
/// Allocation failures.
pub(super) fn unwatch(vm: &mut VmThread, token: u64) -> PyResult<()> {
    with_reactor(vm, |reactor| {
        reactor.remove(token);
        Ok(())
    })
}

/// What one report runs.
enum Report {
    Io(i32),
    Exit(ExitStatus),
}

/// Runs the callbacks of the reports noted so far (never waits): the descriptors the last
/// loop turn found ready, and the children the exit queue reports. True when any ran.
///
/// # Errors
/// Uncatchable exceptions of the callbacks.
pub(in crate::js_runtime) fn dispatch(vm: &mut VmThread, hv: Value) -> PyResult<bool> {
    let cell = host::reactor(&hv);
    let (polled, events) = {
        let mut borrow = cell.borrow_mut();
        let Some(reactor) = borrow.as_mut() else { return Ok(false) };
        let mut events = reactor.sink.take();
        let mut polled = Ok(());
        if let Some(at) = events.iter().position(|&(token, _)| token == EXITS) {
            events.remove(at);
            if let Some(exits) = &reactor.exits {
                polled = exits.poller.wait_into(0, &mut events);
            }
        }
        (polled, events)
    };
    match polled {
        Err(error) if error.kind() != io::ErrorKind::Interrupted => {
            Err(super::spawn_native::os_error(&mut vm.rt, error, "kevent"))
        }
        _ => dispatch_events(vm, hv, &events),
    }
}

fn dispatch_events(vm: &mut VmThread, hv: Value, events: &[(u64, i32)]) -> PyResult<bool> {
    let cell = host::reactor(&hv);
    let mut ran = false;
    for &(token, bits) in events {
        if host::exit_requested(vm) {
            break;
        }
        let picked = {
            let mut borrow = cell.borrow_mut();
            let reactor = borrow.as_mut().expect("reactor");
            let watched = reactor.watches.get(&token).map(|watch| match watch.target {
                Target::Fd { events, .. } => (watch.callback, watch.frame, Some(events), 0),
                Target::Exit { pid } => (watch.callback, watch.frame, None, pid),
            });
            match watched {
                None => None,
                Some((callback, frame, Some(events), _)) => {
                    let wanted = bits & (events | HANGUP | ERROR);
                    (wanted != 0 && bits & EXITED == 0).then_some((callback, frame, Report::Io(wanted)))
                }
                Some((callback, frame, None, pid)) => match reap(pid, false) {
                    Some(status) => {
                        reactor.remove(token);
                        Some((callback, frame, Report::Exit(status)))
                    }
                    None => {
                        let rearmed = reactor.exits.as_mut().map(|exits| exits.poller.rearm_exit(pid, token));
                        if let Some(Ok(ExitWatch::AlreadyExited)) = rearmed {
                            reactor.sink.push(token, EXITED);
                        }
                        None
                    }
                },
            }
        };
        let Some((callback, frame, report)) = picked else { continue };
        ran = true;
        abi::rooted(vm, 3, |vm, roots| {
            roots.set(0, callback);
            roots.set(2, frame);
            let argument = match &report {
                Report::Io(bits) => int_value(i64::from(*bits)),
                Report::Exit(status) => exit_value(&mut vm.rt, status)?,
            };
            roots.set(1, argument);
            host::run_io_callback(vm, hv, frame, callback, argument)
        })?;
    }
    Ok(ran)
}
