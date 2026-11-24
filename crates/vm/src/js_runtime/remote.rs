//! Native tasks any OS thread posts to a JS host (Node-API's posted finalizers, `JSCallback`s
//! with `threadsafe`).
//!
//! A [`Remote`] is the `Send + Sync` half of a task queue: boxed Rust closures and the waker of
//! the owner's libuv loop (ADR 0202). Foreign threads never touch a `Value`; they push a
//! closure and wake the loop. The owner host keeps [`RemoteSource`], and every checkpoint runs
//! the queued closures in posting order, each followed by the jobs it queued.
//!
//! Posting does not keep the host alive: whoever expects a task holds host work
//! ([`hold_work`]) until it ran, as a referenced libuv handle would.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use abi::Value;
use objects::PyResult;

use super::event_loop::Waker;
use super::host;
use crate::VmThread;

/// A closure run on the owner's JS thread. Its errors are uncaught errors of the host.
pub type RemoteTask = Box<dyn FnOnce(&mut VmThread) -> PyResult<()> + Send>;

/// The thread-safe side of a host's remote queue.
pub struct Remote {
    tasks: Mutex<VecDeque<RemoteTask>>,
    waker: Arc<Waker>,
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
        self.waker.wake();
        true
    }

    fn pop(&self) -> Option<RemoteTask> {
        self.tasks.lock().expect("remote task queue").pop_front()
    }

    fn is_empty(&self) -> bool {
        self.tasks.lock().expect("remote task queue").is_empty()
    }
}

/// The owner side of a remote queue.
pub(super) struct RemoteSource {
    remote: Arc<Remote>,
}

impl RemoteSource {
    /// Whether tasks wait.
    pub(super) fn has_tasks(&self) -> bool {
        !self.remote.is_empty()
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
/// `OSError` when the thread's libuv loop cannot be made; allocation failures of the host.
pub fn remote(vm: &mut VmThread) -> PyResult<Arc<Remote>> {
    let hv = host::host_value(vm)?;
    if let Some(source) = host::remote_source(&hv).borrow().as_ref() {
        return Ok(Arc::clone(&source.remote));
    }
    let waker = host::waker(vm)?;
    let remote = Arc::new(Remote { tasks: Mutex::new(VecDeque::new()), waker, closed: AtomicBool::new(false) });
    *host::remote_source(&hv).borrow_mut() = Some(RemoteSource { remote: Arc::clone(&remote) });
    host::attach_running(vm)?;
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
    let task = host::remote_source(&hv).borrow().as_ref().and_then(|source| source.remote.pop());
    let Some(task) = task else { return Ok(false) };
    if task(vm).is_err() {
        host::report_pending_uncaught(vm)?;
    }
    Ok(true)
}
