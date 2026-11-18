//! [`Thread`]: the per-thread interpreter state that handlers and the collector read.

use core::ptr::{null, null_mut};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::ins::Ins;
use crate::value::Value;

/// A run of `Value`s in Rust-owned memory that the collector scans as roots (G1).
///
/// Nodes form an intrusive doubly linked list headed by [`Thread::extra_roots`]. A node must
/// stay at a fixed address while linked: a local guarded by a scope, or a boxed node for
/// long-lived registrations. Whoever reallocates the covered memory calls [`Self::set`].
#[repr(C)]
#[derive(Debug)]
pub struct RootRange {
    next: *mut Self,
    prev: *mut Self,
    start: *const Value,
    len: usize,
}

impl RootRange {
    /// An unlinked node covering `len` values from `start`.
    #[inline]
    pub const fn new(start: *const Value, len: usize) -> Self {
        Self {
            next: null_mut(),
            prev: null_mut(),
            start,
            len,
        }
    }

    /// Points the node at a new run, after the covered memory moved or resized.
    #[inline]
    pub const fn set(&mut self, start: *const Value, len: usize) {
        self.start = start;
        self.len = len;
    }

    /// First covered value.
    #[inline]
    pub const fn start(&self) -> *const Value {
        self.start
    }

    /// Number of covered values.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// True when the node covers no values.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The next linked node, or null at the end of the list.
    #[inline]
    pub const fn next(&self) -> *mut Self {
        self.next
    }
}

/// Per-thread interpreter state shared by handlers, slow paths and the collector.
///
/// `#[repr(C)]` with the hottest fields first, so the field offsets are stable for
/// hand-written assembly and a future JIT.
///
/// **Cold state.** The `vm` crate keeps everything else per thread (its heap handle, module
/// table, recursion bookkeeping for `sys`, profiling hooks, …) in its own `#[repr(C)]` struct
/// whose *first field* is this `Thread`. Every `*mut Thread` the vm hands to handlers, slow
/// paths and other crates points at the start of that struct, so the vm recovers its state
/// with a pointer cast and no extra load. Crates below `vm` see only `Thread`.
#[repr(C)]
#[derive(Debug)]
pub struct Thread {
    /// Start of the current instruction, saved before any call that can allocate, raise or
    /// run Python (D2). Traceback and unwinder input.
    pub pc: *const Ins,
    /// `BASE` of the running frame, saved together with `pc` (D2).
    pub base: *mut Value,
    /// Nonzero when a safepoint has work: GC request, pending signal or async exception.
    /// Checked on every backward jump (D5); see [`Self::POLL_GC`].
    pub poll: AtomicU32,
    /// Number of Python frames on the value stack: incremented by every frame push
    /// (a call, a Rust-to-Python entry, a generator resume), decremented by every frame pop. `RecursionError` is raised above
    /// `recursion_limit`.
    pub depth: u32,
    /// The pending exception while a helper returns `Value::ERR`; `None` otherwise. A GC
    /// root.
    pub exc: Value,
    /// First slot of the value stack.
    pub stack_start: *mut Value,
    /// One past the last usable slot; the guard page starts here. `ENTER` checks against it.
    pub stack_end: *mut Value,
    /// Highest slot any frame has used. The collector refills `[top, high_water)` with
    /// `None` after scanning (F1).
    pub high_water: *mut Value,
    /// Limit for `depth`, from `sys.setrecursionlimit`.
    pub recursion_limit: u32,
    extra_roots: *mut RootRange,
}

impl Thread {
    /// [`Self::poll`] bit: the collector asked for a safepoint.
    pub const POLL_GC: u32 = 1 << 0;
    /// [`Self::poll`] bit: a signal handler ran and Python handlers must run.
    pub const POLL_SIGNAL: u32 = 1 << 1;
    /// [`Self::poll`] bit: an asynchronous exception was delivered to this thread.
    pub const POLL_ASYNC_EXC: u32 = 1 << 2;
    /// [`Self::poll`] bit: the work [`Self::POLL_WEAKREF`] requested must not wait for JIT
    /// trace code to leave.
    ///
    /// It has waited through further collections (the vm's `QUEUES_DUE_COLLECTIONS`), or
    /// another thread queued a C-API pending call. Trace code leaves for it (it is in
    /// [`Self::TRACE_POLL_BITS`]); the service is `POLL_WEAKREF`'s.
    pub const POLL_QUEUES_DUE: u32 = 1 << 3;
    /// [`Self::poll`] bit: requests the "collector queues" service (Phase 7,
    /// `docs/contracts/gc.md`): queued weak-reference callbacks run first, then finalizers.
    ///
    /// Outside [`Self::TRACE_POLL_BITS`]: JIT trace code does not leave for it, since when a
    /// collection queues work depends on the allocator's schedule, not on the program; the
    /// work runs at the interpreter's next poll or the trace's next exit.
    pub const POLL_WEAKREF: u32 = 1 << 8;
    /// [`Self::poll`] bit: a collection finished and its statistics await the collection hook.
    pub const POLL_COLLECTED: u32 = 1 << 4;
    /// [`Self::poll`] bit: another thread has waited a switch interval for the GIL; the
    /// holder hands it over at this safepoint (docs/design/threads.md §4.3).
    pub const POLL_GIL: u32 = 1 << 5;
    /// [`Self::poll`] bit: `sys.remote_exec` posted a script for the main thread, which runs
    /// it at its next eval-breaker check (ADR 0122); blocking calls are not interrupted.
    pub const POLL_REMOTE: u32 = 1 << 6;
    /// The poll bits JIT trace code leaves for: every bit but [`Self::POLL_WEAKREF`].
    ///
    /// They are the low byte of [`Self::poll`], which a loop trace's `POLL` and its fast
    /// exit blocks load (docs/contracts/jit.md §10.5 "Determinism").
    pub const TRACE_POLL_BITS: u32 = 0xff;
    /// CPython's default recursion limit.
    pub const DEFAULT_RECURSION_LIMIT: u32 = 1000;

    /// A thread whose value stack is `[stack_start, stack_end)`, with no frame running.
    pub const fn new(stack_start: *mut Value, stack_end: *mut Value) -> Self {
        Self {
            pc: null(),
            base: stack_start,
            poll: AtomicU32::new(0),
            depth: 0,
            exc: Value::NONE,
            stack_start,
            stack_end,
            high_water: stack_start,
            recursion_limit: Self::DEFAULT_RECURSION_LIMIT,
            extra_roots: null_mut(),
        }
    }

    /// Sets poll bits; callable from signal handlers and other threads.
    #[inline]
    pub fn request_poll(&self, bits: u32) {
        self.poll.fetch_or(bits, Ordering::Relaxed);
    }

    /// The poll bits currently set: the one load a backward jump performs (D5).
    #[inline(always)]
    pub fn pending_poll(&self) -> u32 {
        self.poll.load(Ordering::Relaxed)
    }

    /// Clears poll bits once their work is done.
    #[inline]
    pub fn clear_poll(&self, bits: u32) {
        self.poll.fetch_and(!bits, Ordering::Relaxed);
    }

    /// Head of the extra-root list, or null.
    #[inline]
    pub const fn extra_roots(&self) -> *mut RootRange {
        self.extra_roots
    }

    /// Exchanges the fields that belong to the thread running Python with `saved`: every
    /// field except `poll` and `recursion_limit`, which are the interpreter's. A GIL hand-off
    /// stores the outgoing thread's fields in its saved copy and installs the incoming one's
    /// (docs/design/threads.md §3.4).
    pub const fn swap_thread_part(&mut self, saved: &mut Self) {
        core::mem::swap(&mut self.pc, &mut saved.pc);
        core::mem::swap(&mut self.base, &mut saved.base);
        core::mem::swap(&mut self.depth, &mut saved.depth);
        core::mem::swap(&mut self.exc, &mut saved.exc);
        core::mem::swap(&mut self.stack_start, &mut saved.stack_start);
        core::mem::swap(&mut self.stack_end, &mut saved.stack_end);
        core::mem::swap(&mut self.high_water, &mut saved.high_water);
        core::mem::swap(&mut self.extra_roots, &mut saved.extra_roots);
    }

    /// Links `range` at the head of the extra-root list.
    ///
    /// # Safety
    /// `range` is valid, not linked into any list, and stays at its address until
    /// [`Self::unlink_roots`] removes it.
    pub const unsafe fn link_roots(&mut self, range: *mut RootRange) {
        // SAFETY: the caller guarantees `range` is valid and unlinked; the current head, if
        // any, is a linked node and therefore valid.
        unsafe {
            (*range).prev = null_mut();
            (*range).next = self.extra_roots;
            if !self.extra_roots.is_null() {
                (*self.extra_roots).prev = range;
            }
        }
        self.extra_roots = range;
    }

    /// Removes `range` from the extra-root list.
    ///
    /// # Safety
    /// `range` is currently linked into this thread's list.
    pub const unsafe fn unlink_roots(&mut self, range: *mut RootRange) {
        // SAFETY: `range` and its neighbours are linked nodes of this list, hence valid.
        unsafe {
            let (prev, next) = ((*range).prev, (*range).next);
            if prev.is_null() {
                self.extra_roots = next;
            } else {
                (*prev).next = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
            (*range).prev = null_mut();
            (*range).next = null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::null_mut;

    use super::{RootRange, Thread};
    use crate::value::Value;

    fn linked(th: &Thread) -> Vec<usize> {
        let mut lens = Vec::new();
        let mut node = th.extra_roots();
        while !node.is_null() {
            // SAFETY: every node reachable from the head is linked and alive in the test.
            let range = unsafe { &*node };
            lens.push(range.len());
            node = range.next();
        }
        lens
    }

    #[test]
    fn new_thread_has_an_empty_stack() {
        let mut stack = [Value::NONE; 4];
        let span = stack.as_mut_ptr_range();
        let th = Thread::new(span.start, span.end);
        assert_eq!((th.base, th.high_water), (span.start, span.start));
        assert_eq!(th.stack_end, span.end);
        assert!(th.pc.is_null() && th.extra_roots().is_null());
        assert_eq!((th.depth, th.pending_poll()), (0, 0));
        assert_eq!(th.exc, Value::NONE);
    }

    #[test]
    fn poll_bits_set_and_clear_independently() {
        let th = Thread::new(null_mut(), null_mut());
        th.request_poll(Thread::POLL_GC);
        th.request_poll(Thread::POLL_SIGNAL);
        assert_eq!(th.pending_poll(), Thread::POLL_GC | Thread::POLL_SIGNAL);
        th.clear_poll(Thread::POLL_GC);
        assert_eq!(th.pending_poll(), Thread::POLL_SIGNAL);
        th.clear_poll(Thread::POLL_SIGNAL | Thread::POLL_ASYNC_EXC);
        assert_eq!(th.pending_poll(), 0);
    }

    #[test]
    fn extra_roots_link_and_unlink_anywhere() {
        let values = [Value::NONE; 3];
        let mut th = Thread::new(null_mut(), null_mut());
        let mut a = RootRange::new(values.as_ptr(), 1);
        let mut b = RootRange::new(values.as_ptr(), 2);
        let mut c = RootRange::new(values.as_ptr(), 3);
        let (pa, pb, pc) = (&raw mut a, &raw mut b, &raw mut c);
        // SAFETY: the nodes are locals that outlive every list operation below, and each is
        // linked at most once at a time.
        unsafe {
            th.link_roots(pa);
            th.link_roots(pb);
            th.link_roots(pc);
            assert_eq!(linked(&th), [3, 2, 1]);
            th.unlink_roots(pb);
            assert_eq!(linked(&th), [3, 1]);
            th.unlink_roots(pc);
            assert_eq!(linked(&th), [1]);
            th.link_roots(pb);
            assert_eq!(linked(&th), [2, 1]);
            th.unlink_roots(pa);
            th.unlink_roots(pb);
        }
        assert!(linked(&th).is_empty());
        assert!(b.next().is_null());
        b.set(values.as_ptr(), 0);
        assert!(b.is_empty() && b.start() == values.as_ptr());
    }
}
