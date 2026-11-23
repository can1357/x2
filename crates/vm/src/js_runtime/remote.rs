//! Native tasks any OS thread posts to a JS host (Node-API's posted finalizers), and the
//! native event loop a host drives (Node-API's libuv loop).
//!
//! A [`Remote`] is the `Send + Sync` half of a task queue: boxed Rust closures and the writing
//! end of a socket pair. Foreign threads never touch a `Value`; they push a closure and write
//! one byte. The owner host keeps the reading end ([`RemoteSource`]) as an unreferenced
//! reactor watch (ADR 0185), so a post wakes its loop, and every checkpoint runs the queued
//! closures in posting order, each followed by the jobs it queued.
//!
//! Posting does not keep the host alive: whoever expects a task holds host work
//! ([`hold_work`]) until it ran, as a referenced libuv handle would.
//!
//! A [`LoopDriver`] is a native event loop the host drives: its descriptor is another
//! unreferenced reactor watch, its next timer bounds the host's wait, it keeps the host alive
//! while it has live handles, and it runs (non-blocking) once per host turn after the
//! reactor's callbacks, as libuv's poll phase runs in Node.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use abi::Value;
use objects::PyResult;

use super::host;
use crate::VmThread;

/// A closure run on the owner's JS thread. Its errors are uncaught errors of the host.
pub type RemoteTask = Box<dyn FnOnce(&mut VmThread) -> PyResult<()> + Send>;

/// The thread-safe side of a host's remote queue.
pub struct Remote {
    tasks: Mutex<VecDeque<RemoteTask>>,
    writer: UnixStream,
    /// Set when the owner host is gone: posts are refused.
    closed: AtomicBool,
}

impl Remote {
    /// Queues `task` for the owner thread and wakes it. `false` (the task dropped unrun) once
    /// the owner's host is gone.
    pub fn post(&self, task: RemoteTask) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        self.tasks.lock().expect("remote task queue").push_back(task);
        self.wake();
        true
    }

    /// Wakes the owner without a task (it re-checks its queues).
    pub fn wake(&self) {
        loop {
            // SAFETY: the socket and its one-byte payload are live.
            let sent = unsafe {
                libc::send(self.writer.as_raw_fd(), b"\x01".as_ptr().cast(), 1, send_flags())
            };
            // A full socket is readable already; only an interrupted send retries.
            if sent >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return;
            }
        }
    }

    fn pop(&self) -> Option<RemoteTask> {
        self.tasks.lock().expect("remote task queue").pop_front()
    }

    fn is_empty(&self) -> bool {
        self.tasks.lock().expect("remote task queue").is_empty()
    }
}

#[cfg(target_os = "linux")]
const fn send_flags() -> libc::c_int {
    libc::MSG_NOSIGNAL
}

#[cfg(not(target_os = "linux"))]
const fn send_flags() -> libc::c_int {
    0
}

/// The owner side: the reading end and the asyncio loop it is registered with.
pub(super) struct RemoteSource {
    remote: Arc<Remote>,
    reader: UnixStream,
}

impl RemoteSource {
    fn new() -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        writer.set_nonblocking(true)?;
        #[cfg(target_os = "macos")]
        {
            let one: libc::c_int = 1;
            // SAFETY: a valid socket and option value; writes to a closed peer then fail with
            // EPIPE instead of raising SIGPIPE.
            unsafe {
                libc::setsockopt(
                    writer.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&raw const one).cast(),
                    size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
        }
        Ok(Self {
            remote: Arc::new(Remote {
                tasks: Mutex::new(VecDeque::new()),
                writer,
                closed: AtomicBool::new(false),
            }),
            reader,
        })
    }

    /// Whether tasks wait.
    pub(super) fn has_tasks(&self) -> bool {
        !self.remote.is_empty()
    }

    /// The descriptor the native loop polls.
    pub(super) fn fd(&self) -> RawFd {
        self.reader.as_raw_fd()
    }

    fn consume_wake(&self) {
        let mut reader = &self.reader;
        let mut buffer = [0; 256];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

impl Drop for RemoteSource {
    fn drop(&mut self) {
        self.remote.closed.store(true, Ordering::Release);
        // Tasks still queued are dropped unrun with the last `Arc`.
    }
}

/// This thread's remote queue, created on first use.
///
/// # Errors
/// `OSError` when the socket pair cannot be made; allocation failures of the host.
pub fn remote(vm: &mut VmThread) -> PyResult<Arc<Remote>> {
    let hv = host::host_value(vm)?;
    let cell = host::remote_source(&hv);
    if let Some(source) = cell.borrow().as_ref() {
        return Ok(Arc::clone(&source.remote));
    }
    let source = RemoteSource::new()
        .map_err(|error| vm.rt.raise(objects::Exc::OSError, format_args!("remote task queue: {error}")))?;
    let remote = Arc::clone(&source.remote);
    let fd = source.fd();
    *cell.borrow_mut() = Some(source);
    super::reactor::watch_native(vm, fd)?;
    Ok(remote)
}

/// Keeps this thread's host alive until a matching [`release_work`] (a pending remote task).
///
/// # Errors
/// Allocation failures of the host; `OverflowError` past `u32::MAX` holds.
pub fn hold_work(vm: &mut VmThread) -> PyResult<()> {
    host::add_external_work(vm, true)
}

/// Releases a [`hold_work`].
///
/// # Errors
/// `SystemError` for an unbalanced release.
pub fn release_work(vm: &mut VmThread) -> PyResult<()> {
    host::add_external_work(vm, false)
}

/// Runs the next queued task of the host `hv`; `false` when none was queued.
pub(super) fn run_next(vm: &mut VmThread, hv: Value) -> PyResult<bool> {
    let task = {
        let cell = host::remote_source(&hv);
        let borrow = cell.borrow();
        let Some(source) = borrow.as_ref() else { return Ok(false) };
        source.consume_wake();
        source.remote.pop()
    };
    let Some(task) = task else { return Ok(false) };
    if task(vm).is_err() {
        host::report_pending_uncaught(vm)?;
    }
    Ok(true)
}

/// A native event loop the host drives (see the module documentation). Every function reads
/// the calling thread's loop.
pub struct LoopDriver {
    /// The descriptor that becomes readable when the loop has events.
    pub fd: fn() -> RawFd,
    /// How long until the loop's next timer is due (`None`: no timer).
    pub timeout: fn() -> Option<Duration>,
    /// Whether the loop has referenced active handles or requests (keeps the host alive).
    pub alive: fn() -> bool,
    /// Runs the loop once without blocking. Never called re-entrantly.
    pub run: fn(&mut VmThread) -> PyResult<()>,
}

/// Makes this thread's host drive `driver`.
///
/// # Errors
/// Allocation failures of the host; uncatchable exceptions registering with a running
/// asyncio loop.
pub fn set_loop_driver(vm: &mut VmThread, driver: &'static LoopDriver) -> PyResult<()> {
    let hv = host::host_value(vm)?;
    host::set_driver(&hv, driver);
    super::reactor::watch_native(vm, (driver.fd)())?;
    Ok(())
}
