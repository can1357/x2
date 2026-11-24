//! Descriptor readiness and child-process exit on the JS host (ADR 0185).
//!
//! A [`Poller`] is one kernel readiness queue: a kqueue on macOS, an epoll instance on Linux.
//! It reports descriptors that became readable or writable (level-triggered, so data a
//! callback leaves unread is reported again) and children that exited: kqueue's
//! `EVFILT_PROC`/`NOTE_EXIT`, Linux's pidfd. A child whose pidfd cannot be opened (an old
//! kernel, no descriptors left) is waited for by a helper thread that only calls `waitid`
//! with `WNOWAIT` and posts the exit back; the child is always reaped on the owner thread.
//!
//! The host owns one [`Reactor`]: a poller plus the JS callback of every watch. Its queue
//! descriptor is one more descriptor the host loop waits on (`host::wait_for_work`), beside
//! the filesystem completion socket of ADR 0183; under an asyncio loop it is that loop's
//! reader. Each reported event runs its callback as a macrotask followed by a microtask
//! checkpoint, after the due timers and before the immediates (Node's poll phase). A watch
//! is referenced unless unreferenced: referenced watches keep the loop alive.
//!
//! `spawnSync` uses a private poller with no JS callbacks (`spawn_native::run_sync`), so no
//! timer, immediate or I/O callback of the program runs while it waits.

use core::cell::Cell;
use core::mem::{self, MaybeUninit};
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};

use abi::Value;
use objects::list;
use objects::{MethodDef, NativeFn, PyResult, Rt, attribute, call, descr};

use super::{host, int_value, name, vm_of};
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

// SAFETY: kevent's opaque udata is a numeric token, never a dereferenced pointer.
#[cfg(target_os = "macos")]
unsafe impl Send for RawEvents {}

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

    /// The descriptor [`notify`] signals.
    pub(super) fn wake_fd(&self) -> RawFd {
        #[cfg(target_os = "macos")]
        return self.queue.as_raw_fd();
        #[cfg(target_os = "linux")]
        return self.wake.as_raw_fd();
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

/// Wakes a poller from any thread through its [`Poller::wake_fd`].
pub(super) fn signal_wake(fd: RawFd) {
    if fd < 0 {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = kevent_change(fd, WAKE as usize, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER, WAKE);
    }
    #[cfg(target_os = "linux")]
    {
        let one = 1u64;
        // SAFETY: writes 8 bytes from a live u64 to an eventfd.
        unsafe { libc::write(fd, (&raw const one).cast(), 8) };
    }
}

// ---------------------------------------------------------------------------------------
// The host's reactor.
// ---------------------------------------------------------------------------------------

enum Target {
    Fd { fd: RawFd, events: i32 },
    Exit { pid: libc::pid_t },
    /// A descriptor whose readiness only wakes the host: its owner runs from the host turn
    /// itself (`remote`'s task queue, the Node-API loop driver).
    Native { fd: RawFd },
}

struct Watch {
    target: Target,
    callback: Value,
    frame: Value,
    refed: bool,
}

/// The host's poller and the JS callbacks of its watches.
pub(in crate::js_runtime) struct Reactor {
    poller: Poller,
    watches: HashMap<u64, Watch>,
    next: u64,
    /// Referenced watches.
    refs: u32,
    /// Pending exits reported at registration, plus events already read by a blocking wait.
    ready: Vec<(u64, i32)>,
    /// Whether `ready` already contains a batch from the kernel.
    prefetched: bool,
    /// Reusable storage when a dispatch has taken `ready` across reentrant callbacks.
    spare: Vec<(u64, i32)>,
    /// The asyncio loop the queue descriptor is registered with (`None`: none).
    attached: Cell<Value>,
}

impl Reactor {
    fn new() -> io::Result<Self> {
        Ok(Self {
            poller: Poller::new()?,
            watches: HashMap::with_capacity(128),
            next: WAKE + 1,
            refs: 0,
            ready: Vec::with_capacity(READY_BATCH),
            prefetched: false,
            spare: Vec::with_capacity(READY_BATCH),
            attached: Cell::new(Value::NONE),
        })
    }

    /// Reports every callback and the attached loop.
    pub(in crate::js_runtime) fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.attached.get());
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

    /// Whether an event is ready without waiting.
    pub(in crate::js_runtime) fn has_ready(&self) -> bool {
        !self.ready.is_empty()
    }

    /// The descriptor the host waits on.
    pub(in crate::js_runtime) fn fd(&self) -> RawFd {
        self.poller.fd()
    }

    /// The descriptor other threads signal to wake the host.
    pub(in crate::js_runtime) fn wake_fd(&self) -> RawFd {
        self.poller.wake_fd()
    }

    fn insert(&mut self, target: Target, callback: Value, frame: Value) -> u64 {
        let token = self.next;
        self.next += 1;
        self.watches.insert(token, Watch { target, callback, frame, refed: true });
        self.refs += 1;
        token
    }

    fn remove(&mut self, token: u64) -> Option<Watch> {
        let watch = self.watches.remove(&token)?;
        if watch.refed {
            self.refs -= 1;
        }
        match watch.target {
            Target::Fd { fd, events } => {
                let _ = self.poller.set_interest(fd, token, events, 0);
            }
            Target::Exit { pid } => {
                self.poller.remove_exit(pid, token);
                self.ready.retain(|&(t, _)| t != token);
            }
            Target::Native { fd } => {
                let _ = self.poller.set_interest(fd, token, READABLE, 0);
            }
        }
        Some(watch)
    }
}

/// This host's reactor, created on first use.
fn with_reactor<R>(vm: &mut VmThread, body: impl FnOnce(&mut Reactor) -> io::Result<R>) -> PyResult<R> {
    let hv = host::host_value(vm)?;
    let cell = host::reactor(&hv);
    if cell.borrow().is_none() {
        let reactor = Reactor::new().map_err(|error| super::spawn_native::os_error(&mut vm.rt, error, "kqueue"))?;
        host::set_reactor_wake(&hv, reactor.wake_fd());
        *cell.borrow_mut() = Some(reactor);
    }
    let outcome = body(cell.borrow_mut().as_mut().expect("reactor"));
    host::barrier(&vm.rt, hv);
    outcome.map_err(|error| super::spawn_native::os_error(&mut vm.rt, error, "watch"))
}

/// Watches `fd` for `events` (`READABLE | WRITABLE`); `callback(bits)` runs for each report.
///
/// # Errors
/// The kernel's refusal as a JS system error; allocation failures.
pub(super) fn watch_fd(vm: &mut VmThread, fd: RawFd, events: i32, callback: Value) -> PyResult<u64> {
    let frame = host::async_frame(vm);
    let token = with_reactor(vm, |reactor| {
        let token = reactor.insert(Target::Fd { fd, events: 0 }, callback, frame);
        if let Err(error) = reactor.poller.set_interest(fd, token, 0, events) {
            reactor.remove(token);
            return Err(error);
        }
        if let Some(watch) = reactor.watches.get_mut(&token) {
            watch.target = Target::Fd { fd, events };
        }
        Ok(token)
    })?;
    attach_running(vm)?;
    Ok(token)
}

/// Watches `fd` for readability only to wake the host (see [`Target::Native`]); the watch is
/// unreferenced and lasts as long as the host.
///
/// # Errors
/// As [`watch_fd`].
pub(in crate::js_runtime) fn watch_native(vm: &mut VmThread, fd: RawFd) -> PyResult<u64> {
    let token = with_reactor(vm, |reactor| {
        let token = reactor.insert(Target::Native { fd }, Value::UNDEFINED, Value::UNDEFINED);
        if let Err(error) = reactor.poller.set_interest(fd, token, 0, READABLE) {
            reactor.remove(token);
            return Err(error);
        }
        if let Some(watch) = reactor.watches.get_mut(&token) {
            watch.refed = false;
        }
        reactor.refs -= 1;
        Ok(token)
    })?;
    attach_running(vm)?;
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
        let token = reactor.insert(Target::Exit { pid }, callback, frame);
        match reactor.poller.add_exit(pid, token) {
            Ok(ExitWatch::Registered) => {}
            Ok(ExitWatch::AlreadyExited) => reactor.ready.push((token, EXITED)),
            Err(error) => {
                reactor.remove(token);
                return Err(error);
            }
        }
        Ok(token)
    })?;
    attach_running(vm)?;
    Ok(token)
}

/// Changes the events of an fd watch.
///
/// # Errors
/// As [`watch_fd`].
pub(super) fn set_events(vm: &mut VmThread, token: u64, events: i32) -> PyResult<()> {
    with_reactor(vm, |reactor| {
        let Some(Watch { target: Target::Fd { fd, events: old }, .. }) = reactor.watches.get(&token) else {
            return Ok(());
        };
        let (fd, old) = (*fd, *old);
        reactor.poller.set_interest(fd, token, old, events)?;
        if let Some(watch) = reactor.watches.get_mut(&token) {
            watch.target = Target::Fd { fd, events };
        }
        Ok(())
    })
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

/// Parks on the reactor's queue, retaining a ready batch for the next dispatch.
///
/// # Errors
/// Kernel wait failures and exceptions from a pending signal handler.
pub(super) fn wait_blocking(vm: &mut VmThread, hv: Value, timeout_ms: i32) -> PyResult<()> {
    let cell = host::reactor(&hv);
    let (fd, timeout_ms, posted) = {
        let mut borrow = cell.borrow_mut();
        let reactor = borrow.as_mut().expect("reactor");
        let (timeout_ms, posted) = reactor.poller.prepare_wait(timeout_ms, &mut reactor.ready);
        (reactor.fd(), timeout_ms, posted)
    };
    let mut raw = RawEvents::new();
    // The host owns `fd` across the wait. Only fd and stack records cross the GIL release.
    let result = vm.allow_threads(|| raw.wait(fd, timeout_ms));
    if result.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::Interrupted) {
        return vm.service_poll();
    }
    match finish_wait(result, posted) {
        Ok(()) => {
            let mut borrow = cell.borrow_mut();
            let reactor = borrow.as_mut().expect("reactor");
            reactor.poller.collect_events(&raw, &mut reactor.ready);
            reactor.prefetched = reactor.has_ready();
            Ok(())
        }
        Err(error) => Err(vm.rt.raise(objects::Exc::OSError, format_args!("event loop poll: {error}"))),
    }
}

/// Runs the callbacks of the events pending now (never waits). True when any ran.
///
/// # Errors
/// Uncatchable exceptions of the callbacks.
pub(in crate::js_runtime) fn dispatch(vm: &mut VmThread, hv: Value) -> PyResult<bool> {
    let cell = host::reactor(&hv);
    let (polled, mut events) = {
        let mut borrow = cell.borrow_mut();
        let Some(reactor) = borrow.as_mut() else { return Ok(false) };
        if reactor.watches.is_empty() {
            reactor.ready.clear();
            reactor.prefetched = false;
            return Ok(false);
        }
        let polled = if mem::take(&mut reactor.prefetched) && reactor.has_ready() {
            Ok(())
        } else {
            reactor.poller.wait_into(0, &mut reactor.ready)
        };
        let events = mem::replace(&mut reactor.ready, mem::take(&mut reactor.spare));
        (polled, events)
    };
    let outcome = match polled {
        Err(error) if error.kind() != io::ErrorKind::Interrupted => {
            Err(super::spawn_native::os_error(&mut vm.rt, error, "kevent"))
        }
        _ => dispatch_events(vm, hv, &events),
    };
    events.clear();
    if let Some(reactor) = cell.borrow_mut().as_mut() {
        if reactor.ready.is_empty() && reactor.ready.capacity() < events.capacity() {
            mem::swap(&mut reactor.ready, &mut events);
        }
        if reactor.spare.capacity() < events.capacity() {
            reactor.spare = events;
        }
    }
    outcome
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
            let watched = reactor.watches.get(&token).and_then(|watch| match watch.target {
                Target::Fd { events, .. } => Some((watch.callback, watch.frame, Some(events), 0)),
                Target::Exit { pid } => Some((watch.callback, watch.frame, None, pid)),
                Target::Native { .. } => None,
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
                        match reactor.poller.rearm_exit(pid, token) {
                            Ok(ExitWatch::AlreadyExited) => reactor.ready.push((token, EXITED)),
                            Ok(ExitWatch::Registered) | Err(_) => {}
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
    sync_attachment(vm, hv)?;
    Ok(ran)
}

/// Wakes the host owning `hv` from another thread.
pub(in crate::js_runtime) fn notify(hv: &Value) {
    signal_wake(host::reactor_wake(hv));
}

// No sig: it runs the JS callbacks of ready descriptors.
static READY: MethodDef = MethodDef::method("_io_ready", NativeFn::NoArgs(ready));

/// The asyncio reader callback: the descriptors' callbacks and the loop driver
/// (`host::run_io`), then a checkpoint.
fn ready(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    let hv = host::host_value(vm)?;
    host::run_io(vm, hv)?;
    host::checkpoint(vm)?;
    Ok(Value::NONE)
}

fn call_loop(rt: &mut Rt, loop_: Value, method: &'static str, args: &[Value]) -> PyResult<Value> {
    let key = name(rt, method)?;
    let function = attribute::getattr(rt, loop_, key)?;
    call::call(rt, function, args, Value::NONE)
}

fn attach_running(vm: &mut VmThread) -> PyResult<()> {
    match host::running_loop(vm) {
        Some(lp) => {
            let hv = host::host_value(vm)?;
            attach(vm, hv, lp)
        }
        None => Ok(()),
    }
}

/// Registers the queue descriptor with the running asyncio loop `loop_` while watches exist.
///
/// # Errors
/// What the loop's `add_reader`/`remove_reader` raise.
pub(in crate::js_runtime) fn attach(vm: &mut VmThread, hv: Value, loop_: Value) -> PyResult<()> {
    let cell = host::reactor(&hv);
    let (fd, previous) = {
        let borrow = cell.borrow();
        let Some(reactor) = borrow.as_ref().filter(|reactor| reactor.has_watches()) else { return Ok(()) };
        (reactor.fd(), reactor.attached.get())
    };
    if previous == loop_ {
        return Ok(());
    }
    let fd = int_value(i64::from(fd));
    if !previous.is_none() {
        call_loop(&mut vm.rt, previous, "remove_reader", &[fd])?;
    }
    let callback = descr::new_native_function(&mut vm.rt, &READY, Value::NONE)?;
    call_loop(&mut vm.rt, loop_, "add_reader", &[fd, callback])?;
    if let Some(reactor) = cell.borrow().as_ref() {
        reactor.attached.set(loop_);
    }
    host::barrier(&vm.rt, hv);
    Ok(())
}

/// Removes the asyncio registration once no watch is left.
fn sync_attachment(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let cell = host::reactor(&hv);
    let detach = {
        let borrow = cell.borrow();
        let Some(reactor) = borrow.as_ref() else { return Ok(()) };
        if reactor.has_watches() {
            return Ok(());
        }
        let previous = reactor.attached.replace(Value::NONE);
        (!previous.is_none()).then(|| (previous, reactor.fd()))
    };
    if let Some((loop_, fd)) = detach {
        call_loop(&mut vm.rt, loop_, "remove_reader", &[int_value(i64::from(fd))])?;
    }
    Ok(())
}

/// The queue descriptor registered with an asyncio loop, which does not by itself keep that
/// loop alive (`host_asyncio::watches_files`): referenced watches do, through `is_idle`.
pub(in crate::js_runtime) fn attached_fd(hv: &Value) -> Option<RawFd> {
    host::reactor(hv).borrow().as_ref().and_then(|reactor| (!reactor.attached.get().is_none()).then(|| reactor.fd()))
}
