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

/// How many [`rooted`] slots live on the stack; larger requests use the heap.
const INLINE: usize = 16;

/// Runs `body` with `len` value slots, initially `None`, that the collector treats as roots
/// for the duration of the call. Use it to collect the items of a tuple being built from
/// freshly allocated values, or to keep copied arguments alive while they are bound.
pub fn rooted<C: ThreadContext, R>(
    cx: &mut C,
    len: usize,
    body: impl FnOnce(&mut C, &mut [Value]) -> PyResult<R>,
) -> PyResult<R> {
    // Up to `INLINE` slots live in this frame (keyword calls bind through here on every
    // call): no heap allocation for the common sizes.
    let mut inline = [Value::NONE; INLINE];
    let mut heap = Vec::new();
    let slots: &mut [Value] = if len <= INLINE {
        &mut inline[..len]
    } else {
        heap.resize(len, Value::NONE);
        &mut heap
    };
    let mut range = RootRange::new(slots.as_ptr(), len);
    // SAFETY: `range` stays on this frame, unmoved, until it is unlinked below, and the
    // storage behind `slots` (this frame's array or the vector) is never moved or resized
    // while linked.
    unsafe { cx.thread().link_roots(&raw mut range) };
    let result = body(cx, slots);
    // SAFETY: linked above.
    unsafe { cx.thread().unlink_roots(&raw mut range) };
    result
}
