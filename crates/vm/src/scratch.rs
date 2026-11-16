//! Rooted scratch slots for Rust code that holds several fresh values at once (G1).

use abi::{RootRange, Thread, Value};
use objects::{PyResult, Rt};

use crate::state::VmThread;

/// A context that owns the running thread: the runtime or the whole interpreter state.
pub trait ThreadContext {
    /// The thread whose extra-root list the scratch slots join.
    fn thread(&mut self) -> &mut Thread;
}

impl ThreadContext for Rt {
    fn thread(&mut self) -> &mut Thread {
        &mut self.th
    }
}

impl ThreadContext for VmThread {
    fn thread(&mut self) -> &mut Thread {
        &mut self.rt.th
    }
}

/// Runs `body` with `len` value slots, initially `None`, that the collector treats as roots
/// for the duration of the call. Use it to collect the items of a tuple being built from
/// freshly allocated values, or to keep copied arguments alive while they are bound.
pub fn rooted<C: ThreadContext, R>(
    cx: &mut C,
    len: usize,
    body: impl FnOnce(&mut C, &mut [Value]) -> PyResult<R>,
) -> PyResult<R> {
    let mut slots = vec![Value::NONE; len];
    let mut range = RootRange::new(slots.as_ptr(), len);
    // SAFETY: `range` stays on this frame, unmoved, until it is unlinked below, and `slots`
    // is never resized while linked.
    unsafe { cx.thread().link_roots(&raw mut range) };
    let result = body(cx, &mut slots);
    // SAFETY: linked above.
    unsafe { cx.thread().unlink_roots(&raw mut range) };
    result
}
