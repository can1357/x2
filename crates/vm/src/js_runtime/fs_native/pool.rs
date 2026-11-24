//! Filesystem requests on libuv's thread pool, completed on the requesting host's loop
//! (macOS and Linux; ADR 0202).
//!
//! Filesystem metadata and pathname operations have no portable kernel completion API, so
//! requests go to the C thread pool of the vendored libuv through `uv_queue_work` on the host's
//! own loop; no interpreter-side pool exists. A pool thread runs [`execute_work`] and parks the
//! [`FinishedWork`] in the request; libuv then signals the loop, and the host's next loop turn
//! runs [`finish`], which hands the result to [`post_work`] and frees the request. Results are
//! thus delivered at libuv's own completion event, on the owner thread.
//!
//! Ownership: [`dispatch`] boxes the [`Work`] into the request's `data`; the work callback
//! takes it out exactly once and replaces it with the boxed [`FinishedWork`], or with null when
//! the owning host has already dropped its completion source (the result is freed right
//! there). The completion callback takes whatever `data` then holds, so a payload is freed
//! exactly once. Nothing cancels requests: a dropped host abandons its in-flight ones without
//! waiting, and a loop with requests in flight is never closed.

use std::ffi::c_int;
use std::io;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

use libuv_sys2 as uv;

use super::{FinishedWork, Work, execute_work, post_work};
use crate::js_runtime::event_loop::{Loop, new_record, uv_error};

/// Requests queued but whose system calls have not returned yet.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Whether a pool thread may still be running or about to run a system call; process exit
/// waits for those (libuv joins its pool in a destructor).
pub(in crate::js_runtime) fn has_in_flight() -> bool {
    IN_FLIGHT.load(Ordering::Acquire) != 0
}

/// Queues `work` on libuv's thread pool; its result reaches the host at a turn of
/// `event_loop`, the calling thread's loop.
///
/// # Errors
/// `uv_queue_work`'s. `work` has then been dropped and will never run.
pub(super) fn dispatch(event_loop: Loop, work: Work) -> io::Result<()> {
    let request = new_record::<uv::uv_work_t>();
    // SAFETY: `request` is a live, exclusively owned allocation.
    unsafe { (*request).data = Box::into_raw(Box::new(work)).cast() };
    IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
    // SAFETY: the owner thread's live loop; on success libuv owns `request` until `finish`
    // runs on it.
    let status = unsafe { uv::uv_queue_work(event_loop.as_ptr(), request, Some(run), Some(finish)) };
    if status < 0 {
        IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        // SAFETY: libuv rejected the request, so both boxes are still exclusively ours.
        unsafe {
            drop(Box::from_raw((*request).data.cast::<Work>()));
            drop(Box::from_raw(request));
        }
        return Err(uv_error(status));
    }
    Ok(())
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

/// libuv's completion callback, in a turn of the owner's loop.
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
