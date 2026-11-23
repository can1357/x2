//! Linux dispatch of filesystem requests onto libuv's native thread pool.
//!
//! Linux has no OS-managed work queue, so requests go to the C thread pool of the vendored
//! libuv through `uv_queue_work`; no interpreter-side pool exists. A pool thread runs
//! [`execute_work`] and parks the [`FinishedWork`] in the request; libuv then signals its loop,
//! whose epoll descriptor ([`backend_fd`]) becomes readable. A host waiting on that descriptor
//! calls [`reap`], whose non-blocking `uv_run` runs the completion callbacks: each hands its
//! result to [`post_work`] and frees the request. Results are thus delivered at libuv's own
//! completion event, and no request outlives the `uv_run` that published it.
//!
//! One process-wide loop serves every host, behind a mutex whose holders only queue work or
//! run the loop without waiting; whichever host reaps publishes every finished request to its
//! owner's queue. The loop is never closed: pool threads post finished requests to it after
//! their host may be gone, and process teardown reclaims it.
//!
//! Ownership: [`dispatch`] boxes the [`Work`] into the request's `data`; the work callback
//! takes it out exactly once and replaces it with the boxed [`FinishedWork`], or with null when
//! the owning host has already dropped its completion source (the result is freed right
//! there). The completion callback takes whatever `data` then holds, so a payload is freed
//! exactly once. Nothing cancels requests: a dropped host abandons its in-flight ones without
//! waiting.

use std::ffi::c_int;
use std::io;
use std::os::fd::RawFd;
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

use libuv_sys2 as uv;

use super::{FinishedWork, Work, execute_work, post_work};

/// The process-wide libuv loop, created by the first successful [`initialize`].
static LOOP: Mutex<Option<Loop>> = Mutex::new(None);

/// The loop's epoll descriptor once it exists, else -1; valid for the rest of the process.
static BACKEND_FD: AtomicI32 = AtomicI32::new(-1);

/// Requests queued but whose system calls have not returned yet.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// An initialised loop at a stable heap address (libuv keeps pointers into it).
struct Loop {
    raw: Box<uv::uv_loop_t>,
    armed: bool,
}

// SAFETY: the loop is only used while `LOOP` is locked; libuv ties a loop to no thread, and
// pool threads reach it only through its internally locked work queue and async handle.
unsafe impl Send for Loop {}

impl Loop {
    fn new() -> io::Result<Self> {
        let mut raw = Box::<uv::uv_loop_t>::new_uninit();
        // SAFETY: `raw` is writable storage for a loop that is never moved afterwards.
        let status = unsafe { uv::uv_loop_init(raw.as_mut_ptr()) };
        if status < 0 {
            return Err(uv_error(status));
        }
        // SAFETY: `uv_loop_init` succeeded, so the loop is initialised.
        Ok(Self { raw: unsafe { raw.assume_init() }, armed: false })
    }

    fn as_ptr(&mut self) -> *mut uv::uv_loop_t {
        &raw mut *self.raw
    }
}

/// libuv reports failures as negated `errno` values on Unix.
fn uv_error(status: c_int) -> io::Error {
    io::Error::from_raw_os_error(-status)
}

/// The loop, created on first use; a failed creation is retried by the next call.
fn initialized(guard: &mut MutexGuard<'static, Option<Loop>>) -> io::Result<*mut uv::uv_loop_t> {
    if let Some(loop_) = guard.as_mut() {
        return Ok(loop_.as_ptr());
    }
    let loop_ = guard.insert(Loop::new()?);
    // SAFETY: the loop is initialised.
    BACKEND_FD.store(unsafe { uv::uv_backend_fd(loop_.as_ptr()) }, Ordering::Release);
    Ok(loop_.as_ptr())
}

/// Creates the process-wide loop if needed, so that [`backend_fd`] is available before any
/// request is queued.
///
/// # Errors
/// `uv_loop_init`'s error (such as `EMFILE`); a later call tries again.
pub(super) fn initialize() -> io::Result<()> {
    initialized(&mut LOOP.lock().unwrap_or_else(PoisonError::into_inner))?;
    Ok(())
}

/// The descriptor that becomes readable when libuv has finished requests to [`reap`]; `None`
/// until [`initialize`] succeeded. Never creates the loop.
pub(in crate::js_runtime) fn backend_fd() -> Option<RawFd> {
    let fd = BACKEND_FD.load(Ordering::Acquire);
    (fd >= 0).then_some(fd)
}

/// Whether a pool thread may still be running or about to run a system call; process exit
/// waits for those (libuv joins its pool in a destructor).
pub(in crate::js_runtime) fn has_in_flight() -> bool {
    IN_FLIGHT.load(Ordering::Acquire) != 0
}

/// Queues `work` on libuv's thread pool, creating the loop if needed.
///
/// # Errors
/// As [`initialize`]. `work` has then been dropped and will never run.
pub(super) fn dispatch(work: Work) -> io::Result<()> {
    let mut guard = LOOP.lock().unwrap_or_else(PoisonError::into_inner);
    let loop_ = initialized(&mut guard)?;
    // SAFETY: `uv_work_t` is a C struct of pointers and integers, all valid when zero.
    let request = Box::into_raw(unsafe { Box::<uv::uv_work_t>::new_zeroed().assume_init() });
    // SAFETY: `request` is a live, exclusively owned allocation.
    unsafe { (*request).data = Box::into_raw(Box::new(work)).cast() };
    IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
    // SAFETY: the loop is initialised and locked; on success libuv owns `request` until
    // `finish` runs on this loop.
    let status = unsafe { uv::uv_queue_work(loop_, request, Some(run), Some(finish)) };
    if status < 0 {
        IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        // SAFETY: libuv rejected the request, so both boxes are still exclusively ours.
        unsafe {
            drop(Box::from_raw((*request).data.cast::<Work>()));
            drop(Box::from_raw(request));
        }
        return Err(uv_error(status));
    }
    let state = guard.as_mut().expect("initialized loop");
    if !state.armed {
        state.armed = true;
        // SAFETY: the mutex owns the live loop. The first nonblocking turn installs the
        // internal async handle's epoll registration; loop initialization alone does not.
        unsafe { uv::uv_run(loop_, uv::uv_run_mode_UV_RUN_NOWAIT) };
    }
    Ok(())
}

/// Publishes every request libuv has finished to its owner and frees the requests. Never
/// waits: when another thread holds the loop, that thread is running the same callbacks.
pub(super) fn reap() {
    let mut guard = match LOOP.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };
    if let Some(loop_) = guard.as_mut() {
        // SAFETY: the loop is initialised and exclusively borrowed under `LOOP`.
        unsafe { uv::uv_run(loop_.as_ptr(), uv::uv_run_mode_UV_RUN_NOWAIT) };
    }
}

/// libuv's work callback, on a pool thread.
unsafe extern "C" fn run(request: *mut uv::uv_work_t) {
    // SAFETY: libuv calls this at most once per request, while it owns the record, and only
    // when the request was not cancelled, so `data` still holds the boxed `Work`.
    let data = unsafe { &mut (*request).data };
    // SAFETY: as above.
    let work = unsafe { Box::from_raw(ptr::replace(data, ptr::null_mut()).cast::<Work>()) };
    let finished = execute_work(*work);
    if !finished.is_abandoned() {
        *data = Box::into_raw(Box::new(finished)).cast();
    }
    IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
}

/// libuv's completion callback, on the thread running [`reap`] under `LOOP`.
unsafe extern "C" fn finish(request: *mut uv::uv_work_t, status: c_int) {
    // SAFETY: libuv returns the record exactly once, after `run` returned or instead of it.
    let request = unsafe { Box::from_raw(request) };
    if status == uv::uv_errno_t_UV_ECANCELED {
        IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        // SAFETY: a cancelled request never ran, so its `Work` is still boxed here.
        drop(unsafe { Box::from_raw(request.data.cast::<Work>()) });
    } else if !request.data.is_null() {
        // SAFETY: `run` stored this boxed `FinishedWork` and nothing else took it.
        post_work(*unsafe { Box::from_raw(request.data.cast::<FinishedWork>()) });
    }
}
