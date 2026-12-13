//! Filesystem requests on libuv's thread pool, completed on the requesting host's loop
//! (macOS and Linux; ADR 0202).
//!
//! Filesystem metadata and pathname operations have no portable kernel completion API, so
//! requests go to the C thread pool of the vendored libuv through `uv_queue_work` on the host's
//! own loop; no interpreter-side pool exists. One allocation carries a request: the libuv
//! record and the job's [`Slot`]. A pool thread runs [`execute_work`] and parks the
//! [`FinishedWork`] in the slot; libuv then signals the loop, and the host's next loop turn
//! runs [`finish`], which hands the result to [`post_work`] and frees the allocation. Results
//! are thus delivered at libuv's own completion event, on the owner thread.
//!
//! Ownership: [`dispatch`] moves the [`Work`] into the slot; the work callback takes it out
//! exactly once and leaves the finished work, or nothing when the owning host has already
//! dropped its completion source (the result is freed right there). The completion callback
//! frees the allocation with whatever the slot then holds, so a payload is freed exactly
//! once. Nothing cancels requests: a dropped host abandons its in-flight ones without
//! waiting, and a loop with requests in flight is never closed.

use std::ffi::c_int;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};

use libuv_sys2 as uv;

use super::{FinishedWork, Work, execute_work, post_work};
use crate::js_runtime::event_loop::{Loop, uv_error};

/// Requests queued but whose system calls have not returned yet.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Whether a pool thread may still be running or about to run a system call; process exit
/// waits for those (libuv joins its pool in a destructor).
pub(in crate::js_runtime) fn has_in_flight() -> bool {
    IN_FLIGHT.load(Ordering::Acquire) != 0
}

/// A request: libuv's record first, so libuv's pointer to it is the allocation's.
#[repr(C)]
struct Request {
    record: uv::uv_work_t,
    slot: Slot,
}

/// What a request holds: its job until a pool thread runs it, then its result.
enum Slot {
    Queued(Work),
    Finished(FinishedWork),
    Empty,
}

/// Queues `work` on libuv's thread pool; its result reaches the host at a turn of
/// `event_loop`, the calling thread's loop.
///
/// # Errors
/// `uv_queue_work`'s. `work` has then been dropped and will never run.
pub(super) fn dispatch(event_loop: Loop, work: Work) -> io::Result<()> {
    // SAFETY: libuv's record is a C struct of pointers, integers and optional function
    // pointers, all valid when zero, as `uv_queue_work` expects it.
    let request = Box::into_raw(Box::new(Request { record: unsafe { core::mem::zeroed() }, slot: Slot::Queued(work) }));
    IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
    // SAFETY: the owner thread's live loop; on success libuv owns `request` until `finish`
    // runs on it.
    let status = unsafe { uv::uv_queue_work(event_loop.as_ptr(), &raw mut (*request).record, Some(run), Some(finish)) };
    if status < 0 {
        IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        // SAFETY: libuv rejected the request, so the allocation is still exclusively ours.
        drop(unsafe { Box::from_raw(request) });
        return Err(uv_error(status));
    }
    Ok(())
}

/// libuv's work callback, on a pool thread.
unsafe extern "C" fn run(record: *mut uv::uv_work_t) {
    // SAFETY: libuv calls this at most once per request, while it owns the record, which is
    // the first field of a `Request` (`repr(C)`); the owner thread does not touch the slot
    // until `finish`.
    let slot = unsafe { &mut (*record.cast::<Request>()).slot };
    let Slot::Queued(work) = core::mem::replace(slot, Slot::Empty) else {
        unreachable!("libuv runs a request once, before its completion");
    };
    let finished = execute_work(work);
    if !finished.is_abandoned() {
        *slot = Slot::Finished(finished);
    }
    IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
}

/// libuv's completion callback, in a turn of the owner's loop.
unsafe extern "C" fn finish(record: *mut uv::uv_work_t, status: c_int) {
    // SAFETY: libuv returns the record exactly once, after `run` returned or instead of it;
    // it is the first field of the `Request` `dispatch` allocated.
    let request = unsafe { Box::from_raw(record.cast::<Request>()) };
    match request.slot {
        Slot::Queued(_) if status == uv::uv_errno_t_UV_ECANCELED => {
            IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        }
        Slot::Finished(finished) => post_work(finished),
        _ => {}
    }
}
