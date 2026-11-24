//! Descriptor readiness, thread-safe wake-ups and child-process exit on the JS host
//! (ADR 0185, ADR 0202).
//!
//! The host owns one [`Reactor`]: its watches on the thread's libuv loop and the JS callback of
//! each. A descriptor watch is a `uv_poll_t` (level-triggered, so data a callback leaves unread
//! is reported again; hang-ups always reported); an async watch is a `uv_async_t`, raised from
//! any thread; exit watches come from a platform exit source — a kernel exit queue on macOS and
//! Linux, one helper thread per process on Windows (see [`exits`]). Poll and async callbacks
//! only note reports during the host's loop turn; [`dispatch`] runs them after it, each as a
//! macrotask followed by a microtask checkpoint, after the due timers and before the immediates
//! (Node's poll phase). The handles are unreferenced on the libuv loop: a watch is referenced
//! unless unreferenced, and referenced watches keep the host alive through its own count.
//!
//! `spawnSync` uses a private poller with no JS callbacks (`spawn_native::run_sync`), so no
//! timer, immediate or I/O callback of the program runs while it waits.

use core::cell::RefCell;
use core::ffi::c_int;
use core::mem;
use core::ptr::NonNull;
use std::collections::HashMap;
use std::io;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use abi::Value;
use libuv_sys2 as uv;
use objects::list;
use objects::{Exc, PyResult, Rt};

use super::event_loop::{Loop, free_record, uv_error};
#[cfg(windows)]
use super::event_loop::Waker;
use super::{host, int_value};
use crate::VmThread;

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod exits;
#[cfg(windows)]
#[path = "exits_windows.rs"]
mod exits;
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
#[path = "exits_stub.rs"]
mod exits;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) use self::exits::Poller;
pub(super) use self::exits::reap;

/// Event bits passed to an I/O callback.
pub(super) const READABLE: i32 = 1;
pub(super) const WRITABLE: i32 = 2;
/// The peer closed (end of file on a read end, a closed reader on a write end).
pub(super) const HANGUP: i32 = 4;
pub(super) const ERROR: i32 = 8;
/// The token's process exited (never combined with the bits above).
pub(super) const EXITED: i32 = 16;

/// The sink token of the exit source's own event; watch tokens count from 1.
const EXITS: u64 = 0;

/// A descriptor a watch polls: a file descriptor on Unix, a socket on Windows (libuv's
/// `uv_poll_t` supports only sockets there).
#[cfg(unix)]
pub(super) type Descriptor = std::os::fd::RawFd;
#[cfg(windows)]
pub(super) type Descriptor = std::os::windows::io::RawSocket;

/// The process id of an exit watch: a Unix `pid_t` (which Windows libc does not define), a
/// Windows process id.
#[cfg(unix)]
pub(super) type Pid = libc::pid_t;
#[cfg(windows)]
pub(super) type Pid = u32;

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

fn merge_event(out: &mut Vec<(u64, i32)>, token: u64, bits: i32) {
    if let Some(entry) = out.iter_mut().find(|(t, _)| *t == token) {
        entry.1 |= bits;
    } else {
        out.push((token, bits));
    }
}

/// A JS `Error` for a kernel failure outside the errno protocol (making a poll handle, waiting
/// on an exit queue).
fn os_error(rt: &mut Rt, error: io::Error, syscall: &str) -> objects::Raised {
    super::throw(rt, &super::JS_ERROR_TYPE, Exc::OSError, format_args!("{syscall}: {error}"))
}

// ---------------------------------------------------------------------------------------
// Ready reports.
// ---------------------------------------------------------------------------------------

/// Reports libuv's callbacks noted during a loop turn, merged per token in arrival order, for
/// the next [`dispatch`]. Shared by the reactor and its poll/async handles (owner thread only).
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
fn open_poll(event_loop: Loop, fd: Descriptor, token: u64, sink: &Rc<Sink>) -> io::Result<NonNull<PollWatch>> {
    // SAFETY: an all-zero handle is the state `uv_poll_init` starts from.
    let record = Box::new(PollWatch { handle: unsafe { mem::zeroed() }, token, sink: Rc::clone(sink) });
    let watch = Box::into_raw(record);
    // SAFETY: a fresh record that never moves until its close callback frees it.
    unsafe {
        #[cfg(unix)]
        let status = {
            // SAFETY: a plain query on a descriptor the caller owns.
            let flags = libc::fcntl(fd, libc::F_GETFL);
            let status = uv::uv_poll_init(event_loop.as_ptr(), &raw mut (*watch).handle, fd);
            // `uv_poll_init` made the descriptor non-blocking; that stays its owner's choice.
            if status >= 0 && flags >= 0 && flags & libc::O_NONBLOCK == 0 {
                libc::fcntl(fd, libc::F_SETFL, flags);
            }
            status
        };
        #[cfg(windows)]
        let status = uv::uv_poll_init_socket(event_loop.as_ptr(), &raw mut (*watch).handle, fd as _);
        if status < 0 {
            drop(Box::from_raw(watch));
            return Err(uv_error(status));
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
/// an error libuv has stopped the handle; the report carries every bit, so the watch's callback
/// tries its read or write and meets the error.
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

// ---------------------------------------------------------------------------------------
// Async watches.
// ---------------------------------------------------------------------------------------

/// A libuv async handle and where its callback reports (the handle first: libuv hands the
/// callback its address). Freed by its close callback.
#[repr(C)]
struct AsyncWatch {
    handle: uv::uv_async_t,
    token: u64,
    sink: Rc<Sink>,
}

/// The handle a [`Signal`] raises through. `uv_async_send` is thread-safe; only the owner
/// clears this pointer, under the lock, before closing the handle.
#[derive(Clone, Copy)]
struct AsyncHandle(NonNull<uv::uv_async_t>);

// SAFETY: other threads only call `uv_async_send` through it, which libuv makes thread-safe.
unsafe impl Send for AsyncHandle {}

/// The raising side of an async watch: `raise` makes the watch's callback run once on the
/// owner's next loop turn, and is safe from any thread. A second raise before the callback
/// runs is coalesced by libuv.
pub(super) struct Signal {
    handle: Mutex<Option<AsyncHandle>>,
}

impl Signal {
    /// Raises the watch. Does nothing once its watch was removed.
    pub(super) fn raise(&self) {
        let handle = self.handle.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = *handle {
            // SAFETY: the handle is live while the lock is held; it is only taken out by
            // `close`, on the owner thread, before libuv closes it.
            unsafe { uv::uv_async_send(handle.0.as_ptr()) };
        }
    }

    /// Takes the handle for closing (owner thread only); `raise` then does nothing.
    fn close(&self) -> Option<NonNull<uv::uv_async_t>> {
        self.handle.lock().unwrap_or_else(PoisonError::into_inner).take().map(|handle| handle.0)
    }
}

/// libuv's async callback, inside the host's loop turn: notes the report for [`dispatch`].
unsafe extern "C" fn on_async(handle: *mut uv::uv_async_t) {
    // SAFETY: the handle is the first field of a live `AsyncWatch`.
    let watch = unsafe { &*handle.cast::<AsyncWatch>() };
    watch.sink.push(watch.token, 0);
}

/// An async handle on the loop reporting to `sink` as `token`, unreferenced (the reactor counts
/// references itself) and ready to be raised at once.
fn open_async(event_loop: Loop, token: u64, sink: &Rc<Sink>) -> io::Result<(NonNull<AsyncWatch>, Arc<Signal>)> {
    // SAFETY: an all-zero handle is the state `uv_async_init` starts from.
    let record = Box::new(AsyncWatch { handle: unsafe { mem::zeroed() }, token, sink: Rc::clone(sink) });
    let watch = Box::into_raw(record);
    // SAFETY: a fresh record that never moves until its close callback frees it.
    unsafe {
        let status = uv::uv_async_init(event_loop.as_ptr(), &raw mut (*watch).handle, Some(on_async));
        if status < 0 {
            drop(Box::from_raw(watch));
            return Err(uv_error(status));
        }
        uv::uv_unref(watch.cast());
        let watch = NonNull::new(watch).expect("boxed record");
        Ok((watch, Arc::new(Signal { handle: Mutex::new(Some(AsyncHandle(watch.cast()))) })))
    }
}

// ---------------------------------------------------------------------------------------
// The host's reactor.
// ---------------------------------------------------------------------------------------

enum Target {
    /// A descriptor, through its own poll handle.
    Fd { events: i32, poll: NonNull<PollWatch> },
    /// An async wake-up, through its own async handle.
    Async { signal: Arc<Signal> },
    /// A child's exit, through the platform exit source.
    Exit { pid: Pid },
}

struct Watch {
    target: Target,
    callback: Value,
    frame: Value,
    refed: bool,
}

/// The host's watches on its libuv loop and their JS callbacks.
pub(in crate::js_runtime) struct Reactor {
    event_loop: Loop,
    watches: HashMap<u64, Watch>,
    next: u64,
    /// Referenced watches.
    refs: u32,
    sink: Rc<Sink>,
    exits: Option<exits::Exits>,
    #[cfg(windows)]
    waker: Arc<Waker>,
}

impl Reactor {
    #[cfg(not(windows))]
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

    #[cfg(windows)]
    fn new(event_loop: Loop, waker: Arc<Waker>) -> Self {
        Self {
            event_loop,
            watches: HashMap::with_capacity(128),
            next: EXITS + 1,
            refs: 0,
            sink: Rc::default(),
            exits: None,
            waker,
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

    /// The exit source, made on first use.
    fn exits(&mut self) -> io::Result<&mut exits::Exits> {
        if self.exits.is_none() {
            self.exits = Some(self.make_exits()?);
        }
        Ok(self.exits.as_mut().expect("made above"))
    }

    fn make_exits(&self) -> io::Result<exits::Exits> {
        #[cfg(windows)]
        {
            exits::Exits::new(&self.waker)
        }
        #[cfg(not(windows))]
        {
            exits::Exits::new(self.event_loop, &self.sink)
        }
    }

    fn remove(&mut self, token: u64) -> Option<Watch> {
        let watch = self.watches.remove(&token)?;
        if watch.refed {
            self.refs -= 1;
        }
        close_target(&watch.target);
        if let Target::Exit { pid } = &watch.target
            && let Some(exits) = self.exits.as_mut()
        {
            exits.remove_exit(*pid, token);
        }
        Some(watch)
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        for watch in self.watches.values() {
            close_target(&watch.target);
        }
        if let Some(exits) = &self.exits {
            exits.close();
        }
    }
}

/// Releases the loop handle of a watch target (the owner thread only); an exit target owns
/// none.
fn close_target(target: &Target) {
    match target {
        Target::Fd { poll, .. } => close_poll(*poll),
        Target::Async { signal } => {
            if let Some(handle) = signal.close() {
                // SAFETY: a live async handle, closed once, freed by its close callback.
                unsafe { uv::uv_close(handle.as_ptr().cast(), Some(free_record::<AsyncWatch>)) };
            }
        }
        Target::Exit { .. } => {}
    }
}

/// This host's reactor, created on first use.
fn with_reactor<R>(vm: &mut VmThread, body: impl FnOnce(&mut Reactor) -> io::Result<R>) -> PyResult<R> {
    let event_loop = host::io_loop(vm)?;
    let hv = host::host_value(vm)?;
    let cell = host::reactor(&hv);
    if cell.borrow().is_none() {
        #[cfg(windows)]
        let reactor = Reactor::new(event_loop, host::waker(vm)?);
        #[cfg(not(windows))]
        let reactor = Reactor::new(event_loop);
        *cell.borrow_mut() = Some(reactor);
    }
    let outcome = body(cell.borrow_mut().as_mut().expect("reactor"));
    host::barrier(&vm.rt, hv);
    outcome.map_err(|error| os_error(&mut vm.rt, error, "watch"))
}

/// Watches `fd` for `events` (`READABLE | WRITABLE`); `callback(bits)` runs for each report.
///
/// # Errors
/// libuv's refusal (`EEXIST`: the descriptor is watched already) as a JS system error;
/// allocation failures.
pub(super) fn watch_fd(vm: &mut VmThread, fd: Descriptor, events: i32, callback: Value) -> PyResult<u64> {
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

/// Watches for a wake-up from any thread; `callback()` runs on the owner once per raise (raises
/// before the callback runs are coalesced). Returns the token and the [`Signal`] to raise.
///
/// # Errors
/// As [`watch_fd`].
pub(super) fn watch_signal(vm: &mut VmThread, callback: Value) -> PyResult<(u64, Arc<Signal>)> {
    let frame = host::async_frame(vm);
    let (token, signal) = with_reactor(vm, |reactor| {
        let token = reactor.token();
        let (_, signal) = open_async(reactor.event_loop, token, &reactor.sink)?;
        reactor.insert(token, Target::Async { signal: Arc::clone(&signal) }, callback, frame);
        Ok((token, signal))
    })?;
    host::attach_running(vm)?;
    Ok((token, signal))
}

/// Watches the exit of child `pid`; `callback(status)` runs once ([`exit_value`]) after the
/// child is reaped.
///
/// # Errors
/// As [`watch_fd`].
pub(super) fn watch_exit(vm: &mut VmThread, pid: Pid, callback: Value) -> PyResult<u64> {
    let frame = host::async_frame(vm);
    let token = with_reactor(vm, |reactor| {
        let token = reactor.token();
        match reactor.exits()?.add_exit(pid, token)? {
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
    Signal,
    Exit(ExitStatus),
}

/// Runs the callbacks of the reports noted so far (never waits): the descriptors and async
/// raises the last loop turn found, and the children the exit source reports. True when any ran.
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
        if let Some(exits) = &reactor.exits
            && (exits.pending() || events.iter().any(|&(token, _)| token == EXITS))
        {
            events.retain(|&(token, _)| token != EXITS);
            polled = exits.collect(&mut events);
        }
        (polled, events)
    };
    match polled {
        Err(error) if error.kind() != io::ErrorKind::Interrupted => {
            Err(os_error(&mut vm.rt, error, "kevent"))
        }
        _ => dispatch_events(vm, hv, &events),
    }
}

/// What one ready token asks for.
enum Step {
    Io(i32),
    Signal,
    Exit(Pid),
}

fn dispatch_events(vm: &mut VmThread, hv: Value, events: &[(u64, i32)]) -> PyResult<bool> {
    let cell = host::reactor(&hv);
    let mut ran = false;
    for &(token, bits) in events {
        if host::exit_requested(vm) {
            break;
        }
        let (callback, frame, step) = {
            let borrow = cell.borrow();
            let reactor = borrow.as_ref().expect("reactor");
            let Some(watch) = reactor.watches.get(&token) else { continue };
            let step = match &watch.target {
                Target::Fd { events, .. } => {
                    let wanted = bits & (events | HANGUP | ERROR);
                    if wanted == 0 || bits & EXITED != 0 {
                        continue;
                    }
                    Step::Io(wanted)
                }
                Target::Async { .. } => Step::Signal,
                Target::Exit { pid } => Step::Exit(*pid),
            };
            (watch.callback, watch.frame, step)
        };
        let report = match step {
            Step::Io(bits) => Report::Io(bits),
            Step::Signal => Report::Signal,
            Step::Exit(pid) => {
                let mut borrow = cell.borrow_mut();
                let reactor = borrow.as_mut().expect("reactor");
                match exits_reap(reactor, pid, token) {
                    Some(status) => Report::Exit(status),
                    None => continue,
                }
            }
        };
        ran = true;
        abi::rooted(vm, 3, |vm, roots| {
            roots.set(0, callback);
            roots.set(2, frame);
            let argument = match &report {
                Report::Io(bits) => int_value(i64::from(*bits)),
                Report::Signal => Value::UNDEFINED,
                Report::Exit(status) => exit_value(&mut vm.rt, status)?,
            };
            roots.set(1, argument);
            host::run_io_callback(vm, hv, frame, callback, argument)
        })?;
    }
    Ok(ran)
}

/// Reaps an exited child and drops its watch, or re-arms the source when the exit won the
/// race with the reaper. `None` when there is nothing to run yet.
fn exits_reap(reactor: &mut Reactor, pid: Pid, token: u64) -> Option<ExitStatus> {
    match exits::reap(pid, false) {
        Some(status) => {
            reactor.remove(token);
            Some(status)
        }
        None => {
            let rearmed = reactor.exits.as_mut().map(|exits| exits.rearm_exit(pid, token));
            if let Some(Ok(ExitWatch::AlreadyExited)) = rearmed {
                reactor.sink.push(token, EXITED);
            }
            None
        }
    }
}
