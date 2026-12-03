//! [`Thread`]: the per-thread interpreter state that handlers and the collector read.

use core::alloc::Layout;
use core::cell::Cell;
use core::mem::MaybeUninit;
use core::ops::Deref;
use core::ptr::{self, null, null_mut};
use core::slice;
use core::sync::atomic::{AtomicU32, Ordering};
use std::alloc::handle_alloc_error;
use std::collections::TryReserveError;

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

/// A running context whose thread can register scoped roots.
///
/// # Safety
/// `root_thread` must always return the same live thread across reborrows of the context
/// for the duration of a scratch scope, including during unwinding. The context must keep
/// its thread and the root list installed while the callback runs.
pub unsafe trait RootContext {
    /// The running thread whose root list the scope joins.
    fn root_thread(&mut self) -> &mut Thread;
}

/// A scratch window whose slots are visible to the collector.
pub struct RootSlots<'a>(&'a [Cell<Value>]);

impl RootSlots<'_> {
    /// Writes one registered slot.
    #[inline]
    pub fn set(&mut self, index: usize, value: Value) {
        self.0[index].set(value);
    }

    /// Fills this window with `value`.
    #[inline]
    pub fn fill(&mut self, value: Value) {
        for slot in self.0 {
            slot.set(value);
        }
    }

    /// Copies `values` into this window starting at `offset`.
    #[inline]
    pub fn copy_from_slice(&mut self, offset: usize, values: &[Value]) {
        let dst = &self.0[offset..][..values.len()];
        // SAFETY: cells have the layout of Value and allow writes through their pointers.
        // The exclusive borrow of the window rules out a source slice into these cells.
        unsafe {
            ptr::copy_nonoverlapping(values.as_ptr(), dst.as_ptr().cast_mut().cast(), dst.len());
        }
    }

    /// Lends the writable cells without ever lending the storage as `&mut [Value]`.
    #[inline]
    pub const fn cells(&mut self) -> &[Cell<Value>] {
        self.0
    }

    /// Lends two disjoint windows for reading or writing.
    #[inline]
    pub const fn split_at_mut(&mut self, mid: usize) -> (RootSlots<'_>, RootSlots<'_>) {
        let (left, right) = self.0.split_at(mid);
        (RootSlots(left), RootSlots(right))
    }
}

impl Deref for RootSlots<'_> {
    type Target = [Value];

    #[inline]
    fn deref(&self) -> &[Value] {
        // SAFETY: Cell<Value> has Value's layout; every way to write or expose a cell
        // borrows the handle mutably, so this view and the collector can only read.
        unsafe { slice::from_raw_parts(self.0.as_ptr().cast(), self.0.len()) }
    }
}

// Scoped roots always nest; keep them apart from persistent roots, which a callback can
// insert or remove in any order (e.g. a detached buffer export).
struct ScratchRange {
    prev: *const Self,
    start: *const Value,
    len: usize,
}

struct LinkedRoots<'a, C: RootContext> {
    cx: &'a mut C,
    range: &'a ScratchRange,
}

impl<C: RootContext> Drop for LinkedRoots<'_, C> {
    #[inline(always)]
    fn drop(&mut self) {
        let thread = self.cx.root_thread();
        debug_assert!(ptr::eq(thread.scratch_roots, self.range));
        thread.scratch_roots = self.range.prev;
    }
}

const INLINE_ROOTS: usize = 16;

#[inline(always)]
fn with_root_slots<C: RootContext, R>(
    cx: &mut C,
    cells: &[Cell<Value>],
    body: impl FnOnce(&mut C, &mut RootSlots<'_>) -> R,
) -> R {
    let thread = cx.root_thread();
    let range = ScratchRange {
        prev: thread.scratch_roots,
        start: cells.as_ptr().cast(),
        len: cells.len(),
    };
    thread.scratch_roots = &raw const range;
    let guard = LinkedRoots { cx, range: &range };
    body(guard.cx, &mut RootSlots(cells))
}

#[inline(always)]
fn with_inline_roots<C: RootContext, R>(
    cx: &mut C,
    len: usize,
    body: impl FnOnce(&mut C, &mut RootSlots<'_>) -> R,
) -> R {
    const EMPTY: [Value; INLINE_ROOTS] = [Value::NONE; INLINE_ROOTS];
    let mut storage = MaybeUninit::<[Cell<Value>; INLINE_ROOTS]>::uninit();
    let start = storage.as_mut_ptr().cast::<Value>();
    // SAFETY: callers bound len by INLINE_ROOTS. Cell<Value> has Value's layout, so
    // initializing exactly this prefix gives a readable slice of cells in final storage.
    let cells = unsafe {
        // Fused enumerate/zip rows usually have two entries. Keep their initialization
        // as fixed stores rather than calling a variable-size memcpy on every step.
        if len == 2 {
            start.cast::<[Value; 2]>().write([Value::NONE; 2]);
        } else {
            ptr::copy_nonoverlapping(EMPTY.as_ptr(), start, len);
        }
        slice::from_raw_parts(start.cast::<Cell<Value>>(), len)
    };
    with_root_slots(cx, cells, body)
}

#[cold]
#[inline(never)]
fn reserve_root_slots(len: usize) -> Result<Vec<Cell<Value>>, TryReserveError> {
    let mut cells = Vec::new();
    cells.try_reserve_exact(len)?;
    cells.resize_with(len, || Cell::new(Value::NONE));
    Ok(cells)
}

/// Runs `body` with `len` registered GC root slots, all initially `None`.
///
/// At most 16 slots use stack storage, including the keyword-call binding fast path.
#[inline]
pub fn rooted<C: RootContext, R>(
    cx: &mut C,
    len: usize,
    body: impl FnOnce(&mut C, &mut RootSlots<'_>) -> R,
) -> R {
    if len <= INLINE_ROOTS {
        return with_inline_roots(cx, len, body);
    }
    let cells = reserve_root_slots(len).unwrap_or_else(|_| {
        handle_alloc_error(Layout::array::<Value>(len).expect("capacity overflow"))
    });
    with_root_slots(cx, &cells, body)
}

/// Runs a rooted scratch scope, returning an error if the heap fallback cannot be reserved.
///
/// # Errors
/// Returns the reservation error if `len` exceeds the inline capacity and the heap
/// storage cannot be reserved.
#[inline]
pub fn try_rooted<C: RootContext, R>(
    cx: &mut C,
    len: usize,
    body: impl FnOnce(&mut C, &mut RootSlots<'_>) -> R,
) -> Result<R, TryReserveError> {
    if len <= INLINE_ROOTS {
        return Ok(with_inline_roots(cx, len, body));
    }
    let cells = reserve_root_slots(len)?;
    Ok(with_root_slots(cx, &cells, body))
}

/// Per-thread interpreter state shared by handlers, slow paths and the collector.
///
/// `#[repr(C)]` with the hottest fields first, so the field offsets are stable for
/// hand-written assembly and a future JIT.
///
/// The embedder links its runtime, VM context and shared interpreter state before handing
/// the thread to handlers or native code. The ABI does not define the types of those owners.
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
    runtime: *mut (),
    vm: *mut (),
    interp: *mut (),
    scratch_roots: *const ScratchRange,
}

impl Thread {
    /// Byte offset of the immutable shared interpreter link for generated code.
    pub const INTERP_OFFSET: usize = core::mem::offset_of!(Self, interp);

    /// [`Self::poll`] bit: the collector asked for a safepoint.
    pub const POLL_GC: u32 = 1 << 0;
    /// [`Self::poll`] bit: a signal handler ran and Python handlers must run.
    pub const POLL_SIGNAL: u32 = 1 << 1;
    /// [`Self::poll`] bit: an asynchronous exception was delivered to this thread.
    pub const POLL_ASYNC_EXC: u32 = 1 << 2;
    /// [`Self::poll`] bit: the work [`Self::POLL_WEAKREF`] requested must not wait for JIT
    /// trace code to leave.
    ///
    /// It has waited through further collections (the VM’s `QUEUES_DUE_COLLECTIONS`). Trace
    /// code leaves for it (it is in [`Self::TRACE_POLL_BITS`]); service is `POLL_WEAKREF`'s.
    pub const POLL_QUEUES_DUE: u32 = 1 << 3;
    /// [`Self::poll`] bit: requests the "collector queues" service (Phase 7,
    /// `docs/contracts/gc.md`): queued weak-reference callbacks run first, then finalizers.
    ///
    /// Outside [`Self::TRACE_POLL_BITS`]: JIT trace code does not leave for it, since when a
    /// collection queues work depends on the allocator's schedule, not on the program; the
    /// work runs at the interpreter's next poll or the trace's next exit.
    pub const POLL_WEAKREF: u32 = 1 << 16;
    /// Queued JIT events await callbacks on this thread. This bit does not force trace
    /// code to leave: delivery waits for the next interpreter poll or slow trace exit.
    pub const POLL_INTROSPECT: u32 = 1 << 17;
    /// [`Self::poll`] bit: a collection finished and its statistics await the collection hook.
    pub const POLL_COLLECTED: u32 = 1 << 4;
    /// [`Self::poll`] bit: another thread has waited a switch interval for the GIL; the
    /// holder hands it over at this safepoint (docs/design/threads.md §4.3).
    pub const POLL_GIL: u32 = 1 << 5;
    /// [`Self::poll`] bit: `sys.remote_exec` posted a script for the main thread, which runs
    /// it at its next eval-breaker check (ADR 0122); blocking calls are not interrupted.
    pub const POLL_REMOTE: u32 = 1 << 6;
    /// A C API pending call that must run on the main thread.
    pub const POLL_PENDING_CALL: u32 = 1 << 7;
    /// The main thread's CPU sampler requested a stack at the next published safepoint.
    pub const POLL_CPU_PROFILE: u32 = 1 << 8;
    /// A thread's stack sampler (`bun:jsc`'s sampling profiler) requested a stack at the next
    /// published safepoint.
    pub const POLL_STACK_SAMPLE: u32 = 1 << 9;
    /// The poll bits JIT trace code leaves for, excluding [`Self::POLL_WEAKREF`] and
    /// [`Self::POLL_INTROSPECT`].
    ///
    /// They are the low halfword of [`Self::poll`], which a loop trace's `POLL` and its fast
    /// exit blocks load (docs/contracts/jit.md §10.5 "Determinism").
    pub const TRACE_POLL_BITS: u32 = 0xffff;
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
            runtime: null_mut(),
            vm: null_mut(),
            interp: null_mut(),
            scratch_roots: null(),
        }
    }

    /// Links a placed thread to its local contexts and shared state.
    ///
    /// # Safety
    /// The embedder owns `th` exclusively during this call, before it publishes the thread.
    /// Non-null links must stay valid as raw pointers for the lifetime of the thread.
    pub const unsafe fn link(th: *mut Self, runtime: *mut (), vm: *mut (), interp: *mut ()) {
        // SAFETY: the embedder guarantees exclusive access to the placed thread.
        unsafe {
            (*th).runtime = runtime;
            (*th).vm = vm;
            (*th).interp = interp;
        }
    }

    /// The embedder's runtime context pointer, null for a bare ABI thread.
    #[inline(always)]
    pub const fn runtime(&self) -> *mut () {
        self.runtime
    }

    /// The embedder's VM context pointer, null when the thread has no VM.
    #[inline(always)]
    pub const fn vm(&self) -> *mut () {
        self.vm
    }

    /// The embedder's shared state pointer, null for a bare ABI thread.
    #[inline(always)]
    pub const fn interpreter(&self) -> *mut () {
        self.interp
    }

    /// The eval-breaker word checked by handlers and machine code.
    #[inline(always)]
    pub const fn poll_word(&self) -> &AtomicU32 {
        &self.poll
    }

    /// The recursion limit that frame-entry checks use.
    #[inline(always)]
    pub const fn recursion_limit(&self) -> u32 {
        self.recursion_limit
    }

    /// Updates the frame-entry limit for this thread.
    #[inline(always)]
    pub const fn set_recursion_limit(&mut self, limit: u32) {
        self.recursion_limit = limit;
    }

    /// Sets poll bits; callable from signal handlers and other threads.
    #[inline]
    pub fn request_poll(&self, bits: u32) {
        self.poll_word().fetch_or(bits, Ordering::Relaxed);
    }

    /// The poll bits currently set: the one load a backward jump performs (D5).
    #[inline(always)]
    pub fn pending_poll(&self) -> u32 {
        self.poll_word().load(Ordering::Relaxed)
    }

    /// Clears poll bits once their work is done.
    #[inline]
    pub fn clear_poll(&self, bits: u32) {
        self.poll_word().fetch_and(!bits, Ordering::Relaxed);
    }

    /// Head of the extra-root list, or null.
    #[inline]
    pub const fn extra_roots(&self) -> *mut RootRange {
        self.extra_roots
    }

    /// Visits the active rooted scratch windows, innermost first.
    ///
    /// # Safety
    /// No thread or invocation of `visit` may modify the windows or their links during
    /// this scan; `visit` must not run Python or collect.
    #[inline]
    pub unsafe fn report_scratch_roots(&self, mut visit: impl FnMut(&[Value])) {
        let mut node = self.scratch_roots;
        while !node.is_null() {
            // SAFETY: each linked node and its initialized slots outlive the scan.
            let range = unsafe { &*node };
            // SAFETY: caller excludes writes; Cell<Value> and Value have the same layout.
            visit(unsafe { slice::from_raw_parts(range.start, range.len) });
            node = range.prev;
        }
    }

    /// Links `range` at the head of the extra-root list.
    ///
    /// # Safety
    /// `range` is valid, not linked into any list, and stays at its address until
    /// [`Self::unlink_roots`] removes it. Its covered values must be readable by the
    /// collector whenever it can run; any writes must permit such reads without aliasing
    /// an exclusive reference to the values.
    #[inline]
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
    #[inline]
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

    /// Exchanges the fields that belong to one execution on a value stack with `other`'s:
    /// `pc`, `base`, `depth`, the stack bounds and mark, and both root lists. The pending
    /// exception, the poll word, the recursion limit and the links stay: they belong to the
    /// OS thread (an exception pending at a switch is raised in the execution resumed). An
    /// execution-context switch (ADR 0179) is two of these.
    pub const fn exchange_execution(&mut self, other: &mut Self) {
        core::mem::swap(&mut self.pc, &mut other.pc);
        core::mem::swap(&mut self.base, &mut other.base);
        core::mem::swap(&mut self.depth, &mut other.depth);
        core::mem::swap(&mut self.stack_start, &mut other.stack_start);
        core::mem::swap(&mut self.stack_end, &mut other.stack_end);
        core::mem::swap(&mut self.high_water, &mut other.high_water);
        core::mem::swap(&mut self.extra_roots, &mut other.extra_roots);
        core::mem::swap(&mut self.scratch_roots, &mut other.scratch_roots);
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::null_mut;

    use super::{RootContext, RootRange, Thread, rooted, try_rooted};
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

    fn scratch_lengths(th: &Thread) -> Vec<usize> {
        let mut lens = Vec::new();
        // SAFETY: the visitor only reads the windows.
        unsafe { th.report_scratch_roots(|slots| lens.push(slots.len())) };
        lens
    }

    struct TestContext(Thread);

    // SAFETY: the fixture never moves or replaces the thread during a scope.
    unsafe impl RootContext for TestContext {
        fn root_thread(&mut self) -> &mut Thread {
            &mut self.0
        }
    }

    #[test]
    fn scratch_values_are_visible_to_the_scanner() {
        let mut cx = TestContext(Thread::new(null_mut(), null_mut()));
        for len in [0, 16, 17] {
            rooted(&mut cx, len, |cx, slots| {
                // SAFETY: this visitor reads the scratch slots without mutating them.
                unsafe {
                    cx.0.report_scratch_roots(|reported| {
                        assert_eq!(reported.len(), len);
                        assert_eq!(reported.as_ptr(), slots.as_ptr());
                        assert!(reported.iter().all(|value| value.is_none()));
                    });
                }
                if len == 0 {
                    return;
                }
                let (mut left, mut right) = slots.split_at_mut(1);
                left.set(0, Value::TRUE);
                right.copy_from_slice(0, &[Value::FALSE]);
                rooted(cx, 1, |cx, nested| {
                    nested.cells()[0].set(Value::TRUE);
                    assert_eq!(scratch_lengths(&cx.0), [1, len]);
                    // SAFETY: the visitor only reads the windows.
                    unsafe {
                        cx.0.report_scratch_roots(|reported| {
                            if reported.len() == len {
                                assert_eq!(&reported[..2], &[Value::TRUE, Value::FALSE]);
                            }
                        });
                    }
                });
                assert_eq!(scratch_lengths(&cx.0), [len]);
            });
            assert!(cx.0.scratch_roots.is_null());
        }
    }

    #[test]
    fn scratch_cleanup_runs_on_unwind_and_allocation_error() {
        let mut cx = TestContext(Thread::new(null_mut(), null_mut()));
        rooted(&mut cx, 2, |cx, _| {
            let overflow: Result<(), _> = try_rooted(cx, usize::MAX, |_, _| unreachable!());
            assert!(overflow.is_err());
            let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _: () = rooted(cx, 17, |_, _| panic!("scratch scope"));
            }));
            assert!(failure.is_err());
            assert_eq!(scratch_lengths(&cx.0), [2]);
        });
        assert!(cx.0.scratch_roots.is_null());
    }

    #[test]
    fn persistent_range_can_outlive_a_scratch_scope_that_links_it() {
        let mut cx = TestContext(Thread::new(null_mut(), null_mut()));
        let value = [Value::TRUE];
        let mut range = RootRange::new(value.as_ptr(), value.len());
        rooted(&mut cx, 2, |cx, _| {
            // SAFETY: range and value stay at their addresses through the unlink below.
            unsafe { cx.0.link_roots(&raw mut range) };
            assert_eq!(scratch_lengths(&cx.0), [2]);
            assert_eq!(linked(&cx.0), [1]);
        });
        assert!(cx.0.scratch_roots.is_null());
        assert_eq!(linked(&cx.0), [1]);
        // SAFETY: linked above and still live.
        unsafe { cx.0.unlink_roots(&raw mut range) };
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
