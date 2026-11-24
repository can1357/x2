//! Child-process exit on Unix: one kernel exit queue per host, whose descriptor the reactor's
//! poll handle watches.
//!
//! A [`Poller`] is one kernel readiness queue: a kqueue on macOS, an epoll instance on Linux.
//! It reports descriptors that became readable or writable (level-triggered, so data a
//! callback leaves unread is reported again) and children that exited: kqueue's
//! `EVFILT_PROC`/`NOTE_EXIT`, Linux's pidfd. A child whose pidfd cannot be opened (an old
//! kernel, no descriptors left) is waited for by a helper thread that only calls `waitid`
//! with `WNOWAIT` and posts the exit back; the child is always reaped on the owner thread.
//!
//! `spawnSync` uses its own private [`Poller`] with no JS callbacks (`spawn_native::run_sync`).

use core::mem::MaybeUninit;
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::NonNull;
use std::rc::Rc;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};

use super::super::event_loop::Loop;
use super::{
    EXITS, ExitStatus, ExitWatch, PollWatch, READABLE, WRITABLE, Sink, close_poll, merge_event, open_poll,
    set_interest,
};

/// The token of a poller's own event (Linux's helper-thread eventfd); watches count from 1.
#[cfg(target_os = "linux")]
const WAKE: u64 = 0;

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

/// Reaps `pid` without blocking: `Ok(None)` while it runs.
pub(in crate::js_runtime) fn reap(pid: libc::pid_t, block: bool) -> Option<ExitStatus> {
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

/// One kernel readiness queue.
pub(in crate::js_runtime) struct Poller {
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
    /// Makes the queue.
    pub(in crate::js_runtime) fn new() -> io::Result<Self> {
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
    fn fd(&self) -> RawFd {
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
    pub(in crate::js_runtime) fn set_interest(&self, fd: RawFd, token: u64, old: i32, new: i32) -> io::Result<()> {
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
    pub(in crate::js_runtime) fn add_exit(&mut self, pid: libc::pid_t, token: u64) -> io::Result<ExitWatch> {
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
    pub(in crate::js_runtime) fn rearm_exit(&mut self, pid: libc::pid_t, token: u64) -> io::Result<ExitWatch> {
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
    pub(in crate::js_runtime) fn wait(&self, timeout_ms: i32) -> io::Result<Vec<(u64, i32)>> {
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
            merge_event(out, token, super::EXITED);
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
                merge_event(out, token, super::EXITED);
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
                bits |= super::HANGUP;
            }
            if flags & libc::EPOLLERR as u32 != 0 {
                bits |= super::ERROR;
            }
            merge_event(out, token, bits);
        }
        #[cfg(target_os = "macos")]
        for event in raw.items() {
            let token = event.udata as usize as u64;
            let eof = if event.flags & libc::EV_EOF != 0 { super::HANGUP } else { 0 };
            let error = if event.flags & libc::EV_ERROR != 0 { super::ERROR } else { 0 };
            match event.filter {
                libc::EVFILT_PROC => merge_event(out, token, super::EXITED),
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

/// The host's child-exit source: the kernel queue and the poll handle on its descriptor.
pub(super) struct Exits {
    poller: Poller,
    poll: NonNull<PollWatch>,
}

impl Exits {
    /// Watches the queue's descriptor through a poll handle on `event_loop`.
    pub(super) fn new(event_loop: Loop, sink: &Rc<Sink>) -> io::Result<Self> {
        let poller = Poller::new()?;
        let poll = open_poll(event_loop, poller.fd(), EXITS, sink)?;
        if let Err(error) = set_interest(poll, READABLE) {
            close_poll(poll);
            return Err(error);
        }
        Ok(Self { poller, poll })
    }

    /// Never: a poll handle on the exit queue's descriptor reports into the sink instead.
    pub(super) fn pending(&self) -> bool {
        false
    }

    /// The exits pending now, merged into `out`.
    pub(super) fn collect(&self, out: &mut Vec<(u64, i32)>) -> io::Result<()> {
        self.poller.wait_into(0, out)
    }

    /// Registers the exit of the child `pid` under `token`.
    pub(super) fn add_exit(&mut self, pid: libc::pid_t, token: u64) -> io::Result<ExitWatch> {
        self.poller.add_exit(pid, token)
    }

    /// Re-arms an exit watch whose event came before the child could be reaped.
    pub(super) fn rearm_exit(&mut self, pid: libc::pid_t, token: u64) -> io::Result<ExitWatch> {
        self.poller.rearm_exit(pid, token)
    }

    /// Drops the exit watch of `token`.
    pub(super) fn remove_exit(&mut self, pid: libc::pid_t, token: u64) {
        self.poller.remove_exit(pid, token);
    }

    /// Closes the poll handle on the queue.
    pub(super) fn close(&self) {
        close_poll(self.poll);
    }
}
